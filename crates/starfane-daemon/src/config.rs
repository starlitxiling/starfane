//! User config (`~/.config/starfane/config.toml`, contracts §7.1) and project
//! team config (`<root>/.starfane/team.toml`, architecture §3.4).

use serde::{Deserialize, Serialize};
use starfane_proto::{PipelineOptions, PlaybookKind, ReviewDepth, StageBinding, StageKind};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

pub const DEFAULT_EASYTIER_CIDR: &str = "10.144.144.0/24";
/// Unassigned, non-ephemeral default Web console port (distinct from 7878/8080/3000 collisions).
pub const DEFAULT_WEB_PORT: u16 = 27418;
/// Default Web console display language configured at deployment (`"zh"` or `"en"`).
pub const DEFAULT_WEB_LANG: &str = "zh";

/// Optional extra scoped API token (e.g. read-only viewer or peer federation client).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScopedTokenConfig {
    pub label: String,
    pub token: String,
    pub token_env: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebConfig {
    pub bind: String,
    pub port: u16,
    /// When `true` (default), every `/api/*` route requires the per-start token (or a configured scoped token).
    /// When `false`, token checks are skipped and connections are strictly gated by `AccessGate`
    /// (loopback + `allowed_cidrs` + enabled presets).
    pub auth_enabled: bool,
    /// Legacy preset flag: allow EasyTier peer IPs and `Host`/`Origin` headers matching `easytier_cidrs`.
    pub allow_easytier: bool,
    /// Allowed EasyTier IPv4 CIDRs (defaults to `["10.144.144.0/24"]`).
    pub easytier_cidrs: Vec<String>,
    /// Legacy preset flag: allow Tailscale (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`, `*.ts.net`).
    pub allow_tailscale: bool,
    /// Optional explicit ZeroTier subnet CIDRs allowed when `"zerotier"` preset is enabled.
    pub zerotier_cidrs: Vec<String>,
    /// Optional explicit WireGuard subnet CIDRs allowed when `"wireguard"` preset is enabled.
    pub wireguard_cidrs: Vec<String>,
    /// Network-agnostic peer IP CIDRs (IPv4 and IPv6, e.g. `"10.144.144.0/24"`, `"fd00::/8"`).
    pub allowed_cidrs: Vec<String>,
    /// Network-agnostic allowed `Host`/`Origin` hostnames or `*.suffix` wildcards
    /// (e.g. `"console.example.com"`, `"*.ts.net"`). Supports reverse-proxy ports (80/443/omitted).
    pub allowed_hosts: Vec<String>,
    /// Named network presets (`"easytier"`, `"tailscale"`, `"zerotier"`, `"wireguard"`,
    /// `"headscale"`, `"frp"`, `"cloudflare_tunnel"`).
    pub presets: Vec<String>,
    /// Optional extra scoped tokens (supports `read_only = true` viewer tokens or peer tokens).
    pub scoped_tokens: Vec<ScopedTokenConfig>,
    /// Optional terminal monospace font family prepended in the Web console (e.g. `"JetBrainsMono Nerd Font"`).
    pub terminal_font: String,
    /// Web console UI display language fixed at deployment (`"zh"` | `"en"`, defaults to `"zh"`).
    pub lang: String,
}
impl Default for WebConfig {
    fn default() -> Self {
        WebConfig {
            bind: "127.0.0.1".into(),
            port: DEFAULT_WEB_PORT,
            auth_enabled: true,
            allow_easytier: true,
            easytier_cidrs: vec![DEFAULT_EASYTIER_CIDR.into()],
            allow_tailscale: false,
            zerotier_cidrs: Vec::new(),
            wireguard_cidrs: Vec::new(),
            allowed_cidrs: Vec::new(),
            allowed_hosts: Vec::new(),
            presets: Vec::new(),
            scoped_tokens: Vec::new(),
            terminal_font: String::new(),
            lang: DEFAULT_WEB_LANG.into(),
        }
    }
}

/// Parse an IPv4 or IPv6 CIDR (or bare IP address → `/32` or `/128`).
pub fn parse_ip_cidr(raw: &str) -> Result<(IpAddr, u8), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("CIDR cannot be empty".into());
    }
    if let Some((ip_str, prefix_str)) = trimmed.split_once('/') {
        let ip = ip_str
            .trim()
            .parse::<IpAddr>()
            .map_err(|e| format!("invalid IP address {ip_str:?}: {e}"))?;
        let prefix = prefix_str
            .trim()
            .parse::<u8>()
            .map_err(|e| format!("invalid CIDR prefix {prefix_str:?}: {e}"))?;
        let max_prefix = match ip {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if prefix > max_prefix {
            return Err(format!(
                "CIDR prefix {prefix} out of range (0..={max_prefix})"
            ));
        }
        Ok((ip, prefix))
    } else {
        let ip = trimmed
            .parse::<IpAddr>()
            .map_err(|e| format!("invalid IP address {trimmed:?}: {e}"))?;
        let max_prefix = match ip {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        Ok((ip, max_prefix))
    }
}

/// Parse an IPv4 CIDR (`"10.144.144.0/24"`) or bare IPv4 address (`"10.144.144.3"` → `/32`).
pub fn parse_ipv4_cidr(raw: &str) -> Result<(Ipv4Addr, u8), String> {
    match parse_ip_cidr(raw)? {
        (IpAddr::V4(ip), prefix) => Ok((ip, prefix)),
        (IpAddr::V6(_), _) => Err(format!("expected IPv4 CIDR, got IPv6 {raw:?}")),
    }
}

/// True when `ip` matches any valid IPv4 CIDR/address in `cidrs`.
pub fn ipv4_in_cidrs(ip: Ipv4Addr, cidrs: &[String]) -> bool {
    let ip_bits = u32::from(ip);
    cidrs.iter().any(|entry| {
        let Ok((net_ip, prefix)) = parse_ipv4_cidr(entry) else {
            return false;
        };
        let mask = if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - prefix)
        };
        (ip_bits & mask) == (u32::from(net_ip) & mask)
    })
}

/// True when `ip` matches an IPv6 CIDR `(net, prefix)`.
pub fn ipv6_in_cidr(ip: Ipv6Addr, net: Ipv6Addr, prefix: u8) -> bool {
    let mask = if prefix == 0 {
        0u128
    } else {
        u128::MAX << (128 - prefix)
    };
    (u128::from(ip) & mask) == (u128::from(net) & mask)
}

impl WebConfig {
    /// Normalize configured deployment language to canonical `"zh"` or `"en"`.
    pub fn normalized_lang(&self) -> Result<&'static str, String> {
        let lower = self.lang.trim().to_ascii_lowercase();
        match lower.as_str() {
            "" | "zh" | "zh-cn" | "zh_cn" => Ok("zh"),
            "en" | "en-us" | "en_us" => Ok("en"),
            _ => Err(format!(
                "invalid web.lang {:?} (supported: zh, en)",
                self.lang
            )),
        }
    }

    /// Effective canonical language (`"zh"` or `"en"`), falling back to `"zh"` if unset.
    pub fn effective_lang(&self) -> &'static str {
        self.normalized_lang().unwrap_or(DEFAULT_WEB_LANG)
    }

    /// True when the deployed Web UI is configured for English (`web.lang = "en"`).
    pub fn is_en(&self) -> bool {
        self.effective_lang() == "en"
    }

    /// Validate `web` config fields (`lang`, `easytier_cidrs`, `zerotier_cidrs`, `wireguard_cidrs`,
    /// `allowed_cidrs`, `presets`, `allowed_hosts`, and reverse-tunnel `auth_enabled` guard).
    pub fn validate(&self) -> Result<(), String> {
        self.normalized_lang()?;
        for cidr in &self.easytier_cidrs {
            parse_ipv4_cidr(cidr)
                .map_err(|e| format!("invalid web.easytier_cidrs entry {cidr:?}: {e}"))?;
        }
        for cidr in &self.zerotier_cidrs {
            let (_, prefix) = parse_ip_cidr(cidr)
                .map_err(|e| format!("invalid web.zerotier_cidrs entry {cidr:?}: {e}"))?;
            if prefix == 0 {
                return Err(format!(
                    "invalid web.zerotier_cidrs entry {cidr:?}: wildcard /0 CIDR is not allowed"
                ));
            }
        }
        for cidr in &self.wireguard_cidrs {
            let (_, prefix) = parse_ip_cidr(cidr)
                .map_err(|e| format!("invalid web.wireguard_cidrs entry {cidr:?}: {e}"))?;
            if prefix == 0 {
                return Err(format!(
                    "invalid web.wireguard_cidrs entry {cidr:?}: wildcard /0 CIDR is not allowed"
                ));
            }
        }
        for cidr in &self.allowed_cidrs {
            parse_ip_cidr(cidr)
                .map_err(|e| format!("invalid web.allowed_cidrs entry {cidr:?}: {e}"))?;
        }
        for preset in &self.presets {
            let p = preset.trim().to_ascii_lowercase();
            if !matches!(
                p.as_str(),
                "easytier"
                    | "tailscale"
                    | "zerotier"
                    | "wireguard"
                    | "headscale"
                    | "frp"
                    | "cloudflare_tunnel"
            ) {
                return Err(format!(
                    "unknown web.presets entry {preset:?} (supported: easytier, tailscale, zerotier, wireguard, headscale, frp, cloudflare_tunnel)"
                ));
            }
            if matches!(p.as_str(), "frp" | "cloudflare_tunnel") && !self.auth_enabled {
                return Err(format!(
                    "web.presets entry {preset:?} requires web.auth_enabled = true (refusing to expose an unauthenticated control plane over a reverse tunnel)"
                ));
            }
        }
        for host in &self.allowed_hosts {
            let h = host.trim();
            if h.is_empty() || h.contains('/') || h.contains('@') || h.contains(char::is_whitespace)
            {
                return Err(format!("invalid web.allowed_hosts entry {host:?}"));
            }
        }
        Ok(())
    }
}

fn default_feishu_unread_to_inbox_after_secs() -> u64 {
    600
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifyConfig {
    pub watch_window_secs: u64,
    pub escalate_after_secs: u64,
    pub away_digest_after_secs: u64,
    pub cooldown_secs: u64,
    /// Seconds after a Feishu turn-complete push before an unread reply escalates to the Web Inbox (`0` disables).
    #[serde(default = "default_feishu_unread_to_inbox_after_secs")]
    pub feishu_unread_to_inbox_after_secs: u64,
}
impl Default for NotifyConfig {
    fn default() -> Self {
        NotifyConfig {
            watch_window_secs: 90,
            escalate_after_secs: 180,
            away_digest_after_secs: 600,
            cooldown_secs: 120,
            feishu_unread_to_inbox_after_secs: 600,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GateSection {
    pub user_inactive_secs: u64,
    pub paste_settle_ms: u64,
    pub ack_timeout_ms: u64,
    pub max_pointer_len: usize,
}
impl Default for GateSection {
    fn default() -> Self {
        GateSection {
            user_inactive_secs: 15,
            paste_settle_ms: 250,
            ack_timeout_ms: 4000,
            max_pointer_len: 300,
        }
    }
}

/// Granularity at which chat/topic threads map to terminal workspaces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadScope {
    #[default]
    Pane,
    Window,
    Session,
}

/// Strategy for rendering oversized (>10k char / >card budget) notifications.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverflowMode {
    #[default]
    Web,
    Doc,
    Attachment,
    Cards,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeishuConfig {
    pub enabled: bool,
    pub lark_cli: String,
    pub chat_id: String,
    pub allow_open_ids: Vec<String>,
    pub allow_chat_ids: Vec<String>,
    /// Enable topic-group anchor cards (`1 pane = 1 topic`) with live card `patch` updates.
    pub topic_mode: bool,
    /// Thread grouping granularity (`pane`, `window`, or `session`).
    pub thread_scope: ThreadScope,
    /// Oversized output overflow strategy (`web`, `doc`, `attachment`, or `cards`).
    pub overflow_mode: OverflowMode,
    /// Optional reachable Web console base URL (e.g. EasyTier IP `http://10.144.144.2:7878`).
    pub web_base_url: String,
    /// Optional parent folder or wiki node token when `overflow_mode = "doc"`.
    pub doc_parent_token: String,
    /// Route unrecognised free-text P2P messages to a dedicated local fallback Agent session.
    pub p2p_fallback_enabled: bool,
    /// Agent kind for the P2P fallback session (`"agy"`, `"claude"`, or `"codex"`).
    pub p2p_fallback_agent: String,
    /// Working directory for the P2P fallback session (defaults to `$HOME` when empty).
    pub p2p_fallback_cwd: String,
    /// Dedicated tmux session name for the P2P fallback session.
    pub p2p_fallback_tmux_session: String,
    /// Automatically `@mention` configured users in Feishu topic/thread replies so Feishu
    /// triggers push alerts and `@我` badges even when users have not followed the topic.
    #[serde(default = "default_true")]
    pub mention_in_topic_replies: bool,
    /// Explicit Feishu `open_id`s (or `"all"`) to `@mention` in topic/thread replies;
    /// when empty, falls back to `allow_open_ids`.
    #[serde(default)]
    pub mention_open_ids: Vec<String>,
}

fn default_doc_kind() -> String {
    "doc".to_string()
}

/// Custom internal / self-hosted documentation domain rule under `[[docs.custom_domains]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomDocDomainConfig {
    pub provider: String,
    pub host: String,
    pub path_prefix: String,
    #[serde(default = "default_doc_kind")]
    pub kind: String,
    pub label: String,
}

impl Default for CustomDocDomainConfig {
    fn default() -> Self {
        Self {
            provider: String::new(),
            host: String::new(),
            path_prefix: String::new(),
            kind: default_doc_kind(),
            label: String::new(),
        }
    }
}

/// Optional async title resolver settings for `[docs.feishu_resolver]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeishuDocResolverConfig {
    /// `None` (default) = auto-enable only when `[feishu]` or an enabled `[[notifiers]] kind = "feishu"` exists;
    /// `Some(true)` = always enable; `Some(false)` = never resolve titles via `lark-cli`.
    pub enabled: Option<bool>,
    pub lark_cli: String,
    pub profile: String,
}

/// Provider-agnostic conversation-pinned document extraction & title resolution config (`[docs]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DocsConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Empty = all built-in + custom providers enabled; non-empty = allowlisted provider IDs.
    pub providers: Vec<String>,
    pub custom_domains: Vec<CustomDocDomainConfig>,
    pub feishu_resolver: FeishuDocResolverConfig,
}

impl Default for DocsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            providers: Vec::new(),
            custom_domains: Vec::new(),
            feishu_resolver: FeishuDocResolverConfig::default(),
        }
    }
}

impl DocsConfig {
    pub fn validate(&self) -> Result<(), String> {
        for (idx, p) in self.providers.iter().enumerate() {
            let trimmed = p.trim();
            if trimmed.is_empty()
                || !trimmed
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            {
                return Err(format!(
                    "invalid [docs].providers[{idx}] {p:?}: must match [A-Za-z0-9_-]+"
                ));
            }
        }
        for (idx, rule) in self.custom_domains.iter().enumerate() {
            let host = rule.host.trim();
            if host.is_empty()
                || host.contains("://")
                || host.contains('/')
                || host.chars().any(char::is_whitespace)
            {
                return Err(format!(
                    "invalid [[docs.custom_domains]][{idx}].host {:?}: must be hostname or *.suffix without scheme/path",
                    rule.host
                ));
            }
            let prov = rule.provider.trim();
            if prov.is_empty()
                || !prov
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
            {
                return Err(format!(
                    "invalid [[docs.custom_domains]][{idx}].provider {:?}: must be non-empty [a-z0-9_-]",
                    rule.provider
                ));
            }
            let kind = rule.kind.trim();
            if !kind.is_empty()
                && !kind
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            {
                return Err(format!(
                    "invalid [[docs.custom_domains]][{idx}].kind {:?}: must match [A-Za-z0-9_-]+",
                    rule.kind
                ));
            }
            let pfx = rule.path_prefix.trim();
            if pfx.contains("://") || pfx.contains("..") || pfx.chars().any(char::is_whitespace) {
                return Err(format!(
                    "invalid [[docs.custom_domains]][{idx}].path_prefix {:?}: must not contain scheme, whitespace, or '..'",
                    rule.path_prefix
                ));
            }
        }
        Ok(())
    }
}
impl Default for FeishuConfig {
    fn default() -> Self {
        FeishuConfig {
            enabled: false,
            lark_cli: "lark-cli".into(),
            chat_id: String::new(),
            allow_open_ids: Vec::new(),
            allow_chat_ids: Vec::new(),
            topic_mode: true,
            thread_scope: ThreadScope::Pane,
            overflow_mode: OverflowMode::Web,
            web_base_url: String::new(),
            doc_parent_token: String::new(),
            p2p_fallback_enabled: true,
            p2p_fallback_agent: "agy".into(),
            p2p_fallback_cwd: String::new(),
            p2p_fallback_tmux_session: "starfane-p2p".into(),
            mention_in_topic_replies: true,
            mention_open_ids: Vec::new(),
        }
    }
}

/// Validate a single Feishu mention ID (`open_id` or `"all"`): non-empty ASCII alphanumeric,
/// `.`, `_`, or `-` only (no whitespace, control chars, `<`, `>`, or quotes).
pub fn is_valid_feishu_mention_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

impl FeishuConfig {
    /// Validate `[feishu]` configuration fields (`mention_open_ids`).
    pub fn validate(&self) -> Result<(), String> {
        for raw in &self.mention_open_ids {
            let trimmed = raw.trim();
            if !is_valid_feishu_mention_id(trimmed) {
                return Err(format!(
                    "invalid feishu.mention_open_ids entry {raw:?} (must be non-empty ASCII alphanumeric, '.', '_', or '-' only)"
                ));
            }
        }
        Ok(())
    }

    /// Effective Feishu `open_id`s (or `"all"`) to `@mention` in topic/thread replies.
    /// Returns empty when `mention_in_topic_replies` is `false`; otherwise prefers non-empty
    /// trimmed `mention_open_ids` and falls back to non-empty trimmed `allow_open_ids`.
    pub fn effective_topic_mention_ids(&self) -> Vec<String> {
        if !self.mention_in_topic_replies {
            return Vec::new();
        }
        let clean = |list: &[String]| -> Vec<String> {
            let mut seen = std::collections::HashSet::new();
            let mut out = Vec::new();
            for raw in list {
                let trimmed = raw.trim();
                if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                    out.push(trimmed.to_string());
                }
            }
            out
        };
        let explicit = clean(&self.mention_open_ids);
        if !explicit.is_empty() {
            explicit
        } else {
            clean(&self.allow_open_ids)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecoveryConfig {
    /// Master toggle for transient error classification & recovery tracking.
    pub enabled: bool,
    /// Guarded auto-`continue` when a transient recoverable API/stream error occurs.
    pub auto_continue: bool,
    /// Delay schedule (seconds) per retry attempt; clamps to last entry if fewer than `max_retries`.
    pub backoff_secs: Vec<u64>,
    /// Maximum consecutive auto-`continue` attempts per failure streak before circuit-breaking.
    pub max_retries: u32,
    /// Hourly rolling budget of auto-`continue` injections per session.
    pub max_retries_per_hour: u32,
    /// Pointer text injected into the idle prompt when auto-recovering (default `"continue"`).
    pub continue_text: String,
    /// Whether to emit an initial Feishu / notifier alert as soon as auto-retry is scheduled.
    pub notify_on_retry: bool,
    /// Eligible agent kinds (lowercase: `"agy"`, `"claude"`, `"codex"`, `"dsh"`).
    pub agents: Vec<String>,
}

impl Default for RecoveryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_continue: true,
            backoff_secs: vec![8, 25],
            max_retries: 2,
            max_retries_per_hour: 6,
            continue_text: "continue".to_string(),
            notify_on_retry: true,
            agents: vec![
                "agy".to_string(),
                "claude".to_string(),
                "codex".to_string(),
                "dsh".to_string(),
            ],
        }
    }
}

impl RecoveryConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_retries > 5 {
            return Err(format!(
                "invalid [recovery].max_retries {}: must be <= 5",
                self.max_retries
            ));
        }
        if self.max_retries_per_hour > 30 {
            return Err(format!(
                "invalid [recovery].max_retries_per_hour {}: must be <= 30",
                self.max_retries_per_hour
            ));
        }
        if self.auto_continue && self.max_retries > 0 {
            if self.backoff_secs.is_empty() {
                return Err("invalid [recovery].backoff_secs: must not be empty".to_string());
            }
            for &s in &self.backoff_secs {
                if !(3..=600).contains(&s) {
                    return Err(format!(
                        "invalid [recovery].backoff_secs entry {s}: must be in 3..=600"
                    ));
                }
            }
        }
        let trimmed = self.continue_text.trim();
        let ch_count = trimmed.chars().count();
        if trimmed.is_empty()
            || ch_count > 120
            || trimmed.contains(['\n', '\r'])
            || trimmed.chars().any(char::is_control)
            || starfane_tmux::is_bare_slash_command(trimmed)
        {
            return Err(format!(
                "invalid [recovery].continue_text {:?}: must be a safe single-line non-slash prompt (1..=120 chars)",
                self.continue_text
            ));
        }
        for raw in &self.agents {
            let norm = raw.trim().to_ascii_lowercase();
            if !matches!(norm.as_str(), "agy" | "claude" | "codex" | "dsh") {
                return Err(format!(
                    "invalid [recovery].agents entry {raw:?}: expected one of \"agy\", \"claude\", \"codex\", \"dsh\""
                ));
            }
        }
        Ok(())
    }

    pub fn allows_agent(&self, agent: starfane_proto::AgentKind) -> bool {
        let target = agent.as_str();
        self.agents
            .iter()
            .any(|raw| raw.trim().eq_ignore_ascii_case(target))
    }

    pub fn backoff_ms_for_attempt(&self, attempt_zero_based: u32) -> u64 {
        let secs = if self.backoff_secs.is_empty() {
            8
        } else {
            let idx = (attempt_zero_based as usize).min(self.backoff_secs.len() - 1);
            self.backoff_secs[idx]
        };
        secs.clamp(3, 600).saturating_mul(1000)
    }

    pub fn normalized_continue_text(&self) -> String {
        let t = self.continue_text.trim();
        if t.is_empty() {
            "continue".to_string()
        } else {
            t.to_string()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PathsConfig {
    pub claude: String,
    pub codex: String,
    pub agy: String,
    pub dsh: String,
    pub tmux: String,
    pub zellij: String,
    pub mutagen: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ZellijConfig {
    /// Auto-discover and operate Zellij (>= 0.44) sessions alongside tmux (gracefully skipped if absent).
    pub enabled: bool,
}

impl Default for ZellijConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Ownership scope for notification delivery (Split Ownership model).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyOwnership {
    /// Only deliver notifications for sessions local to this daemon (default; keeps work credentials isolated).
    #[default]
    NodeLocal,
    /// Deliver on the hub (for SSH zero-install hosts or explicitly hub-routed sessions).
    Hub,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifierKind {
    Feishu,
    Telegram,
    Discord,
    Slack,
    Wecom,
    Qq,
    Webhook,
    Macos,
}

impl NotifierKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Feishu => "feishu",
            Self::Telegram => "telegram",
            Self::Discord => "discord",
            Self::Slack => "slack",
            Self::Wecom => "wecom",
            Self::Qq => "qq",
            Self::Webhook => "webhook",
            Self::Macos => "macos",
        }
    }
}

fn deserialize_opt_string_or_int<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptStringOrInt;
    impl<'de> serde::de::Visitor<'de> for OptStringOrInt {
        type Value = Option<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a string or integer")
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(OptStringOrInt)
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }
    }

    deserializer.deserialize_option(OptStringOrInt)
}

/// Opt-in pluggable notification channel configured in `~/.config/starfane/config.toml` (`[[notifiers]]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifierConfig {
    pub id: String,
    pub kind: NotifierKind,
    pub enabled: bool,
    pub ownership: NotifyOwnership,
    /// Optional `lark-cli --profile <name>` profile for multi-tenant Feishu accounts.
    pub profile: String,
    pub lark_cli: String,
    pub chat_id: String,
    pub allow_open_ids: Vec<String>,
    pub allow_chat_ids: Vec<String>,
    /// Bot token for Telegram or Slack Web API (prefer `bot_token_env` so tokens stay out of config files).
    pub bot_token: String,
    pub bot_token_env: String,
    /// Optional forum/topic thread ID: positive integer for Telegram `message_thread_id`,
    /// or snowflake/string ID appended as `?thread_id=...` for Discord webhooks.
    #[serde(default, deserialize_with = "deserialize_opt_string_or_int")]
    pub thread_id: Option<String>,
    /// Optional API base URL override (Telegram defaults to `https://api.telegram.org`,
    /// Slack Web API defaults to `https://slack.com/api`).
    pub api_base_url: Option<String>,
    /// Incoming Webhook URL for Discord, Slack, or generic Webhook (prefer `webhook_url_env`).
    pub webhook_url: Option<String>,
    /// Env var name holding the Incoming Webhook URL for Discord, Slack, or generic Webhook.
    pub webhook_url_env: Option<String>,
    /// Optional Discord webhook display username (defaults to `"starfane"`).
    pub username: Option<String>,
    /// Slack Web API `chat.postMessage` target channel ID or name (e.g. `"C01234567"` or `"#ops"`).
    pub channel: Option<String>,
    /// Optional WeCom Group Robot `mentioned_list` (user IDs or `"@all"`).
    pub mentioned_list: Vec<String>,
    /// Optional WeCom Group Robot `mentioned_mobile_list` (mobile numbers or `"@all"`).
    pub mentioned_mobile_list: Vec<String>,
    /// Optional QQ OneBot v11 target group ID (accepts string or integer in TOML).
    #[serde(default, deserialize_with = "deserialize_opt_string_or_int")]
    pub group_id: Option<String>,
    /// Optional QQ OneBot v11 target private user ID (accepts string or integer in TOML).
    #[serde(default, deserialize_with = "deserialize_opt_string_or_int")]
    pub user_id: Option<String>,
    /// Generic webhook endpoint URL (backward-compatible primary field for `kind = "webhook"`).
    pub url: String,
    /// Env var holding an optional webhook Bearer/secret header value.
    pub secret_env: String,
    /// Optional extra HTTP headers sent by `kind = "webhook"` requests.
    pub headers: BTreeMap<String, String>,
    /// Optional macOS notification sound name (e.g. `"Glass"`).
    pub sound: String,
    /// Thread grouping granularity (`pane`, `window`, or `session`).
    pub thread_scope: ThreadScope,
    /// Oversized output overflow strategy (`web`, `doc`, `attachment`, or `cards`).
    pub overflow_mode: OverflowMode,
    /// Optional reachable Web console base URL for deep links on oversized notices.
    pub web_base_url: String,
    /// Enable bidirectional IM control-plane (Slack Socket Mode / Discord Gateway v10).
    pub interactive: bool,
    /// Test isolation mode: never auto-broadcast existing/new sessions unless explicitly bound,
    /// spawned from IM, or matching `test_tmux_sessions`.
    pub silent: bool,
    /// Slack Socket Mode app-level token (`xapp-...`; prefer `app_token_env`).
    pub app_token: String,
    /// Env var holding Slack Socket Mode app-level token (`xapp-...`).
    pub app_token_env: String,
    /// Discord Forum Channel ID for 1-pane-per-post session threads (`type = 15`).
    #[serde(default, deserialize_with = "deserialize_opt_string_or_int")]
    pub forum_channel_id: Option<String>,
    /// Optional WebSocket gateway URL override (Discord Gateway URL or local test WSS mock).
    pub gateway_url: Option<String>,
    /// Optional IM user IDs mentioned on urgent approval/attention events.
    pub mention_user_ids: Vec<String>,
    /// Optional allowlist of IM user IDs permitted to send commands/inputs (empty = workspace/channel members).
    pub allow_user_ids: Vec<String>,
    /// Explicit tmux session names allowed through when `silent = true` (test isolation).
    pub test_tmux_sessions: Vec<String>,
    /// Optional dotenv file path (e.g. `~/.config/starfane/im-test.env`) checked when process env
    /// does not set `bot_token_env` / `app_token_env` / `webhook_url_env` (e.g. inside launchd).
    pub env_file: Option<String>,
}

impl Default for NotifierConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            kind: NotifierKind::Webhook,
            enabled: true,
            ownership: NotifyOwnership::NodeLocal,
            profile: String::new(),
            lark_cli: "lark-cli".into(),
            chat_id: String::new(),
            allow_open_ids: Vec::new(),
            allow_chat_ids: Vec::new(),
            bot_token: String::new(),
            bot_token_env: String::new(),
            thread_id: None,
            api_base_url: None,
            webhook_url: None,
            webhook_url_env: None,
            username: None,
            channel: None,
            mentioned_list: Vec::new(),
            mentioned_mobile_list: Vec::new(),
            group_id: None,
            user_id: None,
            url: String::new(),
            secret_env: String::new(),
            headers: BTreeMap::new(),
            sound: String::new(),
            thread_scope: ThreadScope::Pane,
            overflow_mode: OverflowMode::Web,
            web_base_url: String::new(),
            interactive: false,
            silent: false,
            app_token: String::new(),
            app_token_env: String::new(),
            forum_channel_id: None,
            gateway_url: None,
            mention_user_ids: Vec::new(),
            allow_user_ids: Vec::new(),
            test_tmux_sessions: Vec::new(),
            env_file: None,
        }
    }
}

fn validate_ws_url(label: &str, raw: &str) -> Result<(), String> {
    let url = raw.trim();
    if url.is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "{label} {url:?} contains whitespace or control characters"
        ));
    }
    if !(url.starts_with("wss://") || url.starts_with("ws://")) {
        return Err(format!("{label} {url:?} must start with wss:// or ws://"));
    }
    Ok(())
}

fn validate_http_url(label: &str, raw: &str) -> Result<(), String> {
    let url = raw.trim();
    if url.is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!(
            "{label} cannot contain whitespace or control characters"
        ));
    }
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| format!("{label} must start with http:// or https://"))?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.starts_with(':') {
        return Err(format!("{label} must include a valid host"));
    }
    Ok(())
}

fn validate_env_var_name(label: &str, raw: &str) -> Result<(), String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    let mut chars = name.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !first_ok || !rest_ok {
        return Err(format!(
            "{label} {name:?} must be a valid environment variable name ([A-Za-z_][A-Za-z0-9_]*)"
        ));
    }
    Ok(())
}

fn validate_no_control_chars(label: &str, raw: &str) -> Result<(), String> {
    if raw.chars().any(char::is_control) {
        return Err(format!("{label} cannot contain control characters"));
    }
    Ok(())
}

impl NotifierConfig {
    /// Parse `thread_id` as a positive Telegram `message_thread_id`.
    pub fn telegram_thread_id(&self) -> Result<Option<i64>, String> {
        let Some(raw) = self.thread_id.as_deref() else {
            return Ok(None);
        };
        let t = raw.trim();
        if t.is_empty() {
            return Err(format!(
                "telegram notifier {:?} thread_id cannot be empty",
                self.id.trim()
            ));
        }
        let parsed = t.parse::<i64>().map_err(|_| {
            format!(
                "telegram notifier {:?} thread_id {t:?} must be a positive integer",
                self.id.trim()
            )
        })?;
        if parsed <= 0 {
            return Err(format!(
                "telegram notifier {:?} thread_id {parsed} must be > 0",
                self.id.trim()
            ));
        }
        Ok(Some(parsed))
    }

    /// Parse a positive QQ OneBot v11 `group_id` or `user_id` integer.
    pub fn parse_positive_u64_field(
        &self,
        field: &str,
        value: Option<&str>,
    ) -> Result<Option<u64>, String> {
        let Some(raw) = value else {
            return Ok(None);
        };
        let t = raw.trim();
        if t.is_empty() {
            return Err(format!(
                "qq notifier {:?} {field} cannot be empty",
                self.id.trim()
            ));
        }
        let parsed = t.parse::<u64>().map_err(|_| {
            format!(
                "qq notifier {:?} {field} {t:?} must be a positive integer",
                self.id.trim()
            )
        })?;
        if parsed == 0 {
            return Err(format!(
                "qq notifier {:?} {field} must be > 0",
                self.id.trim()
            ));
        }
        Ok(Some(parsed))
    }

    pub fn validate(&self) -> Result<(), String> {
        let id = self.id.trim();
        if id.is_empty() || id.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(format!(
                "invalid notifiers[].id {id:?} (must be non-empty without whitespace or control characters)"
            ));
        }
        if !self.enabled {
            return Ok(());
        }

        let has_inline_token = !self.bot_token.trim().is_empty();
        let has_env_token = !self.bot_token_env.trim().is_empty();
        if has_inline_token
            && self
                .bot_token
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!(
                "notifier {id:?} bot_token cannot contain whitespace or control characters"
            ));
        }
        if has_env_token {
            validate_env_var_name(
                &format!("notifier {id:?} bot_token_env"),
                &self.bot_token_env,
            )?;
        }

        let has_inline_app_token = !self.app_token.trim().is_empty();
        let has_env_app_token = !self.app_token_env.trim().is_empty();
        if has_inline_app_token
            && self
                .app_token
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(format!(
                "notifier {id:?} app_token cannot contain whitespace or control characters"
            ));
        }
        if has_env_app_token {
            validate_env_var_name(
                &format!("notifier {id:?} app_token_env"),
                &self.app_token_env,
            )?;
        }
        if let Some(ref raw_gw) = self.gateway_url {
            validate_ws_url(&format!("notifier {id:?} gateway_url"), raw_gw)?;
        }
        if let Some(ref raw_env_file) = self.env_file {
            let clean = raw_env_file.trim();
            if clean.is_empty() {
                return Err(format!("notifier {id:?} env_file cannot be empty"));
            }
            validate_no_control_chars(&format!("notifier {id:?} env_file"), clean)?;
        }
        if let Some(ref fid) = self.forum_channel_id {
            let f = fid.trim();
            if f.is_empty()
                || !f
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(format!(
                    "notifier {id:?} forum_channel_id {fid:?} must be non-empty ASCII [A-Za-z0-9_-]"
                ));
            }
        }
        for (list_name, items) in [
            ("mention_user_ids", &self.mention_user_ids),
            ("allow_user_ids", &self.allow_user_ids),
            ("test_tmux_sessions", &self.test_tmux_sessions),
        ] {
            for item in items {
                let s = item.trim();
                if s.is_empty() {
                    return Err(format!(
                        "notifier {id:?} {list_name} cannot contain empty entries"
                    ));
                }
                validate_no_control_chars(&format!("notifier {id:?} {list_name}"), s)?;
            }
        }

        if let Some(ref raw_base) = self.api_base_url {
            validate_http_url(&format!("notifier {id:?} api_base_url"), raw_base)?;
        }
        if let Some(ref raw_hook) = self.webhook_url {
            validate_http_url(&format!("notifier {id:?} webhook_url"), raw_hook)?;
        }
        if let Some(ref raw_hook_env) = self.webhook_url_env {
            validate_env_var_name(&format!("notifier {id:?} webhook_url_env"), raw_hook_env)?;
        }

        match self.kind {
            NotifierKind::Feishu => {
                validate_no_control_chars(
                    &format!("feishu notifier {id:?} lark_cli"),
                    &self.lark_cli,
                )?;
                validate_no_control_chars(
                    &format!("feishu notifier {id:?} profile"),
                    &self.profile,
                )?;
                validate_no_control_chars(
                    &format!("feishu notifier {id:?} chat_id"),
                    &self.chat_id,
                )?;
                if (id != "feishu-default" || !self.profile.trim().is_empty())
                    && self.chat_id.trim().is_empty()
                {
                    return Err(format!("feishu notifier {id:?} requires non-empty chat_id"));
                }
            }
            NotifierKind::Telegram => {
                if !has_inline_token && !has_env_token {
                    return Err(format!(
                        "telegram notifier {id:?} requires bot_token or bot_token_env"
                    ));
                }
                if self.chat_id.trim().is_empty() {
                    return Err(format!(
                        "telegram notifier {id:?} requires non-empty chat_id"
                    ));
                }
                validate_no_control_chars(
                    &format!("telegram notifier {id:?} chat_id"),
                    &self.chat_id,
                )?;
                self.telegram_thread_id()?;
            }
            NotifierKind::Discord => {
                let has_hook = self
                    .webhook_url
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let has_hook_env = self
                    .webhook_url_env
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let has_bot_token = has_inline_token || has_env_token;
                if let Some(ref ch) = self.channel {
                    let c = ch.trim();
                    if c.is_empty() {
                        return Err(format!("discord notifier {id:?} channel cannot be empty"));
                    }
                    validate_no_control_chars(&format!("discord notifier {id:?} channel"), c)?;
                }
                let has_target_channel = self
                    .forum_channel_id
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                    || self
                        .channel
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty());

                if self.interactive {
                    if !has_bot_token {
                        return Err(format!(
                            "discord interactive notifier {id:?} requires bot_token or bot_token_env"
                        ));
                    }
                    if !has_target_channel {
                        return Err(format!(
                            "discord interactive notifier {id:?} requires forum_channel_id or channel"
                        ));
                    }
                } else if !has_hook && !has_hook_env {
                    return Err(format!(
                        "discord notifier {id:?} requires webhook_url or webhook_url_env"
                    ));
                }
                if let Some(ref user) = self.username {
                    let u = user.trim();
                    if u.is_empty() {
                        return Err(format!("discord notifier {id:?} username cannot be empty"));
                    }
                    validate_no_control_chars(&format!("discord notifier {id:?} username"), u)?;
                    if u.chars().count() > 80 {
                        return Err(format!(
                            "discord notifier {id:?} username must be <= 80 characters"
                        ));
                    }
                }
                if let Some(ref tid) = self.thread_id {
                    let t = tid.trim();
                    if t.is_empty()
                        || !t
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                    {
                        return Err(format!(
                            "discord notifier {id:?} thread_id {tid:?} must be non-empty ASCII [A-Za-z0-9_-]"
                        ));
                    }
                }
            }
            NotifierKind::Slack => {
                let has_hook = self
                    .webhook_url
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let has_hook_env = self
                    .webhook_url_env
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let has_webhook_mode = has_hook || has_hook_env;
                let has_bot_mode = has_inline_token || has_env_token;
                if let Some(ref ch) = self.channel {
                    let c = ch.trim();
                    if c.is_empty() {
                        return Err(format!("slack notifier {id:?} channel cannot be empty"));
                    }
                    validate_no_control_chars(&format!("slack notifier {id:?} channel"), c)?;
                }
                let has_channel = self
                    .channel
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());

                if has_webhook_mode && has_bot_mode {
                    return Err(format!(
                        "slack notifier {id:?} cannot configure both webhook_url/webhook_url_env and bot_token/bot_token_env; choose either Incoming Webhook mode or Bot Web API mode"
                    ));
                }
                if has_webhook_mode {
                    if self.interactive {
                        return Err(format!(
                            "slack interactive notifier {id:?} cannot use webhook_url/webhook_url_env; configure bot_token/bot_token_env + channel + app_token/app_token_env"
                        ));
                    }
                    if self.api_base_url.is_some() {
                        return Err(format!(
                            "slack notifier {id:?} api_base_url is only valid in Bot Web API mode"
                        ));
                    }
                } else if has_bot_mode {
                    if !has_channel {
                        return Err(format!(
                            "slack notifier {id:?} in Bot Web API mode requires non-empty channel"
                        ));
                    }
                    if self.interactive && !has_inline_app_token && !has_env_app_token {
                        return Err(format!(
                            "slack interactive notifier {id:?} requires app_token or app_token_env for Socket Mode"
                        ));
                    }
                } else if self.interactive {
                    return Err(format!(
                        "slack interactive notifier {id:?} requires bot_token/bot_token_env + channel + app_token/app_token_env"
                    ));
                } else if has_channel || self.api_base_url.is_some() {
                    return Err(format!(
                        "slack notifier {id:?} requires bot_token or bot_token_env when channel or api_base_url is set"
                    ));
                } else {
                    return Err(format!(
                        "slack notifier {id:?} requires either webhook_url/webhook_url_env (Incoming Webhook mode) or bot_token/bot_token_env + channel (Bot Web API mode)"
                    ));
                }
            }
            NotifierKind::Wecom => {
                let has_hook = self
                    .webhook_url
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let has_hook_env = self
                    .webhook_url_env
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                if !has_hook && !has_hook_env {
                    return Err(format!(
                        "wecom notifier {id:?} requires webhook_url or webhook_url_env"
                    ));
                }
                for (field, list) in [
                    ("mentioned_list", &self.mentioned_list),
                    ("mentioned_mobile_list", &self.mentioned_mobile_list),
                ] {
                    for entry in list {
                        if entry.trim().is_empty() {
                            return Err(format!(
                                "wecom notifier {id:?} {field} cannot contain empty entries"
                            ));
                        }
                        validate_no_control_chars(
                            &format!("wecom notifier {id:?} {field}"),
                            entry,
                        )?;
                    }
                }
            }
            NotifierKind::Qq => {
                let has_hook = self
                    .webhook_url
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let has_hook_env = self
                    .webhook_url_env
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let has_webhook_mode = has_hook || has_hook_env;
                let has_api_base = self
                    .api_base_url
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let group_id =
                    self.parse_positive_u64_field("group_id", self.group_id.as_deref())?;
                let user_id = self.parse_positive_u64_field("user_id", self.user_id.as_deref())?;
                let has_target = group_id.is_some() || user_id.is_some();

                if !self.secret_env.trim().is_empty() {
                    validate_env_var_name(
                        &format!("qq notifier {id:?} secret_env"),
                        &self.secret_env,
                    )?;
                }
                if has_webhook_mode && has_api_base {
                    return Err(format!(
                        "qq notifier {id:?} cannot configure both webhook_url/webhook_url_env and api_base_url; choose either OneBot v11 HTTP API mode or Webhook gateway mode"
                    ));
                }
                if has_api_base {
                    if !has_target {
                        return Err(format!(
                            "qq notifier {id:?} in OneBot v11 mode requires group_id and/or user_id"
                        ));
                    }
                } else if !has_webhook_mode {
                    return Err(format!(
                        "qq notifier {id:?} requires either api_base_url + group_id/user_id (OneBot v11 mode) or webhook_url/webhook_url_env (Webhook gateway mode)"
                    ));
                }
            }
            NotifierKind::Webhook => {
                let has_url = !self.url.trim().is_empty();
                let has_hook = self
                    .webhook_url
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let has_hook_env = self
                    .webhook_url_env
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                if has_url {
                    validate_http_url(&format!("webhook notifier {id:?} url"), &self.url)?;
                } else if !has_hook && !has_hook_env {
                    return Err(format!(
                        "webhook notifier {id:?} requires url (or webhook_url / webhook_url_env)"
                    ));
                }
                if !self.secret_env.trim().is_empty() {
                    validate_env_var_name(
                        &format!("webhook notifier {id:?} secret_env"),
                        &self.secret_env,
                    )?;
                }
                for (k, v) in &self.headers {
                    let hk = k.trim();
                    if hk.is_empty()
                        || hk
                            .chars()
                            .any(|c| c == ':' || c.is_whitespace() || c.is_control())
                    {
                        return Err(format!(
                            "webhook notifier {id:?} has invalid header name {k:?}"
                        ));
                    }
                    validate_no_control_chars(
                        &format!("webhook notifier {id:?} header {hk:?}"),
                        v,
                    )?;
                }
            }
            NotifierKind::Macos => {
                validate_no_control_chars(&format!("macos notifier {id:?} sound"), &self.sound)?;
            }
        }
        Ok(())
    }
}

/// Differential routing rule mapping `(node, project, cwd, agent, event_kinds)` -> logical notifier IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifyRouteConfig {
    pub notifiers: Vec<String>,
    pub node: Option<String>,
    pub project: Option<String>,
    pub cwd: Option<String>,
    pub agent: Option<String>,
    pub event_kinds: Vec<String>,
    pub ownership: Option<NotifyOwnership>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalNodeConfig {
    pub id: String,
    pub display_name: String,
}

impl Default for LocalNodeConfig {
    fn default() -> Self {
        Self {
            id: starfane_proto::LOCAL_HOST_ID.to_string(),
            display_name: String::new(),
        }
    }
}

/// Detect the human-readable computer name for this host (cached for process lifetime),
/// avoiding master-slave labels like `"Local"` / `"localhost"`.
pub fn detect_local_host_display_name() -> String {
    static DETECTED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DETECTED
        .get_or_init(|| {
            let normalize = |raw: &str| -> Option<String> {
                let first = raw.trim().lines().next().unwrap_or("").trim();
                let stripped = first.strip_suffix(".local").unwrap_or(first).trim();
                let short = stripped.split('.').next().unwrap_or("").trim();
                if short.is_empty()
                    || short.eq_ignore_ascii_case("localhost")
                    || short.eq_ignore_ascii_case("local")
                {
                    None
                } else {
                    Some(short.to_string())
                }
            };
            if let Ok(out) = std::process::Command::new("hostname").arg("-s").output() {
                if out.status.success() {
                    if let Some(name) = normalize(&String::from_utf8_lossy(&out.stdout)) {
                        return name;
                    }
                }
            }
            for key in ["HOSTNAME", "COMPUTERNAME"] {
                if let Ok(val) = std::env::var(key) {
                    if let Some(name) = normalize(&val) {
                        return name;
                    }
                }
            }
            "this-host".to_string()
        })
        .clone()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKindConfig {
    Ssh,
    #[serde(alias = "ssh_peer")]
    Peer,
    Bridge,
}

pub type NodeKind = NodeKindConfig;

pub const SUPPORTED_BRIDGE_PROVIDERS: &[&str] = &[
    "todesk",
    "sunlogin",
    "uuremote",
    "cloudflared",
    "frp",
    "custom",
];

fn default_true() -> bool {
    true
}

fn default_zellij_bin() -> String {
    "zellij".into()
}

pub const DEFAULT_SSH_CONNECT_TIMEOUT_SECS: u64 = 5;

/// Remote federated host entry (`[[nodes]]`) supporting mixed zero-install SSH and peer `starfaned`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeConfig {
    /// Immutable host identifier (e.g. `"tencent"`, `"mac-xiling"`). Used in pane prefixes `<id>:%1`.
    pub id: String,
    /// Optional human-friendly mutable display name (overridable at runtime via `/api/hosts/{id}/rename`).
    pub display_name: Option<String>,
    pub kind: NodeKindConfig,
    pub enabled: bool,
    /// SSH target (`user@host` or `~/.ssh/config` alias) when `kind = "ssh"`, or optional
    /// SSH loopback tunnel bootstrap target when `kind = "peer"` / `"ssh_peer"`.
    pub ssh_target: String,
    pub ssh_args: Vec<String>,
    /// Optional `ssh` binary override (empty falls back to `STARFANE_SSH_BIN` env or `"ssh"`).
    pub ssh_bin: String,
    /// OpenSSH `ConnectTimeout` in seconds for `kind = "ssh"` (default `5`).
    pub connect_timeout_secs: u64,
    /// Enable OpenSSH zlib compression (`-o Compression=yes`, default `true`).
    pub compression: bool,
    /// Enable real-time push watcher (`tmux -C` + multi-session digest on SSH, `/api/events` SSE
    /// subscriber on Peer; default `true`).
    #[serde(default = "default_true")]
    pub push_watch: bool,
    pub tmux_bin: String,
    pub tmux_socket: String,
    /// Enable remote Zellij session discovery and control over SSH (default `true`).
    #[serde(default = "default_true")]
    pub zellij_enabled: bool,
    /// Remote `zellij` binary override for SSH nodes (default `"zellij"`).
    #[serde(default = "default_zellij_bin")]
    pub zellij_bin: String,
    /// Optional remote `claude` binary override for SSH spawns (empty defaults to `"claude"`).
    pub claude_bin: String,
    /// Optional remote `codex` binary override for SSH spawns (empty defaults to `"codex"`).
    pub codex_bin: String,
    /// Optional remote `agy` binary override for SSH spawns (empty defaults to `"agy"`).
    pub agy_bin: String,
    /// Optional remote `dsh` binary override for SSH spawns (empty defaults to `"dsh"`).
    pub dsh_bin: String,
    pub include_shell_panes: bool,
    /// Candidate outbound HTTP(S) base URLs tried in priority order when `kind = "peer"`.
    pub endpoints: Vec<String>,
    /// Peer auth token (prefer `token_env`).
    pub token: String,
    pub token_env: String,
    /// Defaults to `hub` for `ssh` and `node_local` (Split Ownership) for `peer`.
    pub notify_ownership: Option<NotifyOwnership>,
    /// Per-node idle auto-suspend threshold override in minutes:
    /// `None` inherits `discovery.auto_suspend_idle_mins`, `Some(0)` disables on this node,
    /// `Some(n)` overrides to `n` minutes.
    pub auto_suspend_idle_mins: Option<u64>,
    /// Per-node idle auto-suspend override (minutes) for agent/system auto-spawned sessions.
    /// `None` inherits `discovery.auto_spawned_idle_suspend_mins`, `Some(0)` disables on this node.
    #[serde(default)]
    pub auto_spawned_idle_suspend_mins: Option<u64>,
    /// Per-node awake-idle LRU cap override for agent/system auto-spawned sessions.
    /// `None` inherits `discovery.auto_spawned_max_awake_idle_per_host`, `Some(0)` disables cap.
    #[serde(default)]
    pub auto_spawned_max_awake_idle_per_host: Option<usize>,
    /// Per-node auto-archive timeout (hours) for suspended agent/system auto-spawned sessions.
    /// `None` inherits `discovery.auto_spawned_suspended_archive_hours`, `Some(0)` disables archive.
    #[serde(default)]
    pub auto_spawned_suspended_archive_hours: Option<u64>,
    /// Automatically restore this remote node's latest snapshot when it reconnects with 0 live
    /// sessions after a reboot (`false` by default).
    #[serde(default)]
    pub auto_restore_on_reboot: bool,
    /// Bridge provider identifier when `kind = "bridge"`
    /// (`"todesk" | "sunlogin" | "uuremote" | "cloudflared" | "frp" | "custom"`).
    #[serde(default)]
    pub bridge_provider: String,
    /// Command template executing a remote POSIX shell command when `kind = "bridge"`
    /// (`{cmd}` placeholder or trailing argument).
    #[serde(default)]
    pub exec_cmd: Vec<String>,
    /// Optional file staging command template (`{src}` and `{dst}` placeholders or trailing args);
    /// falls back to verified base64-over-`exec_cmd` when empty.
    #[serde(default)]
    pub push_cmd: Vec<String>,
    /// Optional file fetching command template (`{src}` and `{dst}` placeholders or trailing args);
    /// falls back to verified base64-over-`exec_cmd` when empty.
    #[serde(default)]
    pub pull_cmd: Vec<String>,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            display_name: None,
            kind: NodeKindConfig::Ssh,
            enabled: true,
            ssh_target: String::new(),
            ssh_args: Vec::new(),
            ssh_bin: String::new(),
            connect_timeout_secs: DEFAULT_SSH_CONNECT_TIMEOUT_SECS,
            compression: true,
            push_watch: true,
            tmux_bin: "tmux".into(),
            tmux_socket: String::new(),
            zellij_enabled: true,
            zellij_bin: default_zellij_bin(),
            claude_bin: String::new(),
            codex_bin: String::new(),
            agy_bin: String::new(),
            dsh_bin: String::new(),
            include_shell_panes: false,
            endpoints: Vec::new(),
            token: String::new(),
            token_env: String::new(),
            notify_ownership: None,
            auto_suspend_idle_mins: None,
            auto_spawned_idle_suspend_mins: None,
            auto_spawned_max_awake_idle_per_host: None,
            auto_spawned_suspended_archive_hours: None,
            auto_restore_on_reboot: false,
            bridge_provider: String::new(),
            exec_cmd: Vec::new(),
            push_cmd: Vec::new(),
            pull_cmd: Vec::new(),
        }
    }
}

impl NodeConfig {
    pub fn effective_ownership(&self) -> NotifyOwnership {
        self.notify_ownership.unwrap_or(match self.kind {
            NodeKindConfig::Ssh | NodeKindConfig::Bridge => NotifyOwnership::Hub,
            NodeKindConfig::Peer => NotifyOwnership::NodeLocal,
        })
    }

    pub fn normalized_bridge_provider(&self) -> Result<&'static str, String> {
        let lower = self.bridge_provider.trim().to_ascii_lowercase();
        match lower.as_str() {
            "" | "custom" => Ok("custom"),
            "todesk" => Ok("todesk"),
            "sunlogin" => Ok("sunlogin"),
            "uuremote" | "uu" => Ok("uuremote"),
            "cloudflared" | "cloudflare_tunnel" => Ok("cloudflared"),
            "frp" => Ok("frp"),
            _ => Err(format!(
                "invalid bridge node {:?} bridge_provider {:?} (supported: {})",
                self.id.trim(),
                self.bridge_provider,
                SUPPORTED_BRIDGE_PROVIDERS.join(", ")
            )),
        }
    }

    pub fn ssh_bin_override(&self) -> Option<String> {
        non_empty(&self.ssh_bin)
    }

    pub fn effective_connect_timeout_secs(&self) -> u64 {
        self.connect_timeout_secs.max(1)
    }

    pub fn agent_bin(&self, agent: starfane_proto::AgentKind) -> String {
        let configured = match agent {
            starfane_proto::AgentKind::Claude => &self.claude_bin,
            starfane_proto::AgentKind::Codex => &self.codex_bin,
            starfane_proto::AgentKind::Agy => &self.agy_bin,
            starfane_proto::AgentKind::Dsh => &self.dsh_bin,
            starfane_proto::AgentKind::Shell => return "sh".to_string(),
        };
        non_empty(configured).unwrap_or_else(|| agent.as_str().to_string())
    }

    pub fn validate(&self) -> Result<(), String> {
        let id = self.id.trim();
        if id.is_empty()
            || id == starfane_proto::LOCAL_HOST_ID
            || id == "zj"
            || id.contains([':', '/', ' ', '\t'])
        {
            return Err(format!(
                "invalid nodes[].id {id:?} (must be non-empty, not 'local'/'zj', and contain no ':', '/', or spaces)"
            ));
        }
        if !self.enabled {
            return Ok(());
        }
        match self.kind {
            NodeKindConfig::Ssh => {
                if self.ssh_target.trim().is_empty() {
                    return Err(format!("ssh node {id:?} requires non-empty ssh_target"));
                }
                if self.connect_timeout_secs == 0 {
                    return Err(format!("ssh node {id:?} connect_timeout_secs must be >= 1"));
                }
                validate_no_control_chars(&format!("ssh node {id:?} ssh_bin"), &self.ssh_bin)?;
                validate_no_control_chars(
                    &format!("ssh node {id:?} zellij_bin"),
                    &self.zellij_bin,
                )?;
                validate_no_control_chars(
                    &format!("ssh node {id:?} claude_bin"),
                    &self.claude_bin,
                )?;
                validate_no_control_chars(&format!("ssh node {id:?} codex_bin"), &self.codex_bin)?;
                validate_no_control_chars(&format!("ssh node {id:?} agy_bin"), &self.agy_bin)?;
                validate_no_control_chars(&format!("ssh node {id:?} dsh_bin"), &self.dsh_bin)?;
            }
            NodeKindConfig::Peer => {
                let has_ssh_tunnel = !self.ssh_target.trim().is_empty();
                if self.endpoints.iter().any(|u| u.trim().is_empty()) {
                    return Err(format!(
                        "peer node {id:?} endpoints cannot contain empty URLs"
                    ));
                }
                if self.endpoints.is_empty() && !has_ssh_tunnel {
                    return Err(format!(
                        "peer node {id:?} requires at least one non-empty URL in endpoints (or ssh_target for SSH tunnel bootstrap)"
                    ));
                }
                if has_ssh_tunnel {
                    if self.connect_timeout_secs == 0 {
                        return Err(format!(
                            "peer node {id:?} connect_timeout_secs must be >= 1 when ssh_target is set"
                        ));
                    }
                    validate_no_control_chars(&format!("peer node {id:?} ssh_bin"), &self.ssh_bin)?;
                }
            }
            NodeKindConfig::Bridge => {
                self.normalized_bridge_provider()?;
                if self.exec_cmd.is_empty() || self.exec_cmd[0].trim().is_empty() {
                    return Err(format!(
                        "bridge node {id:?} requires non-empty exec_cmd (e.g. [\"ssh\", \"-o\", \"ProxyCommand=...\", \"user@host\"])"
                    ));
                }
                if self.connect_timeout_secs == 0 {
                    return Err(format!(
                        "bridge node {id:?} connect_timeout_secs must be >= 1"
                    ));
                }
                for (idx, arg) in self.exec_cmd.iter().enumerate() {
                    validate_no_control_chars(&format!("bridge node {id:?} exec_cmd[{idx}]"), arg)?;
                }
                if !self.push_cmd.is_empty() && self.push_cmd[0].trim().is_empty() {
                    return Err(format!(
                        "bridge node {id:?} push_cmd[0] must be non-empty when push_cmd is set"
                    ));
                }
                for (idx, arg) in self.push_cmd.iter().enumerate() {
                    validate_no_control_chars(&format!("bridge node {id:?} push_cmd[{idx}]"), arg)?;
                }
                if !self.pull_cmd.is_empty() && self.pull_cmd[0].trim().is_empty() {
                    return Err(format!(
                        "bridge node {id:?} pull_cmd[0] must be non-empty when pull_cmd is set"
                    ));
                }
                for (idx, arg) in self.pull_cmd.iter().enumerate() {
                    validate_no_control_chars(&format!("bridge node {id:?} pull_cmd[{idx}]"), arg)?;
                }
                validate_no_control_chars(&format!("bridge node {id:?} tmux_bin"), &self.tmux_bin)?;
                validate_no_control_chars(
                    &format!("bridge node {id:?} tmux_socket"),
                    &self.tmux_socket,
                )?;
                validate_no_control_chars(
                    &format!("bridge node {id:?} zellij_bin"),
                    &self.zellij_bin,
                )?;
                validate_no_control_chars(
                    &format!("bridge node {id:?} claude_bin"),
                    &self.claude_bin,
                )?;
                validate_no_control_chars(
                    &format!("bridge node {id:?} codex_bin"),
                    &self.codex_bin,
                )?;
                validate_no_control_chars(&format!("bridge node {id:?} agy_bin"), &self.agy_bin)?;
                validate_no_control_chars(&format!("bridge node {id:?} dsh_bin"), &self.dsh_bin)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TmuxBackupConfig {
    /// Enable periodic tmux layout & agent-resume snapshots (`false` by default).
    pub enabled: bool,
    /// Snapshot check interval in seconds (default `300`, minimum `10` when enabled).
    pub interval_secs: u64,
    /// Rolling number of historical `snapshot-*.json` files retained (default `20`).
    pub max_snapshots: usize,
    /// Automatically restore `latest.json` at daemon startup when no tmux sessions exist.
    pub auto_restore_on_start: bool,
    /// Resume saved `claude` (`--resume`), `codex` (`resume`), and `agy` (`--resume`) sessions after recreating panes.
    #[serde(default = "default_true")]
    pub restore_agents: bool,
    /// Append bypass-permission flags when resuming `claude` / `codex` / `agy` agents (`true` by default).
    #[serde(default = "default_true")]
    pub restore_bypass_permissions: bool,
    /// Agent launch mode applied when restoring coding-agent panes (`preserve`, `suspended`, or `active`).
    #[serde(default)]
    pub restore_mode: starfane_tmux::RestoreMode,
    /// Include remote SSH hosts in periodic multi-host snapshots when `[tmux.backup].enabled = true` (`true` by default).
    #[serde(default = "default_true")]
    pub include_remote_hosts: bool,
    /// Session names excluded from snapshots.
    pub exclude_sessions: Vec<String>,
}

impl Default for TmuxBackupConfig {
    fn default() -> Self {
        TmuxBackupConfig {
            enabled: false,
            interval_secs: 300,
            max_snapshots: 20,
            auto_restore_on_start: false,
            restore_agents: true,
            restore_bypass_permissions: true,
            restore_mode: starfane_tmux::RestoreMode::Preserve,
            include_remote_hosts: true,
            exclude_sessions: Vec::new(),
        }
    }
}

impl TmuxBackupConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.enabled {
            if self.interval_secs < 10 {
                return Err("tmux.backup.interval_secs must be >= 10 when enabled".into());
            }
            if self.max_snapshots < 1 {
                return Err("tmux.backup.max_snapshots must be >= 1 when enabled".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TmuxConfig {
    /// `tmux -L <name>`; empty = default server.
    pub socket_name: String,
    pub backup: TmuxBackupConfig,
}

/// Opt-in host affinity and spawn allowlist policy for a coding agent (`[agents.<kind>]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentHostPolicy {
    pub default_host: Option<String>,
    pub allowed_hosts: Vec<String>,
}

/// Per-agent host affinity, optional allowed-host restrictions, and auto-group routing (`[agents]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentsConfig {
    /// When `true`, all MCP / automation-spawned sessions (`auto_spawned = true`) ignore
    /// caller-supplied `tmux_session` overrides and are placed into `starfane-sessions`.
    #[serde(default)]
    pub force_auto_session_group: bool,
    pub claude: AgentHostPolicy,
    pub codex: AgentHostPolicy,
    pub agy: AgentHostPolicy,
    pub dsh: AgentHostPolicy,
}

impl AgentsConfig {
    pub fn policy_for(&self, agent: starfane_proto::AgentKind) -> Option<&AgentHostPolicy> {
        match agent {
            starfane_proto::AgentKind::Claude => Some(&self.claude),
            starfane_proto::AgentKind::Codex => Some(&self.codex),
            starfane_proto::AgentKind::Agy => Some(&self.agy),
            starfane_proto::AgentKind::Dsh => Some(&self.dsh),
            starfane_proto::AgentKind::Shell => None,
        }
    }

    /// Resolve target host for `agent`: explicit non-empty `requested` (including explicit `"local"`)
    /// is preserved verbatim; only omitted/`None`/blank falls back to `policy.default_host`, then
    /// `policy.allowed_hosts[0]` (when `"local"` is not in a non-empty allowlist), then `"local"`.
    pub fn resolve_target_host(
        &self,
        agent: starfane_proto::AgentKind,
        requested: Option<&starfane_proto::HostId>,
    ) -> String {
        if let Some(explicit) = requested
            .map(|h| h.as_str().trim())
            .filter(|s| !s.is_empty())
        {
            return explicit.to_string();
        }
        if let Some(policy) = self.policy_for(agent) {
            if let Some(def) = policy
                .default_host
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return def.to_string();
            }
            if !policy.allowed_hosts.is_empty()
                && !policy
                    .allowed_hosts
                    .iter()
                    .any(|h| h.trim() == starfane_proto::LOCAL_HOST_ID)
            {
                if let Some(first) = policy
                    .allowed_hosts
                    .iter()
                    .map(|h| h.trim())
                    .find(|s| !s.is_empty())
                {
                    return first.to_string();
                }
            }
        }
        starfane_proto::LOCAL_HOST_ID.to_string()
    }

    /// True when spawning `agent` on `host_id` is allowed (empty `allowed_hosts` is unrestricted).
    pub fn is_host_allowed(&self, agent: starfane_proto::AgentKind, host_id: &str) -> bool {
        let Some(policy) = self.policy_for(agent) else {
            return true;
        };
        if policy.allowed_hosts.is_empty() {
            return true;
        }
        let target = host_id.trim();
        let target = if target.is_empty() {
            starfane_proto::LOCAL_HOST_ID
        } else {
            target
        };
        policy.allowed_hosts.iter().any(|h| h.trim() == target)
    }
}

const DEFAULT_AUTO_SPAWNED_IDLE_SUSPEND_MINS: u64 = 20;
const DEFAULT_AUTO_SPAWNED_MAX_AWAKE_IDLE_PER_HOST: usize = 6;
const DEFAULT_AUTO_SPAWNED_SUSPENDED_ARCHIVE_HOURS: u64 = 12;

fn default_auto_spawned_idle_suspend_mins() -> u64 {
    DEFAULT_AUTO_SPAWNED_IDLE_SUSPEND_MINS
}

fn default_auto_spawned_max_awake_idle_per_host() -> usize {
    DEFAULT_AUTO_SPAWNED_MAX_AWAKE_IDLE_PER_HOST
}

fn default_auto_spawned_suspended_archive_hours() -> u64 {
    DEFAULT_AUTO_SPAWNED_SUSPENDED_ARCHIVE_HOURS
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoveryConfig {
    /// Also surface non-agent tmux panes (plain shells, training scripts) as `AgentKind::Shell`.
    pub include_shell_panes: bool,
    /// Opt-in idle auto-suspend threshold in minutes for all eligible sessions (`0` = disabled).
    pub auto_suspend_idle_mins: u64,
    /// Default idle auto-suspend threshold in minutes for agent/system auto-spawned sessions
    /// (`0` = disabled; defaults to `20`). Never touches manually opened user sessions.
    #[serde(default = "default_auto_spawned_idle_suspend_mins")]
    pub auto_spawned_idle_suspend_mins: u64,
    /// Max awake idle auto-spawned sessions retained per host before LRU auto-suspending
    /// the oldest ones (`0` = unlimited; defaults to `6`). Never touches manually opened sessions.
    #[serde(default = "default_auto_spawned_max_awake_idle_per_host")]
    pub auto_spawned_max_awake_idle_per_host: usize,
    /// Automatically archive suspended agent/system auto-spawned sessions to `Ended` after
    /// remaining suspended for this many hours (`0` = disabled; defaults to `12`).
    /// Preserves transcript history (`含已结束`) and never touches manually opened user sessions.
    #[serde(default = "default_auto_spawned_suspended_archive_hours")]
    pub auto_spawned_suspended_archive_hours: u64,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            include_shell_panes: false,
            auto_suspend_idle_mins: 0,
            auto_spawned_idle_suspend_mins: default_auto_spawned_idle_suspend_mins(),
            auto_spawned_max_awake_idle_per_host: default_auto_spawned_max_awake_idle_per_host(),
            auto_spawned_suspended_archive_hours: default_auto_spawned_suspended_archive_hours(),
        }
    }
}

fn default_true_flag() -> bool {
    true
}

fn default_memory_sync_interval_secs() -> u64 {
    45
}

/// Configuration for local native core-memory auto-sync (`[memory]` in `config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    /// Read-only background sync of local Claude Code, Codex, and AGY core memory files into `starfane.db`.
    #[serde(default = "default_true_flag")]
    pub auto_sync: bool,
    /// Polling interval in seconds (clamped to >= 10s when enabled).
    #[serde(default = "default_memory_sync_interval_secs")]
    pub sync_interval_secs: u64,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            auto_sync: true,
            sync_interval_secs: default_memory_sync_interval_secs(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StarfaneConfig {
    pub web: WebConfig,
    pub notify: NotifyConfig,
    pub gate: GateSection,
    pub feishu: FeishuConfig,
    pub docs: DocsConfig,
    pub paths: PathsConfig,
    #[serde(default)]
    pub sync: crate::sync::SyncConfig,
    pub tmux: TmuxConfig,
    pub zellij: ZellijConfig,
    pub discovery: DiscoveryConfig,
    #[serde(default)]
    pub memory: MemoryConfig,
    pub recovery: RecoveryConfig,
    pub agents: AgentsConfig,
    #[serde(default)]
    pub custom_agents: Vec<starfane_adapters::CustomAgentSpec>,
    pub notifiers: Vec<NotifierConfig>,
    pub notify_routes: Vec<NotifyRouteConfig>,
    pub node: LocalNodeConfig,
    pub nodes: Vec<NodeConfig>,
}

impl StarfaneConfig {
    /// Missing file → defaults (still auto-loading `<config_dir>/adapters/*.toml` if present).
    /// Parse or validation errors are reported explicitly (never silently ignored).
    pub fn load(path: &Path) -> Result<Self, String> {
        let mut cfg = match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str::<StarfaneConfig>(&text)
                .map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => StarfaneConfig::default(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };

        let mut resolved_inline = Vec::with_capacity(cfg.custom_agents.len());
        for spec in &cfg.custom_agents {
            let r = spec
                .resolved()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            resolved_inline.push(r);
        }
        let adapters_dir = starfane_proto::paths::adapters_dir_for_config(path);
        let dir_specs = starfane_adapters::load_custom_agents_dir(&adapters_dir)?;
        resolved_inline.extend(dir_specs);
        cfg.custom_agents = resolved_inline;

        cfg.validate()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.web.validate()?;
        self.feishu.validate()?;
        self.docs.validate()?;
        self.recovery.validate()?;
        self.sync.validate()?;
        self.effective_sync_config().validate()?;
        self.tmux.backup.validate()?;
        let mut seen_notifiers = std::collections::HashSet::new();
        for n in &self.notifiers {
            n.validate()?;
            let id = n.id.trim();
            if !seen_notifiers.insert(id.to_string()) {
                return Err(format!("duplicate notifiers[].id {id:?}"));
            }
        }
        let mut seen_nodes = std::collections::HashSet::new();
        for node in &self.nodes {
            node.validate()?;
            if !seen_nodes.insert(node.id.trim().to_string()) {
                return Err(format!("duplicate nodes[].id {:?}", node.id));
            }
        }
        let is_known_host = |h: &str| h == starfane_proto::LOCAL_HOST_ID || seen_nodes.contains(h);
        for (kind_name, policy) in [
            ("claude", &self.agents.claude),
            ("codex", &self.agents.codex),
            ("agy", &self.agents.agy),
        ] {
            for raw in &policy.allowed_hosts {
                let host = raw.trim();
                if !is_known_host(host) {
                    return Err(format!(
                        "invalid [agents.{kind_name}].allowed_hosts entry {raw:?}: must be \"local\" or a configured nodes[].id"
                    ));
                }
            }
            if let Some(raw_def) = policy.default_host.as_deref() {
                let def = raw_def.trim();
                if !def.is_empty() {
                    if !is_known_host(def) {
                        return Err(format!(
                            "invalid [agents.{kind_name}].default_host {raw_def:?}: must be \"local\" or a configured nodes[].id"
                        ));
                    }
                    if !policy.allowed_hosts.is_empty()
                        && !policy.allowed_hosts.iter().any(|h| h.trim() == def)
                    {
                        return Err(format!(
                            "[agents.{kind_name}].default_host {def:?} must be listed in [agents.{kind_name}].allowed_hosts"
                        ));
                    }
                }
            }
        }
        let mut seen_custom_agents = std::collections::HashSet::new();
        for raw_spec in &self.custom_agents {
            let spec = raw_spec.resolved()?;
            if !seen_custom_agents.insert(spec.id.clone()) {
                return Err(format!("duplicate custom_agents[].id {:?}", spec.id));
            }
            for raw_host in &spec.allowed_hosts {
                let host = raw_host.trim();
                if !is_known_host(host) {
                    return Err(format!(
                        "invalid custom_agents[{}].allowed_hosts entry {raw_host:?}: must be \"local\" or a configured nodes[].id",
                        spec.id
                    ));
                }
            }
            if let Some(raw_def) = spec.default_host.as_deref() {
                let def = raw_def.trim();
                if !def.is_empty() {
                    if !is_known_host(def) {
                        return Err(format!(
                            "invalid custom_agents[{}].default_host {raw_def:?}: must be \"local\" or a configured nodes[].id",
                            spec.id
                        ));
                    }
                    if !spec.allowed_hosts.is_empty()
                        && !spec.allowed_hosts.iter().any(|h| h.trim() == def)
                    {
                        return Err(format!(
                            "custom_agents[{}].default_host {def:?} must be listed in custom_agents[{}].allowed_hosts",
                            spec.id, spec.id
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Resolve and look up a configured custom CLI adapter by ID (case-insensitive).
    pub fn find_custom_agent(&self, id: &str) -> Option<starfane_adapters::CustomAgentSpec> {
        let target = id.trim();
        if target.is_empty() {
            return None;
        }
        self.custom_agents
            .iter()
            .filter_map(|s| s.resolved().ok())
            .find(|s| s.id.eq_ignore_ascii_case(target))
    }

    /// Return all resolved custom CLI adapters in deterministic config order.
    pub fn resolved_custom_agents(&self) -> Vec<starfane_adapters::CustomAgentSpec> {
        self.custom_agents
            .iter()
            .filter_map(|s| s.resolved().ok())
            .collect()
    }

    /// Build `starfane-tmux` process matchers for all configured custom CLI adapters.
    pub fn custom_process_matchers(&self) -> Vec<starfane_tmux::CustomProcessMatcher> {
        self.resolved_custom_agents()
            .into_iter()
            .map(|s| starfane_tmux::CustomProcessMatcher {
                id: s.id,
                process_names: s.process_names,
                model_flag: s.model_flag,
                effort_flag: s.effort_flag,
                resume_flag: s.resume_flag,
            })
            .collect()
    }

    /// Effective idle auto-suspend threshold in minutes for `host_id` (`0` = disabled).
    pub fn effective_auto_suspend_idle_mins(&self, host_id: &str) -> u64 {
        let trimmed = host_id.trim();
        if trimmed.is_empty() || trimmed == starfane_proto::LOCAL_HOST_ID {
            return self.discovery.auto_suspend_idle_mins;
        }
        if let Some(node) = self.nodes.iter().find(|n| n.id.trim() == trimmed) {
            return node
                .auto_suspend_idle_mins
                .unwrap_or(self.discovery.auto_suspend_idle_mins);
        }
        self.discovery.auto_suspend_idle_mins
    }

    /// Effective idle auto-suspend threshold (minutes) for agent/system auto-spawned sessions on `host_id`.
    /// Optional `override_mins` comes from Web UI runtime policy overrides unless the node opts out (`Some(0)`).
    pub fn effective_auto_spawned_idle_suspend_mins(
        &self,
        host_id: &str,
        override_mins: Option<u64>,
    ) -> u64 {
        let base = override_mins.unwrap_or(self.discovery.auto_spawned_idle_suspend_mins);
        let trimmed = host_id.trim();
        if trimmed.is_empty() || trimmed == starfane_proto::LOCAL_HOST_ID {
            return base;
        }
        if let Some(node) = self.nodes.iter().find(|n| n.id.trim() == trimmed) {
            if let Some(m) = node.auto_spawned_idle_suspend_mins {
                return m;
            }
        }
        base
    }

    /// Effective per-host awake-idle LRU cap for agent/system auto-spawned sessions (`0` = unlimited).
    pub fn effective_auto_spawned_max_awake_idle(
        &self,
        host_id: &str,
        override_cap: Option<usize>,
    ) -> usize {
        let base = override_cap.unwrap_or(self.discovery.auto_spawned_max_awake_idle_per_host);
        let trimmed = host_id.trim();
        if trimmed.is_empty() || trimmed == starfane_proto::LOCAL_HOST_ID {
            return base;
        }
        if let Some(node) = self.nodes.iter().find(|n| n.id.trim() == trimmed) {
            if let Some(c) = node.auto_spawned_max_awake_idle_per_host {
                return c;
            }
        }
        base
    }

    /// Effective hours before a suspended auto-spawned session is automatically archived to `Ended` (`0` = disabled).
    pub fn effective_auto_spawned_suspended_archive_hours(
        &self,
        host_id: &str,
        override_hours: Option<u64>,
    ) -> u64 {
        let base = override_hours.unwrap_or(self.discovery.auto_spawned_suspended_archive_hours);
        let trimmed = host_id.trim();
        if trimmed.is_empty() || trimmed == starfane_proto::LOCAL_HOST_ID {
            return base;
        }
        if let Some(node) = self.nodes.iter().find(|n| n.id.trim() == trimmed) {
            if let Some(h) = node.auto_spawned_suspended_archive_hours {
                return h;
            }
        }
        base
    }

    /// True for configured `ssh` nodes and for `peer` nodes with a non-empty `ssh_target`;
    /// always false for the local host.
    pub fn host_has_ssh_target(&self, host_id: &str) -> bool {
        let trimmed = host_id.trim();
        if trimmed.is_empty() || trimmed == starfane_proto::LOCAL_HOST_ID {
            return false;
        }
        self.nodes
            .iter()
            .find(|n| n.id.trim() == trimmed)
            .is_some_and(|n| n.kind == NodeKindConfig::Ssh || !n.ssh_target.trim().is_empty())
    }

    pub fn tmux_socket(&self) -> Option<String> {
        let s = self.tmux.socket_name.trim();
        (!s.is_empty()).then(|| s.to_string())
    }

    pub fn tmux_bin(&self) -> String {
        non_empty(&self.paths.tmux).unwrap_or_else(|| "tmux".into())
    }

    pub fn zellij_bin(&self) -> String {
        non_empty(&self.paths.zellij).unwrap_or_else(|| "zellij".into())
    }

    /// Effective Mutagen sync configuration, falling back to `[paths].mutagen` when `[sync].mutagen_bin` is empty.
    pub fn effective_sync_config(&self) -> crate::sync::SyncConfig {
        let mut cfg = self.sync.clone();
        if cfg.mutagen_bin.trim().is_empty() && !self.paths.mutagen.trim().is_empty() {
            cfg.mutagen_bin = self.paths.mutagen.trim().to_string();
        }
        cfg
    }

    pub fn mutagen_bin(&self) -> String {
        self.effective_sync_config().effective_bin().to_string()
    }

    pub fn agent_bin(&self, agent: starfane_proto::AgentKind) -> String {
        let configured = match agent {
            starfane_proto::AgentKind::Claude => &self.paths.claude,
            starfane_proto::AgentKind::Codex => &self.paths.codex,
            starfane_proto::AgentKind::Agy => &self.paths.agy,
            starfane_proto::AgentKind::Dsh => &self.paths.dsh,
            starfane_proto::AgentKind::Shell => return "sh".to_string(),
        };
        non_empty(configured).unwrap_or_else(|| agent.as_str().to_string())
    }

    /// Resolve effective `(lark_cli_bin, optional_profile)` for Feishu doc title resolution,
    /// returning `None` when `[docs]` is disabled, explicitly disabled, or auto mode sees no
    /// enabled Feishu channel.
    pub fn effective_feishu_doc_resolver(&self) -> Option<(String, Option<String>)> {
        if !self.docs.enabled || self.docs.feishu_resolver.enabled == Some(false) {
            return None;
        }
        let feishu_channel = if self.feishu.enabled {
            Some((
                non_empty(&self.feishu.lark_cli).unwrap_or_else(|| "lark-cli".to_string()),
                None,
            ))
        } else {
            self.notifiers
                .iter()
                .find(|n| n.enabled && n.kind == NotifierKind::Feishu)
                .map(|n| {
                    (
                        non_empty(&n.lark_cli).unwrap_or_else(|| "lark-cli".to_string()),
                        non_empty(&n.profile),
                    )
                })
        };
        let should_enable = match self.docs.feishu_resolver.enabled {
            Some(true) => true,
            Some(false) => false,
            None => feishu_channel.is_some(),
        };
        if !should_enable {
            return None;
        }
        let (fallback_cli, fallback_profile) =
            feishu_channel.unwrap_or_else(|| ("lark-cli".to_string(), None));
        let cli = non_empty(&self.docs.feishu_resolver.lark_cli).unwrap_or(fallback_cli);
        let profile = non_empty(&self.docs.feishu_resolver.profile).or(fallback_profile);
        Some((cli, profile))
    }
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

// ---------------------------------------------------------------------------
// team.toml
// ---------------------------------------------------------------------------

/// Project-scoped notification route in `.starfane/team.toml` referencing ONLY logical notifier IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TeamNotifyRoute {
    pub notifiers: Vec<String>,
    pub node: Option<String>,
    pub agent: Option<String>,
    pub event_kinds: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TeamConfig {
    pub feature: BTreeMap<StageKind, StageBinding>,
    pub debug: BTreeMap<StageKind, StageBinding>,
    pub options: PipelineOptions,
    pub aliases: BTreeMap<String, String>,
    pub spawn_args: BTreeMap<starfane_proto::AgentKind, Vec<String>>,
    pub notify_routes: Vec<TeamNotifyRoute>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawTeam {
    playbooks: RawPlaybooks,
    models: RawModels,
    spawn: RawSpawn,
    notify: Option<toml::Value>,
}
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawPlaybooks {
    feature: BTreeMap<String, toml::Value>,
    debug: BTreeMap<String, toml::Value>,
}
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawModels {
    aliases: BTreeMap<String, String>,
}
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawSpawn {
    claude_args: Vec<String>,
    codex_args: Vec<String>,
    agy_args: Vec<String>,
}

impl TeamConfig {
    /// Built-in defaults (architecture §3.4).
    pub fn builtin() -> Self {
        let b = |s: &str| StageBinding::from_shorthand(s).unwrap_or_default();
        let mut feature = BTreeMap::new();
        feature.insert(StageKind::Plan, b("claude"));
        feature.insert(StageKind::Implement, b("codex"));
        feature.insert(StageKind::TestReview, b("agy"));
        feature.insert(StageKind::Report, b("same_as:plan"));
        let mut debug = BTreeMap::new();
        debug.insert(StageKind::Triage, b("codex"));
        debug.insert(StageKind::Deep, b("claude"));
        TeamConfig {
            feature,
            debug,
            options: PipelineOptions::default(),
            aliases: BTreeMap::new(),
            spawn_args: BTreeMap::new(),
            notify_routes: Vec::new(),
        }
    }

    /// Load `<root>/.starfane/team.toml` merged over built-in defaults.
    pub fn load(project_root: &Path) -> Result<Self, String> {
        let path = starfane_proto::paths::project_dir(project_root).join("team.toml");
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::builtin()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        Self::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let raw: RawTeam = toml::from_str(text).map_err(|e| e.to_string())?;
        let mut team = Self::builtin();
        for (key, value) in &raw.playbooks.feature {
            match key.as_str() {
                "review_depth" => {
                    let s = value.as_str().ok_or("review_depth must be a string")?;
                    team.options.review_depth =
                        ReviewDepth::parse(s).ok_or_else(|| format!("bad review_depth {s}"))?;
                }
                "max_review_rounds" => {
                    team.options.max_review_rounds = value
                        .as_integer()
                        .and_then(|v| u32::try_from(v).ok())
                        .ok_or("max_review_rounds must be a non-negative integer")?;
                }
                stage => insert_binding(&mut team.feature, stage, value, PlaybookKind::Feature)?,
            }
        }
        for (key, value) in &raw.playbooks.debug {
            match key.as_str() {
                "triage_timebox" => {
                    let s = value
                        .as_str()
                        .ok_or("triage_timebox must be a string like 10m")?;
                    team.options.triage_timebox_secs =
                        parse_duration_secs(s).ok_or_else(|| format!("bad triage_timebox {s}"))?;
                }
                "auto_deep" => {
                    team.options.auto_deep = value.as_bool().ok_or("auto_deep must be bool")?;
                }
                stage => insert_binding(&mut team.debug, stage, value, PlaybookKind::Debug)?,
            }
        }
        team.aliases = raw.models.aliases;
        use starfane_proto::AgentKind as A;
        team.spawn_args.insert(A::Claude, raw.spawn.claude_args);
        team.spawn_args.insert(A::Codex, raw.spawn.codex_args);
        team.spawn_args.insert(A::Agy, raw.spawn.agy_args);
        if let Some(notify_val) = raw.notify {
            team.notify_routes = parse_team_notify_routes(&notify_val)?;
        }
        Ok(team)
    }

    pub fn defaults_for(&self, playbook: PlaybookKind) -> &BTreeMap<StageKind, StageBinding> {
        match playbook {
            PlaybookKind::Feature => &self.feature,
            PlaybookKind::Debug => &self.debug,
        }
    }
}

fn reject_secret_keys_in_team_notify(val: &toml::Value) -> Result<(), String> {
    const FORBIDDEN_KEYS: &[&str] = &[
        "token",
        "bot_token",
        "bot_token_env",
        "secret",
        "secret_env",
        "app_secret",
        "webhook",
        "webhook_url",
        "webhook_url_env",
        "api_base_url",
        "url",
        "password",
        "api_key",
        "chat_id",
        "channel",
        "group_id",
        "user_id",
        "mentioned_list",
        "mentioned_mobile_list",
        "thread_id",
        "headers",
        "profile",
    ];
    match val {
        toml::Value::Table(tbl) => {
            for (k, v) in tbl {
                let lower = k.to_ascii_lowercase();
                if FORBIDDEN_KEYS.iter().any(|bad| lower == *bad) {
                    return Err(format!(
                        ".starfane/team.toml [notify] must not contain credential/channel key {k:?}; define channels in ~/.config/starfane/config.toml [[notifiers]] and reference logical ids only"
                    ));
                }
                reject_secret_keys_in_team_notify(v)?;
            }
        }
        toml::Value::Array(arr) => {
            for item in arr {
                reject_secret_keys_in_team_notify(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn parse_team_notify_routes(val: &toml::Value) -> Result<Vec<TeamNotifyRoute>, String> {
    reject_secret_keys_in_team_notify(val)?;
    let tbl = val
        .as_table()
        .ok_or_else(|| "[notify] must be a TOML table".to_string())?;
    let mut routes = Vec::new();
    // Shorthand: `[notify] notifiers = ["feishu-work"]`
    if let Some(arr) = tbl.get("notifiers") {
        let ids: Vec<String> = arr
            .clone()
            .try_into()
            .map_err(|e| format!("[notify].notifiers: {e}"))?;
        if !ids.is_empty() {
            routes.push(TeamNotifyRoute {
                notifiers: ids,
                node: None,
                agent: None,
                event_kinds: Vec::new(),
            });
        }
    }
    if let Some(raw_routes) = tbl.get("routes") {
        let parsed: Vec<TeamNotifyRoute> = raw_routes
            .clone()
            .try_into()
            .map_err(|e| format!("[notify].routes: {e}"))?;
        routes.extend(parsed);
    }
    Ok(routes)
}

fn insert_binding(
    map: &mut BTreeMap<StageKind, StageBinding>,
    stage: &str,
    value: &toml::Value,
    playbook: PlaybookKind,
) -> Result<(), String> {
    let kind = StageKind::parse(stage).ok_or_else(|| format!("unknown stage {stage}"))?;
    if kind.playbook() != playbook {
        return Err(format!(
            "stage {stage} does not belong to {}",
            playbook.as_str()
        ));
    }
    let s = value
        .as_str()
        .ok_or_else(|| format!("stage {stage} must be a shorthand string"))?;
    let binding = StageBinding::from_shorthand(s).map_err(|e| e.to_string())?;
    map.insert(kind, binding);
    Ok(())
}

/// `"90s" | "10m" | "2h" | "600"` → seconds.
pub fn parse_duration_secs(s: &str) -> Option<u64> {
    let t = s.trim();
    let last = t.chars().last()?;
    let (num, mult): (&str, u64) = match last {
        's' | 'S' => (&t[..t.len() - 1], 1),
        'm' | 'M' => (&t[..t.len() - 1], 60),
        'h' | 'H' => (&t[..t.len() - 1], 3600),
        'd' | 'D' => (&t[..t.len() - 1], 86_400),
        c if c.is_ascii_digit() => (t, 1),
        _ => return None,
    };
    num.trim().parse::<u64>().ok()?.checked_mul(mult)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_and_partial() {
        let def = WebConfig::default();
        assert_eq!(def.bind, "127.0.0.1");
        assert_eq!(def.port, DEFAULT_WEB_PORT);
        assert_eq!(def.lang, DEFAULT_WEB_LANG);
        assert_eq!(def.effective_lang(), "zh");
        assert!(!def.is_en());
        assert!(def.auth_enabled);
        assert!(def.allow_easytier);
        assert_eq!(def.easytier_cidrs, vec![DEFAULT_EASYTIER_CIDR]);
        assert!(!def.allow_tailscale);

        let en_cfg: StarfaneConfig = toml::from_str("[web]\nlang = \"en-US\"\n").unwrap();
        en_cfg.validate().unwrap();
        assert_eq!(en_cfg.web.effective_lang(), "en");
        assert!(en_cfg.web.is_en());
        let zh_cfg: StarfaneConfig = toml::from_str("[web]\nlang = \"zh-CN\"\n").unwrap();
        zh_cfg.validate().unwrap();
        assert_eq!(zh_cfg.web.effective_lang(), "zh");
        let bad_lang: StarfaneConfig = toml::from_str("[web]\nlang = \"fr\"\n").unwrap();
        assert!(bad_lang.validate().is_err());

        let c: StarfaneConfig =
            toml::from_str("[web]\nport = 9000\n[feishu]\nenabled = true\n").unwrap();
        assert_eq!(c.web.port, 9000);
        assert_eq!(c.web.bind, "127.0.0.1");
        assert!(c.web.allow_easytier);
        assert_eq!(c.web.easytier_cidrs, vec![DEFAULT_EASYTIER_CIDR]);
        assert!(!c.web.allow_tailscale);
        assert!(c.feishu.enabled);
        assert!(c.feishu.topic_mode);
        assert_eq!(c.feishu.thread_scope, ThreadScope::Pane);
        assert_eq!(c.feishu.overflow_mode, OverflowMode::Web);
        assert!(c.feishu.p2p_fallback_enabled);
        assert_eq!(c.feishu.p2p_fallback_agent, "agy");
        assert_eq!(c.gate.paste_settle_ms, 250);
        assert_eq!(c.tmux_socket(), None);
        assert_eq!(c.agent_bin(starfane_proto::AgentKind::Agy), "agy");

        let custom_feishu: StarfaneConfig = toml::from_str(
            r#"
[feishu]
enabled = true
topic_mode = false
thread_scope = "window"
overflow_mode = "doc"
web_base_url = "http://10.144.144.2:7878"
p2p_fallback_enabled = false
p2p_fallback_agent = "claude"
"#,
        )
        .unwrap();
        assert!(!custom_feishu.feishu.topic_mode);
        assert_eq!(custom_feishu.feishu.thread_scope, ThreadScope::Window);
        assert_eq!(custom_feishu.feishu.overflow_mode, OverflowMode::Doc);
        assert_eq!(
            custom_feishu.feishu.web_base_url,
            "http://10.144.144.2:7878"
        );
        assert!(!custom_feishu.feishu.p2p_fallback_enabled);
        assert_eq!(custom_feishu.feishu.p2p_fallback_agent, "claude");
    }

    #[test]
    fn easytier_cidr_parsing_and_validation() {
        let parse = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        assert_eq!(
            parse_ipv4_cidr("10.144.144.0/24").unwrap(),
            (parse("10.144.144.0"), 24)
        );
        assert_eq!(
            parse_ipv4_cidr("10.144.144.3").unwrap(),
            (parse("10.144.144.3"), 32)
        );
        assert!(parse_ipv4_cidr("").is_err());
        assert!(parse_ipv4_cidr("10.144.144.0/33").is_err());
        assert!(parse_ipv4_cidr("not-an-ip/24").is_err());

        let cidrs = vec!["10.144.144.0/24".to_string()];
        assert!(ipv4_in_cidrs(parse("10.144.144.0"), &cidrs));
        assert!(ipv4_in_cidrs(parse("10.144.144.3"), &cidrs));
        assert!(ipv4_in_cidrs(parse("10.144.144.255"), &cidrs));
        assert!(!ipv4_in_cidrs(parse("10.144.145.1"), &cidrs));
        assert!(!ipv4_in_cidrs(parse("10.17.0.50"), &cidrs));
        assert!(!ipv4_in_cidrs(parse("100.64.10.20"), &cidrs));

        let dir = std::env::temp_dir().join("starfane-cfg-cidr-test.toml");
        std::fs::write(&dir, "[web]\neasytier_cidrs = [\"bad-cidr\"]\n").unwrap();
        let err = StarfaneConfig::load(&dir).unwrap_err();
        let _ = std::fs::remove_file(&dir);
        assert!(err.contains("easytier_cidrs"), "{err}");
    }

    #[test]
    fn missing_config_is_default() {
        let c = StarfaneConfig::load(Path::new("/nonexistent/starfane/config.toml")).unwrap();
        assert_eq!(c, StarfaneConfig::default());
    }

    #[test]
    fn team_parse() {
        let t = TeamConfig::parse(
            r#"
[playbooks.feature]
plan = "claude:opus@high"
implement = "codex"
test_review = "agy /swarm"
report = "same_as:plan"
review_depth = "D2"
[playbooks.debug]
triage = "codex"
deep = "claude:opus@high"
triage_timebox = "5m"
auto_deep = false
[models.aliases]
opus = "claude:opus"
[spawn]
claude_args = ["--dangerously-skip-permissions"]
"#,
        )
        .unwrap();
        assert_eq!(t.feature[&StageKind::Plan].model.as_deref(), Some("opus"));
        assert_eq!(t.options.review_depth, ReviewDepth::D2);
        assert_eq!(t.options.triage_timebox_secs, 300);
        assert!(!t.options.auto_deep);
        assert_eq!(t.aliases["opus"], "claude:opus");
        assert_eq!(t.spawn_args[&starfane_proto::AgentKind::Claude].len(), 1);
        assert!(TeamConfig::parse("[playbooks.feature]\ntriage = \"codex\"\n").is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration_secs("10m"), Some(600));
        assert_eq!(parse_duration_secs("90s"), Some(90));
        assert_eq!(parse_duration_secs("2h"), Some(7200));
        assert_eq!(parse_duration_secs("15"), Some(15));
        assert_eq!(parse_duration_secs("x"), None);
    }

    #[test]
    fn discovery_and_tmux_backup_config_validation() {
        let def = StarfaneConfig::default();
        assert!(!def.discovery.include_shell_panes);
        assert!(!def.tmux.backup.enabled);
        assert_eq!(def.tmux.backup.interval_secs, 300);
        assert_eq!(def.tmux.backup.max_snapshots, 20);
        assert!(!def.tmux.backup.auto_restore_on_start);
        assert!(def.tmux.backup.restore_agents);
        assert!(def.tmux.backup.restore_bypass_permissions);
        assert_eq!(
            def.tmux.backup.restore_mode,
            starfane_tmux::RestoreMode::Preserve
        );
        assert!(def.tmux.backup.include_remote_hosts);
        assert!(!NodeConfig::default().auto_restore_on_reboot);

        let dir = std::env::temp_dir().join("starfane-cfg-bk-test.toml");
        std::fs::write(&dir, "[tmux.backup]\nenabled = true\ninterval_secs = 5\n").unwrap();
        let err = StarfaneConfig::load(&dir).unwrap_err();
        assert!(err.contains("interval_secs"), "{err}");

        std::fs::write(
            &dir,
            "[discovery]\ninclude_shell_panes = true\n[tmux.backup]\nenabled = true\ninterval_secs = 60\nmax_snapshots = 10\nauto_restore_on_start = true\nrestore_bypass_permissions = false\nrestore_mode = \"suspended\"\ninclude_remote_hosts = false\nexclude_sessions = [\"tmp\"]\n[[nodes]]\nid = \"mac-xiling\"\nkind = \"ssh\"\nssh_target = \"xiling@mac\"\nauto_restore_on_reboot = true\n",
        )
        .unwrap();
        let ok = StarfaneConfig::load(&dir).unwrap();
        let _ = std::fs::remove_file(&dir);
        assert!(ok.discovery.include_shell_panes);
        assert!(ok.tmux.backup.enabled);
        assert_eq!(ok.tmux.backup.interval_secs, 60);
        assert_eq!(ok.tmux.backup.max_snapshots, 10);
        assert!(ok.tmux.backup.auto_restore_on_start);
        assert!(!ok.tmux.backup.restore_bypass_permissions);
        assert_eq!(
            ok.tmux.backup.restore_mode,
            starfane_tmux::RestoreMode::Suspended
        );
        assert!(!ok.tmux.backup.include_remote_hosts);
        assert_eq!(ok.tmux.backup.exclude_sessions, vec!["tmp".to_string()]);
        assert_eq!(ok.nodes.len(), 1);
        assert!(ok.nodes[0].auto_restore_on_reboot);
    }

    #[test]
    fn readme_toml_config_examples_parse_and_validate() {
        fn extract_first_toml_block(md: &str) -> String {
            let start = md.find("```toml\n").expect("```toml fence in README") + "```toml\n".len();
            let rest = &md[start..];
            let end = rest.find("```").expect("closing fence in README");
            rest[..end].to_string()
        }

        fn uncomment_examples(block: &str) -> String {
            block
                .lines()
                .map(|line| {
                    if let Some(rest) = line.strip_prefix("# ") {
                        let t = rest.trim_start();
                        if t.starts_with('[')
                            || t.split_once('=').is_some_and(|(k, _)| {
                                let k = k.trim();
                                !k.is_empty()
                                    && k.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                            })
                        {
                            return rest;
                        }
                    }
                    line
                })
                .collect::<Vec<_>>()
                .join("\n")
        }

        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        if !(repo_root.join("Cargo.toml").exists()
            && repo_root.join("crates/starfane-daemon/Cargo.toml").exists())
        {
            return;
        }
        let readme_en =
            std::fs::read_to_string(repo_root.join("README.md")).expect("read README.md");
        let readme_zh = std::fs::read_to_string(repo_root.join("README.zh-CN.md"))
            .expect("read README.zh-CN.md");
        for (name, md) in [
            ("README.md", readme_en.as_str()),
            ("README.zh-CN.md", readme_zh.as_str()),
        ] {
            let active = extract_first_toml_block(md);
            let cfg_active: StarfaneConfig =
                toml::from_str(&active).unwrap_or_else(|e| panic!("{name} active TOML: {e}"));
            cfg_active
                .validate()
                .unwrap_or_else(|e| panic!("{name} active validate: {e}"));
            assert!(cfg_active.zellij.enabled, "{name} zellij default enabled");
            assert!(
                cfg_active.notifiers.is_empty(),
                "{name} fresh config has zero active notifiers"
            );

            let full = uncomment_examples(&active);
            let cfg_full: StarfaneConfig =
                toml::from_str(&full).unwrap_or_else(|e| panic!("{name} full TOML: {e}\n{full}"));
            cfg_full
                .validate()
                .unwrap_or_else(|e| panic!("{name} full validate: {e}"));
            assert_eq!(cfg_full.web.scoped_tokens.len(), 1, "{name} scoped_tokens");
            assert!(cfg_full.web.scoped_tokens[0].read_only);
            assert_eq!(cfg_full.notifiers.len(), 9, "{name} notifiers");
            let kinds: Vec<NotifierKind> = cfg_full.notifiers.iter().map(|n| n.kind).collect();
            assert_eq!(
                kinds,
                vec![
                    NotifierKind::Feishu,
                    NotifierKind::Telegram,
                    NotifierKind::Discord,
                    NotifierKind::Slack,
                    NotifierKind::Slack,
                    NotifierKind::Wecom,
                    NotifierKind::Qq,
                    NotifierKind::Webhook,
                    NotifierKind::Macos,
                ],
                "{name} notifier kinds"
            );
            assert_eq!(
                cfg_full.notifiers[1].telegram_thread_id().unwrap(),
                Some(42),
                "{name} telegram thread_id"
            );
            assert_eq!(cfg_full.notify_routes.len(), 1, "{name} notify_routes");
            assert_eq!(cfg_full.nodes.len(), 3, "{name} nodes");
            assert_eq!(cfg_full.nodes[0].kind, NodeKindConfig::Ssh);
            assert_eq!(cfg_full.nodes[1].kind, NodeKindConfig::Peer);
            assert_eq!(cfg_full.nodes[1].endpoints.len(), 2);
            assert_eq!(cfg_full.nodes[2].kind, NodeKindConfig::Bridge);
            assert_eq!(cfg_full.custom_agents.len(), 1, "{name} custom_agents");
        }

        // Verify documented `.starfane/team.toml` `[notify]` example parses cleanly.
        let team = TeamConfig::parse("[notify]\nnotifiers = [\"feishu-work\"]\n").unwrap();
        assert_eq!(team.notify_routes.len(), 1);
        assert_eq!(team.notify_routes[0].notifiers, vec!["feishu-work"]);
    }

    #[test]
    fn notifier_config_parsing_and_validation() {
        // Valid Telegram (integer thread_id + custom api_base_url), Discord, Slack webhook, Slack bot, Webhook, macOS.
        let ok: StarfaneConfig = toml::from_str(
            r#"
[[notifiers]]
id = "tg-main"
kind = "telegram"
bot_token_env = "TG_TOKEN"
chat_id = "-100123456"
thread_id = 99
api_base_url = "https://tg-proxy.example.com"

[[notifiers]]
id = "discord-ops"
kind = "discord"
webhook_url_env = "DISCORD_HOOK"
username = "starfane-bot"
thread_id = "1234567890123456789"

[[notifiers]]
id = "slack-hook"
kind = "slack"
webhook_url_env = "SLACK_HOOK"

[[notifiers]]
id = "slack-bot"
kind = "slack"
bot_token_env = "SLACK_BOT_TOKEN"
channel = "C01234567"
api_base_url = "https://slack-proxy.example.com/api"

[[notifiers]]
id = "wecom-ops"
kind = "wecom"
webhook_url_env = "WECOM_HOOK"
mentioned_list = ["alice", "@all"]
mentioned_mobile_list = ["13800001111"]

[[notifiers]]
id = "qq-onebot"
kind = "qq"
api_base_url = "http://127.0.0.1:3000"
group_id = 123456789
user_id = "987654321"
bot_token_env = "QQ_ONEBOT_TOKEN"

[[notifiers]]
id = "qq-hook"
kind = "qq"
webhook_url_env = "QQ_WEBHOOK"

[[notifiers]]
id = "hook-custom"
kind = "webhook"
url = "https://hooks.example.com/events"
secret_env = "HOOK_SECRET"
[notifiers.headers]
X-Starfane-Env = "prod"

[[notifiers]]
id = "mac-local"
kind = "macos"
sound = "Glass"

[[notifiers]]
id = "disabled-incomplete"
kind = "discord"
enabled = false
"#,
        )
        .unwrap();
        ok.validate().unwrap();
        assert_eq!(ok.notifiers[0].telegram_thread_id().unwrap(), Some(99));
        assert_eq!(
            ok.notifiers[1].thread_id.as_deref(),
            Some("1234567890123456789")
        );
        assert_eq!(ok.notifiers[4].kind, NotifierKind::Wecom);
        assert_eq!(ok.notifiers[4].mentioned_list, vec!["alice", "@all"]);
        assert_eq!(ok.notifiers[5].kind, NotifierKind::Qq);
        assert_eq!(ok.notifiers[5].group_id.as_deref(), Some("123456789"));
        assert_eq!(ok.notifiers[5].user_id.as_deref(), Some("987654321"));
        assert_eq!(ok.notifiers[6].kind, NotifierKind::Qq);
        assert_eq!(ok.notifiers[7].headers["X-Starfane-Env"], "prod");

        // String thread_id also works for Telegram.
        let tg_str: StarfaneConfig = toml::from_str(
            r#"
[[notifiers]]
id = "tg-str"
kind = "telegram"
bot_token = "123:abc"
chat_id = "42"
thread_id = "77"
"#,
        )
        .unwrap();
        tg_str.validate().unwrap();
        assert_eq!(tg_str.notifiers[0].telegram_thread_id().unwrap(), Some(77));

        // Interactive Slack Socket Mode + Discord Forum Channel configs with silent test isolation.
        let im_cfg: StarfaneConfig = toml::from_str(
            r#"
[[notifiers]]
id = "slack-dev"
kind = "slack"
interactive = true
silent = true
env_file = "~/.config/starfane/im-test.env"
app_token_env = "SLACK_APP_TOKEN"
bot_token_env = "SLACK_BOT_TOKEN"
channel = "C0CQDJ76RGW"
test_tmux_sessions = ["sf-im-qa"]

[[notifiers]]
id = "discord-dev"
kind = "discord"
interactive = true
silent = true
env_file = "~/.config/starfane/im-test.env"
bot_token_env = "DISCORD_BOT_TOKEN"
forum_channel_id = 1579762434212630559
mention_user_ids = ["12345"]
test_tmux_sessions = ["sf-im-qa"]
"#,
        )
        .unwrap();
        im_cfg.validate().unwrap();
        assert!(im_cfg.notifiers[0].interactive);
        assert!(im_cfg.notifiers[0].silent);
        assert_eq!(
            im_cfg.notifiers[0].env_file.as_deref(),
            Some("~/.config/starfane/im-test.env")
        );
        assert_eq!(
            im_cfg.notifiers[1].forum_channel_id.as_deref(),
            Some("1579762434212630559")
        );
        assert_eq!(im_cfg.notifiers[1].test_tmux_sessions, vec!["sf-im-qa"]);

        // Invalid cases must fail loudly (never silently accepted).
        let bad_cases = [
            // Telegram missing token
            r#"[[notifiers]]
id = "tg-bad"
kind = "telegram"
chat_id = "123"
"#,
            // Telegram missing chat_id
            r#"[[notifiers]]
id = "tg-bad"
kind = "telegram"
bot_token_env = "TG_TOKEN"
"#,
            // Telegram non-positive thread_id
            r#"[[notifiers]]
id = "tg-bad"
kind = "telegram"
bot_token_env = "TG_TOKEN"
chat_id = "123"
thread_id = 0
"#,
            // Telegram non-numeric thread_id
            r#"[[notifiers]]
id = "tg-bad"
kind = "telegram"
bot_token_env = "TG_TOKEN"
chat_id = "123"
thread_id = "not-a-number"
"#,
            // Telegram invalid api_base_url scheme
            r#"[[notifiers]]
id = "tg-bad"
kind = "telegram"
bot_token_env = "TG_TOKEN"
chat_id = "123"
api_base_url = "ftp://example.com"
"#,
            // Discord missing webhook_url / webhook_url_env
            r#"[[notifiers]]
id = "dc-bad"
kind = "discord"
"#,
            // Discord invalid thread_id query injection
            r#"[[notifiers]]
id = "dc-bad"
kind = "discord"
webhook_url = "https://discord.com/api/webhooks/1/tok"
thread_id = "123&wait=true"
"#,
            // Discord username > 80 chars
            r#"[[notifiers]]
id = "dc-bad"
kind = "discord"
webhook_url = "https://discord.com/api/webhooks/1/tok"
username = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
"#,
            // Slack missing both modes
            r#"[[notifiers]]
id = "sl-bad"
kind = "slack"
"#,
            // Slack configuring BOTH webhook and bot token
            r#"[[notifiers]]
id = "sl-bad"
kind = "slack"
webhook_url_env = "SLACK_HOOK"
bot_token_env = "SLACK_BOT"
channel = "C123"
"#,
            // Slack bot mode missing channel
            r#"[[notifiers]]
id = "sl-bad"
kind = "slack"
bot_token_env = "SLACK_BOT"
"#,
            // Slack webhook mode with api_base_url
            r#"[[notifiers]]
id = "sl-bad"
kind = "slack"
webhook_url = "https://hooks.slack.com/services/T/B/X"
api_base_url = "https://slack.com/api"
"#,
            // WeCom missing webhook_url / webhook_url_env
            r#"[[notifiers]]
id = "wc-bad"
kind = "wecom"
"#,
            // WeCom empty mentioned_list entry
            r#"[[notifiers]]
id = "wc-bad"
kind = "wecom"
webhook_url = "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=test"
mentioned_list = ["   "]
"#,
            // Slack interactive missing app_token/app_token_env
            r#"[[notifiers]]
id = "sl-int-bad"
kind = "slack"
interactive = true
bot_token_env = "SLACK_BOT_TOKEN"
channel = "C01234567"
"#,
            // Discord interactive missing forum_channel_id / channel
            r#"[[notifiers]]
id = "dc-int-bad"
kind = "discord"
interactive = true
bot_token_env = "DISCORD_BOT_TOKEN"
"#,
            // QQ missing both OneBot api_base_url and webhook_url
            r#"[[notifiers]]
id = "qq-bad"
kind = "qq"
"#,
            // QQ OneBot mode missing group_id / user_id
            r#"[[notifiers]]
id = "qq-bad"
kind = "qq"
api_base_url = "http://127.0.0.1:3000"
"#,
            // QQ OneBot mode invalid non-numeric group_id
            r#"[[notifiers]]
id = "qq-bad"
kind = "qq"
api_base_url = "http://127.0.0.1:3000"
group_id = "not-numeric"
"#,
            // QQ ambiguous both webhook and OneBot api_base_url
            r#"[[notifiers]]
id = "qq-bad"
kind = "qq"
api_base_url = "http://127.0.0.1:3000"
group_id = "12345"
webhook_url = "https://qq-gateway.example.com/hook"
"#,
            // Webhook invalid header name
            r#"[[notifiers]]
id = "wh-bad"
kind = "webhook"
url = "https://hooks.example.com/ev"
[notifiers.headers]
"Bad:Header" = "v"
"#,
        ];
        for (idx, src) in bad_cases.iter().enumerate() {
            let cfg: StarfaneConfig =
                toml::from_str(src).unwrap_or_else(|e| panic!("case {idx} should parse TOML: {e}"));
            assert!(
                cfg.validate().is_err(),
                "case {idx} should fail validate():\n{src}"
            );
        }

        // team.toml must reject all new secret/endpoint keys.
        for key in [
            "webhook_url",
            "webhook_url_env",
            "bot_token_env",
            "api_base_url",
            "channel",
            "group_id",
            "user_id",
            "thread_id",
        ] {
            let src = format!("[notify]\nnotifiers = [\"ops\"]\n{key} = \"bad\"\n");
            let err = TeamConfig::parse(&src).unwrap_err();
            assert!(err.contains(key), "expected {key} in error: {err}");
        }
    }

    #[test]
    fn ssh_node_config_defaults_and_overrides() {
        // Legacy SSH node TOML omitting all new fields remains 100% valid with sane defaults.
        let legacy: StarfaneConfig = toml::from_str(
            r#"
[[nodes]]
id = "gpu-a"
kind = "ssh"
ssh_target = "ubuntu@gpu-a"
"#,
        )
        .unwrap();
        legacy.validate().unwrap();
        let node = &legacy.nodes[0];
        assert_eq!(node.ssh_bin, "");
        assert_eq!(node.ssh_bin_override(), None);
        assert_eq!(node.connect_timeout_secs, DEFAULT_SSH_CONNECT_TIMEOUT_SECS);
        assert!(node.compression);
        assert!(node.push_watch);
        assert!(node.zellij_enabled);
        assert_eq!(node.zellij_bin, "zellij");
        assert!(!node.include_shell_panes);
        assert_eq!(node.agent_bin(starfane_proto::AgentKind::Claude), "claude");
        assert_eq!(node.agent_bin(starfane_proto::AgentKind::Codex), "codex");
        assert_eq!(node.agent_bin(starfane_proto::AgentKind::Agy), "agy");

        // Explicit overrides parse and validate cleanly (including push_watch=false and ssh_peer alias).
        let custom: StarfaneConfig = toml::from_str(
            r#"
[[nodes]]
id = "gpu-b"
kind = "ssh"
ssh_target = "ubuntu@gpu-b"
ssh_bin = "/opt/bin/fake-ssh"
connect_timeout_secs = 12
compression = false
push_watch = false
include_shell_panes = true
claude_bin = "/home/ubuntu/.local/bin/claude"
codex_bin = "/home/ubuntu/.npm-global/bin/codex"
agy_bin = "/home/ubuntu/.local/bin/agy"

[[nodes]]
id = "mac-tun"
kind = "ssh_peer"
ssh_target = "mac-xiling"
"#,
        )
        .unwrap();
        custom.validate().unwrap();
        let n = &custom.nodes[0];
        assert_eq!(n.ssh_bin_override().as_deref(), Some("/opt/bin/fake-ssh"));
        assert_eq!(n.connect_timeout_secs, 12);
        assert!(!n.compression);
        assert!(!n.push_watch);
        assert!(n.include_shell_panes);
        assert_eq!(
            n.agent_bin(starfane_proto::AgentKind::Claude),
            "/home/ubuntu/.local/bin/claude"
        );
        assert_eq!(
            n.agent_bin(starfane_proto::AgentKind::Codex),
            "/home/ubuntu/.npm-global/bin/codex"
        );
        assert_eq!(
            n.agent_bin(starfane_proto::AgentKind::Agy),
            "/home/ubuntu/.local/bin/agy"
        );
        let tun = &custom.nodes[1];
        assert_eq!(tun.kind, NodeKindConfig::Peer);
        assert_eq!(tun.ssh_target, "mac-xiling");
        assert!(tun.endpoints.is_empty());
        assert!(tun.push_watch);

        // Zero connect_timeout_secs fails validation.
        let bad: StarfaneConfig = toml::from_str(
            r#"
[[nodes]]
id = "gpu-bad"
kind = "ssh"
ssh_target = "ubuntu@gpu-bad"
connect_timeout_secs = 0
"#,
        )
        .unwrap();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn detect_local_host_display_name_is_non_empty_and_peer_friendly() {
        let detected = detect_local_host_display_name();
        assert!(!detected.trim().is_empty());
        assert!(!detected.eq_ignore_ascii_case("local"));
        assert!(!detected.eq_ignore_ascii_case("localhost"));
        assert_eq!(LocalNodeConfig::default().display_name, "");
    }

    #[test]
    fn agents_policy_validation_and_allowlist() {
        use starfane_proto::AgentKind;

        // Default config is completely unrestricted for all coding agents and Shell.
        let def = StarfaneConfig::default();
        def.validate().unwrap();
        assert_eq!(def.paths.mutagen, "");
        assert_eq!(def.mutagen_bin(), "mutagen");
        for agent in [
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Agy,
            AgentKind::Shell,
        ] {
            assert!(def.agents.is_host_allowed(agent, "local"));
            assert!(def.agents.is_host_allowed(agent, "vps-1"));
        }
        assert!(def.agents.policy_for(AgentKind::Claude).is_some());
        assert!(def.agents.policy_for(AgentKind::Codex).is_some());
        assert!(def.agents.policy_for(AgentKind::Agy).is_some());
        assert!(def.agents.policy_for(AgentKind::Shell).is_none());

        // Valid configured policies referencing `"local"` and configured `nodes[].id`.
        let ok: StarfaneConfig = toml::from_str(
            r#"
[paths]
mutagen = "/opt/homebrew/bin/mutagen"

[[nodes]]
id = "vps-a"
kind = "ssh"
ssh_target = "root@vps-a"

[[nodes]]
id = "mac-b"
kind = "peer"
endpoints = ["http://10.0.0.2:7878"]

[agents.claude]
default_host = "vps-a"
allowed_hosts = ["vps-a", "local"]

[agents.codex]
default_host = "mac-b"

[agents.agy]
default_host = "local"
allowed_hosts = ["local"]
"#,
        )
        .unwrap();
        ok.validate().unwrap();
        assert_eq!(ok.mutagen_bin(), "/opt/homebrew/bin/mutagen");
        assert!(ok.agents.is_host_allowed(AgentKind::Claude, "vps-a"));
        assert!(ok.agents.is_host_allowed(AgentKind::Claude, "local"));
        assert!(ok.agents.is_host_allowed(AgentKind::Claude, ""));
        assert!(!ok.agents.is_host_allowed(AgentKind::Claude, "mac-b"));
        // Empty allowed_hosts remains unrestricted even when default_host is set.
        assert!(ok.agents.is_host_allowed(AgentKind::Codex, "local"));
        assert!(ok.agents.is_host_allowed(AgentKind::Codex, "vps-a"));
        assert!(ok.agents.is_host_allowed(AgentKind::Codex, "mac-b"));
        // Restricted agy allows only local.
        assert!(ok.agents.is_host_allowed(AgentKind::Agy, "local"));
        assert!(!ok.agents.is_host_allowed(AgentKind::Agy, "vps-a"));

        // Invalid: unknown default_host.
        let bad_def: StarfaneConfig = toml::from_str(
            r#"
[agents.claude]
default_host = "missing-host"
"#,
        )
        .unwrap();
        let err = bad_def.validate().unwrap_err();
        assert!(err.contains("default_host"), "{err}");

        // Invalid: unknown entry in allowed_hosts.
        let bad_allow: StarfaneConfig = toml::from_str(
            r#"
[agents.codex]
allowed_hosts = ["local", "ghost"]
"#,
        )
        .unwrap();
        let err = bad_allow.validate().unwrap_err();
        assert!(err.contains("allowed_hosts"), "{err}");

        // Invalid: empty entry in allowed_hosts.
        let bad_empty: StarfaneConfig = toml::from_str(
            r#"
[agents.agy]
allowed_hosts = ["  "]
"#,
        )
        .unwrap();
        assert!(bad_empty.validate().is_err());

        // Invalid: default_host not present in non-empty allowed_hosts.
        let bad_mismatch: StarfaneConfig = toml::from_str(
            r#"
[[nodes]]
id = "vps-a"
kind = "ssh"
ssh_target = "root@vps-a"

[agents.claude]
default_host = "local"
allowed_hosts = ["vps-a"]
"#,
        )
        .unwrap();
        let err = bad_mismatch.validate().unwrap_err();
        assert!(
            err.contains("default_host") && err.contains("allowed_hosts"),
            "{err}"
        );
    }

    #[test]
    fn effective_auto_suspend_idle_mins_precedence_and_ssh_target() {
        // Default: disabled (0) everywhere.
        let def = StarfaneConfig::default();
        assert_eq!(def.discovery.auto_suspend_idle_mins, 0);
        assert_eq!(def.effective_auto_suspend_idle_mins("local"), 0);
        assert_eq!(def.effective_auto_suspend_idle_mins("any-host"), 0);
        assert!(!def.host_has_ssh_target("local"));

        // Global = 30m, inherit vs opt-out Some(0) vs override Some(10).
        let cfg: StarfaneConfig = toml::from_str(
            r#"
[discovery]
auto_suspend_idle_mins = 30

[[nodes]]
id = "vps-inherit"
kind = "ssh"
ssh_target = "root@vps-inherit"

[[nodes]]
id = "vps-optout"
kind = "ssh"
ssh_target = "root@vps-optout"
auto_suspend_idle_mins = 0

[[nodes]]
id = "vps-fast"
kind = "ssh"
ssh_target = "root@vps-fast"
auto_suspend_idle_mins = 10

[[nodes]]
id = "peer-tunnel"
kind = "peer"
ssh_target = "mac-tun"
endpoints = ["http://127.0.0.1:7878"]

[[nodes]]
id = "peer-http-only"
kind = "peer"
endpoints = ["http://10.0.0.5:7878"]
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.effective_auto_suspend_idle_mins("local"), 30);
        assert_eq!(cfg.effective_auto_suspend_idle_mins(""), 30);
        assert_eq!(cfg.effective_auto_suspend_idle_mins("vps-inherit"), 30);
        assert_eq!(cfg.effective_auto_suspend_idle_mins("vps-optout"), 0);
        assert_eq!(cfg.effective_auto_suspend_idle_mins("vps-fast"), 10);

        // `has_ssh_target`: false for local, true for ssh nodes, true for peer with ssh_target,
        // false for HTTP-only peer.
        assert!(!cfg.host_has_ssh_target("local"));
        assert!(cfg.host_has_ssh_target("vps-inherit"));
        assert!(cfg.host_has_ssh_target("vps-optout"));
        assert!(cfg.host_has_ssh_target("peer-tunnel"));
        assert!(!cfg.host_has_ssh_target("peer-http-only"));

        // Global = 0 (disabled), single node opts in with Some(15).
        let node_only: StarfaneConfig = toml::from_str(
            r#"
[[nodes]]
id = "low-ram-vps"
kind = "ssh"
ssh_target = "root@vps"
auto_suspend_idle_mins = 15
"#,
        )
        .unwrap();
        node_only.validate().unwrap();
        assert_eq!(node_only.effective_auto_suspend_idle_mins("local"), 0);
        assert_eq!(
            node_only.effective_auto_suspend_idle_mins("low-ram-vps"),
            15
        );
    }

    #[test]
    fn effective_sync_config_supports_paths_and_sync_sections_and_validates() {
        let def = StarfaneConfig::default();
        def.validate().unwrap();
        assert_eq!(def.sync, crate::sync::SyncConfig::default());
        assert_eq!(def.effective_sync_config().effective_bin(), "mutagen");

        // `[paths].mutagen` fallback when `[sync].mutagen_bin` is empty.
        let via_paths: StarfaneConfig = toml::from_str(
            r#"
[paths]
mutagen = "  /opt/homebrew/bin/mutagen  "
"#,
        )
        .unwrap();
        via_paths.validate().unwrap();
        assert_eq!(
            via_paths.effective_sync_config().mutagen_bin,
            "/opt/homebrew/bin/mutagen"
        );
        assert_eq!(via_paths.mutagen_bin(), "/opt/homebrew/bin/mutagen");

        // `[sync].mutagen_bin` takes precedence over `[paths].mutagen`.
        let via_sync: StarfaneConfig = toml::from_str(
            r#"
[paths]
mutagen = "/opt/homebrew/bin/mutagen"

[sync]
mutagen_bin = "/usr/local/bin/mutagen"
sync_mode = "two-way-safe"
default_ignores = [".git", "target"]
timeout_secs = 45
"#,
        )
        .unwrap();
        via_sync.validate().unwrap();
        let eff = via_sync.effective_sync_config();
        assert_eq!(eff.mutagen_bin, "/usr/local/bin/mutagen");
        assert_eq!(eff.effective_bin(), "/usr/local/bin/mutagen");
        assert_eq!(eff.effective_sync_mode(), "two-way-safe");
        assert_eq!(eff.timeout_secs, 45);
        assert_eq!(eff.default_ignores, vec![".git", "target"]);
        assert_eq!(via_sync.mutagen_bin(), "/usr/local/bin/mutagen");

        // Validation catches invalid `[sync]` and invalid `[paths].mutagen` fallback.
        let bad_sync: StarfaneConfig = toml::from_str(
            r#"
[sync]
mutagen_bin = "--flag"
"#,
        )
        .unwrap();
        assert!(bad_sync.validate().is_err());

        let bad_paths_mutagen: StarfaneConfig = toml::from_str(
            r#"
[paths]
mutagen = "-evil"
"#,
        )
        .unwrap();
        assert!(bad_paths_mutagen.validate().is_err());
    }

    #[test]
    fn feishu_topic_mention_config_defaults_fallback_and_validation() {
        let def = StarfaneConfig::default();
        assert!(def.feishu.mention_in_topic_replies);
        assert!(def.feishu.mention_open_ids.is_empty());
        assert!(def.feishu.effective_topic_mention_ids().is_empty());
        def.validate().unwrap();

        // Fallback to `allow_open_ids` (trimmed, deduplicated, non-empty) when `mention_open_ids` is empty.
        let fallback_cfg: StarfaneConfig = toml::from_str(
            r#"
[feishu]
allow_open_ids = ["  ou_me ", "", "ou_me", "ou_other"]
"#,
        )
        .unwrap();
        fallback_cfg.validate().unwrap();
        assert!(fallback_cfg.feishu.mention_in_topic_replies);
        assert_eq!(
            fallback_cfg.feishu.effective_topic_mention_ids(),
            vec!["ou_me".to_string(), "ou_other".to_string()]
        );

        // Explicit `mention_open_ids` overrides `allow_open_ids` fallback.
        let override_cfg: StarfaneConfig = toml::from_str(
            r#"
[feishu]
allow_open_ids = ["ou_me"]
mention_open_ids = [" ou_team.lead-1 ", "ou_2_a"]
"#,
        )
        .unwrap();
        override_cfg.validate().unwrap();
        assert_eq!(
            override_cfg.feishu.effective_topic_mention_ids(),
            vec!["ou_team.lead-1".to_string(), "ou_2_a".to_string()]
        );

        // `mention_in_topic_replies = false` suppresses mentions completely.
        let disabled_cfg: StarfaneConfig = toml::from_str(
            r#"
[feishu]
allow_open_ids = ["ou_me"]
mention_open_ids = ["ou_lead"]
mention_in_topic_replies = false
"#,
        )
        .unwrap();
        disabled_cfg.validate().unwrap();
        assert!(disabled_cfg.feishu.effective_topic_mention_ids().is_empty());

        // Invalid `mention_open_ids` entries fail `validate()`.
        for bad_entry in [
            "\"\"",
            "\"   \"",
            "\"ou_bad<tag>\"",
            "\"ou_bad>tag\"",
            "\"ou bad\"",
            "\"ou\\\"quote\"",
            "\"ou'quote\"",
            "\"ou\\u0007ctrl\"",
        ] {
            let src = format!("[feishu]\nmention_open_ids = [{bad_entry}]\n");
            let parsed: StarfaneConfig = toml::from_str(&src).unwrap();
            let err = parsed.validate().unwrap_err();
            assert!(
                err.contains("mention_open_ids"),
                "expected mention_open_ids error for {bad_entry}: {err}"
            );
        }
    }

    #[test]
    fn ssh_node_zellij_config_defaults_and_overrides() {
        let def_node = NodeConfig::default();
        assert!(def_node.zellij_enabled);
        assert_eq!(def_node.zellij_bin, "zellij");

        let cfg: StarfaneConfig = toml::from_str(
            r#"
[[nodes]]
id = "gpu-default"
kind = "ssh"
ssh_target = "ubuntu@gpu-default"

[[nodes]]
id = "gpu-custom"
kind = "ssh"
ssh_target = "ubuntu@gpu-custom"
zellij_enabled = false
zellij_bin = "/opt/homebrew/bin/zellij"
"#,
        )
        .unwrap();
        cfg.validate().unwrap();

        let n0 = &cfg.nodes[0];
        assert!(n0.zellij_enabled);
        assert_eq!(n0.zellij_bin, "zellij");

        let n1 = &cfg.nodes[1];
        assert!(!n1.zellij_enabled);
        assert_eq!(n1.zellij_bin, "/opt/homebrew/bin/zellij");

        let bad: StarfaneConfig = toml::from_str(
            r#"
[[nodes]]
id = "gpu-bad-zj"
kind = "ssh"
ssh_target = "ubuntu@gpu-bad-zj"
zellij_bin = "zellij\nbad"
"#,
        )
        .unwrap();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn notify_feishu_unread_to_inbox_defaults_and_overrides() {
        let def = NotifyConfig::default();
        assert_eq!(def.feishu_unread_to_inbox_after_secs, 600);

        let cfg_default: StarfaneConfig = toml::from_str("").unwrap();
        assert_eq!(cfg_default.notify.feishu_unread_to_inbox_after_secs, 600);

        let cfg_partial: StarfaneConfig = toml::from_str("[notify]\ncooldown_secs = 30\n").unwrap();
        assert_eq!(cfg_partial.notify.cooldown_secs, 30);
        assert_eq!(cfg_partial.notify.feishu_unread_to_inbox_after_secs, 600);

        let cfg_disabled: StarfaneConfig =
            toml::from_str("[notify]\nfeishu_unread_to_inbox_after_secs = 0\n").unwrap();
        cfg_disabled.validate().unwrap();
        assert_eq!(cfg_disabled.notify.feishu_unread_to_inbox_after_secs, 0);

        let cfg_custom: StarfaneConfig =
            toml::from_str("[notify]\nfeishu_unread_to_inbox_after_secs = 300\n").unwrap();
        cfg_custom.validate().unwrap();
        assert_eq!(cfg_custom.notify.feishu_unread_to_inbox_after_secs, 300);
    }

    #[test]
    fn docs_config_validation_and_feishu_resolver_auto_modes() {
        // Default auto mode: [docs].enabled = true, zero Feishu channels => resolver inactive.
        let def_cfg: StarfaneConfig = toml::from_str("").unwrap();
        def_cfg.validate().unwrap();
        assert!(def_cfg.docs.enabled);
        assert_eq!(def_cfg.effective_feishu_doc_resolver(), None);

        // Auto mode picks up legacy [feishu] enabled = true.
        let legacy_feishu: StarfaneConfig = toml::from_str(
            r#"
[feishu]
enabled = true
lark_cli = "/opt/bin/lark-cli"
"#,
        )
        .unwrap();
        legacy_feishu.validate().unwrap();
        assert_eq!(
            legacy_feishu.effective_feishu_doc_resolver(),
            Some(("/opt/bin/lark-cli".to_string(), None))
        );

        // Auto mode picks up [[notifiers]] kind = "feishu" including profile.
        let notifier_feishu: StarfaneConfig = toml::from_str(
            r#"
[[notifiers]]
id = "work-lark"
kind = "feishu"
enabled = true
profile = "corp"
lark_cli = "lark-custom"
chat_id = "oc_abc"
"#,
        )
        .unwrap();
        notifier_feishu.validate().unwrap();
        assert_eq!(
            notifier_feishu.effective_feishu_doc_resolver(),
            Some(("lark-custom".to_string(), Some("corp".to_string())))
        );

        // Explicit feishu_resolver.enabled = true works even with no Feishu notifications configured.
        let explicit_on: StarfaneConfig = toml::from_str(
            r#"
[docs.feishu_resolver]
enabled = true
lark_cli = "/usr/local/bin/lark-cli"
profile = "personal"
"#,
        )
        .unwrap();
        explicit_on.validate().unwrap();
        assert_eq!(
            explicit_on.effective_feishu_doc_resolver(),
            Some((
                "/usr/local/bin/lark-cli".to_string(),
                Some("personal".to_string())
            ))
        );

        // Explicit feishu_resolver.enabled = false or docs.enabled = false suppresses resolver.
        let explicit_off: StarfaneConfig = toml::from_str(
            r#"
[feishu]
enabled = true
[docs.feishu_resolver]
enabled = false
"#,
        )
        .unwrap();
        explicit_off.validate().unwrap();
        assert_eq!(explicit_off.effective_feishu_doc_resolver(), None);

        // Custom domains + validation.
        let custom_ok: StarfaneConfig = toml::from_str(
            r#"
[docs]
providers = ["feishu", "wiki_internal"]
[[docs.custom_domains]]
provider = "wiki_internal"
host = "*.corp.example.com"
path_prefix = "/wiki"
kind = "wiki"
label = "内网 Wiki"
"#,
        )
        .unwrap();
        custom_ok.validate().unwrap();
        assert_eq!(custom_ok.docs.custom_domains[0].label, "内网 Wiki");

        let custom_bad_host: StarfaneConfig = toml::from_str(
            r#"
[[docs.custom_domains]]
provider = "wiki"
host = "https://wiki.corp.com"
"#,
        )
        .unwrap();
        assert!(custom_bad_host.validate().is_err());

        let custom_bad_prov: StarfaneConfig = toml::from_str(
            r#"
[[docs.custom_domains]]
provider = "BadProvider!"
host = "wiki.corp.com"
"#,
        )
        .unwrap();
        assert!(custom_bad_prov.validate().is_err());
    }

    #[test]
    fn recovery_config_defaults_and_validation() {
        let def = StarfaneConfig::default();
        def.validate().unwrap();
        assert!(def.recovery.enabled);
        assert!(def.recovery.auto_continue);
        assert_eq!(def.recovery.backoff_secs, vec![8, 25]);
        assert_eq!(def.recovery.max_retries, 2);
        assert_eq!(def.recovery.max_retries_per_hour, 6);
        assert_eq!(def.recovery.continue_text, "continue");
        assert!(def.recovery.notify_on_retry);
        assert!(def.recovery.allows_agent(starfane_proto::AgentKind::Agy));
        assert!(def.recovery.allows_agent(starfane_proto::AgentKind::Claude));
        assert!(def.recovery.allows_agent(starfane_proto::AgentKind::Codex));
        assert!(!def.recovery.allows_agent(starfane_proto::AgentKind::Shell));
        assert_eq!(def.recovery.backoff_ms_for_attempt(0), 8_000);
        assert_eq!(def.recovery.backoff_ms_for_attempt(1), 25_000);
        assert_eq!(def.recovery.backoff_ms_for_attempt(9), 25_000);

        let partial: StarfaneConfig =
            toml::from_str("[recovery]\nmax_retries = 3\nagents = [\"agy\", \"claude\"]\n")
                .unwrap();
        partial.validate().unwrap();
        assert_eq!(partial.recovery.backoff_secs, vec![8, 25]);
        assert!(!partial
            .recovery
            .allows_agent(starfane_proto::AgentKind::Codex));

        for bad_toml in [
            "[recovery]\nmax_retries = 6\n",
            "[recovery]\nmax_retries_per_hour = 31\n",
            "[recovery]\nbackoff_secs = []\n",
            "[recovery]\nbackoff_secs = [1]\n",
            "[recovery]\nbackoff_secs = [601]\n",
            "[recovery]\ncontinue_text = \"\"\n",
            "[recovery]\ncontinue_text = \"/login\"\n",
            "[recovery]\ncontinue_text = \"a\\nb\"\n",
            "[recovery]\nagents = [\"shell\"]\n",
        ] {
            let parsed: StarfaneConfig = toml::from_str(bad_toml).unwrap();
            assert!(
                parsed.validate().is_err(),
                "expected validation failure for:\n{bad_toml}"
            );
        }
    }

    #[test]
    fn custom_agents_config_and_adapters_dir_autoload_and_validation() {
        let dir = std::env::temp_dir().join(format!(
            "sf-cfg-custom-{}-{}",
            std::process::id(),
            starfane_proto::id::now_ms()
        ));
        std::fs::create_dir_all(dir.join("adapters")).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            r#"
[[custom_agents]]
id = "opencode"
preset = "opencode"
default_model = "anthropic/claude-sonnet-4"
"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("adapters/10-aider.toml"),
            r#"
id = "aider"
preset = "aider"
"#,
        )
        .unwrap();

        let cfg = StarfaneConfig::load(&dir.join("config.toml")).unwrap();
        assert_eq!(cfg.custom_agents.len(), 2);
        assert_eq!(cfg.custom_agents[0].id, "opencode");
        assert_eq!(cfg.custom_agents[0].display_name, "OpenCode");
        assert_eq!(cfg.custom_agents[1].id, "aider");
        assert_eq!(cfg.custom_process_matchers().len(), 2);
        assert!(cfg.find_custom_agent("opencode").is_some());
        assert!(cfg.find_custom_agent("aider").is_some());

        // Duplicate id across config.toml + adapters/*.toml must fail validation.
        std::fs::write(
            dir.join("adapters/20-dup.toml"),
            "id = \"opencode\"\npreset = \"opencode\"\n",
        )
        .unwrap();
        assert!(StarfaneConfig::load(&dir.join("config.toml")).is_err());
        let _ = std::fs::remove_dir_all(&dir);

        let bad_builtin: StarfaneConfig =
            toml::from_str("[[custom_agents]]\nid = \"claude\"\nbin = \"claude\"\n").unwrap();
        assert!(bad_builtin.validate().is_err());

        let bad_host: StarfaneConfig = toml::from_str(
            "[[custom_agents]]\nid = \"goose\"\npreset = \"goose\"\nallowed_hosts = [\"ghost-node\"]\n",
        )
        .unwrap();
        assert!(bad_host.validate().is_err());
    }

    #[test]
    fn web_presets_extended_and_tunnel_auth_guard() {
        let ok_cfg: StarfaneConfig = toml::from_str(
            r#"
[web]
auth_enabled = true
presets = ["easytier", "tailscale", "zerotier", "wireguard", "headscale", "frp", "cloudflare_tunnel"]
zerotier_cidrs = ["10.147.17.0/24", "fc89:abcd::/40"]
wireguard_cidrs = ["10.66.66.0/24", "fd42:42:42::/64"]
allowed_hosts = ["code.example.com"]
"#,
        )
        .unwrap();
        ok_cfg.validate().unwrap();

        // Private overlay presets MAY run with auth_enabled = false when user explicitly opts in.
        let overlay_no_auth: StarfaneConfig = toml::from_str(
            r#"
[web]
auth_enabled = false
presets = ["zerotier", "wireguard", "headscale"]
wireguard_cidrs = ["10.66.0.0/16"]
"#,
        )
        .unwrap();
        overlay_no_auth.validate().unwrap();

        // Reverse tunnels MUST reject auth_enabled = false!
        for tunnel_preset in ["frp", "cloudflare_tunnel", "FRP", "Cloudflare_Tunnel"] {
            let bad = WebConfig {
                auth_enabled: false,
                presets: vec![tunnel_preset.to_string()],
                ..WebConfig::default()
            };
            let err = bad
                .validate()
                .expect_err("reverse tunnel preset with auth_enabled = false must be rejected");
            assert!(
                err.contains("auth_enabled = true"),
                "unexpected error message: {err}"
            );
        }

        // Wildcard /0 CIDRs in wireguard_cidrs or zerotier_cidrs must be rejected.
        let bad_wg = WebConfig {
            presets: vec!["wireguard".into()],
            wireguard_cidrs: vec!["0.0.0.0/0".into()],
            ..WebConfig::default()
        };
        assert!(bad_wg.validate().is_err());

        let bad_zt = WebConfig {
            presets: vec!["zerotier".into()],
            zerotier_cidrs: vec!["::/0".into()],
            ..WebConfig::default()
        };
        assert!(bad_zt.validate().is_err());

        let bad_preset = WebConfig {
            presets: vec!["ngrok_unverified".into()],
            ..WebConfig::default()
        };
        assert!(bad_preset.validate().is_err());
    }

    #[test]
    fn bridge_node_config_parsing_and_validation() {
        let cfg: StarfaneConfig = toml::from_str(
            r#"
[[nodes]]
id = "office-pc"
display_name = "办公室工作站"
kind = "bridge"
bridge_provider = "todesk"
exec_cmd = ["/usr/local/bin/todesk-relay", "--device", "987654321", "{cmd}"]

[[nodes]]
id = "cf-box"
kind = "bridge"
bridge_provider = "cloudflared"
exec_cmd = ["ssh", "-o", "ProxyCommand=cloudflared access ssh --hostname %h", "dev@ssh.example.com"]
push_cmd = ["scp", "-o", "ProxyCommand=cloudflared access ssh --hostname %h", "{src}", "dev@ssh.example.com:{dst}"]
pull_cmd = ["scp", "-o", "ProxyCommand=cloudflared access ssh --hostname %h", "dev@ssh.example.com:{src}", "{dst}"]
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.nodes.len(), 2);
        assert_eq!(cfg.nodes[0].kind, NodeKindConfig::Bridge);
        assert_eq!(cfg.nodes[0].normalized_bridge_provider().unwrap(), "todesk");
        assert_eq!(cfg.nodes[0].effective_ownership(), NotifyOwnership::Hub);
        assert_eq!(
            cfg.nodes[1].normalized_bridge_provider().unwrap(),
            "cloudflared"
        );

        for provider in SUPPORTED_BRIDGE_PROVIDERS {
            let n = NodeConfig {
                id: "b1".into(),
                kind: NodeKindConfig::Bridge,
                bridge_provider: (*provider).to_string(),
                exec_cmd: vec!["/bin/sh".into(), "-c".into(), "{cmd}".into()],
                ..NodeConfig::default()
            };
            n.validate().unwrap();
        }

        // Empty exec_cmd rejected
        let empty_exec = NodeConfig {
            id: "b-empty".into(),
            kind: NodeKindConfig::Bridge,
            bridge_provider: "uuremote".into(),
            exec_cmd: Vec::new(),
            ..NodeConfig::default()
        };
        assert!(empty_exec.validate().is_err());

        // Unknown bridge_provider rejected
        let bad_provider = NodeConfig {
            id: "b-bad".into(),
            kind: NodeKindConfig::Bridge,
            bridge_provider: "teamviewer_unknown".into(),
            exec_cmd: vec!["/bin/true".into()],
            ..NodeConfig::default()
        };
        assert!(bad_provider.validate().is_err());

        // Control chars in exec_cmd rejected
        let bad_ctrl = NodeConfig {
            id: "b-ctrl".into(),
            kind: NodeKindConfig::Bridge,
            bridge_provider: "sunlogin".into(),
            exec_cmd: vec!["/bin/sh".into(), "bad\narg".into()],
            ..NodeConfig::default()
        };
        assert!(bad_ctrl.validate().is_err());
    }
}
