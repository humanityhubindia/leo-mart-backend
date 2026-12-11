//! SQLite on the instance disk. Every change is written (and fsynced: WAL + `synchronous=FULL`)
//! before the request is answered, and everything is read back at boot, so a restart or crash
//! keeps every player, find and time.
//!
//! Tables are meant to be read by people on the day, e.g.
//!   sqlite3 wedding.db "select * from ranking limit 5"
//!   sqlite3 wedding.db "select name, phone, claim_code from players where phone = '9876543210'"
//!
//! - `players`: one row per real game (one per phone).
//! - `test_players`: organisers' test games (same columns; they never rank). clear-tests empties it.
//! - `ranking` (view): real, finished, not disqualified, in prize order, with India times.
//! - `control`: one row, the organisers' game mode (`auto` | `open` | `closed`) and when it was
//!   last set (`changed_at`, ms; NULL = never).
//! - `orders` (schema v3): shop orders, one row each (see orders.rs). The game's reset never
//!   touches them: `sqlite3 wedding.db "select order_id, status, name, phone, total from orders"`.
//!
//! Times are ms since 1970 (server clock). JSON columns: `puzzle` (grid, words and the secret
//! placements), `found` (`[{word,start,end}]`), `found_at` (ms per accepted word) and the orders'
//! `items`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

use crate::config::Mode;
use crate::orders::{Address, Customer, Order, Status};
use crate::store::{FoundWord, Player};
use crate::util::{iso, Iso};

/// 2: players, test_players, control, ranking. 3: + orders (added in place to a v2 file).
const SCHEMA_VERSION: i64 = 3;

/// Shop orders (schema v3). Amounts in rupees, computed by the server.
const ORDERS_TABLE: &str = "
CREATE TABLE IF NOT EXISTS orders (
  id          INTEGER PRIMARY KEY,              -- in the order they were placed
  order_id    TEXT    NOT NULL UNIQUE,          -- ZM-261211-007
  ist_day     TEXT    NOT NULL,                 -- 261211: India date it was placed (YYMMDD)
  day_seq     INTEGER NOT NULL,                 -- 7: number within that India day, from 1
  created_at  INTEGER NOT NULL,                 -- ms since 1970, server clock
  updated_at  INTEGER NOT NULL,                 -- ms; the last status change
  status      TEXT    NOT NULL DEFAULT 'new'
              CHECK (status IN ('new', 'confirmed', 'shipped', 'delivered', 'cancelled')),
  name        TEXT    NOT NULL,
  phone       TEXT    NOT NULL,                 -- 10 digits
  email       TEXT    NOT NULL,                 -- '' = none
  line1       TEXT    NOT NULL,
  line2       TEXT    NOT NULL,
  landmark    TEXT    NOT NULL,
  city        TEXT    NOT NULL,
  state       TEXT    NOT NULL,
  pincode     TEXT    NOT NULL,
  items       TEXT    NOT NULL,                 -- JSON: [{productId,colour,size,qty,unitPrice,lineTotal}]
  items_key   TEXT    NOT NULL,                 -- the item set, for the double-tap check
  note        TEXT    NOT NULL,
  unit_price  INTEGER NOT NULL,                 -- per blazer: 2000, or 1500 for 5 or more
  total_qty   INTEGER NOT NULL,
  subtotal    INTEGER NOT NULL,
  delivery    INTEGER NOT NULL,                 -- 0 in Tamil Nadu, else 40
  total       INTEGER NOT NULL,                 -- to collect on delivery
  UNIQUE (ist_day, day_seq)
);
CREATE INDEX IF NOT EXISTS orders_by_phone ON orders (phone, created_at);
CREATE INDEX IF NOT EXISTS orders_by_time ON orders (created_at);
";

const ORDER_COLUMNS: &str = "order_id, created_at, updated_at, status, name, phone, email, line1, line2, landmark,
    city, state, pincode, items, note, unit_price, total_qty, subtotal, delivery, total";

const COLUMNS: &str = "
    phone        TEXT    PRIMARY KEY NOT NULL,  -- 10 digits, e.g. 9876543210
    name         TEXT    NOT NULL,
    started_at   INTEGER NOT NULL,              -- ms since 1970, server clock
    finished_at  INTEGER,                       -- ms; set when the last word was found
    ended_at     INTEGER,                       -- ms; set when the guest gave up (never ranks)
    duration_ms  INTEGER,                       -- finished_at - started_at
    found_count  INTEGER NOT NULL,
    word_count   INTEGER NOT NULL,
    disqualified INTEGER NOT NULL DEFAULT 0,    -- 1 = disqualified by an organiser
    claim_code   TEXT    NOT NULL,              -- shown to the winner; check it before paying
    session_id   TEXT    NOT NULL UNIQUE,       -- the game's secret id (do not share)
    found_at     TEXT    NOT NULL,              -- JSON: ms when each word was accepted
    found        TEXT    NOT NULL,              -- JSON: [{word,start,end}]
    puzzle       TEXT    NOT NULL               -- JSON: {size,grid,words,placements}
";

/// Real finishers in prize order: the same ranking as the API (duration, then earlier finish,
/// then phone). India times for people reading it.
const RANKING_VIEW: &str = "
CREATE VIEW ranking AS
SELECT rank,
       CASE rank WHEN 1 THEN 10000 WHEN 2 THEN 5000 WHEN 3 THEN 3000 END AS prize,
       name, phone, claim_code, duration_ms,
       printf('%.3f', duration_ms / 1000.0) AS seconds,
       strftime('%Y-%m-%d %H:%M:%f', started_at / 1000.0, 'unixepoch', '+330 minutes') AS started_ist,
       strftime('%Y-%m-%d %H:%M:%f', finished_at / 1000.0, 'unixepoch', '+330 minutes') AS finished_ist
FROM (
  SELECT ROW_NUMBER() OVER (ORDER BY duration_ms, finished_at, phone) AS rank, *
  FROM players
  WHERE finished_at IS NOT NULL AND disqualified = 0
)";

pub struct Db {
    conn: Connection,
    path: PathBuf,
}

fn table(test: bool) -> &'static str {
    if test {
        "test_players"
    } else {
        "players"
    }
}

impl Db {
    /// Opens (creating if missing) the database, its parent folder and the schema.
    pub fn open(path: &Path) -> Result<Db, String> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        let conn = Connection::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        let db = Db { conn, path: path.to_path_buf() };
        db.init().map_err(|e| format!("cannot set up {}: {e}", path.display()))?;
        Ok(db)
    }

    fn init(&self) -> rusqlite::Result<()> {
        let c = &self.conn;
        // Organisers may read it with the sqlite3 tool while the server runs.
        c.busy_timeout(Duration::from_secs(5))?;
        let mode: String = c.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            tracing::warn!("SQLite journal mode is {mode}, not WAL");
        }
        // Each commit is fsynced: tiny, rare writes, and results must survive a power cut.
        c.pragma_update(None, "synchronous", "FULL")?;
        let version: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "database schema version {version} is newer than this server ({SCHEMA_VERSION})"
            )));
        }
        let tx = c.unchecked_transaction()?;
        tx.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS players ({COLUMNS});
             CREATE TABLE IF NOT EXISTS test_players ({COLUMNS});
             CREATE TABLE IF NOT EXISTS control (
               id         INTEGER PRIMARY KEY CHECK (id = 1),
               mode       TEXT    NOT NULL DEFAULT 'auto' CHECK (mode IN ('auto', 'open', 'closed')),
               changed_at INTEGER                       -- ms since 1970; NULL = never changed
             );
             INSERT OR IGNORE INTO control (id, mode, changed_at) VALUES (1, 'auto', NULL);
             DROP VIEW IF EXISTS ranking;
             {RANKING_VIEW};
             {ORDERS_TABLE}
             PRAGMA user_version = {SCHEMA_VERSION};"
        ))?;
        tx.commit()?;
        if version > 0 && version < SCHEMA_VERSION {
            tracing::info!("database schema upgraded from version {version} to {SCHEMA_VERSION} (shop orders table added)");
        }
        Ok(())
    }

    /// Every stored player (real and test). Rows that cannot be read are reported, not loaded.
    pub fn load(&self) -> Result<(Vec<Player>, Vec<String>), String> {
        let mut players = Vec::new();
        let mut bad = Vec::new();
        for test in [false, true] {
            let sql = format!(
                "SELECT phone, name, started_at, finished_at, ended_at, disqualified, claim_code, session_id,
                        found_at, found, puzzle FROM {}",
                table(test)
            );
            let mut stmt = self.conn.prepare(&sql).map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, String>(10)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let (phone, name, started, finished, ended, dq, claim_code, session_id, found_at, found, puzzle) =
                    row.map_err(|e| e.to_string())?;
                let parsed = (|| -> Result<Player, String> {
                    Ok(Player {
                        name,
                        phone: phone.clone(),
                        test,
                        disqualified: dq != 0,
                        session_id,
                        claim_code,
                        started_at: ms(started)?,
                        finished_at: finished.map(ms).transpose()?,
                        ended_at: ended.map(ms).transpose()?,
                        puzzle: serde_json::from_str(&puzzle).map_err(|e| format!("puzzle: {e}"))?,
                        found: serde_json::from_str::<Vec<FoundWord>>(&found).map_err(|e| format!("found: {e}"))?,
                        found_at: serde_json::from_str::<Vec<u64>>(&found_at).map_err(|e| format!("found_at: {e}"))?,
                    })
                })();
                match parsed {
                    Ok(p) => players.push(p),
                    Err(e) => bad.push(format!("{} {phone}: {e}", table(test))),
                }
            }
        }
        Ok((players, bad))
    }

    /// Writes one player's whole row (insert or update) in one statement.
    pub fn save(&self, p: &Player) -> Result<(), String> {
        let sql = format!(
            "INSERT INTO {} (phone, name, started_at, finished_at, ended_at, duration_ms, found_count, word_count,
                             disqualified, claim_code, session_id, found_at, found, puzzle)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(phone) DO UPDATE SET
               name = excluded.name, started_at = excluded.started_at, finished_at = excluded.finished_at,
               ended_at = excluded.ended_at, duration_ms = excluded.duration_ms,
               found_count = excluded.found_count, word_count = excluded.word_count,
               disqualified = excluded.disqualified, claim_code = excluded.claim_code,
               session_id = excluded.session_id, found_at = excluded.found_at, found = excluded.found,
               puzzle = excluded.puzzle",
            table(p.test)
        );
        let json = |v: Result<String, serde_json::Error>| v.map_err(|e| e.to_string());
        let found_at = json(serde_json::to_string(&p.found_at))?;
        let found = json(serde_json::to_string(&p.found))?;
        let puzzle = json(serde_json::to_string(&p.puzzle))?;
        let duration = p.finished_at.map(|f| f.saturating_sub(p.started_at) as i64);
        self.conn
            .prepare_cached(&sql)
            .and_then(|mut stmt| {
                stmt.execute(params![
                    p.phone,
                    p.name,
                    p.started_at as i64,
                    p.finished_at.map(|v| v as i64),
                    p.ended_at.map(|v| v as i64),
                    duration,
                    p.found.len() as i64,
                    p.puzzle.words.len() as i64,
                    i64::from(p.disqualified),
                    p.claim_code,
                    p.session_id,
                    found_at,
                    found,
                    puzzle,
                ])
            })
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Deletes these test players, all in one transaction.
    pub fn delete_tests(&self, phones: &[String]) -> Result<(), String> {
        let run = || -> rusqlite::Result<()> {
            let tx = self.conn.unchecked_transaction()?;
            {
                let mut stmt = tx.prepare_cached("DELETE FROM test_players WHERE phone = ?1")?;
                for phone in phones {
                    stmt.execute([phone])?;
                }
            }
            tx.commit()
        };
        run().map_err(|e| e.to_string())
    }

    /// The stored game mode.
    pub fn load_mode(&self) -> Result<Mode, String> {
        let text: String =
            self.conn.query_row("SELECT mode FROM control WHERE id = 1", [], |r| r.get(0)).map_err(|e| e.to_string())?;
        Mode::parse(&text).ok_or_else(|| format!("control.mode is {text:?}"))
    }

    pub fn save_mode(&self, mode: Mode, now: u64) -> Result<(), String> {
        self.conn
            .execute("UPDATE control SET mode = ?1, changed_at = ?2 WHERE id = 1", params![mode.as_str(), now as i64])
            .map_err(|e| e.to_string())
            .and_then(|n| if n == 1 { Ok(()) } else { Err("control row missing".into()) })
    }

    /// Reset: first a full copy next to the database (`before-reset-<UTC>.db`, fsynced), then every
    /// player (real and test) deleted in one transaction. The mode is kept. Returns (backup file
    /// name, real rows, test rows deleted). If the copy fails, nothing is deleted.
    pub fn reset(&self, now: u64) -> Result<(String, usize, usize), String> {
        let dir = self.path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        // 2026-12-12T18:30:05.123Z -> 20261212T183005Z
        let stamp: String = iso(now).chars().take(19).filter(|c| c.is_ascii_digit() || *c == 'T').collect::<String>() + "Z";
        let mut name = format!("before-reset-{stamp}.db");
        let mut n = 1;
        while dir.join(&name).exists() {
            name = format!("before-reset-{stamp}-{n}.db");
            n += 1;
        }
        let backup = dir.join(&name);
        let target = backup.to_str().ok_or_else(|| format!("backup path {} is not UTF-8", backup.display()))?;
        self.conn.execute("VACUUM INTO ?1", [target]).map_err(|e| format!("backup {}: {e}", backup.display()))?;
        // VACUUM INTO does not fsync its output: make sure the copy is on disk before deleting.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&backup)
            .and_then(|f| f.sync_all())
            .map_err(|e| format!("backup {}: {e}", backup.display()))?;
        let run = || -> rusqlite::Result<(usize, usize)> {
            let tx = self.conn.unchecked_transaction()?;
            let real = tx.execute("DELETE FROM players", [])?;
            let tests = tx.execute("DELETE FROM test_players", [])?;
            tx.commit()?;
            Ok((real, tests))
        };
        let (real, tests) = run().map_err(|e| e.to_string())?;
        Ok((name, real, tests))
    }

    /// `SELECT 1`, for the health check.
    pub fn ping(&self) -> Result<(), String> {
        self.conn
            .query_row("SELECT 1", [], |r| r.get::<_, i64>(0))
            .optional()
            .map_err(|e| e.to_string())
            .and_then(|v| if v == Some(1) { Ok(()) } else { Err("SELECT 1 returned nothing".into()) })
    }

    /// Stores a new order, numbered within its India day: `make` gets the next number for `day`
    /// and builds the order. Numbering and insert are one transaction.
    pub fn insert_order(&self, day: &str, items_key: &str, make: impl FnOnce(u32) -> Order) -> Result<Order, String> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
        let seq: u32 = tx
            .query_row("SELECT COALESCE(MAX(day_seq), 0) + 1 FROM orders WHERE ist_day = ?1", [day], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        let o = make(seq);
        let items = serde_json::to_string(&o.items).map_err(|e| e.to_string())?;
        let (c, a) = (&o.customer, &o.address);
        tx.execute(
            "INSERT INTO orders (order_id, ist_day, day_seq, created_at, updated_at, status, name, phone, email,
                                 line1, line2, landmark, city, state, pincode, items, items_key, note,
                                 unit_price, total_qty, subtotal, delivery, total)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20,
                     ?21, ?22, ?23)",
            params![
                o.order_id,
                day,
                seq,
                o.created_at.0 as i64,
                o.updated_at.0 as i64,
                o.status.as_str(),
                c.name,
                c.phone,
                c.email,
                a.line1,
                a.line2,
                a.landmark,
                a.city,
                a.state,
                a.pincode,
                items,
                items_key,
                o.note,
                o.unit_price,
                o.total_qty,
                o.subtotal,
                o.delivery,
                o.total,
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(o)
    }

    /// Orders from a `SELECT {ORDER_COLUMNS}`. Rows that cannot be read are reported, not returned.
    fn query_orders(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Order>, String> {
        let mut stmt = self.conn.prepare_cached(sql).map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params, read_order).map_err(|e| e.to_string())?;
        let mut orders = Vec::new();
        for row in rows {
            match row.map_err(|e| e.to_string())? {
                Ok(o) => orders.push(o),
                Err(e) => tracing::error!("skipped unreadable record {e}"),
            }
        }
        Ok(orders)
    }

    /// Every order (or only those with `status`), newest first.
    pub fn list_orders(&self, status: Option<Status>) -> Result<Vec<Order>, String> {
        let sql = format!("SELECT {ORDER_COLUMNS} FROM orders WHERE ?1 IS NULL OR status = ?1 ORDER BY created_at DESC, id DESC");
        self.query_orders(&sql, [status.map(Status::as_str)])
    }

    /// The newest order for this phone and item set placed at or after `since` (ms), if any.
    pub fn find_repeat_order(&self, phone: &str, items_key: &str, since: u64) -> Result<Option<Order>, String> {
        let sql = format!(
            "SELECT {ORDER_COLUMNS} FROM orders
             WHERE phone = ?1 AND items_key = ?2 AND created_at >= ?3 ORDER BY id DESC LIMIT 1"
        );
        Ok(self.query_orders(&sql, params![phone, items_key, since as i64])?.pop())
    }

    pub fn get_order(&self, order_id: &str) -> Result<Option<Order>, String> {
        Ok(self.query_orders(&format!("SELECT {ORDER_COLUMNS} FROM orders WHERE order_id = ?1"), [order_id])?.pop())
    }

    /// Sets an order's status (and `updated_at`, if it changed). `None` if there is no such order;
    /// else the old status and the order as stored now.
    pub fn set_order_status(&self, order_id: &str, status: Status, now: u64) -> Result<Option<(Status, Order)>, String> {
        let Some(before) = self.get_order(order_id)? else {
            return Ok(None);
        };
        if before.status != status {
            self.conn
                .execute(
                    "UPDATE orders SET status = ?2, updated_at = ?3 WHERE order_id = ?1",
                    params![order_id, status.as_str(), now as i64],
                )
                .map_err(|e| e.to_string())?;
        }
        let after = self.get_order(order_id)?.ok_or_else(|| format!("order {order_id} disappeared"))?;
        Ok(Some((before.status, after)))
    }

    pub fn order_count(&self) -> Result<usize, String> {
        let n: i64 = self.conn.query_row("SELECT count(*) FROM orders", [], |r| r.get(0)).map_err(|e| e.to_string())?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// Moves everything from the WAL into the main file and empties the WAL (at shutdown).
    pub fn checkpoint(&self) -> Result<(i64, i64, i64), String> {
        self.conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| e.to_string())
    }
}

/// One `orders` row ([`ORDER_COLUMNS`]); the inner `Err` is a row that cannot be read.
fn read_order(r: &rusqlite::Row) -> rusqlite::Result<Result<Order, String>> {
    let order_id: String = r.get("order_id")?;
    let (created, updated): (i64, i64) = (r.get("created_at")?, r.get("updated_at")?);
    let status: String = r.get("status")?;
    let items: String = r.get("items")?;
    let customer = Customer { name: r.get("name")?, phone: r.get("phone")?, email: r.get("email")? };
    let address = Address {
        line1: r.get("line1")?,
        line2: r.get("line2")?,
        landmark: r.get("landmark")?,
        city: r.get("city")?,
        state: r.get("state")?,
        pincode: r.get("pincode")?,
    };
    let note: String = r.get("note")?;
    let [unit_price, total_qty, subtotal, delivery, total]: [u32; 5] =
        [r.get("unit_price")?, r.get("total_qty")?, r.get("subtotal")?, r.get("delivery")?, r.get("total")?];
    let parsed = (|| -> Result<Order, String> {
        Ok(Order {
            order_id: order_id.clone(),
            created_at: Iso(ms(created)?),
            updated_at: Iso(ms(updated)?),
            status: Status::parse(&status).ok_or_else(|| format!("status {status:?}"))?,
            customer,
            address,
            items: serde_json::from_str(&items).map_err(|e| format!("items: {e}"))?,
            note,
            unit_price,
            total_qty,
            subtotal,
            delivery,
            total,
        })
    })();
    Ok(parsed.map_err(|e| format!("orders {order_id}: {e}")))
}

fn ms(v: i64) -> Result<u64, String> {
    u64::try_from(v).map_err(|_| format!("negative time {v}"))
}
