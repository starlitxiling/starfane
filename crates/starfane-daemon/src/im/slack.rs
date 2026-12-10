//! Slack Socket Mode + Web API bidirectional adapter.
//!
//! 1 pane = 1 top-level status anchor message (`ts` == `thread_ts`) inside `cfg.channel`;
//! turn completions, approvals, and user replies live inside that message's Slack Thread.

use super::{
    format_session_meta_line, is_im_image_extension, prompt_buttons_spec, status_badge,
    ActionOutcome, ImDispatcher, ImOutboundNotice, InboundImAction, InboundImAttachment,
    InboundImAttachmentKind, InboundImMessage,
};
use crate::config::NotifierConfig;
use crate::notice::{Notice, NoticeKind, SessionReplyTarget};
use crate::notify::{curl_http_request, resolve_secret_with_file, truncate_chars};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use starfane_proto::{ApiError, SessionId};
use starfane_tmux::ParsedInteractivePrompt;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

const DEFAULT_SLACK_API_BASE: &str = "https://slack.com/api";
const MAX_ENVELOPE_DEDUPE: usize = 256;

fn slack_api_base(cfg: &NotifierConfig) -> String {
    cfg.api_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SLACK_API_BASE)
        .trim_end_matches('/')
        .to_string()
}

pub(crate) async fn send_test(cfg: &NotifierConfig, text: &str) -> Result<String, ApiError> {
    let bot_token =
        resolve_secret_with_file(&cfg.bot_token, &cfg.bot_token_env, cfg.env_file.as_deref())
            .ok_or_else(|| ApiError::bad_request("missing Slack bot_token / bot_token_env"))?;
    let channel = cfg
        .channel
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::bad_request("Slack notifier missing channel"))?;
    let base = slack_api_base(cfg);
    let body = if text.trim().is_empty() {
        "Starfane Slack interactive test message.".to_string()
    } else {
        text.trim().to_string()
    };
    let blocks = vec![json!({
        "type": "section",
        "text": { "type": "mrkdwn", "text": format!("🧪 *Starfane Slack Test*\n{body}") }
    })];
    let ts = chat_post_message(&base, &bot_token, channel, None, &body, Some(blocks)).await?;
    Ok(format!("slack:{channel}:{ts}"))
}

async fn open_socket_mode_url(api_base: &str, app_token: &str) -> Result<String, ApiError> {
    let url = format!("{api_base}/apps.connections.open");
    let resp = curl_http_request(
        "POST",
        &url,
        Some(&json!({})),
        Some(app_token),
        Some("Bearer"),
        &BTreeMap::new(),
    )
    .await?;
    if !(200..300).contains(&resp.status) {
        return Err(ApiError::internal(format!(
            "Slack apps.connections.open HTTP {}: {}",
            resp.status,
            truncate_chars(&resp.body, 200)
        )));
    }
    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|e| ApiError::internal(format!("parse Slack apps.connections.open JSON: {e}")))?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown_error");
        return Err(ApiError::internal(format!(
            "Slack apps.connections.open failed: {err}"
        )));
    }
    parsed
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ApiError::internal("Slack apps.connections.open returned empty url"))
}

async fn fetch_bot_user_id(api_base: &str, bot_token: &str) -> Option<String> {
    let url = format!("{api_base}/auth.test");
    let resp = curl_http_request(
        "POST",
        &url,
        Some(&json!({})),
        Some(bot_token),
        Some("Bearer"),
        &BTreeMap::new(),
    )
    .await
    .ok()?;
    let v: Value = serde_json::from_str(&resp.body).ok()?;
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    v.get("user_id")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

async fn chat_post_message(
    api_base: &str,
    bot_token: &str,
    channel: &str,
    thread_ts: Option<&str>,
    text: &str,
    blocks: Option<Vec<Value>>,
) -> Result<String, ApiError> {
    let url = format!("{api_base}/chat.postMessage");
    let mut payload = json!({
        "channel": channel,
        "text": truncate_chars(text, 3000),
    });
    if let Some(ts) = thread_ts.map(str::trim).filter(|s| !s.is_empty()) {
        payload["thread_ts"] = json!(ts);
    }
    if let Some(b) = blocks {
        payload["blocks"] = json!(b);
    }
    for attempt in 0..2 {
        let resp = curl_http_request(
            "POST",
            &url,
            Some(&payload),
            Some(bot_token),
            Some("Bearer"),
            &BTreeMap::new(),
        )
        .await?;
        if resp.status == 429 && attempt == 0 {
            let secs = resp.retry_after_secs.unwrap_or(1).clamp(1, 5);
            log::warn!("slack chat.postMessage hit 429; backing off {secs}s");
            tokio::time::sleep(Duration::from_secs(secs)).await;
            continue;
        }
        if !(200..300).contains(&resp.status) {
            return Err(ApiError::internal(format!(
                "Slack chat.postMessage HTTP {}: {}",
                resp.status,
                truncate_chars(&resp.body, 200)
            )));
        }
        let v: Value = serde_json::from_str(&resp.body)
            .map_err(|e| ApiError::internal(format!("parse chat.postMessage JSON: {e}")))?;
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = v
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown_error");
            return Err(ApiError::internal(format!("Slack chat.postMessage: {err}")));
        }
        return Ok(v
            .get("ts")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string());
    }
    unreachable!()
}

async fn chat_update(
    api_base: &str,
    bot_token: &str,
    channel: &str,
    ts: &str,
    text: &str,
    blocks: Option<Vec<Value>>,
) -> Result<(), ApiError> {
    let url = format!("{api_base}/chat.update");
    let mut payload = json!({
        "channel": channel,
        "ts": ts,
        "text": truncate_chars(text, 3000),
    });
    if let Some(b) = blocks {
        payload["blocks"] = json!(b);
    }
    for attempt in 0..2 {
        let resp = curl_http_request(
            "POST",
            &url,
            Some(&payload),
            Some(bot_token),
            Some("Bearer"),
            &BTreeMap::new(),
        )
        .await?;
        if resp.status == 429 && attempt == 0 {
            let secs = resp.retry_after_secs.unwrap_or(1).clamp(1, 5);
            log::warn!("slack chat.update hit 429; backing off {secs}s");
            tokio::time::sleep(Duration::from_secs(secs)).await;
            continue;
        }
        if !(200..300).contains(&resp.status) {
            return Err(ApiError::internal(format!(
                "Slack chat.update HTTP {}: {}",
                resp.status,
                truncate_chars(&resp.body, 200)
            )));
        }
        let v: Value = serde_json::from_str(&resp.body)
            .map_err(|e| ApiError::internal(format!("parse chat.update JSON: {e}")))?;
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = v
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown_error");
            return Err(ApiError::internal(format!("Slack chat.update: {err}")));
        }
        return Ok(());
    }
    unreachable!()
}

pub(crate) fn build_slack_notice_blocks(
    dispatcher: &ImDispatcher,
    notice: &Notice,
) -> (String, Vec<Value>) {
    let badge = status_badge(notice.kind);
    let header_txt = truncate_chars(&format!("{badge} · {}", notice.title), 145);
    let mut blocks = vec![json!({
        "type": "header",
        "text": { "type": "plain_text", "text": header_txt }
    })];

    let meta = format_session_meta_line(notice.reply_session.as_ref());
    if !meta.is_empty() {
        blocks.push(json!({
            "type": "context",
            "elements": [{ "type": "mrkdwn", "text": truncate_chars(&meta, 2900) }]
        }));
    }

    let mentions = if matches!(
        notice.kind,
        NoticeKind::Blocked | NoticeKind::PlanApproval | NoticeKind::Error
    ) && !dispatcher.cfg.mention_user_ids.is_empty()
    {
        let tags: Vec<String> = dispatcher
            .cfg
            .mention_user_ids
            .iter()
            .map(|id| format!("<@{}>", id.trim()))
            .collect();
        format!("{}\n", tags.join(" "))
    } else {
        String::new()
    };

    let body = format!("{mentions}{}", notice.body_md.trim());
    if !body.trim().is_empty() {
        blocks.push(json!({
            "type": "section",
            "text": { "type": "mrkdwn", "text": truncate_chars(&body, 2800) }
        }));
    }

    let sid = notice
        .session_id
        .as_ref()
        .or_else(|| notice.reply_session.as_ref().map(|r| &r.session_id));
    if let Some(session_id) = sid {
        let btns = prompt_buttons_spec(
            &dispatcher.actions,
            session_id,
            notice.interactive_prompt.as_ref(),
        );
        if !btns.is_empty() {
            let elements: Vec<Value> = btns
                .into_iter()
                .enumerate()
                .map(|(i, (aid, lbl, is_danger))| {
                    let style = if is_danger {
                        Some("danger")
                    } else if i == 0 && notice.interactive_prompt.is_some() {
                        Some("primary")
                    } else {
                        None
                    };
                    let mut btn = json!({
                        "type": "button",
                        "action_id": aid,
                        "text": { "type": "plain_text", "text": truncate_chars(&lbl, 72) },
                    });
                    if let Some(st) = style {
                        btn["style"] = json!(st);
                    }
                    btn
                })
                .collect();
            blocks.push(json!({
                "type": "actions",
                "elements": elements
            }));
        }
    }

    let fallback = format!("{badge} · {}\n{}", notice.title, truncate_chars(&body, 400));
    (fallback, blocks)
}

fn build_prompt_followup_blocks(
    dispatcher: &ImDispatcher,
    target: &SessionReplyTarget,
    prompt: &ParsedInteractivePrompt,
    receipt: &str,
) -> (String, Vec<Value>) {
    let synthetic = Notice {
        key: format!("im-prompt-{}", target.session_id),
        kind: NoticeKind::Blocked,
        title: truncate_chars(&prompt.title, 90),
        body_md: format!("{receipt}\n{}", prompt.title),
        pipeline_id: None,
        session_id: Some(target.session_id.clone()),
        review_id: None,
        actions: Vec::new(),
        binding_form: Vec::new(),
        reply_session: Some(target.clone()),
        target_chat_override: None,
        interactive_prompt: Some(prompt.clone()),
    };
    build_slack_notice_blocks(dispatcher, &synthetic)
}

async fn deliver_outbound_notice(
    dispatcher: &ImDispatcher,
    api_base: &str,
    bot_token: &str,
    channel: &str,
    outbound: &ImOutboundNotice,
) {
    if !dispatcher.should_deliver_outbound(outbound) {
        return;
    }
    let notice = &outbound.notice;
    let sig = format!("{:?}:{}", notice.kind, notice.key);
    let existing = dispatcher.existing_thread(notice);
    let (fallback, blocks) = build_slack_notice_blocks(dispatcher, notice);

    if let Some(entry) = existing {
        if entry.anchor_sig != sig
            || matches!(
                notice.kind,
                NoticeKind::Blocked | NoticeKind::TurnComplete | NoticeKind::Error
            )
        {
            if let Err(e) = chat_update(
                api_base,
                bot_token,
                &entry.chat_id,
                &entry.root_message_id,
                &fallback,
                Some(blocks.clone()),
            )
            .await
            {
                log::warn!(
                    "slack chat.update failed ({}): {}",
                    entry.notifier_id,
                    e.message
                );
            }
        }
        let thread_ts = entry
            .external_thread_id
            .as_deref()
            .unwrap_or(&entry.root_message_id);
        // Post substantive events inside the thread so chronological history + fresh buttons appear cleanly.
        if !matches!(notice.kind, NoticeKind::Progress) {
            if let Err(e) = chat_post_message(
                api_base,
                bot_token,
                &entry.chat_id,
                Some(thread_ts),
                &fallback,
                Some(blocks),
            )
            .await
            {
                log::warn!(
                    "slack thread reply failed ({}): {}",
                    entry.notifier_id,
                    e.message
                );
            }
        }
        if let Some(ref target) = notice.reply_session {
            dispatcher.record_thread(
                target,
                &entry.chat_id,
                &entry.root_message_id,
                thread_ts,
                &sig,
            );
        }
        return;
    }

    match chat_post_message(api_base, bot_token, channel, None, &fallback, Some(blocks)).await {
        Ok(root_ts) if !root_ts.is_empty() => {
            if let Some(ref target) = notice.reply_session {
                dispatcher.record_thread(target, channel, &root_ts, &root_ts, &sig);
            }
        }
        Ok(_) => {}
        Err(e) => {
            log::warn!(
                "slack create anchor failed ({}): {}",
                dispatcher.cfg.id,
                e.message
            );
        }
    }
}

pub(crate) async fn run_adapter(
    dispatcher: ImDispatcher,
    mut rx: broadcast::Receiver<ImOutboundNotice>,
) {
    let mut shut = dispatcher.core.subscribe_shutdown();
    let api_base = slack_api_base(&dispatcher.cfg);
    let mut backoff_secs = 2u64;
    let mut bot_user_id: Option<String> = None;
    let mut seen = VecDeque::with_capacity(MAX_ENVELOPE_DEDUPE);
    let mut seen_set = HashSet::with_capacity(MAX_ENVELOPE_DEDUPE);

    let outbound_handle = {
        let out_disp = dispatcher.clone();
        let out_api = api_base.clone();
        let mut out_shut = dispatcher.core.subscribe_shutdown();
        let out_sem = Arc::new(tokio::sync::Semaphore::new(4));
        let out_locks: Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = out_shut.changed() => break,
                    msg = rx.recv() => match msg {
                        Ok(outbound) => {
                            let Ok(permit) = Arc::clone(&out_sem).acquire_owned().await else {
                                break;
                            };
                            let Some(tok) = resolve_secret_with_file(
                                &out_disp.cfg.bot_token,
                                &out_disp.cfg.bot_token_env,
                                out_disp.cfg.env_file.as_deref(),
                            ) else {
                                continue;
                            };
                            let ch = out_disp
                                .cfg
                                .channel
                                .as_deref()
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            let tkey = outbound
                                .notice
                                .pipeline_id
                                .as_ref()
                                .map(ToString::to_string)
                                .or_else(|| {
                                    outbound
                                        .notice
                                        .reply_session
                                        .as_ref()
                                        .map(|r| r.session_id.to_string())
                                })
                                .unwrap_or_else(|| outbound.notice.key.clone());
                            let tlock = {
                                let mut map = out_locks.lock().unwrap_or_else(|p| p.into_inner());
                                if map.len() > 256 {
                                    map.retain(|_, v| Arc::strong_count(v) > 1);
                                }
                                Arc::clone(
                                    map.entry(tkey)
                                        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
                                )
                            };
                            let d = out_disp.clone();
                            let api = out_api.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                let _tguard = tlock.lock().await;
                                deliver_outbound_notice(&d, &api, &tok, &ch, &outbound).await;
                            });
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            log::warn!("slack {} outbound channel lagged ({n})", out_disp.cfg.id);
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        })
    };
    let in_sem = Arc::new(tokio::sync::Semaphore::new(6));

    loop {
        if *shut.borrow() {
            outbound_handle.abort();
            return;
        }
        let env_file = dispatcher.cfg.env_file.as_deref();
        let Some(bot_token) = resolve_secret_with_file(
            &dispatcher.cfg.bot_token,
            &dispatcher.cfg.bot_token_env,
            env_file,
        ) else {
            log::warn!(
                "slack {}: bot token unavailable; retrying",
                dispatcher.cfg.id
            );
            tokio::select! {
                _ = shut.changed() => {
                    outbound_handle.abort();
                    return;
                }
                _ = tokio::time::sleep(Duration::from_secs(10)) => continue,
            }
        };
        let Some(app_token) = resolve_secret_with_file(
            &dispatcher.cfg.app_token,
            &dispatcher.cfg.app_token_env,
            env_file,
        ) else {
            log::warn!(
                "slack {}: app token unavailable; retrying",
                dispatcher.cfg.id
            );
            tokio::select! {
                _ = shut.changed() => {
                    outbound_handle.abort();
                    return;
                }
                _ = tokio::time::sleep(Duration::from_secs(10)) => continue,
            }
        };
        let channel = dispatcher
            .cfg
            .channel
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_string();

        if bot_user_id.is_none() {
            bot_user_id = fetch_bot_user_id(&api_base, &bot_token).await;
        }

        let wss_url = match dispatcher.cfg.gateway_url.as_deref() {
            Some(override_ws) if !override_ws.trim().is_empty() => override_ws.trim().to_string(),
            _ => match open_socket_mode_url(&api_base, &app_token).await {
                Ok(u) => u,
                Err(e) => {
                    log::warn!(
                        "slack {} open Socket Mode URL failed: {}",
                        dispatcher.cfg.id,
                        e.message
                    );
                    tokio::select! {
                        _ = shut.changed() => {
                            outbound_handle.abort();
                            return;
                        }
                        _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                    }
                    backoff_secs = (backoff_secs * 2).min(30);
                    continue;
                }
            },
        };

        let ws_stream = match crate::im::connect_ws_maybe_proxied(&wss_url).await {
            Ok(ws) => {
                backoff_secs = 2;
                ws
            }
            Err(e) => {
                log::warn!("slack {} WS connect failed: {e}", dispatcher.cfg.id);
                tokio::select! {
                    _ = shut.changed() => {
                        outbound_handle.abort();
                        return;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(30);
                continue;
            }
        };

        log::info!(
            "slack {} connected via Socket Mode (channel={channel}, bot_user={:?})",
            dispatcher.cfg.id,
            bot_user_id
        );
        let (mut ws_tx, mut ws_rx) = ws_stream.split();

        loop {
            tokio::select! {
                _ = shut.changed() => {
                    outbound_handle.abort();
                    let _ = ws_tx.close().await;
                    return;
                }
                frame = ws_rx.next() => {
                    match frame {
                        Some(Ok(Message::Text(txt))) => {
                            let Ok(env) = serde_json::from_str::<Value>(&txt) else {
                                continue;
                            };
                            if let Some(eid) = env.get("envelope_id").and_then(Value::as_str) {
                                let ack = json!({ "envelope_id": eid }).to_string();
                                if let Err(e) = ws_tx.send(Message::Text(ack.into())).await {
                                    log::warn!("slack {} ack failed: {e}", dispatcher.cfg.id);
                                    break;
                                }
                                if !seen_set.insert(eid.to_string()) {
                                    continue;
                                }
                                seen.push_back(eid.to_string());
                                while seen.len() > MAX_ENVELOPE_DEDUPE {
                                    if let Some(old) = seen.pop_front() {
                                        seen_set.remove(&old);
                                    }
                                }
                            }
                            let env_type = env.get("type").and_then(Value::as_str).unwrap_or("");
                            if env_type == "disconnect" {
                                log::info!("slack {} received Socket Mode disconnect; reconnecting", dispatcher.cfg.id);
                                break;
                            }
                            if env_type == "hello" {
                                continue;
                            }
                            let sem = Arc::clone(&in_sem);
                            let d = dispatcher.clone();
                            let api = api_base.clone();
                            let tok = bot_token.clone();
                            let ch = channel.clone();
                            let uid = bot_user_id.clone();
                            let et = env_type.to_string();
                            let e_val = env.clone();
                            tokio::spawn(async move {
                                let Ok(_permit) = sem.acquire_owned().await else {
                                    return;
                                };
                                handle_slack_envelope(&d, &api, &tok, &ch, uid.as_deref(), &et, &e_val).await;
                            });
                        }
                        Some(Ok(Message::Ping(p))) => {
                            let _ = ws_tx.send(Message::Pong(p)).await;
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            log::info!("slack {} WS closed; reconnecting", dispatcher.cfg.id);
                            break;
                        }
                        Some(Err(e)) => {
                            log::warn!("slack {} WS error: {e}; reconnecting", dispatcher.cfg.id);
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

pub(crate) fn extract_slack_attachments(ev: &Value, bot_token: &str) -> Vec<InboundImAttachment> {
    let Some(files) = ev.get("files").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(files.len());
    for f in files {
        let Some(url) = f
            .get("url_private_download")
            .or_else(|| f.get("url_private"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let filename = f
            .get("name")
            .or_else(|| f.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let content_type = f
            .get("mimetype")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let filetype = f
            .get("filetype")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let is_img = content_type
            .as_deref()
            .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("image/"))
            || matches!(
                filetype.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
            )
            || filename.as_deref().is_some_and(is_im_image_extension);
        out.push(InboundImAttachment {
            kind: if is_img {
                InboundImAttachmentKind::Image
            } else {
                InboundImAttachmentKind::File
            },
            url: url.to_string(),
            filename,
            content_type,
            size_bytes: f.get("size").and_then(Value::as_u64),
            auth_bearer: Some(bot_token.to_string()),
            source: "slack",
        });
    }
    out
}

async fn handle_slack_envelope(
    dispatcher: &ImDispatcher,
    api_base: &str,
    bot_token: &str,
    configured_channel: &str,
    bot_user_id: Option<&str>,
    env_type: &str,
    env: &Value,
) {
    let payload = &env["payload"];
    match env_type {
        "events_api" => {
            let ev = &payload["event"];
            if ev.get("bot_id").is_some() {
                return;
            }
            if let Some(st) = ev.get("subtype").and_then(Value::as_str) {
                if st != "file_share" && st != "thread_broadcast" {
                    return;
                }
            }
            let Some(user) = ev.get("user").and_then(Value::as_str) else {
                return;
            };
            if bot_user_id == Some(user) {
                return;
            }
            let ch = ev.get("channel").and_then(Value::as_str).unwrap_or("");
            if !configured_channel.is_empty() && ch != configured_channel {
                return;
            }
            let text = ev.get("text").and_then(Value::as_str).unwrap_or("").trim();
            let attachments = extract_slack_attachments(ev, bot_token);
            if text.is_empty() && attachments.is_empty() {
                return;
            }
            let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
            let is_mention = ev_type == "app_mention"
                || bot_user_id.is_some_and(|bid| text.contains(&format!("<@{bid}>")));
            let msg_ts = ev.get("ts").and_then(Value::as_str).map(str::to_string);
            let thread_ts = ev
                .get("thread_ts")
                .and_then(Value::as_str)
                .map(str::to_string);
            let explicit = is_mention || text.starts_with('/') || text.starts_with('!');
            let im_msg = InboundImMessage {
                user_id: user.to_string(),
                thread_id: thread_ts.clone(),
                explicit_invocation: explicit,
                text: text.to_string(),
                attachments,
            };
            if let Some(reply) = dispatcher.handle_message(&im_msg).await {
                let reply_thread = thread_ts.as_deref().or(msg_ts.as_deref());
                finish_slack_reply(
                    dispatcher,
                    api_base,
                    bot_token,
                    ch,
                    reply_thread,
                    &reply.text,
                    reply.opened_session.as_ref(),
                )
                .await;
            }
        }
        "slash_commands" => {
            let user = payload
                .get("user_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let ch = payload
                .get("channel_id")
                .and_then(Value::as_str)
                .unwrap_or(configured_channel)
                .to_string();
            let raw = payload
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let cmd_text = if raw.is_empty() {
                "/help".to_string()
            } else if raw.starts_with('/') || raw.starts_with('!') {
                raw.to_string()
            } else {
                format!("/{raw}")
            };
            let im_msg = InboundImMessage {
                user_id: user,
                thread_id: None,
                explicit_invocation: true,
                text: cmd_text,
                attachments: Vec::new(),
            };
            if let Some(reply) = dispatcher.handle_message(&im_msg).await {
                finish_slack_reply(
                    dispatcher,
                    api_base,
                    bot_token,
                    &ch,
                    None,
                    &reply.text,
                    reply.opened_session.as_ref(),
                )
                .await;
            }
        }
        "interactive" => {
            if payload.get("type").and_then(Value::as_str) != Some("block_actions") {
                return;
            }
            let Some(action) = payload
                .get("actions")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
            else {
                return;
            };
            let user_id = payload["user"]["id"].as_str().unwrap_or("").to_string();
            let ch = payload["channel"]["id"]
                .as_str()
                .unwrap_or(configured_channel)
                .to_string();
            let msg_ts = payload["message"]["ts"].as_str().map(str::to_string);
            let thread_ts = payload["message"]["thread_ts"]
                .as_str()
                .map(str::to_string)
                .or_else(|| msg_ts.clone());
            let act = InboundImAction {
                user_id,
                action_id: action
                    .get("action_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                action_value: action
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            };
            let outcome = dispatcher.handle_action(&act).await;
            apply_slack_action_outcome(
                dispatcher,
                api_base,
                bot_token,
                &ch,
                msg_ts.as_deref(),
                thread_ts.as_deref(),
                outcome,
            )
            .await;
        }
        _ => {}
    }
}

async fn finish_slack_reply(
    dispatcher: &ImDispatcher,
    api_base: &str,
    bot_token: &str,
    channel: &str,
    reply_thread_ts: Option<&str>,
    reply_text: &str,
    opened: Option<&(SessionReplyTarget, Option<String>)>,
) {
    if let Some((target, _)) = opened {
        let notice = Notice {
            key: format!("im-bind-{}", target.session_id),
            kind: NoticeKind::Progress,
            title: format!("Bound {} ({})", target.agent, target.session_id),
            body_md: reply_text.to_string(),
            pipeline_id: None,
            session_id: Some(target.session_id.clone()),
            review_id: None,
            actions: Vec::new(),
            binding_form: Vec::new(),
            reply_session: Some(target.clone()),
            target_chat_override: None,
            interactive_prompt: None,
        };
        let (fallback, blocks) = build_slack_notice_blocks(dispatcher, &notice);
        match chat_post_message(api_base, bot_token, channel, None, &fallback, Some(blocks)).await {
            Ok(root_ts) if !root_ts.is_empty() => {
                dispatcher.record_thread(target, channel, &root_ts, &root_ts, "bound");
                if let Some(rt) = reply_thread_ts {
                    if rt != root_ts {
                        let _ = chat_post_message(
                            api_base,
                            bot_token,
                            channel,
                            Some(rt),
                            &format!("{reply_text}\n_Thread opened above._"),
                            None,
                        )
                        .await;
                    }
                }
            }
            _ => {}
        }
        return;
    }

    if let Err(e) = chat_post_message(
        api_base,
        bot_token,
        channel,
        reply_thread_ts,
        reply_text,
        None,
    )
    .await
    {
        log::warn!("slack reply post failed: {}", e.message);
    }
}

async fn apply_slack_action_outcome(
    dispatcher: &ImDispatcher,
    api_base: &str,
    bot_token: &str,
    channel: &str,
    msg_ts: Option<&str>,
    thread_ts: Option<&str>,
    outcome: ActionOutcome,
) {
    if let Some((target, prompt)) = outcome.next_prompt {
        let (fallback, blocks) =
            build_prompt_followup_blocks(dispatcher, &target, &prompt, &outcome.summary);
        if let Some(ts) = msg_ts {
            if chat_update(
                api_base,
                bot_token,
                channel,
                ts,
                &fallback,
                Some(blocks.clone()),
            )
            .await
            .is_ok()
            {
                return;
            }
        }
        let _ = chat_post_message(
            api_base,
            bot_token,
            channel,
            thread_ts,
            &fallback,
            Some(blocks),
        )
        .await;
        return;
    }

    if let (Some(target), Some(ts)) = (outcome.resolved_target, msg_ts) {
        let status_hdr = if outcome.is_cancel {
            format!("🚫 Cancelled · `{}`", target.session_id)
        } else {
            format!("✅ Resolved · `{}`", target.session_id)
        };
        let btns = prompt_buttons_spec(
            &dispatcher.actions,
            &SessionId::new(target.session_id.as_str()),
            None,
        );
        let elements: Vec<Value> = btns
            .into_iter()
            .map(|(aid, lbl, is_danger)| {
                let mut b = json!({
                    "type": "button",
                    "action_id": aid,
                    "text": { "type": "plain_text", "text": lbl },
                });
                if is_danger {
                    b["style"] = json!("danger");
                }
                b
            })
            .collect();
        let blocks = vec![
            json!({ "type": "section", "text": { "type": "mrkdwn", "text": format!("*{status_hdr}*\n{}", outcome.summary) } }),
            json!({ "type": "actions", "elements": elements }),
        ];
        let _ = chat_update(
            api_base,
            bot_token,
            channel,
            ts,
            &outcome.summary,
            Some(blocks),
        )
        .await;
        return;
    }

    let _ = chat_post_message(
        api_base,
        bot_token,
        channel,
        thread_ts.or(msg_ts),
        &outcome.summary,
        None,
    )
    .await;
}
