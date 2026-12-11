//! Dynamic machine onboarding, `~/.ssh/config` candidate discovery, non-mutating preflight
//! environment probing, and lossless `toml_edit` persistence for `[[nodes]]`.

use super::{lock, Core};
use crate::config::{NodeConfig, NodeKindConfig, NotifyOwnership, StarfaneConfig};
use crate::nodes::build_single_remote_provider;
use serde::{Deserialize, Deserializer, Serialize};
use starfane_proto::{
    id, ApiError, ErrorCode, HostId, HostKind, HostRecord, HostStatus, SessionState, LOCAL_HOST_ID,
};
use starfane_tmux::ExecTransport;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

/// Process-wide lock serializing read-modify-write mutations on `starfane.toml`.
static CONFIG_FILE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

const PREFLIGHT_POSIX_SCRIPT: &str = r#"
printf '__SF_PF_HOST__=%s\n' "$(hostname 2>/dev/null || uname -n 2>/dev/null || echo unknown)"
printf '__SF_PF_OS__=%s\n' "$(uname -sm 2>/dev/null || echo unknown)"
if command -v tmux >/dev/null 2>&1; then
  printf '__SF_PF_TMUX__=%s\n' "$(tmux -V 2>/dev/null | head -n 1)"
fi
if command -v zellij >/dev/null 2>&1; then
  printf '__SF_PF_ZELLIJ__=%s\n' "$(zellij --version 2>/dev/null | head -n 1)"
fi
AGENTS=""
for ag in claude codex agy dsh; do
  if command -v "$ag" >/dev/null 2>&1; then
    if [ -z "$AGENTS" ]; then AGENTS="$ag"; else AGENTS="$AGENTS,$ag"; fi
  fi
done
printf '__SF_PF_AGENTS__=%s\n' "$AGENTS"
SKILLS_COUNT=0
for d in "$HOME/.agents/skills" "$HOME/.claude/skills" "$HOME/.codex/skills" "$HOME/.gemini/antigravity/skills" "$HOME/.gemini/antigravity-cli/skills" "$HOME/.gemini/config/skills"; do
  if [ -d "$d" ]; then
    for s in "$d"/*/SKILL.md; do
      if [ -f "$s" ]; then
        SKILLS_COUNT=$((SKILLS_COUNT + 1))
      fi
    done
  fi
done
printf '__SF_PF_SKILLS__=%s\n' "$SKILLS_COUNT"
"#;

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SshConfigCandidate {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub proxy_jump: Option<String>,
    pub suggested_id: String,
    pub suggested_display_name: String,
    pub already_added: bool,
    pub existing_host_id: Option<String>,
}

/// Redacted view of a `[[nodes]]` configuration entry safe to return over Admin HTTP APIs
/// (inline Peer `token` is replaced with `has_token: bool`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NodeConfigView {
    pub id: String,
    pub display_name: Option<String>,
    pub kind: NodeKindConfig,
    pub enabled: bool,
    pub ssh_target: String,
    pub ssh_args: Vec<String>,
    pub ssh_bin: String,
    pub connect_timeout_secs: u64,
    pub compression: bool,
    pub push_watch: bool,
    pub tmux_bin: String,
    pub tmux_socket: String,
    pub zellij_enabled: bool,
    pub zellij_bin: String,
    pub claude_bin: String,
    pub codex_bin: String,
    pub agy_bin: String,
    pub dsh_bin: String,
    pub include_shell_panes: bool,
    pub endpoints: Vec<String>,
    pub has_token: bool,
    pub token_env: String,
    pub notify_ownership: Option<NotifyOwnership>,
    pub auto_suspend_idle_mins: Option<u64>,
    pub auto_spawned_idle_suspend_mins: Option<u64>,
    pub auto_spawned_max_awake_idle_per_host: Option<usize>,
    pub auto_spawned_suspended_archive_hours: Option<u64>,
    pub auto_restore_on_reboot: bool,
    pub bridge_provider: String,
    pub exec_cmd: Vec<String>,
    pub push_cmd: Vec<String>,
    pub pull_cmd: Vec<String>,
}

impl From<&NodeConfig> for NodeConfigView {
    fn from(n: &NodeConfig) -> Self {
        Self {
            id: n.id.clone(),
            display_name: n.display_name.clone(),
            kind: n.kind,
            enabled: n.enabled,
            ssh_target: n.ssh_target.clone(),
            ssh_args: n.ssh_args.clone(),
            ssh_bin: n.ssh_bin.clone(),
            connect_timeout_secs: n.connect_timeout_secs,
            compression: n.compression,
            push_watch: n.push_watch,
            tmux_bin: n.tmux_bin.clone(),
            tmux_socket: n.tmux_socket.clone(),
            zellij_enabled: n.zellij_enabled,
            zellij_bin: n.zellij_bin.clone(),
            claude_bin: n.claude_bin.clone(),
            codex_bin: n.codex_bin.clone(),
            agy_bin: n.agy_bin.clone(),
            dsh_bin: n.dsh_bin.clone(),
            include_shell_panes: n.include_shell_panes,
            endpoints: n.endpoints.clone(),
            has_token: !n.token.trim().is_empty(),
            token_env: n.token_env.clone(),
            notify_ownership: n.notify_ownership,
            auto_suspend_idle_mins: n.auto_suspend_idle_mins,
            auto_spawned_idle_suspend_mins: n.auto_spawned_idle_suspend_mins,
            auto_spawned_max_awake_idle_per_host: n.auto_spawned_max_awake_idle_per_host,
            auto_spawned_suspended_archive_hours: n.auto_spawned_suspended_archive_hours,
            auto_restore_on_reboot: n.auto_restore_on_reboot,
            bridge_provider: n.bridge_provider.clone(),
            exec_cmd: n.exec_cmd.clone(),
            push_cmd: n.push_cmd.clone(),
            pull_cmd: n.pull_cmd.clone(),
        }
    }
}

/// Create / update / preflight payload accepted by `/api/hosts*`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct HostMutationInput {
    pub id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub display_name: Option<Option<String>>,
    pub kind: Option<NodeKindConfig>,
    pub enabled: Option<bool>,
    pub ssh_target: Option<String>,
    pub ssh_args: Option<Vec<String>>,
    pub ssh_bin: Option<String>,
    pub connect_timeout_secs: Option<u64>,
    pub compression: Option<bool>,
    pub push_watch: Option<bool>,
    pub tmux_bin: Option<String>,
    pub tmux_socket: Option<String>,
    pub zellij_enabled: Option<bool>,
    pub zellij_bin: Option<String>,
    pub claude_bin: Option<String>,
    pub codex_bin: Option<String>,
    pub agy_bin: Option<String>,
    pub dsh_bin: Option<String>,
    pub include_shell_panes: Option<bool>,
    pub endpoints: Option<Vec<String>>,
    pub token: Option<String>,
    pub clear_token: bool,
    pub token_env: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub notify_ownership: Option<Option<NotifyOwnership>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub auto_suspend_idle_mins: Option<Option<u64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub auto_spawned_idle_suspend_mins: Option<Option<u64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub auto_spawned_max_awake_idle_per_host: Option<Option<usize>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub auto_spawned_suspended_archive_hours: Option<Option<u64>>,
    pub auto_restore_on_reboot: Option<bool>,
    pub bridge_provider: Option<String>,
    pub exec_cmd: Option<Vec<String>>,
    pub push_cmd: Option<Vec<String>>,
    pub pull_cmd: Option<Vec<String>>,
}

impl HostMutationInput {
    fn apply_to(self, base: &NodeConfig) -> NodeConfig {
        let mut out = base.clone();
        if let Some(id) = self.id {
            out.id = id.trim().to_string();
        }
        if let Some(dn) = self.display_name {
            out.display_name = dn.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        }
        if let Some(kind) = self.kind {
            out.kind = kind;
        }
        if let Some(enabled) = self.enabled {
            out.enabled = enabled;
        }
        if let Some(v) = self.ssh_target {
            out.ssh_target = v.trim().to_string();
        }
        if let Some(v) = self.ssh_args {
            out.ssh_args = v
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if let Some(v) = self.ssh_bin {
            out.ssh_bin = v.trim().to_string();
        }
        if let Some(v) = self.connect_timeout_secs {
            out.connect_timeout_secs = v;
        }
        if let Some(v) = self.compression {
            out.compression = v;
        }
        if let Some(v) = self.push_watch {
            out.push_watch = v;
        }
        if let Some(v) = self.tmux_bin {
            let t = v.trim();
            out.tmux_bin = if t.is_empty() {
                "tmux".to_string()
            } else {
                t.to_string()
            };
        }
        if let Some(v) = self.tmux_socket {
            out.tmux_socket = v.trim().to_string();
        }
        if let Some(v) = self.zellij_enabled {
            out.zellij_enabled = v;
        }
        if let Some(v) = self.zellij_bin {
            let t = v.trim();
            out.zellij_bin = if t.is_empty() {
                "zellij".to_string()
            } else {
                t.to_string()
            };
        }
        if let Some(v) = self.claude_bin {
            out.claude_bin = v.trim().to_string();
        }
        if let Some(v) = self.codex_bin {
            out.codex_bin = v.trim().to_string();
        }
        if let Some(v) = self.agy_bin {
            out.agy_bin = v.trim().to_string();
        }
        if let Some(v) = self.dsh_bin {
            out.dsh_bin = v.trim().to_string();
        }
        if let Some(v) = self.include_shell_panes {
            out.include_shell_panes = v;
        }
        if let Some(v) = self.endpoints {
            out.endpoints = v
                .into_iter()
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if self.clear_token {
            out.token.clear();
        } else if let Some(v) = self.token {
            let t = v.trim();
            if !t.is_empty() {
                out.token = t.to_string();
            }
        }
        if let Some(v) = self.token_env {
            out.token_env = v.trim().to_string();
        }
        if let Some(v) = self.notify_ownership {
            out.notify_ownership = v;
        }
        if let Some(v) = self.auto_suspend_idle_mins {
            out.auto_suspend_idle_mins = v;
        }
        if let Some(v) = self.auto_spawned_idle_suspend_mins {
            out.auto_spawned_idle_suspend_mins = v;
        }
        if let Some(v) = self.auto_spawned_max_awake_idle_per_host {
            out.auto_spawned_max_awake_idle_per_host = v;
        }
        if let Some(v) = self.auto_spawned_suspended_archive_hours {
            out.auto_spawned_suspended_archive_hours = v;
        }
        if let Some(v) = self.auto_restore_on_reboot {
            out.auto_restore_on_reboot = v;
        }
        if let Some(v) = self.bridge_provider {
            out.bridge_provider = v.trim().to_string();
        }
        if let Some(v) = self.exec_cmd {
            out.exec_cmd = v
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if let Some(v) = self.push_cmd {
            out.push_cmd = v
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if let Some(v) = self.pull_cmd {
            out.pull_cmd = v
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        out
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HostPreflightReport {
    pub reachable: bool,
    pub kind: NodeKindConfig,
    pub rtt_ms: Option<u64>,
    pub hostname: Option<String>,
    pub os: Option<String>,
    pub tmux_version: Option<String>,
    pub zellij_version: Option<String>,
    pub detected_agents: Vec<String>,
    pub skills_count: Option<usize>,
    pub active_endpoint: Option<String>,
    pub auth_ok: Option<bool>,
    pub peer_version: Option<String>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostMutationResponse {
    pub config: NodeConfigView,
    pub host: Option<HostRecord>,
    pub config_path: String,
}

// ---------------------------------------------------------------------------
// Read-only `~/.ssh/config` parser (never reads private keys)
// ---------------------------------------------------------------------------

pub fn sanitize_host_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let lc = ch.to_ascii_lowercase();
        if lc.is_ascii_alphanumeric() || lc == '.' || lc == '_' || lc == '-' {
            out.push(lc);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() || trimmed == LOCAL_HOST_ID || trimmed == "zj" {
        if trimmed.is_empty() {
            "remote-host".to_string()
        } else {
            format!("host-{trimmed}")
        }
    } else {
        trimmed
    }
}

fn strip_ssh_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn split_ssh_kv(line: &str) -> Option<(&str, &str)> {
    let trimmed = strip_ssh_comment(line).trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    let key = &trimmed[..i];
    let mut rest = trimmed[i..].trim_start();
    if let Some(after_eq) = rest.strip_prefix('=') {
        rest = after_eq.trim_start();
    }
    let val = rest.trim().trim_matches('"');
    if val.is_empty() {
        return None;
    }
    Some((key, val))
}

fn is_valid_ssh_alias(pattern: &str) -> bool {
    let p = pattern.trim();
    if p.is_empty() || p.starts_with('!') || p.contains('*') || p.contains('?') {
        return false;
    }
    let lower = p.to_ascii_lowercase();
    !matches!(lower.as_str(), "localhost" | "127.0.0.1" | "::1")
}

#[derive(Default)]
struct RawSshHostBlock {
    hostname: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    proxy_jump: Option<String>,
}

fn expand_safe_ssh_includes(ssh_dir: &Path, pattern_list: &str) -> Vec<PathBuf> {
    let Ok(canon_ssh_dir) = std::fs::canonicalize(ssh_dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for raw_pat in pattern_list.split_whitespace() {
        let pat = raw_pat.trim_matches('"');
        if pat.is_empty() || pat.contains("..") {
            continue;
        }
        let abs = if let Some(rest) = pat.strip_prefix("~/") {
            match std::env::var_os("HOME") {
                Some(h) => PathBuf::from(h).join(rest),
                None => continue,
            }
        } else if Path::new(pat).is_absolute() {
            PathBuf::from(pat)
        } else {
            ssh_dir.join(pat)
        };
        let parent = abs.parent().unwrap_or(ssh_dir);
        let file_pat = abs.file_name().and_then(|s| s.to_str()).unwrap_or_default();
        if file_pat.is_empty() {
            continue;
        }
        let Ok(canon_parent) = std::fs::canonicalize(parent) else {
            continue;
        };
        if !canon_parent.starts_with(&canon_ssh_dir) {
            continue;
        }
        if !file_pat.contains('*') && !file_pat.contains('?') {
            let candidate = canon_parent.join(file_pat);
            if candidate.is_file() {
                files.push(candidate);
            }
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&canon_parent) else {
            continue;
        };
        let mut matched = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if simple_glob_match(file_pat, name) {
                    matched.push(path);
                }
            }
        }
        matched.sort();
        files.extend(matched);
    }
    files
}

fn simple_glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star_idx, mut match_idx) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn parse_ssh_config_text(
    text: &str,
    ssh_dir: Option<&Path>,
    allow_include: bool,
    order: &mut Vec<String>,
    blocks: &mut HashMap<String, RawSshHostBlock>,
) {
    let mut active_aliases: Vec<String> = Vec::new();
    let mut in_match_block = false;
    for line in text.lines() {
        let Some((key, val)) = split_ssh_kv(line) else {
            continue;
        };
        if key.eq_ignore_ascii_case("Include") {
            if allow_include {
                if let Some(dir) = ssh_dir {
                    for inc_path in expand_safe_ssh_includes(dir, val) {
                        if let Ok(inc_text) = std::fs::read_to_string(&inc_path) {
                            parse_ssh_config_text(&inc_text, Some(dir), false, order, blocks);
                        }
                    }
                }
            }
            continue;
        }
        if key.eq_ignore_ascii_case("Match") {
            active_aliases.clear();
            in_match_block = true;
            continue;
        }
        if key.eq_ignore_ascii_case("Host") {
            in_match_block = false;
            active_aliases.clear();
            for token in val.split_whitespace() {
                if is_valid_ssh_alias(token) {
                    let alias = token.to_string();
                    if !blocks.contains_key(&alias) {
                        order.push(alias.clone());
                        blocks.insert(alias.clone(), RawSshHostBlock::default());
                    }
                    active_aliases.push(alias);
                }
            }
            continue;
        }
        if in_match_block || active_aliases.is_empty() {
            continue;
        }
        for alias in &active_aliases {
            if let Some(entry) = blocks.get_mut(alias) {
                if key.eq_ignore_ascii_case("HostName") && entry.hostname.is_none() {
                    entry.hostname = Some(val.to_string());
                } else if key.eq_ignore_ascii_case("User") && entry.user.is_none() {
                    entry.user = Some(val.to_string());
                } else if key.eq_ignore_ascii_case("Port") && entry.port.is_none() {
                    if let Ok(port) = val.parse::<u16>() {
                        entry.port = Some(port);
                    }
                } else if key.eq_ignore_ascii_case("ProxyJump") && entry.proxy_jump.is_none() {
                    entry.proxy_jump = Some(val.to_string());
                }
            }
        }
    }
}

/// Read-only scan of an SSH config file returning selectable host candidates annotated with
/// `already_added` against `existing_nodes`. Never reads private keys or passwords.
pub fn scan_ssh_config_candidates_from_path(
    config_path: &Path,
    existing_nodes: &[NodeConfig],
) -> Vec<SshConfigCandidate> {
    let Ok(text) = std::fs::read_to_string(config_path) else {
        return Vec::new();
    };
    let mut order = Vec::new();
    let mut blocks = HashMap::new();
    parse_ssh_config_text(&text, config_path.parent(), true, &mut order, &mut blocks);

    let mut out = Vec::with_capacity(order.len());
    for alias in order {
        let Some(b) = blocks.remove(&alias) else {
            continue;
        };
        let suggested_id = sanitize_host_id(&alias);
        let existing_match = existing_nodes.iter().find(|n| {
            let nid = n.id.trim();
            let target = n.ssh_target.trim();
            let target_host = target.rsplit_once('@').map(|(_, h)| h).unwrap_or(target);
            nid.eq_ignore_ascii_case(&suggested_id)
                || nid.eq_ignore_ascii_case(&alias)
                || target.eq_ignore_ascii_case(&alias)
                || target_host.eq_ignore_ascii_case(&alias)
        });
        out.push(SshConfigCandidate {
            suggested_display_name: alias.clone(),
            alias,
            hostname: b.hostname,
            user: b.user,
            port: b.port,
            proxy_jump: b.proxy_jump,
            suggested_id,
            already_added: existing_match.is_some(),
            existing_host_id: existing_match.map(|n| n.id.trim().to_string()),
        });
    }
    out
}

pub fn scan_default_ssh_config_candidates(
    existing_nodes: &[NodeConfig],
) -> Vec<SshConfigCandidate> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let path = PathBuf::from(home).join(".ssh").join("config");
    scan_ssh_config_candidates_from_path(&path, existing_nodes)
}

// ---------------------------------------------------------------------------
// Lossless `toml_edit` persistence for `[[nodes]]`
// ---------------------------------------------------------------------------

fn set_or_remove_str(table: &mut toml_edit::Table, key: &str, val: &str, default_val: &str) {
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed == default_val {
        table.remove(key);
    } else {
        table[key] = toml_edit::value(trimmed);
    }
}

fn set_or_remove_opt_str(table: &mut toml_edit::Table, key: &str, val: &Option<String>) {
    match val.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) => table[key] = toml_edit::value(v),
        None => {
            table.remove(key);
        }
    }
}

fn set_or_remove_str_array(table: &mut toml_edit::Table, key: &str, vals: &[String]) {
    if vals.is_empty() {
        table.remove(key);
    } else {
        let mut arr = toml_edit::Array::new();
        for v in vals {
            arr.push(v.as_str());
        }
        table[key] = toml_edit::value(arr);
    }
}

fn set_or_remove_opt_u64(table: &mut toml_edit::Table, key: &str, val: Option<u64>) {
    match val {
        Some(v) => table[key] = toml_edit::value(v as i64),
        None => {
            table.remove(key);
        }
    }
}

fn set_or_remove_bool_when_non_default(
    table: &mut toml_edit::Table,
    key: &str,
    val: bool,
    default_val: bool,
) {
    if val == default_val {
        table.remove(key);
    } else {
        table[key] = toml_edit::value(val);
    }
}

fn write_node_into_toml_table(table: &mut toml_edit::Table, node: &NodeConfig) {
    let def = NodeConfig::default();
    table["id"] = toml_edit::value(node.id.trim());
    set_or_remove_opt_str(table, "display_name", &node.display_name);
    let kind_str = match node.kind {
        NodeKindConfig::Ssh => "ssh",
        NodeKindConfig::Peer => "peer",
        NodeKindConfig::Bridge => "bridge",
    };
    table["kind"] = toml_edit::value(kind_str);
    set_or_remove_bool_when_non_default(table, "enabled", node.enabled, def.enabled);

    set_or_remove_str(table, "ssh_target", &node.ssh_target, "");
    set_or_remove_str_array(table, "ssh_args", &node.ssh_args);
    set_or_remove_str(table, "ssh_bin", &node.ssh_bin, "");
    if node.connect_timeout_secs == def.connect_timeout_secs {
        table.remove("connect_timeout_secs");
    } else {
        table["connect_timeout_secs"] = toml_edit::value(node.connect_timeout_secs as i64);
    }
    set_or_remove_bool_when_non_default(table, "compression", node.compression, def.compression);
    set_or_remove_bool_when_non_default(table, "push_watch", node.push_watch, def.push_watch);
    set_or_remove_str(table, "tmux_bin", &node.tmux_bin, &def.tmux_bin);
    set_or_remove_str(table, "tmux_socket", &node.tmux_socket, "");
    set_or_remove_bool_when_non_default(
        table,
        "zellij_enabled",
        node.zellij_enabled,
        def.zellij_enabled,
    );
    set_or_remove_str(table, "zellij_bin", &node.zellij_bin, &def.zellij_bin);
    set_or_remove_str(table, "claude_bin", &node.claude_bin, "");
    set_or_remove_str(table, "codex_bin", &node.codex_bin, "");
    set_or_remove_str(table, "agy_bin", &node.agy_bin, "");
    set_or_remove_str(table, "dsh_bin", &node.dsh_bin, "");
    set_or_remove_bool_when_non_default(
        table,
        "include_shell_panes",
        node.include_shell_panes,
        def.include_shell_panes,
    );
    set_or_remove_str_array(table, "endpoints", &node.endpoints);
    set_or_remove_str(table, "token", &node.token, "");
    set_or_remove_str(table, "token_env", &node.token_env, "");
    match node.notify_ownership {
        Some(NotifyOwnership::Hub) => table["notify_ownership"] = toml_edit::value("hub"),
        Some(NotifyOwnership::NodeLocal) => {
            table["notify_ownership"] = toml_edit::value("node_local")
        }
        None => {
            table.remove("notify_ownership");
        }
    }
    set_or_remove_opt_u64(table, "auto_suspend_idle_mins", node.auto_suspend_idle_mins);
    set_or_remove_opt_u64(
        table,
        "auto_spawned_idle_suspend_mins",
        node.auto_spawned_idle_suspend_mins,
    );
    set_or_remove_opt_u64(
        table,
        "auto_spawned_max_awake_idle_per_host",
        node.auto_spawned_max_awake_idle_per_host.map(|v| v as u64),
    );
    set_or_remove_opt_u64(
        table,
        "auto_spawned_suspended_archive_hours",
        node.auto_spawned_suspended_archive_hours,
    );
    set_or_remove_bool_when_non_default(
        table,
        "auto_restore_on_reboot",
        node.auto_restore_on_reboot,
        def.auto_restore_on_reboot,
    );
    set_or_remove_str(table, "bridge_provider", &node.bridge_provider, "");
    set_or_remove_str_array(table, "exec_cmd", &node.exec_cmd);
    set_or_remove_str_array(table, "push_cmd", &node.push_cmd);
    set_or_remove_str_array(table, "pull_cmd", &node.pull_cmd);
}

fn backup_and_write_toml(config_path: &Path, rendered: &str) -> Result<(), ApiError> {
    let parsed: StarfaneConfig = toml::from_str(rendered)
        .map_err(|e| ApiError::bad_request(format!("updated config failed TOML parse: {e}")))?;
    parsed
        .validate()
        .map_err(|e| ApiError::bad_request(format!("updated config failed validation: {e}")))?;

    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            ApiError::internal(format!(
                "create config parent dir {}: {e}",
                parent.display()
            ))
        })?;
    }
    if config_path.exists() {
        let mut bak = config_path.as_os_str().to_os_string();
        bak.push(".bak");
        let bak_path = PathBuf::from(bak);
        if let Err(e) = std::fs::copy(config_path, &bak_path) {
            log::warn!(
                "failed to create backup {} before writing {}: {e}",
                bak_path.display(),
                config_path.display()
            );
        }
    }
    crate::store::write_private(config_path, rendered.as_bytes())
        .map_err(|e| ApiError::internal(format!("write config {}: {e}", config_path.display())))
}

pub fn upsert_node_in_toml(config_path: &Path, node: &NodeConfig) -> Result<(), ApiError> {
    node.validate().map_err(ApiError::bad_request)?;
    let _guard = CONFIG_FILE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let existing = match std::fs::read_to_string(config_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(ApiError::internal(format!(
                "read config {}: {e}",
                config_path.display()
            )));
        }
    };
    let mut doc: toml_edit::DocumentMut = existing.parse().map_err(|e| {
        ApiError::bad_request(format!(
            "existing config {} is not valid TOML: {e}",
            config_path.display()
        ))
    })?;

    if !doc.contains_key("nodes") {
        doc["nodes"] = toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
    }
    let arr = doc["nodes"]
        .as_array_of_tables_mut()
        .ok_or_else(|| ApiError::bad_request("config key 'nodes' is not an array of tables"))?;

    let target_id = node.id.trim();
    let mut found = false;
    for tbl in arr.iter_mut() {
        if tbl
            .get("id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id.trim() == target_id)
        {
            write_node_into_toml_table(tbl, node);
            found = true;
            break;
        }
    }
    if !found {
        let mut tbl = toml_edit::Table::new();
        write_node_into_toml_table(&mut tbl, node);
        arr.push(tbl);
    }

    let rendered = doc.to_string();
    backup_and_write_toml(config_path, &rendered)
}

pub fn delete_node_in_toml(config_path: &Path, node_id: &str) -> Result<bool, ApiError> {
    let target_id = node_id.trim();
    let _guard = CONFIG_FILE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let existing = match std::fs::read_to_string(config_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(ApiError::internal(format!(
                "read config {}: {e}",
                config_path.display()
            )));
        }
    };
    let mut doc: toml_edit::DocumentMut = existing.parse().map_err(|e| {
        ApiError::bad_request(format!(
            "existing config {} is not valid TOML: {e}",
            config_path.display()
        ))
    })?;

    let Some(arr) = doc
        .get_mut("nodes")
        .and_then(|i| i.as_array_of_tables_mut())
    else {
        return Ok(false);
    };
    let mut remove_indices = Vec::new();
    for (idx, tbl) in arr.iter().enumerate() {
        if tbl
            .get("id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| id.trim() == target_id)
        {
            remove_indices.push(idx);
        }
    }
    if remove_indices.is_empty() {
        return Ok(false);
    }
    for idx in remove_indices.into_iter().rev() {
        arr.remove(idx);
    }
    if arr.is_empty() {
        doc.remove("nodes");
    }

    let rendered = doc.to_string();
    backup_and_write_toml(config_path, &rendered)?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Non-mutating Preflight Probe (SSH / Peer / Bridge)
// ---------------------------------------------------------------------------

fn parse_posix_preflight_stdout(stdout: &str, report: &mut HostPreflightReport) {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(v) = trimmed.strip_prefix("__SF_PF_HOST__=") {
            let s = v.trim();
            if !s.is_empty() {
                report.hostname = Some(s.to_string());
            }
        } else if let Some(v) = trimmed.strip_prefix("__SF_PF_OS__=") {
            let s = v.trim();
            if !s.is_empty() {
                report.os = Some(s.to_string());
            }
        } else if let Some(v) = trimmed.strip_prefix("__SF_PF_TMUX__=") {
            let s = v.trim();
            if !s.is_empty() {
                report.tmux_version = Some(s.to_string());
            }
        } else if let Some(v) = trimmed.strip_prefix("__SF_PF_ZELLIJ__=") {
            let s = v.trim();
            if !s.is_empty() {
                report.zellij_version = Some(s.to_string());
            }
        } else if let Some(v) = trimmed.strip_prefix("__SF_PF_AGENTS__=") {
            let agents: Vec<String> = v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            report.detected_agents = agents;
        } else if let Some(v) = trimmed.strip_prefix("__SF_PF_SKILLS__=") {
            if let Ok(n) = v.trim().parse::<usize>() {
                report.skills_count = Some(n);
            }
        }
    }
    if report.tmux_version.is_none() && report.zellij_version.is_none() {
        report
            .warnings
            .push("远端未检测到 tmux 或 zellij，无法管理终端会话".to_string());
    }
    if report.detected_agents.is_empty() {
        report
            .warnings
            .push("远端 PATH 中未检测到 claude / codex / agy / dsh".to_string());
    }
}

async fn preflight_ssh_node(node: &NodeConfig) -> HostPreflightReport {
    let mut report = HostPreflightReport {
        reachable: false,
        kind: NodeKindConfig::Ssh,
        rtt_ms: None,
        hostname: None,
        os: None,
        tmux_version: None,
        zellij_version: None,
        detected_agents: Vec::new(),
        skills_count: None,
        active_endpoint: Some(node.ssh_target.trim().to_string()),
        auth_ok: None,
        peer_version: None,
        warnings: Vec::new(),
        error: None,
    };
    let target = node.ssh_target.trim();
    if target.is_empty() {
        report.error = Some("ssh_target 不能为空".to_string());
        return report;
    }

    let ssh_bin = node
        .ssh_bin_override()
        .or_else(|| {
            std::env::var("STARFANE_SSH_BIN")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "ssh".to_string());
    let connect_timeout = node.effective_connect_timeout_secs().clamp(2, 15);
    let total_timeout = Duration::from_secs((connect_timeout + 6).clamp(8, 20));
    let script = format!(
        "{}\n{}",
        starfane_tmux::REMOTE_SHELL_ENV_BOOTSTRAP,
        PREFLIGHT_POSIX_SCRIPT
    );

    let start = Instant::now();
    let mut cmd = tokio::process::Command::new(&ssh_bin);
    cmd.arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg("ControlMaster=no")
        .arg("-o")
        .arg("ControlPath=none")
        .arg("-o")
        .arg(format!("ConnectTimeout={connect_timeout}"))
        .arg("-o")
        .arg("StrictHostKeyChecking=accept-new");
    if node.compression {
        cmd.arg("-o").arg("Compression=yes");
    }
    for arg in &node.ssh_args {
        cmd.arg(arg);
    }
    cmd.arg("--")
        .arg(target)
        .arg("sh")
        .arg("-s")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            report.error = Some(format!("无法启动 {ssh_bin}: {e}"));
            return report;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(script.as_bytes()).await;
    }
    let output = match tokio::time::timeout(total_timeout, child.wait_with_output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            report.error = Some(format!("SSH 进程异常退出: {e}"));
            return report;
        }
        Err(_) => {
            report.error = Some(format!("SSH 探测超时（>{}s）", total_timeout.as_secs()));
            return report;
        }
    };
    let elapsed_ms = start.elapsed().as_millis() as u64;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        report.error = Some(if stderr.is_empty() {
            format!("SSH 退出码 {:?}", output.status.code())
        } else {
            stderr
        });
        return report;
    }

    report.reachable = true;
    report.rtt_ms = Some(elapsed_ms);
    report.auth_ok = Some(true);
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_posix_preflight_stdout(&stdout, &mut report);
    report
}

async fn preflight_peer_node(node: &NodeConfig) -> HostPreflightReport {
    let mut report = HostPreflightReport {
        reachable: false,
        kind: NodeKindConfig::Peer,
        rtt_ms: None,
        hostname: None,
        os: None,
        tmux_version: None,
        zellij_version: None,
        detected_agents: Vec::new(),
        skills_count: None,
        active_endpoint: None,
        auth_ok: None,
        peer_version: None,
        warnings: Vec::new(),
        error: None,
    };
    if node.endpoints.is_empty() {
        if !node.ssh_target.trim().is_empty() {
            report.warnings.push(
                "仅配置了 ssh_target（无直连 endpoints），将通过 SSH 隧道探测目标可达性"
                    .to_string(),
            );
            let mut ssh_rep = preflight_ssh_node(node).await;
            ssh_rep.kind = NodeKindConfig::Peer;
            ssh_rep.warnings.extend(report.warnings);
            return ssh_rep;
        }
        report.error = Some("Peer 节点需要至少一个 endpoints URL 或 ssh_target".to_string());
        return report;
    }

    let resolved_token = if !node.token.trim().is_empty() {
        Some(node.token.trim().to_string())
    } else if !node.token_env.trim().is_empty() {
        match std::env::var(node.token_env.trim()) {
            Ok(v) if !v.trim().is_empty() => Some(v.trim().to_string()),
            _ => {
                report
                    .warnings
                    .push(format!("环境变量 {} 未设置或为空", node.token_env.trim()));
                None
            }
        }
    } else {
        None
    };

    let timeout = Duration::from_secs(node.effective_connect_timeout_secs().clamp(3, 12));
    let mut last_err = None;
    for raw_ep in &node.endpoints {
        let ep = raw_ep.trim().trim_end_matches('/');
        if ep.is_empty() {
            continue;
        }
        let health_url = format!("{ep}/api/health");
        let start = Instant::now();
        match crate::http_client::shared_http_client()
            .request_bytes("GET", &health_url, &[], None, timeout, 64 * 1024, true)
            .await
        {
            Ok(resp) if (200..300).contains(&resp.status) => {
                report.reachable = true;
                report.rtt_ms = Some(start.elapsed().as_millis() as u64);
                report.active_endpoint = Some(ep.to_string());
                if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
                    if let Some(ver) = json
                        .pointer("/data/version")
                        .or_else(|| json.get("version"))
                        .and_then(|v| v.as_str())
                    {
                        report.peer_version = Some(ver.to_string());
                    }
                }
                // Verify bearer auth against `/api/hosts` when token is provided (or detect whether auth is required).
                let hosts_url = format!("{ep}/api/hosts");
                let mut hdrs = Vec::new();
                if let Some(ref tok) = resolved_token {
                    hdrs.push(("Authorization".to_string(), format!("Bearer {tok}")));
                }
                match crate::http_client::shared_http_client()
                    .request_bytes("GET", &hosts_url, &hdrs, None, timeout, 128 * 1024, true)
                    .await
                {
                    Ok(hresp) if (200..300).contains(&hresp.status) => {
                        report.auth_ok = Some(true);
                        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&hresp.body) {
                            if let Some(arr) = json.get("data").and_then(|v| v.as_array()) {
                                if let Some(local_host) = arr.iter().find(|h| {
                                    h.get("id").and_then(|v| v.as_str()) == Some(LOCAL_HOST_ID)
                                }) {
                                    if let Some(name) =
                                        local_host.get("display_name").and_then(|v| v.as_str())
                                    {
                                        report.hostname = Some(name.to_string());
                                    }
                                    if let Some(ags) = local_host
                                        .get("available_agents")
                                        .and_then(|v| v.as_array())
                                    {
                                        report.detected_agents = ags
                                            .iter()
                                            .filter_map(|v| v.as_str().map(str::to_string))
                                            .collect();
                                    }
                                }
                            }
                        }
                    }
                    Ok(hresp) if hresp.status == 401 || hresp.status == 403 => {
                        report.auth_ok = Some(false);
                        report.warnings.push(format!(
                            "Peer 鉴权失败（HTTP {}），请检查 token / token_env",
                            hresp.status
                        ));
                    }
                    Ok(hresp) => {
                        report
                            .warnings
                            .push(format!("Peer /api/hosts 返回 HTTP {}", hresp.status));
                    }
                    Err(e) => {
                        report
                            .warnings
                            .push(format!("Peer /api/hosts 校验异常: {e}"));
                    }
                }
                return report;
            }
            Ok(resp) => {
                last_err = Some(format!("{ep}: HTTP {}", resp.status));
            }
            Err(e) => {
                last_err = Some(format!("{ep}: {e}"));
            }
        }
    }
    report.error = last_err.or_else(|| Some("无可用 Peer endpoint".to_string()));
    report
}

async fn preflight_bridge_node(node: &NodeConfig) -> HostPreflightReport {
    let mut report = HostPreflightReport {
        reachable: false,
        kind: NodeKindConfig::Bridge,
        rtt_ms: None,
        hostname: None,
        os: None,
        tmux_version: None,
        zellij_version: None,
        detected_agents: Vec::new(),
        skills_count: None,
        active_endpoint: Some(
            node.normalized_bridge_provider()
                .unwrap_or("custom")
                .to_string(),
        ),
        auth_ok: None,
        peer_version: None,
        warnings: Vec::new(),
        error: None,
    };
    if node.exec_cmd.is_empty() {
        report.error = Some("Bridge 节点需要配置 exec_cmd 命令模板".to_string());
        return report;
    }
    let provider_name = match node.normalized_bridge_provider() {
        Ok(p) => p,
        Err(e) => {
            report.error = Some(e);
            return report;
        }
    };
    let timeout_secs = node.effective_connect_timeout_secs().clamp(3, 15);
    let exec =
        crate::bridge_node::BridgeExec::new(provider_name, node.exec_cmd.clone(), timeout_secs);
    let script = format!(
        "{}\n{}",
        starfane_tmux::REMOTE_SHELL_ENV_BOOTSTRAP,
        PREFLIGHT_POSIX_SCRIPT
    );
    let total_timeout = Duration::from_secs((timeout_secs + 6).clamp(8, 20));
    let start = Instant::now();
    let res =
        tokio::task::spawn_blocking(move || exec.run_shell_bytes(&script, None, total_timeout))
            .await;
    let elapsed_ms = start.elapsed().as_millis() as u64;
    match res {
        Ok(Ok(out)) if out.success() => {
            report.reachable = true;
            report.rtt_ms = Some(elapsed_ms);
            report.auth_ok = Some(true);
            let stdout = String::from_utf8_lossy(&out.stdout);
            parse_posix_preflight_stdout(&stdout, &mut report);
        }
        Ok(Ok(out)) => {
            let stderr = out.stderr.trim().to_string();
            report.error = Some(if stderr.is_empty() {
                format!("Bridge 命令退出码 {:?}", out.exit_code)
            } else {
                stderr
            });
        }
        Ok(Err(e)) => {
            report.error = Some(format!("Bridge 执行失败: {e}"));
        }
        Err(e) => {
            report.error = Some(format!("Bridge 任务异常: {e}"));
        }
    }
    report
}

// ---------------------------------------------------------------------------
// Core admin methods (dynamic hot-reload + TOML persistence)
// ---------------------------------------------------------------------------

impl Core {
    pub fn list_node_config_views(&self) -> Vec<NodeConfigView> {
        self.node_configs_snapshot()
            .iter()
            .map(NodeConfigView::from)
            .collect()
    }

    pub fn list_ssh_config_candidates(&self) -> Vec<SshConfigCandidate> {
        let existing = self.node_configs_snapshot();
        scan_default_ssh_config_candidates(&existing)
    }

    pub async fn preflight_host_config(
        &self,
        input: HostMutationInput,
    ) -> Result<HostPreflightReport, ApiError> {
        let base = input
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|id| self.node_config_for(id))
            .unwrap_or_default();
        let mut candidate = input.apply_to(&base);
        if candidate.id.trim().is_empty() {
            candidate.id = "preflight-check".to_string();
        }
        candidate.enabled = true;
        candidate.validate().map_err(ApiError::bad_request)?;
        let report = match candidate.kind {
            NodeKindConfig::Ssh => preflight_ssh_node(&candidate).await,
            NodeKindConfig::Peer => preflight_peer_node(&candidate).await,
            NodeKindConfig::Bridge => preflight_bridge_node(&candidate).await,
        };
        Ok(report)
    }

    fn build_provider_for_node(
        &self,
        node: &NodeConfig,
    ) -> Option<(HostId, Arc<dyn crate::nodes::NodeProvider>)> {
        build_single_remote_provider(
            node,
            &self.inner.state_dir,
            Arc::clone(&self.inner.shared_remote_mirror),
            Arc::clone(&self.inner.transcript_index),
            Some((
                Arc::clone(&self.inner.sse_subscribers),
                Arc::clone(&self.inner.sse_wake),
            )),
        )
    }

    fn initial_host_record_for_node(
        &self,
        hid: &HostId,
        node: &NodeConfig,
        provider: &dyn crate::nodes::NodeProvider,
        st: &super::state::State,
    ) -> HostRecord {
        let display = node
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| st.host_display_names.get(hid).cloned())
            .unwrap_or_else(|| provider.default_display_name().to_string());
        let kind = provider.kind();
        let auto_suspend_idle_mins = match kind {
            HostKind::Local | HostKind::Ssh => {
                let m = node
                    .auto_suspend_idle_mins
                    .unwrap_or(self.inner.cfg.discovery.auto_suspend_idle_mins);
                (m > 0).then_some(m)
            }
            HostKind::Peer => None,
        };
        let count = st
            .sessions
            .values()
            .filter(|s| {
                !s.is_subagent
                    && s.state != SessionState::Ended
                    && s.effective_host_id() == hid.as_str()
            })
            .count();
        HostRecord {
            id: hid.clone(),
            display_name: display,
            kind,
            status: HostStatus::Offline,
            active_endpoint: None,
            last_seen_ms: None,
            error: None,
            session_count: count,
            rtt_ms: None,
            sync_ms: None,
            next_retry_ms: None,
            retry_paused: false,
            has_ssh_target: node.kind == NodeKindConfig::Ssh || !node.ssh_target.trim().is_empty(),
            auto_suspend_idle_mins,
            available_agents: Vec::new(),
        }
    }

    pub async fn add_host_config(
        &self,
        input: HostMutationInput,
    ) -> Result<HostMutationResponse, ApiError> {
        let node = input.apply_to(&NodeConfig::default());
        node.validate().map_err(ApiError::bad_request)?;
        let node_id = node.id.trim().to_string();
        if self.node_config_for(&node_id).is_some()
            || self.has_remote_provider(&HostId::new(&node_id))
        {
            return Err(ApiError::new(
                ErrorCode::Conflict,
                format!("host {node_id:?} already exists"),
            ));
        }

        upsert_node_in_toml(&self.inner.config_path, &node)?;

        {
            let mut cfgs = Self::write_rw(&self.inner.node_configs);
            cfgs.push(node.clone());
        }

        let hid = HostId::new(&node_id);
        let host_record = self.activate_or_deactivate_host_runtime(&hid, &node);

        self.audit(
            "web",
            serde_json::json!({
                "action": "add_host",
                "host_id": node_id,
                "kind": node.kind,
                "enabled": node.enabled,
            }),
        );

        Ok(HostMutationResponse {
            config: NodeConfigView::from(&node),
            host: host_record,
            config_path: self.inner.config_path.display().to_string(),
        })
    }

    pub async fn update_host_config(
        &self,
        host_id: &str,
        mut input: HostMutationInput,
    ) -> Result<HostMutationResponse, ApiError> {
        let trimmed = host_id.trim();
        if trimmed.is_empty() || trimmed == LOCAL_HOST_ID {
            return Err(ApiError::bad_request("cannot modify the local host entry"));
        }
        let existing = self
            .node_config_for(trimmed)
            .ok_or_else(|| ApiError::not_found(format!("unknown host config {trimmed}")))?;
        input.id = Some(existing.id.trim().to_string());
        let updated = input.apply_to(&existing);
        updated.validate().map_err(ApiError::bad_request)?;

        upsert_node_in_toml(&self.inner.config_path, &updated)?;

        {
            let mut cfgs = Self::write_rw(&self.inner.node_configs);
            if let Some(slot) = cfgs.iter_mut().find(|n| n.id.trim() == trimmed) {
                *slot = updated.clone();
            } else {
                cfgs.push(updated.clone());
            }
        }

        let hid = HostId::new(trimmed);
        let host_record = self.activate_or_deactivate_host_runtime(&hid, &updated);

        self.audit(
            "web",
            serde_json::json!({
                "action": "update_host",
                "host_id": trimmed,
                "kind": updated.kind,
                "enabled": updated.enabled,
            }),
        );

        Ok(HostMutationResponse {
            config: NodeConfigView::from(&updated),
            host: host_record,
            config_path: self.inner.config_path.display().to_string(),
        })
    }

    pub async fn delete_host_config(&self, host_id: &str) -> Result<serde_json::Value, ApiError> {
        let trimmed = host_id.trim();
        if trimmed.is_empty() || trimmed == LOCAL_HOST_ID {
            return Err(ApiError::bad_request("cannot delete the local host"));
        }
        let hid = HostId::new(trimmed);
        let existed_in_mem =
            self.node_config_for(trimmed).is_some() || self.has_remote_provider(&hid);
        let deleted_from_toml = delete_node_in_toml(&self.inner.config_path, trimmed)?;
        if !existed_in_mem && !deleted_from_toml {
            return Err(ApiError::not_found(format!("unknown host {trimmed}")));
        }

        self.cancel_remote_supervisor(&hid);
        {
            let mut cfgs = Self::write_rw(&self.inner.node_configs);
            cfgs.retain(|n| n.id.trim() != trimmed);
        }
        Self::write_rw(&self.inner.remote_nodes).remove(&hid);
        Self::write_rw(&self.inner.remote_wake).remove(&hid);

        let now_ms = id::now_ms();
        let ended_sessions = {
            let mut st = lock(&self.inner.state);
            st.hosts.remove(&hid);
            st.host_display_names.remove(&hid);
            let mut ended = Vec::new();
            for s in st.sessions.values_mut() {
                if s.effective_host_id() == trimmed && s.state != SessionState::Ended {
                    s.state = SessionState::Ended;
                    super::state::clear_tmux_binding(s);
                    s.state_since_ms = now_ms;
                    s.last_event_ms = now_ms;
                    ended.push(s.clone());
                }
            }
            ended
        };

        self.mark_dirty();
        for s in ended_sessions {
            self.publish_session(s);
        }
        self.refresh_attention();

        self.audit(
            "web",
            serde_json::json!({
                "action": "delete_host",
                "host_id": trimmed,
            }),
        );

        Ok(serde_json::json!({
            "deleted": true,
            "host_id": trimmed,
            "config_path": self.inner.config_path.display().to_string(),
        }))
    }

    fn activate_or_deactivate_host_runtime(
        &self,
        hid: &HostId,
        node: &NodeConfig,
    ) -> Option<HostRecord> {
        // Always stop any previous supervisor for this host before replacing provider.
        self.cancel_remote_supervisor(hid);

        if let Some((built_id, provider)) = self.build_provider_for_node(node) {
            let wake = Arc::new(Notify::new());
            Self::write_rw(&self.inner.remote_nodes).insert(built_id.clone(), provider.clone());
            Self::write_rw(&self.inner.remote_wake).insert(built_id.clone(), wake.clone());

            let rec = {
                let mut st = lock(&self.inner.state);
                if let Some(dn) = node
                    .display_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    st.host_display_names
                        .insert(built_id.clone(), dn.to_string());
                }
                let rec =
                    self.initial_host_record_for_node(&built_id, node, provider.as_ref(), &st);
                st.hosts.insert(built_id.clone(), rec.clone());
                rec
            };
            self.mark_dirty();
            self.publish_host(rec.clone());
            if self.inner.supervisors_started.load(Ordering::Acquire) {
                self.spawn_single_remote_supervisor(built_id, wake);
            }
            Some(rec)
        } else {
            // Disabled node: tear down live provider and mark offline/remove active host card.
            Self::write_rw(&self.inner.remote_nodes).remove(hid);
            Self::write_rw(&self.inner.remote_wake).remove(hid);
            let mut st = lock(&self.inner.state);
            let removed = st.hosts.remove(hid);
            drop(st);
            if removed.is_some() {
                self.mark_dirty();
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DaemonConfig;

    fn fresh_temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("starfane_{tag}_{}", id::new_id("T")));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn ssh_config_scanner_filters_wildcards_supports_include_and_marks_added() {
        let root = fresh_temp_dir("ssh_scan");
        let ssh_dir = root.join(".ssh");
        let conf_d = ssh_dir.join("config.d");
        std::fs::create_dir_all(&conf_d).unwrap();

        std::fs::write(
            ssh_dir.join("config"),
            r#"
# Global comment
Include config.d/*.conf
Include /etc/passwd

Host *
    ServerAliveInterval 30

Host localhost 127.0.0.1 !blocked
    User root

Host gpu-box-01 gpu-alias
    HostName 10.0.0.8
    User ubuntu
    Port 2222
    ProxyJump bastion # inline comment

Match host prod-*
    User ops
"#,
        )
        .unwrap();

        std::fs::write(
            conf_d.join("work.conf"),
            r#"
Host mac-xiling
    HostName=192.168.1.50
    User=wujie
"#,
        )
        .unwrap();

        let existing = vec![NodeConfig {
            id: "mac-xiling".into(),
            kind: NodeKindConfig::Ssh,
            ssh_target: "mac-xiling".into(),
            ..NodeConfig::default()
        }];

        let candidates = scan_ssh_config_candidates_from_path(&ssh_dir.join("config"), &existing);
        let aliases: Vec<&str> = candidates.iter().map(|c| c.alias.as_str()).collect();
        assert_eq!(aliases, vec!["mac-xiling", "gpu-box-01", "gpu-alias"]);

        let mac = &candidates[0];
        assert!(mac.already_added);
        assert_eq!(mac.existing_host_id.as_deref(), Some("mac-xiling"));
        assert_eq!(mac.hostname.as_deref(), Some("192.168.1.50"));
        assert_eq!(mac.user.as_deref(), Some("wujie"));

        let gpu = &candidates[1];
        assert!(!gpu.already_added);
        assert_eq!(gpu.hostname.as_deref(), Some("10.0.0.8"));
        assert_eq!(gpu.user.as_deref(), Some("ubuntu"));
        assert_eq!(gpu.port, Some(2222));
        assert_eq!(gpu.proxy_jump.as_deref(), Some("bastion"));
        assert_eq!(gpu.suggested_id, "gpu-box-01");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lossless_toml_upsert_and_delete_preserves_comments_and_other_sections() {
        let root = fresh_temp_dir("toml_edit");
        let cfg_path = root.join("starfane.toml");
        let original = r#"# User top-level comment
[web]
bind = "127.0.0.1"
port = 7878 # keep port comment

[[nodes]]
id = "existing-box"
kind = "ssh"
ssh_target = "existing-box"
"#;
        std::fs::write(&cfg_path, original).unwrap();

        let added = NodeConfig {
            id: "gpu-new".into(),
            display_name: Some("GPU Server".into()),
            kind: NodeKindConfig::Ssh,
            ssh_target: "ubuntu@10.0.0.9".into(),
            connect_timeout_secs: 8,
            ..NodeConfig::default()
        };
        upsert_node_in_toml(&cfg_path, &added).unwrap();

        let text = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(text.contains("# User top-level comment"));
        assert!(text.contains("# keep port comment"));
        assert!(text.contains("gpu-new"));
        assert!(cfg_path.with_file_name("starfane.toml.bak").exists());

        let parsed: StarfaneConfig = toml::from_str(&text).unwrap();
        parsed.validate().unwrap();
        assert_eq!(parsed.nodes.len(), 2);
        assert_eq!(parsed.nodes[1].id, "gpu-new");
        assert_eq!(parsed.nodes[1].display_name.as_deref(), Some("GPU Server"));

        // Update existing node in place
        let mut updated = added.clone();
        updated.display_name = Some("GPU Updated".into());
        upsert_node_in_toml(&cfg_path, &updated).unwrap();
        let parsed2: StarfaneConfig =
            toml::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(parsed2.nodes.len(), 2);
        assert_eq!(
            parsed2.nodes[1].display_name.as_deref(),
            Some("GPU Updated")
        );

        // Delete newly added node
        assert!(delete_node_in_toml(&cfg_path, "gpu-new").unwrap());
        let final_text = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(final_text.contains("# User top-level comment"));
        let parsed3: StarfaneConfig = toml::from_str(&final_text).unwrap();
        assert_eq!(parsed3.nodes.len(), 1);
        assert_eq!(parsed3.nodes[0].id, "existing-box");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn core_dynamic_add_update_delete_hot_reloads_and_preserves_peer_token() {
        let root = fresh_temp_dir("core_dyn_hosts");
        let cfg_path = root.join("starfane.toml");
        let daemon_cfg = DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("starfaned.sock"),
            config: StarfaneConfig::default(),
            web_dir: None,
            foreground: true,
        };
        let core = Core::new_with_config_path(&daemon_cfg, Some(cfg_path.clone())).unwrap();
        assert!(core.remote_nodes_empty());

        let res = core
            .add_host_config(HostMutationInput {
                id: Some("peer-lab".into()),
                display_name: Some(Some("Lab Peer".into())),
                kind: Some(NodeKindConfig::Peer),
                endpoints: Some(vec!["http://10.0.0.22:7878".into()]),
                token: Some("super-secret-token".into()),
                ..HostMutationInput::default()
            })
            .await
            .unwrap();
        assert!(res.config.has_token);
        assert!(core.has_remote_host("peer-lab"));
        assert!(core.hosts().iter().any(|h| h.id.as_str() == "peer-lab"));

        // Duplicate id must conflict
        let dup_err = core
            .add_host_config(HostMutationInput {
                id: Some("peer-lab".into()),
                kind: Some(NodeKindConfig::Ssh),
                ssh_target: Some("peer-lab".into()),
                ..HostMutationInput::default()
            })
            .await
            .unwrap_err();
        assert_eq!(dup_err.code, ErrorCode::Conflict);

        // Update display_name without sending token -> existing token preserved!
        let upd = core
            .update_host_config(
                "peer-lab",
                HostMutationInput {
                    display_name: Some(Some("Lab Peer Renamed".into())),
                    ..HostMutationInput::default()
                },
            )
            .await
            .unwrap();
        assert!(upd.config.has_token);
        assert_eq!(
            core.node_config_for("peer-lab").unwrap().token,
            "super-secret-token"
        );

        // Delete removes provider, config, and host record
        core.delete_host_config("peer-lab").await.unwrap();
        assert!(!core.has_remote_host("peer-lab"));
        assert!(core.node_config_for("peer-lab").is_none());
        assert!(!core.hosts().iter().any(|h| h.id.as_str() == "peer-lab"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
