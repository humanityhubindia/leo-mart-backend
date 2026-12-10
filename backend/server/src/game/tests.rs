//! Game tests against a real SQLite file: persistence across a restart, the phase gates, the
//! live-board change flags and recovery from a failed write.

use super::*;
use crate::config::ServerConfig;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

const KEY: &str = "dev-key-0123456789ab";

fn temp_db(name: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "zhi-wedding-server-test-{}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst),
        name
    ));
    let _ = std::fs::remove_dir_all(&dir);
    // A folder that does not exist yet: opening must create it.
    dir.join("nested").join("wedding.db")
}

fn cfg() -> GameConfig {
    let (c, issues) = ServerConfig::from_env(|k| (k == "ADMIN_KEY").then(|| KEY.to_string()));
    assert!(issues.is_empty());
    c.game
}

struct T {
    game: Game,
    now: u64,
}

impl T {
    fn raw(&mut self, method: Method, path_and_query: &str, body: Value, admin: Admin) -> Answer {
        let (path, query) = path_and_query.split_once('?').unwrap_or((path_and_query, ""));
        let query: Vec<(String, String)> =
            query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let req = Req { method, path, admin, client: Some("203.0.113.1"), body: &body, query: &query };
        self.game.handle(&req, self.now)
    }

    fn call(&mut self, method: Method, path_and_query: &str, body: Value, admin: Admin) -> (u16, Value) {
        let a = self.raw(method, path_and_query, body, admin);
        (a.status, serde_json::from_str(&a.body).unwrap())
    }

    fn set_mode(&mut self, mode: &str) -> Value {
        let a = self.raw(Method::Post, "/admin/mode", json!({ "mode": mode }), Admin::Valid);
        assert_eq!((a.status, a.push, a.mode.map(Mode::as_str)), (200, Push::Now, Some(mode)), "{}", a.body);
        serde_json::from_str(&a.body).unwrap()
    }

    fn get(&mut self, path: &str) -> (u16, Value) {
        self.call(Method::Get, path, Value::Null, Admin::Absent)
    }

    fn admin_get(&mut self, path: &str) -> (u16, Value) {
        self.call(Method::Get, path, Value::Null, Admin::Valid)
    }

    fn start(&mut self, name: &str, phone: &str, test: bool) -> (u16, Value) {
        let admin = if test { Admin::Valid } else { Admin::Absent };
        self.call(Method::Post, "/start", json!({ "name": name, "phone": phone }), admin)
    }

    fn placements(&self, session_id: &str) -> Vec<zhi_game::Placement> {
        let store = self.game.store.as_ref().unwrap();
        let key = store.key_for_session(session_id).unwrap();
        store.player(&key).unwrap().puzzle.placements.clone()
    }

    /// Finds the next `n` placed words (one every `gap` ms). Returns the last answer.
    fn find(&mut self, session_id: &str, n: usize, gap: u64) -> (u16, Value) {
        let (_, s) = self.get(&format!("/session?id={session_id}"));
        let done: Vec<String> = s["session"]["found"].as_array().unwrap().iter().map(|f| f["word"].as_str().unwrap().to_string()).collect();
        let mut last = (0, Value::Null);
        for p in self.placements(session_id).into_iter().filter(|p| !done.contains(&p.word)).take(n) {
            self.now += gap;
            last = self.call(
                Method::Post,
                "/found",
                json!({ "sessionId": session_id, "word": p.word, "start": p.end, "end": p.start }),
                Admin::Absent,
            );
            assert_eq!(last.0, 200, "{}", last.1);
            assert_eq!(last.1["ok"], true, "{}", last.1);
        }
        last
    }
}

fn session_id(v: &Value) -> String {
    v["session"]["id"].as_str().unwrap().to_string()
}

#[test]
fn everything_survives_a_restart() {
    let path = temp_db("restart");
    let c = cfg();
    let mut t = T { game: Game::open(c.clone(), &path).unwrap(), now: c.start_ms + 60_000 };

    let (s, a) = t.start("Asha", "+91 98765-43210", false);
    assert_eq!(s, 200);
    let a = session_id(&a);
    let (_, fin) = t.find(&a, 8, 4_000);
    assert_eq!(fin["finished"], true);
    assert_eq!(fin["result"]["rank"], 1);
    assert_eq!(fin["result"]["durationMs"], 32_000);

    let (_, b) = t.start("Bala", "9123456780", false);
    let b = session_id(&b);
    t.find(&b, 2, 5_000);
    let (s, ended) = t.call(Method::Post, "/end", json!({ "sessionId": b }), Admin::Absent);
    assert_eq!((s, ended["status"].as_str()), (200, Some("ended")));

    let (_, c_) = t.start("Chitra", "7012345678", false);
    let c_id = session_id(&c_);
    t.find(&c_id, 1, 2_000);

    let (_, tst) = t.start("Organiser", "9876543210", true);
    let tst = session_id(&tst);
    t.find(&tst, 1, 1_000);

    let (_, status_before) = t.get("/status");
    let (_, admin_before) = t.admin_get("/admin/players");
    let mut sessions_before = Vec::new();
    for id in [&a, &b, &c_id, &tst] {
        sessions_before.push(t.get(&format!("/session?id={id}")).1);
    }
    let now = t.now;
    drop(t);

    // Restart: a new Game on the same file.
    let mut t = T { game: Game::open(c.clone(), &path).unwrap(), now };
    assert_eq!(t.get("/status").1, status_before);
    assert_eq!(status_before["players"], 3);
    assert_eq!(status_before["finished"], 1);
    assert_eq!(t.admin_get("/admin/players").1, admin_before, "players, finds (findMs), times and codes survive");
    for (id, before) in [&a, &b, &c_id, &tst].into_iter().zip(&sessions_before) {
        assert_eq!(&t.get(&format!("/session?id={id}")).1, before, "session {id}");
    }
    // The rules still hold for the reloaded games.
    let (s, look) = t.start("Someone", "7012345678", false);
    assert_eq!((s, look), (409, json!({ "error": "already_started" })));
    let (s, look) = t.start("Someone", "9876543210", false);
    assert_eq!((s, look["status"].as_str(), look["result"]["claimCode"].clone()), (200, Some("finished"), Value::Null));
    assert_eq!(look["result"]["durationMs"], 32_000);
    let (s, resumed) = t.start("Organiser", "9876543210", true);
    assert_eq!((s, session_id(&resumed)), (200, tst.clone()), "the test game resumes");
    let (_, more) = t.find(&c_id, 1, 3_000);
    assert_eq!(more["found"].as_array().unwrap().len(), 2, "the unfinished game goes on");

    // Organisers can read the file with sqlite3.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let rows: Vec<(i64, Option<i64>, String, String, i64)> = conn
        .prepare("SELECT rank, prize, name, phone, duration_ms FROM ranking")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows, [(1, Some(10_000), "Asha".to_string(), "9876543210".to_string(), 32_000)]);
    let (real, tests): (i64, i64) = conn
        .query_row("SELECT (SELECT count(*) FROM players), (SELECT count(*) FROM test_players)", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!((real, tests), (3, 1));
    let ended_at: Option<i64> = conn.query_row("SELECT ended_at FROM players WHERE phone = '9123456780'", [], |r| r.get(0)).unwrap();
    assert!(ended_at.is_some());
}

#[test]
fn phase_gates() {
    let path = temp_db("phases");
    let c = cfg();
    let mut t = T { game: Game::open(c.clone(), &path).unwrap(), now: c.start_ms - 1 };

    // ---- before
    assert_eq!(t.get("/status").1["phase"], "before");
    assert_eq!(t.start("Early", "9000000001", false), (403, json!({ "error": "not_open", "phase": "before" })));
    let (s, test) = t.start("Organiser", "9000000001", true);
    assert_eq!((s, test["session"]["test"].clone()), (200, Value::Bool(true)), "test mode works in any phase");
    let tid = session_id(&test);
    t.find(&tid, 1, 0);

    // ---- open (EVENT_START inclusive)
    t.now = c.start_ms;
    assert_eq!(t.get("/status").1["phase"], "open");
    let (s, x) = t.start("Xavier", "9000000002", false);
    assert_eq!(s, 200);
    let x = session_id(&x);
    assert_eq!(t.start("Xavier again", "9000000002", false), (409, json!({ "error": "already_started" })));
    let (_, fin) = t.find(&x, 8, 3_000);
    assert_eq!(fin["result"]["rank"], 1);
    let (_, y) = t.start("Yamini", "9000000003", false);
    let y = session_id(&y);
    t.find(&y, 1, 1_000);
    // EVENT_END is inclusive.
    t.now = c.end_ms;
    t.find(&y, 1, 0);

    // ---- closed, results hidden
    t.now = c.end_ms + 1;
    let (_, st) = t.get("/status");
    assert_eq!((st["phase"].as_str(), st["resultsOut"].as_bool()), (Some("closed"), Some(false)));
    let (_, s_y) = t.get(&format!("/session?id={y}"));
    let next = s_y["session"]["words"].as_array().unwrap().iter().map(|w| w.as_str().unwrap().to_string()).find(|w| !s_y["session"]["found"].as_array().unwrap().iter().any(|f| f["word"] == *w)).unwrap();
    let p = t.placements(&y).into_iter().find(|p| p.word == next).unwrap();
    let r = t.call(Method::Post, "/found", json!({ "sessionId": y, "word": p.word, "start": p.start, "end": p.end }), Admin::Absent);
    assert_eq!(r, (403, json!({ "error": "not_open", "phase": "closed" })), "no real play after the close");
    assert_eq!(t.start("Yamini", "9000000003", false), (403, json!({ "error": "not_open", "phase": "closed" })), "unfinished game after the close");
    assert_eq!(t.start("Late", "9000000004", false), (403, json!({ "error": "not_open", "phase": "closed" })), "new game after the close");
    let (s, look) = t.start("Xavier", "9000000002", false);
    assert_eq!((s, look["status"].as_str()), (200, Some("finished")), "a finished game can be looked up after the close");
    assert_eq!((look["result"]["rank"].clone(), look["result"]["prize"].clone(), look["result"]["claimCode"].clone()), (Value::Null, Value::Null, Value::Null));
    let (_, sx) = t.get(&format!("/session?id={x}"));
    assert_eq!(sx["result"]["rank"], Value::Null, "hidden");
    assert!(sx["result"]["claimCode"].is_string(), "the session id still gets its code");
    let (_, lb) = t.get("/leaderboard");
    assert_eq!((lb["entries"].clone(), lb["finished"].clone()), (json!([]), json!(1)));
    let board: Value = serde_json::from_str(&t.game.board_text(t.now).unwrap()).unwrap();
    assert_eq!((board["phase"].as_str(), board["entries"].clone()), (Some("closed"), json!([])));
    let (_, admin) = t.admin_get("/admin/players");
    assert_eq!(admin["entries"][0]["rank"], 1, "admin is never hidden");
    let (s, late_test) = t.start("Organiser 2", "9000000005", true);
    assert_eq!((s, late_test["status"].as_str()), (200, Some("playing")), "test mode after the close");

    // ---- results out
    t.now = c.results_ms;
    let (_, sx) = t.get(&format!("/session?id={x}"));
    assert_eq!((sx["result"]["rank"].clone(), sx["result"]["prize"].clone()), (json!(1), json!(10_000)));
    let (_, lb) = t.get("/leaderboard?limit=5");
    assert_eq!(lb["entries"].as_array().unwrap().len(), 1);
    assert_eq!(lb["resultsOut"], true);
    let board: Value = serde_json::from_str(&t.game.board_text(t.now).unwrap()).unwrap();
    assert_eq!(board["entries"], json!([{ "rank": 1, "name": "Xavier", "durationMs": 24_000 }]));
}

#[test]
fn board_changes_only_for_the_public_ranking() {
    let path = temp_db("board");
    let c = cfg();
    let mut t = T { game: Game::open(c.clone(), &path).unwrap(), now: c.start_ms + 1 };
    let changed = |t: &mut T, method: Method, path: &str, body: Value, admin: Admin| {
        let query: Vec<(String, String)> = Vec::new();
        let req = Req { method, path, admin, client: Some("x"), body: &body, query: &query };
        t.game.handle(&req, t.now).push == Push::Soon
    };
    let (_, r) = t.start("Real", "9111111111", false);
    let real = session_id(&r);
    let places = t.placements(&real);
    for (i, p) in places.iter().enumerate() {
        t.now += 3_000;
        let ch = changed(&mut t, Method::Post, "/found", json!({ "sessionId": real, "word": p.word, "start": p.start, "end": p.end }), Admin::Absent);
        assert_eq!(ch, i == places.len() - 1, "only the finishing find changes the board");
    }
    let (_, tt) = t.start("Test", "9222222222", true);
    let test = session_id(&tt);
    for p in t.placements(&test) {
        let ch = changed(&mut t, Method::Post, "/found", json!({ "sessionId": test, "word": p.word, "start": p.start, "end": p.end }), Admin::Valid);
        assert!(!ch, "test finishes never change the board");
    }
    let (_, q) = t.start("Quitter", "9333333333", false);
    assert!(!changed(&mut t, Method::Post, "/end", json!({ "sessionId": session_id(&q) }), Admin::Absent));
    assert!(changed(&mut t, Method::Post, "/admin/disqualify", json!({ "phone": "9111111111", "disqualified": true }), Admin::Valid));
    assert!(!changed(&mut t, Method::Post, "/admin/disqualify", json!({ "phone": "9111111111", "disqualified": true }), Admin::Valid));
    assert!(changed(&mut t, Method::Post, "/admin/disqualify", json!({ "phone": "9111111111", "disqualified": false }), Admin::Valid));
    assert!(!changed(&mut t, Method::Post, "/admin/clear-tests", json!({}), Admin::Valid));
}

#[test]
fn a_failed_write_answers_500_and_keeps_memory_equal_to_disk() {
    let path = temp_db("failed-write");
    let c = cfg();
    let mut t = T { game: Game::open(c.clone(), &path).unwrap(), now: c.start_ms + 1 };
    let (s, _) = t.start("Kept", "9444444444", false);
    assert_eq!(s, 200);

    let other = rusqlite::Connection::open(&path).unwrap();
    other.execute_batch("ALTER TABLE players RENAME TO players_away").unwrap();
    assert_eq!(t.start("Lost", "9555555555", false), (500, json!({ "error": "server_error" })));
    assert_eq!(t.get("/status").0, 500, "nothing is answered from memory that may be ahead of the disk");
    other.execute_batch("ALTER TABLE players_away RENAME TO players").unwrap();

    let (_, st) = t.get("/status");
    assert_eq!(st["players"], 1, "reloaded from disk: the failed start is gone");
    let (s, again) = t.start("Lost", "9555555555", false);
    assert_eq!((s, again["status"].as_str()), (200, Some("playing")), "the guest can simply try again");
    assert_eq!(t.start("Kept", "9444444444", false).0, 409);
}

#[test]
fn limiter_allows_the_whole_window_at_once_then_refills() {
    let mut l = Limiter::new(1500, 600_000);
    let t = 1_000_000;
    for i in 0..1500 {
        assert!(l.allows("a", t), "start {i} refused");
        l.hit("a", t);
    }
    assert!(!l.allows("a", t), "start 1501 allowed");
    assert!(l.allows("b", t), "other clients are separate");
    assert!(!l.allows("a", t + 399));
    assert!(l.allows("a", t + 400));
}

#[test]
fn admin_key_checks_and_lockout() {
    let mut fails = Limiter::new(ADMIN_FAILS_PER_WINDOW, ADMIN_FAIL_WINDOW_MS);
    assert_eq!(admin_check(None, Some(KEY), "x", &mut fails, 5), Admin::Off);
    assert_eq!(admin_check(Some(KEY), None, "x", &mut fails, 5), Admin::Absent);
    assert_eq!(admin_check(Some(KEY), Some("  "), "x", &mut fails, 5), Admin::Absent);
    assert_eq!(admin_check(Some(KEY), Some(&format!(" {KEY} ")), "x", &mut fails, 5), Admin::Valid);
    for _ in 0..20 {
        assert_eq!(admin_check(Some(KEY), Some("nope"), "x", &mut fails, 5), Admin::Wrong);
    }
    assert_eq!(admin_check(Some(KEY), Some(KEY), "x", &mut fails, 5), Admin::Blocked, "even the right key");
    assert_eq!(admin_check(Some(KEY), Some(KEY), "y", &mut fails, 5), Admin::Valid, "other networks");
    assert_eq!(admin_check(Some(KEY), Some(KEY), "x", &mut fails, 5 + 30_000), Admin::Valid, "one more try every 30 s");
}

#[test]
fn mode_gates_play_hides_ranks_and_survives_a_restart() {
    let path = temp_db("mode");
    let c = cfg();
    let mut t = T { game: Game::open(c.clone(), &path).unwrap(), now: c.start_ms + 1_000 };
    let (_, st) = t.get("/status");
    assert_eq!((st["mode"].as_str(), st["phase"].as_str()), (Some("auto"), Some("open")));
    let (_, f) = t.start("Fast", "9600000001", false);
    let fast = session_id(&f);
    t.find(&fast, 8, 3_000);
    let (_, m) = t.start("Mid", "9600000002", false);
    let mid = session_id(&m);
    t.find(&mid, 1, 1_000);

    for bad in [json!({}), json!({ "mode": "Closed" }), json!({ "mode": 1 }), json!({ "mode": "paused" })] {
        assert_eq!(t.call(Method::Post, "/admin/mode", bad, Admin::Valid), (400, json!({ "error": "bad_request" })));
    }
    assert_eq!(t.call(Method::Post, "/admin/mode", json!({ "mode": "closed" }), Admin::Absent).0, 401);
    assert_eq!(t.call(Method::Get, "/admin/mode", Value::Null, Admin::Valid).0, 404);

    // ---- forced closed in the middle of the scheduled open phase
    let body = t.set_mode("closed");
    assert_eq!(body, t.get("/status").1, "the answer is /status in the new mode");
    assert_eq!((body["phase"].as_str(), body["mode"].as_str()), (Some("closed"), Some("closed")));
    assert_eq!(body["startsAt"], c.start_str.as_str(), "the schedule is still reported as configured");
    let (_, s) = t.get(&format!("/session?id={mid}"));
    let left = s["session"]["words"].as_array().unwrap().iter().find(|w| !s["session"]["found"].as_array().unwrap().iter().any(|f| f["word"] == **w)).unwrap().clone();
    let p = t.placements(&mid).into_iter().find(|p| p.word == left).unwrap();
    let find = json!({ "sessionId": mid, "word": p.word, "start": p.start, "end": p.end });
    assert_eq!(t.call(Method::Post, "/found", find.clone(), Admin::Absent), (403, json!({ "error": "not_open", "phase": "closed" })));
    assert_eq!(t.start("Mid", "9600000002", false), (403, json!({ "error": "not_open", "phase": "closed" })));
    assert_eq!(t.start("New", "9600000003", false), (403, json!({ "error": "not_open", "phase": "closed" })));
    let (_, lb) = t.get("/leaderboard");
    assert_eq!((lb["entries"].clone(), lb["mode"].as_str(), lb["phase"].as_str()), (json!([]), Some("closed"), Some("closed")), "ranks hidden");
    assert_eq!(t.get(&format!("/session?id={fast}")).1["result"]["rank"], Value::Null);
    let board: Value = serde_json::from_str(&t.game.board_text(t.now).unwrap()).unwrap();
    assert_eq!((board["mode"].as_str(), board["phase"].as_str(), board["entries"].clone()), (Some("closed"), Some("closed"), json!([])));
    let (_, admin) = t.admin_get("/admin/players");
    assert_eq!((admin["mode"].as_str(), admin["entries"][0]["rank"].clone()), (Some("closed"), json!(1)), "admin never hidden");
    let (s, test) = t.start("Organiser", "9600000004", true);
    assert_eq!((s, test["status"].as_str()), (200, Some("playing")), "test mode still works");

    // ---- restart: the mode is stored
    let now = t.now;
    drop(t);
    let mut t = T { game: Game::open(c.clone(), &path).unwrap(), now };
    assert_eq!(t.game.mode(), Mode::Closed);
    let (_, st) = t.get("/status");
    assert_eq!((st["mode"].as_str(), st["phase"].as_str()), (Some("closed"), Some("closed")));
    let conn = rusqlite::Connection::open(&path).unwrap();
    let (mode, changed): (String, Option<i64>) = conn.query_row("SELECT mode, changed_at FROM control", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!((mode.as_str(), changed), ("closed", Some(c.start_ms as i64 + 1_000 + 8 * 3_000 + 1_000)));

    // ---- forced closed after RESULTS_AT: results are out
    t.now = c.results_ms;
    assert_eq!(t.get(&format!("/session?id={fast}")).1["result"]["rank"], 1);
    assert_eq!(t.get("/leaderboard").1["entries"].as_array().unwrap().len(), 1);

    // ---- forced open before the schedule: play goes on, ranks shown
    t.now = c.start_ms - 3_600_000;
    let body = t.set_mode("open");
    assert_eq!((body["phase"].as_str(), body["mode"].as_str()), (Some("open"), Some("open")));
    assert_eq!(t.call(Method::Post, "/found", find, Admin::Absent).1["ok"], true, "the guest mid-game continues");
    let (s, n) = t.start("New", "9600000003", false);
    assert_eq!((s, n["status"].as_str()), (200, Some("playing")));
    assert_eq!(t.get("/leaderboard").1["entries"].as_array().unwrap().len(), 1, "live ranks while forced open");
    // ---- forced open after the end
    t.now = c.end_ms + 1;
    assert_eq!(t.get("/status").1["phase"], "open");
    assert_eq!(t.start("New", "9600000003", false).0, 409);

    // ---- back to auto: the schedule rules again
    let body = t.set_mode("auto");
    assert_eq!((body["phase"].as_str(), body["mode"].as_str()), (Some("closed"), Some("auto")));
    assert_eq!(t.get("/leaderboard").1["entries"], json!([]), "after EVENT_END, before RESULTS_AT: hidden");
}

#[test]
fn reset_backs_up_first_removes_everyone_and_keeps_the_mode() {
    let path = temp_db("reset");
    let dir = path.parent().unwrap().to_path_buf();
    let backups = |dir: &std::path::Path| -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with("before-reset-"))
            .collect();
        v.sort();
        v
    };
    let c = cfg();
    let mut t = T { game: Game::open(c.clone(), &path).unwrap(), now: c.start_ms + 1_000 };
    let (_, a) = t.start("Asha", "9700000001", false);
    let a = session_id(&a);
    t.find(&a, 8, 3_000);
    t.start("Bala", "9700000002", false);
    t.start("Organiser", "9700000003", true);
    t.set_mode("open");
    // Use up the start allowance of this network.
    for _ in 0..1_500 {
        t.start("Bala", "9700000002", false);
    }
    assert_eq!(t.start("Bala", "9700000002", false), (429, json!({ "error": "rate_limited" })));

    // ---- refused without the exact confirm: nothing deleted, no backup
    for bad in [json!({}), json!({ "confirm": "reset" }), json!({ "confirm": "RESET " }), json!({ "confirm": true })] {
        assert_eq!(t.call(Method::Post, "/admin/reset", bad, Admin::Valid), (400, json!({ "error": "confirm_required" })));
    }
    assert_eq!(t.call(Method::Post, "/admin/reset", json!({ "confirm": "RESET" }), Admin::Wrong).0, 401);
    assert_eq!(t.get("/status").1["players"], 2);
    assert!(backups(&dir).is_empty());

    // ---- reset
    let ans = t.raw(Method::Post, "/admin/reset", json!({ "confirm": "RESET" }), Admin::Valid);
    assert_eq!((ans.status, ans.push, ans.reset), (200, Push::Now, true));
    let body: Value = serde_json::from_str(&ans.body).unwrap();
    let name = body["backup"].as_str().unwrap().to_string();
    assert_eq!((body["ok"].clone(), body["players"].clone(), body["tests"].clone()), (json!(true), json!(2), json!(1)));
    let stamp = name.strip_prefix("before-reset-").and_then(|r| r.strip_suffix("Z.db")).unwrap();
    assert!(stamp.len() == 15 && stamp.as_bytes()[8] == b'T' && stamp.bytes().enumerate().all(|(i, b)| i == 8 || b.is_ascii_digit()), "{name}");
    assert_eq!(backups(&dir), std::slice::from_ref(&name));
    // The backup holds the old games, readable with sqlite3.
    let old = rusqlite::Connection::open(dir.join(&name)).unwrap();
    let counts: (i64, i64, String) = old
        .query_row("SELECT (SELECT count(*) FROM players), (SELECT count(*) FROM test_players), (SELECT name FROM ranking WHERE rank = 1)", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    assert_eq!(counts, (2, 1, "Asha".to_string()));
    drop(old);

    // Everything gone, the mode kept, the start allowance back.
    let (_, st) = t.get("/status");
    assert_eq!((st["players"].clone(), st["finished"].clone(), st["mode"].as_str()), (json!(0), json!(0), Some("open")));
    assert_eq!(t.get(&format!("/session?id={a}")).0, 404);
    assert_eq!(t.admin_get("/admin/players").1["entries"], json!([]));
    let board: Value = serde_json::from_str(&t.game.board_text(t.now).unwrap()).unwrap();
    assert_eq!((board["players"].clone(), board["entries"].clone()), (json!(0), json!([])));
    let (s, again) = t.start("Asha", "9700000001", false);
    assert_eq!((s, again["status"].as_str()), (200, Some("playing")), "a phone can play again after a reset");

    // A second reset in the same second gets its own backup file.
    let (s, second) = t.call(Method::Post, "/admin/reset", json!({ "confirm": "RESET" }), Admin::Valid);
    assert_eq!((s, second["players"].clone(), second["tests"].clone()), (200, json!(1), json!(0)));
    assert_ne!(second["backup"], name.as_str());
    assert_eq!(backups(&dir).len(), 2);

    // Restart: still empty, mode still open.
    drop(t);
    let mut t = T { game: Game::open(c, &path).unwrap(), now: 0 };
    t.now = t.game.cfg.start_ms + 2;
    let (_, st) = t.get("/status");
    assert_eq!((st["players"].clone(), st["mode"].as_str()), (json!(0), Some("open")));
}
