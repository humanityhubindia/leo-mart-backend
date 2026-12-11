//! The game: a port of the Worker's `backend/src/game.rs` (the `WeddingGame` Durable Object).
//! Implements backend/API.md.
//!
//! One [`Game`] owns every player, behind one mutex in main.rs, so every request is decided and
//! written in turn, as in the Durable Object: decide against memory, write the changed row to
//! SQLite (fsynced), then answer. If a write fails, memory is dropped and reloaded from SQLite
//! (like the Worker dropping its cache), and the request gets `500 server_error`.

use std::collections::HashMap;
use std::path::Path;

use serde::Serialize;
use serde_json::{json, Value};

use crate::config::{GameConfig, Mode, Phase};
use crate::db::Db;
use crate::orders::{self, Orders};
use crate::store::{self, FoundWord, Player, Store};
use crate::util::{self, ct_eq, iso, log_phone, Iso};

pub const MAX_BODY_BYTES: usize = 8 * 1024;
const LEADERBOARD_DEFAULT: usize = 10;
const LEADERBOARD_MAX: usize = 100;
/// Entries in a live board message.
pub const BOARD_ENTRIES: usize = 100;

/// `/start` calls with a valid name and phone, per client network (IPv4 address or IPv6 /64), in
/// any 10 minutes (see the Worker for why it is this high). Organisers are not counted.
const STARTS_PER_WINDOW: u64 = 1500;
const START_WINDOW_MS: u64 = 10 * 60 * 1000;
/// Wrong `X-Admin-Key` values per client network in any 10 minutes; after that the key is not
/// checked at all from there (admin endpoints answer 429), so it cannot be guessed online.
pub const ADMIN_FAILS_PER_WINDOW: u64 = 20;
pub const ADMIN_FAIL_WINDOW_MS: u64 = 10 * 60 * 1000;

/// What the `X-Admin-Key` header amounts to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Admin {
    /// `ADMIN_KEY` is not set: admin and test mode are off, the header is ignored.
    Off,
    /// No header.
    Absent,
    Wrong,
    /// Too many wrong keys from this client: the header is not checked.
    Blocked,
    Valid,
}

/// Generic cell rate algorithm: at most `per_window` events in any `window_ms` per client, with
/// the whole allowance usable at once. One number per client. (Same as the Worker.)
pub struct Limiter {
    cost_ms: u64,
    window_ms: u64,
    /// Theoretical arrival time per client.
    tat: HashMap<String, u64>,
}

impl Limiter {
    pub fn new(per_window: u64, window_ms: u64) -> Limiter {
        Limiter { cost_ms: (window_ms / per_window.max(1)).max(1), window_ms, tat: HashMap::new() }
    }

    pub fn allows(&self, client: &str, now: u64) -> bool {
        let tat = self.tat.get(client).copied().unwrap_or(0).max(now);
        tat + self.cost_ms - now <= self.window_ms
    }

    pub fn hit(&mut self, client: &str, now: u64) {
        if self.tat.len() >= 10_000 {
            self.tat.retain(|_, t| *t > now);
        }
        let tat = self.tat.get(client).copied().unwrap_or(0).max(now);
        self.tat.insert(client.to_string(), tat + self.cost_ms);
    }
}

/// The Worker's `admin_check`: what the header means for this client, counting wrong keys.
pub fn admin_check(admin_key: Option<&str>, given: Option<&str>, client: &str, fails: &mut Limiter, now: u64) -> Admin {
    let Some(key) = admin_key else {
        return Admin::Off;
    };
    let Some(given) = given.map(str::trim).filter(|g| !g.is_empty()) else {
        return Admin::Absent;
    };
    if !fails.allows(client, now) {
        return Admin::Blocked;
    }
    if ct_eq(given, key) {
        return Admin::Valid;
    }
    fails.hit(client, now);
    Admin::Wrong
}

/// The refusal for an admin path when the key is not valid: (status, error code, log line).
/// `None` = go ahead.
pub fn admin_refusal(admin: Admin, admin_path: &str, who: &str) -> Option<(u16, &'static str, Option<String>)> {
    match admin {
        Admin::Valid => None,
        Admin::Off => Some((503, "admin_disabled", None)),
        Admin::Blocked => {
            Some((429, "rate_limited", Some(format!("admin {admin_path} refused: too many wrong keys from {who}"))))
        }
        Admin::Absent | Admin::Wrong => {
            let why = if admin == Admin::Absent { "no key" } else { "wrong key" };
            Some((401, "unauthorized", Some(format!("admin {admin_path} refused: {why} from {who}"))))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Method {
    Get,
    Post,
    Other,
}

/// Everything a decision needs from the request.
pub struct Req<'a> {
    pub method: Method,
    /// The path after `/api/wedding` (e.g. `/start`).
    pub path: &'a str,
    pub admin: Admin,
    /// Rate-limit key ([`util::client_key`]); `None` only in tests.
    pub client: Option<&'a str>,
    /// The parsed JSON object (`Null` for GET).
    pub body: &'a Value,
    pub query: &'a [(String, String)],
}

/// When the live board must be sent again.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Push {
    None,
    /// ~400 ms later, merged with other changes (a finish, a disqualify).
    Soon,
    /// At once (a mode change, a reset).
    Now,
}

/// The answer: status, JSON text, and what else the server must do.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub body: String,
    pub push: Push,
    /// The game mode was set (the broadcaster re-arms its timers for it).
    pub mode: Option<Mode>,
    /// Everything was reset: the rate-limit counters outside the game are cleared too.
    pub reset: bool,
}

impl Answer {
    pub(crate) fn plain(status: u16, body: String) -> Answer {
        Answer { status, body, push: Push::None, mode: None, reset: false }
    }
}

enum Write {
    None,
    Save(String),
    DeleteTests(Vec<String>),
    /// Set the game mode; the answer is `/status` in the new mode.
    Mode(Mode),
    /// Back up, then delete every player; the answer gets the counts and the backup name.
    Reset,
}

enum Body {
    Json(Value),
    /// Already serialized (list responses are written straight from the index).
    Text(String),
}

/// What one request decided: the response plus the write that must land first.
struct Outcome {
    status: u16,
    body: Body,
    write: Write,
    board_changed: bool,
    /// One line for the log, written once the change is stored.
    log: Option<String>,
}

type Flow = Result<Outcome, String>;

fn reply(status: u16, body: Value) -> Outcome {
    Outcome { status, body: Body::Json(body), write: Write::None, board_changed: false, log: None }
}

fn reply_serialized<T: Serialize>(body: &T) -> Flow {
    let text = serde_json::to_string(body).map_err(|e| e.to_string())?;
    Ok(Outcome { status: 200, body: Body::Text(text), write: Write::None, board_changed: false, log: None })
}

fn err(status: u16, code: &str) -> Outcome {
    reply(status, json!({ "error": code }))
}

fn not_a_match() -> Outcome {
    reply(200, json!({ "ok": false, "error": "not_a_match" }))
}

impl Outcome {
    fn logged(mut self, line: String) -> Outcome {
        self.log = Some(line);
        self
    }
}

pub fn error_body(code: &str) -> String {
    json!({ "error": code }).to_string()
}

struct Ctx<'a> {
    now: u64,
    cfg: &'a GameConfig,
    mode: Mode,
    req: &'a Req<'a>,
}

impl Ctx<'_> {
    fn query(&self, name: &str) -> Option<&str> {
        self.req.query.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// The phase in force (the organisers' mode, else the schedule).
    fn phase(&self) -> Phase {
        self.cfg.effective_phase(self.mode, self.now)
    }

    fn show_rank(&self) -> bool {
        !self.cfg.ranks_hidden_in(self.mode, self.now)
    }

    fn body(&self) -> &Value {
        self.req.body
    }

    fn who(&self) -> &str {
        self.req.client.unwrap_or("-")
    }
}

pub struct Game {
    cfg: GameConfig,
    db: Db,
    /// `None` after a failed write until it is reloaded from SQLite.
    store: Option<Store>,
    starts: Limiter,
    /// The organisers' game mode (stored in SQLite).
    mode: Mode,
    /// Shop orders (same database; untouched by the game's reset).
    orders: Orders,
}

impl Game {
    /// Opens the database and loads every player and the mode.
    pub fn open(cfg: GameConfig, path: &Path) -> Result<Game, String> {
        let db = Db::open(path)?;
        let mut game = Game {
            cfg,
            db,
            store: None,
            starts: Limiter::new(STARTS_PER_WINDOW, START_WINDOW_MS),
            mode: Mode::Auto,
            orders: Orders::default(),
        };
        game.reload()?;
        Ok(game)
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// (Re)builds memory from SQLite.
    pub fn reload(&mut self) -> Result<(), String> {
        self.store = None;
        self.mode = self.db.load_mode()?;
        let (players, bad) = self.db.load()?;
        for b in bad {
            tracing::error!("skipped unreadable record {b}");
        }
        self.store = Some(Store::from_players(players));
        Ok(())
    }

    /// Drops memory (after a panic while it was being changed); the next request reloads it.
    pub fn invalidate(&mut self) {
        self.store = None;
    }

    fn store(&mut self) -> Result<&mut Store, String> {
        if self.store.is_none() {
            self.reload()?;
        }
        self.store.as_mut().ok_or_else(|| "store not loaded".to_string())
    }

    /// (all players incl. tests, real players, real non-disqualified finishers)
    pub fn stats(&mut self) -> Result<(usize, usize, usize), String> {
        let s = self.store()?;
        let (players, finished) = s.counts();
        Ok((s.len(), players, finished))
    }

    pub fn ping(&mut self) -> Result<(), String> {
        self.store()?;
        self.db.ping()
    }

    pub fn checkpoint(&self) -> Result<(i64, i64, i64), String> {
        self.db.checkpoint()
    }

    /// Stored shop orders.
    pub fn order_count(&self) -> Result<usize, String> {
        self.db.order_count()
    }

    /// Decides one request, stores the change, and answers.
    pub fn handle(&mut self, req: &Req, now: u64) -> Answer {
        // Shop orders do not need the players in memory.
        if orders::owns(req.path) {
            return self.orders.handle(&self.db, req, now);
        }
        let server_error = || Answer::plain(500, error_body("server_error"));
        if let Err(e) = self.store() {
            tracing::error!("cannot load the players from SQLite: {e}");
            return server_error();
        }
        let ctx = Ctx { now, cfg: &self.cfg, mode: self.mode, req };
        let flow = match self.store.as_mut() {
            Some(store) => route(store, &mut self.starts, &ctx),
            None => Err("store not loaded".into()),
        };
        let outcome = match flow {
            Ok(o) => o,
            Err(e) => {
                tracing::error!("{e}");
                return server_error();
            }
        };
        let mut answer = Answer::plain(outcome.status, String::new());
        answer.push = if outcome.board_changed { Push::Soon } else { Push::None };
        let mut log = outcome.log;
        let mut body = outcome.body;
        match outcome.write {
            // Mode and reset change memory only once the disk has them.
            Write::Mode(mode) => {
                if let Err(e) = self.db.save_mode(mode, now) {
                    tracing::error!("storage write failed (mode {}): {e}", mode.as_str());
                    return server_error();
                }
                let old = std::mem::replace(&mut self.mode, mode);
                let store = self.store.as_ref().ok_or("store not loaded");
                let Ok(store) = store else {
                    return server_error();
                };
                let ctx = Ctx { now, cfg: &self.cfg, mode, req };
                body = Body::Json(status_json(store, &ctx));
                log = Some(format!(
                    "admin mode: {} -> {} (phase now {}) (from {})",
                    old.as_str(),
                    mode.as_str(),
                    ctx.phase().as_str(),
                    ctx.who()
                ));
                answer.push = Push::Now;
                answer.mode = Some(mode);
            }
            Write::Reset => match self.db.reset(now) {
                Ok((backup, real, tests)) => {
                    self.store = Some(Store::default());
                    self.starts = Limiter::new(STARTS_PER_WINDOW, START_WINDOW_MS);
                    body = Body::Json(json!({ "ok": true, "players": real, "tests": tests, "backup": backup }));
                    log = Some(format!(
                        "admin reset: removed {real} real and {tests} test games; backup {backup}; mode stays {} (from {})",
                        self.mode.as_str(),
                        req.client.unwrap_or("-")
                    ));
                    answer.push = Push::Now;
                    answer.reset = true;
                }
                Err(e) => {
                    // The backup comes first: if it failed, nothing was deleted.
                    tracing::error!("admin reset failed, nothing deleted: {e}");
                    return server_error();
                }
            },
            write => {
                if let Err(e) = self.persist(&write) {
                    // Memory may now be ahead of the disk: drop it, reload what is stored.
                    tracing::error!("storage write failed ({}): {e}", log.as_deref().unwrap_or("-"));
                    if let Err(e) = self.reload() {
                        tracing::error!("reload after the failed write also failed: {e}");
                    }
                    return server_error();
                }
            }
        }
        if let Some(line) = &log {
            tracing::info!("{line}");
        }
        answer.body = match body {
            Body::Json(v) => v.to_string(),
            Body::Text(t) => t,
        };
        answer
    }

    fn persist(&self, write: &Write) -> Result<(), String> {
        match write {
            Write::None | Write::Mode(_) | Write::Reset => Ok(()),
            Write::Save(key) => {
                let player = self.store.as_ref().and_then(|s| s.player(key)).ok_or_else(|| format!("{key}: not in memory"))?;
                self.db.save(player)
            }
            Write::DeleteTests(phones) if phones.is_empty() => Ok(()),
            Write::DeleteTests(phones) => self.db.delete_tests(phones),
        }
    }

    /// The live board message for `now`.
    pub fn board_text(&mut self, now: u64) -> Result<String, String> {
        self.store()?;
        let store = self.store.as_ref().ok_or_else(|| "store not loaded".to_string())?;
        serde_json::to_string(&board(store, &self.cfg, self.mode, now)).map_err(|e| e.to_string())
    }
}

/// The live board message.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Board<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    phase: &'static str,
    players: usize,
    finished: usize,
    results_at: &'a str,
    results_out: bool,
    /// EC2 server only: the organisers' mode.
    mode: &'static str,
    entries: Vec<store::BoardRow<'a>>,
    at: Iso,
}

fn board<'a>(store: &'a Store, cfg: &'a GameConfig, mode: Mode, now: u64) -> Board<'a> {
    let (players, finished) = store.counts();
    Board {
        kind: "board",
        phase: cfg.effective_phase(mode, now).as_str(),
        players,
        finished,
        results_at: &cfg.results_str,
        results_out: cfg.results_out(now),
        mode: mode.as_str(),
        entries: if cfg.ranks_hidden_in(mode, now) { Vec::new() } else { store.board_entries(BOARD_ENTRIES) },
        at: Iso(now),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LeaderboardBody<'a> {
    phase: &'static str,
    players: usize,
    finished: usize,
    results_at: &'a str,
    results_out: bool,
    mode: &'static str,
    entries: Vec<store::LeaderboardRow<'a>>,
}

#[derive(Serialize)]
struct AdminPlayers<'a> {
    mode: &'static str,
    entries: Vec<store::AdminRow<'a>>,
}

fn route(store: &mut Store, starts: &mut Limiter, ctx: &Ctx) -> Flow {
    let (method, path) = (ctx.req.method, ctx.req.path);
    if let Some(admin_path) = path.strip_prefix("/admin/") {
        if let Some((status, code, log)) = admin_refusal(ctx.req.admin, admin_path, ctx.who()) {
            let refused = err(status, code);
            return Ok(match log {
                Some(line) => refused.logged(line),
                None => refused,
            });
        }
        return match (method, admin_path) {
            (Method::Get, "players") => {
                let entries = store.admin_entries();
                let n = entries.len();
                Ok(reply_serialized(&AdminPlayers { mode: ctx.mode.as_str(), entries })?.logged(format!("admin players: {n} listed (from {})", ctx.who())))
            }
            (Method::Post, "clear-tests") => Ok(clear_tests(store, ctx)),
            (Method::Post, "disqualify") => Ok(disqualify(store, ctx)),
            (Method::Post, "mode") => Ok(set_mode(ctx)),
            (Method::Post, "reset") => Ok(reset(store, ctx)),
            _ => Ok(err(404, "bad_request")),
        };
    }
    match (method, path) {
        (Method::Get, "/status") => Ok(status(store, ctx)),
        (Method::Post, "/start") => start(store, starts, ctx),
        (Method::Get, "/session") => Ok(session(store, ctx)),
        (Method::Post, "/found") => Ok(found(store, ctx)),
        (Method::Post, "/end") => Ok(end(store, ctx)),
        (Method::Get, "/leaderboard") => leaderboard(store, ctx),
        _ => Ok(err(404, "bad_request")),
    }
}

fn status(store: &Store, ctx: &Ctx) -> Outcome {
    reply(200, status_json(store, ctx))
}

fn status_json(store: &Store, ctx: &Ctx) -> Value {
    let (players, finished) = store.counts();
    json!({
        "phase": ctx.phase().as_str(),
        "startsAt": ctx.cfg.start_str,
        "endsAt": ctx.cfg.end_str,
        "resultsAt": ctx.cfg.results_str,
        "resultsOut": ctx.cfg.results_out(ctx.now),
        "now": iso(ctx.now),
        "couple": ctx.cfg.couple,
        "prizes": store::prizes_json(),
        "players": players,
        "finished": finished,
        "mode": ctx.mode.as_str(),
    })
}

/// `POST /admin/mode` `{"mode": "auto"|"open"|"closed"}` (EC2 server only). Stored first; the
/// answer is `/status` in the new mode (built in [`Game::handle`]).
fn set_mode(ctx: &Ctx) -> Outcome {
    let Some(mode) = ctx.body().get("mode").and_then(Value::as_str).and_then(Mode::parse) else {
        return err(400, "bad_request");
    };
    Outcome { status: 200, body: Body::Json(Value::Null), write: Write::Mode(mode), board_changed: false, log: None }
}

/// `POST /admin/reset` `{"confirm": "RESET"}` (EC2 server only): backup, then every player gone.
/// The work is done in [`Game::handle`] so memory changes only after the disk did.
fn reset(store: &Store, ctx: &Ctx) -> Outcome {
    if ctx.body().get("confirm").and_then(Value::as_str) != Some("RESET") {
        return err(400, "confirm_required")
            .logged(format!("admin reset refused: no confirm (from {}); {} games kept", ctx.who(), store.len()));
    }
    Outcome { status: 200, body: Body::Json(Value::Null), write: Write::Reset, board_changed: false, log: None }
}

fn leaderboard(store: &Store, ctx: &Ctx) -> Flow {
    let (players, finished) = store.counts();
    let limit = ctx
        .query("limit")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map_or(LEADERBOARD_DEFAULT, |n| n.clamp(1, LEADERBOARD_MAX));
    reply_serialized(&LeaderboardBody {
        phase: ctx.phase().as_str(),
        mode: ctx.mode.as_str(),
        players,
        finished,
        results_at: &ctx.cfg.results_str,
        results_out: ctx.cfg.results_out(ctx.now),
        entries: if ctx.show_rank() { store.leaderboard_entries(limit) } else { Vec::new() },
    })
}

/// A JSON string field (numbers are accepted for the phone, as some clients send them that way).
fn text_field(body: &Value, name: &str) -> Option<String> {
    match body.get(name)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn start(store: &mut Store, starts: &mut Limiter, ctx: &Ctx) -> Flow {
    let Some(name) = ctx.body().get("name").and_then(Value::as_str).and_then(zhi_game::normalize_name) else {
        return Ok(err(400, "invalid_name"));
    };
    let Some(phone) = text_field(ctx.body(), "phone").as_deref().and_then(zhi_game::normalize_phone) else {
        return Ok(err(400, "invalid_phone"));
    };
    let test = ctx.req.admin == Admin::Valid;
    let phase = ctx.phase();
    let open = test || phase == Phase::Open;
    let key = if test { store::test_key(&phone) } else { store::real_key(&phone) };
    // Some(true) = a game still being played, Some(false) = finished or ended.
    let playing = store.meta(&key).map(|m| m.finished_at.is_none() && m.ended_at.is_none());
    let who = format!("phone={} test={test} from {}", log_phone(&phone), ctx.who());

    if !test {
        if let Some(client) = ctx.req.client {
            if !starts.allows(client, ctx.now) {
                // Not logged at info: a script hammering /start would flood the journal.
                tracing::debug!("start 429 rate_limited {who}");
                return Ok(err(429, "rate_limited"));
            }
            starts.hit(client, ctx.now);
        }
    }

    let state = |store: &Store| store.state_json(&key, ctx.now, ctx.show_rank(), false).ok_or_else(|| format!("{key}: player disappeared"));
    match playing {
        // Finished or ended: the result, in any phase (a winner may look it up from another
        // device after the close). Looked up by phone, not by session id: no claim code.
        Some(false) => {
            let body = state(store)?;
            let what = body.get("status").and_then(Value::as_str).unwrap_or("?").to_string();
            return Ok(reply(200, body).logged(format!("start lookup: {what} {who}")));
        }
        // An organiser's test game resumes: same puzzle, same startedAt (the clock kept running).
        Some(true) if open && test => return Ok(reply(200, state(store)?).logged(format!("start resume (test game) {who}"))),
        // A real game in progress is never handed out by phone number (anyone may know it); the
        // device that started it continues with `/session?id`.
        Some(true) if open => return Ok(err(409, "already_started").logged(format!("start 409 already_started {who}"))),
        _ if !open => {
            return Ok(reply(403, json!({ "error": "not_open", "phase": phase.as_str() }))
                .logged(format!("start 403 not_open ({}) {who}", phase.as_str())))
        }
        _ => {}
    }

    let mut session_id = util::random_hex_id()?;
    while store.session_taken(&session_id) {
        session_id = util::random_hex_id()?;
    }
    let mut claim_code = zhi_game::claim_code(util::random_u64()?);
    let mut tries = 0;
    while store.code_taken(&claim_code) {
        tries += 1;
        if tries > 1000 {
            return Err("could not find a free claim code".into());
        }
        claim_code = zhi_game::claim_code(util::random_u64()?);
    }
    let puzzle = zhi_game::generate_puzzle(util::random_u64()?);

    let player = Player {
        name,
        phone,
        test,
        disqualified: false,
        session_id,
        claim_code,
        started_at: ctx.now,
        finished_at: None,
        ended_at: None,
        puzzle,
        found: Vec::new(),
        found_at: Vec::new(),
    };
    let body = json!({ "status": "playing", "session": store::session_json(&player, ctx.now) });
    let line = format!("start new game {who} name={:?}", player.name);
    store.insert(key.clone(), player);
    Ok(Outcome { status: 200, body: Body::Json(body), write: Write::Save(key), board_changed: false, log: Some(line) })
}

fn session(store: &Store, ctx: &Ctx) -> Outcome {
    let state = ctx
        .query("id")
        .and_then(|id| store.key_for_session(id))
        .and_then(|key| store.state_json(&key, ctx.now, ctx.show_rank(), true));
    match state {
        Some(body) => reply(200, body),
        None => err(404, "no_session"),
    }
}

/// `[r, c]` with two non-negative integers.
fn cell_field(body: &Value, name: &str) -> Option<zhi_game::Cell> {
    let arr = body.get(name)?.as_array()?;
    if arr.len() != 2 {
        return None;
    }
    let r = usize::try_from(arr[0].as_u64()?).ok()?;
    let c = usize::try_from(arr[1].as_u64()?).ok()?;
    Some([r, c])
}

/// The player key for the body's `sessionId`.
fn session_player(store: &Store, ctx: &Ctx) -> Option<String> {
    ctx.body().get("sessionId").and_then(Value::as_str).and_then(|id| store.key_for_session(id))
}

fn found(store: &mut Store, ctx: &Ctx) -> Outcome {
    let Some(key) = session_player(store, ctx) else {
        return err(404, "no_session");
    };
    let Some(meta) = store.meta(&key) else {
        return err(404, "no_session");
    };
    let (test, finished, ended) = (meta.test, meta.finished_at.is_some(), meta.ended_at.is_some());
    if finished {
        let result = store.result_json(&key, ctx.show_rank(), true);
        return reply(409, json!({ "error": "already_finished", "result": result }));
    }
    if ended {
        let result = store.result_json(&key, ctx.show_rank(), true);
        return reply(409, json!({ "error": "game_ended", "result": result }));
    }
    // Real games are played only while open (also if EVENT_START is moved later mid-game, or
    // the organisers close the game by hand).
    let phase = ctx.phase();
    if !test && phase != Phase::Open {
        return reply(403, json!({ "error": "not_open", "phase": phase.as_str() }));
    }

    let now = ctx.now;
    let Some(player) = store.player_mut(&key) else {
        return err(404, "no_session");
    };
    let Some(word) = ctx.body().get("word").and_then(Value::as_str) else {
        return not_a_match();
    };
    if !player.puzzle.words.iter().any(|w| w == word) {
        return not_a_match();
    }
    if player.found.iter().any(|f| f.word == word) {
        return reply(200, json!({ "ok": false, "error": "already_found" }));
    }
    let (Some(start), Some(end)) = (cell_field(ctx.body(), "start"), cell_field(ctx.body(), "end")) else {
        return not_a_match();
    };
    let Some((first, last)) = zhi_game::check_selection(&player.puzzle, word, start, end) else {
        return not_a_match();
    };

    player.found.push(FoundWord { word: word.to_string(), start: first, end: last });
    player.found_at.push(now);
    let done = player.found.len() >= player.puzzle.words.len();
    if done {
        player.finished_at = Some(now);
    }
    let found_list = serde_json::to_value(&player.found).unwrap_or(Value::Null);
    let (count, total, phone) = (player.found.len(), player.puzzle.words.len(), log_phone(&player.phone));
    let board_changed = store.commit(&key);
    let (body, log) = if done {
        let result = store.result_json(&key, ctx.show_rank(), true);
        let m = store.meta(&key);
        let duration = m.and_then(|m| m.duration_ms()).unwrap_or(0);
        let suspicious = m.is_some_and(|m| zhi_game::looks_automated(duration, &m.find_ms));
        let line = format!(
            "finish phone={phone} test={test} duration={}.{:03}s rank={} suspicious={suspicious}",
            duration / 1000,
            duration % 1000,
            store.rank_of(&key).map_or("-".to_string(), |r| r.to_string()),
        );
        (json!({ "ok": true, "finished": true, "found": found_list, "result": result }), Some(line))
    } else {
        tracing::debug!("found {count}/{total} phone={phone} test={test}");
        (json!({ "ok": true, "finished": false, "found": found_list }), None)
    };
    Outcome { status: 200, body: Body::Json(body), write: Write::Save(key), board_changed, log }
}

/// `POST /end`: the guest gives up. Final; the game never ranks.
fn end(store: &mut Store, ctx: &Ctx) -> Outcome {
    let Some(key) = session_player(store, ctx) else {
        return err(404, "no_session");
    };
    let Some(meta) = store.meta(&key) else {
        return err(404, "no_session");
    };
    let (finished, ended) = (meta.finished_at.is_some(), meta.ended_at.is_some());
    if finished {
        let result = store.result_json(&key, ctx.show_rank(), true);
        return reply(409, json!({ "error": "already_finished", "result": result }));
    }
    if ended {
        let result = store.result_json(&key, ctx.show_rank(), true);
        return reply(200, json!({ "status": "ended", "result": result }));
    }
    let Some(player) = store.player_mut(&key) else {
        return err(404, "no_session");
    };
    player.ended_at = Some(ctx.now);
    let line = format!(
        "end (gave up) phone={} test={} found={}/{}",
        log_phone(&player.phone),
        player.test,
        player.found.len(),
        player.puzzle.words.len()
    );
    let board_changed = store.commit(&key);
    let body = json!({ "status": "ended", "result": store.result_json(&key, ctx.show_rank(), true) });
    Outcome { status: 200, body: Body::Json(body), write: Write::Save(key), board_changed, log: Some(line) }
}

fn clear_tests(store: &mut Store, ctx: &Ctx) -> Outcome {
    let phones = store.remove_tests();
    let removed = phones.len();
    Outcome {
        status: 200,
        body: Body::Json(json!({ "removed": removed })),
        write: Write::DeleteTests(phones),
        board_changed: false,
        log: Some(format!("admin clear-tests: removed {removed} (from {})", ctx.who())),
    }
}

/// JavaScript-style truthiness, like the mock's `Boolean(body.disqualified)`.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn disqualify(store: &mut Store, ctx: &Ctx) -> Outcome {
    let Some(phone) = text_field(ctx.body(), "phone").as_deref().and_then(zhi_game::normalize_phone) else {
        return err(404, "no_session");
    };
    let key = store::real_key(&phone);
    let disqualified = truthy(ctx.body().get("disqualified"));
    let Some(player) = store.player_mut(&key) else {
        return err(404, "no_session");
    };
    player.disqualified = disqualified;
    let board_changed = store.commit(&key);
    Outcome {
        status: 200,
        body: Body::Json(json!({ "ok": true })),
        write: Write::Save(key),
        board_changed,
        log: Some(format!("admin disqualify phone={} disqualified={disqualified} (from {})", log_phone(&phone), ctx.who())),
    }
}

#[cfg(test)]
mod tests;
