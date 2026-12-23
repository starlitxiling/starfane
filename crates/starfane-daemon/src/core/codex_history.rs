//! Codex historical threads browser (`~/.codex/state_5.sqlite`), one-click
//! `codex resume <thread_id>` takeover, and read-only Codex doctor diagnostics.

use super::discover::{legacy_session_id, SpawnedPaneMeta};
use super::metrics::canonical_external_session_id;
use super::{lock, util, Core};
use serde::{Deserialize, Serialize};
use starfane_adapters::{DoctorEnv, DoctorFinding, Level};
use starfane_proto::{
    id, AgentKind, ApiError, Confidence, Effort, ErrorCode, HostId, HostKind, HostStatus,
    PaneResolution, SessionRecord, SessionState, LOCAL_HOST_ID,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const DEFAULT_THREAD_LIMIT: usize = 40;
const MAX_THREAD_LIMIT: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexThreadItem {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_user_message: Option<String>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub tokens_used: i64,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_state: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexThreadsResponse {
    pub host_id: String,
    pub threads: Vec<CodexThreadItem>,
    pub total: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ResumeCodexThreadRequest {
    pub thread_id: String,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub tmux_session: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub service_tier: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexDoctorFindingDto {
    pub id: String,
    pub level: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexDoctorResponse {
    pub host_id: String,
    pub ok: bool,
    pub warnings: usize,
    pub errors: usize,
    pub findings: Vec<CodexDoctorFindingDto>,
    pub fix_cmd: String,
}

impl From<DoctorFinding> for CodexDoctorFindingDto {
    fn from(f: DoctorFinding) -> Self {
        let level = match f.level {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Error => "error",
        }
        .to_string();
        Self {
            id: f.id,
            level,
            message: f.message,
            fix_hint: f.fix_hint,
        }
    }
}

pub(crate) fn build_codex_doctor_response(
    host_id: &str,
    findings: Vec<CodexDoctorFindingDto>,
) -> CodexDoctorResponse {
    let warnings = findings.iter().filter(|f| f.level == "warn").count();
    let errors = findings.iter().filter(|f| f.level == "error").count();
    let trimmed_host = host_id.trim();
    let fix_cmd = if !trimmed_host.is_empty() && trimmed_host != LOCAL_HOST_ID {
        format!("ssh {trimmed_host} 'starfane install --agent codex'")
    } else {
        "starfane install --agent codex".to_string()
    };
    CodexDoctorResponse {
        host_id: host_id.to_string(),
        ok: warnings == 0 && errors == 0,
        warnings,
        errors,
        findings,
        fix_cmd,
    }
}

/// Evaluate Codex doctor diagnostics purely from remote text files read over SSH.
pub(crate) fn evaluate_remote_codex_doctor(
    host_id: &str,
    codex_bin: Option<&str>,
    hooks_json: Option<&str>,
    config_toml: Option<&str>,
    hooks_path_hint: &str,
) -> CodexDoctorResponse {
    let mut findings = Vec::new();
    match codex_bin.map(str::trim).filter(|s| !s.is_empty()) {
        Some(bin) => findings.push(CodexDoctorFindingDto {
            id: "bin.codex".into(),
            level: "ok".into(),
            message: format!("found codex at {bin}"),
            fix_hint: None,
        }),
        None => findings.push(CodexDoctorFindingDto {
            id: "bin.codex".into(),
            level: "warn".into(),
            message: "codex CLI not found in remote PATH".into(),
            fix_hint: Some("install codex or ensure it is on remote PATH".into()),
        }),
    }

    let mut starfane_hook_count: usize = 0;
    match hooks_json.map(str::trim).filter(|s| !s.is_empty()) {
        None => findings.push(CodexDoctorFindingDto {
            id: "hooks.codex".into(),
            level: "warn".into(),
            message: "remote ~/.codex/hooks.json not found".into(),
            fix_hint: Some("run `starfane install --agent codex` on this host".into()),
        }),
        Some(raw) => match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(val) => {
                if let Some(events) = val.get("hooks").and_then(serde_json::Value::as_object) {
                    for arr in events.values().filter_map(serde_json::Value::as_array) {
                        for entry in arr {
                            let s = entry.to_string();
                            if s.contains("starfane") && s.contains("emit") {
                                starfane_hook_count += 1;
                            }
                        }
                    }
                }
                if starfane_hook_count > 0 {
                    findings.push(CodexDoctorFindingDto {
                        id: "hooks.codex".into(),
                        level: "ok".into(),
                        message: format!(
                            "starfane hooks installed in ~/.codex/hooks.json ({starfane_hook_count} entries)"
                        ),
                        fix_hint: None,
                    });
                } else {
                    findings.push(CodexDoctorFindingDto {
                        id: "hooks.codex".into(),
                        level: "warn".into(),
                        message: "starfane hooks not installed in remote ~/.codex/hooks.json"
                            .into(),
                        fix_hint: Some("run `starfane install --agent codex` on this host".into()),
                    });
                }
            }
            Err(e) => findings.push(CodexDoctorFindingDto {
                id: "hooks.codex".into(),
                level: "error".into(),
                message: format!("invalid JSON in remote ~/.codex/hooks.json: {e}"),
                fix_hint: None,
            }),
        },
    }

    if let Some(raw_cfg) = config_toml.map(str::trim).filter(|s| !s.is_empty()) {
        match raw_cfg.parse::<toml::Table>() {
            Ok(cfg) => {
                if cfg.contains_key("notify") {
                    findings.push(CodexDoctorFindingDto {
                        id: "codex.notify".into(),
                        level: "ok".into(),
                        message:
                            "existing Codex `notify` config detected; starfane leaves it untouched"
                                .into(),
                        fix_hint: None,
                    });
                }
                if starfane_hook_count > 0 {
                    let trusted = cfg
                        .get("hooks")
                        .and_then(toml::Value::as_table)
                        .and_then(|h| h.get("state"))
                        .and_then(toml::Value::as_table)
                        .map(|state| {
                            state
                                .iter()
                                .filter(|(k, v)| {
                                    (hooks_path_hint.is_empty()
                                        || k.starts_with(hooks_path_hint)
                                        || k.contains(".codex/hooks.json"))
                                        && v.as_table()
                                            .and_then(|t| t.get("trusted_hash"))
                                            .and_then(toml::Value::as_str)
                                            .is_some()
                                })
                                .count()
                        })
                        .unwrap_or(0);
                    if trusted >= starfane_hook_count {
                        findings.push(CodexDoctorFindingDto {
                            id: "codex.hook_trust".into(),
                            level: "ok".into(),
                            message: format!(
                                "Codex hook trust hashes present ({trusted} trusted entries)"
                            ),
                            fix_hint: None,
                        });
                    } else {
                        findings.push(CodexDoctorFindingDto {
                            id: "codex.hook_trust".into(),
                            level: "warn".into(),
                            message: format!(
                                "Codex has {starfane_hook_count} starfane hooks but only {trusted} trusted entries in [hooks.state]"
                            ),
                            fix_hint: Some(
                                "launch `codex` interactively once on this host and approve hooks.json"
                                    .into(),
                            ),
                        });
                    }
                }
                if starfane_adapters::codex_mcp_env_vars_override_from_toml(raw_cfg).is_some() {
                    findings.push(CodexDoctorFindingDto {
                        id: "codex.mcp_env_vars".into(),
                        level: "warn".into(),
                        message: "[mcp_servers.starfane] is missing TMUX/ZELLIJ entries in env_vars".into(),
                        fix_hint: Some(
                            "add `env_vars = [\"TMUX_PANE\", \"TMUX\", \"ZELLIJ_PANE_ID\", \"ZELLIJ_SESSION_NAME\", \"STARFANE_BIND\"]` under [mcp_servers.starfane]".into(),
                        ),
                    });
                } else if cfg
                    .get("mcp_servers")
                    .and_then(toml::Value::as_table)
                    .and_then(|m| m.get("starfane"))
                    .is_some()
                {
                    findings.push(CodexDoctorFindingDto {
                        id: "codex.mcp_env_vars".into(),
                        level: "ok".into(),
                        message: "[mcp_servers.starfane] forwards TMUX/ZELLIJ env_vars".into(),
                        fix_hint: None,
                    });
                }
            }
            Err(e) => findings.push(CodexDoctorFindingDto {
                id: "codex.config".into(),
                level: "warn".into(),
                message: format!("could not parse remote ~/.codex/config.toml: {e}"),
                fix_hint: None,
            }),
        }
    }

    build_codex_doctor_response(host_id, findings)
}

fn is_subagent_source(source: &str) -> bool {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if v.get("subagent").is_some() {
            return true;
        }
    }
    trimmed.contains("\"subagent\"")
}

/// Read root (non-subagent) Codex conversation threads from `<home>/.codex/state_5.sqlite`.
pub(crate) fn list_local_codex_threads_in(
    home: &Path,
    query: Option<&str>,
    limit: usize,
    include_archived: bool,
) -> Vec<CodexThreadItem> {
    let db_path = home.join(".codex/state_5.sqlite");
    if !db_path.is_file() {
        return Vec::new();
    }
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = rusqlite::Connection::open_with_flags(&db_path, flags) else {
        return Vec::new();
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(200));

    let mut cols: HashSet<String> = HashSet::new();
    if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(threads)") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for c in rows.flatten() {
                cols.insert(c);
            }
        }
    }
    if !cols.contains("id") || !cols.contains("cwd") {
        return Vec::new();
    }

    let sel = |name: &str, fallback: &str| {
        if cols.contains(name) {
            name.to_string()
        } else {
            fallback.to_string()
        }
    };
    let cap = limit.clamp(1, MAX_THREAD_LIMIT);
    let q_low = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());
    // Scan up to 400 recent rows so substring filtering stays instant without full-table JSON parses.
    let fetch_cap = if q_low.is_some() {
        400
    } else {
        cap.saturating_mul(3).max(80)
    };

    let sql = format!(
        "SELECT id, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} \
         FROM threads ORDER BY {} DESC LIMIT {}",
        sel("title", "''"),
        sel("first_user_message", "NULL"),
        sel("cwd", "''"),
        sel("git_branch", "NULL"),
        sel("model", "NULL"),
        sel("reasoning_effort", "NULL"),
        sel("tokens_used", "0"),
        sel("archived", "0"),
        sel("created_at", "0"),
        sel("updated_at", "0"),
        sel("created_at_ms", "0"),
        sel("updated_at_ms", "0"),
        sel("source", "''"),
        sel("rollout_path", "NULL"),
        if cols.contains("updated_at_ms") {
            "COALESCE(NULLIF(updated_at_ms, 0), updated_at * 1000)"
        } else if cols.contains("updated_at") {
            "updated_at"
        } else {
            "rowid"
        },
        fetch_cap,
    );

    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(iter) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)
                .unwrap_or(None)
                .unwrap_or_default(),
            r.get::<_, Option<String>>(2).unwrap_or(None),
            r.get::<_, Option<String>>(3)
                .unwrap_or(None)
                .unwrap_or_default(),
            r.get::<_, Option<String>>(4).unwrap_or(None),
            r.get::<_, Option<String>>(5).unwrap_or(None),
            r.get::<_, Option<String>>(6).unwrap_or(None),
            r.get::<_, i64>(7).unwrap_or(0),
            r.get::<_, i64>(8).unwrap_or(0),
            r.get::<_, i64>(9).unwrap_or(0),
            r.get::<_, i64>(10).unwrap_or(0),
            r.get::<_, i64>(11).unwrap_or(0),
            r.get::<_, i64>(12).unwrap_or(0),
            r.get::<_, Option<String>>(13)
                .unwrap_or(None)
                .unwrap_or_default(),
            r.get::<_, Option<String>>(14).unwrap_or(None),
        ))
    }) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in iter.flatten() {
        let (
            id,
            raw_title,
            first_msg,
            cwd,
            git_branch,
            model,
            effort,
            tokens_used,
            archived_i,
            created_sec,
            updated_sec,
            created_ms_raw,
            updated_ms_raw,
            source,
            raw_rollout,
        ) = item;
        if is_subagent_source(&source) {
            continue;
        }
        let archived = archived_i != 0;
        if archived && !include_archived {
            continue;
        }
        let title_clean = raw_title
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(160)
            .collect::<String>();
        let first_clean = first_msg
            .as_deref()
            .map(|s| {
                s.lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .chars()
                    .take(200)
                    .collect::<String>()
            })
            .filter(|s| !s.is_empty());
        let display_title = if !title_clean.is_empty() {
            title_clean
        } else if let Some(ref fm) = first_clean {
            fm.clone()
        } else {
            id.clone()
        };

        if let Some(ref q) = q_low {
            let hit = id.to_ascii_lowercase().contains(q)
                || display_title.to_ascii_lowercase().contains(q)
                || cwd.to_ascii_lowercase().contains(q)
                || git_branch
                    .as_deref()
                    .is_some_and(|b| b.to_ascii_lowercase().contains(q))
                || first_clean
                    .as_deref()
                    .is_some_and(|m| m.to_ascii_lowercase().contains(q));
            if !hit {
                continue;
            }
        }

        let created_at_ms = if created_ms_raw > 0 {
            created_ms_raw as u64
        } else if created_sec > 0 {
            (created_sec as u64).saturating_mul(1000)
        } else {
            0
        };
        let updated_at_ms = if updated_ms_raw > 0 {
            updated_ms_raw as u64
        } else if updated_sec > 0 {
            (updated_sec as u64).saturating_mul(1000)
        } else {
            created_at_ms
        };
        let rollout_path = raw_rollout
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        out.push(CodexThreadItem {
            id,
            title: display_title,
            first_user_message: first_clean,
            cwd,
            git_branch: git_branch.filter(|s| !s.trim().is_empty()),
            model: model.filter(|s| !s.trim().is_empty()),
            reasoning_effort: effort.filter(|s| !s.trim().is_empty()),
            tokens_used,
            archived,
            created_at_ms,
            updated_at_ms,
            rollout_path,
            live_session_id: None,
            live_state: None,
        });
        if out.len() >= cap {
            break;
        }
    }
    out
}

fn lookup_local_codex_thread_meta(
    home: &Path,
    thread_id: &str,
) -> Option<(Option<String>, Option<String>)> {
    let db_path = home.join(".codex/state_5.sqlite");
    if !db_path.is_file() {
        return None;
    }
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = rusqlite::Connection::open_with_flags(&db_path, flags).ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(150));
    conn.query_row(
        "SELECT cwd, rollout_path FROM threads WHERE id = ?1 LIMIT 1",
        rusqlite::params![thread_id],
        |r| {
            Ok((
                r.get::<_, Option<String>>(0).unwrap_or(None),
                r.get::<_, Option<String>>(1).unwrap_or(None),
            ))
        },
    )
    .ok()
}

impl Core {
    /// List historical Codex root threads on `host_id` (default `"local"`), annotated with any
    /// currently live or suspended Starfane session owning the same thread ID.
    pub async fn list_codex_threads(
        &self,
        host_id: Option<&str>,
        query: Option<&str>,
        limit: Option<usize>,
        include_archived: bool,
    ) -> Result<CodexThreadsResponse, ApiError> {
        let host = host_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(LOCAL_HOST_ID)
            .to_string();
        let cap = limit
            .unwrap_or(DEFAULT_THREAD_LIMIT)
            .clamp(1, MAX_THREAD_LIMIT);
        let q_owned = query
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let mut threads = if host == LOCAL_HOST_ID {
            let home = self.effective_home_dir();
            tokio::task::spawn_blocking(move || match home {
                Some(h) => {
                    list_local_codex_threads_in(&h, q_owned.as_deref(), cap, include_archived)
                }
                None => Vec::new(),
            })
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
        } else {
            let hid = HostId::new(&host);
            let provider = self
                .remote_node(&hid)
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {hid}")))?;
            if provider.circuit_status() == HostStatus::Offline {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("host {hid} is currently offline"),
                ));
            }
            provider
                .list_codex_threads(q_owned.as_deref(), cap, include_archived)
                .await?
        };

        // Annotate any thread already owned by a non-ended Starfane session on this host.
        {
            let st = lock(&self.inner.state);
            let mut by_ext: std::collections::HashMap<String, (String, String)> =
                std::collections::HashMap::new();
            for s in st.sessions.values() {
                if s.is_subagent
                    || s.agent != AgentKind::Codex
                    || s.state == SessionState::Ended
                    || s.effective_host_id() != host
                {
                    continue;
                }
                if let Some(ext) = canonical_external_session_id(s).or_else(|| s.resume_id.clone())
                {
                    let state_str = match s.state {
                        SessionState::Starting => "starting",
                        SessionState::Working => "working",
                        SessionState::Idle => "idle",
                        SessionState::NeedsPermission => "needs_permission",
                        SessionState::NeedsInput => "needs_input",
                        SessionState::Error => "error",
                        SessionState::Suspended => "suspended",
                        SessionState::Ended => "ended",
                        SessionState::Unknown => "unknown",
                    };
                    by_ext.insert(ext, (s.session_id.0.clone(), state_str.to_string()));
                }
            }
            for item in &mut threads {
                if let Some((sid, state)) = by_ext.get(&item.id) {
                    item.live_session_id = Some(sid.clone());
                    item.live_state = Some(state.clone());
                }
            }
        }

        let total = threads.len();
        Ok(CodexThreadsResponse {
            host_id: host,
            threads,
            total,
        })
    }

    /// Take over / resume a historical Codex thread in a new tmux window (or wake/focus an
    /// existing Starfane session that already owns this thread ID).
    pub async fn resume_codex_thread(
        &self,
        req: ResumeCodexThreadRequest,
    ) -> Result<serde_json::Value, ApiError> {
        let tid = req.thread_id.trim().to_string();
        if !Self::is_valid_codex_archive_id(&tid) {
            return Err(ApiError::bad_request(format!(
                "invalid codex thread_id {tid:?}"
            )));
        }
        let host = req
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(LOCAL_HOST_ID)
            .to_string();
        if !self
            .inner
            .cfg
            .agents
            .is_host_allowed(AgentKind::Codex, &host)
        {
            return Err(ApiError::bad_request(format!(
                "resuming codex on host {host:?} is disabled by [agents.codex].allowed_hosts"
            )));
        }

        if let Some(e) = req
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if Effort::parse(e).is_none() {
                return Err(ApiError::bad_request(format!("invalid effort {e:?}")));
            }
        }
        let service_tier = match req
            .service_tier
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(
                starfane_adapters::normalize_codex_service_tier(raw)
                    .ok_or_else(|| {
                        ApiError::bad_request(format!(
                            "invalid service_tier {raw:?}; expected default, fast, priority, or ultrafast"
                        ))
                    })?
                    .to_string(),
            ),
            None => None,
        };
        if let Some(m) = req
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if m.chars().any(char::is_control) {
                return Err(ApiError::bad_request("model cannot contain control chars"));
            }
        }

        // Check if a session on this host already owns this Codex thread ID.
        let existing = {
            let st = lock(&self.inner.state);
            st.sessions
                .values()
                .find(|s| {
                    !s.is_subagent
                        && s.agent == AgentKind::Codex
                        && s.state != SessionState::Ended
                        && s.effective_host_id() == host
                        && canonical_external_session_id(s)
                            .or_else(|| s.resume_id.clone())
                            .as_deref()
                            == Some(tid.as_str())
                })
                .map(|s| (s.session_id.clone(), s.state))
        };
        if let Some((sid, state)) = existing {
            if state == SessionState::Suspended {
                let _ = self.resume_session(&sid).await?;
                return Ok(serde_json::json!({
                    "ok": true,
                    "already_live": false,
                    "woken": true,
                    "session_id": sid,
                    "host_id": host,
                    "thread_id": tid,
                }));
            }
            return Ok(serde_json::json!({
                "ok": true,
                "already_live": true,
                "woken": false,
                "session_id": sid,
                "host_id": host,
                "thread_id": tid,
            }));
        }

        if host != LOCAL_HOST_ID {
            let hid = HostId::new(&host);
            let provider = self
                .remote_node(&hid)
                .ok_or_else(|| ApiError::not_found(format!("unknown remote host {hid}")))?;
            if provider.circuit_status() == HostStatus::Offline {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!("host {hid} is currently offline"),
                ));
            }
            let display_name = lock(&self.inner.state)
                .host_display_names
                .get(&hid)
                .cloned()
                .unwrap_or_else(|| provider.default_display_name().to_string());
            let mut normalized_req = req;
            normalized_req.thread_id = tid;
            normalized_req.service_tier = service_tier;
            let outcome = provider
                .resume_codex_thread(&display_name, &normalized_req)
                .await?;
            if let Some(sess) = outcome.session {
                {
                    let mut st = lock(&self.inner.state);
                    st.sessions.insert(sess.session_id.clone(), sess.clone());
                }
                self.mark_dirty();
                self.publish_session(sess);
                self.refresh_attention();
                self.flush_snapshot_async().await;
            }
            return Ok(outcome.response);
        }

        // Local host resume: resolve CWD & rollout_path from SQLite when omitted.
        let home = self.effective_home_dir();
        let (db_cwd, db_rollout) = home
            .as_deref()
            .and_then(|h| lookup_local_codex_thread_meta(h, &tid))
            .unwrap_or((None, None));
        let raw_cwd = req
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(db_cwd);
        let cwd = match raw_cwd {
            Some(c) if Path::new(&c).is_dir() => c,
            _ => home
                .as_ref()
                .map(|h| h.to_string_lossy().into_owned())
                .unwrap_or_else(|| ".".to_string()),
        };

        let target_session = match req
            .tmux_session
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(s) => {
                if s.contains([':', '.']) || s.chars().any(char::is_control) {
                    return Err(ApiError::bad_request(format!(
                        "invalid tmux session name {s:?}"
                    )));
                }
                s.to_string()
            }
            None => starfane_tmux::DEFAULT_DETACHED_SESSION.to_string(),
        };
        let win_label = req
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            .map(str::to_string)
            .unwrap_or_else(|| {
                let short: String = tid.chars().take(8).collect();
                format!("codex-{short}")
            });

        let configured_bin = self.inner.cfg.agent_bin(AgentKind::Codex);
        let doctor_env = DoctorEnv::capture();
        if starfane_adapters::resolve_configured_agent_bin(
            AgentKind::Codex,
            &configured_bin,
            &doctor_env,
        )
        .is_none()
        {
            return Err(ApiError::new(
                ErrorCode::Unavailable,
                format!("codex binary not found ({configured_bin:?})"),
            ));
        }

        let model_clean = req
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let effort_clean = req
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(Effort::parse)
            .map(|e| e.for_agent(AgentKind::Codex).to_string());

        let bypass = self.inner.cfg.tmux.backup.restore_bypass_permissions;
        let argv = starfane_adapters::build_resume_cmd(&starfane_adapters::ResumeRequest {
            agent: AgentKind::Codex,
            bin: Some(PathBuf::from(configured_bin)),
            resume_id: tid.clone(),
            cwd: Some(cwd.clone()),
            model: model_clean.clone(),
            effort: effort_clean.clone(),
            bypass_permissions: bypass,
            service_tier: service_tier.clone(),
            agy_orchestrator: None,
        })
        .map_err(|e| ApiError::bad_request(format!("codex resume command: {e}")))?;

        let spawn_ms = id::now_ms();
        let core = self.clone();
        let cwd_clone = cwd.clone();
        let sess_clone = target_session.clone();
        let win_name = win_label.clone();
        let (pane, tmux_target, tmux_label) = tokio::task::spawn_blocking(move || {
            let pane = core.inner.tmux.spawn_window(&starfane_tmux::SpawnWindow {
                target_session: Some(sess_clone),
                create_session: true,
                window_name: win_name,
                cwd: PathBuf::from(&cwd_clone),
                env: vec![("STARFANE_SPAWNED_AT_MS".into(), spawn_ms.to_string())],
                argv,
            })?;
            let (tmux_target, tmux_label) = core
                .inner
                .tmux
                .list_panes()
                .ok()
                .and_then(|panes| {
                    panes.into_iter().find(|p| p.pane_id == pane).map(|p| {
                        (
                            format!("{}:{}.{}", p.session_name, p.window_index, p.pane_index),
                            Some(p.tmux_label()),
                        )
                    })
                })
                .unwrap_or_else(|| (pane.0.clone(), None));
            Ok::<_, starfane_tmux::TmuxError>((pane, tmux_target, tmux_label))
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(|e| ApiError::new(ErrorCode::Unavailable, format!("tmux resume codex: {e}")))?;

        let git_root = {
            let c = cwd.clone();
            tokio::task::spawn_blocking(move || util::git_root(Path::new(&c)))
                .await
                .unwrap_or(None)
        };
        let sid = legacy_session_id(&pane);
        let now = id::now_ms();
        let rec = SessionRecord {
            session_id: sid.clone(),
            agent: AgentKind::Codex,
            custom_agent: None,
            pane: Some(pane.clone()),
            pane_resolution: PaneResolution::Env,
            cwd: Some(cwd.clone()),
            git_root,
            model: model_clean.clone(),
            effort: effort_clean.clone(),
            state: SessionState::Starting,
            state_since_ms: now,
            last_event_id: None,
            last_event_ms: now,
            last_message: None,
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: Some(tmux_target.clone()),
            tmux_label: tmux_label.or(Some(win_label)),
            discovered_only: true,
            transcript_path: db_rollout.filter(|p| Path::new(p).is_file()),
            metrics: None,
            host_id: None,
            host_display_name: None,
            mux_kind: Some("tmux".to_string()),
            resume_id: Some(tid.clone()),
            suspended_at_ms: None,
            recovery: None,
            service_tier: service_tier.clone(),
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        };
        {
            let mut dc = lock(&self.inner.discovery_cache);
            dc.spawned_panes.insert(
                pane.clone(),
                SpawnedPaneMeta {
                    spawned_at_ms: spawn_ms,
                    model: model_clean,
                    effort: effort_clean,
                    service_tier,
                    agy_orchestrator: None,
                },
            );
        }
        {
            let mut st = lock(&self.inner.state);
            st.sessions.insert(sid.clone(), rec.clone());
        }
        self.mark_dirty();
        self.publish_session(rec);
        self.refresh_attention();
        self.flush_snapshot_async().await;

        Ok(serde_json::json!({
            "ok": true,
            "already_live": false,
            "woken": false,
            "session_id": sid,
            "pane_id": pane,
            "host_id": LOCAL_HOST_ID,
            "tmux_target": tmux_target,
            "thread_id": tid,
        }))
    }

    /// Run read-only Codex integration diagnostics (`bin.codex`, `hooks.codex`,
    /// `codex.notify`, `codex.hook_trust`, `codex.mcp_env_vars`) on `host_id`.
    pub async fn codex_doctor(
        &self,
        host_id: Option<&str>,
    ) -> Result<CodexDoctorResponse, ApiError> {
        let host = host_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(LOCAL_HOST_ID)
            .to_string();
        if host == LOCAL_HOST_ID {
            let home_override = self.effective_home_dir();
            let findings = tokio::task::spawn_blocking(move || {
                let mut env = DoctorEnv::capture();
                if let Some(h) = home_override {
                    env.home = h;
                }
                starfane_adapters::codex_doctor_checks(&env)
                    .into_iter()
                    .map(CodexDoctorFindingDto::from)
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
            return Ok(build_codex_doctor_response(LOCAL_HOST_ID, findings));
        }

        let hid = HostId::new(&host);
        let provider = self
            .remote_node(&hid)
            .ok_or_else(|| ApiError::not_found(format!("unknown remote host {hid}")))?;
        if provider.circuit_status() == HostStatus::Offline {
            return Err(ApiError::new(
                ErrorCode::Unavailable,
                format!("host {hid} is currently offline"),
            ));
        }
        if matches!(provider.kind(), HostKind::Peer | HostKind::Ssh) {
            let mut resp = provider.codex_doctor().await?;
            if host != LOCAL_HOST_ID && resp.fix_cmd == "starfane install --agent codex" {
                resp.fix_cmd = format!("ssh {host} 'starfane install --agent codex'");
            }
            return Ok(resp);
        }
        Ok(build_codex_doctor_response(&host, Vec::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_local_codex_threads_filters_subagents_archived_and_search_query() {
        let home = std::env::temp_dir().join(format!("starfane-cx-hist-{}", id::new_id("T")));
        let codex_dir = home.join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        let db = codex_dir.join("state_5.sqlite");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY,
                    rollout_path TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    source TEXT NOT NULL,
                    cwd TEXT NOT NULL,
                    title TEXT NOT NULL,
                    tokens_used INTEGER NOT NULL DEFAULT 0,
                    archived INTEGER NOT NULL DEFAULT 0,
                    git_branch TEXT,
                    first_user_message TEXT,
                    model TEXT,
                    reasoning_effort TEXT,
                    created_at_ms INTEGER,
                    updated_at_ms INTEGER
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO threads VALUES ('th-root-1', '/tmp/r1.jsonl', 100, 300, 'cli', '/repo/starfane', 'Fix SSH conduit', 12000, 0, 'main', 'please fix ssh', 'gpt-6.3-astra', 'high', 100000, 300000)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO threads VALUES ('th-arch-2', '/tmp/r2.jsonl', 100, 250, 'cli', '/repo/old', 'Archived task', 5000, 1, 'feat/old', 'old prompt', 'gpt-6.2-sol', 'low', 100000, 250000)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO threads VALUES ('th-sub-3', '/tmp/r3.jsonl', 100, 400, ?1, '/repo/starfane', 'Subagent work', 2000, 0, 'main', 'sub prompt', 'gpt-6.3-astra', 'medium', 100000, 400000)",
                rusqlite::params![r#"{"subagent":{"thread_spawn":{"parent_thread_id":"th-root-1"}}}"#],
            )
            .unwrap();
        }

        let active = list_local_codex_threads_in(&home, None, 20, false);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, "th-root-1");
        assert_eq!(active[0].model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(active[0].reasoning_effort.as_deref(), Some("high"));

        let with_arch = list_local_codex_threads_in(&home, None, 20, true);
        assert_eq!(with_arch.len(), 2);
        assert!(with_arch.iter().all(|t| t.id != "th-sub-3"));

        let queried = list_local_codex_threads_in(&home, Some("conduit"), 20, true);
        assert_eq!(queried.len(), 1);
        assert_eq!(queried[0].id, "th-root-1");

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn evaluate_remote_codex_doctor_detects_missing_trust_and_env_vars() {
        let hooks = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"starfane emit --agent codex --event stop"}]}]}}"#;
        let cfg = r#"
notify = ["say", "hi"]
[mcp_servers.starfane]
command = "starfane"
args = ["mcp"]
"#;
        let rep = evaluate_remote_codex_doctor(
            "mac-xiling",
            Some("/opt/homebrew/bin/codex"),
            Some(hooks),
            Some(cfg),
            "/Users/me/.codex/hooks.json",
        );
        assert!(!rep.ok);
        assert_eq!(
            rep.fix_cmd,
            "ssh mac-xiling 'starfane install --agent codex'"
        );
        assert_eq!(
            build_codex_doctor_response(LOCAL_HOST_ID, Vec::new()).fix_cmd,
            "starfane install --agent codex"
        );
        assert!(rep
            .findings
            .iter()
            .any(|f| f.id == "codex.hook_trust" && f.level == "warn"));
        assert!(rep
            .findings
            .iter()
            .any(|f| f.id == "codex.mcp_env_vars" && f.level == "warn"));
        assert!(rep
            .findings
            .iter()
            .any(|f| f.id == "codex.notify" && f.level == "ok"));
    }
}
