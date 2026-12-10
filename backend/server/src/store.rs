//! In-memory index of every player: a port of the Worker's `backend/src/store.rs`. All players
//! are loaded from SQLite at boot (full records: a few MB even for 1,000 guests), so there is no
//! lazy loading; otherwise the shapes, ranking and counts are the same code.
//!
//! Warm requests never scan all players: counts and the ranking are kept up to date on every
//! change (the ranking is a sorted list; rank lookups are a binary search). Only the admin list
//! walks every player.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use zhi_game::{Cell, Puzzle};

use crate::util::{iso, Iso};

pub const PRIZES: [(usize, u32); 3] = [(1, 10_000), (2, 5_000), (3, 3_000)];

pub fn prize_for(rank: Option<usize>) -> Option<u32> {
    let rank = rank?;
    PRIZES.iter().find(|(r, _)| *r == rank).map(|(_, amount)| *amount)
}

pub fn prizes_json() -> Value {
    Value::Array(PRIZES.iter().map(|(rank, amount)| json!({ "rank": rank, "amount": amount })).collect())
}

/// Player keys, as in the Worker: `p:<phone>` (real) and `t:<phone>` (test).
pub fn real_key(phone: &str) -> String {
    format!("p:{phone}")
}
pub fn test_key(phone: &str) -> String {
    format!("t:{phone}")
}
pub fn key_of(test: bool, phone: &str) -> String {
    if test {
        test_key(phone)
    } else {
        real_key(phone)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FoundWord {
    pub word: String,
    pub start: Cell,
    pub end: Cell,
}

/// The full player record (holds the placements, which never leave the server).
#[derive(Clone, Debug)]
pub struct Player {
    pub name: String,
    pub phone: String,
    pub test: bool,
    pub disqualified: bool,
    pub session_id: String,
    pub claim_code: String,
    /// Server clock, ms since the epoch.
    pub started_at: u64,
    pub finished_at: Option<u64>,
    /// Set when the guest gave up (`/end`); such a game never finishes or ranks.
    pub ended_at: Option<u64>,
    pub puzzle: Puzzle,
    pub found: Vec<FoundWord>,
    /// Server clock (ms) when each word in `found` was accepted, same order.
    pub found_at: Vec<u64>,
}

/// What every list needs about a player, without the puzzle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meta {
    pub name: String,
    pub phone: String,
    pub test: bool,
    pub disqualified: bool,
    pub session_id: String,
    pub claim_code: String,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub ended_at: Option<u64>,
    pub word_count: usize,
    /// ms after the start when each found word was accepted.
    pub find_ms: Vec<u64>,
}

impl Meta {
    pub fn duration_ms(&self) -> Option<u64> {
        self.finished_at.map(|f| f.saturating_sub(self.started_at))
    }

    pub fn found_count(&self) -> usize {
        self.find_ms.len()
    }

    fn from_player(p: &Player) -> Meta {
        let mut find_ms: Vec<u64> = p.found_at.iter().map(|t| t.saturating_sub(p.started_at)).collect();
        // Every find has a time; keep the count right even if a record ever lacked one.
        find_ms.resize(p.found.len(), 0);
        Meta {
            name: p.name.clone(),
            phone: p.phone.clone(),
            test: p.test,
            disqualified: p.disqualified,
            session_id: p.session_id.clone(),
            claim_code: p.claim_code.clone(),
            started_at: p.started_at,
            finished_at: p.finished_at,
            ended_at: p.ended_at,
            word_count: p.puzzle.words.len(),
            find_ms,
        }
    }

    /// Position key in the public ranking: real, finished, not disqualified. Fastest first, ties
    /// go to whoever finished earlier, then the key keeps the order deterministic.
    fn rank_key(&self, key: &str) -> Option<RankKey> {
        if self.test || self.disqualified {
            return None;
        }
        let finished_at = self.finished_at?;
        Some((finished_at.saturating_sub(self.started_at), finished_at, key.to_string()))
    }
}

/// `(durationMs, finishedAt, key)`
type RankKey = (u64, u64, String);

struct Rec {
    meta: Meta,
    player: Player,
}

#[derive(Default)]
pub struct Store {
    recs: HashMap<String, Rec>,
    sessions: HashMap<String, String>,
    codes: HashSet<String>,
    /// Real, finished, non-disqualified players, sorted by [`RankKey`].
    ranked: Vec<RankKey>,
    /// Real players (started, incl. ended).
    players: usize,
}

impl Store {
    /// Builds the index from every stored player.
    pub fn from_players(players: Vec<Player>) -> Store {
        let mut store = Store::default();
        store.recs.reserve(players.len());
        for player in players {
            let key = key_of(player.test, &player.phone);
            let meta = Meta::from_player(&player);
            store.add_to_index(&key, &meta);
            if let Some(rk) = meta.rank_key(&key) {
                store.ranked.push(rk);
            }
            store.recs.insert(key, Rec { meta, player });
        }
        store.ranked.sort_unstable();
        store
    }

    fn add_to_index(&mut self, key: &str, meta: &Meta) {
        self.sessions.insert(meta.session_id.clone(), key.to_string());
        self.codes.insert(meta.claim_code.clone());
        if !meta.test {
            self.players += 1;
        }
    }

    pub fn len(&self) -> usize {
        self.recs.len()
    }

    pub fn session_taken(&self, id: &str) -> bool {
        self.sessions.contains_key(id)
    }

    pub fn code_taken(&self, code: &str) -> bool {
        self.codes.contains(code)
    }

    pub fn key_for_session(&self, id: &str) -> Option<String> {
        self.sessions.get(id).cloned()
    }

    pub fn meta(&self, key: &str) -> Option<&Meta> {
        self.recs.get(key).map(|r| &r.meta)
    }

    pub fn player(&self, key: &str) -> Option<&Player> {
        self.recs.get(key).map(|r| &r.player)
    }

    /// The full player for a change; call [`Store::commit`] afterwards.
    pub fn player_mut(&mut self, key: &str) -> Option<&mut Player> {
        self.recs.get_mut(key).map(|r| &mut r.player)
    }

    /// Adds a new player.
    pub fn insert(&mut self, key: String, player: Player) {
        let meta = Meta::from_player(&player);
        self.add_to_index(&key, &meta);
        if let Some(rk) = meta.rank_key(&key) {
            self.insert_ranked(rk);
        }
        self.recs.insert(key, Rec { meta, player });
    }

    /// Call after changing a player through [`Store::player_mut`]: refreshes the index and returns
    /// whether the public board (the ranking, and so the finisher count) changed.
    pub fn commit(&mut self, key: &str) -> bool {
        let Some(rec) = self.recs.get_mut(key) else {
            return false;
        };
        let meta = Meta::from_player(&rec.player);
        let old = std::mem::replace(&mut rec.meta, meta);
        let (was, now) = (old.rank_key(key), rec.meta.rank_key(key));
        if was == now {
            return false;
        }
        if let Some(rk) = was {
            if let Ok(i) = self.ranked.binary_search(&rk) {
                self.ranked.remove(i);
            }
        }
        if let Some(rk) = now {
            self.insert_ranked(rk);
        }
        true
    }

    fn insert_ranked(&mut self, rk: RankKey) {
        let i = self.ranked.binary_search(&rk).unwrap_or_else(|i| i);
        self.ranked.insert(i, rk);
    }

    /// Removes every test player; returns their phones.
    pub fn remove_tests(&mut self) -> Vec<String> {
        let keys: Vec<String> = self.recs.iter().filter(|(_, r)| r.meta.test).map(|(k, _)| k.clone()).collect();
        let mut phones = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(rec) = self.recs.remove(&key) {
                self.sessions.remove(&rec.meta.session_id);
                self.codes.remove(&rec.meta.claim_code);
                phones.push(rec.meta.phone);
            }
        }
        phones
    }

    /// Current rank among real, non-disqualified finishers.
    pub fn rank_of(&self, key: &str) -> Option<usize> {
        let rk = self.meta(key)?.rank_key(key)?;
        self.ranked.binary_search(&rk).ok().map(|i| i + 1)
    }

    /// The public counts: (real players incl. ended, real non-disqualified finishers = the ranked
    /// list's length).
    pub fn counts(&self) -> (usize, usize) {
        (self.players, self.ranked.len())
    }

    // ---- response shapes (backend/API.md) ----

    /// `Result` for a finished or ended player. `show_rank = false` while results are hidden;
    /// `with_code = false` (a lookup by phone, not by session id) sends `claimCode: null`.
    pub fn result_json(&self, key: &str, show_rank: bool, with_code: bool) -> Value {
        let Some(m) = self.meta(key) else {
            return Value::Null;
        };
        let rank = if show_rank { self.rank_of(key) } else { None };
        json!({
            "name": m.name,
            "phoneMasked": zhi_game::mask_phone(&m.phone),
            "durationMs": m.duration_ms(),
            "finishedAt": m.finished_at.map(iso),
            "endedAt": if m.finished_at.is_none() { m.ended_at.map(iso) } else { None },
            "rank": rank,
            "prize": prize_for(rank),
            "claimCode": if with_code { Some(&m.claim_code) } else { None },
            "test": m.test,
            "disqualified": m.disqualified,
            "foundCount": m.found_count(),
            "wordCount": m.word_count,
        })
    }

    /// `{status: "finished"|"ended", result}` or `{status: "playing", session}`.
    pub fn state_json(&self, key: &str, now: u64, show_rank: bool, with_code: bool) -> Option<Value> {
        let m = self.meta(key)?;
        if m.finished_at.is_some() {
            return Some(json!({ "status": "finished", "result": self.result_json(key, show_rank, with_code) }));
        }
        if m.ended_at.is_some() {
            return Some(json!({ "status": "ended", "result": self.result_json(key, show_rank, with_code) }));
        }
        let p = self.player(key)?;
        Some(json!({ "status": "playing", "session": session_json(p, now) }))
    }

    /// Top `limit` real, non-disqualified finishers for `/leaderboard`.
    pub fn leaderboard_entries(&self, limit: usize) -> Vec<LeaderboardRow<'_>> {
        self.ranked
            .iter()
            .take(limit)
            .enumerate()
            .filter_map(|(i, (duration, finished_at, key))| {
                let m = self.meta(key)?;
                let rank = i + 1;
                Some(LeaderboardRow {
                    rank,
                    name: &m.name,
                    phone_masked: zhi_game::mask_phone(&m.phone),
                    duration_ms: *duration,
                    finished_at: Iso(*finished_at),
                    prize: prize_for(Some(rank)),
                })
            })
            .collect()
    }

    /// Top `limit` for the live board: rank, name and duration only.
    pub fn board_entries(&self, limit: usize) -> Vec<BoardRow<'_>> {
        self.ranked
            .iter()
            .take(limit)
            .enumerate()
            .filter_map(|(i, (duration, _, key))| {
                let m = self.meta(key)?;
                Some(BoardRow { rank: i + 1, name: &m.name, duration_ms: *duration })
            })
            .collect()
    }

    /// Every player: real finishers by rank, then the other real players (playing, ended or
    /// disqualified) by start time, then test players by start time.
    pub fn admin_entries(&self) -> Vec<AdminRow<'_>> {
        let mut others: Vec<(&u64, &String)> = Vec::new();
        let mut tests: Vec<(&u64, &String)> = Vec::new();
        for (key, rec) in &self.recs {
            let m = &rec.meta;
            if m.test {
                tests.push((&m.started_at, key));
            } else if m.rank_key(key).is_none() {
                others.push((&m.started_at, key));
            }
        }
        others.sort_unstable();
        tests.sort_unstable();
        let ranked = self.ranked.iter().enumerate().map(|(i, (_, _, key))| (Some(i + 1), key));
        let rest = others.into_iter().chain(tests).map(|(_, key)| (None, key));
        ranked
            .chain(rest)
            .filter_map(|(rank, key)| {
                let m = self.meta(key)?;
                let duration = m.duration_ms();
                Some(AdminRow {
                    rank,
                    name: &m.name,
                    phone: &m.phone,
                    started_at: Iso(m.started_at),
                    finished_at: m.finished_at.map(Iso),
                    ended_at: if m.finished_at.is_none() { m.ended_at.map(Iso) } else { None },
                    duration_ms: duration,
                    found_count: m.found_count(),
                    word_count: m.word_count,
                    claim_code: &m.claim_code,
                    test: m.test,
                    disqualified: m.disqualified,
                    suspicious: duration.is_some_and(|d| zhi_game::looks_automated(d, &m.find_ms)),
                    find_ms: &m.find_ms,
                })
            })
            .collect()
    }
}

/// `/leaderboard` entry.
#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LeaderboardRow<'a> {
    pub rank: usize,
    pub name: &'a str,
    pub phone_masked: String,
    pub duration_ms: u64,
    pub finished_at: Iso,
    pub prize: Option<u32>,
}

/// Live board entry: no phone, no claim code.
#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BoardRow<'a> {
    pub rank: usize,
    pub name: &'a str,
    pub duration_ms: u64,
}

/// `AdminPlayer`.
#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdminRow<'a> {
    pub rank: Option<usize>,
    pub name: &'a str,
    pub phone: &'a str,
    pub started_at: Iso,
    pub finished_at: Option<Iso>,
    pub ended_at: Option<Iso>,
    pub duration_ms: Option<u64>,
    pub found_count: usize,
    pub word_count: usize,
    pub claim_code: &'a str,
    pub test: bool,
    pub disqualified: bool,
    pub suspicious: bool,
    pub find_ms: &'a [u64],
}

/// `Session`: never includes the placements.
pub fn session_json(p: &Player, now: u64) -> Value {
    json!({
        "id": p.session_id,
        "name": p.name,
        "size": p.puzzle.size,
        "grid": p.puzzle.grid,
        "words": p.puzzle.words,
        "found": p.found,
        "startedAt": iso(p.started_at),
        "serverNow": iso(now),
        "test": p.test,
    })
}
