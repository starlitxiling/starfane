//! One-time mobile pairing ticket service (`POST /api/pair/create` & `POST /api/pair/redeem`).
//!
//! Security invariants:
//! - CSPRNG bytes read strictly from `/dev/urandom` (`std::fs::File`), failing explicitly if unavailable.
//! - At most `MAX_ACTIVE_PAIR_TICKETS` (8) unconsumed tickets kept in memory; expired/stale entries pruned.
//! - Constant-time byte comparison (`crate::access::ct_eq`) across all stored tickets.
//! - Per-client-IP sliding window anti-brute-force limit: max 5 failed attempts per 60s -> HTTP 429.
//! - Per-ticket global burn guard: each active ticket auto-burns after 5 failed short-code attempts.
//! - Atomic single-use redemption under a short in-memory mutex (never held across `.await`).

use crate::access::{ct_eq, split_host_port, AccessGate};
use crate::config::{StarfaneConfig, WebConfig};
use crate::core::qr_svg::{render_qr_svg, MAX_QR_BYTES};
use serde::{Deserialize, Serialize};
use starfane_proto::{id, ApiError};
use std::collections::{HashMap, VecDeque};
use std::io::Read as _;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Mutex;
use std::time::Duration;

pub const DEFAULT_PAIR_TTL_SECS: u64 = 180;
pub const MIN_PAIR_TTL_SECS: u64 = 30;
pub const MAX_PAIR_TTL_SECS: u64 = 600;
pub const MAX_ACTIVE_PAIR_TICKETS: usize = 8;
pub const MAX_RETAINED_TOMBSTONES: usize = 32;
pub const TOMBSTONE_RETENTION_MS: u64 = 10 * 60 * 1_000;
pub const MAX_IP_FAILED_ATTEMPTS: usize = 5;
pub const IP_RATE_WINDOW_MS: u64 = 60_000;
pub const MAX_TRACKED_CLIENT_IPS: usize = 1_024;
pub const MAX_TICKET_FAILED_CODE_ATTEMPTS: u32 = 5;
pub const PAIR_COOKIE_MAX_AGE_SECS: u64 = 2_592_000;

const CANDIDATE_URL_CACHE_TTL_MS: u64 = 15_000;
const IFACE_PROBE_TIMEOUT_MS: u64 = 800;
/// Largest multiple of 1,000,000 below `u32::MAX` for zero-bias 6-digit rejection sampling.
const UNBIASED_SIX_DIGIT_LIMIT: u32 = 4_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairScope {
    Admin,
    Viewer,
}

impl PairScope {
    pub fn parse_opt(raw: Option<&str>) -> Result<Self, ApiError> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(PairScope::Admin),
            Some(s) if s.eq_ignore_ascii_case("admin") => Ok(PairScope::Admin),
            Some(s)
                if s.eq_ignore_ascii_case("viewer")
                    || s.eq_ignore_ascii_case("read_only")
                    || s.eq_ignore_ascii_case("readonly") =>
            {
                Ok(PairScope::Viewer)
            }
            Some(other) => Err(ApiError::bad_request(format!(
                "invalid token_scope {other:?} (expected \"admin\" or \"viewer\")"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            PairScope::Admin => "admin",
            PairScope::Viewer => "viewer",
        }
    }
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct PairCreateRequest {
    pub base_url: Option<String>,
    pub token_scope: Option<String>,
    pub ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateUrlDetail {
    pub url: String,
    pub kind: String,
    pub label: String,
    pub access_allowed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairCreateResponse {
    pub pair_id: String,
    pub code: String,
    pub formatted_code: String,
    pub pair_secret: String,
    pub pair_url: String,
    pub base_url: String,
    pub scope: PairScope,
    pub ttl_secs: u64,
    pub created_ms: u64,
    pub expires_ms: u64,
    pub auth_enabled: bool,
    pub viewer_available: bool,
    pub bind_loopback_only: bool,
    pub candidate_urls: Vec<String>,
    pub candidate_details: Vec<CandidateUrlDetail>,
    pub qr_svg: String,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct PairRedeemRequest {
    pub code: Option<String>,
    pub secret: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairRedeemResponse {
    pub token: String,
    pub scope: PairScope,
    pub auth_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairRedeemError {
    BadRequest(String),
    InvalidCredentials(String),
    TicketGone(String),
    TooManyRequests {
        retry_after_secs: u64,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TicketStatus {
    Active,
    Consumed,
    Burned,
    Expired,
}

#[derive(Debug, Clone)]
struct PairTicket {
    pair_id: String,
    code: [u8; 6],
    pair_secret: [u8; 32],
    scope: PairScope,
    issued_token: String,
    auth_enabled: bool,
    created_ms: u64,
    expires_ms: u64,
    failed_code_attempts: u32,
    status: TicketStatus,
}

#[derive(Debug, Clone)]
pub(crate) struct DiscoveredIfaceIpv4 {
    pub(crate) iface: String,
    pub(crate) ip: Ipv4Addr,
}

#[derive(Debug, Default)]
struct PairingState {
    tickets: VecDeque<PairTicket>,
    ip_failures: HashMap<IpAddr, VecDeque<u64>>,
    iface_cache: Option<(u64, Vec<DiscoveredIfaceIpv4>)>,
}

#[derive(Debug, Default)]
pub struct PairingService {
    inner: Mutex<PairingState>,
}

impl PairingService {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, PairingState> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Create a single-use pairing ticket + QR SVG (admin-only endpoint).
    pub async fn create_ticket(
        &self,
        req: PairCreateRequest,
        cfg: &StarfaneConfig,
        gate: &AccessGate,
        primary_token: &str,
        request_host_hdr: Option<&str>,
        request_scheme: &str,
    ) -> Result<PairCreateResponse, ApiError> {
        let now_ms = id::now_ms();
        let scope = PairScope::parse_opt(req.token_scope.as_deref())?;
        let ttl_secs = req
            .ttl_secs
            .unwrap_or(DEFAULT_PAIR_TTL_SECS)
            .clamp(MIN_PAIR_TTL_SECS, MAX_PAIR_TTL_SECS);
        let auth_enabled = cfg.web.auth_enabled;
        let viewer_tok = resolve_viewer_token(&cfg.web);
        let viewer_available = viewer_tok.is_some();

        let issued_token = if !auth_enabled {
            String::new()
        } else {
            match scope {
                PairScope::Admin => primary_token.to_string(),
                PairScope::Viewer => viewer_tok.ok_or_else(|| {
                    ApiError::bad_request(
                        "no read-only viewer token is configured in [web].scoped_tokens",
                    )
                })?,
            }
        };

        let ifaces = self.cached_or_probe_ifaces(now_ms).await;
        let candidate_details =
            build_candidate_urls(cfg, gate, &ifaces, request_host_hdr, request_scheme);
        let candidate_urls: Vec<String> = candidate_details.iter().map(|c| c.url.clone()).collect();

        let effective_base = match req
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(explicit) => normalize_and_validate_base_url(explicit)?,
            None => select_default_base_url(&candidate_details, cfg.web.port),
        };

        let mut st = self.lock_state();
        prune_tickets(&mut st, now_ms);

        let (pair_id, code_bytes, secret_bytes) = generate_ticket_material(&st.tickets)
            .map_err(|e| ApiError::internal(format!("CSPRNG /dev/urandom failure: {e}")))?;

        let code = String::from_utf8(code_bytes.to_vec())
            .map_err(|_| ApiError::internal("invalid ASCII short code"))?;
        let formatted_code = format!("{}-{}", &code[..3], &code[3..]);
        let pair_secret = String::from_utf8(secret_bytes.to_vec())
            .map_err(|_| ApiError::internal("invalid ASCII pair secret"))?;
        let pair_url = format!("{effective_base}/?pair={pair_secret}");
        if pair_url.len() > MAX_QR_BYTES {
            return Err(ApiError::bad_request(format!(
                "pairing URL length ({} bytes) exceeds QR capacity ({MAX_QR_BYTES} bytes)",
                pair_url.len()
            )));
        }
        let qr_svg = render_qr_svg(&pair_url)
            .map_err(|e| ApiError::bad_request(format!("failed to generate QR SVG: {e}")))?;

        let expires_ms = now_ms.saturating_add(ttl_secs.saturating_mul(1_000));

        // Enforce at most MAX_ACTIVE_PAIR_TICKETS (8) active unconsumed tickets in memory.
        while st
            .tickets
            .iter()
            .filter(|t| t.status == TicketStatus::Active)
            .count()
            >= MAX_ACTIVE_PAIR_TICKETS
        {
            if let Some(pos) = st
                .tickets
                .iter()
                .position(|t| t.status == TicketStatus::Active)
            {
                st.tickets.remove(pos);
            } else {
                break;
            }
        }

        st.tickets.push_back(PairTicket {
            pair_id: pair_id.clone(),
            code: code_bytes,
            pair_secret: secret_bytes,
            scope,
            issued_token,
            auth_enabled,
            created_ms: now_ms,
            expires_ms,
            failed_code_attempts: 0,
            status: TicketStatus::Active,
        });
        enforce_tombstone_cap(&mut st.tickets);

        let bind_trimmed = cfg.web.bind.trim();
        let bind_loopback_only = matches!(bind_trimmed, "127.0.0.1" | "::1")
            || bind_trimmed.eq_ignore_ascii_case("localhost");

        Ok(PairCreateResponse {
            pair_id,
            code,
            formatted_code,
            pair_secret,
            pair_url,
            base_url: effective_base,
            scope,
            ttl_secs,
            created_ms: now_ms,
            expires_ms,
            auth_enabled,
            viewer_available,
            bind_loopback_only,
            candidate_urls,
            candidate_details,
            qr_svg,
        })
    }

    /// Atomically redeem a pairing ticket by 6-digit short `code` or 128-bit `secret`.
    pub fn redeem_ticket(
        &self,
        req: PairRedeemRequest,
        client_ip: IpAddr,
    ) -> Result<PairRedeemResponse, PairRedeemError> {
        self.redeem_ticket_at(req, client_ip, id::now_ms())
    }

    pub(crate) fn redeem_ticket_at(
        &self,
        req: PairRedeemRequest,
        client_ip: IpAddr,
        now_ms: u64,
    ) -> Result<PairRedeemResponse, PairRedeemError> {
        let mut st = self.lock_state();
        prune_tickets(&mut st, now_ms);

        // 1. Sliding-window per-client-IP rate limit check BEFORE evaluating credentials.
        if let Some(retry_after_secs) =
            check_ip_rate_limited(&mut st.ip_failures, client_ip, now_ms)
        {
            return Err(PairRedeemError::TooManyRequests {
                retry_after_secs,
                message: format!(
                    "too many failed pairing attempts from this IP; retry in {retry_after_secs}s"
                ),
            });
        }

        let norm_code = req
            .code
            .as_deref()
            .map(normalize_short_code)
            .filter(|s| !s.is_empty());
        let norm_secret = req
            .secret
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        match (&norm_code, &norm_secret) {
            (None, None) => {
                return Err(PairRedeemError::BadRequest(
                    "either `code` or `secret` must be provided".into(),
                ));
            }
            (Some(_), Some(_)) => {
                return Err(PairRedeemError::BadRequest(
                    "provide either `code` or `secret`, not both".into(),
                ));
            }
            _ => {}
        }

        // 2. Constant-time scan across all stored tickets (never early-return during comparison).
        let is_code_attempt = norm_code.is_some();
        let mut matched_active_idx: Option<usize> = None;
        let mut matched_gone_status: Option<TicketStatus> = None;

        if let Some(code_str) = &norm_code {
            let valid_fmt = code_str.len() == 6 && code_str.bytes().all(|b| b.is_ascii_digit());
            let mut fixed = [0u8; 6];
            if valid_fmt {
                fixed.copy_from_slice(code_str.as_bytes());
            }
            for (idx, ticket) in st.tickets.iter().enumerate() {
                let eq = ct_eq(&fixed, &ticket.code) && valid_fmt;
                if eq {
                    if ticket.status == TicketStatus::Active {
                        matched_active_idx = Some(idx);
                    } else {
                        matched_gone_status = Some(ticket.status);
                    }
                }
            }
        } else if let Some(secret_str) = &norm_secret {
            let valid_fmt =
                secret_str.len() == 32 && secret_str.bytes().all(|b| b.is_ascii_hexdigit());
            let mut fixed = [0u8; 32];
            if valid_fmt {
                fixed.copy_from_slice(secret_str.as_bytes());
            }
            for (idx, ticket) in st.tickets.iter().enumerate() {
                let eq = ct_eq(&fixed, &ticket.pair_secret) && valid_fmt;
                if eq {
                    if ticket.status == TicketStatus::Active {
                        matched_active_idx = Some(idx);
                    } else {
                        matched_gone_status = Some(ticket.status);
                    }
                }
            }
        }

        // 3. Atomic single-use consumption on active match.
        if let Some(idx) = matched_active_idx {
            let ticket = &mut st.tickets[idx];
            ticket.status = TicketStatus::Consumed;
            log::info!(
                "mobile pairing ticket {} redeemed from {} (scope={:?})",
                ticket.pair_id,
                client_ip,
                ticket.scope
            );
            return Ok(PairRedeemResponse {
                token: ticket.issued_token.clone(),
                scope: ticket.scope,
                auth_enabled: ticket.auth_enabled,
            });
        }

        // 4. Failed attempt: record IP failure AND advance global short-code burn counter.
        record_ip_failure(&mut st.ip_failures, client_ip, now_ms);
        if is_code_attempt {
            for ticket in &mut st.tickets {
                if ticket.status == TicketStatus::Active {
                    ticket.failed_code_attempts = ticket.failed_code_attempts.saturating_add(1);
                    if ticket.failed_code_attempts >= MAX_TICKET_FAILED_CODE_ATTEMPTS {
                        ticket.status = TicketStatus::Burned;
                        log::warn!(
                            "mobile pairing ticket {} burned after {} failed code attempts",
                            ticket.pair_id,
                            ticket.failed_code_attempts
                        );
                    }
                }
            }
        }

        if let Some(status) = matched_gone_status {
            let msg = match status {
                TicketStatus::Consumed => "pairing code has already been used",
                TicketStatus::Burned => {
                    "pairing code was invalidated after too many failed attempts"
                }
                TicketStatus::Expired | TicketStatus::Active => "pairing code has expired",
            };
            return Err(PairRedeemError::TicketGone(msg.into()));
        }

        Err(PairRedeemError::InvalidCredentials(
            "invalid or unknown pairing code".into(),
        ))
    }

    async fn cached_or_probe_ifaces(&self, now_ms: u64) -> Vec<DiscoveredIfaceIpv4> {
        {
            let st = self.lock_state();
            if let Some((ts, cached)) = &st.iface_cache {
                if now_ms.saturating_sub(*ts) < CANDIDATE_URL_CACHE_TTL_MS {
                    return cached.clone();
                }
            }
        }
        let probed = probe_local_ipv4_interfaces().await;
        let mut st = self.lock_state();
        st.iface_cache = Some((now_ms, probed.clone()));
        probed
    }
}

// ---------------------------------------------------------------------------
// CSPRNG (/dev/urandom), validation, rate-limiting & candidate URL helpers
// ---------------------------------------------------------------------------

fn read_urandom_exact(buf: &mut [u8]) -> Result<(), String> {
    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("cannot open /dev/urandom: {e}"))?;
    file.read_exact(buf)
        .map_err(|e| format!("cannot read /dev/urandom: {e}"))
}

fn encode_hex_lower<const N: usize, const HEX_N: usize>(bytes: &[u8; N]) -> [u8; HEX_N] {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; HEX_N];
    for (i, &b) in bytes.iter().enumerate() {
        out[i * 2] = LUT[(b >> 4) as usize];
        out[i * 2 + 1] = LUT[(b & 0x0F) as usize];
    }
    out
}

fn generate_ticket_material(
    existing: &VecDeque<PairTicket>,
) -> Result<(String, [u8; 6], [u8; 32]), String> {
    let mut id_raw = [0u8; 8];
    read_urandom_exact(&mut id_raw)?;
    let id_hex = encode_hex_lower::<8, 16>(&id_raw);
    let pair_id = format!(
        "pair-{}",
        std::str::from_utf8(&id_hex).unwrap_or("0000000000000000")
    );

    let mut secret_raw = [0u8; 16];
    read_urandom_exact(&mut secret_raw)?;
    let secret_hex = encode_hex_lower::<16, 32>(&secret_raw);

    for _ in 0..64 {
        let mut b4 = [0u8; 4];
        read_urandom_exact(&mut b4)?;
        let v = u32::from_le_bytes(b4);
        if v >= UNBIASED_SIX_DIGIT_LIMIT {
            continue;
        }
        let mut n = v % 1_000_000;
        let mut digits = [b'0'; 6];
        for slot in digits.iter_mut().rev() {
            *slot = b'0' + (n % 10) as u8;
            n /= 10;
        }
        let collides = existing
            .iter()
            .any(|t| t.status == TicketStatus::Active && ct_eq(&t.code, &digits));
        if !collides {
            return Ok((pair_id, digits, secret_hex));
        }
    }
    Err("exhausted CSPRNG attempts generating unique 6-digit pairing code".into())
}

pub fn resolve_viewer_token(web: &WebConfig) -> Option<String> {
    for st in &web.scoped_tokens {
        if !st.read_only {
            continue;
        }
        if !st.token.trim().is_empty() {
            return Some(st.token.trim().to_string());
        }
        if !st.token_env.trim().is_empty() {
            if let Ok(v) = std::env::var(st.token_env.trim()) {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

fn normalize_short_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '-')
        .collect()
}

fn normalize_and_validate_base_url(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| ApiError::bad_request("base_url must start with http:// or https://"))?;
    if rest.is_empty() {
        return Err(ApiError::bad_request("base_url is missing host"));
    }
    if trimmed.len() > 200 {
        return Err(ApiError::bad_request(
            "base_url is too long (max 200 characters)",
        ));
    }
    if trimmed.chars().any(|c| {
        c.is_control()
            || c.is_whitespace()
            || matches!(c, '?' | '#' | '"' | '\'' | '<' | '>' | '\\')
    }) {
        return Err(ApiError::bad_request(
            "base_url contains disallowed query, fragment, or control characters",
        ));
    }
    let host_port = rest.split('/').next().unwrap_or("");
    if split_host_port(host_port).is_none() {
        return Err(ApiError::bad_request("base_url has an invalid host[:port]"));
    }
    Ok(trimmed.to_string())
}

fn prune_tickets(st: &mut PairingState, now_ms: u64) {
    for ticket in &mut st.tickets {
        if ticket.status == TicketStatus::Active && now_ms >= ticket.expires_ms {
            ticket.status = TicketStatus::Expired;
        }
    }
    st.tickets.retain(|t| {
        t.status == TicketStatus::Active
            || now_ms.saturating_sub(t.created_ms) < TOMBSTONE_RETENTION_MS
    });
    enforce_tombstone_cap(&mut st.tickets);
}

fn enforce_tombstone_cap(tickets: &mut VecDeque<PairTicket>) {
    while tickets
        .iter()
        .filter(|t| t.status != TicketStatus::Active)
        .count()
        > MAX_RETAINED_TOMBSTONES
    {
        if let Some(pos) = tickets
            .iter()
            .position(|t| t.status != TicketStatus::Active)
        {
            tickets.remove(pos);
        } else {
            break;
        }
    }
}

fn check_ip_rate_limited(
    ip_failures: &mut HashMap<IpAddr, VecDeque<u64>>,
    ip: IpAddr,
    now_ms: u64,
) -> Option<u64> {
    let ip = normalize_ip(ip);
    if let Some(q) = ip_failures.get_mut(&ip) {
        while let Some(&oldest) = q.front() {
            if now_ms.saturating_sub(oldest) >= IP_RATE_WINDOW_MS {
                q.pop_front();
            } else {
                break;
            }
        }
        if q.len() >= MAX_IP_FAILED_ATTEMPTS {
            let oldest = q.front().copied().unwrap_or(now_ms);
            let rem_ms = IP_RATE_WINDOW_MS.saturating_sub(now_ms.saturating_sub(oldest));
            let secs = rem_ms.div_ceil(1_000).max(1);
            return Some(secs);
        }
        if q.is_empty() {
            ip_failures.remove(&ip);
        }
    }
    None
}

fn record_ip_failure(ip_failures: &mut HashMap<IpAddr, VecDeque<u64>>, ip: IpAddr, now_ms: u64) {
    let ip = normalize_ip(ip);
    if ip_failures.len() >= MAX_TRACKED_CLIENT_IPS && !ip_failures.contains_key(&ip) {
        ip_failures.retain(|_, q| {
            q.back()
                .is_some_and(|&last| now_ms.saturating_sub(last) < IP_RATE_WINDOW_MS)
        });
        if ip_failures.len() >= MAX_TRACKED_CLIENT_IPS {
            if let Some(evict_ip) = ip_failures
                .iter()
                .min_by_key(|(_, q)| q.back().copied().unwrap_or(0))
                .map(|(k, _)| *k)
            {
                ip_failures.remove(&evict_ip);
            }
        }
    }
    let q = ip_failures.entry(ip).or_default();
    while let Some(&oldest) = q.front() {
        if now_ms.saturating_sub(oldest) >= IP_RATE_WINDOW_MS {
            q.pop_front();
        } else {
            break;
        }
    }
    q.push_back(now_ms);
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

async fn probe_local_ipv4_interfaces() -> Vec<DiscoveredIfaceIpv4> {
    let cmd_res = if cfg!(target_os = "macos") {
        tokio::time::timeout(
            Duration::from_millis(IFACE_PROBE_TIMEOUT_MS),
            tokio::process::Command::new("ifconfig")
                .kill_on_drop(true)
                .output(),
        )
        .await
    } else {
        tokio::time::timeout(
            Duration::from_millis(IFACE_PROBE_TIMEOUT_MS),
            tokio::process::Command::new("ip")
                .args(["-4", "-o", "addr", "show"])
                .kill_on_drop(true)
                .output(),
        )
        .await
    };

    let Ok(Ok(out)) = cmd_res else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    if cfg!(target_os = "macos") {
        parse_ifconfig_ipv4(&stdout)
    } else {
        parse_linux_ip_addr_ipv4(&stdout)
    }
}

pub(crate) fn parse_ifconfig_ipv4(stdout: &str) -> Vec<DiscoveredIfaceIpv4> {
    let mut out = Vec::new();
    let mut cur_iface = String::new();
    for line in stdout.lines() {
        if !line.starts_with(char::is_whitespace) {
            if let Some((name, _)) = line.split_once(':') {
                cur_iface = name.trim().to_string();
            }
            continue;
        }
        if cur_iface.is_empty() {
            continue;
        }
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("inet ") {
            if let Some(ip_tok) = rest.split_whitespace().next() {
                if let Ok(ip) = ip_tok.parse::<Ipv4Addr>() {
                    if is_usable_non_loopback_v4(ip) {
                        out.push(DiscoveredIfaceIpv4 {
                            iface: cur_iface.clone(),
                            ip,
                        });
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn parse_linux_ip_addr_ipv4(stdout: &str) -> Vec<DiscoveredIfaceIpv4> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let iface = parts[1].trim_end_matches(':');
        if let Some(pos) = parts.iter().position(|&p| p == "inet") {
            if let Some(cidr) = parts.get(pos + 1) {
                let ip_part = cidr.split('/').next().unwrap_or("");
                if let Ok(ip) = ip_part.parse::<Ipv4Addr>() {
                    if is_usable_non_loopback_v4(ip) {
                        out.push(DiscoveredIfaceIpv4 {
                            iface: iface.to_string(),
                            ip,
                        });
                    }
                }
            }
        }
    }
    out
}

fn is_usable_non_loopback_v4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() && !ip.is_broadcast()
}

fn classify_ipv4_interface(iface: &str, ip: Ipv4Addr) -> (&'static str, &'static str, u8) {
    let oct = ip.octets();
    let iface_low = iface.to_ascii_lowercase();
    if oct[0] == 10 && oct[1] == 144 && oct[2] == 144 {
        return ("easytier", "EasyTier", 10);
    }
    if oct[0] == 100 && (64..=127).contains(&oct[1]) {
        return ("tailscale", "Tailscale / Headscale", 12);
    }
    if iface_low.starts_with("zt") {
        return ("zerotier", "ZeroTier", 14);
    }
    if iface_low.starts_with("wg") {
        return ("wireguard", "WireGuard", 16);
    }
    if iface_low.starts_with("utun") || iface_low.starts_with("tun") {
        return ("overlay", "Overlay VPN", 18);
    }
    if ip.is_private() {
        return ("lan", "LAN", 25);
    }
    ("interface", "Network", 35)
}

fn build_candidate_urls(
    cfg: &StarfaneConfig,
    gate: &AccessGate,
    ifaces: &[DiscoveredIfaceIpv4],
    request_host_hdr: Option<&str>,
    request_scheme: &str,
) -> Vec<CandidateUrlDetail> {
    let port = cfg.web.port;
    let scheme = if request_scheme.eq_ignore_ascii_case("https") {
        "https"
    } else {
        "http"
    };
    let mut ranked: Vec<(u8, CandidateUrlDetail)> = Vec::new();

    let mut push_unique = |prio: u8, detail: CandidateUrlDetail| {
        if !ranked.iter().any(|(_, d)| d.url == detail.url) {
            ranked.push((prio, detail));
        }
    };

    // 1. Configured `feishu.web_base_url` (explicit operator-verified reachable base URL).
    if let Ok(feishu_url) = normalize_and_validate_base_url(&cfg.feishu.web_base_url) {
        push_unique(
            1,
            CandidateUrlDetail {
                url: feishu_url,
                kind: "configured".into(),
                label: "web_base_url".into(),
                access_allowed: true,
            },
        );
    }

    // 2. Non-loopback current request Host header (if admin opened console over EasyTier/Tailscale/domain).
    if let Some(host_raw) = request_host_hdr.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((host_only, _)) = split_host_port(host_raw) {
            let low = host_only.to_ascii_lowercase();
            let is_loop = matches!(low.as_str(), "127.0.0.1" | "localhost" | "[::1]");
            if !is_loop {
                let candidate = format!("{scheme}://{host_raw}");
                if let Ok(clean) = normalize_and_validate_base_url(&candidate) {
                    push_unique(
                        2,
                        CandidateUrlDetail {
                            url: clean,
                            kind: "current_host".into(),
                            label: "当前访问地址".into(),
                            access_allowed: gate.is_allowed_host(host_raw),
                        },
                    );
                }
            }
        }
    }

    // 3. Explicit non-wildcard `web.allowed_hosts` entries (e.g. reverse proxy / tunnel domain).
    for raw_host in &cfg.web.allowed_hosts {
        let h = raw_host.trim();
        if h.is_empty() || h.starts_with("*.") {
            continue;
        }
        if let Some((_, explicit_port)) = split_host_port(h) {
            let candidate = if explicit_port.is_some() || port == 80 || port == 443 {
                let sch = if explicit_port == Some(443) || port == 443 {
                    "https"
                } else {
                    scheme
                };
                format!("{sch}://{h}")
            } else {
                format!("{scheme}://{h}:{port}")
            };
            if let Ok(clean) = normalize_and_validate_base_url(&candidate) {
                push_unique(
                    5,
                    CandidateUrlDetail {
                        url: clean,
                        kind: "allowed_host".into(),
                        label: format!("允许域名 ({h})"),
                        access_allowed: true,
                    },
                );
            }
        }
    }

    // 4. Explicit non-wildcard `web.bind` IP if configured.
    let bind_trimmed = cfg.web.bind.trim();
    if !matches!(bind_trimmed, "" | "127.0.0.1" | "0.0.0.0" | "::" | "::1")
        && !bind_trimmed.eq_ignore_ascii_case("localhost")
    {
        let fmt_host = if bind_trimmed.contains(':') && !bind_trimmed.starts_with('[') {
            format!("[{bind_trimmed}]")
        } else {
            bind_trimmed.to_string()
        };
        let candidate = format!("http://{fmt_host}:{port}");
        if let Ok(clean) = normalize_and_validate_base_url(&candidate) {
            push_unique(
                8,
                CandidateUrlDetail {
                    url: clean,
                    kind: "bind".into(),
                    label: format!("监听地址 ({bind_trimmed})"),
                    access_allowed: true,
                },
            );
        }
    }

    // 5. Discovered local Overlay & LAN IPv4 interfaces (prioritizing AccessGate-allowed ones).
    for item in ifaces {
        let (kind, kind_lbl, base_prio) = classify_ipv4_interface(&item.iface, item.ip);
        let allowed = gate.is_allowed_peer_ip(IpAddr::V4(item.ip));
        let prio = if allowed { base_prio } else { base_prio + 40 };
        let url = format!("http://{}:{port}", item.ip);
        push_unique(
            prio,
            CandidateUrlDetail {
                url,
                kind: kind.into(),
                label: format!("{kind_lbl} ({})", item.iface),
                access_allowed: allowed,
            },
        );
    }

    // 6. Loopback fallback so `candidate_urls` is never empty even in offline test sandboxes.
    push_unique(
        99,
        CandidateUrlDetail {
            url: format!("http://127.0.0.1:{port}"),
            kind: "loopback".into(),
            label: "本机回环 (127.0.0.1)".into(),
            access_allowed: true,
        },
    );

    ranked.sort_by_key(|(prio, _)| *prio);
    ranked.into_iter().map(|(_, d)| d).collect()
}

fn select_default_base_url(candidate_details: &[CandidateUrlDetail], port: u16) -> String {
    candidate_details
        .iter()
        .find(|d| d.access_allowed && d.kind != "loopback")
        .or_else(|| candidate_details.iter().find(|d| d.access_allowed))
        .or_else(|| candidate_details.first())
        .map(|d| d.url.clone())
        .unwrap_or_else(|| format!("http://127.0.0.1:{port}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ScopedTokenConfig;

    fn test_cfg_and_gate() -> (StarfaneConfig, AccessGate) {
        let mut cfg = StarfaneConfig::default();
        cfg.web.bind = "0.0.0.0".into();
        cfg.web.port = 27418;
        cfg.web.auth_enabled = true;
        cfg.web.allow_easytier = true;
        cfg.web.scoped_tokens = vec![ScopedTokenConfig {
            label: "viewer".into(),
            token: "ro-viewer-tok".into(),
            token_env: String::new(),
            read_only: true,
        }];
        cfg.feishu.web_base_url = "http://10.144.144.2:27418".into();
        let gate = AccessGate::from_config(&cfg.web);
        (cfg, gate)
    }

    #[tokio::test]
    async fn create_redeem_single_use_ttl_clamp_and_ticket_cap() {
        let (cfg, gate) = test_cfg_and_gate();
        let svc = PairingService::new();

        // Clamp TTL below 30 -> 30, above 600 -> 600.
        let low = svc
            .create_ticket(
                PairCreateRequest {
                    base_url: None,
                    token_scope: None,
                    ttl_secs: Some(5),
                },
                &cfg,
                &gate,
                "admin-primary-tok",
                None,
                "http",
            )
            .await
            .unwrap();
        assert_eq!(low.ttl_secs, MIN_PAIR_TTL_SECS);
        assert_eq!(low.code.len(), 6);
        assert_eq!(low.formatted_code.len(), 7);
        assert_eq!(low.pair_secret.len(), 32);
        assert!(low.qr_svg.starts_with("<svg "));
        assert_eq!(low.base_url, "http://10.144.144.2:27418");
        assert!(low.viewer_available);

        // Redeem once using formatted `XXX-XXX` code -> succeeds and issues admin token.
        let ip: IpAddr = "10.144.144.8".parse().unwrap();
        let redeemed = svc
            .redeem_ticket(
                PairRedeemRequest {
                    code: Some(low.formatted_code.clone()),
                    secret: None,
                },
                ip,
            )
            .unwrap();
        assert_eq!(redeemed.token, "admin-primary-tok");
        assert_eq!(redeemed.scope, PairScope::Admin);
        assert!(redeemed.auth_enabled);

        // Second redeem with same code OR same QR secret is rejected with TicketGone.
        assert!(matches!(
            svc.redeem_ticket(
                PairRedeemRequest {
                    code: Some(low.code.clone()),
                    secret: None,
                },
                ip,
            ),
            Err(PairRedeemError::TicketGone(_))
        ));
        assert!(matches!(
            svc.redeem_ticket(
                PairRedeemRequest {
                    code: None,
                    secret: Some(low.pair_secret.clone()),
                },
                ip,
            ),
            Err(PairRedeemError::TicketGone(_))
        ));

        // Creating 10 active tickets keeps only the newest 8 active tickets.
        let mut created_codes = Vec::new();
        for _ in 0..10 {
            let t = svc
                .create_ticket(
                    PairCreateRequest {
                        ttl_secs: Some(9999),
                        ..PairCreateRequest::default()
                    },
                    &cfg,
                    &gate,
                    "admin-primary-tok",
                    None,
                    "http",
                )
                .await
                .unwrap();
            assert_eq!(t.ttl_secs, MAX_PAIR_TTL_SECS);
            created_codes.push(t.code);
        }
        // First 2 were evicted by the 8-active-ticket cap; 3rd is still active.
        let other_ip: IpAddr = "10.144.144.9".parse().unwrap();
        assert!(matches!(
            svc.redeem_ticket(
                PairRedeemRequest {
                    code: Some(created_codes[0].clone()),
                    secret: None,
                },
                other_ip,
            ),
            Err(PairRedeemError::InvalidCredentials(_))
        ));
        assert!(svc
            .redeem_ticket(
                PairRedeemRequest {
                    code: Some(created_codes[2].clone()),
                    secret: None,
                },
                other_ip,
            )
            .is_ok());
    }

    #[tokio::test]
    async fn brute_force_burns_ticket_after_5_wrong_codes_and_rate_limits_ip_on_6th() {
        let (cfg, gate) = test_cfg_and_gate();
        let svc = PairingService::new();
        let ticket = svc
            .create_ticket(
                PairCreateRequest::default(),
                &cfg,
                &gate,
                "admin-primary-tok",
                None,
                "http",
            )
            .await
            .unwrap();

        let attacker_ip: IpAddr = "10.144.144.50".parse().unwrap();
        let legitimate_ip: IpAddr = "10.144.144.51".parse().unwrap();
        let now = id::now_ms();

        // Generate 6 wrong codes guaranteed not equal to `ticket.code`.
        let mut wrong_codes = Vec::new();
        let mut cand = 100_000u32;
        while wrong_codes.len() < 6 {
            let s = format!("{cand:06}");
            if s != ticket.code {
                wrong_codes.push(s);
            }
            cand += 1;
        }

        // Attempts 1..=5 from attacker IP return InvalidCredentials; attempt 5 burns the ticket!
        for (i, wrong) in wrong_codes.iter().take(5).enumerate() {
            let err = svc
                .redeem_ticket_at(
                    PairRedeemRequest {
                        code: Some(wrong.clone()),
                        secret: None,
                    },
                    attacker_ip,
                    now + (i as u64) * 100,
                )
                .unwrap_err();
            assert!(matches!(err, PairRedeemError::InvalidCredentials(_)));
        }

        // Attempt 6 from attacker IP within 60s window hits HTTP 429 TooManyRequests!
        let err6 = svc
            .redeem_ticket_at(
                PairRedeemRequest {
                    code: Some(wrong_codes[5].clone()),
                    secret: None,
                },
                attacker_ip,
                now + 600,
            )
            .unwrap_err();
        assert!(matches!(err6, PairRedeemError::TooManyRequests { .. }));

        // Even from a clean unthrottled IP, the ticket is now Burned and cannot be redeemed!
        let burned_err = svc
            .redeem_ticket_at(
                PairRedeemRequest {
                    code: Some(ticket.code.clone()),
                    secret: None,
                },
                legitimate_ip,
                now + 700,
            )
            .unwrap_err();
        assert!(matches!(burned_err, PairRedeemError::TicketGone(_)));

        // After 60s window passes, attacker IP is unblocked again.
        let fresh = svc
            .create_ticket(
                PairCreateRequest {
                    token_scope: Some("viewer".into()),
                    ..PairCreateRequest::default()
                },
                &cfg,
                &gate,
                "admin-primary-tok",
                None,
                "http",
            )
            .await
            .unwrap();
        let ok_after_window = svc
            .redeem_ticket_at(
                PairRedeemRequest {
                    code: None,
                    secret: Some(fresh.pair_secret),
                },
                attacker_ip,
                now + IP_RATE_WINDOW_MS + 1_000,
            )
            .unwrap();
        assert_eq!(ok_after_window.scope, PairScope::Viewer);
        assert_eq!(ok_after_window.token, "ro-viewer-tok");
    }

    #[test]
    fn ifconfig_and_ip_addr_parsers_extract_overlay_and_lan_ipv4() {
        let macos_sample = "\
lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST> mtu 16384
\tinet 127.0.0.1 netmask 0xff000000
en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
\tinet 169.254.10.20 netmask 0xffff0000 broadcast 169.254.255.255
\tinet 192.168.31.88 netmask 0xffffff00 broadcast 192.168.31.255
utun4: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1500
\tinet 10.144.144.2 --> 10.144.144.2 netmask 0xffffff00
";
        let mac_res = parse_ifconfig_ipv4(macos_sample);
        assert_eq!(mac_res.len(), 2);
        assert_eq!(mac_res[0].iface, "en0");
        assert_eq!(mac_res[0].ip, Ipv4Addr::new(192, 168, 31, 88));
        assert_eq!(mac_res[1].iface, "utun4");
        assert_eq!(mac_res[1].ip, Ipv4Addr::new(10, 144, 144, 2));

        let linux_sample = "\
1: lo    inet 127.0.0.1/8 scope host lo
2: eth0    inet 192.168.1.42/24 brd 192.168.1.255 scope global eth0
3: tailscale0    inet 100.101.20.30/32 scope global tailscale0
";
        let lin_res = parse_linux_ip_addr_ipv4(linux_sample);
        assert_eq!(lin_res.len(), 2);
        assert_eq!(lin_res[0].iface, "eth0");
        assert_eq!(lin_res[0].ip, Ipv4Addr::new(192, 168, 1, 42));
        assert_eq!(lin_res[1].iface, "tailscale0");
        assert_eq!(lin_res[1].ip, Ipv4Addr::new(100, 101, 20, 30));
    }

    #[test]
    fn default_base_url_prefers_allowed_non_loopback_candidate() {
        let candidates = vec![
            CandidateUrlDetail {
                url: "http://192.168.1.20:7878".into(),
                kind: "lan".into(),
                label: "LAN (en0)".into(),
                access_allowed: false,
            },
            CandidateUrlDetail {
                url: "http://127.0.0.1:7878".into(),
                kind: "loopback".into(),
                label: "本机回环".into(),
                access_allowed: true,
            },
            CandidateUrlDetail {
                url: "http://100.74.71.91:7878".into(),
                kind: "tailscale".into(),
                label: "Tailscale".into(),
                access_allowed: true,
            },
        ];
        assert_eq!(
            select_default_base_url(&candidates, 7878),
            "http://100.74.71.91:7878"
        );
    }
}
