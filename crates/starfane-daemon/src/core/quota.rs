//! On-demand per-agent account quota inspection (`GET /api/quota`, `POST /api/quota/refresh`).
//!
//! Design invariants:
//! - Strictly **on-demand**: never spawns CLI subprocesses or background pollers during startup,
//!   host discovery sync, or `GET /api/quota` cache reads.
//! - Uses only documented, read-only print-mode commands (`agy --output-format json -p /usage` and
//!   `-p /credits`, `codex app-server --stdio`, DeepSeek Harness account/API balance endpoints).
//! - Pluggable `QuotaProvider` interface ships live `agy`, `codex`, and `dsh` support alongside `claude`
//!   stub provider ready for future account quota adapters.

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
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;

pub const QUOTA_AGENTS: [AgentKind; 4] = [
    AgentKind::Agy,
    AgentKind::Claude,
    AgentKind::Codex,
    AgentKind::Dsh,
];
const DSH_HTTP_TIMEOUT_SECS: &str = "8";
const DSH_APP_VERSION: &str = "0.2.2-rc.5";
pub(crate) const AGY_PRINT_TIMEOUT_ARG: &str = "18s";
const AGY_EXEC_TIMEOUT: Duration = Duration::from_secs(22);
const CODEX_APP_SERVER_TIMEOUT: Duration = Duration::from_secs(12);
const ERROR_PREVIEW_BYTES: usize = 280;
const MAX_PIPE_CAPTURE_BYTES: usize = 512 * 1024;
pub(crate) const CODEX_QUOTA_RPC_REQUESTS: &str = concat!(
    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"starfane-quota\",\"version\":\"0.3.0\"},\"capabilities\":null}}\n",
    "{\"jsonrpc\":\"2.0\",\"method\":\"initialized\"}\n",
    "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"account/read\",\"params\":{\"refreshToken\":false}}\n",
    "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"account/rateLimits/read\",\"params\":{}}\n",
    "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"account/usage/read\",\"params\":{}}\n",
);
pub(crate) const CODEX_CONSUME_FOLLOWUP_RPC_REQUESTS: &str = concat!(
    "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"account/read\",\"params\":{\"refreshToken\":false}}\n",
    "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"account/rateLimits/read\",\"params\":{}}\n",
    "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"account/usage/read\",\"params\":{}}\n",
);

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaResetCreditItem {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_type: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granted_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaResetCredits {
    pub available_count: u64,
    #[serde(default)]
    pub credits: Vec<QuotaResetCreditItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexAccountUsageSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_daily_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub longest_running_turn_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_streak_days: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub longest_streak_days: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodexQuotaDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinary_usage_allowed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_control_reached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_reached_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_credits: Option<QuotaResetCredits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_usage: Option<CodexAccountUsageSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaResetCreditOutcomeResponse {
    pub host_id: String,
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_id: Option<String>,
    pub idempotency_key: String,
    pub outcome: String,
    pub consumed: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<AgentQuotaReport>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DshWalletDetails {
    pub currency: String,
    pub total_balance: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normal_balance: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bonus_balance: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cost: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_api_banned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_available: Option<bool>,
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
    pub wallet: Option<DshWalletDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<CodexQuotaDetails>,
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
    pub codex_bin: String,
}

/// Pluggable per-agent quota query interface (`agy` & `codex` live; `claude` stub).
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
        wallet: None,
        details: None,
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
        wallet: None,
        details: None,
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
        wallet: None,
        details: None,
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
        wallet: None,
        details: None,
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

/// Live quota provider using read-only `codex app-server --stdio` JSON-RPC
/// (`account/read` + `account/rateLimits/read`), consuming 0 model tokens.
pub struct CodexQuotaProvider;

impl QuotaProvider for CodexQuotaProvider {
    fn agent(&self) -> AgentKind {
        AgentKind::Codex
    }
    fn is_supported(&self) -> bool {
        true
    }
    fn source_name(&self) -> &'static str {
        "codex_app_server"
    }
    fn fetch<'a>(&'a self, ctx: &'a QuotaQueryContext) -> BoxFuture<'a, AgentQuotaReport> {
        Box::pin(async move {
            let started = Instant::now();
            match run_codex_app_server_quota(&ctx.codex_bin).await {
                Err(CodexExecError::NotFound(detail)) => not_configured_report(
                    AgentKind::Codex,
                    &ctx.host_id,
                    self.source_name(),
                    detail,
                    Some(started.elapsed().as_millis() as u64),
                ),
                Err(CodexExecError::Failed(detail)) => error_report(
                    AgentKind::Codex,
                    &ctx.host_id,
                    self.source_name(),
                    detail,
                    Some(started.elapsed().as_millis() as u64),
                ),
                Ok(out) => finalize_codex_quota_output(
                    &out.stdout,
                    &out.stderr,
                    out.code,
                    &ctx.host_id,
                    self.source_name(),
                    started.elapsed().as_millis() as u64,
                ),
            }
        })
    }
}

struct StubQuotaProvider {
    agent: AgentKind,
}

/// Live quota provider for DeepSeek Harness (`dsh`):
/// 1) `~/.dsh/.credentials.yaml` (`deepseek-account-platform/default`) via read-only GET wallet & user endpoints.
/// 2) Fallback to `DEEPSEEK_API_KEY` (`https://api.deepseek.com/user/balance`).
pub struct DshQuotaProvider;

impl QuotaProvider for DshQuotaProvider {
    fn agent(&self) -> AgentKind {
        AgentKind::Dsh
    }
    fn is_supported(&self) -> bool {
        true
    }
    fn source_name(&self) -> &'static str {
        "dsh_account"
    }
    fn fetch<'a>(&'a self, ctx: &'a QuotaQueryContext) -> BoxFuture<'a, AgentQuotaReport> {
        Box::pin(async move { fetch_local_dsh_quota(&ctx.host_id).await })
    }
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
                Arc::new(CodexQuotaProvider),
                Arc::new(DshQuotaProvider),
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

enum CodexExecError {
    NotFound(String),
    Failed(String),
}

async fn run_codex_app_server_quota(codex_bin: &str) -> Result<AgyCmdOutput, CodexExecError> {
    let clean_bin = if codex_bin.trim().is_empty() {
        "codex"
    } else {
        codex_bin.trim()
    };
    let mut cmd = Command::new(clean_bin);
    cmd.args(["app-server", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(CodexExecError::NotFound(format!(
                "未找到 codex 可执行文件（{clean_bin}），请确认已安装或配置 paths.codex"
            )));
        }
        Err(e) => {
            return Err(CodexExecError::Failed(format!(
                "启动 `{clean_bin} app-server --stdio` 失败：{e}"
            )));
        }
    };

    let (Some(mut stdin), Some(stdout), stderr_pipe) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill().await;
        return Err(CodexExecError::Failed(
            "创建 `codex app-server` 管道失败".to_string(),
        ));
    };

    if let Err(e) = stdin.write_all(CODEX_QUOTA_RPC_REQUESTS.as_bytes()).await {
        let _ = child.kill().await;
        return Err(CodexExecError::Failed(format!(
            "写入 `codex app-server` 请求失败：{e}"
        )));
    }
    let _ = stdin.flush().await;

    let stderr_task = tokio::spawn(async move {
        let mut out = Vec::new();
        if let Some(mut err_r) = stderr_pipe {
            let mut buf = [0u8; 4096];
            while out.len() < MAX_PIPE_CAPTURE_BYTES {
                match err_r.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let keep = n.min(MAX_PIPE_CAPTURE_BYTES - out.len());
                        out.extend_from_slice(&buf[..keep]);
                    }
                }
            }
        }
        out
    });

    // Keep `stdin` open until responses arrive (app-server exits immediately on stdin EOF).
    // Once `account/read` (id=2) and `account/rateLimits/read` (id=3) are both seen, wait at
    // most 600ms for optional `account/usage/read` (id=4) so older codex builds never stall.
    let mut reader = BufReader::new(stdout);
    let mut captured_lines: Vec<String> = Vec::new();
    let mut total_bytes = 0usize;
    let mut saw_account = false;
    let mut saw_limits = false;
    let mut saw_usage = false;
    let mut usage_deadline: Option<tokio::time::Instant> = None;
    let mut exit_code: Option<i32> = None;
    let overall_deadline = tokio::time::Instant::now() + CODEX_APP_SERVER_TIMEOUT;

    let read_res = loop {
        let now = tokio::time::Instant::now();
        let step_deadline = match usage_deadline {
            Some(ud) if ud < overall_deadline => ud,
            _ => overall_deadline,
        };
        let Some(rem) = step_deadline.checked_duration_since(now) else {
            break if saw_account && saw_limits {
                Ok(())
            } else {
                Err(())
            };
        };
        let mut line = String::new();
        match tokio::time::timeout(rem, reader.read_line(&mut line)).await {
            Err(_) => {
                break if saw_account && saw_limits {
                    Ok(())
                } else {
                    Err(())
                };
            }
            Ok(Ok(0)) => {
                if let Ok(st) = child.wait().await {
                    exit_code = st.code();
                }
                break Ok(());
            }
            Ok(Ok(_)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if total_bytes + trimmed.len() <= MAX_PIPE_CAPTURE_BYTES {
                    total_bytes += trimmed.len() + 1;
                    captured_lines.push(trimmed.to_string());
                }
                if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                    match v.get("id").and_then(Value::as_i64) {
                        Some(1) if v.get("error").is_some() => break Ok(()),
                        Some(2) => saw_account = true,
                        Some(3) => saw_limits = true,
                        Some(4) => saw_usage = true,
                        _ => {}
                    }
                    if saw_account && saw_limits && saw_usage {
                        break Ok(());
                    }
                    if saw_account && saw_limits && usage_deadline.is_none() {
                        usage_deadline =
                            Some(tokio::time::Instant::now() + Duration::from_millis(600));
                    }
                }
            }
            Ok(Err(_)) => break Ok(()),
        }
    };

    drop(stdin);
    if exit_code.is_none() {
        let _ = child.kill().await;
        let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
    }
    let stderr_bytes = tokio::time::timeout(Duration::from_millis(200), stderr_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    let stderr_str = String::from_utf8_lossy(&stderr_bytes).into_owned();

    if read_res.is_err() && !saw_limits {
        return Err(CodexExecError::Failed(format!(
            "查询 `codex app-server` 额度超时（>{}s）",
            CODEX_APP_SERVER_TIMEOUT.as_secs()
        )));
    }

    Ok(AgyCmdOutput {
        code: exit_code.or(Some(0)),
        stdout: captured_lines.join("\n"),
        stderr: stderr_str,
    })
}

pub(crate) fn build_codex_consume_rpc_step1(
    credit_id: Option<&str>,
    idempotency_key: &str,
) -> String {
    let init = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": { "name": "starfane-quota", "version": "0.3.0" },
            "capabilities": serde_json::Value::Null
        }
    });
    let initialized = serde_json::json!({ "jsonrpc": "2.0", "method": "initialized" });
    let mut consume_params = serde_json::Map::new();
    consume_params.insert(
        "idempotencyKey".into(),
        Value::String(idempotency_key.to_string()),
    );
    if let Some(cid) = credit_id.map(str::trim).filter(|s| !s.is_empty()) {
        consume_params.insert("creditId".into(), Value::String(cid.to_string()));
    }
    let consume = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "account/rateLimitResetCredit/consume",
        "params": Value::Object(consume_params),
    });
    format!("{init}\n{initialized}\n{consume}\n")
}

async fn run_codex_reset_credit_consume(
    codex_bin: &str,
    credit_id: Option<&str>,
    idempotency_key: &str,
) -> Result<AgyCmdOutput, CodexExecError> {
    let clean_bin = if codex_bin.trim().is_empty() {
        "codex"
    } else {
        codex_bin.trim()
    };
    let mut cmd = Command::new(clean_bin);
    cmd.args(["app-server", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(CodexExecError::NotFound(format!(
                "未找到 codex 可执行文件（{clean_bin}），请确认已安装或配置 paths.codex"
            )));
        }
        Err(e) => {
            return Err(CodexExecError::Failed(format!(
                "启动 `{clean_bin} app-server --stdio` 失败：{e}"
            )));
        }
    };

    let (Some(mut stdin), Some(stdout), stderr_pipe) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill().await;
        return Err(CodexExecError::Failed(
            "创建 `codex app-server` 管道失败".to_string(),
        ));
    };

    let step1 = build_codex_consume_rpc_step1(credit_id, idempotency_key);
    if let Err(e) = stdin.write_all(step1.as_bytes()).await {
        let _ = child.kill().await;
        return Err(CodexExecError::Failed(format!(
            "写入 `codex app-server` 重置请求失败：{e}"
        )));
    }
    let _ = stdin.flush().await;

    let stderr_task = tokio::spawn(async move {
        let mut out = Vec::new();
        if let Some(mut err_r) = stderr_pipe {
            let mut buf = [0u8; 4096];
            while out.len() < MAX_PIPE_CAPTURE_BYTES {
                match err_r.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let keep = n.min(MAX_PIPE_CAPTURE_BYTES - out.len());
                        out.extend_from_slice(&buf[..keep]);
                    }
                }
            }
        }
        out
    });

    let mut reader = BufReader::new(stdout);
    let mut captured_lines: Vec<String> = Vec::new();
    let mut total_bytes = 0usize;
    let mut saw_consume = false;
    let mut sent_followup = false;
    let mut saw_acct = false;
    let mut saw_limits = false;
    let mut saw_usage = false;
    let mut post_deadline: Option<tokio::time::Instant> = None;
    let mut exit_code: Option<i32> = None;
    let overall_deadline = tokio::time::Instant::now() + Duration::from_secs(15);

    let read_res = loop {
        let now = tokio::time::Instant::now();
        let step_deadline = match post_deadline {
            Some(pd) if pd < overall_deadline => pd,
            _ => overall_deadline,
        };
        let Some(rem) = step_deadline.checked_duration_since(now) else {
            break if saw_consume { Ok(()) } else { Err(()) };
        };
        let mut line = String::new();
        match tokio::time::timeout(rem, reader.read_line(&mut line)).await {
            Err(_) => {
                break if saw_consume { Ok(()) } else { Err(()) };
            }
            Ok(Ok(0)) => {
                if let Ok(st) = child.wait().await {
                    exit_code = st.code();
                }
                break Ok(());
            }
            Ok(Ok(_)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if total_bytes + trimmed.len() <= MAX_PIPE_CAPTURE_BYTES {
                    total_bytes += trimmed.len() + 1;
                    captured_lines.push(trimmed.to_string());
                }
                if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                    match v.get("id").and_then(Value::as_i64) {
                        Some(1) if v.get("error").is_some() => break Ok(()),
                        Some(2) => {
                            saw_consume = true;
                            if v.get("error").is_some() {
                                break Ok(());
                            }
                            if !sent_followup {
                                sent_followup = true;
                                if stdin
                                    .write_all(CODEX_CONSUME_FOLLOWUP_RPC_REQUESTS.as_bytes())
                                    .await
                                    .is_err()
                                {
                                    break Ok(());
                                }
                                let _ = stdin.flush().await;
                                post_deadline =
                                    Some(tokio::time::Instant::now() + Duration::from_millis(3500));
                            }
                        }
                        Some(3) => saw_acct = true,
                        Some(4) => saw_limits = true,
                        Some(5) => saw_usage = true,
                        _ => {}
                    }
                    if saw_consume && saw_acct && saw_limits && saw_usage {
                        break Ok(());
                    }
                    if saw_consume && saw_acct && saw_limits {
                        post_deadline =
                            Some(tokio::time::Instant::now() + Duration::from_millis(500));
                    }
                }
            }
            Ok(Err(_)) => break Ok(()),
        }
    };

    drop(stdin);
    if exit_code.is_none() {
        let _ = child.kill().await;
        let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
    }
    let stderr_bytes = tokio::time::timeout(Duration::from_millis(200), stderr_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    let stderr_str = String::from_utf8_lossy(&stderr_bytes).into_owned();

    if read_res.is_err() && !saw_consume {
        return Err(CodexExecError::Failed(
            "使用 Codex 额度重置券超时（>15s）".to_string(),
        ));
    }

    Ok(AgyCmdOutput {
        code: exit_code.or(Some(0)),
        stdout: captured_lines.join("\n"),
        stderr: stderr_str,
    })
}

fn format_unix_secs_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant civil-from-days algorithm in UTC.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn format_codex_window(mins: u64) -> (String, String) {
    if (295..=305).contains(&mins) {
        ("5h".to_string(), "Five Hour Limit Remaining".to_string())
    } else if (10_070..=10_090).contains(&mins) {
        ("weekly".to_string(), "Weekly Limit Remaining".to_string())
    } else if mins >= 1_440 && mins % 1_440 == 0 {
        let d = mins / 1_440;
        (format!("{d}d"), format!("{d}-Day Limit Remaining"))
    } else if mins >= 60 && mins % 60 == 0 {
        let h = mins / 60;
        (format!("{h}h"), format!("{h}-Hour Limit Remaining"))
    } else {
        (format!("{mins}m"), format!("{mins}-Minute Limit Remaining"))
    }
}

fn parse_codex_window_bucket(
    raw: &Value,
    pool_id: &str,
    slot_id: &str,
) -> Option<QuotaWindowBucket> {
    let obj = raw.as_object()?;
    let used_raw = obj
        .get("usedPercent")
        .or_else(|| obj.get("used_percent"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())?;
    let used_pct = round_pct_1(used_raw);
    let remaining_pct = round_pct_1(100.0 - used_pct);
    let remaining_fraction = (remaining_pct / 100.0).clamp(0.0, 1.0);
    let mins = obj
        .get("windowDurationMins")
        .or_else(|| obj.get("window_minutes"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let (window, default_name) = if mins > 0 {
        format_codex_window(mins)
    } else {
        (
            slot_id.to_string(),
            if slot_id == "primary" {
                "Primary Limit Remaining".to_string()
            } else {
                "Secondary Limit Remaining".to_string()
            },
        )
    };
    let reset_secs = obj
        .get("resetsAt")
        .or_else(|| obj.get("resets_at"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        })
        .filter(|&s| s > 0);
    let reset_at_ms = reset_secs.and_then(|s| s.checked_mul(1000));
    let reset_time_raw = reset_secs.map(format_unix_secs_rfc3339);

    Some(QuotaWindowBucket {
        id: format!("{pool_id}-{slot_id}-{window}"),
        name: default_name,
        window,
        remaining_fraction: Some(remaining_fraction),
        remaining_pct: Some(remaining_pct),
        used_pct: Some(used_pct),
        reset_at_ms,
        reset_time_raw,
        description: None,
        disabled: false,
    })
}

fn capitalize_plan_type(raw: &str) -> String {
    let t = raw.trim();
    let mut ch = t.chars();
    match ch.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), ch.as_str()),
        None => String::new(),
    }
}

fn parse_json_num_or_str_f64(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|n| n.is_finite())
}

fn parse_json_timestamp_ms(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        .filter(|&n| n > 0)
        .and_then(|s| s.checked_mul(1000))
}

fn parse_json_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
}

fn parse_codex_reset_credits(result: &Value) -> Option<QuotaResetCredits> {
    let raw = result
        .get("rateLimitResetCredits")
        .or_else(|| result.get("rate_limit_reset_credits"))
        .filter(|v| v.is_object())?;
    let available_count = raw
        .get("availableCount")
        .or_else(|| raw.get("available_count"))
        .and_then(parse_json_u64)
        .unwrap_or(0);
    let mut credits = Vec::new();
    if let Some(arr) = raw.get("credits").and_then(Value::as_array) {
        for item in arr {
            let Some(id_str) = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let reset_type = item
                .get("resetType")
                .or_else(|| item.get("reset_type"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_string();
            let granted_at_ms = item
                .get("grantedAt")
                .or_else(|| item.get("granted_at"))
                .and_then(parse_json_timestamp_ms);
            let expires_at_ms = item
                .get("expiresAt")
                .or_else(|| item.get("expires_at"))
                .and_then(parse_json_timestamp_ms);
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            credits.push(QuotaResetCreditItem {
                id: id_str.to_string(),
                reset_type,
                status,
                granted_at_ms,
                expires_at_ms,
                title,
                description,
            });
        }
    }
    Some(QuotaResetCredits {
        available_count,
        credits,
    })
}

fn parse_codex_account_usage(usage_resp: Option<&Value>) -> Option<CodexAccountUsageSummary> {
    let summary = usage_resp?
        .get("result")?
        .get("summary")
        .filter(|v| v.is_object())?;
    let lifetime_tokens = summary
        .get("lifetimeTokens")
        .or_else(|| summary.get("lifetime_tokens"))
        .and_then(parse_json_u64);
    let peak_daily_tokens = summary
        .get("peakDailyTokens")
        .or_else(|| summary.get("peak_daily_tokens"))
        .and_then(parse_json_u64);
    let longest_running_turn_sec = summary
        .get("longestRunningTurnSec")
        .or_else(|| summary.get("longest_running_turn_sec"))
        .and_then(parse_json_u64);
    let current_streak_days = summary
        .get("currentStreakDays")
        .or_else(|| summary.get("current_streak_days"))
        .and_then(parse_json_u64);
    let longest_streak_days = summary
        .get("longestStreakDays")
        .or_else(|| summary.get("longest_streak_days"))
        .and_then(parse_json_u64);
    if lifetime_tokens.is_none()
        && peak_daily_tokens.is_none()
        && longest_running_turn_sec.is_none()
        && current_streak_days.is_none()
        && longest_streak_days.is_none()
    {
        return None;
    }
    Some(CodexAccountUsageSummary {
        lifetime_tokens,
        peak_daily_tokens,
        longest_running_turn_sec,
        current_streak_days,
        longest_streak_days,
    })
}

/// Normalize captured NDJSON output lines from `codex app-server --stdio`
/// (`account/read` id=2 + `account/rateLimits/read` id=3 + optional `account/usage/read` id=4)
/// into `AgentQuotaReport`.
pub(crate) fn finalize_codex_quota_output(
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
    host_id: &str,
    source: &str,
    elapsed_ms: u64,
) -> AgentQuotaReport {
    finalize_codex_quota_from_ids(
        stdout, stderr, exit_code, host_id, source, elapsed_ms, 2, 3, 4,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_codex_quota_from_ids(
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
    host_id: &str,
    source: &str,
    elapsed_ms: u64,
    acct_id: i64,
    limits_id: i64,
    usage_id: i64,
) -> AgentQuotaReport {
    let mut acct_resp: Option<Value> = None;
    let mut limits_resp: Option<Value> = None;
    let mut usage_resp: Option<Value> = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        match v.get("id").and_then(Value::as_i64) {
            Some(x) if x == acct_id => acct_resp = Some(v),
            Some(x) if x == limits_id => limits_resp = Some(v),
            Some(x) if x == usage_id => usage_resp = Some(v),
            _ => {}
        }
    }

    let acct_result = acct_resp.as_ref().and_then(|v| v.get("result"));
    let acct_obj = acct_result
        .and_then(|r| r.get("account"))
        .filter(|v| v.is_object());
    let acct_type = acct_obj
        .and_then(|a| a.get("type"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    let requires_auth = acct_result
        .and_then(|r| r.get("requiresOpenaiAuth"))
        .and_then(Value::as_bool)
        .unwrap_or(true);

    if let Some(lim_err) = limits_resp.as_ref().and_then(|v| v.get("error")) {
        let err_msg = lim_err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let lower = err_msg.to_ascii_lowercase();
        let auth_needed = lower.contains("authentication required")
            || lower.contains("not logged in")
            || lower.contains("unauthorized")
            || acct_obj.is_none()
            || acct_type.as_deref() == Some("apikey");
        if auth_needed {
            let msg = if acct_type.as_deref() == Some("apikey") || !requires_auth {
                "当前主机 codex 使用 API Key / 无订阅账号模式，无 ChatGPT 额度窗口可查；如需查询请在该主机执行 `codex login` 登录订阅账号".to_string()
            } else {
                "当前主机 codex 尚未登录 ChatGPT 账号（或登录已过期），请在该主机终端执行 `codex login` 登录后重试".to_string()
            };
            return not_configured_report(AgentKind::Codex, host_id, source, msg, Some(elapsed_ms));
        }
        return error_report(
            AgentKind::Codex,
            host_id,
            source,
            if err_msg.is_empty() {
                "codex `account/rateLimits/read` 返回未知错误".to_string()
            } else {
                format!(
                    "codex 查询额度失败：{}",
                    preview_text(err_msg, ERROR_PREVIEW_BYTES)
                )
            },
            Some(elapsed_ms),
        );
    }

    if acct_type.as_deref() == Some("apikey") {
        return not_configured_report(
            AgentKind::Codex,
            host_id,
            source,
            "当前 codex 使用 API Key 连接，无订阅级额度窗口可查（请在 OpenAI Platform 查看用量）",
            Some(elapsed_ms),
        );
    }

    let Some(result) = limits_resp.as_ref().and_then(|v| v.get("result")) else {
        let detail = preview_text(
            if stderr.trim().is_empty() {
                stdout
            } else {
                stderr
            },
            ERROR_PREVIEW_BYTES,
        );
        let msg = if detail.is_empty() {
            format!("`codex app-server` 未返回额度响应（exit={exit_code:?}）")
        } else {
            format!("`codex app-server` 未返回有效额度响应（exit={exit_code:?}）：{detail}")
        };
        return error_report(AgentKind::Codex, host_id, source, msg, Some(elapsed_ms));
    };

    let mut limit_entries: Vec<(String, &Value)> = Vec::new();
    if let Some(map) = result
        .get("rateLimitsByLimitId")
        .or_else(|| result.get("rate_limits_by_limit_id"))
        .and_then(Value::as_object)
    {
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort_by(
            |a, b| match (a.as_str() == "codex", b.as_str() == "codex") {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => a.cmp(b),
            },
        );
        for k in keys {
            if let Some(val) = map.get(k).filter(|v| v.is_object()) {
                limit_entries.push((k.clone(), val));
            }
        }
    }
    if limit_entries.is_empty() {
        if let Some(single) = result
            .get("rateLimits")
            .or_else(|| result.get("rate_limits"))
            .filter(|v| v.is_object())
        {
            let lid = single
                .get("limitId")
                .or_else(|| single.get("limit_id"))
                .and_then(Value::as_str)
                .unwrap_or("codex")
                .to_string();
            limit_entries.push((lid, single));
        }
    }

    let mut groups = Vec::with_capacity(limit_entries.len());
    let mut credits: Option<QuotaCredits> = None;
    let mut unlimited_credits = false;
    let mut detected_plan: Option<String> = None;
    let mut limit_warnings: Vec<String> = Vec::new();
    let ordinary_usage_allowed = result
        .get("ordinaryUsageAllowed")
        .or_else(|| result.get("ordinary_usage_allowed"))
        .and_then(Value::as_bool);
    let mut spend_control_reached: Option<bool> = None;
    let mut rate_limit_reached_type: Option<String> = None;

    for (key, obj) in limit_entries {
        let lid = obj
            .get("limitId")
            .or_else(|| obj.get("limit_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(key.as_str());
        let name = obj
            .get("limitName")
            .or_else(|| obj.get("limit_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if lid.eq_ignore_ascii_case("codex") {
                    "Codex Rate Limits".to_string()
                } else {
                    format!("Codex ({lid})")
                }
            });
        let models = obj
            .get("normalModelSlug")
            .or_else(|| obj.get("normal_model_slug"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| vec![s.to_string()])
            .unwrap_or_default();

        if detected_plan.is_none() {
            detected_plan = obj
                .get("planType")
                .or_else(|| obj.get("plan_type"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }

        if let Some(sc) = obj
            .get("spendControlReached")
            .or_else(|| obj.get("spend_control_reached"))
            .and_then(Value::as_bool)
        {
            if spend_control_reached.is_none() || sc {
                spend_control_reached = Some(sc);
            }
            if sc {
                limit_warnings.push(format!("{name} 已触发消费上限控制"));
            }
        }
        if let Some(reached) = obj
            .get("rateLimitReachedType")
            .or_else(|| obj.get("rate_limit_reached_type"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if rate_limit_reached_type.is_none() {
                rate_limit_reached_type = Some(reached.to_string());
            }
            limit_warnings.push(format!("{name} 已触及限流（{reached}）"));
        }

        let mut buckets = Vec::new();
        if let Some(primary) = obj
            .get("primary")
            .and_then(|w| parse_codex_window_bucket(w, lid, "primary"))
        {
            buckets.push(primary);
        }
        if let Some(secondary) = obj
            .get("secondary")
            .and_then(|w| parse_codex_window_bucket(w, lid, "secondary"))
        {
            buckets.push(secondary);
        }

        if credits.is_none() {
            if let Some(cred) = obj.get("credits").and_then(Value::as_object) {
                let has = cred
                    .get("hasCredits")
                    .or_else(|| cred.get("has_credits"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let unlim = cred
                    .get("unlimited")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if unlim {
                    unlimited_credits = true;
                } else if has {
                    if let Some(bal) = cred.get("balance").and_then(parse_json_num_or_str_f64) {
                        credits = Some(QuotaCredits {
                            remaining: bal.max(0.0),
                            unit: "credits".to_string(),
                            label: Some("Codex Credits".to_string()),
                        });
                    }
                }
            }
        }

        groups.push(QuotaGroup {
            name,
            description: None,
            models,
            buckets,
        });
    }

    let acct_plan = acct_obj
        .and_then(|a| a.get("planType"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(detected_plan);
    let acct_email = acct_obj
        .and_then(|a| a.get("email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let acct_ws = acct_obj
        .and_then(|a| a.get("workspaceName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let reset_credits = parse_codex_reset_credits(result);
    let reset_credits_avail = reset_credits
        .as_ref()
        .map(|r| r.available_count)
        .unwrap_or(0);
    let account_usage = parse_codex_account_usage(usage_resp.as_ref());

    let mut note_parts: Vec<String> = Vec::new();
    if let Some(plan) = acct_plan {
        note_parts.push(format!("ChatGPT {}", capitalize_plan_type(&plan)));
    } else if acct_obj.is_some() {
        note_parts.push("ChatGPT Account".to_string());
    }
    if let Some(ws) = acct_ws {
        note_parts.push(ws.to_string());
    } else if let Some(email) = acct_email {
        note_parts.push(email.to_string());
    }
    if unlimited_credits {
        note_parts.push("Credits: Unlimited".to_string());
    }
    if reset_credits_avail > 0 {
        note_parts.push(format!("可用额度重置券 {reset_credits_avail} 张"));
    }
    if !limit_warnings.is_empty() {
        note_parts.push(limit_warnings.join("；"));
    }

    let details = if ordinary_usage_allowed.is_some()
        || spend_control_reached.is_some()
        || rate_limit_reached_type.is_some()
        || reset_credits.is_some()
        || account_usage.is_some()
    {
        Some(CodexQuotaDetails {
            ordinary_usage_allowed,
            spend_control_reached,
            rate_limit_reached_type,
            reset_credits,
            account_usage,
        })
    } else {
        None
    };

    AgentQuotaReport {
        agent: AgentKind::Codex,
        host_id: host_id.to_string(),
        status: QuotaStatus::Ok,
        supported: true,
        source: source.to_string(),
        plan_note: (!note_parts.is_empty()).then(|| note_parts.join(" · ")),
        groups,
        credits,
        wallet: None,
        details,
        message: None,
        fetched_at_ms: Some(id::now_ms()),
        duration_ms: Some(elapsed_ms),
        cached: false,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_codex_reset_credit_output(
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
    host_id: &str,
    source: &str,
    credit_id: Option<&str>,
    idempotency_key: &str,
    elapsed_ms: u64,
) -> Result<QuotaResetCreditOutcomeResponse, super::ApiError> {
    use super::{ApiError, ErrorCode};

    let mut consume_resp: Option<Value> = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if v.get("id").and_then(Value::as_i64) == Some(2) {
            consume_resp = Some(v);
            break;
        }
    }

    let Some(resp) = consume_resp else {
        let detail = preview_text(
            if stderr.trim().is_empty() {
                stdout
            } else {
                stderr
            },
            ERROR_PREVIEW_BYTES,
        );
        return Err(ApiError::new(
            ErrorCode::Unavailable,
            if detail.is_empty() {
                format!("`codex app-server` 未返回重置券兑换响应（exit={exit_code:?}）")
            } else {
                format!("`codex app-server` 重置券兑换异常（exit={exit_code:?}）：{detail}")
            },
        ));
    };

    if let Some(err) = resp.get("error") {
        let err_msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown rpc error")
            .trim();
        let lower = err_msg.to_ascii_lowercase();
        let friendly = if lower.contains("authentication required")
            || lower.contains("not logged in")
            || lower.contains("unauthorized")
        {
            "当前主机 codex 尚未登录 ChatGPT 账号，无法使用额度重置券（请先执行 `codex login`）"
                .to_string()
        } else if lower.contains("unknown variant") || lower.contains("method not found") {
            "当前主机 Codex CLI 版本暂不支持 `account/rateLimitResetCredit/consume` 接口，请升级 Codex CLI 后重试".to_string()
        } else {
            format!(
                "使用 Codex 额度重置券失败：{}",
                preview_text(err_msg, ERROR_PREVIEW_BYTES)
            )
        };
        return Err(ApiError::bad_request(friendly));
    }

    let outcome = resp
        .get("result")
        .and_then(|r| r.get("outcome"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::internal("codex reset credit response missing outcome"))?
        .to_string();
    let consumed = outcome == "reset";
    let message = match outcome.as_str() {
        "reset" => "已成功兑换额度重置券，Codex 速率限额已重置".to_string(),
        "nothingToReset" => "当前 Codex 限额尚未耗尽、无需重置（本次未消耗重置券）".to_string(),
        "noCredit" => "当前账号暂无可用的额度重置券".to_string(),
        "alreadyRedeemed" => "该额度重置券已被兑换或正在兑换中，已自动刷新最新列表".to_string(),
        other => format!("重置券接口返回状态：{other}"),
    };

    let refreshed = finalize_codex_quota_from_ids(
        stdout, stderr, exit_code, host_id, source, elapsed_ms, 3, 4, 5,
    );
    let report = (refreshed.status == QuotaStatus::Ok).then_some(refreshed);

    Ok(QuotaResetCreditOutcomeResponse {
        host_id: host_id.to_string(),
        agent: AgentKind::Codex,
        credit_id: credit_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        idempotency_key: idempotency_key.to_string(),
        outcome,
        consumed,
        message,
        report,
    })
}

pub(crate) async fn consume_local_codex_reset_credit(
    ctx: &QuotaQueryContext,
    credit_id: Option<&str>,
    idempotency_key: &str,
) -> Result<QuotaResetCreditOutcomeResponse, super::ApiError> {
    use super::ApiError;

    let started = Instant::now();
    match run_codex_reset_credit_consume(&ctx.codex_bin, credit_id, idempotency_key).await {
        Err(CodexExecError::NotFound(detail)) => Err(ApiError::bad_request(detail)),
        Err(CodexExecError::Failed(detail)) => {
            Err(ApiError::new(super::ErrorCode::Unavailable, detail))
        }
        Ok(out) => finalize_codex_reset_credit_output(
            &out.stdout,
            &out.stderr,
            out.code,
            &ctx.host_id,
            "codex_app_server",
            credit_id,
            idempotency_key,
            started.elapsed().as_millis() as u64,
        ),
    }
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
        wallet: None,
        details: None,
        message: None,
        fetched_at_ms: Some(fetched_at_ms),
        duration_ms: Some(duration_ms),
        cached: false,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DshAccountGrant {
    pub issuer: String,
    pub token: String,
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return trimmed[1..trimmed.len() - 1].to_string();
    }
    trimmed
        .split_once(" #")
        .map(|(v, _)| v.trim())
        .unwrap_or(trimmed)
        .to_string()
}

fn valid_dsh_issuer_origin(raw: &str) -> Option<String> {
    let clean = raw.trim().trim_end_matches('/');
    if clean.is_empty() || clean.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let valid_scheme = clean.starts_with("https://")
        || clean.starts_with("http://localhost:")
        || clean.starts_with("http://localhost")
        || clean.starts_with("http://127.0.0.1");
    valid_scheme.then(|| clean.to_string())
}

/// Parse `~/.dsh/.credentials.yaml` for the DeepSeek Platform auth grant
/// (`records.deepseek-account-platform/default.payload.{token, issuer}`).
pub(crate) fn parse_dsh_credentials_yaml(yaml: &str) -> Option<DshAccountGrant> {
    let mut records_indent: Option<usize> = None;
    let mut active_grant_key: Option<String> = None;
    let mut grant_indent: Option<usize> = None;
    let mut default_tok: Option<String> = None;
    let mut default_issuer: Option<String> = None;
    let mut any_tok: Option<String> = None;
    let mut any_issuer: Option<String> = None;

    for raw_line in yaml.lines() {
        let trimmed_start = raw_line.trim_start();
        if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - trimmed_start.len();
        let line = trimmed_start.trim_end();

        if let Some(rec_ind) = records_indent {
            if indent <= rec_ind {
                records_indent = None;
                active_grant_key = None;
                grant_indent = None;
            }
        }
        if records_indent.is_none() {
            if line == "records:" {
                records_indent = Some(indent);
            }
            continue;
        }

        if let Some(g_ind) = grant_indent {
            if indent <= g_ind {
                active_grant_key = None;
                grant_indent = None;
            }
        }

        if active_grant_key.is_none() {
            if let Some(key) = line.strip_suffix(':') {
                let clean_key = unquote_yaml_scalar(key);
                if clean_key == "deepseek-account-platform/default"
                    || (clean_key.starts_with("deepseek-account-platform/")
                        && clean_key != "deepseek-account-platform/device")
                {
                    active_grant_key = Some(clean_key);
                    grant_indent = Some(indent);
                }
            }
            continue;
        }

        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key_name = k.trim();
        let val = unquote_yaml_scalar(v);
        if val.is_empty() || val.chars().any(|c| c.is_control() || c.is_whitespace()) {
            continue;
        }
        let is_default = active_grant_key.as_deref() == Some("deepseek-account-platform/default");
        match key_name {
            "token" => {
                if is_default {
                    default_tok = Some(val);
                } else if any_tok.is_none() {
                    any_tok = Some(val);
                }
            }
            "issuer" => {
                if let Some(clean_iss) = valid_dsh_issuer_origin(&val) {
                    if is_default {
                        default_issuer = Some(clean_iss);
                    } else if any_issuer.is_none() {
                        any_issuer = Some(clean_iss);
                    }
                }
            }
            _ => {}
        }
    }

    let token = default_tok.or(any_tok)?;
    let issuer = default_issuer
        .or(any_issuer)
        .unwrap_or_else(|| "https://platform.deepseek.com".to_string());
    Some(DshAccountGrant { issuer, token })
}

fn sanitize_curl_header_value(raw: &str) -> String {
    raw.replace(['\r', '\n', '"', '\\'], "")
}

struct CurlHttpResponse {
    status: Option<u16>,
    body: String,
}

async fn run_curl_get_json(
    url: &str,
    headers: &[(&str, &str)],
) -> Result<CurlHttpResponse, String> {
    let mut cfg = String::new();
    for (k, v) in headers {
        let key = sanitize_curl_header_value(k);
        let val = sanitize_curl_header_value(v);
        if val.is_empty() {
            cfg.push_str(&format!("header = \"{key};\"\n"));
        } else {
            cfg.push_str(&format!("header = \"{key}: {val}\"\n"));
        }
    }

    let mut cmd = Command::new("curl");
    cmd.args([
        "-sS",
        "--max-time",
        DSH_HTTP_TIMEOUT_SECS,
        "-w",
        "\n__SF_HTTP_CODE__:%{http_code}",
        "-K",
        "-",
        url,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err("系统未找到 `curl` 命令，无法查询 DeepSeek 账户余额".to_string());
        }
        Err(e) => return Err(format!("启动 curl 查询失败：{e}")),
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }

    let out = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .map_err(|_| "查询 DeepSeek 账户余额超时（>10s）".to_string())?
        .map_err(|e| format!("等待 curl 响应失败：{e}"))?;

    let raw_out = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let (body, status) = if let Some((b, code_part)) = raw_out.rsplit_once("\n__SF_HTTP_CODE__:") {
        (b.to_string(), code_part.trim().parse::<u16>().ok())
    } else if let Some(code_part) = raw_out.strip_prefix("__SF_HTTP_CODE__:") {
        (String::new(), code_part.trim().parse::<u16>().ok())
    } else {
        (raw_out, None)
    };

    if !out.status.success() && status.unwrap_or(0) == 0 {
        let detail = if stderr.is_empty() {
            preview_text(&body, 180)
        } else {
            preview_text(&stderr, 180)
        };
        return Err(format!("请求 DeepSeek 接口失败：{detail}"));
    }

    Ok(CurlHttpResponse { status, body })
}

fn parse_dsh_decimal(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    if let Some(n) = val.as_f64() {
        return n.is_finite().then_some(n);
    }
    val.as_str()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite())
}

fn fmt_currency_amt(currency: &str, amount: f64) -> String {
    match currency.trim().to_ascii_uppercase().as_str() {
        "CNY" | "RMB" => format!("¥{amount:.2}"),
        "USD" => format!("${amount:.2}"),
        other => format!("{amount:.2} {other}"),
    }
}

fn pick_primary_currency<'a, I>(preferred: Option<&str>, available: I) -> Option<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let items: Vec<String> = available
        .into_iter()
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect();
    if items.is_empty() {
        return None;
    }
    if let Some(pref) = preferred.map(|s| s.trim().to_ascii_uppercase()) {
        if items.iter().any(|c| c == &pref) {
            return Some(pref);
        }
    }
    if items.iter().any(|c| c == "CNY") {
        return Some("CNY".to_string());
    }
    items.into_iter().next()
}

pub(crate) fn finalize_dsh_account_quota(
    summary_body: &str,
    summary_status: Option<u16>,
    current_body: Option<&str>,
    current_status: Option<u16>,
    host_id: &str,
    source: &str,
    elapsed_ms: u64,
) -> AgentQuotaReport {
    if matches!(summary_status, Some(401 | 403)) || matches!(current_status, Some(401 | 403)) {
        return error_report(
            AgentKind::Dsh,
            host_id,
            source,
            "DeepSeek Harness 账号登录凭证已过期，请在 DeepSeek Harness 重新登录后重试",
            Some(elapsed_ms),
        );
    }
    if matches!(summary_status, Some(429)) {
        return error_report(
            AgentKind::Dsh,
            host_id,
            source,
            "DeepSeek 平台限流（HTTP 429），请稍后再试",
            Some(elapsed_ms),
        );
    }
    if let Some(st) = summary_status {
        if !(200..300).contains(&st) {
            return error_report(
                AgentKind::Dsh,
                host_id,
                source,
                format!(
                    "查询 DeepSeek 账户余额失败（HTTP {st}）：{}",
                    preview_text(summary_body, 160)
                ),
                Some(elapsed_ms),
            );
        }
    }

    let Some(root) = extract_json_object(summary_body) else {
        return error_report(
            AgentKind::Dsh,
            host_id,
            source,
            format!(
                "解析 DeepSeek 账户余额 JSON 失败：{}",
                preview_text(summary_body, 160)
            ),
            Some(elapsed_ms),
        );
    };

    let biz_code = root
        .pointer("/data/biz_code")
        .and_then(Value::as_i64)
        .or_else(|| root.get("code").and_then(Value::as_i64))
        .unwrap_or(0);
    if biz_code != 0 {
        let msg = root
            .pointer("/data/biz_msg")
            .or_else(|| root.get("msg"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("DeepSeek 接口返回认证或业务异常");
        let friendly = if biz_code == 40003 {
            "DeepSeek Harness 账号登录凭证已过期（code=40003），请重新登录后重试".to_string()
        } else {
            format!("DeepSeek 查询失败（code={biz_code}）：{msg}")
        };
        return error_report(AgentKind::Dsh, host_id, source, friendly, Some(elapsed_ms));
    }

    let Some(biz_data) = root.pointer("/data/biz_data") else {
        return error_report(
            AgentKind::Dsh,
            host_id,
            source,
            "DeepSeek 余额响应缺少 data.biz_data 字段",
            Some(elapsed_ms),
        );
    };

    let current_biz = current_body
        .filter(|_| !matches!(current_status, Some(s) if !(200..300).contains(&s)))
        .and_then(extract_json_object)
        .filter(|v| {
            v.pointer("/data/biz_code")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                == 0
        })
        .and_then(|v| v.pointer("/data/biz_data").cloned());

    let pref_cur = current_biz
        .as_ref()
        .and_then(|v| v.get("currency"))
        .and_then(Value::as_str);
    let normal_arr = biz_data
        .get("normal_wallets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let bonus_arr = biz_data
        .get("bonus_wallets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let costs_arr = biz_data
        .get("total_costs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let currency = pick_primary_currency(
        pref_cur,
        normal_arr
            .iter()
            .chain(bonus_arr.iter())
            .chain(costs_arr.iter())
            .filter_map(|w| w.get("currency").and_then(Value::as_str)),
    )
    .unwrap_or_else(|| "CNY".to_string());

    let sum_for_currency = |arr: &[Value], field: &str| -> Option<f64> {
        let mut found = false;
        let mut sum = 0.0;
        for item in arr {
            let item_cur = item
                .get("currency")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_uppercase());
            if item_cur.as_deref() == Some(currency.as_str()) {
                if let Some(val) = parse_dsh_decimal(item.get(field)) {
                    sum += val;
                    found = true;
                }
            }
        }
        found.then_some(sum)
    };

    let normal_balance = sum_for_currency(normal_arr, "balance");
    let bonus_balance = sum_for_currency(bonus_arr, "balance");
    let total_cost = sum_for_currency(costs_arr, "amount");
    let total_balance = normal_balance.unwrap_or(0.0) + bonus_balance.unwrap_or(0.0);

    let email = current_biz
        .as_ref()
        .and_then(|v| v.get("email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mobile = current_biz
        .as_ref()
        .and_then(|v| v.get("mobile_number"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let account_label = match (email, mobile) {
        (Some(e), Some(m)) => Some(format!("{e} ({m})")),
        (Some(e), None) => Some(e),
        (None, Some(m)) => Some(m),
        (None, None) => None,
    };
    let is_api_banned = current_biz
        .as_ref()
        .and_then(|v| v.get("is_api_banned"))
        .and_then(Value::as_bool);

    let mut note_parts = vec!["DeepSeek 开放平台钱包".to_string()];
    if let Some(ref acct) = account_label {
        note_parts.push(acct.clone());
    }
    if let Some(nb) = normal_balance {
        note_parts.push(format!("充值 {}", fmt_currency_amt(&currency, nb)));
    }
    if let Some(bb) = bonus_balance {
        note_parts.push(format!("赠送 {}", fmt_currency_amt(&currency, bb)));
    }
    if let Some(tc) = total_cost {
        note_parts.push(format!("累计消费 {}", fmt_currency_amt(&currency, tc)));
    }

    AgentQuotaReport {
        agent: AgentKind::Dsh,
        host_id: host_id.to_string(),
        status: QuotaStatus::Ok,
        supported: true,
        source: source.to_string(),
        plan_note: Some(note_parts.join(" · ")),
        groups: Vec::new(),
        credits: Some(QuotaCredits {
            remaining: total_balance,
            unit: currency.clone(),
            label: Some("可用余额".to_string()),
        }),
        wallet: Some(DshWalletDetails {
            currency,
            total_balance,
            normal_balance,
            bonus_balance,
            total_cost,
            account_label,
            is_api_banned,
            is_available: Some(!is_api_banned.unwrap_or(false) && total_balance > 0.0),
        }),
        details: None,
        message: None,
        fetched_at_ms: Some(id::now_ms()),
        duration_ms: Some(elapsed_ms),
        cached: false,
    }
}

pub(crate) fn finalize_dsh_api_key_quota(
    body: &str,
    status: Option<u16>,
    host_id: &str,
    source: &str,
    elapsed_ms: u64,
) -> AgentQuotaReport {
    if matches!(status, Some(401 | 403)) {
        return error_report(
            AgentKind::Dsh,
            host_id,
            source,
            "DEEPSEEK_API_KEY 无效或已失效，请检查密钥后重试",
            Some(elapsed_ms),
        );
    }
    if let Some(st) = status {
        if !(200..300).contains(&st) {
            return error_report(
                AgentKind::Dsh,
                host_id,
                source,
                format!(
                    "查询 DeepSeek API 余额失败（HTTP {st}）：{}",
                    preview_text(body, 160)
                ),
                Some(elapsed_ms),
            );
        }
    }
    let Some(root) = extract_json_object(body) else {
        return error_report(
            AgentKind::Dsh,
            host_id,
            source,
            format!(
                "解析 DeepSeek API 余额 JSON 失败：{}",
                preview_text(body, 160)
            ),
            Some(elapsed_ms),
        );
    };
    let is_available = root.get("is_available").and_then(Value::as_bool);
    let infos = root
        .get("balance_infos")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let currency = pick_primary_currency(
        None,
        infos
            .iter()
            .filter_map(|w| w.get("currency").and_then(Value::as_str)),
    )
    .unwrap_or_else(|| "CNY".to_string());
    let picked = infos.iter().find(|w| {
        w.get("currency")
            .and_then(Value::as_str)
            .is_some_and(|c| c.trim().eq_ignore_ascii_case(&currency))
    });
    let total_balance = picked
        .and_then(|w| parse_dsh_decimal(w.get("total_balance")))
        .unwrap_or(0.0);
    let normal_balance = picked.and_then(|w| parse_dsh_decimal(w.get("topped_up_balance")));
    let bonus_balance = picked.and_then(|w| parse_dsh_decimal(w.get("granted_balance")));

    let mut note_parts = vec!["DeepSeek API Key 账户余额".to_string()];
    if let Some(nb) = normal_balance {
        note_parts.push(format!("充值 {}", fmt_currency_amt(&currency, nb)));
    }
    if let Some(bb) = bonus_balance {
        note_parts.push(format!("赠送 {}", fmt_currency_amt(&currency, bb)));
    }

    AgentQuotaReport {
        agent: AgentKind::Dsh,
        host_id: host_id.to_string(),
        status: QuotaStatus::Ok,
        supported: true,
        source: source.to_string(),
        plan_note: Some(note_parts.join(" · ")),
        groups: Vec::new(),
        credits: Some(QuotaCredits {
            remaining: total_balance,
            unit: currency.clone(),
            label: Some("可用余额".to_string()),
        }),
        wallet: Some(DshWalletDetails {
            currency,
            total_balance,
            normal_balance,
            bonus_balance,
            total_cost: None,
            account_label: Some("DEEPSEEK_API_KEY".to_string()),
            is_api_banned: None,
            is_available,
        }),
        details: None,
        message: None,
        fetched_at_ms: Some(id::now_ms()),
        duration_ms: Some(elapsed_ms),
        cached: false,
    }
}

pub(crate) async fn fetch_dsh_account_with_grant(
    grant: &DshAccountGrant,
    host_id: &str,
    source: &str,
    base_elapsed_ms: u64,
) -> AgentQuotaReport {
    let started = Instant::now();
    let client_platform = if cfg!(target_os = "macos") {
        "desktop-mac"
    } else if cfg!(target_os = "windows") {
        "desktop-win"
    } else {
        "desktop-linux"
    };
    let ua = format!("DeepSeekHarness/{DSH_APP_VERSION}");
    let headers = [
        ("x-dsh-auth-token", grant.token.as_str()),
        ("accept", "application/json"),
        ("x-client-platform", client_platform),
        ("x-client-bundle-id", ""),
        ("x-client-version", DSH_APP_VERSION),
        ("x-client-locale", "zh_CN"),
        ("x-client-timezone-offset", "-480"),
        ("user-agent", ua.as_str()),
    ];
    let summary_url = format!("{}/api/v0/users/get_user_summary", grant.issuer);
    let current_url = format!("{}/auth-api/v0/users/current", grant.issuer);
    let (summary_res, current_res) = tokio::join!(
        run_curl_get_json(&summary_url, &headers),
        run_curl_get_json(&current_url, &headers),
    );
    let elapsed_ms = base_elapsed_ms.saturating_add(started.elapsed().as_millis() as u64);
    match summary_res {
        Err(err) => error_report(AgentKind::Dsh, host_id, source, err, Some(elapsed_ms)),
        Ok(sum) => {
            let (cur_body, cur_status) = match &current_res {
                Ok(c) => (Some(c.body.as_str()), c.status),
                Err(_) => (None, None),
            };
            finalize_dsh_account_quota(
                &sum.body, sum.status, cur_body, cur_status, host_id, source, elapsed_ms,
            )
        }
    }
}

async fn fetch_local_dsh_quota(host_id: &str) -> AgentQuotaReport {
    let started = Instant::now();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let cred_path = home.map(|h| h.join(".dsh").join(".credentials.yaml"));
    let yaml_grant = cred_path
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|txt| parse_dsh_credentials_yaml(&txt));

    if let Some(grant) = yaml_grant {
        return fetch_dsh_account_with_grant(&grant, host_id, "dsh_account", 0).await;
    }

    if let Ok(api_key) = std::env::var("DEEPSEEK_API_KEY") {
        let trimmed = api_key.trim();
        if !trimmed.is_empty() {
            let auth = format!("Bearer {trimmed}");
            let headers = [
                ("authorization", auth.as_str()),
                ("accept", "application/json"),
            ];
            let res = run_curl_get_json("https://api.deepseek.com/user/balance", &headers).await;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            return match res {
                Err(err) => error_report(
                    AgentKind::Dsh,
                    host_id,
                    "dsh_api_key",
                    err,
                    Some(elapsed_ms),
                ),
                Ok(out) => finalize_dsh_api_key_quota(
                    &out.body,
                    out.status,
                    host_id,
                    "dsh_api_key",
                    elapsed_ms,
                ),
            };
        }
    }

    not_configured_report(
        AgentKind::Dsh,
        host_id,
        "dsh_account",
        "未检测到 DeepSeek Harness 账号凭证（~/.dsh/.credentials.yaml）或 DEEPSEEK_API_KEY；请先在 DeepSeek Harness 登录账号后重试。",
        Some(started.elapsed().as_millis() as u64),
    )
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

/// In-memory cache & singleflight coordinator for strictly on-demand quota queries.
pub struct QuotaManager {
    registry: QuotaRegistry,
    cache: Mutex<HashMap<(String, AgentKind), AgentQuotaReport>>,
    in_flight: InFlightQuotaMap,
}

impl Default for QuotaManager {
    fn default() -> Self {
        Self::new()
    }
}

impl QuotaManager {
    pub fn new() -> Self {
        Self {
            registry: QuotaRegistry::new(),
            cache: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashMap::new()),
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
            {
                let mut cache_entry = report.clone();
                cache_entry.cached = true;
                lock(&self.cache).insert(key.clone(), cache_entry);
            }
            let _ = tx.send(Some(report.clone()));
            return report;
        }
    }

    pub fn store_report(&self, host_id: &str, report: &AgentQuotaReport) {
        let key = (host_id.to_string(), report.agent);
        let mut cache_entry = report.clone();
        cache_entry.cached = true;
        lock(&self.cache).insert(key, cache_entry);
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
        assert_eq!(snap.agents.len(), 4);
        assert_eq!(snap.agents[0].agent, AgentKind::Agy);
        assert_eq!(snap.agents[0].status, QuotaStatus::Idle);
        assert!(snap.agents[0].supported);
        assert_eq!(snap.agents[1].agent, AgentKind::Claude);
        assert_eq!(snap.agents[1].status, QuotaStatus::NotImplemented);
        assert!(!snap.agents[1].supported);
        assert_eq!(snap.agents[2].agent, AgentKind::Codex);
        assert_eq!(snap.agents[2].status, QuotaStatus::Idle);
        assert!(snap.agents[2].supported);
        assert_eq!(snap.agents[3].agent, AgentKind::Dsh);
        assert_eq!(snap.agents[3].status, QuotaStatus::Idle);
        assert!(snap.agents[3].supported);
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
    async fn quota_manager_exposes_in_memory_host_map_without_disk_io() {
        let mgr = QuotaManager::new();
        let live = mgr
            .refresh_agent_with("local", AgentKind::Agy, || async {
                parse_agy_usage_json(SAMPLE_USAGE_JSON, "local", 1_796_123_456_000, 120).unwrap()
            })
            .await;
        assert_eq!(live.status, QuotaStatus::Ok);
        assert!(!live.cached);

        let map = mgr.cached_snapshots_by_host(["local", "mac-xiling"]);
        assert_eq!(map.len(), 2);

        let local_snap = map.get("local").expect("local snapshot");
        assert_eq!(local_snap.updated_ms, Some(1_796_123_456_000));
        assert_eq!(local_snap.agents[0].status, QuotaStatus::Ok);
        assert!(local_snap.agents[0].cached);
        assert_eq!(local_snap.agents[0].groups.len(), 2);

        let remote_snap = map.get("mac-xiling").expect("remote idle snapshot");
        assert_eq!(remote_snap.updated_ms, None);
        assert_eq!(remote_snap.agents[0].status, QuotaStatus::Idle);
    }

    #[test]
    fn parses_codex_app_server_account_rate_limits_credits_and_auth_states() {
        let live_ndjson = r#"{"id":1,"result":{"userAgent":"starfane-probe/0.174.0"}}
{"method":"remoteControl/status/changed","params":{"status":"disabled"}}
{"id":2,"result":{"account":{"type":"chatgpt","email":"dev@example.com","planType":"pro","workspaceName":null},"requiresOpenaiAuth":true}}
{"id":3,"result":{"ordinaryUsageAllowed":true,"rateLimits":{"limitId":"codex","limitName":null,"primary":{"usedPercent":12.5,"windowDurationMins":10080,"resetsAt":1797213203},"secondary":{"usedPercent":3.0,"windowDurationMins":300,"resetsAt":1797100000},"credits":{"hasCredits":true,"unlimited":false,"balance":"15718.8792845000"},"spendControlReached":false,"planType":"pro"},"rateLimitsByLimitId":{"codex":{"limitId":"codex","limitName":null,"primary":{"usedPercent":12.5,"windowDurationMins":10080,"resetsAt":1797213203},"secondary":{"usedPercent":3.0,"windowDurationMins":300,"resetsAt":1797100000},"credits":{"hasCredits":true,"unlimited":false,"balance":"15718.8792845000"},"planType":"pro"},"codex_other":{"limitId":"codex_other","limitName":"Spark Pool","normalModelSlug":"gpt-6.2-astra","primary":{"usedPercent":0,"windowDurationMins":300,"resetsAt":1797105000}}},"rateLimitResetCredits":{"availableCount":2,"credits":[{"id":"RateLimitResetCredit_abc","resetType":"codexRateLimits","status":"available","grantedAt":1794522353,"expiresAt":1797114353,"title":"Full reset","description":"One free reset."}]}}}
{"id":4,"result":{"summary":{"lifetimeTokens":37339392815,"peakDailyTokens":2155763670,"longestRunningTurnSec":37031,"currentStreakDays":4,"longestStreakDays":79}}}"#;

        let rep =
            finalize_codex_quota_output(live_ndjson, "", Some(0), "local", "codex_app_server", 850);
        assert_eq!(rep.agent, AgentKind::Codex);
        assert_eq!(rep.status, QuotaStatus::Ok);
        assert!(rep.supported);
        assert_eq!(rep.source, "codex_app_server");
        assert_eq!(rep.duration_ms, Some(850));
        let note = rep.plan_note.as_deref().unwrap();
        assert!(note.contains("ChatGPT Pro"), "{note}");
        assert!(note.contains("dev@example.com"), "{note}");
        assert!(note.contains("2 张"), "{note}");

        let det = rep.details.as_ref().expect("codex details parsed");
        assert_eq!(det.ordinary_usage_allowed, Some(true));
        let rc = det.reset_credits.as_ref().expect("reset credits parsed");
        assert_eq!(rc.available_count, 2);
        assert_eq!(rc.credits.len(), 1);
        assert_eq!(rc.credits[0].id, "RateLimitResetCredit_abc");
        assert_eq!(rc.credits[0].reset_type.as_deref(), Some("codexRateLimits"));
        assert_eq!(rc.credits[0].status, "available");
        assert_eq!(rc.credits[0].granted_at_ms, Some(1_794_522_353_000));
        assert_eq!(rc.credits[0].expires_at_ms, Some(1_797_114_353_000));
        assert_eq!(rc.credits[0].title.as_deref(), Some("Full reset"));
        let usage = det.account_usage.as_ref().expect("account usage parsed");
        assert_eq!(usage.lifetime_tokens, Some(37_339_392_815));
        assert_eq!(usage.longest_streak_days, Some(79));

        let cred = rep.credits.expect("credits parsed");
        assert!((cred.remaining - 15718.8792845).abs() < 1e-4);
        assert_eq!(cred.label.as_deref(), Some("Codex Credits"));

        assert_eq!(rep.groups.len(), 2);
        assert_eq!(rep.groups[0].name, "Codex Rate Limits");
        assert_eq!(rep.groups[0].buckets.len(), 2);
        assert_eq!(rep.groups[0].buckets[0].window, "weekly");
        assert_eq!(rep.groups[0].buckets[0].used_pct, Some(12.5));
        assert_eq!(rep.groups[0].buckets[0].remaining_pct, Some(87.5));
        assert_eq!(
            rep.groups[0].buckets[0].reset_at_ms,
            Some(1_797_213_203_000)
        );
        assert_eq!(rep.groups[0].buckets[1].window, "5h");
        assert_eq!(rep.groups[0].buckets[1].remaining_pct, Some(97.0));

        assert_eq!(rep.groups[1].name, "Spark Pool");
        assert_eq!(rep.groups[1].models, vec!["gpt-6.2-astra"]);

        // Unauthenticated response -> NotConfigured.
        let unauth = r#"{"id":2,"result":{"account":null,"requiresOpenaiAuth":false}}
{"id":3,"error":{"code":-32600,"message":"codex account authentication required to read rate limits"}}"#;
        let rep_unauth = finalize_codex_quota_output(
            unauth,
            "",
            Some(0),
            "mac-xiling",
            "ssh_codex_app_server",
            420,
        );
        assert_eq!(rep_unauth.status, QuotaStatus::NotConfigured);
        assert!(rep_unauth.message.unwrap().contains("codex login"));
    }

    #[test]
    fn parses_codex_reset_credit_consume_outcomes_and_refreshed_snapshot() {
        let reset_ndjson = r#"{"id":1,"result":{"userAgent":"starfane"}}
{"id":2,"result":{"outcome":"reset"}}
{"id":3,"result":{"account":{"type":"chatgpt","email":"dev@example.com","planType":"pro"},"requiresOpenaiAuth":true}}
{"id":4,"result":{"ordinaryUsageAllowed":true,"rateLimits":{"limitId":"codex","primary":{"usedPercent":0,"windowDurationMins":10080,"resetsAt":1797213203}},"rateLimitResetCredits":{"availableCount":1,"credits":[{"id":"RateLimitResetCredit_rem","resetType":"codexRateLimits","status":"available","grantedAt":1795672738,"expiresAt":1798264738,"title":"Full reset"}]}}}
{"id":5,"result":{"summary":{"lifetimeTokens":1000}}}"#;

        let ok = finalize_codex_reset_credit_output(
            reset_ndjson,
            "",
            Some(0),
            "local",
            "codex_app_server",
            Some("RateLimitResetCredit_used"),
            "00000000-0000-4000-8000-000000000001",
            410,
        )
        .unwrap();
        assert_eq!(ok.outcome, "reset");
        assert!(ok.consumed);
        assert_eq!(ok.credit_id.as_deref(), Some("RateLimitResetCredit_used"));
        let refreshed = ok.report.expect("refreshed report attached");
        assert_eq!(refreshed.groups[0].buckets[0].used_pct, Some(0.0));
        assert_eq!(
            refreshed
                .details
                .as_ref()
                .and_then(|d| d.reset_credits.as_ref())
                .map(|r| r.available_count),
            Some(1)
        );

        let nothing_ndjson = r#"{"id":2,"result":{"outcome":"nothingToReset"}}"#;
        let noop = finalize_codex_reset_credit_output(
            nothing_ndjson,
            "",
            Some(0),
            "local",
            "codex_app_server",
            None,
            "00000000-0000-4000-8000-000000000002",
            200,
        )
        .unwrap();
        assert_eq!(noop.outcome, "nothingToReset");
        assert!(!noop.consumed);
        assert!(noop.message.contains("未消耗重置券"));

        let err_ndjson = r#"{"id":2,"error":{"code":-32600,"message":"authentication required"}}"#;
        let err = finalize_codex_reset_credit_output(
            err_ndjson,
            "",
            Some(0),
            "local",
            "codex_app_server",
            None,
            "00000000-0000-4000-8000-000000000003",
            100,
        )
        .unwrap_err();
        assert!(err.message.contains("codex login"));
    }

    #[test]
    fn parses_dsh_credentials_yaml_and_wallet_balances() {
        let yaml = r#"version: 1
records:
  client-connection/browser-session:
    kind: grant
    payload:
      secret: abc
  deepseek-account-platform/default:
    kind: grant
    payload:
      version: 1
      token: tok_1234567890
      issuer: https://platform.deepseek.com
"#;
        let grant = parse_dsh_credentials_yaml(yaml).expect("grant parsed");
        assert_eq!(grant.issuer, "https://platform.deepseek.com");
        assert_eq!(grant.token, "tok_1234567890");

        let summary_json = r#"{"code":0,"msg":"","data":{"biz_code":0,"biz_msg":"","biz_data":{"normal_wallets":[{"currency":"CNY","balance":"48.6739"}],"bonus_wallets":[{"currency":"CNY","balance":"0.4151"}],"total_costs":[{"currency":"CNY","amount":"34.1282"}]}}}"#;
        let current_json = r#"{"code":0,"msg":"","data":{"biz_code":0,"biz_msg":"","biz_data":{"email":"175*****01@qq.com","mobile_number":"185******38","currency":"CNY","is_api_banned":false}}}"#;
        let rep = finalize_dsh_account_quota(
            summary_json,
            Some(200),
            Some(current_json),
            Some(200),
            "local",
            "dsh_account",
            180,
        );
        assert_eq!(rep.agent, AgentKind::Dsh);
        assert_eq!(rep.status, QuotaStatus::Ok);
        let cr = rep.credits.expect("credits");
        assert!((cr.remaining - 49.089).abs() < 1e-4);
        assert_eq!(cr.unit, "CNY");
        let w = rep.wallet.expect("wallet details");
        assert_eq!(
            w.account_label.as_deref(),
            Some("175*****01@qq.com (185******38)")
        );
        assert!((w.normal_balance.unwrap() - 48.6739).abs() < 1e-4);
        assert!((w.bonus_balance.unwrap() - 0.4151).abs() < 1e-4);
        assert!((w.total_cost.unwrap() - 34.1282).abs() < 1e-4);

        let expired = finalize_dsh_account_quota(
            r#"{"code":0,"data":{"biz_code":40003,"biz_msg":"unauthorized"}}"#,
            Some(200),
            None,
            None,
            "local",
            "dsh_account",
            90,
        );
        assert_eq!(expired.status, QuotaStatus::Error);
        assert!(expired.message.unwrap().contains("40003"));

        let api_rep = finalize_dsh_api_key_quota(
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"12.50","granted_balance":"2.50","topped_up_balance":"10.00"}]}"#,
            Some(200),
            "local",
            "dsh_api_key",
            110,
        );
        assert_eq!(api_rep.status, QuotaStatus::Ok);
        assert_eq!(api_rep.credits.as_ref().unwrap().unit, "USD");
        assert!((api_rep.credits.as_ref().unwrap().remaining - 12.50).abs() < 1e-6);
    }
}
