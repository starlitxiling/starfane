//! On-demand per-agent account quota inspection (`GET /api/quota`, `POST /api/quota/refresh`).
//!
//! Design invariants:
//! - Strictly **on-demand**: never spawns CLI subprocesses or background pollers during startup,
//!   host discovery sync, or `GET /api/quota` cache reads.
//! - Uses only documented, read-only print-mode commands (`agy --output-format json -p /usage` and
//!   `-p /credits`, which consume 0 model quota and create 0 conversations).
//! - Pluggable `QuotaProvider` interface ships live `agy` support alongside `claude` and `codex`
//!   stub providers ready for future account quota adapters.

use super::lock;
use crate::notice::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use starfane_proto::{id, AgentKind};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::watch;

pub const QUOTA_AGENTS: [AgentKind; 3] = [AgentKind::Agy, AgentKind::Claude, AgentKind::Codex];
pub(crate) const AGY_PRINT_TIMEOUT_ARG: &str = "18s";
const AGY_EXEC_TIMEOUT: Duration = Duration::from_secs(22);
const ERROR_PREVIEW_BYTES: usize = 280;
const MAX_PIPE_CAPTURE_BYTES: usize = 512 * 1024;
const META_QUOTA_CACHE_V1: &str = "quota.cache_v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaStatus {
    Idle,
    Ok,
    NotImplemented,
    NotConfigured,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindowBucket {
    pub id: String,
    pub name: String,
    pub window: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_fraction: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_time_raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaGroup {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub buckets: Vec<QuotaWindowBucket>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaCredits {
    pub remaining: f64,
    pub unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentQuotaReport {
    pub agent: AgentKind,
    pub host_id: String,
    pub status: QuotaStatus,
    pub supported: bool,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_note: Option<String>,
    #[serde(default)]
    pub groups: Vec<QuotaGroup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<QuotaCredits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub cached: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaSnapshotResponse {
    pub host_id: String,
    pub agents: Vec<AgentQuotaReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct QuotaQueryContext {
    pub host_id: String,
    pub agy_bin: String,
}

/// Pluggable per-agent quota query interface (`agy` live; `claude`/`codex` stubs).
pub trait QuotaProvider: Send + Sync {
    fn agent(&self) -> AgentKind;
    fn is_supported(&self) -> bool;
    fn source_name(&self) -> &'static str;
    fn fetch<'a>(&'a self, ctx: &'a QuotaQueryContext) -> BoxFuture<'a, AgentQuotaReport>;
}

pub fn idle_report(
    agent: AgentKind,
    host_id: &str,
    supported: bool,
    source: &str,
) -> AgentQuotaReport {
    AgentQuotaReport {
        agent,
        host_id: host_id.to_string(),
        status: QuotaStatus::Idle,
        supported,
        source: source.to_string(),
        plan_note: None,
        groups: Vec::new(),
        credits: None,
        message: None,
        fetched_at_ms: None,
        duration_ms: None,
        cached: false,
    }
}

pub fn not_implemented_report(agent: AgentKind, host_id: &str) -> AgentQuotaReport {
    AgentQuotaReport {
        agent,
        host_id: host_id.to_string(),
        status: QuotaStatus::NotImplemented,
        supported: false,
        source: "stub".to_string(),
        plan_note: None,
        groups: Vec::new(),
        credits: None,
        message: Some("暂未接入该 Agent 账号额度查询接口（后端与 UI 接口已预留）".to_string()),
        fetched_at_ms: None,
        duration_ms: None,
        cached: false,
    }
}

pub fn error_report(
    agent: AgentKind,
    host_id: &str,
    source: &str,
    msg: impl Into<String>,
    duration_ms: Option<u64>,
) -> AgentQuotaReport {
    AgentQuotaReport {
        agent,
        host_id: host_id.to_string(),
        status: QuotaStatus::Error,
        supported: true,
        source: source.to_string(),
        plan_note: None,
        groups: Vec::new(),
        credits: None,
        message: Some(msg.into()),
        fetched_at_ms: Some(id::now_ms()),
        duration_ms,
        cached: false,
    }
}

pub fn not_configured_report(
    agent: AgentKind,
    host_id: &str,
    source: &str,
    msg: impl Into<String>,
    duration_ms: Option<u64>,
) -> AgentQuotaReport {
    AgentQuotaReport {
        agent,
        host_id: host_id.to_string(),
        status: QuotaStatus::NotConfigured,
        supported: true,
        source: source.to_string(),
        plan_note: None,
        groups: Vec::new(),
        credits: None,
        message: Some(msg.into()),
        fetched_at_ms: Some(id::now_ms()),
        duration_ms,
        cached: false,
    }
}

/// Live quota provider using `agy --output-format json --print-timeout 18s -p /usage` & `/credits`.
pub struct AgyQuotaProvider;

impl QuotaProvider for AgyQuotaProvider {
    fn agent(&self) -> AgentKind {
        AgentKind::Agy
    }
    fn is_supported(&self) -> bool {
        true
    }
    fn source_name(&self) -> &'static str {
        "agy_cli"
    }
    fn fetch<'a>(&'a self, ctx: &'a QuotaQueryContext) -> BoxFuture<'a, AgentQuotaReport> {
        Box::pin(async move {
            let started = Instant::now();
            let (usage_res, credits_res) = tokio::join!(
                run_agy_usage_command(&ctx.agy_bin),
                run_agy_print_command(&ctx.agy_bin, "/credits")
            );
            let elapsed_ms = started.elapsed().as_millis() as u64;
            match usage_res {
                Err(AgyExecError::NotFound(detail)) => not_configured_report(
                    AgentKind::Agy,
                    &ctx.host_id,
                    self.source_name(),
                    detail,
                    Some(elapsed_ms),
                ),
                Err(AgyExecError::Failed(detail)) => error_report(
                    AgentKind::Agy,
                    &ctx.host_id,
                    self.source_name(),
                    detail,
                    Some(elapsed_ms),
                ),
                Ok(usage_out) => {
                    let credits_stdout = credits_res
                        .ok()
                        .filter(|o| o.code == Some(0))
                        .map(|o| o.stdout);
                    finalize_agy_usage_output(
                        &usage_out.stdout,
                        credits_stdout.as_deref(),
                        &usage_out.stderr,
                        usage_out.code,
                        &ctx.host_id,
                        elapsed_ms,
                    )
                }
            }
        })
    }
}

struct StubQuotaProvider {
    agent: AgentKind,
}

impl QuotaProvider for StubQuotaProvider {
    fn agent(&self) -> AgentKind {
        self.agent
    }
    fn is_supported(&self) -> bool {
        false
    }
    fn source_name(&self) -> &'static str {
        "stub"
    }
    fn fetch<'a>(&'a self, ctx: &'a QuotaQueryContext) -> BoxFuture<'a, AgentQuotaReport> {
        let ag = self.agent;
        let hid = ctx.host_id.clone();
        Box::pin(async move { not_implemented_report(ag, &hid) })
    }
}

pub struct QuotaRegistry {
    providers: Vec<Arc<dyn QuotaProvider>>,
}

impl Default for QuotaRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl QuotaRegistry {
    pub fn new() -> Self {
        Self {
            providers: vec![
                Arc::new(AgyQuotaProvider),
                Arc::new(StubQuotaProvider {
                    agent: AgentKind::Claude,
                }),
                Arc::new(StubQuotaProvider {
                    agent: AgentKind::Codex,
                }),
            ],
        }
    }

    pub fn provider(&self, agent: AgentKind) -> Option<&Arc<dyn QuotaProvider>> {
        self.providers.iter().find(|p| p.agent() == agent)
    }
}

struct AgyCmdOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

enum AgyExecError {
    NotFound(String),
    Failed(String),
}

fn contains_auth_prompt(bytes: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    lower.contains("authentication required")
        || lower.contains("waiting for authentication")
        || lower.contains("please visit the url to log in")
        || lower.contains("not logged in")
}

async fn drain_pipe_watching_auth<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    auth_tx: watch::Sender<bool>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut tail: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 2048];
    while let Ok(n) = reader.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        let slice = &chunk[..n];
        if out.len() < MAX_PIPE_CAPTURE_BYTES {
            let take = n.min(MAX_PIPE_CAPTURE_BYTES - out.len());
            out.extend_from_slice(&slice[..take]);
        }
        tail.extend_from_slice(slice);
        if tail.len() > 2048 {
            let trim = tail.len() - 1024;
            tail.drain(..trim);
        }
        if contains_auth_prompt(&tail) {
            let _ = auth_tx.send(true);
        }
    }
    out
}

async fn run_agy_usage_command(bin: &str) -> Result<AgyCmdOutput, AgyExecError> {
    let out = run_agy_args(bin, &["usage", "--json"], "usage --json").await?;
    if out.code != Some(0) {
        let err_lower = out.stderr.to_ascii_lowercase();
        if err_lower.contains("unknown")
            || err_lower.contains("subcommand")
            || err_lower.contains("unrecognized")
        {
            return run_agy_print_command(bin, "/usage").await;
        }
    }
    Ok(out)
}

async fn run_agy_print_command(bin: &str, slash_cmd: &str) -> Result<AgyCmdOutput, AgyExecError> {
    let label = format!("-p {slash_cmd}");
    run_agy_args(
        bin,
        &[
            "--output-format",
            "json",
            "--print-timeout",
            AGY_PRINT_TIMEOUT_ARG,
            "-p",
            slash_cmd,
        ],
        &label,
    )
    .await
}

async fn run_agy_args(bin: &str, args: &[&str], label: &str) -> Result<AgyCmdOutput, AgyExecError> {
    let clean_bin = if bin.trim().is_empty() {
        "agy"
    } else {
        bin.trim()
    };
    let mut cmd = Command::new(clean_bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(AgyExecError::NotFound(format!(
                "未找到 agy 可执行文件（{clean_bin}），请确认已安装或配置 paths.agy"
            )));
        }
        Err(e) => {
            return Err(AgyExecError::Failed(format!(
                "启动 `{clean_bin} {label}` 失败：{e}"
            )));
        }
    };

    let (auth_tx, mut auth_rx) = watch::channel(false);
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_task = tokio::spawn({
        let tx = auth_tx.clone();
        async move {
            match stdout_pipe {
                Some(p) => drain_pipe_watching_auth(p, tx).await,
                None => Vec::new(),
            }
        }
    });
    let stderr_task = tokio::spawn({
        let tx = auth_tx;
        async move {
            match stderr_pipe {
                Some(p) => drain_pipe_watching_auth(p, tx).await,
                None => Vec::new(),
            }
        }
    });

    enum WaitOutcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        AuthRequired,
        TimedOut,
    }

    let outcome = {
        let wait_auth = async { auth_rx.wait_for(|hit| *hit).await.is_ok() };
        tokio::select! {
            st = child.wait() => WaitOutcome::Exited(st),
            hit_ok = wait_auth => {
                if hit_ok {
                    WaitOutcome::AuthRequired
                } else {
                    WaitOutcome::Exited(child.wait().await)
                }
            }
            _ = tokio::time::sleep(AGY_EXEC_TIMEOUT) => WaitOutcome::TimedOut,
        }
    };
    let saw_auth = *auth_rx.borrow();
    let outcome = if matches!(outcome, WaitOutcome::Exited(_)) && saw_auth {
        WaitOutcome::AuthRequired
    } else {
        outcome
    };

    match outcome {
        WaitOutcome::AuthRequired => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            Ok(AgyCmdOutput {
                code: Some(2),
                stdout: String::new(),
                stderr: "authentication required".to_string(),
            })
        }
        WaitOutcome::TimedOut => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            Err(AgyExecError::Failed(format!(
                "查询 `agy {label}` 超时（>{}s）",
                AGY_EXEC_TIMEOUT.as_secs()
            )))
        }
        WaitOutcome::Exited(Ok(status)) => {
            let stdout_bytes = tokio::time::timeout(Duration::from_millis(250), stdout_task)
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or_default();
            let stderr_bytes = tokio::time::timeout(Duration::from_millis(250), stderr_task)
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or_default();
            Ok(AgyCmdOutput {
                code: status.code(),
                stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
                stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
            })
        }
        WaitOutcome::Exited(Err(e)) => {
            stdout_task.abort();
            stderr_task.abort();
            Err(AgyExecError::Failed(format!(
                "等待 `agy {label}` 输出失败：{e}"
            )))
        }
    }
}

fn preview_text(s: &str, max_bytes: usize) -> String {
    let trimmed = s.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &trimmed[..end])
}

/// Convert raw stdout/stderr + exit code from remote or local `agy --output-format json -p /usage`
/// (and optional `/credits`) into a normalized `AgentQuotaReport`.
pub(crate) fn finalize_agy_usage_output(
    usage_stdout: &str,
    credits_stdout: Option<&str>,
    usage_stderr: &str,
    exit_code: Option<i32>,
    host_id: &str,
    elapsed_ms: u64,
) -> AgentQuotaReport {
    let combined_lower = format!("{usage_stdout}\n{usage_stderr}").to_ascii_lowercase();
    let is_api_key =
        combined_lower.contains("gemini_api_key") || combined_lower.contains("no account quota");
    let is_auth_required = combined_lower.contains("authentication required")
        || combined_lower.contains("waiting for authentication")
        || combined_lower.contains("please visit the url to log in")
        || combined_lower.contains("not logged in");
    if exit_code == Some(2) || is_api_key || is_auth_required {
        let hint = preview_text(
            if usage_stderr.trim().is_empty() {
                usage_stdout
            } else {
                usage_stderr
            },
            ERROR_PREVIEW_BYTES,
        );
        let msg = if is_api_key {
            "当前 agy 使用 GEMINI_API_KEY 连接，无账号级额度配额可查（请在 AI Studio 查看）"
                .to_string()
        } else if is_auth_required || hint.is_empty() {
            "当前主机 agy 尚未登录 Google 账号（或登录已过期），请在该主机终端执行 agy 完成登录后重试"
                .to_string()
        } else {
            format!("当前主机 agy 账号未就绪：{hint}")
        };
        return not_configured_report(AgentKind::Agy, host_id, "agy_cli", msg, Some(elapsed_ms));
    }

    if exit_code != Some(0) && extract_json_object(usage_stdout).is_none() {
        let err_txt = preview_text(
            if usage_stderr.trim().is_empty() {
                usage_stdout
            } else {
                usage_stderr
            },
            ERROR_PREVIEW_BYTES,
        );
        let detail = if err_txt.is_empty() {
            format!("`agy -p /usage` 异常退出（code={exit_code:?}）")
        } else {
            format!("`agy -p /usage` 执行失败（code={exit_code:?}）：{err_txt}")
        };
        return error_report(AgentKind::Agy, host_id, "agy_cli", detail, Some(elapsed_ms));
    }

    match parse_agy_usage_json(usage_stdout, host_id, id::now_ms(), elapsed_ms) {
        Ok(mut rep) => {
            if let Some(c_raw) = credits_stdout {
                rep.credits = parse_agy_credits_json(c_raw);
            }
            rep
        }
        Err(err) => error_report(AgentKind::Agy, host_id, "agy_cli", err, Some(elapsed_ms)),
    }
}

/// Extract a top-level JSON object from stdout, tolerating leading spinner/banner lines.
pub(crate) fn extract_json_object(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    for line in trimmed.lines().rev() {
        let candidate = line.trim();
        if candidate.starts_with('{') {
            if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(candidate) {
                return Some(v);
            }
        }
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if end > start {
            if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(&trimmed[start..=end]) {
                return Some(v);
            }
        }
    }
    None
}

/// Extract text strictly between sentinel marker lines `begin` and `end`.
pub(crate) fn extract_delimited_section<'a>(
    raw: &'a str,
    begin: &str,
    end: &str,
) -> Option<&'a str> {
    let start_idx = raw.find(begin)? + begin.len();
    let tail = &raw[start_idx..];
    let end_idx = tail.find(end)?;
    Some(tail[..end_idx].trim())
}

/// Parse RFC-3339 timestamp into positive Unix-ms, treating `"1970-01-01T00:00:00Z"` / `0` as `None`.
pub(crate) fn parse_rfc3339_utc_ms(raw: &str) -> Option<u64> {
    super::transcript::parse_iso8601_ms(raw).filter(|&ms| ms > 0)
}

/// Extract model names from `"Models within this group: Gemini 4 Neon, ..."` descriptions.
pub(crate) fn parse_group_models(desc: Option<&str>) -> Vec<String> {
    let Some(raw) = desc.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let tail = raw.split_once(':').map(|(_, rhs)| rhs).unwrap_or(raw);
    tail.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn round_pct_1(v: f64) -> f64 {
    (v.clamp(0.0, 100.0) * 10.0).round() / 10.0
}

/// Parse `agy --output-format json -p /usage` payload into an `AgentQuotaReport`.
pub(crate) fn parse_agy_usage_json(
    raw_stdout: &str,
    host_id: &str,
    fetched_at_ms: u64,
    duration_ms: u64,
) -> Result<AgentQuotaReport, String> {
    let root = extract_json_object(raw_stdout).ok_or_else(|| {
        format!(
            "解析 `agy -p /usage` JSON 失败：{}",
            preview_text(raw_stdout, 180)
        )
    })?;

    if let Some(st) = root.get("status").and_then(Value::as_str) {
        if !st.eq_ignore_ascii_case("SUCCESS") {
            let err_msg = root
                .get("error")
                .or_else(|| root.get("response"))
                .and_then(Value::as_str)
                .map(|s| preview_text(s, 220))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("status={st}"));
            return Err(format!("`agy -p /usage` 返回失败：{err_msg}"));
        }
    }

    let data = root
        .get("command")
        .and_then(|c| c.get("data"))
        .ok_or_else(|| "解析 `agy -p /usage` 缺少 command.data 字段".to_string())?;

    let plan_note = data
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let raw_groups = data
        .get("groups")
        .and_then(Value::as_array)
        .ok_or_else(|| "解析 `agy -p /usage` 缺少 groups 数组".to_string())?;

    let mut groups = Vec::with_capacity(raw_groups.len());
    for g in raw_groups {
        let name = g
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Model Group")
            .to_string();
        let description = g
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let models = parse_group_models(description.as_deref());
        let raw_buckets = g
            .get("buckets")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut buckets = Vec::with_capacity(raw_buckets.len());
        for b in raw_buckets {
            let id = b
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let b_name = b
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let window = b
                .get("window")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let raw_frac = b
                .get("remaining_fraction")
                .and_then(Value::as_f64)
                .filter(|f| f.is_finite());
            let disabled =
                b.get("disabled").and_then(Value::as_bool).unwrap_or(false) || raw_frac.is_none();
            let remaining_fraction = raw_frac.map(|f| f.clamp(0.0, 1.0));
            let remaining_pct = remaining_fraction.map(|f| round_pct_1(f * 100.0));
            let used_pct = remaining_pct.map(|rem| round_pct_1(100.0 - rem));
            let reset_time_raw = b
                .get("reset_time")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let reset_at_ms = reset_time_raw.as_deref().and_then(parse_rfc3339_utc_ms);
            let b_desc = b
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            buckets.push(QuotaWindowBucket {
                id,
                name: b_name,
                window,
                remaining_fraction,
                remaining_pct,
                used_pct,
                reset_at_ms,
                reset_time_raw,
                description: b_desc,
                disabled,
            });
        }

        groups.push(QuotaGroup {
            name,
            description,
            models,
            buckets,
        });
    }

    Ok(AgentQuotaReport {
        agent: AgentKind::Agy,
        host_id: host_id.to_string(),
        status: QuotaStatus::Ok,
        supported: true,
        source: "agy_cli".to_string(),
        plan_note,
        groups,
        credits: None,
        message: None,
        fetched_at_ms: Some(fetched_at_ms),
        duration_ms: Some(duration_ms),
        cached: false,
    })
}

/// Parse `agy --output-format json -p /credits` output into `QuotaCredits`.
pub(crate) fn parse_agy_credits_json(raw_stdout: &str) -> Option<QuotaCredits> {
    let root = extract_json_object(raw_stdout)?;
    if let Some(st) = root.get("status").and_then(Value::as_str) {
        if !st.eq_ignore_ascii_case("SUCCESS") {
            return None;
        }
    }
    let val = root
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("remaining_credits"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())?;
    Some(QuotaCredits {
        remaining: val.max(0.0),
        unit: "credits".to_string(),
        label: Some("AI Credits".to_string()),
    })
}

type InFlightQuotaMap =
    Mutex<HashMap<(String, AgentKind), watch::Receiver<Option<AgentQuotaReport>>>>;

struct InFlightGuard<'a> {
    in_flight: &'a InFlightQuotaMap,
    key: (String, AgentKind),
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        lock(self.in_flight).remove(&self.key);
    }
}

/// In-memory + SQLite-backed cache & singleflight coordinator for strictly on-demand quota queries.
pub struct QuotaManager {
    registry: QuotaRegistry,
    cache: Mutex<HashMap<(String, AgentKind), AgentQuotaReport>>,
    in_flight: InFlightQuotaMap,
    db: Option<Arc<crate::db::SqliteDb>>,
}

impl Default for QuotaManager {
    fn default() -> Self {
        Self::new()
    }
}

impl QuotaManager {
    pub fn new() -> Self {
        Self::with_db(None)
    }

    pub fn with_db(db: Option<Arc<crate::db::SqliteDb>>) -> Self {
        let mut initial_cache = HashMap::new();
        if let Some(ref db_ref) = db {
            match db_ref.meta_get(META_QUOTA_CACHE_V1) {
                Ok(Some(raw)) if !raw.trim().is_empty() => {
                    match serde_json::from_str::<Vec<AgentQuotaReport>>(&raw) {
                        Ok(entries) => {
                            for mut rep in entries {
                                if rep.status == QuotaStatus::Ok && !rep.host_id.trim().is_empty() {
                                    rep.cached = true;
                                    initial_cache.insert((rep.host_id.clone(), rep.agent), rep);
                                }
                            }
                        }
                        Err(e) => {
                            log::warn!("ignoring malformed {META_QUOTA_CACHE_V1} in sqlite: {e}");
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    log::warn!("failed loading {META_QUOTA_CACHE_V1} from sqlite: {e}");
                }
            }
        }
        Self {
            registry: QuotaRegistry::new(),
            cache: Mutex::new(initial_cache),
            in_flight: Mutex::new(HashMap::new()),
            db,
        }
    }

    fn persist_ok_cache(&self) {
        let Some(ref db) = self.db else {
            return;
        };
        let entries: Vec<AgentQuotaReport> = {
            let guard = lock(&self.cache);
            let mut list: Vec<AgentQuotaReport> = guard
                .values()
                .filter(|r| r.status == QuotaStatus::Ok)
                .cloned()
                .collect();
            list.sort_by(|a, b| {
                a.host_id
                    .cmp(&b.host_id)
                    .then_with(|| a.agent.as_str().cmp(b.agent.as_str()))
            });
            list
        };
        match serde_json::to_string(&entries) {
            Ok(raw) => {
                if let Err(e) = db.meta_set(META_QUOTA_CACHE_V1, &raw) {
                    log::warn!("failed persisting {META_QUOTA_CACHE_V1} to sqlite: {e}");
                }
            }
            Err(e) => {
                log::warn!("failed serializing {META_QUOTA_CACHE_V1}: {e}");
            }
        }
    }

    pub fn is_supported(&self, agent: AgentKind) -> bool {
        self.registry
            .provider(agent)
            .is_some_and(|p| p.is_supported())
    }

    pub fn provider(&self, agent: AgentKind) -> Option<&Arc<dyn QuotaProvider>> {
        self.registry.provider(agent)
    }

    /// Pure read-only lookup of the last fetched snapshot for `host_id` (zero I/O or subprocesses).
    pub fn cached_snapshot(
        &self,
        host_id: &str,
        filter_agent: Option<AgentKind>,
    ) -> QuotaSnapshotResponse {
        let mut guard = lock(&self.cache);
        let target_agents: Vec<AgentKind> = match filter_agent {
            Some(a) => vec![a],
            None => QUOTA_AGENTS.to_vec(),
        };
        let mut agents = Vec::with_capacity(target_agents.len());
        let mut updated_ms: Option<u64> = None;

        for ag in target_agents {
            let key = (host_id.to_string(), ag);
            let item = if let Some(cached) = guard.get_mut(&key) {
                if let Some(ts) = cached.fetched_at_ms {
                    updated_ms = Some(updated_ms.map_or(ts, |prev| prev.max(ts)));
                }
                let mut cloned = cached.clone();
                cloned.cached = true;
                cloned
            } else if let Some(p) = self.registry.provider(ag) {
                if p.is_supported() {
                    idle_report(ag, host_id, true, p.source_name())
                } else {
                    not_implemented_report(ag, host_id)
                }
            } else {
                not_implemented_report(ag, host_id)
            };
            agents.push(item);
        }

        QuotaSnapshotResponse {
            host_id: host_id.to_string(),
            agents,
            updated_ms,
        }
    }

    /// Pure in-memory snapshot map across all supplied `host_ids` (zero I/O or subprocesses).
    pub fn cached_snapshots_by_host<'a, I>(
        &self,
        host_ids: I,
    ) -> HashMap<String, QuotaSnapshotResponse>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let mut out = HashMap::new();
        for raw in host_ids {
            let hid = raw.trim();
            if hid.is_empty() || out.contains_key(hid) {
                continue;
            }
            out.insert(hid.to_string(), self.cached_snapshot(hid, None));
        }
        out
    }

    /// Execute an on-demand quota refresh with per-`(host_id, agent)` singleflight coalescing.
    pub async fn refresh_agent_with<F, Fut>(
        &self,
        host_id: &str,
        agent: AgentKind,
        fetcher: F,
    ) -> AgentQuotaReport
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AgentQuotaReport>,
    {
        if !self.is_supported(agent) {
            return not_implemented_report(agent, host_id);
        }
        let key = (host_id.to_string(), agent);
        loop {
            let existing = lock(&self.in_flight).get(&key).cloned();
            if let Some(mut rx) = existing {
                loop {
                    if let Some(rep) = rx.borrow_and_update().clone() {
                        return rep;
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
                continue;
            }
            let (tx, rx) = watch::channel(None);
            {
                let mut guard = lock(&self.in_flight);
                if guard.contains_key(&key) {
                    continue;
                }
                guard.insert(key.clone(), rx);
            }
            let _cleanup = InFlightGuard {
                in_flight: &self.in_flight,
                key: key.clone(),
            };
            let mut report = fetcher().await;
            report.cached = false;
            let should_persist =
                matches!(report.status, QuotaStatus::Ok | QuotaStatus::NotConfigured);
            {
                let mut cache_entry = report.clone();
                cache_entry.cached = true;
                lock(&self.cache).insert(key.clone(), cache_entry);
            }
            if should_persist {
                self.persist_ok_cache();
            }
            let _ = tx.send(Some(report.clone()));
            return report;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SAMPLE_USAGE_JSON: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"...","duration_seconds":0,"num_turns":0,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},"command":{"name":"usage","data":{"description":"Within each group, models share a weekly limit and a 5-hour limit.","groups":[{"name":"Gemini Models","description":"Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 3.8 Flash","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","description":"You have used some of your weekly limit, it will fully refresh in 3 days, 4 hours.","window":"weekly","remaining_fraction":0.8168215751647949,"reset_time":"2026-12-03T07:01:55Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","description":"You have used some of your 5-hour limit, it will fully refresh in 4 hours, 58 minutes.","window":"5h","remaining_fraction":0.9899966716766357,"reset_time":"2026-11-30T07:15:44Z"}]},{"name":"Claude and GPT models","description":"Models within this group: Claude Opus 5.5, Claude Sonnet 5.5, GPT-OSS 120B","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.9258764982223511,"reset_time":"2026-12-02T06:07:55Z"},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]}]}}}"#;

    const SAMPLE_CREDITS_JSON: &str = r#"{"conversation_id":"","status":"SUCCESS","command":{"name":"credits","data":{"remaining_credits":12.5}}}"#;

    #[test]
    fn parses_agy_usage_and_credits_json_accurately() {
        let mut rep =
            parse_agy_usage_json(SAMPLE_USAGE_JSON, "local", 1_796_000_000_000, 4_200).unwrap();
        rep.credits = parse_agy_credits_json(SAMPLE_CREDITS_JSON);

        assert_eq!(rep.agent, AgentKind::Agy);
        assert_eq!(rep.host_id, "local");
        assert_eq!(rep.status, QuotaStatus::Ok);
        assert!(rep.supported);
        assert_eq!(
            rep.plan_note.as_deref(),
            Some("Within each group, models share a weekly limit and a 5-hour limit.")
        );
        assert_eq!(rep.groups.len(), 2);

        let g0 = &rep.groups[0];
        assert_eq!(g0.name, "Gemini Models");
        assert_eq!(
            g0.models,
            vec!["Gemini 4 Neon", "Gemini 4 Carbon", "Gemini 3.8 Flash"]
        );
        assert_eq!(g0.buckets.len(), 2);
        assert_eq!(g0.buckets[0].remaining_pct, Some(81.7));
        assert_eq!(g0.buckets[0].used_pct, Some(18.3));
        assert!(!g0.buckets[0].disabled);
        assert!(g0.buckets[0].reset_at_ms.is_some());

        let g1 = &rep.groups[1];
        assert_eq!(
            g1.models,
            vec!["Claude Opus 5.5", "Claude Sonnet 5.5", "GPT-OSS 120B"]
        );
        assert_eq!(g1.buckets[1].remaining_pct, Some(100.0));
        assert_eq!(g1.buckets[1].used_pct, Some(0.0));
        // Epoch zero (`1970-01-01T00:00:00Z`) maps to None rather than showing 1970.
        assert_eq!(g1.buckets[1].reset_at_ms, None);

        let credits = rep.credits.expect("credits parsed");
        assert_eq!(credits.remaining, 12.5);
        assert_eq!(credits.unit, "credits");
    }

    #[test]
    fn extractors_handle_noise_and_sentinels() {
        let noisy =
            format!("\rFetching...\nMOTD welcome line\n{SAMPLE_USAGE_JSON}\ntrailing line\n");
        let parsed = parse_agy_usage_json(&noisy, "mac-xiling", 1234, 50).unwrap();
        assert_eq!(parsed.groups.len(), 2);

        let framed = "\
MOTD header
__SF_QUOTA_USAGE_BEGIN__
{\"status\":\"SUCCESS\",\"command\":{\"name\":\"usage\",\"data\":{\"groups\":[]}}}
__SF_QUOTA_USAGE_END__
__SF_QUOTA_CREDITS_BEGIN__
{\"status\":\"SUCCESS\",\"command\":{\"name\":\"credits\",\"data\":{\"remaining_credits\":0}}}
__SF_QUOTA_CREDITS_END__
";
        let u =
            extract_delimited_section(framed, "__SF_QUOTA_USAGE_BEGIN__", "__SF_QUOTA_USAGE_END__")
                .unwrap();
        let c = extract_delimited_section(
            framed,
            "__SF_QUOTA_CREDITS_BEGIN__",
            "__SF_QUOTA_CREDITS_END__",
        )
        .unwrap();
        assert!(parse_agy_usage_json(u, "remote", 1, 1).is_ok());
        assert_eq!(parse_agy_credits_json(c).unwrap().remaining, 0.0);
    }

    #[test]
    fn rfc3339_parser_handles_offsets_and_epoch_zero() {
        assert_eq!(parse_rfc3339_utc_ms("1970-01-01T00:00:00Z"), None);
        assert_eq!(
            parse_rfc3339_utc_ms("2026-11-21T04:18:51.474Z"),
            Some(1_795_234_731_474)
        );
        assert_eq!(
            parse_rfc3339_utc_ms("2026-11-21T12:18:51.474+08:00"),
            Some(1_795_234_731_474)
        );
        // Leap day 2024-02-29T00:00:00Z
        assert_eq!(
            parse_rfc3339_utc_ms("2024-02-29T00:00:00Z"),
            Some(1_709_164_800_000)
        );
    }

    #[test]
    fn finalize_handles_api_key_not_configured_malformed_and_partial_credits() {
        let api_key_rep = finalize_agy_usage_output(
            "",
            None,
            "Account uses GEMINI_API_KEY; no account quota available.",
            Some(2),
            "local",
            250,
        );
        assert_eq!(api_key_rep.status, QuotaStatus::NotConfigured);

        let partial = finalize_agy_usage_output(
            SAMPLE_USAGE_JSON,
            Some("{bad json"),
            "",
            Some(0),
            "local",
            3100,
        );
        assert_eq!(partial.status, QuotaStatus::Ok);
        assert_eq!(partial.groups.len(), 2);
        assert!(partial.credits.is_none());

        let bad =
            finalize_agy_usage_output("not json", None, "network error", Some(1), "local", 99);
        assert_eq!(bad.status, QuotaStatus::Error);

        let oauth_prompt = finalize_agy_usage_output(
            "Authentication required. Please visit the URL to log in:\n  https://accounts.google.com/o/oauth2/auth?code_challenge=SECRET\nWaiting for authentication (timeout 60s)...",
            None,
            "",
            Some(0),
            "mac-xiling",
            1400,
        );
        assert_eq!(oauth_prompt.status, QuotaStatus::NotConfigured);
        let msg = oauth_prompt.message.expect("auth message");
        assert!(msg.contains("尚未登录"));
        assert!(!msg.contains("accounts.google.com"));
        assert!(!msg.contains("code_challenge"));
    }

    #[tokio::test]
    async fn quota_manager_is_lazy_idle_and_coalesces_concurrent_refreshes() {
        let mgr = QuotaManager::new();
        let snap = mgr.cached_snapshot("local", None);
        assert_eq!(snap.agents.len(), 3);
        assert_eq!(snap.agents[0].agent, AgentKind::Agy);
        assert_eq!(snap.agents[0].status, QuotaStatus::Idle);
        assert!(snap.agents[0].supported);
        assert_eq!(snap.agents[1].agent, AgentKind::Claude);
        assert_eq!(snap.agents[1].status, QuotaStatus::NotImplemented);
        assert!(!snap.agents[1].supported);
        assert_eq!(snap.agents[2].agent, AgentKind::Codex);
        assert_eq!(snap.agents[2].status, QuotaStatus::NotImplemented);
        assert!(snap.updated_ms.is_none());

        let calls = Arc::new(AtomicUsize::new(0));
        let fetch_fn = || {
            let c = calls.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                parse_agy_usage_json(SAMPLE_USAGE_JSON, "local", 1_796_000_000_000, 40).unwrap()
            }
        };

        let (r1, r2) = tokio::join!(
            mgr.refresh_agent_with("local", AgentKind::Agy, fetch_fn),
            mgr.refresh_agent_with("local", AgentKind::Agy, fetch_fn),
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(r1.status, QuotaStatus::Ok);
        assert_eq!(r2.status, QuotaStatus::Ok);
        assert!(!r1.cached);

        let after = mgr.cached_snapshot("local", None);
        assert_eq!(after.agents[0].status, QuotaStatus::Ok);
        assert!(after.agents[0].cached);
        assert_eq!(after.updated_ms, Some(1_796_000_000_000));
    }

    #[tokio::test]
    async fn quota_manager_persists_ok_snapshots_across_restarts_and_exposes_host_map() {
        let tmp_dir = std::env::temp_dir().join(format!("sf-quota-persist-{}", id::now_ms()));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let db = Arc::new(crate::db::SqliteDb::open(tmp_dir.join("starfane.db")).unwrap());

        let mgr1 = QuotaManager::with_db(Some(db.clone()));
        let live = mgr1
            .refresh_agent_with("local", AgentKind::Agy, || async {
                parse_agy_usage_json(SAMPLE_USAGE_JSON, "local", 1_796_123_456_000, 120).unwrap()
            })
            .await;
        assert_eq!(live.status, QuotaStatus::Ok);
        assert!(!live.cached);

        // Simulate daemon restart by constructing a brand-new QuotaManager on the same SQLite DB.
        let mgr2 = QuotaManager::with_db(Some(db.clone()));
        let map = mgr2.cached_snapshots_by_host(["local", "mac-xiling"]);
        assert_eq!(map.len(), 2);

        let local_snap = map.get("local").expect("local snapshot");
        assert_eq!(local_snap.updated_ms, Some(1_796_123_456_000));
        assert_eq!(local_snap.agents[0].status, QuotaStatus::Ok);
        assert!(local_snap.agents[0].cached);
        assert_eq!(local_snap.agents[0].groups.len(), 2);

        let remote_snap = map.get("mac-xiling").expect("remote idle snapshot");
        assert_eq!(remote_snap.updated_ms, None);
        assert_eq!(remote_snap.agents[0].status, QuotaStatus::Idle);

        // Logging out (`NotConfigured`) evicts the stale persisted Ok entry from SQLite.
        let _ = mgr2
            .refresh_agent_with("local", AgentKind::Agy, || async {
                not_configured_report(AgentKind::Agy, "local", "agy_cli", "logged out", Some(10))
            })
            .await;
        let mgr3 = QuotaManager::with_db(Some(db));
        let evicted = mgr3.cached_snapshot("local", None);
        assert_eq!(evicted.agents[0].status, QuotaStatus::Idle);
        assert!(evicted.updated_ms.is_none());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
