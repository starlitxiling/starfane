//! Session Rollover ("接力新开"):
//! - Scheme A (`in_place`, default): suspend the bloated/old session in memory (detaching its
//!   pane while keeping `tmux_label` & `resume_id`), respawn a fresh interactive agent directly
//!   inside the same tmux pane (`tmux respawn-pane -k`), preserve window name/index/splits and
//!   Mutagen sync bindings, and deliver a high-density handoff brief once the new CLI is `Idle`.
//! - Scheme B (`side_by_side`): keep the old session running untouched and spawn a new sibling
//!   `<window>-next` window in the same tmux session.

use super::discover::{
    build_bare_interactive_cmd, dedup_window_name_in_session, legacy_session_id,
    parse_tmux_session_and_window, resolve_starfane_dsh_bin_and_extra, CodexSpawnOptions,
    SpawnedPaneMeta,
};
use super::git_diff::{is_secret_untracked_path, truncate_utf8_bytes, GitDiffQuery};
use super::rewind::is_synthetic_internal_user_msg;
use super::transcript::{
    resolve_transcript_path_with_home, TranscriptMessage, TranscriptMessageKind, TranscriptQuery,
    TranscriptRole,
};
use super::{lock, Core};
use serde::{Deserialize, Serialize};
use starfane_proto::*;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const MAX_ASSISTANT_EXCERPT_BYTES: usize = 1_800;
const MAX_USER_PROMPT_EXCERPT_BYTES: usize = 600;
const MAX_TRAILING_USER_PROMPTS: usize = 6;
const MAX_GIT_STAT_FILES: usize = 25;
const MAX_REFINER_INPUT_BYTES: usize = 32 * 1024;
const REFINER_TIMEOUT: Duration = Duration::from_secs(25);
const GIT_DIFF_TIMEOUT: Duration = Duration::from_millis(2_500);
const INLINE_BRIEF_CHAR_LIMIT: usize = 10_000;
const COMPACT_DELAY_MS: u64 = 1_500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestedMemoryDraft {
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RolloverPrepareRequest {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RolloverPrepareResponse {
    pub session_id: SessionId,
    pub host_id: String,
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_orchestrator: Option<AgyOrchestratorConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_name: Option<String>,
    pub can_in_place: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_transcript_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_db_size_bytes: Option<u64>,
    pub summary_md: String,
    pub lineage_footer_md: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_memory: Option<SuggestedMemoryDraft>,
    pub refiner_available: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RolloverRefineRequest {
    #[serde(default)]
    pub summary_md: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RolloverRefineResponse {
    pub refined: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refined_by: Option<String>,
    pub summary_md: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_memory: Option<SuggestedMemoryDraft>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RolloverExecuteRequest {
    #[serde(default)]
    pub mode: Option<String>,
    pub summary_md: String,
    #[serde(default)]
    pub agent: Option<AgentKind>,
    #[serde(default)]
    pub custom_agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub service_tier: Option<String>,
    #[serde(default)]
    pub agy_orchestrator: Option<AgyOrchestratorConfig>,
    #[serde(default)]
    pub window_name: Option<String>,
    #[serde(default)]
    pub save_to_memory: bool,
    #[serde(default)]
    pub memory_title: Option<String>,
    #[serde(default)]
    pub memory_content: Option<String>,
    #[serde(default)]
    pub memory_tags: Vec<String>,
    #[serde(default)]
    pub compact_old_agy_db: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RolloverExecuteResponse {
    pub old_session_id: SessionId,
    pub new_session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_pane_id: Option<PaneId>,
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_name: Option<String>,
    pub memory_saved: bool,
}

/// Choose the transcript path readable ON the session's execution host:
/// - `local` / `peer`: resolved native path
/// - `ssh` / `bridge`: `session.transcript_path` (remote native path, NOT Hub `remote-cache/`)
pub(crate) fn select_host_native_transcript_path(
    session: &SessionRecord,
    hub_resolved_path: Option<&Path>,
) -> Option<String> {
    if session.is_local_host() {
        hub_resolved_path
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| session.transcript_path.clone())
    } else {
        session
            .transcript_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains("/remote-cache/"))
            .map(str::to_string)
    }
}

pub(crate) fn build_lineage_footer_md(
    old_sid: &SessionId,
    agent: AgentKind,
    model: Option<&str>,
    agent_transcript_path: Option<&str>,
) -> String {
    let model_label = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    let mut out = format!(
        "---\n### 前序会话索引（按需检索，切勿整文件读入）\n- **前序会话 ID**: `{}` (`{}` · `{}`)\n",
        old_sid.as_str(),
        agent.as_str(),
        model_label
    );
    if let Some(tp) = agent_transcript_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!(
            "- **完整历史对话 JSONL**: `{tp}`\n  *(仅当用户追问前序历史细节、报错原文或早期代码片段时，优先使用 `rg` / `Grep` 定向检索该 JSONL 或按行分段读取，切勿一次性全量读入上下文。)*\n"
        ));
    }
    out.push_str(
        "- **接力约定**: 请用 2–3 句话简要确认已承接上述进展与工作区状态，无需重新通读代码库，等待下一步指令。",
    );
    out
}

fn infer_project_name(session: &SessionRecord) -> Option<String> {
    let root = session
        .git_root
        .as_deref()
        .or(session.cwd.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Path::new(root)
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn compact_excerpt(raw: &str, max_bytes: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let (head, truncated) = truncate_utf8_bytes(trimmed, max_bytes);
    if truncated {
        format!("{head}…")
    } else {
        head.to_string()
    }
}

pub(crate) fn build_deterministic_summary_md(
    session: &SessionRecord,
    messages: &[TranscriptMessage],
    git_stat_md: Option<&str>,
    memory_bullets: &[String],
) -> String {
    let user_msgs: Vec<String> = messages
        .iter()
        .filter(|m| m.role == TranscriptRole::User)
        .map(|m| m.text.trim())
        .filter(|t| !t.is_empty() && !is_synthetic_internal_user_msg(t))
        .map(|t| compact_excerpt(t, MAX_USER_PROMPT_EXCERPT_BYTES))
        .collect();

    let assistant_finals: Vec<String> = messages
        .iter()
        .filter(|m| {
            m.role == TranscriptRole::Assistant
                && matches!(
                    m.kind,
                    None | Some(TranscriptMessageKind::Final) | Some(TranscriptMessageKind::Plan)
                )
        })
        .map(|m| m.text.trim())
        .filter(|t| !t.is_empty())
        .map(|t| compact_excerpt(t, MAX_ASSISTANT_EXCERPT_BYTES))
        .collect();

    let mut md = String::new();
    md.push_str("## 任务目标与背景\n");
    if let Some(first_goal) = user_msgs.first() {
        md.push_str(first_goal);
        md.push_str("\n\n");
    } else if let Some(cwd) = session.cwd.as_deref().filter(|s| !s.trim().is_empty()) {
        md.push_str(&format!("工作目录: `{cwd}`\n\n"));
    } else {
        md.push_str("（前序会话尚无可读用户目标记录，请补充核心任务背景。）\n\n");
    }

    if user_msgs.len() > 1 {
        md.push_str("## 近期用户指令\n");
        let start = user_msgs.len().saturating_sub(MAX_TRAILING_USER_PROMPTS);
        let skip_first = usize::from(start == 0);
        for (i, prompt) in user_msgs[start + skip_first..].iter().enumerate() {
            let single_line = prompt.replace('\n', " ");
            md.push_str(&format!("{}. {}\n", i + 1, single_line));
        }
        md.push('\n');
    }

    md.push_str("## 最新进展与结论\n");
    if !assistant_finals.is_empty() {
        let start = assistant_finals.len().saturating_sub(2);
        for (i, reply) in assistant_finals[start..].iter().enumerate() {
            if i > 0 {
                md.push_str("\n---\n\n");
            }
            md.push_str(reply);
            md.push('\n');
        }
        md.push('\n');
    } else if let Some(last_msg) = session
        .last_message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        md.push_str(&compact_excerpt(last_msg, MAX_ASSISTANT_EXCERPT_BYTES));
        md.push_str("\n\n");
    } else {
        md.push_str("（暂无最终助手总结。）\n\n");
    }

    if let Some(err) = session
        .last_error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        md.push_str("## 当前报错 / 阻塞\n");
        md.push_str(&format!("`{}`\n\n", compact_excerpt(err, 500)));
    }

    if let Some(git_md) = git_stat_md.map(str::trim).filter(|s| !s.is_empty()) {
        md.push_str("## 工作区变更状态 (Git)\n");
        md.push_str(git_md);
        md.push_str("\n\n");
    }

    if !memory_bullets.is_empty() {
        md.push_str("## 已生效项目约定（Starfane Memory）\n");
        for b in memory_bullets {
            md.push_str("- ");
            md.push_str(b.trim());
            md.push('\n');
        }
        md.push('\n');
    }

    md.trim().to_string()
}

fn format_git_stat_md(resp: &SessionGitDiffResponse) -> Option<String> {
    if !resp.is_git_repo {
        return None;
    }
    let branch = resp.branch.as_deref().unwrap_or("HEAD");
    if resp.files.is_empty() {
        return Some(format!("- 分支: `{branch}`（工作区干净）"));
    }
    let mut out = format!(
        "- 分支: `{branch}` · {} 个变更文件 (+{}/-{})\n",
        resp.summary.files_changed, resp.summary.insertions, resp.summary.deletions
    );
    let mut shown = 0usize;
    let mut omitted_secrets = false;
    for f in &resp.files {
        if is_secret_untracked_path(&f.path) {
            omitted_secrets = true;
            continue;
        }
        if shown >= MAX_GIT_STAT_FILES {
            out.push_str(&format!(
                "- …（其余 {} 个文件已省略）\n",
                resp.files.len().saturating_sub(shown)
            ));
            break;
        }
        let tag = match f.status.as_str() {
            "added" => "A",
            "deleted" => "D",
            "renamed" => "R",
            "copied" => "C",
            "untracked" => "?",
            _ => "M",
        };
        out.push_str(&format!(
            "  - `{tag}` `{}` (+{}/-{})\n",
            f.path, f.insertions, f.deletions
        ));
        shown += 1;
    }
    if omitted_secrets {
        out.push_str("  - *(已自动跳过 `.env*` / 密钥文件)*\n");
    }
    Some(out.trim_end().to_string())
}

fn build_suggested_memory_draft(
    session: &SessionRecord,
    summary_md: &str,
) -> Option<SuggestedMemoryDraft> {
    let project = infer_project_name(session);
    let label = session
        .tmux_label
        .as_deref()
        .or(project.as_deref())
        .unwrap_or("session");
    let content = compact_excerpt(summary_md, 1_500);
    if content.is_empty() {
        return None;
    }
    Some(SuggestedMemoryDraft {
        title: format!("接力约定 · {label}"),
        content,
        tags: vec!["rollover".into(), session.agent.as_str().to_string()],
        project,
    })
}

/// Extract an optional `<starfane_memory>...</starfane_memory>` JSON block from refiner output.
pub(crate) fn extract_refiner_memory_block(
    raw: &str,
    default_project: Option<&str>,
) -> (String, Option<SuggestedMemoryDraft>) {
    let start_tag = "<starfane_memory>";
    let end_tag = "</starfane_memory>";
    let Some(s_idx) = raw.find(start_tag) else {
        return (raw.trim().to_string(), None);
    };
    let after_start = s_idx + start_tag.len();
    let Some(rel_end) = raw[after_start..].find(end_tag) else {
        return (raw.trim().to_string(), None);
    };
    let e_idx = after_start + rel_end;
    let block = raw[after_start..e_idx].trim();
    let json_text = block
        .strip_prefix("```json")
        .or_else(|| block.strip_prefix("```"))
        .map(str::trim)
        .and_then(|s| s.strip_suffix("```").map(str::trim))
        .unwrap_or(block);
    let parsed_mem = serde_json::from_str::<serde_json::Value>(json_text)
        .ok()
        .and_then(|v| {
            let title = v.get("title")?.as_str()?.trim().to_string();
            let content = v.get("content")?.as_str()?.trim().to_string();
            if title.is_empty() || content.is_empty() {
                return None;
            }
            let tags = v
                .get("tags")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let project = v
                .get("project")
                .and_then(serde_json::Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| default_project.map(str::to_string));
            Some(SuggestedMemoryDraft {
                title,
                content,
                tags,
                project,
            })
        });
    let mut cleaned = String::with_capacity(raw.len());
    cleaned.push_str(raw[..s_idx].trim_end());
    let tail = raw[e_idx + end_tag.len()..].trim_start();
    if !tail.is_empty() {
        if !cleaned.is_empty() {
            cleaned.push_str("\n\n");
        }
        cleaned.push_str(tail);
    }
    (cleaned.trim().to_string(), parsed_mem)
}

fn detect_hub_refiner(cfg: &crate::config::StarfaneConfig) -> Option<(AgentKind, PathBuf)> {
    let env = starfane_adapters::DoctorEnv::capture();
    for ag in [AgentKind::Claude, AgentKind::Codex] {
        let configured = cfg.agent_bin(ag);
        if let Some(resolved) =
            starfane_adapters::resolve_configured_agent_bin(ag, &configured, &env)
        {
            return Some((ag, resolved));
        }
    }
    None
}

async fn run_hub_refiner(
    agent: AgentKind,
    bin: &Path,
    prompt_input: &str,
) -> Result<String, String> {
    let mut cmd = Command::new(bin);
    cmd.env("STARFANE_DISABLE", "1")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    match agent {
        AgentKind::Claude => {
            cmd.args([
                "--bare",
                "-p",
                "--no-session-persistence",
                "--tools",
                "",
                "--model",
                "sonnet",
            ]);
        }
        AgentKind::Codex => {
            cmd.args([
                "exec",
                "--ephemeral",
                "--skip-git-repo-check",
                "-s",
                "read-only",
                "-c",
                "model_reasoning_effort=\"low\"",
                "-",
            ]);
        }
        _ => return Err("unsupported refiner agent".into()),
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {} refiner: {e}", agent.as_str()))?;
    if let Some(mut stdin) = child.stdin.take() {
        let (capped, _) = truncate_utf8_bytes(prompt_input, MAX_REFINER_INPUT_BYTES);
        let _ = stdin.write_all(capped.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let out = tokio::time::timeout(REFINER_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            format!(
                "{} refiner timed out after {}s",
                agent.as_str(),
                REFINER_TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| format!("wait {} refiner: {e}", agent.as_str()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "{} refiner exited {:?}: {}",
            agent.as_str(),
            out.status.code(),
            compact_excerpt(&stderr, 240)
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if stdout.is_empty() {
        return Err(format!("{} refiner returned empty output", agent.as_str()));
    }
    Ok(stdout)
}

fn validate_rollover_target_session(s: &SessionRecord) -> Result<(), ApiError> {
    if s.is_subagent || s.agent.is_shell() {
        return Err(ApiError::bad_request(
            "only root coding-agent sessions can be rolled over",
        ));
    }
    if s.state == SessionState::Ended {
        return Err(ApiError::new(
            ErrorCode::Conflict,
            "cannot roll over an ended session",
        ));
    }
    Ok(())
}

impl Core {
    /// Instant deterministic rollover preparation (`<100ms`, non-destructive).
    pub async fn prepare_session_rollover(
        &self,
        id: &SessionId,
    ) -> Result<RolloverPrepareResponse, ApiError> {
        let (session, host_id, resume_id, hub_tp, agy_db_size_bytes) = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(id)
                .ok_or_else(|| ApiError::not_found(format!("session {id}")))?
                .clone();
            validate_rollover_target_session(&s)?;
            let host_id = s.effective_host_id().to_string();
            let rid = self.resolve_session_resume_id(&s);
            let home = self.effective_home_dir();
            let hub_tp = if s.is_local_host() {
                resolve_transcript_path_with_home(home.as_deref(), &s)
            } else {
                None
            };
            let (_, db_sizes) = self.disk_alerts_snapshot();
            let db_size = db_sizes.get(id).copied();
            (s, host_id, rid, hub_tp, db_size)
        };
        let known_sessions = if session.is_local_host() {
            let c = self.clone();
            tokio::task::spawn_blocking(move || c.inner.tmux.list_sessions().unwrap_or_default())
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let (tmux_session, window_name) = parse_tmux_session_and_window(
            session.tmux_label.as_deref(),
            session.tmux_target.as_deref(),
            &known_sessions,
            session.agent,
        );
        let agent_transcript_path = select_host_native_transcript_path(&session, hub_tp.as_deref());

        let tr_resp = self
            .session_transcript(
                id,
                TranscriptQuery {
                    limit: 1000,
                    before: None,
                    all: true,
                },
            )
            .await
            .ok();
        let messages = tr_resp
            .as_ref()
            .map(|r| r.messages.as_slice())
            .unwrap_or(&[]);

        let git_stat_md = tokio::time::timeout(
            GIT_DIFF_TIMEOUT,
            self.session_git_diff(
                id,
                GitDiffQuery {
                    stat_only: true,
                    exclude_secrets: true,
                    ..GitDiffQuery::default()
                },
            ),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|r| format_git_stat_md(&r));

        let memory_bullets: Vec<String> = self
            .list_or_search_memories(
                MemoryQuery {
                    scope: Some(MemoryScope::Project),
                    project: infer_project_name(&session),
                    limit: 8,
                    ..MemoryQuery::default()
                },
                Some(id),
                false,
            )
            .map(|(hits, _)| {
                hits.into_iter()
                    .map(|h| {
                        let snippet = compact_excerpt(&h.memory.content, 160).replace('\n', " ");
                        format!("**{}**: {snippet}", h.memory.title)
                    })
                    .collect()
            })
            .unwrap_or_default();

        let summary_md = build_deterministic_summary_md(
            &session,
            messages,
            git_stat_md.as_deref(),
            &memory_bullets,
        );
        let lineage_footer_md = build_lineage_footer_md(
            id,
            session.agent,
            session.model.as_deref(),
            agent_transcript_path.as_deref(),
        );
        let suggested_memory = build_suggested_memory_draft(&session, &summary_md);
        let refiner_available = detect_hub_refiner(&self.inner.cfg).is_some();

        Ok(RolloverPrepareResponse {
            session_id: session.session_id.clone(),
            host_id,
            agent: session.agent,
            custom_agent: session.custom_agent.clone(),
            model: session.model.clone(),
            effort: session.effort.clone(),
            service_tier: session.service_tier.clone(),
            agy_orchestrator: session.agy_orchestrator.clone(),
            cwd: session.cwd.clone(),
            tmux_session: Some(tmux_session),
            window_name: Some(window_name),
            can_in_place: true,
            resume_id,
            agent_transcript_path,
            agy_db_size_bytes,
            summary_md,
            lineage_footer_md,
            suggested_memory,
            refiner_available,
        })
    }

    /// Non-destructive Hub-side AI refinement of the handover summary (`STARFANE_DISABLE=1`,
    /// ephemeral, read-only, 25s hard timeout) with graceful fallback to deterministic summary.
    pub async fn refine_session_rollover(
        &self,
        id: &SessionId,
        req: RolloverRefineRequest,
    ) -> Result<RolloverRefineResponse, ApiError> {
        let prep = self.prepare_session_rollover(id).await?;
        let base_md = req
            .summary_md
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(prep.summary_md.as_str())
            .to_string();
        let default_project = prep
            .cwd
            .as_deref()
            .and_then(|c| Path::new(c).file_name())
            .and_then(|n| n.to_str())
            .map(str::to_string);

        let Some((refiner_agent, refiner_bin)) = detect_hub_refiner(&self.inner.cfg) else {
            return Ok(RolloverRefineResponse {
                refined: false,
                refined_by: None,
                summary_md: base_md,
                suggested_memory: prep.suggested_memory,
                fallback_reason: Some("Hub 未检测到可用的 claude 或 codex CLI".into()),
            });
        };

        let prompt = format!(
            "你是一个精准的技术会话交接摘要器。请把下面这份草稿提炼成高密度、零废话的中文 Markdown 接力摘要（严格控制在 600–1200 字内），必须保留：\n\
             1. ## 任务目标与关键背景\n\
             2. ## 已完成结论与改动文件（保留精确路径、函数名、关键参数）\n\
             3. ## 已验证事实与未完成/待办项\n\
             4. ## 当前阻塞或注意事项\n\
             禁止编造原文中不存在的事实。如果草稿中存在值得跨会话长期复用的项目约定/踩坑经验，请在输出末尾附加：\n\
             <starfane_memory>{{\"title\":\"简短标题\",\"content\":\"1-3条可复用约定\",\"tags\":[\"rollover\"]}}</starfane_memory>\n\n\
             --- 原始草稿 ---\n{base_md}"
        );

        match run_hub_refiner(refiner_agent, &refiner_bin, &prompt).await {
            Ok(raw) => {
                let (cleaned_md, refined_mem) =
                    extract_refiner_memory_block(&raw, default_project.as_deref());
                let final_md = if cleaned_md.is_empty() {
                    base_md
                } else {
                    cleaned_md
                };
                Ok(RolloverRefineResponse {
                    refined: true,
                    refined_by: Some(refiner_agent.as_str().to_string()),
                    summary_md: final_md,
                    suggested_memory: refined_mem.or(prep.suggested_memory),
                    fallback_reason: None,
                })
            }
            Err(reason) => Ok(RolloverRefineResponse {
                refined: false,
                refined_by: None,
                summary_md: base_md,
                suggested_memory: prep.suggested_memory,
                fallback_reason: Some(reason),
            }),
        }
    }

    /// Execute Session Rollover (`in_place` Scheme A default or `side_by_side` Scheme B).
    pub async fn execute_session_rollover(
        &self,
        id: &SessionId,
        req: RolloverExecuteRequest,
    ) -> Result<RolloverExecuteResponse, ApiError> {
        let mode = match req.mode.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("in_place") => "in_place".to_string(),
            Some("side_by_side") => "side_by_side".to_string(),
            Some(other) => {
                return Err(ApiError::bad_request(format!(
                    "invalid rollover mode {other:?}; expected in_place or side_by_side"
                )));
            }
        };
        let summary_trimmed = req.summary_md.trim();
        if summary_trimmed.is_empty() {
            return Err(ApiError::bad_request("summary_md must not be empty"));
        }

        let (old_snap, host_id, resolved_rid, hub_tp) = {
            let st = lock(&self.inner.state);
            let s = st
                .sessions
                .get(id)
                .ok_or_else(|| ApiError::not_found(format!("session {id}")))?
                .clone();
            validate_rollover_target_session(&s)?;
            let host_id = HostId::new(s.effective_host_id());
            let rid = self.resolve_session_resume_id(&s);
            let home = self.effective_home_dir();
            let hub_tp = if s.is_local_host() {
                resolve_transcript_path_with_home(home.as_deref(), &s)
            } else {
                None
            };
            (s, host_id, rid, hub_tp)
        };

        let target_agent = req.agent.unwrap_or(old_snap.agent);
        if target_agent.is_shell() {
            return Err(ApiError::bad_request(
                "cannot roll over into a plain shell session",
            ));
        }
        if !self
            .inner
            .cfg
            .agents
            .is_host_allowed(target_agent, host_id.as_str())
        {
            return Err(ApiError::bad_request(format!(
                "spawning {target_agent} on host {:?} is disabled by [agents.{target_agent}].allowed_hosts",
                host_id.as_str()
            )));
        }
        if self.is_upgrade_blocking_sessions(host_id.as_str(), target_agent) {
            return Err(ApiError::new(
                ErrorCode::Conflict,
                format!(
                    "节点 {} 正在升级 {}，请等待升级完成后再接力新开",
                    host_id.as_str(),
                    target_agent.as_str()
                ),
            ));
        }

        let target_model = req
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                (target_agent == old_snap.agent)
                    .then(|| old_snap.model.clone())
                    .flatten()
            });
        let target_effort_str = req
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                (target_agent == old_snap.agent)
                    .then(|| old_snap.effort.clone())
                    .flatten()
            });
        let target_effort_enum = target_effort_str.as_deref().and_then(Effort::parse);
        let target_tier = if target_agent == AgentKind::Codex {
            req.service_tier.clone().or_else(|| {
                (target_agent == old_snap.agent)
                    .then(|| old_snap.service_tier.clone())
                    .flatten()
            })
        } else {
            None
        };
        let target_orch = if target_agent == AgentKind::Agy {
            req.agy_orchestrator.clone().or_else(|| {
                (target_agent == old_snap.agent)
                    .then(|| old_snap.agy_orchestrator.clone())
                    .flatten()
            })
        } else {
            None
        };

        // Optional Starfane Memory save (upsert by title).
        let mut memory_saved = false;
        if req.save_to_memory {
            let mem_content = req
                .memory_content
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(content) = mem_content {
                let project = infer_project_name(&old_snap);
                let title = req
                    .memory_title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!(
                            "接力约定 · {}",
                            project.as_deref().unwrap_or(old_snap.agent.as_str())
                        )
                    });
                let tags = if req.memory_tags.is_empty() {
                    vec!["rollover".into(), old_snap.agent.as_str().to_string()]
                } else {
                    req.memory_tags.clone()
                };
                let mem_input = MemoryCreateInput {
                    scope: Some(MemoryScope::Project),
                    project,
                    title,
                    content: content.to_string(),
                    tags,
                    pinned: false,
                    source: Some(MemorySource::Manual),
                    source_agent: Some(old_snap.agent),
                    source_host: Some(host_id.as_str().to_string()),
                    source_path: None,
                };
                if let Err(e) = self.save_memory(mem_input, Some(id), old_snap.cwd.as_deref(), true)
                {
                    log::warn!("rollover save_memory failed for {id}: {}", e.message);
                } else {
                    memory_saved = true;
                }
            }
        }

        let agent_tp = select_host_native_transcript_path(&old_snap, hub_tp.as_deref());
        let known_sessions = if old_snap.is_local_host() {
            let c = self.clone();
            tokio::task::spawn_blocking(move || c.inner.tmux.list_sessions().unwrap_or_default())
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let (tmux_session, orig_win_name) = parse_tmux_session_and_window(
            old_snap.tmux_label.as_deref(),
            old_snap.tmux_target.as_deref(),
            &known_sessions,
            old_snap.agent,
        );
        let override_win = req
            .window_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            .map(str::to_string);

        let now_ms = id::now_ms();
        let (old_final_sid, new_sid, new_pane_opt, final_win_name) = if mode == "side_by_side" {
            let desired_win = override_win.unwrap_or_else(|| format!("{orig_win_name}-next"));
            let win_name = if old_snap.is_local_host() {
                let c = self.clone();
                let sname = tmux_session.clone();
                let dw = desired_win.clone();
                tokio::task::spawn_blocking(move || {
                    let existing: Vec<String> = c
                        .inner
                        .tmux
                        .list_panes()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|p| p.session_name == sname)
                        .map(|p| p.window_name)
                        .collect();
                    dedup_window_name_in_session(&existing, &dw)
                })
                .await
                .unwrap_or(desired_win)
            } else {
                desired_win
            };
            let spawn_res = self
                .spawn_direct_session_with_options(
                    target_agent,
                    Some(host_id.clone()),
                    old_snap.cwd.clone(),
                    Some(tmux_session),
                    target_model.clone(),
                    target_effort_enum,
                    target_tier.clone(),
                    target_orch.clone(),
                    None,
                    CodexSpawnOptions::default(),
                    None,
                    Some(win_name.clone()),
                    false,
                    false,
                )
                .await?;
            let new_sid = spawn_res
                .get("session_id")
                .and_then(serde_json::Value::as_str)
                .map(SessionId::new)
                .ok_or_else(|| ApiError::internal("spawn returned no session_id"))?;
            let new_pane = spawn_res
                .get("pane_id")
                .and_then(serde_json::Value::as_str)
                .map(PaneId::new);
            (id.clone(), new_sid, new_pane, Some(win_name))
        } else {
            // Scheme A (`in_place`): Guard #5 re-key legacy `tmux-%N` before respawning pane!
            let old_pane = old_snap.pane.clone();
            let old_final_sid = {
                let mut st = lock(&self.inner.state);
                let host_pfx = if host_id.as_str() == LOCAL_HOST_ID {
                    String::new()
                } else {
                    format!("{}:", host_id.as_str())
                };
                let leg_id_opt = old_pane.as_ref().map(|p| {
                    let (_, raw_p) = starfane_tmux::split_host_prefix(p.as_str());
                    let base = legacy_session_id(&PaneId::new(raw_p));
                    if host_pfx.is_empty() {
                        base
                    } else {
                        SessionId::new(format!("{host_pfx}{}", base.as_str()))
                    }
                });
                let needs_rekey =
                    old_snap.discovered_only || leg_id_opt.as_ref().is_some_and(|l| l == id);
                let final_sid = if needs_rekey {
                    let candidate_from_rid = resolved_rid
                        .as_deref()
                        .map(|r| SessionId::new(format!("{host_pfx}{r}")))
                        .filter(|c| c != id && !st.sessions.contains_key(c));
                    let new_old_sid = candidate_from_rid.unwrap_or_else(|| {
                        SessionId::new(format!("{host_pfx}rollover-prev-{}", id::new_id("S")))
                    });
                    if let Some(mut rec) = st.sessions.remove(id) {
                        rec.session_id = new_old_sid.clone();
                        rec.discovered_only = false;
                        st.sessions.insert(new_old_sid.clone(), rec);
                    }
                    st.migrate_session_checkpoints(id, &new_old_sid);
                    st.migrate_session_handoffs(id, &new_old_sid);
                    st.migrate_session_feishu_thread(id, &new_old_sid);
                    st.migrate_session_rollover_links(id, &new_old_sid);
                    new_old_sid
                } else {
                    id.clone()
                };
                if let Some(old_rec) = st.sessions.get_mut(&final_sid) {
                    old_rec.state = SessionState::Suspended;
                    old_rec.suspended_at_ms = Some(now_ms);
                    if old_rec.resume_id.is_none() {
                        old_rec.resume_id = resolved_rid.clone();
                    }
                    if old_rec.transcript_path.is_none() {
                        old_rec.transcript_path = agent_tp.clone();
                    }
                    old_rec.pane = None;
                    old_rec.pane_resolution = PaneResolution::Unknown;
                    old_rec.tmux_target = None;
                    // Preserve `old_rec.tmux_label` for workspace grouping & `<window>-prev` resume!
                    old_rec.last_error = None;
                    old_rec.active_subagents = 0;
                    old_rec.state_since_ms = now_ms;
                }
                st.clear_auto_spawned(&final_sid, old_pane.as_ref());
                st.cascade_end_subagents_of(&final_sid, now_ms);
                if let Some(ref p) = old_pane {
                    st.pane_watch.remove(p);
                }
                st.pending_away_notices.remove(&final_sid);
                st.unconfirmed.retain(|a| {
                    a.session_id.as_ref() != Some(&final_sid) && a.session_id.as_ref() != Some(id)
                });
                super::remove_feishu_unread_for_session(&mut st, &final_sid);
                super::remove_feishu_unread_for_session(&mut st, id);
                final_sid
            };
            self.mark_dirty();

            // Build bare interactive argv (no multi-KB prompt in CLI argv).
            let home_env = self.effective_home_dir();
            let cwd_str = old_snap.cwd.clone().unwrap_or_else(|| ".".to_string());
            let mut extra = if old_snap.is_local_host() {
                crate::config::TeamConfig::load(Path::new(&cwd_str))
                    .map(|t| t.spawn_args.get(&target_agent).cloned().unwrap_or_default())
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let bin = if old_snap.is_local_host() {
                let configured_bin = self.inner.cfg.agent_bin(target_agent);
                if target_agent == AgentKind::Dsh {
                    resolve_starfane_dsh_bin_and_extra(&configured_bin, &mut extra)
                } else {
                    PathBuf::from(configured_bin)
                }
            } else {
                PathBuf::from(target_agent.as_str())
            };
            if old_snap.is_local_host() {
                starfane_adapters::ensure_ancestor_trust_args(
                    target_agent,
                    Path::new(&cwd_str),
                    home_env.as_deref(),
                    &mut extra,
                );
                starfane_adapters::ensure_codex_mcp_env_vars_arg(
                    target_agent,
                    home_env.as_deref(),
                    &mut extra,
                );
            }
            starfane_adapters::push_codex_service_tier_arg(
                target_agent,
                target_tier.as_deref(),
                &mut extra,
            );
            let effective_model = target_model.as_deref().map(|m| {
                if target_agent == AgentKind::Agy {
                    starfane_adapters::resolve_agy_model_id(m, target_effort_enum)
                } else {
                    m.to_string()
                }
            });
            let _ = starfane_adapters::push_agy_orchestrator_settings_arg(
                target_agent,
                effective_model.as_deref(),
                target_orch.as_ref(),
                &mut extra,
            );
            let desired_win = override_win
                .clone()
                .unwrap_or_else(|| orig_win_name.clone());
            let argv = build_bare_interactive_cmd(
                target_agent,
                &bin,
                &cwd_str,
                effective_model.as_deref(),
                target_effort_enum,
                Some(&desired_win),
                &extra,
            );

            let (new_pane, new_sid, new_target, new_label) = if let Some(ref pane) = old_pane {
                let (_, raw_pane) = starfane_tmux::split_host_prefix(pane.as_str());
                let is_zellij = starfane_tmux::is_zellij_pane_id(raw_pane);
                if is_zellij {
                    // Fallback for Zellij panes: spawn a fresh window cleanly.
                    let spawn_res = self
                        .spawn_direct_session_with_options(
                            target_agent,
                            Some(host_id.clone()),
                            old_snap.cwd.clone(),
                            Some(tmux_session),
                            target_model.clone(),
                            target_effort_enum,
                            target_tier.clone(),
                            target_orch.clone(),
                            None,
                            CodexSpawnOptions::default(),
                            None,
                            Some(desired_win.clone()),
                            false,
                            false,
                        )
                        .await?;
                    let nsid = spawn_res
                        .get("session_id")
                        .and_then(serde_json::Value::as_str)
                        .map(SessionId::new)
                        .ok_or_else(|| ApiError::internal("spawn returned no session_id"))?;
                    let npane = spawn_res
                        .get("pane_id")
                        .and_then(serde_json::Value::as_str)
                        .map(PaneId::new);
                    let nt = spawn_res
                        .get("tmux_target")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                    let nl = spawn_res
                        .get("tmux_label")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                    (npane, nsid, nt, nl)
                } else if host_id.as_str() != LOCAL_HOST_ID {
                    let provider = self.remote_node(&host_id).ok_or_else(|| {
                        ApiError::not_found(format!("unknown remote host {host_id}"))
                    })?;
                    let local_pane = PaneId::new(raw_pane);
                    provider
                        .respawn_session_in_place(
                            &local_pane,
                            old_snap.cwd.as_deref(),
                            target_agent,
                            &argv,
                        )
                        .await?;
                    let nsid = SessionId::new(format!(
                        "{}:{}",
                        host_id.as_str(),
                        legacy_session_id(&local_pane).as_str()
                    ));
                    (
                        Some(pane.clone()),
                        nsid,
                        old_snap.tmux_target.clone(),
                        old_snap.tmux_label.clone(),
                    )
                } else {
                    let core = self.clone();
                    let p_clone = pane.clone();
                    let cwd_path = PathBuf::from(&cwd_str);
                    let env_pairs = vec![("STARFANE_SPAWNED_AT_MS".into(), now_ms.to_string())];
                    let rename_opt = override_win.clone();
                    let argv_clone = argv.clone();
                    tokio::task::spawn_blocking(move || {
                        core.inner.tmux.respawn_pane_interactive(
                            &p_clone,
                            Some(&cwd_path),
                            &env_pairs,
                            &argv_clone,
                        )?;
                        if let Some(ref wn) = rename_opt {
                            let same_win_panes = core
                                .inner
                                .tmux
                                .list_panes()
                                .ok()
                                .and_then(|panes| {
                                    let me = panes.iter().find(|p| p.pane_id == p_clone)?;
                                    Some(
                                        panes
                                            .iter()
                                            .filter(|p| {
                                                p.session_name == me.session_name
                                                    && p.window_index == me.window_index
                                            })
                                            .count(),
                                    )
                                })
                                .unwrap_or(0);
                            if same_win_panes == 1 {
                                let _ = core.inner.tmux.rename_window(&p_clone, wn);
                            }
                        }
                        Ok::<_, starfane_tmux::TmuxError>(())
                    })
                    .await
                    .map_err(|e| ApiError::internal(e.to_string()))?
                    .map_err(|e| {
                        ApiError::new(ErrorCode::Unavailable, format!("respawn pane: {e}"))
                    })?;
                    let nsid = legacy_session_id(pane);
                    let new_label = override_win
                        .as_deref()
                        .map(|wn| format!("{tmux_session}-{wn}"))
                        .or_else(|| old_snap.tmux_label.clone());
                    (
                        Some(pane.clone()),
                        nsid,
                        old_snap.tmux_target.clone(),
                        new_label,
                    )
                }
            } else {
                // Pane-less suspended session fallback: spawn window directly.
                let spawn_res = self
                    .spawn_direct_session_with_options(
                        target_agent,
                        Some(host_id.clone()),
                        old_snap.cwd.clone(),
                        Some(tmux_session),
                        target_model.clone(),
                        target_effort_enum,
                        target_tier.clone(),
                        target_orch.clone(),
                        None,
                        CodexSpawnOptions::default(),
                        None,
                        Some(desired_win.clone()),
                        false,
                        false,
                    )
                    .await?;
                let nsid = spawn_res
                    .get("session_id")
                    .and_then(serde_json::Value::as_str)
                    .map(SessionId::new)
                    .ok_or_else(|| ApiError::internal("spawn returned no session_id"))?;
                let npane = spawn_res
                    .get("pane_id")
                    .and_then(serde_json::Value::as_str)
                    .map(PaneId::new);
                let nt = spawn_res
                    .get("tmux_target")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                let nl = spawn_res
                    .get("tmux_label")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                (npane, nsid, nt, nl)
            };

            // Insert fresh placeholder session record for in-place respawned pane.
            if old_pane.is_some() {
                if let Some(ref np) = new_pane {
                    if old_snap.is_local_host() {
                        let mut dc = lock(&self.inner.discovery_cache);
                        dc.seed_spawned_pane(
                            np,
                            &new_sid,
                            now_ms,
                            SpawnedPaneMeta {
                                spawned_at_ms: now_ms,
                                model: target_model.clone(),
                                effort: target_effort_str.clone(),
                                service_tier: target_tier.clone(),
                                agy_orchestrator: target_orch.clone(),
                            },
                        );
                    }
                    let new_rec = SessionRecord {
                        session_id: new_sid.clone(),
                        agent: target_agent,
                        custom_agent: req.custom_agent.clone(),
                        pane: Some(np.clone()),
                        pane_resolution: PaneResolution::Env,
                        cwd: old_snap.cwd.clone(),
                        git_root: old_snap.git_root.clone(),
                        model: target_model.clone(),
                        effort: target_effort_str.clone(),
                        state: SessionState::Starting,
                        state_since_ms: now_ms,
                        last_event_id: None,
                        last_event_ms: now_ms,
                        last_message: None,
                        last_error: None,
                        parent_session_id: None,
                        is_subagent: false,
                        subagent_count: 0,
                        active_subagents: 0,
                        stage: None,
                        unread_inbox: 0,
                        confidence: Confidence::Heuristic,
                        tmux_target: new_target,
                        tmux_label: new_label,
                        discovered_only: true,
                        transcript_path: None,
                        metrics: None,
                        host_id: (host_id.as_str() != LOCAL_HOST_ID).then(|| host_id.clone()),
                        host_display_name: old_snap.host_display_name.clone(),
                        mux_kind: old_snap.mux_kind.clone(),
                        resume_id: None,
                        suspended_at_ms: None,
                        recovery: None,
                        service_tier: target_tier.clone(),
                        agy_orchestrator: target_orch.clone(),
                        rollover_from: Some(old_final_sid.clone()),
                        rollover_to: None,
                    };
                    let mut st = lock(&self.inner.state);
                    st.sessions.entry(new_sid.clone()).or_insert(new_rec);
                    // Keep Mutagen sync alive and rebind to the new successor session.
                    for sync_rec in st.syncs.values_mut() {
                        if sync_rec.session_id == old_final_sid || sync_rec.session_id == *id {
                            sync_rec.session_id = new_sid.clone();
                        }
                    }
                }
            }

            // Optional background old-AGY-DB compaction after old CLI exits.
            if old_snap.agent == AgentKind::Agy
                && req.compact_old_agy_db
                && old_snap.is_local_host()
            {
                let bg = self.clone();
                let compact_sid = old_final_sid.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(COMPACT_DELAY_MS)).await;
                    if let Err(e) = bg.compact_agy_session_db(&compact_sid).await {
                        log::warn!(
                            "rollover background AGY DB compact failed for {compact_sid}: {}",
                            e.message
                        );
                    }
                });
            }

            (old_final_sid, new_sid, new_pane, Some(desired_win))
        };

        let footer_md = build_lineage_footer_md(
            &old_final_sid,
            old_snap.agent,
            old_snap.model.as_deref(),
            agent_tp.as_deref(),
        );
        let full_brief = format!(
            "[starfane 接力新开 · 前序上下文交接]\n\n{}\n\n{}",
            summary_trimmed,
            footer_md.trim()
        );

        // Link lineage bidirectionally + record HandoffPacket audit entry.
        let (old_pub, new_pub) = {
            let mut st = lock(&self.inner.state);
            let old_pub = st.sessions.get_mut(&old_final_sid).map(|r| {
                r.rollover_to = Some(new_sid.clone());
                r.clone()
            });
            let new_pub = st.sessions.get_mut(&new_sid).map(|r| {
                r.rollover_from = Some(old_final_sid.clone());
                r.clone()
            });
            let hid = HandoffId::new(id::new_id(id::prefix::HANDOFF));
            st.handoffs.insert(
                hid.clone(),
                HandoffPacket {
                    v: PROTO_VERSION,
                    id: hid,
                    pipeline_id: None,
                    created_ms: now_ms,
                    from: AuthorRef {
                        agent: old_snap.agent,
                        session_id: old_final_sid.clone(),
                        model: old_snap.model.clone(),
                    },
                    to: HandoffTarget {
                        agent: Some(target_agent),
                        session_id: Some(new_sid.clone()),
                        pane: new_pane_opt.clone(),
                        stage: None,
                    },
                    intent: HandoffIntent::Continue,
                    mode: AccessMode::Write,
                    repo: None,
                    summary: format!(
                        "接力新开 ({mode}): {}",
                        final_win_name.as_deref().unwrap_or("")
                    ),
                    body_md: full_brief.clone(),
                    self_test: None,
                    todo: Vec::new(),
                    refs: Vec::new(),
                    diff: None,
                    status: HandoffStatus::Delivered,
                    updated_ms: Some(now_ms),
                },
            );
            (old_pub, new_pub)
        };
        if let Some(ref np) = new_pane_opt {
            self.invalidate_pane_capture(np);
        }
        self.mark_dirty();
        if let Some(o) = old_pub {
            self.publish_session(o);
        }
        if let Some(n) = new_pub {
            self.publish_session(n);
        }
        self.refresh_attention();
        self.flush_snapshot_async().await;

        // Reliable background brief delivery tracking `new_pane` so `tmux-%N -> real_uuid`
        // migration never drops the handover context.
        let brief_payload = self
            .prepare_rollover_brief_payload(&new_sid, &full_brief)
            .await;
        let core_bg = self.clone();
        let inject_sid = new_sid.clone();
        let inject_pane_bg = new_pane_opt.clone();
        tokio::spawn(async move {
            for attempt in 0..42 {
                tokio::time::sleep(Duration::from_millis(if attempt == 0 {
                    1_000
                } else {
                    650
                }))
                .await;
                let target_info = {
                    let st = lock(&core_bg.inner.state);
                    if let Some(ref pane) = inject_pane_bg {
                        st.sessions
                            .values()
                            .find(|s| {
                                !s.is_subagent
                                    && s.state != SessionState::Ended
                                    && s.pane.as_ref() == Some(pane)
                            })
                            .map(|s| (s.session_id.clone(), s.state))
                    } else {
                        st.sessions
                            .get(&inject_sid)
                            .filter(|s| s.state != SessionState::Ended && s.pane.is_some())
                            .map(|s| (s.session_id.clone(), s.state))
                    }
                };
                let Some((cur_sid, cur_state)) = target_info else {
                    break;
                };
                if cur_state == SessionState::Working {
                    break;
                }
                let ready = cur_state == SessionState::Idle
                    || (attempt >= 30 && cur_state != SessionState::Starting);
                if !ready {
                    continue;
                }
                match core_bg
                    .dispatch(
                        DispatchTarget::Session { id: cur_sid },
                        brief_payload.clone(),
                        Vec::new(),
                        Vec::new(),
                        true,
                    )
                    .await
                {
                    Ok(rep)
                        if matches!(
                            rep.status,
                            DeliveryStatus::Delivered | DeliveryStatus::Queued
                        ) =>
                    {
                        break;
                    }
                    Ok(_) | Err(_) if attempt < 38 => continue,
                    Err(e) => {
                        log::warn!("failed to deliver rollover brief for {inject_sid}: {e}");
                        break;
                    }
                    Ok(_) => break,
                }
            }
        });

        self.audit(
            "web",
            serde_json::json!({
                "action": "rollover_session",
                "mode": mode,
                "old_session_id": old_final_sid,
                "new_session_id": new_sid,
                "new_pane_id": new_pane_opt,
                "window_name": final_win_name,
                "memory_saved": memory_saved,
                "host_id": host_id,
            }),
        );

        Ok(RolloverExecuteResponse {
            old_session_id: old_final_sid,
            new_session_id: new_sid,
            new_pane_id: new_pane_opt,
            mode,
            window_name: final_win_name,
            memory_saved,
        })
    }

    async fn prepare_rollover_brief_payload(
        &self,
        new_sid: &SessionId,
        full_brief: &str,
    ) -> String {
        if full_brief.chars().count() <= INLINE_BRIEF_CHAR_LIMIT {
            return full_brief.to_string();
        }
        let inputs_dir = self.inputs_dir();
        let file_name = format!("rollover-{}.md", id::new_id("R"));
        let local_path = inputs_dir.join(&file_name);
        let _ = std::fs::create_dir_all(&inputs_dir);
        if crate::store::write_private(&local_path, full_brief.as_bytes()).is_ok() {
            let remote_or_local = self
                .stage_input_files_for_session(new_sid, &[(file_name, local_path.clone())])
                .await
                .ok()
                .and_then(|m| m.get(&local_path).cloned())
                .unwrap_or_else(|| local_path.to_string_lossy().into_owned());
            let preview = compact_excerpt(full_brief, 2_500);
            return format!(
                "{preview}\n\n---\n完整接力上下文已保存至 `{remote_or_local}`（内容较长，请先按需读取该文件后继续）。"
            );
        }
        compact_excerpt(full_brief, 8_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_session(sid: &str, host: Option<&str>, tp: Option<&str>) -> SessionRecord {
        SessionRecord {
            session_id: SessionId::new(sid),
            agent: AgentKind::Claude,
            custom_agent: None,
            pane: Some(PaneId::new("%1")),
            pane_resolution: PaneResolution::Env,
            cwd: Some("/Users/demo/work/starfane".into()),
            git_root: Some("/Users/demo/work/starfane".into()),
            model: Some("opus".into()),
            effort: Some("high".into()),
            state: SessionState::Idle,
            state_since_ms: 1_000,
            last_event_id: None,
            last_event_ms: 1_000,
            last_message: Some("done".into()),
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: Some("learning:6.0".into()),
            tmux_label: Some("learning-workflow".into()),
            discovered_only: false,
            transcript_path: tp.map(str::to_string),
            metrics: None,
            host_id: host.map(HostId::new),
            host_display_name: None,
            mux_kind: Some("tmux".into()),
            resume_id: Some("uuid-old-1".into()),
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        }
    }

    #[test]
    fn host_native_transcript_path_skips_hub_remote_cache() {
        let local = mk_session("s1", None, Some("/Users/a/.claude/s1.jsonl"));
        assert_eq!(
            select_host_native_transcript_path(
                &local,
                Some(Path::new("/Users/a/.claude/s1.jsonl"))
            ),
            Some("/Users/a/.claude/s1.jsonl".into())
        );

        let ssh = mk_session("mac:s2", Some("mac"), Some("/Users/xiling/.codex/s2.jsonl"));
        assert_eq!(
            select_host_native_transcript_path(
                &ssh,
                Some(Path::new(
                    "/Users/hub/.local/state/starfane/remote-cache/s2.jsonl"
                ))
            ),
            Some("/Users/xiling/.codex/s2.jsonl".into())
        );

        let ssh_bad = mk_session(
            "mac:s3",
            Some("mac"),
            Some("/Users/hub/.local/state/starfane/remote-cache/s3.jsonl"),
        );
        assert_eq!(select_host_native_transcript_path(&ssh_bad, None), None);
    }

    #[test]
    fn builds_deterministic_summary_and_skips_synthetic_and_intermediate_msgs() {
        let sess = mk_session("s1", None, Some("/tmp/s1.jsonl"));
        let msgs = vec![
            TranscriptMessage {
                role: TranscriptRole::User,
                text: "Implement Session Rollover with in-place respawn".into(),
                thought: None,
                ts_ms: Some(1),
                tools: vec![],
                kind: None,
                delegation: None,
                model: None,
                effort: None,
            },
            TranscriptMessage {
                role: TranscriptRole::Assistant,
                text: "reading files...".into(),
                thought: None,
                ts_ms: Some(2),
                tools: vec!["read_file".into()],
                kind: Some(TranscriptMessageKind::Intermediate),
                delegation: None,
                model: None,
                effort: None,
            },
            TranscriptMessage {
                role: TranscriptRole::User,
                text: "Add lineage pills in workspace header".into(),
                thought: None,
                ts_ms: Some(3),
                tools: vec![],
                kind: None,
                delegation: None,
                model: None,
                effort: None,
            },
            TranscriptMessage {
                role: TranscriptRole::Assistant,
                text: "Completed Session Rollover core engine and guards.".into(),
                thought: None,
                ts_ms: Some(4),
                tools: vec![],
                kind: Some(TranscriptMessageKind::Final),
                delegation: None,
                model: None,
                effort: None,
            },
        ];
        let md = build_deterministic_summary_md(
            &sess,
            &msgs,
            Some("- 分支: `main` · 2 个变更文件 (+40/-5)"),
            &["**约束**: 不在本地生成 target/".into()],
        );
        assert!(md.contains("Implement Session Rollover"));
        assert!(md.contains("Add lineage pills"));
        assert!(md.contains("Completed Session Rollover core engine"));
        assert!(!md.contains("reading files..."));
        assert!(md.contains("分支: `main`"));
        assert!(md.contains("不在本地生成 target/"));
    }

    #[test]
    fn extracts_starfane_memory_block_cleanly() {
        let raw = "## 结论\n已完成修改。\n\n<starfane_memory>\n```json\n{\"title\":\"Rollover约定\",\"content\":\"原位换血保留窗口名\",\"tags\":[\"tmux\"]}\n```\n</starfane_memory>";
        let (md, mem) = extract_refiner_memory_block(raw, Some("starfane"));
        assert_eq!(md, "## 结论\n已完成修改。");
        let mem = mem.expect("memory draft");
        assert_eq!(mem.title, "Rollover约定");
        assert_eq!(mem.content, "原位换血保留窗口名");
        assert_eq!(mem.tags, vec!["tmux"]);
        assert_eq!(mem.project.as_deref(), Some("starfane"));
    }

    #[test]
    fn lineage_footer_contains_session_id_and_rg_guidance() {
        let footer = build_lineage_footer_md(
            &SessionId::new("old-uuid-123"),
            AgentKind::Agy,
            Some("gemini-4-neon-high"),
            Some("/Users/demo/.gemini/antigravity-cli/brain/old/transcript.jsonl"),
        );
        assert!(footer.contains("old-uuid-123"));
        assert!(footer.contains("gemini-4-neon-high"));
        assert!(footer.contains("rg"));
        assert!(footer.contains("transcript.jsonl"));
    }
}
