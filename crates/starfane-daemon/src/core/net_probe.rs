//! Read-only local overlay network & remote-desktop bridge environment probe (`GET /api/network/probe`).
//!
//! Strictly read-only inspection of:
//! - Local network interfaces (`ifconfig` on macOS/BSD, `ip -o addr show` -> `ifconfig -a` on Linux,
//!   bounded by a hard `<= 1.5s` child timeout).
//! - Running process names (`ps`, bounded `<= 1.5s`) and documented installation/PATH locations.
//! - Never modifies host services, network interfaces, or undocumented local sockets.

use crate::config::{ipv4_in_cidrs, parse_ip_cidr, WebConfig, DEFAULT_EASYTIER_CIDR};
use serde::{Deserialize, Serialize};
use starfane_proto::{id, ApiError};
use std::collections::HashSet;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Hard per-subprocess timeout (`<= 1.5s` each, keeping total probe well below 3s).
const CMD_TIMEOUT: Duration = Duration::from_millis(1_400);
/// Upper bound on captured stdout bytes from `ifconfig` / `ip` / `ps`.
const MAX_CMD_STDOUT_BYTES: usize = 512 * 1024;
/// Short TTL cache for startup interface detection and repeated UI opens.
const PROBE_CACHE_TTL_MS: u64 = 5_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedNetInterface {
    pub name: String,
    pub up: bool,
    pub addresses: Vec<String>,
    pub cidrs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReachableConsoleUrl {
    pub label: String,
    pub kind: String,
    pub interface: String,
    pub address: String,
    pub url: String,
    pub requires_bind_wildcard: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeProviderEntry {
    pub id: String,
    pub name: String,
    pub category: String,
    pub installed: bool,
    pub running: bool,
    pub preset_enabled: bool,
    pub bridge_ready: bool,
    pub interfaces: Vec<String>,
    pub addresses: Vec<String>,
    pub console_urls: Vec<String>,
    pub detail: String,
    pub suggested_config_toml: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebAccessSummary {
    pub bind: String,
    pub port: u16,
    pub auth_enabled: bool,
    pub active_presets: Vec<String>,
    pub allowed_cidrs: Vec<String>,
    pub allowed_hosts: Vec<String>,
    pub bind_loopback_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkProbeReport {
    pub probed_at_ms: u64,
    pub platform: String,
    pub web: WebAccessSummary,
    pub reachable_urls: Vec<ReachableConsoleUrl>,
    pub interfaces: Vec<DetectedNetInterface>,
    pub overlays: Vec<ProbeProviderEntry>,
    pub remote_clients: Vec<ProbeProviderEntry>,
}

struct CachedInterfaces {
    at_ms: u64,
    items: Vec<DetectedNetInterface>,
    zerotier_installed: bool,
}

static IFACE_CACHE: OnceLock<Mutex<Option<CachedInterfaces>>> = OnceLock::new();
static REPORT_CACHE: OnceLock<tokio::sync::Mutex<Option<NetworkProbeReport>>> = OnceLock::new();

/// Async bounded (`<= 3s`) read-only probe with short TTL caching for `GET /api/network/probe`.
pub async fn probe_network_cached(
    web: &WebConfig,
    force_refresh: bool,
) -> Result<NetworkProbeReport, ApiError> {
    let lock = REPORT_CACHE.get_or_init(|| tokio::sync::Mutex::new(None));
    let mut guard = lock.lock().await;
    if !force_refresh {
        if let Some(ref cached) = *guard {
            let now = id::now_ms();
            if now.saturating_sub(cached.probed_at_ms) <= PROBE_CACHE_TTL_MS
                && cached.web.bind == web.bind
                && cached.web.port == web.port
                && cached.web.auth_enabled == web.auth_enabled
            {
                return Ok(cached.clone());
            }
        }
    }
    let web_owned = web.clone();
    let report = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(move || probe_network_environment(&web_owned)),
    )
    .await
    .map_err(|_| ApiError::internal("network environment probe timed out (>3s)"))?
    .map_err(|e| ApiError::internal(format!("network probe join error: {e}")))?;
    *guard = Some(report.clone());
    Ok(report)
}

/// Fast cached local interface snapshot used by `AccessGate::from_config` when `"zerotier"` or
/// `"wireguard"` presets are enabled, avoiding redundant `ifconfig`/`ip` spawns.
pub fn detect_local_interfaces_cached() -> (Vec<DetectedNetInterface>, bool) {
    let lock = IFACE_CACHE.get_or_init(|| Mutex::new(None));
    let now = id::now_ms();
    if let Ok(guard) = lock.lock() {
        if let Some(ref cached) = *guard {
            if now.saturating_sub(cached.at_ms) <= PROBE_CACHE_TTL_MS {
                return (cached.items.clone(), cached.zerotier_installed);
            }
        }
    }
    let items = collect_local_interfaces(&[DEFAULT_EASYTIER_CIDR.to_string()]);
    let zt_installed = is_zerotier_installed_on_disk();
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(CachedInterfaces {
            at_ms: now,
            items: items.clone(),
            zerotier_installed: zt_installed,
        });
    }
    (items, zt_installed)
}

/// Extract safe, non-wildcard subnet CIDRs from detected local interfaces for `AccessGate`.
///
/// Security invariants:
/// - Never emits `/0` (`0.0.0.0/0` or `::/0`) or prefixes broader than `/8` (IPv4) / `/7` (IPv6).
/// - `"wireguard"` ONLY inspects `wg*` interfaces and ONLY accepts RFC1918 (`10/8`, `172.16/12`,
///   `192.168/16`), CGNAT (`100.64/10`), or IPv6 ULA (`fc00::/7`) subnets — never LAN `en*`/`eth*`
///   or public internet routes.
/// - `"zerotier"` ONLY inspects `zt*` interfaces (plus macOS `feth*` when ZeroTier is installed)
///   and ONLY accepts RFC1918, CGNAT, or IPv6 ULA (`fc00::/7`) subnets.
pub fn extract_safe_preset_cidrs(
    preset: &str,
    interfaces: &[DetectedNetInterface],
    zerotier_installed: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    let lower_preset = preset.trim().to_ascii_lowercase();
    for iface in interfaces {
        let name = iface.name.to_ascii_lowercase();
        let matched_iface = match lower_preset.as_str() {
            "wireguard" => is_wireguard_ifname(&name),
            "zerotier" => {
                is_zerotier_ifname(&name)
                    || (zerotier_installed && name.starts_with("feth") && iface.up)
            }
            _ => false,
        };
        if !matched_iface {
            continue;
        }
        for cidr in &iface.cidrs {
            if is_safe_overlay_cidr(cidr) && !out.contains(cidr) {
                out.push(cidr.clone());
            }
        }
    }
    out
}

pub fn is_safe_overlay_cidr(raw: &str) -> bool {
    let Ok((ip, prefix)) = parse_ip_cidr(raw) else {
        return false;
    };
    match ip {
        IpAddr::V4(v4) => {
            if !(8..=32).contains(&prefix) {
                return false;
            }
            is_private_or_cgnat_v4(v4)
        }
        IpAddr::V6(v6) => {
            if !(7..=128).contains(&prefix) {
                return false;
            }
            is_ula_v6(v6)
        }
    }
}

pub fn is_private_or_cgnat_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    // 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, or CGNAT 100.64.0.0/10
    o[0] == 10
        || (o[0] == 172 && (16..=31).contains(&o[1]))
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 100 && (64..=127).contains(&o[1]))
}

pub fn is_cgnat_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..=127).contains(&o[1])
}

pub fn is_ula_v6(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xfe00) == 0xfc00
}

pub fn is_tailscale_ula_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
}

fn is_link_local_v6(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

fn is_wireguard_ifname(lower: &str) -> bool {
    lower.starts_with("wg")
        && lower[2..]
            .bytes()
            .next()
            .is_none_or(|b| b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn is_zerotier_ifname(lower: &str) -> bool {
    lower.starts_with("zt")
}

fn is_zerotier_installed_on_disk() -> bool {
    any_path_exists(&[
        "/Library/Application Support/ZeroTier",
        "/Library/Application Support/ZeroTier/One",
        "/Applications/ZeroTier.app",
        "/var/lib/zerotier-one",
        "/usr/sbin/zerotier-one",
    ]) || which_bin("zerotier-cli").is_some()
        || which_bin("zerotier-one").is_some()
}

/// Run a full read-only probe of local overlay networks and remote-desktop bridge readiness.
pub fn probe_network_environment(web: &WebConfig) -> NetworkProbeReport {
    let easytier_cidrs = if web.easytier_cidrs.is_empty() {
        vec![DEFAULT_EASYTIER_CIDR.to_string()]
    } else {
        web.easytier_cidrs.clone()
    };
    let interfaces = collect_local_interfaces(&easytier_cidrs);
    let ps_lines = collect_process_lines();
    build_probe_report_from_inputs(web, interfaces, &ps_lines)
}

pub fn build_probe_report_from_inputs(
    web: &WebConfig,
    interfaces: Vec<DetectedNetInterface>,
    ps_lines: &[String],
) -> NetworkProbeReport {
    let now = id::now_ms();
    let bind_trimmed = web.bind.trim();
    let bind_loopback_only = matches!(
        bind_trimmed,
        "" | "127.0.0.1" | "::1" | "[::1]" | "localhost"
    );

    let mut active_presets: Vec<String> = Vec::new();
    let mut push_preset = |name: &str| {
        if !active_presets.iter().any(|p| p == name) {
            active_presets.push(name.to_string());
        }
    };
    if web.allow_easytier {
        push_preset("easytier");
    }
    if web.allow_tailscale {
        push_preset("tailscale");
    }
    for p in &web.presets {
        let norm = p.trim().to_ascii_lowercase();
        if !norm.is_empty() {
            push_preset(&norm);
        }
    }

    let has_preset = |name: &str| active_presets.iter().any(|p| p == name);

    let easytier_cidrs = if web.easytier_cidrs.is_empty() {
        vec![DEFAULT_EASYTIER_CIDR.to_string()]
    } else {
        web.easytier_cidrs.clone()
    };

    let format_url = |addr: &str| -> String {
        if addr.contains(':') && !addr.starts_with('[') {
            format!("http://[{addr}]:{}/", web.port)
        } else {
            format!("http://{addr}:{}/", web.port)
        }
    };

    let mut reachable_urls = vec![ReachableConsoleUrl {
        label: "本机回环 (Loopback)".to_string(),
        kind: "loopback".to_string(),
        interface: "lo0".to_string(),
        address: "127.0.0.1".to_string(),
        url: format!("http://127.0.0.1:{}/", web.port),
        requires_bind_wildcard: false,
    }];

    for iface in &interfaces {
        let kind = iface.kind_hint.as_deref().unwrap_or("other");
        if kind == "loopback" {
            continue;
        }
        let label = match kind {
            "easytier" => format!("EasyTier ({})", iface.name),
            "tailscale" => format!("Tailscale / Headscale ({})", iface.name),
            "zerotier" => format!("ZeroTier ({})", iface.name),
            "wireguard" => format!("WireGuard ({})", iface.name),
            "lan" => format!("局域网 LAN ({})", iface.name),
            _ => format!("网络接口 ({})", iface.name),
        };
        for addr in &iface.addresses {
            let url = format_url(addr);
            if !reachable_urls.iter().any(|u| u.url == url) {
                reachable_urls.push(ReachableConsoleUrl {
                    label: label.clone(),
                    kind: kind.to_string(),
                    interface: iface.name.clone(),
                    address: addr.clone(),
                    url,
                    requires_bind_wildcard: bind_loopback_only && bind_trimmed != addr,
                });
            }
        }
    }

    // --- 1. EasyTier ---
    let et_running = process_matches(ps_lines, &["easytier-core", "easytier-gui"]);
    let et_installed = et_running
        || any_path_exists(&[
            "/Applications/EasyTier.app",
            "/opt/easytier/easytier-core",
            "/usr/local/bin/easytier-core",
        ])
        || which_bin("easytier-core").is_some()
        || which_bin("easytier-cli").is_some();
    let (et_ifaces, et_addrs) = collect_matching_ifaces(&interfaces, |iface| {
        iface.kind_hint.as_deref() == Some("easytier")
            || iface.addresses.iter().any(|a| {
                a.parse::<Ipv4Addr>()
                    .is_ok_and(|v4| ipv4_in_cidrs(v4, &easytier_cidrs))
            })
    });
    let et_urls: Vec<String> = et_addrs.iter().map(|a| format_url(a)).collect();
    let et_active = et_running || !et_addrs.is_empty();
    let et_toml = format!(
        "[web]\nbind = \"0.0.0.0\"\nport = {}\nauth_enabled = true\npresets = [\"easytier\"]\neasytier_cidrs = [\"{}\"]",
        web.port,
        easytier_cidrs.join("\", \"")
    );

    // --- 2. Tailscale ---
    let ts_running = process_matches(ps_lines, &["tailscaled", "tailscale", "ipnextension"]);
    let ts_installed = ts_running
        || any_path_exists(&[
            "/Applications/Tailscale.app",
            "/usr/sbin/tailscaled",
            "/usr/bin/tailscale",
        ])
        || which_bin("tailscale").is_some()
        || which_bin("tailscaled").is_some();
    let (ts_ifaces, ts_addrs) = collect_matching_ifaces(&interfaces, |iface| {
        iface.kind_hint.as_deref() == Some("tailscale")
    });
    let ts_urls: Vec<String> = ts_addrs.iter().map(|a| format_url(a)).collect();
    let ts_toml = format!(
        "[web]\nbind = \"0.0.0.0\"\nport = {}\nauth_enabled = true\npresets = [\"tailscale\"]",
        web.port
    );

    // --- 3. Headscale ---
    let hs_running = process_matches(ps_lines, &["headscale"])
        || ps_lines
            .iter()
            .any(|l| l.contains("tailscale") && l.contains("login-server"));
    let hs_installed = hs_running || which_bin("headscale").is_some() || ts_installed;
    let hs_addrs = if hs_running || has_preset("headscale") {
        ts_addrs.clone()
    } else {
        Vec::new()
    };
    let hs_urls: Vec<String> = hs_addrs.iter().map(|a| format_url(a)).collect();
    let hs_toml = format!(
        "[web]\nbind = \"0.0.0.0\"\nport = {}\nauth_enabled = true\npresets = [\"headscale\"]\nallowed_hosts = [\"*.headscale.net\"]",
        web.port
    );

    // --- 4. ZeroTier ---
    let zt_running = process_matches(ps_lines, &["zerotier-one"]);
    let zt_disk = is_zerotier_installed_on_disk();
    let zt_installed = zt_running || zt_disk;
    let (zt_ifaces, zt_addrs) = collect_matching_ifaces(&interfaces, |iface| {
        let lower = iface.name.to_ascii_lowercase();
        iface.kind_hint.as_deref() == Some("zerotier")
            || is_zerotier_ifname(&lower)
            || ((zt_installed || zt_running)
                && lower.starts_with("feth")
                && !iface.addresses.is_empty())
            || iface.addresses.iter().any(|a| {
                web.zerotier_cidrs.iter().any(|c| {
                    parse_ip_cidr(c)
                        .ok()
                        .and_then(|_| crate::access::IpCidr::parse(c).ok())
                        .zip(a.parse::<IpAddr>().ok())
                        .is_some_and(|(cidr, ip)| cidr.contains(ip))
                })
            })
    });
    let zt_urls: Vec<String> = zt_addrs.iter().map(|a| format_url(a)).collect();
    let zt_cidr_hint = interfaces
        .iter()
        .filter(|i| zt_ifaces.contains(&i.name))
        .flat_map(|i| i.cidrs.iter().cloned())
        .find(|c| is_safe_overlay_cidr(c))
        .unwrap_or_else(|| "10.147.17.0/24".to_string());
    let zt_toml = format!(
        "[web]\nbind = \"0.0.0.0\"\nport = {}\nauth_enabled = true\npresets = [\"zerotier\"]\nzerotier_cidrs = [\"{zt_cidr_hint}\"]",
        web.port
    );

    // --- 5. WireGuard ---
    let wg_running = process_matches(ps_lines, &["wireguard-go", "wireguard"]);
    let wg_ifaces_exist = interfaces
        .iter()
        .any(|i| is_wireguard_ifname(&i.name.to_ascii_lowercase()));
    let wg_installed = wg_running
        || wg_ifaces_exist
        || any_path_exists(&[
            "/Applications/WireGuard.app",
            "/etc/wireguard",
            "/opt/homebrew/etc/wireguard",
        ])
        || which_bin("wg").is_some()
        || which_bin("wg-quick").is_some()
        || which_bin("wireguard-go").is_some();
    let (wg_ifaces, wg_addrs) = collect_matching_ifaces(&interfaces, |iface| {
        iface.kind_hint.as_deref() == Some("wireguard")
            || is_wireguard_ifname(&iface.name.to_ascii_lowercase())
    });
    let wg_urls: Vec<String> = wg_addrs.iter().map(|a| format_url(a)).collect();
    let wg_cidr_hint = interfaces
        .iter()
        .filter(|i| wg_ifaces.contains(&i.name))
        .flat_map(|i| i.cidrs.iter().cloned())
        .find(|c| is_safe_overlay_cidr(c))
        .unwrap_or_else(|| "10.66.66.0/24".to_string());
    let wg_toml = format!(
        "[web]\nbind = \"0.0.0.0\"\nport = {}\nauth_enabled = true\npresets = [\"wireguard\"]\nwireguard_cidrs = [\"{wg_cidr_hint}\"]",
        web.port
    );

    // --- 6. Cloudflare Tunnel ---
    let cf_running = process_matches(ps_lines, &["cloudflared"]);
    let cf_installed = cf_running
        || any_path_exists(&[
            "/opt/homebrew/bin/cloudflared",
            "/usr/local/bin/cloudflared",
            "/usr/bin/cloudflared",
        ])
        || which_bin("cloudflared").is_some();
    let cf_hosts: Vec<String> = web
        .allowed_hosts
        .iter()
        .filter(|h| !h.starts_with("*."))
        .cloned()
        .collect();
    let cf_toml = format!(
        "# 启用反向隧道时强制要求 auth_enabled = true\n[web]\nbind = \"127.0.0.1\"\nport = {}\nauth_enabled = true\npresets = [\"cloudflare_tunnel\"]\nallowed_hosts = [\"starfane.example.com\"]\n\n# 本机启动隧道：\n# cloudflared tunnel --url http://127.0.0.1:{}",
        web.port, web.port
    );

    // --- 7. frp ---
    let frp_running = process_matches(ps_lines, &["frpc", "frps"]);
    let frp_installed = frp_running
        || any_path_exists(&["/opt/homebrew/bin/frpc", "/usr/local/bin/frpc", "/etc/frp"])
        || which_bin("frpc").is_some();
    let frp_toml = format!(
        "# 启用 frp 反向穿透时强制要求 auth_enabled = true\n[web]\nbind = \"127.0.0.1\"\nport = {}\nauth_enabled = true\npresets = [\"frp\"]\nallowed_hosts = [\"dev.example.com\", \"frp.example.com:17878\"]",
        web.port
    );

    let overlays = vec![
        ProbeProviderEntry {
            id: "easytier".to_string(),
            name: "EasyTier".to_string(),
            category: "overlay".to_string(),
            installed: et_installed || et_active,
            running: et_active,
            preset_enabled: has_preset("easytier"),
            bridge_ready: et_active,
            interfaces: et_ifaces,
            addresses: et_addrs.clone(),
            console_urls: et_urls,
            detail: if !et_addrs.is_empty() {
                format!("已检测到活跃虚拟网卡地址 {}", et_addrs.join(", "))
            } else if et_installed {
                "已安装 EasyTier，当前未检测到 10.144.144.x 虚拟网段地址".to_string()
            } else {
                "未检测到本机 EasyTier 进程或虚拟网卡".to_string()
            },
            suggested_config_toml: et_toml,
        },
        ProbeProviderEntry {
            id: "tailscale".to_string(),
            name: "Tailscale".to_string(),
            category: "overlay".to_string(),
            installed: ts_installed || !ts_addrs.is_empty(),
            running: ts_running || !ts_addrs.is_empty(),
            preset_enabled: has_preset("tailscale"),
            bridge_ready: ts_running || !ts_addrs.is_empty(),
            interfaces: ts_ifaces.clone(),
            addresses: ts_addrs.clone(),
            console_urls: ts_urls,
            detail: if !ts_addrs.is_empty() {
                format!("已检测到 CGNAT/ULA 地址 {}", ts_addrs.join(", "))
            } else if ts_installed {
                "已安装 Tailscale 客户端，当前未连接 tailnet".to_string()
            } else {
                "未检测到 Tailscale 客户端（支持 100.64.0.0/10 与 *.ts.net）".to_string()
            },
            suggested_config_toml: ts_toml,
        },
        ProbeProviderEntry {
            id: "headscale".to_string(),
            name: "Headscale".to_string(),
            category: "overlay".to_string(),
            installed: hs_installed,
            running: hs_running,
            preset_enabled: has_preset("headscale"),
            bridge_ready: hs_running || !hs_addrs.is_empty(),
            interfaces: if hs_running || has_preset("headscale") {
                ts_ifaces
            } else {
                Vec::new()
            },
            addresses: hs_addrs,
            console_urls: hs_urls,
            detail: if hs_running {
                "已检测到自建 Headscale 登录节点连接".to_string()
            } else {
                "自建控制面兼容 CGNAT 100.64.0.0/10、fd7a:115c:a1e0::/48 与 *.headscale.net"
                    .to_string()
            },
            suggested_config_toml: hs_toml,
        },
        ProbeProviderEntry {
            id: "zerotier".to_string(),
            name: "ZeroTier".to_string(),
            category: "overlay".to_string(),
            installed: zt_installed || !zt_addrs.is_empty(),
            running: zt_running || !zt_addrs.is_empty(),
            preset_enabled: has_preset("zerotier"),
            bridge_ready: zt_running || !zt_addrs.is_empty(),
            interfaces: zt_ifaces,
            addresses: zt_addrs.clone(),
            console_urls: zt_urls,
            detail: if !zt_addrs.is_empty() {
                format!("已检测到 ZeroTier 接口地址 {}", zt_addrs.join(", "))
            } else if zt_installed {
                "已安装 ZeroTier，启动后自动放行本机 zt* 子网与 RFC4193 6plane 地址".to_string()
            } else {
                "支持 zt* 虚拟网卡子网自动发现与 RFC4193 fc00::/7".to_string()
            },
            suggested_config_toml: zt_toml,
        },
        ProbeProviderEntry {
            id: "wireguard".to_string(),
            name: "WireGuard".to_string(),
            category: "overlay".to_string(),
            installed: wg_installed || !wg_addrs.is_empty(),
            running: wg_running || wg_ifaces_exist,
            preset_enabled: has_preset("wireguard"),
            bridge_ready: wg_running || !wg_addrs.is_empty(),
            interfaces: wg_ifaces,
            addresses: wg_addrs.clone(),
            console_urls: wg_urls,
            detail: if !wg_addrs.is_empty() {
                format!("已检测到 wg* 接口地址 {}", wg_addrs.join(", "))
            } else if wg_installed {
                "已安装 WireGuard 工具链，仅放行 wg* 私网子网或显式 wireguard_cidrs（绝不开放 0.0.0.0/0）"
                    .to_string()
            } else {
                "支持 wg* 接口私网子网自动识别与 wireguard_cidrs 精确授权".to_string()
            },
            suggested_config_toml: wg_toml,
        },
        ProbeProviderEntry {
            id: "cloudflare_tunnel".to_string(),
            name: "Cloudflare Tunnel".to_string(),
            category: "tunnel".to_string(),
            installed: cf_installed,
            running: cf_running,
            preset_enabled: has_preset("cloudflare_tunnel"),
            bridge_ready: cf_installed,
            interfaces: if cf_running {
                vec!["lo0".to_string()]
            } else {
                Vec::new()
            },
            addresses: if cf_running {
                vec![format!("127.0.0.1:{}", web.port)]
            } else {
                cf_hosts
            },
            console_urls: Vec::new(),
            detail: if cf_running {
                "cloudflared 正在运行（仅接受本机回环反代流量，强制要求 auth_enabled = true）"
                    .to_string()
            } else if cf_installed {
                "已安装 cloudflared，支持 *.trycloudflare.com 或自定义域名安全反代".to_string()
            } else {
                "未检测到 cloudflared（支持免公网 IP 零信任 HTTPS 隧道接入）".to_string()
            },
            suggested_config_toml: cf_toml,
        },
        ProbeProviderEntry {
            id: "frp".to_string(),
            name: "frp 内网穿透".to_string(),
            category: "tunnel".to_string(),
            installed: frp_installed,
            running: frp_running,
            preset_enabled: has_preset("frp"),
            bridge_ready: frp_installed,
            interfaces: if frp_running {
                vec!["lo0".to_string()]
            } else {
                Vec::new()
            },
            addresses: if frp_running {
                vec![format!("127.0.0.1:{}", web.port)]
            } else {
                Vec::new()
            },
            console_urls: Vec::new(),
            detail: if frp_running {
                "frpc 正在运行（通过本机回环接入，强制要求 auth_enabled = true）".to_string()
            } else if frp_installed {
                "已安装 frpc，配置 allowed_hosts 后即可经公网中继安全访问".to_string()
            } else {
                "未检测到 frpc（支持自建中继 TCP/HTTPS 反代，强制开启认证）".to_string()
            },
            suggested_config_toml: frp_toml,
        },
    ];

    // --- Consumer Remote-Desktop Clients & NodeKind::Bridge Templates ---
    let todesk_installed = any_path_exists(&[
        "/Applications/ToDesk.app",
        "/opt/todesk",
        "/opt/todesk/bin/ToDesk",
        "/usr/local/bin/todesk",
    ]) || which_bin("todesk").is_some();
    let todesk_running = process_matches(ps_lines, &["todesk", "todesk_service", "todeskd"]);

    let sunlogin_installed = any_path_exists(&[
        "/Applications/SunloginClient.app",
        "/usr/local/sunlogin",
        "/usr/local/sunlogin/bin/sunloginclient",
    ]) || which_bin("sunloginclient").is_some();
    let sunlogin_running =
        process_matches(ps_lines, &["sunloginclient", "oray_rundaemon", "sunlogin"]);

    let uu_installed = any_path_exists(&[
        "/Applications/UURemote.app",
        "/Applications/UU远程.app",
        "/opt/uuremote",
    ]) || which_bin("uuremote").is_some();
    let uu_running = process_matches(ps_lines, &["uuremote", "uu远程", "uuremoteagent"]);

    let ssh_present = which_bin("ssh").is_some() || Path::new("/usr/bin/ssh").exists();

    let remote_clients = vec![
        ProbeProviderEntry {
            id: "todesk".to_string(),
            name: "ToDesk 远控桥接".to_string(),
            category: "remote_desktop".to_string(),
            installed: todesk_installed,
            running: todesk_running,
            preset_enabled: false,
            bridge_ready: todesk_installed || ssh_present,
            interfaces: Vec::new(),
            addresses: if todesk_running {
                vec!["127.0.0.1 (本地端口映射 / 终端中继)".to_string()]
            } else {
                Vec::new()
            },
            console_urls: Vec::new(),
            detail: if todesk_running {
                "ToDesk 正在运行：可通过端口映射或终端中继接入远端 [[nodes]] (kind = \"bridge\")，自动启用 Base64 + SHA-256 文件传输兜底"
                    .to_string()
            } else if todesk_installed {
                "已安装 ToDesk 客户端（当前未运行）；启动并开启本地端口映射或中继脚本即可桥接远端 tmux/zellij"
                    .to_string()
            } else {
                "未检测到本机 ToDesk 客户端；仍可通过自定义中继命令配置 kind = \"bridge\" 节点"
                    .to_string()
            },
            suggested_config_toml: concat!(
                "[[nodes]]\n",
                "id = \"todesk-workstation\"\n",
                "display_name = \"ToDesk 远端工作站\"\n",
                "kind = \"bridge\"\n",
                "bridge_provider = \"todesk\"\n",
                "# 方式 A：经 ToDesk 本地 TCP 端口映射（如 127.0.0.1:10022 -> 远端 22）或远控终端包装脚本执行 POSIX 命令\n",
                "exec_cmd = [\"ssh\", \"-p\", \"10022\", \"-o\", \"StrictHostKeyChecking=accept-new\", \"user@127.0.0.1\", \"{cmd}\"]\n",
                "# push_cmd / pull_cmd 可省略：未配置时自动回退为带大小上限与 SHA-256 校验的 Base64 通道"
            )
            .to_string(),
        },
        ProbeProviderEntry {
            id: "sunlogin".to_string(),
            name: "向日葵 Sunlogin 桥接".to_string(),
            category: "remote_desktop".to_string(),
            installed: sunlogin_installed,
            running: sunlogin_running,
            preset_enabled: false,
            bridge_ready: sunlogin_installed || ssh_present,
            interfaces: Vec::new(),
            addresses: if sunlogin_running {
                vec!["127.0.0.1 / 蒲公英异地组网".to_string()]
            } else {
                Vec::new()
            },
            console_urls: Vec::new(),
            detail: if sunlogin_running {
                "向日葵客户端正在运行：支持经向日葵端口转发或远控 CLI 中继托管远端 Agent 会话"
                    .to_string()
            } else if sunlogin_installed {
                "已安装向日葵客户端（当前未运行）；启动端口转发后即可通过 Bridge 节点接入"
                    .to_string()
            } else {
                "未检测到本机向日葵客户端（/Applications/SunloginClient.app 或 /usr/local/sunlogin）"
                    .to_string()
            },
            suggested_config_toml: concat!(
                "[[nodes]]\n",
                "id = \"sunlogin-office\"\n",
                "display_name = \"向日葵远端主机\"\n",
                "kind = \"bridge\"\n",
                "bridge_provider = \"sunlogin\"\n",
                "exec_cmd = [\"ssh\", \"-p\", \"10222\", \"user@127.0.0.1\", \"{cmd}\"]"
            )
            .to_string(),
        },
        ProbeProviderEntry {
            id: "uuremote".to_string(),
            name: "UU远程 桥接".to_string(),
            category: "remote_desktop".to_string(),
            installed: uu_installed,
            running: uu_running,
            preset_enabled: false,
            bridge_ready: uu_installed || ssh_present,
            interfaces: Vec::new(),
            addresses: if uu_running {
                vec!["127.0.0.1 (UU 隧道映射)".to_string()]
            } else {
                Vec::new()
            },
            console_urls: Vec::new(),
            detail: if uu_running {
                "UU远程正在运行：支持经本地映射端口或自定义终端脚本驱动 tmux/zellij 与 7 点安全门控注入"
                    .to_string()
            } else if uu_installed {
                "已安装 UU远程（当前未运行）；启动后可配合 Bridge 节点零侵入接管远端会话"
                    .to_string()
            } else {
                "未检测到本机 UU远程客户端（/Applications/UURemote.app）".to_string()
            },
            suggested_config_toml: concat!(
                "[[nodes]]\n",
                "id = \"uu-home-pc\"\n",
                "display_name = \"UU远程家用开发机\"\n",
                "kind = \"bridge\"\n",
                "bridge_provider = \"uuremote\"\n",
                "exec_cmd = [\"ssh\", \"-p\", \"10322\", \"user@127.0.0.1\", \"{cmd}\"]"
            )
            .to_string(),
        },
        ProbeProviderEntry {
            id: "cloudflared".to_string(),
            name: "Cloudflare Access SSH Bridge".to_string(),
            category: "tunnel_bridge".to_string(),
            installed: cf_installed,
            running: cf_running,
            preset_enabled: has_preset("cloudflare_tunnel"),
            bridge_ready: cf_installed && ssh_present,
            interfaces: Vec::new(),
            addresses: Vec::new(),
            console_urls: Vec::new(),
            detail: if cf_installed {
                "已就绪：可直接通过 cloudflared access ssh ProxyCommand 免公网端口接管远端机器"
                    .to_string()
            } else {
                "安装 cloudflared 后即可免开放 22 端口跨公网桥接远端节点".to_string()
            },
            suggested_config_toml: concat!(
                "[[nodes]]\n",
                "id = \"cf-gpu-box\"\n",
                "display_name = \"Cloudflare 零信任开发机\"\n",
                "kind = \"bridge\"\n",
                "bridge_provider = \"cloudflared\"\n",
                "exec_cmd = [\"ssh\", \"-o\", \"ProxyCommand=cloudflared access ssh --hostname %h\", \"dev@ssh.example.com\"]"
            )
            .to_string(),
        },
        ProbeProviderEntry {
            id: "frp".to_string(),
            name: "frp 穿透桥接节点".to_string(),
            category: "tunnel_bridge".to_string(),
            installed: frp_installed || ssh_present,
            running: frp_running,
            preset_enabled: has_preset("frp"),
            bridge_ready: ssh_present,
            interfaces: Vec::new(),
            addresses: Vec::new(),
            console_urls: Vec::new(),
            detail: "通过 frp 暴露的受控端口或自研中继脚本接入远端 tmux / zellij，完整复用会话发现与文件预览"
                .to_string(),
            suggested_config_toml: concat!(
                "[[nodes]]\n",
                "id = \"frp-lab-server\"\n",
                "display_name = \"frp 实验室服务器\"\n",
                "kind = \"bridge\"\n",
                "bridge_provider = \"frp\"\n",
                "exec_cmd = [\"ssh\", \"-p\", \"6000\", \"dev@frp.example.com\", \"{cmd}\"]"
            )
            .to_string(),
        },
    ];

    NetworkProbeReport {
        probed_at_ms: now,
        platform: std::env::consts::OS.to_string(),
        web: WebAccessSummary {
            bind: web.bind.clone(),
            port: web.port,
            auth_enabled: web.auth_enabled,
            active_presets,
            allowed_cidrs: web.allowed_cidrs.clone(),
            allowed_hosts: web.allowed_hosts.clone(),
            bind_loopback_only,
        },
        reachable_urls,
        interfaces,
        overlays,
        remote_clients,
    }
}

fn collect_matching_ifaces<F>(
    interfaces: &[DetectedNetInterface],
    pred: F,
) -> (Vec<String>, Vec<String>)
where
    F: Fn(&DetectedNetInterface) -> bool,
{
    let mut names = Vec::new();
    let mut addrs = Vec::new();
    for iface in interfaces {
        if pred(iface) {
            if !names.contains(&iface.name) {
                names.push(iface.name.clone());
            }
            for a in &iface.addresses {
                if !addrs.contains(a) {
                    addrs.push(a.clone());
                }
            }
        }
    }
    (names, addrs)
}

fn collect_local_interfaces(easytier_cidrs: &[String]) -> Vec<DetectedNetInterface> {
    if cfg!(target_os = "linux") {
        if let Some(out) = run_readonly_cmd("ip", &["-o", "addr", "show"], CMD_TIMEOUT) {
            let parsed = parse_ip_addr_output(&out, easytier_cidrs);
            if !parsed.is_empty() {
                return parsed;
            }
        }
        if let Some(out) = run_readonly_cmd("ifconfig", &["-a"], CMD_TIMEOUT) {
            return parse_ifconfig_output(&out, easytier_cidrs);
        }
        Vec::new()
    } else if let Some(out) = run_readonly_cmd("ifconfig", &[], CMD_TIMEOUT) {
        parse_ifconfig_output(&out, easytier_cidrs)
    } else {
        Vec::new()
    }
}

fn collect_process_lines() -> Vec<String> {
    let args: &[&str] = if cfg!(target_os = "macos") {
        &["-axo", "comm=,command="]
    } else {
        &["-eo", "comm=,args="]
    };
    let Some(out) = run_readonly_cmd("ps", args, CMD_TIMEOUT) else {
        return Vec::new();
    };
    out.lines()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty())
        .collect()
}

fn process_matches(ps_lines: &[String], needles: &[&str]) -> bool {
    for line in ps_lines {
        for needle in needles {
            let n = needle.to_ascii_lowercase();
            for tok in line.split_whitespace() {
                let base = tok.rsplit('/').next().unwrap_or(tok);
                if base == n || base.starts_with(&format!("{n} ")) {
                    return true;
                }
            }
            if line.contains(&format!("/{n}.app/")) {
                return true;
            }
        }
    }
    false
}

fn any_path_exists(paths: &[&str]) -> bool {
    paths.iter().any(|p| Path::new(p).exists())
}

fn which_bin(bin: &str) -> Option<PathBuf> {
    if bin.is_empty() || bin.contains('/') {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }
    for extra in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/usr/sbin",
    ] {
        let cand = Path::new(extra).join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn run_readonly_cmd(bin: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let mut stdout_pipe = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut limited = (&mut stdout_pipe).take(MAX_CMD_STDOUT_BYTES as u64);
        let _ = limited.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = reader.join().ok()?;
                if !status.success() && bytes.is_empty() {
                    return None;
                }
                return Some(String::from_utf8_lossy(&bytes).into_owned());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

/// Parse BSD/macOS and Linux `ifconfig` output into structured interfaces (omitting interfaces with
/// no usable global/private IPv4 or IPv6 addresses except active `wg*` / `zt*` tunnels).
pub fn parse_ifconfig_output(raw: &str, easytier_cidrs: &[String]) -> Vec<DetectedNetInterface> {
    let mut out: Vec<DetectedNetInterface> = Vec::new();
    let mut cur: Option<DetectedNetInterface> = None;

    let flush = |cur: &mut Option<DetectedNetInterface>, out: &mut Vec<DetectedNetInterface>| {
        if let Some(mut iface) = cur.take() {
            iface.kind_hint = classify_interface(&iface, easytier_cidrs);
            let keep_empty = is_wireguard_ifname(&iface.name.to_ascii_lowercase())
                || is_zerotier_ifname(&iface.name.to_ascii_lowercase());
            if !iface.addresses.is_empty() || (iface.up && keep_empty) {
                out.push(iface);
            }
        }
    };

    for line in raw.lines() {
        if line.is_empty() {
            continue;
        }
        let is_indented = line.chars().next().is_some_and(|c| c == ' ' || c == '\t');
        if !is_indented {
            flush(&mut cur, &mut out);
            let name = if let Some((lhs, _)) = line.split_once(':') {
                lhs.trim()
            } else {
                line.split_whitespace().next().unwrap_or("")
            };
            if name.is_empty() {
                continue;
            }
            let upper = line.to_ascii_uppercase();
            let up = upper.contains("<UP")
                || upper.contains(",UP,")
                || upper.contains(",UP>")
                || upper.contains(" UP ");
            cur = Some(DetectedNetInterface {
                name: name.to_string(),
                up,
                addresses: Vec::new(),
                cidrs: Vec::new(),
                kind_hint: None,
            });
            continue;
        }

        let Some(ref mut iface) = cur else {
            continue;
        };
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("inet6 ") {
            parse_ifconfig_inet6(rest, iface);
        } else if let Some(rest) = trimmed.strip_prefix("inet ") {
            parse_ifconfig_inet4(rest, iface);
        }
    }
    flush(&mut cur, &mut out);
    out
}

fn parse_ifconfig_inet4(rest: &str, iface: &mut DetectedNetInterface) {
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.is_empty() {
        return;
    }
    let ip_raw = tokens[0].strip_prefix("addr:").unwrap_or(tokens[0]);
    let ip_only = ip_raw.split('/').next().unwrap_or(ip_raw);
    let Ok(v4) = ip_only.parse::<Ipv4Addr>() else {
        return;
    };
    if v4.is_unspecified() || v4.octets()[0..2] == [169, 254] {
        return;
    }

    let mut prefix: u8 = if let Some((_, p_str)) = ip_raw.split_once('/') {
        p_str.parse::<u8>().ok().filter(|&p| p <= 32).unwrap_or(32)
    } else {
        32
    };

    for (idx, &tok) in tokens.iter().enumerate() {
        if tok.eq_ignore_ascii_case("netmask") {
            if let Some(&mask_str) = tokens.get(idx + 1) {
                if let Some(p) = parse_netmask_v4(mask_str) {
                    prefix = p;
                }
            }
        } else if let Some(mask_str) = tok
            .strip_prefix("Mask:")
            .or_else(|| tok.strip_prefix("mask:"))
        {
            if let Some(p) = parse_netmask_v4(mask_str) {
                prefix = p;
            }
        }
    }

    let addr_str = v4.to_string();
    if !iface.addresses.contains(&addr_str) {
        iface.addresses.push(addr_str);
    }
    let cidr = ipv4_network_cidr(v4, prefix);
    if !iface.cidrs.contains(&cidr) {
        iface.cidrs.push(cidr);
    }
}

fn parse_ifconfig_inet6(rest: &str, iface: &mut DetectedNetInterface) {
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.is_empty() {
        return;
    }
    let mut addr_tok = tokens[0];
    let mut idx_offset = 0usize;
    if addr_tok.eq_ignore_ascii_case("addr:") {
        let Some(&next_tok) = tokens.get(1) else {
            return;
        };
        addr_tok = next_tok;
        idx_offset = 1;
    } else if let Some(stripped) = addr_tok.strip_prefix("addr:") {
        addr_tok = stripped;
    }

    let (addr_part, inline_prefix) = match addr_tok.split_once('/') {
        Some((a, p)) => (a, p.parse::<u8>().ok().filter(|&v| v <= 128)),
        None => (addr_tok, None),
    };
    let without_zone = addr_part.split('%').next().unwrap_or(addr_part);
    let Ok(v6) = without_zone.parse::<Ipv6Addr>() else {
        return;
    };
    if v6.is_unspecified() || is_link_local_v6(v6) {
        return;
    }

    let mut prefix = inline_prefix.unwrap_or(128);
    for (idx, &tok) in tokens.iter().enumerate().skip(idx_offset) {
        if tok.eq_ignore_ascii_case("prefixlen") {
            if let Some(&p_str) = tokens.get(idx + 1) {
                if let Ok(p) = p_str.parse::<u8>() {
                    if p <= 128 {
                        prefix = p;
                    }
                }
            }
        }
    }

    let addr_str = v6.to_string();
    if !iface.addresses.contains(&addr_str) {
        iface.addresses.push(addr_str);
    }
    let cidr = ipv6_network_cidr(v6, prefix);
    if !iface.cidrs.contains(&cidr) {
        iface.cidrs.push(cidr);
    }
}

fn parse_netmask_v4(raw: &str) -> Option<u8> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        let mask = u32::from_str_radix(hex, 16).ok()?;
        return Some(mask.leading_ones() as u8);
    }
    let v4 = trimmed.parse::<Ipv4Addr>().ok()?;
    Some(u32::from(v4).leading_ones() as u8)
}

fn ipv4_network_cidr(ip: Ipv4Addr, prefix: u8) -> String {
    let p = prefix.min(32);
    let mask = if p == 0 { 0 } else { u32::MAX << (32 - p) };
    let net = Ipv4Addr::from(u32::from(ip) & mask);
    format!("{net}/{p}")
}

fn ipv6_network_cidr(ip: Ipv6Addr, prefix: u8) -> String {
    let p = prefix.min(128);
    let mask = if p == 0 {
        0u128
    } else {
        u128::MAX << (128 - p)
    };
    let net = Ipv6Addr::from(u128::from(ip) & mask);
    format!("{net}/{p}")
}

/// Parse Linux `ip -o addr show` single-line output into structured interfaces.
pub fn parse_ip_addr_output(raw: &str, easytier_cidrs: &[String]) -> Vec<DetectedNetInterface> {
    let mut out: Vec<DetectedNetInterface> = Vec::new();
    let mut seen_order: HashSet<String> = HashSet::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Example: `5: zt0    inet 10.147.17.5/24 brd 10.147.17.255 scope global zt0\ ...`
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() < 4 {
            continue;
        }
        let raw_ifname = tokens[1].trim_end_matches(':');
        let ifname = raw_ifname.split('@').next().unwrap_or(raw_ifname);
        if ifname.is_empty() {
            continue;
        }
        let family = tokens[2];
        let addr_cidr = tokens[3];
        if !seen_order.contains(ifname) {
            seen_order.insert(ifname.to_string());
            out.push(DetectedNetInterface {
                name: ifname.to_string(),
                up: true,
                addresses: Vec::new(),
                cidrs: Vec::new(),
                kind_hint: None,
            });
        }
        let Some(iface) = out.iter_mut().find(|i| i.name == ifname) else {
            continue;
        };
        match family {
            "inet" => {
                let (ip_s, p_opt) = match addr_cidr.split_once('/') {
                    Some((a, p)) => (a, p.parse::<u8>().ok()),
                    None => (addr_cidr, Some(32)),
                };
                let Ok(v4) = ip_s.parse::<Ipv4Addr>() else {
                    continue;
                };
                if v4.is_unspecified() || v4.octets()[0..2] == [169, 254] {
                    continue;
                }
                let prefix = p_opt.unwrap_or(32).min(32);
                let s = v4.to_string();
                if !iface.addresses.contains(&s) {
                    iface.addresses.push(s);
                }
                let cidr = ipv4_network_cidr(v4, prefix);
                if !iface.cidrs.contains(&cidr) {
                    iface.cidrs.push(cidr);
                }
            }
            "inet6" => {
                let (ip_s, p_opt) = match addr_cidr.split_once('/') {
                    Some((a, p)) => (a, p.parse::<u8>().ok()),
                    None => (addr_cidr, Some(128)),
                };
                let without_zone = ip_s.split('%').next().unwrap_or(ip_s);
                let Ok(v6) = without_zone.parse::<Ipv6Addr>() else {
                    continue;
                };
                if v6.is_unspecified() || is_link_local_v6(v6) {
                    continue;
                }
                let prefix = p_opt.unwrap_or(128).min(128);
                let s = v6.to_string();
                if !iface.addresses.contains(&s) {
                    iface.addresses.push(s);
                }
                let cidr = ipv6_network_cidr(v6, prefix);
                if !iface.cidrs.contains(&cidr) {
                    iface.cidrs.push(cidr);
                }
            }
            _ => {}
        }
    }

    out.retain_mut(|iface| {
        iface.kind_hint = classify_interface(iface, easytier_cidrs);
        !iface.addresses.is_empty()
    });
    out
}

fn classify_interface(iface: &DetectedNetInterface, easytier_cidrs: &[String]) -> Option<String> {
    let lower = iface.name.to_ascii_lowercase();
    if !iface.addresses.is_empty()
        && (lower == "lo"
            || lower == "lo0"
            || iface
                .addresses
                .iter()
                .all(|a| a == "127.0.0.1" || a == "::1"))
    {
        return Some("loopback".to_string());
    }
    if is_wireguard_ifname(&lower) {
        return Some("wireguard".to_string());
    }
    if is_zerotier_ifname(&lower) {
        return Some("zerotier".to_string());
    }
    if lower.starts_with("tailscale") {
        return Some("tailscale".to_string());
    }
    if lower.starts_with("easytier") {
        return Some("easytier".to_string());
    }

    let has_easytier_ip = iface.addresses.iter().any(|a| {
        a.parse::<Ipv4Addr>()
            .is_ok_and(|v4| ipv4_in_cidrs(v4, easytier_cidrs))
    });
    if has_easytier_ip {
        return Some("easytier".to_string());
    }

    let has_tailscale_ip = iface.addresses.iter().any(|a| match a.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => is_cgnat_v4(v4),
        Ok(IpAddr::V6(v6)) => is_tailscale_ula_v6(v6),
        Err(_) => false,
    });
    if has_tailscale_ip {
        return Some("tailscale".to_string());
    }

    if lower.starts_with("feth")
        && iface.addresses.iter().any(|a| {
            a.parse::<Ipv6Addr>()
                .is_ok_and(|v6| is_ula_v6(v6) && !is_tailscale_ula_v6(v6))
        })
    {
        return Some("zerotier".to_string());
    }

    if lower.starts_with("en")
        || lower.starts_with("eth")
        || lower.starts_with("wlan")
        || lower.starts_with("wl")
        || lower.starts_with("bond")
        || lower.starts_with("br")
    {
        return Some("lan".to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macos_ifconfig_easytier_tailscale_and_lan() {
        let sample = r#"lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST> mtu 16384
	inet 127.0.0.1 netmask 0xff000000
	inet6 ::1 prefixlen 128
	inet6 fe80::1%lo0 prefixlen 64 scopeid 0x1
utun0: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1260
	inet 10.144.144.3 --> 10.144.144.3 netmask 0xffffff00
utun4: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1280
	inet 100.101.2.9 --> 100.101.2.9 netmask 0xffffffff
	inet6 fd7a:115c:a1e0::99 prefixlen 48
feth2345: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 2800
	inet 10.147.20.8 netmask 0xffffff00 broadcast 10.147.20.255
	inet6 fc89:abcd:1234::8 prefixlen 40
en6: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
	inet6 fe80::1ce6:2693:f01:c89c%en6 prefixlen 64 secured scopeid 0x10
	inet 10.17.0.50 netmask 0xfffffe00 broadcast 10.17.1.255
"#;
        let ifaces = parse_ifconfig_output(sample, &[DEFAULT_EASYTIER_CIDR.to_string()]);
        let utun0 = ifaces.iter().find(|i| i.name == "utun0").unwrap();
        assert_eq!(utun0.kind_hint.as_deref(), Some("easytier"));
        assert_eq!(utun0.addresses, vec!["10.144.144.3"]);
        assert_eq!(utun0.cidrs, vec!["10.144.144.0/24"]);

        let utun4 = ifaces.iter().find(|i| i.name == "utun4").unwrap();
        assert_eq!(utun4.kind_hint.as_deref(), Some("tailscale"));
        assert!(utun4.addresses.contains(&"100.101.2.9".to_string()));
        assert!(utun4.addresses.contains(&"fd7a:115c:a1e0::99".to_string()));

        let feth = ifaces.iter().find(|i| i.name == "feth2345").unwrap();
        assert_eq!(feth.kind_hint.as_deref(), Some("zerotier"));
        assert!(feth.cidrs.contains(&"10.147.20.0/24".to_string()));

        let en6 = ifaces.iter().find(|i| i.name == "en6").unwrap();
        assert_eq!(en6.kind_hint.as_deref(), Some("lan"));
        assert_eq!(en6.addresses, vec!["10.17.0.50"]);
        assert_eq!(en6.cidrs, vec!["10.17.0.0/23"]);
    }

    #[test]
    fn parses_linux_ip_addr_and_filters_unsafe_preset_cidrs() {
        let sample = r#"1: lo    inet 127.0.0.1/8 scope host lo\       valid_lft forever preferred_lft forever
2: eth0    inet 192.168.1.20/24 brd 192.168.1.255 scope global dynamic eth0
5: ztbt672abc    inet 10.147.17.5/24 brd 10.147.17.255 scope global ztbt672abc
6: wg0    inet 10.66.66.2/24 scope global wg0
6: wg0    inet6 fd42:42:42::2/64 scope global
7: wg1    inet 8.8.8.8/24 scope global wg1
8: wg2    inet 10.0.0.1/0 scope global wg2
"#;
        let ifaces = parse_ip_addr_output(sample, &[DEFAULT_EASYTIER_CIDR.to_string()]);
        let wg_cidrs = extract_safe_preset_cidrs("wireguard", &ifaces, false);
        assert_eq!(wg_cidrs, vec!["10.66.66.0/24", "fd42:42:42::/64"]);
        // Public 8.8.8.0/24, wildcard 0.0.0.0/0, and LAN eth0 192.168.1.0/24 MUST NOT be included!
        assert!(!wg_cidrs.iter().any(|c| c.contains("8.8.8.")));
        assert!(!wg_cidrs.iter().any(|c| c.ends_with("/0")));
        assert!(!wg_cidrs.iter().any(|c| c.contains("192.168.1.")));

        let zt_cidrs = extract_safe_preset_cidrs("zerotier", &ifaces, true);
        assert_eq!(zt_cidrs, vec!["10.147.17.0/24"]);
    }

    #[test]
    fn builds_full_probe_report_with_overlays_and_remote_clients() {
        let sample = r#"utun0: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1260
	inet 10.144.144.3 --> 10.144.144.3 netmask 0xffffff00
"#;
        let ifaces = parse_ifconfig_output(sample, &[DEFAULT_EASYTIER_CIDR.to_string()]);
        let ps = vec![
            "/usr/local/bin/easytier-core --ipv4 10.144.144.3".to_string(),
            "/applications/todesk.app/contents/macos/todesk".to_string(),
            "/opt/homebrew/bin/cloudflared tunnel --url http://127.0.0.1:27418".to_string(),
        ];
        let web = WebConfig::default();
        let rep = build_probe_report_from_inputs(&web, ifaces, &ps);

        let et = rep.overlays.iter().find(|o| o.id == "easytier").unwrap();
        assert!(et.running);
        assert_eq!(et.addresses, vec!["10.144.144.3"]);
        assert!(et.suggested_config_toml.contains("easytier"));

        let cf = rep
            .overlays
            .iter()
            .find(|o| o.id == "cloudflare_tunnel")
            .unwrap();
        assert!(cf.running);
        assert!(cf.suggested_config_toml.contains("auth_enabled = true"));

        let td = rep
            .remote_clients
            .iter()
            .find(|c| c.id == "todesk")
            .unwrap();
        assert!(td.running);
        assert!(td.suggested_config_toml.contains("kind = \"bridge\""));
        assert!(td
            .suggested_config_toml
            .contains("bridge_provider = \"todesk\""));
    }
}
