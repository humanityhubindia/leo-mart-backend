//! HTTP layer: one handler for every path, routing like the Worker (`backend/src/lib.rs` + the
//! Durable Object's `handle`), plus CORS, the client address and the health check.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use axum::body::{Body, HttpBody};
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method as HttpMethod, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use crate::app::AppState;
use crate::config::ServerConfig;
use crate::game::{admin_check, error_body, Method, Push, Req, MAX_BODY_BYTES};
use crate::live;
use crate::orders::ORDER_MAX_BODY_BYTES;
use crate::util::{self, now_ms};

/// An over-limit body is still read (and dropped) up to this size, so the client gets the 400.
const DRAIN_MAX_BYTES: usize = 1024 * 1024;
/// A request body must arrive within this time.
const BODY_TIMEOUT: Duration = Duration::from_secs(15);

/// A JSON response with `Cache-Control: no-store` (every JSON response has it).
pub fn json(status: u16, body: String) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

pub fn error(status: u16, code: &str) -> Response {
    json(status, error_body(code))
}

/// The origin, if `ALLOWED_ORIGINS` lists it (exact match, case-insensitive).
pub fn allowed_origin<'a>(cfg: &ServerConfig, origin: Option<&'a str>) -> Option<&'a str> {
    let origin = origin?;
    cfg.allowed_origins.iter().any(|a| a.eq_ignore_ascii_case(origin)).then_some(origin)
}

/// CORS for the listed origins only; no credentials. Nothing at all when the list is empty.
fn add_cors(cfg: &ServerConfig, origin: Option<&str>, headers: &mut HeaderMap) {
    if cfg.allowed_origins.is_empty() {
        return;
    }
    headers.append(header::VARY, HeaderValue::from_static("Origin"));
    if let Some(value) = allowed_origin(cfg, origin).and_then(|o| HeaderValue::from_str(o).ok()) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
}

/// Answer to a CORS preflight from a listed origin (Access-Control-Allow-Origin is added after).
fn preflight() -> Response {
    (
        StatusCode::NO_CONTENT,
        [
            (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, POST, OPTIONS"),
            (header::ACCESS_CONTROL_ALLOW_HEADERS, "Content-Type, X-Admin-Key"),
            (header::ACCESS_CONTROL_MAX_AGE, "600"),
            (header::CACHE_CONTROL, "no-store"),
        ],
    )
        .into_response()
}

pub async fn handle(State(app): State<Arc<AppState>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, req: Request) -> Response {
    let origin = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()).map(str::to_string);
    let mut res = dispatch(&app, peer, req, origin.as_deref()).await;
    add_cors(&app.cfg, origin.as_deref(), res.headers_mut());
    res
}

/// `/api/wedding` → `""`, `/api/wedding/x` → `"/x"`, anything else → `None`.
fn wedding_path(path: &str) -> Option<&str> {
    if path == "/api/wedding" {
        return Some("");
    }
    path.strip_prefix("/api/wedding").filter(|rest| rest.starts_with('/'))
}

async fn dispatch(app: &Arc<AppState>, peer: SocketAddr, req: Request, origin: Option<&str>) -> Response {
    let Some(path) = wedding_path(req.uri().path()).map(str::to_string) else {
        // Other /api/* paths, like the Worker. The shop itself is not served here.
        return error(404, "bad_request");
    };
    let method = req.method().clone();
    if method == HttpMethod::OPTIONS
        && allowed_origin(&app.cfg, origin).is_some()
        && req.headers().contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
    {
        return preflight();
    }
    let max_body = body_limit(&path);
    let declared = req.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
    if declared.is_some_and(|n| n > max_body as u64) {
        return error(400, "bad_request");
    }
    if method == HttpMethod::GET && path == "/live" {
        return live::upgrade(app, req, origin).await;
    }
    if method == HttpMethod::GET && path == "/health" {
        return health(app).await;
    }

    let forwarded = req.headers().get_all("x-forwarded-for").iter().filter_map(|v| v.to_str().ok());
    let ip = util::client_ip(peer.ip(), forwarded, app.cfg.trust_proxy, &app.cfg.trusted_proxies);
    let client = util::client_key(ip);
    let given_key = req.headers().get("x-admin-key").map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    let admin = {
        let mut fails = app.admin_fails.lock().unwrap_or_else(PoisonError::into_inner);
        admin_check(app.cfg.game.admin_key.as_deref(), given_key.as_deref(), &client, &mut fails, now_ms())
    };
    let query: Vec<(String, String)> = Query::try_from_uri(req.uri()).map(|Query(q)| q).unwrap_or_default();
    let method = match method {
        HttpMethod::GET => Method::Get,
        HttpMethod::POST => Method::Post,
        _ => Method::Other,
    };

    let body = if method == Method::Post {
        let Some(text) = read_body(req.into_body(), max_body).await else {
            return error(400, "bad_request");
        };
        // An empty body counts as `{}`; anything that is not a JSON object is a bad request.
        // serde_json stops nesting at 128 levels.
        if text.trim().is_empty() {
            Value::Object(Default::default())
        } else {
            match serde_json::from_str::<Value>(&text) {
                Ok(v @ Value::Object(_)) => v,
                _ => return error(400, "bad_request"),
            }
        }
    } else {
        Value::Null
    };

    let answer = app
        .with_game(move |g| {
            let req = Req { method, path: &path, admin, client: Some(&client), body: &body, query: &query };
            // The clock is read once the body is in and the game is ours, so neither a slow
            // upload nor waiting for another request counts against a player.
            g.handle(&req, now_ms())
        })
        .await;
    match answer {
        Ok(a) => {
            if let Some(mode) = a.mode {
                app.live.mode.send_replace(mode);
            }
            if a.reset {
                app.clear_admin_fails();
            }
            match a.push {
                Push::None => {}
                Push::Soon => app.live.dirty.notify_one(),
                Push::Now => app.live.now.notify_one(),
            }
            json(a.status, a.body)
        }
        Err(e) => {
            tracing::error!("{e}");
            error(500, "server_error")
        }
    }
}

/// The request body limit for a path (after `/api/wedding`): 16 KB for a shop order, else 8 KB.
fn body_limit(path: &str) -> usize {
    if path == "/orders" {
        ORDER_MAX_BODY_BYTES
    } else {
        MAX_BODY_BYTES
    }
}

/// The body as text, or `None` if it is over `max` bytes (also without a Content-Length) or not
/// UTF-8. Past `max` nothing more is kept, but the rest is read and dropped (up to 1 MB / 15 s) so
/// the client can finish sending and read the 400 (as the Workers runtime does); a bigger or
/// slower body just gets the 400 and the connection closed.
async fn read_body(mut body: Body, max: usize) -> Option<String> {
    let mut buf: Vec<u8> = Vec::new();
    let mut seen: usize = 0;
    let read = async {
        while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
            let Ok(data) = frame.ok()?.into_data() else {
                continue; // trailers
            };
            seen = seen.saturating_add(data.len());
            if seen > DRAIN_MAX_BYTES {
                return None;
            }
            if seen <= max {
                buf.extend_from_slice(&data);
            }
        }
        Some(())
    };
    tokio::time::timeout(BODY_TIMEOUT, read).await.ok()??;
    if seen > max {
        return None;
    }
    String::from_utf8(buf).ok()
}

/// `GET /api/wedding/health`: 200 `{"ok":true}` once SQLite answers `SELECT 1`.
async fn health(app: &Arc<AppState>) -> Response {
    match app.with_game(|g| g.ping()).await {
        Ok(Ok(())) => json(200, r#"{"ok":true}"#.to_string()),
        Ok(Err(e)) | Err(e) => {
            tracing::error!("health check failed: {e}");
            error(503, "server_error")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_limits_per_path() {
        assert_eq!(body_limit("/orders"), 16 * 1024);
        for path in ["/start", "/found", "/admin/orders/status", "/admin/reset", "/orders/x"] {
            assert_eq!(body_limit(path), 8 * 1024, "{path}");
        }
    }

    #[tokio::test]
    async fn bodies_are_cut_at_the_limit() {
        let order = 16 * 1024;
        assert_eq!(read_body(Body::from(vec![b'a'; order]), order).await.map(|s| s.len()), Some(order));
        assert_eq!(read_body(Body::from(vec![b'a'; order + 1]), order).await, None);
        assert_eq!(read_body(Body::from(vec![b'a'; MAX_BODY_BYTES + 1]), MAX_BODY_BYTES).await, None);
        assert_eq!(read_body(Body::from(vec![0xff, 0xfe]), order).await, None, "not UTF-8");
    }
}
