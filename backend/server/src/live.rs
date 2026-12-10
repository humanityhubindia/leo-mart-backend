//! `GET /api/wedding/live`: the live board over WebSocket (the Worker's hibernatable sockets +
//! alarm, with tokio tasks and timers instead).
//!
//! - On connect the viewer gets the current board. A change to the public board (a real finish, a
//!   disqualify or undo) only marks it dirty; the broadcaster sends it ~400 ms later, several
//!   changes together, the same text to every viewer.
//! - The broadcaster also sends it at EVENT_START, EVENT_END and RESULTS_AT (in a forced mode
//!   only at RESULTS_AT), and at once after an organiser's mode change or reset.
//! - `"ping"` → `"pong"`; a message over 1 KB closes the socket with 1009; anything else is
//!   ignored. At shutdown every viewer gets a close frame (1001).

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Request};
use axum::http::header;
use axum::response::Response;

use crate::app::AppState;
use crate::http::{allowed_origin, error};
use crate::util::now_ms;

pub const MAX_VIEWERS: usize = 2000;
const MAX_WS_MESSAGE_BYTES: usize = 1024;
/// A board change is sent this long after it happens; changes in between go out together.
const BROADCAST_DELAY_MS: u64 = 400;
/// A viewer that cannot take a message for this long is dropped.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// The broadcaster re-reads the clock at least this often (in case it was stepped).
const MAX_SLEEP_MS: u64 = 30_000;

/// One viewer slot; freed when dropped (also if the upgrade never completes).
pub struct ViewerSlot(Arc<AppState>);

impl Drop for ViewerSlot {
    fn drop(&mut self) {
        self.0.live.viewers.fetch_sub(1, Ordering::SeqCst);
    }
}

pub async fn upgrade(app: &Arc<AppState>, req: Request, origin: Option<&str>) -> Response {
    let upgrade = req.headers().get(header::UPGRADE).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !upgrade.trim().eq_ignore_ascii_case("websocket") {
        return error(426, "upgrade_required");
    }
    // Browsers always send Origin; only a page from a listed origin may open the live board.
    if !app.cfg.allowed_origins.is_empty() {
        if let Some(o) = origin.filter(|o| allowed_origin(&app.cfg, Some(o)).is_none()) {
            tracing::debug!("live: refused Origin {o:?}");
            return error(403, "bad_request");
        }
    }
    let open = app.live.viewers.fetch_add(1, Ordering::SeqCst);
    let slot = ViewerSlot(Arc::clone(app));
    if open >= MAX_VIEWERS {
        return error(503, "too_many_viewers");
    }
    let (mut parts, _body) = req.into_parts();
    let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => ws,
        Err(_) => return error(426, "upgrade_required"),
    };
    let app = Arc::clone(app);
    // tungstenite refuses frames over 64 KB outright; up to that the 1 KB rule below closes the
    // socket with 1009 as the Worker does.
    ws.max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .on_failed_upgrade(|e| tracing::debug!("live: upgrade failed: {e}"))
        .on_upgrade(move |socket| viewer(socket, app, slot))
}

async fn send_text(socket: &mut WebSocket, text: Utf8Bytes) -> Result<(), ()> {
    match tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Text(text))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

/// Sends a close frame, then waits briefly for the other side's close (a polite close).
async fn close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let frame = Message::Close(Some(CloseFrame { code, reason: Utf8Bytes::from_static(reason) }));
    if tokio::time::timeout(SEND_TIMEOUT, socket.send(frame)).await.is_err() {
        return;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(_)) = socket.recv().await {}
    })
    .await;
}

async fn viewer(mut socket: WebSocket, app: Arc<AppState>, _slot: ViewerSlot) {
    let mut boards = app.live.board.subscribe();
    boards.borrow_and_update();
    let mut shutdown = app.shutdown.clone();
    if *shutdown.borrow_and_update() {
        close(&mut socket, 1001, "server restarting").await;
        return;
    }
    let first = match app.with_game(|g| g.board_text(now_ms())).await {
        Ok(Ok(text)) => text,
        Ok(Err(e)) | Err(e) => {
            tracing::error!("live: board on connect: {e}");
            close(&mut socket, 1011, "error").await;
            return;
        }
    };
    if send_text(&mut socket, first.into()).await.is_err() {
        return;
    }
    loop {
        tokio::select! {
            changed = boards.changed() => {
                if changed.is_err() {
                    break;
                }
                let text = boards.borrow_and_update().clone();
                if send_text(&mut socket, text).await.is_err() {
                    break;
                }
            }
            msg = socket.recv() => match msg {
                None => break,
                // Mostly a message over the 64 KB frame limit; a broken connection ignores it.
                Some(Err(_)) => {
                    close(&mut socket, 1009, "message too big").await;
                    break;
                }
                Some(Ok(Message::Text(t))) => {
                    if t.len() > MAX_WS_MESSAGE_BYTES {
                        close(&mut socket, 1009, "message too big").await;
                        break;
                    }
                    if t.as_str() == "ping" && send_text(&mut socket, Utf8Bytes::from_static("pong")).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Binary(b))) => {
                    if b.len() > MAX_WS_MESSAGE_BYTES {
                        close(&mut socket, 1009, "message too big").await;
                        break;
                    }
                }
                // The close handshake is answered by tungstenite; the next recv ends the loop.
                Some(Ok(_)) => {}
            },
            _ = shutdown.changed() => {
                close(&mut socket, 1001, "server restarting").await;
                break;
            }
        }
    }
}

/// Sends the board to every viewer: ~400 ms after a change, and at every phase boundary.
pub async fn broadcaster(app: Arc<AppState>) {
    let cfg = app.cfg.game.clone();
    let mut shutdown = app.shutdown.clone();
    let mut pending: Option<u64> = None;
    loop {
        let now = now_ms();
        // Re-read every round, so a mode change re-arms the phase timers.
        let mode = *app.live.mode.borrow();
        let boundary = cfg.next_boundary_in(mode, now);
        let wake = [pending, boundary, Some(now + MAX_SLEEP_MS)].into_iter().flatten().min().unwrap_or(now + MAX_SLEEP_MS);
        tokio::select! {
            _ = app.live.now.notified() => {
                pending = None;
                broadcast(&app, now_ms()).await;
                continue;
            }
            _ = app.live.dirty.notified(), if pending.is_none() => {
                pending = Some(now_ms() + BROADCAST_DELAY_MS);
                continue;
            }
            _ = tokio::time::sleep(Duration::from_millis(wake.saturating_sub(now))) => {}
            _ = shutdown.changed() => return,
        }
        let now = now_ms();
        let due = pending.is_some_and(|t| now >= t) || boundary.is_some_and(|t| now >= t);
        if due {
            pending = None;
            broadcast(&app, now).await;
        }
    }
}

async fn broadcast(app: &Arc<AppState>, now: u64) {
    if app.live.board.receiver_count() == 0 {
        return; // nobody watching; the next viewer gets the board when connecting
    }
    match app.with_game(move |g| g.board_text(now)).await {
        Ok(Ok(text)) => {
            app.live.board.send_replace(Utf8Bytes::from(text));
        }
        Ok(Err(e)) | Err(e) => tracing::error!("live board: {e}"),
    }
}
