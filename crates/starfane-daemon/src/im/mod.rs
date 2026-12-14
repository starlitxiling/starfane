//! Bidirectional IM control plane for Slack Socket Mode and Discord Gateway v10 (Forum / Threads).
//!
//! Shares session/thread persistence (`notifier_threads`), Starfane's gated `DaemonCommand::Dispatch`
//! delivery pipeline, live TUI `ParsedInteractivePrompt` resolution, and strict `silent = true`
//! test-isolation controls across both adapters.

pub mod discord;
pub mod slack;

#[cfg(test)]
mod tests;

use crate::config::{NotifierConfig, NotifierKind};
use crate::core::state::NotifierThreadEntry;
use crate::core::Core;
use crate::notice::{Notice, NoticeKind, SessionReplyTarget};
use crate::notify::{resolve_secret_with_file, truncate_chars};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use starfane_proto::{
    AgentKind, ApiError, DaemonCommand, DispatchTarget, Effort, HostId, SessionId, SessionRecord,
    SessionState,
};
use starfane_tmux::{InteractivePromptKind, ParsedInteractivePrompt};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

const SNAP_DEFAULT_LINES: usize = 60;
const SNAP_MAX_LINES: usize = 200;
const POST_SEND_RECAPTURE_DELAY: Duration = Duration::from_millis(650);
const ACTION_REGISTRY_CAPACITY: usize = 512;
pub(crate) const MAX_INBOUND_ATTACHMENTS: usize = 5;
pub(crate) const MAX_INBOUND_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InboundImAttachmentKind {
    Image,
    File,
}

#[derive(Debug, Clone)]
pub(crate) struct InboundImAttachment {
    pub kind: InboundImAttachmentKind,
    pub url: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub size_bytes: Option<u64>,
    pub auth_bearer: Option<String>,
    pub source: &'static str,
}

/// Outbound notification routed by `Core::notify` / explicit IM bind to interactive IM adapters.
#[derive(Debug, Clone)]
pub struct ImOutboundNotice {
    pub targets: Vec<String>,
    pub notice: Notice,
    pub tmux_session: Option<String>,
    /// When `true` (explicit `/bind`, `/spawn`, or manual test), bypasses `silent = true`.
    pub force_deliver: bool,
}

/// Platform-normalized inbound message from Slack Socket Mode or Discord Gateway.
#[derive(Debug, Clone)]
pub(crate) struct InboundImMessage {
    pub user_id: String,
    /// Slack `thread_ts` or Discord thread/forum-post channel ID when inside an existing thread.
    pub thread_id: Option<String>,
    /// True when triggered via `/starfane` slash command or explicit `@bot` mention in the main channel.
    pub explicit_invocation: bool,
    pub text: String,
    pub attachments: Vec<InboundImAttachment>,
}

/// Platform-normalized button / interactive component callback.
#[derive(Debug, Clone)]
pub(crate) struct InboundImAction {
    pub user_id: String,
    pub action_id: String,
    pub action_value: Option<String>,
}

/// Structured result of executing a message or button action in `ImDispatcher`.
#[derive(Debug, Clone)]
pub(crate) struct ActionOutcome {
    pub summary: String,
    /// Updated prompt if another question/step immediately appeared on the live pane.
    pub next_prompt: Option<(SessionReplyTarget, ParsedInteractivePrompt)>,
    /// Target session when this action resolved a prompt card.
    pub resolved_target: Option<SessionReplyTarget>,
    pub is_cancel: bool,
}

/// Structured interactive button payload stored in `ActionRegistry` or Slack `value`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum ImActionPayload {
    PromptOption {
        session_id: String,
        opt_index: usize,
        active_index: usize,
        multi_select: bool,
        #[serde(default)]
        label: String,
    },
    PromptKey {
        session_id: String,
        key: String,
    },
    SessionSnap {
        session_id: String,
    },
    SessionStop {
        session_id: String,
    },
}

/// Bounded FIFO registry mapping compact `sf:a:<id>` component tokens to full `ImActionPayload`s
/// so Discord's 100-char `custom_id` limit never clips long remote session IDs.
#[derive(Default)]
pub(crate) struct ActionRegistry {
    next_seq: u64,
    entries: HashMap<String, ImActionPayload>,
    order: VecDeque<String>,
}

impl ActionRegistry {
    pub fn register(&mut self, payload: ImActionPayload) -> String {
        self.next_seq = self.next_seq.saturating_add(1);
        let token = format!("sf:a:{}", self.next_seq);
        self.order.push_back(token.clone());
        self.entries.insert(token.clone(), payload);
        while self.order.len() > ACTION_REGISTRY_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        token
    }

    pub fn resolve(&self, action_id: &str, action_value: Option<&str>) -> Option<ImActionPayload> {
        if let Some(raw) = action_value {
            if let Ok(parsed) = serde_json::from_str::<ImActionPayload>(raw) {
                return Some(parsed);
            }
        }
        if let Some(hit) = self.entries.get(action_id) {
            return Some(hit.clone());
        }
        decode_compact_action_id(action_id)
    }
}

/// Encode short fallback `custom_id` when no registry entry exists (e.g. across daemon restart).
pub(crate) fn encode_compact_or_registry(
    registry: &Arc<Mutex<ActionRegistry>>,
    payload: ImActionPayload,
) -> String {
    if let Some(compact) = encode_compact_action_id(&payload) {
        if compact.len() <= 96 {
            return compact;
        }
    }
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register(payload)
}

fn encode_compact_action_id(payload: &ImActionPayload) -> Option<String> {
    let raw = match payload {
        ImActionPayload::SessionSnap { session_id } => format!("sf:snap:{session_id}"),
        ImActionPayload::SessionStop { session_id } => format!("sf:stop:{session_id}"),
        ImActionPayload::PromptKey { session_id, key } => format!("sf:key:{key}:{session_id}"),
        ImActionPayload::PromptOption {
            session_id,
            opt_index,
            active_index,
            multi_select,
            ..
        } => {
            let m = u8::from(*multi_select);
            format!("sf:opt:{opt_index}:{active_index}:{m}:{session_id}")
        }
    };
    (raw.len() <= 96).then_some(raw)
}

fn decode_compact_action_id(raw: &str) -> Option<ImActionPayload> {
    if let Some(sid) = raw.strip_prefix("sf:snap:") {
        return (!sid.is_empty()).then(|| ImActionPayload::SessionSnap {
            session_id: sid.to_string(),
        });
    }
    if let Some(sid) = raw.strip_prefix("sf:stop:") {
        return (!sid.is_empty()).then(|| ImActionPayload::SessionStop {
            session_id: sid.to_string(),
        });
    }
    if let Some(rest) = raw.strip_prefix("sf:key:") {
        let (key, sid) = rest.split_once(':')?;
        if !key.is_empty() && !sid.is_empty() {
            return Some(ImActionPayload::PromptKey {
                session_id: sid.to_string(),
                key: key.to_string(),
            });
        }
    }
    if let Some(rest) = raw.strip_prefix("sf:opt:") {
        let parts: Vec<&str> = rest.splitn(4, ':').collect();
        if parts.len() == 4 {
            let opt_index = parts[0].parse().ok()?;
            let active_index = parts[1].parse().ok()?;
            let multi_select = parts[2] == "1";
            let sid = parts[3];
            if !sid.is_empty() {
                return Some(ImActionPayload::PromptOption {
                    session_id: sid.to_string(),
                    opt_index,
                    active_index,
                    multi_select,
                    label: String::new(),
                });
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImCommand {
    Help,
    Status,
    Snap {
        lines: Option<usize>,
    },
    Stop,
    Suspend,
    Wake,
    Spawn {
        agent: AgentKind,
        host: Option<String>,
        dir: Option<String>,
        tmux: Option<String>,
    },
    Bind {
        target: String,
    },
    Unbind,
    Mute {
        secs: Option<u64>,
    },
    Unmute,
}

#[derive(Debug, Clone)]
pub(crate) struct InboundReply {
    pub text: String,
    /// Set by `/spawn` or `/bind` so the transport immediately creates & binds a dedicated thread/post.
    pub opened_session: Option<(SessionReplyTarget, Option<String>)>,
}

/// Shared runtime binding a single configured Slack/Discord notifier to `Core`.
#[derive(Clone)]
pub(crate) struct ImDispatcher {
    pub core: Core,
    pub cfg: NotifierConfig,
    pub actions: Arc<Mutex<ActionRegistry>>,
}

impl ImDispatcher {
    pub fn new(core: Core, cfg: NotifierConfig) -> Self {
        Self {
            core,
            cfg,
            actions: Arc::new(Mutex::new(ActionRegistry::default())),
        }
    }

    pub fn is_user_allowed(&self, user_id: &str) -> bool {
        if self.cfg.allow_user_ids.is_empty() {
            return true;
        }
        let clean = user_id.trim();
        self.cfg
            .allow_user_ids
            .iter()
            .any(|allowed| allowed.trim() == clean)
    }

    pub fn thread_key_for_notice(&self, notice: &Notice) -> Option<String> {
        let sid = notice
            .session_id
            .as_ref()
            .or_else(|| notice.reply_session.as_ref().map(|r| &r.session_id))?;
        let host = notice
            .reply_session
            .as_ref()
            .and_then(|r| r.host_id.as_deref())
            .unwrap_or("local");
        let pane = notice
            .reply_session
            .as_ref()
            .and_then(|r| r.pane_id.as_ref());
        let tmux_target = notice
            .reply_session
            .as_ref()
            .and_then(|r| r.tmux_target.as_deref());
        Some(crate::core::compute_thread_key(
            self.cfg.thread_scope,
            host,
            pane,
            tmux_target,
            sid,
        ))
    }

    /// Enforce `silent = true` test-isolation gate: only forward notices when:
    /// 1) `silent == false`, OR
    /// 2) `outbound.force_deliver == true` (manual test or `/bind`), OR
    /// 3) the session's tmux session matches `test_tmux_sessions`, OR
    /// 4) this pane/session already has an active bound thread in `notifier_threads`.
    pub fn should_deliver_outbound(&self, outbound: &ImOutboundNotice) -> bool {
        if !self.cfg.enabled || !self.cfg.interactive {
            return false;
        }
        let id = self.cfg.id.trim();
        if !outbound.targets.iter().any(|t| t == id) {
            return false;
        }
        if !self.cfg.silent || outbound.force_deliver {
            return true;
        }
        if let Some(ref tsess) = outbound.tmux_session {
            if self
                .cfg
                .test_tmux_sessions
                .iter()
                .any(|allowed| allowed.trim() == tsess.trim())
            {
                return true;
            }
        }
        if let Some(tkey) = self.thread_key_for_notice(&outbound.notice) {
            if self.core.lookup_notifier_thread(id, &tkey).is_some() {
                return true;
            }
        }
        false
    }

    pub fn existing_thread(&self, notice: &Notice) -> Option<NotifierThreadEntry> {
        let sid = notice
            .session_id
            .as_ref()
            .or_else(|| notice.reply_session.as_ref().map(|r| &r.session_id))?;
        let tkey = self.thread_key_for_notice(notice)?;
        let host = notice
            .reply_session
            .as_ref()
            .and_then(|r| r.host_id.as_deref())
            .unwrap_or("local");
        let tmux_target = notice
            .reply_session
            .as_ref()
            .and_then(|r| r.tmux_target.as_deref());
        let resume_id = self.core.session_resume_id(sid);
        self.core.find_or_migrate_notifier_thread(
            self.cfg.id.trim(),
            &tkey,
            host,
            tmux_target,
            sid,
            resume_id.as_deref(),
        )
    }

    pub fn record_thread(
        &self,
        target: &SessionReplyTarget,
        chat_id: &str,
        root_message_id: &str,
        external_thread_id: &str,
        anchor_sig: &str,
    ) -> NotifierThreadEntry {
        let host = target.host_id.as_deref().unwrap_or("local");
        let thread_key = crate::core::compute_thread_key(
            self.cfg.thread_scope,
            host,
            target.pane_id.as_ref(),
            target.tmux_target.as_deref(),
            &target.session_id,
        );
        let now = now_ms();
        let created_ms = self
            .core
            .lookup_notifier_thread(self.cfg.id.trim(), &thread_key)
            .map(|e| e.created_ms)
            .unwrap_or(now);
        let entry = NotifierThreadEntry {
            notifier_id: self.cfg.id.trim().to_string(),
            thread_key,
            chat_id: chat_id.to_string(),
            root_message_id: root_message_id.to_string(),
            external_thread_id: (!external_thread_id.trim().is_empty())
                .then(|| external_thread_id.to_string()),
            active_session_id: target.session_id.clone(),
            pane_id: target.pane_id.clone(),
            tmux_target: target.tmux_target.clone(),
            resume_id: self.core.session_resume_id(&target.session_id),
            anchor_sig: anchor_sig.to_string(),
            created_ms,
            updated_ms: now,
        };
        self.core.upsert_notifier_thread(entry.clone());
        entry
    }

    pub fn thread_session(&self, thread_id: &str) -> Option<SessionReplyTarget> {
        let entry = self
            .core
            .find_notifier_thread_by_external_id(self.cfg.id.trim(), thread_id)?;
        self.core
            .resolve_session_reply_target_by_id(&entry.active_session_id)
            .or_else(|| {
                Some(SessionReplyTarget::basic(
                    entry.active_session_id.clone(),
                    entry.pane_id.clone(),
                    entry.tmux_target.clone(),
                    AgentKind::Claude,
                ))
            })
    }

    pub async fn handle_message(&self, msg: &InboundImMessage) -> Option<InboundReply> {
        if !self.is_user_allowed(&msg.user_id) {
            if msg.explicit_invocation {
                return Some(InboundReply {
                    text: "⛔ Unauthorized: your user ID is not in `allow_user_ids`.".into(),
                    opened_session: None,
                });
            }
            return None;
        }
        let clean = sanitize_im_text(&msg.text);
        if clean.is_empty() && msg.attachments.is_empty() {
            return None;
        }
        let bound_target = msg
            .thread_id
            .as_deref()
            .and_then(|tid| self.thread_session(tid));

        if !clean.is_empty() {
            if let Some(cmd_res) = try_parse_im_command(&clean) {
                match cmd_res {
                    Ok(cmd) => {
                        return Some(self.exec_command(cmd, msg, bound_target.as_ref()).await)
                    }
                    Err(usage) => {
                        return Some(InboundReply {
                            text: usage,
                            opened_session: None,
                        });
                    }
                }
            }
        }

        // Plain non-command text or attachments inside a bound session thread -> forward via 7-point safety gate.
        if let Some(target) = bound_target {
            if !msg.attachments.is_empty() {
                let inputs_dir = self.core.inputs_dir();
                let api_base = self.cfg.api_base_url.as_deref();
                let total = msg.attachments.len();
                let mut local_files: Vec<(String, PathBuf)> =
                    Vec::with_capacity(total.min(MAX_INBOUND_ATTACHMENTS));
                let mut kinds: Vec<InboundImAttachmentKind> =
                    Vec::with_capacity(total.min(MAX_INBOUND_ATTACHMENTS));
                for att in msg.attachments.iter().take(MAX_INBOUND_ATTACHMENTS) {
                    let local_path = match download_im_attachment(att, &inputs_dir, api_base).await
                    {
                        Ok(p) => p,
                        Err(err) => {
                            return Some(InboundReply {
                                text: format!("❌ Failed to download attachment: {err}"),
                                opened_session: None,
                            });
                        }
                    };
                    let stage_name = local_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("attachment.bin")
                        .to_string();
                    local_files.push((stage_name, local_path));
                    kinds.push(att.kind);
                }

                let staged_map = match self
                    .core
                    .stage_input_files_for_session(&target.session_id, &local_files)
                    .await
                {
                    Ok(m) => m,
                    Err(err) => {
                        return Some(InboundReply {
                            text: format!("❌ Failed to stage attachment(s): {}", err.message),
                            opened_session: None,
                        });
                    }
                };

                let mut lines: Vec<String> = Vec::with_capacity(local_files.len() + 1);
                for (kind, (_, local_path)) in kinds.iter().zip(local_files.iter()) {
                    let path_str = staged_map
                        .get(local_path)
                        .cloned()
                        .unwrap_or_else(|| local_path.display().to_string());
                    match kind {
                        InboundImAttachmentKind::Image => lines.push(format!("[图片: {path_str}]")),
                        InboundImAttachmentKind::File => lines.push(format!("[文件: {path_str}]")),
                    }
                }
                if !clean.is_empty() {
                    lines.push(clean);
                }
                let mut reply = self
                    .forward_prompt_to_session(&target, lines.join("\n"))
                    .await;
                if total > MAX_INBOUND_ATTACHMENTS {
                    reply.push_str(&format!(
                        " ({}/{total} attachments; max {MAX_INBOUND_ATTACHMENTS})",
                        local_files.len()
                    ));
                } else {
                    reply.push_str(&format!(" ({} attachment(s))", local_files.len()));
                }
                return Some(InboundReply {
                    text: reply,
                    opened_session: None,
                });
            }

            let reply = self.forward_prompt_to_session(&target, clean).await;
            return Some(InboundReply {
                text: reply,
                opened_session: None,
            });
        }

        // In the main channel (not inside a bound thread), ignore normal human chatter unless explicitly invoked.
        if msg.explicit_invocation {
            let text = if !msg.attachments.is_empty() {
                "ℹ️ Send images or files inside a bound session thread (or run `/bind <pane>` first).".to_string()
            } else {
                help_text()
            };
            return Some(InboundReply {
                text,
                opened_session: None,
            });
        }
        None
    }

    async fn exec_command(
        &self,
        cmd: ImCommand,
        msg: &InboundImMessage,
        bound: Option<&SessionReplyTarget>,
    ) -> InboundReply {
        let mut opened_session = None;
        let _ = msg;
        let text = match cmd {
            ImCommand::Help => help_text(),
            ImCommand::Status => {
                if let Some(t) = bound {
                    let live = self
                        .core
                        .resolve_session_reply_target_by_id(&t.session_id)
                        .unwrap_or_else(|| t.clone());
                    format!(
                        "**{}** · `{}` · `{}` · `{}`",
                        live.agent,
                        live.session_id,
                        live.pane_id.as_ref().map(|p| p.as_str()).unwrap_or("-"),
                        live.state_label.as_deref().unwrap_or("active"),
                    )
                } else {
                    let sessions = self.core.list_sessions(None, None, false, false);
                    format_status_summary(&sessions)
                }
            }
            ImCommand::Snap { lines } => {
                let Some(t) = bound else {
                    return InboundReply {
                        text: "ℹ️ Use `/snap` inside a bound session thread or run `/bind <pane>` first.".into(),
                        opened_session: None,
                    };
                };
                self.capture_snap_text(t, lines.unwrap_or(SNAP_DEFAULT_LINES))
                    .await
                    .unwrap_or_else(|e| format!("❌ Snap failed: {e}"))
            }
            ImCommand::Stop => {
                let Some(t) = bound else {
                    return InboundReply {
                        text: "ℹ️ Use `/stop` inside a bound session thread.".into(),
                        opened_session: None,
                    };
                };
                match self
                    .core
                    .send_session_keys(&t.session_id, &["C-c".to_string()], None, false)
                    .await
                {
                    Ok(_) => format!("🛑 Sent Ctrl+C to `{}`", t.session_id),
                    Err(e) => format!("❌ Stop failed: {}", e.message),
                }
            }
            ImCommand::Suspend => {
                let Some(t) = bound else {
                    return InboundReply {
                        text: "ℹ️ Use `/suspend` inside a bound session thread.".into(),
                        opened_session: None,
                    };
                };
                match self.core.suspend_session(&t.session_id, false).await {
                    Ok(_) => format!("💤 Suspended `{}`", t.session_id),
                    Err(e) => format!("❌ Suspend failed: {}", e.message),
                }
            }
            ImCommand::Wake => {
                let Some(t) = bound else {
                    return InboundReply {
                        text: "ℹ️ Use `/wake` inside a bound session thread.".into(),
                        opened_session: None,
                    };
                };
                match self.core.resume_session(&t.session_id).await {
                    Ok(_) => format!("⚡ Woke `{}`", t.session_id),
                    Err(e) => format!("❌ Wake failed: {}", e.message),
                }
            }
            ImCommand::Mute { secs } => {
                let until = Some(match secs {
                    Some(s) => now_ms().saturating_add(s * 1000),
                    None => crate::notify::INDEFINITE_MUTE_UNTIL_MS,
                });
                match self.core.set_channel_mute(self.cfg.id.trim(), until) {
                    Ok(_) => match secs {
                        Some(s) => {
                            format!("🔕 Muted `{}` for {}m", self.cfg.id.trim(), (s / 60).max(1))
                        }
                        None => {
                            format!("🔕 Muted `{}` until manually unmuted", self.cfg.id.trim())
                        }
                    },
                    Err(e) => format!("❌ Mute failed: {}", e.message),
                }
            }
            ImCommand::Unmute => match self.core.set_channel_mute(self.cfg.id.trim(), None) {
                Ok(_) => format!("🔔 Unmuted `{}`", self.cfg.id.trim()),
                Err(e) => format!("❌ Unmute failed: {}", e.message),
            },
            ImCommand::Unbind => {
                let Some(t) = bound else {
                    return InboundReply {
                        text: "ℹ️ Current thread is not bound to any session.".into(),
                        opened_session: None,
                    };
                };
                let host = t.host_id.as_deref().unwrap_or("local");
                let key = crate::core::compute_thread_key(
                    self.cfg.thread_scope,
                    host,
                    t.pane_id.as_ref(),
                    t.tmux_target.as_deref(),
                    &t.session_id,
                );
                self.core.remove_notifier_thread(self.cfg.id.trim(), &key);
                format!("🔌 Unbound `{}` from this thread.", t.session_id)
            }
            ImCommand::Bind { target } => {
                let Some((reply_target, summary)) = self.core.find_session_reply_target(&target)
                else {
                    return InboundReply {
                        text: format!("❌ Session or pane `{target}` not found."),
                        opened_session: None,
                    };
                };
                opened_session = Some((reply_target.clone(), summary));
                format!(
                    "📌 Bound **{}** (`{}` · `{}`)",
                    reply_target.agent,
                    reply_target.session_id,
                    reply_target
                        .pane_id
                        .as_ref()
                        .map(|p| p.as_str())
                        .unwrap_or("-"),
                )
            }
            ImCommand::Spawn {
                agent,
                host,
                dir,
                tmux,
            } => {
                let hid = host
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(HostId::new);
                let out = self
                    .core
                    .spawn_direct_session_with_options(
                        agent,
                        hid,
                        dir,
                        tmux,
                        None,
                        None::<Effort>,
                        None,
                        None,
                        None,
                        crate::core::discover::CodexSpawnOptions::default(),
                        None,
                        None,
                        false,
                        false,
                    )
                    .await;
                match out {
                    Ok(v) => {
                        let sid = v.get("session_id").and_then(Value::as_str).unwrap_or("");
                        let sid_obj = SessionId::new(sid);
                        if let Some(rt) = self.core.resolve_session_reply_target_by_id(&sid_obj) {
                            opened_session = Some((rt, None));
                        }
                        let resp_host = v.get("host_id").and_then(Value::as_str).unwrap_or("local");
                        let resp_pane = v
                            .get("pane_id")
                            .or_else(|| v.get("pane"))
                            .and_then(Value::as_str)
                            .unwrap_or("?");
                        let resp_cwd = v.get("cwd").and_then(Value::as_str).unwrap_or("?");
                        format!(
                            "🚀 Spawned **{agent}**\n- host: `{resp_host}` · pane: `{resp_pane}`\n- cwd: `{resp_cwd}`\n- session: `{sid}`"
                        )
                    }
                    Err(e) => format!("❌ Spawn `{agent}` failed: {}", e.message),
                }
            }
        };
        let _ = msg;
        InboundReply {
            text,
            opened_session,
        }
    }

    async fn forward_prompt_to_session(&self, target: &SessionReplyTarget, text: String) -> String {
        let res = self
            .core
            .handle(DaemonCommand::Dispatch {
                target: DispatchTarget::Session {
                    id: target.session_id.clone(),
                },
                text,
                attachments: Vec::new(),
                allow: Vec::new(),
                interactive: true,
            })
            .await;
        match res {
            Ok(report) => {
                let level = report.get("level").and_then(Value::as_str).unwrap_or("?");
                let status = report.get("status").and_then(Value::as_str).unwrap_or("?");
                if status == "failed" {
                    let reason = report
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("blocked by safety gate");
                    format!("⚠️ Delivery failed ({level}): {reason}")
                } else {
                    format!(
                        "📨 Delivered to `{}` ({level} · {status})",
                        target.session_id
                    )
                }
            }
            Err(e) => format!("❌ Dispatch error: {}", e.message),
        }
    }

    pub async fn handle_action(&self, act: &InboundImAction) -> ActionOutcome {
        if !self.is_user_allowed(&act.user_id) {
            return ActionOutcome {
                summary: "⛔ Unauthorized: user not in `allow_user_ids`.".into(),
                next_prompt: None,
                resolved_target: None,
                is_cancel: false,
            };
        }
        let Some(payload) = self
            .actions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resolve(&act.action_id, act.action_value.as_deref())
        else {
            return ActionOutcome {
                summary: "⚠️ Action expired or unknown (send `/snap` to inspect current pane)."
                    .into(),
                next_prompt: None,
                resolved_target: None,
                is_cancel: false,
            };
        };

        match payload {
            ImActionPayload::SessionSnap { session_id } => {
                let sid = SessionId::new(&session_id);
                let Some(target) = self.core.resolve_session_reply_target_by_id(&sid) else {
                    return ActionOutcome {
                        summary: format!("❌ Session `{session_id}` not found."),
                        next_prompt: None,
                        resolved_target: None,
                        is_cancel: false,
                    };
                };
                match self.capture_snap_text(&target, SNAP_DEFAULT_LINES).await {
                    Ok(txt) => ActionOutcome {
                        summary: txt,
                        next_prompt: None,
                        resolved_target: None,
                        is_cancel: false,
                    },
                    Err(e) => ActionOutcome {
                        summary: format!("❌ Snap failed: {e}"),
                        next_prompt: None,
                        resolved_target: None,
                        is_cancel: false,
                    },
                }
            }
            ImActionPayload::SessionStop { session_id } => {
                let sid = SessionId::new(&session_id);
                match self
                    .core
                    .send_session_keys(&sid, &["C-c".to_string()], None, false)
                    .await
                {
                    Ok(_) => ActionOutcome {
                        summary: format!("🛑 Sent Ctrl+C to `{session_id}`"),
                        next_prompt: None,
                        resolved_target: None,
                        is_cancel: false,
                    },
                    Err(e) => ActionOutcome {
                        summary: format!("❌ Stop failed: {}", e.message),
                        next_prompt: None,
                        resolved_target: None,
                        is_cancel: false,
                    },
                }
            }
            ImActionPayload::PromptOption {
                session_id,
                opt_index,
                active_index,
                multi_select,
                label,
            } => {
                let sid = SessionId::new(&session_id);
                let target = self
                    .core
                    .resolve_session_reply_target_by_id(&sid)
                    .unwrap_or_else(|| {
                        SessionReplyTarget::basic(sid.clone(), None, None, AgentKind::Claude)
                    });
                let live_prompt = self.capture_live_prompt(&target).await;
                let effective_active = live_prompt
                    .as_ref()
                    .map(|p| p.active_index)
                    .unwrap_or(active_index);
                let effective_multi = live_prompt
                    .as_ref()
                    .map(|p| p.multi_select)
                    .unwrap_or(multi_select);
                let mut keys = arrow_keys(effective_active, opt_index);
                keys.push(if effective_multi {
                    "Space".to_string()
                } else {
                    "Enter".to_string()
                });
                let chosen = live_prompt
                    .as_ref()
                    .and_then(|p| p.options.get(opt_index))
                    .map(|o| o.label.clone())
                    .filter(|s| !s.is_empty())
                    .or_else(|| (!label.trim().is_empty()).then_some(label))
                    .unwrap_or_else(|| format!("Option {}", opt_index + 1));
                self.finish_prompt_keys(target, keys, format!("{}. {chosen}", opt_index + 1), false)
                    .await
            }
            ImActionPayload::PromptKey { session_id, key } => {
                let raw_key = key.trim();
                if let Err(e) = starfane_tmux::validate_interactive_key(raw_key) {
                    return ActionOutcome {
                        summary: format!("❌ Invalid key `{raw_key}`: {e}"),
                        next_prompt: None,
                        resolved_target: None,
                        is_cancel: false,
                    };
                }
                let sid = SessionId::new(&session_id);
                let target = self
                    .core
                    .resolve_session_reply_target_by_id(&sid)
                    .unwrap_or_else(|| {
                        SessionReplyTarget::basic(sid.clone(), None, None, AgentKind::Claude)
                    });
                let is_cancel = raw_key == "Escape";
                let desc = match raw_key {
                    "Enter" => "↵ Confirm / Allow".to_string(),
                    "Escape" => "Cancel (Esc)".to_string(),
                    other => other.to_string(),
                };
                self.finish_prompt_keys(target, vec![raw_key.to_string()], desc, is_cancel)
                    .await
            }
        }
    }

    async fn finish_prompt_keys(
        &self,
        target: SessionReplyTarget,
        keys: Vec<String>,
        desc: String,
        is_cancel: bool,
    ) -> ActionOutcome {
        if let Err(e) = self
            .core
            .send_session_keys(&target.session_id, &keys, None, false)
            .await
        {
            return ActionOutcome {
                summary: format!("❌ Failed to send `{desc}`: {}", e.message),
                next_prompt: None,
                resolved_target: None,
                is_cancel: false,
            };
        }
        tokio::time::sleep(POST_SEND_RECAPTURE_DELAY).await;
        if let Some(next_prompt) = self.capture_live_prompt(&target).await {
            return ActionOutcome {
                summary: format!("✅ Sent: {desc}"),
                next_prompt: Some((target, next_prompt)),
                resolved_target: None,
                is_cancel: false,
            };
        }
        ActionOutcome {
            summary: format!("✅ Sent: {desc}"),
            next_prompt: None,
            resolved_target: Some(target),
            is_cancel,
        }
    }

    async fn capture_live_prompt(
        &self,
        target: &SessionReplyTarget,
    ) -> Option<ParsedInteractivePrompt> {
        let pane = target.pane_id.as_ref()?;
        let preview = self
            .core
            .capture_pane(
                pane,
                starfane_tmux::CaptureRequest {
                    lines: 45,
                    before_line: None,
                    all: false,
                },
            )
            .await
            .ok()?;
        starfane_tmux::parse_interactive_prompt(target.agent, &preview.text)
    }

    async fn capture_snap_text(
        &self,
        target: &SessionReplyTarget,
        lines: usize,
    ) -> Result<String, String> {
        let pane = target
            .pane_id
            .as_ref()
            .ok_or_else(|| format!("session `{}` has no pane", target.session_id))?;
        let preview = self
            .core
            .capture_pane(
                pane,
                starfane_tmux::CaptureRequest {
                    lines: lines.clamp(10, SNAP_MAX_LINES),
                    before_line: None,
                    all: false,
                },
            )
            .await
            .map_err(|e| e.message)?;
        let header = format!(
            "📸 `{}` ({})",
            target.session_id,
            target
                .tmux_label
                .as_deref()
                .or(target.tmux_target.as_deref())
                .unwrap_or(pane.as_str())
        );
        let body = truncate_chars(&preview.text, 1750);
        Ok(format!("{header}\n```\n{body}\n```"))
    }
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn arrow_keys(from_index: usize, to_index: usize) -> Vec<String> {
    if to_index >= from_index {
        vec!["Down".to_string(); to_index - from_index]
    } else {
        vec!["Up".to_string(); from_index - to_index]
    }
}

pub(crate) fn sanitize_im_text(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    // Strip leading @mention tokens like `<@U12345>` (Slack) or `<@12345>` / `<@!12345>` (Discord).
    while s.starts_with("<@") {
        if let Some(end) = s.find('>') {
            s = s[end + 1..].trim_start().to_string();
        } else {
            break;
        }
    }
    s.trim().to_string()
}

pub(crate) fn try_parse_im_command(raw: &str) -> Option<Result<ImCommand, String>> {
    let t = raw.trim();
    let stripped = t.strip_prefix('/').or_else(|| t.strip_prefix('!'))?;
    let mut parts = stripped.split_whitespace();
    let cmd = parts.next()?.to_ascii_lowercase();
    let rest: Vec<&str> = parts.collect();
    Some(match cmd.as_str() {
        "help" | "h" => Ok(ImCommand::Help),
        "status" | "st" => Ok(ImCommand::Status),
        "snap" => {
            if rest.is_empty() {
                Ok(ImCommand::Snap { lines: None })
            } else if let Ok(n) = rest[0].parse::<usize>() {
                Ok(ImCommand::Snap {
                    lines: Some(n.clamp(10, SNAP_MAX_LINES)),
                })
            } else {
                Err("Usage: `/snap [lines]` (10-200)".into())
            }
        }
        "stop" | "ctrlc" => Ok(ImCommand::Stop),
        "suspend" => Ok(ImCommand::Suspend),
        "wake" => Ok(ImCommand::Wake),
        "unbind" => Ok(ImCommand::Unbind),
        "unmute" => Ok(ImCommand::Unmute),
        "mute" => {
            if rest.is_empty() {
                Ok(ImCommand::Mute { secs: None })
            } else if let Some(secs) = parse_duration_secs(rest[0]) {
                Ok(ImCommand::Mute { secs: Some(secs) })
            } else {
                Err("Usage: `/mute [30m|2h|1d]`".into())
            }
        }
        "bind" => {
            if rest.is_empty() {
                Err("Usage: `/bind <pane_id|session_id>` (e.g. `/bind %58`)".into())
            } else {
                Ok(ImCommand::Bind {
                    target: rest.join(" "),
                })
            }
        }
        "spawn" => parse_spawn_args(&rest),
        _ => return None,
    })
}

fn parse_spawn_args(args: &[&str]) -> Result<ImCommand, String> {
    if args.is_empty() {
        return Err(
            "Usage: `/spawn <claude|codex|agy|dsh> [host=<h>] [dir=<path>] [tmux=<name>]`".into(),
        );
    }
    let agent = match args[0].to_ascii_lowercase().as_str() {
        "claude" => AgentKind::Claude,
        "codex" => AgentKind::Codex,
        "agy" => AgentKind::Agy,
        "dsh" => AgentKind::Dsh,
        other => {
            return Err(format!(
                "Unsupported agent `{other}`; use `claude`, `codex`, `agy`, or `dsh`"
            ));
        }
    };
    let mut host = None;
    let mut dir = None;
    let mut tmux = None;
    for tok in &args[1..] {
        if let Some(v) = tok.strip_prefix("host=") {
            host = Some(v.to_string());
        } else if let Some(v) = tok.strip_prefix("dir=") {
            dir = Some(v.to_string());
        } else if let Some(v) = tok.strip_prefix("tmux=") {
            tmux = Some(v.to_string());
        } else if dir.is_none() && (tok.starts_with('/') || tok.starts_with("~/")) {
            dir = Some((*tok).to_string());
        } else if host.is_none() {
            host = Some((*tok).to_string());
        }
    }
    Ok(ImCommand::Spawn {
        agent,
        host,
        dir,
        tmux,
    })
}

fn parse_duration_secs(tok: &str) -> Option<u64> {
    let t = tok.trim().to_ascii_lowercase();
    if let Some(m) = t.strip_suffix('m') {
        m.parse::<u64>().ok().map(|v| v * 60)
    } else if let Some(h) = t.strip_suffix('h') {
        h.parse::<u64>().ok().map(|v| v * 3600)
    } else if let Some(d) = t.strip_suffix('d') {
        d.parse::<u64>().ok().map(|v| v * 86400)
    } else {
        t.parse::<u64>().ok().map(|v| v * 60)
    }
}

pub(crate) fn help_text() -> String {
    [
        "**Starfane IM Control Commands**",
        "• `/status` — List active sessions (or inspect current thread)",
        "• `/spawn <claude|codex|agy|dsh> [host=..] [dir=..] [tmux=..]` — Launch a new session & bind its thread",
        "• `/bind <pane_or_session>` — Attach an existing session (e.g. `/bind %58`) to a thread",
        "• `/unbind` — Detach current thread without stopping the agent",
        "• `/snap [lines]` — Capture live tmux pane output",
        "• `/stop` · `/suspend` · `/wake` — Interrupt (`Ctrl+C`), hibernate, or resume bound session",
        "• `/mute [30m|2h]` · `/unmute` — Pause/resume notifications for this IM channel",
        "• Inside any bound thread, plain messages are sent directly to the agent through Starfane's safety gate.",
    ]
    .join("\n")
}

fn format_status_summary(sessions: &[SessionRecord]) -> String {
    if sessions.is_empty() {
        return "ℹ️ No active sessions.".into();
    }
    let mut lines = vec![format!("**Active Sessions ({})**", sessions.len())];
    for s in sessions.iter().take(15) {
        let pane = s.pane.as_ref().map(|p| p.as_str()).unwrap_or("-");
        let host = s.effective_host_id();
        let st = match s.state {
            SessionState::Working | SessionState::Starting => "🟢 working",
            SessionState::NeedsPermission | SessionState::NeedsInput => "⏸ waiting",
            SessionState::Suspended => "💤 suspended",
            SessionState::Idle | SessionState::Unknown => "⚪ idle",
            SessionState::Error => "❌ error",
            SessionState::Ended => "⚫ ended",
        };
        lines.push(format!(
            "• `{pane}` **{}** [{host}] {st} — `{}`",
            s.agent, s.session_id
        ));
    }
    if sessions.len() > 15 {
        lines.push(format!("_...and {} more_", sessions.len() - 15));
    }
    lines.join("\n")
}

pub(crate) fn status_badge(kind: NoticeKind) -> &'static str {
    match kind {
        NoticeKind::Blocked | NoticeKind::PlanApproval | NoticeKind::BindingConfirm => {
            "⏸ Approval / Action Needed"
        }
        NoticeKind::Error | NoticeKind::DeliveryUnconfirmed => "❌ Attention / Error",
        NoticeKind::TurnComplete | NoticeKind::FinalReport | NoticeKind::ReviewResult => {
            "✅ Ready / Complete"
        }
        NoticeKind::Progress | NoticeKind::TriageReady => "🟢 Running",
    }
}

pub(crate) fn session_thread_title(notice: &Notice) -> String {
    if let Some(ref rs) = notice.reply_session {
        let pane = rs
            .pane_id
            .as_ref()
            .map(|p| p.as_str())
            .unwrap_or(rs.session_id.as_str());
        let project = rs
            .cwd
            .as_deref()
            .and_then(|p| std::path::Path::new(p).file_name())
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("session");
        let label = format!("[{pane} · {}] {project}", rs.agent);
        return truncate_chars(&label, 95);
    }
    truncate_chars(&notice.title, 95)
}

pub(crate) fn format_session_meta_line(target: Option<&SessionReplyTarget>) -> String {
    let Some(t) = target else {
        return String::new();
    };
    let host = t
        .host_display_name
        .as_deref()
        .or(t.host_id.as_deref())
        .unwrap_or("local");
    let pane = t.pane_id.as_ref().map(|p| p.as_str()).unwrap_or("-");
    let cwd = t.cwd.as_deref().unwrap_or("-");
    format!(
        "agent: `{}` · host: `{}` · pane: `{}` · session: `{}`\ncwd: `{}`",
        t.agent, host, pane, t.session_id, cwd
    )
}

pub(crate) fn prompt_buttons_spec(
    registry: &Arc<Mutex<ActionRegistry>>,
    session_id: &SessionId,
    prompt: Option<&ParsedInteractivePrompt>,
) -> Vec<(String, String, bool)> {
    // Returns Vec<(custom_id_or_token, label, is_danger)>
    let mut btns = Vec::new();
    if let Some(p) = prompt {
        for opt in p.options.iter().take(3) {
            if opt.is_write_in {
                continue;
            }
            let aid = encode_compact_or_registry(
                registry,
                ImActionPayload::PromptOption {
                    session_id: session_id.as_str().to_string(),
                    opt_index: opt.index,
                    active_index: p.active_index,
                    multi_select: p.multi_select,
                    label: opt.label.clone(),
                },
            );
            let lbl = truncate_chars(&format!("{}. {}", opt.index + 1, opt.label), 60);
            btns.push((aid, lbl, false));
        }
        let esc_id = encode_compact_or_registry(
            registry,
            ImActionPayload::PromptKey {
                session_id: session_id.as_str().to_string(),
                key: "Escape".to_string(),
            },
        );
        btns.push((esc_id, "Cancel (Esc)".to_string(), true));
        if matches!(p.kind, InteractivePromptKind::Question) && btns.len() < 5 {
            let enter_id = encode_compact_or_registry(
                registry,
                ImActionPayload::PromptKey {
                    session_id: session_id.as_str().to_string(),
                    key: "Enter".to_string(),
                },
            );
            btns.push((enter_id, "Submit (Enter)".to_string(), false));
        }
    }
    if btns.len() < 4 {
        let snap_id = encode_compact_or_registry(
            registry,
            ImActionPayload::SessionSnap {
                session_id: session_id.as_str().to_string(),
            },
        );
        btns.push((snap_id, "Snap".to_string(), false));
    }
    if btns.len() < 5 {
        let stop_id = encode_compact_or_registry(
            registry,
            ImActionPayload::SessionStop {
                session_id: session_id.as_str().to_string(),
            },
        );
        btns.push((stop_id, "Stop (Ctrl+C)".to_string(), true));
    }
    btns
}

/// Execute `/api/notifiers/:id/test` for interactive Slack/Discord channels.
pub async fn send_test_for_config(nc: &NotifierConfig, text: &str) -> Result<String, ApiError> {
    match nc.kind {
        NotifierKind::Slack => slack::send_test(nc, text).await,
        NotifierKind::Discord => discord::send_test(nc, text).await,
        _ => Err(ApiError::bad_request(format!(
            "notifier {:?} does not support interactive IM test",
            nc.id
        ))),
    }
}

fn parse_http_scheme_host(url: &str) -> Option<(bool, String)> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let (is_https, rest) = trimmed
        .strip_prefix("https://")
        .map(|r| (true, r))
        .or_else(|| trimmed.strip_prefix("http://").map(|r| (false, r)))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = if authority.starts_with('[') {
        let end = authority.find(']')?;
        &authority[1..end]
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        if port_str.is_empty() || !port_str.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        h
    } else {
        authority
    };
    let clean_host = host.trim_end_matches('.').to_ascii_lowercase();
    (!clean_host.is_empty()).then_some((is_https, clean_host))
}

pub(crate) fn validate_im_attachment_url(
    att: &InboundImAttachment,
    api_base_url: Option<&str>,
) -> Result<(), String> {
    if att.url.contains(['\r', '\n', '\0']) {
        return Err("attachment URL contains control characters".into());
    }
    let (is_https, host) = parse_http_scheme_host(&att.url)
        .ok_or_else(|| "invalid attachment URL scheme or host".to_string())?;
    let api_base_host = api_base_url
        .and_then(parse_http_scheme_host)
        .map(|(_, h)| h);
    if api_base_host.as_deref() == Some(host.as_str()) {
        return Ok(());
    }
    if !is_https {
        return Err(format!(
            "refusing insecure non-HTTPS attachment URL host {host:?}"
        ));
    }
    let trusted = match att.source {
        "slack" => {
            host == "slack.com"
                || host == "files.slack.com"
                || host.ends_with(".slack.com")
                || host.ends_with(".slack-edge.com")
        }
        "discord" => {
            host == "cdn.discordapp.com"
                || host == "media.discordapp.net"
                || host.ends_with(".discordapp.com")
                || host.ends_with(".discordapp.net")
        }
        _ => false,
    };
    if !trusted {
        return Err(format!("untrusted {} attachment host {host:?}", att.source));
    }
    Ok(())
}

pub(crate) fn is_im_image_extension(name: &str) -> bool {
    name.rsplit('.').next().is_some_and(|ext| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
        )
    })
}

pub(crate) fn sanitize_im_filename(raw: Option<&str>) -> String {
    let base = raw
        .unwrap_or("")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .trim_start_matches('.');
    let mut clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    while clean.contains("..") {
        clean = clean.replace("..", ".");
    }
    let clean = clean.trim_matches('.').to_string();
    truncate_chars(&clean, 80)
}

pub(crate) async fn download_im_attachment(
    att: &InboundImAttachment,
    dest_dir: &Path,
    api_base_url: Option<&str>,
) -> Result<PathBuf, String> {
    validate_im_attachment_url(att, api_base_url)?;
    if let Some(sz) = att.size_bytes {
        if sz > MAX_INBOUND_ATTACHMENT_BYTES as u64 {
            return Err(format!(
                "attachment exceeds max size ({sz} bytes > {MAX_INBOUND_ATTACHMENT_BYTES})"
            ));
        }
    }

    let bytes = crate::notify::curl_download_bytes(
        &att.url,
        att.auth_bearer.as_deref(),
        MAX_INBOUND_ATTACHMENT_BYTES,
    )
    .await
    .map_err(|e| e.message)?;

    let sanitized = sanitize_im_filename(att.filename.as_deref());
    let lower_name = sanitized.to_ascii_lowercase();
    let expected_html = lower_name.ends_with(".html")
        || lower_name.ends_with(".htm")
        || att
            .content_type
            .as_deref()
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"));
    if att.source == "slack" && !expected_html {
        let prefix = String::from_utf8_lossy(&bytes[..bytes.len().min(64)])
            .trim_start()
            .to_ascii_lowercase();
        if prefix.starts_with("<!doctype html") || prefix.starts_with("<html") {
            return Err(
                "Slack returned an HTML login page instead of file bytes (verify Bot Token has the 'files:read' OAuth scope)"
                    .into(),
            );
        }
    }

    let nonce = starfane_proto::id::new_id("IM");
    let final_name = match att.kind {
        InboundImAttachmentKind::Image => {
            let has_img_ext = Path::new(&sanitized)
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| {
                    matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "png" | "jpg" | "jpeg" | "gif" | "webp"
                    )
                });
            if !sanitized.is_empty() && has_img_ext {
                format!("{}-{nonce}-{sanitized}", att.source)
            } else {
                let ext = crate::core::uploads::detect_image_magic(&bytes)
                    .map(|(_, e)| e)
                    .unwrap_or("bin");
                if sanitized.is_empty() {
                    format!("{}-img-{nonce}.{ext}", att.source)
                } else {
                    format!("{}-{nonce}-{sanitized}.{ext}", att.source)
                }
            }
        }
        InboundImAttachmentKind::File => {
            if sanitized.is_empty() {
                format!("{}-file-{nonce}.bin", att.source)
            } else {
                format!("{}-{nonce}-{sanitized}", att.source)
            }
        }
    };

    tokio::fs::create_dir_all(dest_dir)
        .await
        .map_err(|e| format!("create inputs dir {}: {e}", dest_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(dest_dir, std::fs::Permissions::from_mode(0o700))
            .await
            .map_err(|e| format!("chmod inputs dir {}: {e}", dest_dir.display()))?;
    }
    let final_path = dest_dir.join(&final_name);
    crate::store::write_private(&final_path, &bytes)
        .map_err(|e| format!("save attachment {}: {e}", final_path.display()))?;
    Ok(final_path)
}

#[allow(deprecated)]
pub(crate) fn ensure_rustls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub(crate) fn parse_ws_host_port(ws_url: &str) -> Option<(&str, u16)> {
    let rest = ws_url
        .strip_prefix("wss://")
        .or_else(|| ws_url.strip_prefix("https://"))
        .map(|s| (true, s))
        .or_else(|| {
            ws_url
                .strip_prefix("ws://")
                .or_else(|| ws_url.strip_prefix("http://"))
                .map(|s| (false, s))
        })?;
    let default_port = if rest.0 { 443 } else { 80 };
    let authority = rest.1.split(['/', '?']).next()?;
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.starts_with('[') {
        let end = host_port.find(']')?;
        let host = &host_port[1..end];
        let port = host_port[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(default_port);
        Some((host, port))
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        let port = p.parse::<u16>().unwrap_or(default_port);
        (!h.is_empty()).then_some((h, port))
    } else {
        (!host_port.is_empty()).then_some((host_port, default_port))
    }
}

pub(crate) fn host_matches_no_proxy(host: &str, no_proxy: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() {
        return false;
    }
    for raw in no_proxy.split(',') {
        let pat = raw.trim().to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if pat == "*" || h == pat {
            return true;
        }
        let suffix = pat.strip_prefix('.').unwrap_or(&pat);
        if h == suffix || h.ends_with(&format!(".{suffix}")) {
            return true;
        }
    }
    false
}

pub(crate) fn parse_http_proxy_addr(raw: &str) -> Option<(String, u16)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let after_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| (!trimmed.contains("://")).then_some(trimmed))?;
    let authority = after_scheme.split(['/', '?']).next()?;
    let hp = authority
        .rsplit_once('@')
        .map(|(_, v)| v)
        .unwrap_or(authority);
    if hp.starts_with('[') {
        let end = hp.find(']')?;
        let host = &hp[1..end];
        let port = hp[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(8080);
        Some((host.to_string(), port))
    } else if let Some((h, p)) = hp.rsplit_once(':') {
        let port = p.parse::<u16>().ok()?;
        (!h.is_empty()).then(|| (h.to_string(), port))
    } else {
        (!hp.is_empty()).then(|| (hp.to_string(), 8080))
    }
}

pub(crate) fn resolve_http_proxy_for_url(ws_url: &str) -> Option<(String, u16)> {
    let (host, _) = parse_ws_host_port(ws_url)?;
    let no_proxy = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .unwrap_or_default();
    if host_matches_no_proxy(host, &no_proxy) {
        return None;
    }
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            if let Some(addr) = parse_http_proxy_addr(&val) {
                return Some(addr);
            }
        }
    }
    None
}

pub(crate) async fn connect_ws_maybe_proxied(
    ws_url: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    String,
> {
    ensure_rustls_provider();
    if let Some((proxy_host, proxy_port)) = resolve_http_proxy_for_url(ws_url) {
        if let Some((target_host, target_port)) = parse_ws_host_port(ws_url) {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut tcp = tokio::time::timeout(
                Duration::from_secs(15),
                tokio::net::TcpStream::connect((proxy_host.as_str(), proxy_port)),
            )
            .await
            .map_err(|_| format!("proxy connect timed out ({proxy_host}:{proxy_port})"))?
            .map_err(|e| format!("proxy TCP connect ({proxy_host}:{proxy_port}): {e}"))?;

            let req = format!(
                "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\nProxy-Connection: keep-alive\r\n\r\n"
            );
            tcp.write_all(req.as_bytes())
                .await
                .map_err(|e| format!("proxy CONNECT write: {e}"))?;

            let mut buf = Vec::with_capacity(1024);
            let mut byte = [0u8; 1];
            tokio::time::timeout(Duration::from_secs(15), async {
                while buf.len() < 8192 {
                    let n = tcp
                        .read(&mut byte)
                        .await
                        .map_err(|e| format!("proxy CONNECT read: {e}"))?;
                    if n == 0 {
                        return Err("proxy closed connection before CONNECT response".to_string());
                    }
                    buf.push(byte[0]);
                    if buf.ends_with(b"\r\n\r\n") {
                        return Ok(());
                    }
                }
                Err("proxy CONNECT header exceeded 8 KiB".to_string())
            })
            .await
            .map_err(|_| "proxy CONNECT handshake timed out".to_string())??;

            let head = String::from_utf8_lossy(&buf);
            let status_ok = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|code| code.parse::<u16>().ok())
                .is_some_and(|code| (200..300).contains(&code));
            if !status_ok {
                return Err(format!(
                    "proxy CONNECT rejected: {}",
                    head.lines().next().unwrap_or("")
                ));
            }
            let (ws, _) = tokio::time::timeout(
                Duration::from_secs(15),
                tokio_tungstenite::client_async_tls_with_config(ws_url, tcp, None, None),
            )
            .await
            .map_err(|_| "WebSocket TLS handshake via proxy timed out".to_string())?
            .map_err(|e| format!("WebSocket TLS via proxy failed: {e}"))?;
            return Ok(ws);
        }
    }

    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(ws_url),
    )
    .await
    .map_err(|_| "WebSocket connect timed out".to_string())?
    .map_err(|e| e.to_string())?;
    Ok(ws)
}

/// Spawn bidirectional WSS + notice workers for every enabled interactive Slack/Discord notifier.
pub async fn run(core: Core) {
    let interactive_cfgs: Vec<NotifierConfig> = core
        .config()
        .notifiers
        .iter()
        .filter(|nc| {
            nc.enabled
                && nc.interactive
                && matches!(nc.kind, NotifierKind::Slack | NotifierKind::Discord)
        })
        .cloned()
        .collect();

    if interactive_cfgs.is_empty() {
        return;
    }

    ensure_rustls_provider();

    for nc in interactive_cfgs {
        if let Err(reason) = nc.validate() {
            log::warn!(
                "im: skipping invalid interactive notifier {:?}: {reason}",
                nc.id
            );
            continue;
        }
        let env_file = nc.env_file.as_deref();
        let has_bot =
            resolve_secret_with_file(&nc.bot_token, &nc.bot_token_env, env_file).is_some();
        if !has_bot {
            log::warn!(
                "im: skipping notifier {:?} (missing bot_token / env {:?})",
                nc.id,
                nc.bot_token_env
            );
            continue;
        }
        let dispatcher = ImDispatcher::new(core.clone(), nc.clone());
        let rx: broadcast::Receiver<ImOutboundNotice> = core.subscribe_im_notices();
        match nc.kind {
            NotifierKind::Slack => {
                if resolve_secret_with_file(&nc.app_token, &nc.app_token_env, env_file).is_none() {
                    log::warn!(
                        "im: skipping Slack Socket Mode notifier {:?} (missing app_token / env {:?})",
                        nc.id,
                        nc.app_token_env
                    );
                    continue;
                }
                log::info!(
                    "im: starting Slack Socket Mode adapter {:?} (channel={}, silent={})",
                    nc.id,
                    nc.channel.as_deref().unwrap_or(""),
                    nc.silent
                );
                tokio::spawn(slack::run_adapter(dispatcher, rx));
            }
            NotifierKind::Discord => {
                log::info!(
                    "im: starting Discord Gateway v10 adapter {:?} (forum={:?}, channel={:?}, silent={})",
                    nc.id,
                    nc.forum_channel_id,
                    nc.channel,
                    nc.silent
                );
                tokio::spawn(discord::run_adapter(dispatcher, rx));
            }
            _ => {}
        }
    }
}
