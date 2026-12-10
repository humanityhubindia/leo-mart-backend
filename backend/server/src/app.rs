//! Shared server state.

use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use axum::extract::ws::Utf8Bytes;
use tokio::sync::{watch, Notify};

use crate::config::{Mode, ServerConfig};
use crate::game::{Game, Limiter, ADMIN_FAILS_PER_WINDOW, ADMIN_FAIL_WINDOW_MS};

pub struct AppState {
    pub cfg: ServerConfig,
    /// Every player, behind one mutex: requests are decided and stored one at a time, like the
    /// Durable Object.
    game: Mutex<Game>,
    pub admin_fails: Mutex<Limiter>,
    pub live: Live,
    /// Becomes `true` when the server is stopping.
    pub shutdown: watch::Receiver<bool>,
}

/// The live board.
pub struct Live {
    /// The latest board text sent to every viewer.
    pub board: watch::Sender<Utf8Bytes>,
    /// The public board changed: send it again (~400 ms later, merged with other changes).
    pub dirty: Notify,
    /// Send the board at once (mode change, reset); the broadcaster also re-arms its timers.
    pub now: Notify,
    /// The game mode, mirrored for the broadcaster's phase timers (the game holds the truth).
    pub mode: watch::Sender<Mode>,
    /// Open (or opening) viewer sockets.
    pub viewers: AtomicUsize,
}

impl AppState {
    pub fn new(cfg: ServerConfig, game: Game, shutdown: watch::Receiver<bool>) -> AppState {
        let mode = game.mode();
        AppState {
            cfg,
            game: Mutex::new(game),
            admin_fails: Mutex::new(Limiter::new(ADMIN_FAILS_PER_WINDOW, ADMIN_FAIL_WINDOW_MS)),
            live: Live {
                board: watch::Sender::new(Utf8Bytes::default()),
                dirty: Notify::new(),
                now: Notify::new(),
                mode: watch::Sender::new(mode),
                viewers: AtomicUsize::new(0),
            },
            shutdown,
        }
    }

    /// Clears the wrong-admin-key counters (after a reset).
    pub fn clear_admin_fails(&self) {
        *self.admin_fails.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Limiter::new(ADMIN_FAILS_PER_WINDOW, ADMIN_FAIL_WINDOW_MS);
    }

    /// Runs `f` with the game locked, on tokio's blocking pool (a change waits for SQLite's fsync,
    /// which must not stall the async workers).
    pub async fn with_game<T, F>(self: &Arc<Self>, f: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&mut Game) -> T + Send + 'static,
    {
        let app = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let mut guard = match app.game.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    // A request panicked while changing memory: trust only what is on disk.
                    tracing::error!("a request panicked while holding the game; reloading it from SQLite");
                    let mut g = poisoned.into_inner();
                    app.game.clear_poison();
                    g.invalidate();
                    g
                }
            };
            f(&mut guard)
        })
        .await
        .map_err(|e| format!("request task failed: {e}"))
    }
}
