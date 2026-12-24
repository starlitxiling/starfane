//! Delivery ladder (architecture §5): L0 inbox → L1 `codex queue` → L2 gated
//! tmux paste; L4 interactive spawn for new sessions.

use super::state::{BindPurpose, PendingBind, State};
use super::{lock, util, Core};
use starfane_proto::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

type PaneInjectLockMap = HashMap<(usize, PaneId), Weak<tokio::sync::Mutex<()>>>;

/// Per-(Core, Pane) async serialization lock so concurrent dispatches to the same pane never
/// interleave `paste-buffer`, paste-settle delay, and `submit_enter`. Weak entries auto-prune
/// once no dispatch is in flight.
pub(crate) fn acquire_pane_inject_lock(
    core_key: usize,
    pane: &PaneId,
) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<PaneInjectLockMap>> = OnceLock::new();
    let map_mutex = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = lock(map_mutex);
    if map.len() > 64 {
        map.retain(|_, w| w.strong_count() > 0);
    }
    let key = (core_key, pane.clone());
    if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    let arc = Arc::new(tokio::sync::Mutex::new(()));
    map.insert(key, Arc::downgrade(&arc));
    arc
}

/// Long text thresholds above which `Dispatch` persists content to `<state_dir>/inputs/paste-<id>.md`
/// and injects a clean single-line file pointer instead of overflowing the terminal paste buffer
/// (safely inside `validate_interactive_text`'s 4000-char bracketed-paste limit).
const LONG_TEXT_CHAR_THRESHOLD: usize = 2400;
const LONG_TEXT_LINE_THRESHOLD: usize = 40;
pub(crate) const IDLE_POKE_MIN_AGE_MS: u64 = 4_000;
pub(crate) const MAX_IDLE_POKE_ATTEMPTS: u32 = 12;
pub(crate) const MAX_HANDOFF_IDLE_POKE_AGE_MS: u64 = 15 * 60 * 1000;
const IDLE_POKE_BACKOFF_MS: [u64; 6] = [4_000, 8_000, 16_000, 32_000, 60_000, 120_000];

#[derive(Debug, Clone)]
pub(crate) struct IdlePokeBackoff {
    pub(crate) state_since_ms: u64,
    pub(crate) pending_count: usize,
    pub(crate) attempts: u32,
    pub(crate) next_try_ms: u64,
}

#[derive(Debug, Default)]
pub(crate) struct IdlePokeTracker {
    in_flight: HashSet<SessionId>,
    backoff: HashMap<SessionId, IdlePokeBackoff>,
}

impl IdlePokeTracker {
    pub(crate) fn try_acquire_in_flight(&mut self, sid: &SessionId) -> bool {
        self.in_flight.insert(sid.clone())
    }

    pub(crate) fn release_in_flight(&mut self, sid: &SessionId) {
        self.in_flight.remove(sid);
    }

    pub(crate) fn reset(&mut self, sid: &SessionId) {
        self.backoff.remove(sid);
    }

    pub(crate) fn is_due(
        &mut self,
        sid: &SessionId,
        state_since_ms: u64,
        pending_count: usize,
        now_ms: u64,
    ) -> bool {
        if self.in_flight.contains(sid) {
            return false;
        }
        self.is_backoff_due(sid, state_since_ms, pending_count, now_ms)
    }

    pub(crate) fn is_backoff_due(
        &mut self,
        sid: &SessionId,
        state_since_ms: u64,
        pending_count: usize,
        now_ms: u64,
    ) -> bool {
        if let Some(b) = self.backoff.get(sid) {
            if b.state_since_ms != state_since_ms || b.pending_count != pending_count {
                self.backoff.remove(sid);
                return true;
            }
            if b.attempts >= MAX_IDLE_POKE_ATTEMPTS {
                return false;
            }
            return now_ms >= b.next_try_ms;
        }
        true
    }

    pub(crate) fn record_queued_attempt(
        &mut self,
        sid: &SessionId,
        state_since_ms: u64,
        pending_count: usize,
        now_ms: u64,
    ) -> u32 {
        let prev_attempts = self
            .backoff
            .get(sid)
            .filter(|b| b.state_since_ms == state_since_ms && b.pending_count == pending_count)
            .map(|b| b.attempts)
            .unwrap_or(0);
        let attempts = prev_attempts.saturating_add(1);
        let idx = ((attempts - 1) as usize).min(IDLE_POKE_BACKOFF_MS.len() - 1);
        let next_try_ms = now_ms.saturating_add(IDLE_POKE_BACKOFF_MS[idx]);
        self.backoff.insert(
            sid.clone(),
            IdlePokeBackoff {
                state_since_ms,
                pending_count,
                attempts,
                next_try_ms,
            },
        );
        attempts
    }
}

struct InFlightPokeGuard {
    core: Core,
    sid: SessionId,
}

impl InFlightPokeGuard {
    fn acquire(core: &Core, sid: &SessionId) -> Option<Self> {
        if !lock(&core.inner.idle_poke).try_acquire_in_flight(sid) {
            return None;
        }
        Some(Self {
            core: core.clone(),
            sid: sid.clone(),
        })
    }
}

impl Drop for InFlightPokeGuard {
    fn drop(&mut self) {
        lock(&self.core.inner.idle_poke).release_in_flight(&self.sid);
    }
}

fn has_disallowed_control(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_control() && c != '\n' && c != '\r' && c != '\t')
}

enum ResolvedAttachment<'a> {
    Image {
        path: PathBuf,
        token: Option<&'a str>,
    },
    Text {
        att: &'a PasteAttachment,
        token: Option<&'a str>,
    },
}

fn normalize_newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

pub(crate) struct PreparedDispatchPayload {
    pub text: String,
    /// All validated local image files referenced by this dispatch.
    pub image_paths: Vec<PathBuf>,
    /// Long-paste `paste-<id>.md` file created for this dispatch, if any.
    pub paste_path: Option<PathBuf>,
}

/// Format a single-line `starfane:` wake pointer carrying a readable short title so native UIs
/// (ChatGPT/Codex/AGY/Claude) show meaningful context alongside the pointer.
pub(crate) fn format_wake_pointer(title: &str, body: &str) -> String {
    let clean = util::sanitize_line(title, 48);
    if clean.is_empty() {
        format!("starfane: {body}")
    } else {
        format!("starfane: 【{clean}】{body}")
    }
}

/// Prepare dispatch text & optional paste / image attachments.
///
/// - Image attachments (`kind == "image"`, or `path` present with empty `content`) are strictly
///   validated to reside under `<state_dir>/inputs/`.
/// - When attachments carry inline `token`s matching placeholders inside `raw_text` (e.g.
///   `"[粘贴 #1]"`, `"[图片 #1]"`), placeholders are expanded in a single forward pass in-place
///   so interleaved quotes, screenshots, and follow-up questions keep their exact original order.
/// - Within `LONG_TEXT_*` bounds, assembled multi-line content is returned directly for verbatim
///   bracketed paste; when longer (or containing unsafe control characters), the ordered assembled
///   content is written to `<state_dir>/inputs/paste-<id>.md` (0600) with a concise pointer.
#[cfg(test)]
pub(crate) fn prepare_dispatch_payload(
    state_dir: &Path,
    raw_text: &str,
    attachments: &[PasteAttachment],
) -> Result<(String, Option<PathBuf>), ApiError> {
    let prep = prepare_dispatch_payload_detailed(state_dir, raw_text, attachments)?;
    let primary = prep
        .paste_path
        .or_else(|| prep.image_paths.into_iter().next());
    Ok((prep.text, primary))
}

pub(crate) fn prepare_dispatch_payload_detailed(
    state_dir: &Path,
    raw_text: &str,
    attachments: &[PasteAttachment],
) -> Result<PreparedDispatchPayload, ApiError> {
    let mut resolved: Vec<ResolvedAttachment<'_>> = Vec::with_capacity(attachments.len());
    for att in attachments {
        let token = att
            .token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let is_image = att
            .kind
            .as_deref()
            .is_some_and(|k| k.eq_ignore_ascii_case("image"))
            || (att.content.trim().is_empty() && att.path.is_some());
        if is_image {
            let raw_path = att
                .path
                .as_deref()
                .ok_or_else(|| ApiError::bad_request("image attachment missing path"))?;
            let valid = super::uploads::validate_uploaded_image_path(state_dir, raw_path)?;
            resolved.push(ResolvedAttachment::Image { path: valid, token });
        } else if !att.content.trim().is_empty() {
            resolved.push(ResolvedAttachment::Text { att, token });
        }
    }

    if raw_text.trim().is_empty() && resolved.is_empty() {
        return Err(ApiError::bad_request("text is empty"));
    }

    let norm_raw = normalize_newlines(raw_text);
    let mut token_entries: Vec<(&str, usize)> = Vec::new();
    for (idx, item) in resolved.iter().enumerate() {
        let tok_opt = match item {
            ResolvedAttachment::Image { token, .. } | ResolvedAttachment::Text { token, .. } => {
                *token
            }
        };
        if let Some(tok) = tok_opt {
            if norm_raw.contains(tok) && !token_entries.iter().any(|(existing, _)| *existing == tok)
            {
                token_entries.push((tok, idx));
            }
        }
    }

    if !token_entries.is_empty() {
        let mut anchored = vec![false; resolved.len()];
        let mut expanded = String::with_capacity(norm_raw.len());
        let mut non_token_text = String::with_capacity(norm_raw.len());
        let mut cursor = 0usize;

        while cursor < norm_raw.len() {
            let slice = &norm_raw[cursor..];
            let mut best: Option<(usize, usize, usize)> = None;
            for &(tok, idx) in &token_entries {
                if let Some(pos) = slice.find(tok) {
                    let is_better = match best {
                        None => true,
                        Some((best_pos, best_len, _)) => {
                            pos < best_pos || (pos == best_pos && tok.len() > best_len)
                        }
                    };
                    if is_better {
                        best = Some((pos, tok.len(), idx));
                    }
                }
            }

            let Some((pos, tok_len, idx)) = best else {
                expanded.push_str(slice);
                non_token_text.push_str(slice);
                break;
            };

            let prefix = &slice[..pos];
            expanded.push_str(prefix);
            non_token_text.push_str(prefix);
            anchored[idx] = true;
            let mut next_cursor = cursor + pos + tok_len;

            match &resolved[idx] {
                ResolvedAttachment::Image { path, .. } => {
                    expanded.push_str(&format!("[图片: {}]", path.display()));
                }
                ResolvedAttachment::Text { att, .. } => {
                    let body = normalize_newlines(&att.content);
                    if body.contains('\n') {
                        if !expanded.is_empty() && !expanded.ends_with('\n') {
                            while expanded.ends_with(' ') {
                                expanded.pop();
                            }
                            if !expanded.is_empty() && !expanded.ends_with('\n') {
                                expanded.push('\n');
                            }
                        }
                        expanded.push_str(&body);
                        let rest = &norm_raw[next_cursor..];
                        if !body.ends_with('\n') && !rest.is_empty() && !rest.starts_with('\n') {
                            expanded.push('\n');
                            if rest.starts_with(' ') {
                                next_cursor += 1;
                            }
                        }
                    } else {
                        expanded.push_str(&body);
                    }
                }
            }
            cursor = next_cursor;
        }

        let all_images: Vec<PathBuf> = resolved
            .iter()
            .filter_map(|r| match r {
                ResolvedAttachment::Image { path, .. } => Some(path.clone()),
                ResolvedAttachment::Text { .. } => None,
            })
            .collect();
        let has_any_text_att = resolved
            .iter()
            .any(|r| matches!(r, ResolvedAttachment::Text { .. }));

        if non_token_text.trim().is_empty() && !has_any_text_att && !all_images.is_empty() {
            let imgs_joined = all_images
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(" ");
            let pointer = if all_images.len() == 1 {
                format!("请查看这张图片：{imgs_joined}")
            } else {
                format!("请查看以下图片：{imgs_joined}")
            };
            return Ok(PreparedDispatchPayload {
                text: pointer,
                image_paths: all_images,
                paste_path: None,
            });
        }

        let mut assembled = expanded.trim().to_string();
        for (idx, item) in resolved.iter().enumerate() {
            if anchored[idx] {
                continue;
            }
            match item {
                ResolvedAttachment::Image { path, .. } => {
                    if !assembled.is_empty() {
                        assembled.push('\n');
                    }
                    assembled.push_str(&format!("[图片: {}]", path.display()));
                }
                ResolvedAttachment::Text { att, .. } => {
                    let body = normalize_newlines(&att.content);
                    if !assembled.is_empty() {
                        assembled.push_str("\n\n");
                        if let Some(title) = att
                            .title
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            assembled.push_str("## ");
                            assembled.push_str(title);
                            assembled.push('\n');
                        }
                    }
                    assembled.push_str(body.trim_end_matches('\n'));
                }
            }
        }

        let assembled_is_long = assembled.chars().count() > LONG_TEXT_CHAR_THRESHOLD
            || assembled.lines().count() > LONG_TEXT_LINE_THRESHOLD
            || has_disallowed_control(&assembled);

        if !assembled_is_long {
            return Ok(PreparedDispatchPayload {
                text: assembled,
                image_paths: all_images,
                paste_path: None,
            });
        }

        let file_id = id::new_id("P");
        let now_ms = id::now_ms();
        let path = state_dir.join("inputs").join(format!("paste-{file_id}.md"));
        let mut md = format!(
            "<!-- starfane paste input | id: {file_id} | created_ms: {now_ms} -->\n\n{assembled}"
        );
        if !md.ends_with('\n') {
            md.push('\n');
        }
        crate::store::write_private(&path, md.as_bytes())
            .map_err(|e| ApiError::internal(format!("save paste input {}: {e}", path.display())))?;

        let line_count = assembled.lines().count().max(1);
        let pointer = if all_images.is_empty() {
            format!(
                "请按原文顺序阅读并处理以下输入：{}（共 {line_count} 行）",
                path.display()
            )
        } else {
            let imgs_joined = all_images
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "请按原文顺序阅读并处理以下输入：{}（共 {line_count} 行；文内含图片：{imgs_joined}，请一并读取查看）",
                path.display()
            )
        };
        return Ok(PreparedDispatchPayload {
            text: pointer,
            image_paths: all_images,
            paste_path: Some(path),
        });
    }

    // Legacy / unanchored path (attachments omitted tokens or callers without tokens).
    let trimmed = norm_raw.trim();
    let mut image_paths: Vec<PathBuf> = Vec::new();
    let mut text_attachments: Vec<&PasteAttachment> = Vec::new();
    for item in resolved {
        match item {
            ResolvedAttachment::Image { path, .. } => image_paths.push(path),
            ResolvedAttachment::Text { att, .. } => text_attachments.push(att),
        }
    }

    let text_is_long = trimmed.chars().count() > LONG_TEXT_CHAR_THRESHOLD
        || trimmed.lines().count() > LONG_TEXT_LINE_THRESHOLD
        || has_disallowed_control(trimmed);

    if text_attachments.is_empty() && !text_is_long {
        if image_paths.is_empty() {
            return Ok(PreparedDispatchPayload {
                text: trimmed.to_string(),
                image_paths: Vec::new(),
                paste_path: None,
            });
        }
        let imgs_joined = image_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let pointer = if trimmed.is_empty() {
            if image_paths.len() == 1 {
                format!("请查看这张图片：{imgs_joined}")
            } else {
                format!("请查看以下图片：{imgs_joined}")
            }
        } else {
            let prefix = util::sanitize_line(trimmed, 800);
            format!("{prefix}（附图片：{imgs_joined}，请直接读取查看图片内容）")
        };
        return Ok(PreparedDispatchPayload {
            text: pointer,
            image_paths,
            paste_path: None,
        });
    }

    let file_id = id::new_id("P");
    let now_ms = id::now_ms();
    let path = state_dir.join("inputs").join(format!("paste-{file_id}.md"));

    let mut md = format!("<!-- starfane paste input | id: {file_id} | created_ms: {now_ms} -->\n");
    let mut content_lines: usize = 0;

    if text_is_long {
        md.push_str("\n## 粘贴文本\n\n");
        md.push_str(raw_text);
        if !raw_text.ends_with('\n') {
            md.push('\n');
        }
        content_lines += raw_text.lines().count().max(1);
    }

    for (idx, att) in text_attachments.iter().enumerate() {
        let heading = att
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|t| format!("## {t}"))
            .unwrap_or_else(|| {
                if text_attachments.len() == 1 {
                    "## 粘贴内容".to_string()
                } else {
                    format!("## 粘贴内容 {}", idx + 1)
                }
            });
        md.push('\n');
        md.push_str(&heading);
        md.push_str("\n\n");
        md.push_str(&att.content);
        if !att.content.ends_with('\n') {
            md.push('\n');
        }
        content_lines += att.content.lines().count().max(1);
    }

    crate::store::write_private(&path, md.as_bytes())
        .map_err(|e| ApiError::internal(format!("save paste input {}: {e}", path.display())))?;

    let line_count = content_lines.max(1);
    let img_suffix = if image_paths.is_empty() {
        String::new()
    } else {
        let imgs_joined = image_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(" ");
        format!("；附图片：{imgs_joined}")
    };
    let pointer = if !text_is_long && !trimmed.is_empty() {
        let prefix = util::sanitize_line(trimmed, 800);
        format!(
            "{prefix}（附粘贴内容已保存至 {}，共 {line_count} 行{img_suffix}，请直接读取）",
            path.display()
        )
    } else {
        format!(
            "请阅读并处理以下粘贴内容：{}（共 {line_count} 行{img_suffix}）",
            path.display()
        )
    };

    Ok(PreparedDispatchPayload {
        text: pointer,
        image_paths,
        paste_path: Some(path),
    })
}

/// What to spawn for a stage / falsifier.
pub(crate) struct SpawnPlan {
    pub purpose: BindPurpose,
    pub agent: AgentKind,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub cwd: String,
    pub name: String,
    pub prompt: String,
    pub project_root: String,
}

impl Core {
    pub(crate) fn gate_config(&self) -> starfane_tmux::GateConfig {
        let g = &self.inner.cfg.gate;
        starfane_tmux::GateConfig {
            user_inactive_secs: g.user_inactive_secs,
            paste_settle_ms: g.paste_settle_ms,
            ack_timeout_ms: g.ack_timeout_ms,
            max_pointer_len: g.max_pointer_len,
            ..starfane_tmux::GateConfig::default()
        }
    }

    async fn prepare_peer_attachments(
        &self,
        provider: &dyn crate::nodes::NodeProvider,
        raw_text: &str,
        attachments: &[PasteAttachment],
    ) -> Result<Vec<PasteAttachment>, ApiError> {
        let mut img_indices: Vec<usize> = Vec::with_capacity(attachments.len());
        let mut img_paths: Vec<PathBuf> = Vec::with_capacity(attachments.len());
        let mut has_valid_text_att = false;
        for (idx, att) in attachments.iter().enumerate() {
            let is_image = att
                .kind
                .as_deref()
                .is_some_and(|k| k.eq_ignore_ascii_case("image"))
                || (att.content.trim().is_empty() && att.path.is_some());
            if is_image {
                let raw_path = att
                    .path
                    .as_deref()
                    .ok_or_else(|| ApiError::bad_request("image attachment missing path"))?;
                let valid =
                    super::uploads::validate_uploaded_image_path(&self.inner.state_dir, raw_path)?;
                img_indices.push(idx);
                img_paths.push(valid);
            } else if !att.content.trim().is_empty() {
                has_valid_text_att = true;
            }
        }
        if raw_text.trim().is_empty() && img_paths.is_empty() && !has_valid_text_att {
            return Err(ApiError::bad_request("text is empty"));
        }
        let mut rewritten = attachments.to_vec();
        if !img_paths.is_empty() {
            let stage_files = collect_unique_stage_files(&img_paths)?;
            let staged_map = provider.stage_input_files(&stage_files).await?;
            for (idx, local_path) in img_indices.into_iter().zip(img_paths) {
                let remote_path = staged_map.get(&local_path).ok_or_else(|| {
                    ApiError::new(
                        ErrorCode::Unavailable,
                        format!(
                            "peer host {} did not return staged path for {}",
                            provider.host_id(),
                            local_path.display()
                        ),
                    )
                })?;
                rewritten[idx].path = Some(remote_path.clone());
            }
        }
        Ok(rewritten)
    }

    /// `Dispatch`: store as an inbox message (L0) then try to wake the target.
    /// When `interactive == true` (explicit user send from Web UI), runs only hard tmux safety
    /// checks (`PaneAlive`, `NotInMode`, `NotSynchronized`) and injects immediately without waiting
    /// for a Hook ACK.
    pub(crate) async fn dispatch(
        &self,
        target: DispatchTarget,
        text: String,
        attachments: Vec<PasteAttachment>,
        allow: Vec<DeliveryLevel>,
        interactive: bool,
    ) -> Result<DeliveryReport, ApiError> {
        if interactive {
            if let Ok((sid_opt, pane, _, _)) = self.resolve_interactive_target(&target) {
                let (host_opt, local_pane) = starfane_tmux::split_host_prefix(pane.as_str());
                if let Some(host) = host_opt {
                    let hid = HostId::new(host);
                    let peer_provider = self
                        .remote_node(&hid)
                        .filter(|p| p.kind() == HostKind::Peer);
                    if let Some(provider) = peer_provider {
                        if let Some(sid) = sid_opt.as_ref() {
                            self.on_user_input_recovery(sid);
                        }
                        let peer_attachments = self
                            .prepare_peer_attachments(&*provider, &text, &attachments)
                            .await?;
                        let peer_remote_sid = sid_opt
                            .as_ref()
                            .and_then(|s| s.as_str().strip_prefix(&format!("{host}:")))
                            .map(SessionId::new);
                        let settle_ms = self.gate_config().paste_settle_ms;
                        let core_key = Arc::as_ptr(&self.inner) as usize;
                        let pane_lock = acquire_pane_inject_lock(core_key, &pane);
                        let _pane_guard = pane_lock.lock().await;
                        let report = provider
                            .dispatch_interactive_with_attachments(
                                peer_remote_sid.as_ref(),
                                &PaneId::new(local_pane),
                                &text,
                                &peer_attachments,
                                settle_ms,
                            )
                            .await?;
                        self.invalidate_pane_capture(&pane);
                        if let Some(sid) = sid_opt.as_ref() {
                            if matches!(
                                report.status,
                                DeliveryStatus::Delivered | DeliveryStatus::Queued
                            ) {
                                let preview = if !text.trim().is_empty() {
                                    util::sanitize_line(&text, 240)
                                } else {
                                    format!("[{} attachment(s)]", peer_attachments.len())
                                };
                                self.capture_pre_prompt_checkpoint(sid, &preview).await;
                            }
                        }
                        self.publish(|seq| DaemonEvent::Delivery {
                            seq,
                            report: report.clone(),
                            target,
                        });
                        return Ok(report);
                    }
                }
            }
        }

        let prepared =
            prepare_dispatch_payload_detailed(&self.inner.state_dir, &text, &attachments)?;

        if interactive {
            let mut local_sid: Option<SessionId> = None;
            let mut remote_sid: Option<SessionId> = None;
            if let Ok((Some(sid), pane, _, _)) = self.resolve_interactive_target(&target) {
                self.on_user_input_recovery(&sid);
                if starfane_tmux::split_host_prefix(pane.as_str()).0.is_none() {
                    local_sid = Some(sid);
                } else {
                    remote_sid = Some(sid);
                }
            }
            if let Some(sid) = local_sid.as_ref() {
                self.capture_pre_prompt_checkpoint(sid, &prepared.text)
                    .await;
            }
            let report = self
                .dispatch_interactive(
                    &target,
                    &prepared.text,
                    &prepared.image_paths,
                    prepared.paste_path.as_deref(),
                )
                .await?;
            if let Some(sid) = remote_sid.as_ref() {
                if matches!(
                    report.status,
                    DeliveryStatus::Delivered | DeliveryStatus::Queued
                ) {
                    self.capture_pre_prompt_checkpoint(sid, &prepared.text)
                        .await;
                }
            }
            self.publish(|seq| DaemonEvent::Delivery {
                seq,
                report: report.clone(),
                target,
            });
            return Ok(report);
        }

        let text = prepared.text;

        let session_id = self.resolve_dispatch_target(&target)?;
        self.on_user_input_recovery(&session_id);
        let allow = if allow.is_empty() {
            DeliveryLevel::DEFAULT_ALLOW.to_vec()
        } else {
            allow
        };
        let item_id = id::new_id("M");
        self.push_session_inbox(
            &session_id,
            InboxItem {
                id: item_id.clone(),
                kind: InboxKind::Message,
                from: None,
                created_ms: id::now_ms(),
                title: util::sanitize_line(&text, 60),
                body_md: text.clone(),
                stage: None,
                artifact: None,
                handoff_id: None,
                review_id: None,
            },
        );
        let max = self.inner.cfg.gate.max_pointer_len;
        let single = util::sanitize_line(&text, max);
        // Short single-line human messages are delivered verbatim; long ones as a pointer.
        let delivered_verbatim =
            !text.contains('\n') && text.chars().count() <= max && !single.starts_with('/');
        let line = if delivered_verbatim {
            single
        } else {
            format_wake_pointer(
                &text,
                &format!("新消息（{item_id}），请调用 read_inbox 查看"),
            )
        };
        let report = self.deliver_line(&session_id, &line, &allow).await;
        if delivered_verbatim && report.status == DeliveryStatus::Delivered {
            self.consume_delivered_message(&session_id, &item_id);
        }
        self.publish(|seq| DaemonEvent::Delivery {
            seq,
            report: report.clone(),
            target,
        });
        Ok(report)
    }

    async fn dispatch_interactive(
        &self,
        target: &DispatchTarget,
        text: &str,
        image_paths: &[PathBuf],
        paste_path: Option<&Path>,
    ) -> Result<DeliveryReport, ApiError> {
        let (session_id, pane, discovered_only, agent) = self.resolve_interactive_target(target)?;
        {
            let (host_opt, _) = starfane_tmux::split_host_prefix(pane.as_str());
            let target_host = host_opt.unwrap_or(LOCAL_HOST_ID);
            if let Some(ag) = agent {
                if self.is_upgrade_blocking_sessions(target_host, ag) {
                    return Err(ApiError::new(
                        ErrorCode::Conflict,
                        format!(
                            "节点 {target_host} 正在升级 {}，请等待升级完成后再发送输入",
                            ag.as_str()
                        ),
                    ));
                }
            }
        }
        let pre_state = session_id
            .as_ref()
            .and_then(|sid| lock(&self.inner.state).sessions.get(sid).map(|s| s.state));
        let was_working = pre_state == Some(SessionState::Working);

        // Serialize concurrent injections into the same (Core, Host, Pane) — local or remote —
        // so paste + settle + Enter never interleave.
        let core_key = Arc::as_ptr(&self.inner) as usize;
        let pane_lock = acquire_pane_inject_lock(core_key, &pane);
        let _pane_guard = pane_lock.lock().await;

        // Remote SSH or Peer host interactive dispatch proxy.
        let (host_opt, local_pane) = starfane_tmux::split_host_prefix(pane.as_str());
        if let Some(host) = host_opt {
            let hid = HostId::new(host);
            let provider = self
                .remote_node(&hid)
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {host}")))?;
            let remote_sid = session_id
                .as_ref()
                .and_then(|s| s.as_str().strip_prefix(&format!("{host}:")))
                .map(SessionId::new);
            let settle_ms = self.gate_config().paste_settle_ms;
            let mut clean_text = text.replace('\r', "");

            // Stage attached images and any long-paste `paste-<id>.md` file onto the remote host
            // and rewrite Hub-local paths before dispatching — never inject broken Hub-local paths.
            if !image_paths.is_empty() || paste_path.is_some() {
                let mut staged_rewrites: Vec<(String, String)> = Vec::new();
                if !image_paths.is_empty() {
                    let img_files = collect_unique_stage_files(image_paths)?;
                    let img_map = provider.stage_input_files(&img_files).await?;
                    for (_, lp) in &img_files {
                        let remote_path = img_map.get(lp).ok_or_else(|| {
                            ApiError::new(
                                ErrorCode::Unavailable,
                                format!(
                                    "remote host {host} did not return staged path for {}",
                                    lp.display()
                                ),
                            )
                        })?;
                        staged_rewrites.push((lp.display().to_string(), remote_path.clone()));
                    }
                }
                if let Some(pp) = paste_path {
                    // Rewrite any Hub-local image paths embedded inside the freshly created
                    // `paste-<id>.md` file so the remote agent sees valid remote image paths too.
                    if !staged_rewrites.is_empty() {
                        let pp_owned = pp.to_path_buf();
                        let rewrites = staged_rewrites.clone();
                        tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
                            let orig = std::fs::read_to_string(&pp_owned).map_err(|e| {
                                ApiError::internal(format!(
                                    "read paste input {}: {e}",
                                    pp_owned.display()
                                ))
                            })?;
                            let updated = rewrite_staged_paths(&orig, &rewrites);
                            if updated != orig {
                                crate::store::write_private(&pp_owned, updated.as_bytes())
                                    .map_err(|e| {
                                        ApiError::internal(format!(
                                            "rewrite paste input {}: {e}",
                                            pp_owned.display()
                                        ))
                                    })?;
                            }
                            Ok(())
                        })
                        .await
                        .map_err(|e| ApiError::internal(e.to_string()))??;
                    }
                    let paste_files = collect_unique_stage_files(&[pp.to_path_buf()])?;
                    let paste_map = provider.stage_input_files(&paste_files).await?;
                    if let Some(remote_paste) = paste_map.get(pp) {
                        staged_rewrites.push((pp.display().to_string(), remote_paste.clone()));
                    } else if provider.kind() == HostKind::Ssh {
                        return Err(ApiError::new(
                            ErrorCode::Unavailable,
                            format!(
                                "remote host {host} did not return staged path for {}",
                                pp.display()
                            ),
                        ));
                    }
                }
                if !staged_rewrites.is_empty() {
                    clean_text = rewrite_staged_paths(&clean_text, &staged_rewrites);
                }
            }

            let rep = provider
                .dispatch_interactive(
                    remote_sid.as_ref(),
                    &PaneId::new(local_pane),
                    &clean_text,
                    settle_ms,
                )
                .await;
            self.invalidate_pane_capture(&pane);
            return rep;
        }

        let probe_pane = |pane_target: PaneId| {
            let core = self.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    let panes = core.inner.mux.list_all_panes().map_err(|e| e.to_string())?;
                    let info = panes
                        .into_iter()
                        .find(|p| p.pane_id == pane_target)
                        .ok_or_else(|| format!("pane {pane_target} not found"))?;
                    let gate = starfane_tmux::check_interactive_gate(&info);
                    Ok::<_, String>((gate, info))
                })
                .await
                .map_err(|e| ApiError::internal(e.to_string()))
            }
        };

        let mut gate = match probe_pane(pane.clone()).await? {
            Ok((g, _)) => g,
            Err(e) => GateReport::from_checks(vec![(GateCheck::PaneAlive, false)], Some(e)),
        };

        // Explicit user-initiated interactive send: when blocked ONLY by tmux scrollback
        // `copy-mode` / `view-mode` (common on non-alt-screen agents like AGY after scrolling),
        // safely exit copy-mode via `send-keys -X cancel` (zero bytes sent to PTY) and re-probe.
        let mut exited_copy_mode = false;
        if !gate.passed && gate.failed_checks() == [GateCheck::NotInMode] {
            let core_exit = self.clone();
            let pane_exit = pane.clone();
            let exited =
                tokio::task::spawn_blocking(move || core_exit.inner.mux.exit_copy_mode(&pane_exit))
                    .await
                    .ok()
                    .and_then(|r| match r {
                        Ok(v) => Some(v),
                        Err(e) => {
                            log::warn!("interactive dispatch: exit_copy_mode({pane}) failed: {e}");
                            None
                        }
                    })
                    .unwrap_or(false);
            if exited {
                tokio::time::sleep(Duration::from_millis(40)).await;
                if let Ok((reprobed, _)) = probe_pane(pane.clone()).await? {
                    gate = reprobed;
                    if gate.passed {
                        exited_copy_mode = true;
                        log::info!(
                            "interactive dispatch: exited tmux copy-mode on {pane} before injecting"
                        );
                    }
                }
            }
        }

        if !gate.passed {
            // Do NOT silently dump explicit interactive messages into L0Inbox (interactive agents
            // never auto-poll MCP read_inbox, and leaving a ghost entry risks late duplicate replay).
            // Return Failed with the exact gate reason so the Web UI preserves the user's draft.
            log::warn!(
                "interactive dispatch to {pane} blocked by gate: {:?}",
                gate.detail
            );
            return Ok(DeliveryReport {
                level: DeliveryLevel::L2Inject,
                status: DeliveryStatus::Failed,
                gate: Some(gate),
                pane: Some(pane),
                ack: None,
            });
        }

        let clean_text = text.replace('\r', "");
        let base_settle_ms = self.gate_config().paste_settle_ms;
        let settle_ms = interactive_paste_settle_ms(base_settle_ms, &clean_text, was_working);

        // Capture lightweight pre-paste screen for TUI agents so we can detect if Enter was
        // absorbed by paste-burst handling and safely retry submit before declaring delivery.
        let tui_agent = agent.filter(|a| {
            matches!(
                a,
                AgentKind::Claude | AgentKind::Codex | AgentKind::Agy | AgentKind::Dsh
            )
        });
        let pre_screen = if tui_agent.is_some() {
            let core_cap = self.clone();
            let pane_cap = pane.clone();
            tokio::task::spawn_blocking(move || {
                core_cap
                    .inner
                    .mux
                    .capture_visible_screen(&pane_cap)
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default()
        } else {
            String::new()
        };

        // Never inject keystrokes/Enter into an interactive folder-trust or update startup modal.
        if let (Some(tui_kind), false) = (tui_agent, pre_screen.trim().is_empty()) {
            if let Some(reason) =
                starfane_tmux::detect_blocking_startup_prompt(tui_kind, &pre_screen)
            {
                log::warn!("interactive dispatch to {pane} blocked: {reason}");
                let mut checks = gate.checks;
                checks.push((GateCheck::InputEmpty, false));
                return Ok(DeliveryReport {
                    level: DeliveryLevel::L2Inject,
                    status: DeliveryStatus::Failed,
                    gate: Some(GateReport::from_checks(checks, Some(reason.to_string()))),
                    pane: Some(pane),
                    ack: None,
                });
            }
        }

        let mut ack_rx = match (
            &session_id,
            should_register_working_ack(discovered_only, tui_agent, pre_state),
        ) {
            (Some(sid), true) => Some(self.register_ack(sid)),
            _ => None,
        };

        let core_paste = self.clone();
        let pane_for_paste = pane.clone();
        let paste_text = clean_text.clone();
        let pasted = tokio::task::spawn_blocking(move || {
            core_paste
                .inner
                .mux
                .paste_interactive_text(&pane_for_paste, &paste_text)
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

        let injected = match pasted {
            Ok(()) => {
                if settle_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(settle_ms)).await;
                }
                // When injecting into an idle TUI (`settle_ms >= 100`), verify that the TUI's
                // event loop has actually consumed and rendered the bracketed paste out of stdin
                // before sending `C-m` — preventing `\x1b[200~...\x1b[201~` and `\r` from
                // coalescing into one delayed `stdin.read()` chunk (which Ink swallows).
                if settle_ms >= 100
                    && tui_agent.is_some()
                    && !was_working
                    && !pre_screen.trim().is_empty()
                {
                    let pre_trimmed = pre_screen.trim();
                    let mut waited_for_echo = false;
                    for _ in 0..2 {
                        let core_mid = self.clone();
                        let pane_mid = pane.clone();
                        let mid_screen = tokio::task::spawn_blocking(move || {
                            core_mid
                                .inner
                                .mux
                                .capture_visible_screen(&pane_mid)
                                .unwrap_or_default()
                        })
                        .await
                        .unwrap_or_default();
                        if !mid_screen.trim().is_empty() && mid_screen.trim() != pre_trimmed {
                            break;
                        }
                        waited_for_echo = true;
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                    if waited_for_echo {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                    }
                }
                let core_enter = self.clone();
                let pane_for_enter = pane.clone();
                tokio::task::spawn_blocking(move || {
                    core_enter.inner.mux.submit_enter(&pane_for_enter)
                })
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
            }
            Err(e) => Err(e),
        };

        self.invalidate_pane_capture(&pane);
        match injected {
            Ok(()) => {
                // Post-injection verification for TUI agents with a real visible screen capture:
                // detect copy-mode races, dead panes, or pasted text stuck unsubmitted in the
                // input box (and safely retry `C-m` up to 2 times before reporting Unconfirmed).
                if let Some(tui_kind) = tui_agent {
                    if !pre_screen.trim().is_empty() {
                        let verify_outcome = self
                            .verify_and_retry_interactive_submit(
                                &pane,
                                tui_kind,
                                &pre_screen,
                                &clean_text,
                                &mut ack_rx,
                                was_working,
                            )
                            .await?;
                        match verify_outcome {
                            InteractiveVerify::Confirmed => {
                                return Ok(DeliveryReport {
                                    level: DeliveryLevel::L2Inject,
                                    status: DeliveryStatus::Delivered,
                                    gate: Some(gate),
                                    pane: Some(pane),
                                    ack: Some(if exited_copy_mode {
                                        "exited_copy_mode_confirmed".to_string()
                                    } else {
                                        "confirmed".to_string()
                                    }),
                                });
                            }
                            InteractiveVerify::Proceed => {}
                            InteractiveVerify::Failed(reason) => {
                                log::warn!(
                                    "interactive dispatch to {pane} failed post-check: {reason}"
                                );
                                return Ok(DeliveryReport {
                                    level: DeliveryLevel::L2Inject,
                                    status: DeliveryStatus::Failed,
                                    gate: Some(GateReport::from_checks(gate.checks, Some(reason))),
                                    pane: Some(pane),
                                    ack: None,
                                });
                            }
                            InteractiveVerify::Unconfirmed { ack, reason } => {
                                log::warn!("interactive dispatch to {pane} unconfirmed: {reason}");
                                return Ok(DeliveryReport {
                                    level: DeliveryLevel::L2Inject,
                                    status: DeliveryStatus::Unconfirmed,
                                    gate: Some(GateReport::from_checks(gate.checks, Some(reason))),
                                    pane: Some(pane),
                                    ack: Some(ack),
                                });
                            }
                        }
                    }
                }

                Ok(DeliveryReport {
                    level: DeliveryLevel::L2Inject,
                    status: DeliveryStatus::Delivered,
                    gate: Some(gate),
                    pane: Some(pane),
                    ack: Some(if discovered_only {
                        "unverified_legacy".to_string()
                    } else if exited_copy_mode {
                        "exited_copy_mode".to_string()
                    } else {
                        "sent".to_string()
                    }),
                })
            }
            Err(starfane_tmux::TmuxError::InvalidText(m)) => Err(ApiError::bad_request(m)),
            Err(e) => {
                log::warn!("interactive inject into {pane} failed: {e}");
                Ok(DeliveryReport {
                    level: DeliveryLevel::L2Inject,
                    status: DeliveryStatus::Failed,
                    gate: Some(GateReport::from_checks(
                        gate.checks,
                        Some(format!("inject failed: {e}")),
                    )),
                    pane: Some(pane),
                    ack: None,
                })
            }
        }
    }

    pub(crate) async fn verify_and_retry_interactive_submit(
        &self,
        pane: &PaneId,
        agent: AgentKind,
        pre_screen: &str,
        clean_text: &str,
        ack_rx: &mut Option<tokio::sync::oneshot::Receiver<()>>,
        was_working: bool,
    ) -> Result<InteractiveVerify, ApiError> {
        // Retry schedule: idle sessions use [220, 260, 280]ms / [250, 350]ms; already-Working
        // sessions absorb slow Ink/TUI paste redraws, so allow 3 retries with wider settle windows.
        const IDLE_OBSERVE_WINDOWS_MS: [u64; 3] = [220, 260, 280];
        const IDLE_RETRY_SETTLE_MS: [u64; 2] = [250, 350];
        const WORKING_OBSERVE_WINDOWS_MS: [u64; 4] = [260, 320, 380, 420];
        const WORKING_RETRY_SETTLE_MS: [u64; 3] = [320, 420, 520];
        let observe_windows: &[u64] = if was_working {
            &WORKING_OBSERVE_WINDOWS_MS
        } else {
            &IDLE_OBSERVE_WINDOWS_MS
        };
        let retry_settles: &[u64] = if was_working {
            &WORKING_RETRY_SETTLE_MS
        } else {
            &IDLE_RETRY_SETTLE_MS
        };

        for (attempt, &observe_ms) in observe_windows.iter().enumerate() {
            if wait_or_ack(ack_rx, Duration::from_millis(observe_ms)).await {
                return Ok(InteractiveVerify::Confirmed);
            }

            let core_chk = self.clone();
            let pane_chk = pane.clone();
            let probed = tokio::task::spawn_blocking(move || {
                let panes = core_chk.inner.mux.list_all_panes().ok()?;
                let info = panes.into_iter().find(|p| p.pane_id == pane_chk)?;
                let screen = core_chk
                    .inner
                    .mux
                    .capture_visible_screen(&pane_chk)
                    .unwrap_or_default();
                Some((info, screen))
            })
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

            let Some((post_pane, post_screen)) = probed else {
                return Ok(InteractiveVerify::Failed(format!(
                    "pane {pane} disappeared during injection"
                )));
            };
            if post_pane.dead {
                return Ok(InteractiveVerify::Failed(
                    "pane exited during injection".to_string(),
                ));
            }
            if post_pane.in_mode {
                return Ok(InteractiveVerify::Unconfirmed {
                    ack: "copy_mode_race".to_string(),
                    reason: "pane entered copy-mode during injection".to_string(),
                });
            }
            if let Some(reason) = starfane_tmux::detect_blocking_startup_prompt(agent, &post_screen)
            {
                if starfane_tmux::detect_blocking_startup_prompt(agent, pre_screen).is_none() {
                    return Ok(InteractiveVerify::Unconfirmed {
                        ack: "blocking_prompt_race".to_string(),
                        reason: reason.to_string(),
                    });
                }
            }

            let stuck = starfane_tmux::is_paste_stuck_in_prompt(
                agent,
                pre_screen,
                &post_screen,
                post_pane.cursor_y,
                clean_text,
            );
            if !stuck {
                if !was_working
                    && attempt + 1 < observe_windows.len()
                    && !post_screen.trim().is_empty()
                    && post_screen.trim() == pre_screen.trim()
                {
                    // Visible screen has not changed by a single character since before paste
                    // (neither submitted user turn/spinner nor echoed prompt draft). Keep observing
                    // the next window so a lagging Node/Ink TUI that renders the paste late with a
                    // swallowed `C-m` is still caught and retried!
                    continue;
                }
                return Ok(InteractiveVerify::Proceed);
            }

            if let Some(&retry_settle) = retry_settles.get(attempt) {
                log::info!(
                    "interactive dispatch to {pane}: text still in input box, retrying Enter (attempt {})",
                    attempt + 1
                );
                if wait_or_ack(ack_rx, Duration::from_millis(retry_settle)).await {
                    return Ok(InteractiveVerify::Confirmed);
                }
                let core_re = self.clone();
                let pane_re = pane.clone();
                let res =
                    tokio::task::spawn_blocking(move || core_re.inner.mux.submit_enter(&pane_re))
                        .await
                        .map_err(|e| ApiError::internal(e.to_string()))?;
                if let Err(e) = res {
                    return Ok(InteractiveVerify::Failed(format!(
                        "retry enter failed: {e}"
                    )));
                }
            } else {
                return Ok(InteractiveVerify::Unconfirmed {
                    ack: "stuck_in_prompt".to_string(),
                    reason: "text appears stuck in terminal input box after submit retries"
                        .to_string(),
                });
            }
        }
        Ok(InteractiveVerify::Proceed)
    }

    fn consume_delivered_message(&self, sid: &SessionId, item_id: &str) {
        let snapshot = {
            let mut st = lock(&self.inner.state);
            if let Some(entries) = st.inbox.get_mut(sid) {
                entries.retain(|e| !(e.item.id == item_id && e.item.kind == InboxKind::Message));
            }
            if st.inbox.get(sid).is_some_and(Vec::is_empty) {
                st.inbox.remove(sid);
            }
            st.recount_unread(sid);
            st.sessions.get(sid).cloned()
        };
        self.mark_dirty();
        if let Some(s) = snapshot {
            self.publish_session(s);
        }
    }

    fn resolve_interactive_target(
        &self,
        target: &DispatchTarget,
    ) -> Result<(Option<SessionId>, PaneId, bool, Option<AgentKind>), ApiError> {
        let st = lock(&self.inner.state);
        match target {
            DispatchTarget::Session { id } => {
                let s = st
                    .sessions
                    .get(id)
                    .ok_or_else(|| ApiError::not_found(format!("session {id}")))?;
                if s.state == SessionState::Ended {
                    return Err(ApiError::new(
                        ErrorCode::Conflict,
                        format!("session {id} has ended"),
                    ));
                }
                let pane = s
                    .pane
                    .clone()
                    .ok_or_else(|| ApiError::not_found(format!("session {id} has no tmux pane")))?;
                Ok((Some(id.clone()), pane, s.discovered_only, Some(s.agent)))
            }
            DispatchTarget::Pane { id } => match st.session_for_pane(id) {
                Some(s) => Ok((
                    Some(s.session_id.clone()),
                    id.clone(),
                    s.discovered_only,
                    Some(s.agent),
                )),
                None => Ok((None, id.clone(), true, None)),
            },
            DispatchTarget::Stage { pipeline_id, stage } => {
                let p = st
                    .pipelines
                    .get(pipeline_id)
                    .ok_or_else(|| ApiError::not_found(format!("pipeline {pipeline_id}")))?;
                let stage_spec = p
                    .stage(*stage)
                    .ok_or_else(|| ApiError::not_found(format!("stage {stage}")))?;
                if let Some(sid) = &stage_spec.session_id {
                    if let Some(s) = st.sessions.get(sid) {
                        if let Some(pane) = &s.pane {
                            return Ok((
                                Some(sid.clone()),
                                pane.clone(),
                                s.discovered_only,
                                Some(s.agent),
                            ));
                        }
                    }
                }
                if let Some(pane) = &stage_spec.pane {
                    return Ok((stage_spec.session_id.clone(), pane.clone(), true, None));
                }
                Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!("stage {stage} of {pipeline_id} has no bound pane yet"),
                ))
            }
        }
    }

    fn resolve_dispatch_target(&self, target: &DispatchTarget) -> Result<SessionId, ApiError> {
        let st = lock(&self.inner.state);
        match target {
            DispatchTarget::Session { id } => st
                .sessions
                .contains_key(id)
                .then(|| id.clone())
                .ok_or_else(|| ApiError::not_found(format!("session {id}"))),
            DispatchTarget::Pane { id } => st
                .session_for_pane(id)
                .map(|s| s.session_id.clone())
                .ok_or_else(|| ApiError::not_found(format!("no live session in pane {id}"))),
            DispatchTarget::Stage { pipeline_id, stage } => {
                let p = st
                    .pipelines
                    .get(pipeline_id)
                    .ok_or_else(|| ApiError::not_found(format!("pipeline {pipeline_id}")))?;
                p.stage(*stage)
                    .and_then(|s| s.session_id.clone())
                    .ok_or_else(|| {
                        ApiError::new(
                            ErrorCode::Conflict,
                            format!("stage {stage} of {pipeline_id} has no bound session yet"),
                        )
                    })
            }
        }
    }

    /// Try L1 (codex) then L2 for an already-stored inbox entry.
    pub(crate) async fn deliver_line(
        &self,
        session_id: &SessionId,
        line: &str,
        allow: &[DeliveryLevel],
    ) -> DeliveryReport {
        let session = lock(&self.inner.state).sessions.get(session_id).cloned();
        let Some(session) = session else {
            return DeliveryReport {
                level: DeliveryLevel::L0Inbox,
                status: DeliveryStatus::Queued,
                gate: None,
                pane: None,
                ack: None,
            };
        };
        if self.is_upgrade_blocking_sessions(session.effective_host_id(), session.agent) {
            return DeliveryReport {
                level: DeliveryLevel::L0Inbox,
                status: DeliveryStatus::Queued,
                gate: None,
                pane: session.pane.clone(),
                ack: Some("agent_upgrading".into()),
            };
        }
        let ack_timeout = Duration::from_millis(self.inner.cfg.gate.ack_timeout_ms.max(1000));

        if allow.contains(&DeliveryLevel::L1CodexQueue)
            && session.agent == AgentKind::Codex
            && !session.is_subagent
            && !session.discovered_only
        {
            let ack = self.register_ack(session_id);
            match self.codex_queue(&session, line).await {
                Ok(()) => {
                    if tokio::time::timeout(ack_timeout, ack).await.is_ok() {
                        self.mark_inbox_poked(session_id);
                        return DeliveryReport {
                            level: DeliveryLevel::L1CodexQueue,
                            status: DeliveryStatus::Delivered,
                            gate: None,
                            pane: session.pane.clone(),
                            ack: None,
                        };
                    }
                    log::info!("codex queue for {session_id}: no ACK, falling back to L2");
                }
                Err(e) => log::info!("codex queue for {session_id} failed: {e}; trying L2"),
            }
        }

        if allow.contains(&DeliveryLevel::L2Inject) {
            if let Some(pane) = session.pane.clone() {
                let (host_opt, local_pane) = {
                    let (h, p) = starfane_tmux::split_host_prefix(pane.as_str());
                    (h.map(str::to_string), p.to_string())
                };
                if let Some(host) = host_opt {
                    if matches!(session.state, SessionState::Suspended | SessionState::Ended) {
                        return DeliveryReport {
                            level: DeliveryLevel::L0Inbox,
                            status: DeliveryStatus::Queued,
                            gate: None,
                            pane: Some(pane),
                            ack: Some(format!("remote:{host}:not_awake")),
                        };
                    }
                    let core_key = Arc::as_ptr(&self.inner) as usize;
                    let pane_lock = acquire_pane_inject_lock(core_key, &pane);
                    let _pane_guard = pane_lock.lock().await;
                    let Some(provider) = self.remote_node(&HostId::new(&host)) else {
                        return DeliveryReport {
                            level: DeliveryLevel::L0Inbox,
                            status: DeliveryStatus::Queued,
                            gate: None,
                            pane: Some(pane),
                            ack: Some(format!("unknown_remote_host:{host}")),
                        };
                    };
                    let remote_sid = session_id
                        .as_str()
                        .strip_prefix(&format!("{host}:"))
                        .map(SessionId::new);
                    let settle_ms = self.gate_config().paste_settle_ms;
                    return match provider
                        .dispatch_interactive(
                            remote_sid.as_ref(),
                            &PaneId::new(&local_pane),
                            line,
                            settle_ms,
                        )
                        .await
                    {
                        Ok(mut rep) => {
                            if rep.pane.is_none() {
                                rep.pane = Some(pane.clone());
                            }
                            if rep.ack.is_none() {
                                rep.ack = Some(format!("remote:{host}"));
                            }
                            if rep.status == DeliveryStatus::Delivered {
                                self.mark_inbox_poked(session_id);
                            } else if rep.status == DeliveryStatus::Unconfirmed {
                                // Bytes were already sent into the PTY: stop auto-poking so
                                // subsequent sweeps never re-inject or spam DeliveryUnconfirmed.
                                self.mark_inbox_poked(session_id);
                                self.add_unconfirmed(&session, line);
                            }
                            rep
                        }
                        Err(e) => {
                            log::warn!(
                                "remote handoff deliver to {host}/{local_pane} failed: {}",
                                e.message
                            );
                            DeliveryReport {
                                level: DeliveryLevel::L0Inbox,
                                status: DeliveryStatus::Queued,
                                gate: None,
                                pane: Some(pane),
                                ack: Some(format!("remote_err:{}", e.message)),
                            }
                        }
                    };
                }
                let core_key = Arc::as_ptr(&self.inner) as usize;
                let pane_lock = acquire_pane_inject_lock(core_key, &pane);
                let _pane_guard = pane_lock.lock().await;
                let gate = self.check_gate(&session, &pane).await;
                if gate.passed {
                    let is_tui = matches!(
                        session.agent,
                        AgentKind::Claude | AgentKind::Codex | AgentKind::Agy | AgentKind::Dsh
                    );
                    let pre_screen = if is_tui && !session.discovered_only {
                        let core_cap = self.clone();
                        let p_cap = pane.clone();
                        tokio::task::spawn_blocking(move || {
                            core_cap
                                .inner
                                .mux
                                .capture_visible_screen(&p_cap)
                                .unwrap_or_default()
                        })
                        .await
                        .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let mut ack_opt = Some(self.register_ack(session_id));
                    let core_paste = self.clone();
                    let (p_paste, text, cfg) = (pane.clone(), line.to_string(), self.gate_config());
                    let settle_ms =
                        starfane_tmux::adaptive_paste_settle_ms(cfg.paste_settle_ms, &text);
                    let pasted = tokio::task::spawn_blocking(move || {
                        core_paste
                            .inner
                            .mux
                            .paste_pointer_text(&p_paste, &text, &cfg)
                    })
                    .await;
                    let injected = match pasted {
                        Ok(Ok(())) => {
                            if settle_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(settle_ms)).await;
                            }
                            let core_enter = self.clone();
                            let p_enter = pane.clone();
                            tokio::task::spawn_blocking(move || {
                                core_enter.inner.mux.submit_enter(&p_enter)
                            })
                            .await
                        }
                        other => other,
                    };
                    match injected {
                        Ok(Ok(())) => {
                            if session.discovered_only {
                                self.mark_inbox_poked(session_id);
                                return DeliveryReport {
                                    level: DeliveryLevel::L2Inject,
                                    status: DeliveryStatus::Delivered,
                                    gate: Some(gate),
                                    pane: Some(pane),
                                    ack: Some("unverified_legacy".into()),
                                };
                            }
                            if is_tui && !pre_screen.trim().is_empty() {
                                if let Ok(verify) = self
                                    .verify_and_retry_interactive_submit(
                                        &pane,
                                        session.agent,
                                        &pre_screen,
                                        line,
                                        &mut ack_opt,
                                        false,
                                    )
                                    .await
                                {
                                    match verify {
                                        InteractiveVerify::Confirmed => {
                                            self.mark_inbox_poked(session_id);
                                            return DeliveryReport {
                                                level: DeliveryLevel::L2Inject,
                                                status: DeliveryStatus::Delivered,
                                                gate: Some(gate),
                                                pane: Some(pane),
                                                ack: Some("confirmed".into()),
                                            };
                                        }
                                        InteractiveVerify::Proceed => {}
                                        InteractiveVerify::Failed(reason) => {
                                            log::warn!(
                                                "deliver_line inject to {pane} failed post-check: {reason}"
                                            );
                                            return DeliveryReport {
                                                level: DeliveryLevel::L2Inject,
                                                status: DeliveryStatus::Failed,
                                                gate: Some(GateReport::from_checks(
                                                    gate.checks,
                                                    Some(reason),
                                                )),
                                                pane: Some(pane),
                                                ack: None,
                                            };
                                        }
                                        InteractiveVerify::Unconfirmed { ack, reason } => {
                                            log::warn!(
                                                "deliver_line inject to {pane} unconfirmed: {reason}"
                                            );
                                            self.mark_inbox_poked(session_id);
                                            self.add_unconfirmed(&session, line);
                                            return DeliveryReport {
                                                level: DeliveryLevel::L2Inject,
                                                status: DeliveryStatus::Unconfirmed,
                                                gate: Some(GateReport::from_checks(
                                                    gate.checks,
                                                    Some(reason),
                                                )),
                                                pane: Some(pane),
                                                ack: Some(ack),
                                            };
                                        }
                                    }
                                }
                            }
                            let acked = if let Some(ack) = ack_opt {
                                tokio::time::timeout(ack_timeout, ack).await.is_ok()
                            } else {
                                true
                            };
                            if acked {
                                self.mark_inbox_poked(session_id);
                            } else {
                                self.mark_inbox_poked(session_id);
                                self.add_unconfirmed(&session, line);
                            }
                            return DeliveryReport {
                                level: DeliveryLevel::L2Inject,
                                status: if acked {
                                    DeliveryStatus::Delivered
                                } else {
                                    DeliveryStatus::Unconfirmed
                                },
                                gate: Some(gate),
                                pane: Some(pane),
                                ack: None,
                            };
                        }
                        Ok(Err(e)) => log::warn!("inject into {pane} failed: {e}"),
                        Err(e) => log::error!("inject task failed: {e}"),
                    }
                    return DeliveryReport {
                        level: DeliveryLevel::L2Inject,
                        status: DeliveryStatus::Failed,
                        gate: Some(gate),
                        pane: Some(pane),
                        ack: None,
                    };
                }
                log::info!(
                    "wake pointer to {session_id} ({pane}) queued by gate: {:?}",
                    gate.detail
                );
                return DeliveryReport {
                    level: DeliveryLevel::L0Inbox,
                    status: DeliveryStatus::Queued,
                    gate: Some(gate),
                    pane: Some(pane),
                    ack: None,
                };
            }
        }
        DeliveryReport {
            level: DeliveryLevel::L0Inbox,
            status: DeliveryStatus::Queued,
            gate: None,
            pane: session.pane.clone(),
            ack: None,
        }
    }

    async fn check_gate(&self, session: &SessionRecord, pane: &PaneId) -> GateReport {
        let core = self.clone();
        let (pane, state, agent, cfg) = (
            pane.clone(),
            session.state,
            session.agent,
            self.gate_config(),
        );
        tokio::task::spawn_blocking(move || {
            let panes = core.inner.mux.list_all_panes().map_err(|e| e.to_string())?;
            let clients = core
                .inner
                .mux
                .list_all_clients()
                .map_err(|e| e.to_string())?;
            let info = panes
                .into_iter()
                .find(|p| p.pane_id == pane)
                .ok_or_else(|| format!("pane {pane} not found"))?;
            let line = core
                .inner
                .mux
                .cursor_line(&pane, info.cursor_y)
                .map_err(|e| e.to_string())?;
            let screen = core.inner.mux.capture_visible_screen(&pane).ok();
            Ok::<_, String>(starfane_tmux::check_injection_gate_with_screen(
                &info,
                &clients,
                state,
                agent,
                &line,
                screen.as_deref(),
                &cfg,
                id::now_ms() / 1000,
            ))
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .unwrap_or_else(|e| GateReport::from_checks(vec![(GateCheck::PaneAlive, false)], Some(e)))
    }

    async fn codex_queue(&self, session: &SessionRecord, line: &str) -> Result<(), String> {
        let bin = self.inner.cfg.agent_bin(AgentKind::Codex);
        let thread = session.session_id.0.clone();
        // `--message=` form + safe prefix: codex rejects `--` and leading dashes (spikes §2).
        let msg = if line.starts_with("starfane:") {
            line.to_string()
        } else {
            format!("starfane: {line}")
        };
        tokio::task::spawn_blocking(move || {
            let out = Command::new(&bin)
                .args([
                    "queue",
                    "--thread",
                    &thread,
                    &format!("--message={msg}"),
                    "--resume",
                ])
                .output()
                .map_err(|e| format!("{bin} queue: {e}"))?;
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !out.status.success() {
                return Err(format!("exit {:?}: {}", out.status.code(), stderr.trim()));
            }
            if stderr.contains("could not resume thread") {
                return Err(format!("queued but not resumed: {}", stderr.trim()));
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    fn mark_inbox_poked(&self, session: &SessionId) {
        let mut st = lock(&self.inner.state);
        if let Some(entries) = st.inbox.get_mut(session) {
            for e in entries.iter_mut() {
                e.poke_pending = false;
            }
        }
        drop(st);
        self.mark_dirty();
    }

    fn add_unconfirmed(&self, session: &SessionRecord, line: &str) {
        {
            let mut st = lock(&self.inner.state);
            st.unconfirmed
                .retain(|a| a.session_id.as_ref() != Some(&session.session_id));
            st.unconfirmed.push(AttentionItem {
                kind: attention::DELIVERY_UNCONFIRMED.into(),
                title: format!(
                    "投递未确认：{}@{} — {}",
                    session.agent,
                    session.pane.as_ref().map(|p| p.as_str()).unwrap_or("?"),
                    util::sanitize_line(line, 60)
                ),
                pipeline_id: session.stage.as_ref().map(|s| s.pipeline_id.clone()),
                session_id: Some(session.session_id.clone()),
                review_id: None,
                since_ms: id::now_ms(),
            });
        }
        self.mark_dirty();
        self.notify(crate::notice::Notice {
            key: format!("unconf-{}", util::short_id(session.session_id.as_str())),
            kind: crate::notice::NoticeKind::DeliveryUnconfirmed,
            title: "⚠ 投递未确认".into(),
            body_md: format!(
                "向 {}@{} 注入的消息 3–5 秒内未收到确认，请到终端查看：\n`{}`",
                session.agent,
                session.pane.as_ref().map(|p| p.as_str()).unwrap_or("?"),
                util::sanitize_line(line, 200)
            ),
            pipeline_id: session.stage.as_ref().map(|s| s.pipeline_id.clone()),
            session_id: Some(session.session_id.clone()),
            review_id: None,
            actions: Vec::new(),
            binding_form: Vec::new(),
            reply_session: None,
            target_chat_override: None,
            interactive_prompt: None,
        });
    }

    /// On idle: retry delivery for undelivered inbox items.
    /// For a single short queued user message (≤ 300 chars, single-line, no attachment pointer),
    /// injects the message text directly instead of wrapping it in a `read_inbox` pointer.
    /// Stale ad-hoc `InboxKind::Message` items older than 10 minutes are expired from auto-poking
    /// so previously retyped prompts are never unexpectedly replayed later.
    pub(crate) async fn poke_pending_inbox(&self, session_id: &SessionId) {
        let core = self.clone();
        let sid = session_id.clone();
        tokio::spawn(async move {
            // Brief settle after Stop/TurnComplete so TUI finishes redrawing its idle prompt
            // before `check_gate` inspects `cursor_line`.
            tokio::time::sleep(Duration::from_millis(400)).await;
            let status = core.poke_pending_inbox_now(&sid, false).await;
            log::debug!("idle poke {sid}: {status:?}");
        });
    }

    pub(crate) async fn sweep_pending_idle_inbox(&self) {
        let now_ms = id::now_ms();
        let candidates: Vec<(SessionId, u64, usize)> = {
            let mut st = lock(&self.inner.state);
            let mut dirty = false;
            let unconfirmed_sids: HashSet<SessionId> = st
                .unconfirmed
                .iter()
                .filter_map(|a| a.session_id.clone())
                .collect();
            let sids: Vec<SessionId> = st.inbox.keys().cloned().collect();
            let mut out = Vec::new();
            for sid in sids {
                if unconfirmed_sids.contains(&sid) {
                    continue;
                }
                let Some(s) = st.sessions.get(&sid).cloned() else {
                    continue;
                };
                if s.is_subagent || s.state != SessionState::Idle {
                    continue;
                }
                if s.is_local_host() && s.discovered_only {
                    continue;
                }
                if let Some(entries) = st.inbox.get_mut(&sid) {
                    for e in entries.iter_mut() {
                        if !e.delivered
                            && e.poke_pending
                            && e.item.kind != InboxKind::Message
                            && now_ms.saturating_sub(e.item.created_ms.max(s.state_since_ms))
                                > MAX_HANDOFF_IDLE_POKE_AGE_MS
                        {
                            e.poke_pending = false;
                            dirty = true;
                        }
                    }
                    let pending_entries: Vec<&super::state::InboxEntry> = entries
                        .iter()
                        .filter(|e| !e.delivered && e.poke_pending)
                        .collect();
                    let latest_created = pending_entries
                        .iter()
                        .map(|e| e.item.created_ms)
                        .max()
                        .unwrap_or(0);
                    if !pending_entries.is_empty()
                        && now_ms.saturating_sub(latest_created.max(s.state_since_ms))
                            >= IDLE_POKE_MIN_AGE_MS
                    {
                        out.push((sid, s.state_since_ms, pending_entries.len()));
                    }
                }
            }
            if dirty {
                drop(st);
                self.mark_dirty();
            }
            out
        };
        if candidates.is_empty() {
            return;
        }
        let due_sids: Vec<SessionId> = {
            let mut tracker = lock(&self.inner.idle_poke);
            candidates
                .into_iter()
                .filter(|(sid, state_since_ms, pending_count)| {
                    tracker.is_due(sid, *state_since_ms, *pending_count, now_ms)
                })
                .map(|(sid, _, _)| sid)
                .collect()
        };
        for sid in due_sids {
            let status = self.poke_pending_inbox_now(&sid, true).await;
            log::debug!("idle inbox sweep {sid}: {status:?}");
        }
    }

    pub(crate) async fn poke_pending_inbox_now(
        &self,
        session_id: &SessionId,
        from_sweep: bool,
    ) -> Option<DeliveryStatus> {
        const MAX_MESSAGE_POKE_AGE_MS: u64 = 10 * 60 * 1000;
        let _flight_guard = InFlightPokeGuard::acquire(self, session_id)?;
        let now_ms = id::now_ms();

        let (
            session,
            pending_count,
            direct_msg,
            first_title,
            poked_handoff_ids,
            tier2_packet,
            expired_any,
            min_age_unmet,
        ) = {
            let mut st = lock(&self.inner.state);
            let session = st.sessions.get(session_id).cloned()?;
            if session.is_subagent || session.state != SessionState::Idle {
                return None;
            }
            if from_sweep && session.is_local_host() && session.discovered_only {
                return None;
            }
            if st
                .unconfirmed
                .iter()
                .any(|a| a.session_id.as_ref() == Some(session_id))
            {
                return None;
            }
            let mut expired_any = false;
            if let Some(entries) = st.inbox.get_mut(session_id) {
                for e in entries.iter_mut() {
                    if !e.delivered && e.poke_pending {
                        let msg_expired = e.item.kind == InboxKind::Message
                            && now_ms.saturating_sub(e.item.created_ms) > MAX_MESSAGE_POKE_AGE_MS;
                        let handoff_expired = from_sweep
                            && e.item.kind != InboxKind::Message
                            && now_ms.saturating_sub(e.item.created_ms.max(session.state_since_ms))
                                > MAX_HANDOFF_IDLE_POKE_AGE_MS;
                        if msg_expired || handoff_expired {
                            e.poke_pending = false;
                            expired_any = true;
                        }
                    }
                }
            }
            let pending: Vec<&super::state::InboxEntry> = st
                .inbox
                .get(session_id)
                .map(|v| {
                    v.iter()
                        .filter(|e| !e.delivered && e.poke_pending)
                        .collect()
                })
                .unwrap_or_default();
            let latest_created = pending.iter().map(|e| e.item.created_ms).max().unwrap_or(0);
            let min_age_unmet = from_sweep
                && !pending.is_empty()
                && now_ms.saturating_sub(latest_created.max(session.state_since_ms))
                    < IDLE_POKE_MIN_AGE_MS;
            let first_title = pending
                .first()
                .map(|e| e.item.title.clone())
                .unwrap_or_default();
            let poked_handoff_ids: Vec<HandoffId> = pending
                .iter()
                .filter_map(|e| e.item.handoff_id.clone())
                .collect();
            let direct = if pending.len() == 1 && pending[0].item.kind == InboxKind::Message {
                let body = pending[0].item.body_md.trim();
                let is_short_plain = !body.is_empty()
                    && !body.contains('\n')
                    && body.chars().count() <= 300
                    && !body.starts_with('/')
                    && !body.contains("附粘贴内容")
                    && !body.contains("请阅读并处理以下粘贴内容")
                    && !body.contains("附图片：")
                    && !body.starts_with("请查看这张图片：")
                    && !body.starts_with("请查看以下图片：");
                is_short_plain.then(|| (pending[0].item.id.clone(), body.to_string()))
            } else {
                None
            };
            let tier2_packet = if !session.is_local_host() {
                poked_handoff_ids.first().and_then(|hid| {
                    let pkt = st.handoffs.get(hid).cloned()?;
                    if st.cold_handoff_ids.contains(hid) && pkt.body_md.is_empty() {
                        Some((hid.clone(), pkt, true))
                    } else {
                        Some((hid.clone(), pkt, false))
                    }
                })
            } else {
                None
            };
            (
                session,
                pending.len(),
                direct,
                first_title,
                poked_handoff_ids,
                tier2_packet,
                expired_any,
                min_age_unmet,
            )
        };
        if expired_any {
            self.mark_dirty();
        }
        if pending_count == 0 || min_age_unmet {
            return None;
        }
        if from_sweep
            && !lock(&self.inner.idle_poke).is_backoff_due(
                session_id,
                session.state_since_ms,
                pending_count,
                now_ms,
            )
        {
            return None;
        }

        let (direct_id, line) = match direct_msg {
            Some((id, text)) => (Some(id), text),
            None => (
                None,
                if pending_count == 1 {
                    format_wake_pointer(
                        &first_title,
                        "你有 1 条未读任务/消息，请调用 read_inbox 获取",
                    )
                } else {
                    format_wake_pointer(
                        &format!("{first_title} 等 {pending_count} 条"),
                        "你有未读任务/消息，请调用 read_inbox 获取",
                    )
                },
            ),
        };

        let mut tier2_inline_handoff_id: Option<HandoffId> = None;
        let report = if !session.is_local_host() {
            let host_id = HostId::new(session.effective_host_id());
            let provider = self.remote_node(&host_id)?;
            if provider.kind() == HostKind::Peer {
                // Peer hosts manage their own local session delivery and inbox sweeps.
                return None;
            }
            let pane = session.pane.as_ref()?;
            let (_, local_pane_str) = starfane_tmux::split_host_prefix(pane.as_str());
            let local_pane = PaneId::new(local_pane_str);
            if provider
                .is_pane_user_watching(&local_pane, self.inner.cfg.gate.user_inactive_secs)
                .await
            {
                DeliveryReport {
                    level: DeliveryLevel::L0Inbox,
                    status: DeliveryStatus::Queued,
                    gate: None,
                    pane: Some(pane.clone()),
                    ack: Some("remote_user_watching".into()),
                }
            } else if let Some((hid, mut packet, is_cold)) = tier2_packet {
                if is_cold {
                    if let Ok(db) = self.inner.store.db() {
                        if let Ok(Some(full)) = db.load_handoff_packet(&hid) {
                            packet = full;
                        }
                    }
                }
                tier2_inline_handoff_id = Some(packet.id.clone());
                self.deliver_handoff_tier2_inline_now(
                    &session,
                    &host_id,
                    provider.as_ref(),
                    &packet,
                )
                .await
            } else {
                self.deliver_line(session_id, &line, &[DeliveryLevel::L2Inject])
                    .await
            }
        } else {
            self.deliver_line(session_id, &line, &[DeliveryLevel::L2Inject])
                .await
        };

        match report.status {
            DeliveryStatus::Delivered => {
                if let Some(id) = direct_id {
                    self.consume_delivered_message(session_id, &id);
                }
                if let Some(t2_hid) = tier2_inline_handoff_id {
                    let updated = {
                        let mut st = lock(&self.inner.state);
                        if let Some(entries) = st.inbox.get_mut(session_id) {
                            for e in entries.iter_mut() {
                                if e.item.handoff_id.as_ref() == Some(&t2_hid) {
                                    e.delivered = true;
                                    e.poke_pending = false;
                                }
                            }
                        }
                        st.recount_unread(session_id);
                        st.sessions.get(session_id).cloned()
                    };
                    self.mark_dirty();
                    if let Some(s) = updated {
                        self.publish_session(s);
                    }
                    self.mark_handoff_delivered(&t2_hid);
                } else {
                    for hid in &poked_handoff_ids {
                        self.mark_handoff_delivered(hid);
                    }
                }
                lock(&self.inner.idle_poke).reset(session_id);
            }
            DeliveryStatus::Queued => {
                if from_sweep {
                    let attempts = lock(&self.inner.idle_poke).record_queued_attempt(
                        session_id,
                        session.state_since_ms,
                        pending_count,
                        id::now_ms(),
                    );
                    if attempts >= MAX_IDLE_POKE_ATTEMPTS {
                        log::warn!(
                            "idle poke {session_id}: exhausted {MAX_IDLE_POKE_ATTEMPTS} retries (ack={:?}, gate={:?})",
                            report.ack.as_deref(),
                            report.gate.as_ref().and_then(|g| g.detail.as_deref())
                        );
                    }
                }
            }
            DeliveryStatus::Unconfirmed => {
                if let Some(t2_hid) = tier2_inline_handoff_id {
                    {
                        let mut st = lock(&self.inner.state);
                        if let Some(entries) = st.inbox.get_mut(session_id) {
                            for e in entries.iter_mut() {
                                if e.item.handoff_id.as_ref() == Some(&t2_hid) {
                                    e.poke_pending = false;
                                }
                            }
                        }
                    }
                    self.mark_dirty();
                    self.add_unconfirmed(&session, &line);
                }
                lock(&self.inner.idle_poke).reset(session_id);
            }
            DeliveryStatus::Failed => {}
        }
        Some(report.status)
    }

    /// L4: spawn a new interactive session in a tmux window.
    pub(crate) async fn spawn_session(
        &self,
        plan: SpawnPlan,
    ) -> Result<(BindToken, PaneId), ApiError> {
        let token = BindToken(id::new_id(id::prefix::BIND));
        let bin = PathBuf::from(self.inner.cfg.agent_bin(plan.agent));
        let mut extra = crate::config::TeamConfig::load(std::path::Path::new(&plan.project_root))
            .map(|t| t.spawn_args.get(&plan.agent).cloned().unwrap_or_default())
            .unwrap_or_else(|e| {
                log::warn!("team.toml: {e}");
                Vec::new()
            });
        starfane_adapters::ensure_bypass_permission_arg(plan.agent, &mut extra);
        let home_env = self.effective_home_dir();
        starfane_adapters::ensure_ancestor_trust_args(
            plan.agent,
            std::path::Path::new(&plan.cwd),
            home_env.as_deref(),
            &mut extra,
        );
        starfane_adapters::ensure_codex_mcp_env_vars_arg(
            plan.agent,
            home_env.as_deref(),
            &mut extra,
        );
        let argv = starfane_adapters::build_l4_spawn_cmd(&starfane_adapters::SpawnRequest {
            agent: plan.agent,
            bin,
            cwd: PathBuf::from(&plan.cwd),
            model: plan.model.clone(),
            effort: plan.effort,
            name: Some(plan.name.clone()),
            prompt: plan.prompt.clone(),
            extra_args: extra,
        })
        .map_err(|e| ApiError::bad_request(format!("spawn command: {e}")))?;

        // Register the bind before the process can emit its first hook.
        lock(&self.inner.state).binds.insert(
            token.clone(),
            PendingBind {
                purpose: plan.purpose.clone(),
                agent: plan.agent,
                pane: None,
                session_id: None,
                created_ms: id::now_ms(),
            },
        );
        let core = self.clone();
        let root = plan.project_root.clone();
        let window = SpawnWindowArgs {
            name: format!("starfane:{}", plan.name),
            cwd: plan.cwd.clone(),
            token: token.clone(),
            argv,
        };
        let spawned = tokio::task::spawn_blocking(move || {
            let target_session = core
                .inner
                .tmux
                .list_panes()
                .ok()
                .and_then(|panes| {
                    panes
                        .into_iter()
                        .find(|p| super::util::path_starts_with(&p.current_path, &root))
                        .map(|p| p.session_name)
                })
                .or_else(|| Some(starfane_tmux::DEFAULT_AGENT_AUTO_SESSION.to_string()));
            core.inner.tmux.spawn_window(&starfane_tmux::SpawnWindow {
                target_session,
                create_session: true,
                window_name: window.name,
                cwd: PathBuf::from(window.cwd),
                env: vec![(paths::ENV_BIND.to_string(), window.token.0.clone())],
                argv: window.argv,
            })
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
        match spawned {
            Ok(pane) => {
                if let Some(b) = lock(&self.inner.state).binds.get_mut(&token) {
                    b.pane = Some(pane.clone());
                }
                self.mark_dirty();
                self.watch_spawn_startup(token.clone(), pane.clone());
                Ok((token, pane))
            }
            Err(e) => {
                lock(&self.inner.state).binds.remove(&token);
                Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("tmux spawn: {e}"),
                ))
            }
        }
    }

    /// Spawned TUIs can stall on a workspace-trust prompt (spikes §1): warn if
    /// no hook arrives within 15s.
    fn watch_spawn_startup(&self, token: BindToken, pane: PaneId) {
        let core = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(15)).await;
            let stalled = lock(&core.inner.state)
                .binds
                .get(&token)
                .is_some_and(|b| b.session_id.is_none());
            if !stalled {
                return;
            }
            {
                let mut st = lock(&core.inner.state);
                st.unconfirmed.push(AttentionItem {
                    kind: attention::DELIVERY_UNCONFIRMED.into(),
                    title: format!("新窗口 {pane} 15 秒内未上报 hook：可能停在信任确认/登录界面"),
                    pipeline_id: None,
                    session_id: Some(super::discover::legacy_session_id(&pane)),
                    review_id: None,
                    since_ms: id::now_ms(),
                });
            }
            core.mark_dirty();
            core.refresh_attention();
        });
    }

    /// Inbox key for a target: the live session, else the pending bind key.
    pub(crate) fn inbox_key_for_bind(token: &BindToken) -> SessionId {
        State::bind_inbox_key(token)
    }
}

fn collect_unique_stage_files(paths: &[PathBuf]) -> Result<Vec<(String, PathBuf)>, ApiError> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        if !seen.insert(p.clone()) {
            continue;
        }
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApiError::bad_request(format!(
                    "staged input file missing filename: {}",
                    p.display()
                ))
            })?
            .to_string();
        out.push((name, p.clone()));
    }
    Ok(out)
}

fn rewrite_staged_paths(input: &str, mappings: &[(String, String)]) -> String {
    let mut sorted = mappings.to_vec();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    let mut out = input.to_string();
    for (local, remote) in sorted {
        if !local.is_empty() && local != remote {
            out = out.replace(&local, &remote);
        }
    }
    out
}

pub(crate) enum InteractiveVerify {
    Confirmed,
    Proceed,
    Failed(String),
    Unconfirmed { ack: String, reason: String },
}

fn should_register_working_ack(
    discovered_only: bool,
    tui_agent: Option<AgentKind>,
    pre_state: Option<SessionState>,
) -> bool {
    !discovered_only && tui_agent.is_some() && pre_state != Some(SessionState::Working)
}

fn interactive_paste_settle_ms(base_ms: u64, text: &str, was_working: bool) -> u64 {
    if base_ms == 0 {
        return 0;
    }
    let eff_base = if was_working {
        base_ms.max(380)
    } else {
        base_ms
    };
    let settle = starfane_tmux::adaptive_paste_settle_ms(eff_base, text);
    if was_working {
        settle.min(1000)
    } else {
        settle
    }
}

/// Wait up to `dur`, returning `true` immediately if the session's Working ACK arrives.
async fn wait_or_ack(
    ack_rx: &mut Option<tokio::sync::oneshot::Receiver<()>>,
    dur: Duration,
) -> bool {
    if let Some(rx) = ack_rx.as_mut() {
        match tokio::time::timeout(dur, rx).await {
            Ok(Ok(())) => {
                *ack_rx = None;
                true
            }
            Ok(Err(_)) => {
                *ack_rx = None;
                false
            }
            Err(_) => false,
        }
    } else {
        tokio::time::sleep(dur).await;
        false
    }
}

struct SpawnWindowArgs {
    name: String,
    cwd: String,
    token: BindToken,
    argv: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_dispatch_payload_handles_short_long_and_attachments() {
        let dir = std::env::temp_dir().join(format!("starfane-paste-test-{}", id::new_id("T")));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Short text passes verbatim with no file created.
        let (out, path) = prepare_dispatch_payload(&dir, "  hello world  ", &[]).unwrap();
        assert_eq!(out, "hello world");
        assert!(path.is_none());

        // 2. Both empty is rejected.
        let err = prepare_dispatch_payload(
            &dir,
            "   ",
            &[PasteAttachment {
                kind: None,
                title: Some("empty".into()),
                content: "   ".into(),
                path: None,
                token: None,
            }],
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BadRequest);

        // 3. Moderate text (15 lines / 1200 chars) passes inline verbatim without spawning paste-*.md.
        let inline_quote = "a".repeat(1200);
        let (out_mod, p_mod) = prepare_dispatch_payload(&dir, &inline_quote, &[]).unwrap();
        assert_eq!(out_mod, inline_quote);
        assert!(p_mod.is_none());

        let moderate_lines = (1..=15)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (out_ml, p_ml) = prepare_dispatch_payload(&dir, &moderate_lines, &[]).unwrap();
        assert_eq!(out_ml, moderate_lines);
        assert!(p_ml.is_none());

        // 4. Text > 2400 chars is saved to <state_dir>/inputs/paste-*.md.
        let big = "a".repeat(2405);
        let (ptr_big, p_big) = prepare_dispatch_payload(&dir, &big, &[]).unwrap();
        let p_big = p_big.expect("saved file for >2400 chars");
        assert!(p_big.starts_with(dir.join("inputs")));
        assert!(!ptr_big.contains('\n'));
        assert!(ptr_big.contains(&p_big.display().to_string()));
        let content_big = std::fs::read_to_string(&p_big).unwrap();
        assert!(content_big.contains(&big));

        // 5. Text > 40 lines is saved to file.
        let many_lines = (1..=45)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (ptr_lines, p_lines) = prepare_dispatch_payload(&dir, &many_lines, &[]).unwrap();
        let p_lines = p_lines.expect("saved file for >40 lines");
        assert!(!ptr_lines.contains('\n'));
        assert!(ptr_lines.contains("共 45 行"));
        assert!(std::fs::read_to_string(&p_lines)
            .unwrap()
            .contains("line-45"));

        // 6. Legacy short instruction + unanchored attachment combines prefix + file path pointer.
        let att = vec![PasteAttachment {
            kind: Some("text".into()),
            title: Some("stacktrace".into()),
            content: "err1\nerr2\nerr3".into(),
            path: None,
            token: None,
        }];
        let (ptr_att, p_att) = prepare_dispatch_payload(&dir, "帮我定位这个报错", &att).unwrap();
        let p_att = p_att.expect("saved file for attachment");
        assert!(!ptr_att.contains('\n'));
        assert!(ptr_att.starts_with("帮我定位这个报错（附粘贴内容已保存至 "));
        assert!(ptr_att.contains("共 3 行"));
        let md = std::fs::read_to_string(&p_att).unwrap();
        assert!(md.contains("## stacktrace"));
        assert!(md.contains("err1\nerr2\nerr3"));

        // 7. Attachment-only (empty text) succeeds cleanly.
        let (ptr_only, p_only) = prepare_dispatch_payload(&dir, "", &att).unwrap();
        let p_only = p_only.expect("saved file for attachment-only");
        assert!(ptr_only.starts_with("请阅读并处理以下粘贴内容："));
        assert!(ptr_only.contains(&p_only.display().to_string()));

        // 8. Image attachment inside inputs/ works both image-only and with instruction;
        //    outside paths are rejected.
        let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let up = super::super::uploads::save_uploaded_image(
            &dir,
            Some("shot.png"),
            Some("image/png"),
            png_b64,
        )
        .unwrap();
        let img_att = vec![PasteAttachment {
            kind: Some("image".into()),
            title: Some("shot.png".into()),
            content: String::new(),
            path: Some(up.path.clone()),
            token: None,
        }];
        let (ptr_img_only, _) = prepare_dispatch_payload(&dir, "", &img_att).unwrap();
        assert!(
            ptr_img_only.starts_with("请查看这张图片："),
            "{ptr_img_only}"
        );
        assert!(ptr_img_only.contains(&up.id));

        let (ptr_img_txt, _) = prepare_dispatch_payload(&dir, "分析这张截图", &img_att).unwrap();
        assert!(
            ptr_img_txt.starts_with("分析这张截图（附图片："),
            "{ptr_img_txt}"
        );
        assert!(ptr_img_txt.ends_with("，请直接读取查看图片内容）"));

        let bad_img = vec![PasteAttachment {
            kind: Some("image".into()),
            title: None,
            content: String::new(),
            path: Some("/etc/passwd".into()),
            token: None,
        }];
        assert!(prepare_dispatch_payload(&dir, "look", &bad_img).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_dispatch_payload_preserves_inline_anchor_order() {
        let dir = std::env::temp_dir().join(format!("starfane-anchor-test-{}", id::new_id("T")));
        std::fs::create_dir_all(&dir).unwrap();

        let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let up = super::super::uploads::save_uploaded_image(
            &dir,
            Some("shot.png"),
            Some("image/png"),
            png_b64,
        )
        .unwrap();
        let canon_img = std::fs::canonicalize(&up.path).unwrap();
        let canon_img_str = canon_img.display().to_string();

        // 1. Interleaved quote A + follow-up A + screenshot + quote B + follow-up B (short enough for inline).
        let raw_inline = "先看第一段回复：[粘贴 #1]\n我对上面第一段的追问\n对照截图：[图片 #1]\n再看第二段：[粘贴 #2]\n针对第二段的修改要求";
        let atts_inline = vec![
            PasteAttachment {
                kind: Some("text".into()),
                title: Some("粘贴片段 #1".into()),
                content: "Agent 回复第一段行1\nAgent 回复第一段行2".into(),
                path: None,
                token: Some("[粘贴 #1]".into()),
            },
            PasteAttachment {
                kind: Some("image".into()),
                title: Some("shot.png".into()),
                content: String::new(),
                path: Some(up.path.clone()),
                token: Some("[图片 #1]".into()),
            },
            PasteAttachment {
                kind: Some("text".into()),
                title: Some("粘贴片段 #2".into()),
                content: "Agent 回复第二段".into(),
                path: None,
                token: Some("[粘贴 #2]".into()),
            },
        ];
        let (out_inline, path_inline) =
            prepare_dispatch_payload(&dir, raw_inline, &atts_inline).unwrap();
        assert_eq!(
            path_inline.as_deref(),
            Some(canon_img.as_path()),
            "inline anchored payload within bounds should return image path without spilling paste-*.md: {path_inline:?}"
        );
        let has_md = std::fs::read_dir(dir.join("inputs"))
            .unwrap()
            .flatten()
            .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("md"));
        assert!(
            !has_md,
            "inline anchored payload should not create paste-*.md"
        );
        let p_q1 = out_inline.find("Agent 回复第一段行1").unwrap();
        let p_f1 = out_inline.find("我对上面第一段的追问").unwrap();
        let p_img = out_inline
            .find(&format!("[图片: {canon_img_str}]"))
            .unwrap();
        let p_q2 = out_inline.find("Agent 回复第二段").unwrap();
        let p_f2 = out_inline.find("针对第二段的修改要求").unwrap();
        assert!(
            p_q1 < p_f1 && p_f1 < p_img && p_img < p_q2 && p_q2 < p_f2,
            "order destroyed in inline output:\n{out_inline}"
        );

        // 2. Same interleaved layout exceeding LONG_TEXT_LINE_THRESHOLD writes ONE ordered paste-*.md.
        let long_q1 = (1..=42)
            .map(|i| format!("long-quote-line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let atts_long = vec![
            PasteAttachment {
                kind: Some("text".into()),
                title: Some("粘贴片段 #1".into()),
                content: long_q1,
                path: None,
                token: Some("[粘贴 #1]".into()),
            },
            PasteAttachment {
                kind: Some("image".into()),
                title: Some("shot.png".into()),
                content: String::new(),
                path: Some(up.path.clone()),
                token: Some("[图片 #1]".into()),
            },
            PasteAttachment {
                kind: Some("text".into()),
                title: Some("粘贴片段 #2".into()),
                content: "第二段结论\n还有第二行".into(),
                path: None,
                token: Some("[粘贴 #2]".into()),
            },
        ];
        let (ptr_long, p_long) = prepare_dispatch_payload(&dir, raw_inline, &atts_long).unwrap();
        let p_long = p_long.expect("long anchored payload spills to ordered markdown");
        assert!(!ptr_long.contains('\n'), "{ptr_long}");
        assert!(
            ptr_long.contains(&p_long.display().to_string()),
            "{ptr_long}"
        );
        assert!(ptr_long.contains(&canon_img_str), "{ptr_long}");
        let saved_md = std::fs::read_to_string(&p_long).unwrap();
        assert!(!saved_md.contains("## 粘贴文本"));
        assert!(!saved_md.contains("## 粘贴内容"));
        let mp_q1 = saved_md.find("long-quote-line-1").unwrap();
        let mp_f1 = saved_md.find("我对上面第一段的追问").unwrap();
        let mp_img = saved_md.find(&format!("[图片: {canon_img_str}]")).unwrap();
        let mp_q2 = saved_md.find("第二段结论").unwrap();
        let mp_f2 = saved_md.find("针对第二段的修改要求").unwrap();
        assert!(
            mp_q1 < mp_f1 && mp_f1 < mp_img && mp_img < mp_q2 && mp_q2 < mp_f2,
            "order destroyed in spilled markdown:\n{saved_md}"
        );

        // 3. Non-recursive expansion: literal `[图片 #1]` / `[粘贴 #2]` inside `[粘贴 #1]` is untouched.
        let atts_nonrec = vec![
            PasteAttachment {
                kind: Some("text".into()),
                title: Some("粘贴片段 #1".into()),
                content: "原文内自带字面量 [图片 #1] 与 [粘贴 #2]".into(),
                path: None,
                token: Some("[粘贴 #1]".into()),
            },
            atts_inline[1].clone(),
            atts_inline[2].clone(),
        ];
        let (out_nonrec, _) = prepare_dispatch_payload(
            &dir,
            "引用：[粘贴 #1]\n图：[图片 #1]\n二：[粘贴 #2]",
            &atts_nonrec,
        )
        .unwrap();
        assert!(
            out_nonrec.contains("原文内自带字面量 [图片 #1] 与 [粘贴 #2]"),
            "{out_nonrec}"
        );

        // 4. Image-only token produces clean Chinese image pointer.
        let (ptr_tok_img, _) =
            prepare_dispatch_payload(&dir, "[图片 #1]", &[atts_inline[1].clone()]).unwrap();
        assert_eq!(ptr_tok_img, format!("请查看这张图片：{canon_img_str}"));

        // 5. Manually deleted token on a remaining pill is appended instead of silently dropped.
        let atts_mixed = vec![
            atts_inline[1].clone(),
            PasteAttachment {
                kind: Some("text".into()),
                title: Some("补充附件".into()),
                content: "未被占位符引用的补充片段".into(),
                path: None,
                token: Some("[粘贴 #9]".into()),
            },
        ];
        let (out_mixed, _) = prepare_dispatch_payload(&dir, "看图 [图片 #1]", &atts_mixed).unwrap();
        assert!(out_mixed.contains(&format!("[图片: {canon_img_str}]")));
        assert!(out_mixed.contains("未被占位符引用的补充片段"));

        // 6. Disallowed control characters (ESC) spill safely to paste-*.md.
        let atts_esc = vec![PasteAttachment {
            kind: Some("text".into()),
            title: None,
            content: "contains\x1besc".into(),
            path: None,
            token: Some("[粘贴 #1]".into()),
        }];
        let (ptr_esc, p_esc) =
            prepare_dispatch_payload(&dir, "check [粘贴 #1]", &atts_esc).unwrap();
        assert!(p_esc.is_some());
        assert!(!ptr_esc.chars().any(char::is_control));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn idle_poke_tracker_enforces_backoff_single_flight_and_resets_on_state_change() {
        let mut tracker = IdlePokeTracker::default();
        let sid = SessionId::new("s-poke");

        assert!(tracker.try_acquire_in_flight(&sid));
        assert!(!tracker.try_acquire_in_flight(&sid));
        assert!(!tracker.is_due(&sid, 100, 1, 10_000));
        tracker.release_in_flight(&sid);
        assert!(tracker.is_due(&sid, 100, 1, 10_000));

        // Exponential backoff progression across 4s, 8s, 16s, 32s, 60s, 120s and cap at MAX_IDLE_POKE_ATTEMPTS=12.
        tracker.record_queued_attempt(&sid, 100, 1, 10_000);
        assert!(!tracker.is_due(&sid, 100, 1, 13_999));
        assert!(tracker.is_due(&sid, 100, 1, 14_000));

        tracker.record_queued_attempt(&sid, 100, 1, 14_000);
        assert!(!tracker.is_due(&sid, 100, 1, 21_999));
        assert!(tracker.is_due(&sid, 100, 1, 22_000));

        for _ in 2..MAX_IDLE_POKE_ATTEMPTS {
            tracker.record_queued_attempt(&sid, 100, 1, 22_000);
        }
        assert!(!tracker.is_due(&sid, 100, 1, 999_999));

        // Advancing state_since_ms or pending_count resets capped backoff immediately.
        assert!(tracker.is_due(&sid, 101, 1, 22_001));
        tracker.record_queued_attempt(&sid, 101, 1, 30_000);
        assert!(!tracker.is_due(&sid, 101, 1, 31_000));
        assert!(tracker.is_due(&sid, 101, 2, 31_000));
    }

    #[test]
    fn working_interactive_send_skips_false_working_ack_and_scales_settle() {
        // Sending while already Working must NOT register a Working hook ACK waiter,
        // because ongoing tool calls fire Working events that do not confirm prompt submit.
        assert!(!should_register_working_ack(
            false,
            Some(AgentKind::Agy),
            Some(SessionState::Working)
        ));
        assert!(should_register_working_ack(
            false,
            Some(AgentKind::Agy),
            Some(SessionState::Idle)
        ));
        assert!(!should_register_working_ack(
            true,
            Some(AgentKind::Agy),
            Some(SessionState::Idle)
        ));
        assert!(!should_register_working_ack(
            false,
            None,
            Some(SessionState::Idle)
        ));

        // Settle pause enforces >= 380ms floor when Working (capped at 1000ms), while keeping 0 in tests.
        assert_eq!(interactive_paste_settle_ms(0, "继续", true), 0);
        assert_eq!(interactive_paste_settle_ms(250, "继续", false), 250);
        assert_eq!(interactive_paste_settle_ms(250, "继续", true), 380);
        assert!(interactive_paste_settle_ms(250, &"长文本\n".repeat(15), true) <= 1000);
    }

    #[tokio::test]
    async fn sweep_pending_idle_inbox_skips_discovered_only_and_unconfirmed_without_breaking_auto_spawned_quiet(
    ) {
        let dir = std::env::temp_dir().join(format!(
            "starfane-sweep-guards-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = crate::DaemonConfig {
            state_dir: dir.join("state"),
            socket: dir.join("state/starfaned.sock"),
            config: crate::config::StarfaneConfig::default(),
            web_dir: None,
            foreground: true,
        };
        cfg.config.paths.tmux = "/usr/bin/false".into();
        cfg.config.zellij.enabled = false;
        let core = Core::new(&cfg).unwrap();
        let mut notice_rx = core.subscribe_im_notices();

        let now_ms = id::now_ms();
        let make_idle = |id: &str, discovered_only: bool| SessionRecord {
            session_id: SessionId::new(id),
            agent: AgentKind::Claude,
            custom_agent: None,
            pane: Some(PaneId::new(format!("%{id}"))),
            pane_resolution: PaneResolution::Env,
            cwd: Some("/tmp".into()),
            git_root: Some("/tmp".into()),
            model: None,
            effort: None,
            state: SessionState::Idle,
            state_since_ms: now_ms - 20_000,
            last_event_id: None,
            last_event_ms: now_ms - 20_000,
            last_message: None,
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: Some("starfane-sessions:1.0".into()),
            tmux_label: None,
            discovered_only,
            transcript_path: None,
            metrics: None,
            host_id: None,
            host_display_name: None,
            mux_kind: None,
            resume_id: Some(id.into()),
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        };

        let s_disc = make_idle("disc-local", true);
        let s_unconf = make_idle("unconf-local", false);
        let mut s_auto = make_idle("auto-hooked", false);
        s_auto.state_since_ms = now_ms - 5_000;
        {
            let mut st = lock(&core.inner.state);
            st.sessions
                .insert(s_disc.session_id.clone(), s_disc.clone());
            st.sessions
                .insert(s_unconf.session_id.clone(), s_unconf.clone());
            st.sessions
                .insert(s_auto.session_id.clone(), s_auto.clone());
            st.mark_auto_spawned(&s_auto.session_id, s_auto.pane.as_ref());
            st.unconfirmed.push(AttentionItem {
                kind: attention::DELIVERY_UNCONFIRMED.into(),
                title: "already injected".into(),
                pipeline_id: None,
                session_id: Some(s_unconf.session_id.clone()),
                review_id: None,
                since_ms: now_ms - 5_000,
            });
        }
        for sid in [&s_disc.session_id, &s_unconf.session_id, &s_auto.session_id] {
            core.push_session_inbox(
                sid,
                InboxItem {
                    id: format!("M-{sid}"),
                    kind: InboxKind::Message,
                    from: None,
                    created_ms: now_ms - 10_000,
                    title: "hello".into(),
                    body_md: "run check".into(),
                    stage: None,
                    artifact: None,
                    handoff_id: None,
                    review_id: None,
                },
            );
        }

        // discovered_only & unconfirmed must NOT enter backoff table or get re-injected!
        core.sweep_pending_idle_inbox().await;
        assert!(core
            .poke_pending_inbox_now(&s_disc.session_id, true)
            .await
            .is_none());
        assert!(core
            .poke_pending_inbox_now(&s_unconf.session_id, true)
            .await
            .is_none());

        // Red line: auto_spawned session with unread/poked inbox stays silent on TurnComplete!
        assert!(
            core.enqueue_away_turn_complete_at(
                s_auto,
                crate::notice::Notice {
                    key: "k-auto".into(),
                    kind: crate::notice::NoticeKind::TurnComplete,
                    title: "done".into(),
                    body_md: "ok".into(),
                    pipeline_id: None,
                    session_id: Some(SessionId::new("auto-hooked")),
                    review_id: None,
                    actions: Vec::new(),
                    binding_form: Vec::new(),
                    reply_session: None,
                    target_chat_override: None,
                    interactive_prompt: None,
                },
                now_ms,
                5,
            )
            .is_none(),
            "auto_spawned TurnComplete must remain quiet after inbox queueing"
        );
        assert!(notice_rx.try_recv().is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
