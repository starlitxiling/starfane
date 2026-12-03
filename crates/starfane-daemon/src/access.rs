//! Precompiled network-agnostic inbound access control (`AccessGate`).
//!
//! Replaces per-request string CIDR parsing and EasyTier/Tailscale hardcoding with:
//! - IPv4 & IPv6 CIDR matching (with automatic `::ffff:a.b.c.d` IPv4-mapped normalization)
//! - Exact & wildcard `Host` / `Origin` matching (including reverse-proxy ports 80/443/omitted)
//! - Optional named presets (`easytier`, `tailscale`, `zerotier`, `wireguard`, `headscale`,
//!   `frp`, `cloudflare_tunnel`) and 100% backward compat with legacy fields
//! - Scoped tokens (`read_only` viewer tokens or peer federation tokens)

use crate::config::{parse_ip_cidr, WebConfig, DEFAULT_EASYTIER_CIDR};
use crate::core::net_probe::{
    detect_local_interfaces_cached, extract_safe_preset_cidrs, DetectedNetInterface,
};
use std::net::IpAddr;

const TAILSCALE_V4_CIDR: &str = "100.64.0.0/10";
const TAILSCALE_V6_ULA_CIDR: &str = "fd7a:115c:a1e0::/48";
/// RFC 4193 Unique Local IPv6 Unicast (`fc00::/7`, covering ZeroTier 6plane `fcxx::` and `fdxx::`).
const ZEROTIER_RFC4193_V6_CIDR: &str = "fc00::/7";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpCidr {
    V4 { net: u32, mask: u32 },
    V6 { net: u128, mask: u128 },
}

impl IpCidr {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let (ip, prefix) = parse_ip_cidr(raw)?;
        Ok(match ip {
            IpAddr::V4(v4) => {
                let mask = if prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - prefix)
                };
                IpCidr::V4 {
                    net: u32::from(v4) & mask,
                    mask,
                }
            }
            IpAddr::V6(v6) => {
                let mask = if prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - prefix)
                };
                IpCidr::V6 {
                    net: u128::from(v6) & mask,
                    mask,
                }
            }
        })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (*self, ip) {
            (IpCidr::V4 { net, mask }, IpAddr::V4(v4)) => (u32::from(v4) & mask) == net,
            (IpCidr::V4 { net, mask }, IpAddr::V6(v6)) => v6
                .to_ipv4_mapped()
                .is_some_and(|v4| (u32::from(v4) & mask) == net),
            (IpCidr::V6 { net, mask }, IpAddr::V6(v6)) => (u128::from(v6) & mask) == net,
            (IpCidr::V6 { .. }, IpAddr::V4(_)) => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPattern {
    Exact {
        host: String,
        port: Option<u16>,
    },
    WildcardSuffix {
        suffix: String, // e.g. ".ts.net" for "*.ts.net"
        port: Option<u16>,
    },
}

impl HostPattern {
    pub fn parse(raw: &str) -> Option<Self> {
        let (host_part, port) = split_host_port(raw)?;
        let lower = host_part.to_ascii_lowercase();
        if lower.is_empty() || lower.contains('/') || lower.contains('@') {
            return None;
        }
        if let Some(suffix) = lower.strip_prefix("*.") {
            if !suffix.is_empty() {
                return Some(HostPattern::WildcardSuffix {
                    suffix: format!(".{suffix}"),
                    port,
                });
            }
            return None;
        }
        Some(HostPattern::Exact { host: lower, port })
    }

    pub fn matches(&self, host_only_lower: &str, req_port: Option<u16>, web_port: u16) -> bool {
        let (host_ok, allowed_port) = match self {
            HostPattern::Exact { host, port } => (host_only_lower == host, *port),
            HostPattern::WildcardSuffix { suffix, port } => (
                host_only_lower.ends_with(suffix.as_str()) && host_only_lower.len() > suffix.len(),
                *port,
            ),
        };
        if !host_ok {
            return false;
        }
        match allowed_port {
            Some(p) => req_port == Some(p),
            None => req_port.is_none_or(|p| p == web_port || p == 80 || p == 443),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedScopedToken {
    pub label: String,
    pub secret: Vec<u8>,
    pub read_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenAccess {
    Admin,
    ReadOnly,
}

/// Precompiled inbound access policy evaluated on every Web request in O(rules) with zero allocations.
#[derive(Debug, Clone)]
pub struct AccessGate {
    port: u16,
    bind: String,
    bracketed_bind: String,
    allowed_cidrs: Vec<IpCidr>,
    allowed_hosts: Vec<HostPattern>,
    scoped_tokens: Vec<ResolvedScopedToken>,
}

impl AccessGate {
    pub fn from_config(web: &WebConfig) -> Self {
        let needs_local_ifaces = web.presets.iter().any(|p| {
            matches!(
                p.trim().to_ascii_lowercase().as_str(),
                "zerotier" | "wireguard"
            )
        });
        let (detected_ifaces, zt_installed) = if needs_local_ifaces {
            detect_local_interfaces_cached()
        } else {
            (Vec::new(), false)
        };
        Self::from_config_with_interfaces(web, &detected_ifaces, zt_installed)
    }

    pub fn from_config_with_interfaces(
        web: &WebConfig,
        detected_ifaces: &[DetectedNetInterface],
        zerotier_installed: bool,
    ) -> Self {
        let mut allowed_cidrs = Vec::new();
        let mut allowed_hosts = Vec::new();

        let push_non_wildcard_cidr = |cidrs: &mut Vec<IpCidr>, raw: &str| {
            if let Ok((_, prefix)) = parse_ip_cidr(raw) {
                if prefix > 0 {
                    if let Ok(c) = IpCidr::parse(raw) {
                        if !cidrs.contains(&c) {
                            cidrs.push(c);
                        }
                    }
                }
            }
        };

        // Loopback is always permitted (also serves local `frpc` / `cloudflared` reverse-tunnel agents).
        if let Ok(c) = IpCidr::parse("127.0.0.0/8") {
            allowed_cidrs.push(c);
        }
        if let Ok(c) = IpCidr::parse("::1/128") {
            allowed_cidrs.push(c);
        }

        // Network-agnostic explicit CIDRs & hosts.
        for raw in &web.allowed_cidrs {
            if let Ok(c) = IpCidr::parse(raw) {
                if !allowed_cidrs.contains(&c) {
                    allowed_cidrs.push(c);
                }
            }
        }
        for raw in &web.allowed_hosts {
            if let Some(p) = HostPattern::parse(raw) {
                if !allowed_hosts.contains(&p) {
                    allowed_hosts.push(p);
                }
            }
        }

        // Presets + legacy fields (100% backward compatible).
        let has_preset = |name: &str| {
            web.presets
                .iter()
                .any(|p| p.trim().eq_ignore_ascii_case(name))
        };
        if web.allow_easytier || has_preset("easytier") {
            if web.easytier_cidrs.is_empty() {
                push_non_wildcard_cidr(&mut allowed_cidrs, DEFAULT_EASYTIER_CIDR);
            } else {
                for raw in &web.easytier_cidrs {
                    push_non_wildcard_cidr(&mut allowed_cidrs, raw);
                }
            }
        }
        if web.allow_tailscale || has_preset("tailscale") {
            push_non_wildcard_cidr(&mut allowed_cidrs, TAILSCALE_V4_CIDR);
            push_non_wildcard_cidr(&mut allowed_cidrs, TAILSCALE_V6_ULA_CIDR);
            if let Some(p) = HostPattern::parse("*.ts.net") {
                if !allowed_hosts.contains(&p) {
                    allowed_hosts.push(p);
                }
            }
        }
        if has_preset("headscale") {
            push_non_wildcard_cidr(&mut allowed_cidrs, TAILSCALE_V4_CIDR);
            push_non_wildcard_cidr(&mut allowed_cidrs, TAILSCALE_V6_ULA_CIDR);
            if let Some(p) = HostPattern::parse("*.headscale.net") {
                if !allowed_hosts.contains(&p) {
                    allowed_hosts.push(p);
                }
            }
        }
        if has_preset("zerotier") {
            push_non_wildcard_cidr(&mut allowed_cidrs, ZEROTIER_RFC4193_V6_CIDR);
            for raw in &web.zerotier_cidrs {
                push_non_wildcard_cidr(&mut allowed_cidrs, raw);
            }
            for auto_cidr in
                extract_safe_preset_cidrs("zerotier", detected_ifaces, zerotier_installed)
            {
                push_non_wildcard_cidr(&mut allowed_cidrs, &auto_cidr);
            }
        }
        if has_preset("wireguard") {
            for raw in &web.wireguard_cidrs {
                push_non_wildcard_cidr(&mut allowed_cidrs, raw);
            }
            for auto_cidr in extract_safe_preset_cidrs("wireguard", detected_ifaces, false) {
                push_non_wildcard_cidr(&mut allowed_cidrs, &auto_cidr);
            }
        }
        if has_preset("cloudflare_tunnel") {
            // `cloudflared` connects from local loopback (`127.0.0.1` / `::1`) and forwards the
            // public `Host` header (`*.trycloudflare.com` or custom `allowed_hosts`).
            if let Some(p) = HostPattern::parse("*.trycloudflare.com") {
                if !allowed_hosts.contains(&p) {
                    allowed_hosts.push(p);
                }
            }
        }
        // `frp` connects via local `frpc` loopback (`127.0.0.1` / `::1`) and relies on explicit
        // `web.allowed_hosts` (already compiled above) so non-loopback raw peers remain blocked.

        let bind = web.bind.trim().to_string();
        let bracketed_bind = if bind.contains(':') && !bind.starts_with('[') {
            format!("[{bind}]")
        } else {
            bind.clone()
        };

        let mut scoped_tokens = Vec::new();
        for st in &web.scoped_tokens {
            let val = if !st.token.trim().is_empty() {
                Some(st.token.trim().to_string())
            } else if !st.token_env.trim().is_empty() {
                std::env::var(st.token_env.trim())
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            if let Some(secret) = val {
                scoped_tokens.push(ResolvedScopedToken {
                    label: if st.label.trim().is_empty() {
                        "scoped".into()
                    } else {
                        st.label.trim().to_string()
                    },
                    secret: secret.into_bytes(),
                    read_only: st.read_only,
                });
            }
        }

        Self {
            port: web.port,
            bind,
            bracketed_bind,
            allowed_cidrs,
            allowed_hosts,
            scoped_tokens,
        }
    }

    /// True if peer `ip` is permitted by loopback or any configured IPv4/IPv6 CIDR / preset.
    pub fn is_allowed_peer_ip(&self, ip: IpAddr) -> bool {
        self.allowed_cidrs.iter().any(|cidr| cidr.contains(ip))
    }

    /// True if `Host` (or `Origin` host:port) is permitted (loopback, bound IP, allowed CIDRs, or `allowed_hosts`).
    pub fn is_allowed_host(&self, host: &str) -> bool {
        let Some((host_only, port_opt)) = split_host_port(host) else {
            return false;
        };
        let lower = host_only.to_ascii_lowercase();

        // Explicit/preset hostnames (e.g. `console.example.com`, `console.example.com:8443`, `*.ts.net`)
        // work behind reverse proxies (80/443/omitted, explicit configured port, or direct web.port).
        if self
            .allowed_hosts
            .iter()
            .any(|p| p.matches(&lower, port_opt, self.port))
        {
            return true;
        }

        let port_matches = port_opt == Some(self.port)
            || (port_opt.is_none() && (self.port == 80 || self.port == 443));
        if !port_matches {
            return false;
        }
        if matches!(lower.as_str(), "127.0.0.1" | "localhost" | "[::1]") {
            return true;
        }
        if self.bind != "127.0.0.1"
            && self.bind != "0.0.0.0"
            && self.bind != "::"
            && (lower == self.bind.to_ascii_lowercase()
                || lower == self.bracketed_bind.to_ascii_lowercase())
        {
            return true;
        }

        // Literal IPv4 or bracketed IPv6 in Host header matched against compiled CIDRs.
        let unbracketed = lower
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&lower);
        if let Ok(ip) = unbracketed.parse::<IpAddr>() {
            return self.is_allowed_peer_ip(ip);
        }
        false
    }

    /// Check `candidate` against the daemon's primary token and any configured scoped tokens (constant-time).
    pub fn authorize_token(&self, candidate: &[u8], primary_token: &[u8]) -> Option<TokenAccess> {
        if ct_eq(candidate, primary_token) {
            return Some(TokenAccess::Admin);
        }
        for st in &self.scoped_tokens {
            if ct_eq(candidate, &st.secret) {
                return Some(if st.read_only {
                    TokenAccess::ReadOnly
                } else {
                    TokenAccess::Admin
                });
            }
        }
        None
    }
}

pub fn split_host_port(host: &str) -> Option<(&str, Option<u16>)> {
    let h = host.trim();
    if h.is_empty() || h.contains('/') || h.contains('@') {
        return None;
    }
    if let Some(after_open) = h.strip_prefix('[') {
        let close = after_open.find(']')?;
        let host_only = &h[..=close + 1];
        let rest = &after_open[close + 1..];
        if rest.is_empty() {
            return Some((host_only, None));
        }
        let port = rest.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((host_only, Some(port)));
    }
    if let Some((host_only, port_str)) = h.rsplit_once(':') {
        if let Ok(port) = port_str.parse::<u16>() {
            return (!host_only.is_empty()).then_some((host_only, Some(port)));
        }
    }
    Some((h, None))
}

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ScopedTokenConfig;

    #[test]
    fn ipv4_ipv6_and_ipv4_mapped_cidrs() {
        let cfg = WebConfig {
            allow_easytier: false,
            allowed_cidrs: vec!["10.88.0.0/16".into(), "fd00:1234::/32".into()],
            presets: vec!["tailscale".into()],
            allowed_hosts: vec!["console.example.com".into(), "*.corp.internal".into()],
            ..WebConfig::default()
        };
        let gate = AccessGate::from_config(&cfg);

        // Loopback always allowed
        assert!(gate.is_allowed_peer_ip("127.0.0.1".parse().unwrap()));
        assert!(gate.is_allowed_peer_ip("::1".parse().unwrap()));
        // Custom WireGuard IPv4 & IPv6 ULA allowed
        assert!(gate.is_allowed_peer_ip("10.88.5.42".parse().unwrap()));
        assert!(gate.is_allowed_peer_ip("::ffff:10.88.5.42".parse().unwrap()));
        assert!(gate.is_allowed_peer_ip("fd00:1234::abcd".parse().unwrap()));
        // Tailscale preset allows BOTH CGNAT IPv4 AND IPv6 ULA
        assert!(gate.is_allowed_peer_ip("100.101.2.3".parse().unwrap()));
        assert!(gate.is_allowed_peer_ip("fd7a:115c:a1e0::42".parse().unwrap()));
        // LAN & public rejected
        assert!(!gate.is_allowed_peer_ip("192.168.1.5".parse().unwrap()));
        assert!(!gate.is_allowed_peer_ip("fd00:9999::1".parse().unwrap()));
        assert!(!gate.is_allowed_peer_ip("8.8.8.8".parse().unwrap()));

        // Reverse proxy custom hosts & wildcards (omitted port, 80, 443, and web.port)
        assert!(gate.is_allowed_host("console.example.com"));
        assert!(gate.is_allowed_host("console.example.com:443"));
        assert!(gate.is_allowed_host("console.example.com:27418"));
        assert!(!gate.is_allowed_host("console.example.com:9999"));
        assert!(gate.is_allowed_host("dev.corp.internal"));
        assert!(gate.is_allowed_host("mac.tail123.ts.net"));
        assert!(gate.is_allowed_host("[fd00:1234::1]:27418"));
        assert!(!gate.is_allowed_host("evil.example.com:27418"));

        // Explicit custom reverse-proxy port in allowed_hosts & default HTTP port 80 omitted-port loopback.
        let cfg_custom = WebConfig {
            port: 80,
            allowed_hosts: vec!["proxy.example.com:8443".into()],
            ..WebConfig::default()
        };
        let gate_custom = AccessGate::from_config(&cfg_custom);
        assert!(gate_custom.is_allowed_host("127.0.0.1"));
        assert!(gate_custom.is_allowed_host("localhost"));
        assert!(gate_custom.is_allowed_host("proxy.example.com:8443"));
        assert!(!gate_custom.is_allowed_host("proxy.example.com:443"));
    }

    #[test]
    fn scoped_tokens_distinguish_admin_and_readonly() {
        let cfg = WebConfig {
            scoped_tokens: vec![
                ScopedTokenConfig {
                    label: "viewer".into(),
                    token: "ro-secret".into(),
                    token_env: String::new(),
                    read_only: true,
                },
                ScopedTokenConfig {
                    label: "peer".into(),
                    token: "rw-secret".into(),
                    token_env: String::new(),
                    read_only: false,
                },
            ],
            ..WebConfig::default()
        };
        let gate = AccessGate::from_config(&cfg);
        assert_eq!(
            gate.authorize_token(b"primary", b"primary"),
            Some(TokenAccess::Admin)
        );
        assert_eq!(
            gate.authorize_token(b"ro-secret", b"primary"),
            Some(TokenAccess::ReadOnly)
        );
        assert_eq!(
            gate.authorize_token(b"rw-secret", b"primary"),
            Some(TokenAccess::Admin)
        );
        assert_eq!(gate.authorize_token(b"wrong", b"primary"), None);
    }

    #[test]
    fn zerotier_wireguard_headscale_frp_and_cloudflare_tunnel_presets() {
        let mock_ifaces = vec![
            DetectedNetInterface {
                name: "zt0".into(),
                up: true,
                addresses: vec!["10.147.17.5".into()],
                cidrs: vec!["10.147.17.0/24".into()],
                kind_hint: Some("zerotier".into()),
            },
            DetectedNetInterface {
                name: "wg0".into(),
                up: true,
                addresses: vec!["192.168.77.2".into()],
                cidrs: vec!["192.168.77.0/24".into(), "0.0.0.0/0".into()],
                kind_hint: Some("wireguard".into()),
            },
            DetectedNetInterface {
                name: "en0".into(),
                up: true,
                addresses: vec!["192.168.1.50".into()],
                cidrs: vec!["192.168.1.0/24".into()],
                kind_hint: Some("lan".into()),
            },
        ];

        // 1. ZeroTier + WireGuard + Headscale
        let overlay_cfg = WebConfig {
            allow_easytier: false,
            presets: vec!["zerotier".into(), "wireguard".into(), "headscale".into()],
            zerotier_cidrs: vec!["172.28.10.0/24".into()],
            wireguard_cidrs: vec!["10.99.0.0/16".into()],
            ..WebConfig::default()
        };
        let gate = AccessGate::from_config_with_interfaces(&overlay_cfg, &mock_ifaces, true);

        // ZeroTier auto-detected zt0 + explicit zerotier_cidrs + RFC4193 6plane/ULA
        assert!(gate.is_allowed_peer_ip("10.147.17.99".parse().unwrap()));
        assert!(gate.is_allowed_peer_ip("172.28.10.4".parse().unwrap()));
        assert!(gate.is_allowed_peer_ip("fcae:1234:5678::1".parse().unwrap()));
        assert!(gate.is_allowed_peer_ip("fd12:3456::9".parse().unwrap()));

        // WireGuard auto-detected wg0 subnet + explicit wireguard_cidrs
        assert!(gate.is_allowed_peer_ip("192.168.77.88".parse().unwrap()));
        assert!(gate.is_allowed_peer_ip("10.99.4.1".parse().unwrap()));
        // Never opens non-wg LAN en0 (192.168.1.x) or public internet (0.0.0.0/0)!
        assert!(!gate.is_allowed_peer_ip("192.168.1.50".parse().unwrap()));
        assert!(!gate.is_allowed_peer_ip("1.1.1.1".parse().unwrap()));

        // Headscale CGNAT + IPv6 ULA + *.headscale.net
        assert!(gate.is_allowed_peer_ip("100.64.5.6".parse().unwrap()));
        assert!(gate.is_allowed_peer_ip("fd7a:115c:a1e0::77".parse().unwrap()));
        assert!(gate.is_allowed_host("box.corp.headscale.net"));
        assert!(gate.is_allowed_host("box.corp.headscale.net:443"));

        // 2. Cloudflare Tunnel & frp (loopback reverse-tunnel agent only + allowed Host patterns)
        let tunnel_cfg = WebConfig {
            allow_easytier: false,
            auth_enabled: true,
            presets: vec!["cloudflare_tunnel".into(), "frp".into()],
            allowed_hosts: vec!["starfane.myfrp.dev".into(), "frp.example.com:17878".into()],
            ..WebConfig::default()
        };
        tunnel_cfg.validate().unwrap();
        let t_gate = AccessGate::from_config_with_interfaces(&tunnel_cfg, &mock_ifaces, false);
        assert!(t_gate.is_allowed_peer_ip("127.0.0.1".parse().unwrap()));
        assert!(t_gate.is_allowed_peer_ip("::1".parse().unwrap()));
        assert!(!t_gate.is_allowed_peer_ip("203.0.113.10".parse().unwrap()));
        assert!(t_gate.is_allowed_host("quick-demo-box.trycloudflare.com"));
        assert!(t_gate.is_allowed_host("quick-demo-box.trycloudflare.com:443"));
        assert!(!t_gate.is_allowed_host("trycloudflare.com"));
        assert!(t_gate.is_allowed_host("starfane.myfrp.dev"));
        assert!(t_gate.is_allowed_host("frp.example.com:17878"));
        assert!(!t_gate.is_allowed_host("evil.other.com"));
    }
}
