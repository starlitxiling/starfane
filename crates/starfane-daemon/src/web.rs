//! Embedded Web console: static assets + REST + SSE (contracts §7.2).
//!
//! Security: binds 127.0.0.1 by default; every `/api/*` call except
//! `/api/health` and `/api/pair/redeem` needs the per-start token (cookie
//! `starfane_token`, header `X-Starfane-Token` or `Authorization: Bearer`).
//! Host is checked against loopback/allowed names (DNS rebinding) and POST
//! Origin must be same-origin.

#[cfg(test)]
use crate::access::ct_eq;
use crate::access::{AccessGate, TokenAccess};
use crate::core::Core;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::Router;
use flate2::{write::GzEncoder, Compression};
use futures_util::stream;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use starfane_proto::*;
use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::io::{SeekFrom, Write};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::{broadcast, mpsc};

const INDEX_HTML: &[u8] = include_bytes!("../embedded/web/index.html");
const APP_JS: &[u8] = include_bytes!("../embedded/web/app.js");
const APP_CSS: &[u8] = include_bytes!("../embedded/web/app.css");
const LOGO_SVG: &[u8] = include_bytes!("../embedded/logo.svg");

const EMBEDDED_ASSETS: &[(&str, &[u8], &str)] = &[
    ("index.html", INDEX_HTML, "text/html; charset=utf-8"),
    (
        "theme-init.js",
        include_bytes!("../embedded/web/theme-init.js"),
        "text/javascript; charset=utf-8",
    ),
    ("app.js", APP_JS, "text/javascript; charset=utf-8"),
    ("app.css", APP_CSS, "text/css; charset=utf-8"),
    (
        "md-preview.css",
        include_bytes!("../embedded/web/md-preview.css"),
        "text/css; charset=utf-8",
    ),
    ("logo.svg", LOGO_SVG, "image/svg+xml"),
    (
        "manifest.webmanifest",
        include_bytes!("../embedded/web/manifest.webmanifest"),
        "application/manifest+json",
    ),
    (
        "js/constants.js",
        include_bytes!("../embedded/web/js/constants.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/i18n.js",
        include_bytes!("../embedded/web/js/i18n.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/store.js",
        include_bytes!("../embedded/web/js/store.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/dom.js",
        include_bytes!("../embedded/web/js/dom.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/math.js",
        include_bytes!("../embedded/web/js/math.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/markdown.js",
        include_bytes!("../embedded/web/js/markdown.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/md_preview.js",
        include_bytes!("../embedded/web/js/md_preview.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "vendor/katex/katex.min.js",
        include_bytes!("../embedded/web/vendor/katex/katex.min.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "vendor/katex/katex.min.css",
        include_bytes!("../embedded/web/vendor/katex/katex.min.css"),
        "text/css; charset=utf-8",
    ),
    (
        "vendor/katex/fonts/KaTeX_AMS-Regular.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_AMS-Regular.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Caligraphic-Bold.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Caligraphic-Bold.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Caligraphic-Regular.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Caligraphic-Regular.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Fraktur-Bold.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Fraktur-Bold.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Fraktur-Regular.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Fraktur-Regular.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Main-Bold.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Main-Bold.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Main-BoldItalic.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Main-BoldItalic.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Main-Italic.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Main-Italic.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Main-Regular.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Main-Regular.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Math-BoldItalic.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Math-BoldItalic.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Math-Italic.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Math-Italic.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_SansSerif-Bold.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_SansSerif-Bold.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_SansSerif-Italic.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_SansSerif-Italic.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_SansSerif-Regular.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_SansSerif-Regular.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Script-Regular.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Script-Regular.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Size1-Regular.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Size1-Regular.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Size2-Regular.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Size2-Regular.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Size3-Regular.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Size3-Regular.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Size4-Regular.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Size4-Regular.woff2"),
        "font/woff2",
    ),
    (
        "vendor/katex/fonts/KaTeX_Typewriter-Regular.woff2",
        include_bytes!("../embedded/web/vendor/katex/fonts/KaTeX_Typewriter-Regular.woff2"),
        "font/woff2",
    ),
    (
        "js/file_links.js",
        include_bytes!("../embedded/web/js/file_links.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/terminal.js",
        include_bytes!("../embedded/web/js/terminal.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/linked_docs.js",
        include_bytes!("../embedded/web/js/linked_docs.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/api.js",
        include_bytes!("../embedded/web/js/api.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/topbar.js",
        include_bytes!("../embedded/web/js/topbar.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/composer.js",
        include_bytes!("../embedded/web/js/composer.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/session_search.js",
        include_bytes!("../embedded/web/js/session_search.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/file_suggest.js",
        include_bytes!("../embedded/web/js/file_suggest.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/workspace.js",
        include_bytes!("../embedded/web/js/workspace.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/views.js",
        include_bytes!("../embedded/web/js/views.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/memory.js",
        include_bytes!("../embedded/web/js/memory.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/skills.js",
        include_bytes!("../embedded/web/js/skills.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/net_overlay.js",
        include_bytes!("../embedded/web/js/net_overlay.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/agent_upgrade.js",
        include_bytes!("../embedded/web/js/agent_upgrade.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/overlays.js",
        include_bytes!("../embedded/web/js/overlays.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/git_diff.js",
        include_bytes!("../embedded/web/js/git_diff.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/pairing.js",
        include_bytes!("../embedded/web/js/pairing.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/ports_popover.js",
        include_bytes!("../embedded/web/js/ports_popover.js"),
        "text/javascript; charset=utf-8",
    ),
    (
        "js/rollover.js",
        include_bytes!("../embedded/web/js/rollover.js"),
        "text/javascript; charset=utf-8",
    ),
];
const COOKIE: &str = "starfane_token";

pub async fn serve(core: Core) -> Result<(), String> {
    let bind = core.config().web.bind.trim();
    let port = core.config().web.port;
    let addr = if let Ok(ip) = bind.parse::<IpAddr>() {
        SocketAddr::new(ip, port).to_string()
    } else if bind.contains(':') && !bind.starts_with('[') {
        format!("[{bind}]:{port}")
    } else {
        format!("{bind}:{port}")
    };
    let mut attempts = 0u32;
    let listener = loop {
        match tokio::net::TcpListener::bind(&addr).await {
            Ok(l) => break l,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && attempts < 25 => {
                attempts += 1;
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            }
            Err(e) => return Err(format!("bind {addr}: {e}")),
        }
    };
    log::info!(
        "web console on http://{addr}/ (lang={}, auth_enabled={}, allow_easytier={}, easytier_cidrs={:?}, allow_tailscale={})",
        core.config().web.effective_lang(),
        core.config().web.auth_enabled,
        core.config().web.allow_easytier,
        core.config().web.easytier_cidrs,
        core.config().web.allow_tailscale
    );
    serve_with_listener(core, listener).await
}

pub async fn serve_with_listener(
    core: Core,
    listener: tokio::net::TcpListener,
) -> Result<(), String> {
    let mut shutdown_rx = core.subscribe_shutdown();
    axum::serve(
        listener,
        router(core).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        crate::core::wait_shutdown(&mut shutdown_rx).await;
    })
    .await
    .map_err(|e| format!("serve: {e}"))
}

pub fn router(core: Core) -> Router {
    let api = Router::new()
        .route("/api/state", get(state))
        .route("/api/usage", get(usage_summary))
        .route("/api/quota", get(quota_snapshot))
        .route("/api/quota/refresh", post(quota_refresh))
        .route("/api/quota/reset-credit", post(quota_reset_credit))
        .route("/api/models", get(models))
        .route("/api/slash-commands", get(slash_commands))
        .route("/api/codex/threads", get(codex_threads))
        .route("/api/codex/threads/resume", post(resume_codex_thread))
        .route("/api/doctor/codex", get(codex_doctor))
        .route("/api/events", get(events))
        .route("/api/sessions", get(sessions))
        .route("/api/sessions/search", get(search_sessions))
        .route("/api/tmux/sessions", get(tmux_sessions))
        .route("/api/tmux/backup", post(tmux_backup))
        .route("/api/tmux/restore", post(tmux_restore))
        .route("/api/tmux/backups", get(tmux_backups))
        .route("/api/tmux/backups/status", get(tmux_backups_status))
        .route("/api/sessions/spawn", post(spawn_session))
        .route("/api/sessions/batch", post(batch_sessions))
        .route("/api/discovery/policy", post(update_discovery_policy))
        .route("/api/sessions/{id}/focus", post(focus))
        .route("/api/sessions/{id}/suspend", post(suspend_session))
        .route(
            "/api/sessions/{id}/compact-db",
            post(compact_agy_session_db),
        )
        .route("/api/disk-alerts/{id}/dismiss", post(dismiss_disk_alert))
        .route("/api/sessions/{id}/resume", post(resume_session))
        .route("/api/sessions/{id}/close", post(close_session))
        .route("/api/sessions/{id}/key", post(send_session_key))
        .route("/api/sessions/{id}/ack", post(ack_session))
        .route(
            "/api/sessions/{id}/recovery/continue",
            post(recovery_continue_session),
        )
        .route(
            "/api/sessions/{id}/recovery/cancel",
            post(recovery_cancel_session),
        )
        .route("/api/sessions/{id}/seen", post(mark_session_seen))
        .route(
            "/api/attention/feishu-unread/dismiss-all",
            post(dismiss_all_feishu_unread),
        )
        .route("/api/sessions/{id}/transcript", get(session_transcript))
        .route("/api/sessions/{id}/metrics", get(session_metrics))
        .route("/api/sessions/{id}/git-diff", get(session_git_diff))
        .route("/api/sessions/{id}/checkpoints", get(session_checkpoints))
        .route("/api/sessions/{id}/rewind", post(rewind_session))
        .route("/api/sessions/{id}/model", post(switch_session_model))
        .route(
            "/api/sessions/{id}/rollover/prepare",
            post(prepare_session_rollover),
        )
        .route(
            "/api/sessions/{id}/rollover/refine",
            post(refine_session_rollover),
        )
        .route(
            "/api/sessions/{id}/rollover",
            post(execute_session_rollover),
        )
        .route("/api/sessions/{id}/ports", get(session_ports))
        .route("/api/sessions/{id}/files", get(session_files))
        .route("/api/sessions/{id}/file-read", get(session_file_read))
        .route("/api/panes/{pane_id}/preview", get(pane_preview))
        .route("/api/panes/{pane_id}/resize", post(pane_resize))
        .route("/api/pipelines/parse", post(parse))
        .route("/api/pipelines", get(list_pipelines).post(create_pipeline))
        .route("/api/pipelines/{id}", get(get_pipeline))
        .route("/api/pipelines/{id}/confirm", post(confirm_pipeline))
        .route("/api/pipelines/{id}/action", post(pipeline_action))
        .route("/api/debug", post(create_debug))
        .route("/api/debug/{id}/{verb}", post(debug_verb))
        .route("/api/handoffs", get(list_handoffs).post(create_handoff))
        .route("/api/peer/handoffs/deliver", post(peer_handoff_deliver))
        .route("/api/artifacts/{id}", get(get_artifact))
        .route("/api/reviews", get(list_reviews))
        .route("/api/reviews/precision", get(precision))
        .route("/api/reviews/{id}", get(get_review))
        .route("/api/reviews/{id}/findings/{fid}/feedback", post(feedback))
        .route("/api/reviews/{id}/findings/{fid}/verdict", post(verdict))
        .route("/api/dispatch", post(dispatch))
        .route(
            "/api/uploads/image",
            post(upload_image).layer(DefaultBodyLimit::max(
                crate::core::uploads::MAX_UPLOAD_BODY_BYTES,
            )),
        )
        .route("/api/uploads/{id}", get(get_upload))
        .route("/api/files/options", get(file_options))
        .route("/api/files/open", post(file_open))
        .route("/api/files/view", get(file_view))
        .route("/api/memories", get(list_memories).post(create_memory))
        .route("/api/memories/sync", post(sync_memories))
        .route("/api/memories/export", get(export_memories))
        .route("/api/memories/import/scan", post(scan_memory_import))
        .route("/api/memories/import/apply", post(apply_memory_import))
        .route("/api/memories/pull-remote", post(pull_remote_memories))
        .route("/api/memories/export-block", post(export_memory_block))
        .route(
            "/api/memories/{id}",
            patch(update_memory).delete(delete_memory),
        )
        .route("/api/skills/inventory", get(skills_inventory))
        .route("/api/skills/diff", post(diff_skill))
        .route("/api/skills/sync", post(sync_skill))
        .route(
            "/api/skills/policy",
            get(get_skills_policy).put(put_skills_policy),
        )
        .route("/api/feishu/test", post(feishu_test))
        .route("/api/feishu/mute", post(feishu_mute))
        .route("/api/hosts", get(list_hosts).post(add_host))
        .route("/api/hosts/configs", get(list_host_configs))
        .route("/api/hosts/ssh-candidates", get(list_ssh_candidates))
        .route("/api/hosts/preflight", post(preflight_host))
        .route("/api/hosts/{id}", patch(update_host).delete(delete_host))
        .route("/api/network/probe", get(network_probe))
        .route("/api/hosts/{id}/rename", post(rename_host))
        .route("/api/hosts/{id}/probe", post(probe_host))
        .route("/api/hosts/{id}/pause", post(pause_host_retry))
        .route("/api/agents/versions", get(agent_versions))
        .route("/api/agents/upgrade", post(start_agent_upgrade))
        .route("/api/agents/upgrades", get(list_agent_upgrades))
        .route("/api/agents/upgrades/{id}", get(get_agent_upgrade))
        .route("/api/notifiers", get(list_notifiers))
        .route("/api/notifiers/mute", post(notifiers_mute))
        .route("/api/notifiers/{id}/test", post(test_notifier))
        .route("/api/notifiers/{id}/bind", post(bind_notifier_session))
        .route("/api/sync", get(list_syncs).post(create_sync))
        .route("/api/sync/{id}/pause", post(pause_sync))
        .route("/api/sync/{id}/resume", post(resume_sync))
        .route("/api/sync/{id}/flush", post(flush_sync))
        .route("/api/sync/{id}", delete(delete_sync))
        .route(
            "/api/sessions/{id}/migrate/preflight",
            post(migrate_session_preflight),
        )
        .route("/api/sessions/{id}/migrate", post(migrate_session))
        .route("/api/migrations", get(list_migrations))
        .route("/api/migrations/{job_id}", get(get_migration_job))
        .route("/api/pair/create", post(pair_create))
        .route(
            "/mcp",
            post(mcp_http_post)
                .get(mcp_http_get)
                .delete(mcp_http_delete),
        )
        .layer(middleware::from_fn_with_state(core.clone(), auth));
    Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/assets/{*path}", get(asset))
        .route("/auth", get(auth_route))
        .route("/api/health", get(health))
        .route("/api/pair/redeem", post(pair_redeem))
        .merge(api)
        .fallback(not_found)
        .layer(middleware::from_fn(gzip_middleware))
        .layer(middleware::from_fn_with_state(core.clone(), peer_ip_gate))
        .with_state(core)
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|item| {
            let mut parts = item.trim().split(';');
            let Some(alg) = parts.next().map(str::trim) else {
                return false;
            };
            if !alg.eq_ignore_ascii_case("gzip") {
                return false;
            }
            for param in parts {
                if let Some(qval) = param
                    .trim()
                    .strip_prefix("q=")
                    .or_else(|| param.trim().strip_prefix("Q="))
                {
                    if let Ok(q) = qval.trim().parse::<f32>() {
                        if q <= 0.0 {
                            return false;
                        }
                    }
                }
            }
            true
        })
}

fn is_compressible_content_type(ct: &str) -> bool {
    let base = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if base == "text/event-stream" || base.is_empty() {
        return false;
    }
    if base.starts_with("image/") {
        return base == "image/svg+xml";
    }
    if base.starts_with("video/") || base.starts_with("audio/") || base.starts_with("font/") {
        return false;
    }
    !matches!(
        base.as_str(),
        "application/pdf"
            | "application/zip"
            | "application/gzip"
            | "application/x-gzip"
            | "application/octet-stream"
    )
}

fn compress_gzip(bytes: &[u8], level: Compression) -> Option<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::with_capacity(bytes.len() / 3), level);
    enc.write_all(bytes).ok()?;
    let out = enc.finish().ok()?;
    (out.len() < bytes.len()).then_some(out)
}

#[derive(Clone, Copy)]
struct SkipGzip;

async fn gzip_middleware(req: Request, next: Next) -> Response {
    let is_sse_path = req.uri().path() == "/api/events";
    let want_gzip = !is_sse_path && accepts_gzip(req.headers());
    let resp = next.run(req).await;
    if !want_gzip || resp.extensions().get::<SkipGzip>().is_some() {
        return resp;
    }
    let status = resp.status();
    if !status.is_success()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
        || status == StatusCode::PARTIAL_CONTENT
        || resp.headers().contains_key(header::CONTENT_ENCODING)
    {
        return resp;
    }
    let ct_ok = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(is_compressible_content_type);
    if !ct_ok {
        return resp;
    }
    const MAX_GZIP_BODY_BYTES: usize = 32 * 1024 * 1024;
    if resp
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        .is_some_and(|n| !(1024..=MAX_GZIP_BODY_BYTES).contains(&n))
    {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let Ok(raw) = axum::body::to_bytes(body, MAX_GZIP_BODY_BYTES).await else {
        return Response::from_parts(parts, Body::empty());
    };
    if raw.len() < 1024 {
        return Response::from_parts(parts, Body::from(raw));
    }
    let Some(gz) = compress_gzip(&raw, Compression::new(5)) else {
        return Response::from_parts(parts, Body::from(raw));
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    parts
        .headers
        .append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    Response::from_parts(parts, Body::from(gz))
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

fn json_response(status: StatusCode, body: serde_json::Value) -> Response {
    let mut resp = (status, body.to_string()).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn respond(r: Result<serde_json::Value, ApiError>) -> Response {
    match r {
        Ok(data) => json_response(
            StatusCode::OK,
            serde_json::json!({"ok": true, "data": data}),
        ),
        Err(e) => {
            let status = StatusCode::from_u16(e.code.http_status())
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            json_response(status, serde_json::json!({"ok": false, "error": e}))
        }
    }
}

fn parse_body<T: DeserializeOwned>(body: &Bytes) -> Result<T, ApiError> {
    let src: &[u8] = if body.iter().all(|b| b.is_ascii_whitespace()) {
        b"{}"
    } else {
        body
    };
    serde_json::from_slice(src)
        .map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))
}

async fn not_found() -> Response {
    respond(Err(ApiError::not_found("no such route")))
}

// ---------------------------------------------------------------------------
// Auth & precompiled AccessGate middleware
// ---------------------------------------------------------------------------

#[cfg(test)]
fn cookie_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| k.trim() == COOKIE)
        .map(|(_, v)| v.trim().to_string())
}

fn cookie_access(headers: &HeaderMap, core: &Core) -> Option<TokenAccess> {
    let primary = core.web_token().as_bytes();
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .filter(|(k, _)| k.trim() == COOKIE)
        .find_map(|(_, v)| {
            core.access_gate()
                .authorize_token(v.trim().as_bytes(), primary)
        })
}

fn header_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-starfane-token")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(|s| s.trim().to_string())
        })
}

/// True when peer `ip` is permitted by loopback, `allowed_cidrs`, or enabled presets (`easytier`/`tailscale`).
pub fn is_allowed_peer_ip(ip: IpAddr, web: &crate::config::WebConfig) -> bool {
    AccessGate::from_config(web).is_allowed_peer_ip(ip)
}

/// Global unconditional peer-IP gate applied to every route (loopback is always allowed;
/// non-loopback peers must match `AccessGate`).
async fn peer_ip_gate(State(core): State<Core>, req: Request, next: Next) -> Response {
    if let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
        if !core.access_gate().is_allowed_peer_ip(addr.ip()) {
            log::warn!("web: rejected peer IP {}", addr.ip());
            return forbidden("peer IP not allowed");
        }
    }
    next.run(req).await
}

pub fn is_allowed_host(core: &Core, host: &str) -> bool {
    core.access_gate().is_allowed_host(host)
}

fn host_ok(core: &Core, headers: &HeaderMap) -> bool {
    headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| is_allowed_host(core, h))
}

fn origin_ok(core: &Core, headers: &HeaderMap) -> bool {
    match headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()) {
        None => true,
        Some(o) => o
            .strip_prefix("http://")
            .or_else(|| o.strip_prefix("https://"))
            .is_some_and(|host| is_allowed_host(core, host)),
    }
}

fn forbidden(msg: &str) -> Response {
    json_response(
        StatusCode::FORBIDDEN,
        serde_json::json!({"ok": false, "error": {"code": "forbidden", "message": msg}}),
    )
}

fn session_cookie(token: &str) -> HeaderValue {
    pairing_cookie(token).unwrap_or_else(|| HeaderValue::from_static(""))
}

async fn auth(State(core): State<Core>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    if !host_ok(&core, headers) {
        return forbidden("host not allowed");
    }
    if req.method() != Method::GET && !origin_ok(&core, headers) {
        return forbidden("cross-origin request rejected");
    }
    if !core.config().web.auth_enabled {
        return next.run(req).await;
    }
    let primary = core.web_token().as_bytes();
    let cookie_acc = cookie_access(headers, &core);
    let hdr_tok = header_token(headers);
    let header_acc = hdr_tok
        .as_deref()
        .and_then(|t| core.access_gate().authorize_token(t.as_bytes(), primary));

    let Some(access) = header_acc.or(cookie_acc) else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({"ok": false, "error": {"code": "unauthorized",
                "message": "missing or invalid token; open the URL printed by `starfane web`"}}),
        );
    };
    if access == TokenAccess::ReadOnly && req.method() != Method::GET {
        return forbidden("read-only token cannot perform write operations");
    }
    let mut resp = next.run(req).await;
    // EventSource cannot send headers: hand out or upgrade the cookie whenever header auth
    // succeeds and differs from any existing cookie scope (e.g. ReadOnly viewer -> Admin).
    if header_acc.is_some() && cookie_acc != header_acc {
        if let Some(tok) = hdr_tok {
            resp.headers_mut()
                .append(header::SET_COOKIE, session_cookie(&tok));
        }
    }
    resp
}

// ---------------------------------------------------------------------------
// Static assets (zero-copy `Bytes::from_static` + FNV-1a ETag `304`)
// ---------------------------------------------------------------------------

#[inline]
fn fnv1a_update(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x0100_0000_01b3);
    }
}

fn fnv1a_etag(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_update(&mut h, bytes);
    format!("\"{h:016x}-{}\"", bytes.len())
}

/// Stable 16-char FNV-1a 64-bit lowercase hex digest over all compiled-in `EMBEDDED_ASSETS`,
/// exposed via `GET /api/health` and `GET /api/state` so open browser tabs detect daemon UI updates automatically.
pub(crate) fn embedded_ui_hash() -> &'static str {
    static UI_HASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    UI_HASH
        .get_or_init(|| {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for (name, bytes, _) in EMBEDDED_ASSETS {
                fnv1a_update(&mut h, name.as_bytes());
                fnv1a_update(&mut h, &[0u8]);
                fnv1a_update(&mut h, &(bytes.len() as u64).to_le_bytes());
                fnv1a_update(&mut h, bytes);
            }
            format!("{h:016x}")
        })
        .as_str()
}

fn static_response_cached(
    req_headers: &HeaderMap,
    bytes: Bytes,
    pre_gzip: Option<Bytes>,
    etag: String,
    ctype: &'static str,
) -> Response {
    let csp = HeaderValue::from_static(
        "default-src 'self'; img-src 'self' data:; font-src 'self' data:; style-src 'self' 'unsafe-inline'; connect-src 'self'",
    );
    if req_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|inm| {
            inm.split(',')
                .any(|part| part.trim().trim_start_matches("W/") == etag)
        })
    {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::NOT_MODIFIED;
        if let Ok(ev) = HeaderValue::from_str(&etag) {
            resp.headers_mut().insert(header::ETAG, ev);
        }
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        resp.headers_mut()
            .append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        resp.headers_mut().insert("content-security-policy", csp);
        return resp;
    }

    let send_gzip = pre_gzip.is_some() && accepts_gzip(req_headers);
    let body_bytes = match (send_gzip, pre_gzip) {
        (true, Some(gz)) => gz,
        _ => bytes,
    };
    let mut resp = Response::new(Body::from(body_bytes));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(ev) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(header::ETAG, ev);
    }
    if send_gzip {
        resp.headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    resp.headers_mut()
        .append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    resp.headers_mut().insert("content-security-policy", csp);
    resp
}

#[cfg(test)]
fn static_response(req_headers: &HeaderMap, bytes: Bytes, ctype: &'static str) -> Response {
    let etag = fnv1a_etag(&bytes);
    static_response_cached(req_headers, bytes, None, etag, ctype)
}

struct CachedEmbeddedAsset {
    raw: &'static [u8],
    gzip: Option<Bytes>,
    etag: String,
    ctype: &'static str,
}

fn embedded_asset_cache() -> &'static HashMap<&'static str, CachedEmbeddedAsset> {
    static CACHE: OnceLock<HashMap<&'static str, CachedEmbeddedAsset>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut map = HashMap::with_capacity(EMBEDDED_ASSETS.len());
        for &(name, bytes, ctype) in EMBEDDED_ASSETS {
            let etag = fnv1a_etag(bytes);
            let gzip = if bytes.len() >= 512 && is_compressible_content_type(ctype) {
                compress_gzip(bytes, Compression::new(6)).map(Bytes::from)
            } else {
                None
            };
            map.insert(
                name,
                CachedEmbeddedAsset {
                    raw: bytes,
                    gzip,
                    etag,
                    ctype,
                },
            );
        }
        map
    })
}

fn disk_asset_etag(path: &std::path::Path, bytes: &[u8], mtime_ns: u128, len: u64) -> String {
    type DiskEtagCache = Mutex<HashMap<std::path::PathBuf, (u128, u64, String)>>;
    static DISK_ETAGS: OnceLock<DiskEtagCache> = OnceLock::new();
    let cache = DISK_ETAGS.get_or_init(|| Mutex::new(HashMap::new()));
    if mtime_ns > 0 {
        if let Ok(guard) = cache.lock() {
            if let Some((cm, cl, tag)) = guard.get(path) {
                if *cm == mtime_ns && *cl == len {
                    return tag.clone();
                }
            }
        }
    }
    let tag = fnv1a_etag(bytes);
    if mtime_ns > 0 {
        if let Ok(mut guard) = cache.lock() {
            if guard.len() >= 256 {
                guard.clear();
            }
            guard.insert(path.to_path_buf(), (mtime_ns, len, tag.clone()));
        }
    }
    tag
}

struct LoadedAsset {
    bytes: Bytes,
    gzip: Option<Bytes>,
    etag: String,
    ctype: &'static str,
}

fn safe_relative_asset_path(name: &str) -> Option<&str> {
    let clean = name.trim_start_matches('/');
    if clean.is_empty()
        || clean.contains('\\')
        || clean.contains('\0')
        || clean
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    Some(clean)
}

const MAX_USER_FONT_BYTES: usize = 16 * 1024 * 1024;

fn user_term_font_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .map(|home| home.join(".config").join("starfane").join("fonts"))
}

async fn has_user_term_font_in_dir(font_dir: &std::path::Path) -> bool {
    for f in ["terminal.woff2", "terminal.ttf"] {
        if tokio::fs::metadata(font_dir.join(f))
            .await
            .is_ok_and(|m| m.is_file() && m.len() > 0 && m.len() <= MAX_USER_FONT_BYTES as u64)
        {
            return true;
        }
    }
    false
}

pub(crate) async fn has_user_term_font() -> bool {
    const CACHE_TTL: Duration = Duration::from_secs(30);
    static FONT_CACHE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();
    let cache = FONT_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((at, val)) = *guard {
            if at.elapsed() < CACHE_TTL {
                return val;
            }
        }
    }
    let val = match user_term_font_dir() {
        Some(font_dir) => has_user_term_font_in_dir(&font_dir).await,
        None => false,
    };
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), val));
    }
    val
}

async fn load_user_term_font_from_dir(font_dir: &std::path::Path) -> Option<(Bytes, &'static str)> {
    for (file, mime) in [
        ("terminal.woff2", "font/woff2"),
        ("terminal.ttf", "font/ttf"),
    ] {
        let path = font_dir.join(file);
        let Ok(meta) = tokio::fs::metadata(&path).await else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_USER_FONT_BYTES as u64 {
            continue;
        }
        if let Ok(bytes) = tokio::fs::read(&path).await {
            if !bytes.is_empty() && bytes.len() <= MAX_USER_FONT_BYTES {
                return Some((Bytes::from(bytes), mime));
            }
        }
    }
    None
}

async fn load_user_term_font() -> Option<(Bytes, &'static str)> {
    let font_dir = user_term_font_dir()?;
    load_user_term_font_from_dir(&font_dir).await
}

async fn load_asset(core: &Core, name: &str) -> Option<LoadedAsset> {
    let clean = safe_relative_asset_path(name)?;
    if clean == "user-term-font.woff2" {
        let (bytes, ctype) = load_user_term_font().await?;
        let etag = fnv1a_etag(&bytes);
        return Some(LoadedAsset {
            bytes,
            gzip: None,
            etag,
            ctype,
        });
    }
    let ctype = if clean.ends_with(".js") || clean.ends_with(".mjs") {
        "text/javascript; charset=utf-8"
    } else if clean.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if clean.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if clean.ends_with(".svg") {
        "image/svg+xml"
    } else if clean.ends_with(".woff2") {
        "font/woff2"
    } else if clean.ends_with(".webmanifest") {
        "application/manifest+json"
    } else {
        "application/octet-stream"
    };
    if let Some(dir) = core.web_dir() {
        let path = dir.join(clean);
        return match tokio::fs::read(&path).await {
            Ok(b) => {
                let mtime_ns = tokio::fs::metadata(&path)
                    .await
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let len = b.len() as u64;
                let etag = disk_asset_etag(&path, &b, mtime_ns, len);
                Some(LoadedAsset {
                    bytes: Bytes::from(b),
                    gzip: None,
                    etag,
                    ctype,
                })
            }
            Err(_) => (clean == "logo.svg").then(|| LoadedAsset {
                bytes: Bytes::from_static(LOGO_SVG),
                gzip: None,
                etag: fnv1a_etag(LOGO_SVG),
                ctype: "image/svg+xml",
            }),
        };
    }
    embedded_asset_cache().get(clean).map(|entry| LoadedAsset {
        bytes: Bytes::from_static(entry.raw),
        gzip: entry.gzip.clone(),
        etag: entry.etag.clone(),
        ctype: entry.ctype,
    })
}

fn localize_index_html(raw: Bytes, is_en: bool) -> Bytes {
    if !is_en {
        return raw;
    }
    let html = String::from_utf8_lossy(&raw)
        .replace(
            "<html lang=\"zh-CN\" data-lang=\"zh\">",
            "<html lang=\"en\" data-lang=\"en\">",
        )
        .replace(
            "<title>starfane · 控制面</title>",
            "<title>starfane · Control Plane</title>",
        )
        .replace(
            "starfane 控制台需要启用 JavaScript。",
            "JavaScript is required to run the starfane console.",
        );
    Bytes::from(html)
}

async fn index(State(core): State<Core>, headers: HeaderMap) -> Response {
    if !host_ok(&core, &headers) {
        return forbidden("host not allowed");
    }
    match load_asset(&core, "index.html").await {
        Some(a) => {
            let is_en = core.config().web.is_en();
            let (bytes, gzip, etag) = if is_en {
                let localized = localize_index_html(a.bytes, true);
                let etag = fnv1a_etag(&localized);
                (localized, None, etag)
            } else {
                (a.bytes, a.gzip, a.etag)
            };
            static_response_cached(&headers, bytes, gzip, etag, a.ctype)
        }
        None => respond(Err(ApiError::not_found("index.html"))),
    }
}

async fn asset(State(core): State<Core>, headers: HeaderMap, Path(file): Path<String>) -> Response {
    if !host_ok(&core, &headers) {
        return forbidden("host not allowed");
    }
    match load_asset(&core, &file).await {
        Some(a) => static_response_cached(&headers, a.bytes, a.gzip, a.etag, a.ctype),
        None => respond(Err(ApiError::not_found(format!("asset {file}")))),
    }
}

async fn auth_route(
    State(core): State<Core>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !host_ok(&core, &headers) {
        return forbidden("host not allowed");
    }
    let primary = core.web_token().as_bytes();
    let authorized = q.get("token").filter(|t| {
        core.access_gate()
            .authorize_token(t.as_bytes(), primary)
            .is_some()
    });
    let Some(tok) = authorized else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({"ok": false, "error": {"code": "unauthorized", "message": "bad token"}}),
        );
    };
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::FOUND;
    resp.headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static("/"));
    resp.headers_mut()
        .insert(header::SET_COOKIE, session_cookie(tok));
    resp
}

// ---------------------------------------------------------------------------
// API handlers
// ---------------------------------------------------------------------------

async fn health(State(core): State<Core>, headers: HeaderMap) -> Response {
    if !host_ok(&core, &headers) {
        return forbidden("host not allowed");
    }
    respond(Ok(serde_json::json!({
        "ok": true,
        "version": VERSION,
        "uptime_ms": id::now_ms().saturating_sub(core.started_ms()),
        "auth_enabled": core.config().web.auth_enabled,
        "lang": core.config().web.effective_lang(),
        "ui_hash": embedded_ui_hash(),
    })))
}

const JSON_GZIP_THRESHOLD_BYTES: usize = 16 * 1024;

fn fnv1a_weak_etag(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_update(&mut h, bytes);
    format!("W/\"{h:016x}\"")
}

/// Computes a weak FNV-1a ETag over `/api/state` JSON bytes while ignoring the volatile
/// `"uptime_ms":<digits>` field value so unchanged state snapshots can return `304 Not Modified`.
fn fnv1a_weak_etag_ignoring_uptime_ms(bytes: &[u8]) -> String {
    const KEY: &[u8] = b"\"uptime_ms\"";
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let Some(rel) = bytes[cursor..].windows(KEY.len()).position(|w| w == KEY) else {
            fnv1a_update(&mut h, &bytes[cursor..]);
            break;
        };
        let key_start = cursor + rel;
        let escaped = key_start > 0 && bytes[key_start - 1] == b'\\';
        if !escaped {
            let mut j = key_start + KEY.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let digits_start = j;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > digits_start {
                    let mut k = j;
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k == bytes.len() || matches!(bytes[k], b',' | b'}') {
                        fnv1a_update(&mut h, &bytes[cursor..digits_start]);
                        cursor = j;
                        continue;
                    }
                }
            }
        }
        let next = key_start + KEY.len();
        fnv1a_update(&mut h, &bytes[cursor..next]);
        cursor = next;
    }
    format!("W/\"{h:016x}\"")
}

fn json_bytes_etag_response_with_etag(
    req_headers: &HeaderMap,
    bytes: Bytes,
    etag: String,
) -> Response {
    if etag_matches_header(req_headers, &etag) {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::NOT_MODIFIED;
        if let Ok(ev) = HeaderValue::from_str(&etag) {
            resp.headers_mut().insert(header::ETAG, ev);
        }
        resp.headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return resp;
    }

    let compressed = (bytes.len() >= JSON_GZIP_THRESHOLD_BYTES && accepts_gzip(req_headers))
        .then(|| compress_gzip(&bytes, Compression::fast()))
        .flatten();
    let (body_bytes, is_gzip) = match compressed {
        Some(gz) => (Bytes::from(gz), true),
        None => (bytes, false),
    };
    let mut resp = (StatusCode::OK, body_bytes).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(ev) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(header::ETAG, ev);
    }
    resp.headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if is_gzip {
        resp.headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    resp
}

fn json_bytes_etag_response(req_headers: &HeaderMap, bytes: Bytes) -> Response {
    let etag = fnv1a_weak_etag(&bytes);
    json_bytes_etag_response_with_etag(req_headers, bytes, etag)
}

fn respond_with_etag(req_headers: &HeaderMap, r: Result<serde_json::Value, ApiError>) -> Response {
    match r {
        Ok(data) => match serde_json::to_vec(&serde_json::json!({"ok": true, "data": data})) {
            Ok(vec) => json_bytes_etag_response(req_headers, Bytes::from(vec)),
            Err(e) => respond(Err(ApiError::internal(e.to_string()))),
        },
        Err(e) => respond(Err(e)),
    }
}

async fn state(
    State(core): State<Core>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let include_recent_turns = flag(&q, "include_recent_turns");
    match core.state_json_response_bytes(include_recent_turns).await {
        Ok(bytes) => {
            let etag = fnv1a_weak_etag_ignoring_uptime_ms(&bytes);
            json_bytes_etag_response_with_etag(&headers, Bytes::from(bytes), etag)
        }
        Err(e) => respond(Err(e)),
    }
}

async fn usage_summary(
    State(core): State<Core>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let days = q
        .get("days")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(30)
        .clamp(1, 90);
    respond(
        serde_json::to_value(core.usage_summary(days).await)
            .map_err(|e| ApiError::internal(e.to_string())),
    )
}

async fn models(State(core): State<Core>, Query(q): Query<HashMap<String, String>>) -> Response {
    let force_refresh = flag(&q, "refresh");
    let r = core
        .model_catalog_for_host_with_refresh(q.get("host").map(String::as_str), force_refresh)
        .await
        .and_then(|c| serde_json::to_value(c).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

async fn slash_commands(
    State(core): State<Core>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let r = async {
        let agent = match q.get("agent").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            Some(raw) => match AgentKind::parse(raw) {
                Some(a) => Some(a),
                None if core.config().find_custom_agent(raw).is_some() => None,
                None => return Err(ApiError::bad_request(format!("unknown agent {raw:?}"))),
            },
            None => None,
        };
        let cat = core
            .slash_commands_for_host(agent, q.get("host").map(String::as_str))
            .await?;
        serde_json::to_value(cat).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

fn parse_quota_agent(raw: &str) -> Result<AgentKind, ApiError> {
    let trimmed = raw.trim();
    match AgentKind::parse(trimmed) {
        Some(a @ (AgentKind::Agy | AgentKind::Claude | AgentKind::Codex | AgentKind::Dsh)) => Ok(a),
        _ => Err(ApiError::bad_request(format!(
            "unsupported quota agent {trimmed:?} (expected agy, claude, codex, or dsh)"
        ))),
    }
}

async fn quota_snapshot(
    State(core): State<Core>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let r = async {
        let host = q
            .get("host")
            .or_else(|| q.get("host_id"))
            .map(String::as_str)
            .unwrap_or("local");
        let agent = match q.get("agent").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            Some(raw) => Some(parse_quota_agent(raw)?),
            None => None,
        };
        let snap = core.quota_cached(host, agent)?;
        serde_json::to_value(snap).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

#[derive(Deserialize, Default)]
struct QuotaRefreshBody {
    #[serde(default)]
    host_id: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    agent: Option<String>,
}

async fn quota_refresh(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: QuotaRefreshBody = parse_body(&body)?;
        let host = b
            .host_id
            .as_deref()
            .or(b.host.as_deref())
            .unwrap_or("local");
        let agent = match b.agent.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(parse_quota_agent(raw)?),
            None => None,
        };
        let snap = core.refresh_quota(host, agent).await?;
        serde_json::to_value(snap).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

#[derive(Deserialize, Default)]
struct QuotaResetCreditBody {
    #[serde(default)]
    host_id: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    credit_id: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

async fn quota_reset_credit(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: QuotaResetCreditBody = parse_body(&body)?;
        let host = b
            .host_id
            .as_deref()
            .or(b.host.as_deref())
            .unwrap_or("local");
        let agent = match b.agent.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => parse_quota_agent(raw)?,
            None => starfane_proto::AgentKind::Codex,
        };
        let res = core
            .consume_quota_reset_credit(host, agent, b.credit_id, b.idempotency_key)
            .await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

fn flag(q: &HashMap<String, String>, key: &str) -> bool {
    q.get(key)
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"))
}

async fn sessions(
    State(core): State<Core>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let include_recent_turns = flag(&q, "include_recent_turns");
    let mut list = core.list_sessions(
        q.get("project")
            .map(String::as_str)
            .filter(|s| !s.is_empty()),
        q.get("host_id")
            .or_else(|| q.get("host"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(HostId::new)
            .as_ref(),
        flag(&q, "subagents"),
        flag(&q, "ended") || flag(&q, "include_ended"),
    );
    if !include_recent_turns {
        for s in &mut list {
            if let Some(ref m) = s.metrics {
                s.metrics = Some(m.summary_projection());
            }
        }
    }
    respond_with_etag(
        &headers,
        serde_json::to_value(list).map_err(|e| ApiError::internal(e.to_string())),
    )
}

fn enforce_peer_hop_guard(
    core: &Core,
    headers: &HeaderMap,
    sid: &SessionId,
) -> Result<(), ApiError> {
    if headers.get("x-starfane-peer-hop").is_some() {
        if let Some(sess) = core.session(sid) {
            if sess.effective_host_id() != LOCAL_HOST_ID {
                return Err(ApiError::new(
                    ErrorCode::Conflict,
                    format!(
                        "peer-hop loop guard: session {sid} is hosted on {:?}, not local",
                        sess.effective_host_id()
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn parse_opt_usize_ge(
    q: &HashMap<String, String>,
    key: &str,
    min_val: usize,
) -> Result<Option<usize>, ApiError> {
    let Some(raw) = q.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let val = raw
        .parse::<usize>()
        .map_err(|_| ApiError::bad_request(format!("invalid {key}: {raw:?}")))?;
    if val < min_val {
        return Err(ApiError::bad_request(format!(
            "{key} must be >= {min_val}, got {val}"
        )));
    }
    Ok(Some(val))
}

async fn focus(State(core): State<Core>, Path(id): Path<String>) -> Response {
    respond(core.focus_session(&SessionId(id)).await)
}

#[derive(Default, Deserialize)]
struct SuspendBody {
    #[serde(default)]
    allow_fresh: bool,
}

async fn suspend_session(
    State(core): State<Core>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let r = async {
        let b: SuspendBody = parse_body(&body)?;
        core.suspend_session(&SessionId(id), b.allow_fresh).await
    };
    respond(r.await)
}

async fn compact_agy_session_db(State(core): State<Core>, Path(id): Path<String>) -> Response {
    respond(core.compact_agy_session_db(&SessionId(id)).await)
}

async fn dismiss_disk_alert(State(core): State<Core>, Path(id): Path<String>) -> Response {
    let dismissed = core.dismiss_disk_alert(&id);
    respond(Ok(serde_json::json!({
        "id": id,
        "dismissed": dismissed,
    })))
}

async fn agent_versions(
    State(core): State<Core>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let host_filter = q.get("host").map(|s| s.trim()).filter(|s| !s.is_empty());
    let refresh = flag(&q, "refresh");
    let skip_upstream = flag(&q, "skip_upstream");
    let r = core
        .agent_versions_inventory(host_filter, refresh, skip_upstream)
        .await
        .and_then(|inv| serde_json::to_value(inv).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

async fn start_agent_upgrade(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let req: crate::core::agent_upgrade::AgentUpgradeRequest = parse_body(&body)?;
        let job = core.start_agent_upgrade(req).await?;
        serde_json::to_value(job).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn list_agent_upgrades(State(core): State<Core>) -> Response {
    respond(Ok(serde_json::json!({
        "jobs": core.list_agent_upgrade_jobs(),
    })))
}

async fn get_agent_upgrade(State(core): State<Core>, Path(id): Path<String>) -> Response {
    match core.get_agent_upgrade_job(&id) {
        Some(job) => {
            respond(serde_json::to_value(job).map_err(|e| ApiError::internal(e.to_string())))
        }
        None => respond(Err(ApiError::not_found(format!(
            "unknown agent upgrade job {id:?}"
        )))),
    }
}

async fn resume_session(State(core): State<Core>, Path(id): Path<String>) -> Response {
    respond(core.resume_session(&SessionId(id)).await)
}

async fn close_session(State(core): State<Core>, Path(id): Path<String>) -> Response {
    respond(core.close_session_window(&SessionId(id)).await)
}

#[derive(Deserialize)]
struct BatchSessionsBody {
    action: String,
    session_ids: Vec<String>,
}

async fn batch_sessions(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: BatchSessionsBody = parse_body(&body)?;
        let ids: Vec<SessionId> = b
            .session_ids
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(SessionId::new)
            .collect();
        core.batch_sessions(&b.action, &ids).await
    };
    respond(r.await)
}

#[derive(Deserialize, Default)]
struct DiscoveryPolicyBody {
    #[serde(default)]
    auto_spawned_idle_suspend_mins: Option<u64>,
    #[serde(default)]
    auto_spawned_max_awake_idle_per_host: Option<usize>,
    #[serde(default)]
    auto_spawned_suspended_archive_hours: Option<u64>,
}

async fn update_discovery_policy(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: DiscoveryPolicyBody = parse_body(&body)?;
        core.update_discovery_policy(
            b.auto_spawned_idle_suspend_mins,
            b.auto_spawned_max_awake_idle_per_host,
            b.auto_spawned_suspended_archive_hours,
        )
        .await
    };
    respond(r.await)
}

fn default_send_key_submit_text() -> bool {
    true
}

#[derive(Deserialize)]
struct SendKeyBody {
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default = "default_send_key_submit_text")]
    submit_text: bool,
}

async fn send_session_key(
    State(core): State<Core>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let r = async {
        let b: SendKeyBody = parse_body(&body)?;
        let effective_keys = if !b.keys.is_empty() {
            b.keys
        } else if let Some(k) = b.key {
            vec![k]
        } else {
            Vec::new()
        };
        core.send_session_keys(
            &SessionId(id),
            &effective_keys,
            b.text.as_deref(),
            b.submit_text,
        )
        .await
    };
    respond(r.await)
}

async fn ack_session(State(core): State<Core>, Path(id): Path<String>) -> Response {
    respond(
        core.handle(DaemonCommand::AckSession {
            session_id: SessionId(id),
        })
        .await,
    )
}

async fn recovery_continue_session(State(core): State<Core>, Path(id): Path<String>) -> Response {
    let r = async {
        let (session, delivery) = core.recovery_continue_now(&SessionId(id)).await?;
        Ok::<_, ApiError>(serde_json::json!({
            "ok": true,
            "session": session,
            "delivery": delivery,
        }))
    };
    respond(r.await)
}

async fn recovery_cancel_session(State(core): State<Core>, Path(id): Path<String>) -> Response {
    let r = core
        .cancel_session_recovery(&SessionId(id))
        .and_then(|s| serde_json::to_value(s).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

fn default_seen_watching() -> bool {
    true
}

#[derive(Deserialize)]
struct MarkSessionSeenBody {
    #[serde(default)]
    seen_state_since_ms: Option<u64>,
    #[serde(default = "default_seen_watching")]
    watching: bool,
}

async fn mark_session_seen(
    State(core): State<Core>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let r = (|| {
        let b: MarkSessionSeenBody = parse_body(&body)?;
        let outcome = core.mark_session_seen(&SessionId(id), b.seen_state_since_ms, b.watching)?;
        serde_json::to_value(outcome).map_err(|e| ApiError::internal(e.to_string()))
    })();
    respond(r)
}

async fn dismiss_all_feishu_unread(State(core): State<Core>) -> Response {
    let dismissed = core.dismiss_all_feishu_unread();
    respond(Ok(serde_json::json!({ "dismissed": dismissed })))
}

async fn session_transcript(
    State(core): State<Core>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let all = flag(&q, "all");
    let before = q.get("before").and_then(|s| s.parse::<usize>().ok());
    let default_limit = if all {
        crate::core::transcript::MAX_TRANSCRIPT_LIMIT
    } else {
        crate::core::transcript::DEFAULT_TRANSCRIPT_LIMIT
    };
    let limit = q
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(default_limit)
        .clamp(1, crate::core::transcript::MAX_TRANSCRIPT_LIMIT);
    let query = crate::core::transcript::TranscriptQuery { limit, before, all };
    let r = core
        .session_transcript(&SessionId(id), query)
        .await
        .and_then(|t| serde_json::to_value(t).map_err(|e| ApiError::internal(e.to_string())));
    respond_with_etag(&headers, r)
}

async fn session_metrics(
    State(core): State<Core>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let sid = SessionId(id);
    let r = async {
        enforce_peer_hop_guard(&core, &headers, &sid)?;
        let m = core.session_metrics_detail(&sid).await?;
        serde_json::to_value(m).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn session_git_diff(
    State(core): State<Core>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let sid = SessionId(id);
    let r = async {
        enforce_peer_hop_guard(&core, &headers, &sid)?;
        let context = q
            .get("context")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(crate::core::git_diff::DEFAULT_DIFF_CONTEXT)
            .min(crate::core::git_diff::MAX_DIFF_CONTEXT);
        let file = q
            .get("file")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let stat_only = flag(&q, "stat_only");
        let query = crate::core::git_diff::GitDiffQuery {
            file,
            context,
            stat_only,
            exclude_secrets: false,
        };
        let d = core.session_git_diff(&sid, query).await?;
        serde_json::to_value(d).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn session_checkpoints(State(core): State<Core>, Path(id): Path<String>) -> Response {
    let r = core
        .session_checkpoints(&SessionId(id))
        .await
        .and_then(|c| serde_json::to_value(c).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

async fn rewind_session(State(core): State<Core>, Path(id): Path<String>, body: Bytes) -> Response {
    let r = async {
        let req: crate::core::rewind::RewindSessionRequest = parse_body(&body)?;
        let res = core.rewind_session(&SessionId(id), req).await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn switch_session_model(
    State(core): State<Core>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let r = async {
        let req: crate::core::model_switch::SwitchModelRequest = parse_body(&body)?;
        let res = core.switch_session_model(&SessionId(id), req).await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn prepare_session_rollover(
    State(core): State<Core>,
    Path(id): Path<String>,
    _body: Bytes,
) -> Response {
    let r = async {
        let res = core.prepare_session_rollover(&SessionId(id)).await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn refine_session_rollover(
    State(core): State<Core>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let r = async {
        let req: crate::core::rollover::RolloverRefineRequest =
            if body.iter().all(|b| b.is_ascii_whitespace()) {
                crate::core::rollover::RolloverRefineRequest::default()
            } else {
                parse_body(&body)?
            };
        let res = core.refine_session_rollover(&SessionId(id), req).await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn execute_session_rollover(
    State(core): State<Core>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let r = async {
        let req: crate::core::rollover::RolloverExecuteRequest = parse_body(&body)?;
        let res = core.execute_session_rollover(&SessionId(id), req).await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn codex_threads(
    State(core): State<Core>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let host = q
        .get("host_id")
        .or_else(|| q.get("host"))
        .map(String::as_str);
    let query = q.get("q").map(String::as_str);
    let limit = q.get("limit").and_then(|v| v.trim().parse::<usize>().ok());
    let include_archived = flag(&q, "include_archived");
    let r = core
        .list_codex_threads(host, query, limit, include_archived)
        .await
        .and_then(|res| serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

async fn resume_codex_thread(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let req: crate::core::codex_history::ResumeCodexThreadRequest = parse_body(&body)?;
        core.resume_codex_thread(req).await
    };
    respond(r.await)
}

async fn codex_doctor(
    State(core): State<Core>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let host = q
        .get("host_id")
        .or_else(|| q.get("host"))
        .map(String::as_str);
    let r = core
        .codex_doctor(host)
        .await
        .and_then(|res| serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

async fn session_ports(
    State(core): State<Core>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let force_refresh = flag(&q, "refresh");
    let r = core
        .session_ports(&SessionId(id), force_refresh)
        .await
        .and_then(|p| serde_json::to_value(p).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

async fn search_sessions(
    State(core): State<Core>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let r = async {
        let query_str = q.get("q").cloned().unwrap_or_default();
        let host_id = q
            .get("host_id")
            .or_else(|| q.get("host"))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let (agent, custom_agent) = match q.get("agent").map(|s| s.trim()).filter(|s| !s.is_empty())
        {
            Some(raw) => {
                if let Some(builtin) = AgentKind::parse(raw) {
                    (Some(builtin), None)
                } else if starfane_proto::is_valid_custom_agent_id(raw) {
                    (None, Some(raw.to_ascii_lowercase()))
                } else {
                    return Err(ApiError::bad_request(format!("unknown agent {raw:?}")));
                }
            }
            None => (None, None),
        };
        let include_ended = flag(&q, "include_ended") || flag(&q, "ended");
        let limit = q
            .get("limit")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(crate::core::session_search::DEFAULT_SESSION_SEARCH_LIMIT)
            .clamp(1, crate::core::session_search::MAX_SESSION_SEARCH_LIMIT);
        let res = core
            .search_sessions(crate::core::session_search::SessionSearchParams {
                query: query_str,
                host_id,
                agent,
                custom_agent,
                include_ended,
                limit,
            })
            .await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn session_files(
    State(core): State<Core>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let sid = SessionId(id);
    let r = async {
        enforce_peer_hop_guard(&core, &headers, &sid)?;
        let raw_query = q.get("query").or_else(|| q.get("q")).map(String::as_str);
        let grep = q.get("grep").map(String::as_str).filter(|s| !s.is_empty());
        let regex = flag(&q, "regex");
        let path_prefix = q.get("path_prefix").map(String::as_str);
        let limit = parse_opt_usize_ge(&q, "limit", 1)?;
        let res = core
            .session_files(&sid, raw_query, grep, regex, path_prefix, limit)
            .await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn session_file_read(
    State(core): State<Core>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let sid = SessionId(id);
    let r = async {
        enforce_peer_hop_guard(&core, &headers, &sid)?;
        let path = q
            .get("path")
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ApiError::bad_request("missing required query parameter `path`"))?;
        let line_start = parse_opt_usize_ge(&q, "line_start", 1)?;
        let line_end = parse_opt_usize_ge(&q, "line_end", 1)?;
        let max_bytes = parse_opt_usize_ge(&q, "max_bytes", 1)?;
        let res = core
            .read_session_file(&sid, path, line_start, line_end, max_bytes)
            .await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn pane_preview(
    State(core): State<Core>,
    Path(pane_id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let all = flag(&q, "all");
    let before_line = q.get("before_line").and_then(|s| s.parse::<usize>().ok());
    let default_lines = if all {
        starfane_tmux::MAX_FULL_CAPTURE_LINES
    } else if before_line.is_some() {
        1000
    } else {
        200
    };
    let lines = q
        .get("lines")
        .or_else(|| q.get("limit"))
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(default_lines)
        .clamp(1, starfane_tmux::MAX_FULL_CAPTURE_LINES);
    let req = starfane_tmux::CaptureRequest {
        lines,
        all,
        before_line,
    };
    let r = core
        .capture_pane(&PaneId(pane_id), req)
        .await
        .and_then(|p| serde_json::to_value(p).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

#[derive(Deserialize)]
struct PaneResizeBody {
    cols: u16,
    #[serde(default)]
    rows: Option<u16>,
}

async fn pane_resize(
    State(core): State<Core>,
    Path(pane_id): Path<String>,
    body: Bytes,
) -> Response {
    let r = async {
        let b: PaneResizeBody = parse_body(&body)?;
        let cols = b.cols.clamp(60, 240);
        let rows = b.rows.map(|r| r.clamp(20, 80));
        let out = core.resize_pane(&PaneId(pane_id), cols, rows).await?;
        serde_json::to_value(out).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

#[derive(Deserialize, Default)]
struct TmuxSessionsQuery {
    #[serde(default)]
    host: Option<String>,
}

async fn tmux_sessions(State(core): State<Core>, Query(q): Query<TmuxSessionsQuery>) -> Response {
    let r = core
        .list_tmux_sessions(q.host.as_deref())
        .await
        .map(|sessions| serde_json::json!({ "sessions": sessions }));
    respond(r)
}

#[derive(Deserialize, Default)]
struct TmuxBackupBody {
    #[serde(default)]
    force: bool,
    #[serde(default)]
    host_id: Option<String>,
    #[serde(default)]
    all_hosts: bool,
}

async fn tmux_backup(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: TmuxBackupBody = parse_body(&body)?;
        if b.all_hosts {
            let report = core.backup_all_hosts_tmux(b.force).await;
            serde_json::to_value(report).map_err(|e| ApiError::internal(e.to_string()))
        } else if b.host_id.is_some() {
            core.backup_host_tmux(b.host_id.as_deref(), b.force)
                .await
                .and_then(|o| {
                    serde_json::to_value(o).map_err(|e| ApiError::internal(e.to_string()))
                })
        } else {
            core.backup_tmux(b.force).await.and_then(|o| {
                serde_json::to_value(o).map_err(|e| ApiError::internal(e.to_string()))
            })
        }
    };
    respond(r.await)
}

#[derive(Deserialize, Default)]
struct TmuxRestoreBody {
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    restore_agents: Option<bool>,
    #[serde(default)]
    restore_mode: Option<String>,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    host_id: Option<String>,
}

async fn tmux_restore(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: TmuxRestoreBody = parse_body(&body)?;
        let restore_mode = match b
            .restore_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(
                raw.parse::<starfane_tmux::RestoreMode>()
                    .map_err(ApiError::bad_request)?,
            ),
            None => None,
        };
        core.restore_host_tmux(
            b.host_id.as_deref(),
            b.file,
            b.restore_agents,
            restore_mode,
            b.dry_run,
        )
        .await
        .and_then(|rep| serde_json::to_value(rep).map_err(|e| ApiError::internal(e.to_string())))
    };
    respond(r.await)
}

#[derive(Deserialize, Default)]
struct TmuxBackupsQuery {
    #[serde(default)]
    host_id: Option<String>,
}

async fn tmux_backups(State(core): State<Core>, Query(q): Query<TmuxBackupsQuery>) -> Response {
    let r = core
        .list_host_backups(q.host_id.as_deref())
        .await
        .and_then(|backups| {
            serde_json::to_value(serde_json::json!({ "backups": backups }))
                .map_err(|e| ApiError::internal(e.to_string()))
        });
    respond(r)
}

async fn tmux_backups_status(State(core): State<Core>) -> Response {
    let hosts = core.host_backup_statuses().await;
    let r = serde_json::to_value(serde_json::json!({ "hosts": hosts }))
        .map_err(|e| ApiError::internal(e.to_string()));
    respond(r)
}

#[derive(Deserialize)]
struct SpawnSessionBody {
    agent: String,
    #[serde(default)]
    custom_agent: Option<String>,
    #[serde(default)]
    host_id: Option<String>,
    #[serde(default)]
    project_root: Option<String>,
    #[serde(default)]
    tmux_session: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    service_tier: Option<String>,
    #[serde(default)]
    agy_orchestrator: Option<starfane_proto::AgyOrchestratorConfig>,
    #[serde(default)]
    permission_mode: Option<String>,
    #[serde(default)]
    codex_sandbox: Option<String>,
    #[serde(default)]
    codex_approval: Option<String>,
    #[serde(default)]
    codex_web_search: bool,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    create_dir: bool,
    #[serde(default)]
    auto_spawned: bool,
    #[serde(default)]
    sync_local_dir: Option<String>,
    #[serde(default)]
    sync_remote_dir: Option<String>,
    #[serde(default)]
    workspace_host: Option<String>,
    #[serde(default)]
    workspace_group: Option<String>,
}

async fn spawn_session(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: SpawnSessionBody = parse_body(&body)?;
        let effort = match b.effort.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(e) => Some(
                Effort::parse(e)
                    .ok_or_else(|| ApiError::bad_request(format!("invalid effort {e:?}")))?,
            ),
            None => None,
        };
        let host_id = b
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(HostId::new);
        let project_root_hint = b.project_root.clone();
        let sync_local_dir = b
            .sync_local_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let sync_remote_dir = b
            .sync_remote_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if sync_local_dir.is_some() && sync_remote_dir.is_some() {
            return Err(ApiError::bad_request(
                "cannot specify both sync_local_dir and sync_remote_dir",
            ));
        }
        let workspace_host = b
            .workspace_host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| sync_local_dir.as_ref().map(|_| "local".to_string()));
        let workspace_group = b
            .workspace_group
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                (sync_local_dir.is_some() || sync_remote_dir.is_some())
                    .then(|| {
                        b.tmux_session
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                    .flatten()
            });
        let service_tier = match b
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
        let permission_mode = match b
            .permission_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(
                starfane_adapters::normalize_dsh_permission_mode(raw)
                    .ok_or_else(|| {
                        ApiError::bad_request(format!(
                            "invalid permission_mode {raw:?}; expected read-only, workspace-write, or danger-full-access"
                        ))
                    })?
                    .to_string(),
            ),
            None => None,
        };
        let explicit_custom = b
            .custom_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let builtin_agent = AgentKind::parse(&b.agent);
        let config_custom = explicit_custom.is_none()
            && builtin_agent.is_none()
            && core.config().find_custom_agent(&b.agent).is_some();
        if explicit_custom.is_none() && builtin_agent.is_none() && !config_custom {
            return Err(ApiError::bad_request(format!(
                "unknown coding agent {:?}",
                b.agent
            )));
        }
        if let Some(st) = service_tier.as_deref() {
            let is_codex = explicit_custom.is_none() && builtin_agent == Some(AgentKind::Codex);
            if !is_codex && st != "default" {
                return Err(ApiError::bad_request(format!(
                    "service_tier {st:?} is only supported for codex"
                )));
            }
        }
        let codex_sandbox = match b
            .codex_sandbox
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(
                starfane_adapters::normalize_codex_sandbox_mode(raw)
                    .ok_or_else(|| {
                        ApiError::bad_request(format!(
                            "invalid codex_sandbox {raw:?}; expected read-only, workspace-write, or danger-full-access"
                        ))
                    })?
                    .to_string(),
            ),
            None => None,
        };
        let codex_approval = match b
            .codex_approval
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(
                starfane_adapters::normalize_codex_approval_policy(raw)
                    .ok_or_else(|| {
                        ApiError::bad_request(format!(
                            "invalid codex_approval {raw:?}; expected on-request or never"
                        ))
                    })?
                    .to_string(),
            ),
            None => None,
        };
        let codex_web_search = b.codex_web_search;
        if let Some(pm) = permission_mode.as_deref() {
            let is_dsh = explicit_custom.is_none() && builtin_agent == Some(AgentKind::Dsh);
            if !is_dsh && pm != starfane_adapters::DEFAULT_DSH_PERMISSION_MODE {
                return Err(ApiError::bad_request(format!(
                    "permission_mode {pm:?} is only supported for dsh"
                )));
            }
        }
        if (codex_sandbox.is_some() || codex_approval.is_some() || codex_web_search)
            && !(explicit_custom.is_none() && builtin_agent == Some(AgentKind::Codex))
        {
            return Err(ApiError::bad_request(
                "codex_sandbox, codex_approval, and codex_web_search are only supported for codex",
            ));
        }
        let mut agy_orchestrator = b.agy_orchestrator;
        if let Some(ref mut orch) = agy_orchestrator {
            let is_agy = explicit_custom.is_none() && builtin_agent == Some(AgentKind::Agy);
            if !is_agy {
                return Err(ApiError::bad_request(
                    "agy_orchestrator is only supported for agy",
                ));
            }
            let pm = orch.planner_model.trim().to_string();
            let em = orch.executor_model.trim().to_string();
            if pm.is_empty()
                || pm.chars().any(char::is_control)
                || starfane_adapters::is_fixed_effort_agy_model(&pm)
            {
                return Err(ApiError::bad_request(format!(
                    "invalid agy_orchestrator planner_model {pm:?}"
                )));
            }
            if em.is_empty()
                || em.chars().any(char::is_control)
                || starfane_adapters::is_fixed_effort_agy_model(&em)
            {
                return Err(ApiError::bad_request(format!(
                    "invalid agy_orchestrator executor_model {em:?}"
                )));
            }
            if let Some(ref pe) = orch.planner_effort {
                if !pe.trim().is_empty() && Effort::parse(pe).is_none() {
                    return Err(ApiError::bad_request(format!(
                        "invalid agy_orchestrator planner_effort {pe:?}"
                    )));
                }
            }
            if let Some(ref ee) = orch.executor_effort {
                if !ee.trim().is_empty() && Effort::parse(ee).is_none() {
                    return Err(ApiError::bad_request(format!(
                        "invalid agy_orchestrator executor_effort {ee:?}"
                    )));
                }
            }
            let catalog = core
                .model_catalog_for_host(host_id.as_ref().map(HostId::as_str))
                .await
                .unwrap_or_else(|_| crate::core::models::builtin_model_catalog());
            crate::core::models::enrich_agy_orchestrator_config(&catalog.agy.models, orch);
        }
        let prepared_sync = if let Some(dir) = sync_local_dir.as_deref() {
            Some(
                core.prepare_workspace_sync_before_spawn(
                    host_id.as_ref(),
                    dir,
                    project_root_hint.as_deref(),
                    workspace_host.as_deref(),
                    workspace_group.as_deref(),
                )
                .await?,
            )
        } else if let Some(rdir) = sync_remote_dir.as_deref() {
            if host_id
                .as_ref()
                .is_some_and(|h| h.as_str() != starfane_proto::LOCAL_HOST_ID)
            {
                return Err(ApiError::bad_request(
                    "sync_remote_dir is supported when spawning on the local Hub host (for remote hosts use sync_local_dir)",
                ));
            }
            Some(
                core.prepare_remote_workspace_sync_for_local_spawn(
                    workspace_host.as_deref(),
                    rdir,
                    project_root_hint.as_deref(),
                    workspace_group.as_deref(),
                )
                .await?,
            )
        } else {
            None
        };
        let eff_project_root = prepared_sync
            .as_ref()
            .map(|p| p.resolved_remote_dir.clone())
            .or(b.project_root);
        let eff_create_dir = if prepared_sync.is_some() {
            false
        } else {
            b.create_dir
        };
        let spawn_res = if let Some(cid) = explicit_custom {
            core.spawn_custom_session_with_create_dir(
                cid,
                host_id,
                eff_project_root,
                b.tmux_session,
                b.model,
                effort,
                b.prompt,
                b.name,
                eff_create_dir,
            )
            .await
        } else if let Some(builtin) = builtin_agent {
            core.spawn_direct_session_with_options(
                builtin,
                host_id,
                eff_project_root,
                b.tmux_session,
                b.model,
                effort,
                service_tier,
                agy_orchestrator,
                permission_mode,
                crate::core::discover::CodexSpawnOptions {
                    sandbox: codex_sandbox,
                    approval_policy: codex_approval,
                    web_search: codex_web_search,
                },
                b.prompt,
                b.name,
                eff_create_dir,
                b.auto_spawned,
            )
            .await
        } else {
            core.spawn_custom_session_with_create_dir(
                b.agent.trim(),
                host_id,
                eff_project_root,
                b.tmux_session,
                b.model,
                effort,
                b.prompt,
                b.name,
                eff_create_dir,
            )
            .await
        };
        let mut resp = match spawn_res {
            Ok(resp) => resp,
            Err(err) => {
                if let Some(prep) = prepared_sync {
                    core.abort_prepared_workspace_sync(&prep.record).await;
                }
                return Err(err);
            }
        };
        if let Some(prep) = prepared_sync {
            let sid = resp
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(SessionId::new);
            if let Some(sid) = sid {
                let snap = core
                    .finalize_prepared_workspace_sync(prep.record, &sid)
                    .await;
                if let Some(obj) = resp.as_object_mut() {
                    obj.insert(
                        "resolved_project_root".into(),
                        serde_json::Value::String(prep.resolved_remote_dir),
                    );
                    obj.insert(
                        "sync".into(),
                        serde_json::to_value(snap)
                            .map_err(|e| ApiError::internal(e.to_string()))?,
                    );
                    if let Some(warn) = prep.sync_warning {
                        obj.insert("sync_warning".into(), serde_json::Value::String(warn));
                    }
                }
            } else {
                core.abort_prepared_workspace_sync(&prep.record).await;
            }
        }
        Ok(resp)
    };
    respond(r.await)
}

#[derive(Deserialize)]
struct ParseBody {
    text: String,
    #[serde(default)]
    playbook: Option<PlaybookKind>,
    #[serde(default)]
    project: Option<String>,
}

async fn parse(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: ParseBody = parse_body(&body)?;
        core.handle(DaemonCommand::ParseUtterance {
            text: b.text,
            playbook: b.playbook,
            project: b.project.filter(|s| !s.trim().is_empty()),
        })
        .await
    };
    respond(r.await)
}

async fn list_pipelines(
    State(core): State<Core>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    respond(
        core.handle(DaemonCommand::ListPipelines {
            project: q.get("project").cloned().filter(|s| !s.is_empty()),
            include_done: flag(&q, "include_done") || !q.contains_key("include_done"),
        })
        .await,
    )
}

/// Accept a project name / prefix, an absolute directory, or empty (auto fallback).
async fn resolve_root_or_default(core: &Core, root: Option<&str>) -> Result<String, ApiError> {
    let trimmed = root.unwrap_or("").trim();
    if trimmed.is_empty() {
        return Ok(core.default_project_root());
    }
    let p = std::path::Path::new(trimmed);
    if p.is_absolute() && tokio::fs::metadata(p).await.is_ok_and(|m| m.is_dir()) {
        return Ok(trimmed.to_string());
    }
    core.find_project(trimmed)
}

fn default_auto_confirm() -> bool {
    true
}

#[derive(Deserialize)]
struct RelaxedCreateReq {
    #[serde(default = "default_feature_playbook")]
    playbook: PlaybookKind,
    #[serde(default)]
    project_root: Option<String>,
    goal: String,
    #[serde(default)]
    bindings: BTreeMap<StageKind, StageBinding>,
    #[serde(default)]
    options: Option<PipelineOptions>,
    #[serde(default)]
    source: Option<PipelineSource>,
    #[serde(default)]
    utterance: Option<String>,
    #[serde(default)]
    auto_confirm: Option<bool>,
}

fn default_feature_playbook() -> PlaybookKind {
    PlaybookKind::Feature
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CreateBody {
    Wrapped {
        req: RelaxedCreateReq,
        #[serde(default)]
        auto_confirm: Option<bool>,
    },
    Flat(RelaxedCreateReq),
}

async fn create_pipeline(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let parsed_body: CreateBody = parse_body(&body)?;
        let (raw, outer_auto) = match parsed_body {
            CreateBody::Wrapped { req, auto_confirm } => (req, auto_confirm),
            CreateBody::Flat(req) => (req, None),
        };
        let auto_confirm = outer_auto
            .or(raw.auto_confirm)
            .unwrap_or_else(default_auto_confirm);
        let root = resolve_root_or_default(&core, raw.project_root.as_deref()).await?;
        let mut bindings = raw.bindings;
        let utterance = raw
            .utterance
            .or_else(|| raw.source.as_ref().and_then(|s| s.utterance.clone()))
            .filter(|s| !s.trim().is_empty());
        if bindings.is_empty() {
            if let Some(utt) = &utterance {
                if let Ok(parsed) = core
                    .handle(DaemonCommand::ParseUtterance {
                        text: utt.clone(),
                        playbook: Some(raw.playbook),
                        project: Some(root.clone()),
                    })
                    .await
                {
                    bindings =
                        serde_json::from_value(parsed.get("bindings").cloned().unwrap_or_default())
                            .unwrap_or_default();
                    bindings.retain(|stage, _| stage.playbook() == raw.playbook);
                }
            }
        }
        let req = CreatePipelineReq {
            playbook: raw.playbook,
            project_root: root,
            goal: raw.goal,
            bindings,
            options: raw.options,
            source: PipelineSource {
                via: Via::Web,
                utterance,
                operator: raw.source.and_then(|s| s.operator),
            },
        };
        let created = core.handle(DaemonCommand::CreatePipeline { req }).await?;
        if auto_confirm {
            if let Some(pid) = created.get("id").and_then(|v| v.as_str()) {
                return core
                    .handle(DaemonCommand::ConfirmPipeline {
                        pipeline_id: PipelineId(pid.to_string()),
                        overrides: None,
                    })
                    .await;
            }
        }
        Ok(created)
    };
    respond(r.await)
}

async fn get_pipeline(State(core): State<Core>, Path(id): Path<String>) -> Response {
    respond(
        core.handle(DaemonCommand::GetPipeline {
            pipeline_id: PipelineId(id),
        })
        .await,
    )
}

#[derive(Deserialize, Default)]
struct ConfirmBody {
    #[serde(default)]
    overrides: Option<BTreeMap<StageKind, StageBinding>>,
}

async fn confirm_pipeline(
    State(core): State<Core>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let r = async {
        let b: ConfirmBody = parse_body(&body)?;
        core.handle(DaemonCommand::ConfirmPipeline {
            pipeline_id: PipelineId(id),
            overrides: b.overrides.filter(|m| !m.is_empty()),
        })
        .await
    };
    respond(r.await)
}

async fn pipeline_action(
    State(core): State<Core>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let r = async {
        let action: PipelineAction = parse_body(&body)?;
        core.handle(DaemonCommand::PipelineAction {
            pipeline_id: PipelineId(id),
            action,
        })
        .await
    };
    respond(r.await)
}

#[derive(Deserialize)]
struct DebugBody {
    #[serde(default)]
    project_root: Option<String>,
    symptom: String,
    #[serde(default)]
    utterance: Option<String>,
    #[serde(default = "default_auto_confirm")]
    auto_confirm: bool,
}

async fn create_debug(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: DebugBody = parse_body(&body)?;
        let root = resolve_root_or_default(&core, b.project_root.as_deref()).await?;
        let text = b
            .utterance
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| b.symptom.clone());
        let parsed = core
            .handle(DaemonCommand::ParseUtterance {
                text: text.clone(),
                playbook: Some(PlaybookKind::Debug),
                project: Some(root.clone()),
            })
            .await?;
        let mut bindings: BTreeMap<StageKind, StageBinding> =
            serde_json::from_value(parsed.get("bindings").cloned().unwrap_or_default())
                .unwrap_or_default();
        bindings.retain(|stage, _| stage.playbook() == PlaybookKind::Debug);
        let created = core
            .handle(DaemonCommand::CreatePipeline {
                req: CreatePipelineReq {
                    playbook: PlaybookKind::Debug,
                    project_root: root,
                    goal: b.symptom,
                    bindings,
                    options: None,
                    source: PipelineSource {
                        via: Via::Web,
                        utterance: Some(text),
                        operator: None,
                    },
                },
            })
            .await?;
        if b.auto_confirm {
            if let Some(pid) = created.get("id").and_then(|v| v.as_str()) {
                return core
                    .handle(DaemonCommand::ConfirmPipeline {
                        pipeline_id: PipelineId(pid.to_string()),
                        overrides: None,
                    })
                    .await;
            }
        }
        Ok(created)
    };
    respond(r.await)
}

async fn debug_verb(
    State(core): State<Core>,
    Path((id, verb)): Path<(String, String)>,
) -> Response {
    let action = match verb.as_str() {
        "continue" => PipelineAction::ContinueDeep,
        "stop" => PipelineAction::StopDeep,
        "mitigate" => PipelineAction::AdoptMitigation,
        other => {
            return respond(Err(ApiError::not_found(format!(
                "unknown debug action {other}"
            ))))
        }
    };
    respond(
        core.handle(DaemonCommand::PipelineAction {
            pipeline_id: PipelineId(id),
            action,
        })
        .await,
    )
}

async fn list_handoffs(
    State(core): State<Core>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    respond(
        core.handle(DaemonCommand::ListHandoffs {
            session_id: q
                .get("session")
                .cloned()
                .filter(|s| !s.is_empty())
                .map(SessionId),
            pipeline_id: q
                .get("pipeline")
                .cloned()
                .filter(|s| !s.is_empty())
                .map(PipelineId),
        })
        .await,
    )
}

#[derive(Deserialize)]
struct HandoffBody {
    draft: HandoffDraft,
}

async fn create_handoff(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: HandoffBody = parse_body(&body)?;
        core.handle(DaemonCommand::CreateHandoff { draft: b.draft })
            .await
    };
    respond(r.await)
}

async fn peer_handoff_deliver(
    State(core): State<Core>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let r = async {
        let req: PeerHandoffDeliverRequest = parse_body(&body)?;
        enforce_peer_hop_guard(&core, &headers, &req.target_session_id)?;
        let resp = core.deliver_peer_handoff(req).await?;
        serde_json::to_value(resp).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn get_artifact(State(core): State<Core>, Path(id): Path<String>) -> Response {
    respond(
        core.handle(DaemonCommand::GetArtifact { id: ArtifactId(id) })
            .await,
    )
}

async fn list_reviews(
    State(core): State<Core>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    respond(
        core.handle(DaemonCommand::ListReviews {
            pipeline_id: q
                .get("pipeline")
                .cloned()
                .filter(|s| !s.is_empty())
                .map(PipelineId),
        })
        .await,
    )
}

async fn precision(State(core): State<Core>, Query(q): Query<HashMap<String, String>>) -> Response {
    let agent = q.get("agent").and_then(|a| AgentKind::parse(a));
    respond(
        core.handle(DaemonCommand::GetPrecision {
            agent,
            model: q.get("model").cloned().filter(|s| !s.is_empty()),
        })
        .await,
    )
}

async fn get_review(State(core): State<Core>, Path(id): Path<String>) -> Response {
    respond(
        core.handle(DaemonCommand::GetReview {
            review_id: ReviewId(id),
        })
        .await,
    )
}

#[derive(Deserialize)]
struct FeedbackBody {
    label: FeedbackLabel,
    #[serde(default)]
    note: Option<String>,
}

async fn feedback(
    State(core): State<Core>,
    Path((id, fid)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let r = async {
        let b: FeedbackBody = parse_body(&body)?;
        core.handle(DaemonCommand::ReviewFeedback {
            review_id: ReviewId(id),
            finding_id: FindingId(fid),
            label: b.label,
            note: b.note,
            by: "web".into(),
        })
        .await
    };
    respond(r.await)
}

async fn verdict(
    State(core): State<Core>,
    Path((id, fid)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let r = async {
        let v: serde_json::Value = parse_body(&body)?;
        let verdict: FalsifierVerdict = serde_json::from_value(serde_json::json!({
            "verdict": v.get("verdict").cloned().unwrap_or_default(),
            "to": v.get("to").cloned().unwrap_or(serde_json::Value::Null),
        }))
        .or_else(|_| {
            serde_json::from_value(
                serde_json::json!({"verdict": v.get("verdict").cloned().unwrap_or_default()}),
            )
        })
        .map_err(|e| ApiError::bad_request(format!("invalid verdict: {e}")))?;
        core.handle(DaemonCommand::HumanVerdict {
            review_id: ReviewId(id),
            finding_id: FindingId(fid),
            verdict,
            note: v
                .get("note")
                .and_then(|n| n.as_str())
                .map(|s| s.to_string()),
            by: "web".into(),
        })
        .await
    };
    respond(r.await)
}

#[derive(Deserialize)]
struct DispatchBody {
    target: DispatchTarget,
    #[serde(default)]
    text: String,
    #[serde(default)]
    attachments: Vec<PasteAttachment>,
    #[serde(default)]
    allow: Vec<DeliveryLevel>,
    #[serde(default)]
    interactive: bool,
}

async fn dispatch(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: DispatchBody = parse_body(&body)?;
        core.handle(DaemonCommand::Dispatch {
            target: b.target,
            text: b.text,
            attachments: b.attachments,
            allow: b.allow,
            interactive: b.interactive,
        })
        .await
    };
    respond(r.await)
}

#[derive(Deserialize)]
struct UploadImageBody {
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    host_id: Option<String>,
    data_base64: String,
}

async fn upload_image(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: UploadImageBody = parse_body(&body)?;
        let target_host = b
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != LOCAL_HOST_ID)
            .map(str::to_string);
        let state_dir = core.state_dir().to_path_buf();
        let saved = tokio::task::spawn_blocking(move || {
            crate::core::uploads::save_uploaded_image(
                &state_dir,
                b.filename.as_deref(),
                b.mime.as_deref(),
                &b.data_base64,
            )
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
        if let Some(hid) = target_host {
            if core.has_remote_host(&hid) {
                let local_path = std::path::PathBuf::from(&saved.path);
                let stage_name = local_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&saved.filename)
                    .to_string();
                let core_bg = core.clone();
                tokio::spawn(async move {
                    core_bg
                        .stage_upload_for_host(&hid, stage_name, local_path)
                        .await;
                });
            }
        }
        serde_json::to_value(saved).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn get_upload(State(core): State<Core>, Path(id): Path<String>) -> Response {
    let state_dir = core.state_dir().to_path_buf();
    let res = tokio::task::spawn_blocking(move || {
        crate::core::uploads::load_uploaded_image(&state_dir, &id)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))
    .and_then(|r| r);
    match res {
        Ok((bytes, mime)) => {
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            resp.headers_mut().insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=3600"),
            );
            resp
        }
        Err(e) => respond(Err(e)),
    }
}

async fn file_options(
    State(core): State<Core>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let raw_path = q.get("path").map(String::as_str).unwrap_or("");
    let session_id = q.get("session_id").map(String::as_str);
    let r = core
        .local_file_options(raw_path, session_id)
        .await
        .and_then(|res| serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

#[derive(Deserialize)]
struct FileOpenBody {
    path: String,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

async fn file_open(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: FileOpenBody = parse_body(&body)?;
        let app_id = b.app_id.as_deref().unwrap_or("default");
        core.open_local_file(&b.path, app_id, b.session_id.as_deref())
            .await?;
        Ok::<_, ApiError>(serde_json::json!({ "ok": true }))
    };
    respond(r.await)
}

fn etag_matches_header(headers: &HeaderMap, tag: &str) -> bool {
    let target = tag.trim().trim_start_matches("W/");
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|inm| {
            inm.split(',').any(|part| {
                let t = part.trim().trim_start_matches("W/");
                t == target || t == "*"
            })
        })
}

fn build_not_modified_response(tag: &str, csp: Option<&'static str>) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::NOT_MODIFIED;
    if let Ok(ev) = HeaderValue::from_str(tag) {
        resp.headers_mut().insert(header::ETAG, ev);
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Some(c) = csp {
        resp.headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(c));
    }
    resp
}

fn apply_preview_headers(
    resp: &mut Response,
    content_type: &'static str,
    csp: Option<&'static str>,
    content_disposition: Option<String>,
    accept_ranges: bool,
    content_range: Option<String>,
    etag: Option<String>,
) {
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Some(tag) = etag {
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-cache"),
        );
        if let Ok(ev) = HeaderValue::from_str(&tag) {
            resp.headers_mut().insert(header::ETAG, ev);
        }
    } else {
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
    }
    if let Some(c) = csp {
        resp.headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(c));
    }
    if let Some(disp) = content_disposition {
        if let Ok(hv) = HeaderValue::from_str(&disp) {
            resp.headers_mut().insert(header::CONTENT_DISPOSITION, hv);
        }
    }
    if accept_ranges {
        resp.headers_mut()
            .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    if let Some(cr) = content_range {
        if let Ok(hv) = HeaderValue::from_str(&cr) {
            resp.headers_mut().insert(header::CONTENT_RANGE, hv);
        }
    }
}

async fn file_view(
    State(core): State<Core>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let raw_path = q.get("path").map(String::as_str).unwrap_or("");
    let session_id = q.get("session_id").map(String::as_str);
    let line = q.get("line").and_then(|s| s.parse::<u32>().ok());
    let end = q.get("end").and_then(|s| s.parse::<u32>().ok());
    let download = flag(&q, "download");
    let raw = flag(&q, "raw");
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let has_range = range.is_some();
    match core
        .preview_local_file(raw_path, session_id, line, end, download, raw, range)
        .await
    {
        Ok(crate::core::local_files::PreviewHttpPayload::Bytes {
            status,
            content_type,
            csp,
            content_disposition,
            accept_ranges,
            content_range,
            etag,
            body,
        }) => {
            if status == 200 && !has_range {
                if let Some(ref tag) = etag {
                    if etag_matches_header(&headers, tag) {
                        return build_not_modified_response(tag, csp);
                    }
                }
            }
            let mut resp = Response::new(Body::from(body));
            *resp.status_mut() =
                StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            apply_preview_headers(
                &mut resp,
                content_type,
                csp,
                content_disposition,
                accept_ranges,
                content_range,
                etag,
            );
            resp
        }
        Ok(crate::core::local_files::PreviewHttpPayload::FileStream {
            status,
            content_type,
            csp,
            content_disposition,
            accept_ranges,
            content_range,
            etag,
            path,
            start,
            length,
        }) => {
            if status == 200 && !has_range {
                if let Some(ref tag) = etag {
                    if etag_matches_header(&headers, tag) {
                        return build_not_modified_response(tag, csp);
                    }
                }
            }
            let mut file = match tokio::fs::File::open(&path).await {
                Ok(f) => f,
                Err(e) => {
                    return respond(Err(ApiError::internal(format!(
                        "open {}: {e}",
                        path.display()
                    ))));
                }
            };
            if start > 0 {
                if let Err(e) = file.seek(SeekFrom::Start(start)).await {
                    return respond(Err(ApiError::internal(format!(
                        "seek {}: {e}",
                        path.display()
                    ))));
                }
            }
            let body_stream = stream::unfold((file, length), |(mut f, rem)| async move {
                if rem == 0 {
                    return None;
                }
                let to_read = (rem.min(64 * 1024)) as usize;
                let mut buf = vec![0u8; to_read];
                match f.read(&mut buf).await {
                    Ok(0) => None,
                    Ok(n) => {
                        buf.truncate(n);
                        Some((
                            Ok::<Bytes, std::io::Error>(Bytes::from(buf)),
                            (f, rem - n as u64),
                        ))
                    }
                    Err(e) => Some((Err(e), (f, 0))),
                }
            });
            let mut resp = Response::new(Body::from_stream(body_stream));
            *resp.status_mut() =
                StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            if let Ok(cl) = HeaderValue::from_str(&length.to_string()) {
                resp.headers_mut().insert(header::CONTENT_LENGTH, cl);
            }
            apply_preview_headers(
                &mut resp,
                content_type,
                csp,
                content_disposition,
                accept_ranges,
                content_range,
                etag,
            );
            resp.extensions_mut().insert(SkipGzip);
            resp
        }
        Ok(crate::core::local_files::PreviewHttpPayload::RangeNotSatisfiable { total_len }) => {
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            if let Ok(hv) = HeaderValue::from_str(&format!("bytes */{total_len}")) {
                resp.headers_mut().insert(header::CONTENT_RANGE, hv);
            }
            resp
        }
        Err(e) => respond(Err(e)),
    }
}

fn opt_param<'a>(q: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    q.get(key).map(|s| s.trim()).filter(|s| !s.is_empty())
}

async fn list_memories(
    State(core): State<Core>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let r = async {
        let scope = match opt_param(&q, "scope") {
            Some(raw) => Some(MemoryScope::parse(raw).ok_or_else(|| {
                ApiError::bad_request(format!("invalid scope {raw:?} (use global|project|note)"))
            })?),
            None => None,
        };
        let source = match opt_param(&q, "source") {
            Some(raw) => Some(
                MemorySource::parse(raw)
                    .ok_or_else(|| ApiError::bad_request(format!("invalid source {raw:?}")))?,
            ),
            None => None,
        };
        let include_global = q
            .get("include_global")
            .map(|v| !matches!(v.trim(), "0" | "false" | "FALSE"))
            .unwrap_or(true);
        let limit = q
            .get("limit")
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(80)
            .clamp(1, 200);
        let offset = q
            .get("offset")
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mq = MemoryQuery {
            query: opt_param(&q, "q").map(str::to_string),
            scope,
            project: opt_param(&q, "project").map(str::to_string),
            tag: opt_param(&q, "tag").map(str::to_string),
            source,
            host: opt_param(&q, "host").map(str::to_string),
            include_archived: flag(&q, "include_archived"),
            include_global,
            limit,
            offset,
        };
        let c_mem = core.clone();
        let (items, stats) =
            tokio::task::spawn_blocking(move || c_mem.list_or_search_memories(mq, None, false))
                .await
                .map_err(|e| ApiError::internal(format!("list memories join: {e}")))??;
        let sync = core.memory_sync_status();
        serde_json::to_value(serde_json::json!({ "items": items, "stats": stats, "sync": sync }))
            .map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn create_memory(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let input: MemoryCreateInput = parse_body(&body)?;
        let (memory, deduplicated) = core.save_memory(input, None, None, false)?;
        serde_json::to_value(serde_json::json!({
            "memory": memory,
            "deduplicated": deduplicated,
        }))
        .map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn update_memory(State(core): State<Core>, Path(id): Path<String>, body: Bytes) -> Response {
    let r = async {
        let patch: MemoryUpdateInput = parse_body(&body)?;
        let memory = core.update_memory(&id, patch)?;
        serde_json::to_value(serde_json::json!({ "memory": memory }))
            .map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn delete_memory(
    State(core): State<Core>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let hard = q
        .get("hard")
        .map(|v| !matches!(v.trim(), "0" | "false" | "FALSE"))
        .unwrap_or(true);
    respond(core.forget_memory(&id, hard))
}

async fn export_memories(
    State(core): State<Core>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let scope = match opt_param(&q, "scope") {
        Some(raw) => match MemoryScope::parse(raw) {
            Some(s) => Some(s),
            None => return respond(Err(ApiError::bad_request(format!("invalid scope {raw:?}")))),
        },
        None => None,
    };
    let project = opt_param(&q, "project");
    let include_archived = flag(&q, "include_archived");
    match core.export_memories_markdown(scope, project, include_archived) {
        Ok(md) => {
            let mut resp = Response::new(Body::from(md));
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/markdown; charset=utf-8"),
            );
            resp.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"starfane-memories.md\""),
            );
            resp.headers_mut().insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            resp
        }
        Err(e) => respond(Err(e)),
    }
}

async fn scan_memory_import(State(core): State<Core>) -> Response {
    let r = tokio::task::spawn_blocking(move || core.scan_legacy_memories())
        .await
        .map_err(|e| ApiError::internal(e.to_string()))
        .and_then(|res| res)
        .and_then(|report| {
            serde_json::to_value(report).map_err(|e| ApiError::internal(e.to_string()))
        });
    respond(r)
}

async fn sync_memories(State(core): State<Core>) -> Response {
    let r = tokio::task::spawn_blocking(move || {
        let res = core.sync_local_native_memories()?;
        let sync = core.memory_sync_status();
        serde_json::to_value(serde_json::json!({
            "result": res,
            "sync": sync,
        }))
        .map_err(|e| ApiError::internal(e.to_string()))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))
    .and_then(|res| res);
    respond(r)
}

async fn apply_memory_import(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let req: MemoryImportApplyRequest = parse_body(&body)?;
        let res = tokio::task::spawn_blocking(move || {
            core.apply_legacy_memory_import(&req.candidate_ids, req.overwrite_updated)
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn pull_remote_memories(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let req: crate::core::memory::PullRemoteMemoryRequest = parse_body(&body)?;
        let res = core.pull_remote_memories(req).await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn export_memory_block(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let req: crate::core::memory::ExportManagedBlockRequest = parse_body(&body)?;
        let res = core.export_memory_managed_block(req).await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

#[derive(Deserialize, Default)]
struct SkillsInventoryQuery {
    #[serde(default)]
    refresh: Option<String>,
}

async fn skills_inventory(
    State(core): State<Core>,
    Query(q): Query<SkillsInventoryQuery>,
) -> Response {
    let force = q
        .refresh
        .as_deref()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let inv = core.skills_inventory(force).await;
    respond(serde_json::to_value(inv).map_err(|e| ApiError::internal(e.to_string())))
}

async fn diff_skill(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let req: crate::core::skills::SkillDiffRequest = parse_body(&body)?;
        let res = core.diff_skill(req).await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn sync_skill(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let req: crate::core::skills::SkillSyncRequest = parse_body(&body)?;
        let res = core.sync_skill(req).await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn get_skills_policy(State(core): State<Core>) -> Response {
    let policy = core.load_skills_policy();
    respond(serde_json::to_value(policy).map_err(|e| ApiError::internal(e.to_string())))
}

async fn put_skills_policy(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let req: crate::core::skills::SkillSyncPolicy = parse_body(&body)?;
        let saved = core.save_skills_policy(req)?;
        serde_json::to_value(saved).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

#[derive(Deserialize)]
struct TextBody {
    text: String,
}

async fn feishu_test(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: TextBody = parse_body(&body)?;
        core.handle(DaemonCommand::FeishuTest { text: b.text })
            .await
    };
    respond(r.await)
}

async fn list_hosts(State(core): State<Core>) -> Response {
    let hosts = core.hosts();
    respond(serde_json::to_value(hosts).map_err(|e| ApiError::internal(e.to_string())))
}

#[derive(Default, Deserialize)]
struct NetworkProbeQuery {
    #[serde(default)]
    refresh: Option<String>,
}

async fn network_probe(
    State(core): State<Core>,
    headers: HeaderMap,
    Query(q): Query<NetworkProbeQuery>,
) -> Response {
    let want_refresh = q
        .refresh
        .as_deref()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let is_readonly = core.config().web.auth_enabled && {
        let primary = core.web_token().as_bytes();
        let hdr_acc = header_token(&headers)
            .as_deref()
            .and_then(|t| core.access_gate().authorize_token(t.as_bytes(), primary));
        hdr_acc.or_else(|| cookie_access(&headers, &core)) == Some(TokenAccess::ReadOnly)
    };
    let force = want_refresh && !is_readonly;
    let r = async move {
        let rep = core.network_probe(force).await?;
        serde_json::to_value(rep).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

#[derive(Deserialize)]
struct RenameHostBody {
    display_name: String,
}

async fn rename_host(State(core): State<Core>, Path(id): Path<String>, body: Bytes) -> Response {
    let r = async {
        let b: RenameHostBody = parse_body(&body)?;
        let host = core.rename_host(&HostId::new(id), &b.display_name)?;
        serde_json::to_value(host).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn probe_host(State(core): State<Core>, Path(id): Path<String>) -> Response {
    let r = async {
        let outcome = core.probe_host(&id).await?;
        serde_json::to_value(outcome).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

fn is_readonly_request(core: &Core, headers: &HeaderMap) -> bool {
    core.config().web.auth_enabled && {
        let primary = core.web_token().as_bytes();
        let hdr_acc = header_token(headers)
            .as_deref()
            .and_then(|t| core.access_gate().authorize_token(t.as_bytes(), primary));
        hdr_acc.or_else(|| cookie_access(headers, core)) == Some(TokenAccess::ReadOnly)
    }
}

async fn list_host_configs(State(core): State<Core>, headers: HeaderMap) -> Response {
    if is_readonly_request(&core, &headers) {
        return forbidden("read-only token cannot inspect host configuration");
    }
    let views = core.list_node_config_views();
    respond(serde_json::to_value(views).map_err(|e| ApiError::internal(e.to_string())))
}

async fn list_ssh_candidates(State(core): State<Core>, headers: HeaderMap) -> Response {
    if is_readonly_request(&core, &headers) {
        return forbidden("read-only token cannot inspect local ssh config candidates");
    }
    let core_bg = core.clone();
    let r = tokio::task::spawn_blocking(move || core_bg.list_ssh_config_candidates())
        .await
        .map_err(|e| ApiError::internal(e.to_string()))
        .and_then(|list| serde_json::to_value(list).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

async fn preflight_host(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let input: crate::core::hosts_admin::HostMutationInput = parse_body(&body)?;
        let report = core.preflight_host_config(input).await?;
        serde_json::to_value(report).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn add_host(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let input: crate::core::hosts_admin::HostMutationInput = parse_body(&body)?;
        let res = core.add_host_config(input).await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn update_host(State(core): State<Core>, Path(id): Path<String>, body: Bytes) -> Response {
    let r = async {
        let input: crate::core::hosts_admin::HostMutationInput = parse_body(&body)?;
        let res = core.update_host_config(&id, input).await?;
        serde_json::to_value(res).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn delete_host(State(core): State<Core>, Path(id): Path<String>) -> Response {
    respond(core.delete_host_config(&id).await)
}

async fn pause_host_retry(State(core): State<Core>, Path(id): Path<String>) -> Response {
    let r = async {
        let rec = core.pause_host_retry(&id).await?;
        serde_json::to_value(rec).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn list_notifiers(State(core): State<Core>) -> Response {
    respond(Ok(core.notifiers_status_json()))
}

#[derive(Deserialize)]
struct CreateSyncBody {
    session_id: String,
    local_path: String,
    #[serde(default)]
    remote_path: Option<String>,
    #[serde(default)]
    extra_ignores: Vec<String>,
}

async fn list_syncs(State(core): State<Core>) -> Response {
    let ov = core.sync_overview().await;
    respond(serde_json::to_value(ov).map_err(|e| ApiError::internal(e.to_string())))
}

async fn create_sync(State(core): State<Core>, body: Bytes) -> Response {
    let r = async {
        let b: CreateSyncBody = parse_body(&body)?;
        let sid = b.session_id.trim();
        if sid.is_empty() {
            return Err(ApiError::bad_request("session_id cannot be empty"));
        }
        let snap = core
            .create_sync_for_session(
                &SessionId::new(sid),
                &b.local_path,
                b.remote_path.as_deref(),
                b.extra_ignores,
            )
            .await?;
        serde_json::to_value(snap).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn pause_sync(State(core): State<Core>, Path(id): Path<String>) -> Response {
    let r = core
        .pause_sync(&id)
        .await
        .and_then(|s| serde_json::to_value(s).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

async fn resume_sync(State(core): State<Core>, Path(id): Path<String>) -> Response {
    let r = core
        .resume_sync(&id)
        .await
        .and_then(|s| serde_json::to_value(s).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

async fn flush_sync(State(core): State<Core>, Path(id): Path<String>) -> Response {
    let r = core
        .flush_sync(&id)
        .await
        .and_then(|s| serde_json::to_value(s).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

async fn delete_sync(State(core): State<Core>, Path(id): Path<String>) -> Response {
    respond(core.delete_sync(&id).await)
}

async fn migrate_session_preflight(
    State(core): State<Core>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let r = async {
        let req: crate::migrate::MigratePreflightReq = parse_body(&body)?;
        let report = core.migrate_preflight(&SessionId::new(id), req).await?;
        serde_json::to_value(report).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn migrate_session(
    State(core): State<Core>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let r = async {
        let req: crate::migrate::MigrateSessionReq = parse_body(&body)?;
        let rec = core
            .start_session_migration(&SessionId::new(id), req)
            .await?;
        serde_json::to_value(rec).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

async fn list_migrations(State(core): State<Core>) -> Response {
    let jobs = core.list_migration_jobs();
    respond(serde_json::to_value(jobs).map_err(|e| ApiError::internal(e.to_string())))
}

async fn get_migration_job(State(core): State<Core>, Path(job_id): Path<String>) -> Response {
    let r = core
        .get_migration_job(&job_id)
        .and_then(|j| serde_json::to_value(j).map_err(|e| ApiError::internal(e.to_string())));
    respond(r)
}

async fn test_notifier(State(core): State<Core>, Path(id): Path<String>, body: Bytes) -> Response {
    let r = async {
        let b: TextBody = parse_body(&body)?;
        if let Some(notifier) = core.notify_router().get(&id) {
            let res = notifier.send_test(&b.text).await?;
            return Ok(serde_json::json!({
                "id": id,
                "kind": notifier.kind(),
                "result": res,
            }));
        }
        if id == crate::notify::DEFAULT_FEISHU_NOTIFIER_ID {
            return core
                .handle(DaemonCommand::FeishuTest { text: b.text })
                .await;
        }
        if core.notify_router().is_interactive(&id) {
            let res = core.test_im_notifier(&id, &b.text).await?;
            return Ok(serde_json::json!({
                "id": id,
                "interactive": true,
                "result": res,
            }));
        }
        Err(ApiError::not_found(format!("unknown notifier {id}")))
    };
    respond(r.await)
}

#[derive(Deserialize)]
struct BindNotifierBody {
    session: String,
}

async fn bind_notifier_session(
    State(core): State<Core>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let r = async {
        let b: BindNotifierBody = parse_body(&body)?;
        let target = core.bind_session_to_im(&id, &b.session)?;
        serde_json::to_value(target).map_err(|e| ApiError::internal(e.to_string()))
    };
    respond(r.await)
}

/// Maximum custom notification mute duration: 7 days (10,080 minutes).
pub const MAX_MUTE_MINUTES: u64 = 10_080;
const MAX_MUTE_MS: u64 = MAX_MUTE_MINUTES * 60_000;

#[derive(Deserialize)]
struct MuteBody {
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    minutes: Option<u64>,
    #[serde(default)]
    until_ms: Option<i64>,
    #[serde(default)]
    indefinite: bool,
}

fn resolve_mute_until(
    minutes: Option<u64>,
    until_ms: Option<i64>,
    indefinite: bool,
    now_ms: u64,
) -> Result<Option<u64>, ApiError> {
    if indefinite {
        return Ok(Some(crate::notify::INDEFINITE_MUTE_UNTIL_MS));
    }
    if let Some(raw_ts) = until_ms {
        if raw_ts == 0 {
            return Ok(None);
        }
        if raw_ts < 0 {
            return Err(ApiError::bad_request("until_ms must be >= 0"));
        }
        let ts = raw_ts as u64;
        if ts <= now_ms {
            return Err(ApiError::bad_request("until_ms must be in the future"));
        }
        if ts > now_ms.saturating_add(MAX_MUTE_MS) {
            return Err(ApiError::bad_request(
                "until_ms cannot exceed 7 days from now",
            ));
        }
        return Ok(Some(ts));
    }
    match minutes {
        Some(0) => Ok(None),
        Some(m) if m > MAX_MUTE_MINUTES => Err(ApiError::bad_request(format!(
            "minutes cannot exceed {MAX_MUTE_MINUTES} (7 days)"
        ))),
        Some(m) => Ok(Some(now_ms.saturating_add(m.saturating_mul(60_000)))),
        None => Err(ApiError::bad_request(
            "either minutes or until_ms is required",
        )),
    }
}

async fn notifiers_mute(State(core): State<Core>, body: Bytes) -> Response {
    let r = (|| {
        let b: MuteBody = parse_body(&body)?;
        let now_ms = id::now_ms();
        let until = resolve_mute_until(b.minutes, b.until_ms, b.indefinite, now_ms)?;
        let raw_target = b.target.as_deref().map(str::trim).unwrap_or("all");
        let target_label = if raw_target.is_empty() || raw_target.eq_ignore_ascii_case("all") {
            let _ = core.set_global_mute(until);
            "all".to_string()
        } else {
            let _ = core.set_channel_mute(raw_target, until)?;
            raw_target.to_string()
        };
        core.audit(
            "web",
            serde_json::json!({
                "action": "notifiers_mute",
                "target": target_label,
                "minutes": b.minutes,
                "until_ms": until,
                "indefinite": b.indefinite,
            }),
        );
        let snap = core.mute_snapshot();
        let ids = core.notify_router().list_ids();
        let details = core.notify_router().list_statuses(&snap, now_ms);
        let feishu_eff =
            snap.effective_mute_until(crate::notify::DEFAULT_FEISHU_NOTIFIER_ID, now_ms);
        Ok(serde_json::json!({
            "target": target_label,
            "muted_until_ms": until,
            "global_mute_until_ms": snap.global_mute_until_ms,
            "channel_mutes": snap.channel_mutes,
            "any_muted": snap.any_muted(now_ms),
            "feishu_muted_until_ms": feishu_eff,
            "notifiers": ids,
            "details": details,
        }))
    })();
    respond(r)
}

async fn feishu_mute(State(core): State<Core>, body: Bytes) -> Response {
    let r = (|| {
        let b: MuteBody = parse_body(&body)?;
        let now_ms = id::now_ms();
        let until = resolve_mute_until(b.minutes, b.until_ms, b.indefinite, now_ms)?;
        let snap = core.set_global_mute(until);
        core.audit(
            "web",
            serde_json::json!({"mute_minutes": b.minutes, "until_ms": until, "indefinite": b.indefinite}),
        );
        Ok(serde_json::json!({
            "feishu_muted_until_ms": until,
            "global_mute_until_ms": snap.global_mute_until_ms,
            "any_muted": snap.any_muted(now_ms),
        }))
    })();
    respond(r)
}

// ---------------------------------------------------------------------------
// Mobile QR & 6-Digit Short-Code Pairing
// ---------------------------------------------------------------------------

fn pairing_cookie(token: &str) -> Option<HeaderValue> {
    if token.is_empty() || token.bytes().any(|b| b <= 0x20 || b == b';') {
        return None;
    }
    HeaderValue::from_str(&format!(
        "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        crate::core::pairing::PAIR_COOKIE_MAX_AGE_SECS
    ))
    .ok()
}

async fn pair_create(State(core): State<Core>, headers: HeaderMap, body: Bytes) -> Response {
    let req: crate::core::pairing::PairCreateRequest = match parse_body(&body) {
        Ok(v) => v,
        Err(e) => return respond(Err(e)),
    };
    let host_hdr = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|s| s.eq_ignore_ascii_case("https"))
        .unwrap_or("http");
    let res = core
        .pairing()
        .create_ticket(
            req,
            core.config(),
            core.access_gate(),
            core.web_token(),
            host_hdr,
            scheme,
        )
        .await
        .and_then(|v| {
            serde_json::to_value(v).map_err(|e| ApiError::internal(format!("serialize: {e}")))
        });
    respond(res)
}

#[derive(Debug, Default, Deserialize)]
struct McpHttpQuery {
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    pane: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

fn non_empty_opt(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn header_opt(headers: &HeaderMap, name: &str) -> Option<String> {
    non_empty_opt(headers.get(name).and_then(|v| v.to_str().ok()))
}

async fn mcp_http_get() -> Response {
    let mut resp = StatusCode::METHOD_NOT_ALLOWED.into_response();
    resp.headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static("POST, DELETE"));
    resp
}

async fn mcp_http_delete() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

async fn mcp_http_post(
    State(core): State<Core>,
    Query(q): Query<McpHttpQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let agent_raw =
        non_empty_opt(q.agent.as_deref()).or_else(|| header_opt(&headers, "x-starfane-agent"));
    let agent = agent_raw
        .as_deref()
        .and_then(AgentKind::parse)
        .filter(|a| !a.is_shell())
        .unwrap_or(AgentKind::Agy);
    let host_raw =
        non_empty_opt(q.host.as_deref()).or_else(|| header_opt(&headers, "x-starfane-host"));
    let host_id = host_raw.filter(|h| h != LOCAL_HOST_ID).map(HostId::new);
    let pane = non_empty_opt(q.pane.as_deref())
        .or_else(|| header_opt(&headers, "x-starfane-pane"))
        .map(PaneId::new);
    let session_hint = non_empty_opt(q.session_id.as_deref())
        .or_else(|| header_opt(&headers, "x-starfane-session"))
        .map(SessionId::new);

    let msg: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return json_response(
                StatusCode::OK,
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": serde_json::Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                }),
            );
        }
    };

    let caller_env = crate::mcp::CallerEnv {
        cwd: None,
        pane,
        bind_token: None,
        pid_chain: Vec::new(),
        host_id,
        session_hint,
    };
    let handle = tokio::runtime::Handle::current();
    let res = tokio::task::spawn_blocking(move || {
        let mut srv = crate::mcp::McpServer::new(
            agent,
            caller_env,
            crate::mcp::CoreTransport::new(core, handle),
        );
        match msg {
            serde_json::Value::Array(items) => {
                if items.is_empty() {
                    return Some(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": serde_json::Value::Null,
                        "error": { "code": -32600, "message": "empty batch request" }
                    }));
                }
                let replies: Vec<serde_json::Value> = items
                    .into_iter()
                    .filter_map(|item| srv.handle_value(item))
                    .collect();
                if replies.is_empty() {
                    None
                } else {
                    Some(serde_json::Value::Array(replies))
                }
            }
            single => srv.handle_value(single),
        }
    })
    .await;

    match res {
        Ok(Some(reply)) => json_response(StatusCode::OK, reply),
        Ok(None) => StatusCode::ACCEPTED.into_response(),
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": serde_json::Value::Null,
                "error": { "code": -32603, "message": format!("internal error: {e}") }
            }),
        ),
    }
}

async fn pair_redeem(State(core): State<Core>, req: Request) -> Response {
    let headers = req.headers();
    if !host_ok(&core, headers) {
        return forbidden("host not allowed");
    }
    if !origin_ok(&core, headers) {
        return forbidden("cross-origin request rejected");
    }
    let client_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip())
        .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    let body = match axum::body::to_bytes(req.into_body(), 16 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return respond(Err(ApiError::bad_request(
                "request body too large (max 16 KiB)",
            )))
        }
    };
    let redeem_req: crate::core::pairing::PairRedeemRequest = match parse_body(&body) {
        Ok(v) => v,
        Err(e) => return respond(Err(e)),
    };
    match core.pairing().redeem_ticket(redeem_req, client_ip) {
        Ok(redeemed) => {
            let mut resp = json_response(
                StatusCode::OK,
                serde_json::json!({
                    "ok": true,
                    "data": {
                        "token": redeemed.token,
                        "scope": redeemed.scope,
                        "auth_enabled": redeemed.auth_enabled,
                    }
                }),
            );
            if redeemed.auth_enabled && !redeemed.token.is_empty() {
                if let Some(cookie) = pairing_cookie(&redeemed.token) {
                    resp.headers_mut().insert(header::SET_COOKIE, cookie);
                }
            }
            resp
        }
        Err(crate::core::pairing::PairRedeemError::BadRequest(msg)) => {
            respond(Err(ApiError::bad_request(msg)))
        }
        Err(crate::core::pairing::PairRedeemError::InvalidCredentials(msg)) => {
            respond(Err(ApiError::not_found(msg)))
        }
        Err(crate::core::pairing::PairRedeemError::TicketGone(msg)) => json_response(
            StatusCode::GONE,
            serde_json::json!({
                "ok": false,
                "error": { "code": "ticket_gone", "message": msg }
            }),
        ),
        Err(crate::core::pairing::PairRedeemError::TooManyRequests {
            retry_after_secs,
            message,
        }) => {
            let mut resp = json_response(
                StatusCode::TOO_MANY_REQUESTS,
                serde_json::json!({
                    "ok": false,
                    "error": {
                        "code": "too_many_requests",
                        "message": message,
                        "retry_after_secs": retry_after_secs,
                    }
                }),
            );
            if let Ok(hv) = HeaderValue::from_str(&retry_after_secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, hv);
            }
            resp
        }
    }
}

// ---------------------------------------------------------------------------
// SSE
// ---------------------------------------------------------------------------

struct EventStream {
    rx: mpsc::Receiver<Event>,
}

impl futures_core::Stream for EventStream {
    type Item = Result<Event, Infallible>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx).map(|o| o.map(Ok))
    }
}

fn to_sse(e: &crate::core::BroadcastEvent) -> Option<Event> {
    let data = e.sse_json()?;
    Some(
        Event::default()
            .id(e.seq().to_string())
            .event(e.event_name())
            .data(data),
    )
}

async fn events(State(core): State<Core>, headers: HeaderMap) -> Response {
    let last = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    // Subscribe before reading the replay buffer so nothing falls in between.
    let mut sub = core.subscribe();
    let mut shutdown_rx = core.subscribe_shutdown();
    let replay = last.map(|l| core.replay_since(l)).unwrap_or_default();
    let hello_data = serde_json::json!({
        "hello": true,
        "version": VERSION,
        "ui_hash": embedded_ui_hash(),
        "uptime_ms": id::now_ms().saturating_sub(core.started_ms()),
        "lang": core.config().web.effective_lang(),
    })
    .to_string();
    let (tx, rx) = mpsc::channel::<Event>(256);
    let sse_guard = core.register_sse_subscriber();
    tokio::spawn(async move {
        let _sse_guard = sse_guard;
        if *shutdown_rx.borrow_and_update() {
            let _ = tx
                .send(
                    Event::default()
                        .event("restarting")
                        .data("{\"reason\":\"shutdown\"}"),
                )
                .await;
            return;
        }
        // Emit fast retry cadence + build metadata on the very first SSE frame so browsers
        // detect version/UI changes immediately upon reconnect without waiting for `/api/health`.
        let hello_ev = Event::default()
            .retry(std::time::Duration::from_millis(800))
            .event("ping")
            .data(hello_data);
        if tx.send(hello_ev).await.is_err() {
            return;
        }
        let mut sent = last.unwrap_or(0);
        for e in replay {
            sent = sent.max(e.seq());
            let Some(ev) = to_sse(&e) else { continue };
            if tx.send(ev).await.is_err() {
                return;
            }
        }
        loop {
            tokio::select! {
                biased;
                _ = crate::core::wait_shutdown(&mut shutdown_rx) => {
                    let _ = tx
                        .send(
                            Event::default()
                                .event("restarting")
                                .data("{\"reason\":\"shutdown\"}"),
                        )
                        .await;
                    return;
                }
                recv = sub.recv() => {
                    match recv {
                        Ok(e) => {
                            if e.seq() <= sent && last.is_some() {
                                continue;
                            }
                            sent = sent.max(e.seq());
                            let Some(ev) = to_sse(&e) else { continue };
                            if tx.send(ev).await.is_err() {
                                return; // client went away
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            log::warn!("sse client lagged by {n} events");
                            let ev = Event::default().event("resync").data("{}");
                            if tx.send(ev).await.is_err() {
                                return;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => return,
                    }
                }
            }
        }
    });
    let mut resp = Sse::new(EventStream { rx })
        .keep_alive(
            KeepAlive::new()
                .interval(std::time::Duration::from_secs(15))
                .event(Event::default().event("ping").data("{}")),
        )
        .into_response();
    resp.headers_mut().insert(
        axum::http::header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn constant_time_eq() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }

    #[test]
    fn cookie_parsing() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("a=1; starfane_token=xyz; b=2"),
        );
        assert_eq!(cookie_token(&h).as_deref(), Some("xyz"));
        let mut h2 = HeaderMap::new();
        h2.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer tok"),
        );
        assert_eq!(header_token(&h2).as_deref(), Some("tok"));
    }

    #[test]
    fn embedded_assets_present() {
        assert!(INDEX_HTML.starts_with(b"<!doctype html>"));
        assert!(!APP_JS.is_empty());
        assert!(!APP_CSS.is_empty());
        assert!(LOGO_SVG.starts_with(b"<svg"));
        for (path, bytes, _) in EMBEDDED_ASSETS {
            assert!(!bytes.is_empty(), "embedded asset {path} is empty");
        }
        // Every JS module under web/js/ must be registered in EMBEDDED_ASSETS.
        let web_js_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/js");
        if web_js_dir.is_dir() {
            for entry in std::fs::read_dir(&web_js_dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("js") {
                    let name = path.file_name().unwrap().to_str().unwrap();
                    let rel = format!("js/{name}");
                    assert!(
                        EMBEDDED_ASSETS.iter().any(|(p, _, _)| *p == rel),
                        "web/js/{name} is missing from EMBEDDED_ASSETS"
                    );
                }
            }
        }
        // Traversal protection on relative asset paths
        assert!(safe_relative_asset_path("js/terminal.js").is_some());
        assert!(safe_relative_asset_path("../secret").is_none());
        assert!(safe_relative_asset_path("js/../secret").is_none());
        assert!(safe_relative_asset_path("a\\b").is_none());
        // ETag 304 conditional response works
        let etag = fnv1a_etag(APP_JS);
        let mut hdrs = HeaderMap::new();
        hdrs.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
        let resp = static_response(
            &hdrs,
            Bytes::from_static(APP_JS),
            "text/javascript; charset=utf-8",
        );
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);

        let zh_html = localize_index_html(Bytes::from_static(INDEX_HTML), false);
        assert!(std::str::from_utf8(&zh_html)
            .unwrap()
            .contains("<html lang=\"zh-CN\" data-lang=\"zh\">"));
        let en_html = localize_index_html(Bytes::from_static(INDEX_HTML), true);
        let en_str = std::str::from_utf8(&en_html).unwrap();
        assert!(en_str.contains("<html lang=\"en\" data-lang=\"en\">"));
        assert!(en_str.contains("<title>starfane · Control Plane</title>"));
    }

    #[test]
    fn web_optimistic_reconciliation_suite() {
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/web_optimistic.test.mjs");
        assert!(
            script.is_file(),
            "missing JS test suite: {}",
            script.display()
        );
        let out = std::process::Command::new("node")
            .arg("--test")
            .arg(&script)
            .output()
            .expect("node binary must be available to run web_optimistic.test.mjs");
        assert!(
            out.status.success(),
            "web_optimistic.test.mjs failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    #[test]
    fn easytier_tailscale_and_loopback_peer_ip_gate() {
        let parse = |s: &str| s.parse::<IpAddr>().unwrap();
        let et_only = crate::config::WebConfig {
            allow_easytier: true,
            easytier_cidrs: vec!["10.144.144.0/24".into()],
            allow_tailscale: false,
            ..crate::config::WebConfig::default()
        };
        let none_allowed = crate::config::WebConfig {
            allow_easytier: false,
            allow_tailscale: false,
            ..et_only.clone()
        };
        let ts_only = crate::config::WebConfig {
            allow_easytier: false,
            allow_tailscale: true,
            ..et_only.clone()
        };

        // Loopback always allowed regardless of overlay toggles
        assert!(is_allowed_peer_ip(parse("127.0.0.1"), &none_allowed));
        assert!(is_allowed_peer_ip(parse("127.0.0.1"), &et_only));
        assert!(is_allowed_peer_ip(parse("::1"), &none_allowed));
        assert!(is_allowed_peer_ip(parse("::ffff:127.0.0.1"), &et_only));

        // Option A: EasyTier allowed, Tailscale blocked
        assert!(is_allowed_peer_ip(parse("10.144.144.1"), &et_only));
        assert!(is_allowed_peer_ip(parse("10.144.144.2"), &et_only));
        assert!(is_allowed_peer_ip(parse("10.144.144.3"), &et_only));
        assert!(is_allowed_peer_ip(parse("::ffff:10.144.144.3"), &et_only));
        assert!(!is_allowed_peer_ip(parse("100.64.10.20"), &et_only));
        assert!(!is_allowed_peer_ip(parse("100.64.0.1"), &et_only));

        // EasyTier rejected when allow_easytier == false
        assert!(!is_allowed_peer_ip(parse("10.144.144.3"), &none_allowed));

        // Tailscale CGNAT (100.64.0.0/10) allowed when allow_tailscale == true
        assert!(is_allowed_peer_ip(parse("100.64.10.20"), &ts_only));
        assert!(is_allowed_peer_ip(parse("100.64.0.1"), &ts_only));
        assert!(is_allowed_peer_ip(parse("100.127.255.254"), &ts_only));
        assert!(is_allowed_peer_ip(parse("::ffff:100.64.10.20"), &ts_only));

        // LAN / neighbor subnets / public / out-of-range IPs strictly rejected
        for cfg in [&et_only, &ts_only] {
            assert!(!is_allowed_peer_ip(parse("192.168.1.5"), cfg));
            assert!(!is_allowed_peer_ip(parse("10.17.0.50"), cfg));
            assert!(!is_allowed_peer_ip(parse("10.144.145.1"), cfg));
            assert!(!is_allowed_peer_ip(parse("10.0.0.8"), cfg));
            assert!(!is_allowed_peer_ip(parse("172.16.0.5"), cfg));
            assert!(!is_allowed_peer_ip(parse("8.8.8.8"), cfg));
            assert!(!is_allowed_peer_ip(parse("100.63.255.255"), cfg));
            assert!(!is_allowed_peer_ip(parse("100.128.0.1"), cfg));
        }
    }

    #[test]
    fn custom_feishu_mute_validation() {
        let now = 1_700_000_000_000u64;
        assert_eq!(resolve_mute_until(Some(0), None, false, now).unwrap(), None);
        assert_eq!(
            resolve_mute_until(Some(45), None, false, now).unwrap(),
            Some(now + 45 * 60_000)
        );
        assert_eq!(
            resolve_mute_until(Some(MAX_MUTE_MINUTES), None, false, now).unwrap(),
            Some(now + MAX_MUTE_MS)
        );
        assert!(resolve_mute_until(Some(MAX_MUTE_MINUTES + 1), None, false, now).is_err());

        let future = now + 3_600_000;
        assert_eq!(
            resolve_mute_until(None, Some(future as i64), false, now).unwrap(),
            Some(future)
        );
        assert_eq!(resolve_mute_until(None, Some(0), false, now).unwrap(), None);
        assert!(resolve_mute_until(None, Some(-1), false, now).is_err());
        assert!(resolve_mute_until(None, Some(now as i64), false, now).is_err());
        assert!(resolve_mute_until(None, Some((now - 1) as i64), false, now).is_err());
        assert!(
            resolve_mute_until(None, Some((now + MAX_MUTE_MS + 1) as i64), false, now).is_err()
        );
        assert!(resolve_mute_until(None, None, false, now).is_err());
        assert_eq!(
            resolve_mute_until(None, None, true, now).unwrap(),
            Some(crate::notify::INDEFINITE_MUTE_UNTIL_MS)
        );
    }

    #[tokio::test]
    async fn async_user_font_and_web_dir_asset_loading() {
        let root = std::env::temp_dir().join(format!("starfane-web-fs-{}", id::new_id("T")));
        let font_dir = root.join("fonts");
        let web_dir = root.join("web");
        tokio::fs::create_dir_all(&font_dir).await.unwrap();
        tokio::fs::create_dir_all(web_dir.join("js")).await.unwrap();

        // Empty font dir -> false / None
        assert!(!has_user_term_font_in_dir(&font_dir).await);
        assert!(load_user_term_font_from_dir(&font_dir).await.is_none());

        // Empty file ignored by both probe and loader; valid ttf loaded; woff2 takes precedence over ttf.
        tokio::fs::write(font_dir.join("terminal.woff2"), b"")
            .await
            .unwrap();
        assert!(!has_user_term_font_in_dir(&font_dir).await);
        assert!(load_user_term_font_from_dir(&font_dir).await.is_none());

        tokio::fs::write(font_dir.join("terminal.ttf"), b"TTFDATA")
            .await
            .unwrap();
        assert!(has_user_term_font_in_dir(&font_dir).await);
        let (bytes, mime) = load_user_term_font_from_dir(&font_dir).await.unwrap();
        assert_eq!(bytes.as_ref(), b"TTFDATA");
        assert_eq!(mime, "font/ttf");

        tokio::fs::write(font_dir.join("terminal.woff2"), b"WOFF2DATA")
            .await
            .unwrap();
        let (bytes, mime) = load_user_term_font_from_dir(&font_dir).await.unwrap();
        assert_eq!(bytes.as_ref(), b"WOFF2DATA");
        assert_eq!(mime, "font/woff2");

        // `--web-dir` async load_asset: custom file served, missing logo.svg falls back to embedded, missing file -> None
        tokio::fs::write(web_dir.join("js/custom.js"), b"export const ok = 1;")
            .await
            .unwrap();
        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: Some(web_dir.clone()),
            foreground: true,
        })
        .unwrap();

        let js_asset = load_asset(&core, "js/custom.js").await.unwrap();
        assert_eq!(js_asset.bytes.as_ref(), b"export const ok = 1;");
        assert_eq!(js_asset.ctype, "text/javascript; charset=utf-8");

        let logo_asset = load_asset(&core, "logo.svg").await.unwrap();
        assert_eq!(logo_asset.bytes.as_ref(), LOGO_SVG);
        assert_eq!(logo_asset.ctype, "image/svg+xml");

        assert!(load_asset(&core, "missing.js").await.is_none());
        assert!(load_asset(&core, "../fonts/terminal.woff2").await.is_none());

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn sse_endpoint_streams_output_event_and_preserves_manifest() {
        let root = std::env::temp_dir().join(format!("starfane-web-sse-{}", id::new_id("T")));
        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        // Preserve @mobile-ui's manifest.webmanifest embedded asset & MIME type.
        let manifest_asset = load_asset(&core, "manifest.webmanifest").await.unwrap();
        assert_eq!(manifest_asset.ctype, "application/manifest+json");
        assert!(!manifest_asset.bytes.is_empty());

        // Publish a DaemonEvent::Output into replay buffer, then consume it via /api/events SSE.
        core.publish_output(
            SessionId::new("mac-xiling:tmux-%39"),
            Some(5),
            Some(6),
            vec![serde_json::json!({"role": "assistant", "text": "hello sse"})],
            Some("live...".into()),
            None,
            false,
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(core.clone());
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        // Use our peer_client::PeerSseSubscriber to read the real /api/events stream!
        let sub = crate::peer_client::PeerSseSubscriber::new(format!("http://{addr}"), None)
            .with_host_override(Some(format!("127.0.0.1:{}", core.config().web.port)))
            .with_initial_last_event_id(Some("0".into()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = sub.spawn(tx);

        let frame = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .expect("timed out waiting for SSE output frame")
            .expect("SSE channel closed");
        assert_eq!(frame.event, "output");
        assert_eq!(frame.id.as_deref(), Some("1"));
        let decoded = frame.parse_daemon_event().unwrap();
        match decoded {
            DaemonEvent::Output {
                seq,
                session_id,
                start_seq,
                total_messages,
                appended_messages,
                live_tail,
                dirty,
                ..
            } => {
                assert_eq!(seq, 1);
                assert_eq!(session_id.as_str(), "mac-xiling:tmux-%39");
                assert_eq!(start_seq, Some(5));
                assert_eq!(total_messages, Some(6));
                assert_eq!(appended_messages.len(), 1);
                assert_eq!(appended_messages[0]["text"], "hello sse");
                assert_eq!(live_tail.as_deref(), Some("live..."));
                assert!(!dirty);
            }
            other => panic!("expected DaemonEvent::Output, got {other:?}"),
        }

        drop(rx);
        handle.abort();
        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn health_includes_stable_embedded_ui_hash() {
        let h1 = embedded_ui_hash();
        let h2 = embedded_ui_hash();
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 16);
        assert!(
            h1.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "expected 16-char lowercase hex digest, got {h1:?}"
        );

        let root = std::env::temp_dir().join(format!("starfane-web-health-{}", id::new_id("T")));
        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(core.clone());
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let req =
            format!("GET /api/health HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        server.abort();

        let resp_str = String::from_utf8_lossy(&raw);
        let (_, body) = resp_str.split_once("\r\n\r\n").expect("http response body");
        let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["data"]["ui_hash"], h1);

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn sse_emits_hello_ping_with_ui_hash_and_restarting_on_shutdown() {
        let root = std::env::temp_dir().join(format!("starfane-web-sse-shut-{}", id::new_id("T")));
        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_core = core.clone();
        let mut server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });

        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let req = format!(
            "GET /api/events HTTP/1.1\r\nHost: {host_hdr}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();

        let mut reader = BufReader::new(stream);
        let mut head = String::new();
        loop {
            let n = reader.read_line(&mut head).await.unwrap();
            assert!(n > 0, "unexpected EOF reading SSE headers");
            if head.ends_with("\r\n\r\n") || head.ends_with("\n\n") {
                break;
            }
        }
        assert!(head.contains("200 OK"), "unexpected SSE head:\n{head}");

        let mut hello_block = String::new();
        let deadline = std::time::Duration::from_secs(2);
        tokio::time::timeout(deadline, async {
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.unwrap();
                assert!(n > 0, "unexpected EOF before hello SSE frame");
                hello_block.push_str(&line);
                if line == "\n" || line == "\r\n" {
                    if hello_block.contains("event: ping") {
                        break;
                    }
                    hello_block.clear();
                }
            }
        })
        .await
        .expect("timed out waiting for initial SSE hello ping");

        assert!(
            hello_block.contains("retry: 800"),
            "expected retry: 800 in hello frame:\n{hello_block}"
        );
        assert!(
            hello_block.contains(embedded_ui_hash()),
            "expected embedded_ui_hash in hello frame:\n{hello_block}"
        );
        assert!(
            hello_block.contains("\"hello\":true"),
            "expected hello:true in hello frame:\n{hello_block}"
        );

        core.request_shutdown();

        let mut rest = String::new();
        tokio::time::timeout(std::time::Duration::from_millis(800), async {
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.unwrap();
                if n == 0 {
                    break;
                }
                rest.push_str(&line);
            }
        })
        .await
        .expect("timed out waiting for SSE restarting frame + EOF on shutdown");
        assert!(
            rest.contains("event: restarting") && rest.contains("\"reason\":\"shutdown\""),
            "expected restarting frame on shutdown, got:\n{rest}"
        );

        drop(reader);
        let srv_res = tokio::time::timeout(std::time::Duration::from_millis(800), &mut server)
            .await
            .expect("web::serve_with_listener did not gracefully shut down promptly")
            .expect("server join failed");
        assert!(srv_res.is_ok(), "unexpected server error: {srv_res:?}");

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn state_endpoint_includes_ui_hash_and_uptime() {
        let root = std::env::temp_dir().join(format!("starfane-web-state-{}", id::new_id("T")));
        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let state_val = core.state_json().await;
        assert_eq!(state_val["ui_hash"], embedded_ui_hash());
        assert!(state_val["uptime_ms"].as_u64().is_some());

        // Inject a synthetic session with recent_turns and verify `/api/state` projects it out,
        // `/api/state?include_recent_turns=1` keeps it, and `/api/sessions/{id}/metrics` hydrates it.
        let sid = SessionId::new("metrics-proj-test-1");
        let mut metrics = SessionMetrics {
            context_used_tokens: Some(12_000),
            context_window_tokens: Some(200_000),
            context_used_pct: Some(6.0),
            tps: Some(55.0),
            ttft_ms: Some(1_100),
            avg_ttft_ms: Some(1_100),
            last_output_tokens: Some(110),
            last_duration_ms: Some(2_000),
            total_input_tokens: Some(12_000),
            total_output_tokens: Some(110),
            total_cache_read_tokens: None,
            recent_turns: vec![TurnMetricSample {
                ts_ms: 1_700_000_000_000,
                ttft_ms: Some(1_100),
                tps: Some(55.0),
                output_tokens: Some(110),
                duration_ms: Some(2_000),
            }],
            recent_turn_count: 0,
            valid_ttft_turn_count: 0,
            source: "transcript".into(),
            updated_ms: 1_700_000_000_000,
        };
        metrics.populate_turn_counts();
        core.update_session_record_for_test(SessionRecord {
            session_id: sid.clone(),
            agent: AgentKind::Claude,
            custom_agent: None,
            pane: None,
            pane_resolution: PaneResolution::Unknown,
            cwd: Some("/tmp".into()),
            git_root: None,
            model: None,
            effort: None,
            state: SessionState::Idle,
            state_since_ms: 1,
            last_event_id: None,
            last_event_ms: 1,
            last_message: None,
            last_error: None,
            parent_session_id: None,
            is_subagent: false,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: None,
            tmux_label: None,
            discovered_only: false,
            transcript_path: None,
            metrics: Some(metrics),
            host_id: None,
            host_display_name: None,
            mux_kind: None,
            resume_id: None,
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        });

        let app = router(core.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);
        let srv = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (st1, r_summary) = send_test_http(addr, &host_hdr, "GET", "/api/state", None).await;
        assert_eq!(st1, 200);
        let sess_sum = r_summary["data"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["session_id"] == sid.as_str())
            .unwrap();
        assert!(sess_sum["metrics"].get("recent_turns").is_none());
        assert_eq!(sess_sum["metrics"]["recent_turn_count"], 1);
        assert_eq!(sess_sum["metrics"]["valid_ttft_turn_count"], 1);

        let (st2, r_full) = send_test_http(
            addr,
            &host_hdr,
            "GET",
            "/api/state?include_recent_turns=1",
            None,
        )
        .await;
        assert_eq!(st2, 200);
        let sess_full = r_full["data"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["session_id"] == sid.as_str())
            .unwrap();
        assert_eq!(
            sess_full["metrics"]["recent_turns"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let (st3, r_detail) = send_test_http(
            addr,
            &host_hdr,
            "GET",
            &format!("/api/sessions/{}/metrics", sid.as_str()),
            None,
        )
        .await;
        assert_eq!(st3, 200);
        assert_eq!(
            r_detail["data"]["recent_turns"].as_array().unwrap().len(),
            1
        );
        assert_eq!(r_detail["data"]["recent_turns"][0]["ttft_ms"], 1_100);

        srv.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    async fn send_test_http(
        addr: std::net::SocketAddr,
        host_hdr: &str,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (u16, serde_json::Value) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let payload = body.unwrap_or("");
        let req = if body.is_some() {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {host_hdr}\r\nOrigin: http://{host_hdr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            )
        } else {
            format!("{method} {path} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n")
        };
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let resp_str = String::from_utf8_lossy(&raw);
        let (head, resp_body) = resp_str
            .split_once("\r\n\r\n")
            .expect("http response split");
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .expect("http status code");
        let parsed: serde_json::Value = serde_json::from_str(resp_body).unwrap();
        (status, parsed)
    }

    #[tokio::test]
    async fn quota_routes_are_lazy_and_validate_inputs() {
        let root = std::env::temp_dir().join(format!("starfane-web-quota-{}", id::new_id("T")));
        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.paths.agy = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);

        // GET /api/quota must return cached/idle state without running agy subprocesses.
        let (st, snap) = send_test_http(addr, &host_hdr, "GET", "/api/quota", None).await;
        assert_eq!(st, 200);
        assert_eq!(snap["ok"], true);
        assert_eq!(snap["data"]["host_id"], "local");
        assert!(snap["data"]["updated_ms"].is_null());
        let agents = snap["data"]["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 4);
        assert_eq!(agents[0]["agent"], "agy");
        assert_eq!(agents[0]["status"], "idle");
        assert_eq!(agents[0]["supported"], true);
        assert_eq!(agents[1]["agent"], "claude");
        assert_eq!(agents[1]["status"], "not_implemented");
        assert_eq!(agents[1]["supported"], false);
        assert_eq!(agents[2]["agent"], "codex");
        assert_eq!(agents[2]["status"], "idle");
        assert_eq!(agents[2]["supported"], true);
        assert_eq!(agents[3]["agent"], "dsh");
        assert_eq!(agents[3]["status"], "idle");
        assert_eq!(agents[3]["supported"], true);

        let (st_bad_perm, bad_perm) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sessions/spawn",
            Some(r#"{"agent":"dsh","permission_mode":"invalid-mode"}"#),
        )
        .await;
        assert_eq!(st_bad_perm, 400);
        assert_eq!(bad_perm["ok"], false);

        // Input validation on GET
        let (st_dsh_get, dsh_get) =
            send_test_http(addr, &host_hdr, "GET", "/api/quota?agent=dsh", None).await;
        assert_eq!(st_dsh_get, 200);
        assert_eq!(dsh_get["data"]["agents"][0]["agent"], "dsh");

        let (st_bad_ag, bad_ag) =
            send_test_http(addr, &host_hdr, "GET", "/api/quota?agent=invalid", None).await;
        assert_eq!(st_bad_ag, 400);
        assert_eq!(bad_ag["ok"], false);

        let (st_shell, _) =
            send_test_http(addr, &host_hdr, "GET", "/api/quota?agent=shell", None).await;
        assert_eq!(st_shell, 400);

        let (st_bad_host, _) =
            send_test_http(addr, &host_hdr, "GET", "/api/quota?host=no-such-host", None).await;
        assert_eq!(st_bad_host, 404);

        // Stub agent refresh returns not_implemented without running subprocesses
        let (st_claude, claude_resp) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/quota/refresh",
            Some(r#"{"agent":"claude"}"#),
        )
        .await;
        assert_eq!(st_claude, 200);
        assert_eq!(claude_resp["ok"], true);
        let c_agents = claude_resp["data"]["agents"].as_array().unwrap();
        assert_eq!(c_agents.len(), 1);
        assert_eq!(c_agents[0]["agent"], "claude");
        assert_eq!(c_agents[0]["status"], "not_implemented");

        // Input validation on POST
        let (st_post_bad_ag, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/quota/refresh",
            Some(r#"{"agent":"bad-agent"}"#),
        )
        .await;
        assert_eq!(st_post_bad_ag, 400);

        let (st_post_bad_host, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/quota/refresh",
            Some(r#"{"host_id":"no-such-host","agent":"agy"}"#),
        )
        .await;
        assert_eq!(st_post_bad_host, 404);

        // Reset-credit endpoint validates agent, host, and control chars before spawning subprocesses.
        let (st_rc_claude, rc_claude) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/quota/reset-credit",
            Some(r#"{"agent":"claude"}"#),
        )
        .await;
        assert_eq!(st_rc_claude, 400);
        assert!(rc_claude["error"]["message"]
            .as_str()
            .unwrap()
            .contains("only supported for codex"));

        let (st_rc_bad_host, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/quota/reset-credit",
            Some(r#"{"host_id":"no-such-host","agent":"codex"}"#),
        )
        .await;
        assert_eq!(st_rc_bad_host, 404);

        let (st_rc_ctrl, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/quota/reset-credit",
            Some("{\"agent\":\"codex\",\"credit_id\":\"bad\\nid\"}"),
        )
        .await;
        assert_eq!(st_rc_ctrl, 400);

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn state_exposes_agent_policies_and_host_metadata_and_spawn_enforces_allowlist() {
        use crate::config::{AgentHostPolicy, NodeConfig, NodeKindConfig, StarfaneConfig};

        let root = std::env::temp_dir().join(format!("starfane-web-policy-{}", id::new_id("T")));
        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        cfg.discovery.auto_suspend_idle_mins = 30;
        cfg.nodes = vec![
            NodeConfig {
                id: "vps-ssh".into(),
                kind: NodeKindConfig::Ssh,
                ssh_target: "root@vps-ssh".into(),
                auto_suspend_idle_mins: Some(15),
                ..NodeConfig::default()
            },
            NodeConfig {
                id: "peer-tun".into(),
                kind: NodeKindConfig::Peer,
                ssh_target: "mac-tun".into(),
                endpoints: vec!["http://127.0.0.1:1".into()],
                ..NodeConfig::default()
            },
            NodeConfig {
                id: "peer-http".into(),
                kind: NodeKindConfig::Peer,
                endpoints: vec!["http://127.0.0.1:2".into()],
                ..NodeConfig::default()
            },
        ];
        cfg.agents.claude = AgentHostPolicy {
            default_host: Some("vps-ssh".into()),
            allowed_hosts: vec!["vps-ssh".into()],
        };
        cfg.agents.codex = AgentHostPolicy {
            default_host: Some("local".into()),
            allowed_hosts: Vec::new(),
        };
        cfg.validate().unwrap();

        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);

        let (st, resp) = send_test_http(addr, &host_hdr, "GET", "/api/state", None).await;
        assert_eq!(st, 200);
        assert_eq!(resp["ok"], true);
        let data = &resp["data"];
        assert_eq!(data["agent_policies"]["claude"]["default_host"], "vps-ssh");
        assert_eq!(
            data["agent_policies"]["claude"]["allowed_hosts"],
            serde_json::json!(["vps-ssh"])
        );
        assert_eq!(data["agent_policies"]["codex"]["default_host"], "local");
        assert_eq!(
            data["agent_policies"]["codex"]["allowed_hosts"],
            serde_json::json!([])
        );
        assert!(data["agent_policies"]["agy"]["default_host"].is_null());

        let hosts = data["hosts"].as_array().unwrap();
        let find_host = |id: &str| {
            hosts
                .iter()
                .find(|h| h["id"].as_str() == Some(id))
                .expect(id)
        };
        let local_h = find_host("local");
        assert!(local_h.get("has_ssh_target").is_none());
        assert_eq!(local_h["auto_suspend_idle_mins"], 30);

        let ssh_h = find_host("vps-ssh");
        assert_eq!(ssh_h["has_ssh_target"], true);
        assert_eq!(ssh_h["auto_suspend_idle_mins"], 15);

        let peer_tun_h = find_host("peer-tun");
        assert_eq!(peer_tun_h["has_ssh_target"], true);
        assert!(peer_tun_h.get("auto_suspend_idle_mins").is_none());

        let peer_http_h = find_host("peer-http");
        assert!(peer_http_h.get("has_ssh_target").is_none());
        assert!(peer_http_h.get("auto_suspend_idle_mins").is_none());

        // POST /api/sessions/spawn rejects disallowed host with 400 BadRequest.
        let (st_spawn, spawn_resp) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sessions/spawn",
            Some(r#"{"agent":"claude","host_id":"local"}"#),
        )
        .await;
        assert_eq!(st_spawn, 400);
        assert_eq!(spawn_resp["ok"], false);
        assert!(spawn_resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("[agents.claude].allowed_hosts"));

        // POST /api/sessions/spawn validates Codex service_tier values and agent support.
        let (st_bad_tier, bad_tier_resp) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sessions/spawn",
            Some(r#"{"agent":"codex","service_tier":"warp"}"#),
        )
        .await;
        assert_eq!(st_bad_tier, 400);
        assert!(bad_tier_resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("invalid service_tier"));

        let (st_non_codex_tier, non_codex_tier_resp) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sessions/spawn",
            Some(r#"{"agent":"claude","service_tier":"ultrafast"}"#),
        )
        .await;
        assert_eq!(st_non_codex_tier, 400);
        assert!(non_codex_tier_resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("only supported for codex"));

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    fn mk_sync_test_session(
        id: &str,
        host_id: Option<&str>,
        cwd: &str,
        state: SessionState,
        is_subagent: bool,
    ) -> SessionRecord {
        SessionRecord {
            session_id: SessionId::new(id),
            agent: AgentKind::Claude,
            custom_agent: None,
            pane: Some(PaneId::new(match host_id {
                Some(h) => format!("{h}:%1"),
                None => "%1".to_string(),
            })),
            pane_resolution: PaneResolution::Env,
            cwd: Some(cwd.to_string()),
            git_root: None,
            model: None,
            effort: None,
            state,
            state_since_ms: 1_000,
            last_event_id: None,
            last_event_ms: 1_000,
            last_message: None,
            last_error: None,
            parent_session_id: is_subagent.then(|| SessionId::new("parent")),
            is_subagent,
            subagent_count: 0,
            active_subagents: 0,
            stage: None,
            unread_inbox: 0,
            confidence: Confidence::Exact,
            tmux_target: Some("agent:0.0".into()),
            tmux_label: Some("agent-0".into()),
            discovered_only: false,
            transcript_path: None,
            metrics: None,
            host_id: host_id.map(HostId::new),
            host_display_name: None,
            mux_kind: Some("tmux".into()),
            resume_id: Some("res-1".into()),
            suspended_at_ms: None,
            recovery: None,
            service_tier: None,
            agy_orchestrator: None,
            rollover_from: None,
            rollover_to: None,
        }
    }

    #[tokio::test]
    async fn sync_routes_validate_and_degrade_gracefully_without_mutagen() {
        use crate::config::{NodeConfig, NodeKindConfig, StarfaneConfig};

        let root =
            std::env::temp_dir().join(format!("starfane-web-sync-missing-{}", id::new_id("T")));
        let local_proj = root.join("local-proj");
        std::fs::create_dir_all(&local_proj).unwrap();

        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.paths.mutagen = "/nonexistent-mutagen-cli-for-test".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        cfg.nodes = vec![
            NodeConfig {
                id: "vps-ssh".into(),
                kind: NodeKindConfig::Ssh,
                ssh_target: "root@vps-ssh".into(),
                ..NodeConfig::default()
            },
            NodeConfig {
                id: "peer-http".into(),
                kind: NodeKindConfig::Peer,
                endpoints: vec!["http://127.0.0.1:2".into()],
                ..NodeConfig::default()
            },
        ];
        cfg.validate().unwrap();

        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        {
            let mut st = crate::core::lock(&core.inner.state);
            st.sessions.insert(
                SessionId::new("local-s"),
                mk_sync_test_session("local-s", None, "/tmp/local", SessionState::Idle, false),
            );
            st.sessions.insert(
                SessionId::new("peer-http:s1"),
                mk_sync_test_session(
                    "peer-http:s1",
                    Some("peer-http"),
                    "/remote/p",
                    SessionState::Idle,
                    false,
                ),
            );
            st.sessions.insert(
                SessionId::new("vps-ssh:sub"),
                mk_sync_test_session(
                    "vps-ssh:sub",
                    Some("vps-ssh"),
                    "/remote/p",
                    SessionState::Idle,
                    true,
                ),
            );
            st.sessions.insert(
                SessionId::new("vps-ssh:ended"),
                mk_sync_test_session(
                    "vps-ssh:ended",
                    Some("vps-ssh"),
                    "/remote/p",
                    SessionState::Ended,
                    false,
                ),
            );
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);

        let (st_get, ov) = send_test_http(addr, &host_hdr, "GET", "/api/sync", None).await;
        assert_eq!(st_get, 200);
        assert_eq!(ov["ok"], true);
        assert_eq!(ov["data"]["available"], false);
        assert!(ov["data"]["version"].is_null());
        assert_eq!(ov["data"]["syncs"], serde_json::json!([]));

        let local_str = local_proj.to_string_lossy().into_owned();
        let (st_404, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sync",
            Some(&format!(
                r#"{{"session_id":"missing","local_path":"{local_str}"}}"#
            )),
        )
        .await;
        assert_eq!(st_404, 404);

        let (st_local, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sync",
            Some(&format!(
                r#"{{"session_id":"local-s","local_path":"{local_str}"}}"#
            )),
        )
        .await;
        assert_eq!(st_local, 400);

        let (st_peer, peer_err) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sync",
            Some(&format!(
                r#"{{"session_id":"peer-http:s1","local_path":"{local_str}"}}"#
            )),
        )
        .await;
        assert_eq!(st_peer, 400);
        assert!(peer_err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ssh_target"));

        let (st_sub, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sync",
            Some(&format!(
                r#"{{"session_id":"vps-ssh:sub","local_path":"{local_str}"}}"#
            )),
        )
        .await;
        assert_eq!(st_sub, 400);

        let (st_end, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sync",
            Some(&format!(
                r#"{{"session_id":"vps-ssh:ended","local_path":"{local_str}"}}"#
            )),
        )
        .await;
        assert_eq!(st_end, 400);

        let (st_p404, _) =
            send_test_http(addr, &host_hdr, "POST", "/api/sync/nope/pause", Some("{}")).await;
        assert_eq!(st_p404, 404);
        let (st_d404, _) = send_test_http(addr, &host_hdr, "DELETE", "/api/sync/nope", None).await;
        assert_eq!(st_d404, 404);

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn sync_routes_lifecycle_and_shared_endpoint_guards() {
        use crate::config::{NodeConfig, NodeKindConfig, StarfaneConfig};
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("starfane-web-sync-live-{}", id::new_id("T")));
        let local_proj = root.join("proj");
        std::fs::create_dir_all(&local_proj).unwrap();
        let log_file = root.join("mutagen.log");
        let list_file = root.join("mutagen-list.json");
        std::fs::write(&list_file, "[]").unwrap();

        // Fake mutagen CLI supporting `version`, `sync create`, `sync list`, `sync pause`,
        // `sync resume`, `sync flush`, and `sync terminate`.
        let fake_mutagen = root.join("mutagen-fake.sh");
        let script = format!(
            r#"#!/bin/sh
echo "$@" >> "{log}"
case "$1" in
  version)
    echo "0.18.1"
    exit 0
    ;;
  sync)
    sub="$2"
    case "$sub" in
      list)
        cat "{list}"
        exit 0
        ;;
      create|pause|resume|flush|terminate)
        exit 0
        ;;
    esac
    ;;
esac
exit 1
"#,
            log = log_file.display(),
            list = list_file.display(),
        );
        std::fs::write(&fake_mutagen, script).unwrap();
        std::fs::set_permissions(&fake_mutagen, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.paths.mutagen = fake_mutagen.to_string_lossy().into_owned();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        cfg.nodes = vec![NodeConfig {
            id: "vps-ssh".into(),
            kind: NodeKindConfig::Ssh,
            ssh_target: "root@vps-ssh".into(),
            ..NodeConfig::default()
        }];
        cfg.validate().unwrap();

        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let s1 = SessionId::new("vps-ssh:tmux-%1");
        let s2 = SessionId::new("vps-ssh:tmux-%2");
        {
            let mut st = crate::core::lock(&core.inner.state);
            st.sessions.insert(
                s1.clone(),
                mk_sync_test_session(
                    s1.as_str(),
                    Some("vps-ssh"),
                    "/root/repo",
                    SessionState::Idle,
                    false,
                ),
            );
            st.sessions.insert(
                s2.clone(),
                mk_sync_test_session(
                    s2.as_str(),
                    Some("vps-ssh"),
                    "/root/repo",
                    SessionState::Idle,
                    false,
                ),
            );
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);

        let local_str = local_proj.to_string_lossy().into_owned();
        let id1 = crate::sync::normalize_sync_name(s1.as_str());
        let id2 = crate::sync::normalize_sync_name(s2.as_str());
        std::fs::write(
            &list_file,
            serde_json::json!([
                {
                    "identifier": "mut-1",
                    "name": id1,
                    "status": "watching",
                    "paused": false,
                    "alpha": { "path": local_str },
                    "beta": { "path": "/root/repo", "host": "root@vps-ssh", "protocol": "ssh" }
                }
            ])
            .to_string(),
        )
        .unwrap();

        let (st_create, created) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sync",
            Some(&format!(
                r#"{{"session_id":"{}","local_path":"{}"}}"#,
                s1.as_str(),
                local_str
            )),
        )
        .await;
        assert_eq!(st_create, 200);
        assert_eq!(created["data"]["id"], id1);
        assert_eq!(created["data"]["status"], "synced");

        // Duplicate sync for the same session returns 409 Conflict.
        let (st_dup, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sync",
            Some(&format!(
                r#"{{"session_id":"{}","local_path":"{}"}}"#,
                s1.as_str(),
                local_str
            )),
        )
        .await;
        assert_eq!(st_dup, 409);

        // GET /api/sync returns available + version + 1 sync.
        let (st_ov, ov) = send_test_http(addr, &host_hdr, "GET", "/api/sync", None).await;
        assert_eq!(st_ov, 200);
        assert_eq!(ov["data"]["available"], true);
        assert_eq!(ov["data"]["version"], "0.18.1");
        assert_eq!(ov["data"]["syncs"].as_array().unwrap().len(), 1);

        // Pause / Resume / Flush routes.
        std::fs::write(
            &list_file,
            serde_json::json!([
                {
                    "identifier": "mut-1",
                    "name": id1,
                    "status": "paused",
                    "paused": true,
                    "alpha": { "path": local_str },
                    "beta": { "path": "/root/repo", "host": "root@vps-ssh", "protocol": "ssh" }
                }
            ])
            .to_string(),
        )
        .unwrap();
        let (st_pause, p_resp) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            &format!("/api/sync/{id1}/pause"),
            Some("{}"),
        )
        .await;
        assert_eq!(st_pause, 200);
        assert_eq!(p_resp["data"]["paused"], true);
        assert_eq!(p_resp["data"]["status"], "paused");

        // Simulate paused_by_suspend flag and verify manual resume clears it.
        crate::core::lock(&core.inner.state)
            .syncs
            .get_mut(&id1)
            .unwrap()
            .paused_by_suspend = true;
        std::fs::write(
            &list_file,
            serde_json::json!([
                {
                    "identifier": "mut-1",
                    "name": id1,
                    "status": "watching",
                    "paused": false,
                    "alpha": { "path": local_str },
                    "beta": { "path": "/root/repo", "host": "root@vps-ssh", "protocol": "ssh" }
                }
            ])
            .to_string(),
        )
        .unwrap();
        let (st_res, r_resp) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            &format!("/api/sync/{id1}/resume"),
            Some("{}"),
        )
        .await;
        assert_eq!(st_res, 200);
        assert_eq!(r_resp["data"]["paused_by_suspend"], false);
        assert!(!crate::core::lock(&core.inner.state).syncs[&id1].paused_by_suspend);

        let (st_flush, f_resp) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            &format!("/api/sync/{id1}/flush"),
            Some("{}"),
        )
        .await;
        assert_eq!(st_flush, 200);
        assert_eq!(f_resp["data"]["id"], id1);

        // Bind second live session `s2` to the SAME local+remote directory.
        let (st_create2, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sync",
            Some(&format!(
                r#"{{"session_id":"{}","local_path":"{}"}}"#,
                s2.as_str(),
                local_str
            )),
        )
        .await;
        assert_eq!(st_create2, 200);

        // Shared-endpoint suspend guard: suspending `s1` MUST NOT pause while `s2` is Idle!
        std::fs::write(&log_file, "").unwrap();
        core.pause_session_syncs_on_suspend(&s1).await;
        let log_shared_susp = std::fs::read_to_string(&log_file).unwrap();
        assert!(
            !log_shared_susp.contains("sync pause"),
            "shared live session must block pause: {log_shared_susp}"
        );
        assert!(!crate::core::lock(&core.inner.state).syncs[&id1].paused_by_suspend);

        // Once `s2` is Suspended, suspending `s1` DOES pause `id1` and sets `paused_by_suspend`.
        crate::core::lock(&core.inner.state)
            .sessions
            .get_mut(&s2)
            .unwrap()
            .state = SessionState::Suspended;
        core.pause_session_syncs_on_suspend(&s1).await;
        let log_sole_susp = std::fs::read_to_string(&log_file).unwrap();
        assert!(log_sole_susp.contains(&format!("sync pause {id1}")));
        assert!(crate::core::lock(&core.inner.state).syncs[&id1].paused_by_suspend);

        // Shared-endpoint delete/close guard: deleting `id1` while `id2` exists must NOT terminate Mutagen!
        std::fs::write(&log_file, "").unwrap();
        let (st_del1, del1) =
            send_test_http(addr, &host_hdr, "DELETE", &format!("/api/sync/{id1}"), None).await;
        assert_eq!(st_del1, 200);
        assert_eq!(del1["data"]["deleted"], true);
        assert_eq!(del1["data"]["terminated_mutagen"], false);
        assert!(!std::fs::read_to_string(&log_file)
            .unwrap()
            .contains("sync terminate"));

        // Deleting the last sync `id2` DOES terminate Mutagen!
        let (st_del2, del2) =
            send_test_http(addr, &host_hdr, "DELETE", &format!("/api/sync/{id2}"), None).await;
        assert_eq!(st_del2, 200);
        assert_eq!(del2["data"]["deleted"], true);
        assert_eq!(del2["data"]["terminated_mutagen"], true);
        assert!(std::fs::read_to_string(&log_file)
            .unwrap()
            .contains(&format!("sync terminate {id2}")));

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn migration_routes_preflight_validation_and_job_lookup() {
        let root = std::env::temp_dir().join(format!(
            "starfane-web-mig-{}",
            starfane_proto::id::new_id("T")
        ));
        let proj = root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let proj_str = proj.to_string_lossy().into_owned();

        let mut cfg = crate::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        cfg.agents.claude.allowed_hosts = vec!["local".into(), "peer-http".into()];
        cfg.nodes = vec![
            crate::config::NodeConfig {
                id: "peer-http".into(),
                kind: crate::config::NodeKindConfig::Peer,
                endpoints: vec!["http://127.0.0.1:9".into()],
                ..crate::config::NodeConfig::default()
            },
            crate::config::NodeConfig {
                id: "peer-blocked".into(),
                kind: crate::config::NodeKindConfig::Peer,
                endpoints: vec!["http://127.0.0.1:9".into()],
                ..crate::config::NodeConfig::default()
            },
        ];
        cfg.validate().unwrap();

        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let s_ok = SessionId::new("s-claude-ok");
        let s_shell = SessionId::new("s-shell-bad");
        let s_sub = SessionId::new("s-sub-bad");
        {
            let mut st = crate::core::lock(&core.inner.state);
            st.sessions.insert(
                s_ok.clone(),
                mk_sync_test_session(s_ok.as_str(), None, &proj_str, SessionState::Idle, false),
            );
            let mut shell_rec =
                mk_sync_test_session(s_shell.as_str(), None, &proj_str, SessionState::Idle, false);
            shell_rec.agent = AgentKind::Shell;
            st.sessions.insert(s_shell.clone(), shell_rec);
            st.sessions.insert(
                s_sub.clone(),
                mk_sync_test_session(s_sub.as_str(), None, &proj_str, SessionState::Idle, true),
            );
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);
        let app = router(core.clone());
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 404 unknown session
        let (st_missing, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sessions/does-not-exist/migrate/preflight",
            Some(r#"{"target_host":"peer-http"}"#),
        )
        .await;
        assert_eq!(st_missing, 404);

        // 400 shell session
        let (st_shell, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            &format!("/api/sessions/{}/migrate/preflight", s_shell.as_str()),
            Some(r#"{"target_host":"peer-http"}"#),
        )
        .await;
        assert_eq!(st_shell, 400);

        // 400 subagent session
        let (st_sub, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            &format!("/api/sessions/{}/migrate/preflight", s_sub.as_str()),
            Some(r#"{"target_host":"peer-http"}"#),
        )
        .await;
        assert_eq!(st_sub, 400);

        // 200 valid preflight to allowed HTTP peer host
        let (st_ok, pf_ok) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            &format!("/api/sessions/{}/migrate/preflight", s_ok.as_str()),
            Some(r#"{"target_host":"peer-http"}"#),
        )
        .await;
        assert_eq!(st_ok, 200);
        assert_eq!(pf_ok["ok"], true);
        assert_eq!(pf_ok["data"]["agent_allowed_on_target"], true);
        assert_eq!(pf_ok["data"]["can_native"], false);
        assert_eq!(pf_ok["data"]["default_mode"], "handoff");

        // Disallowed host: preflight reports agent_allowed_on_target=false, POST /migrate returns 400.
        let (st_pf_blk, pf_blk) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            &format!("/api/sessions/{}/migrate/preflight", s_ok.as_str()),
            Some(r#"{"target_host":"peer-blocked"}"#),
        )
        .await;
        assert_eq!(st_pf_blk, 200);
        assert_eq!(pf_blk["data"]["agent_allowed_on_target"], false);

        let (st_mig_blk, mig_blk) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            &format!("/api/sessions/{}/migrate", s_ok.as_str()),
            Some(r#"{"target_host":"peer-blocked","mode":"handoff","code_sync":"none"}"#),
        )
        .await;
        assert_eq!(st_mig_blk, 400);
        assert!(mig_blk["error"]["message"]
            .as_str()
            .unwrap()
            .contains("allowed_hosts"));

        // Offline host rejection before spawning job.
        {
            let mut st = crate::core::lock(&core.inner.state);
            if let Some(h) = st.hosts.get_mut(&HostId::new("peer-http")) {
                h.status = HostStatus::Offline;
                h.error = Some("connection refused".into());
            }
        }
        let (st_offline, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            &format!("/api/sessions/{}/migrate", s_ok.as_str()),
            Some(r#"{"target_host":"peer-http","mode":"handoff","code_sync":"none"}"#),
        )
        .await;
        assert_eq!(st_offline, 503);

        // GET /api/migrations + GET /api/migrations/{id} + eviction cap (64).
        let (st_empty, empty_list) =
            send_test_http(addr, &host_hdr, "GET", "/api/migrations", None).await;
        assert_eq!(st_empty, 200);
        assert_eq!(empty_list["data"].as_array().unwrap().len(), 0);

        let (st_missing_job, _) =
            send_test_http(addr, &host_hdr, "GET", "/api/migrations/missing-job", None).await;
        assert_eq!(st_missing_job, 404);

        for i in 0..70u64 {
            let rec = crate::migrate::MigrateJobRecord {
                job_id: format!("M-{i:03}"),
                source_session_id: s_ok.clone(),
                source_host: HostId::new(LOCAL_HOST_ID),
                target_host: HostId::new("peer-http"),
                target_dir: proj_str.clone(),
                agent: AgentKind::Claude,
                mode: crate::migrate::MigrateMode::Handoff,
                code_sync: crate::migrate::CodeSyncMode::None,
                status: crate::migrate::MigrateJobStatus::Done,
                current_stage: crate::migrate::MigrateStage::VerifyTarget,
                steps: Vec::new(),
                target_session_id: None,
                target_pane_id: None,
                target_tmux_target: None,
                resume_id: None,
                warnings: Vec::new(),
                error: None,
                created_ms: 1_000 + i,
                updated_ms: 2_000 + i,
            };
            core.store_migration_job(&rec);
        }

        let (st_list, list_resp) =
            send_test_http(addr, &host_hdr, "GET", "/api/migrations", None).await;
        assert_eq!(st_list, 200);
        let jobs = list_resp["data"].as_array().unwrap();
        assert_eq!(jobs.len(), 64);
        assert_eq!(jobs[0]["job_id"], "M-069");

        let (st_one, one_resp) =
            send_test_http(addr, &host_hdr, "GET", "/api/migrations/M-069", None).await;
        assert_eq!(st_one, 200);
        assert_eq!(one_resp["data"]["job_id"], "M-069");

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn session_seen_route_handles_payload_empty_body_blocking_and_404() {
        let root = std::env::temp_dir().join(format!(
            "starfane-web-seen-{}",
            starfane_proto::id::new_id("T")
        ));
        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        cfg.notify.watch_window_secs = 90;

        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let mut s_idle = mk_sync_test_session(
            "s-seen-idle",
            None,
            "/tmp/seen-a",
            SessionState::Idle,
            false,
        );
        s_idle.state_since_ms = 1_000;

        let mut s_empty = mk_sync_test_session(
            "s-seen-empty",
            None,
            "/tmp/seen-b",
            SessionState::Idle,
            false,
        );
        s_empty.state_since_ms = 2_500;

        let mut s_perm = mk_sync_test_session(
            "vps-ssh:s-seen-perm",
            Some("vps-ssh"),
            "/tmp/seen-c",
            SessionState::NeedsPermission,
            false,
        );
        s_perm.state_since_ms = 3_000;

        {
            let mut st = crate::core::lock(&core.inner.state);
            st.sessions
                .insert(s_idle.session_id.clone(), s_idle.clone());
            st.sessions
                .insert(s_empty.session_id.clone(), s_empty.clone());
            st.sessions
                .insert(s_perm.session_id.clone(), s_perm.clone());
            st.pending_away_notices.insert(
                s_idle.session_id.clone(),
                crate::core::state::PendingAwayItem {
                    session: s_idle.clone(),
                    notice: crate::notice::Notice {
                        key: "k-seen-1".into(),
                        kind: crate::notice::NoticeKind::TurnComplete,
                        title: "done".into(),
                        body_md: "body".into(),
                        pipeline_id: None,
                        session_id: Some(s_idle.session_id.clone()),
                        review_id: None,
                        actions: Vec::new(),
                        binding_form: Vec::new(),
                        reply_session: None,
                        target_chat_override: None,
                        interactive_prompt: None,
                    },
                    due_ms: 999_999,
                },
            );
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);

        // 1. 200 with explicit payload suppresses pending away item.
        let (st1, r1) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sessions/s-seen-idle/seen",
            Some(r#"{"seen_state_since_ms":1000,"watching":true}"#),
        )
        .await;
        assert_eq!(st1, 200);
        assert_eq!(r1["ok"], true);
        assert_eq!(r1["data"]["ok"], true);
        assert_eq!(r1["data"]["seen_state_since_ms"], 1_000);
        assert_eq!(r1["data"]["suppressed_pending"], true);
        assert_eq!(r1["data"]["watching"], true);
        assert!(crate::core::lock(&core.inner.state)
            .pending_away_notices
            .is_empty());

        // 2. 200 with `{}` defaults watching=true and seen_state_since_ms=cur.state_since_ms.
        let (st2, r2) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sessions/s-seen-empty/seen",
            Some("{}"),
        )
        .await;
        assert_eq!(st2, 200);
        assert_eq!(r2["data"]["seen_state_since_ms"], 2_500);
        assert_eq!(r2["data"]["watching"], true);

        // 3. 200 with truly empty body (b"").
        let (st3, r3) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sessions/s-seen-empty/seen",
            Some(""),
        )
        .await;
        assert_eq!(st3, 200);
        assert_eq!(r3["data"]["seen_state_since_ms"], 2_500);
        assert_eq!(r3["data"]["watching"], true);

        // 4. NeedsPermission refreshes watching without advancing web_seen_turns.
        let (st4, r4) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sessions/vps-ssh:s-seen-perm/seen",
            Some(r#"{"seen_state_since_ms":3000,"watching":true}"#),
        )
        .await;
        assert_eq!(st4, 200);
        assert!(r4["data"]["seen_state_since_ms"].is_null());
        assert_eq!(r4["data"]["suppressed_pending"], false);
        assert_eq!(r4["data"]["watching"], true);
        assert!(core.user_watching(&s_perm).await);

        // 5. 404 unknown session.
        let (st404, r404) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sessions/does-not-exist/seen",
            Some("{}"),
        )
        .await;
        assert_eq!(st404, 404);
        assert_eq!(r404["ok"], false);

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn dismiss_all_feishu_unread_route_clears_unread_and_keeps_approvals() {
        let root = std::env::temp_dir().join(format!(
            "starfane-web-dismiss-unread-{}",
            starfane_proto::id::new_id("T")
        ));
        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;

        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let mut s_u1 =
            mk_sync_test_session("s-unread-1", None, "/tmp/u1", SessionState::Idle, false);
        s_u1.state_since_ms = 1_000;
        let mut s_u2 =
            mk_sync_test_session("s-unread-2", None, "/tmp/u2", SessionState::Idle, false);
        s_u2.state_since_ms = 2_000;
        let mut s_perm = mk_sync_test_session(
            "s-perm-keep",
            None,
            "/tmp/perm",
            SessionState::NeedsPermission,
            false,
        );
        s_perm.state_since_ms = 3_000;

        {
            let mut st = crate::core::lock(&core.inner.state);
            st.sessions.insert(s_u1.session_id.clone(), s_u1.clone());
            st.sessions.insert(s_u2.session_id.clone(), s_u2.clone());
            st.sessions
                .insert(s_perm.session_id.clone(), s_perm.clone());
            let pid = PipelineId::new("P-APPROVE-1");
            st.pipelines.insert(
                pid.clone(),
                PipelineSpec {
                    v: PROTO_VERSION,
                    id: pid,
                    playbook: PlaybookKind::Feature,
                    goal: "ship fix".into(),
                    status: PipelineStatus::AwaitingBindingConfirm,
                    created_ms: 500,
                    updated_ms: 500,
                    project: ProjectRef {
                        root: "/tmp/perm".into(),
                        base_branch: None,
                        worktree: WorktreeMode::Auto,
                    },
                    source: PipelineSource {
                        via: Via::Web,
                        utterance: None,
                        operator: None,
                    },
                    options: PipelineOptions::default(),
                    feishu_thread: None,
                    stages: Vec::new(),
                },
            );
        }

        assert!(core.escalate_feishu_unread_to_inbox(
            &s_u1.session_id,
            1_000,
            "om_w1",
            1_100,
            Some("u1".into()),
        ));
        assert!(core.escalate_feishu_unread_to_inbox(
            &s_u2.session_id,
            2_000,
            "om_w2",
            2_100,
            Some("u2".into()),
        ));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);

        let (st_dismiss, r_dismiss) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/attention/feishu-unread/dismiss-all",
            Some("{}"),
        )
        .await;
        assert_eq!(st_dismiss, 200);
        assert_eq!(r_dismiss["ok"], true);
        assert_eq!(r_dismiss["data"]["dismissed"], 2);

        let (st_state, r_state) = send_test_http(addr, &host_hdr, "GET", "/api/state", None).await;
        assert_eq!(st_state, 200);
        let attention = r_state["data"]["attention"].as_array().unwrap();
        assert!(!attention
            .iter()
            .any(|it| it["kind"] == attention::FEISHU_UNREAD));
        assert!(attention
            .iter()
            .any(|it| it["kind"] == attention::BINDING_CONFIRM));
        assert!(attention
            .iter()
            .any(|it| it["kind"] == attention::BLOCKED
                && it["session_id"] == s_perm.session_id.as_str()));

        let (st_again, r_again) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/attention/feishu-unread/dismiss-all",
            Some(""),
        )
        .await;
        assert_eq!(st_again, 200);
        assert_eq!(r_again["data"]["dismissed"], 0);

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tmux_backups_status_and_host_backup_routes_work() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "starfane-web-bk-status-{}",
            starfane_proto::id::new_id("T")
        ));
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_tmux = bin_dir.join("tmux");
        std::fs::write(&fake_tmux, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_tmux, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = fake_tmux.to_string_lossy().into_owned();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        cfg.nodes = vec![crate::config::NodeConfig {
            id: "mac-xiling".into(),
            display_name: Some("Mac Xiling".into()),
            kind: crate::config::NodeKindConfig::Ssh,
            ssh_target: "xiling@mac".into(),
            auto_restore_on_reboot: true,
            ..crate::config::NodeConfig::default()
        }];

        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let local_snap = starfane_tmux::TmuxBackupSnapshot {
            v: starfane_tmux::BACKUP_VERSION,
            created_ms: 1_760_100_000_000,
            active_session: Some("main".into()),
            sessions: vec![starfane_tmux::SavedSession {
                name: "main".into(),
                active_window_index: 0,
                windows: vec![starfane_tmux::SavedWindow {
                    index: 0,
                    name: "agy".into(),
                    layout: String::new(),
                    active: true,
                    panes: vec![starfane_tmux::SavedPane {
                        index: 0,
                        cwd: "/tmp/proj".into(),
                        command: "agy".into(),
                        active: true,
                        agent: Some(AgentKind::Agy),
                        resume_id: Some("agy-uuid-1".into()),
                        model: None,
                        effort: Some("high".into()),
                        suspended: true,
                    }],
                }],
            }],
            zellij_sessions: Vec::new(),
        };
        starfane_tmux::save_snapshot_to_dir(&core.tmux_backups_dir(), &local_snap, 5, true)
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);

        let (st_status, r_status) =
            send_test_http(addr, &host_hdr, "GET", "/api/tmux/backups/status", None).await;
        assert_eq!(st_status, 200);
        assert_eq!(r_status["ok"], true);
        let hosts = r_status["data"]["hosts"].as_array().unwrap();
        assert_eq!(hosts.len(), 2);
        let local_entry = hosts.iter().find(|h| h["host_id"] == "local").unwrap();
        assert_eq!(local_entry["has_snapshot"], true);
        assert_eq!(local_entry["session_count"], 1);
        assert_eq!(local_entry["resumable_agent_count"], 1);
        assert_eq!(local_entry["suspended_agent_count"], 1);
        assert_eq!(local_entry["reboot_restore_recommended"], true);
        let remote_entry = hosts.iter().find(|h| h["host_id"] == "mac-xiling").unwrap();
        assert_eq!(remote_entry["auto_restore_on_reboot"], true);
        assert_eq!(remote_entry["has_snapshot"], false);

        // `GET /api/tmux/backups?host_id=local` returns saved snapshot list, while invalid host_id fails 400.
        let (st_list, r_list) = send_test_http(
            addr,
            &host_hdr,
            "GET",
            "/api/tmux/backups?host_id=local",
            None,
        )
        .await;
        assert_eq!(st_list, 200);
        assert_eq!(r_list["data"]["backups"].as_array().unwrap().len(), 1);

        let (st_bad, _) = send_test_http(
            addr,
            &host_hdr,
            "GET",
            "/api/tmux/backups?host_id=../secret",
            None,
        )
        .await;
        assert_eq!(st_bad, 400);

        // `POST /api/tmux/restore` with `dry_run: true` and `restore_mode: "active"` works cleanly.
        let (st_dry, r_dry) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/tmux/restore",
            Some(r#"{"host_id":"local","restore_mode":"active","dry_run":true}"#),
        )
        .await;
        assert_eq!(st_dry, 200);
        assert_eq!(r_dry["data"]["dry_run"], true);
        assert_eq!(
            r_dry["data"]["resumed_agents"][0]["restored_suspended"],
            false
        );

        let (st_bad_mode, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/tmux/restore",
            Some(r#"{"host_id":"local","restore_mode":"bogus","dry_run":true}"#),
        )
        .await;
        assert_eq!(st_bad_mode, 400);

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn recovery_and_file_routes_enforce_validation_and_boundaries() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = std::env::temp_dir().join(format!(
            "starfane_rec_files_http_{}_{}",
            std::process::id(),
            id::now_ms()
        ));
        let ws = root.join("ws");
        let remote_home = root.join("remote-home");
        let remote_ws = remote_home.join("Work/IELTS");
        tokio::fs::create_dir_all(&ws).await.unwrap();
        tokio::fs::create_dir_all(&remote_ws).await.unwrap();
        let sample = ws.join("notes.md");
        tokio::fs::write(&sample, "# Hello\nLine two <tag>\n")
            .await
            .unwrap();
        let remote_sample = remote_ws.join("server.py");
        tokio::fs::write(&remote_sample, "import os\nprint('<remote>')\n")
            .await
            .unwrap();

        let fake_ssh = root.join("fake-ssh.sh");
        let ssh_script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"-O\" ] && [ \"$2\" = \"exit\" ]; then exit 0; fi\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"--\" ]; then shift; break; fi\n  shift\ndone\nexport HOME=\"{}\"\nexec /bin/sh -c \"$1\"\n",
            remote_home.display()
        );
        tokio::fs::write(&fake_ssh, ssh_script).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.paths.agy = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        cfg.nodes = vec![crate::config::NodeConfig {
            id: "mac-xiling".into(),
            display_name: Some("mac-xiling".into()),
            kind: crate::config::NodeKindConfig::Ssh,
            enabled: true,
            ssh_target: "xiling@mac-xiling".into(),
            ssh_bin: fake_ssh.to_string_lossy().into_owned(),
            ..crate::config::NodeConfig::default()
        }];
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let mut rem_sess = mk_sync_test_session(
            "tmux-%46",
            Some("mac-xiling"),
            &remote_ws.display().to_string(),
            SessionState::Idle,
            false,
        );
        rem_sess.host_display_name = Some("mac-xiling".into());
        {
            let mut st = crate::core::lock(&core.inner.state);
            st.sessions
                .insert(rem_sess.session_id.clone(), rem_sess.clone());
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);

        // Recovery routes return 404 on unknown session cleanly.
        let (st_rec_404, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sessions/no-such-sid/recovery/continue",
            Some("{}"),
        )
        .await;
        assert_eq!(st_rec_404, 404);
        let (st_can_404, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sessions/no-such-sid/recovery/cancel",
            Some("{}"),
        )
        .await;
        assert_eq!(st_can_404, 404);

        // /api/files/options succeeds for local temp workspace file and rejects /etc/passwd with 422.
        let enc = crate::core::local_files::encode_uri_component(&sample.display().to_string());
        let (st_opt, r_opt) = send_test_http(
            addr,
            &host_hdr,
            "GET",
            &format!("/api/files/options?path={enc}"),
            None,
        )
        .await;
        assert_eq!(st_opt, 200);
        assert_eq!(r_opt["data"]["is_remote"], false);
        assert!(r_opt["data"]["options"].as_array().unwrap().len() >= 2);

        if std::path::Path::new("/etc/passwd").exists() {
            let (st_forb, _) = send_test_http(
                addr,
                &host_hdr,
                "GET",
                "/api/files/options?path=/etc/passwd",
                None,
            )
            .await;
            assert_eq!(st_forb, 422);
        }

        // /api/files/open rejects non-whitelisted app IDs with 400.
        let (st_bad_app, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/files/open",
            Some(
                &serde_json::json!({
                    "path": sample.display().to_string(),
                    "app_id": "evil_shell"
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(st_bad_app, 400);

        // /api/files/view returns 200 escaped HTML preview with CSP & line highlight.
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /api/files/view?path={enc}&line=2 HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let raw_resp = String::from_utf8_lossy(&raw);
        assert!(raw_resp.starts_with("HTTP/1.1 200 OK"), "{raw_resp}");
        assert!(raw_resp.contains("&lt;tag&gt;"), "{raw_resp}");
        assert!(raw_resp.contains("id=\"L2\" class=\"hl\""), "{raw_resp}");

        // Remote SSH session /api/files/options returns IDE Remote-SSH URLs + view_url + download_url,
        // and rejects /etc/passwd with 422 GateRejected.
        let rem_sid_enc =
            crate::core::local_files::encode_uri_component(rem_sess.session_id.as_str());
        let rem_file_enc = crate::core::local_files::encode_uri_component(&format!(
            "file://{}#L2",
            remote_sample.display()
        ));
        let (st_rem_opt, r_rem_opt) = send_test_http(
            addr,
            &host_hdr,
            "GET",
            &format!("/api/files/options?path={rem_file_enc}&session_id={rem_sid_enc}"),
            None,
        )
        .await;
        assert_eq!(st_rem_opt, 200);
        assert_eq!(r_rem_opt["data"]["is_remote"], true);
        assert_eq!(r_rem_opt["data"]["ssh_target"], "xiling@mac-xiling");
        assert!(r_rem_opt["data"]["vscode_remote_url"]
            .as_str()
            .unwrap()
            .starts_with("vscode://vscode-remote/ssh-remote+xiling@mac-xiling/"));
        assert!(r_rem_opt["data"]["cursor_remote_url"]
            .as_str()
            .unwrap()
            .starts_with("cursor://vscode-remote/ssh-remote+xiling@mac-xiling/"));
        assert!(r_rem_opt["data"]["view_url"]
            .as_str()
            .unwrap()
            .contains(&format!("session_id={rem_sid_enc}")));
        assert!(r_rem_opt["data"]["download_url"].is_string());

        if std::path::Path::new("/etc/passwd").exists() {
            let (st_rem_forb, _) = send_test_http(
                addr,
                &host_hdr,
                "GET",
                &format!("/api/files/options?path=/etc/passwd&session_id={rem_sid_enc}"),
                None,
            )
            .await;
            assert_eq!(st_rem_forb, 422);
        }

        // Remote /api/files/view streams escaped HTML with [mac-xiling] badge and L2 highlight.
        let rem_raw_enc =
            crate::core::local_files::encode_uri_component(&remote_sample.display().to_string());
        let mut rstream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let rreq = format!(
            "GET /api/files/view?path={rem_raw_enc}&line=2&session_id={rem_sid_enc} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n"
        );
        rstream.write_all(rreq.as_bytes()).await.unwrap();
        let mut rraw = Vec::new();
        rstream.read_to_end(&mut rraw).await.unwrap();
        let rresp = String::from_utf8_lossy(&rraw);
        assert!(rresp.starts_with("HTTP/1.1 200 OK"), "{rresp}");
        assert!(rresp.contains("[mac-xiling]"), "{rresp}");
        assert!(rresp.contains("&lt;remote&gt;"), "{rresp}");
        assert!(rresp.contains("id=\"L2\" class=\"hl\""), "{rresp}");

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn memory_routes_crud_fts5_export_and_readonly_403() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = std::env::temp_dir().join(format!(
            "starfane_mem_http_{}_{}",
            std::process::id(),
            id::now_ms()
        ));
        tokio::fs::create_dir_all(&root).await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.paths.agy = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.port = addr.port();
        cfg.web.auth_enabled = true;
        cfg.web.scoped_tokens = vec![crate::config::ScopedTokenConfig {
            label: "viewer".into(),
            token: "ro-viewer-token".into(),
            token_env: String::new(),
            read_only: true,
        }];
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        let admin_token = core.web_token().to_string();

        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", addr.port());

        async fn http_with_token(
            addr: SocketAddr,
            host_hdr: &str,
            token: &str,
            method: &str,
            path: &str,
            body: Option<&str>,
        ) -> (u16, String, String) {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let b = body.unwrap_or_default();
            let mut req = format!(
                "{method} {path} HTTP/1.1\r\nHost: {host_hdr}\r\nAuthorization: Bearer {token}\r\nOrigin: http://{host_hdr}\r\nConnection: close\r\n"
            );
            if !b.is_empty() {
                req.push_str(&format!(
                    "Content-Type: application/json\r\nContent-Length: {}\r\n",
                    b.len()
                ));
            }
            req.push_str("\r\n");
            req.push_str(b);
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            let text = String::from_utf8_lossy(&raw).into_owned();
            let (head, rest) = text.split_once("\r\n\r\n").unwrap();
            let status: u16 = head
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            (status, head.to_string(), rest.to_string())
        }

        // Read-only token may GET /api/memories, MUST get 403 on write endpoints & import scan/apply.
        let (ro_get_st, _, _) = http_with_token(
            addr,
            &host_hdr,
            "ro-viewer-token",
            "GET",
            "/api/memories",
            None,
        )
        .await;
        assert_eq!(ro_get_st, 200);
        for (method, path, body) in [
            (
                "POST",
                "/api/memories",
                Some(r#"{"title":"x","content":"y"}"#),
            ),
            ("POST", "/api/memories/sync", Some("{}")),
            ("POST", "/api/memories/import/scan", Some("{}")),
            (
                "POST",
                "/api/memories/import/apply",
                Some(r#"{"candidate_ids":["imp-1"]}"#),
            ),
        ] {
            let (st, _, _) =
                http_with_token(addr, &host_hdr, "ro-viewer-token", method, path, body).await;
            assert_eq!(st, 403, "expected 403 for readonly on {method} {path}");
        }

        // Admin creates memory via POST /api/memories.
        let create_payload = serde_json::json!({
            "scope": "project",
            "project": "workflow",
            "title": "统一记忆 FTS5 规则",
            "content": "存在 starfane.db 并支持中文双字检索。",
            "tags": ["memory", "sqlite"],
            "pinned": true
        })
        .to_string();
        let (st_c, _, body_c) = http_with_token(
            addr,
            &host_hdr,
            &admin_token,
            "POST",
            "/api/memories",
            Some(&create_payload),
        )
        .await;
        assert_eq!(st_c, 200, "{body_c}");
        let vc: serde_json::Value = serde_json::from_str(&body_c).unwrap();
        let mem_id = vc["data"]["memory"]["id"].as_str().unwrap().to_string();

        // FTS5 Chinese search via GET /api/memories?q=%E6%A3%80%E7%B4%A2
        let (st_q, _, body_q) = http_with_token(
            addr,
            &host_hdr,
            &admin_token,
            "GET",
            "/api/memories?q=%E6%A3%80%E7%B4%A2",
            None,
        )
        .await;
        assert_eq!(st_q, 200);
        let vq: serde_json::Value = serde_json::from_str(&body_q).unwrap();
        assert_eq!(vq["data"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(vq["data"]["stats"]["pinned"], 1);

        // PATCH updates title & pinned.
        let mem_path = format!("/api/memories/{mem_id}");
        let (st_u, _, body_u) = http_with_token(
            addr,
            &host_hdr,
            &admin_token,
            "PATCH",
            &mem_path,
            Some(r#"{"pinned":false,"title":"更新后的记忆"}"#),
        )
        .await;
        assert_eq!(st_u, 200, "{body_u}");
        let vu: serde_json::Value = serde_json::from_str(&body_u).unwrap();
        assert_eq!(vu["data"]["memory"]["title"], "更新后的记忆");
        assert_eq!(vu["data"]["memory"]["pinned"], false);

        // GET /api/memories/export returns text/markdown + nosniff + Content-Disposition.
        let (st_e, head_e, body_e) = http_with_token(
            addr,
            &host_hdr,
            &admin_token,
            "GET",
            "/api/memories/export",
            None,
        )
        .await;
        assert_eq!(st_e, 200);
        assert!(head_e.to_ascii_lowercase().contains("text/markdown"));
        assert!(head_e.to_ascii_lowercase().contains("nosniff"));
        assert!(body_e.contains("更新后的记忆"));

        // DELETE /api/memories/{id} removes the record.
        let (st_d, _, body_d) =
            http_with_token(addr, &host_hdr, &admin_token, "DELETE", &mem_path, None).await;
        assert_eq!(st_d, 200, "{body_d}");
        let vd: serde_json::Value = serde_json::from_str(&body_d).unwrap();
        assert_eq!(vd["data"]["deleted"], true);

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn network_probe_endpoint_returns_overlays_and_bridges() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = std::env::temp_dir().join(format!(
            "starfane_net_probe_{}_{}",
            std::process::id(),
            id::now_ms()
        ));
        tokio::fs::create_dir_all(&root).await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.paths.agy = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.port = addr.port();
        cfg.web.auth_enabled = true;
        cfg.web.presets = vec!["easytier".into(), "headscale".into()];

        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        let admin_token = core.web_token().to_string();
        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", addr.port());

        // 1. Unauthenticated request is rejected with 401.
        {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "GET /api/network/probe HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            let head = String::from_utf8_lossy(&raw);
            assert!(head.starts_with("HTTP/1.1 401"), "expected 401, got {head}");
        }

        // 2. Authenticated GET /api/network/probe returns structured overlays & remote_clients.
        {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "GET /api/network/probe HTTP/1.1\r\nHost: {host_hdr}\r\nAuthorization: Bearer {admin_token}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            let text = String::from_utf8_lossy(&raw);
            let (head, body) = text.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with("HTTP/1.1 200"), "{text}");
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(v["ok"], true);
            let overlays = v["data"]["overlays"].as_array().unwrap();
            assert!(overlays.iter().any(|o| o["id"] == "easytier"));
            assert!(overlays.iter().any(|o| o["id"] == "zerotier"));
            assert!(overlays.iter().any(|o| o["id"] == "wireguard"));
            assert!(overlays.iter().any(|o| o["id"] == "headscale"));
            assert!(overlays.iter().any(|o| o["id"] == "cloudflare_tunnel"));
            assert!(overlays.iter().any(|o| o["id"] == "frp"));

            let bridges = v["data"]["remote_clients"].as_array().unwrap();
            for bid in ["todesk", "sunlogin", "uuremote", "cloudflared", "frp"] {
                let entry = bridges
                    .iter()
                    .find(|c| c["id"] == bid)
                    .unwrap_or_else(|| panic!("missing bridge entry {bid}"));
                assert!(entry["name"].as_str().is_some_and(|s| !s.is_empty()));
                assert!(entry["installed"].is_boolean());
                assert!(entry["running"].is_boolean());
                assert!(entry["addresses"].is_array());
                assert!(entry["suggested_config_toml"]
                    .as_str()
                    .is_some_and(|s| s.contains("kind = \"bridge\"")));
            }
        }

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn pairing_routes_create_redeem_single_use_bruteforce_429_and_viewer_scope() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = std::env::temp_dir().join(format!(
            "starfane_pair_http_{}_{}",
            std::process::id(),
            id::now_ms()
        ));
        tokio::fs::create_dir_all(&root).await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.paths.agy = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.port = addr.port();
        cfg.web.auth_enabled = true;
        cfg.web.scoped_tokens = vec![crate::config::ScopedTokenConfig {
            label: "viewer".into(),
            token: "ro-viewer-token".into(),
            token_env: String::new(),
            read_only: true,
        }];
        cfg.feishu.web_base_url = format!("http://127.0.0.1:{}", addr.port());

        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        let admin_token = core.web_token().to_string();

        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", addr.port());

        struct TestReq<'a> {
            host: &'a str,
            origin: Option<&'a str>,
            auth: Option<&'a str>,
            cookie: Option<&'a str>,
            method: &'a str,
            path: &'a str,
            body: Option<&'a str>,
        }

        async fn raw_http(addr: SocketAddr, r: TestReq<'_>) -> (u16, String, String) {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let b = r.body.unwrap_or_default();
            let mut req = format!("{} {} HTTP/1.1\r\nHost: {}\r\n", r.method, r.path, r.host);
            if let Some(orig) = r.origin {
                req.push_str(&format!("Origin: {orig}\r\n"));
            }
            if let Some(auth) = r.auth {
                req.push_str(&format!("Authorization: {auth}\r\n"));
            }
            if let Some(ck) = r.cookie {
                req.push_str(&format!("Cookie: {ck}\r\n"));
            }
            req.push_str("Connection: close\r\n");
            if !b.is_empty() {
                req.push_str(&format!(
                    "Content-Type: application/json\r\nContent-Length: {}\r\n",
                    b.len()
                ));
            }
            req.push_str("\r\n");
            req.push_str(b);
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            let text = String::from_utf8_lossy(&raw).into_owned();
            let (head, rest) = text.split_once("\r\n\r\n").unwrap();
            let status: u16 = head
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            (status, head.to_string(), rest.to_string())
        }

        let origin = format!("http://{host_hdr}");

        // 1. Unauthenticated & read-only tokens cannot call POST /api/pair/create.
        let (st_unauth, _, _) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: Some(&origin),
                auth: None,
                cookie: None,
                method: "POST",
                path: "/api/pair/create",
                body: Some("{}"),
            },
        )
        .await;
        assert_eq!(st_unauth, 401);

        let (st_ro, _, _) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: Some(&origin),
                auth: Some("Bearer ro-viewer-token"),
                cookie: None,
                method: "POST",
                path: "/api/pair/create",
                body: Some("{}"),
            },
        )
        .await;
        assert_eq!(st_ro, 403);

        // 2. AccessGate Host & Origin checks still strictly guard POST /api/pair/redeem!
        let (st_bad_host, _, _) = raw_http(
            addr,
            TestReq {
                host: "evil.example.com",
                origin: None,
                auth: None,
                cookie: None,
                method: "POST",
                path: "/api/pair/redeem",
                body: Some(r#"{"code":"123456"}"#),
            },
        )
        .await;
        assert_eq!(st_bad_host, 403);

        let (st_bad_origin, _, _) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: Some("http://evil.example.com"),
                auth: None,
                cookie: None,
                method: "POST",
                path: "/api/pair/redeem",
                body: Some(r#"{"code":"123456"}"#),
            },
        )
        .await;
        assert_eq!(st_bad_origin, 403);

        // 3. Admin creates ticket -> redeems once by 6-digit code -> Cookie auth works -> 2nd redeem rejected (410).
        let admin_bearer = format!("Bearer {admin_token}");
        let (st_create, _, body_create) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: Some(&origin),
                auth: Some(&admin_bearer),
                cookie: None,
                method: "POST",
                path: "/api/pair/create",
                body: Some(r#"{"ttl_secs":180}"#),
            },
        )
        .await;
        assert_eq!(st_create, 200, "{body_create}");
        let vc: serde_json::Value = serde_json::from_str(&body_create).unwrap();
        let short_code = vc["data"]["formatted_code"].as_str().unwrap().to_string();
        let pair_secret = vc["data"]["pair_secret"].as_str().unwrap().to_string();
        assert!(vc["data"]["qr_svg"]
            .as_str()
            .unwrap()
            .contains("<svg xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(!vc["data"]["candidate_urls"].as_array().unwrap().is_empty());

        let redeem_payload = serde_json::json!({ "code": short_code }).to_string();
        let (st_red, head_red, body_red) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: Some(&origin),
                auth: None,
                cookie: None,
                method: "POST",
                path: "/api/pair/redeem",
                body: Some(&redeem_payload),
            },
        )
        .await;
        assert_eq!(st_red, 200, "{body_red}");
        let vr: serde_json::Value = serde_json::from_str(&body_red).unwrap();
        assert_eq!(vr["data"]["token"], admin_token);
        assert_eq!(vr["data"]["scope"], "admin");
        assert_eq!(vr["data"]["auth_enabled"], true);
        let head_lower = head_red.to_ascii_lowercase();
        assert!(head_lower.contains(&format!(
            "set-cookie: starfane_token={}; path=/; httponly; samesite=lax; max-age=2592000",
            admin_token.to_ascii_lowercase()
        )));

        // Verify Set-Cookie authenticates GET /api/state without Authorization header.
        let admin_cookie = format!("starfane_token={admin_token}");
        let (st_state_ck, _, _) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: None,
                auth: None,
                cookie: Some(&admin_cookie),
                method: "GET",
                path: "/api/state",
                body: None,
            },
        )
        .await;
        assert_eq!(st_state_ck, 200);

        // Second redeem of the same code OR secret is rejected with 410 Gone (consumes 1 of 5 IP failure budget).
        let (st_red2, _, _) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: Some(&origin),
                auth: None,
                cookie: None,
                method: "POST",
                path: "/api/pair/redeem",
                body: Some(&redeem_payload),
            },
        )
        .await;
        assert_eq!(st_red2, 410);

        // 4. Viewer scoped token pairing via QR secret -> Cookie grants GET (200) and blocks POST (403).
        let (st_vc, _, body_vc) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: Some(&origin),
                auth: Some(&admin_bearer),
                cookie: None,
                method: "POST",
                path: "/api/pair/create",
                body: Some(r#"{"token_scope":"viewer"}"#),
            },
        )
        .await;
        assert_eq!(st_vc, 200, "{body_vc}");
        let v_vc: serde_json::Value = serde_json::from_str(&body_vc).unwrap();
        let viewer_secret = v_vc["data"]["pair_secret"].as_str().unwrap();

        let viewer_redeem = serde_json::json!({ "secret": viewer_secret }).to_string();
        let (st_vr, head_vr, body_vr) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: Some(&origin),
                auth: None,
                cookie: None,
                method: "POST",
                path: "/api/pair/redeem",
                body: Some(&viewer_redeem),
            },
        )
        .await;
        assert_eq!(st_vr, 200, "{body_vr}");
        let v_vr: serde_json::Value = serde_json::from_str(&body_vr).unwrap();
        assert_eq!(v_vr["data"]["token"], "ro-viewer-token");
        assert_eq!(v_vr["data"]["scope"], "viewer");
        assert!(head_vr
            .to_ascii_lowercase()
            .contains("set-cookie: starfane_token=ro-viewer-token;"));

        let (st_v_get, _, _) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: None,
                auth: None,
                cookie: Some("starfane_token=ro-viewer-token"),
                method: "GET",
                path: "/api/state",
                body: None,
            },
        )
        .await;
        assert_eq!(st_v_get, 200);
        let (st_v_post, _, _) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: Some(&origin),
                auth: None,
                cookie: Some("starfane_token=ro-viewer-token"),
                method: "POST",
                path: "/api/pair/create",
                body: Some("{}"),
            },
        )
        .await;
        assert_eq!(st_v_post, 403);

        // Sending an Admin Bearer header alongside a ReadOnly viewer cookie upgrades Set-Cookie to Admin.
        let (st_upg, head_upg, _) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: None,
                auth: Some(&admin_bearer),
                cookie: Some("starfane_token=ro-viewer-token"),
                method: "GET",
                path: "/api/state",
                body: None,
            },
        )
        .await;
        assert_eq!(st_upg, 200);
        assert!(head_upg.to_ascii_lowercase().contains(&format!(
            "set-cookie: starfane_token={};",
            admin_token.to_ascii_lowercase()
        )));

        // 5. Brute-force wrong codes: we already consumed 1 failed attempt (`st_red2`) on 127.0.0.1;
        //    4 more wrong codes reach the 5-failure IP cap (404 each), and the next attempt returns 429!
        let (st_bf_create, _, body_bf_create) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: Some(&origin),
                auth: Some(&admin_bearer),
                cookie: None,
                method: "POST",
                path: "/api/pair/create",
                body: Some("{}"),
            },
        )
        .await;
        assert_eq!(st_bf_create, 200);
        let v_bf: serde_json::Value = serde_json::from_str(&body_bf_create).unwrap();
        let bf_real_code = v_bf["data"]["code"].as_str().unwrap().to_string();
        let _ = pair_secret;

        let mut wrong_sent = 0usize;
        let mut cand = 100_000u32;
        while wrong_sent < 4 {
            let guess = format!("{cand:06}");
            cand += 1;
            if guess == bf_real_code {
                continue;
            }
            let payload = serde_json::json!({ "code": guess }).to_string();
            let (st_w, _, _) = raw_http(
                addr,
                TestReq {
                    host: &host_hdr,
                    origin: Some(&origin),
                    auth: None,
                    cookie: None,
                    method: "POST",
                    path: "/api/pair/redeem",
                    body: Some(&payload),
                },
            )
            .await;
            assert_eq!(st_w, 404);
            wrong_sent += 1;
        }

        // Now 127.0.0.1 has 5 failed attempts in the 60s window -> HTTP 429 Too Many Requests!
        let real_payload = serde_json::json!({ "code": bf_real_code }).to_string();
        let (st_429, head_429, _) = raw_http(
            addr,
            TestReq {
                host: &host_hdr,
                origin: Some(&origin),
                auth: None,
                cookie: None,
                method: "POST",
                path: "/api/pair/redeem",
                body: Some(&real_payload),
            },
        )
        .await;
        assert_eq!(st_429, 429);
        assert!(head_429.to_ascii_lowercase().contains("retry-after:"));

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn git_diff_and_ports_http_routes_handle_repo_and_traversal_guards() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("bind loopback: {e}"),
        };
        let addr = listener.local_addr().unwrap();
        let root = std::env::temp_dir().join(format!(
            "starfane-web-diff-ports-{}-{}",
            std::process::id(),
            id::now_ms()
        ));
        let repo_dir = root.join("sample-repo");
        tokio::fs::create_dir_all(&repo_dir).await.unwrap();
        let init_ok = std::process::Command::new("git")
            .arg("init")
            .arg(&repo_dir)
            .output()
            .unwrap();
        assert!(init_ok.status.success());
        tokio::fs::write(repo_dir.join("hello.txt"), "line 1\nline 2\n")
            .await
            .unwrap();

        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.paths.agy = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.port = addr.port();
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        {
            let mut st = core.inner.state.lock().unwrap();
            let rec: SessionRecord = serde_json::from_value(serde_json::json!({
                "session_id": "s-diff-http",
                "agent": "codex",
                "state": "idle",
                "cwd": repo_dir.to_string_lossy(),
            }))
            .unwrap();
            st.sessions.insert(SessionId::new("s-diff-http"), rec);
        }
        let token = core.web_token().to_string();
        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", addr.port());

        let req_get = |path: &str| {
            let host_hdr = host_hdr.clone();
            let token = token.clone();
            let path = path.to_string();
            async move {
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                let raw_req = format!(
                    "GET {path} HTTP/1.1\r\nHost: {host_hdr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(raw_req.as_bytes()).await.unwrap();
                let mut buf = Vec::new();
                stream.read_to_end(&mut buf).await.unwrap();
                let text = String::from_utf8_lossy(&buf).into_owned();
                let (head, body) = text.split_once("\r\n\r\n").unwrap();
                let code: u16 = head
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse()
                    .unwrap();
                (code, body.to_string())
            }
        };

        let (st_diff, body_diff) = req_get("/api/sessions/s-diff-http/git-diff").await;
        assert_eq!(st_diff, 200, "{body_diff}");
        let v_diff: serde_json::Value = serde_json::from_str(&body_diff).unwrap();
        assert_eq!(v_diff["data"]["is_git_repo"], true);
        assert_eq!(v_diff["data"]["summary"]["files_changed"], 1);
        assert_eq!(v_diff["data"]["files"][0]["path"], "hello.txt");

        // Reject path traversal in `?file=` query parameter.
        let (st_bad, _) = req_get("/api/sessions/s-diff-http/git-diff?file=../secret").await;
        assert_eq!(st_bad, 400);

        let (st_ports, body_ports) = req_get("/api/sessions/s-diff-http/ports").await;
        assert_eq!(st_ports, 200, "{body_ports}");
        let v_ports: serde_json::Value = serde_json::from_str(&body_ports).unwrap();
        assert_eq!(v_ports["data"]["host_id"], "local");
        assert!(v_ports["data"]["ports"].is_array());

        // Capture a pre-prompt checkpoint on `s-diff-http`, mutate file, inspect `/checkpoints`, and rewind code via HTTP.
        core.capture_pre_prompt_checkpoint(&SessionId::new("s-diff-http"), "refactor hello.txt")
            .await;
        std::fs::write(repo_dir.join("hello.txt"), "broken rewrite\n").unwrap();
        let (st_ck, body_ck) = req_get("/api/sessions/s-diff-http/checkpoints").await;
        assert_eq!(st_ck, 200, "{body_ck}");
        let v_ck: serde_json::Value = serde_json::from_str(&body_ck).unwrap();
        assert_eq!(v_ck["data"]["is_git_repo"], true);
        let ck_id = v_ck["data"]["checkpoints"][0]["id"]
            .as_str()
            .expect("checkpoint id")
            .to_string();
        assert_eq!(
            v_ck["data"]["checkpoints"][0]["diff_from_current"]["files_changed"],
            1
        );

        let rw_payload = serde_json::json!({
            "mode": "code",
            "checkpoint_id": ck_id,
            "notify_agent": false,
        })
        .to_string();
        let mut rw_stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let rw_req = format!(
            "POST /api/sessions/s-diff-http/rewind HTTP/1.1\r\nHost: {host_hdr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rw_payload}",
            rw_payload.len()
        );
        rw_stream.write_all(rw_req.as_bytes()).await.unwrap();
        let mut rw_buf = Vec::new();
        rw_stream.read_to_end(&mut rw_buf).await.unwrap();
        let rw_text = String::from_utf8_lossy(&rw_buf);
        let (_, rw_body) = rw_text.split_once("\r\n\r\n").unwrap();
        let v_rw: serde_json::Value = serde_json::from_str(rw_body).unwrap();
        assert_eq!(v_rw["data"]["ok"], true, "{rw_body}");
        assert!(v_rw["data"]["backup_checkpoint_id"].as_str().is_some());
        assert_eq!(
            std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(),
            "line 1\nline 2\n"
        );

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn mcp_streamable_http_endpoint_serves_jsonrpc_over_post() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let root = std::env::temp_dir().join(format!(
            "starfane-web-mcp-http-{}-{}",
            std::process::id(),
            id::now_ms()
        ));
        tokio::fs::create_dir_all(&root).await.unwrap();

        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.paths.agy = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.port = addr.port();
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        {
            let mut st = core.inner.state.lock().unwrap();
            let rec: SessionRecord = serde_json::from_value(serde_json::json!({
                "session_id": "mac-xiling:s-http-1",
                "host_id": "mac-xiling",
                "agent": "agy",
                "state": "idle",
                "cwd": "/Users/xiling/Work/app",
            }))
            .unwrap();
            st.sessions
                .insert(SessionId::new("mac-xiling:s-http-1"), rec);
        }
        let token = core.web_token().to_string();
        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", addr.port());

        let send_raw = |method: &str, path: &str, body_str: &str| {
            let host_hdr = host_hdr.clone();
            let token = token.clone();
            let method = method.to_string();
            let path = path.to_string();
            let body_str = body_str.to_string();
            async move {
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                let raw_req = format!(
                    "{method} {path} HTTP/1.1\r\nHost: {host_hdr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
                    body_str.len()
                );
                stream.write_all(raw_req.as_bytes()).await.unwrap();
                let mut buf = Vec::new();
                stream.read_to_end(&mut buf).await.unwrap();
                let text = String::from_utf8_lossy(&buf).into_owned();
                let (head, body) = text.split_once("\r\n\r\n").unwrap();
                let code: u16 = head
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse()
                    .unwrap();
                (code, body.to_string())
            }
        };

        let (st_get, _) = send_raw("GET", "/mcp", "").await;
        assert_eq!(st_get, 405);

        let (st_init, body_init) = send_raw(
            "POST",
            "/mcp?host=mac-xiling&agent=agy",
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        )
        .await;
        assert_eq!(st_init, 200, "{body_init}");
        let v_init: serde_json::Value = serde_json::from_str(&body_init).unwrap();
        assert_eq!(v_init["result"]["serverInfo"]["name"], "starfane");
        assert!(v_init["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("create_handoff"));

        let (st_notif, _) = send_raw(
            "POST",
            "/mcp?host=mac-xiling&agent=agy",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        )
        .await;
        assert_eq!(st_notif, 202);

        let (st_list, body_list) = send_raw(
            "POST",
            "/mcp?host=mac-xiling&agent=agy",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        )
        .await;
        assert_eq!(st_list, 200, "{body_list}");
        let v_list: serde_json::Value = serde_json::from_str(&body_list).unwrap();
        assert_eq!(v_list["result"]["tools"].as_array().unwrap().len(), 18);

        let (st_call, body_call) = send_raw(
            "POST",
            "/mcp?host=mac-xiling&agent=agy",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_sessions","arguments":{}}}"#,
        )
        .await;
        assert_eq!(st_call, 200, "{body_call}");
        let v_call: serde_json::Value = serde_json::from_str(&body_call).unwrap();
        assert_eq!(v_call["result"]["isError"], false, "{v_call}");
        let text = v_call["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("mac-xiling:s-http-1"), "{text}");

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn discovery_policy_and_batch_sessions_guard_working_sessions() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let root = std::env::temp_dir().join(format!(
            "starfane-web-batch-policy-{}-{}",
            std::process::id(),
            id::now_ms()
        ));
        tokio::fs::create_dir_all(&root).await.unwrap();

        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.paths.agy = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.port = addr.port();
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        {
            let mut st = core.inner.state.lock().unwrap();
            let working: SessionRecord = serde_json::from_value(serde_json::json!({
                "session_id": "s-work",
                "agent": "agy",
                "state": "working",
                "pane": "%10",
            }))
            .unwrap();
            st.sessions.insert(SessionId::new("s-work"), working);
            st.mark_auto_spawned(&SessionId::new("s-work"), Some(&PaneId::new("%10")));

            let group_susp: SessionRecord = serde_json::from_value(serde_json::json!({
                "session_id": "s-group-susp",
                "agent": "agy",
                "state": "suspended",
                "pane": "%19",
                "tmux_label": "starfane-sessions-review",
            }))
            .unwrap();
            st.sessions
                .insert(SessionId::new("s-group-susp"), group_susp);
        }

        let token = core.web_token().to_string();
        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", addr.port());

        let send_post = |path: &str, body_str: &str| {
            let host_hdr = host_hdr.clone();
            let token = token.clone();
            let path = path.to_string();
            let body_str = body_str.to_string();
            async move {
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                let raw_req = format!(
                    "POST {path} HTTP/1.1\r\nHost: {host_hdr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
                    body_str.len()
                );
                stream.write_all(raw_req.as_bytes()).await.unwrap();
                let mut buf = Vec::new();
                stream.read_to_end(&mut buf).await.unwrap();
                let text = String::from_utf8_lossy(&buf).into_owned();
                let (head, body) = text.split_once("\r\n\r\n").unwrap();
                let code: u16 = head
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse()
                    .unwrap();
                (code, body.to_string())
            }
        };

        let (st_pol, body_pol) = send_post(
            "/api/discovery/policy",
            r#"{"auto_spawned_idle_suspend_mins":15,"auto_spawned_max_awake_idle_per_host":4,"auto_spawned_suspended_archive_hours":12}"#,
        )
        .await;
        assert_eq!(st_pol, 200, "{body_pol}");
        let v_pol: serde_json::Value = serde_json::from_str(&body_pol).unwrap();
        assert_eq!(v_pol["data"]["auto_spawned_idle_suspend_mins"], 15);
        assert_eq!(v_pol["data"]["auto_spawned_max_awake_idle_per_host"], 4);
        assert_eq!(v_pol["data"]["auto_spawned_suspended_archive_hours"], 12);

        let st_json = core.state_json().await;
        assert_eq!(
            st_json["auto_spawned_ids"],
            serde_json::json!(["s-group-susp", "s-work"])
        );
        assert_eq!(
            st_json["discovery_policy"]["auto_spawned_idle_suspend_mins"],
            15
        );
        assert_eq!(
            st_json["discovery_policy"]["auto_spawned_suspended_archive_hours"],
            12
        );

        // `close_suspended` must skip awake `working` sessions safely!
        let (st_b, body_b) = send_post(
            "/api/sessions/batch",
            r#"{"action":"close_suspended","session_ids":["s-work","missing"]}"#,
        )
        .await;
        assert_eq!(st_b, 200, "{body_b}");
        let v_b: serde_json::Value = serde_json::from_str(&body_b).unwrap();
        assert_eq!(v_b["data"]["ok_ids"], serde_json::json!([]));
        assert_eq!(
            v_b["data"]["skipped_ids"],
            serde_json::json!(["s-work", "missing"])
        );

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn session_file_read_peer_hop_guard_and_peer_handoff_deliver() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let root = std::env::temp_dir().join(format!(
            "starfane-web-peer-endpoints-{}-{}",
            std::process::id(),
            id::now_ms()
        ));
        let repo_dir = root.join("repo");
        tokio::fs::create_dir_all(&repo_dir).await.unwrap();
        tokio::fs::write(repo_dir.join("notes.txt"), "alpha\nbeta\ngamma\ndelta\n")
            .await
            .unwrap();

        let mut cfg = crate::config::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.paths.agy = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.port = addr.port();
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();
        {
            let mut st = core.inner.state.lock().unwrap();
            let local_sess: SessionRecord = serde_json::from_value(serde_json::json!({
                "session_id": "s-local-read",
                "agent": "codex",
                "state": "idle",
                "cwd": repo_dir.display().to_string(),
                "git_root": repo_dir.display().to_string(),
            }))
            .unwrap();
            st.sessions
                .insert(SessionId::new("s-local-read"), local_sess);

            let remote_sess: SessionRecord = serde_json::from_value(serde_json::json!({
                "session_id": "peer-b:s-remote-1",
                "host_id": "peer-b",
                "agent": "claude",
                "state": "idle",
                "cwd": "/srv/work/repo",
            }))
            .unwrap();
            st.sessions
                .insert(SessionId::new("peer-b:s-remote-1"), remote_sess);
        }

        let token = core.web_token().to_string();
        let srv_core = core.clone();
        let server = tokio::spawn(async move { serve_with_listener(srv_core, listener).await });
        let host_hdr = format!("127.0.0.1:{}", addr.port());

        let send_http = |method: &str, path: &str, extra_hdrs: &str, body_str: &str| {
            let host_hdr = host_hdr.clone();
            let token = token.clone();
            let method = method.to_string();
            let path = path.to_string();
            let extra_hdrs = extra_hdrs.to_string();
            let body_str = body_str.to_string();
            async move {
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                let mut raw = format!(
                    "{method} {path} HTTP/1.1\r\nHost: {host_hdr}\r\nAuthorization: Bearer {token}\r\n{extra_hdrs}"
                );
                if !body_str.is_empty() {
                    raw.push_str(&format!(
                        "Content-Type: application/json\r\nContent-Length: {}\r\n",
                        body_str.len()
                    ));
                }
                raw.push_str("Connection: close\r\n\r\n");
                raw.push_str(&body_str);
                stream.write_all(raw.as_bytes()).await.unwrap();
                let mut buf = Vec::new();
                stream.read_to_end(&mut buf).await.unwrap();
                let text = String::from_utf8_lossy(&buf).into_owned();
                let (head, body) = text.split_once("\r\n\r\n").unwrap();
                let code: u16 = head
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse()
                    .unwrap();
                (code, body.to_string())
            }
        };

        // 1. GET /api/sessions/{id}/file-read slices lines cleanly on a local session.
        let (st_read, body_read) = send_http(
            "GET",
            "/api/sessions/s-local-read/file-read?path=notes.txt&line_start=2&line_end=3",
            "",
            "",
        )
        .await;
        assert_eq!(st_read, 200, "{body_read}");
        let v_read: serde_json::Value = serde_json::from_str(&body_read).unwrap();
        assert_eq!(v_read["data"]["line_start"], 2);
        assert_eq!(v_read["data"]["line_end"], 3);
        assert_eq!(v_read["data"]["content"], "beta\ngamma\n");

        // 2. GET /api/sessions/{id}/files supports grep + path_prefix.
        let (st_files, body_files) =
            send_http("GET", "/api/sessions/s-local-read/files?grep=gamma", "", "").await;
        assert_eq!(st_files, 200, "{body_files}");
        let v_files: serde_json::Value = serde_json::from_str(&body_files).unwrap();
        assert_eq!(v_files["data"]["matches"][0]["path"], "notes.txt");
        assert_eq!(v_files["data"]["matches"][0]["line"], 3);

        // 3. `x-starfane-peer-hop: 1` on a non-local session MUST return 409 Conflict immediately.
        for ep in [
            "/api/sessions/peer-b:s-remote-1/file-read?path=README.md",
            "/api/sessions/peer-b:s-remote-1/files?grep=foo",
            "/api/sessions/peer-b:s-remote-1/git-diff?stat_only=true",
        ] {
            let (st_hop, body_hop) = send_http("GET", ep, "x-starfane-peer-hop: 1\r\n", "").await;
            assert_eq!(st_hop, 409, "expected 409 for {ep}: {body_hop}");
        }

        // 4. POST /api/peer/handoffs/deliver deposits packet + inbox item for local session.
        let deliver_req = PeerHandoffDeliverRequest {
            target_session_id: SessionId::new("s-local-read"),
            packet: HandoffPacket {
                v: PROTO_VERSION,
                id: HandoffId::new("H-PEER-HTTP-1"),
                pipeline_id: None,
                created_ms: id::now_ms(),
                from: AuthorRef {
                    agent: AgentKind::Claude,
                    session_id: SessionId::new("hub:s-caller"),
                    model: Some("opus".into()),
                },
                to: HandoffTarget {
                    session_id: Some(SessionId::new("s-local-read")),
                    pane: None,
                    agent: Some(AgentKind::Codex),
                    stage: None,
                },
                intent: HandoffIntent::Review,
                mode: AccessMode::ReadOnly,
                repo: None,
                summary: "Review peer handoff deposit".into(),
                body_md: "Please review notes.txt".into(),
                self_test: None,
                todo: vec!["Check notes.txt".into()],
                refs: vec!["notes.txt#L2-L3".into()],
                diff: None,
                status: HandoffStatus::Pending,
                updated_ms: None,
            },
            inbox_item: InboxItem {
                id: id::new_id("INB"),
                kind: InboxKind::Handoff,
                from: Some(AuthorRef {
                    agent: AgentKind::Claude,
                    session_id: SessionId::new("hub:s-caller"),
                    model: Some("opus".into()),
                }),
                created_ms: id::now_ms(),
                title: "Review peer handoff deposit".into(),
                body_md: "Please review notes.txt".into(),
                stage: None,
                artifact: None,
                handoff_id: Some(HandoffId::new("H-PEER-HTTP-1")),
                review_id: None,
            },
            wake_line: None,
        };
        let (st_del, body_del) = send_http(
            "POST",
            "/api/peer/handoffs/deliver",
            "x-starfane-peer-hop: 1\r\n",
            &serde_json::to_string(&deliver_req).unwrap(),
        )
        .await;
        assert_eq!(st_del, 200, "{body_del}");
        let v_del: serde_json::Value = serde_json::from_str(&body_del).unwrap();
        assert_eq!(v_del["data"]["handoff_id"], "H-PEER-HTTP-1");

        let inbox = core
            .read_inbox(&SessionId::new("s-local-read"), false)
            .unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(
            inbox[0].handoff_id.as_ref().map(|h| h.as_str()),
            Some("H-PEER-HTTP-1")
        );

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn switch_session_model_route_validates_and_updates_suspended_sessions() {
        let root = std::env::temp_dir().join(format!(
            "starfane-web-ms-{}",
            starfane_proto::id::new_id("T")
        ));
        let proj = root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let proj_str = proj.to_string_lossy().into_owned();

        let mut cfg = crate::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        cfg.validate().unwrap();

        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let s_work = SessionId::new("ms-work");
        let s_susp = SessionId::new("ms-susp");
        {
            let mut st = crate::core::lock(&core.inner.state);
            st.sessions.insert(
                s_work.clone(),
                mk_sync_test_session(
                    s_work.as_str(),
                    None,
                    &proj_str,
                    SessionState::Working,
                    false,
                ),
            );
            let mut susp = mk_sync_test_session(
                s_susp.as_str(),
                None,
                &proj_str,
                SessionState::Suspended,
                false,
            );
            susp.agent = AgentKind::Agy;
            susp.pane = None;
            susp.model = Some("gemini-4-neon-high".into());
            susp.effort = Some("high".into());
            susp.suspended_at_ms = Some(12345);
            st.sessions.insert(s_susp.clone(), susp);
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);
        let app = router(core.clone());
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (st_404, _) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            "/api/sessions/no-such-sid/model",
            Some(r#"{"model":"opus"}"#),
        )
        .await;
        assert_eq!(st_404, 404);

        let (st_409, v_409) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            &format!("/api/sessions/{}/model", s_work.as_str()),
            Some(r#"{"model":"sonnet"}"#),
        )
        .await;
        assert_eq!(st_409, 409, "{v_409}");

        let (st_ok, v_ok) = send_test_http(
            addr,
            &host_hdr,
            "POST",
            &format!("/api/sessions/{}/model", s_susp.as_str()),
            Some(r#"{"model":"gemini-pro-orchestrator-neon","agy_orchestrator":{"planner_model":"gemini-4-neon","planner_effort":"xhigh","executor_model":"gemini-4-hydrogen","executor_effort":"high"}}"#),
        )
        .await;
        assert_eq!(st_ok, 200, "{v_ok}");
        assert_eq!(v_ok["ok"], true);
        assert_eq!(v_ok["data"]["mode"], "suspended_config");
        assert_eq!(
            v_ok["data"]["session"]["model"],
            "gemini-pro-orchestrator-neon"
        );
        assert_eq!(
            v_ok["data"]["session"]["agy_orchestrator"]["planner_label"],
            "Gemini Neon (XHigh)"
        );

        server.abort();
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn gzip_middleware_and_file_view_etag_304_work() {
        let root = std::env::temp_dir().join(format!(
            "starfane_web_gzip_etag_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let proj = root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let sample = proj.join("notes.md");
        std::fs::write(
            &sample,
            format!("# Title\n{}\n", "detail line\n".repeat(120)),
        )
        .unwrap();

        let mut cfg = crate::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        cfg.validate().unwrap();
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);
        let app = router(core.clone());
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let sample_enc = crate::core::local_files::encode_uri_component(&sample.to_string_lossy());
        let path_url = format!("/api/files/view?path={sample_enc}");

        // 1. First request returns 200 + ETag + gzip compression when Accept-Encoding: gzip is sent.
        let mut s1 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req1 = format!(
            "GET {path_url} HTTP/1.1\r\nHost: {host_hdr}\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n"
        );
        s1.write_all(req1.as_bytes()).await.unwrap();
        let mut raw1 = Vec::new();
        s1.read_to_end(&mut raw1).await.unwrap();
        let split1 = raw1.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let hdr1 = String::from_utf8_lossy(&raw1[..split1]).to_string();
        assert!(hdr1.starts_with("HTTP/1.1 200 OK"), "{hdr1}");
        assert!(
            hdr1.to_ascii_lowercase().contains("content-encoding: gzip"),
            "{hdr1}"
        );
        let etag = hdr1
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("etag")
                    .then(|| v.trim().to_string())
            })
            .expect("ETag header missing");
        let mut dec = flate2::read::GzDecoder::new(&raw1[split1 + 4..]);
        let mut plain = String::new();
        std::io::Read::read_to_string(&mut dec, &mut plain).unwrap();
        assert!(plain.contains("detail line"), "decompressed HTML mismatch");

        // 2. Conditional GET with matching ETag returns 304 Not Modified without body.
        let mut s2 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req2 = format!(
            "GET {path_url} HTTP/1.1\r\nHost: {host_hdr}\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"
        );
        s2.write_all(req2.as_bytes()).await.unwrap();
        let mut raw2 = Vec::new();
        s2.read_to_end(&mut raw2).await.unwrap();
        let hdr2 = String::from_utf8_lossy(&raw2);
        assert!(hdr2.starts_with("HTTP/1.1 304 Not Modified"), "{hdr2}");

        // 3. Modifying the file invalidates ETag and serves 200 OK with updated content.
        std::fs::write(&sample, "# Updated Title\nNew body content\n").unwrap();
        let mut s3 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req3 = format!(
            "GET {path_url} HTTP/1.1\r\nHost: {host_hdr}\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"
        );
        s3.write_all(req3.as_bytes()).await.unwrap();
        let mut raw3 = Vec::new();
        s3.read_to_end(&mut raw3).await.unwrap();
        let txt3 = String::from_utf8_lossy(&raw3);
        assert!(txt3.starts_with("HTTP/1.1 200 OK"), "{txt3}");
        assert!(txt3.contains("New body content"), "{txt3}");

        server.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn file_view_streams_binary_200_206_416_and_304() {
        let root = std::env::temp_dir().join(format!(
            "starfane_web_filestream_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let proj = root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let bin_path = proj.join("sample.bin");
        let payload_bytes: Vec<u8> = (0..(180 * 1024usize)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&bin_path, &payload_bytes).unwrap();

        let mut cfg = crate::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.auth_enabled = false;
        cfg.validate().unwrap();
        let core = Core::new(&crate::DaemonConfig {
            state_dir: root.join("state"),
            socket: root.join("state/starfaned.sock"),
            config: cfg,
            web_dir: None,
            foreground: true,
        })
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let host_hdr = format!("127.0.0.1:{}", core.config().web.port);
        let app = router(core);
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let enc = crate::core::local_files::encode_uri_component(&bin_path.to_string_lossy());
        let url = format!("/api/files/view?path={enc}");

        // 1. 200 OK full FileStream (no gzip even when Accept-Encoding: gzip is sent).
        let mut s1 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req1 = format!(
            "GET {url} HTTP/1.1\r\nHost: {host_hdr}\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n"
        );
        s1.write_all(req1.as_bytes()).await.unwrap();
        let mut raw1 = Vec::new();
        s1.read_to_end(&mut raw1).await.unwrap();
        let split1 = raw1.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let hdr1 = String::from_utf8_lossy(&raw1[..split1]).to_string();
        assert!(hdr1.starts_with("HTTP/1.1 200 OK"), "{hdr1}");
        assert!(!hdr1.to_ascii_lowercase().contains("content-encoding: gzip"));
        assert_eq!(&raw1[split1 + 4..], payload_bytes.as_slice());
        let etag = hdr1
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("etag")
                    .then(|| v.trim().to_string())
            })
            .expect("ETag missing");

        // 2. 206 Partial Content byte range.
        let mut s2 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req2 = format!(
            "GET {url} HTTP/1.1\r\nHost: {host_hdr}\r\nRange: bytes=10-29\r\nConnection: close\r\n\r\n"
        );
        s2.write_all(req2.as_bytes()).await.unwrap();
        let mut raw2 = Vec::new();
        s2.read_to_end(&mut raw2).await.unwrap();
        let split2 = raw2.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let hdr2 = String::from_utf8_lossy(&raw2[..split2]).to_string();
        assert!(hdr2.starts_with("HTTP/1.1 206 Partial Content"), "{hdr2}");
        assert_eq!(&raw2[split2 + 4..], &payload_bytes[10..30]);

        // 3. 416 Range Not Satisfiable beyond EOF.
        let mut s3 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req3 = format!(
            "GET {url} HTTP/1.1\r\nHost: {host_hdr}\r\nRange: bytes=9999999-\r\nConnection: close\r\n\r\n"
        );
        s3.write_all(req3.as_bytes()).await.unwrap();
        let mut raw3 = Vec::new();
        s3.read_to_end(&mut raw3).await.unwrap();
        let hdr3 = String::from_utf8_lossy(&raw3);
        assert!(
            hdr3.starts_with("HTTP/1.1 416 Range Not Satisfiable"),
            "{hdr3}"
        );

        // 4. 304 Not Modified on If-None-Match.
        let mut s4 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req4 = format!(
            "GET {url} HTTP/1.1\r\nHost: {host_hdr}\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"
        );
        s4.write_all(req4.as_bytes()).await.unwrap();
        let mut raw4 = Vec::new();
        s4.read_to_end(&mut raw4).await.unwrap();
        let hdr4 = String::from_utf8_lossy(&raw4);
        assert!(hdr4.starts_with("HTTP/1.1 304 Not Modified"), "{hdr4}");

        server.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn hosts_admin_crud_redacts_token_and_blocks_readonly() {
        let root = std::env::temp_dir().join(format!(
            "starfane_web_hosts_admin_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let mut cfg = crate::StarfaneConfig::default();
        cfg.paths.tmux = "/usr/bin/false".into();
        cfg.zellij.enabled = false;
        cfg.web.port = addr.port();
        cfg.web.auth_enabled = true;
        cfg.web
            .scoped_tokens
            .push(crate::config::ScopedTokenConfig {
                label: "viewer".into(),
                token: "ro-viewer-secret".into(),
                token_env: String::new(),
                read_only: true,
            });
        cfg.validate().unwrap();
        let cfg_path = root.join("starfane.toml");
        let core = Core::new_with_config_path(
            &crate::DaemonConfig {
                state_dir: root.join("state"),
                socket: root.join("state/starfaned.sock"),
                config: cfg,
                web_dir: None,
                foreground: true,
            },
            Some(cfg_path.clone()),
        )
        .unwrap();
        let admin_tok = core.web_token().to_string();
        let app = router(core);
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let base = format!("http://{addr}");
        let http = crate::http_client::shared_http_client();
        let timeout = Duration::from_secs(5);

        // 1. Read-only viewer blocked from GET /api/hosts/configs, /ssh-candidates, and POST /api/hosts
        let ro_hdrs = vec![
            ("Authorization".into(), "Bearer ro-viewer-secret".into()),
            ("Content-Type".into(), "application/json".into()),
        ];
        for (method, path, body_opt) in [
            ("GET", "/api/hosts/configs", None),
            ("GET", "/api/hosts/ssh-candidates", None),
            (
                "POST",
                "/api/hosts",
                Some(r#"{"id":"ro-test","kind":"ssh","ssh_target":"ro-test"}"#.as_bytes()),
            ),
        ] {
            let resp = http
                .request_bytes(
                    method,
                    &format!("{base}{path}"),
                    &ro_hdrs,
                    body_opt,
                    timeout,
                    1024 * 1024,
                    false,
                )
                .await
                .unwrap();
            assert_eq!(resp.status, 403, "{method} {path}: {}", resp.body_lossy());
        }

        let admin_hdrs = vec![
            ("Authorization".into(), format!("Bearer {admin_tok}")),
            ("Content-Type".into(), "application/json".into()),
        ];

        // 2. Admin adds Peer node with inline token -> response redacts secret into has_token: true
        let add_body = serde_json::json!({
            "id": "peer-qa",
            "display_name": "Peer QA",
            "kind": "peer",
            "endpoints": ["http://10.0.0.33:7878"],
            "token": "top-secret-peer-tok"
        })
        .to_string();
        let resp = http
            .request_bytes(
                "POST",
                &format!("{base}/api/hosts"),
                &admin_hdrs,
                Some(add_body.as_bytes()),
                timeout,
                1024 * 1024,
                false,
            )
            .await
            .unwrap();
        assert_eq!(resp.status, 200, "{}", resp.body_lossy());
        let txt = resp.body_lossy();
        assert!(txt.contains("\"has_token\":true"), "{txt}");
        assert!(!txt.contains("top-secret-peer-tok"), "{txt}");

        // 3. GET /api/hosts/configs also redacts secret
        let resp_get = http
            .request_bytes(
                "GET",
                &format!("{base}/api/hosts/configs"),
                &admin_hdrs,
                None,
                timeout,
                1024 * 1024,
                false,
            )
            .await
            .unwrap();
        assert_eq!(resp_get.status, 200);
        let txt_get = resp_get.body_lossy();
        assert!(txt_get.contains("\"id\":\"peer-qa\""), "{txt_get}");
        assert!(!txt_get.contains("top-secret-peer-tok"), "{txt_get}");

        // 4. PATCH preserves token and updates display_name
        let resp_patch = http
            .request_bytes(
                "PATCH",
                &format!("{base}/api/hosts/peer-qa"),
                &admin_hdrs,
                Some(br#"{"display_name":"Peer QA 2"}"#),
                timeout,
                1024 * 1024,
                false,
            )
            .await
            .unwrap();
        assert_eq!(resp_patch.status, 200, "{}", resp_patch.body_lossy());
        let txt_patch = resp_patch.body_lossy();
        assert!(
            txt_patch.contains("\"display_name\":\"Peer QA 2\""),
            "{txt_patch}"
        );
        assert!(txt_patch.contains("\"has_token\":true"), "{txt_patch}");

        // 5. DELETE removes node
        let resp_del = http
            .request_bytes(
                "DELETE",
                &format!("{base}/api/hosts/peer-qa"),
                &admin_hdrs,
                None,
                timeout,
                1024 * 1024,
                false,
            )
            .await
            .unwrap();
        assert_eq!(resp_del.status, 200, "{}", resp_del.body_lossy());
        let toml_after = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(!toml_after.contains("peer-qa"), "{toml_after}");

        server.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn json_etag_returns_304_and_gzips_large_payloads() {
        let payload = Bytes::from(
            serde_json::json!({
                "ok": true,
                "data": { "items": vec!["alpha-beta-gamma-delta-epsilon"; 1024] }
            })
            .to_string(),
        );
        assert!(payload.len() >= JSON_GZIP_THRESHOLD_BYTES);

        // 1. Initial GET with Accept-Encoding: gzip returns 200, weak ETag, Vary, and valid gzip bytes.
        let mut req_gz = HeaderMap::new();
        req_gz.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        let resp = json_bytes_etag_response(&req_gz, payload.clone());
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("ETag missing")
            .to_string();
        assert!(etag.starts_with("W/\"") && etag.ends_with('"'), "{etag}");
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        assert_eq!(
            resp.headers()
                .get(header::VARY)
                .and_then(|v| v.to_str().ok()),
            Some("Accept-Encoding")
        );
        let gz_bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        assert!(gz_bytes.len() < payload.len());
        let mut dec = flate2::read::GzDecoder::new(&gz_bytes[..]);
        let mut roundtrip = Vec::new();
        std::io::Read::read_to_end(&mut dec, &mut roundtrip).unwrap();
        assert_eq!(Bytes::from(roundtrip), payload);

        // 2. Conditional GET with matching weak ETag, strong ETag, comma-list, and `*` returns 304 empty body.
        let strong = etag.trim_start_matches("W/").to_string();
        let list_hdr = format!("\"other\", {strong}");
        for candidate in [etag.as_str(), strong.as_str(), list_hdr.as_str(), "*"] {
            let mut h = HeaderMap::new();
            h.insert(
                header::IF_NONE_MATCH,
                HeaderValue::from_str(candidate).unwrap(),
            );
            let r304 = json_bytes_etag_response(&h, payload.clone());
            assert_eq!(r304.status(), StatusCode::NOT_MODIFIED, "{candidate}");
            assert_eq!(
                r304.headers()
                    .get(header::ETAG)
                    .and_then(|v| v.to_str().ok()),
                Some(etag.as_str())
            );
            assert_eq!(
                r304.headers()
                    .get(header::VARY)
                    .and_then(|v| v.to_str().ok()),
                Some("Accept-Encoding")
            );
            let body304 = axum::body::to_bytes(r304.into_body(), 1024).await.unwrap();
            assert!(body304.is_empty());
        }

        // 3. Mismatched ETag or small payload without gzip returns uncompressed 200 OK.
        let small = Bytes::from_static(br#"{"ok":true,"data":{}}"#);
        let mut h_miss = HeaderMap::new();
        h_miss.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        h_miss.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"stale\""));
        let r_small = json_bytes_etag_response(&h_miss, small.clone());
        assert_eq!(r_small.status(), StatusCode::OK);
        assert!(r_small.headers().get(header::CONTENT_ENCODING).is_none());
        let b_small = axum::body::to_bytes(r_small.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(b_small, small);
    }

    #[tokio::test]
    async fn state_etag_ignores_uptime_ms_and_returns_304() {
        let s1 = Bytes::from_static(br#"{"ok":true,"data":{"sessions":[],"uptime_ms":24027}}"#);
        let s2 = Bytes::from_static(br#"{"ok":true,"data":{"sessions":[],"uptime_ms":10924087}}"#);
        let s3 = Bytes::from_static(
            br#"{"ok":true,"data":{"sessions":[{"id":"a"}],"uptime_ms":10924087}}"#,
        );
        let etag1 = fnv1a_weak_etag_ignoring_uptime_ms(&s1);
        let etag2 = fnv1a_weak_etag_ignoring_uptime_ms(&s2);
        let etag3 = fnv1a_weak_etag_ignoring_uptime_ms(&s3);
        assert_eq!(etag1, etag2);
        assert_ne!(etag1, etag3);

        // Escaped `"uptime_ms":` inside a string value must NOT be ignored.
        let e1 =
            Bytes::from_static(br#"{"ok":true,"data":{"msg":"\"uptime_ms\":1","uptime_ms":5}}"#);
        let e2 =
            Bytes::from_static(br#"{"ok":true,"data":{"msg":"\"uptime_ms\":2","uptime_ms":5}}"#);
        assert_ne!(
            fnv1a_weak_etag_ignoring_uptime_ms(&e1),
            fnv1a_weak_etag_ignoring_uptime_ms(&e2)
        );

        let mut h_inm = HeaderMap::new();
        h_inm.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&etag1).unwrap(),
        );
        let r304 = json_bytes_etag_response_with_etag(&h_inm, s2, etag2);
        assert_eq!(r304.status(), StatusCode::NOT_MODIFIED);
        let b304 = axum::body::to_bytes(r304.into_body(), 64).await.unwrap();
        assert!(b304.is_empty());

        // Original payload still retains uptime_ms on 200 OK.
        let r200 = json_bytes_etag_response_with_etag(&HeaderMap::new(), s1.clone(), etag1);
        assert_eq!(r200.status(), StatusCode::OK);
        let b200 = axum::body::to_bytes(r200.into_body(), 1024).await.unwrap();
        assert_eq!(b200, s1);
    }
}
