//! Feishu (Lark) two-way adapter over the `lark-cli` subprocess (contracts §7.4).
//!
//! * Outbound: [`Notice`] → interactive card (Card 2.0) sent with
//!   `lark-cli im +messages-send`, or replied into the pipeline thread with
//!   `+messages-reply --reply-in-thread`.
//! * Inbound: one long-running `lark-cli event consume <key> --as bot` per
//!   event key (`im.message.receive_v1`, `card.action.trigger`), stdout parsed
//!   as NDJSON, restarted with exponential backoff.
//! * Security: operator allow-list, chat allow-list (p2p exempt), nonce /
//!   message dedupe and text sanitization before anything reaches a pane.
//!
//! Everything that can be pure (sanitizing, command parsing, card building,
//! event extraction) is a free function with unit tests; the async glue only
//! shuttles data between `lark-cli` and [`Core`].

use crate::config::{parse_duration_secs, FeishuConfig, OverflowMode};
use crate::core::state::{FeishuP2pFallbackBinding, NotifierThreadEntry};
use crate::notice::{ActionStyle, BoxFuture, FeishuSender, Notice, NoticeKind};
use crate::Core;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use starfane_proto::{
    AgentKind, ApiError, CreatePipelineReq, DaemonCommand, DispatchTarget, ErrorCode,
    FeedbackLabel, FindingId, HostId, PaneId, PipelineAction, PipelineId, PipelineSource,
    PipelineSpec, PipelineStatus, PlaybookKind, ReviewId, SessionId, StageBinding, StageKind,
    StageStatus, StateSnapshot, Via,
};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

/// Event keys consumed via `lark-cli event consume`.
pub const MESSAGE_EVENT: &str = "im.message.receive_v1";
pub const CARD_EVENT: &str = "card.action.trigger";
/// stderr marker printed by `lark-cli event consume` once subscribed.
const READY_MARKER: &str = "[event] ready event_key=";

/// Remote text cap before it may enter Dispatch (contracts §7.4).
pub const MAX_TEXT_BYTES: usize = 2048;
/// `--idempotency-key` limit enforced by lark-cli.
pub const MAX_IDEMPOTENCY_KEY: usize = 50;
/// Single `markdown` component safety budget inside a `collapsible_panel`.
const MAX_MD_ELEMENT_BYTES: usize = 5_500;
/// Card detail body cap per card (stays well below Feishu Card 2.0's 30KB payload limit).
const MAX_CARD_BODY_BYTES: usize = 14 * 1024;
/// Maximum number of in-thread continuation cards emitted for a single oversized output.
const MAX_CONTINUATION_CARDS: usize = 5;
/// Short session output threshold for direct inline rendering (no extra click to read).
const SHORT_OUTPUT_INLINE_CHARS: usize = 1_200;
const SHORT_OUTPUT_INLINE_LINES: usize = 18;
/// Medium output threshold above which oversized strategies (`web`/`doc`/`attachment`/`cards`) engage.
const MEDIUM_OUTPUT_FOLD_CHARS: usize = 10_000;
/// Feishu `im messages patch` supports interactive cards sent within 14 days (use 13.5d margin).
const MAX_ANCHOR_PATCH_AGE_MS: u64 = 13 * 86_400_000 + 12 * 3_600_000;
/// Bounded LRU cache for interactive "展开第 X/N 页" pagination states.
const MAX_PAGED_OUTPUTS: usize = 128;
/// Max length of a Card 2.0 component `name` attribute (letters/digits/`_`).
const MAX_CARD_COMPONENT_NAME: usize = 20;
/// Reply markdown cap.
const MAX_REPLY_BYTES: usize = 8 * 1024;
/// Goal preview length in status listings.
const GOAL_PREVIEW_CHARS: usize = 40;
/// Number of nonces / message ids remembered for dedupe.
const DEDUPE_CAPACITY: usize = 4096;
/// Length of the random card-action nonce.
const NONCE_LEN: usize = 8;

const LARK_CMD_TIMEOUT: Duration = Duration::from_secs(30);
const READY_TIMEOUT: Duration = Duration::from_secs(60);
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// A consumer that ran at least this long resets the backoff.
const HEALTHY_RUN: Duration = Duration::from_secs(60);
const STDERR_TAIL_CHARS: usize = 500;
const AUDIT_SOURCE: &str = "feishu";
/// Prefix of the binding-form submit button name: `bc_<nonce>_<pipeline_id>`.
const FORM_CONFIRM_PREFIX: &str = "bc_";
/// Prefix of the session-reply form submit button name: `rs_<nonce>_<session_id>`.
const FORM_REPLY_PREFIX: &str = "rs_";

const HELP_TEXT: &str = "**starfane 飞书指令**（中英文等价）\n\
- 话题内交互：在话题中 `@机器人`（或填写卡片输入框 / 引用卡片）直接回复该窗格 Agent\n\
- 单聊兜底：直接在私聊发送自然语言即对话本机兜底 Agent；加 `/` 开头显式执行控制指令\n\
- `帮助` / `help`\n\
- `状态` / `ls` / `status [P-id]`\n\
- `新功能 <项目> <目标>[；绑定话术]` / `feature …`\n\
- `查错 <项目> <现象>[；绑定话术]` / `debug …`\n\
- `回复 [<目标>] <文本>` / `reply …`（目标：`%12`、`s:<session>`、`P-…/<stage>`；在话题内可省略）\n\
- `确认 [P-id]` / `confirm`\n\
- `拒绝 [P-id] [理由]` / `reject`\n\
- `停止 <P-id>` / `stop`\n\
- `静音 <30m|2h|2d|23:30>` / `mute`；`取消静音` / `unmute`";

// ===========================================================================
// Pure helpers
// ===========================================================================

/// Bidi / zero-width format characters that can disguise text.
fn is_invisible_format(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// Strip control and invisible format characters, fold newlines/tabs into
/// single spaces, trim, and cap at [`MAX_TEXT_BYTES`] on a char boundary.
pub fn sanitize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_TEXT_BYTES));
    let mut pending_space = false;
    for ch in s.chars() {
        if ch == '\n' || ch == '\r' || ch == '\t' || ch == ' ' {
            pending_space = !out.is_empty();
            continue;
        }
        if ch.is_control() || is_invisible_format(ch) {
            continue;
        }
        let extra = ch.len_utf8() + usize::from(pending_space);
        if out.len() + extra > MAX_TEXT_BYTES {
            break;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

/// Truncate to at most `max` bytes on a char boundary.
pub fn truncate_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut it = s.chars();
    let head: String = it.by_ref().take(max).collect();
    if it.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// `--idempotency-key` value (≤50 bytes).
pub fn idempotency_key(key: &str) -> String {
    truncate_bytes(key, MAX_IDEMPOTENCY_KEY).to_string()
}

/// Distinct `--idempotency-key` (`<= 50` bytes) for continuation part `part >= 2`,
/// preserving the `-p<part>` suffix even when `base` exceeds 50 bytes.
fn continuation_idempotency_key(base: &str, part: usize) -> String {
    let suffix = format!("-p{part}");
    let prefix_cap = MAX_IDEMPOTENCY_KEY.saturating_sub(suffix.len());
    format!("{}{suffix}", truncate_bytes(base, prefix_cap))
}

/// lark-cli treats `--content/--markdown/--text` values starting with `@` as
/// a file path and `-` as stdin; neutralize those with a zero-width space.
pub fn flag_safe(s: &str) -> String {
    if s.starts_with('@') || s == "-" {
        format!("\u{200B}{s}")
    } else {
        s.to_string()
    }
}

pub fn is_muted(until_ms: Option<u64>, now_ms: u64) -> bool {
    until_ms.is_some_and(|u| u > now_ms)
}

pub fn next_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(BACKOFF_MAX)
}

fn new_nonce() -> String {
    let id = starfane_proto::id::new_id("N");
    // The tail of the id is the random part.
    let start = id.len().saturating_sub(NONCE_LEN);
    id[start..].to_string()
}

fn snake<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(Value::String(s)) => s,
        Ok(other) => other.to_string(),
        Err(e) => format!("<{e}>"),
    }
}

fn is_pipeline_token(tok: &str) -> bool {
    tok.len() > 2
        && tok.starts_with("P-")
        && tok[2..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Split off the first whitespace-delimited token.
fn split_token(s: &str) -> (&str, &str) {
    let s = s.trim();
    match s.find(char::is_whitespace) {
        Some(i) => (&s[..i], s[i..].trim()),
        None => (s, ""),
    }
}

// ---------------------------------------------------------------------------
// Text commands
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplyTarget {
    Pane(PaneId),
    Session(SessionId),
    Stage {
        pipeline_id: PipelineId,
        stage: StageKind,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextCommand {
    Help,
    Status {
        pipeline_id: Option<PipelineId>,
    },
    Start {
        playbook: PlaybookKind,
        project: String,
        goal: String,
        utterance: Option<String>,
    },
    Reply {
        target: Option<ReplyTarget>,
        text: String,
    },
    Confirm {
        pipeline_id: Option<PipelineId>,
    },
    Reject {
        pipeline_id: Option<PipelineId>,
        reason: Option<String>,
    },
    Stop {
        pipeline_id: PipelineId,
    },
    Mute {
        secs: u64,
    },
    MuteUntil {
        hour: u8,
        minute: u8,
    },
    Unmute,
}

const MAX_MUTE_SECS: u64 = 7 * 86_400;

/// Parse a wall-clock `HH:MM` (or `HH：MM`) time specification (`00:00`..`23:59`).
pub fn parse_hhmm(tok: &str) -> Option<(u8, u8)> {
    let t = tok.trim();
    let (h, m) = t.split_once(':').or_else(|| t.split_once('：'))?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return None;
    }
    if !h.bytes().all(|b| b.is_ascii_digit()) || !m.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour: u8 = h.parse().ok()?;
    let minute: u8 = m.parse().ok()?;
    (hour < 24 && minute < 60).then_some((hour, minute))
}

/// Resolve local wall-clock `hour:minute` to the next future UTC epoch-ms timestamp.
/// If `hour:minute` today has already passed (or equals now), rolls forward to tomorrow.
pub fn resolve_hhmm_until_ms(hour: u8, minute: u8, now_ms: u64, tz_offset_secs: i64) -> u64 {
    let now_secs = (now_ms / 1000) as i64;
    let local_secs = now_secs + tz_offset_secs;
    let day_start_local = local_secs.div_euclid(86_400) * 86_400;
    let mut target_local = day_start_local + i64::from(hour) * 3600 + i64::from(minute) * 60;
    if target_local <= local_secs {
        target_local += 86_400;
    }
    let target_utc_secs = target_local - tz_offset_secs;
    (target_utc_secs.max(0) as u64).saturating_mul(1000)
}

/// Parse a `date +%z` offset string (e.g. `"+0800"`, `"-0530"`) into signed seconds.
pub fn parse_tz_offset(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() != 5 {
        return None;
    }
    let sign: i64 = match s.as_bytes()[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let hh: i64 = s[1..3].parse().ok()?;
    let mm: i64 = s[3..5].parse().ok()?;
    if hh > 23 || mm > 59 {
        return None;
    }
    Some(sign * (hh * 3600 + mm * 60))
}

fn local_tz_offset_secs() -> i64 {
    std::process::Command::new("date")
        .arg("+%z")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| parse_tz_offset(&s))
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keyword {
    Help,
    Status,
    Feature,
    Debug,
    Reply,
    Confirm,
    Reject,
    Stop,
    Mute,
    Unmute,
}

/// CJK keywords match as prefixes (no space needed); longest first.
const CJK_KEYWORDS: [(&str, Keyword); 10] = [
    ("取消静音", Keyword::Unmute),
    ("新功能", Keyword::Feature),
    ("帮助", Keyword::Help),
    ("状态", Keyword::Status),
    ("查错", Keyword::Debug),
    ("回复", Keyword::Reply),
    ("确认", Keyword::Confirm),
    ("拒绝", Keyword::Reject),
    ("停止", Keyword::Stop),
    ("静音", Keyword::Mute),
];

/// English keywords match the whole first token, case-insensitively.
const EN_KEYWORDS: [(&str, Keyword); 11] = [
    ("help", Keyword::Help),
    ("status", Keyword::Status),
    ("ls", Keyword::Status),
    ("feature", Keyword::Feature),
    ("debug", Keyword::Debug),
    ("reply", Keyword::Reply),
    ("confirm", Keyword::Confirm),
    ("reject", Keyword::Reject),
    ("stop", Keyword::Stop),
    ("mute", Keyword::Mute),
    ("unmute", Keyword::Unmute),
];

fn split_keyword(text: &str) -> Option<(Keyword, &str)> {
    let t = text.trim();
    let t = t.strip_prefix('/').unwrap_or(t);
    for (kw, k) in CJK_KEYWORDS {
        if let Some(rest) = t.strip_prefix(kw) {
            // Require a word boundary so phrases like "帮助我排查" or "状态不对" are not hijacked as commands.
            let boundary = rest.chars().next().is_none_or(|c| {
                c.is_whitespace()
                    || matches!(
                        c,
                        ':' | '：' | '/' | ',' | '，' | '!' | '！' | '?' | '？' | '%'
                    )
                    || (c == 'P' && rest[1..].starts_with('-'))
                    || (c == 's' && rest[1..].starts_with(':'))
            });
            if boundary {
                return Some((k, rest.trim()));
            }
        }
    }
    let (first, rest) = split_token(t);
    let first = first.to_ascii_lowercase();
    EN_KEYWORDS
        .iter()
        .find(|(kw, _)| *kw == first)
        .map(|(_, k)| (*k, rest))
}

/// `%12` | `mac-xiling:%41` | `s:<session>` | `P-…/<stage>`; `Ok(None)` when the token is not a target.
pub fn parse_reply_target(tok: &str) -> Result<Option<ReplyTarget>, String> {
    if let Some(n) = tok.strip_prefix('%') {
        if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
            return Ok(Some(ReplyTarget::Pane(PaneId::new(tok))));
        }
        return Ok(None);
    }
    if let Some((host, pane)) = tok.split_once(':') {
        let valid_host = !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        let valid_pane = pane
            .strip_prefix('%')
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        if valid_host && valid_pane {
            return Ok(Some(ReplyTarget::Pane(PaneId::new(tok))));
        }
    }
    if let Some(id) = tok.strip_prefix("s:") {
        if id.is_empty() {
            return Err("`s:` 后需要 session id".into());
        }
        return Ok(Some(ReplyTarget::Session(SessionId::new(id))));
    }
    if let Some((pid, stage)) = tok.split_once('/') {
        if is_pipeline_token(pid) {
            let stage = StageKind::parse(stage).ok_or_else(|| {
                format!("未知阶段 `{stage}`（可选 plan/implement/test_review/report/triage/deep）")
            })?;
            return Ok(Some(ReplyTarget::Stage {
                pipeline_id: PipelineId::new(pid),
                stage,
            }));
        }
    }
    Ok(None)
}

fn optional_pipeline(rest: &str) -> (Option<PipelineId>, &str) {
    let (tok, after) = split_token(rest);
    if is_pipeline_token(tok) {
        (Some(PipelineId::new(tok)), after)
    } else {
        (None, rest.trim())
    }
}

/// Parse a sanitized text command (contracts §7.4 grammar).
pub fn parse_text_command(text: &str) -> Result<TextCommand, String> {
    let Some((kw, rest)) = split_keyword(text) else {
        return Err("无法识别的指令，发送「帮助」查看用法".into());
    };
    match kw {
        Keyword::Help => Ok(TextCommand::Help),
        Keyword::Status => Ok(TextCommand::Status {
            pipeline_id: optional_pipeline(rest).0,
        }),
        Keyword::Feature | Keyword::Debug => {
            let (playbook, usage) = if kw == Keyword::Feature {
                (
                    PlaybookKind::Feature,
                    "用法：新功能 <项目> <目标>[；绑定话术]",
                )
            } else {
                (PlaybookKind::Debug, "用法：查错 <项目> <现象>[；绑定话术]")
            };
            let (main, utterance) = match rest.find(['；', ';']) {
                Some(i) => {
                    let sep_len = rest[i..].chars().next().map_or(1, char::len_utf8);
                    (&rest[..i], Some(rest[i + sep_len..].trim()))
                }
                None => (rest, None),
            };
            let (project, goal) = split_token(main);
            if project.is_empty() || goal.is_empty() {
                return Err(usage.into());
            }
            Ok(TextCommand::Start {
                playbook,
                project: project.to_string(),
                goal: goal.to_string(),
                utterance: utterance.filter(|u| !u.is_empty()).map(str::to_string),
            })
        }
        Keyword::Reply => {
            let (tok, after) = split_token(rest);
            let (target, text) = match parse_reply_target(tok)? {
                Some(t) => (Some(t), after),
                None => (None, rest.trim()),
            };
            if text.is_empty() {
                return Err("用法：回复 [<目标>] <文本>".into());
            }
            Ok(TextCommand::Reply {
                target,
                text: text.to_string(),
            })
        }
        Keyword::Confirm => Ok(TextCommand::Confirm {
            pipeline_id: optional_pipeline(rest).0,
        }),
        Keyword::Reject => {
            let (pipeline_id, reason) = optional_pipeline(rest);
            Ok(TextCommand::Reject {
                pipeline_id,
                reason: (!reason.is_empty()).then(|| reason.to_string()),
            })
        }
        Keyword::Stop => match optional_pipeline(rest).0 {
            Some(pipeline_id) => Ok(TextCommand::Stop { pipeline_id }),
            None => Err("用法：停止 <P-id>".into()),
        },
        Keyword::Mute => {
            let (tok, _) = split_token(rest);
            if let Some((hour, minute)) = parse_hhmm(tok) {
                Ok(TextCommand::MuteUntil { hour, minute })
            } else {
                match parse_duration_secs(tok) {
                    Some(secs) if secs > MAX_MUTE_SECS => {
                        Err("静音时长不能超过 7 天（最大 7d / 10080m）".into())
                    }
                    Some(secs) if secs > 0 => Ok(TextCommand::Mute { secs }),
                    _ => Err("用法：静音 <30m|2h|2d|23:30>".into()),
                }
            }
        }
        Keyword::Unmute => Ok(TextCommand::Unmute),
    }
}

// ---------------------------------------------------------------------------
// Card builder
// ---------------------------------------------------------------------------

fn header_template(kind: NoticeKind) -> &'static str {
    match kind {
        NoticeKind::BindingConfirm => "blue",
        NoticeKind::PlanApproval => "wathet",
        NoticeKind::Blocked | NoticeKind::Error => "red",
        NoticeKind::TurnComplete => "turquoise",
        NoticeKind::TriageReady => "orange",
        NoticeKind::ReviewResult => "purple",
        NoticeKind::FinalReport => "green",
        NoticeKind::Progress => "grey",
        NoticeKind::DeliveryUnconfirmed => "yellow",
    }
}

fn button_type(style: ActionStyle) -> &'static str {
    match style {
        ActionStyle::Primary => "primary_filled",
        ActionStyle::Danger => "danger",
        ActionStyle::Default => "default",
    }
}

fn plain(text: &str) -> Value {
    json!({ "tag": "plain_text", "content": text })
}

/// Card-callback value (contracts §7.4).
pub fn action_value(op: &str, notice: &Notice, finding_id: Option<&str>, nonce: &str) -> Value {
    let mut v = Map::new();
    v.insert("starfane".into(), json!(1));
    v.insert("op".into(), json!(op));
    if let Some(p) = &notice.pipeline_id {
        v.insert("pipeline_id".into(), json!(p.as_str()));
    }
    if let Some(r) = &notice.review_id {
        v.insert("review_id".into(), json!(r.as_str()));
    }
    if let Some(f) = finding_id {
        v.insert("finding_id".into(), json!(f));
    }
    v.insert("nonce".into(), json!(nonce));
    Value::Object(v)
}

fn binding_choices(stage: &str, current: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![current.to_string()];
    let mut base = vec![
        "claude",
        "codex",
        "agy",
        "claude:opus@high",
        "codex@high",
        "agy /swarm",
    ];
    if stage == StageKind::Report.as_str() {
        base.push("same_as:plan");
    }
    for b in base {
        if !out.iter().any(|o| o == b) {
            out.push(b.to_string());
        }
    }
    out.retain(|o| !o.is_empty());
    out
}

/// Marker inserted by `core::router::build_notice` before the agent's last assistant output.
const LAST_OUTPUT_MARKER: &str = "\n**最后一轮输出**：\n";
/// Max characters for the 1-line inline preview shown above a collapsed panel.
const COLLAPSIBLE_PREVIEW_CHARS: usize = 80;
/// General notice body thresholds above which content folds into a `collapsible_panel`.
const LONG_NOTICE_FOLD_CHARS: usize = 240;
const LONG_NOTICE_FOLD_LINES: usize = 6;

/// Format a Card 2.0-compliant component `name` (`<= 20` chars, `[a-zA-Z0-9_]`), avoiding
/// hyphens, colons, `%`, or full UUIDs that Feishu Card 2.0 form validation rejects.
fn form_button_name(prefix: &str, raw_nonce: &str) -> String {
    let prefix_clean: String = prefix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    let max_suffix = MAX_CARD_COMPONENT_NAME.saturating_sub(prefix_clean.len());
    let mut suffix: String = raw_nonce
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(max_suffix.min(12))
        .collect();
    if suffix.is_empty() {
        suffix.push('0');
    }
    format!("{prefix_clean}{suffix}")
}

fn update_code_fence_state(piece: &str, mut active_fence: Option<String>) -> Option<String> {
    for line in piece.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            if active_fence.is_some() {
                active_fence = None;
            } else {
                active_fence = Some(trimmed.trim_end().to_string());
            }
        }
    }
    active_fence
}

/// Split `text` into UTF-8 Markdown chunks of at most `max_bytes` bytes each, preferring
/// paragraph/line boundaries and balancing open triple-backtick code fences across splits.
pub fn split_markdown_chunks(text: &str, max_bytes: usize) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let budget_limit = max_bytes.max(32);
    let mut remaining = trimmed;
    let mut active_fence: Option<String> = None;
    let mut out = Vec::new();

    while !remaining.is_empty() {
        let prefix = match &active_fence {
            Some(fence) => format!("{fence}\n"),
            None => String::new(),
        };
        if prefix.len() + remaining.len() <= budget_limit {
            out.push(format!("{prefix}{remaining}"));
            break;
        }
        // Reserve room for closing `\n``` ` plus optional prefix when splitting mid-text.
        let payload_budget = budget_limit.saturating_sub(prefix.len() + 6).max(1);
        let mut hard_end = truncate_bytes(remaining, payload_budget).len();
        if hard_end == 0 {
            hard_end = remaining
                .chars()
                .next()
                .map_or(remaining.len(), char::len_utf8);
        }
        let window = &remaining[..hard_end];
        let min_para = hard_end / 2;
        let min_line = hard_end / 3;
        let split_end = window
            .rfind("\n\n")
            .filter(|&i| i >= min_para && i > 0)
            .or_else(|| window.rfind('\n').filter(|&i| i >= min_line && i > 0))
            .unwrap_or(hard_end);

        let piece = &remaining[..split_end];
        let next_fence = update_code_fence_state(piece, active_fence.clone());
        let mut chunk = format!("{prefix}{}", piece.trim_end_matches('\n'));
        if next_fence.is_some() {
            chunk.push_str("\n```");
        }
        if !chunk.is_empty() {
            out.push(chunk);
        }
        remaining = remaining[split_end..].trim_start_matches('\n');
        active_fence = next_fence;
    }
    out
}

fn build_collapsible_panel(header_title: &str, detail_md: &str) -> Value {
    let mut md_elements: Vec<Value> = split_markdown_chunks(detail_md, MAX_MD_ELEMENT_BYTES)
        .into_iter()
        .map(|chunk| json!({ "tag": "markdown", "content": chunk }))
        .collect();
    if md_elements.is_empty() {
        md_elements.push(json!({ "tag": "markdown", "content": detail_md }));
    }
    json!({
        "tag": "collapsible_panel",
        "expanded": false,
        "background_color": "grey-50",
        "border": {
            "color": "grey-200",
            "corner_radius": "6px"
        },
        "padding": "8px 12px 8px 12px",
        "vertical_spacing": "8px",
        "header": {
            "title": plain(header_title),
            "width": "fill",
            "vertical_align": "center"
        },
        "elements": md_elements
    })
}

/// Extract a clean 1-line preview (≤ `max_chars`) from Markdown output for the compact card face.
fn first_line_preview(md: &str, max_chars: usize) -> Option<String> {
    for line in md.lines() {
        let stripped = line
            .trim()
            .trim_start_matches('#')
            .trim_start_matches('>')
            .trim_start_matches(['-', '*', '•'])
            .trim();
        if stripped.is_empty() || stripped.starts_with("```") {
            continue;
        }
        let cleaned = stripped
            .replace("**", "")
            .replace("__", "")
            .replace('`', "");
        let collapsed: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            return Some(truncate_chars(&collapsed, max_chars));
        }
    }
    None
}

fn escape_feishu_font_text(s: &str) -> String {
    s.replace('<', "&lt;").replace('>', "&gt;")
}

/// Format validated Feishu Card 2.0 `<at ...></at>` mention syntax for `markdown` elements.
/// Uses exact unquoted `id=` / `ids=` attributes per Card 2.0 markdown spec; never pass
/// the returned tag through [`escape_feishu_font_text`].
pub fn format_card_mentions(ids: &[String]) -> Option<String> {
    let mut seen = HashSet::new();
    let mut clean = Vec::new();
    for raw in ids {
        let id = raw.trim();
        if !crate::config::is_valid_feishu_mention_id(id) {
            continue;
        }
        if id.eq_ignore_ascii_case("all") {
            return Some("<at id=all></at>".to_string());
        }
        if seen.insert(id) {
            clean.push(id);
        }
    }
    match clean.len() {
        0 => None,
        1 => Some(format!("<at id={}></at>", clean[0])),
        _ => Some(format!("<at ids={}></at>", clean.join(","))),
    }
}

/// Build a single-line Card 2.0 `config.summary.content` string (`<= 100` chars,
/// collapsed whitespace) so Feishu thread lists and push previews show readable context
/// instead of `[卡片消息]`.
pub fn card_summary_text(title: &str, preview: Option<&str>) -> String {
    const MAX_SUMMARY_CHARS: usize = 100;
    let clean_title: String = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean_preview = preview
        .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty());
    let combined = match (clean_title.is_empty(), clean_preview) {
        (false, Some(p)) if p != clean_title => format!("{clean_title} · {p}"),
        (false, _) => clean_title,
        (true, Some(p)) => p,
        (true, None) => String::new(),
    };
    let mut it = combined.chars();
    let head: String = it.by_ref().take(MAX_SUMMARY_CHARS).collect();
    if it.next().is_none() {
        head
    } else {
        let clipped: String = combined.chars().take(MAX_SUMMARY_CHARS - 1).collect();
        format!("{clipped}…")
    }
}

fn build_card_2_0(title: &str, template: &str, summary: &str, elements: Vec<Value>) -> Value {
    let effective_summary = if summary.trim().is_empty() {
        "Starfane 通知"
    } else {
        summary
    };
    json!({
        "schema": "2.0",
        "config": {
            "update_multi": true,
            "summary": { "content": effective_summary }
        },
        "header": {
            "title": plain(title),
            "template": template
        },
        "body": { "elements": elements }
    })
}

fn push_card_head_markdown(
    elements: &mut Vec<Value>,
    compact_head: String,
    mention_ids: &[String],
) {
    let mention_prefix = format_card_mentions(mention_ids);
    if !compact_head.trim().is_empty() {
        let content = match mention_prefix {
            Some(at) => format!("{at} {compact_head}"),
            None => compact_head,
        };
        elements.push(json!({ "tag": "markdown", "content": content }));
    } else if let Some(at) = mention_prefix {
        elements.push(json!({ "tag": "markdown", "content": at }));
    }
}

struct SplitDetail {
    panel_label: &'static str,
    chunks: Vec<String>,
    char_count: usize,
    was_capped: bool,
}

fn build_split_detail(panel_label: &'static str, detail_raw: &str) -> SplitDetail {
    let char_count = detail_raw.chars().count();
    let max_cards = 1 + MAX_CONTINUATION_CARDS;
    let mut chunks = split_markdown_chunks(detail_raw, MAX_CARD_BODY_BYTES);
    let was_capped = chunks.len() > max_cards;
    if was_capped {
        chunks.truncate(max_cards);
        if let Some(last) = chunks.last_mut() {
            last.push_str("\n…（超长内容已按卡片上限收尾，完整内容见 Web 控制台）");
        }
    }
    SplitDetail {
        panel_label,
        chunks,
        char_count,
        was_capped,
    }
}

/// Split `body_md` into `(compact_head_md, optional SplitDetail)` without dropping content.
fn split_card_body(body_md: &str) -> (String, Option<SplitDetail>) {
    if let Some((head, tail)) = body_md.split_once(LAST_OUTPUT_MARKER) {
        let (detail_raw, is_sub) = match tail.trim_end().strip_suffix("_来自子会话_") {
            Some(rest) => (rest.trim(), true),
            None => (tail.trim(), false),
        };
        let detail_clean = crate::core::transcript::strip_codex_internal_tags(detail_raw);
        let detail_raw = detail_clean.as_str();
        let mut compact = head.trim().to_string();
        if is_sub {
            if !compact.is_empty() {
                compact.push('\n');
            }
            compact.push_str("_来自子会话_");
        }
        if detail_raw.is_empty() {
            return (compact, None);
        }
        if let Some(preview) = first_line_preview(detail_raw, COLLAPSIBLE_PREVIEW_CHARS) {
            if !compact.is_empty() {
                compact.push('\n');
            }
            compact.push_str(&format!(
                "<font color='grey'>摘要：{}</font>",
                escape_feishu_font_text(&preview)
            ));
        }
        return (
            compact,
            Some(build_split_detail("展开最后一轮输出", detail_raw)),
        );
    }

    let trimmed = body_md.trim();
    let char_count = trimmed.chars().count();
    let line_count = trimmed.lines().count();
    if char_count > LONG_NOTICE_FOLD_CHARS || line_count > LONG_NOTICE_FOLD_LINES {
        let compact = first_line_preview(trimmed, COLLAPSIBLE_PREVIEW_CHARS)
            .map(|p| {
                format!(
                    "<font color='grey'>摘要：{}</font>",
                    escape_feishu_font_text(&p)
                )
            })
            .unwrap_or_default();
        return (compact, Some(build_split_detail("展开详细内容", trimmed)));
    }

    (trimmed.to_string(), None)
}

/// Build a compact Card 2.0 test card with a collapsed `collapsible_panel` (`expanded: false`)
/// so `POST /api/feishu/test` exercises the exact same Card 2.0 schema used by session notices.
pub fn build_test_card(text: &str) -> Value {
    let trimmed = text.trim();
    let detail = if trimmed.is_empty() {
        "Starfane 飞书折叠卡片连通性测试成功。\n\n- 通知统一仅发交互卡片，不再重复发送普通长消息\n- 长输出默认收纳在折叠面板内，点击即可原地展开阅读".to_string()
    } else {
        trimmed.to_string()
    };
    let n = Notice {
        key: format!("test-{}", starfane_proto::id::now_ms()),
        kind: NoticeKind::TurnComplete,
        title: "✅ starfane 飞书通知测试（折叠卡片）".into(),
        body_md: format!(
            "**窗口**：starfane-console\n**状态**：连接正常\n\n**最后一轮输出**：\n{detail}\n"
        ),
        pipeline_id: None,
        session_id: None,
        review_id: None,
        actions: Vec::new(),
        binding_form: Vec::new(),
        reply_session: None,
        target_chat_override: None,
    };
    build_card(&n, &mut new_nonce)
}

/// Build a 3-tier Card 2.0 test card for `POST /api/feishu/test` (short inline / medium collapsed /
/// oversized overflow summary) using the active Feishu `overflow_mode` & `web_base_url`.
pub fn build_topic_test_card(text: &str, overflow_mode: OverflowMode, web_base_url: &str) -> Value {
    let trimmed = text.trim();
    let detail = if trimmed.is_empty() {
        "Starfane 飞书话题控制面连通性测试成功。\n\n- 短消息直接内联阅读，无需多点一步\n- 真实窗格会在话题群自动创建独立锚点话题，群内 `@机器人` 即可直接回复对应窗格"
            .to_string()
    } else {
        trimmed.to_string()
    };
    let n = Notice {
        key: format!("test-{}", starfane_proto::id::now_ms()),
        kind: NoticeKind::TurnComplete,
        title: "✅ starfane 飞书通知测试".into(),
        body_md: format!(
            "**用途**：连通性测试（未绑定具体窗格）\n**状态**：连接正常\n\n**最后一轮输出**：\n{detail}\n"
        ),
        pipeline_id: None,
        session_id: None,
        review_id: None,
        actions: Vec::new(),
        binding_form: Vec::new(),
        reply_session: None,
        target_chat_override: None,
    };
    build_topic_delivery_plan(&n, overflow_mode, web_base_url, None, &[], &mut new_nonce)
        .primary_card
}

fn append_notice_meta_and_controls(
    elements: &mut Vec<Value>,
    notice: &Notice,
    extra_buttons: Vec<Value>,
    reply_hint: &str,
    nonce: &mut dyn FnMut() -> String,
) {
    let mut meta = Vec::new();
    if let Some(p) = &notice.pipeline_id {
        meta.push(format!("`{p}`"));
    }
    if let Some(s) = &notice.session_id {
        meta.push(format!("session `{s}`"));
    }
    if !meta.is_empty() {
        elements.push(json!({
            "tag": "markdown",
            "content": format!("<font color='grey'>{}</font>", escape_feishu_font_text(&meta.join(" · ")))
        }));
    }

    let has_form = !notice.binding_form.is_empty();
    if has_form {
        let mut form_elements: Vec<Value> = Vec::new();
        for (stage, current) in &notice.binding_form {
            let options: Vec<Value> = binding_choices(stage, current)
                .iter()
                .map(|c| json!({ "text": plain(c), "value": c }))
                .collect();
            form_elements.push(json!({ "tag": "markdown", "content": format!("**{stage}**") }));
            let mut select = json!({
                "tag": "select_static",
                "name": stage,
                "placeholder": plain(stage),
                "options": options,
                "width": "fill"
            });
            if !current.is_empty() {
                select["initial_option"] = json!(current);
            }
            form_elements.push(select);
        }
        let label = notice
            .actions
            .iter()
            .find(|a| a.op == "confirm_pipeline")
            .map_or("确认绑定", |a| a.label.as_str());
        form_elements.push(json!({
            "tag": "button",
            "name": form_button_name(FORM_CONFIRM_PREFIX, &nonce()),
            "text": plain(label),
            "type": "primary_filled",
            "width": "fill",
            "form_action_type": "submit"
        }));
        elements.push(json!({ "tag": "form", "name": "binding_form", "elements": form_elements }));
    } else if notice.reply_session.is_some() {
        // Card 2.0 top-level `form` with compliant short `name` (`<= 20` chars `[a-zA-Z0-9_]`);
        // target session/pane is resolved in `on_card` via `feishu_session_msgs[action.message_id]`.
        elements.push(json!({
            "tag": "form",
            "name": "reply_form",
            "vertical_spacing": "8px",
            "elements": [
                {
                    "tag": "input",
                    "name": "reply_text",
                    "required": true,
                    "width": "fill",
                    "placeholder": plain("直接输入回复给 Agent...")
                },
                {
                    "tag": "button",
                    "name": form_button_name(FORM_REPLY_PREFIX, &nonce()),
                    "text": plain("发送给 Agent"),
                    "type": "primary_filled",
                    "width": "fill",
                    "form_action_type": "submit"
                }
            ]
        }));
        elements.push(json!({
            "tag": "markdown",
            "content": format!("<font color='grey'>{}</font>", escape_feishu_font_text(reply_hint))
        }));
    }

    let mut columns: Vec<Value> = notice
        .actions
        .iter()
        .filter(|a| !(has_form && a.op == "confirm_pipeline"))
        .map(|a| {
            let value = action_value(&a.op, notice, a.finding_id.as_deref(), &nonce());
            json!({
                "tag": "column",
                "width": "auto",
                "elements": [{
                    "tag": "button",
                    "text": plain(&a.label),
                    "type": button_type(a.style),
                    "behaviors": [{ "type": "callback", "value": value }]
                }]
            })
        })
        .collect();
    for btn in extra_buttons {
        columns.push(json!({
            "tag": "column",
            "width": "auto",
            "elements": [btn]
        }));
    }
    if !columns.is_empty() {
        elements.push(json!({
            "tag": "column_set",
            "flex_mode": "flow",
            "horizontal_spacing": "8px",
            "columns": columns
        }));
    }
}

fn build_continuation_cards(notice: &Notice, chunks: &[String], total_parts: usize) -> Vec<Value> {
    let mut cards = Vec::with_capacity(chunks.len());
    for (idx, chunk) in chunks.iter().enumerate() {
        let part = idx + 2;
        let mut cont_elements = Vec::new();
        let preview = first_line_preview(chunk, COLLAPSIBLE_PREVIEW_CHARS);
        if let Some(ref p) = preview {
            cont_elements.push(json!({
                "tag": "markdown",
                "content": format!("<font color='grey'>续文摘要：{}</font>", escape_feishu_font_text(p))
            }));
        }
        cont_elements.push(build_collapsible_panel(
            &format!("展开续文（第 {part}/{total_parts} 部分）"),
            chunk,
        ));
        if notice.reply_session.is_some() {
            cont_elements.push(json!({
                "tag": "markdown",
                "content": "<font color='grey'>引用回复任意卡片或 @机器人 均可发给 Agent</font>"
            }));
        }
        let card_title = format!("{}（续 {part}/{total_parts}）", notice.title);
        let summary = card_summary_text(&card_title, preview.as_deref());
        cards.push(build_card_2_0(
            &card_title,
            header_template(notice.kind),
            &summary,
            cont_elements,
        ));
    }
    cards
}

fn build_notice_cards_with_mentions(
    notice: &Notice,
    mention_ids: &[String],
    nonce: &mut dyn FnMut() -> String,
) -> Vec<Value> {
    let mut elements: Vec<Value> = Vec::new();
    let (compact_body, split_detail) = split_card_body(&notice.body_md);
    push_card_head_markdown(&mut elements, compact_body, mention_ids);
    let continuation_chunks: Vec<String>;
    let total_parts: usize;
    if let Some(detail) = split_detail {
        total_parts = detail.chunks.len();
        let panel_title = if total_parts == 1 {
            format!("{}（{} 字）", detail.panel_label, detail.char_count)
        } else if detail.was_capped {
            format!(
                "{}（第 1/{total_parts} 部分，已按上限分段）",
                detail.panel_label
            )
        } else {
            format!(
                "{}（第 1/{total_parts} 部分，共 {} 字）",
                detail.panel_label, detail.char_count
            )
        };
        if let Some(first_chunk) = detail.chunks.first() {
            elements.push(build_collapsible_panel(&panel_title, first_chunk));
        }
        continuation_chunks = detail.chunks.into_iter().skip(1).collect();
    } else {
        total_parts = 1;
        continuation_chunks = Vec::new();
    }
    append_notice_meta_and_controls(
        &mut elements,
        notice,
        Vec::new(),
        "引用回复或下方输入发给 Agent",
        nonce,
    );

    let summary_hint = parsed_summary_hint(notice);
    let summary = card_summary_text(&notice.title, summary_hint.as_deref());
    let primary = build_card_2_0(
        &notice.title,
        header_template(notice.kind),
        &summary,
        elements,
    );
    let mut cards = vec![primary];
    cards.extend(build_continuation_cards(
        notice,
        &continuation_chunks,
        total_parts,
    ));
    cards
}

/// Build one or more Card 2.0 interactive cards for a notice (`cards[0]` is primary;
/// `cards[1..]` hold lossless continuation chunks when output exceeds single-card budget).
pub fn build_notice_cards(notice: &Notice, nonce: &mut dyn FnMut() -> String) -> Vec<Value> {
    build_notice_cards_with_mentions(notice, &[], nonce)
}

/// Build the primary Card 2.0 interactive card for a notice.
pub fn build_card(notice: &Notice, nonce: &mut dyn FnMut() -> String) -> Value {
    build_notice_cards(notice, nonce)
        .into_iter()
        .next()
        .expect("build_notice_cards always returns primary card")
}

fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Construct a clickable Web console hash URL (`#/workspace/<sid>`) when configured.
pub fn build_web_session_url(web_base_url: &str, session_id: Option<&SessionId>) -> Option<String> {
    let base = web_base_url.trim().trim_end_matches('/');
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return None;
    }
    match session_id {
        Some(sid) if !sid.as_str().trim().is_empty() => Some(format!(
            "{base}/#/workspace/{}",
            percent_encode_segment(sid.as_str().trim())
        )),
        _ => Some(format!("{base}/#/workspace")),
    }
}

fn open_url_button(label: &str, url: &str) -> Value {
    json!({
        "tag": "button",
        "text": plain(label),
        "type": "default",
        "behaviors": [{
            "type": "open_url",
            "default_url": url,
            "pc_url": url,
            "ios_url": url,
            "android_url": url
        }]
    })
}

fn safe_md_filename(notice: &Notice) -> String {
    let clean: String = notice
        .key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .take(44)
        .collect();
    let stem = clean.trim_matches('-');
    if stem.is_empty() {
        format!("starfane-{}.md", starfane_proto::id::now_ms())
    } else {
        format!("{stem}.md")
    }
}

fn format_full_markdown_doc(notice: &Notice, detail: &str) -> String {
    let mut out = format!("# {}\n\n", notice.title.trim());
    if let Some((head, _)) = notice.body_md.split_once(LAST_OUTPUT_MARKER) {
        let h = head.trim();
        if !h.is_empty() {
            out.push_str(h);
            out.push_str("\n\n---\n\n");
        }
    }
    out.push_str(detail);
    out.push('\n');
    out
}

fn parsed_summary_hint(notice: &Notice) -> Option<String> {
    if let Some((_, tail)) = notice.body_md.split_once(LAST_OUTPUT_MARKER) {
        let raw = tail
            .trim_end()
            .strip_suffix("_来自子会话_")
            .unwrap_or(tail)
            .trim();
        let cleaned = crate::core::transcript::strip_codex_internal_tags(raw);
        if let Some(p) = first_line_preview(&cleaned, COLLAPSIBLE_PREVIEW_CHARS) {
            return Some(p);
        }
    }
    first_line_preview(&notice.body_md, COLLAPSIBLE_PREVIEW_CHARS).or_else(|| {
        Some(truncate_chars(
            notice.title.trim(),
            COLLAPSIBLE_PREVIEW_CHARS,
        ))
    })
}

/// Build the per-pane topic root anchor Card 2.0 and its deduplication signature.
/// Returns `(card_json, anchor_sig)` so identical state/summary updates skip unnecessary `patch`.
pub fn build_pane_anchor_card(
    target: &crate::notice::SessionReplyTarget,
    kind: NoticeKind,
    summary_hint: Option<&str>,
    web_base_url: &str,
) -> (Value, String) {
    let host_label = target
        .host_display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
        .or_else(|| {
            target
                .host_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
        })
        .unwrap_or("local");
    let place = format_session_place(target);
    let title = if host_label == "local" {
        format!("🖥 {place}")
    } else {
        format!("🖥 {host_label} · {place}")
    };
    let state_text = target.state_label.as_deref().unwrap_or(match kind {
        NoticeKind::Blocked => "等待处理",
        NoticeKind::Error => "出错",
        _ => "回合结束",
    });
    let pane_desc = target
        .tmux_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| target.pane_id.as_ref().map(|p| p.as_str()))
        .unwrap_or(target.session_id.as_str());
    let model_suffix = target
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|m| format!(" (`{m}`)"))
        .unwrap_or_default();
    let template = match kind {
        NoticeKind::Blocked | NoticeKind::Error => header_template(kind),
        _ if state_text.contains("运行") => "blue",
        _ => "turquoise",
    };

    let mut lines = vec![
        format!("**主机**：{host_label} · **窗格**：`{pane_desc}`"),
        format!(
            "**状态**：{state_text} · **Agent**：{}{model_suffix}",
            target.agent
        ),
    ];
    if let Some(cwd) = target
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("**目录**：`{cwd}`"));
    }
    let clean_hint = summary_hint.map(str::trim).filter(|s| !s.is_empty());
    if let Some(h) = clean_hint {
        lines.push(format!(
            "**最新动态**：{}",
            escape_feishu_font_text(&truncate_chars(h, COLLAPSIBLE_PREVIEW_CHARS))
        ));
    }

    let mut elements = vec![
        json!({ "tag": "markdown", "content": lines.join("\n") }),
        json!({
            "tag": "markdown",
            "content": "<font color='grey'>📌 本话题绑定此窗格：话题内 `@机器人` 或在卡片输入框回复直达 Agent；`/clear` 或重启后继续复用本话题</font>"
        }),
    ];
    let web_url = build_web_session_url(web_base_url, Some(&target.session_id));
    if let Some(ref u) = web_url {
        elements.push(json!({
            "tag": "column_set",
            "flex_mode": "flow",
            "horizontal_spacing": "8px",
            "columns": [{
                "tag": "column",
                "width": "auto",
                "elements": [open_url_button("🌐 Web 控制台", u)]
            }]
        }));
    }

    let summary = card_summary_text(&title, clean_hint.or(Some(state_text)));
    let card = build_card_2_0(&title, template, &summary, elements);
    let sig = format!(
        "{title}|{template}|{state_text}|{model_suffix}|{}|{}|{}",
        target.cwd.as_deref().unwrap_or(""),
        clean_hint.unwrap_or(""),
        web_url.as_deref().unwrap_or("")
    );
    (card, sig)
}

#[derive(Debug, Clone)]
struct PagedOutputEntry {
    title: String,
    panel_label: &'static str,
    char_count: usize,
    chunks: Vec<String>,
    web_url: Option<String>,
    reply_session: Option<crate::notice::SessionReplyTarget>,
    kind: NoticeKind,
}

#[derive(Debug)]
struct TopicDeliveryPlan {
    primary_card: Value,
    continuation_cards: Vec<Value>,
    paged_entry: Option<(String, PagedOutputEntry)>,
    attachment_md: Option<(String, String)>,
    doc_request: Option<(String, String)>,
}

fn build_expand_page_button(
    notice: &Notice,
    page_id: &str,
    next_page: usize,
    total_pages: usize,
    nonce: &mut dyn FnMut() -> String,
) -> Value {
    let value = json!({
        "starfane": 1,
        "op": "expand_page",
        "session_id": notice.reply_session.as_ref().map(|r| r.session_id.as_str()),
        "pane_id": notice.reply_session.as_ref().and_then(|r| r.pane_id.as_ref()).map(|p| p.as_str()),
        "page_id": page_id,
        "page": next_page,
        "nonce": nonce(),
    });
    json!({
        "tag": "button",
        "text": plain(&format!("📄 展开第 {next_page}/{total_pages} 页")),
        "type": "primary_filled",
        "behaviors": [{ "type": "callback", "value": value }]
    })
}

fn build_topic_delivery_plan(
    notice: &Notice,
    overflow_mode: OverflowMode,
    web_base_url: &str,
    doc_url: Option<&str>,
    mention_ids: &[String],
    nonce: &mut dyn FnMut() -> String,
) -> TopicDeliveryPlan {
    let mut elements: Vec<Value> = Vec::new();
    let mut continuation_cards = Vec::new();
    let mut paged_entry = None;
    let mut attachment_md = None;
    let mut doc_request = None;
    let mut extra_buttons = Vec::new();

    let (compact_head, has_last_output, detail_opt) =
        if let Some((head, tail)) = notice.body_md.split_once(LAST_OUTPUT_MARKER) {
            let (raw, is_sub) = match tail.trim_end().strip_suffix("_来自子会话_") {
                Some(rest) => (rest.trim(), true),
                None => (tail.trim(), false),
            };
            let cleaned = crate::core::transcript::strip_codex_internal_tags(raw);
            let mut compact = head.trim().to_string();
            if is_sub {
                if !compact.is_empty() {
                    compact.push('\n');
                }
                compact.push_str("_来自子会话_");
            }
            (
                compact,
                true,
                (!cleaned.trim().is_empty()).then(|| cleaned.trim().to_string()),
            )
        } else {
            let trimmed = notice.body_md.trim();
            (
                String::new(),
                false,
                (!trimmed.is_empty()).then(|| trimmed.to_string()),
            )
        };

    push_card_head_markdown(&mut elements, compact_head, mention_ids);

    if let Some(detail) = detail_opt {
        let char_count = detail.chars().count();
        let line_count = detail.lines().count();
        let panel_label = if has_last_output {
            "展开最后一轮输出"
        } else {
            "展开详细内容"
        };

        // Tier 1: Short output renders inline directly inside the card (zero clicks to read).
        if char_count <= SHORT_OUTPUT_INLINE_CHARS
            && line_count <= SHORT_OUTPUT_INLINE_LINES
            && detail.len() <= MAX_MD_ELEMENT_BYTES
        {
            let content = if has_last_output {
                format!("**最后一轮输出**：\n{detail}")
            } else {
                detail
            };
            elements.push(json!({ "tag": "markdown", "content": content }));
        } else {
            let mut chunks = split_markdown_chunks(&detail, MAX_CARD_BODY_BYTES);
            if chunks.is_empty() {
                chunks.push(detail.clone());
            }
            let total_parts = chunks.len();
            if let Some(preview) = first_line_preview(&detail, COLLAPSIBLE_PREVIEW_CHARS) {
                elements.push(json!({
                    "tag": "markdown",
                    "content": format!("<font color='grey'>摘要：{}</font>", escape_feishu_font_text(&preview))
                }));
            }

            let is_oversized = total_parts > 1 || char_count > MEDIUM_OUTPUT_FOLD_CHARS;
            if !is_oversized {
                // Tier 2: Medium output -> single collapsed panel.
                elements.push(build_collapsible_panel(
                    &format!("{panel_label}（{char_count} 字）"),
                    &chunks[0],
                ));
            } else {
                // Tier 3: Oversized -> configurable `OverflowMode`.
                let sid_opt = notice
                    .session_id
                    .as_ref()
                    .or_else(|| notice.reply_session.as_ref().map(|r| &r.session_id));
                let web_url = build_web_session_url(web_base_url, sid_opt);
                let panel_title = if total_parts > 1 {
                    format!("{panel_label}（第 1/{total_parts} 页，共 {char_count} 字）")
                } else {
                    format!("{panel_label}（共 {char_count} 字）")
                };

                match overflow_mode {
                    OverflowMode::Web => {
                        elements.push(build_collapsible_panel(&panel_title, &chunks[0]));
                        if total_parts > 1 {
                            let page_id = nonce();
                            extra_buttons.push(build_expand_page_button(
                                notice,
                                &page_id,
                                2,
                                total_parts,
                                nonce,
                            ));
                            paged_entry = Some((
                                page_id,
                                PagedOutputEntry {
                                    title: notice.title.clone(),
                                    panel_label,
                                    char_count,
                                    chunks,
                                    web_url: web_url.clone(),
                                    reply_session: notice.reply_session.clone(),
                                    kind: notice.kind,
                                },
                            ));
                        }
                        if let Some(u) = web_url {
                            extra_buttons.push(open_url_button("🌐 Web 控制台查看全文", &u));
                        }
                    }
                    OverflowMode::Doc => {
                        elements.push(build_collapsible_panel(&panel_title, &chunks[0]));
                        if let Some(url) = doc_url {
                            elements.push(json!({
                                "tag": "markdown",
                                "content": format!("<font color='grey'>📝 已同步生成飞书云文档全文（共 {char_count} 字）</font>")
                            }));
                            extra_buttons.push(open_url_button("📝 打开飞书云文档全文", url));
                            if let Some(u) = web_url {
                                extra_buttons.push(open_url_button("🌐 Web 控制台", &u));
                            }
                        } else {
                            doc_request = Some((
                                truncate_chars(notice.title.trim(), 70),
                                format_full_markdown_doc(notice, &detail),
                            ));
                            if let Some(u) = web_url {
                                extra_buttons.push(open_url_button("🌐 Web 控制台", &u));
                            }
                        }
                    }
                    OverflowMode::Attachment => {
                        elements.push(build_collapsible_panel(&panel_title, &chunks[0]));
                        elements.push(json!({
                            "tag": "markdown",
                            "content": format!("<font color='grey'>📎 完整输出已作为 .md 附件发送至当前会话（共 {char_count} 字）</font>")
                        }));
                        if let Some(u) = web_url {
                            extra_buttons.push(open_url_button("🌐 Web 控制台", &u));
                        }
                        attachment_md = Some((
                            safe_md_filename(notice),
                            format_full_markdown_doc(notice, &detail),
                        ));
                    }
                    OverflowMode::Cards => {
                        let split = build_split_detail(panel_label, &detail);
                        let cap_total = split.chunks.len();
                        let title = if cap_total == 1 {
                            format!("{}（{} 字）", split.panel_label, split.char_count)
                        } else if split.was_capped {
                            format!(
                                "{}（第 1/{cap_total} 部分，已按上限分段）",
                                split.panel_label
                            )
                        } else {
                            format!(
                                "{}（第 1/{cap_total} 部分，共 {} 字）",
                                split.panel_label, split.char_count
                            )
                        };
                        if let Some(first) = split.chunks.first() {
                            elements.push(build_collapsible_panel(&title, first));
                        }
                        let rest: Vec<String> = split.chunks.into_iter().skip(1).collect();
                        continuation_cards = build_continuation_cards(notice, &rest, cap_total);
                    }
                }
            }
        }
    }

    append_notice_meta_and_controls(
        &mut elements,
        notice,
        extra_buttons,
        "话题内 @机器人、引用回复或下方输入发给 Agent",
        nonce,
    );
    let summary_hint = parsed_summary_hint(notice);
    let summary = card_summary_text(&notice.title, summary_hint.as_deref());
    let primary_card = build_card_2_0(
        &notice.title,
        header_template(notice.kind),
        &summary,
        elements,
    );
    TopicDeliveryPlan {
        primary_card,
        continuation_cards,
        paged_entry,
        attachment_md,
        doc_request,
    }
}

fn build_paged_output_card(
    entry: &PagedOutputEntry,
    page_id: &str,
    page_num: usize,
    nonce: &mut dyn FnMut() -> String,
) -> Option<Value> {
    let total = entry.chunks.len();
    let idx = page_num.checked_sub(1)?;
    let chunk = entry.chunks.get(idx)?;
    let mut elements = Vec::new();
    let preview = first_line_preview(chunk, COLLAPSIBLE_PREVIEW_CHARS);
    if let Some(ref p) = preview {
        elements.push(json!({
            "tag": "markdown",
            "content": format!("<font color='grey'>本页摘要：{}</font>", escape_feishu_font_text(p))
        }));
    }
    let mut panel = build_collapsible_panel(
        &format!(
            "{}（第 {page_num}/{total} 页，共 {} 字）",
            entry.panel_label, entry.char_count
        ),
        chunk,
    );
    panel["expanded"] = json!(true);
    elements.push(panel);

    let mut cols = Vec::new();
    if page_num < total {
        let next_page = page_num + 1;
        let value = json!({
            "starfane": 1,
            "op": "expand_page",
            "session_id": entry.reply_session.as_ref().map(|r| r.session_id.as_str()),
            "pane_id": entry.reply_session.as_ref().and_then(|r| r.pane_id.as_ref()).map(|p| p.as_str()),
            "page_id": page_id,
            "page": next_page,
            "nonce": nonce(),
        });
        cols.push(json!({
            "tag": "column",
            "width": "auto",
            "elements": [{
                "tag": "button",
                "text": plain(&format!("📄 展开第 {next_page}/{total} 页")),
                "type": "primary_filled",
                "behaviors": [{ "type": "callback", "value": value }]
            }]
        }));
    }
    if let Some(ref u) = entry.web_url {
        cols.push(json!({
            "tag": "column",
            "width": "auto",
            "elements": [open_url_button("🌐 Web 控制台查看全文", u)]
        }));
    }
    if !cols.is_empty() {
        elements.push(json!({
            "tag": "column_set",
            "flex_mode": "flow",
            "horizontal_spacing": "8px",
            "columns": cols
        }));
    }
    let page_title = format!("{}（第 {page_num}/{total} 页）", entry.title);
    let summary = card_summary_text(&page_title, preview.as_deref());
    Some(build_card_2_0(
        &page_title,
        header_template(entry.kind),
        &summary,
        elements,
    ))
}

// ---------------------------------------------------------------------------
// Event extraction
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    pub key: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundMessage {
    pub event_id: Option<String>,
    pub message_id: String,
    pub chat_id: String,
    pub p2p: bool,
    pub sender_open_id: String,
    pub sender_type: Option<String>,
    pub message_type: String,
    /// Text with mention placeholders removed (not yet sanitized).
    pub text: String,
    pub root_id: Option<String>,
    pub parent_id: Option<String>,
    pub thread_id: Option<String>,
    /// `None` when the event carries no mention info.
    pub mentioned: Option<bool>,
}

fn str_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for p in path {
        cur = cur.get(p)?;
    }
    cur.as_str().filter(|s| !s.is_empty())
}

fn owned(v: Option<&str>) -> Option<String> {
    v.map(str::to_string)
}

/// Extract readable text from Feishu `text` JSON (`{"text": "..."}`) or `post` rich-text JSON.
fn extract_post_node(node: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(title) = node
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(title.to_string());
    }
    if let Some(paragraphs) = node.get("content").and_then(Value::as_array) {
        for para in paragraphs {
            let Some(elems) = para.as_array() else {
                continue;
            };
            let mut line = String::new();
            for el in elems {
                let tag = el.get("tag").and_then(Value::as_str).unwrap_or("");
                match tag {
                    "text" | "a" => {
                        if let Some(t) = el.get("text").and_then(Value::as_str) {
                            line.push_str(t);
                        }
                    }
                    "at" => {
                        if let Some(n) = el.get("user_name").and_then(Value::as_str) {
                            line.push('@');
                            line.push_str(n);
                        }
                    }
                    _ => {}
                }
            }
            if !line.trim().is_empty() {
                parts.push(line.trim().to_string());
            }
        }
    }
    parts.join("\n")
}

/// Message content: plain text, `text` JSON payload, or `post` rich-text JSON payload.
fn content_text(raw: &str) -> String {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(m)) => {
            if let Some(t) = m.get("text").and_then(Value::as_str) {
                return t.to_string();
            }
            let direct = extract_post_node(&Value::Object(m.clone()));
            if !direct.is_empty() {
                return direct;
            }
            for v in m.values() {
                if v.is_object() {
                    let sub = extract_post_node(v);
                    if !sub.is_empty() {
                        return sub;
                    }
                }
            }
            raw.to_string()
        }
        _ => raw.to_string(),
    }
}

fn parse_mentions(v: Option<&Value>) -> Option<Vec<Mention>> {
    let arr = v?.as_array()?;
    Some(
        arr.iter()
            .map(|m| Mention {
                key: m
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                name: m
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            })
            .collect(),
    )
}

/// Remove mention placeholders (`@_user_1`) / `@name` and leading `@…` tokens.
pub fn strip_mentions(text: &str, mentions: &[Mention]) -> String {
    let mut t = text.to_string();
    for m in mentions {
        if !m.key.is_empty() {
            t = t.replace(&m.key, " ");
        }
        if !m.name.is_empty() {
            t = t.replace(&format!("@{}", m.name), " ");
        }
    }
    let mut rest = t.trim();
    while rest.starts_with('@') {
        rest = split_token(rest).1;
    }
    rest.to_string()
}

/// Extract an `im.message.receive_v1` event. Accepts lark-cli's flattened
/// output and the raw Open Platform envelope (`{header, event:{message,sender}}`).
pub fn extract_message(v: &Value) -> Option<InboundMessage> {
    let raw_msg = v.get("event").and_then(|e| e.get("message"));
    let (msg, event_id, sender_open_id, sender_type, parent_id) = match raw_msg {
        Some(m) => (
            m,
            owned(str_at(v, &["header", "event_id"])),
            str_at(v, &["event", "sender", "sender_id", "open_id"]),
            owned(str_at(v, &["event", "sender", "sender_type"])),
            owned(str_at(m, &["parent_id"])),
        ),
        None => (
            v,
            owned(str_at(v, &["event_id"])),
            str_at(v, &["sender_id"]).or_else(|| str_at(v, &["sender_id", "open_id"])),
            owned(str_at(v, &["sender_type"])),
            owned(str_at(v, &["reply_to"]).or_else(|| str_at(v, &["parent_id"]))),
        ),
    };
    let message_id = str_at(msg, &["message_id"]).or_else(|| str_at(msg, &["id"]))?;
    let chat_id = str_at(msg, &["chat_id"]).unwrap_or("");
    let mentions = parse_mentions(msg.get("mentions"));
    let text = content_text(str_at(msg, &["content"]).unwrap_or(""));
    let text = strip_mentions(&text, mentions.as_deref().unwrap_or(&[]));
    Some(InboundMessage {
        event_id,
        message_id: message_id.to_string(),
        chat_id: chat_id.to_string(),
        p2p: str_at(msg, &["chat_type"]) == Some("p2p"),
        sender_open_id: sender_open_id.unwrap_or("").to_string(),
        sender_type,
        message_type: str_at(msg, &["message_type"]).unwrap_or("text").to_string(),
        text,
        root_id: owned(str_at(msg, &["root_id"])),
        parent_id,
        thread_id: owned(str_at(msg, &["thread_id"]).or_else(|| str_at(v, &["thread_id"]))),
        mentioned: mentions.map(|m| !m.is_empty()),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionValue {
    pub starfane: u32,
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
    #[serde(default)]
    pub nonce: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardAction {
    pub event_id: Option<String>,
    pub operator_open_id: String,
    pub chat_id: Option<String>,
    pub message_id: Option<String>,
    pub action_name: Option<String>,
    pub action_tag: Option<String>,
    pub input_value: Option<String>,
    /// Parsed starfane action value (`None` if absent or not a starfane value).
    pub value: Option<ActionValue>,
    pub form_value: BTreeMap<String, String>,
}

/// JSON that may arrive either as an object or as a JSON-encoded string.
fn json_or_string(v: Option<&Value>) -> Option<Value> {
    match v? {
        Value::String(s) if s.trim().is_empty() => None,
        Value::String(s) => serde_json::from_str(s).ok(),
        Value::Null => None,
        other => Some(other.clone()),
    }
}

fn form_map(v: Option<Value>) -> BTreeMap<String, String> {
    let Some(Value::Object(m)) = v else {
        return BTreeMap::new();
    };
    m.into_iter()
        .map(|(k, v)| {
            let s = match v {
                Value::String(s) => s,
                other => other.to_string(),
            };
            (k, s)
        })
        .collect()
}

/// Extract a `card.action.trigger` event (flattened lark-cli output or raw envelope).
pub fn extract_card_action(v: &Value) -> Option<CardAction> {
    let raw = v.get("event").filter(|e| e.get("action").is_some());
    let action = match raw {
        Some(e) => CardAction {
            event_id: owned(str_at(v, &["header", "event_id"])),
            operator_open_id: str_at(e, &["operator", "open_id"])
                .unwrap_or("")
                .to_string(),
            chat_id: owned(str_at(e, &["context", "open_chat_id"])),
            message_id: owned(str_at(e, &["context", "open_message_id"])),
            action_name: owned(str_at(e, &["action", "name"])),
            action_tag: owned(str_at(e, &["action", "tag"])),
            input_value: owned(str_at(e, &["action", "input_value"])),
            value: json_or_string(e.get("action").and_then(|a| a.get("value")))
                .and_then(|x| serde_json::from_value::<ActionValue>(x).ok()),
            form_value: form_map(json_or_string(
                e.get("action").and_then(|a| a.get("form_value")),
            )),
        },
        None => CardAction {
            event_id: owned(str_at(v, &["event_id"])),
            operator_open_id: str_at(v, &["operator_id"]).unwrap_or("").to_string(),
            chat_id: owned(str_at(v, &["chat_id"])),
            message_id: owned(str_at(v, &["message_id"])),
            action_name: owned(str_at(v, &["action_name"])),
            action_tag: owned(str_at(v, &["action_tag"])),
            input_value: owned(str_at(v, &["input_value"])),
            value: json_or_string(v.get("action_value"))
                .and_then(|x| serde_json::from_value::<ActionValue>(x).ok()),
            form_value: form_map(json_or_string(v.get("form_value"))),
        },
    };
    if action.operator_open_id.is_empty() && action.value.is_none() && action.action_name.is_none()
    {
        return None;
    }
    Some(action)
}

/// The effective starfane action: the callback value, or a form submit button whose
/// name encodes `bc_<nonce>` / `bc_<nonce>_<pipeline_id>` or `rs_<nonce>` / `rs_<nonce>_<session_id>`.
pub fn resolve_card_value(action: &CardAction) -> Option<ActionValue> {
    if let Some(v) = &action.value {
        return (v.starfane == 1).then(|| v.clone());
    }
    let name = action.action_name.as_deref()?;
    if let Some(rest) = name.strip_prefix(FORM_CONFIRM_PREFIX) {
        let (nonce, pid) = rest.split_once('_').unwrap_or((rest, ""));
        return Some(ActionValue {
            starfane: 1,
            op: "confirm_pipeline".into(),
            pipeline_id: (!pid.is_empty()).then(|| pid.to_string()),
            review_id: None,
            finding_id: None,
            session_id: None,
            pane_id: None,
            page_id: None,
            page: None,
            nonce: nonce.to_string(),
        });
    }
    if let Some(rest) = name.strip_prefix(FORM_REPLY_PREFIX) {
        let (nonce, sid) = rest.split_once('_').unwrap_or((rest, ""));
        return Some(ActionValue {
            starfane: 1,
            op: "reply_session".into(),
            pipeline_id: None,
            review_id: None,
            finding_id: None,
            session_id: (!sid.is_empty()).then(|| sid.to_string()),
            pane_id: None,
            page_id: None,
            page: None,
            nonce: nonce.to_string(),
        });
    }
    None
}

/// `{stage: shorthand}` form values → overrides (non-stage keys are ignored).
pub fn parse_overrides(
    form: &BTreeMap<String, String>,
) -> Result<BTreeMap<StageKind, StageBinding>, String> {
    let mut out = BTreeMap::new();
    for (key, value) in form {
        let Some(stage) = StageKind::parse(key) else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        let binding = StageBinding::from_shorthand(value).map_err(|e| format!("{key}: {e}"))?;
        out.insert(stage, binding);
    }
    Ok(out)
}

/// Keep only overrides that differ from the pipeline's current bindings, so an
/// untouched select never clobbers fields the shorthand cannot express.
pub fn retain_changed(overrides: &mut BTreeMap<StageKind, StageBinding>, spec: &PipelineSpec) {
    overrides.retain(|stage, b| {
        spec.stages
            .iter()
            .find(|s| s.id == *stage)
            .is_none_or(|s| s.binding.to_shorthand() != b.to_shorthand())
    });
}

/// Map a card op onto a daemon command (contracts §7.4).
pub fn card_op_command(
    value: &ActionValue,
    pipeline_id: Option<PipelineId>,
    form_value: &BTreeMap<String, String>,
    operator: &str,
) -> Result<DaemonCommand, String> {
    let need_pid = || {
        pipeline_id
            .clone()
            .ok_or_else(|| format!("{}：缺少 pipeline_id", value.op))
    };
    let action = |a: PipelineAction| -> Result<DaemonCommand, String> {
        Ok(DaemonCommand::PipelineAction {
            pipeline_id: need_pid()?,
            action: a,
        })
    };
    let feedback = |label: FeedbackLabel| -> Result<DaemonCommand, String> {
        let review_id = value
            .review_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or("反馈缺少 review_id")?;
        let finding_id = value
            .finding_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or("反馈缺少 finding_id")?;
        Ok(DaemonCommand::ReviewFeedback {
            review_id: ReviewId::new(review_id),
            finding_id: FindingId::new(finding_id),
            label,
            note: None,
            by: operator.to_string(),
        })
    };
    match value.op.as_str() {
        "confirm_pipeline" => {
            let overrides = parse_overrides(form_value)?;
            Ok(DaemonCommand::ConfirmPipeline {
                pipeline_id: need_pid()?,
                overrides: (!overrides.is_empty()).then_some(overrides),
            })
        }
        "cancel_pipeline" => action(PipelineAction::Cancel),
        "approve_plan" => action(PipelineAction::ApprovePlan),
        "request_changes" => {
            let note = form_value
                .get("note")
                .map(|n| sanitize_text(n))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "飞书卡片：请修改计划".to_string());
            action(PipelineAction::RequestChanges { note })
        }
        "continue_deep" => action(PipelineAction::ContinueDeep),
        "stop_deep" => action(PipelineAction::StopDeep),
        "adopt_mitigation" => action(PipelineAction::AdoptMitigation),
        "feedback_valid" => feedback(FeedbackLabel::Valid),
        "feedback_fp" => feedback(FeedbackLabel::FalsePositive),
        "feedback_wontfix" => feedback(FeedbackLabel::Wontfix),
        "reply_session" => {
            let reply_text = form_value
                .get("reply_text")
                .map(|s| sanitize_text(s))
                .filter(|s| !s.is_empty())
                .ok_or("回复内容为空")?;
            let target = if let Some(sid) = value
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                DispatchTarget::Session {
                    id: SessionId::new(sid),
                }
            } else if let Some(pid) = value
                .pane_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                DispatchTarget::Pane {
                    id: PaneId::new(pid),
                }
            } else {
                return Err("reply_session：缺少目标会话".into());
            };
            Ok(DaemonCommand::Dispatch {
                target,
                text: reply_text,
                attachments: Vec::new(),
                allow: Vec::new(),
                interactive: true,
            })
        }
        other => Err(format!("未知卡片操作 `{other}`")),
    }
}

/// Operator / chat allow-list check. `chat_id = None` (card callbacks without
/// context) skips the chat check; the configured notice chat counts as allowed.
pub fn authorize(
    cfg: &FeishuConfig,
    open_id: &str,
    chat_id: Option<&str>,
    p2p: bool,
) -> Result<(), String> {
    if open_id.is_empty() || !cfg.allow_open_ids.iter().any(|a| a == open_id) {
        return Err(format!("operator `{open_id}` not in allow_open_ids"));
    }
    if p2p {
        return Ok(());
    }
    match chat_id {
        None => Ok(()),
        Some("") => Err("missing chat_id".into()),
        Some(c) if cfg.allow_chat_ids.iter().any(|a| a == c) || cfg.chat_id == c => Ok(()),
        Some(c) => Err(format!("chat `{c}` not in allow_chat_ids")),
    }
}

/// Bounded "seen" set for nonces and message ids.
#[derive(Debug)]
pub struct Dedupe {
    cap: usize,
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl Dedupe {
    pub fn new(cap: usize) -> Self {
        Dedupe {
            cap: cap.max(1),
            set: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    /// `true` if `key` was not seen before (and is now remembered).
    pub fn insert(&mut self, key: String) -> bool {
        if self.set.contains(&key) {
            return false;
        }
        self.set.insert(key.clone());
        self.order.push_back(key);
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

/// Find the message id in lark-cli JSON stdout.
pub fn extract_message_id(stdout: &str) -> Option<String> {
    fn find(v: &Value) -> Option<String> {
        match v {
            Value::Object(m) => {
                if let Some(Value::String(s)) = m.get("message_id") {
                    if !s.is_empty() {
                        return Some(s.clone());
                    }
                }
                m.values().find_map(find)
            }
            Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
        return find(&v);
    }
    stdout
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .find_map(|v| find(&v))
}

/// Find the created Feishu doc URL (`data.document.url` / `document.url` / `url`) in `lark-cli docs +create` JSON stdout.
pub fn extract_doc_url(stdout: &str) -> Option<String> {
    fn check_ok(v: &Value) -> bool {
        v.get("ok").and_then(Value::as_bool) != Some(false)
    }
    fn find_url(v: &Value) -> Option<String> {
        if let Some(u) = v
            .get("data")
            .and_then(|d| d.get("document"))
            .and_then(|doc| doc.get("url"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return Some(u.trim().to_string());
        }
        if let Some(u) = v
            .get("document")
            .and_then(|doc| doc.get("url"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return Some(u.trim().to_string());
        }
        v.get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().to_string())
    }
    if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
        if !check_ok(&v) {
            return None;
        }
        return find_url(&v);
    }
    stdout
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .filter(check_ok)
        .find_map(|v| find_url(&v))
}

/// Stage a thread reply should go to: the active one, else the next pending.
pub fn current_stage(spec: &PipelineSpec) -> Option<StageKind> {
    let active = [
        StageStatus::Running,
        StageStatus::AwaitingHuman,
        StageStatus::Blocked,
    ];
    spec.stages
        .iter()
        .find(|s| active.contains(&s.status))
        .or_else(|| {
            spec.stages
                .iter()
                .find(|s| s.status == StageStatus::Pending)
        })
        .or_else(|| spec.stages.last())
        .map(|s| s.id)
}

fn is_finished(status: PipelineStatus) -> bool {
    matches!(
        status,
        PipelineStatus::Done | PipelineStatus::Cancelled | PipelineStatus::Failed
    )
}

pub fn format_pipeline(spec: &PipelineSpec) -> String {
    let mut out = format!(
        "**`{}`** {} · {}\n目标：{}\n项目：`{}`",
        spec.id,
        spec.playbook.as_str(),
        snake(&spec.status),
        truncate_chars(&spec.goal, 200),
        spec.project.root
    );
    for s in &spec.stages {
        out.push_str(&format!(
            "\n- {} · {} · `{}`",
            s.id,
            snake(&s.status),
            s.binding.to_shorthand()
        ));
        if let Some(sid) = &s.session_id {
            out.push_str(&format!(" · session `{sid}`"));
        }
        if s.round > 0 {
            out.push_str(&format!(" · round {}", s.round));
        }
    }
    out
}

pub fn format_state(snap: &StateSnapshot) -> String {
    let active: Vec<&PipelineSpec> = snap
        .pipelines
        .iter()
        .filter(|p| !is_finished(p.status))
        .collect();
    let mut out = format!("**Pipelines**（进行中 {}）", active.len());
    for p in &active {
        let stage = current_stage(p).map_or("-", StageKind::as_str);
        out.push_str(&format!(
            "\n- `{}` {} · {} · {} — {}",
            p.id,
            p.playbook.as_str(),
            snake(&p.status),
            stage,
            truncate_chars(&p.goal, GOAL_PREVIEW_CHARS)
        ));
    }
    let mut by_state: BTreeMap<String, usize> = BTreeMap::new();
    for s in snap.sessions.iter().filter(|s| !s.is_subagent) {
        *by_state.entry(snake(&s.state)).or_default() += 1;
    }
    let total: usize = by_state.values().sum();
    let breakdown = by_state
        .iter()
        .map(|(k, n)| format!("{k} {n}"))
        .collect::<Vec<_>>()
        .join(" · ");
    out.push_str(&format!("\n**Sessions** {total}：{breakdown}"));
    if !snap.attention.is_empty() {
        out.push_str(&format!("\n**待处理** {}", snap.attention.len()));
        for a in &snap.attention {
            out.push_str(&format!(
                "\n- [{}] {}",
                a.kind,
                truncate_chars(&a.title, 80)
            ));
        }
    }
    out
}

fn binding_summary(bindings: &BTreeMap<StageKind, StageBinding>) -> String {
    bindings
        .iter()
        .map(|(k, b)| format!("{k}=`{}`", b.to_shorthand()))
        .collect::<Vec<_>>()
        .join(" · ")
}

// ===========================================================================
// lark-cli wrapper
// ===========================================================================

/// Thin async wrapper over the `lark-cli` binary.
#[derive(Debug, Clone)]
pub struct LarkCli {
    bin: String,
    chat_id: String,
    overflow_mode: OverflowMode,
    web_base_url: String,
}

fn is_transient_cli_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("eof")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("timed out")
        || lower.contains("timeout")
}

fn is_missing_root_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("withdrawn")
        || lower.contains("recalled")
        || lower.contains("deleted")
        || lower.contains("not found")
        || lower.contains("not exist")
        || lower.contains("230002")
        || lower.contains("231003")
}

impl LarkCli {
    pub fn new(cfg: &FeishuConfig) -> Self {
        let bin = cfg.lark_cli.trim();
        LarkCli {
            bin: if bin.is_empty() {
                "lark-cli".into()
            } else {
                bin.to_string()
            },
            chat_id: cfg.chat_id.trim().to_string(),
            overflow_mode: cfg.overflow_mode,
            web_base_url: cfg.web_base_url.trim().to_string(),
        }
    }

    async fn exec_once_with(
        &self,
        args: &[String],
        stdin_bytes: Option<&[u8]>,
        cwd: Option<&Path>,
    ) -> Result<String, String> {
        let verb = args.get(1).map_or("", String::as_str);
        let mut cmd = Command::new(&self.bin);
        cmd.args(args)
            .stdin(if stdin_bytes.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let output = if let Some(bytes) = stdin_bytes {
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("failed to run {} {verb}: {e}", self.bin))?;
            if let Some(mut stdin) = child.stdin.take() {
                if let Err(e) = stdin.write_all(bytes).await {
                    return Err(format!(
                        "failed to write stdin for {} {verb}: {e}",
                        self.bin
                    ));
                }
                let _ = stdin.shutdown().await;
            }
            match tokio::time::timeout(LARK_CMD_TIMEOUT, child.wait_with_output()).await {
                Ok(Ok(o)) => o,
                Ok(Err(e)) => return Err(format!("failed to run {} {verb}: {e}", self.bin)),
                Err(_) => {
                    return Err(format!(
                        "{} {verb} timed out after {LARK_CMD_TIMEOUT:?}",
                        self.bin
                    ))
                }
            }
        } else {
            match tokio::time::timeout(LARK_CMD_TIMEOUT, cmd.output()).await {
                Ok(Ok(o)) => o,
                Ok(Err(e)) => return Err(format!("failed to run {} {verb}: {e}", self.bin)),
                Err(_) => {
                    return Err(format!(
                        "{} {verb} timed out after {LARK_CMD_TIMEOUT:?}",
                        self.bin
                    ))
                }
            }
        };
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let tail: String = stderr
                .chars()
                .rev()
                .take(STDERR_TAIL_CHARS)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            return Err(format!(
                "{} {verb} exited with {}: {} {}",
                self.bin,
                output.status,
                tail.trim(),
                truncate_bytes(stdout.trim(), STDERR_TAIL_CHARS)
            ));
        }
        Ok(stdout)
    }

    async fn exec_with(
        &self,
        args: &[String],
        stdin_bytes: Option<&[u8]>,
        cwd: Option<&Path>,
    ) -> Result<String, String> {
        match self.exec_once_with(args, stdin_bytes, cwd).await {
            Ok(out) => Ok(out),
            Err(first) if is_transient_cli_error(&first) => {
                tokio::time::sleep(Duration::from_millis(300)).await;
                self.exec_once_with(args, stdin_bytes, cwd).await
            }
            Err(e) => Err(e),
        }
    }

    /// Run `lark-cli <args>` and return stdout; retries once after 300ms on transient transport errors.
    async fn exec(&self, args: &[String]) -> Result<String, String> {
        self.exec_with(args, None, None).await
    }

    async fn exec_for_id(&self, args: Vec<String>) -> Result<String, String> {
        let stdout = self.exec(&args).await?;
        extract_message_id(&stdout).ok_or_else(|| {
            format!(
                "no message_id in lark-cli output: {}",
                truncate_bytes(stdout.trim(), 200)
            )
        })
    }

    fn base(verb: &str) -> Vec<String> {
        vec!["im".into(), verb.into(), "--as".into(), "bot".into()]
    }

    pub async fn send_card(
        &self,
        chat_id: &str,
        card: &Value,
        key: &str,
    ) -> Result<String, String> {
        let mut a = Self::base("+messages-send");
        a.extend([
            "--chat-id".into(),
            chat_id.to_string(),
            "--msg-type".into(),
            "interactive".into(),
            "--content".into(),
            card.to_string(),
            "--idempotency-key".into(),
            idempotency_key(key),
        ]);
        self.exec_for_id(a).await
    }

    pub async fn reply_card(&self, root: &str, card: &Value, key: &str) -> Result<String, String> {
        self.reply_card_in(root, card, key, true).await
    }

    pub async fn reply_card_in(
        &self,
        root: &str,
        card: &Value,
        key: &str,
        in_thread: bool,
    ) -> Result<String, String> {
        let mut a = Self::base("+messages-reply");
        a.extend(["--message-id".into(), root.to_string()]);
        if in_thread {
            a.push("--reply-in-thread".into());
        }
        a.extend([
            "--msg-type".into(),
            "interactive".into(),
            "--content".into(),
            card.to_string(),
            "--idempotency-key".into(),
            idempotency_key(key),
        ]);
        self.exec_for_id(a).await
    }

    pub async fn patch_card(&self, message_id: &str, card: &Value) -> Result<(), String> {
        let data = json!({ "content": card.to_string() }).to_string();
        let a = vec![
            "im".into(),
            "messages".into(),
            "patch".into(),
            "--as".into(),
            "bot".into(),
            "--message-id".into(),
            message_id.to_string(),
            "--data".into(),
            data,
        ];
        let stdout = self.exec(&a).await?;
        if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
            if let Some(code) = v.get("code").and_then(Value::as_i64) {
                if code != 0 {
                    let msg = v
                        .get("msg")
                        .and_then(Value::as_str)
                        .unwrap_or("patch error");
                    return Err(format!("patch code {code}: {msg}"));
                }
            }
        }
        Ok(())
    }

    pub async fn reply_file(
        &self,
        root: &str,
        filename: &str,
        bytes: &[u8],
        in_thread: bool,
        key: &str,
    ) -> Result<String, String> {
        let safe_name: String = Path::new(filename)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("output.md")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let safe_name = if safe_name.trim_matches('.').is_empty() {
            "output.md".to_string()
        } else {
            safe_name
        };
        let tmp_dir = std::env::temp_dir().join(format!(
            "starfane-lark-att-{}-{}",
            std::process::id(),
            new_nonce()
        ));
        std::fs::create_dir_all(&tmp_dir)
            .map_err(|e| format!("failed to create attachment staging dir: {e}"))?;
        let file_path = tmp_dir.join(&safe_name);
        if let Err(e) = std::fs::write(&file_path, bytes) {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            return Err(format!("failed to stage attachment {safe_name}: {e}"));
        }

        let mut a = Self::base("+messages-reply");
        a.extend(["--message-id".into(), root.to_string()]);
        if in_thread {
            a.push("--reply-in-thread".into());
        }
        a.extend([
            "--file".into(),
            safe_name,
            "--idempotency-key".into(),
            idempotency_key(key),
        ]);
        let res = self.exec_with(&a, None, Some(&tmp_dir)).await;
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let stdout = res?;
        extract_message_id(&stdout).ok_or_else(|| {
            format!(
                "no message_id in lark-cli file reply: {}",
                truncate_bytes(stdout.trim(), 200)
            )
        })
    }

    pub async fn create_doc(
        &self,
        title: &str,
        markdown: &str,
        parent_token: Option<&str>,
    ) -> Result<String, String> {
        let clean_title = flag_safe(&truncate_chars(title.trim(), 80));
        let mut a = vec![
            "docs".into(),
            "+create".into(),
            "--as".into(),
            "user".into(),
            "--doc-format".into(),
            "markdown".into(),
            "--title".into(),
            clean_title,
        ];
        if let Some(pt) = parent_token.map(str::trim).filter(|s| !s.is_empty()) {
            a.extend(["--parent-token".into(), pt.to_string()]);
        }
        a.extend(["--content".into(), "-".into()]);
        let stdout = self.exec_with(&a, Some(markdown.as_bytes()), None).await?;
        extract_doc_url(&stdout).ok_or_else(|| {
            format!(
                "no document URL in lark-cli docs +create output: {}",
                truncate_bytes(stdout.trim(), 200)
            )
        })
    }

    pub async fn reply_markdown(
        &self,
        message_id: &str,
        text: &str,
        in_thread: bool,
    ) -> Result<String, String> {
        let mut a = Self::base("+messages-reply");
        a.extend(["--message-id".into(), message_id.to_string()]);
        if in_thread {
            a.push("--reply-in-thread".into());
        }
        a.extend([
            "--markdown".into(),
            flag_safe(truncate_bytes(text, MAX_REPLY_BYTES)),
        ]);
        self.exec_for_id(a).await
    }

    pub async fn send_markdown(&self, chat_id: &str, text: &str) -> Result<String, String> {
        let mut a = Self::base("+messages-send");
        a.extend([
            "--chat-id".into(),
            chat_id.to_string(),
            "--markdown".into(),
            flag_safe(truncate_bytes(text, MAX_REPLY_BYTES)),
        ]);
        self.exec_for_id(a).await
    }

    pub async fn send_text(&self, chat_id: &str, text: &str) -> Result<String, String> {
        let mut a = Self::base("+messages-send");
        a.extend([
            "--chat-id".into(),
            chat_id.to_string(),
            "--text".into(),
            flag_safe(truncate_bytes(text, MAX_REPLY_BYTES)),
        ]);
        self.exec_for_id(a).await
    }
}

impl FeishuSender for LarkCli {
    fn send_test<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<String, ApiError>> {
        Box::pin(async move {
            if self.chat_id.is_empty() {
                return Err(ApiError::bad_request("feishu.chat_id is not configured"));
            }
            let card = build_topic_test_card(text, self.overflow_mode, &self.web_base_url);
            let key = format!("test-{}", starfane_proto::id::now_ms());
            self.send_card(&self.chat_id, &card, &key)
                .await
                .map_err(|e| ApiError::new(ErrorCode::Unavailable, e))
        })
    }
}

// ===========================================================================
// Inbound consumers
// ===========================================================================

#[derive(Debug)]
struct Inbound {
    key: &'static str,
    payload: Value,
}

/// Sends SIGTERM to the child on drop unless disarmed (tokio's `start_kill`
/// is SIGKILL, which would not let lark-cli unsubscribe cleanly).
struct TermGuard {
    pid: Option<u32>,
}

impl TermGuard {
    fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        let Some(pid) = self.pid.take() else {
            return;
        };
        let status = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match status {
            Ok(s) if s.success() => log::debug!("feishu: sent SIGTERM to lark-cli pid {pid}"),
            Ok(s) => log::warn!("feishu: kill -TERM {pid} exited with {s}"),
            Err(e) => log::warn!("feishu: kill -TERM {pid} failed: {e}"),
        }
    }
}

async fn forward_stderr(
    key: &'static str,
    stderr: tokio::process::ChildStderr,
    ready: oneshot::Sender<()>,
) {
    let mut ready = Some(ready);
    let mut lines = BufReader::new(stderr).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                if line.contains(READY_MARKER) {
                    if let Some(tx) = ready.take() {
                        // The receiver may have given up waiting; nothing to do then.
                        if tx.send(()).is_err() {
                            log::debug!("feishu: `{key}` ready after waiter left");
                        }
                    }
                }
                log::debug!("feishu: lark-cli[{key}] {line}");
            }
            Ok(None) => return,
            Err(e) => {
                log::warn!("feishu: reading lark-cli[{key}] stderr failed: {e}");
                return;
            }
        }
    }
}

/// Run one `lark-cli event consume` process until it exits or `tx` closes.
async fn consume_once(
    bin: &str,
    key: &'static str,
    tx: &mpsc::UnboundedSender<Inbound>,
) -> Result<(), String> {
    let mut child = Command::new(bin)
        .args(["event", "consume", key, "--as", "bot"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn {bin}: {e}"))?;
    let mut guard = TermGuard { pid: child.id() };
    // Kept open for the whole run: lark-cli stops consuming on stdin EOF.
    let _stdin = child.stdin.take().ok_or("child stdin unavailable")?;
    let stdout = child.stdout.take().ok_or("child stdout unavailable")?;
    let stderr = child.stderr.take().ok_or("child stderr unavailable")?;
    let (ready_tx, ready_rx) = oneshot::channel();
    tokio::spawn(forward_stderr(key, stderr, ready_tx));

    match tokio::time::timeout(READY_TIMEOUT, ready_rx).await {
        Ok(Ok(())) => log::info!("feishu: consuming `{key}`"),
        Ok(Err(_)) => {
            let status = child.wait().await.map_err(|e| e.to_string())?;
            guard.disarm();
            return Err(format!("exited before ready ({status})"));
        }
        Err(_) => return Err(format!("not ready within {READY_TIMEOUT:?}")),
    }

    let mut lines = BufReader::new(stdout).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(line) {
                    Ok(payload) => {
                        if tx.send(Inbound { key, payload }).is_err() {
                            return Ok(());
                        }
                    }
                    Err(e) => log::warn!(
                        "feishu: bad NDJSON from `{key}`: {e}: {}",
                        truncate_bytes(line, 200)
                    ),
                }
            }
            Ok(None) => break,
            Err(e) => return Err(format!("reading stdout failed: {e}")),
        }
    }
    let status = child.wait().await.map_err(|e| e.to_string())?;
    guard.disarm();
    if status.success() {
        Ok(())
    } else {
        Err(format!("exited with {status}"))
    }
}

async fn consume_forever(bin: String, key: &'static str, tx: mpsc::UnboundedSender<Inbound>) {
    let mut backoff = BACKOFF_MIN;
    loop {
        let started = Instant::now();
        match consume_once(&bin, key, &tx).await {
            Ok(()) => log::warn!("feishu: `{key}` consumer exited"),
            Err(e) => log::warn!("feishu: `{key}` consumer failed: {e}"),
        }
        if tx.is_closed() {
            return;
        }
        if started.elapsed() >= HEALTHY_RUN {
            backoff = BACKOFF_MIN;
        }
        log::info!("feishu: restarting `{key}` consumer in {backoff:?}");
        tokio::time::sleep(backoff).await;
        backoff = next_backoff(backoff);
    }
}

// ===========================================================================
// Adapter
// ===========================================================================

#[derive(Debug, Default)]
struct PagedOutputs {
    entries: HashMap<String, PagedOutputEntry>,
    order: VecDeque<String>,
}

impl PagedOutputs {
    fn insert(&mut self, id: String, entry: PagedOutputEntry) {
        if !self.entries.contains_key(&id) {
            self.order.push_back(id.clone());
        }
        self.entries.insert(id, entry);
        while self.order.len() > MAX_PAGED_OUTPUTS {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
            }
        }
    }

    fn get(&self, id: &str) -> Option<&PagedOutputEntry> {
        self.entries.get(id)
    }
}

struct TopicAnchorSpec<'a> {
    chat: &'a str,
    thread_key: &'a str,
    target: &'a crate::notice::SessionReplyTarget,
    card: &'a Value,
    sig: &'a str,
    now: u64,
}

struct Adapter {
    core: Core,
    lark: Arc<LarkCli>,
    cfg: FeishuConfig,
    seen: Dedupe,
    paged_outputs: PagedOutputs,
}

fn parse_fallback_agent(raw: &str) -> AgentKind {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" => AgentKind::Claude,
        "codex" => AgentKind::Codex,
        _ => AgentKind::Agy,
    }
}

fn session_reply_target_from_snapshot(
    s: &starfane_proto::SessionRecord,
) -> crate::notice::SessionReplyTarget {
    let mut target = crate::notice::SessionReplyTarget::basic(
        s.session_id.clone(),
        s.pane.clone(),
        s.tmux_label.clone().or_else(|| s.tmux_target.clone()),
        s.agent,
    );
    target.host_id = s
        .host_id
        .as_ref()
        .map(|h| h.as_str().to_string())
        .or_else(|| Some("local".to_string()));
    target.host_display_name = s.host_display_name.clone();
    target.cwd = s.cwd.clone();
    target.model = s.model.clone();
    target.tmux_target = s.tmux_target.clone();
    target.state_label = Some(crate::core::session_state_zh(s.state).to_string());
    target
}

fn api_msg(e: ApiError) -> String {
    e.message
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchOutcome {
    Delivered,
    Unconfirmed(Option<String>),
}

/// Inspect a `DaemonCommand::Dispatch` JSON `DeliveryReport`, converting gate-blocked
/// `status == "failed"` reports into explicit errors so Feishu never falsely confirms failure.
pub fn inspect_dispatch_report(v: &Value) -> Result<DispatchOutcome, String> {
    let status = v.get("status").and_then(Value::as_str).unwrap_or("");
    let detail = v
        .get("gate")
        .and_then(|g| g.get("detail"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    match status {
        "failed" => {
            Err(detail
                .unwrap_or_else(|| "投递被门控拦截（会话可能已退出或处于阻塞弹窗）".to_string()))
        }
        "unconfirmed" => Ok(DispatchOutcome::Unconfirmed(detail)),
        _ => Ok(DispatchOutcome::Delivered),
    }
}

fn format_session_place(target: &crate::notice::SessionReplyTarget) -> String {
    let lbl = target
        .tmux_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let pane = target.pane_id.as_ref().map(|p| p.as_str());
    match (lbl, pane) {
        (Some(l), Some(p)) => format!("{} · {l} ({p})", target.agent),
        (Some(l), None) => format!("{} · {l}", target.agent),
        (None, Some(p)) => format!("{}@{p}", target.agent),
        (None, None) => format!("{} ({})", target.agent, target.session_id),
    }
}

fn format_forward_confirmation(target: &crate::notice::SessionReplyTarget) -> String {
    format!("✅ 已转发给 {}", format_session_place(target))
}

fn format_unconfirmed_confirmation(
    target: &crate::notice::SessionReplyTarget,
    detail: Option<&str>,
) -> String {
    let base = format!(
        "⚠️ 已粘贴至 {}，但暂未收到 Agent 回执",
        format_session_place(target)
    );
    match detail {
        Some(d) => format!("{base}：{d}"),
        None => format!("{base}（请检查终端是否等待确认或尚未提交）"),
    }
}

impl Adapter {
    async fn resolve_delivery_plan(
        &mut self,
        notice: &Notice,
        mention_in_card: bool,
    ) -> TopicDeliveryPlan {
        let mention_ids = if mention_in_card {
            self.cfg.effective_topic_mention_ids()
        } else {
            Vec::new()
        };
        let mut plan = build_topic_delivery_plan(
            notice,
            self.cfg.overflow_mode,
            &self.cfg.web_base_url,
            None,
            &mention_ids,
            &mut new_nonce,
        );
        if let Some((doc_title, doc_md)) = plan.doc_request.take() {
            let parent = self.cfg.doc_parent_token.trim();
            let parent_opt = (!parent.is_empty()).then_some(parent);
            match self.lark.create_doc(&doc_title, &doc_md, parent_opt).await {
                Ok(doc_url) => {
                    plan = build_topic_delivery_plan(
                        notice,
                        OverflowMode::Doc,
                        &self.cfg.web_base_url,
                        Some(&doc_url),
                        &mention_ids,
                        &mut new_nonce,
                    );
                }
                Err(e) => {
                    log::warn!(
                        "feishu: docs +create failed for {} (falling back to .md attachment): {e}",
                        notice.key
                    );
                    plan = build_topic_delivery_plan(
                        notice,
                        OverflowMode::Attachment,
                        &self.cfg.web_base_url,
                        None,
                        &mention_ids,
                        &mut new_nonce,
                    );
                }
            }
        }
        if let Some((pid, entry)) = plan.paged_entry.take() {
            self.paged_outputs.insert(pid, entry);
        }
        plan
    }

    async fn send_continuation_cards(
        &self,
        root_mid: &str,
        in_thread: bool,
        fallback_chat: &str,
        notice: &Notice,
        continuation_cards: &[Value],
    ) {
        for (idx, cont_card) in continuation_cards.iter().enumerate() {
            let cont_key = continuation_idempotency_key(&notice.key, idx + 2);
            let res = if in_thread {
                match self.lark.reply_card(root_mid, cont_card, &cont_key).await {
                    Err(e) if is_missing_root_error(&e) && !fallback_chat.is_empty() => {
                        self.lark
                            .send_card(fallback_chat, cont_card, &cont_key)
                            .await
                    }
                    other => other,
                }
            } else if !fallback_chat.is_empty() {
                self.lark
                    .send_card(fallback_chat, cont_card, &cont_key)
                    .await
            } else {
                self.lark
                    .reply_card_in(root_mid, cont_card, &cont_key, false)
                    .await
            };
            match res {
                Ok(mid) => {
                    if let (Some(pid), false) =
                        (notice.pipeline_id.as_ref(), fallback_chat.is_empty())
                    {
                        self.core
                            .record_feishu_message(Some(pid), fallback_chat, &mid);
                    }
                    if let Some(target) = notice.reply_session.as_ref() {
                        self.core
                            .record_feishu_session_message(&mid, target.clone());
                    }
                }
                Err(e) => log::warn!(
                    "feishu: failed to send continuation part {} for {}: {e}",
                    idx + 2,
                    notice.key
                ),
            }
        }
    }

    async fn send_plan_overflow(
        &self,
        root_mid: &str,
        in_thread: bool,
        fallback_chat: &str,
        notice: &Notice,
        plan: TopicDeliveryPlan,
    ) {
        let mut continuation_cards = plan.continuation_cards;
        if let Some((fname, md)) = plan.attachment_md {
            let att_key = continuation_idempotency_key(&notice.key, 99);
            match self
                .lark
                .reply_file(root_mid, &fname, md.as_bytes(), in_thread, &att_key)
                .await
            {
                Ok(mid) => {
                    if let Some(target) = notice.reply_session.as_ref() {
                        self.core
                            .record_feishu_session_message(&mid, target.clone());
                    }
                }
                Err(e) => {
                    log::warn!(
                        "feishu: reply_file {fname} failed for {} (falling back to cards): {e}",
                        notice.key
                    );
                    if continuation_cards.is_empty() {
                        let fallback_plan = build_topic_delivery_plan(
                            notice,
                            OverflowMode::Cards,
                            &self.cfg.web_base_url,
                            None,
                            &[],
                            &mut new_nonce,
                        );
                        continuation_cards = fallback_plan.continuation_cards;
                    }
                }
            }
        }
        if !continuation_cards.is_empty() {
            self.send_continuation_cards(
                root_mid,
                in_thread,
                fallback_chat,
                notice,
                &continuation_cards,
            )
            .await;
        }
    }

    async fn create_topic_anchor(
        &self,
        spec: &TopicAnchorSpec<'_>,
        notice_key: &str,
    ) -> Result<String, String> {
        let anchor_key = idempotency_key(&format!("anc-{notice_key}"));
        let mid = self
            .lark
            .send_card(spec.chat, spec.card, &anchor_key)
            .await?;
        self.core.upsert_notifier_thread(NotifierThreadEntry {
            notifier_id: "feishu".into(),
            thread_key: spec.thread_key.to_string(),
            chat_id: spec.chat.to_string(),
            root_message_id: mid.clone(),
            external_thread_id: None,
            active_session_id: spec.target.session_id.clone(),
            pane_id: spec.target.pane_id.clone(),
            anchor_sig: spec.sig.to_string(),
            created_ms: spec.now,
            updated_ms: spec.now,
        });
        self.core
            .record_feishu_session_message(&mid, spec.target.clone());
        self.core
            .record_feishu_session_thread(&spec.target.session_id, &mid);
        Ok(mid)
    }

    async fn ensure_topic_anchor(
        &self,
        spec: &TopicAnchorSpec<'_>,
        notice_key: &str,
    ) -> Result<String, String> {
        if let Some(mut entry) = self
            .core
            .notifier_thread("feishu", spec.thread_key)
            .filter(|e| e.chat_id == spec.chat)
        {
            let needs_patch =
                entry.anchor_sig != spec.sig || entry.active_session_id != spec.target.session_id;
            if needs_patch && spec.now.saturating_sub(entry.created_ms) < MAX_ANCHOR_PATCH_AGE_MS {
                match self
                    .lark
                    .patch_card(&entry.root_message_id, spec.card)
                    .await
                {
                    Ok(()) => {
                        entry.anchor_sig = spec.sig.to_string();
                        entry.active_session_id = spec.target.session_id.clone();
                        entry.pane_id = spec.target.pane_id.clone();
                        entry.updated_ms = spec.now;
                        let root_mid = entry.root_message_id.clone();
                        self.core.upsert_notifier_thread(entry);
                        self.core
                            .record_feishu_session_message(&root_mid, spec.target.clone());
                        self.core
                            .record_feishu_session_thread(&spec.target.session_id, &root_mid);
                        return Ok(root_mid);
                    }
                    Err(e) if is_missing_root_error(&e) => {
                        log::warn!(
                            "feishu: topic anchor {} missing for {}, recreating: {e}",
                            entry.root_message_id,
                            spec.thread_key
                        );
                        self.core.remove_notifier_thread("feishu", spec.thread_key);
                    }
                    Err(e) => {
                        log::warn!(
                            "feishu: topic anchor patch {} failed for {}: {e}",
                            entry.root_message_id,
                            spec.thread_key
                        );
                        return Ok(entry.root_message_id);
                    }
                }
            } else {
                if entry.active_session_id != spec.target.session_id {
                    entry.active_session_id = spec.target.session_id.clone();
                    entry.pane_id = spec.target.pane_id.clone();
                    entry.updated_ms = spec.now;
                    self.core.upsert_notifier_thread(entry.clone());
                }
                self.core
                    .record_feishu_session_message(&entry.root_message_id, spec.target.clone());
                self.core
                    .record_feishu_session_thread(&spec.target.session_id, &entry.root_message_id);
                return Ok(entry.root_message_id);
            }
        }
        self.create_topic_anchor(spec, notice_key).await
    }

    async fn on_notice(&mut self, notice: Notice) {
        let now = starfane_proto::id::now_ms();
        if is_muted(self.core.feishu_muted_until(), now) {
            log::debug!("feishu: muted, skipping notice {}", notice.key);
            return;
        }
        let key = idempotency_key(&notice.key);

        // Branch A: Explicit P2P override chat (e.g., P2P fallback Agent replies route back to P2P).
        if let Some(override_chat) = notice
            .target_chat_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let override_chat = override_chat.to_string();
            let plan = self.resolve_delivery_plan(&notice, false).await;
            match self
                .lark
                .send_card(&override_chat, &plan.primary_card, &key)
                .await
            {
                Ok(mid) => {
                    if let Some(target) = notice.reply_session.as_ref() {
                        self.core
                            .record_feishu_session_message(&mid, target.clone());
                    }
                    self.send_plan_overflow(&mid, false, &override_chat, &notice, plan)
                        .await;
                }
                Err(e) => log::warn!(
                    "feishu: failed to send p2p notice {} to {}: {e}",
                    notice.key,
                    override_chat
                ),
            }
            return;
        }

        // Branch B: Topic-Per-Pane mode (`1 pane = 1 topic`) with live anchor card `patch`.
        if self.cfg.topic_mode && notice.pipeline_id.is_none() {
            if let Some(target) = notice.reply_session.as_ref() {
                let chat = self.cfg.chat_id.trim().to_string();
                if chat.is_empty() {
                    log::warn!(
                        "feishu: chat_id not configured; dropping notice {}",
                        notice.key
                    );
                    return;
                }
                let thread_key = crate::core::compute_thread_key(
                    self.cfg.thread_scope,
                    target.host_id.as_deref().unwrap_or("local"),
                    target.pane_id.as_ref(),
                    target.tmux_target.as_deref(),
                    &target.session_id,
                );
                let hint = parsed_summary_hint(&notice);
                let (anchor_card, anchor_sig) = build_pane_anchor_card(
                    target,
                    notice.kind,
                    hint.as_deref(),
                    &self.cfg.web_base_url,
                );
                let spec = TopicAnchorSpec {
                    chat: &chat,
                    thread_key: &thread_key,
                    target,
                    card: &anchor_card,
                    sig: &anchor_sig,
                    now,
                };
                let anchor_mid = match self.ensure_topic_anchor(&spec, &notice.key).await {
                    Ok(mid) => mid,
                    Err(e) => {
                        log::warn!(
                            "feishu: failed to create topic anchor for {}: {e}",
                            notice.key
                        );
                        return;
                    }
                };
                let plan = self.resolve_delivery_plan(&notice, true).await;
                let effective_anchor = match self
                    .lark
                    .reply_card(&anchor_mid, &plan.primary_card, &key)
                    .await
                {
                    Ok(mid) => {
                        self.core
                            .record_feishu_session_message(&mid, target.clone());
                        self.core
                            .record_feishu_session_message(&anchor_mid, target.clone());
                        self.core
                            .record_feishu_session_thread(&target.session_id, &anchor_mid);
                        anchor_mid
                    }
                    Err(e) if is_missing_root_error(&e) => {
                        log::warn!(
                            "feishu: topic anchor {anchor_mid} deleted during reply for {}, recreating: {e}",
                            notice.key
                        );
                        self.core.remove_notifier_thread("feishu", &thread_key);
                        let fresh_anchor = match self
                            .create_topic_anchor(&spec, &format!("{}-re", notice.key))
                            .await
                        {
                            Ok(m) => m,
                            Err(ce) => {
                                log::warn!(
                                    "feishu: failed recreating anchor for {}: {ce}",
                                    notice.key
                                );
                                return;
                            }
                        };
                        match self
                            .lark
                            .reply_card(&fresh_anchor, &plan.primary_card, &key)
                            .await
                        {
                            Ok(mid) => {
                                self.core
                                    .record_feishu_session_message(&mid, target.clone());
                                fresh_anchor
                            }
                            Err(re) => {
                                log::warn!(
                                    "feishu: reply under recreated anchor {fresh_anchor} failed for {}: {re}",
                                    notice.key
                                );
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!(
                            "feishu: topic reply for {} under anchor {anchor_mid} failed: {e}",
                            notice.key
                        );
                        return;
                    }
                };
                self.send_plan_overflow(&effective_anchor, true, &chat, &notice, plan)
                    .await;
                return;
            }
        }

        // Branch C: Legacy pipeline threads or `topic_mode = false`.
        let thread = notice
            .pipeline_id
            .as_ref()
            .and_then(|p| self.core.feishu_thread(p));
        let mut replaced_pipeline_root = false;
        let mut thread_root: Option<String> = None;
        let mut thread_chat = thread.as_ref().map(|t| t.chat_id.clone());
        let mut sent_continuation_cards: Option<Vec<Value>> = None;

        if let Some(t) = &thread {
            let is_p2p_thread = self
                .core
                .feishu_p2p_fallback()
                .is_some_and(|b| b.chat_id == t.chat_id);
            let mention_ids = if is_p2p_thread {
                Vec::new()
            } else {
                self.cfg.effective_topic_mention_ids()
            };
            let reply_cards =
                build_notice_cards_with_mentions(&notice, &mention_ids, &mut new_nonce);
            let Some((primary_card, continuation_cards)) = reply_cards.split_first() else {
                return;
            };
            match self
                .lark
                .reply_card(&t.root_message_id, primary_card, &key)
                .await
            {
                Ok(mid) => {
                    self.core
                        .record_feishu_message(notice.pipeline_id.as_ref(), &t.chat_id, &mid);
                    if let Some(target) = notice.reply_session.as_ref() {
                        self.core
                            .record_feishu_session_message(&mid, target.clone());
                    }
                    thread_root = Some(t.root_message_id.clone());
                    sent_continuation_cards = Some(continuation_cards.to_vec());
                }
                Err(e) if is_missing_root_error(&e) => {
                    log::warn!(
                        "feishu: pipeline root {} missing for {}, replacing thread root: {e}",
                        t.root_message_id,
                        notice.key
                    );
                    replaced_pipeline_root = true;
                }
                Err(e) => {
                    log::warn!(
                        "feishu: thread reply for notice {} failed transiently (preserving thread): {e}",
                        notice.key
                    );
                    return;
                }
            }
        } else if let Some(target) = notice.reply_session.as_ref() {
            if let Some(root_om) = self.core.feishu_session_thread(&target.session_id) {
                let mention_ids = self.cfg.effective_topic_mention_ids();
                let reply_cards =
                    build_notice_cards_with_mentions(&notice, &mention_ids, &mut new_nonce);
                let Some((primary_card, continuation_cards)) = reply_cards.split_first() else {
                    return;
                };
                match self.lark.reply_card(&root_om, primary_card, &key).await {
                    Ok(mid) => {
                        self.core
                            .record_feishu_session_message(&mid, target.clone());
                        // Keep the thread root mapped so any message inside the thread routes here.
                        self.core
                            .record_feishu_session_message(&root_om, target.clone());
                        thread_root = Some(root_om);
                        sent_continuation_cards = Some(continuation_cards.to_vec());
                    }
                    Err(e) if is_missing_root_error(&e) => log::warn!(
                        "feishu: session thread root {root_om} deleted for {}, sending new top-level card: {e}",
                        target.session_id
                    ),
                    Err(e) => {
                        log::warn!(
                            "feishu: session thread reply for {} (root {root_om}) failed transiently (skipping chat spam): {e}",
                            target.session_id
                        );
                        return;
                    }
                }
            }
        }

        if thread_root.is_none() {
            if self.cfg.chat_id.trim().is_empty() {
                log::warn!(
                    "feishu: chat_id not configured; dropping notice {}",
                    notice.key
                );
                return;
            }
            let cards = build_notice_cards(&notice, &mut new_nonce);
            let Some((primary_card, continuation_cards)) = cards.split_first() else {
                return;
            };
            let chat = self.cfg.chat_id.trim().to_string();
            match self.lark.send_card(&chat, primary_card, &key).await {
                Ok(mid) => {
                    if replaced_pipeline_root {
                        if let Some(p) = notice.pipeline_id.as_ref() {
                            self.core.replace_feishu_thread(p, &chat, &mid);
                        }
                    } else {
                        self.core
                            .record_feishu_message(notice.pipeline_id.as_ref(), &chat, &mid);
                    }
                    if let Some(target) = notice.reply_session.as_ref() {
                        if notice.pipeline_id.is_none() {
                            self.core
                                .record_feishu_session_thread(&target.session_id, &mid);
                        }
                        self.core
                            .record_feishu_session_message(&mid, target.clone());
                    }
                    thread_chat = Some(chat);
                    thread_root = Some(mid);
                    sent_continuation_cards = Some(continuation_cards.to_vec());
                }
                Err(e) => {
                    log::warn!("feishu: failed to send notice {}: {e}", notice.key);
                    return;
                }
            }
        }

        if let Some(root_mid) = thread_root {
            let chat = thread_chat
                .as_deref()
                .unwrap_or_else(|| self.cfg.chat_id.trim());
            let cont = sent_continuation_cards.as_deref().unwrap_or(&[]);
            self.send_continuation_cards(&root_mid, true, chat, &notice, cont)
                .await;
        }
    }

    async fn on_event(&mut self, ev: Inbound) {
        match ev.key {
            MESSAGE_EVENT => self.on_message(&ev.payload).await,
            CARD_EVENT => self.on_card(&ev.payload).await,
            other => log::warn!("feishu: unexpected event key {other}"),
        }
    }

    fn reject(&self, kind: &str, reason: &str, detail: Value) {
        log::warn!("feishu: rejected {kind}: {reason}");
        self.core.audit(
            AUDIT_SOURCE,
            json!({ "event": format!("{kind}_rejected"), "reason": reason, "detail": detail }),
        );
    }

    async fn on_message(&mut self, payload: &Value) {
        let Some(msg) = extract_message(payload) else {
            log::warn!(
                "feishu: unparseable message event (has_event={}, has_message_id={})",
                payload.get("event").is_some(),
                str_at(payload, &["message_id"]).is_some()
            );
            return;
        };
        if matches!(msg.sender_type.as_deref(), Some("app" | "bot")) {
            return;
        }
        if !self.seen.insert(format!("m:{}", msg.message_id)) {
            log::debug!("feishu: duplicate message {}", msg.message_id);
            return;
        }
        let detail = json!({
            "open_id": msg.sender_open_id, "chat_id": msg.chat_id,
            "message_id": msg.message_id, "p2p": msg.p2p
        });
        if let Err(reason) = authorize(&self.cfg, &msg.sender_open_id, Some(&msg.chat_id), msg.p2p)
        {
            self.reject("message", &reason, detail);
            return;
        }
        let ctx_session = [
            msg.parent_id.as_deref(),
            msg.root_id.as_deref(),
            msg.thread_id.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find_map(|id| self.core.session_for_feishu_message(id));
        if !msg.p2p && msg.mentioned == Some(false) && ctx_session.is_none() {
            log::debug!("feishu: group message without @bot ignored");
            return;
        }
        if msg.message_type != "text" && msg.message_type != "post" {
            log::debug!("feishu: ignoring {} message", msg.message_type);
            return;
        }
        let text = sanitize_text(&msg.text);
        self.core.audit(
            AUDIT_SOURCE,
            json!({ "event": "message", "text": text, "detail": detail }),
        );
        let ctx_pipeline = [
            msg.root_id.as_deref(),
            msg.parent_id.as_deref(),
            msg.thread_id.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find_map(|id| self.core.pipeline_for_message(id));
        let is_quote_reply =
            msg.root_id.is_some() || msg.parent_id.is_some() || msg.thread_id.is_some();
        let explicit_slash = text.trim_start().starts_with('/');
        let parsed = parse_text_command(&text);
        let starts_thread = matches!(parsed, Ok(TextCommand::Start { .. }));
        let mut session_ctx_for_record = ctx_session.clone();
        if let Some(target) = &session_ctx_for_record {
            self.core
                .record_feishu_session_message(&msg.message_id, target.clone());
        }
        let reply = match (parsed, ctx_session) {
            // In quote-replies or topic replies to a session card (outside a pipeline card),
            // forward natural text unless prefixed with `/`.
            (Ok(cmd), Some(target))
                if is_quote_reply && !explicit_slash && ctx_pipeline.is_none() =>
            {
                if !text.is_empty() {
                    self.forward_quote_reply(&target, text).await
                } else {
                    self.exec_text(cmd, &msg, ctx_pipeline).await
                }
            }
            (Ok(cmd), _) => self.exec_text(cmd, &msg, ctx_pipeline).await,
            (Err(_), Some(target)) if !text.is_empty() => {
                self.forward_quote_reply(&target, text).await
            }
            (Err(_), None)
                if msg.p2p
                    && self.cfg.p2p_fallback_enabled
                    && !explicit_slash
                    && !text.is_empty() =>
            {
                match self.dispatch_p2p_fallback(&msg, text).await {
                    Ok((ack, target)) => {
                        session_ctx_for_record = Some(target);
                        Ok(ack)
                    }
                    Err(e) => Err(e),
                }
            }
            (Err(_), None) if !msg.p2p && is_quote_reply && !explicit_slash => Ok(
                "ℹ️ 当前话题尚未绑定具体 Agent 窗格（测试卡片或手动新建的话题不会关联终端）。\n\
                - 回复编码窗格：请在该窗格自动创建的话题内 `@机器人` 或用卡片输入框回复，或发 `回复 %pane 内容`\n\
                - 对话兜底助手：请前往与机器人的 **1v1 单聊** 直接发送消息\n\
                - 查看在线窗格与指令：发送 `状态` 或 `帮助`"
                    .to_string(),
            ),
            (Err(e), _) => Err(e),
        };
        let body = match reply {
            Ok(s) => s,
            Err(e) => format!("❌ {e}"),
        };
        let in_thread = msg.root_id.is_some() || !msg.p2p || starts_thread;
        match self
            .lark
            .reply_markdown(&msg.message_id, &body, in_thread)
            .await
        {
            Ok(reply_mid) => {
                if let Some(target) = session_ctx_for_record {
                    self.core.record_feishu_session_message(&reply_mid, target);
                }
            }
            Err(e) => log::warn!("feishu: reply to {} failed: {e}", msg.message_id),
        }
    }

    async fn get_pipeline(&self, pid: &PipelineId) -> Result<PipelineSpec, String> {
        let v = self
            .core
            .handle(DaemonCommand::GetPipeline {
                pipeline_id: pid.clone(),
            })
            .await
            .map_err(api_msg)?;
        serde_json::from_value(v).map_err(|e| format!("bad pipeline data: {e}"))
    }

    async fn run_cmd(&self, cmd: DaemonCommand) -> Result<Value, String> {
        self.core.handle(cmd).await.map_err(api_msg)
    }

    async fn try_interactive_dispatch(
        &self,
        target: DispatchTarget,
        text: String,
    ) -> Result<DispatchOutcome, String> {
        let report = self
            .run_cmd(DaemonCommand::Dispatch {
                target,
                text,
                attachments: Vec::new(),
                allow: Vec::new(),
                interactive: true,
            })
            .await?;
        inspect_dispatch_report(&report)
    }

    async fn forward_quote_reply(
        &self,
        target: &crate::notice::SessionReplyTarget,
        text: String,
    ) -> Result<String, String> {
        let outcome = match self
            .try_interactive_dispatch(
                DispatchTarget::Session {
                    id: target.session_id.clone(),
                },
                text.clone(),
            )
            .await
        {
            Ok(o) => Ok(o),
            Err(session_err) => {
                // If the session id rotated after card creation or session gate blocked,
                // retry directly via its bound pane id before reporting an error.
                if let Some(pane) = &target.pane_id {
                    self.try_interactive_dispatch(DispatchTarget::Pane { id: pane.clone() }, text)
                        .await
                } else {
                    Err(session_err)
                }
            }
        }?;
        self.core
            .mark_feishu_reply_waiter(Some(&target.session_id), target.pane_id.as_ref());
        Ok(match outcome {
            DispatchOutcome::Delivered => format_forward_confirmation(target),
            DispatchOutcome::Unconfirmed(detail) => {
                format_unconfirmed_confirmation(target, detail.as_deref())
            }
        })
    }

    async fn dispatch_p2p_fallback(
        &self,
        msg: &InboundMessage,
        text: String,
    ) -> Result<(String, crate::notice::SessionReplyTarget), String> {
        let now = starfane_proto::id::now_ms();
        if let Some(binding) = self.core.feishu_p2p_fallback() {
            if let Ok(v) = self.run_cmd(DaemonCommand::GetState).await {
                if let Ok(snap) = serde_json::from_value::<StateSnapshot>(v) {
                    if let Some(live) = snap.sessions.iter().find(|s| {
                        s.state != starfane_proto::SessionState::Ended
                            && (s.session_id == binding.session_id
                                || (binding.pane_id.is_some() && binding.pane_id == s.pane))
                    }) {
                        if live.state == starfane_proto::SessionState::Suspended {
                            if let Err(e) = self.core.resume_session(&live.session_id).await {
                                log::warn!(
                                    "feishu: failed to wake suspended p2p fallback session {}: {}",
                                    live.session_id,
                                    e.message
                                );
                            }
                        }
                        self.core.set_feishu_p2p_fallback(FeishuP2pFallbackBinding {
                            chat_id: msg.chat_id.clone(),
                            pane_id: live.pane.clone(),
                            session_id: live.session_id.clone(),
                            updated_ms: now,
                        });
                        let target = session_reply_target_from_snapshot(live);
                        self.core
                            .record_feishu_session_message(&msg.message_id, target.clone());
                        let ack = self.forward_quote_reply(&target, text).await?;
                        return Ok((ack, target));
                    }
                }
            }
        }

        let agent = parse_fallback_agent(&self.cfg.p2p_fallback_agent);
        let cwd = {
            let trimmed = self.cfg.p2p_fallback_cwd.trim();
            if !trimmed.is_empty() {
                trimmed.to_string()
            } else {
                std::env::var("HOME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "/tmp".to_string())
            }
        };
        let tmux_session = {
            let trimmed = self.cfg.p2p_fallback_tmux_session.trim();
            if trimmed.is_empty() {
                "starfane-p2p".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let spawned = self
            .run_cmd(DaemonCommand::SpawnSession {
                agent,
                host_id: Some(HostId::new("local")),
                model: None,
                effort: None,
                project_root: Some(cwd.clone()),
                tmux_session: Some(tmux_session),
                name: Some("feishu-p2p".into()),
                prompt: Some(text),
                from_session: None,
            })
            .await?;
        let sid_str = spawned
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "启动单聊兜底助手失败：未返回 session_id".to_string())?;
        let sid = SessionId::new(sid_str);
        let pane = spawned
            .get("pane_id")
            .or_else(|| spawned.get("pane"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(PaneId::new);
        let tmux_target = spawned
            .get("tmux_target")
            .and_then(Value::as_str)
            .map(str::to_string);
        let tmux_label = spawned
            .get("tmux_label")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| tmux_target.clone());
        let mut target =
            crate::notice::SessionReplyTarget::basic(sid.clone(), pane.clone(), tmux_label, agent);
        target.host_id = Some("local".to_string());
        target.cwd = Some(cwd);
        target.tmux_target = tmux_target;

        self.core.set_feishu_p2p_fallback(FeishuP2pFallbackBinding {
            chat_id: msg.chat_id.clone(),
            pane_id: pane,
            session_id: sid,
            updated_ms: now,
        });
        self.core
            .record_feishu_session_message(&msg.message_id, target.clone());
        Ok((
            format!(
                "🚀 已启动单聊兜底助手（{}），正在处理并将在完成后直接回复到本单聊",
                format_session_place(&target)
            ),
            target,
        ))
    }

    async fn resolve_card_session_target(
        &self,
        action: &CardAction,
        value: &ActionValue,
    ) -> Result<crate::notice::SessionReplyTarget, String> {
        if let Some(mid) = action.message_id.as_deref() {
            if let Some(hit) = self.core.session_for_feishu_message(mid) {
                return Ok(hit);
            }
        }
        let sid_opt = value
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let pane_opt = value
            .pane_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if sid_opt.is_none() && pane_opt.is_none() {
            return Err("找不到目标会话（卡片可能已过期，请使用「回复 %pane 内容」）".into());
        }
        if let Ok(v) = self.run_cmd(DaemonCommand::GetState).await {
            if let Ok(snap) = serde_json::from_value::<StateSnapshot>(v) {
                let matched = sid_opt
                    .and_then(|sid| snap.sessions.iter().find(|s| s.session_id.as_str() == sid))
                    .or_else(|| {
                        pane_opt.and_then(|pid| {
                            snap.sessions
                                .iter()
                                .find(|s| s.pane.as_ref().is_some_and(|p| p.as_str() == pid))
                        })
                    });
                if let Some(s) = matched {
                    return Ok(session_reply_target_from_snapshot(s));
                }
            }
        }
        Ok(crate::notice::SessionReplyTarget::basic(
            SessionId::new(
                sid_opt
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("tmux-{}", pane_opt.unwrap_or(""))),
            ),
            pane_opt.map(PaneId::new),
            None,
            starfane_proto::AgentKind::Agy,
        ))
    }

    async fn exec_text(
        &mut self,
        cmd: TextCommand,
        msg: &InboundMessage,
        ctx: Option<PipelineId>,
    ) -> Result<String, String> {
        let pick = |explicit: Option<PipelineId>| {
            explicit
                .or_else(|| ctx.clone())
                .ok_or_else(|| "请指定 P-id，或在 pipeline 话题内回复".to_string())
        };
        match cmd {
            TextCommand::Help => Ok(HELP_TEXT.to_string()),
            TextCommand::Status { pipeline_id: None } => {
                let v = self.run_cmd(DaemonCommand::GetState).await?;
                let snap: StateSnapshot =
                    serde_json::from_value(v).map_err(|e| format!("bad state data: {e}"))?;
                Ok(format_state(&snap))
            }
            TextCommand::Status {
                pipeline_id: Some(pid),
            } => Ok(format_pipeline(&self.get_pipeline(&pid).await?)),
            TextCommand::Start {
                playbook,
                project,
                goal,
                utterance,
            } => {
                self.start_pipeline(playbook, &project, &goal, utterance, msg)
                    .await
            }
            TextCommand::Reply { target, text } => {
                let target = match target {
                    Some(ReplyTarget::Pane(id)) => DispatchTarget::Pane { id },
                    Some(ReplyTarget::Session(id)) => DispatchTarget::Session { id },
                    Some(ReplyTarget::Stage { pipeline_id, stage }) => {
                        DispatchTarget::Stage { pipeline_id, stage }
                    }
                    None => {
                        let pid = ctx.clone().ok_or(
                            "请指定目标：`%12`、`s:<session>` 或 `P-…/<stage>`，或在 pipeline 话题内回复",
                        )?;
                        let spec = self.get_pipeline(&pid).await?;
                        let stage = current_stage(&spec).ok_or("该 pipeline 没有可投递的阶段")?;
                        DispatchTarget::Stage {
                            pipeline_id: pid,
                            stage,
                        }
                    }
                };
                let (waiter_sid, waiter_pane) = match &target {
                    DispatchTarget::Session { id } => (Some(id.clone()), None),
                    DispatchTarget::Pane { id } => (None, Some(id.clone())),
                    DispatchTarget::Stage { .. } => (None, None),
                };
                let report = self
                    .run_cmd(DaemonCommand::Dispatch {
                        target,
                        text,
                        attachments: Vec::new(),
                        allow: Vec::new(),
                        interactive: false,
                    })
                    .await?;
                if report.get("status").and_then(Value::as_str) != Some("failed") {
                    self.core
                        .mark_feishu_reply_waiter(waiter_sid.as_ref(), waiter_pane.as_ref());
                }
                Ok(format!(
                    "📨 已投递：{} · {}",
                    report["level"].as_str().unwrap_or("?"),
                    report["status"].as_str().unwrap_or("?")
                ))
            }
            TextCommand::Confirm { pipeline_id } => {
                let pid = pick(pipeline_id)?;
                let spec = self.get_pipeline(&pid).await?;
                let stage_waiting = |k: StageKind| {
                    spec.stages
                        .iter()
                        .any(|s| s.id == k && s.status == StageStatus::AwaitingHuman)
                };
                let (cmd, done) = match spec.status {
                    PipelineStatus::AwaitingBindingConfirm => (
                        DaemonCommand::ConfirmPipeline {
                            pipeline_id: pid.clone(),
                            overrides: None,
                        },
                        "已确认绑定，开始运行",
                    ),
                    PipelineStatus::AwaitingHuman if stage_waiting(StageKind::Plan) => (
                        DaemonCommand::PipelineAction {
                            pipeline_id: pid.clone(),
                            action: PipelineAction::ApprovePlan,
                        },
                        "已批准计划",
                    ),
                    PipelineStatus::AwaitingHuman if stage_waiting(StageKind::Triage) => (
                        DaemonCommand::PipelineAction {
                            pipeline_id: pid.clone(),
                            action: PipelineAction::ContinueDeep,
                        },
                        "已继续深挖",
                    ),
                    other => {
                        return Err(format!(
                            "`{pid}` 当前状态为 {}，没有待确认的事项",
                            snake(&other)
                        ))
                    }
                };
                self.run_cmd(cmd).await?;
                Ok(format!("✅ `{pid}` {done}"))
            }
            TextCommand::Reject {
                pipeline_id,
                reason,
            } => {
                let pid = pick(pipeline_id)?;
                let spec = self.get_pipeline(&pid).await?;
                let (action, done) = match spec.status {
                    PipelineStatus::AwaitingBindingConfirm => (PipelineAction::Cancel, "已取消"),
                    PipelineStatus::AwaitingHuman => (
                        PipelineAction::RequestChanges {
                            note: reason.unwrap_or_else(|| "飞书拒绝（未注明理由）".into()),
                        },
                        "已要求修改",
                    ),
                    other => {
                        return Err(format!(
                            "`{pid}` 当前状态为 {}，没有可拒绝的事项",
                            snake(&other)
                        ))
                    }
                };
                self.run_cmd(DaemonCommand::PipelineAction {
                    pipeline_id: pid.clone(),
                    action,
                })
                .await?;
                Ok(format!("✅ `{pid}` {done}"))
            }
            TextCommand::Stop { pipeline_id } => {
                self.run_cmd(DaemonCommand::PipelineAction {
                    pipeline_id: pipeline_id.clone(),
                    action: PipelineAction::Cancel,
                })
                .await?;
                Ok(format!("🛑 `{pipeline_id}` 已停止"))
            }
            TextCommand::Mute { secs } => {
                let until = starfane_proto::id::now_ms().saturating_add(secs.saturating_mul(1000));
                self.core.set_feishu_mute(Some(until));
                Ok(format!(
                    "🔕 飞书推送已静音 {} 分钟（Web 不受影响）",
                    secs.div_ceil(60)
                ))
            }
            TextCommand::MuteUntil { hour, minute } => {
                let now_ms = starfane_proto::id::now_ms();
                let until = resolve_hhmm_until_ms(hour, minute, now_ms, local_tz_offset_secs());
                self.core.set_feishu_mute(Some(until));
                let mins = until.saturating_sub(now_ms).div_ceil(60_000);
                Ok(format!(
                    "🔕 飞书推送已静音至 {:02}:{:02}（约 {mins} 分钟，Web 不受影响）",
                    hour, minute
                ))
            }
            TextCommand::Unmute => {
                self.core.set_feishu_mute(None);
                Ok("🔔 已取消静音".into())
            }
        }
    }

    async fn start_pipeline(
        &mut self,
        playbook: PlaybookKind,
        project: &str,
        goal: &str,
        utterance: Option<String>,
        msg: &InboundMessage,
    ) -> Result<String, String> {
        let root = self.core.find_project(project).map_err(api_msg)?;
        let text = match &utterance {
            Some(u) => format!("{goal}；{u}"),
            None => goal.to_string(),
        };
        let parsed = self
            .run_cmd(DaemonCommand::ParseUtterance {
                text: text.clone(),
                playbook: Some(playbook),
                project: Some(root.clone()),
            })
            .await?;
        let mut bindings: BTreeMap<StageKind, StageBinding> = match parsed.get("resolved") {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|e| format!("bad parse_utterance result: {e}"))?,
        };
        bindings.retain(|stage, _| stage.playbook() == playbook);
        let warnings = parsed
            .get("warnings")
            .and_then(Value::as_array)
            .map(|w| {
                w.iter()
                    .map(|x| {
                        x.get("warning")
                            .and_then(Value::as_str)
                            .unwrap_or("?")
                            .to_string()
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let summary = binding_summary(&bindings);
        let req = CreatePipelineReq {
            playbook,
            project_root: root.clone(),
            goal: goal.to_string(),
            bindings,
            options: None,
            source: PipelineSource {
                via: Via::Feishu,
                utterance: Some(text),
                operator: Some(msg.sender_open_id.clone()),
            },
        };
        let spec = self.run_cmd(DaemonCommand::CreatePipeline { req }).await?;
        let pid = spec
            .get("id")
            .and_then(Value::as_str)
            .ok_or("create_pipeline returned no id")?;
        let pid = PipelineId::new(pid);
        // The user's message becomes the thread root for this pipeline.
        self.core
            .record_feishu_message(Some(&pid), &msg.chat_id, &msg.message_id);
        let mut out = format!(
            "🆕 已创建 `{pid}`（{}）\n项目：`{root}`\n绑定：{summary}\n请在确认卡片中确认，或回复「确认」。",
            playbook.as_str()
        );
        if !warnings.is_empty() {
            out.push_str(&format!("\n⚠️ 绑定警告：{}", warnings.join("、")));
        }
        Ok(out)
    }

    async fn on_card(&mut self, payload: &Value) {
        let Some(action) = extract_card_action(payload) else {
            log::warn!(
                "feishu: unparseable card action (has_event={}, action_tag={:?})",
                payload.get("event").is_some(),
                str_at(payload, &["action_tag"])
                    .or_else(|| str_at(payload, &["event", "action", "tag"]))
            );
            return;
        };
        let Some(value) = resolve_card_value(&action) else {
            log::warn!(
                "feishu: card action without starfane value ignored (tag={:?}, name={:?}, mid={:?})",
                action.action_tag,
                action.action_name,
                action.message_id
            );
            return;
        };
        let detail = json!({
            "open_id": action.operator_open_id, "chat_id": action.chat_id,
            "message_id": action.message_id, "op": value.op, "nonce": value.nonce
        });
        let is_p2p_chat = action.chat_id.as_deref().is_some_and(|c| {
            self.core
                .feishu_p2p_fallback()
                .is_some_and(|b| b.chat_id == c)
        });
        if let Err(reason) = authorize(
            &self.cfg,
            &action.operator_open_id,
            action.chat_id.as_deref(),
            is_p2p_chat,
        ) {
            self.reject("card_action", &reason, detail);
            return;
        }
        if value.nonce.is_empty() {
            self.reject("card_action", "missing nonce", detail);
            return;
        }
        let dedupe_key = if value.op == "reply_session" {
            if let Some(ev_id) = action.event_id.as_deref().filter(|s| !s.is_empty()) {
                format!("e:{ev_id}")
            } else {
                let txt = action
                    .form_value
                    .get("reply_text")
                    .or(action.input_value.as_ref())
                    .map(String::as_str)
                    .unwrap_or("");
                format!("rs:{}:{txt}", value.nonce)
            }
        } else {
            format!("n:{}", value.nonce)
        };
        if !self.seen.insert(dedupe_key) {
            log::info!("feishu: duplicate card nonce {} ignored", value.nonce);
            return;
        }
        self.core.audit(
            AUDIT_SOURCE,
            json!({ "event": "card_action", "detail": detail }),
        );
        if value.op == "expand_page" {
            self.handle_expand_page(&action, &value, is_p2p_chat).await;
            return;
        }
        let pipeline_id = value
            .pipeline_id
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(PipelineId::new)
            .or_else(|| {
                action
                    .message_id
                    .as_deref()
                    .and_then(|m| self.core.pipeline_for_message(m))
            });
        if value.op == "reply_session" {
            let raw_reply = action
                .form_value
                .get("reply_text")
                .map(String::as_str)
                .or(action.input_value.as_deref())
                .unwrap_or("");
            let reply_text = sanitize_text(raw_reply);
            let (reply_target, text) = if reply_text.is_empty() {
                (None, "❌ reply_session：回复内容为空".to_string())
            } else {
                match self.resolve_card_session_target(&action, &value).await {
                    Ok(target) => {
                        let msg = match self.forward_quote_reply(&target, reply_text).await {
                            Ok(ok_msg) => ok_msg,
                            Err(e) => {
                                format!("❌ 转发给 {} 失败：{e}", format_session_place(&target))
                            }
                        };
                        (Some(target), msg)
                    }
                    Err(e) => (None, format!("❌ {e}")),
                }
            };
            self.reply_for_card(&action, pipeline_id.as_ref(), reply_target.as_ref(), &text)
                .await;
            return;
        }
        let result = match card_op_command(
            &value,
            pipeline_id.clone(),
            &action.form_value,
            &action.operator_open_id,
        ) {
            Ok(cmd) => {
                let cmd = self.narrow_overrides(cmd).await;
                self.run_cmd(cmd).await
            }
            Err(e) => Err(e),
        };
        let pid_text = pipeline_id
            .as_ref()
            .map_or(String::new(), |p| format!(" `{p}`"));
        let text = match result {
            Ok(_) => format!("✅ {}{pid_text}", value.op),
            Err(e) => format!("❌ {}{pid_text}：{e}", value.op),
        };
        self.reply_for_card(&action, pipeline_id.as_ref(), None, &text)
            .await;
    }

    /// For ConfirmPipeline, drop overrides equal to the current bindings.
    async fn narrow_overrides(&self, cmd: DaemonCommand) -> DaemonCommand {
        let DaemonCommand::ConfirmPipeline {
            pipeline_id,
            overrides: Some(mut overrides),
        } = cmd
        else {
            return cmd;
        };
        match self.get_pipeline(&pipeline_id).await {
            Ok(spec) => retain_changed(&mut overrides, &spec),
            Err(e) => log::warn!("feishu: cannot diff overrides for {pipeline_id}: {e}"),
        }
        DaemonCommand::ConfirmPipeline {
            pipeline_id,
            overrides: (!overrides.is_empty()).then_some(overrides),
        }
    }

    async fn handle_expand_page(
        &self,
        action: &CardAction,
        value: &ActionValue,
        is_p2p_chat: bool,
    ) {
        let Some(page_id) = value
            .page_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            self.reply_for_card(action, None, None, "❌ 缺少分页标识 `page_id`")
                .await;
            return;
        };
        let page_num = value.page.unwrap_or(2);
        let Some(entry) = self.paged_outputs.get(page_id) else {
            self.reply_for_card(
                action,
                None,
                None,
                "⚠️ 该长输出分页缓存已过期（服务可能已重启），请前往 Web 控制台或终端查看全文",
            )
            .await;
            return;
        };
        let Some(page_card) = build_paged_output_card(entry, page_id, page_num, &mut new_nonce)
        else {
            self.reply_for_card(
                action,
                None,
                None,
                &format!(
                    "⚠️ 请求的页码第 {page_num} 页超出范围（共 {} 页）",
                    entry.chunks.len()
                ),
            )
            .await;
            return;
        };
        let page_key = idempotency_key(&format!("pg-{page_id}-{page_num}"));
        let send_res = if let Some(mid) = action.message_id.as_deref() {
            self.lark
                .reply_card_in(mid, &page_card, &page_key, !is_p2p_chat)
                .await
        } else if let Some(chat) = action.chat_id.as_deref().filter(|s| !s.is_empty()) {
            self.lark.send_card(chat, &page_card, &page_key).await
        } else if !self.cfg.chat_id.trim().is_empty() {
            self.lark
                .send_card(self.cfg.chat_id.trim(), &page_card, &page_key)
                .await
        } else {
            Err("no target to send expanded page".to_string())
        };
        match send_res {
            Ok(reply_mid) => {
                if let Some(target) = &entry.reply_session {
                    self.core
                        .record_feishu_session_message(&reply_mid, target.clone());
                }
            }
            Err(e) => {
                log::warn!("feishu: expand_page {page_id} p{page_num} failed: {e}");
                self.reply_for_card(
                    action,
                    None,
                    entry.reply_session.as_ref(),
                    &format!("❌ 发送第 {page_num} 页卡片失败：{e}"),
                )
                .await;
            }
        }
    }

    async fn reply_for_card(
        &self,
        action: &CardAction,
        pid: Option<&PipelineId>,
        session_target: Option<&crate::notice::SessionReplyTarget>,
        text: &str,
    ) {
        let result = if let Some(mid) = &action.message_id {
            self.lark.reply_markdown(mid, text, true).await
        } else if let Some(t) = pid.and_then(|p| self.core.feishu_thread(p)) {
            self.lark
                .reply_markdown(&t.root_message_id, text, true)
                .await
        } else if !self.cfg.chat_id.trim().is_empty() {
            self.lark.send_markdown(self.cfg.chat_id.trim(), text).await
        } else {
            Err("no reply target".to_string())
        };
        match result {
            Ok(reply_mid) => {
                if let Some(target) = session_target {
                    self.core
                        .record_feishu_session_message(&reply_mid, target.clone());
                }
            }
            Err(e) => log::warn!("feishu: card action reply failed: {e}"),
        }
    }
}

async fn recv_notice(rx: &mut Option<mpsc::UnboundedReceiver<Notice>>) -> Option<Notice> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

/// Run the Feishu adapter. Returns immediately when `[feishu].enabled` is false.
pub async fn run(core: Core) {
    let cfg = core.config().feishu.clone();
    if !cfg.enabled {
        log::info!("feishu: disabled");
        return;
    }
    if cfg.allow_open_ids.is_empty() {
        log::warn!("feishu: allow_open_ids is empty; every inbound command will be rejected");
    }
    let lark = Arc::new(LarkCli::new(&cfg));
    core.set_feishu(lark.clone());
    let mut notices = core.take_notice_rx();
    if notices.is_none() {
        log::warn!("feishu: notice receiver already taken; outbound cards disabled");
    }
    let (tx, mut events) = mpsc::unbounded_channel::<Inbound>();
    for key in [MESSAGE_EVENT, CARD_EVENT] {
        tokio::spawn(consume_forever(lark.bin.clone(), key, tx.clone()));
    }
    drop(tx);
    let mut adapter = Adapter {
        core,
        lark,
        cfg,
        seen: Dedupe::new(DEDUPE_CAPACITY),
        paged_outputs: PagedOutputs::default(),
    };
    let mut events_open = true;
    loop {
        // Notices and inbound events are handled sequentially so a pipeline
        // created from Feishu records its thread before its first card is sent.
        tokio::select! {
            n = recv_notice(&mut notices) => match n {
                Some(n) => adapter.on_notice(n).await,
                None => {
                    log::warn!("feishu: notice channel closed");
                    notices = None;
                }
            },
            ev = events.recv(), if events_open => match ev {
                Some(ev) => adapter.on_event(ev).await,
                None => {
                    log::warn!("feishu: all event consumers stopped");
                    events_open = false;
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notice::NoticeAction;

    fn notice(kind: NoticeKind) -> Notice {
        Notice {
            key: "P-1-binding_confirm".into(),
            kind,
            title: "确认绑定".into(),
            body_md: "**goal**: add button".into(),
            pipeline_id: Some(PipelineId::new("P-1")),
            session_id: None,
            review_id: None,
            actions: vec![],
            binding_form: vec![],
            reply_session: None,
            target_chat_override: None,
        }
    }

    fn act(op: &str, style: ActionStyle) -> NoticeAction {
        NoticeAction {
            op: op.into(),
            label: op.into(),
            style,
            finding_id: None,
        }
    }

    fn counter() -> impl FnMut() -> String {
        let mut n = 0;
        move || {
            n += 1;
            format!("NONCE{n:03}")
        }
    }

    fn feishu_cfg() -> FeishuConfig {
        FeishuConfig {
            enabled: true,
            lark_cli: "lark-cli".into(),
            chat_id: "oc_main".into(),
            allow_open_ids: vec!["ou_me".into()],
            allow_chat_ids: vec!["oc_team".into()],
            ..FeishuConfig::default()
        }
    }

    #[test]
    fn sanitize_strips_controls_and_folds_newlines() {
        assert_eq!(
            sanitize_text("  hi\x1b[31m\nthere\r\n\tyou  "),
            "hi[31m there you"
        );
        assert_eq!(sanitize_text("a\u{202E}b\u{200B}c\u{7}"), "abc");
        assert_eq!(sanitize_text("\n\n"), "");
    }

    #[test]
    fn sanitize_caps_at_2kb_on_char_boundary() {
        let long = "汉".repeat(2000);
        let s = sanitize_text(&long);
        assert!(s.len() <= MAX_TEXT_BYTES);
        assert_eq!(s.len() % 3, 0);
        assert_eq!(sanitize_text(&"a".repeat(5000)).len(), MAX_TEXT_BYTES);
    }

    #[test]
    fn idempotency_key_and_flag_safety() {
        let k = idempotency_key(&"x".repeat(80));
        assert_eq!(k.len(), MAX_IDEMPOTENCY_KEY);
        assert_eq!(idempotency_key("short"), "short");
        assert!(idempotency_key(&"键".repeat(30)).len() <= MAX_IDEMPOTENCY_KEY);
        assert!(flag_safe("@/etc/passwd").starts_with('\u{200B}'));
        assert!(flag_safe("-").starts_with('\u{200B}'));
        assert_eq!(flag_safe("ok"), "ok");
    }

    #[test]
    fn parse_help_status_and_case() {
        assert_eq!(parse_text_command("帮助"), Ok(TextCommand::Help));
        assert_eq!(parse_text_command("HELP"), Ok(TextCommand::Help));
        assert_eq!(parse_text_command("/help"), Ok(TextCommand::Help));
        assert_eq!(
            parse_text_command("ls"),
            Ok(TextCommand::Status { pipeline_id: None })
        );
        assert_eq!(
            parse_text_command("状态 P-01ABC"),
            Ok(TextCommand::Status {
                pipeline_id: Some(PipelineId::new("P-01ABC"))
            })
        );
        assert!(parse_text_command("hello there").is_err());
    }

    #[test]
    fn parse_feature_with_utterance() {
        assert_eq!(
            parse_text_command("新功能 starfane 加一个导出按钮；计划用 claude，实现用 codex"),
            Ok(TextCommand::Start {
                playbook: PlaybookKind::Feature,
                project: "starfane".into(),
                goal: "加一个导出按钮".into(),
                utterance: Some("计划用 claude，实现用 codex".into()),
            })
        );
        assert_eq!(
            parse_text_command("debug web login returns 500; triage with codex"),
            Ok(TextCommand::Start {
                playbook: PlaybookKind::Debug,
                project: "web".into(),
                goal: "login returns 500".into(),
                utterance: Some("triage with codex".into()),
            })
        );
        assert!(parse_text_command("新功能 starfane").is_err());
        assert!(parse_text_command("feature").is_err());
    }

    #[test]
    fn parse_reply_targets() {
        assert_eq!(
            parse_text_command("回复 %12 继续"),
            Ok(TextCommand::Reply {
                target: Some(ReplyTarget::Pane(PaneId::new("%12"))),
                text: "继续".into()
            })
        );
        assert_eq!(
            parse_text_command("reply s:abc go on"),
            Ok(TextCommand::Reply {
                target: Some(ReplyTarget::Session(SessionId::new("abc"))),
                text: "go on".into()
            })
        );
        assert_eq!(
            parse_text_command("reply P-1/implement fix the test"),
            Ok(TextCommand::Reply {
                target: Some(ReplyTarget::Stage {
                    pipeline_id: PipelineId::new("P-1"),
                    stage: StageKind::Implement
                }),
                text: "fix the test".into()
            })
        );
        assert_eq!(
            parse_text_command("回复 请先跑测试"),
            Ok(TextCommand::Reply {
                target: None,
                text: "请先跑测试".into()
            })
        );
        assert!(parse_text_command("reply P-1/bogus x").is_err());
        assert!(parse_text_command("reply %12").is_err());
    }

    #[test]
    fn parse_confirm_reject_stop() {
        assert_eq!(
            parse_text_command("确认"),
            Ok(TextCommand::Confirm { pipeline_id: None })
        );
        assert_eq!(
            parse_text_command("reject P-9 需要先写测试"),
            Ok(TextCommand::Reject {
                pipeline_id: Some(PipelineId::new("P-9")),
                reason: Some("需要先写测试".into())
            })
        );
        assert_eq!(
            parse_text_command("拒绝 太复杂"),
            Ok(TextCommand::Reject {
                pipeline_id: None,
                reason: Some("太复杂".into())
            })
        );
        assert_eq!(
            parse_text_command("停止 P-3"),
            Ok(TextCommand::Stop {
                pipeline_id: PipelineId::new("P-3")
            })
        );
        assert!(parse_text_command("stop").is_err());
    }

    #[test]
    fn parse_mute_unmute() {
        assert_eq!(
            parse_text_command("静音 30m"),
            Ok(TextCommand::Mute { secs: 1800 })
        );
        assert_eq!(
            parse_text_command("mute 2h"),
            Ok(TextCommand::Mute { secs: 7200 })
        );
        assert_eq!(parse_text_command("取消静音"), Ok(TextCommand::Unmute));
        assert_eq!(parse_text_command("unmute"), Ok(TextCommand::Unmute));
        assert!(parse_text_command("静音").is_err());
        assert!(parse_text_command("mute 0").is_err());
    }

    #[test]
    fn card_buttons_carry_starfane_values() {
        let mut n = notice(NoticeKind::PlanApproval);
        n.review_id = Some(ReviewId::new("R-1"));
        n.actions = vec![
            act("approve_plan", ActionStyle::Primary),
            NoticeAction {
                finding_id: Some("F-1".into()),
                ..act("feedback_fp", ActionStyle::Danger)
            },
        ];
        let card = build_card(&n, &mut counter());
        assert_eq!(card["schema"], "2.0");
        assert_eq!(card["header"]["template"], "wathet");
        assert_eq!(card["header"]["title"]["content"], "确认绑定");
        let elements = card["body"]["elements"].as_array().unwrap();
        assert_eq!(elements[0]["tag"], "markdown");
        let cols = elements.iter().find(|e| e["tag"] == "column_set").unwrap()["columns"]
            .as_array()
            .unwrap();
        assert_eq!(cols.len(), 2);
        let v0 = &cols[0]["elements"][0]["behaviors"][0]["value"];
        assert_eq!(
            v0,
            &json!({"starfane":1,"op":"approve_plan","pipeline_id":"P-1","review_id":"R-1","nonce":"NONCE001"})
        );
        let b1 = &cols[1]["elements"][0];
        assert_eq!(b1["type"], "danger");
        assert_eq!(b1["behaviors"][0]["value"]["finding_id"], "F-1");
        assert_eq!(b1["behaviors"][0]["value"]["nonce"], "NONCE002");
    }

    #[test]
    fn binding_form_becomes_selects_with_submit() {
        let mut n = notice(NoticeKind::BindingConfirm);
        n.binding_form = vec![
            ("plan".into(), "claude:opus@high".into()),
            ("report".into(), "same_as:plan".into()),
        ];
        n.actions = vec![
            act("confirm_pipeline", ActionStyle::Primary),
            act("cancel_pipeline", ActionStyle::Danger),
        ];
        let card = build_card(&n, &mut counter());
        let elements = card["body"]["elements"].as_array().unwrap();
        let form = elements.iter().find(|e| e["tag"] == "form").unwrap();
        let selects: Vec<&Value> = form["elements"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["tag"] == "select_static")
            .collect();
        assert_eq!(selects.len(), 2);
        assert_eq!(selects[0]["name"], "plan");
        assert_eq!(selects[0]["initial_option"], "claude:opus@high");
        let values: Vec<&str> = selects[1]["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["value"].as_str().unwrap())
            .collect();
        assert_eq!(values[0], "same_as:plan");
        assert_eq!(values.iter().filter(|v| **v == "same_as:plan").count(), 1);
        let submit = form["elements"].as_array().unwrap().last().unwrap();
        assert_eq!(submit["form_action_type"], "submit");
        assert_eq!(submit["name"], "bc_NONCE001");
        assert_eq!(submit["width"], "fill");
        assert!(submit.get("behaviors").is_none());
        // confirm is the form submit, so only cancel remains as a button.
        let cols = elements.iter().find(|e| e["tag"] == "column_set").unwrap()["columns"]
            .as_array()
            .unwrap();
        assert_eq!(cols.len(), 1);
        assert_eq!(
            cols[0]["elements"][0]["behaviors"][0]["value"]["op"],
            "cancel_pipeline"
        );
    }

    #[test]
    fn card_body_is_folded_and_split_across_continuation_cards() {
        let mut n = notice(NoticeKind::Progress);
        n.body_md = "x".repeat(MAX_CARD_BODY_BYTES * 2);
        let cards = build_notice_cards(&n, &mut counter());
        assert!(
            cards.len() >= 2,
            "expected continuation cards: {}",
            cards.len()
        );

        let mut reassembled = String::new();
        for (idx, card) in cards.iter().enumerate() {
            assert_eq!(card["schema"], "2.0");
            assert!(card.to_string().len() < 28_000);
            let elements = card["body"]["elements"].as_array().unwrap();
            let summary = elements[0]["content"].as_str().unwrap();
            assert!(summary.contains("摘要："), "{summary}");
            assert!(summary.chars().count() < 160, "{summary}");
            let panel = elements
                .iter()
                .find(|e| e["tag"] == "collapsible_panel")
                .expect("each card should fold long body into collapsible_panel");
            assert_eq!(panel["expanded"], false);
            let title = panel["header"]["title"]["content"].as_str().unwrap();
            if idx == 0 {
                assert!(title.starts_with("展开详细内容（第 1/"), "{title}");
            } else {
                assert!(title.starts_with("展开续文（第 "), "{title}");
            }
            let md_elems = panel["elements"].as_array().unwrap();
            let mut card_text = String::new();
            for el in md_elems {
                card_text.push_str(el["content"].as_str().unwrap());
            }
            if card_text.len() > MAX_MD_ELEMENT_BYTES {
                assert!(
                    md_elems.len() >= 2,
                    "expected multiple markdown elements inside panel for {}B chunk",
                    card_text.len()
                );
            }
            reassembled.push_str(&card_text);
        }
        assert_eq!(reassembled, n.body_md);
    }

    #[test]
    fn extract_flattened_message() {
        let v = json!({
            "type": "im.message.receive_v1", "event_id": "ev1", "message_id": "om_1",
            "chat_id": "oc_team", "chat_type": "group", "message_type": "text",
            "content": "@_user_1 回复 继续\n下一步", "sender_id": "ou_me", "sender_type": "user",
            "root_id": "om_root", "reply_to": "om_parent",
            "mentions": [{"id": "ou_bot", "key": "@_user_1", "name": "starfane"}]
        });
        let m = extract_message(&v).unwrap();
        assert_eq!(m.message_id, "om_1");
        assert_eq!(m.chat_id, "oc_team");
        assert!(!m.p2p);
        assert_eq!(m.sender_open_id, "ou_me");
        assert_eq!(m.text, "回复 继续\n下一步");
        assert_eq!(m.root_id.as_deref(), Some("om_root"));
        assert_eq!(m.parent_id.as_deref(), Some("om_parent"));
        assert_eq!(m.mentioned, Some(true));
        assert_eq!(m.event_id.as_deref(), Some("ev1"));
    }

    #[test]
    fn extract_raw_envelope_message() {
        let v = json!({
            "schema": "2.0", "header": {"event_id": "ev2", "event_type": "im.message.receive_v1"},
            "event": {
                "sender": {"sender_id": {"open_id": "ou_me"}, "sender_type": "user"},
                "message": {"message_id": "om_2", "chat_id": "oc_dm", "chat_type": "p2p",
                            "message_type": "text", "content": "{\"text\":\"help\"}"}
            }
        });
        let m = extract_message(&v).unwrap();
        assert!(m.p2p);
        assert_eq!(m.text, "help");
        assert_eq!(m.sender_open_id, "ou_me");
        assert_eq!(m.mentioned, None);
        assert!(extract_message(&json!({"foo": 1})).is_none());
    }

    #[test]
    fn extract_card_action_flattened_and_form_submit() {
        let v = json!({
            "type": "card.action.trigger", "event_id": "ev3", "operator_id": "ou_me",
            "chat_id": "oc_main", "message_id": "om_card", "action_tag": "button",
            "action_value": "{\"starfane\":1,\"op\":\"approve_plan\",\"pipeline_id\":\"P-1\",\"nonce\":\"abcd1234\"}"
        });
        let a = extract_card_action(&v).unwrap();
        let val = resolve_card_value(&a).unwrap();
        assert_eq!(val.op, "approve_plan");
        assert_eq!(val.pipeline_id.as_deref(), Some("P-1"));
        assert_eq!(val.nonce, "abcd1234");

        let v = json!({
            "operator_id": "ou_me", "message_id": "om_card", "action_tag": "button",
            "action_name": "bc_NONCE001_P-7",
            "form_value": "{\"plan\":\"claude\",\"implement\":\"codex@high\"}"
        });
        let a = extract_card_action(&v).unwrap();
        let val = resolve_card_value(&a).unwrap();
        assert_eq!(val.op, "confirm_pipeline");
        assert_eq!(val.nonce, "NONCE001");
        assert_eq!(val.pipeline_id.as_deref(), Some("P-7"));
        assert_eq!(a.form_value["implement"], "codex@high");

        // Raw envelope with a non-starfane value is ignored.
        let v = json!({"header": {"event_id": "e"}, "event": {
            "operator": {"open_id": "ou_me"}, "action": {"value": {"foo": "bar"}},
            "context": {"open_message_id": "om_x", "open_chat_id": "oc_main"}}});
        let a = extract_card_action(&v).unwrap();
        assert_eq!(a.chat_id.as_deref(), Some("oc_main"));
        assert!(resolve_card_value(&a).is_none());
    }

    #[test]
    fn card_ops_map_to_commands() {
        let value = |op: &str| ActionValue {
            starfane: 1,
            op: op.into(),
            pipeline_id: Some("P-1".into()),
            review_id: Some("R-1".into()),
            finding_id: Some("F-1".into()),
            session_id: None,
            pane_id: None,
            page_id: None,
            page: None,
            nonce: "n".into(),
        };
        let pid = Some(PipelineId::new("P-1"));
        let empty = BTreeMap::new();
        let mut form = BTreeMap::new();
        form.insert("implement".to_string(), "codex@high".to_string());
        form.insert("note".to_string(), "ignored".to_string());
        match card_op_command(&value("confirm_pipeline"), pid.clone(), &form, "ou_me").unwrap() {
            DaemonCommand::ConfirmPipeline {
                overrides: Some(o), ..
            } => {
                assert_eq!(o.len(), 1);
                assert_eq!(o[&StageKind::Implement].to_shorthand(), "codex@high");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            card_op_command(&value("confirm_pipeline"), pid.clone(), &empty, "ou_me"),
            Ok(DaemonCommand::ConfirmPipeline {
                overrides: None,
                ..
            })
        ));
        assert!(matches!(
            card_op_command(&value("stop_deep"), pid.clone(), &empty, "ou_me"),
            Ok(DaemonCommand::PipelineAction {
                action: PipelineAction::StopDeep,
                ..
            })
        ));
        match card_op_command(&value("feedback_fp"), pid.clone(), &empty, "ou_me").unwrap() {
            DaemonCommand::ReviewFeedback {
                label,
                by,
                finding_id,
                ..
            } => {
                assert_eq!(label, FeedbackLabel::FalsePositive);
                assert_eq!(by, "ou_me");
                assert_eq!(finding_id.as_str(), "F-1");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(card_op_command(&value("approve_plan"), None, &empty, "ou_me").is_err());
        assert!(card_op_command(&value("nuke"), pid.clone(), &empty, "ou_me").is_err());
        let mut bad = BTreeMap::new();
        bad.insert("plan".to_string(), "".to_string());
        bad.insert("deep".to_string(), "not an agent!!".to_string());
        assert!(card_op_command(&value("confirm_pipeline"), pid, &bad, "ou_me").is_err());
    }

    #[test]
    fn authorization_rules() {
        let cfg = feishu_cfg();
        assert!(authorize(&cfg, "ou_me", Some("oc_team"), false).is_ok());
        assert!(authorize(&cfg, "ou_me", Some("oc_main"), false).is_ok());
        assert!(authorize(&cfg, "ou_me", Some("oc_random"), true).is_ok());
        assert!(authorize(&cfg, "ou_me", None, false).is_ok());
        assert!(authorize(&cfg, "ou_me", Some("oc_random"), false).is_err());
        assert!(authorize(&cfg, "ou_me", Some(""), false).is_err());
        assert!(authorize(&cfg, "ou_evil", Some("oc_team"), false).is_err());
        assert!(authorize(&cfg, "", None, true).is_err());
    }

    #[test]
    fn dedupe_is_bounded() {
        let mut d = Dedupe::new(2);
        assert!(d.insert("a".into()));
        assert!(!d.insert("a".into()));
        assert!(d.insert("b".into()));
        assert!(d.insert("c".into()));
        // "a" was evicted.
        assert!(d.insert("a".into()));
        assert!(!d.insert("c".into()));
    }

    #[test]
    fn message_id_from_lark_output() {
        assert_eq!(
            extract_message_id(r#"{"message_id":"om_1","chat_id":"oc"}"#).as_deref(),
            Some("om_1")
        );
        assert_eq!(
            extract_message_id(r#"{"ok":true,"data":{"message_id":"om_2"}}"#).as_deref(),
            Some("om_2")
        );
        assert_eq!(
            extract_message_id("warning: x\n{\"data\":{\"message_id\":\"om_3\"}}\n").as_deref(),
            Some("om_3")
        );
        assert_eq!(extract_message_id("garbage"), None);
    }

    #[test]
    fn mention_stripping_and_mute_backoff() {
        let ms = vec![Mention {
            key: "@_user_1".into(),
            name: "starfane".into(),
        }];
        assert_eq!(strip_mentions("@_user_1 status", &ms), "status");
        assert_eq!(strip_mentions("@starfane help", &ms), "help");
        assert_eq!(strip_mentions("@someone @other ls", &[]), "ls");
        assert!(is_muted(Some(100), 50));
        assert!(!is_muted(Some(100), 100));
        assert!(!is_muted(None, 0));
        assert_eq!(next_backoff(Duration::from_secs(1)), Duration::from_secs(2));
        assert_eq!(next_backoff(Duration::from_secs(40)), BACKOFF_MAX);
        assert_eq!(new_nonce().len(), NONCE_LEN);
    }

    fn spec_json(statuses: &[(&str, &str)]) -> PipelineSpec {
        let stages: Vec<Value> = statuses
            .iter()
            .map(|(id, status)| {
                json!({"id": id, "binding": {"agent": "codex"}, "artifact": "plan", "status": status})
            })
            .collect();
        serde_json::from_value(json!({
            "v": 1, "id": "P-1", "playbook": "feature", "goal": "g", "status": "running",
            "project": {"root": "/r", "worktree": "none"},
            "source": {"via": "feishu"},
            "options": {"review_depth": "D1", "max_review_rounds": 2, "triage_timebox_secs": 600, "auto_deep": true},
            "stages": stages, "created_ms": 0, "updated_ms": 0
        }))
        .expect("pipeline spec fixture")
    }

    #[test]
    fn session_notice_card_uses_tmux_label_and_never_renders_question_mark() {
        use starfane_proto::*;
        let sess = SessionRecord {
            session_id: SessionId::new("agy-42"),
            agent: AgentKind::Agy,
            pane: Some(PaneId::new("%42")),
            pane_resolution: PaneResolution::Env,
            cwd: std::env::var("HOME").ok(),
            git_root: None,
            model: None,
            effort: None,
            state: SessionState::Idle,
            state_since_ms: 1000,
            last_event_id: None,
            last_event_ms: 1000,
            last_message: Some("已完成巡检".into()),
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: Some("learning:5.0".into()),
            tmux_label: Some("learning-workflow".into()),
            discovered_only: false,
            transcript_path: None,
            metrics: Some(SessionMetrics {
                context_used_tokens: Some(120_000),
                context_window_tokens: Some(200_000),
                context_used_pct: Some(60.0),
                tps: Some(72.3),
                ttft_ms: None,
                avg_ttft_ms: None,
                last_output_tokens: Some(500),
                last_duration_ms: Some(6915),
                total_input_tokens: None,
                total_output_tokens: None,
                total_cache_read_tokens: None,
                recent_turns: Vec::new(),
                source: "transcript".into(),
                updated_ms: 1000,
            }),
            host_id: None,
            host_display_name: None,
            mux_kind: None,
            resume_id: None,
            suspended_at_ms: None,
        };
        let ev = NormalizedEvent {
            v: PROTO_VERSION,
            id: EventId::new("E-1"),
            ts_ms: 1000,
            agent: AgentKind::Agy,
            kind: EventKind::TurnComplete,
            confidence: Confidence::Exact,
            session_id: sess.session_id.clone(),
            subagent_id: None,
            pane: sess.pane.clone(),
            cwd: sess.cwd.clone(),
            model: None,
            native_event: "AfterAgent".into(),
            transcript_path: None,
            bind_token: None,
            detail: EventDetail {
                last_message: Some("已完成巡检".into()),
                ..EventDetail::default()
            },
        };
        let notice = crate::core::router::build_notice(NoticeKind::TurnComplete, &sess, &ev);
        let mut nonce = || "nonce-1".to_string();
        let card = build_card(&notice, &mut nonce);
        let elements = card["body"]["elements"].as_array().unwrap();
        let dumped = card.to_string();
        assert!(dumped.contains("learning-workflow"), "{dumped}");
        assert!(dumped.contains("已完成巡检"), "{dumped}");
        assert!(dumped.contains("reply_form"), "{dumped}");
        assert!(dumped.contains("reply_text"), "{dumped}");
        let form = elements
            .iter()
            .find(|e| e["tag"] == "form")
            .expect("session card must include reply_form");
        let submit = form["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["form_action_type"] == "submit")
            .expect("reply_form must include submit button");
        let btn_name = submit["name"].as_str().unwrap();
        assert_eq!(btn_name, "rs_nonce1");
        assert!(btn_name.len() <= MAX_CARD_COMPONENT_NAME);
        assert!(btn_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_'));
        assert_eq!(submit["width"], "fill");
        assert!(dumped.contains("引用回复或下方输入发给 Agent"), "{dumped}");
        assert!(!dumped.contains("项目：?"), "{dumped}");
        assert!(!dumped.contains("项目：？"), "{dumped}");
        // Per user preference (#76), Feishu cards stay clean without CTX/TPS noise.
        assert!(!dumped.contains("tok/s"), "{dumped}");

        // Verify 36-char UUIDs and remote host session IDs (`mac-xiling:tmux-%41`) never leak
        // hyphens/colons/`%` or oversized component `name`s into the Card 2.0 `form` button.
        for special_sid in [
            "7d7da2f3-b998-4a47-a6ce-c34175f0dba7",
            "mac-xiling:tmux-%41",
        ] {
            let mut s2 = sess.clone();
            s2.session_id = SessionId::new(special_sid);
            let mut ev2 = ev.clone();
            ev2.session_id = s2.session_id.clone();
            let n2 = crate::core::router::build_notice(NoticeKind::TurnComplete, &s2, &ev2);
            let mut nfn = || "ab-12:cd_ef999999".to_string();
            let c2 = build_card(&n2, &mut nfn);
            let form2 = c2["body"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["tag"] == "form")
                .unwrap();
            let sub2 = form2["elements"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["form_action_type"] == "submit")
                .unwrap()["name"]
                .as_str()
                .unwrap();
            assert!(sub2.starts_with("rs_"), "{sub2}");
            assert!(sub2.len() <= MAX_CARD_COMPONENT_NAME, "{sub2}");
            assert!(
                sub2.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "non-compliant component name for {special_sid}: {sub2}"
            );
        }

        // Session last output MUST live inside a collapsed `collapsible_panel` (`expanded: false`).
        let panel = elements
            .iter()
            .find(|e| e["tag"] == "collapsible_panel")
            .expect("session card must contain collapsible_panel");
        assert_eq!(panel["expanded"], false);
        assert_eq!(
            panel["header"]["title"]["content"].as_str(),
            Some("展开最后一轮输出（5 字）")
        );
        assert_eq!(panel["elements"][0]["content"].as_str(), Some("已完成巡检"));

        // Long multi-paragraph output stays completely inside the collapsed panel while
        // the top-level markdown stays ultra-compact (≤ 80-char 1-line summary).
        let long_output = format!(
            "## 巡检总结\n\n第一段已完成全部检查并修复 3 处边界问题。\n\n{}",
            "详细日志行内容\n".repeat(40)
        );
        let mut ev_long = ev.clone();
        ev_long.detail.last_message = Some(long_output.clone());
        let notice_long =
            crate::core::router::build_notice(NoticeKind::TurnComplete, &sess, &ev_long);
        let card_long = build_card(&notice_long, &mut nonce);
        let elems_long = card_long["body"]["elements"].as_array().unwrap();
        let top_md = elems_long[0]["content"].as_str().unwrap();
        assert!(top_md.contains("**窗口**：learning-workflow"), "{top_md}");
        assert!(top_md.contains("摘要：巡检总结"), "{top_md}");
        assert!(
            !top_md.contains("详细日志行内容"),
            "long output leaked outside panel: {top_md}"
        );
        let panel_long = elems_long
            .iter()
            .find(|e| e["tag"] == "collapsible_panel")
            .expect("long session card must contain collapsible_panel");
        assert_eq!(panel_long["expanded"], false);
        assert!(panel_long["elements"][0]["content"]
            .as_str()
            .unwrap()
            .contains("详细日志行内容"));
        // Form remains top-level (never nested inside collapsible_panel per Card 2.0 spec).
        assert!(elems_long.iter().any(|e| e["tag"] == "form"));
        assert!(!panel_long.to_string().contains("\"tag\":\"form\""));

        // `build_test_card` exercises the exact same Card 2.0 `collapsible_panel` schema.
        let test_card = build_test_card("自定义测试内容\n第二行详细说明");
        assert_eq!(test_card["schema"], "2.0");
        let test_panel = test_card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["tag"] == "collapsible_panel")
            .expect("test card must include collapsible_panel");
        assert_eq!(test_panel["expanded"], false);
        assert!(test_panel["elements"][0]["content"]
            .as_str()
            .unwrap()
            .contains("自定义测试内容"));
    }

    #[test]
    fn card_reply_session_form_and_quote_reply_confirmation() {
        let payload = json!({
            "event": {
                "operator": { "open_id": "ou_user" },
                "context": { "open_chat_id": "oc_chat", "open_message_id": "om_card_1" },
                "action": {
                    "name": "rs_abc12345_agy-42",
                    "form_value": { "reply_text": "请继续检查单测" }
                }
            }
        });
        let act = extract_card_action(&payload).expect("extract_card_action");
        let val = resolve_card_value(&act).expect("resolve_card_value");
        assert_eq!(val.op, "reply_session");
        assert_eq!(val.nonce, "abc12345");
        assert_eq!(val.session_id.as_deref(), Some("agy-42"));

        let cmd = card_op_command(&val, None, &act.form_value, "ou_user").expect("card_op_command");
        match cmd {
            DaemonCommand::Dispatch {
                target,
                text,
                interactive,
                ..
            } => {
                assert_eq!(
                    target,
                    DispatchTarget::Session {
                        id: SessionId::new("agy-42")
                    }
                );
                assert_eq!(text, "请继续检查单测");
                assert!(interactive);
            }
            other => panic!("unexpected cmd: {other:?}"),
        }

        let target = crate::notice::SessionReplyTarget::basic(
            SessionId::new("agy-42"),
            Some(PaneId::new("%42")),
            Some("learning-cloud-server".into()),
            starfane_proto::AgentKind::Agy,
        );
        assert_eq!(
            format_forward_confirmation(&target),
            "✅ 已转发给 agy · learning-cloud-server (%42)"
        );
    }

    #[test]
    fn current_stage_and_override_diff() {
        let spec = spec_json(&[
            ("plan", "done"),
            ("implement", "running"),
            ("test_review", "pending"),
        ]);
        assert_eq!(current_stage(&spec), Some(StageKind::Implement));
        let spec2 = spec_json(&[("plan", "done"), ("implement", "pending")]);
        assert_eq!(current_stage(&spec2), Some(StageKind::Implement));
        let mut o = BTreeMap::new();
        o.insert(
            StageKind::Plan,
            StageBinding::from_shorthand("codex").unwrap(),
        );
        o.insert(
            StageKind::Implement,
            StageBinding::from_shorthand("claude").unwrap(),
        );
        retain_changed(&mut o, &spec);
        assert_eq!(o.len(), 1);
        assert!(o.contains_key(&StageKind::Implement));
        let text = format_pipeline(&spec);
        assert!(text.contains("implement · running · `codex`"), "{text}");
    }

    /// Fake `lark-cli event consume`: prints the ready marker, reports whether
    /// stdin stays open (`read` blocks until its timeout), then waits for SIGTERM.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn consumer_keeps_stdin_open_parses_ndjson_and_sigterms() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("starfane-lark-fake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let term_file = dir.join("term");
        let script = dir.join("fake-lark-cli");
        std::fs::write(
            &script,
            format!(
                "#!/bin/bash\ntrap 'echo term > {term}; exit 0' TERM\n\
                 echo \"[event] ready event_key=$3\" >&2\n\
                 t0=$(date +%s); read -t 2 x; rc=$(( $(date +%s) - t0 ))\n\
                 echo 'not json'\n\
                 echo \"{{\\\"rc\\\":$rc,\\\"args\\\":\\\"$*\\\"}}\"\n\
                 while :; do sleep 0.1; done\n",
                term = term_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let bin = script.to_string_lossy().into_owned();
        let task = tokio::spawn(async move { consume_once(&bin, CARD_EVENT, &tx).await });
        let ev = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("event in time")
            .expect("channel open");
        assert_eq!(ev.key, CARD_EVENT);
        // rc = seconds `read` blocked: 0 means stdin hit EOF (closed).
        assert!(ev.payload["rc"].as_i64().unwrap() >= 1, "{}", ev.payload);
        assert_eq!(
            ev.payload["args"],
            "event consume card.action.trigger --as bot"
        );
        task.abort();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !term_file.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(term_file.exists(), "child did not receive SIGTERM");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parse_custom_mute_durations_and_wall_clock_hhmm() {
        assert_eq!(
            parse_text_command("静音 45m").unwrap(),
            TextCommand::Mute { secs: 45 * 60 }
        );
        assert_eq!(
            parse_text_command("静音 3h").unwrap(),
            TextCommand::Mute { secs: 3 * 3600 }
        );
        assert_eq!(
            parse_text_command("静音 2d").unwrap(),
            TextCommand::Mute { secs: 2 * 86_400 }
        );
        assert!(parse_text_command("静音 8d").is_err());
        assert_eq!(
            parse_text_command("静音 23:30").unwrap(),
            TextCommand::MuteUntil {
                hour: 23,
                minute: 30
            }
        );
        assert_eq!(
            parse_text_command("mute 9：05").unwrap(),
            TextCommand::MuteUntil { hour: 9, minute: 5 }
        );
        assert!(parse_text_command("静音 24:00").is_err());
        assert!(parse_text_command("静音 12:60").is_err());

        // Timezone offset parsing
        assert_eq!(parse_tz_offset("+0800"), Some(8 * 3600));
        assert_eq!(parse_tz_offset("-0530"), Some(-(5 * 3600 + 30 * 60)));
        assert_eq!(parse_tz_offset("bad"), None);

        // Wall-clock resolution in UTC+8:
        // 2026-01-01 12:00:00 UTC == 2026-01-01 20:00:00 +08:00
        let now_ms = 1_767_268_800_000u64;
        let tz = 8 * 3600;
        // 23:30 local is 3h30m in the future (same day).
        let same_day = resolve_hhmm_until_ms(23, 30, now_ms, tz);
        assert_eq!(same_day - now_ms, (3 * 3600 + 30 * 60) * 1000);
        // 08:30 local has already passed today (20:00), so it rolls to tomorrow (+12h30m).
        let next_day = resolve_hhmm_until_ms(8, 30, now_ms, tz);
        assert_eq!(next_day - now_ms, (12 * 3600 + 30 * 60) * 1000);
    }

    #[tokio::test]
    async fn same_session_notices_group_into_continuous_feishu_thread_and_fallback() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "starfane-lark-thread-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log_file = dir.join("calls.log");
        let count_file = dir.join("count");
        let fail_reply_flag = dir.join("fail_reply");
        let script = dir.join("fake-lark-cli");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/bash
set -e
LOG="{log}"
CNT="{cnt}"
FAIL="{fail}"
n=0
if [ -f "$CNT" ]; then n=$(cat "$CNT"); fi
n=$((n + 1))
echo "$n" > "$CNT"
echo "$*" >> "$LOG"
if [ "$2" = "+messages-reply" ] && [ -f "$FAIL" ]; then
  echo "root card deleted" >&2
  exit 1
fi
echo "{{\"data\":{{\"message_id\":\"om_msg_${{n}}\"}}}}"
"#,
                log = log_file.display(),
                cnt = count_file.display(),
                fail = fail_reply_flag.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cfg = crate::config::StarfaneConfig {
            feishu: FeishuConfig {
                enabled: true,
                lark_cli: script.to_string_lossy().into_owned(),
                chat_id: "oc_main".into(),
                allow_open_ids: vec!["ou_me".into()],
                allow_chat_ids: vec![],
                topic_mode: false,
                overflow_mode: OverflowMode::Cards,
                p2p_fallback_enabled: false,
                ..FeishuConfig::default()
            },
            ..Default::default()
        };
        let core = Core::new(&crate::DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg.clone(),
            foreground: true,
        })
        .unwrap();
        let lark = Arc::new(LarkCli::new(&cfg.feishu));
        let mut adapter = Adapter {
            core: core.clone(),
            lark,
            cfg: cfg.feishu.clone(),
            seen: Dedupe::new(64),
            paged_outputs: PagedOutputs::default(),
        };

        let target = crate::notice::SessionReplyTarget::basic(
            SessionId::new("sess-thread-1"),
            Some(PaneId::new("%11")),
            Some("main-dev".into()),
            starfane_proto::AgentKind::Claude,
        );
        let mk_notice = |key: &str| Notice {
            key: key.into(),
            kind: NoticeKind::TurnComplete,
            title: "完成".into(),
            body_md: "ok".into(),
            pipeline_id: None,
            session_id: Some(SessionId::new("sess-thread-1")),
            review_id: None,
            actions: vec![],
            binding_form: vec![],
            reply_session: Some(target.clone()),
            target_chat_override: None,
        };

        // 1st notice: no existing thread → sends top-level card (om_msg_1) and records thread root.
        adapter.on_notice(mk_notice("n1")).await;
        assert_eq!(
            core.feishu_session_thread(&SessionId::new("sess-thread-1"))
                .as_deref(),
            Some("om_msg_1")
        );
        assert_eq!(
            core.session_for_feishu_message("om_msg_1")
                .map(|t| t.session_id),
            Some(SessionId::new("sess-thread-1"))
        );

        // 2nd notice: existing root om_msg_1 → replies in thread (+messages-reply --reply-in-thread).
        adapter.on_notice(mk_notice("n2")).await;
        assert_eq!(
            core.feishu_session_thread(&SessionId::new("sess-thread-1"))
                .as_deref(),
            Some("om_msg_1")
        );
        assert_eq!(
            core.session_for_feishu_message("om_msg_2")
                .map(|t| t.session_id),
            Some(SessionId::new("sess-thread-1"))
        );

        // 3rd notice: simulate deleted root card → reply fails, falls back to top-level send_card
        // and refreshes thread root to the newly created top-level message id.
        std::fs::write(&fail_reply_flag, "1").unwrap();
        adapter.on_notice(mk_notice("n3")).await;
        assert_eq!(
            core.feishu_session_thread(&SessionId::new("sess-thread-1"))
                .as_deref(),
            Some("om_msg_4")
        );

        let calls = std::fs::read_to_string(&log_file).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(lines.len(), 4, "calls:\n{calls}");
        assert!(lines[0].contains("+messages-send"), "{}", lines[0]);
        assert!(
            lines[1].contains("+messages-reply")
                && lines[1].contains("--message-id om_msg_1")
                && lines[1].contains("--reply-in-thread"),
            "{}",
            lines[1]
        );
        assert!(lines[2].contains("+messages-reply"), "{}", lines[2]);
        assert!(lines[3].contains("+messages-send"), "{}", lines[3]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_card_value_supports_short_compliant_and_legacy_form_names() {
        for (name, expected_op, expected_pid, expected_sid) in [
            ("rs_abcd1234", "reply_session", None, None),
            ("rs_abcd1234_agy-42", "reply_session", None, Some("agy-42")),
            ("bc_abcd1234", "confirm_pipeline", None, None),
            ("bc_abcd1234_P-1", "confirm_pipeline", Some("P-1"), None),
        ] {
            let payload = json!({
                "operator_id": "ou_me",
                "message_id": "om_card",
                "action_tag": "button",
                "action_name": name,
                "form_value": "{\"reply_text\":\"继续\"}"
            });
            let act = extract_card_action(&payload).expect("extract_card_action");
            let val = resolve_card_value(&act).expect("resolve_card_value");
            assert_eq!(val.op, expected_op, "name={name}");
            assert_eq!(val.nonce, "abcd1234", "name={name}");
            assert_eq!(val.pipeline_id.as_deref(), expected_pid, "name={name}");
            assert_eq!(val.session_id.as_deref(), expected_sid, "name={name}");
        }
    }

    #[test]
    fn build_notice_cards_keeps_5000_chars_in_one_card_and_splits_30000_chars_losslessly() {
        let target = crate::notice::SessionReplyTarget::basic(
            SessionId::new("7d7da2f3-b998-4a47-a6ce-c34175f0dba7"),
            Some(PaneId::new("mac-xiling:%41")),
            Some("opensource-nikon-apk".into()),
            starfane_proto::AgentKind::Agy,
        );

        // 1. 5000+ chars (~8KB) -> single concise card with full text inside panel.
        let msg_5k = format!("总结第一行\n{}", "排查记录条目 ABCDEFGH。\n".repeat(320));
        assert!(msg_5k.chars().count() > 5000);
        let n_5k = Notice {
            key: "k-5k".into(),
            kind: NoticeKind::TurnComplete,
            title: "✅ 5k 测试".into(),
            body_md: format!(
                "**窗口**：nikon-apk\n**状态**：回合结束\n\n**最后一轮输出**：\n{msg_5k}"
            ),
            pipeline_id: None,
            session_id: Some(target.session_id.clone()),
            review_id: None,
            actions: vec![],
            binding_form: vec![],
            reply_session: Some(target.clone()),
            target_chat_override: None,
        };
        let cards_5k = build_notice_cards(&n_5k, &mut counter());
        assert_eq!(cards_5k.len(), 1);
        assert!(cards_5k[0].to_string().len() < 28_000);
        assert!(cards_5k[0].to_string().contains(&format!(
            "展开最后一轮输出（{} 字）",
            msg_5k.trim().chars().count()
        )));

        // 2. 30,000 ASCII chars + fenced code block -> split losslessly across continuation cards,
        // preserving fenced code blocks across card boundaries and keeping primary reply_form.
        let mut msg_30k = String::from("结论头\n```rust\n");
        for i in 0..850 {
            msg_30k.push_str(&format!(
                "let line_{i:04} = \"check workspace protobuf wire\";\n"
            ));
        }
        msg_30k.push_str("```\n收尾总结 END_30K");
        assert!(msg_30k.len() > MAX_CARD_BODY_BYTES * 2);

        let n_30k = Notice {
            key: "k-30k".into(),
            kind: NoticeKind::TurnComplete,
            title: "✅ 30k 测试".into(),
            body_md: format!(
                "**窗口**：nikon-apk\n**状态**：回合结束\n\n**最后一轮输出**：\n{msg_30k}"
            ),
            pipeline_id: None,
            session_id: Some(target.session_id.clone()),
            review_id: None,
            actions: vec![],
            binding_form: vec![],
            reply_session: Some(target),
            target_chat_override: None,
        };
        let cards_30k = build_notice_cards(&n_30k, &mut counter());
        assert!(cards_30k.len() >= 3, "cards={}", cards_30k.len());
        let primary_elems = cards_30k[0]["body"]["elements"].as_array().unwrap();
        assert!(primary_elems.iter().any(|e| e["tag"] == "form"));

        let mut panel_texts = Vec::new();
        for (idx, card) in cards_30k.iter().enumerate() {
            let serialized = card.to_string();
            assert!(
                serialized.len() < 28_000,
                "card {idx} serialized len {} >= 28000",
                serialized.len()
            );
            let panel = card["body"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["tag"] == "collapsible_panel")
                .expect("every card has collapsible_panel");
            assert_eq!(panel["expanded"], false);
            let mut card_md = String::new();
            for m in panel["elements"].as_array().unwrap() {
                let s = m["content"].as_str().unwrap();
                // Each markdown element has balanced ``` fences.
                assert_eq!(
                    s.lines()
                        .filter(|l| l.trim_start().starts_with("```"))
                        .count()
                        % 2,
                    0,
                    "unbalanced code fence inside card {idx} element"
                );
                card_md.push_str(s);
            }
            panel_texts.push(card_md);
        }
        let joined = panel_texts.join("\n");
        assert!(joined.contains("结论头"));
        assert!(joined.contains("line_0400"));
        assert!(joined.contains("line_0849"));
        assert!(joined.contains("收尾总结 END_30K"));

        // 3. Long base idempotency keys still yield distinct <= 50 byte continuation keys.
        let long_base = "x".repeat(70);
        let k2 = continuation_idempotency_key(&long_base, 2);
        let k3 = continuation_idempotency_key(&long_base, 3);
        assert!(k2.len() <= MAX_IDEMPOTENCY_KEY);
        assert!(k3.len() <= MAX_IDEMPOTENCY_KEY);
        assert_ne!(k2, k3);
        assert!(k2.ends_with("-p2"));
        assert!(k3.ends_with("-p3"));
    }

    #[test]
    fn inspect_dispatch_report_detects_failed_and_unconfirmed_delivery() {
        assert_eq!(
            inspect_dispatch_report(&json!({"level": "l2_inject", "status": "delivered"})),
            Ok(DispatchOutcome::Delivered)
        );
        assert_eq!(
            inspect_dispatch_report(&json!({"level": "l1_codex_queue", "status": "queued"})),
            Ok(DispatchOutcome::Delivered)
        );
        assert_eq!(
            inspect_dispatch_report(&json!({
                "level": "l2_inject",
                "status": "unconfirmed",
                "gate": {"detail": "paste timeout"}
            })),
            Ok(DispatchOutcome::Unconfirmed(Some("paste timeout".into())))
        );
        let err = inspect_dispatch_report(&json!({
            "level": "l2_inject",
            "status": "failed",
            "gate": {"detail": "pane %99 blocked by permission prompt"}
        }))
        .unwrap_err();
        assert!(err.contains("pane %99 blocked"), "{err}");
    }

    #[test]
    fn parse_reply_target_accepts_remote_qualified_pane() {
        assert_eq!(
            parse_text_command("回复 mac-xiling:%41 继续编译"),
            Ok(TextCommand::Reply {
                target: Some(ReplyTarget::Pane(PaneId::new("mac-xiling:%41"))),
                text: "继续编译".into()
            })
        );
        assert_eq!(parse_reply_target("bad host:%41").unwrap(), None);
        assert_eq!(parse_reply_target("mac-xiling:%abc").unwrap(), None);
    }

    #[tokio::test]
    async fn on_notice_multi_card_continuation_and_card_reply_by_message_id() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "starfane-lark-cont-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log_file = dir.join("calls.log");
        let count_file = dir.join("count");
        let script = dir.join("fake-lark-cli");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/bash
set -e
LOG="{log}"
CNT="{cnt}"
n=0
if [ -f "$CNT" ]; then n=$(cat "$CNT"); fi
n=$((n + 1))
echo "$n" > "$CNT"
echo "$*" >> "$LOG"
echo "{{\"data\":{{\"message_id\":\"om_c_${{n}}\"}}}}"
"#,
                log = log_file.display(),
                cnt = count_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cfg = crate::config::StarfaneConfig {
            feishu: FeishuConfig {
                enabled: true,
                lark_cli: script.to_string_lossy().into_owned(),
                chat_id: "oc_main".into(),
                allow_open_ids: vec!["ou_me".into()],
                allow_chat_ids: vec![],
                topic_mode: false,
                overflow_mode: OverflowMode::Cards,
                p2p_fallback_enabled: false,
                ..FeishuConfig::default()
            },
            ..Default::default()
        };
        let core = Core::new(&crate::DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg.clone(),
            foreground: true,
        })
        .unwrap();
        let lark = Arc::new(LarkCli::new(&cfg.feishu));
        let mut adapter = Adapter {
            core: core.clone(),
            lark,
            cfg: cfg.feishu.clone(),
            seen: Dedupe::new(64),
            paged_outputs: PagedOutputs::default(),
        };

        let target = crate::notice::SessionReplyTarget::basic(
            SessionId::new("7d7da2f3-b998-4a47-a6ce-c34175f0dba7"),
            Some(PaneId::new("%99991")),
            Some("opensource-nikon-apk".into()),
            starfane_proto::AgentKind::Agy,
        );
        let long_body = format!(
            "**窗口**：opensource-nikon-apk\n**状态**：回合结束\n\n**最后一轮输出**：\n{}",
            "详细输出记录正文行 1234567890。\n".repeat(600)
        );
        assert!(long_body.len() > MAX_CARD_BODY_BYTES);
        let notice = Notice {
            key: "7d7da2f3-TurnComplete-1795900000".into(),
            kind: NoticeKind::TurnComplete,
            title: "✅ agy · opensource-nikon-apk (%99991) 本轮完成".into(),
            body_md: long_body,
            pipeline_id: None,
            session_id: Some(target.session_id.clone()),
            review_id: None,
            actions: vec![],
            binding_form: vec![],
            reply_session: Some(target.clone()),
            target_chat_override: None,
        };
        adapter.on_notice(notice).await;

        // Primary card -> om_c_1, continuation card -> om_c_2 (both mapped to session).
        assert_eq!(
            core.session_for_feishu_message("om_c_1")
                .map(|t| t.session_id),
            Some(target.session_id.clone())
        );
        assert_eq!(
            core.session_for_feishu_message("om_c_2")
                .map(|t| t.session_id),
            Some(target.session_id.clone())
        );

        // Card form submit uses compliant short action_name `rs_abcd1234` + `message_id`.
        // Because pane %99991 does not exist locally, dispatch must fail honestly (NEVER send
        // "✅ 已转发给 Agent") AND still keep the confirmation message mapped to the session!
        adapter
            .on_card(&json!({
                "event_id": "ev_card_1",
                "operator_id": "ou_me",
                "chat_id": "oc_main",
                "message_id": "om_c_1",
                "action_tag": "button",
                "action_name": "rs_abcd1234",
                "form_value": "{\"reply_text\":\"继续检查\"}"
            }))
            .await;

        let calls = std::fs::read_to_string(&log_file).unwrap();
        assert!(calls.contains("+messages-send"), "{calls}");
        assert!(
            calls.contains("-p2"),
            "missing distinct continuation key:\n{calls}"
        );
        assert!(
            calls.contains("❌ 转发给 agy · opensource-nikon-apk (%99991) 失败"),
            "{calls}"
        );
        assert!(
            !calls.contains("已转发给 agy"),
            "must not claim success on failed dispatch:\n{calls}"
        );
        assert_eq!(
            core.session_for_feishu_message("om_c_3")
                .map(|t| t.session_id),
            Some(target.session_id)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn setup_mock_topic_adapter(
        tag: &str,
        mut feishu_cfg_override: impl FnMut(&mut FeishuConfig),
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
        Core,
        Adapter,
    ) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("starfane-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_file = dir.join("calls.log");
        let count_file = dir.join("count");
        let fail_doc_flag = dir.join("fail_doc");
        let script = dir.join("fake-lark-cli");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/bash
set -e
LOG="{log}"
CNT="{cnt}"
FAIL_DOC="{fail_doc}"
n=0
if [ -f "$CNT" ]; then n=$(cat "$CNT"); fi
n=$((n + 1))
echo "$n" > "$CNT"
if [ "$1" = "docs" ] && [ "$2" = "+create" ]; then
  cat >/dev/null || true
  echo "CALL#$n|$*" >> "$LOG"
  if [ -f "$FAIL_DOC" ]; then
    echo "docs quota denied" >&2
    exit 1
  fi
  echo '{{"ok":true,"data":{{"document":{{"document_id":"docx_mock","url":"https://feishu.cn/docx/docx_mock"}}}}}}'
  exit 0
fi
if [ "$1" = "im" ] && [ "$2" = "messages" ] && [ "$3" = "patch" ]; then
  echo "CALL#$n|$*" >> "$LOG"
  echo '{{"code":0}}'
  exit 0
fi
prev=""
for arg in "$@"; do
  if [ "$prev" = "--file" ]; then
    test -f "$arg" || (echo "missing staged file: $arg" >&2; exit 2)
  fi
  prev="$arg"
done
echo "CALL#$n|$*" >> "$LOG"
echo "{{\"data\":{{\"message_id\":\"om_t_${{n}}\"}}}}"
"#,
                log = log_file.display(),
                cnt = count_file.display(),
                fail_doc = fail_doc_flag.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut fcfg = FeishuConfig {
            enabled: true,
            lark_cli: script.to_string_lossy().into_owned(),
            chat_id: "oc_topic_main".into(),
            allow_open_ids: vec!["ou_me".into()],
            allow_chat_ids: vec!["oc_topic_main".into()],
            topic_mode: true,
            thread_scope: crate::config::ThreadScope::Pane,
            overflow_mode: OverflowMode::Web,
            web_base_url: "http://10.144.144.2:7878".into(),
            p2p_fallback_enabled: true,
            ..FeishuConfig::default()
        };
        feishu_cfg_override(&mut fcfg);
        let cfg = crate::config::StarfaneConfig {
            feishu: fcfg.clone(),
            ..Default::default()
        };
        let core = Core::new(&crate::DaemonConfig {
            socket: dir.join("starfane.sock"),
            state_dir: dir.join("state"),
            web_dir: None,
            config: cfg,
            foreground: true,
        })
        .unwrap();
        let lark = Arc::new(LarkCli::new(&fcfg));
        let adapter = Adapter {
            core: core.clone(),
            lark,
            cfg: fcfg,
            seen: Dedupe::new(64),
            paged_outputs: PagedOutputs::default(),
        };
        (dir, log_file, fail_doc_flag, core, adapter)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn topic_mode_pane_anchor_creates_patches_and_reuses_across_clear() {
        let (dir, log_file, _, core, mut adapter) =
            setup_mock_topic_adapter("topic-anchor", |_| {});
        let mut target = crate::notice::SessionReplyTarget::basic(
            SessionId::new("sess-a"),
            Some(PaneId::new("%51")),
            Some("main-dev".into()),
            AgentKind::Agy,
        );
        target.host_id = Some("local".into());
        target.cwd = Some("/tmp/repo".into());
        target.tmux_target = Some("main:dev.0".into());
        target.state_label = Some("空闲".into());

        let mk = |key: &str, t: &crate::notice::SessionReplyTarget, body: &str| Notice {
            key: key.into(),
            kind: NoticeKind::TurnComplete,
            title: "✅ agy · main-dev (%51) 本轮完成".into(),
            body_md: format!(
                "**窗口**：main-dev\n**状态**：回合结束\n\n**最后一轮输出**：\n{body}"
            ),
            pipeline_id: None,
            session_id: Some(t.session_id.clone()),
            review_id: None,
            actions: vec![],
            binding_form: vec![],
            reply_session: Some(t.clone()),
            target_chat_override: None,
        };

        // 1st notice -> creates anchor card (om_t_1) + in-thread reply (om_t_2).
        adapter.on_notice(mk("k1", &target, "已完成检查")).await;
        let thread_entry = core
            .notifier_thread("feishu", "pane:local:%51")
            .expect("anchor persisted");
        assert_eq!(thread_entry.root_message_id, "om_t_1");
        assert_eq!(thread_entry.active_session_id, SessionId::new("sess-a"));

        // 2nd notice with identical summary/state -> skips redundant patch, replies under om_t_1.
        adapter.on_notice(mk("k2", &target, "已完成检查")).await;

        // 3rd notice after `/clear` (new session_id on same pane `%51`, new state/summary) ->
        // patches om_t_1 in place and reuses the SAME topic root!
        let mut target_after_clear = target.clone();
        target_after_clear.session_id = SessionId::new("sess-b");
        target_after_clear.state_label = Some("等待审批".into());
        let mut n3 = mk("k3", &target_after_clear, "请确认继续修改");
        n3.kind = NoticeKind::Blocked;
        adapter.on_notice(n3).await;

        let updated = core
            .notifier_thread("feishu", "pane:local:%51")
            .expect("anchor still tracked");
        assert_eq!(updated.root_message_id, "om_t_1");
        assert_eq!(updated.active_session_id, SessionId::new("sess-b"));
        assert_eq!(
            core.resolve_feishu_thread_target("om_t_2")
                .map(|r| r.session_id),
            Some(SessionId::new("sess-a"))
        );

        // Verify thread_id in InboundMessage extracts and resolves to this topic's session.
        let inbound = extract_message(&json!({
            "message_id": "om_in_9",
            "chat_id": "oc_topic_main",
            "chat_type": "group",
            "thread_id": "om_t_1",
            "message_type": "text",
            "content": "{\"text\":\"继续\"}"
        }))
        .unwrap();
        assert_eq!(inbound.thread_id.as_deref(), Some("om_t_1"));
        assert_eq!(
            core.resolve_feishu_thread_target("om_t_1")
                .map(|r| r.session_id),
            Some(SessionId::new("sess-b"))
        );

        let calls = std::fs::read_to_string(&log_file).unwrap();
        let send_count = calls
            .lines()
            .filter(|l| l.contains("+messages-send"))
            .count();
        let patch_count = calls
            .lines()
            .filter(|l| l.contains("messages patch"))
            .count();
        assert_eq!(send_count, 1, "only 1 anchor send expected:\n{calls}");
        assert_eq!(patch_count, 1, "only 1 patch on change expected:\n{calls}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn topic_delivery_plan_three_tiers_and_overflow_modes() {
        let target = crate::notice::SessionReplyTarget::basic(
            SessionId::new("sess:with/special"),
            Some(PaneId::new("%1")),
            Some("demo".into()),
            AgentKind::Agy,
        );
        let mk = |body: &str| Notice {
            key: "n-tier".into(),
            kind: NoticeKind::TurnComplete,
            title: "✅ 输出测试".into(),
            body_md: format!("**窗口**：demo\n**状态**：回合结束\n\n**最后一轮输出**：\n{body}"),
            pipeline_id: None,
            session_id: Some(target.session_id.clone()),
            review_id: None,
            actions: vec![],
            binding_form: vec![],
            reply_session: Some(target.clone()),
            target_chat_override: None,
        };

        // Tier 1 (Short) -> inline markdown directly without `collapsible_panel`.
        let short_plan = build_topic_delivery_plan(
            &mk("编译全部通过。\n共修改 2 个文件。"),
            OverflowMode::Web,
            "http://10.144.144.2:7878",
            None,
            &[],
            &mut counter(),
        );
        let short_json = short_plan.primary_card.to_string();
        assert!(short_json.contains("编译全部通过"));
        assert!(!short_json.contains("collapsible_panel"));
        assert!(short_plan.paged_entry.is_none());

        // Tier 2 (Medium ~2k chars) -> 1 collapsed panel, no pagination buttons.
        let med_text = "检查条目 OK。\n".repeat(180);
        let med_plan = build_topic_delivery_plan(
            &mk(&med_text),
            OverflowMode::Web,
            "http://10.144.144.2:7878",
            None,
            &[],
            &mut counter(),
        );
        assert!(med_plan
            .primary_card
            .to_string()
            .contains("collapsible_panel"));
        assert!(!med_plan.primary_card.to_string().contains("expand_page"));
        assert!(med_plan.paged_entry.is_none());

        // Tier 3 (Oversized ~24k chars): Web mode -> Page 1 panel + expand_page + Web open_url.
        let huge_text = "长输出诊断记录 Line 0123456789 ABCDEFGHIJKLMNOPQRSTUVWXYZ。\n".repeat(380);
        assert!(huge_text.chars().count() > MEDIUM_OUTPUT_FOLD_CHARS);
        let web_plan = build_topic_delivery_plan(
            &mk(&huge_text),
            OverflowMode::Web,
            "http://10.144.144.2:7878",
            None,
            &[],
            &mut counter(),
        );
        let web_json = web_plan.primary_card.to_string();
        assert!(web_json.contains("expand_page"), "{web_json}");
        assert!(web_json.contains("展开第 2/"), "{web_json}");
        assert!(web_json.contains("http://10.144.144.2:7878/#/workspace/sess%3Awith%2Fspecial"));
        let (pid, entry) = web_plan.paged_entry.expect("paged entry recorded");
        let page2 = build_paged_output_card(&entry, &pid, 2, &mut counter()).unwrap();
        assert!(page2.to_string().contains("\"expanded\":true"));
        assert!(
            !page2["config"]["summary"]["content"]
                .as_str()
                .unwrap_or("")
                .is_empty(),
            "paged card must include config.summary.content"
        );

        // Attachment mode -> .md attachment payload produced cleanly.
        let att_plan = build_topic_delivery_plan(
            &mk(&huge_text),
            OverflowMode::Attachment,
            "",
            None,
            &[],
            &mut counter(),
        );
        let (fname, md) = att_plan.attachment_md.expect("attachment planned");
        assert!(fname.ends_with(".md"));
        assert!(md.contains("长输出诊断记录"));

        // Doc mode -> requests doc creation first, then embeds `open_url` when URL exists.
        let doc_req_plan = build_topic_delivery_plan(
            &mk(&huge_text),
            OverflowMode::Doc,
            "",
            None,
            &[],
            &mut counter(),
        );
        assert!(doc_req_plan.doc_request.is_some());
        let doc_done_plan = build_topic_delivery_plan(
            &mk(&huge_text),
            OverflowMode::Doc,
            "",
            Some("https://feishu.cn/docx/xyz"),
            &[],
            &mut counter(),
        );
        assert!(doc_done_plan
            .primary_card
            .to_string()
            .contains("https://feishu.cn/docx/xyz"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adapter_overflow_doc_fallback_and_expand_page_callback() {
        // 1. Doc mode with failing `docs +create` falls back cleanly to `.md` attachment upload.
        let (dir, log_file, fail_doc_flag, _core, mut adapter) =
            setup_mock_topic_adapter("doc-fallback", |c| {
                c.overflow_mode = OverflowMode::Doc;
            });
        std::fs::write(&fail_doc_flag, "1").unwrap();
        let mut target = crate::notice::SessionReplyTarget::basic(
            SessionId::new("sess-doc"),
            Some(PaneId::new("%77")),
            Some("docs".into()),
            AgentKind::Claude,
        );
        target.host_id = Some("local".into());
        let huge = "文档降级验证内容 XYZ1234567890。\n".repeat(420);
        let n_doc = Notice {
            key: "doc-fall-1".into(),
            kind: NoticeKind::TurnComplete,
            title: "✅ 文档降级测试".into(),
            body_md: format!("**窗口**：docs\n**状态**：回合结束\n\n**最后一轮输出**：\n{huge}"),
            pipeline_id: None,
            session_id: Some(target.session_id.clone()),
            review_id: None,
            actions: vec![],
            binding_form: vec![],
            reply_session: Some(target.clone()),
            target_chat_override: None,
        };
        adapter.on_notice(n_doc).await;
        let doc_calls = std::fs::read_to_string(&log_file).unwrap();
        assert!(doc_calls.contains("docs +create"), "{doc_calls}");
        assert!(
            doc_calls.contains("--file doc-fall-1.md"),
            "must fall back to staged .md file attachment:\n{doc_calls}"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // 2. Web mode + `expand_page` callback sends Page 2 card in-thread.
        let (dir2, log2, _, _core2, mut adapter2) = setup_mock_topic_adapter("expand-page", |c| {
            c.overflow_mode = OverflowMode::Web;
        });
        let n_web = Notice {
            key: "web-page-1".into(),
            kind: NoticeKind::TurnComplete,
            title: "✅ 分页回调测试".into(),
            body_md: format!("**窗口**：docs\n**状态**：回合结束\n\n**最后一轮输出**：\n{huge}"),
            pipeline_id: None,
            session_id: Some(target.session_id.clone()),
            review_id: None,
            actions: vec![],
            binding_form: vec![],
            reply_session: Some(target),
            target_chat_override: None,
        };
        adapter2.on_notice(n_web).await;
        let page_id = adapter2
            .paged_outputs
            .order
            .front()
            .expect("page entry stored")
            .clone();
        adapter2
            .on_card(&json!({
                "event_id": "ev_pg_2",
                "operator_id": "ou_me",
                "chat_id": "oc_topic_main",
                "message_id": "om_t_2",
                "action_tag": "button",
                "action_value": {
                    "starfane": 1,
                    "op": "expand_page",
                    "page_id": page_id,
                    "page": 2,
                    "nonce": "pgnonce2"
                }
            }))
            .await;
        let web_calls = std::fs::read_to_string(&log2).unwrap();
        assert!(
            web_calls.contains("第 2/") && web_calls.contains("+messages-reply"),
            "expected Page 2 card reply:\n{web_calls}"
        );
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn p2p_override_and_fallback_routing_stay_out_of_topic_group() {
        let (dir, log_file, _, core, mut adapter) = setup_mock_topic_adapter("p2p-route", |_| {});
        let mut p2p_target = crate::notice::SessionReplyTarget::basic(
            SessionId::new("sess-p2p-1"),
            Some(PaneId::new("%88")),
            Some("starfane-p2p".into()),
            AgentKind::Agy,
        );
        p2p_target.host_id = Some("local".into());
        core.set_feishu_p2p_fallback(FeishuP2pFallbackBinding {
            chat_id: "oc_p2p_chat".into(),
            pane_id: p2p_target.pane_id.clone(),
            session_id: p2p_target.session_id.clone(),
            updated_ms: 1000,
        });

        let n_p2p = Notice {
            key: "p2p-turn-1".into(),
            kind: NoticeKind::TurnComplete,
            title: "✅ agy · starfane-p2p (%88) 本轮完成".into(),
            body_md:
                "**窗口**：starfane-p2p\n**状态**：回合结束\n\n**最后一轮输出**：\n单聊助手已就绪"
                    .into(),
            pipeline_id: None,
            session_id: Some(p2p_target.session_id.clone()),
            review_id: None,
            actions: vec![],
            binding_form: vec![],
            reply_session: Some(p2p_target.clone()),
            target_chat_override: Some("oc_p2p_chat".into()),
        };
        adapter.on_notice(n_p2p).await;

        assert!(
            core.notifier_thread("feishu", "pane:local:%88").is_none(),
            "P2P notice must NOT create a Topic Group anchor"
        );
        assert_eq!(
            core.session_for_feishu_message("om_t_1")
                .map(|t| t.session_id),
            Some(p2p_target.session_id)
        );
        let calls = std::fs::read_to_string(&log_file).unwrap();
        assert!(calls.contains("--chat-id oc_p2p_chat"), "{calls}");
        assert!(!calls.contains("oc_topic_main"), "{calls}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn topic_test_card_uses_three_tier_layout() {
        let short =
            build_topic_test_card("短测试消息", OverflowMode::Web, "http://10.144.144.3:7878");
        let short_s = short.to_string();
        assert!(short_s.contains("短测试消息"), "{short_s}");
        assert!(
            !short_s.contains("collapsible_panel"),
            "short test card should render inline without collapsing:\n{short_s}"
        );

        let med = build_topic_test_card(
            &"中等测试输出内容一行。\n".repeat(120),
            OverflowMode::Web,
            "http://10.144.144.3:7878",
        );
        let med_s = med.to_string();
        assert!(med_s.contains("collapsible_panel"), "{med_s}");
        assert!(!med_s.contains("open_url"));

        let huge = build_topic_test_card(
            &"超长测试文本行 ABCDEFGH。\n".repeat(600),
            OverflowMode::Web,
            "http://10.144.144.3:7878",
        );
        let huge_s = huge.to_string();
        assert!(huge_s.contains("open_url"), "{huge_s}");
        assert!(huge_s.contains("http://10.144.144.3:7878/#/workspace"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unbound_group_topic_reply_returns_friendly_guidance() {
        let (dir, log_file, _, _core, mut adapter) =
            setup_mock_topic_adapter("unbound-topic", |_| {});
        let payload = json!({
            "message_id": "om_unbound_q1",
            "chat_id": "oc_topic_main",
            "chat_type": "group",
            "sender_id": "ou_me",
            "sender_type": "user",
            "message_type": "text",
            "root_id": "om_test_card_unmapped",
            "reply_to": "om_test_card_unmapped",
            "mentions": [{"key": "@_user_1", "name": "bot"}],
            "content": "{\"text\":\"@_user_1 你输出一个长文本试试呢\"}"
        });
        adapter.on_message(&payload).await;
        let calls = std::fs::read_to_string(&log_file).unwrap();
        assert!(
            calls.contains("当前话题尚未绑定具体 Agent 窗格"),
            "expected friendly guidance instead of syntax error:\n{calls}"
        );
        assert!(
            !calls.contains("无法识别的指令"),
            "must not emit raw syntax error on unbound topic reply:\n{calls}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn card_mentions_and_summaries_render_cleanly_across_card_builders() {
        assert_eq!(format_card_mentions(&[]), None);
        assert_eq!(
            format_card_mentions(&["  ".into(), "ou bad".into(), "ou<evil>".into()]),
            None
        );
        assert_eq!(
            format_card_mentions(&[" ou_me ".into(), "ou_me".into()]),
            Some("<at id=ou_me></at>".into())
        );
        assert_eq!(
            format_card_mentions(&["ou_1".into(), "ou_2".into(), "ou_1".into()]),
            Some("<at ids=ou_1,ou_2></at>".into())
        );
        assert_eq!(
            format_card_mentions(&["ou_1".into(), "ALL".into()]),
            Some("<at id=all></at>".into())
        );

        let long_summary = card_summary_text(
            "  ✅   agy · main-dev (%51)\n\t本轮完成  ",
            Some(&"详细检查通过 ".repeat(20)),
        );
        assert!(!long_summary.contains('\n'));
        assert!(!long_summary.contains('\t'));
        assert!(!long_summary.contains("  "));
        assert!(long_summary.chars().count() <= 100, "{long_summary}");
        assert!(long_summary.ends_with('…'), "{long_summary}");
        assert_eq!(
            card_summary_text("同标题", Some("同标题")),
            "同标题".to_string()
        );

        let target = crate::notice::SessionReplyTarget::basic(
            SessionId::new("sess-mention"),
            Some(PaneId::new("%15")),
            Some("main-dev".into()),
            AgentKind::Agy,
        );
        let mk_notice = |body_md: String| Notice {
            key: "n-mention".into(),
            kind: NoticeKind::TurnComplete,
            title: "✅ agy · main-dev (%15) 本轮完成".into(),
            body_md,
            pipeline_id: None,
            session_id: Some(target.session_id.clone()),
            review_id: None,
            actions: vec![],
            binding_form: vec![],
            reply_session: Some(target.clone()),
            target_chat_override: None,
        };

        // 1. Topic reply primary card with single ID (`<at id=ou_me></at>`), unescaped, with summary.
        let notice_with_head = mk_notice(
            "**窗口**：main-dev\n**状态**：回合结束\n\n**最后一轮输出**：\n已完成修复并验证通过"
                .into(),
        );
        let plan_single = build_topic_delivery_plan(
            &notice_with_head,
            OverflowMode::Cards,
            "http://10.144.144.2:7878",
            None,
            &["ou_me".into()],
            &mut counter(),
        );
        let top_single = plan_single.primary_card["body"]["elements"][0]["content"]
            .as_str()
            .unwrap();
        assert!(top_single.starts_with("<at id=ou_me></at> **窗口**：main-dev"));
        assert!(!top_single.contains("&lt;at"));
        let reply_summary = plan_single.primary_card["config"]["summary"]["content"]
            .as_str()
            .unwrap();
        assert!(!reply_summary.is_empty());
        assert!(
            reply_summary.contains("已完成修复并验证通过"),
            "{reply_summary}"
        );

        // 2. Multi-ID and `all` mentions, plus empty `compact_head` dedicated top markdown element.
        let notice_no_head = mk_notice("简单通知内容".into());
        let plan_multi = build_topic_delivery_plan(
            &notice_no_head,
            OverflowMode::Web,
            "",
            None,
            &["ou_1".into(), "ou_2".into()],
            &mut counter(),
        );
        assert_eq!(
            plan_multi.primary_card["body"]["elements"][0]["content"].as_str(),
            Some("<at ids=ou_1,ou_2></at>")
        );
        let plan_all = build_topic_delivery_plan(
            &notice_no_head,
            OverflowMode::Web,
            "",
            None,
            &["ou_1".into(), "all".into()],
            &mut counter(),
        );
        assert_eq!(
            plan_all.primary_card["body"]["elements"][0]["content"].as_str(),
            Some("<at id=all></at>")
        );

        // 3. Anchor card, continuation cards, and test cards carry `config.summary.content` and NO `<at ...>`.
        let (anchor, _) = build_pane_anchor_card(
            &target,
            NoticeKind::TurnComplete,
            Some("已完成修复"),
            "http://10.144.144.2:7878",
        );
        assert!(!anchor.to_string().contains("<at "));
        assert!(
            !anchor["config"]["summary"]["content"]
                .as_str()
                .unwrap_or("")
                .is_empty(),
            "anchor card must set config.summary.content"
        );

        let huge_notice = mk_notice(format!(
            "**窗口**：main-dev\n**状态**：回合结束\n\n**最后一轮输出**：\n{}",
            "分段输出校验记录 Line 0123456789。\n".repeat(450)
        ));
        let cards_plan = build_topic_delivery_plan(
            &huge_notice,
            OverflowMode::Cards,
            "",
            None,
            &["ou_me".into()],
            &mut counter(),
        );
        assert!(cards_plan
            .primary_card
            .to_string()
            .contains("<at id=ou_me></at>"));
        assert!(!cards_plan.continuation_cards.is_empty());
        for cont in &cards_plan.continuation_cards {
            assert!(!cont.to_string().contains("<at "));
            assert!(
                !cont["config"]["summary"]["content"]
                    .as_str()
                    .unwrap_or("")
                    .is_empty(),
                "continuation card must set config.summary.content"
            );
        }

        let test_card = build_test_card("测试 summary");
        assert!(!test_card["config"]["summary"]["content"]
            .as_str()
            .unwrap_or("")
            .is_empty());
        assert!(!test_card.to_string().contains("<at "));

        let topic_test = build_topic_test_card("测试 topic summary", OverflowMode::Web, "");
        assert!(!topic_test["config"]["summary"]["content"]
            .as_str()
            .unwrap_or("")
            .is_empty());
        assert!(!topic_test.to_string().contains("<at "));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn topic_p2p_and_thread_replies_enforce_mention_and_summary_rules() {
        let target = crate::notice::SessionReplyTarget::basic(
            SessionId::new("sess-routing-1"),
            Some(PaneId::new("%61")),
            Some("main-dev".into()),
            AgentKind::Agy,
        );
        let mk_notice = |key: &str, p2p_chat: Option<&str>| Notice {
            key: key.into(),
            kind: NoticeKind::TurnComplete,
            title: "✅ agy · main-dev (%61) 本轮完成".into(),
            body_md:
                "**窗口**：main-dev\n**状态**：回合结束\n\n**最后一轮输出**：\n已跑通端到端测试"
                    .into(),
            pipeline_id: None,
            session_id: Some(target.session_id.clone()),
            review_id: None,
            actions: vec![],
            binding_form: vec![],
            reply_session: Some(target.clone()),
            target_chat_override: p2p_chat.map(str::to_string),
        };

        // 1. Branch B (topic_mode = true): anchor (`+messages-send`) has NO `<at`, reply (`+messages-reply`) HAS `<at id=ou_me></at>`, both have `summary`.
        let (dir1, log1, _, _core1, mut adapter1) =
            setup_mock_topic_adapter("mention-branch-b", |_| {});
        adapter1.on_notice(mk_notice("b1", None)).await;
        let calls1 = std::fs::read_to_string(&log1).unwrap();
        let lines1: Vec<&str> = calls1.lines().collect();
        assert_eq!(lines1.len(), 2, "calls:\n{calls1}");
        assert!(lines1[0].contains("+messages-send"));
        assert!(!lines1[0].contains("<at "));
        assert!(lines1[0].contains("\"summary\":{\"content\":"));
        assert!(lines1[1].contains("+messages-reply"));
        assert!(lines1[1].contains("<at id=ou_me></at>"));
        assert!(lines1[1].contains("\"summary\":{\"content\":"));
        let _ = std::fs::remove_dir_all(&dir1);

        // 2. Branch B with `mention_in_topic_replies = false`: neither anchor nor reply contains `<at`.
        let (dir2, log2, _, _core2, mut adapter2) =
            setup_mock_topic_adapter("mention-disabled", |c| {
                c.mention_in_topic_replies = false;
            });
        adapter2.on_notice(mk_notice("b2", None)).await;
        let calls2 = std::fs::read_to_string(&log2).unwrap();
        assert!(
            !calls2.contains("<at "),
            "disabled mentions leaked:\n{calls2}"
        );
        let _ = std::fs::remove_dir_all(&dir2);

        // 3. Branch A (P2P target_chat_override): NEVER injects `<at`.
        let (dir3, log3, _, _core3, mut adapter3) = setup_mock_topic_adapter("mention-p2p", |c| {
            c.mention_open_ids = vec!["ou_team_1".into()];
        });
        adapter3.on_notice(mk_notice("a1", Some("oc_p2p_1"))).await;
        let calls3 = std::fs::read_to_string(&log3).unwrap();
        assert!(calls3.contains("oc_p2p_1"));
        assert!(
            !calls3.contains("<at "),
            "P2P override must not contain <at:\n{calls3}"
        );
        let _ = std::fs::remove_dir_all(&dir3);

        // 4. Branch C (`topic_mode = false` session thread): top-level `send_card` has NO `<at`,
        //    existing-thread `reply_card` injects `<at ids=ou_1,ou_2></at>` on primary only.
        let (dir4, log4, _, _core4, mut adapter4) =
            setup_mock_topic_adapter("mention-branch-c", |c| {
                c.topic_mode = false;
                c.mention_open_ids = vec!["ou_1".into(), "ou_2".into()];
            });
        adapter4.on_notice(mk_notice("c1", None)).await;
        adapter4.on_notice(mk_notice("c2", None)).await;
        let calls4 = std::fs::read_to_string(&log4).unwrap();
        let lines4: Vec<&str> = calls4.lines().collect();
        assert_eq!(lines4.len(), 2, "calls:\n{calls4}");
        assert!(lines4[0].contains("+messages-send"));
        assert!(!lines4[0].contains("<at "));
        assert!(lines4[1].contains("+messages-reply"));
        assert!(lines4[1].contains("<at ids=ou_1,ou_2></at>"));
        let _ = std::fs::remove_dir_all(&dir4);

        // 5. Branch C pipeline thread: initial top-level card has NO `<at`, reply under existing
        //    group pipeline thread injects `<at id=ou_me></at>`.
        let (dir5, log5, _, core5, mut adapter5) =
            setup_mock_topic_adapter("mention-branch-c-pipe", |_| {});
        let created = core5
            .handle(DaemonCommand::CreatePipeline {
                req: CreatePipelineReq {
                    playbook: PlaybookKind::Feature,
                    project_root: dir5.to_string_lossy().into_owned(),
                    goal: "test pipeline thread mentions".into(),
                    bindings: BTreeMap::new(),
                    options: None,
                    source: PipelineSource {
                        via: Via::Feishu,
                        utterance: None,
                        operator: Some("ou_me".into()),
                    },
                },
            })
            .await
            .unwrap();
        let pid = PipelineId::new(created["id"].as_str().unwrap());
        let mut pipe_notice = mk_notice("p1", None);
        pipe_notice.pipeline_id = Some(pid);
        pipe_notice.reply_session = None;
        adapter5.on_notice(pipe_notice.clone()).await;
        pipe_notice.key = "p2".into();
        adapter5.on_notice(pipe_notice).await;
        let calls5 = std::fs::read_to_string(&log5).unwrap();
        let lines5: Vec<&str> = calls5.lines().collect();
        assert_eq!(lines5.len(), 2, "calls:\n{calls5}");
        assert!(lines5[0].contains("+messages-send"));
        assert!(!lines5[0].contains("<at "));
        assert!(lines5[1].contains("+messages-reply"));
        assert!(lines5[1].contains("<at id=ou_me></at>"));
        let _ = std::fs::remove_dir_all(&dir5);

        // 6. Branch B Doc overflow mode retains `<at id=ou_me></at>` when rebuilding plan after doc creation.
        let (dir6, log6, _, _core6, mut adapter6) =
            setup_mock_topic_adapter("mention-doc-overflow", |c| {
                c.overflow_mode = OverflowMode::Doc;
            });
        let mut doc_notice = mk_notice("d1", None);
        doc_notice.body_md = format!(
            "**窗口**：main-dev\n**状态**：回合结束\n\n**最后一轮输出**：\n{}",
            "超长文档内容检查 Line 0123456789。\n".repeat(420)
        );
        adapter6.on_notice(doc_notice).await;
        let calls6 = std::fs::read_to_string(&log6).unwrap();
        let reply_line = calls6
            .lines()
            .find(|l| l.contains("+messages-reply"))
            .expect("expected reply under topic anchor");
        assert!(reply_line.contains("<at id=ou_me></at>"), "{reply_line}");
        assert!(
            reply_line.contains("https://feishu.cn/docx/docx_mock"),
            "{reply_line}"
        );
        let _ = std::fs::remove_dir_all(&dir6);
    }
}
