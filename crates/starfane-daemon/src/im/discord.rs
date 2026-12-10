//! Discord Gateway v10 + Forum Channel (Thread fallback) bidirectional adapter.
//!
//! 1 pane = 1 Forum post thread inside `cfg.forum_channel_id` (dynamically updated status tags:
//! `Running`, `Approval`, `Idle`, `Error`), or 1 public thread inside `cfg.channel` when no Forum
//! channel is configured.

use super::{
    format_session_meta_line, is_im_image_extension, prompt_buttons_spec, session_thread_title,
    status_badge, ActionOutcome, ImDispatcher, ImOutboundNotice, InboundImAction,
    InboundImAttachment, InboundImAttachmentKind, InboundImMessage,
};
use crate::config::NotifierConfig;
use crate::notice::{Notice, NoticeKind};
use crate::notify::{curl_http_request, resolve_secret_with_file, truncate_chars};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use starfane_proto::ApiError;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

const DEFAULT_DISCORD_API_BASE: &str = "https://discord.com/api/v10";
// GUILDS (1<<0) | GUILD_MESSAGES (1<<9) | GUILD_MESSAGE_REACTIONS (1<<10) | MESSAGE_CONTENT (1<<15)
pub(crate) const DISCORD_INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 10) | (1 << 15);
const MAX_MSG_DEDUPE: usize = 256;

const TAG_RUNNING: &str = "Running";
const TAG_APPROVAL: &str = "Approval";
const TAG_IDLE: &str = "Idle";
const TAG_ERROR: &str = "Error";

fn discord_api_base(cfg: &NotifierConfig) -> String {
    cfg.api_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_DISCORD_API_BASE)
        .trim_end_matches('/')
        .to_string()
}

fn tag_for_notice_kind(kind: NoticeKind) -> &'static str {
    match kind {
        NoticeKind::Blocked | NoticeKind::PlanApproval | NoticeKind::BindingConfirm => TAG_APPROVAL,
        NoticeKind::Error | NoticeKind::DeliveryUnconfirmed => TAG_ERROR,
        NoticeKind::TurnComplete | NoticeKind::FinalReport | NoticeKind::ReviewResult => TAG_IDLE,
        NoticeKind::Progress | NoticeKind::TriageReady => TAG_RUNNING,
    }
}

fn embed_color(kind: NoticeKind) -> u32 {
    match kind {
        NoticeKind::Blocked | NoticeKind::PlanApproval | NoticeKind::BindingConfirm => 0xF59E0B,
        NoticeKind::Error | NoticeKind::DeliveryUnconfirmed => 0xEF4444,
        NoticeKind::TurnComplete | NoticeKind::FinalReport | NoticeKind::ReviewResult => 0x10B981,
        NoticeKind::Progress | NoticeKind::TriageReady => 0x3B82F6,
    }
}

pub(crate) async fn send_test(cfg: &NotifierConfig, text: &str) -> Result<String, ApiError> {
    let bot_token =
        resolve_secret_with_file(&cfg.bot_token, &cfg.bot_token_env, cfg.env_file.as_deref())
            .ok_or_else(|| ApiError::bad_request("missing Discord bot_token / bot_token_env"))?;
    let base = discord_api_base(cfg);
    let body = if text.trim().is_empty() {
        "Starfane Discord interactive test post.".to_string()
    } else {
        text.trim().to_string()
    };
    let embed = vec![json!({
        "title": "🧪 Starfane Discord Interactive Test",
        "description": truncate_chars(&body, 3800),
        "color": 0x10B981
    })];
    if let Some(forum_id) = cfg
        .forum_channel_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let tags = ensure_forum_tags(&base, &bot_token, forum_id).await;
        let applied: Vec<String> = tags.get(TAG_IDLE).cloned().into_iter().collect();
        let (thread_id, _) = create_forum_thread(
            &base,
            &bot_token,
            forum_id,
            "[test] starfane-bot",
            &applied,
            None,
            embed,
            Vec::new(),
        )
        .await?;
        return Ok(format!("discord:forum:{forum_id}:thread:{thread_id}"));
    }
    let ch = cfg
        .channel
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::bad_request("Discord notifier missing forum_channel_id / channel")
        })?;
    let msg_id = post_channel_message(&base, &bot_token, ch, None, embed, Vec::new()).await?;
    Ok(format!("discord:channel:{ch}:msg:{msg_id}"))
}

async fn discord_rest(
    method: &str,
    url: &str,
    bot_token: &str,
    payload: Option<&Value>,
) -> Result<Value, ApiError> {
    for attempt in 0..2 {
        let resp = curl_http_request(
            method,
            url,
            payload,
            Some(bot_token),
            Some("Bot"),
            &BTreeMap::new(),
        )
        .await?;
        if resp.status == 429 && attempt == 0 {
            let retry_ms = resp
                .retry_after_secs
                .map(|s| s.saturating_mul(1000))
                .or_else(|| {
                    serde_json::from_str::<Value>(&resp.body)
                        .ok()
                        .and_then(|v| v.get("retry_after").and_then(Value::as_f64))
                        .filter(|s| s.is_finite() && *s > 0.0)
                        .map(|s| (s * 1000.0).ceil() as u64)
                })
                .unwrap_or(1_000)
                .clamp(200, 5_000);
            log::warn!("discord {method} {url} hit 429; backing off {retry_ms}ms");
            tokio::time::sleep(Duration::from_millis(retry_ms)).await;
            continue;
        }
        if !(200..300).contains(&resp.status) {
            return Err(ApiError::internal(format!(
                "Discord {method} {url} HTTP {}: {}",
                resp.status,
                truncate_chars(&resp.body, 250)
            )));
        }
        if resp.body.trim().is_empty() {
            return Ok(Value::Null);
        }
        return serde_json::from_str(&resp.body)
            .map_err(|e| ApiError::internal(format!("parse Discord JSON: {e}")));
    }
    unreachable!()
}

async fn fetch_gateway_url(api_base: &str, bot_token: &str) -> Result<String, ApiError> {
    let url = format!("{api_base}/gateway/bot");
    let v = discord_rest("GET", &url, bot_token, None).await?;
    let raw = v
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::internal("Discord /gateway/bot returned empty url"))?;
    if raw.contains("encoding=") {
        Ok(raw.to_string())
    } else {
        Ok(format!("{}/?v=10&encoding=json", raw.trim_end_matches('/')))
    }
}

async fn ensure_forum_tags(
    api_base: &str,
    bot_token: &str,
    forum_id: &str,
) -> HashMap<String, String> {
    let url = format!("{api_base}/channels/{forum_id}");
    let Ok(ch) = discord_rest("GET", &url, bot_token, None).await else {
        return HashMap::new();
    };
    let mut existing = Vec::new();
    let mut map = HashMap::new();
    if let Some(arr) = ch.get("available_tags").and_then(Value::as_array) {
        for item in arr {
            if let (Some(name), Some(id)) = (
                item.get("name").and_then(Value::as_str),
                item.get("id").and_then(Value::as_str),
            ) {
                map.insert(name.to_string(), id.to_string());
                existing.push(item.clone());
            }
        }
    }
    let desired = [TAG_RUNNING, TAG_APPROVAL, TAG_IDLE, TAG_ERROR];
    let mut changed = false;
    for tag in desired {
        if !map.contains_key(tag) && existing.len() < 20 {
            let emoji = match tag {
                TAG_RUNNING => "🟢",
                TAG_APPROVAL => "⏸️",
                TAG_IDLE => "✅",
                TAG_ERROR => "❌",
                _ => "🏷️",
            };
            existing.push(json!({
                "name": tag,
                "moderated": false,
                "emoji_name": emoji,
            }));
            changed = true;
        }
    }
    if changed {
        match discord_rest(
            "PATCH",
            &url,
            bot_token,
            Some(&json!({ "available_tags": existing })),
        )
        .await
        {
            Ok(updated) => {
                if let Some(arr) = updated.get("available_tags").and_then(Value::as_array) {
                    map.clear();
                    for item in arr {
                        if let (Some(name), Some(id)) = (
                            item.get("name").and_then(Value::as_str),
                            item.get("id").and_then(Value::as_str),
                        ) {
                            map.insert(name.to_string(), id.to_string());
                        }
                    }
                }
            }
            Err(e) => {
                log::debug!(
                    "discord forum tag sync skipped (likely Manage Channels perm): {}",
                    e.message
                );
            }
        }
    }
    map
}

#[allow(clippy::too_many_arguments)]
async fn create_forum_thread(
    api_base: &str,
    bot_token: &str,
    forum_id: &str,
    name: &str,
    applied_tags: &[String],
    content: Option<&str>,
    embeds: Vec<Value>,
    components: Vec<Value>,
) -> Result<(String, String), ApiError> {
    let url = format!("{api_base}/channels/{forum_id}/threads");
    let mut message = json!({
        "embeds": embeds,
    });
    if let Some(c) = content.map(str::trim).filter(|s| !s.is_empty()) {
        message["content"] = json!(truncate_chars(c, 1950));
    }
    if !components.is_empty() {
        message["components"] = json!(components);
    }
    let mut payload = json!({
        "name": truncate_chars(name, 100),
        "auto_archive_duration": 1440,
        "message": message,
    });
    if !applied_tags.is_empty() {
        payload["applied_tags"] = json!(applied_tags);
    }
    let resp = discord_rest("POST", &url, bot_token, Some(&payload)).await?;
    let thread_id = resp
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::internal("Discord forum thread response missing id"))?
        .to_string();
    let msg_id = resp["message"]["id"]
        .as_str()
        .unwrap_or(&thread_id)
        .to_string();
    Ok((thread_id, msg_id))
}

async fn post_channel_message(
    api_base: &str,
    bot_token: &str,
    channel_id: &str,
    content: Option<&str>,
    embeds: Vec<Value>,
    components: Vec<Value>,
) -> Result<String, ApiError> {
    let url = format!("{api_base}/channels/{channel_id}/messages");
    let mut payload = json!({});
    if let Some(c) = content.map(str::trim).filter(|s| !s.is_empty()) {
        payload["content"] = json!(truncate_chars(c, 1950));
    }
    if !embeds.is_empty() {
        payload["embeds"] = json!(embeds);
    }
    if !components.is_empty() {
        payload["components"] = json!(components);
    }
    let resp = discord_rest("POST", &url, bot_token, Some(&payload)).await?;
    Ok(resp
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string())
}

async fn patch_channel_message(
    api_base: &str,
    bot_token: &str,
    channel_id: &str,
    message_id: &str,
    content: Option<&str>,
    embeds: Vec<Value>,
    components: Vec<Value>,
) -> Result<(), ApiError> {
    let url = format!("{api_base}/channels/{channel_id}/messages/{message_id}");
    let mut payload = json!({
        "embeds": embeds,
        "components": components,
    });
    if let Some(c) = content {
        payload["content"] = json!(truncate_chars(c, 1950));
    }
    let _ = discord_rest("PATCH", &url, bot_token, Some(&payload)).await?;
    Ok(())
}

async fn create_message_thread(
    api_base: &str,
    bot_token: &str,
    channel_id: &str,
    message_id: &str,
    name: &str,
) -> Result<String, ApiError> {
    let url = format!("{api_base}/channels/{channel_id}/messages/{message_id}/threads");
    let resp = discord_rest(
        "POST",
        &url,
        bot_token,
        Some(&json!({
            "name": truncate_chars(name, 100),
            "auto_archive_duration": 1440,
        })),
    )
    .await?;
    resp.get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ApiError::internal("Discord thread creation missing id"))
}

pub(crate) fn build_discord_payload(
    dispatcher: &ImDispatcher,
    notice: &Notice,
) -> (Option<String>, Vec<Value>, Vec<Value>) {
    let badge = status_badge(notice.kind);
    let meta = format_session_meta_line(notice.reply_session.as_ref());
    let mut desc = String::new();
    if !meta.is_empty() {
        desc.push_str(&meta);
        desc.push_str("\n\n");
    }
    desc.push_str(notice.body_md.trim());

    let embed = json!({
        "title": truncate_chars(&format!("{badge} · {}", notice.title), 250),
        "description": truncate_chars(&desc, 3900),
        "color": embed_color(notice.kind),
    });

    let content = if matches!(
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
        Some(tags.join(" "))
    } else {
        None
    };

    let sid = notice
        .session_id
        .as_ref()
        .or_else(|| notice.reply_session.as_ref().map(|r| &r.session_id));
    let mut components = Vec::new();
    if let Some(session_id) = sid {
        let btns = prompt_buttons_spec(
            &dispatcher.actions,
            session_id,
            notice.interactive_prompt.as_ref(),
        );
        if !btns.is_empty() {
            let row_btns: Vec<Value> = btns
                .into_iter()
                .enumerate()
                .map(|(i, (cid, lbl, is_danger))| {
                    // Discord ButtonStyle: 1 Primary, 2 Secondary, 3 Success, 4 Danger
                    let style = if is_danger {
                        4
                    } else if i == 0 && notice.interactive_prompt.is_some() {
                        3
                    } else {
                        2
                    };
                    json!({
                        "type": 2,
                        "style": style,
                        "label": truncate_chars(&lbl, 75),
                        "custom_id": cid,
                    })
                })
                .collect();
            components.push(json!({
                "type": 1,
                "components": row_btns,
            }));
        }
    }

    (content, vec![embed], components)
}

#[allow(clippy::too_many_arguments)]
async fn deliver_outbound_notice(
    dispatcher: &ImDispatcher,
    api_base: &str,
    bot_token: &str,
    forum_tags: &HashMap<String, String>,
    outbound: &ImOutboundNotice,
) {
    if !dispatcher.should_deliver_outbound(outbound) {
        return;
    }
    let notice = &outbound.notice;
    let sig = format!("{:?}:{}", notice.kind, notice.key);
    let existing = dispatcher.existing_thread(notice);
    let (content, embeds, components) = build_discord_payload(dispatcher, notice);
    let wanted_tag = forum_tags
        .get(tag_for_notice_kind(notice.kind))
        .cloned()
        .into_iter()
        .collect::<Vec<_>>();

    if let Some(entry) = existing {
        let thread_id = entry
            .external_thread_id
            .as_deref()
            .unwrap_or(&entry.root_message_id);
        let starter_channel = if dispatcher.cfg.forum_channel_id.is_some() {
            thread_id
        } else {
            &entry.chat_id
        };
        if entry.anchor_sig != sig
            || matches!(
                notice.kind,
                NoticeKind::Blocked | NoticeKind::TurnComplete | NoticeKind::Error
            )
        {
            if let Err(e) = patch_channel_message(
                api_base,
                bot_token,
                starter_channel,
                &entry.root_message_id,
                content.as_deref(),
                embeds.clone(),
                components.clone(),
            )
            .await
            {
                log::warn!("discord starter PATCH failed: {}", e.message);
            }
            if dispatcher.cfg.forum_channel_id.is_some() && !wanted_tag.is_empty() {
                let tag_url = format!("{api_base}/channels/{thread_id}");
                let _ = discord_rest(
                    "PATCH",
                    &tag_url,
                    bot_token,
                    Some(&json!({ "applied_tags": wanted_tag })),
                )
                .await;
            }
        }
        if !matches!(notice.kind, NoticeKind::Progress) {
            if let Err(e) = post_channel_message(
                api_base,
                bot_token,
                thread_id,
                content.as_deref(),
                embeds,
                components,
            )
            .await
            {
                log::warn!("discord thread post failed: {}", e.message);
            }
        }
        if let Some(ref target) = notice.reply_session {
            dispatcher.record_thread(
                target,
                &entry.chat_id,
                &entry.root_message_id,
                thread_id,
                &sig,
            );
        }
        return;
    }

    let post_title = session_thread_title(notice);
    if let Some(forum_id) = dispatcher
        .cfg
        .forum_channel_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match create_forum_thread(
            api_base,
            bot_token,
            forum_id,
            &post_title,
            &wanted_tag,
            content.as_deref(),
            embeds,
            components,
        )
        .await
        {
            Ok((thread_id, msg_id)) => {
                if let Some(ref target) = notice.reply_session {
                    dispatcher.record_thread(target, forum_id, &msg_id, &thread_id, &sig);
                }
            }
            Err(e) => {
                log::warn!("discord create forum post failed: {}", e.message);
            }
        }
    } else if let Some(ch) = dispatcher
        .cfg
        .channel
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(msg_id) = post_channel_message(
            api_base,
            bot_token,
            ch,
            content.as_deref(),
            embeds,
            components,
        )
        .await
        {
            let tid = create_message_thread(api_base, bot_token, ch, &msg_id, &post_title)
                .await
                .unwrap_or_else(|_| msg_id.clone());
            if let Some(ref target) = notice.reply_session {
                dispatcher.record_thread(target, ch, &msg_id, &tid, &sig);
            }
        }
    }
}

pub(crate) fn extract_discord_attachments(d: &Value) -> Vec<InboundImAttachment> {
    let Some(atts) = d.get("attachments").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(atts.len());
    for a in atts {
        let Some(url) = a
            .get("url")
            .or_else(|| a.get("proxy_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let filename = a
            .get("filename")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let content_type = a
            .get("content_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let has_dims = a.get("width").and_then(Value::as_u64).is_some()
            && a.get("height").and_then(Value::as_u64).is_some();
        let is_img = content_type
            .as_deref()
            .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("image/"))
            || has_dims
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
            size_bytes: a.get("size").and_then(Value::as_u64),
            auth_bearer: None,
            source: "discord",
        });
    }
    out
}

#[derive(Default)]
struct GatewayResumeState {
    session_id: Option<String>,
    resume_gateway_url: Option<String>,
    seq: Option<u64>,
    bot_user_id: Option<String>,
}

pub(crate) async fn run_adapter(
    dispatcher: ImDispatcher,
    mut rx: broadcast::Receiver<ImOutboundNotice>,
) {
    let mut shut = dispatcher.core.subscribe_shutdown();
    let api_base = discord_api_base(&dispatcher.cfg);
    let mut backoff_secs = 2u64;
    let mut resume = GatewayResumeState::default();
    let mut seen = VecDeque::with_capacity(MAX_MSG_DEDUPE);
    let mut seen_set = HashSet::with_capacity(MAX_MSG_DEDUPE);
    let mut forum_tags: HashMap<String, String> = HashMap::new();

    let forum_tags_cache: Arc<tokio::sync::RwLock<HashMap<String, String>>> =
        Arc::new(tokio::sync::RwLock::new(HashMap::new()));
    let outbound_handle = {
        let out_disp = dispatcher.clone();
        let out_api = api_base.clone();
        let out_tags = Arc::clone(&forum_tags_cache);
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
                            let tags = Arc::clone(&out_tags);
                            tokio::spawn(async move {
                                let _permit = permit;
                                let _tguard = tlock.lock().await;
                                let snapshot_tags = {
                                    let cur = tags.read().await;
                                    if cur.is_empty() {
                                        drop(cur);
                                        if let Some(fid) = d
                                            .cfg
                                            .forum_channel_id
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                        {
                                            let fetched = ensure_forum_tags(&api, &tok, fid).await;
                                            if !fetched.is_empty() {
                                                *tags.write().await = fetched.clone();
                                            }
                                            fetched
                                        } else {
                                            HashMap::new()
                                        }
                                    } else {
                                        cur.clone()
                                    }
                                };
                                deliver_outbound_notice(&d, &api, &tok, &snapshot_tags, &outbound)
                                    .await;
                            });
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            log::warn!("discord {} outbound lagged ({n})", out_disp.cfg.id);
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
        let Some(bot_token) = resolve_secret_with_file(
            &dispatcher.cfg.bot_token,
            &dispatcher.cfg.bot_token_env,
            dispatcher.cfg.env_file.as_deref(),
        ) else {
            log::warn!(
                "discord {}: bot token unavailable; retrying",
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

        if forum_tags.is_empty() {
            if let Some(fid) = dispatcher
                .cfg
                .forum_channel_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                forum_tags = ensure_forum_tags(&api_base, &bot_token, fid).await;
                if !forum_tags.is_empty() {
                    *forum_tags_cache.write().await = forum_tags.clone();
                }
            }
        }

        let wss_url = match dispatcher.cfg.gateway_url.as_deref() {
            Some(u) if !u.trim().is_empty() => u.trim().to_string(),
            _ => match resume.resume_gateway_url.clone() {
                Some(u) if resume.session_id.is_some() => {
                    format!("{}/?v=10&encoding=json", u.trim_end_matches('/'))
                }
                _ => match fetch_gateway_url(&api_base, &bot_token).await {
                    Ok(u) => u,
                    Err(e) => {
                        log::warn!(
                            "discord {} fetch gateway URL failed: {}",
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
            },
        };

        let ws_stream = match crate::im::connect_ws_maybe_proxied(&wss_url).await {
            Ok(ws) => {
                backoff_secs = 2;
                ws
            }
            Err(e) => {
                log::warn!("discord {} WS connect failed: {e}", dispatcher.cfg.id);
                resume.session_id = None;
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

        let (mut ws_tx, mut ws_rx) = ws_stream.split();
        let mut heartbeat_interval: Option<tokio::time::Interval> = None;
        let mut identified = false;

        loop {
            tokio::select! {
                _ = shut.changed() => {
                    outbound_handle.abort();
                    let _ = ws_tx.close().await;
                    return;
                }
                _ = async {
                    if let Some(ref mut iv) = heartbeat_interval {
                        iv.tick().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    let hb = json!({ "op": 1, "d": resume.seq }).to_string();
                    if let Err(e) = ws_tx.send(Message::Text(hb.into())).await {
                        log::warn!("discord {} heartbeat send failed: {e}", dispatcher.cfg.id);
                        break;
                    }
                }
                frame = ws_rx.next() => {
                    match frame {
                        Some(Ok(Message::Text(txt))) => {
                            let Ok(pkt) = serde_json::from_str::<Value>(&txt) else {
                                continue;
                            };
                            if let Some(s) = pkt.get("s").and_then(Value::as_u64) {
                                resume.seq = Some(s);
                            }
                            let op = pkt.get("op").and_then(Value::as_u64).unwrap_or(99);
                            match op {
                                // HELLO
                                10 => {
                                    let ms = pkt["d"]["heartbeat_interval"]
                                        .as_u64()
                                        .unwrap_or(41250)
                                        .max(1000);
                                    let mut iv = tokio::time::interval(Duration::from_millis(ms));
                                    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                                    iv.tick().await; // consume immediate first tick
                                    heartbeat_interval = Some(iv);

                                    if !identified {
                                        let auth_pkt = if let (Some(sid), Some(seq)) = (&resume.session_id, resume.seq) {
                                            json!({
                                                "op": 6,
                                                "d": { "token": bot_token, "session_id": sid, "seq": seq }
                                            })
                                        } else {
                                            json!({
                                                "op": 2,
                                                "d": {
                                                    "token": bot_token,
                                                    "intents": DISCORD_INTENTS,
                                                    "properties": {
                                                        "os": "macos",
                                                        "browser": "starfane",
                                                        "device": "starfane"
                                                    }
                                                }
                                            })
                                        };
                                        if let Err(e) = ws_tx.send(Message::Text(auth_pkt.to_string().into())).await {
                                            log::warn!("discord {} identify failed: {e}", dispatcher.cfg.id);
                                            break;
                                        }
                                        identified = true;
                                    }
                                }
                                // HEARTBEAT request
                                1 => {
                                    let hb = json!({ "op": 1, "d": resume.seq }).to_string();
                                    let _ = ws_tx.send(Message::Text(hb.into())).await;
                                }
                                // RECONNECT
                                7 => {
                                    log::info!("discord {} requested reconnect (OP 7)", dispatcher.cfg.id);
                                    break;
                                }
                                // INVALID SESSION
                                9 => {
                                    let resumable = pkt.get("d").and_then(Value::as_bool).unwrap_or(false);
                                    if !resumable {
                                        resume.session_id = None;
                                        resume.seq = None;
                                    }
                                    log::warn!("discord {} invalid session (resumable={resumable})", dispatcher.cfg.id);
                                    tokio::time::sleep(Duration::from_secs(2)).await;
                                    break;
                                }
                                // HEARTBEAT ACK
                                11 => {}
                                // DISPATCH
                                0 => {
                                    let event_name = pkt.get("t").and_then(Value::as_str).unwrap_or("");
                                    let d = &pkt["d"];
                                    if event_name == "READY" {
                                        resume.session_id = d.get("session_id").and_then(Value::as_str).map(str::to_string);
                                        resume.resume_gateway_url = d.get("resume_gateway_url").and_then(Value::as_str).map(str::to_string);
                                        resume.bot_user_id = d["user"]["id"].as_str().map(str::to_string);
                                        log::info!(
                                            "discord {} Gateway READY (bot_user={:?}, session={:?})",
                                            dispatcher.cfg.id,
                                            resume.bot_user_id,
                                            resume.session_id
                                        );
                                        continue;
                                    }
                                    if event_name == "MESSAGE_CREATE" {
                                        if d["author"]["bot"].as_bool() == Some(true) {
                                            continue;
                                        }
                                        let Some(msg_id) = d.get("id").and_then(Value::as_str) else {
                                            continue;
                                        };
                                        if !seen_set.insert(msg_id.to_string()) {
                                            continue;
                                        }
                                        seen.push_back(msg_id.to_string());
                                        while seen.len() > MAX_MSG_DEDUPE {
                                            if let Some(old) = seen.pop_front() {
                                                seen_set.remove(&old);
                                            }
                                        }
                                    }
                                    let sem = Arc::clone(&in_sem);
                                    let d_disp = dispatcher.clone();
                                    let api_c = api_base.clone();
                                    let tok_c = bot_token.clone();
                                    let tags_c = forum_tags.clone();
                                    let bot_uid = resume.bot_user_id.clone();
                                    let ev_name = event_name.to_string();
                                    let d_val = d.clone();
                                    tokio::spawn(async move {
                                        let Ok(_permit) = sem.acquire_owned().await else {
                                            return;
                                        };
                                        handle_discord_dispatch(
                                            &d_disp,
                                            &api_c,
                                            &tok_c,
                                            &tags_c,
                                            bot_uid.as_deref(),
                                            &ev_name,
                                            &d_val,
                                        )
                                        .await;
                                    });
                                }
                                _ => {}
                            }
                        }
                        Some(Ok(Message::Ping(p))) => {
                            let _ = ws_tx.send(Message::Pong(p)).await;
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            log::info!("discord {} WS closed; reconnecting", dispatcher.cfg.id);
                            break;
                        }
                        Some(Err(e)) => {
                            log::warn!("discord {} WS error: {e}; reconnecting", dispatcher.cfg.id);
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_discord_dispatch(
    dispatcher: &ImDispatcher,
    api_base: &str,
    bot_token: &str,
    forum_tags: &HashMap<String, String>,
    bot_user_id: Option<&str>,
    event_name: &str,
    d: &Value,
) {
    match event_name {
        "MESSAGE_CREATE" => {
            if d["author"]["bot"].as_bool() == Some(true) {
                return;
            }
            let user_id = d["author"]["id"].as_str().unwrap_or("");
            if user_id.is_empty() || bot_user_id == Some(user_id) {
                return;
            }
            let msg_type = d.get("type").and_then(Value::as_u64).unwrap_or(0);
            if msg_type != 0 && msg_type != 19 {
                return;
            }
            let channel_id = d.get("channel_id").and_then(Value::as_str).unwrap_or("");
            if channel_id.is_empty() {
                return;
            }
            let content = d
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let attachments = extract_discord_attachments(d);
            if content.is_empty() && attachments.is_empty() {
                return;
            }
            let is_bound_thread = dispatcher
                .core
                .find_notifier_thread_by_external_id(dispatcher.cfg.id.trim(), channel_id)
                .is_some();
            // Scope filter: accept bound threads, configured fallback channel, or configured forum channel.
            let matches_cfg_channel = dispatcher
                .cfg
                .channel
                .as_deref()
                .map(str::trim)
                .is_some_and(|c| !c.is_empty() && c == channel_id);
            let matches_forum_channel = dispatcher
                .cfg
                .forum_channel_id
                .as_deref()
                .map(str::trim)
                .is_some_and(|c| !c.is_empty() && c == channel_id);
            let is_mention = bot_user_id.is_some_and(|bid| {
                content.contains(&format!("<@{bid}>")) || content.contains(&format!("<@!{bid}>"))
            });
            let explicit = is_mention || content.starts_with('/') || content.starts_with('!');
            if !is_bound_thread && !matches_cfg_channel && !matches_forum_channel {
                return;
            }

            let im_msg = InboundImMessage {
                user_id: user_id.to_string(),
                thread_id: is_bound_thread.then(|| channel_id.to_string()),
                explicit_invocation: explicit,
                text: content.to_string(),
                attachments,
            };
            if let Some(reply) = dispatcher.handle_message(&im_msg).await {
                if let Some((ref target, _)) = reply.opened_session {
                    if let Some(forum_id) = dispatcher
                        .cfg
                        .forum_channel_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let notice = Notice {
                            key: format!("im-bind-{}", target.session_id),
                            kind: NoticeKind::Progress,
                            title: format!("Bound {} ({})", target.agent, target.session_id),
                            body_md: reply.text.clone(),
                            pipeline_id: None,
                            session_id: Some(target.session_id.clone()),
                            review_id: None,
                            actions: Vec::new(),
                            binding_form: Vec::new(),
                            reply_session: Some(target.clone()),
                            target_chat_override: None,
                            interactive_prompt: None,
                        };
                        let (c, embeds, comps) = build_discord_payload(dispatcher, &notice);
                        let wanted_tag = forum_tags
                            .get(TAG_RUNNING)
                            .cloned()
                            .into_iter()
                            .collect::<Vec<_>>();
                        if let Ok((new_tid, new_mid)) = create_forum_thread(
                            api_base,
                            bot_token,
                            forum_id,
                            &session_thread_title(&notice),
                            &wanted_tag,
                            c.as_deref(),
                            embeds,
                            comps,
                        )
                        .await
                        {
                            dispatcher.record_thread(target, forum_id, &new_mid, &new_tid, "bound");
                            let _ = post_channel_message(
                                api_base,
                                bot_token,
                                channel_id,
                                Some(&format!(
                                    "{}\n➡️ Forum post opened: <#{new_tid}>",
                                    reply.text
                                )),
                                Vec::new(),
                                Vec::new(),
                            )
                            .await;
                            return;
                        }
                    } else if let Some(ch) = dispatcher
                        .cfg
                        .channel
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let notice = Notice {
                            key: format!("im-bind-{}", target.session_id),
                            kind: NoticeKind::Progress,
                            title: format!("Bound {} ({})", target.agent, target.session_id),
                            body_md: reply.text.clone(),
                            pipeline_id: None,
                            session_id: Some(target.session_id.clone()),
                            review_id: None,
                            actions: Vec::new(),
                            binding_form: Vec::new(),
                            reply_session: Some(target.clone()),
                            target_chat_override: None,
                            interactive_prompt: None,
                        };
                        let (c, embeds, comps) = build_discord_payload(dispatcher, &notice);
                        let post_title = session_thread_title(&notice);
                        if let Ok(new_mid) = post_channel_message(
                            api_base,
                            bot_token,
                            ch,
                            c.as_deref(),
                            embeds,
                            comps,
                        )
                        .await
                        {
                            let new_tid = create_message_thread(
                                api_base,
                                bot_token,
                                ch,
                                &new_mid,
                                &post_title,
                            )
                            .await
                            .unwrap_or_else(|_| new_mid.clone());
                            dispatcher.record_thread(target, ch, &new_mid, &new_tid, "bound");
                            if ch != channel_id {
                                let _ = post_channel_message(
                                    api_base,
                                    bot_token,
                                    channel_id,
                                    Some(&format!(
                                        "{}\n➡️ Thread opened: <#{new_tid}>",
                                        reply.text
                                    )),
                                    Vec::new(),
                                    Vec::new(),
                                )
                                .await;
                            }
                            return;
                        }
                    }
                }
                let _ = post_channel_message(
                    api_base,
                    bot_token,
                    channel_id,
                    Some(&reply.text),
                    Vec::new(),
                    Vec::new(),
                )
                .await;
            }
        }
        "INTERACTION_CREATE" => {
            // Type 3 = Message Component (button click)
            if d.get("type").and_then(Value::as_u64) != Some(3) {
                return;
            }
            let Some(iid) = d.get("id").and_then(Value::as_str) else {
                return;
            };
            let Some(itok) = d.get("token").and_then(Value::as_str) else {
                return;
            };
            // Immediate Type 6 ACK (DEFERRED_UPDATE_MESSAGE) within 3s window.
            let cb_url = format!("{api_base}/interactions/{iid}/{itok}/callback");
            let _ = discord_rest("POST", &cb_url, bot_token, Some(&json!({ "type": 6 }))).await;

            let user_id = d["member"]["user"]["id"]
                .as_str()
                .or_else(|| d["user"]["id"].as_str())
                .unwrap_or("")
                .to_string();
            let channel_id = d
                .get("channel_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let msg_id = d["message"]["id"].as_str().map(str::to_string);
            let custom_id = d["data"]["custom_id"].as_str().unwrap_or("").to_string();

            let act = InboundImAction {
                user_id,
                action_id: custom_id,
                action_value: None,
            };
            let outcome = dispatcher.handle_action(&act).await;
            apply_discord_action_outcome(
                dispatcher,
                api_base,
                bot_token,
                &channel_id,
                msg_id.as_deref(),
                outcome,
            )
            .await;
        }
        _ => {}
    }
}

async fn apply_discord_action_outcome(
    dispatcher: &ImDispatcher,
    api_base: &str,
    bot_token: &str,
    channel_id: &str,
    msg_id: Option<&str>,
    outcome: ActionOutcome,
) {
    if let Some((target, prompt)) = outcome.next_prompt {
        let synthetic = Notice {
            key: format!("im-prompt-{}", target.session_id),
            kind: NoticeKind::Blocked,
            title: truncate_chars(&prompt.title, 90),
            body_md: format!("{}\n{}", outcome.summary, prompt.title),
            pipeline_id: None,
            session_id: Some(target.session_id.clone()),
            review_id: None,
            actions: Vec::new(),
            binding_form: Vec::new(),
            reply_session: Some(target.clone()),
            target_chat_override: None,
            interactive_prompt: Some(prompt),
        };
        let (content, embeds, comps) = build_discord_payload(dispatcher, &synthetic);
        if let Some(mid) = msg_id {
            if patch_channel_message(
                api_base,
                bot_token,
                channel_id,
                mid,
                content.as_deref(),
                embeds.clone(),
                comps.clone(),
            )
            .await
            .is_ok()
            {
                return;
            }
        }
        let _ = post_channel_message(
            api_base,
            bot_token,
            channel_id,
            content.as_deref(),
            embeds,
            comps,
        )
        .await;
        return;
    }

    if let (Some(target), Some(mid)) = (outcome.resolved_target, msg_id) {
        let (title, color) = if outcome.is_cancel {
            (format!("🚫 Cancelled · `{}`", target.session_id), 0x6B7280)
        } else {
            (format!("✅ Resolved · `{}`", target.session_id), 0x10B981)
        };
        let btns = prompt_buttons_spec(&dispatcher.actions, &target.session_id, None);
        let row_btns: Vec<Value> = btns
            .into_iter()
            .map(|(cid, lbl, is_danger)| {
                json!({
                    "type": 2,
                    "style": if is_danger { 4 } else { 2 },
                    "label": truncate_chars(&lbl, 75),
                    "custom_id": cid,
                })
            })
            .collect();
        let embed = vec![json!({
            "title": title,
            "description": outcome.summary,
            "color": color,
        })];
        let comps = vec![json!({ "type": 1, "components": row_btns })];
        let _ =
            patch_channel_message(api_base, bot_token, channel_id, mid, None, embed, comps).await;
        return;
    }

    let _ = post_channel_message(
        api_base,
        bot_token,
        channel_id,
        Some(&outcome.summary),
        Vec::new(),
        Vec::new(),
    )
    .await;
}
