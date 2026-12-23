//! Multi-host Agent CLI version discovery and safe asynchronous upgrade manager
//! for `claude`, `codex`, `agy`, and `dsh` across Local, SSH, Peer (incl. Windows), and Bridge nodes.

use crate::core::{lock, Core};
use serde::{Deserialize, Serialize};
use starfane_proto::{
    id, AgentKind, ApiError, ErrorCode, HostId, HostKind, SessionId, SessionState,
};
use starfane_tmux::{shell_single_quote, REMOTE_SHELL_ENV_BOOTSTRAP};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const UPSTREAM_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const HOST_PROBE_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_secs(12);
const UPGRADE_EXEC_TIMEOUT: Duration = Duration::from_secs(240);
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_UPGRADE_JOBS: usize = 64;
const MAX_UPGRADE_LOG_BYTES: usize = 32 * 1024;
const DEFAULT_DSH_FEED_ARM64: &str =
    "https://download.deepseek.com/dsh-desk/feeds/mac-arm64/stable-mac.yml";
const DEFAULT_DSH_FEED_X64: &str =
    "https://download.deepseek.com/dsh-desk/feeds/mac-x64/stable-mac.yml";
const DSH_ALLOWED_DOWNLOAD_PREFIX: &str = "https://download.deepseek.com/";

pub(crate) const UPGRADEABLE_AGENTS: [AgentKind; 4] = [
    AgentKind::Claude,
    AgentKind::Codex,
    AgentKind::Agy,
    AgentKind::Dsh,
];

#[derive(Debug, Clone)]
pub(crate) struct AgentBinOverrides {
    pub claude: String,
    pub codex: String,
    pub agy: String,
    pub dsh: String,
}

impl Default for AgentBinOverrides {
    fn default() -> Self {
        Self {
            claude: "claude".to_string(),
            codex: "codex".to_string(),
            agy: "agy".to_string(),
            dsh: "dsh".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct AgentVersionEntry {
    pub agent: AgentKind,
    pub installed: bool,
    pub current_version: Option<String>,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub binary_path: Option<String>,
    pub resolved_path: Option<String>,
    /// One of `"native"`, `"npm"`, `"brew"`, `"app_bundle"`, `"unknown"`, `"not_installed"`.
    pub install_source: String,
    pub upgrade_command_preview: Option<String>,
    pub duplicate_install_warning: Option<String>,
    pub working_sessions: usize,
    pub idle_sessions: usize,
    pub can_upgrade: bool,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct HostAgentVersions {
    pub host_id: String,
    pub display_name: String,
    pub host_kind: String,
    pub platform: Option<String>,
    pub online: bool,
    pub error: Option<String>,
    pub probed_at_ms: u64,
    pub agents: Vec<AgentVersionEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct AgentVersionsInventory {
    pub checked_at_ms: u64,
    pub upstream_latest: HashMap<String, Option<String>>,
    pub hosts: Vec<HostAgentVersions>,
    pub jobs: Vec<AgentUpgradeJob>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentUpgradeRequest {
    #[serde(default = "default_local_host")]
    pub host_id: String,
    pub agent: AgentKind,
    #[serde(default)]
    pub force_while_working: bool,
    #[serde(default)]
    pub restart_idle_sessions: bool,
}

fn default_local_host() -> String {
    "local".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentUpgradeJob {
    pub job_id: String,
    pub host_id: String,
    pub agent: AgentKind,
    /// `"running"` | `"succeeded"` | `"failed"`
    pub status: String,
    pub from_version: Option<String>,
    pub to_version: Option<String>,
    pub command_summary: String,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub log_tail: String,
    pub error: Option<String>,
    pub model_catalog_refreshed: bool,
    pub post_hooks_ok: Option<bool>,
    pub post_hooks_summary: Option<String>,
    pub restarted_sessions: usize,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct UpstreamLatestVersions {
    pub claude: Option<String>,
    pub codex: Option<String>,
    pub agy: Option<String>,
    pub dsh_arm64: Option<DshReleaseFeed>,
    pub dsh_x64: Option<DshReleaseFeed>,
}

impl UpstreamLatestVersions {
    fn to_map(&self) -> HashMap<String, Option<String>> {
        let mut m = HashMap::new();
        m.insert("claude".to_string(), self.claude.clone());
        m.insert("codex".to_string(), self.codex.clone());
        m.insert("agy".to_string(), self.agy.clone());
        let dsh_ver = self
            .dsh_arm64
            .as_ref()
            .or(self.dsh_x64.as_ref())
            .map(|f| f.version.clone());
        m.insert("dsh".to_string(), dsh_ver);
        m
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DshReleaseFeed {
    pub version: String,
    pub url: String,
    pub sha512: String,
}

#[derive(Debug, Clone, Default)]
pub struct RawHostAgentProbe {
    pub platform: Option<String>,
    pub codex_local_latest: Option<String>,
    pub dsh_feed_url: Option<String>,
    pub entries: HashMap<AgentKind, RawAgentProbeEntry>,
}

#[derive(Debug, Clone, Default)]
pub struct RawAgentProbeEntry {
    pub binary_path: Option<String>,
    pub resolved_path: Option<String>,
    pub version: Option<String>,
    pub shadow_paths: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ActiveUpgradeLock {
    pub job_id: String,
    pub block_working: bool,
}

#[derive(Debug, Default)]
pub(crate) struct AgentUpgradeState {
    pub upstream_cache: Option<(Instant, UpstreamLatestVersions)>,
    pub host_cache: HashMap<String, (Instant, RawHostAgentProbe, u64)>,
    pub jobs: HashMap<String, AgentUpgradeJob>,
    pub job_order: Vec<String>,
    pub running_keys: HashMap<(String, AgentKind), ActiveUpgradeLock>,
}

impl AgentUpgradeState {
    fn insert_job(&mut self, job: AgentUpgradeJob) {
        let id = job.job_id.clone();
        self.jobs.insert(id.clone(), job);
        self.job_order.push(id);
        while self.job_order.len() > MAX_UPGRADE_JOBS {
            if let Some(pos) = self
                .job_order
                .iter()
                .position(|jid| self.jobs.get(jid).is_none_or(|j| j.status != "running"))
            {
                let old_id = self.job_order.remove(pos);
                self.jobs.remove(&old_id);
            } else {
                break;
            }
        }
    }

    fn list_jobs_newest_first(&self) -> Vec<AgentUpgradeJob> {
        self.job_order
            .iter()
            .rev()
            .filter_map(|jid| self.jobs.get(jid).cloned())
            .take(20)
            .collect()
    }

    /// Release `key` ONLY if it is still owned by `job_id`, preventing a completed or dropped
    /// guard from ever removing a subsequent job's lock.
    pub(crate) fn release_lock_if_owned(
        &mut self,
        key: &(String, AgentKind),
        job_id: &str,
    ) -> bool {
        if self
            .running_keys
            .get(key)
            .is_some_and(|active| active.job_id == job_id)
        {
            self.running_keys.remove(key);
            true
        } else {
            false
        }
    }
}

struct RunningKeyGuard {
    core: Core,
    key: (String, AgentKind),
    job_id: String,
    completed: bool,
}

impl RunningKeyGuard {
    fn mark_completed(&mut self) {
        self.completed = true;
    }
}

impl Drop for RunningKeyGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut guard = lock(&self.core.inner.agent_upgrades);
        guard.release_lock_if_owned(&self.key, &self.job_id);
        if let Some(j) = guard.jobs.get_mut(&self.job_id) {
            if j.status == "running" {
                j.status = "failed".to_string();
                j.finished_at_ms = Some(id::now_ms());
                j.error = Some("upgrade task aborted unexpectedly".to_string());
            }
        }
    }
}

/// Strictly compare two version strings (e.g. `2.1.289` vs `2.1.299`, `0.3.0-rc.2` vs `0.3.0`).
/// Returns `true` iff `latest` is strictly newer than `current`.
pub(crate) fn is_newer_version(current: &str, latest: &str) -> bool {
    let Some(cur) = parse_semver_tuple(current) else {
        return false;
    };
    let Some(lat) = parse_semver_tuple(latest) else {
        return false;
    };
    compare_semver_tuples(&cur, &lat).is_lt()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemverTuple {
    nums: Vec<u64>,
    pre: Option<Vec<PreIdent>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreIdent {
    Num(u64),
    Str(String),
}

fn parse_semver_tuple(raw: &str) -> Option<SemverTuple> {
    let cleaned = extract_semver_token(raw)?;
    let no_build = cleaned.split('+').next().unwrap_or(&cleaned);
    let (core, pre_raw) = match no_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (no_build, None),
    };
    let mut nums = Vec::new();
    for part in core.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        nums.push(part.parse::<u64>().ok()?);
    }
    if nums.is_empty() {
        return None;
    }
    while nums.len() < 3 {
        nums.push(0);
    }
    let pre = pre_raw.map(|p| {
        p.split('.')
            .map(|seg| {
                if !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()) {
                    PreIdent::Num(seg.parse::<u64>().unwrap_or(0))
                } else {
                    PreIdent::Str(seg.to_ascii_lowercase())
                }
            })
            .collect()
    });
    Some(SemverTuple { nums, pre })
}

fn compare_semver_tuples(a: &SemverTuple, b: &SemverTuple) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let max_len = a.nums.len().max(b.nums.len());
    for i in 0..max_len {
        let av = a.nums.get(i).copied().unwrap_or(0);
        let bv = b.nums.get(i).copied().unwrap_or(0);
        match av.cmp(&bv) {
            Ordering::Equal => {}
            ord => return ord,
        }
    }
    match (&a.pre, &b.pre) {
        (None, None) => Ordering::Equal,
        (Some(_), None) => Ordering::Less, // prerelease < stable release
        (None, Some(_)) => Ordering::Greater,
        (Some(ap), Some(bp)) => {
            for (ai, bi) in ap.iter().zip(bp.iter()) {
                let ord = match (ai, bi) {
                    (PreIdent::Num(x), PreIdent::Num(y)) => x.cmp(y),
                    (PreIdent::Num(_), PreIdent::Str(_)) => Ordering::Less,
                    (PreIdent::Str(_), PreIdent::Num(_)) => Ordering::Greater,
                    (PreIdent::Str(x), PreIdent::Str(y)) => x.cmp(y),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            ap.len().cmp(&bp.len())
        }
    }
}

/// Extract the first version-like token (`v?X.Y(.Z)?(-pre)?`) from CLI `--version` output.
pub(crate) fn extract_semver_token(raw: &str) -> Option<String> {
    for tok in raw.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ',' | ';' | '"')) {
        let trimmed = tok.trim().trim_start_matches(['v', 'V']);
        if trimmed.is_empty() {
            continue;
        }
        let core = trimmed.split(['-', '+']).next().unwrap_or("");
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() >= 2
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'))
        {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn is_windows_platform(platform: Option<&str>) -> bool {
    platform
        .map(|p| p.to_ascii_lowercase().starts_with("windows"))
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MacArch {
    Arm64,
    X64,
}

fn detect_macos_arch(platform: Option<&str>) -> Option<MacArch> {
    let p = platform?.to_ascii_lowercase();
    if !p.starts_with("darwin-") {
        return None;
    }
    if p.contains("arm64") || p.contains("aarch64") {
        Some(MacArch::Arm64)
    } else if p.contains("x86_64") || p.contains("amd64") || p.contains("x64") {
        Some(MacArch::X64)
    } else {
        None
    }
}

/// Strictly select the DSH macOS feed matching `platform`'s exact CPU architecture.
/// Never falls back across architectures (`arm64` <-> `x86_64`) and returns `None` on non-macOS.
pub(crate) fn select_dsh_feed_for_platform<'a>(
    platform: Option<&str>,
    upstream: &'a UpstreamLatestVersions,
) -> Option<&'a DshReleaseFeed> {
    match detect_macos_arch(platform)? {
        MacArch::Arm64 => upstream.dsh_arm64.as_ref(),
        MacArch::X64 => upstream.dsh_x64.as_ref(),
    }
}

/// Extract the verified `.../DeepSeek Harness.app` bundle path from a resolved or binary path.
pub(crate) fn extract_dsh_app_bundle_path(
    binary_path: Option<&str>,
    resolved_path: Option<&str>,
) -> Option<String> {
    for cand in [resolved_path, binary_path].into_iter().flatten() {
        let trimmed = cand.trim();
        if !is_safe_exec_path(trimmed) || !trimmed.starts_with('/') {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        let needle = "deepseek harness.app/contents/";
        if let Some(idx) = lower.find(needle) {
            let end = idx + "deepseek harness.app".len();
            let app_path = &trimmed[..end];
            if app_path.ends_with("/DeepSeek Harness.app")
                && !app_path.split('/').any(|seg| seg == "..")
            {
                return Some(app_path.to_string());
            }
        }
    }
    None
}

pub(crate) fn detect_install_source(
    agent: AgentKind,
    binary_path: Option<&str>,
    resolved_path: Option<&str>,
) -> String {
    let Some(p) = resolved_path
        .or(binary_path)
        .filter(|s| !s.trim().is_empty())
    else {
        return "not_installed".to_string();
    };
    let lower = p.to_ascii_lowercase();
    let bin_lower = binary_path.unwrap_or("").to_ascii_lowercase();
    if agent == AgentKind::Dsh && extract_dsh_app_bundle_path(binary_path, resolved_path).is_some()
    {
        return "app_bundle".to_string();
    }
    if lower.contains(".codex/packages/") || lower.contains(".codex\\packages\\") {
        return "native".to_string();
    }
    if lower.contains("/cellar/") || lower.contains("/caskroom/") || lower.contains("/homebrew/") {
        if lower.contains("node_modules") {
            return "npm".to_string();
        }
        return "brew".to_string();
    }
    if lower.contains("node_modules/@openai/codex")
        || lower.contains("node_modules\\@openai\\codex")
        || lower.contains("node_modules/@anthropic-ai/claude-code")
        || lower.contains("node_modules\\@anthropic-ai\\claude-code")
        || lower.contains("node_modules/@deepseek-ai/dsh")
        || lower.contains("node_modules\\@deepseek-ai\\dsh")
        || lower.contains("node_modules/")
        || lower.contains("node_modules\\")
    {
        return "npm".to_string();
    }
    // Windows npm global shims (e.g. `C:\Users\<u\>\AppData\Roaming\npm\codex.ps1` or `.cmd`).
    let is_win_npm_shim = |s: &str| {
        (s.contains("\\appdata\\roaming\\npm\\")
            || s.contains("/appdata/roaming/npm/")
            || s.contains("\\npm\\"))
            && (s.ends_with(".cmd")
                || s.ends_with(".ps1")
                || s.ends_with("\\claude")
                || s.ends_with("\\codex")
                || s.ends_with("\\dsh"))
    };
    if is_win_npm_shim(&lower) || is_win_npm_shim(&bin_lower) {
        return "npm".to_string();
    }
    match agent {
        AgentKind::Claude | AgentKind::Codex | AgentKind::Agy | AgentKind::Dsh => {
            "native".to_string()
        }
        AgentKind::Shell => "unknown".to_string(),
    }
}

pub(crate) fn parse_dsh_stable_yml(yml: &str) -> Option<DshReleaseFeed> {
    let mut version: Option<String> = None;
    let mut url: Option<String> = None;
    let mut sha512: Option<String> = None;
    let mut pending_field: Option<&'static str> = None;

    for raw_line in yml.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(field) = pending_field.take() {
            let val = trimmed.trim_matches(|c| c == '\'' || c == '"');
            match field {
                "url" if url.is_none() && is_safe_dsh_download_url(val) => {
                    url = Some(val.to_string());
                }
                "sha512" if sha512.is_none() && is_valid_sha512_base64(val) => {
                    sha512 = Some(val.to_string());
                }
                _ => {}
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("version:") {
            let v = rest.trim().trim_matches(|c| c == '\'' || c == '"');
            if let Some(sv) = extract_semver_token(v) {
                version = Some(sv);
            }
        } else if let Some(rest) = trimmed
            .strip_prefix("- url:")
            .or_else(|| trimmed.strip_prefix("url:"))
        {
            let v = rest.trim().trim_matches(|c| c == '\'' || c == '"');
            if v == ">-" || v == ">" || v == "|" || v == "|-" || v.is_empty() {
                pending_field = Some("url");
            } else if url.is_none() && is_safe_dsh_download_url(v) {
                url = Some(v.to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("sha512:") {
            let v = rest.trim().trim_matches(|c| c == '\'' || c == '"');
            if v == ">-" || v == ">" || v == "|" || v == "|-" || v.is_empty() {
                pending_field = Some("sha512");
            } else if sha512.is_none() && is_valid_sha512_base64(v) {
                sha512 = Some(v.to_string());
            }
        }
    }

    Some(DshReleaseFeed {
        version: version?,
        url: url?,
        sha512: sha512?,
    })
}

pub(crate) fn is_safe_dsh_download_url(url: &str) -> bool {
    url.starts_with(DSH_ALLOWED_DOWNLOAD_PREFIX)
        && url.ends_with(".zip")
        && url.len() <= 512
        && !url.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b'\'' | b'"' | b'`' | b'$' | b'\\')
        })
}

pub(crate) fn is_valid_sha512_base64(s: &str) -> bool {
    s.len() == 88
        && s.ends_with("==")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

fn is_safe_exec_path(p: &str) -> bool {
    !p.is_empty() && p.len() <= 1024 && !p.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
}

/// Fast single-RTT POSIX shell probe for all 4 agents (honors configured binary overrides and
/// enforces a strict per-binary 4s timeout even on macOS without GNU `timeout`).
pub(crate) fn build_agent_probe_script(overrides: &AgentBinOverrides) -> String {
    let claude_q = shell_single_quote(overrides.claude.trim());
    let codex_q = shell_single_quote(overrides.codex.trim());
    let agy_q = shell_single_quote(overrides.agy.trim());
    let dsh_q = shell_single_quote(overrides.dsh.trim());
    format!(
        r##"{bootstrap}
if [ -d "$HOME/.nvm/versions/node" ]; then
  _nvm_dir=$(ls -1 "$HOME/.nvm/versions/node" 2>/dev/null | sort -V 2>/dev/null | tail -n 1 || ls -1 "$HOME/.nvm/versions/node" 2>/dev/null | tail -n 1)
  if [ -n "$_nvm_dir" ] && [ -d "$HOME/.nvm/versions/node/$_nvm_dir/bin" ]; then
    PATH="$PATH:$HOME/.nvm/versions/node/$_nvm_dir/bin"
  fi
fi
export PATH

sf_realpath() {{
  _t="$1"
  if command -v python3 >/dev/null 2>&1; then
    python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$_t" 2>/dev/null && return 0
  fi
  if command -v readlink >/dev/null 2>&1; then
    readlink -f "$_t" 2>/dev/null && return 0
  fi
  printf '%s\n' "$_t"
}}

sf_ver() {{
  _b="$1"
  if command -v timeout >/dev/null 2>&1; then
    timeout 4 "$_b" --version 2>&1 | head -n 1 || true
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import subprocess,sys
try:
  p = subprocess.run([sys.argv[1], "--version"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=4)
  out = p.stdout.decode("utf-8", "replace").splitlines()
  if out: print(out[0])
except Exception:
  pass' "$_b" 2>/dev/null || true
  elif command -v perl >/dev/null 2>&1; then
    perl -e 'alarm 4; exec @ARGV' "$_b" --version 2>&1 | head -n 1 || true
  else
    "$_b" --version 2>&1 | head -n 1 || true
  fi
}}

sf_resolve_bin() {{
  _ag="$1"
  _cfg="$2"
  [ -z "$_cfg" ] && _cfg="$_ag"
  case "$_cfg" in
    "~/"*) _cfg="$HOME/${{_cfg#~/}}" ;;
  esac
  case "$_cfg" in
    */*)
      [ -x "$_cfg" ] && printf '%s\n' "$_cfg"
      ;;
    *)
      _found=$(command -v "$_cfg" 2>/dev/null || true)
      if [ -n "$_found" ]; then
        printf '%s\n' "$_found"
      elif [ "$_ag" = "dsh" ] && [ "$_cfg" = "dsh" ] && [ -x "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh" ]; then
        printf '%s\n' "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh"
      fi
      ;;
  esac
}}

_os=$(uname -s 2>/dev/null | tr '[:upper:]' '[:lower:]' || printf 'unknown')
_arch=$(uname -m 2>/dev/null || printf 'unknown')
printf 'PLATFORM\t%s-%s\n' "$_os" "$_arch"

if [ -f "$HOME/.codex/version.json" ]; then
  _cl=$(sed -n 's/.*"latest_version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$HOME/.codex/version.json" 2>/dev/null | head -n 1)
  [ -n "$_cl" ] && printf 'CODEX_LATEST\t%s\n' "$_cl"
fi

_dsh_feed_emitted=0
sf_probe_one() {{
  _ag="$1"
  _cfg="$2"
  _bin=$(sf_resolve_bin "$_ag" "$_cfg")
  if [ -n "$_bin" ]; then
    _real=$(sf_realpath "$_bin")
    _v=$(sf_ver "$_bin" | tr '\t\r\n' '   ')
    printf 'AGENT\t%s\t%s\t%s\t%s\n' "$_ag" "$_bin" "$_real" "$_v"
    if [ "$_ag" = "dsh" ] && [ "$_dsh_feed_emitted" = "0" ]; then
      case "$_real" in
        *"/DeepSeek Harness.app/Contents/"*)
          _app_res="${{_real%%/Contents/*}}/Contents/Resources/app-update.yml"
          if [ -f "$_app_res" ]; then
            _du=$(sed -n 's/^url:[[:space:]]*//p' "$_app_res" 2>/dev/null | head -n 1 | tr -d "'\"" )
            _dc=$(sed -n 's/^channel:[[:space:]]*//p' "$_app_res" 2>/dev/null | head -n 1 | tr -d "'\"" )
            [ -n "$_du" ] && printf 'DSH_FEED\t%s%s-mac.yml\n' "${{_du%/}}/" "${{_dc:-stable}}" && _dsh_feed_emitted=1
          fi
          ;;
      esac
    fi
    _olds="$IFS"; IFS=':'
    for _d in $PATH; do
      [ -n "$_d" ] && [ -x "$_d/$_ag" ] || continue
      _cand="$_d/$_ag"
      [ "$_cand" = "$_bin" ] && continue
      _cr=$(sf_realpath "$_cand")
      [ "$_cr" = "$_real" ] && continue
      printf 'SHADOW\t%s\t%s\n' "$_ag" "$_cand"
    done
    IFS="$_olds"
  else
    printf 'AGENT\t%s\t\t\t\n' "$_ag"
  fi
}}

sf_probe_one claude {claude_q}
sf_probe_one codex {codex_q}
sf_probe_one agy {agy_q}
sf_probe_one dsh {dsh_q}

if [ "$_dsh_feed_emitted" = "0" ] && [ -f "/Applications/DeepSeek Harness.app/Contents/Resources/app-update.yml" ]; then
  _du=$(sed -n 's/^url:[[:space:]]*//p' "/Applications/DeepSeek Harness.app/Contents/Resources/app-update.yml" 2>/dev/null | head -n 1 | tr -d "'\"" )
  _dc=$(sed -n 's/^channel:[[:space:]]*//p' "/Applications/DeepSeek Harness.app/Contents/Resources/app-update.yml" 2>/dev/null | head -n 1 | tr -d "'\"" )
  [ -n "$_du" ] && printf 'DSH_FEED\t%s%s-mac.yml\n' "${{_du%/}}/" "${{_dc:-stable}}"
fi
"##,
        bootstrap = REMOTE_SHELL_ENV_BOOTSTRAP
    )
}

pub(crate) fn parse_agent_probe_output(stdout: &str) -> RawHostAgentProbe {
    let mut out = RawHostAgentProbe::default();
    for line in stdout.lines() {
        let mut parts = line.split('\t');
        let Some(tag) = parts.next() else {
            continue;
        };
        match tag {
            "PLATFORM" => {
                if let Some(p) = parts.next().map(str::trim).filter(|s| !s.is_empty()) {
                    out.platform = Some(p.to_string());
                }
            }
            "CODEX_LATEST" => {
                if let Some(v) = parts.next().and_then(extract_semver_token) {
                    out.codex_local_latest = Some(v);
                }
            }
            "DSH_FEED" => {
                if let Some(u) = parts.next().map(str::trim).filter(|s| !s.is_empty()) {
                    out.dsh_feed_url = Some(u.to_string());
                }
            }
            "AGENT" => {
                let Some(ag_str) = parts.next() else {
                    continue;
                };
                let Some(agent) = AgentKind::parse(ag_str) else {
                    continue;
                };
                let bin = parts
                    .next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let real = parts
                    .next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let ver = parts.next().and_then(extract_semver_token);
                let entry = out.entries.entry(agent).or_default();
                entry.binary_path = bin;
                entry.resolved_path = real;
                entry.version = ver;
            }
            "SHADOW" => {
                let Some(ag_str) = parts.next() else {
                    continue;
                };
                let Some(agent) = AgentKind::parse(ag_str) else {
                    continue;
                };
                if let Some(sp) = parts.next().map(str::trim).filter(|s| !s.is_empty()) {
                    let entry = out.entries.entry(agent).or_default();
                    if !entry.shadow_paths.iter().any(|x| x == sp) {
                        entry.shadow_paths.push(sp.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

pub(crate) fn preview_upgrade_command(
    agent: AgentKind,
    install_source: &str,
    binary_path: Option<&str>,
    resolved_path: Option<&str>,
    platform: Option<&str>,
) -> Option<String> {
    if install_source == "not_installed" {
        return None;
    }
    let is_win = is_windows_platform(platform);
    match (agent, install_source) {
        (AgentKind::Claude, "npm") => {
            Some("npm install -g @anthropic-ai/claude-code@latest".into())
        }
        (AgentKind::Claude, "brew") if !is_win => Some("brew upgrade claude-code".into()),
        (AgentKind::Claude, _) => Some("claude update".into()),
        (AgentKind::Codex, "npm") => Some("npm install -g @openai/codex@latest".into()),
        (AgentKind::Codex, "brew") if !is_win => Some("brew upgrade --cask codex".into()),
        (AgentKind::Codex, _) => Some("codex update".into()),
        (AgentKind::Agy, _) => Some("agy update".into()),
        (AgentKind::Dsh, "app_bundle") if !is_win => {
            let app = extract_dsh_app_bundle_path(binary_path, resolved_path)?;
            Some(format!("stable-mac.yml -> SHA-512 + codesign -> {app}"))
        }
        (AgentKind::Dsh, "npm") => Some("npm install -g @deepseek-ai/dsh@latest".into()),
        (AgentKind::Dsh, _) => None,
        (AgentKind::Shell, _) => None,
    }
}

/// Build a safe POSIX shell upgrade script for `(agent, install_source, binary_path, resolved_path)`.
/// Includes a remote single-writer lock dir so disconnected SSH upgrades cannot overlap.
/// Returns `(script, command_summary)`.
pub(crate) fn build_agent_upgrade_script(
    agent: AgentKind,
    install_source: &str,
    binary_path: Option<&str>,
    resolved_path: Option<&str>,
    platform: Option<&str>,
    dsh_feed: Option<&DshReleaseFeed>,
) -> Result<(String, String), ApiError> {
    if install_source == "not_installed" {
        return Err(ApiError::bad_request(format!(
            "{} is not installed on target host",
            agent.as_str()
        )));
    }
    let bin = binary_path
        .filter(|s| is_safe_exec_path(s))
        .ok_or_else(|| ApiError::bad_request("missing or invalid agent binary path"))?;
    let bin_q = shell_single_quote(bin);
    let ag_lock_name = agent.as_str();

    // Safe proxy inheritance + remote per-agent atomic lock dir (prevents overlapping writes even
    // if an SSH control session drops mid-upgrade).
    let proxy_prelude = format!(
        r##"{bootstrap}
if [ -d "$HOME/.nvm/versions/node" ]; then
  _nvm_dir=$(ls -1 "$HOME/.nvm/versions/node" 2>/dev/null | sort -V 2>/dev/null | tail -n 1 || ls -1 "$HOME/.nvm/versions/node" 2>/dev/null | tail -n 1)
  if [ -n "$_nvm_dir" ] && [ -d "$HOME/.nvm/versions/node/$_nvm_dir/bin" ]; then
    PATH="$PATH:$HOME/.nvm/versions/node/$_nvm_dir/bin"
  fi
fi
export PATH
if [ -z "${{HTTPS_PROXY:-}}${{https_proxy:-}}${{ALL_PROXY:-}}${{all_proxy:-}}" ]; then
  for _rc in "$HOME/.zprofile" "$HOME/.profile" "$HOME/.bashrc" "$HOME/.zshrc"; do
    [ -r "$_rc" ] || continue
    while IFS= read -r _pl; do
      _rest=$(printf '%s' "$_pl" | sed -E 's/^[[:space:]]*export[[:space:]]+//; s/[[:space:]]+#.*$//')
      set -f
      for _tok in $_rest; do
        case "$_tok" in
          *=*)
            _k=${{_tok%%=*}}
            _v=$(printf '%s' "${{_tok#*=}}" | tr -d "'\"" )
            case "$_k" in
              HTTP_PROXY|HTTPS_PROXY|ALL_PROXY|NO_PROXY|http_proxy|https_proxy|all_proxy|no_proxy)
                case "$_v" in
                  ""|*'$'*|*'`'*|*';'*|*'&'*|*'|'*|*'<'*|*'>'*) ;;
                  *) export "$_k=$_v" ;;
                esac
                ;;
            esac
            ;;
        esac
      done
      set +f
    done <<__SF_RC_EOF__
$(grep -E '^[[:space:]]*export[[:space:]]+[^#]*(HTTP_PROXY|HTTPS_PROXY|ALL_PROXY|NO_PROXY|http_proxy|https_proxy|all_proxy|no_proxy)=' "$_rc" 2>/dev/null | head -n 10 || true)
__SF_RC_EOF__
  done
fi
_SF_LOCK_DIR="$HOME/.cache/starfane/upgrade-{ag_lock_name}.lock"
mkdir -p "$HOME/.cache/starfane"
if ! mkdir "$_SF_LOCK_DIR" 2>/dev/null; then
  _old_pid=$(cat "$_SF_LOCK_DIR/pid" 2>/dev/null || true)
  if [ -n "$_old_pid" ] && kill -0 "$_old_pid" 2>/dev/null; then
    echo "error: another upgrade for {ag_lock_name} is still running on this host (pid $_old_pid)" >&2
    exit 1
  fi
  rm -rf "$_SF_LOCK_DIR"
  if ! mkdir "$_SF_LOCK_DIR" 2>/dev/null; then
    echo "error: failed to acquire upgrade lock for {ag_lock_name}" >&2
    exit 1
  fi
fi
printf '%s\n' "$$" > "$_SF_LOCK_DIR/pid"
sf_release_lock() {{
  if [ -f "$_SF_LOCK_DIR/pid" ] && [ "$(cat "$_SF_LOCK_DIR/pid" 2>/dev/null || true)" = "$$" ]; then
    rm -rf "$_SF_LOCK_DIR"
  fi
}}
trap sf_release_lock EXIT
"##,
        bootstrap = REMOTE_SHELL_ENV_BOOTSTRAP
    );

    let sibling_npm_snippet = |bin_dir_q: &str, pkg: &str| -> String {
        format!(
            r##"{proxy_prelude}
set -e
_bin_dir={bin_dir_q}
PATH="$_bin_dir:$PATH"
export PATH
if [ -x "$_bin_dir/npm" ]; then
  _npm="$_bin_dir/npm"
else
  _npm=$(command -v npm 2>/dev/null || true)
fi
if [ -z "$_npm" ]; then
  echo "error: npm not found in PATH" >&2
  exit 127
fi
echo "==> Running: $_npm install -g {pkg}"
"$_npm" install -g {pkg}
"##
        )
    };

    let bin_dir = Path::new(bin)
        .parent()
        .and_then(|p| p.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("/usr/local/bin");
    let bin_dir_q = shell_single_quote(bin_dir);

    match (agent, install_source) {
        (AgentKind::Claude, "npm") => {
            let pkg = "@anthropic-ai/claude-code@latest";
            Ok((
                sibling_npm_snippet(&bin_dir_q, pkg),
                format!("npm install -g {pkg}"),
            ))
        }
        (AgentKind::Claude, "brew") => {
            let is_cask = resolved_path
                .map(|p| p.to_ascii_lowercase().contains("/caskroom/"))
                .unwrap_or(false);
            let cmd = if is_cask {
                "brew upgrade --cask claude-code"
            } else {
                "brew upgrade claude-code"
            };
            Ok((
                format!("{proxy_prelude}\nset -e\necho '==> Running: {cmd}'\n{cmd}\n"),
                cmd.to_string(),
            ))
        }
        (AgentKind::Claude, _) => Ok((
            format!("{proxy_prelude}\nset -e\nprintf '==> Running: %s update\\n' {bin_q}\n{bin_q} update\n"),
            "claude update".to_string(),
        )),
        (AgentKind::Codex, "npm") => {
            let pkg = "@openai/codex@latest";
            Ok((
                sibling_npm_snippet(&bin_dir_q, pkg),
                format!("npm install -g {pkg}"),
            ))
        }
        (AgentKind::Codex, "brew") => {
            let cmd = "brew upgrade --cask codex";
            Ok((
                format!("{proxy_prelude}\nset -e\necho '==> Running: {cmd}'\n{cmd}\n"),
                cmd.to_string(),
            ))
        }
        (AgentKind::Codex, _) => Ok((
            format!("{proxy_prelude}\nset -e\nprintf '==> Running: %s update\\n' {bin_q}\n{bin_q} update\n"),
            "codex update".to_string(),
        )),
        (AgentKind::Agy, _) => Ok((
            format!("{proxy_prelude}\nset -e\nprintf '==> Running: %s update\\n' {bin_q}\n{bin_q} update\n"),
            "agy update".to_string(),
        )),
        (AgentKind::Dsh, "app_bundle") => {
            let mac_arch = detect_macos_arch(platform).ok_or_else(|| {
                ApiError::bad_request(
                    "DSH app_bundle upgrade is only supported on macOS (arm64 / x86_64)",
                )
            })?;
            let expect_arch = match mac_arch {
                MacArch::Arm64 => "arm64",
                MacArch::X64 => "x86_64",
            };
            let app_path = extract_dsh_app_bundle_path(binary_path, resolved_path).ok_or_else(
                || {
                    ApiError::bad_request(
                        "cannot resolve DeepSeek Harness.app bundle path from target dsh binary",
                    )
                },
            )?;
            let feed = dsh_feed.ok_or_else(|| {
                ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "failed to fetch DeepSeek Harness release feed matching macOS {expect_arch}"
                    ),
                )
            })?;
            if !is_safe_dsh_download_url(&feed.url) {
                return Err(ApiError::bad_request(format!(
                    "rejected untrusted DSH download URL: {}",
                    feed.url
                )));
            }
            if !is_valid_sha512_base64(&feed.sha512) {
                return Err(ApiError::bad_request("invalid SHA-512 checksum in DSH feed"));
            }
            let app_q = shell_single_quote(&app_path);
            let url_q = shell_single_quote(&feed.url);
            let sha_q = shell_single_quote(&feed.sha512);
            let ver_q = shell_single_quote(&feed.version);
            let arch_q = shell_single_quote(expect_arch);
            let script = format!(
                r##"{proxy_prelude}
set -eu
APP_PATH={app_q}
APP_PARENT=$(dirname "$APP_PATH")
DSH_BIN="$APP_PATH/Contents/Resources/runtime/cli/bin/dsh"
TARGET_VER={ver_q}
DL_URL={url_q}
EXPECT_SHA512={sha_q}
EXPECT_ARCH={arch_q}

HOST_ARCH=$(uname -m 2>/dev/null || printf 'unknown')
if [ "$HOST_ARCH" != "$EXPECT_ARCH" ]; then
  echo "error: host arch ($HOST_ARCH) does not match expected DSH feed arch ($EXPECT_ARCH)" >&2
  exit 1
fi

if [ ! -w "$APP_PARENT" ]; then
  echo "error: $APP_PARENT is not writable by current user" >&2
  exit 1
fi

DL_DIR=$(mktemp -d "$HOME/.cache/starfane/dsh-dl.XXXXXX")
# Stage extraction in the SAME directory/volume as APP_PATH for atomic kernel RENAME_SWAP.
STAGE_DIR=$(mktemp -d "$APP_PARENT/.DeepSeek Harness.app.starfane-stage.XXXXXX")
BAK_PATH="$APP_PARENT/.DeepSeek Harness.app.starfane-bak.$$"
PRESERVE_STAGE=0
cleanup() {{
  rm -rf "$DL_DIR"
  if [ "$PRESERVE_STAGE" = "0" ]; then
    rm -rf "$STAGE_DIR"
  fi
  sf_release_lock
}}
trap cleanup EXIT

ZIP_FILE="$DL_DIR/dsh.zip"
echo "==> Downloading $DL_URL ..."
curl -fSL --retry 2 --connect-timeout 15 --max-time 180 -o "$ZIP_FILE" "$DL_URL"

echo "==> Verifying SHA-512 checksum ..."
if command -v openssl >/dev/null 2>&1; then
  GOT_SHA512=$(openssl dgst -sha512 -binary "$ZIP_FILE" | openssl base64 -A)
else
  GOT_SHA512=$(shasum -a 512 "$ZIP_FILE" | awk '{{print $1}}' | xxd -r -p | base64 | tr -d '\r\n')
fi
if [ "$GOT_SHA512" != "$EXPECT_SHA512" ]; then
  echo "error: SHA-512 mismatch (expected $EXPECT_SHA512, got $GOT_SHA512)" >&2
  exit 1
fi
echo "==> SHA-512 OK"

echo "==> Extracting bundle on target volume with ditto ..."
mkdir -p "$STAGE_DIR/extract"
ditto -xk "$ZIP_FILE" "$STAGE_DIR/extract"
NEW_APP="$STAGE_DIR/extract/DeepSeek Harness.app"
NEW_BIN="$NEW_APP/Contents/Resources/runtime/cli/bin/dsh"
if [ ! -x "$NEW_BIN" ]; then
  echo "error: extracted archive missing DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh" >&2
  exit 1
fi

echo "==> Verifying staged binary architecture ($EXPECT_ARCH) ..."
if command -v lipo >/dev/null 2>&1; then
  BIN_ARCHS=$(lipo -archs "$NEW_BIN" 2>/dev/null || true)
else
  BIN_ARCHS=$(file "$NEW_BIN" 2>/dev/null || true)
fi
case " $BIN_ARCHS " in
  *" $EXPECT_ARCH "*|*"$EXPECT_ARCH"*) ;;
  *)
    echo "error: staged dsh binary arch mismatch (expected $EXPECT_ARCH, got: $BIN_ARCHS)" >&2
    exit 1
    ;;
esac

echo "==> Verifying macOS code signature ..."
codesign --verify --deep --strict "$NEW_APP"
echo "==> Code signature OK"

echo "==> Running staged pre-swap CLI health check (stdout only) ..."
STAGED_VER=$("$NEW_BIN" --version 2>/dev/null | head -n 1 | tr -d '\r\n')
if ! printf '%s' "$STAGED_VER" | grep -Eq '[0-9]+\.[0-9]+'; then
  echo "error: staged dsh --version returned invalid version: '$STAGED_VER'" >&2
  exit 1
fi
echo "==> Staged binary healthy: $STAGED_VER"

sf_atomic_swap() {{
  python3 - "$1" "$2" <<'PY'
import ctypes, os, sys
a = os.fsencode(sys.argv[1])
b = os.fsencode(sys.argv[2])
libc = ctypes.CDLL('/usr/lib/libSystem.B.dylib', use_errno=True)
AT_FDCWD = -2
RENAME_SWAP = 0x00000002
rc = libc.renameatx_np(AT_FDCWD, a, AT_FDCWD, b, RENAME_SWAP)
if rc != 0:
    err = ctypes.get_errno()
    raise OSError(err, os.strerror(err))
PY
}}

SWAPPED_VIA_KERNEL=0
echo "==> Swapping $APP_PATH atomically ..."
if [ -d "$APP_PATH" ] && command -v python3 >/dev/null 2>&1; then
  sf_atomic_swap "$NEW_APP" "$APP_PATH"
  SWAPPED_VIA_KERNEL=1
else
  if [ -d "$APP_PATH" ]; then
    mv "$APP_PATH" "$BAK_PATH"
  fi
  if ! mv "$NEW_APP" "$APP_PATH"; then
    echo "error: failed to install new DeepSeek Harness.app; rolling back ..." >&2
    if [ -d "$BAK_PATH" ]; then
      if ! mv "$BAK_PATH" "$APP_PATH"; then
        echo "CRITICAL: rollback failed! Previous app backup preserved at $BAK_PATH" >&2
        exit 2
      fi
    fi
    exit 1
  fi
fi

if ! NEW_VER=$("$DSH_BIN" --version 2>/dev/null | head -n 1 | tr -d '\r\n') || ! printf '%s' "$NEW_VER" | grep -Eq '[0-9]+\.[0-9]+'; then
  echo "error: installed dsh binary failed post-swap health check; rolling back ..." >&2
  if [ "$SWAPPED_VIA_KERNEL" = "1" ]; then
    if ! sf_atomic_swap "$NEW_APP" "$APP_PATH"; then
      PRESERVE_STAGE=1
      echo "CRITICAL: atomic rollback failed! Previous app preserved at $NEW_APP" >&2
      exit 2
    fi
  else
    rm -rf "$APP_PATH"
    if [ -d "$BAK_PATH" ]; then
      if ! mv "$BAK_PATH" "$APP_PATH"; then
        echo "CRITICAL: rollback failed! Previous app backup preserved at $BAK_PATH" >&2
        exit 2
      fi
    fi
  fi
  exit 1
fi

rm -rf "$BAK_PATH"
echo "==> Upgraded $APP_PATH -> $NEW_VER"
"##
            );
            Ok((
                script,
                format!("DeepSeek Harness.app -> {} (SHA-512 + codesign)", feed.version),
            ))
        }
        (AgentKind::Dsh, "npm") => {
            let pkg = "@deepseek-ai/dsh@latest";
            Ok((
                sibling_npm_snippet(&bin_dir_q, pkg),
                format!("npm install -g {pkg}"),
            ))
        }
        (AgentKind::Dsh, _) => Err(ApiError::bad_request(
            "dsh CLI has no built-in update subcommand outside DeepSeek Harness.app or npm",
        )),
        (AgentKind::Shell, _) => Err(ApiError::bad_request("shell cannot be upgraded")),
    }
}

fn append_bounded_log(buf: &mut String, chunk: &str) {
    if chunk.is_empty() {
        return;
    }
    buf.push_str(chunk);
    if buf.len() > MAX_UPGRADE_LOG_BYTES {
        let mut cut = buf.len() - MAX_UPGRADE_LOG_BYTES;
        while cut < buf.len() && !buf.is_char_boundary(cut) {
            cut += 1;
        }
        let tail = buf[cut..].to_string();
        buf.clear();
        buf.push_str("...[truncated]\n");
        buf.push_str(&tail);
    }
}

/// Kill an entire child process group on Unix (`SIGTERM` -> short grace -> `SIGKILL`) so timed-out
/// or cancelled upgrades never leave orphan subprocesses writing files or holding pipe FDs open.
pub(crate) async fn terminate_child_tree(child: &mut tokio::process::Child, pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(p) = pid {
        let pgid = -(p as libc::pid_t);
        unsafe {
            libc::kill(pgid, libc::SIGTERM);
        }
        if tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .is_ok()
        {
            return;
        }
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

fn fetch_url_text_sync(url: &str, timeout_secs: u64) -> Option<String> {
    let out = std::process::Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            &timeout_secs.to_string(),
            "--connect-timeout",
            "3",
            url,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn fetch_npm_latest_sync(pkg: &str) -> Option<String> {
    let url = format!("https://registry.npmjs.org/{pkg}/latest");
    let body = fetch_url_text_sync(&url, 4)?;
    let val: serde_json::Value = serde_json::from_str(&body).ok()?;
    val.get("version")
        .and_then(|v| v.as_str())
        .and_then(extract_semver_token)
}

fn fetch_upstream_latest_sync(dsh_custom_feed: Option<&str>) -> UpstreamLatestVersions {
    let arm64_url = dsh_custom_feed
        .filter(|u| u.starts_with(DSH_ALLOWED_DOWNLOAD_PREFIX) && u.contains("mac-arm64"))
        .unwrap_or(DEFAULT_DSH_FEED_ARM64);
    let x64_url = dsh_custom_feed
        .filter(|u| u.starts_with(DSH_ALLOWED_DOWNLOAD_PREFIX) && u.contains("mac-x64"))
        .unwrap_or(DEFAULT_DSH_FEED_X64);
    // Fetch all 4 upstream endpoints concurrently so worst-case latency stays <= 4s (not 16s).
    std::thread::scope(|s| {
        let h_claude = s.spawn(|| fetch_npm_latest_sync("@anthropic-ai/claude-code"));
        let h_codex = s.spawn(|| fetch_npm_latest_sync("@openai/codex"));
        let h_arm64 =
            s.spawn(|| fetch_url_text_sync(arm64_url, 4).and_then(|y| parse_dsh_stable_yml(&y)));
        let h_x64 =
            s.spawn(|| fetch_url_text_sync(x64_url, 4).and_then(|y| parse_dsh_stable_yml(&y)));
        UpstreamLatestVersions {
            claude: h_claude.join().ok().flatten(),
            codex: h_codex.join().ok().flatten(),
            agy: None,
            dsh_arm64: h_arm64.join().ok().flatten(),
            dsh_x64: h_x64.join().ok().flatten(),
        }
    })
}

#[cfg(unix)]
async fn probe_local_agents_async(
    overrides: &AgentBinOverrides,
) -> Result<RawHostAgentProbe, String> {
    let script = build_agent_probe_script(overrides);
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn local agent probe: {e}"))?;
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(mut r) = stdout {
            let _ = r.read_to_end(&mut buf).await;
        }
        buf
    });
    let err_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(mut r) = stderr {
            let _ = r.read_to_end(&mut buf).await;
        }
        buf
    });
    let status = match tokio::time::timeout(LOCAL_PROBE_TIMEOUT, child.wait()).await {
        Ok(Ok(st)) => st,
        Ok(Err(e)) => {
            terminate_child_tree(&mut child, pid).await;
            out_task.abort();
            err_task.abort();
            return Err(format!("wait local agent probe: {e}"));
        }
        Err(_) => {
            terminate_child_tree(&mut child, pid).await;
            out_task.abort();
            err_task.abort();
            return Err(format!(
                "local agent probe timed out after {}s",
                LOCAL_PROBE_TIMEOUT.as_secs()
            ));
        }
    };
    let out_bytes = tokio::time::timeout(PIPE_DRAIN_TIMEOUT, out_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    let err_bytes = tokio::time::timeout(PIPE_DRAIN_TIMEOUT, err_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    if !status.success() {
        return Err(format!(
            "local agent probe failed (exit {:?}): {}",
            status.code(),
            String::from_utf8_lossy(&err_bytes).trim()
        ));
    }
    Ok(parse_agent_probe_output(&String::from_utf8_lossy(
        &out_bytes,
    )))
}

#[cfg(windows)]
async fn probe_local_agents_async(
    overrides: &AgentBinOverrides,
) -> Result<RawHostAgentProbe, String> {
    let ps_q = |s: &str| s.replace('\'', "''");
    let ps = format!(
        r#"
$arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToLower()
Write-Output ("PLATFORM`twindows-" + $arch)
$verJson = Join-Path $env:USERPROFILE ".codex\version.json"
if (Test-Path $verJson) {{
  try {{
    $j = Get-Content $verJson -Raw | ConvertFrom-Json
    if ($j.latest_version) {{ Write-Output ("CODEX_LATEST`t" + $j.latest_version) }}
  }} catch {{}}
}}
$specs = @(
  @('claude', '{claude}', '@anthropic-ai\claude-code'),
  @('codex',  '{codex}',  '@openai\codex'),
  @('agy',    '{agy}',    ''),
  @('dsh',    '{dsh}',    '@deepseek-ai\dsh')
)
foreach ($sp in $specs) {{
  $ag = $sp[0]; $cfg = $sp[1]; $pkg = $sp[2]
  if (-not $cfg) {{ $cfg = $ag }}
  $src = $null
  if ($cfg -match '[\\/]' -and (Test-Path $cfg)) {{
    $src = (Resolve-Path $cfg).Path
  }} else {{
    $cmd = Get-Command $cfg -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) {{ $src = $cmd.Source }}
  }}
  if ($src) {{
    $resolved = $src
    if ($pkg) {{
      $dir = Split-Path -Parent $src
      $candPkg = Join-Path $dir ("node_modules\" + $pkg)
      if (Test-Path $candPkg) {{ $resolved = $candPkg }}
    }}
    $job = Start-Job -ScriptBlock {{ param($p) (& $p --version 2>&1 | Select-Object -First 1) }} -ArgumentList $src
    $ver = ''
    if (Wait-Job $job -Timeout 4) {{
      $ver = (Receive-Job $job | Out-String) -replace "[\t\r\n]+", " "
    }} else {{
      Stop-Job $job -ErrorAction SilentlyContinue
    }}
    Remove-Job $job -Force -ErrorAction SilentlyContinue
    Write-Output ("AGENT`t" + $ag + "`t" + $src + "`t" + $resolved + "`t" + $ver.Trim())
  }} else {{
    Write-Output ("AGENT`t" + $ag + "`t`t`t")
  }}
}}
"#,
        claude = ps_q(overrides.claude.trim()),
        codex = ps_q(overrides.codex.trim()),
        agy = ps_q(overrides.agy.trim()),
        dsh = ps_q(overrides.dsh.trim()),
    );
    let mut cmd = tokio::process::Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn windows agent probe: {e}"))?;
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(mut r) = stdout {
            let _ = r.read_to_end(&mut buf).await;
        }
        buf
    });
    let err_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(mut r) = stderr {
            let _ = r.read_to_end(&mut buf).await;
        }
        buf
    });
    let status = match tokio::time::timeout(LOCAL_PROBE_TIMEOUT, child.wait()).await {
        Ok(Ok(st)) => st,
        Ok(Err(e)) => {
            terminate_child_tree(&mut child, pid).await;
            out_task.abort();
            err_task.abort();
            return Err(format!("wait windows agent probe: {e}"));
        }
        Err(_) => {
            terminate_child_tree(&mut child, pid).await;
            out_task.abort();
            err_task.abort();
            return Err(format!(
                "windows agent probe timed out after {}s",
                LOCAL_PROBE_TIMEOUT.as_secs()
            ));
        }
    };
    let out_bytes = tokio::time::timeout(PIPE_DRAIN_TIMEOUT, out_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    let err_bytes = tokio::time::timeout(PIPE_DRAIN_TIMEOUT, err_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    if !status.success() {
        return Err(format!(
            "windows agent probe failed: {}",
            String::from_utf8_lossy(&err_bytes).trim()
        ));
    }
    Ok(parse_agent_probe_output(&String::from_utf8_lossy(
        &out_bytes,
    )))
}

fn verify_post_upgrade_version(
    agent: AgentKind,
    from_version: Option<&str>,
    to_version: Option<&str>,
    expected_target: Option<&str>,
    shadow_paths: &[String],
) -> Result<(), String> {
    if let (Some(from_v), Some(to_v), Some(target_v)) = (from_version, to_version, expected_target)
    {
        if from_v == to_v && is_newer_version(to_v, target_v) {
            let shadow_hint = if shadow_paths.is_empty() {
                String::new()
            } else {
                format!("；检测到 PATH 多副本冲突：{}", shadow_paths.join(", "))
            };
            return Err(format!(
                "升级命令退出 0，但 {} 版本仍停留在 {to_v}（预期升级至 {target_v}）{shadow_hint}",
                agent.as_str()
            ));
        }
    }
    Ok(())
}

fn pick_higher_version(a: Option<&str>, b: Option<&str>) -> Option<String> {
    match (a, b) {
        (Some(x), Some(y)) => {
            if is_newer_version(x, y) {
                Some(y.to_string())
            } else {
                Some(x.to_string())
            }
        }
        (Some(x), None) => Some(x.to_string()),
        (None, Some(y)) => Some(y.to_string()),
        (None, None) => None,
    }
}

struct HostProbeMeta<'a> {
    host_id: &'a str,
    display_name: &'a str,
    host_kind: &'a str,
    online: bool,
    probed_at_ms: u64,
}

fn assemble_host_versions(
    meta: HostProbeMeta<'_>,
    error: Option<String>,
    probe: Option<&RawHostAgentProbe>,
    upstream: &UpstreamLatestVersions,
    session_counts: &HashMap<(String, AgentKind), (usize, usize)>,
) -> HostAgentVersions {
    let HostProbeMeta {
        host_id,
        display_name,
        host_kind,
        online,
        probed_at_ms,
    } = meta;
    let platform = probe.and_then(|p| p.platform.clone());
    let dsh_feed_for_arch = select_dsh_feed_for_platform(platform.as_deref(), upstream);
    let dsh_latest = dsh_feed_for_arch.map(|f| f.version.clone());

    let mut agents = Vec::with_capacity(UPGRADEABLE_AGENTS.len());
    for agent in UPGRADEABLE_AGENTS {
        let raw = probe.and_then(|p| p.entries.get(&agent));
        let bin = raw.and_then(|e| e.binary_path.clone());
        let resolved = raw.and_then(|e| e.resolved_path.clone());
        let installed = bin.is_some();
        let current_version = raw.and_then(|e| e.version.clone());
        let install_source = detect_install_source(agent, bin.as_deref(), resolved.as_deref());
        let latest_version = match agent {
            AgentKind::Claude => upstream.claude.clone(),
            AgentKind::Codex => pick_higher_version(
                upstream.codex.as_deref(),
                probe.and_then(|p| p.codex_local_latest.as_deref()),
            ),
            AgentKind::Agy => upstream.agy.clone(),
            AgentKind::Dsh => {
                if install_source == "app_bundle" {
                    dsh_latest.clone()
                } else {
                    None
                }
            }
            AgentKind::Shell => None,
        };
        let update_available = match (current_version.as_deref(), latest_version.as_deref()) {
            (Some(cur), Some(lat)) => is_newer_version(cur, lat),
            _ => false,
        };
        let duplicate_install_warning = raw.and_then(|e| {
            (!e.shadow_paths.is_empty())
                .then(|| format!("PATH 中还存在其他副本：{}", e.shadow_paths.join(", ")))
        });
        let (working_sessions, idle_sessions) = session_counts
            .get(&(host_id.to_string(), agent))
            .copied()
            .unwrap_or((0, 0));
        let upgrade_command_preview = preview_upgrade_command(
            agent,
            &install_source,
            bin.as_deref(),
            resolved.as_deref(),
            platform.as_deref(),
        );
        let dsh_arch_missing = agent == AgentKind::Dsh
            && install_source == "app_bundle"
            && dsh_feed_for_arch.is_none();
        let can_upgrade = online
            && installed
            && upgrade_command_preview.is_some()
            && !dsh_arch_missing
            && !(agent == AgentKind::Dsh
                && install_source != "app_bundle"
                && install_source != "npm");
        let note = if !online {
            Some("节点离线".to_string())
        } else if !installed {
            Some("未安装".to_string())
        } else if dsh_arch_missing {
            Some("未获取到匹配当前架构的 DSH 官方发布 feed".to_string())
        } else if !can_upgrade {
            Some("当前平台或安装方式不支持自动升级".to_string())
        } else if update_available {
            Some("可升级".to_string())
        } else if agent == AgentKind::Agy {
            Some("点击由 agy update 检查并升级".to_string())
        } else if latest_version.is_some() {
            Some("已是最新".to_string())
        } else {
            Some("可手动触发检查升级".to_string())
        };

        agents.push(AgentVersionEntry {
            agent,
            installed,
            current_version,
            latest_version,
            update_available,
            binary_path: bin,
            resolved_path: resolved,
            install_source,
            upgrade_command_preview,
            duplicate_install_warning,
            working_sessions,
            idle_sessions,
            can_upgrade,
            note,
        });
    }

    HostAgentVersions {
        host_id: host_id.to_string(),
        display_name: display_name.to_string(),
        host_kind: host_kind.to_string(),
        platform,
        online,
        error,
        probed_at_ms,
        agents,
    }
}

struct PeerUpgradeOutcome {
    to_version: Option<String>,
    model_catalog_refreshed: bool,
    post_hooks_ok: Option<bool>,
    post_hooks_summary: Option<String>,
    restarted_sessions: usize,
}

impl Core {
    /// Returns `true` when an active non-forced in-place upgrade (e.g. `agy` or `dsh`) is
    /// running for `(host_id, agent)` and new sessions/deliveries should be deferred.
    pub(crate) fn is_upgrade_blocking_sessions(&self, host_id: &str, agent: AgentKind) -> bool {
        let guard = lock(&self.inner.agent_upgrades);
        guard
            .running_keys
            .get(&(host_id.to_string(), agent))
            .is_some_and(|l| l.block_working)
    }

    fn local_agent_bin_overrides(&self) -> AgentBinOverrides {
        AgentBinOverrides {
            claude: self.inner.cfg.agent_bin(AgentKind::Claude),
            codex: self.inner.cfg.agent_bin(AgentKind::Codex),
            agy: self.inner.cfg.agent_bin(AgentKind::Agy),
            dsh: self.inner.cfg.agent_bin(AgentKind::Dsh),
        }
    }

    fn collect_agent_session_counts(&self) -> HashMap<(String, AgentKind), (usize, usize)> {
        let st = lock(&self.inner.state);
        let mut counts: HashMap<(String, AgentKind), (usize, usize)> = HashMap::new();
        for s in st.sessions.values() {
            if s.is_subagent || s.agent.is_shell() || s.custom_agent.is_some() {
                continue;
            }
            if matches!(s.state, SessionState::Ended | SessionState::Suspended) {
                continue;
            }
            let hid = s.effective_host_id().to_string();
            let entry = counts.entry((hid, s.agent)).or_insert((0, 0));
            if matches!(s.state, SessionState::Working | SessionState::Starting) {
                entry.0 += 1;
            } else {
                entry.1 += 1;
            }
        }
        counts
    }

    async fn get_upstream_latest(
        &self,
        refresh: bool,
        dsh_feed_hint: Option<String>,
    ) -> UpstreamLatestVersions {
        if !refresh {
            let guard = lock(&self.inner.agent_upgrades);
            if let Some((at, ref cached)) = guard.upstream_cache {
                if at.elapsed() < UPSTREAM_CACHE_TTL {
                    return cached.clone();
                }
            }
        }
        let fetched = tokio::task::spawn_blocking(move || {
            fetch_upstream_latest_sync(dsh_feed_hint.as_deref())
        })
        .await
        .unwrap_or_default();
        {
            let mut guard = lock(&self.inner.agent_upgrades);
            guard.upstream_cache = Some((Instant::now(), fetched.clone()));
        }
        fetched
    }

    async fn probe_host_raw(
        &self,
        host_id: &str,
        refresh: bool,
    ) -> Result<(RawHostAgentProbe, u64), String> {
        if !refresh {
            let guard = lock(&self.inner.agent_upgrades);
            if let Some((at, ref probe, ts)) = guard.host_cache.get(host_id) {
                if at.elapsed() < HOST_PROBE_CACHE_TTL {
                    return Ok((probe.clone(), *ts));
                }
            }
        }
        let probe = if host_id == "local" {
            let overrides = self.local_agent_bin_overrides();
            probe_local_agents_async(&overrides).await?
        } else {
            let provider = self
                .remote_node(&HostId::new(host_id))
                .ok_or_else(|| format!("unknown remote host {host_id:?}"))?;
            provider
                .probe_agent_versions()
                .await
                .map_err(|e| e.message)?
        };
        let now = id::now_ms();
        {
            let mut guard = lock(&self.inner.agent_upgrades);
            guard
                .host_cache
                .insert(host_id.to_string(), (Instant::now(), probe.clone(), now));
        }
        Ok((probe, now))
    }

    /// Return multi-host Agent version inventory (or single host when `host_filter` is `Some`).
    /// When `skip_upstream` is `true` (used by Hub->Peer raw probes), skips upstream HTTP fetches.
    pub(crate) async fn agent_versions_inventory(
        &self,
        host_filter: Option<&str>,
        refresh: bool,
        skip_upstream: bool,
    ) -> Result<AgentVersionsInventory, ApiError> {
        let now_ms = id::now_ms();
        let session_counts = self.collect_agent_session_counts();

        let (local_display, remote_specs) = {
            let local_disp = self.host_display_name_for("local");
            let st = lock(&self.inner.state);
            let mut remotes: Vec<(String, String, String, bool)> = Vec::new();
            for hid in self.remote_host_ids() {
                if let Some(p) = self.remote_node(&hid) {
                    let disp = st
                        .host_display_names
                        .get(&hid)
                        .cloned()
                        .unwrap_or_else(|| p.default_display_name().to_string());
                    let kind = match p.kind() {
                        HostKind::Local => "local",
                        HostKind::Ssh => "ssh",
                        HostKind::Peer => "peer",
                    }
                    .to_string();
                    let online = st
                        .hosts
                        .get(&hid)
                        .is_none_or(|h| h.status != starfane_proto::HostStatus::Offline);
                    remotes.push((hid.as_str().to_string(), disp, kind, online));
                }
            }
            remotes.sort_by(|a, b| a.0.cmp(&b.0));
            (local_disp, remotes)
        };

        let mut target_hosts: Vec<(String, String, String, bool)> = Vec::new();
        if host_filter.is_none() || host_filter == Some("local") {
            target_hosts.push((
                "local".to_string(),
                local_display,
                "local".to_string(),
                true,
            ));
        }
        for spec in remote_specs {
            if host_filter.is_none() || host_filter == Some(spec.0.as_str()) {
                target_hosts.push(spec);
            }
        }
        if target_hosts.is_empty() {
            if let Some(hf) = host_filter {
                return Err(ApiError::not_found(format!("unknown host {hf:?}")));
            }
        }

        // Probe all target hosts concurrently (bounded, non-blocking).
        let mut probe_handles = Vec::with_capacity(target_hosts.len());
        for (hid, disp, kind, online) in target_hosts {
            let core = self.clone();
            probe_handles.push(tokio::spawn(async move {
                if !online {
                    return (hid, disp, kind, false, Err("节点离线".to_string()));
                }
                let res = core.probe_host_raw(&hid, refresh).await;
                (hid, disp, kind, true, res)
            }));
        }

        let mut raw_results = Vec::with_capacity(probe_handles.len());
        let mut dsh_feed_hint: Option<String> = None;
        for h in probe_handles {
            if let Ok(item) = h.await {
                if dsh_feed_hint.is_none() {
                    if let Ok((ref probe, _)) = item.4 {
                        if let Some(ref u) = probe.dsh_feed_url {
                            dsh_feed_hint = Some(u.clone());
                        }
                    }
                }
                raw_results.push(item);
            }
        }

        let upstream = if skip_upstream {
            UpstreamLatestVersions::default()
        } else {
            self.get_upstream_latest(refresh, dsh_feed_hint).await
        };
        let mut hosts = Vec::with_capacity(raw_results.len());
        for (hid, disp, kind, online, res) in raw_results {
            match res {
                Ok((probe, probed_at_ms)) => {
                    hosts.push(assemble_host_versions(
                        HostProbeMeta {
                            host_id: &hid,
                            display_name: &disp,
                            host_kind: &kind,
                            online,
                            probed_at_ms,
                        },
                        None,
                        Some(&probe),
                        &upstream,
                        &session_counts,
                    ));
                }
                Err(err) => {
                    hosts.push(assemble_host_versions(
                        HostProbeMeta {
                            host_id: &hid,
                            display_name: &disp,
                            host_kind: &kind,
                            online,
                            probed_at_ms: now_ms,
                        },
                        Some(err),
                        None,
                        &upstream,
                        &session_counts,
                    ));
                }
            }
        }

        let jobs = {
            let guard = lock(&self.inner.agent_upgrades);
            guard.list_jobs_newest_first()
        };

        Ok(AgentVersionsInventory {
            checked_at_ms: now_ms,
            upstream_latest: upstream.to_map(),
            hosts,
            jobs,
        })
    }

    pub(crate) fn list_agent_upgrade_jobs(&self) -> Vec<AgentUpgradeJob> {
        let guard = lock(&self.inner.agent_upgrades);
        guard.list_jobs_newest_first()
    }

    pub(crate) fn get_agent_upgrade_job(&self, job_id: &str) -> Option<AgentUpgradeJob> {
        let guard = lock(&self.inner.agent_upgrades);
        guard.jobs.get(job_id).cloned()
    }

    /// Start an asynchronous, mutex-protected upgrade job for `(req.host_id, req.agent)`.
    pub(crate) async fn start_agent_upgrade(
        &self,
        req: AgentUpgradeRequest,
    ) -> Result<AgentUpgradeJob, ApiError> {
        if !UPGRADEABLE_AGENTS.contains(&req.agent) {
            return Err(ApiError::bad_request(format!(
                "unsupported agent for upgrade: {}",
                req.agent.as_str()
            )));
        }
        let host_id = req.host_id.trim();
        let host_id = if host_id.is_empty() { "local" } else { host_id }.to_string();

        if host_id != "local" && self.remote_node(&HostId::new(&host_id)).is_none() {
            return Err(ApiError::not_found(format!("unknown host {host_id:?}")));
        }

        let block_working =
            matches!(req.agent, AgentKind::Agy | AgentKind::Dsh) && !req.force_while_working;
        let job_id = id::new_id("upg");
        let lock_key = (host_id.clone(), req.agent);

        // Acquire per-(host_id, agent) exclusivity & session-blocking lock BEFORE preflight probe
        // so no new sessions can spawn/resume/deliver into this agent while probing or downloading.
        {
            if block_working {
                let counts = self.collect_agent_session_counts();
                let (working_cnt, _) = counts.get(&lock_key).copied().unwrap_or((0, 0));
                if working_cnt > 0 {
                    return Err(ApiError::new(
                        ErrorCode::Conflict,
                        format!(
                            "节点 {host_id} 当前有 {working_cnt} 个正在运行中的 {} 会话；为防止覆盖正在使用的运行文件，请等待空闲或勾选强制升级",
                            req.agent.as_str()
                        ),
                    ));
                }
            }
            let mut guard = lock(&self.inner.agent_upgrades);
            if guard.running_keys.contains_key(&lock_key) {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!(
                        "{} on host {host_id} is already upgrading",
                        req.agent.as_str()
                    ),
                ));
            }
            guard.running_keys.insert(
                lock_key.clone(),
                ActiveUpgradeLock {
                    job_id: job_id.clone(),
                    block_working,
                },
            );
        }

        // Owned guard ensures any preflight early-return releases ONLY this `job_id`'s lock.
        let mut key_guard = RunningKeyGuard {
            core: self.clone(),
            key: lock_key.clone(),
            job_id: job_id.clone(),
            completed: false,
        };

        // Re-check working sessions right after acquiring `block_working` (closes check-then-lock gap).
        if block_working {
            let counts = self.collect_agent_session_counts();
            let (working_cnt, _) = counts.get(&lock_key).copied().unwrap_or((0, 0));
            if working_cnt > 0 {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!(
                        "节点 {host_id} 当前有 {working_cnt} 个正在运行中的 {} 会话；为防止覆盖正在使用的运行文件，请等待空闲或勾选强制升级",
                        req.agent.as_str()
                    ),
                ));
            }
        }

        // Probe target host (fresh) to resolve actual binary path, version, platform, and source.
        let (probe, _) = self
            .probe_host_raw(&host_id, true)
            .await
            .map_err(|e| ApiError::new(ErrorCode::Unavailable, e))?;
        let raw_entry = probe.entries.get(&req.agent).cloned().unwrap_or_default();
        let install_source = detect_install_source(
            req.agent,
            raw_entry.binary_path.as_deref(),
            raw_entry.resolved_path.as_deref(),
        );
        if install_source == "not_installed" {
            return Err(ApiError::bad_request(format!(
                "{} is not installed on host {host_id}",
                req.agent.as_str()
            )));
        }

        let upstream = if req.agent == AgentKind::Dsh {
            self.get_upstream_latest(true, probe.dsh_feed_url.clone())
                .await
        } else {
            self.get_upstream_latest(false, probe.dsh_feed_url.clone())
                .await
        };
        let dsh_feed = select_dsh_feed_for_platform(probe.platform.as_deref(), &upstream);

        // Strict downgrade prevention: if both current and target upstream versions are known,
        // refuse to overwrite when current >= target.
        let upstream_target_ver = match req.agent {
            AgentKind::Claude => upstream.claude.as_deref(),
            AgentKind::Codex => upstream.codex.as_deref(),
            AgentKind::Dsh if install_source == "app_bundle" => {
                dsh_feed.map(|f| f.version.as_str())
            }
            _ => None,
        };
        if req.agent == AgentKind::Dsh && install_source == "app_bundle" {
            let Some(cur) = raw_entry.version.as_deref() else {
                return Err(ApiError::bad_request(
                    "无法识别当前 DeepSeek Harness 版本号，已停止升级以防意外覆盖或降级",
                ));
            };
            let Some(feed) = dsh_feed else {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    format!(
                        "未获取到匹配平台 {} 的 DeepSeek Harness 官方发布 feed",
                        probe.platform.as_deref().unwrap_or("unknown")
                    ),
                ));
            };
            if !is_newer_version(cur, &feed.version) {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!(
                        "DeepSeek Harness 当前版本 ({cur}) 已不低于官方稳定版 ({})，无需升级（已防止降级）",
                        feed.version
                    ),
                ));
            }
        } else if let (Some(cur), Some(target)) =
            (raw_entry.version.as_deref(), upstream_target_ver)
        {
            if !is_newer_version(cur, target) {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!(
                        "{} 当前版本 ({cur}) 已不低于官方最新稳定版 ({target})，无需升级（已防止降级）",
                        req.agent.as_str()
                    ),
                ));
            }
        }

        let is_peer = host_id != "local"
            && self
                .remote_node(&HostId::new(&host_id))
                .is_some_and(|p| p.kind() == HostKind::Peer);

        let (script_opt, command_summary) = if is_peer {
            let preview = preview_upgrade_command(
                req.agent,
                &install_source,
                raw_entry.binary_path.as_deref(),
                raw_entry.resolved_path.as_deref(),
                probe.platform.as_deref(),
            )
            .ok_or_else(|| {
                ApiError::bad_request(format!(
                    "{} ({install_source}) is not supported for upgrade on host {host_id}",
                    req.agent.as_str()
                ))
            })?;
            (None, preview)
        } else {
            let (sc, summary) = build_agent_upgrade_script(
                req.agent,
                &install_source,
                raw_entry.binary_path.as_deref(),
                raw_entry.resolved_path.as_deref(),
                probe.platform.as_deref(),
                dsh_feed,
            )?;
            (Some(sc), summary)
        };

        let now_ms = id::now_ms();
        let job = AgentUpgradeJob {
            job_id: job_id.clone(),
            host_id: host_id.clone(),
            agent: req.agent,
            status: "running".to_string(),
            from_version: raw_entry.version.clone(),
            to_version: None,
            command_summary: command_summary.clone(),
            started_at_ms: now_ms,
            finished_at_ms: None,
            log_tail: format!("==> Starting upgrade on {host_id}: {command_summary}\n"),
            error: None,
            model_catalog_refreshed: false,
            post_hooks_ok: None,
            post_hooks_summary: None,
            restarted_sessions: 0,
        };
        {
            let mut guard = lock(&self.inner.agent_upgrades);
            guard.insert_job(job.clone());
        }

        let core = self.clone();
        let job_id_bg = job_id.clone();
        let host_id_bg = host_id.clone();
        let agent = req.agent;
        let restart_idle = req.restart_idle_sessions;
        let force_working = req.force_while_working;
        let bin_path_bg = raw_entry.binary_path.clone();
        let source_bg = install_source.clone();
        let from_ver_bg = raw_entry.version.clone();
        let expected_target_bg = upstream_target_ver.map(str::to_string);

        tokio::spawn(async move {
            // Move `key_guard` into the background task so it protects the entire execution and
            // is NEVER dropped until finalization completes (or panics).
            let _guard_ref = &mut key_guard;

            // Final pre-exec active-session check (catches direct-in-tmux activity during preflight).
            let mut peer_outcome: Option<PeerUpgradeOutcome> = None;
            let mut exec_res: Result<(), String> = if block_working {
                let counts = core.collect_agent_session_counts();
                let (working_cnt, _) = counts
                    .get(&(host_id_bg.clone(), agent))
                    .copied()
                    .unwrap_or((0, 0));
                if working_cnt > 0 {
                    Err(format!(
                        "升级执行前检测到 {working_cnt} 个 {} 会话进入运行态，已中止以防覆盖在用文件",
                        agent.as_str()
                    ))
                } else {
                    Ok(())
                }
            } else {
                Ok(())
            };

            if exec_res.is_ok() {
                exec_res = if host_id_bg == "local" {
                    core.run_local_upgrade_streaming(
                        &job_id_bg,
                        agent,
                        &source_bg,
                        bin_path_bg.as_deref(),
                        script_opt.as_deref().unwrap_or(""),
                    )
                    .await
                } else if let Some(provider) = core.remote_node(&HostId::new(&host_id_bg)) {
                    if provider.kind() == HostKind::Peer {
                        match core
                            .run_peer_upgrade_polled(
                                &job_id_bg,
                                provider,
                                agent,
                                force_working,
                                restart_idle,
                            )
                            .await
                        {
                            Ok(outcome) => {
                                peer_outcome = Some(outcome);
                                Ok(())
                            }
                            Err(e) => Err(e),
                        }
                    } else {
                        let sc = script_opt.unwrap_or_default();
                        let core_log = core.clone();
                        let jid_log = job_id_bg.clone();
                        let on_log: Arc<dyn Fn(&str) + Send + Sync> =
                            Arc::new(move |chunk: &str| {
                                core_log.append_upgrade_job_log(&jid_log, chunk);
                            });
                        match provider
                            .run_agent_upgrade_script(&sc, UPGRADE_EXEC_TIMEOUT, on_log)
                            .await
                        {
                            Ok(()) => Ok(()),
                            Err(e) => {
                                core.append_upgrade_job_log(
                                    &job_id_bg,
                                    &format!("\nERROR: {}\n", e.message),
                                );
                                Err(e.message)
                            }
                        }
                    }
                } else {
                    Err(format!("host {host_id_bg:?} no longer configured"))
                };
            }

            let mut to_version: Option<String> = None;
            let mut model_catalog_refreshed = false;
            let mut post_hooks_ok: Option<bool> = None;
            let mut post_hooks_summary: Option<String> = None;
            let mut restarted_sessions: usize = 0;

            if exec_res.is_ok() {
                if let Some(po) = peer_outcome {
                    // Preserve the remote peer's authoritative terminal fields instead of
                    // overwriting them with local zeros.
                    to_version = po.to_version;
                    post_hooks_ok = po.post_hooks_ok;
                    post_hooks_summary = po.post_hooks_summary;
                    restarted_sessions = po.restarted_sessions;
                    // Refresh Hub's cached probe and remote model catalog for this peer.
                    if let Ok((new_probe, _)) = core.probe_host_raw(&host_id_bg, true).await {
                        if to_version.is_none() {
                            to_version = new_probe
                                .entries
                                .get(&agent)
                                .and_then(|e| e.version.clone());
                        }
                    }
                    let host_arg = Some(host_id_bg.as_str());
                    model_catalog_refreshed = match core
                        .model_catalog_for_host_with_status(host_arg, true)
                        .await
                    {
                        Ok((_, refreshed_live)) => refreshed_live || po.model_catalog_refreshed,
                        Err(_) => po.model_catalog_refreshed,
                    };
                } else {
                    // 1. Strict post-upgrade re-probe: command exiting 0 is NOT enough if the
                    //    target binary disappeared or fails `--version`.
                    match core.probe_host_raw(&host_id_bg, true).await {
                        Ok((new_probe, _)) => {
                            let entry = new_probe.entries.get(&agent);
                            let bin_ok = entry.and_then(|e| e.binary_path.as_deref()).is_some();
                            let ver_opt = entry.and_then(|e| e.version.clone());
                            let shadows = entry.map(|e| e.shadow_paths.as_slice()).unwrap_or(&[]);
                            if !bin_ok || ver_opt.is_none() {
                                exec_res = Err(format!(
                                    "升级命令返回 0，但复查目标 {} 失败（binary_ok={bin_ok}, version={ver_opt:?}）",
                                    agent.as_str()
                                ));
                                post_hooks_ok = Some(false);
                                post_hooks_summary = Some("升级后 CLI 复查失败".to_string());
                            } else {
                                to_version = ver_opt.clone();
                                if let Err(msg) = verify_post_upgrade_version(
                                    agent,
                                    from_ver_bg.as_deref(),
                                    ver_opt.as_deref(),
                                    expected_target_bg.as_deref(),
                                    shadows,
                                ) {
                                    exec_res = Err(msg);
                                    post_hooks_ok = Some(false);
                                    post_hooks_summary = Some("升级后版本未变化".to_string());
                                }
                            }
                        }
                        Err(err) => {
                            exec_res = Err(format!("升级命令返回 0，但升级后复查节点失败：{err}"));
                            post_hooks_ok = Some(false);
                            post_hooks_summary = Some("升级后节点复查失败".to_string());
                        }
                    }

                    if exec_res.is_ok() {
                        // 2. Refresh model catalog only claiming refreshed when live (not fallback).
                        let host_arg = (host_id_bg != "local").then_some(host_id_bg.as_str());
                        if let Ok((_, refreshed_live)) = core
                            .model_catalog_for_host_with_status(host_arg, true)
                            .await
                        {
                            model_catalog_refreshed = refreshed_live;
                        }
                        // 3. Lightweight post-upgrade health / hook check.
                        if agent == AgentKind::Codex {
                            match core.codex_doctor(host_arg).await {
                                Ok(doc) => {
                                    post_hooks_ok = Some(doc.ok);
                                    post_hooks_summary = Some(if doc.ok {
                                        "Codex hooks / MCP 健康检查通过".to_string()
                                    } else {
                                        format!(
                                            "检测到 {} 项配置提示（可在 Codex 诊断查看）",
                                            doc.findings.len()
                                        )
                                    });
                                }
                                Err(e) => {
                                    post_hooks_ok = Some(false);
                                    post_hooks_summary =
                                        Some(format!("Codex 诊断失败：{}", e.message));
                                }
                            }
                        } else if let Some(ref ver) = to_version {
                            post_hooks_ok = Some(true);
                            post_hooks_summary = Some(format!("CLI 版本复查通过 ({ver})"));
                        }
                        // 4. Optional safe idle-only hot-restart (only after verification passed!).
                        if restart_idle {
                            restarted_sessions = core
                                .restart_idle_sessions_after_upgrade(&host_id_bg, agent, &job_id_bg)
                                .await;
                        }
                    }
                }
            }

            let finished_ms = id::now_ms();
            {
                let mut guard = lock(&core.inner.agent_upgrades);
                guard.release_lock_if_owned(&(host_id_bg.clone(), agent), &job_id_bg);
                if let Some(j) = guard.jobs.get_mut(&job_id_bg) {
                    j.finished_at_ms = Some(finished_ms);
                    j.to_version = to_version.or_else(|| j.to_version.clone());
                    j.model_catalog_refreshed = model_catalog_refreshed;
                    j.post_hooks_ok = post_hooks_ok;
                    j.post_hooks_summary = post_hooks_summary;
                    j.restarted_sessions = restarted_sessions;
                    match exec_res {
                        Ok(()) => {
                            j.status = "succeeded".to_string();
                        }
                        Err(msg) => {
                            j.status = "failed".to_string();
                            j.error = Some(msg);
                        }
                    }
                }
            }
            // Mark completed AFTER releasing lock once so Drop becomes a strict no-op.
            _guard_ref.mark_completed();
        });

        Ok(job)
    }

    fn append_upgrade_job_log(&self, job_id: &str, chunk: &str) {
        let mut guard = lock(&self.inner.agent_upgrades);
        if let Some(j) = guard.jobs.get_mut(job_id) {
            append_bounded_log(&mut j.log_tail, chunk);
        }
    }

    async fn run_local_upgrade_streaming(
        &self,
        job_id: &str,
        agent: AgentKind,
        install_source: &str,
        binary_path: Option<&str>,
        posix_script: &str,
    ) -> Result<(), String> {
        use tokio::io::AsyncReadExt;

        #[cfg(unix)]
        let mut cmd = {
            let _ = (agent, install_source, binary_path);
            let mut c = tokio::process::Command::new("/bin/sh");
            c.args(["-c", posix_script]);
            c.process_group(0);
            c
        };

        #[cfg(windows)]
        let mut cmd = {
            let _ = posix_script;
            let bin = binary_path.unwrap_or(agent.as_str());
            let ps_cmd = match (agent, install_source) {
                (AgentKind::Claude, "npm") => {
                    "npm install -g @anthropic-ai/claude-code@latest".to_string()
                }
                (AgentKind::Codex, "npm") => "npm install -g @openai/codex@latest".to_string(),
                (AgentKind::Dsh, "npm") => "npm install -g @deepseek-ai/dsh@latest".to_string(),
                (AgentKind::Claude | AgentKind::Codex | AgentKind::Agy, _) => {
                    format!("& '{}' update", bin.replace('\'', "''"))
                }
                _ => {
                    return Err(format!(
                        "upgrade for {} ({install_source}) is not supported on Windows",
                        agent.as_str()
                    ))
                }
            };
            let mut c = tokio::process::Command::new("powershell");
            c.args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd]);
            c
        };

        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn upgrade command: {e}"))?;
        let pid = child.id();

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let core_out = self.clone();
        let jid_out = job_id.to_string();
        let out_task = tokio::spawn(async move {
            if let Some(mut r) = stdout {
                let mut buf = [0u8; 4096];
                while let Ok(n) = r.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    core_out.append_upgrade_job_log(&jid_out, &String::from_utf8_lossy(&buf[..n]));
                }
            }
        });
        let core_err = self.clone();
        let jid_err = job_id.to_string();
        let err_task = tokio::spawn(async move {
            if let Some(mut r) = stderr {
                let mut buf = [0u8; 4096];
                while let Ok(n) = r.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    core_err.append_upgrade_job_log(&jid_err, &String::from_utf8_lossy(&buf[..n]));
                }
            }
        });

        let status = match tokio::time::timeout(UPGRADE_EXEC_TIMEOUT, child.wait()).await {
            Ok(Ok(st)) => st,
            Ok(Err(e)) => {
                terminate_child_tree(&mut child, pid).await;
                out_task.abort();
                err_task.abort();
                return Err(format!("wait upgrade process: {e}"));
            }
            Err(_) => {
                terminate_child_tree(&mut child, pid).await;
                out_task.abort();
                err_task.abort();
                return Err(format!(
                    "upgrade timed out after {}s (process group terminated)",
                    UPGRADE_EXEC_TIMEOUT.as_secs()
                ));
            }
        };

        if tokio::time::timeout(PIPE_DRAIN_TIMEOUT, out_task)
            .await
            .is_err()
        {
            log::warn!("local upgrade stdout drain timed out; continuing");
        }
        if tokio::time::timeout(PIPE_DRAIN_TIMEOUT, err_task)
            .await
            .is_err()
        {
            log::warn!("local upgrade stderr drain timed out; continuing");
        }

        if !status.success() {
            return Err(format!("upgrade exited with code {:?}", status.code()));
        }
        Ok(())
    }

    async fn run_peer_upgrade_polled(
        &self,
        local_job_id: &str,
        provider: Arc<dyn crate::nodes::NodeProvider>,
        agent: AgentKind,
        force_while_working: bool,
        restart_idle_sessions: bool,
    ) -> Result<PeerUpgradeOutcome, String> {
        let req = AgentUpgradeRequest {
            host_id: "local".to_string(),
            agent,
            force_while_working,
            restart_idle_sessions,
        };
        let remote_job = provider
            .start_peer_agent_upgrade(&req)
            .await
            .map_err(|e| e.message)?;
        self.append_upgrade_job_log(
            local_job_id,
            &format!("==> Remote peer job started: {}\n", remote_job.job_id),
        );
        let deadline = Instant::now() + UPGRADE_EXEC_TIMEOUT;
        let mut consecutive_poll_errs: u32 = 0;
        loop {
            match provider
                .get_peer_agent_upgrade_job(&remote_job.job_id)
                .await
            {
                Ok(rj) => {
                    consecutive_poll_errs = 0;
                    {
                        let mut guard = lock(&self.inner.agent_upgrades);
                        if let Some(j) = guard.jobs.get_mut(local_job_id) {
                            j.log_tail = rj.log_tail.clone();
                            if rj.to_version.is_some() {
                                j.to_version = rj.to_version.clone();
                            }
                            j.restarted_sessions = rj.restarted_sessions;
                            j.post_hooks_ok = rj.post_hooks_ok;
                            j.post_hooks_summary = rj.post_hooks_summary.clone();
                        }
                    }
                    if rj.status == "succeeded" {
                        return Ok(PeerUpgradeOutcome {
                            to_version: rj.to_version,
                            model_catalog_refreshed: rj.model_catalog_refreshed,
                            post_hooks_ok: rj.post_hooks_ok,
                            post_hooks_summary: rj.post_hooks_summary,
                            restarted_sessions: rj.restarted_sessions,
                        });
                    }
                    if rj.status == "failed" {
                        return Err(rj
                            .error
                            .unwrap_or_else(|| "remote peer upgrade failed".to_string()));
                    }
                }
                Err(e) => {
                    let msg_lower = e.message.to_ascii_lowercase();
                    if matches!(e.code, ErrorCode::NotFound | ErrorCode::BadRequest)
                        || msg_lower.contains("401")
                        || msg_lower.contains("403")
                        || msg_lower.contains("unauthorized")
                    {
                        return Err(format!(
                            "peer upgrade job {} lost or unauthorized: {}",
                            remote_job.job_id, e.message
                        ));
                    }
                    consecutive_poll_errs += 1;
                    self.append_upgrade_job_log(
                        local_job_id,
                        &format!(
                            "==> Transient peer poll error ({consecutive_poll_errs}/6): {}\n",
                            e.message
                        ),
                    );
                    if consecutive_poll_errs >= 6 {
                        return Err(format!(
                            "poll peer upgrade job {} failed after 6 retries: {}",
                            remote_job.job_id, e.message
                        ));
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "remote peer upgrade job {} timed out",
                    remote_job.job_id
                ));
            }
            let sleep_ms = if consecutive_poll_errs == 0 {
                650
            } else {
                (650u64 * (1u64 << consecutive_poll_errs.min(3))).min(5000)
            };
            tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
        }
    }

    async fn restart_idle_sessions_after_upgrade(
        &self,
        host_id: &str,
        agent: AgentKind,
        job_id: &str,
    ) -> usize {
        let candidates: Vec<SessionId> = {
            let st = lock(&self.inner.state);
            st.sessions
                .values()
                .filter(|s| {
                    !s.is_subagent
                        && s.custom_agent.is_none()
                        && s.agent == agent
                        && s.effective_host_id() == host_id
                        && s.state == SessionState::Idle
                        && s.pane.is_some()
                        && s.resume_id.is_some()
                })
                .map(|s| s.session_id.clone())
                .collect()
        };
        let mut restarted = 0usize;
        for sid in candidates {
            self.append_upgrade_job_log(
                job_id,
                &format!(
                    "==> Checking idle session {} for hot-restart ...\n",
                    sid.as_str()
                ),
            );
            // Conditionally suspend ONLY if still Idle with matching pane and no pending deliveries.
            match self.suspend_session_if_idle(&sid).await {
                Ok(_) => {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    match self.resume_session(&sid).await {
                        Ok(_) => {
                            restarted += 1;
                            self.append_upgrade_job_log(
                                job_id,
                                &format!("==> Hot-restarted session {}\n", sid.as_str()),
                            );
                        }
                        Err(e) => {
                            self.append_upgrade_job_log(
                                job_id,
                                &format!(
                                    "==> Warning: suspended {} but resume failed: {}\n",
                                    sid.as_str(),
                                    e.message
                                ),
                            );
                        }
                    }
                }
                Err(e) => {
                    self.append_upgrade_job_log(
                        job_id,
                        &format!(
                            "==> Skipped hot-restart for {} ({})\n",
                            sid.as_str(),
                            e.message
                        ),
                    );
                }
            }
        }
        restarted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starfane_proto::{Confidence, PaneId, PaneResolution, SessionRecord};

    fn test_core(tag: &str) -> (Core, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "starfane-agent-upg-{tag}-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let core = Core::new(&crate::DaemonConfig {
            state_dir: dir.join("state"),
            socket: dir.join("state/starfaned.sock"),
            config: crate::config::StarfaneConfig::default(),
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        (core, dir)
    }

    #[test]
    fn semver_comparison_handles_prerelease_and_numeric_ordering() {
        assert!(is_newer_version("2.1.289", "2.1.299"));
        assert!(!is_newer_version("2.1.299", "2.1.289"));
        assert!(!is_newer_version("2.1.299", "2.1.299"));
        assert!(is_newer_version("0.170.0", "0.177.4"));
        assert!(is_newer_version("0.3.0-rc.1", "0.3.0-rc.2"));
        assert!(is_newer_version("0.3.0-rc.2", "0.3.0"));
        assert!(!is_newer_version("0.3.0", "0.3.0-rc.2"));
        assert!(!is_newer_version("0.3.0-rc.2", "0.3.0-rc.2"));
        assert_eq!(
            extract_semver_token("2.1.299 (Claude Code)").as_deref(),
            Some("2.1.299")
        );
        assert_eq!(
            extract_semver_token("codex-cli 0.177.4").as_deref(),
            Some("0.177.4")
        );
        assert_eq!(
            extract_semver_token("0.3.0-rc.2").as_deref(),
            Some("0.3.0-rc.2")
        );
    }

    #[test]
    fn install_source_detection_handles_unix_and_windows_npm_shims() {
        assert_eq!(
            detect_install_source(
                AgentKind::Claude,
                Some("/Users/w/.local/bin/claude"),
                Some("/Users/w/.local/share/claude/versions/2.1.299"),
            ),
            "native"
        );
        assert_eq!(
            detect_install_source(
                AgentKind::Codex,
                Some("/Users/w/.nvm/versions/node/v22/bin/codex"),
                Some("/Users/w/.nvm/versions/node/v22/lib/node_modules/@openai/codex/bin/codex.js"),
            ),
            "npm"
        );
        assert_eq!(
            detect_install_source(
                AgentKind::Codex,
                Some("/Users/x/.local/bin/codex"),
                Some("/Users/x/.codex/packages/0.170.0/node_modules/@openai/codex/bin/codex.js"),
            ),
            "native"
        );
        assert_eq!(
            detect_install_source(
                AgentKind::Codex,
                Some(r"C:\Users\me\AppData\Roaming\npm\codex.ps1"),
                Some(r"C:\Users\me\AppData\Roaming\npm\codex.ps1"),
            ),
            "npm"
        );
        assert_eq!(
            detect_install_source(
                AgentKind::Claude,
                Some(r"C:\Users\me\AppData\Roaming\npm\claude.cmd"),
                Some(r"C:\Users\me\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code"),
            ),
            "npm"
        );
        assert_eq!(
            detect_install_source(
                AgentKind::Dsh,
                Some("/Users/w/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh"),
                Some("/Users/w/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh"),
            ),
            "app_bundle"
        );
        assert_eq!(
            detect_install_source(AgentKind::Agy, None, None),
            "not_installed"
        );
    }

    #[test]
    fn strict_dsh_arch_matching_never_falls_back_across_architectures() {
        let arm_feed = DshReleaseFeed {
            version: "0.3.1".into(),
            url: "https://download.deepseek.com/dsh-desk/bin/mac-arm64/stable/dsh-0.3.1-arm64.zip".into(),
            sha512: "PxrlZ99uOaPXKTlGDt2Hb0xnGXb79ZYFcna4rgK8+K00Lgj3Hxj3INFmLFMTvbR3wFNM4P3bX2vMWYhGWEPJSQ==".into(),
        };
        let upstream_arm_only = UpstreamLatestVersions {
            dsh_arm64: Some(arm_feed.clone()),
            dsh_x64: None,
            ..Default::default()
        };
        assert_eq!(
            select_dsh_feed_for_platform(Some("darwin-arm64"), &upstream_arm_only),
            Some(&arm_feed)
        );
        // Intel Mac must NEVER fall back to arm64 feed!
        assert_eq!(
            select_dsh_feed_for_platform(Some("darwin-x86_64"), &upstream_arm_only),
            None
        );
        // Non-macOS gets None.
        assert_eq!(
            select_dsh_feed_for_platform(Some("linux-x86_64"), &upstream_arm_only),
            None
        );
        assert_eq!(
            select_dsh_feed_for_platform(Some("windows-x64"), &upstream_arm_only),
            None
        );

        // assemble_host_versions must disable can_upgrade on Intel Mac when x64 feed is missing.
        let mut probe = RawHostAgentProbe {
            platform: Some("darwin-x86_64".into()),
            ..Default::default()
        };
        probe.entries.insert(
            AgentKind::Dsh,
            RawAgentProbeEntry {
                binary_path: Some(
                    "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh"
                        .into(),
                ),
                resolved_path: Some(
                    "/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh"
                        .into(),
                ),
                version: Some("0.3.0".into()),
                shadow_paths: vec![],
            },
        );
        let host = assemble_host_versions(
            HostProbeMeta {
                host_id: "intel-mac",
                display_name: "Intel Mac",
                host_kind: "ssh",
                online: true,
                probed_at_ms: 1,
            },
            None,
            Some(&probe),
            &upstream_arm_only,
            &HashMap::new(),
        );
        let dsh = host
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Dsh)
            .unwrap();
        assert!(!dsh.can_upgrade);
        assert!(!dsh.update_available);
        assert!(dsh.latest_version.is_none());
    }

    #[test]
    fn parses_dsh_stable_yml_and_enforces_strict_url_and_sha512() {
        let valid = r#"
version: 0.3.0-rc.2
files:
  - url: >-
      https://download.deepseek.com/dsh-desk/bin/mac-arm64/stable/deepseek-harness-0.3.0-rc.2-mac-arm64.zip
    size: 376552652
    sha512: >-
      PxrlZ99uOaPXKTlGDt2Hb0xnGXb79ZYFcna4rgK8+K00Lgj3Hxj3INFmLFMTvbR3wFNM4P3bX2vMWYhGWEPJSQ==
releaseDate: '2026-12-14T08:00:38.081Z'
"#;
        let parsed = parse_dsh_stable_yml(valid).expect("valid dsh feed");
        assert_eq!(parsed.version, "0.3.0-rc.2");
        assert!(parsed.url.ends_with(".zip"));
        assert_eq!(parsed.sha512.len(), 88);

        let evil_url = valid.replace(
            "https://download.deepseek.com/",
            "https://evil.example.com/",
        );
        assert!(parse_dsh_stable_yml(&evil_url).is_none());

        let bad_sha = valid.replace("GWEPJSQ==", "short");
        assert!(parse_dsh_stable_yml(&bad_sha).is_none());
    }

    #[test]
    fn probe_script_honors_configured_bin_overrides_and_parses_output() {
        let overrides = AgentBinOverrides {
            claude: "/opt/custom/bin/claude".into(),
            codex: "codex".into(),
            agy: "~/.local/bin/agy".into(),
            dsh:
                "/Users/w/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh"
                    .into(),
        };
        let sc = build_agent_probe_script(&overrides);
        assert!(sc.contains("sf_probe_one claude '/opt/custom/bin/claude'"));
        assert!(sc.contains("sf_probe_one agy '~/.local/bin/agy'"));
        assert!(sc.contains("timeout=4"));

        let raw = "\
PLATFORM\tdarwin-arm64
CODEX_LATEST\t0.177.4
DSH_FEED\thttps://download.deepseek.com/dsh-desk/feeds/mac-arm64/stable-mac.yml
AGENT\tclaude\t/opt/custom/bin/claude\t/opt/custom/bin/claude\t2.1.299 (Claude Code)
SHADOW\tclaude\t/Users/w/.nvm/versions/node/v22/bin/claude
AGENT\tcodex\t/Users/w/.local/bin/codex\t/Users/w/.codex/packages/0.170.0/node_modules/.bin/codex\tcodex-cli 0.170.0
AGENT\tagy\t/Users/w/.local/bin/agy\t/Users/w/.local/bin/agy\t1.5.31
AGENT\tdsh\t/Users/w/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh\t/Users/w/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh\t0.3.0-rc.2
";
        let p = parse_agent_probe_output(raw);
        assert_eq!(p.platform.as_deref(), Some("darwin-arm64"));
        assert_eq!(
            p.entries[&AgentKind::Claude].version.as_deref(),
            Some("2.1.299")
        );
        assert_eq!(p.entries[&AgentKind::Claude].shadow_paths.len(), 1);
        assert_eq!(
            p.entries[&AgentKind::Dsh].version.as_deref(),
            Some("0.3.0-rc.2")
        );
    }

    #[test]
    fn builds_safe_atomic_dsh_script_for_custom_bundle_path_and_windows_preview_matches() {
        let feed = DshReleaseFeed {
            version: "0.3.1".into(),
            url: "https://download.deepseek.com/dsh-desk/bin/mac-arm64/stable/dsh-0.3.1.zip".into(),
            sha512: "PxrlZ99uOaPXKTlGDt2Hb0xnGXb79ZYFcna4rgK8+K00Lgj3Hxj3INFmLFMTvbR3wFNM4P3bX2vMWYhGWEPJSQ==".into(),
        };
        let custom_bin =
            "/Users/w/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh";
        let (sc_dsh, sum_dsh) = build_agent_upgrade_script(
            AgentKind::Dsh,
            "app_bundle",
            Some(custom_bin),
            Some(custom_bin),
            Some("darwin-arm64"),
            Some(&feed),
        )
        .unwrap();
        assert!(sum_dsh.contains("0.3.1"));
        assert!(sc_dsh.contains("APP_PATH='/Users/w/Applications/DeepSeek Harness.app'"));
        assert!(sc_dsh.contains("renameatx_np"));
        assert!(sc_dsh.contains("lipo -archs"));
        assert!(sc_dsh.contains("2>/dev/null | head -n 1"));
        assert!(sc_dsh.contains("codesign --verify --deep --strict"));
        assert!(sc_dsh.contains("upgrade-dsh.lock"));

        // Windows non-npm dsh has no upgrade preview; Windows npm dsh has npm preview.
        assert!(preview_upgrade_command(
            AgentKind::Dsh,
            "native",
            Some(r"C:\dsh\dsh.exe"),
            Some(r"C:\dsh\dsh.exe"),
            Some("windows-x64"),
        )
        .is_none());
        assert_eq!(
            preview_upgrade_command(
                AgentKind::Dsh,
                "npm",
                Some(r"C:\Users\u\AppData\Roaming\npm\dsh.cmd"),
                Some(r"C:\Users\u\AppData\Roaming\npm\node_modules\@deepseek-ai\dsh"),
                Some("windows-x64"),
            )
            .as_deref(),
            Some("npm install -g @deepseek-ai/dsh@latest")
        );
    }

    #[test]
    fn running_key_guard_never_double_releases_newer_jobs_lock() {
        let (core, dir) = test_core("lock-owner");
        let key = ("local".to_string(), AgentKind::Codex);

        // Job 1 acquires lock.
        {
            let mut st = lock(&core.inner.agent_upgrades);
            st.running_keys.insert(
                key.clone(),
                ActiveUpgradeLock {
                    job_id: "upg-1".into(),
                    block_working: false,
                },
            );
        }
        let mut g1 = RunningKeyGuard {
            core: core.clone(),
            key: key.clone(),
            job_id: "upg-1".into(),
            completed: false,
        };
        // Normal path releases Job 1 and marks g1 completed.
        {
            let mut st = lock(&core.inner.agent_upgrades);
            assert!(st.release_lock_if_owned(&key, "upg-1"));
        }
        g1.mark_completed();

        // Job 2 acquires the same key BEFORE g1 is dropped (interleaving reproduced!).
        {
            let mut st = lock(&core.inner.agent_upgrades);
            st.running_keys.insert(
                key.clone(),
                ActiveUpgradeLock {
                    job_id: "upg-2".into(),
                    block_working: true,
                },
            );
        }

        // Dropping g1 (and even an uncompleted stale guard for upg-1) MUST NOT touch upg-2!
        drop(g1);
        let stale_uncompleted = RunningKeyGuard {
            core: core.clone(),
            key: key.clone(),
            job_id: "upg-1".into(),
            completed: false,
        };
        drop(stale_uncompleted);

        {
            let st = lock(&core.inner.agent_upgrades);
            assert_eq!(
                st.running_keys.get(&key).map(|l| l.job_id.as_str()),
                Some("upg-2")
            );
        }
        assert!(core.is_upgrade_blocking_sessions("local", AgentKind::Codex));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn suspend_session_if_idle_rejects_session_that_became_working() {
        let (core, dir) = test_core("idle-race");
        let sid = SessionId::new("sess-b");
        let rec = SessionRecord {
            session_id: sid.clone(),
            agent: AgentKind::Codex,
            custom_agent: None,
            pane: Some(PaneId::new("%99")),
            pane_resolution: PaneResolution::Env,
            cwd: Some(dir.to_string_lossy().into_owned()),
            git_root: None,
            model: None,
            effort: None,
            state: SessionState::Working,
            state_since_ms: 10,
            last_event_id: None,
            last_event_ms: 10,
            last_message: None,
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: Some("work:0.0".into()),
            tmux_label: None,
            discovered_only: false,
            transcript_path: None,
            metrics: None,
            host_id: None,
            host_display_name: None,
            mux_kind: None,
            resume_id: Some("res-99".into()),
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        };
        lock(&core.inner.state).sessions.insert(sid.clone(), rec);

        let err = core.suspend_session_if_idle(&sid).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);
        assert!(err.message.contains("idle"));
        assert_eq!(
            lock(&core.inner.state).sessions[&sid].state,
            SessionState::Working
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_upgrade_version_check_rejects_unchanged_stale_version_with_shadow_hint() {
        let err = verify_post_upgrade_version(
            AgentKind::Codex,
            Some("0.170.0"),
            Some("0.170.0"),
            Some("0.177.4"),
            &["/opt/homebrew/bin/codex".to_string()],
        )
        .unwrap_err();
        assert!(err.contains("0.170.0"));
        assert!(err.contains("0.177.4"));
        assert!(err.contains("/opt/homebrew/bin/codex"));

        // Upgraded to target -> ok.
        verify_post_upgrade_version(
            AgentKind::Codex,
            Some("0.170.0"),
            Some("0.177.4"),
            Some("0.177.4"),
            &[],
        )
        .unwrap();

        // No known upstream target (e.g. `agy update` on latest) -> unchanged version is ok.
        verify_post_upgrade_version(AgentKind::Agy, Some("1.5.31"), Some("1.5.31"), None, &[])
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn proxy_prelude_splits_multi_assignment_export_lines_and_strips_comments() {
        let dir = std::env::temp_dir().join(format!(
            "starfane-proxy-prelude-{}",
            starfane_proto::id::new_id("T")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(".zshrc"),
            "export https_proxy=http://127.0.0.1:7890 http_proxy=http://127.0.0.1:7890 all_proxy=\"socks5://127.0.0.1:7890\" NO_PROXY='localhost,*.local' # clash\n",
        )
        .unwrap();
        let fake_cli = dir.join("fake-claude");
        std::fs::write(
            &fake_cli,
            "#!/bin/sh\nprintf 'HTTPS=%s|HTTP=%s|ALL=%s|NO=%s\\n' \"$https_proxy\" \"$http_proxy\" \"$all_proxy\" \"$NO_PROXY\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_cli).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_cli, perms).unwrap();
        }
        let (script, _) = build_agent_upgrade_script(
            AgentKind::Claude,
            "native",
            Some(fake_cli.to_str().unwrap()),
            Some(fake_cli.to_str().unwrap()),
            Some("darwin-arm64"),
            None,
        )
        .unwrap();
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .env("HOME", &dir)
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("ALL_PROXY")
            .env_remove("NO_PROXY")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("all_proxy")
            .env_remove("no_proxy")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "script failed: {stdout}\n{stderr}");
        assert!(
            stdout.contains(
                "HTTPS=http://127.0.0.1:7890|HTTP=http://127.0.0.1:7890|ALL=socks5://127.0.0.1:7890|NO=localhost,*.local"
            ),
            "unexpected proxy values: {stdout}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
