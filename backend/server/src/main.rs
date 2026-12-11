//! zhi-wedding-server: the wedding word hunt API (backend/API.md) as one standalone process, for a
//! single machine (AWS EC2 in Mumbai) behind Caddy, with SQLite on local disk. Drop-in for the
//! Cloudflare Worker in ../src: same paths, bodies, status codes and live board. Also takes the
//! shop's cash-on-delivery orders (orders.rs; the Worker has no orders).
//!
//! Configuration is environment variables only; see config.rs. Logs go to stdout (journald or
//! `docker logs`), one line per start, finish, give-up and admin action; phones are masked and the
//! admin key is never logged.
//!
//! SIGTERM / Ctrl-C: stop accepting, finish in-flight requests, close live viewers with 1001,
//! checkpoint the SQLite WAL into the database file, exit 0.

mod app;
mod config;
mod db;
mod game;
mod http;
mod live;
mod orders;
mod store;
mod util;

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

use crate::app::AppState;
use crate::config::{Mode, ServerConfig};
use crate::game::Game;
use crate::util::{ist, now_ms};

/// How long live viewers get to close politely at shutdown.
const VIEWER_CLOSE_WAIT: Duration = Duration::from_secs(5);

#[tokio::main]
async fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::stdout().is_terminal())
        .with_target(false)
        .init();

    let (cfg, issues) = ServerConfig::from_env(|name| std::env::var(name).ok());
    let mut fatal = false;
    for issue in issues {
        if issue.fatal {
            tracing::error!("config: {}", issue.message);
            fatal = true;
        } else {
            tracing::warn!("config: {}", issue.message);
        }
    }
    if fatal {
        return ExitCode::from(2);
    }
    match run(cfg).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cfg: ServerConfig) -> Result<(), String> {
    let mut game = Game::open(cfg.game.clone(), &cfg.db_path)?;
    let (all, players, finished) = game.stats()?;
    log_startup(&cfg, game.mode(), all, players, finished);
    tracing::info!("shop orders stored: {}", game.order_count()?);

    let listener = TcpListener::bind(cfg.bind).await.map_err(|e| format!("cannot listen on {}: {e}", cfg.bind))?;
    tracing::info!("listening on http://{}", cfg.bind);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let app = Arc::new(AppState::new(cfg, game, shutdown_rx));
    let broadcaster = tokio::spawn(live::broadcaster(Arc::clone(&app)));
    let router = Router::new().fallback(http::handle).with_state(Arc::clone(&app));

    let stop = async move {
        wait_for_signal().await;
        tracing::info!("stopping: no new connections, finishing requests, closing live viewers");
        let _ = shutdown_tx.send(true);
    };
    let served = axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(stop)
        .await
        .map_err(|e| format!("server error: {e}"));

    // Upgraded WebSockets are not tracked by the HTTP server: wait for them to close.
    let deadline = Instant::now() + VIEWER_CLOSE_WAIT;
    while app.live.viewers.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let left = app.live.viewers.load(Ordering::SeqCst);
    if left > 0 {
        tracing::warn!("{left} live viewers did not close in time");
    }
    let _ = broadcaster.await;

    match app.with_game(|g| g.checkpoint()).await {
        Ok(Ok((busy, log, done))) => {
            tracing::info!("database checkpointed (busy={busy}, wal frames={log}, copied={done}); stopped cleanly")
        }
        Ok(Err(e)) | Err(e) => tracing::error!("final checkpoint failed (data is safe in the WAL): {e}"),
    }
    served
}

fn log_startup(cfg: &ServerConfig, mode: Mode, all: usize, players: usize, finished: usize) {
    let g = &cfg.game;
    let now = now_ms();
    tracing::info!(
        "zhi-wedding-server {}: now {} (system clock), phase {} (mode {}{}){}",
        env!("CARGO_PKG_VERSION"),
        ist(now),
        g.effective_phase(mode, now).as_str(),
        mode.as_str(),
        if mode == Mode::Auto { "" } else { ", set by the organisers; POST /admin/mode auto to follow the schedule" },
        if g.ranks_hidden_in(mode, now) { ", results hidden until RESULTS_AT" } else { "" }
    );
    tracing::info!(
        "event: opens {} ({}), closes {} ({}), results {} ({}); couple {:?}",
        g.start_str,
        ist(g.start_ms),
        g.end_str,
        ist(g.end_ms),
        g.results_str,
        ist(g.results_ms),
        g.couple
    );
    tracing::info!(
        "database {}: {all} games loaded ({players} real, {finished} ranked finishers, {} test)",
        cfg.db_path.display(),
        all - players
    );
    if g.admin_key.is_some() {
        tracing::info!("admin endpoints and test mode: on");
    } else {
        tracing::warn!("ADMIN_KEY is not set: admin endpoints answer 503 admin_disabled and test mode is off");
    }
    if cfg.allowed_origins.is_empty() {
        tracing::info!("CORS: off (ALLOWED_ORIGINS empty); live board accepts any Origin");
    } else {
        tracing::info!("CORS and live-board Origin: {}", cfg.allowed_origins.join(", "));
    }
    if cfg.trust_proxy {
        let list: Vec<String> = cfg.trusted_proxies.iter().map(ToString::to_string).collect();
        tracing::info!("client address: rightmost X-Forwarded-For from peers in {}", list.join(", "));
    } else {
        tracing::info!("client address: TCP peer (TRUST_PROXY off)");
    }
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => tracing::info!("got Ctrl-C (SIGINT)"),
                    _ = term.recv() => tracing::info!("got SIGTERM"),
                }
            }
            Err(e) => {
                tracing::warn!("cannot listen for SIGTERM ({e}); only Ctrl-C stops the server cleanly");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("got Ctrl-C");
    }
}
