//! Shared async HTTP/1.1 + HTTPS (rustls) Keep-Alive client pool.
//!
//! Replaces per-request `/usr/bin/curl` process spawns in IM adapters (`discord`, `slack`,
//! `notify`) and HTTPS `peer_client` RPC calls with persistent Keep-Alive connections,
//! `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY` support, chunked & `gzip` decoding, `Retry-After`
//! extraction, and bounded in-memory redirect downloads.

use rustls::pki_types::ServerName;
use std::collections::HashMap;
use std::io::{self, Read};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

const MAX_IDLE_PER_KEY: usize = 4;
const MAX_TOTAL_IDLE: usize = 64;
const IDLE_TTL: Duration = Duration::from_secs(55);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_HEADER_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

static SHARED_HTTP_CLIENT: LazyLock<SharedHttpClient> = LazyLock::new(SharedHttpClient::new);

pub(crate) fn shared_http_client() -> &'static SharedHttpClient {
    &SHARED_HTTP_CLIENT
}

#[derive(Debug, Clone)]
pub(crate) struct HttpClientResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub retry_after_secs: Option<u64>,
    pub location: Option<String>,
}

impl HttpClientResponse {
    pub fn body_lossy(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

#[derive(Debug, Clone)]
pub(crate) enum HttpClientError {
    BadInput(String),
    TlsHandshake(String),
    Transport(String),
    TooLarge(String),
}

impl HttpClientError {
    pub fn is_tls_cert_error(&self) -> bool {
        matches!(self, HttpClientError::TlsHandshake(_))
    }

    pub fn message(&self) -> &str {
        match self {
            HttpClientError::BadInput(s)
            | HttpClientError::TlsHandshake(s)
            | HttpClientError::Transport(s)
            | HttpClientError::TooLarge(s) => s.as_str(),
        }
    }
}

impl std::fmt::Display for HttpClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PoolKey {
    is_https: bool,
    host: String,
    port: u16,
    proxy: Option<(String, u16)>,
}

enum HttpStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl HttpStream {
    fn is_likely_alive(&self) -> bool {
        let mut probe = [0u8; 1];
        let res = match self {
            HttpStream::Plain(s) => s.try_read(&mut probe),
            HttpStream::Tls(s) => s.get_ref().0.try_read(&mut probe),
        };
        matches!(res, Err(ref e) if e.kind() == io::ErrorKind::WouldBlock)
    }
}

impl AsyncRead for HttpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            HttpStream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            HttpStream::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for HttpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            HttpStream::Plain(s) => Pin::new(s).poll_write(cx, data),
            HttpStream::Tls(s) => Pin::new(s).poll_write(cx, data),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            HttpStream::Plain(s) => Pin::new(s).poll_flush(cx),
            HttpStream::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            HttpStream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            HttpStream::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

struct PooledConn {
    stream: HttpStream,
    last_used: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedHttpUrl {
    is_https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

impl ParsedHttpUrl {
    fn default_host_header(&self) -> String {
        let is_default_port =
            (self.is_https && self.port == 443) || (!self.is_https && self.port == 80);
        let formatted_host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if is_default_port {
            formatted_host
        } else {
            format!("{formatted_host}:{}", self.port)
        }
    }

    fn origin_key(&self) -> (bool, String, u16) {
        (self.is_https, self.host.to_ascii_lowercase(), self.port)
    }
}

pub(crate) struct SharedHttpClient {
    tls: TlsConnector,
    idle: Mutex<HashMap<PoolKey, Vec<PooledConn>>>,
}

impl SharedHttpClient {
    pub fn new() -> Self {
        crate::im::ensure_rustls_provider();
        let root_store =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let mut cfg = rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Self {
            tls: TlsConnector::from(Arc::new(cfg)),
            idle: Mutex::new(HashMap::new()),
        }
    }

    fn take_idle(&self, key: &PoolKey) -> Option<HttpStream> {
        let now = Instant::now();
        let mut guard = self.idle.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|_, list| {
            list.retain(|c| now.saturating_duration_since(c.last_used) < IDLE_TTL);
            !list.is_empty()
        });
        let list = guard.get_mut(key)?;
        while let Some(conn) = list.pop() {
            if conn.stream.is_likely_alive() {
                return Some(conn.stream);
            }
        }
        None
    }

    fn put_idle(&self, key: PoolKey, stream: HttpStream) {
        let now = Instant::now();
        let mut guard = self.idle.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|_, list| {
            list.retain(|c| now.saturating_duration_since(c.last_used) < IDLE_TTL);
            !list.is_empty()
        });
        let total: usize = guard.values().map(Vec::len).sum();
        if total >= MAX_TOTAL_IDLE {
            // Drop one arbitrary bucket's oldest socket to bound total FDs cleanly.
            if let Some((_, list)) = guard.iter_mut().find(|(_, l)| !l.is_empty()) {
                list.remove(0);
            }
        }
        let list = guard.entry(key).or_default();
        if list.len() >= MAX_IDLE_PER_KEY {
            list.remove(0);
        }
        list.push(PooledConn {
            stream,
            last_used: now,
        });
    }

    async fn connect_fresh(&self, key: &PoolKey) -> Result<HttpStream, HttpClientError> {
        let mut tcp = if let Some((ref proxy_host, proxy_port)) = key.proxy {
            let mut s = tokio::time::timeout(
                CONNECT_TIMEOUT,
                TcpStream::connect((proxy_host.as_str(), proxy_port)),
            )
            .await
            .map_err(|_| {
                HttpClientError::Transport(format!(
                    "proxy connect timed out ({proxy_host}:{proxy_port})"
                ))
            })?
            .map_err(|e| {
                HttpClientError::Transport(format!(
                    "proxy TCP connect ({proxy_host}:{proxy_port}): {e}"
                ))
            })?;
            let _ = s.set_nodelay(true);
            if key.is_https {
                let target_host = if key.host.contains(':') {
                    format!("[{}]", key.host)
                } else {
                    key.host.clone()
                };
                let req = format!(
                    "CONNECT {target_host}:{} HTTP/1.1\r\nHost: {target_host}:{}\r\nProxy-Connection: keep-alive\r\n\r\n",
                    key.port, key.port
                );
                s.write_all(req.as_bytes())
                    .await
                    .map_err(|e| HttpClientError::Transport(format!("proxy CONNECT write: {e}")))?;
                let mut buf = Vec::with_capacity(512);
                let mut byte = [0u8; 1];
                tokio::time::timeout(CONNECT_TIMEOUT, async {
                    while buf.len() < 8192 {
                        let n = s.read(&mut byte).await.map_err(|e| {
                            HttpClientError::Transport(format!("proxy CONNECT read: {e}"))
                        })?;
                        if n == 0 {
                            return Err(HttpClientError::Transport(
                                "proxy closed before CONNECT response".into(),
                            ));
                        }
                        buf.push(byte[0]);
                        if buf.ends_with(b"\r\n\r\n") {
                            return Ok(());
                        }
                    }
                    Err(HttpClientError::Transport(
                        "proxy CONNECT header exceeded 8 KiB".into(),
                    ))
                })
                .await
                .map_err(|_| {
                    HttpClientError::Transport("proxy CONNECT handshake timed out".into())
                })??;
                let head = String::from_utf8_lossy(&buf);
                let status_ok = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|c| c.parse::<u16>().ok())
                    .is_some_and(|c| (200..300).contains(&c));
                if !status_ok {
                    return Err(HttpClientError::Transport(format!(
                        "proxy CONNECT rejected: {}",
                        head.lines().next().unwrap_or("")
                    )));
                }
            }
            s
        } else {
            let s = tokio::time::timeout(
                CONNECT_TIMEOUT,
                TcpStream::connect((key.host.as_str(), key.port)),
            )
            .await
            .map_err(|_| {
                HttpClientError::Transport(format!(
                    "TCP connect timed out ({}:{})",
                    key.host, key.port
                ))
            })?
            .map_err(|e| {
                HttpClientError::Transport(format!("TCP connect ({}:{}): {e}", key.host, key.port))
            })?;
            let _ = s.set_nodelay(true);
            s
        };

        let _ = &mut tcp;
        if !key.is_https {
            return Ok(HttpStream::Plain(tcp));
        }

        let server_name = ServerName::try_from(key.host.clone()).map_err(|_| {
            HttpClientError::BadInput(format!("invalid TLS DNS/IP host {:?}", key.host))
        })?;
        let tls_stream = tokio::time::timeout(CONNECT_TIMEOUT, self.tls.connect(server_name, tcp))
            .await
            .map_err(|_| {
                HttpClientError::Transport(format!(
                    "TLS handshake timed out ({}:{})",
                    key.host, key.port
                ))
            })?
            .map_err(|e| {
                HttpClientError::TlsHandshake(format!(
                    "TLS handshake ({}:{}): {e}",
                    key.host, key.port
                ))
            })?;
        Ok(HttpStream::Tls(Box::new(tls_stream)))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn request_bytes(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
        timeout: Duration,
        max_body_bytes: usize,
        accept_gzip: bool,
    ) -> Result<HttpClientResponse, HttpClientError> {
        let clean_method = method.trim();
        if clean_method.is_empty()
            || !clean_method
                .chars()
                .all(|c| c.is_ascii_uppercase() && !c.is_whitespace())
        {
            return Err(HttpClientError::BadInput(format!(
                "invalid HTTP method {method:?}"
            )));
        }
        let parsed = parse_http_url(url)?;
        for (k, v) in headers {
            if k.trim().is_empty()
                || k.contains([':', '\r', '\n', '\0'])
                || v.contains(['\r', '\n', '\0'])
            {
                return Err(HttpClientError::BadInput(format!(
                    "invalid HTTP header {k:?}"
                )));
            }
        }

        let proxy = crate::im::resolve_http_proxy_for_url(url);
        let key = PoolKey {
            is_https: parsed.is_https,
            host: parsed.host.clone(),
            port: parsed.port,
            proxy: proxy.clone(),
        };

        let req_bytes = build_http_request_bytes(
            clean_method,
            &parsed,
            proxy.is_some() && !parsed.is_https,
            headers,
            body,
            accept_gzip,
        );

        let fut = async {
            let mut from_pool = false;
            let mut stream = if let Some(s) = self.take_idle(&key) {
                from_pool = true;
                s
            } else {
                self.connect_fresh(&key).await?
            };

            match send_and_read_once(
                &mut stream,
                &req_bytes,
                clean_method == "HEAD",
                max_body_bytes,
            )
            .await
            {
                Ok((resp, reusable)) => {
                    if reusable {
                        self.put_idle(key, stream);
                    }
                    Ok(resp)
                }
                Err(ReadAttemptErr::StaleBeforeHeaders(msg)) if from_pool => {
                    let mut fresh = self.connect_fresh(&key).await?;
                    match send_and_read_once(
                        &mut fresh,
                        &req_bytes,
                        clean_method == "HEAD",
                        max_body_bytes,
                    )
                    .await
                    {
                        Ok((resp, reusable)) => {
                            if reusable {
                                self.put_idle(key, fresh);
                            }
                            Ok(resp)
                        }
                        Err(e) => Err(HttpClientError::Transport(format!(
                            "after stale retry ({msg}): {}",
                            e.into_msg()
                        ))),
                    }
                }
                Err(ReadAttemptErr::TooLarge(msg)) => Err(HttpClientError::TooLarge(msg)),
                Err(e) => Err(HttpClientError::Transport(e.into_msg())),
            }
        };

        tokio::time::timeout(timeout, fut).await.map_err(|_| {
            HttpClientError::Transport(format!(
                "HTTP request timed out after {}s",
                timeout.as_secs()
            ))
        })?
    }

    pub(crate) async fn download_bytes(
        &self,
        url: &str,
        auth_bearer: Option<&str>,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<Vec<u8>, HttpClientError> {
        if max_bytes == 0 {
            return Err(HttpClientError::BadInput(
                "max_bytes must be positive".into(),
            ));
        }
        if let Some(sec) = auth_bearer {
            if sec.contains(['\r', '\n', '\0']) {
                return Err(HttpClientError::BadInput(
                    "invalid control char in attachment auth token".into(),
                ));
            }
        }

        let started = Instant::now();
        let mut cur_url = url.to_string();
        let initial_origin = parse_http_url(&cur_url)?.origin_key();

        for hop in 0..=MAX_REDIRECTS {
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return Err(HttpClientError::Transport("download timed out".into()));
            }
            let remaining = timeout - elapsed;
            let cur_parsed = parse_http_url(&cur_url)?;
            let mut headers = Vec::new();
            if cur_parsed.origin_key() == initial_origin {
                if let Some(sec) = auth_bearer.map(str::trim).filter(|s| !s.is_empty()) {
                    headers.push(("Authorization".into(), format!("Bearer {sec}")));
                }
            }

            let resp = self
                .request_bytes("GET", &cur_url, &headers, None, remaining, max_bytes, false)
                .await?;

            if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_REDIRECTS {
                    return Err(HttpClientError::Transport(
                        "too many attachment redirects".into(),
                    ));
                }
                let loc = resp.location.as_deref().ok_or_else(|| {
                    HttpClientError::Transport(format!(
                        "redirect {} missing Location header",
                        resp.status
                    ))
                })?;
                cur_url = resolve_redirect_url(&cur_parsed, loc)?;
                continue;
            }
            if !(200..300).contains(&resp.status) {
                return Err(HttpClientError::Transport(format!(
                    "attachment download returned HTTP {}",
                    resp.status
                )));
            }
            if resp.body.is_empty() {
                return Err(HttpClientError::Transport(
                    "downloaded attachment is empty".into(),
                ));
            }
            if resp.body.len() > max_bytes {
                return Err(HttpClientError::TooLarge(format!(
                    "downloaded attachment too large ({} bytes, max {max_bytes})",
                    resp.body.len()
                )));
            }
            return Ok(resp.body);
        }

        Err(HttpClientError::Transport(
            "too many attachment redirects".into(),
        ))
    }
}

fn parse_http_url(raw: &str) -> Result<ParsedHttpUrl, HttpClientError> {
    if raw.contains(['\r', '\n', '\0']) {
        return Err(HttpClientError::BadInput(
            "invalid control char in URL".into(),
        ));
    }
    let (is_https, default_port, rest) = if let Some(r) = raw.strip_prefix("https://") {
        (true, 443u16, r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        (false, 80u16, r)
    } else {
        return Err(HttpClientError::BadInput(format!(
            "unsupported HTTP URL scheme: {raw}"
        )));
    };
    let (authority, tail) = match rest.find(['/', '?']) {
        Some(idx) => {
            let (a, b) = rest.split_at(idx);
            let pq = if b.starts_with('?') {
                format!("/{b}")
            } else {
                b.to_string()
            };
            (a, pq)
        }
        None => (rest, "/".to_string()),
    };
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    let (host, port) = if host_port.starts_with('[') {
        let Some(end) = host_port.find(']') else {
            return Err(HttpClientError::BadInput(format!(
                "malformed IPv6 host in URL: {raw}"
            )));
        };
        let h = &host_port[1..end];
        let p = host_port[end + 1..]
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(default_port);
        (h.to_string(), p)
    } else if let Some((h, p_str)) = host_port.rsplit_once(':') {
        let p = p_str
            .parse::<u16>()
            .map_err(|_| HttpClientError::BadInput(format!("invalid port in URL: {raw}")))?;
        (h.to_string(), p)
    } else {
        (host_port.to_string(), default_port)
    };
    if host.is_empty() {
        return Err(HttpClientError::BadInput(format!(
            "empty host in URL: {raw}"
        )));
    }
    Ok(ParsedHttpUrl {
        is_https,
        host,
        port,
        path_and_query: tail,
    })
}

fn resolve_redirect_url(base: &ParsedHttpUrl, location: &str) -> Result<String, HttpClientError> {
    let loc = location.trim();
    if loc.contains(['\r', '\n', '\0']) {
        return Err(HttpClientError::BadInput(
            "invalid control char in redirect Location".into(),
        ));
    }
    if loc.starts_with("https://") || loc.starts_with("http://") {
        return Ok(loc.to_string());
    }
    let scheme = if base.is_https { "https" } else { "http" };
    let host_hdr = base.default_host_header();
    if loc.starts_with("//") {
        return Ok(format!("{scheme}:{loc}"));
    }
    if loc.starts_with('/') {
        return Ok(format!("{scheme}://{host_hdr}{loc}"));
    }
    if loc.starts_with('?') {
        let base_path = base.path_and_query.split('?').next().unwrap_or("/");
        return Ok(format!("{scheme}://{host_hdr}{base_path}{loc}"));
    }
    let base_path = base.path_and_query.split('?').next().unwrap_or("/");
    let dir = match base_path.rfind('/') {
        Some(idx) => &base_path[..=idx],
        None => "/",
    };
    Ok(format!("{scheme}://{host_hdr}{dir}{loc}"))
}

fn build_http_request_bytes(
    method: &str,
    url: &ParsedHttpUrl,
    absolute_uri: bool,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    accept_gzip: bool,
) -> Vec<u8> {
    let mut has_host = false;
    let mut has_connection = false;
    let mut has_user_agent = false;
    let mut has_accept_encoding = false;
    let mut has_content_type = false;

    for (k, _) in headers {
        if k.eq_ignore_ascii_case("host") {
            has_host = true;
        } else if k.eq_ignore_ascii_case("connection") {
            has_connection = true;
        } else if k.eq_ignore_ascii_case("user-agent") {
            has_user_agent = true;
        } else if k.eq_ignore_ascii_case("accept-encoding") {
            has_accept_encoding = true;
        } else if k.eq_ignore_ascii_case("content-type") {
            has_content_type = true;
        }
    }

    let default_host = url.default_host_header();
    let target = if absolute_uri {
        format!("http://{default_host}{}", url.path_and_query)
    } else {
        url.path_and_query.clone()
    };

    let body_bytes = body.unwrap_or(&[]);
    let mut out = Vec::with_capacity(256 + body_bytes.len());
    out.extend_from_slice(format!("{method} {target} HTTP/1.1\r\n").as_bytes());
    if !has_host {
        out.extend_from_slice(format!("Host: {default_host}\r\n").as_bytes());
    }
    if !has_connection {
        out.extend_from_slice(b"Connection: keep-alive\r\n");
    }
    if !has_user_agent {
        out.extend_from_slice(b"User-Agent: starfane\r\n");
    }
    if !has_accept_encoding {
        if accept_gzip {
            out.extend_from_slice(b"Accept-Encoding: gzip, identity\r\n");
        } else {
            out.extend_from_slice(b"Accept-Encoding: identity\r\n");
        }
    }
    if body.is_some() && !has_content_type {
        out.extend_from_slice(b"Content-Type: application/json; charset=utf-8\r\n");
    }
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") {
            continue;
        }
        out.extend_from_slice(format!("{}: {}\r\n", k.trim(), v.trim()).as_bytes());
    }
    if body.is_some() {
        out.extend_from_slice(format!("Content-Length: {}\r\n", body_bytes.len()).as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    if !body_bytes.is_empty() {
        out.extend_from_slice(body_bytes);
    }
    out
}

enum ReadAttemptErr {
    StaleBeforeHeaders(String),
    TooLarge(String),
    Other(String),
}

impl ReadAttemptErr {
    fn into_msg(self) -> String {
        match self {
            ReadAttemptErr::StaleBeforeHeaders(s)
            | ReadAttemptErr::TooLarge(s)
            | ReadAttemptErr::Other(s) => s,
        }
    }
}

async fn send_and_read_once(
    stream: &mut HttpStream,
    req_bytes: &[u8],
    is_head: bool,
    max_body_bytes: usize,
) -> Result<(HttpClientResponse, bool), ReadAttemptErr> {
    if let Err(e) = stream.write_all(req_bytes).await {
        return Err(ReadAttemptErr::StaleBeforeHeaders(format!("write: {e}")));
    }
    if let Err(e) = stream.flush().await {
        return Err(ReadAttemptErr::StaleBeforeHeaders(format!("flush: {e}")));
    }

    let mut hdr_buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = hdr_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = match stream.read(&mut tmp).await {
            Ok(n) => n,
            Err(e) => {
                if hdr_buf.is_empty() {
                    return Err(ReadAttemptErr::StaleBeforeHeaders(format!("read: {e}")));
                }
                return Err(ReadAttemptErr::Other(format!("read response header: {e}")));
            }
        };
        if n == 0 {
            if hdr_buf.is_empty() {
                return Err(ReadAttemptErr::StaleBeforeHeaders("peer EOF".into()));
            }
            return Err(ReadAttemptErr::Other(
                "unexpected EOF in response headers".into(),
            ));
        }
        if hdr_buf.len() + n > MAX_HEADER_BYTES {
            return Err(ReadAttemptErr::Other(
                "HTTP response header exceeded 64 KiB".into(),
            ));
        }
        hdr_buf.extend_from_slice(&tmp[..n]);
    };

    let head_str = String::from_utf8_lossy(&hdr_buf[..header_end]);
    let leftover = hdr_buf[header_end..].to_vec();
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            ReadAttemptErr::Other(format!("unparseable HTTP status line: {status_line:?}"))
        })?;

    let mut conn_close = status_line.starts_with("HTTP/1.0");
    let mut chunked = false;
    let mut content_length: Option<usize> = None;
    let mut is_gzip = false;
    let mut retry_after_secs: Option<u64> = None;
    let mut location: Option<String> = None;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let n = name.trim();
        let v = val.trim();
        if n.eq_ignore_ascii_case("connection") && v.to_ascii_lowercase().contains("close") {
            conn_close = true;
        } else if n.eq_ignore_ascii_case("transfer-encoding")
            && v.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        } else if n.eq_ignore_ascii_case("content-length") {
            if let Ok(cl) = v.parse::<usize>() {
                content_length = Some(cl);
            }
        } else if n.eq_ignore_ascii_case("content-encoding")
            && v.to_ascii_lowercase().contains("gzip")
        {
            is_gzip = true;
        } else if n.eq_ignore_ascii_case("retry-after") {
            if let Ok(sec) = v.parse::<u64>() {
                retry_after_secs = Some(sec);
            } else if let Ok(fsec) = v.parse::<f64>() {
                if fsec.is_finite() && fsec > 0.0 {
                    retry_after_secs = Some(fsec.ceil() as u64);
                }
            }
        } else if n.eq_ignore_ascii_case("location") && !v.is_empty() {
            location = Some(v.to_string());
        }
    }

    let empty_body = is_head || (100..200).contains(&status) || status == 204 || status == 304;
    let (raw_body, can_reuse) = if empty_body {
        (Vec::new(), !conn_close && leftover.is_empty())
    } else if chunked {
        let body = read_chunked_body(stream, leftover, max_body_bytes).await?;
        (body, !conn_close)
    } else if let Some(cl) = content_length {
        if cl > max_body_bytes {
            return Err(ReadAttemptErr::TooLarge(format!(
                "response Content-Length {cl} exceeds cap {max_body_bytes}"
            )));
        }
        let body = read_exact_body(stream, leftover, cl).await?;
        (body, !conn_close)
    } else {
        let body = read_eof_body(stream, leftover, max_body_bytes).await?;
        (body, false)
    };

    let body = if is_gzip && !raw_body.is_empty() {
        decompress_gzip_bounded(&raw_body, max_body_bytes)?
    } else {
        raw_body
    };

    Ok((
        HttpClientResponse {
            status,
            body,
            retry_after_secs,
            location,
        },
        can_reuse,
    ))
}

async fn read_exact_body(
    stream: &mut HttpStream,
    mut buf: Vec<u8>,
    cl: usize,
) -> Result<Vec<u8>, ReadAttemptErr> {
    if buf.len() >= cl {
        buf.truncate(cl);
        return Ok(buf);
    }
    let already = buf.len();
    buf.resize(cl, 0);
    stream
        .read_exact(&mut buf[already..])
        .await
        .map_err(|e| ReadAttemptErr::Other(format!("read HTTP body ({cl}B): {e}")))?;
    Ok(buf)
}

async fn read_eof_body(
    stream: &mut HttpStream,
    mut buf: Vec<u8>,
    max_body_bytes: usize,
) -> Result<Vec<u8>, ReadAttemptErr> {
    if buf.len() > max_body_bytes {
        return Err(ReadAttemptErr::TooLarge(format!(
            "HTTP response body exceeded cap {max_body_bytes}"
        )));
    }
    let mut chunk = [0u8; 8192];
    loop {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| ReadAttemptErr::Other(format!("read HTTP EOF body: {e}")))?;
        if n == 0 {
            return Ok(buf);
        }
        if buf.len() + n > max_body_bytes {
            return Err(ReadAttemptErr::TooLarge(format!(
                "HTTP response body exceeded cap {max_body_bytes}"
            )));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

async fn read_chunked_body(
    stream: &mut HttpStream,
    mut raw: Vec<u8>,
    max_body_bytes: usize,
) -> Result<Vec<u8>, ReadAttemptErr> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut tmp = [0u8; 8192];

    loop {
        // Ensure we have the `<hex-size>[;ext]\r\n` line in `raw[cursor..]`.
        let line_end = loop {
            if let Some(rel) = raw[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + rel;
            }
            if raw.len() - cursor > 16 * 1024 {
                return Err(ReadAttemptErr::Other("HTTP chunk header too long".into()));
            }
            if cursor > 0 {
                raw.drain(..cursor);
                cursor = 0;
            }
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| ReadAttemptErr::Other(format!("read chunk header: {e}")))?;
            if n == 0 {
                return Err(ReadAttemptErr::Other(
                    "unexpected EOF reading chunked header".into(),
                ));
            }
            raw.extend_from_slice(&tmp[..n]);
        };

        let size_line = String::from_utf8_lossy(&raw[cursor..line_end]);
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| ReadAttemptErr::Other(format!("invalid chunk size {hex_part:?}")))?;
        cursor = line_end + 2;

        if chunk_len == 0 {
            // Drain trailer lines ending at empty `\r\n`.
            loop {
                if raw[cursor..].starts_with(b"\r\n") {
                    break;
                }
                if let Some(rel) = raw[cursor..].windows(4).position(|w| w == b"\r\n\r\n") {
                    let _ = rel;
                    break;
                }
                if cursor > 0 {
                    raw.drain(..cursor);
                    cursor = 0;
                }
                let n = stream
                    .read(&mut tmp)
                    .await
                    .map_err(|e| ReadAttemptErr::Other(format!("read chunk trailer: {e}")))?;
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&tmp[..n]);
            }
            return Ok(out);
        }

        if out.len().saturating_add(chunk_len) > max_body_bytes {
            return Err(ReadAttemptErr::TooLarge(format!(
                "chunked HTTP response exceeded cap {max_body_bytes}"
            )));
        }

        let need = chunk_len + 2; // payload + trailing CRLF
        while raw.len() - cursor < need {
            if cursor > 0 {
                raw.drain(..cursor);
                cursor = 0;
            }
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| ReadAttemptErr::Other(format!("read chunk data: {e}")))?;
            if n == 0 {
                return Err(ReadAttemptErr::Other(
                    "unexpected EOF inside HTTP chunk payload".into(),
                ));
            }
            raw.extend_from_slice(&tmp[..n]);
        }
        out.extend_from_slice(&raw[cursor..cursor + chunk_len]);
        cursor += chunk_len;
        if raw[cursor..cursor + 2] != *b"\r\n" {
            return Err(ReadAttemptErr::Other(
                "missing CRLF after HTTP chunk payload".into(),
            ));
        }
        cursor += 2;
    }
}

fn decompress_gzip_bounded(raw: &[u8], max_body_bytes: usize) -> Result<Vec<u8>, ReadAttemptErr> {
    let mut decoder = flate2::read::GzDecoder::new(raw);
    let mut out = Vec::new();
    let cap_plus_one = (max_body_bytes as u64).saturating_add(1);
    decoder
        .by_ref()
        .take(cap_plus_one)
        .read_to_end(&mut out)
        .map_err(|e| ReadAttemptErr::Other(format!("gzip decode HTTP body: {e}")))?;
    if out.len() > max_body_bytes {
        return Err(ReadAttemptErr::TooLarge(format!(
            "gzip HTTP response exceeded cap {max_body_bytes}"
        )));
    }
    Ok(out)
}

pub(crate) fn default_max_body_bytes() -> usize {
    DEFAULT_MAX_BODY_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn keepalive_reuses_socket_and_parses_chunked_gzip_and_retry_after() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, Ordering::Relaxed);

            let mut buf = [0u8; 4096];
            // Request 1: chunked + Retry-After
            let n1 = sock.read(&mut buf).await.unwrap();
            assert!(String::from_utf8_lossy(&buf[..n1]).starts_with("POST /one "));
            let resp1 = concat!(
                "HTTP/1.1 429 Too Many Requests\r\n",
                "Retry-After: 3\r\n",
                "Transfer-Encoding: chunked\r\n\r\n",
                "7\r\n{\"ok\":1\r\n",
                "1\r\n}\r\n",
                "0\r\n\r\n"
            );
            sock.write_all(resp1.as_bytes()).await.unwrap();

            // Request 2 on the SAME kept-alive TCP socket: gzip Content-Length
            let n2 = sock.read(&mut buf).await.unwrap();
            assert!(String::from_utf8_lossy(&buf[..n2]).starts_with("GET /two "));
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            io::Write::write_all(&mut gz, b"{\"hello\":\"world\"}").unwrap();
            let gz_body = gz.finish().unwrap();
            let hdr2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
                gz_body.len()
            );
            sock.write_all(hdr2.as_bytes()).await.unwrap();
            sock.write_all(&gz_body).await.unwrap();
        });

        let client = SharedHttpClient::new();
        let r1 = client
            .request_bytes(
                "POST",
                &format!("http://127.0.0.1:{}/one", addr.port()),
                &[],
                Some(b"{}"),
                Duration::from_secs(5),
                default_max_body_bytes(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(r1.status, 429);
        assert_eq!(r1.retry_after_secs, Some(3));
        assert_eq!(r1.body_lossy(), "{\"ok\":1}");

        let r2 = client
            .request_bytes(
                "GET",
                &format!("http://127.0.0.1:{}/two", addr.port()),
                &[],
                None,
                Duration::from_secs(5),
                default_max_body_bytes(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(r2.status, 200);
        assert_eq!(r2.body_lossy(), "{\"hello\":\"world\"}");
        assert_eq!(accepts.load(Ordering::Relaxed), 1);

        srv.await.unwrap();
    }

    #[tokio::test]
    async fn download_bytes_follows_redirect_and_enforces_max_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /redir ") {
                    let r = "HTTP/1.1 302 Found\r\nLocation: /blob\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
                    sock.write_all(r.as_bytes()).await.unwrap();
                } else if req.starts_with("GET /blob ") {
                    let r =
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 5\r\n\r\nhello";
                    sock.write_all(r.as_bytes()).await.unwrap();
                } else {
                    let r = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 20\r\n\r\n01234567890123456789";
                    sock.write_all(r.as_bytes()).await.unwrap();
                }
            }
        });

        let client = SharedHttpClient::new();
        let base = format!("http://127.0.0.1:{}", addr.port());
        let ok_bytes = client
            .download_bytes(
                &format!("{base}/redir"),
                Some("tok"),
                16,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(ok_bytes, b"hello");

        let too_big = client
            .download_bytes(&format!("{base}/big"), None, 10, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(matches!(too_big, HttpClientError::TooLarge(_)));

        srv.await.unwrap();
    }
}
