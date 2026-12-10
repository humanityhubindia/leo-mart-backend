//! Game logic for the Zhi-Mart wedding word hunt (Vikash & Hasika, 12–13 Dec 2026).
//!
//! Guests find Tamil words containing ழி in a 10 × 10 grid of Tamil letters. This crate is pure
//! logic: no I/O, no clock and no OS randomness, so it builds for `wasm32-unknown-unknown` with only
//! `serde` + `serde_json`. The Worker supplies a random seed and stores the resulting [`Puzzle`];
//! everything here is deterministic for that seed.
//!
//! Puzzle rules (see `backend/API.md`):
//! - 8 words: 3 of 4 letters, 3 of 5, 1 of 6, 1 of 7–8; all different, and no chosen word's letters
//!   appear inside another chosen word's letters (checked forwards and backwards).
//! - Forward directions only: → ↓ ↘ ↗. For equal difficulty every puzzle uses each direction for
//!   exactly 2 words. Words cross only on equal letters, and two words share at most one cell (no
//!   two words run along the same line over each other).
//! - Empty cells are filled with letters drawn by their frequency across the whole dataset, so ழி
//!   is a common decoy. Filler that happens to complete a second copy of a puzzle word is
//!   re-drawn, so every word appears exactly once (same difficulty for everyone).
//!   [`check_selection`] still accepts any occurrence, as the API requires.

#![forbid(unsafe_code)]

use serde::Deserialize;
use std::sync::OnceLock;

// ---------------------------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------------------------

/// A grid position, `[row, col]`, row 0 at the top.
pub type Cell = [usize; 2];

/// Where one puzzle word was placed: `start` is its first letter, `end` its last.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Placement {
    pub word: String,
    pub start: Cell,
    pub end: Cell,
}

/// One guest's puzzle.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Puzzle {
    /// Grid side length (10).
    pub size: usize,
    /// `grid[row][col]` = one Tamil letter.
    pub grid: Vec<Vec<String>>,
    /// The 8 words to find, in display order (shuffled, not by length).
    pub words: Vec<String>,
    /// Server-only, never sent to clients. Same order as `words`.
    pub placements: Vec<Placement>,
}

/// A finish faster than this is flagged for the organisers.
pub const SUSPICIOUS_MS: u64 = 20_000;

/// Words accepted less than this apart count as a burst (see [`looks_automated`]).
pub const BURST_GAP_MS: u64 = 1_000;

/// True if a finished game deserves an in-person check: under [`SUSPICIOUS_MS`] in total, or most
/// words accepted in a burst (the median gap between consecutive finds is under [`BURST_GAP_MS`]).
///
/// The burst rule catches a script (or a solver fed a screenshot) that waits and then submits the
/// words in quick succession, which the total-time rule alone misses. A human needs a few seconds
/// per word; a stalled mobile connection that delivers several picks at once can also trip it, so
/// it only asks the organisers to look, it never disqualifies.
///
/// `find_ms` = when each word was accepted, in ms after the start, in order.
pub fn looks_automated(duration_ms: u64, find_ms: &[u64]) -> bool {
    if duration_ms < SUSPICIOUS_MS {
        return true;
    }
    let mut gaps: Vec<u64> = find_ms.windows(2).map(|w| w[1].abs_diff(w[0])).collect();
    if gaps.len() < 3 {
        return false;
    }
    gaps.sort_unstable();
    gaps[gaps.len() / 2] < BURST_GAP_MS
}

/// Builds the puzzle for `seed`. Deterministic for a given seed.
///
/// Cost is bounded: at most 64 tries of word choice + placement + fill (each a few thousand cell
/// comparisons, no allocation, with at most 16 passes of filler re-draws), then a layout that cannot
/// fail. About 98% of seeds succeed on the first try and none needed more than 4 in 100,000 seeds;
/// a typical puzzle takes ~15 µs natively.
pub fn generate_puzzle(seed: u64) -> Puzzle {
    generate(seed).0
}

/// If `word` is one of `puzzle.words` and the straight line `start..=end` (one of the 8 directions,
/// in bounds) spells the word's letters exactly in either direction, returns
/// `Some((first_letter_cell, last_letter_cell))`. Otherwise `None`. Any occurrence in the grid
/// counts, not only the placed one. A single cell is never a match.
pub fn check_selection(puzzle: &Puzzle, word: &str, start: Cell, end: Cell) -> Option<(Cell, Cell)> {
    if !puzzle.words.iter().any(|w| w == word) {
        return None;
    }
    let letters = letters_of(word)?;
    let n = letters.len();

    let in_bounds = |p: Cell| puzzle.grid.get(p[0]).is_some_and(|row| p[1] < row.len());
    if !in_bounds(start) || !in_bounds(end) {
        return None;
    }
    // Both cells are inside the grid, so these casts cannot overflow.
    let dr = end[0] as isize - start[0] as isize;
    let dc = end[1] as isize - start[1] as isize;
    if dr == 0 && dc == 0 {
        return None; // a single cell is never a match
    }
    if dr != 0 && dc != 0 && dr.abs() != dc.abs() {
        return None; // not one of the 8 directions
    }
    if dr.abs().max(dc.abs()) as usize + 1 != n {
        return None;
    }
    let (ur, uc) = (dr.signum(), dc.signum());
    let letter_at = |k: usize| -> Option<&String> {
        let r = start[0] as isize + ur * k as isize;
        let c = start[1] as isize + uc * k as isize;
        puzzle.grid.get(r as usize)?.get(c as usize)
    };
    if (0..n).all(|k| letter_at(k) == Some(&letters[k])) {
        return Some((start, end));
    }
    if (0..n).all(|k| letter_at(k) == Some(&letters[n - 1 - k])) {
        return Some((end, start));
    }
    None
}

/// Trim, collapse inner whitespace to one space, drop control characters and `<` `>`; `Some` if
/// 1..=40 chars (Unicode scalar count; Tamil allowed), else `None`.
///
/// Whitespace controls (tab, newline) count as whitespace. Invisible formatting characters
/// (zero-width space, BOM, bidi overrides, soft hyphen, …) are dropped like control characters, and
/// a name made only of zero-width joiners is treated as blank.
pub fn normalize_name(input: &str) -> Option<String> {
    let mut out = String::with_capacity(input.len().min(160));
    let mut count = 0usize;
    let mut pending_space = false;
    let mut visible = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        if ch.is_control() || ch == '<' || ch == '>' || is_invisible_format(ch) {
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
            count += 1;
        }
        pending_space = false;
        out.push(ch);
        count += 1;
        if count > MAX_NAME_CHARS {
            return None;
        }
        if ch != '\u{200C}' && ch != '\u{200D}' {
            visible = true;
        }
    }
    (visible && count >= 1).then_some(out)
}

/// Remove spaces, `-`, `(`, `)`; then strip `+91`, or a leading `91` when 12 digits, or a leading
/// `0` when 11 digits; `Some(10 digits)` if it matches `^[6-9][0-9]{9}$`, else `None`.
pub fn normalize_phone(input: &str) -> Option<String> {
    let s: String = input
        .chars()
        .filter(|&c| !(c.is_whitespace() || c == '-' || c == '(' || c == ')'))
        .collect();
    let all_digits = |t: &str| t.bytes().all(|b| b.is_ascii_digit());
    let local: &str = if let Some(rest) = s.strip_prefix("+91") {
        rest
    } else if s.len() == 12 && s.starts_with("91") && all_digits(&s) {
        &s[2..]
    } else if s.len() == 11 && s.starts_with('0') && all_digits(&s) {
        &s[1..]
    } else {
        &s
    };
    let b = local.as_bytes();
    let valid = b.len() == 10 && (b'6'..=b'9').contains(&b[0]) && all_digits(local);
    valid.then(|| local.to_string())
}

/// `"9876543210"` → `"98••••••10"`: first 2 + six bullets + last 2.
pub fn mask_phone(phone: &str) -> String {
    const MASK: &str = "••••••";
    let chars: Vec<char> = phone.chars().collect();
    if chars.len() < 4 {
        return MASK.to_string();
    }
    let mut out = String::with_capacity(phone.len() + MASK.len());
    out.extend(&chars[..2]);
    out.push_str(MASK);
    out.extend(&chars[chars.len() - 2..]);
    out
}

/// 6 chars from `"ACDFGHJKMNPQRTUVWXY34679"`, deterministic for the seed.
///
/// Uses its own random stream, so it is unrelated to the puzzle even when the Worker passes the
/// same seed to both. Uniqueness across players is the caller's job (retry with another seed).
///
/// A code made only of digits (about 1 in 12,000 draws) is drawn again from the same stream:
/// Excel would store it as a number in the organisers' CSV.
pub fn claim_code(seed: u64) -> String {
    const ALPHABET: &[u8; 24] = b"ACDFGHJKMNPQRTUVWXY34679";
    let mut rng = SplitMix64::new(seed ^ CLAIM_STREAM);
    loop {
        let code: String = (0..6).map(|_| ALPHABET[rng.below(ALPHABET.len())] as char).collect();
        if code.bytes().any(|b| b.is_ascii_alphabetic()) {
            return code;
        }
    }
}

/// Letters of a dataset word (`None` if unknown).
pub fn letters_of(word: &str) -> Option<&'static [String]> {
    let d = dataset();
    d.words
        .iter()
        .position(|w| w == word)
        .map(|i| d.letters[i].as_slice())
}

// ---------------------------------------------------------------------------------------------
// Dataset
// ---------------------------------------------------------------------------------------------

const DATASET_JSON: &str = include_str!("../../data/zhi-words.json");

#[derive(Deserialize)]
struct RawDataset {
    words: Vec<RawEntry>,
}

#[derive(Deserialize)]
struct RawEntry {
    word: String,
    letters: Vec<String>,
}

type LetterId = u16;

/// The dataset plus everything precomputed from it, built once per isolate.
struct Dataset {
    words: Vec<String>,
    letters: Vec<Vec<String>>,
    /// `letters`, as indices into `alphabet`.
    ids: Vec<Vec<LetterId>>,
    /// Every distinct letter, in order of first appearance.
    alphabet: Vec<String>,
    /// Running total of each alphabet letter's count across the dataset (for weighted fill).
    cumulative: Vec<u64>,
    /// Word indices by length bucket: 4, 5, 6 and 7–8 letters.
    buckets: [Vec<usize>; BUCKETS],
    /// `n × n`: true if two words may not share a puzzle (same word, or one's letters appear
    /// inside the other's, forwards or backwards).
    conflict: Vec<bool>,
}

const BUCKETS: usize = 4;

fn bucket_of(len: usize) -> Option<usize> {
    match len {
        4 => Some(0),
        5 => Some(1),
        6 => Some(2),
        7 | 8 => Some(3),
        _ => None,
    }
}

fn dataset() -> &'static Dataset {
    static DATA: OnceLock<Dataset> = OnceLock::new();
    DATA.get_or_init(|| Dataset::parse(DATASET_JSON))
}

impl Dataset {
    fn parse(json: &str) -> Dataset {
        let raw: RawDataset =
            serde_json::from_str(json).expect("data/zhi-words.json is embedded at build time and checked by tests");

        // Ids follow first appearance (a BTreeMap only speeds up the lookup), so the alphabet
        // order, and with it every puzzle, is the same on every platform.
        let mut alphabet: Vec<String> = Vec::new();
        let mut counts: Vec<u64> = Vec::new();
        let mut lookup: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        let mut ids = Vec::with_capacity(raw.words.len());
        for entry in &raw.words {
            let mut word_ids = Vec::with_capacity(entry.letters.len());
            for letter in &entry.letters {
                let id = *lookup.entry(letter.as_str()).or_insert_with(|| {
                    alphabet.push(letter.clone());
                    counts.push(0);
                    alphabet.len() - 1
                });
                counts[id] += 1;
                word_ids.push(id as LetterId);
            }
            ids.push(word_ids);
        }

        let mut total = 0;
        let cumulative = counts
            .iter()
            .map(|&c| {
                total += c;
                total
            })
            .collect();

        let mut buckets: [Vec<usize>; BUCKETS] = Default::default();
        for (i, w) in ids.iter().enumerate() {
            if let Some(b) = bucket_of(w.len()) {
                buckets[b].push(i);
            }
        }

        // Only words that fit a bucket are ever chosen, so only those pairs need checking.
        let n = ids.len();
        let mut conflict = vec![false; n * n];
        let eligible: Vec<usize> = buckets.iter().flatten().copied().collect();
        for (k, &a) in eligible.iter().enumerate() {
            conflict[a * n + a] = true;
            for &b in &eligible[k + 1..] {
                let c = raw.words[a].word == raw.words[b].word || related(&ids[a], &ids[b]);
                conflict[a * n + b] = c;
                conflict[b * n + a] = c;
            }
        }

        Dataset {
            words: raw.words.iter().map(|e| e.word.clone()).collect(),
            letters: raw.words.into_iter().map(|e| e.letters).collect(),
            ids,
            alphabet,
            cumulative,
            buckets,
            conflict,
        }
    }

    fn conflicts(&self, a: usize, b: usize) -> bool {
        self.conflict[a * self.words.len() + b]
    }

    /// A letter drawn with the frequency of letters across the whole dataset.
    fn random_letter(&self, rng: &mut SplitMix64) -> LetterId {
        let total = self.cumulative.last().copied().unwrap_or(0);
        let x = rng.below_u64(total);
        self.cumulative.partition_point(|&c| c <= x) as LetterId
    }
}

/// True if `needle` (read backwards when `reversed`) appears as a contiguous run inside `hay`.
fn contains(hay: &[LetterId], needle: &[LetterId], reversed: bool) -> bool {
    let m = needle.len();
    if m == 0 || m > hay.len() {
        return false;
    }
    let at = |k: usize| if reversed { needle[m - 1 - k] } else { needle[k] };
    (0..=hay.len() - m).any(|i| (0..m).all(|k| hay[i + k] == at(k)))
}

/// True if either word's letters appear inside the other's, forwards or backwards.
fn related(a: &[LetterId], b: &[LetterId]) -> bool {
    contains(a, b, false) || contains(b, a, false) || contains(a, b, true) || contains(b, a, true)
}

// ---------------------------------------------------------------------------------------------
// Random numbers: SplitMix64 (Steele, Lea & Flood). Integer-width independent, so wasm32 and
// native builds produce the same puzzle for the same seed.
// ---------------------------------------------------------------------------------------------

/// Separates the claim-code stream from the puzzle stream.
const CLAIM_STREAM: u64 = 0x636C_6169_6D63_6F64; // "claimcod"

#[derive(Clone)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        SplitMix64(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (multiply-high; bias below 2^-50 for the small `n` used here).
    fn below_u64(&mut self, n: u64) -> u64 {
        ((u128::from(self.next_u64()) * u128::from(n)) >> 64) as u64
    }

    fn below(&mut self, n: usize) -> usize {
        self.below_u64(n as u64) as usize
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Generation
// ---------------------------------------------------------------------------------------------

const SIZE: usize = 10;
const CELLS: usize = SIZE * SIZE;
const WORDS: usize = 8;
const MAX_NAME_CHARS: usize = 40;
/// Tries of word choice + placement before the layout that cannot fail.
const MAX_ATTEMPTS: u32 = 64;
/// Passes of filler re-draws (to remove accidental extra copies) before a try is abandoned.
const MAX_REFILLS: u32 = 16;
const EMPTY: LetterId = LetterId::MAX;

/// → ↓ ↘ ↗ as (row step, col step): the directions words are placed in.
const DIRS: [(isize, isize); 4] = [(0, 1), (1, 0), (1, 1), (-1, 1)];
/// All 8 reading directions (a guest may select a word from either end).
const ALL_DIRS: [(isize, isize); 8] = [(0, 1), (1, 0), (1, 1), (-1, 1), (0, -1), (-1, 0), (-1, -1), (1, -1)];
/// Bucket of each word slot, in placement order (longest first).
const SLOT_BUCKETS: [usize; WORDS] = [3, 2, 1, 1, 1, 0, 0, 0];
/// Every puzzle uses each direction exactly twice; shuffled across the slots.
const DIR_PLAN: [usize; WORDS] = [0, 0, 1, 1, 2, 2, 3, 3];

struct Board {
    letters: [LetterId; CELLS],
    /// Bit `d` set = a word in direction `d` passes through the cell.
    dirs: [u8; CELLS],
}

impl Board {
    fn new() -> Self {
        Board { letters: [EMPTY; CELLS], dirs: [0; CELLS] }
    }

    /// Cell index of letter `k` of a word starting at (r, c) in direction `dir`. Callers have
    /// checked that the whole word is in bounds.
    fn index(r: usize, c: usize, dir: usize, k: usize) -> usize {
        let (dr, dc) = DIRS[dir];
        let row = (r as isize + dr * k as isize) as usize;
        let col = (c as isize + dc * k as isize) as usize;
        row * SIZE + col
    }

    /// The word fits if every cell is empty or holds the same letter from a word running in a
    /// different direction (so two words never lie along the same line over each other).
    fn fits(&self, word: &[LetterId], r: usize, c: usize, dir: usize) -> bool {
        let bit = 1u8 << dir;
        word.iter().enumerate().all(|(k, &letter)| {
            let i = Board::index(r, c, dir, k);
            let cur = self.letters[i];
            cur == EMPTY || (cur == letter && self.dirs[i] & bit == 0)
        })
    }

    fn put(&mut self, word: &[LetterId], r: usize, c: usize, dir: usize) {
        for (k, &letter) in word.iter().enumerate() {
            let i = Board::index(r, c, dir, k);
            self.letters[i] = letter;
            self.dirs[i] |= 1 << dir;
        }
    }

    /// Places `word` in direction `dir` at a uniformly random valid start; `None` if there is none.
    fn place(&mut self, word: &[LetterId], dir: usize, rng: &mut SplitMix64) -> Option<(Cell, Cell)> {
        let span = word.len().checked_sub(1).filter(|&s| s < SIZE)? as isize;
        let (dr, dc) = DIRS[dir];
        let inside = |x: isize| (0..SIZE as isize).contains(&x);
        let mut options = [0u8; CELLS];
        let mut n = 0;
        for r in 0..SIZE {
            for c in 0..SIZE {
                if inside(r as isize + dr * span) && inside(c as isize + dc * span) && self.fits(word, r, c, dir) {
                    options[n] = (r * SIZE + c) as u8;
                    n += 1;
                }
            }
        }
        if n == 0 {
            return None;
        }
        let pick = options[rng.below(n)] as usize;
        let (r, c) = (pick / SIZE, pick % SIZE);
        self.put(word, r, c, dir);
        let end = [(r as isize + dr * span) as usize, (c as isize + dc * span) as usize];
        Some(([r, c], end))
    }

    /// Fills every empty cell with a letter drawn by dataset frequency.
    fn fill(&mut self, d: &Dataset, rng: &mut SplitMix64) {
        for cell in self.letters.iter_mut() {
            if *cell == EMPTY {
                *cell = d.random_letter(rng);
            }
        }
    }

    /// Re-draws filler letters until each puzzle word appears exactly once in the grid (where it
    /// was placed), so no guest gets a free second copy. Returns `false` if an extra copy is made
    /// only of placed words' cells, or it does not settle within `MAX_REFILLS` passes; the caller
    /// then starts a new try.
    fn remove_extra_copies(
        &mut self,
        d: &Dataset,
        chosen: &[usize; WORDS],
        ends: &[(Cell, Cell); WORDS],
        rng: &mut SplitMix64,
    ) -> bool {
        let inside = |x: isize| (0..SIZE as isize).contains(&x);
        for _ in 0..MAX_REFILLS {
            let mut clean = true;
            for (slot, &w) in chosen.iter().enumerate() {
                let word = &d.ids[w];
                let span = word.len() as isize - 1;
                for start in 0..CELLS {
                    if self.letters[start] != word[0] {
                        continue;
                    }
                    let (r, c) = ((start / SIZE) as isize, (start % SIZE) as isize);
                    for (dr, dc) in ALL_DIRS {
                        let (er, ec) = (r + dr * span, c + dc * span);
                        if !inside(er) || !inside(ec) {
                            continue;
                        }
                        let at = |k: usize| ((r + dr * k as isize) as usize) * SIZE + (c + dc * k as isize) as usize;
                        if !(0..word.len()).all(|k| self.letters[at(k)] == word[k]) {
                            continue;
                        }
                        let (a, b) = ([r as usize, c as usize], [er as usize, ec as usize]);
                        if (a, b) == ends[slot] || (b, a) == ends[slot] {
                            continue; // the placed copy
                        }
                        clean = false;
                        let mut free = [0usize; SIZE];
                        let mut n = 0;
                        for k in 0..word.len() {
                            if self.dirs[at(k)] == 0 {
                                free[n] = at(k);
                                n += 1;
                            }
                        }
                        if n == 0 {
                            return false;
                        }
                        self.letters[free[rng.below(n)]] = d.random_letter(rng);
                    }
                }
            }
            if clean {
                return true;
            }
        }
        false
    }
}

/// Picks one word per slot, uniformly among the bucket's words allowed next to those already
/// chosen. `strict = false` only requires distinct words (fallback; never needed with this data).
fn choose_words(d: &Dataset, rng: &mut SplitMix64, strict: bool) -> Option<[usize; WORDS]> {
    let mut chosen = [usize::MAX; WORDS];
    for (slot, &bucket) in SLOT_BUCKETS.iter().enumerate() {
        let before = &chosen[..slot];
        let allowed = |w: usize| {
            before
                .iter()
                .all(|&c| if strict { !d.conflicts(c, w) } else { c != w })
        };
        let count = d.buckets[bucket].iter().filter(|&&w| allowed(w)).count();
        if count == 0 {
            return None;
        }
        let k = rng.below(count);
        let pick = d.buckets[bucket].iter().copied().filter(|&w| allowed(w)).nth(k)?;
        chosen[slot] = pick;
    }
    Some(chosen)
}

/// The puzzle and the number of tries it took (`MAX_ATTEMPTS + 1` = fallback layout).
fn generate(seed: u64) -> (Puzzle, u32) {
    let d = dataset();
    let mut rng = SplitMix64::new(seed);
    for attempt in 1..=MAX_ATTEMPTS {
        let Some(chosen) = choose_words(d, &mut rng, true) else {
            continue;
        };
        let mut dirs = DIR_PLAN;
        rng.shuffle(&mut dirs);
        let mut board = Board::new();
        let mut ends = [([0, 0], [0, 0]); WORDS];
        let placed_all = (0..WORDS).all(|slot| match board.place(&d.ids[chosen[slot]], dirs[slot], &mut rng) {
            Some(e) => {
                ends[slot] = e;
                true
            }
            None => false,
        });
        if !placed_all {
            continue;
        }
        board.fill(d, &mut rng);
        if board.remove_extra_copies(d, &chosen, &ends, &mut rng) {
            return (finish(d, &board, &chosen, &ends, &mut rng), attempt);
        }
    }
    (fallback(d, &mut rng), MAX_ATTEMPTS + 1)
}

/// A layout that cannot fail: each word across its own row. Only reachable after
/// `MAX_ATTEMPTS` failed tries, which the tests never observe.
fn fallback(d: &Dataset, rng: &mut SplitMix64) -> Puzzle {
    let chosen = choose_words(d, rng, true)
        .or_else(|| choose_words(d, rng, false))
        .expect("each length bucket has enough words (checked by tests)");
    let mut rows: [usize; SIZE] = std::array::from_fn(|i| i);
    rng.shuffle(&mut rows);
    let mut board = Board::new();
    let mut ends = [([0, 0], [0, 0]); WORDS];
    for slot in 0..WORDS {
        let word = &d.ids[chosen[slot]];
        let r = rows[slot];
        let c = rng.below(SIZE - word.len() + 1);
        board.put(word, r, c, 0);
        ends[slot] = ([r, c], [r, c + word.len() - 1]);
    }
    board.fill(d, rng);
    // Best effort here: an extra copy is still a valid (if easier) puzzle.
    let _ = board.remove_extra_copies(d, &chosen, &ends, rng);
    finish(d, &board, &chosen, &ends, rng)
}

/// Shuffles the display order and builds the [`Puzzle`] from a filled board.
fn finish(
    d: &Dataset,
    board: &Board,
    chosen: &[usize; WORDS],
    ends: &[(Cell, Cell); WORDS],
    rng: &mut SplitMix64,
) -> Puzzle {
    let mut order: [usize; WORDS] = std::array::from_fn(|i| i);
    rng.shuffle(&mut order);

    let grid = board
        .letters
        .chunks(SIZE)
        .map(|row| row.iter().map(|&id| d.alphabet[id as usize].clone()).collect())
        .collect();
    let words = order.iter().map(|&s| d.words[chosen[s]].clone()).collect();
    let placements = order
        .iter()
        .map(|&s| Placement { word: d.words[chosen[s]].clone(), start: ends[s].0, end: ends[s].1 })
        .collect();
    Puzzle { size: SIZE, grid, words, placements }
}

/// Zero-width, blank-looking and bidi formatting characters that would make a name invisible or
/// reorder the leaderboard text. Zero-width (non-)joiners are kept: they can matter in Indic text.
/// Variation selectors and tag characters are invisible on their own (an emoji only loses its
/// colour style without them).
fn is_invisible_format(ch: char) -> bool {
    matches!(ch,
        '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
        | '\u{180B}'..='\u{180F}' | '\u{200B}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{206F}' | '\u{2800}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}'
        | '\u{FFA0}' | '\u{FFF9}'..='\u{FFFB}' | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E0FFF}')
}

// ---------------------------------------------------------------------------------------------
// Internal tests (the public-API tests are in tests/)
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dataset_matches_expectations() {
        let d = dataset();
        assert_eq!(d.words.len(), 100);
        let mut hist = std::collections::BTreeMap::new();
        for (i, w) in d.words.iter().enumerate() {
            assert!(w.contains("ழி"), "{w} has no ழி");
            assert_eq!(d.letters[i].concat(), *w, "letters of {w} do not spell it");
            assert!(d.letters[i].iter().all(|l| !l.is_empty()));
            assert_eq!(d.words.iter().filter(|x| *x == w).count(), 1, "{w} is listed twice");
            *hist.entry(d.letters[i].len()).or_insert(0) += 1;
        }
        let expected: std::collections::BTreeMap<usize, i32> =
            [(2, 9), (3, 6), (4, 39), (5, 25), (6, 11), (7, 9), (8, 1)].into_iter().collect();
        assert_eq!(hist, expected);
        assert!(d.alphabet.len() < EMPTY as usize);
        assert_eq!(d.buckets.iter().map(Vec::len).collect::<Vec<_>>(), [39, 25, 11, 10]);
    }

    /// Proves strict word choice can never run out of candidates with this dataset: for every
    /// slot, the bucket has more words than the earlier slots could possibly rule out.
    #[test]
    fn word_choice_cannot_run_out() {
        let d = dataset();
        let eligible: Vec<usize> = d.buckets.iter().flatten().copied().collect();
        for (slot, &bucket) in SLOT_BUCKETS.iter().enumerate() {
            let worst_exclusions = eligible
                .iter()
                .map(|&w| d.buckets[bucket].iter().filter(|&&x| d.conflicts(w, x)).count())
                .max()
                .unwrap();
            assert!(
                d.buckets[bucket].len() > slot * worst_exclusions,
                "slot {slot}: bucket {bucket} has {} words, {slot} earlier words may exclude {} each",
                d.buckets[bucket].len(),
                worst_exclusions
            );
        }
    }

    #[test]
    fn conflicts_include_known_pairs() {
        let d = dataset();
        let idx = |w: &str| d.words.iter().position(|x| x == w).unwrap();
        // விழிப்பு sits inside விழிப்புணர்வு.
        assert!(d.conflicts(idx("விழிப்பு"), idx("விழிப்புணர்வு")));
        assert!(d.conflicts(idx("விழிப்புணர்வு"), idx("விழிப்பு")));
        assert!(!d.conflicts(idx("வழிபாடு"), idx("கோழிமுட்டை")));
    }

    #[test]
    fn attempts_stay_low_and_fallback_is_never_needed() {
        let seeds: u64 = if cfg!(debug_assertions) { 5_000 } else { 100_000 };
        let mut hist = std::collections::BTreeMap::new();
        let mut seed_rng = SplitMix64::new(0x5EED);
        let mut hardest = (0, 0);
        for _ in 0..seeds {
            let seed = seed_rng.next_u64();
            let (_, attempts) = generate(seed);
            *hist.entry(attempts).or_insert(0u64) += 1;
            hardest = hardest.max((attempts, seed));
        }
        let best_time = (0..5)
            .map(|_| {
                let t = std::time::Instant::now();
                let _ = generate(hardest.1);
                t.elapsed()
            })
            .min()
            .unwrap();
        println!(
            "tries per puzzle over {seeds} seeds: {hist:?}; a {}-try seed takes {best_time:?}",
            hardest.0
        );
        assert!(hist.keys().all(|&a| a <= MAX_ATTEMPTS), "fallback layout was used: {hist:?}");
    }

    #[test]
    fn fallback_layout_is_valid() {
        let d = dataset();
        for seed in 0..1_000u64 {
            let mut rng = SplitMix64::new(seed);
            let p = fallback(d, &mut rng);
            assert_eq!(p.words.len(), WORDS);
            let mut rows = std::collections::BTreeSet::new();
            for pl in &p.placements {
                assert_eq!(pl.start[0], pl.end[0], "fallback words run across rows");
                assert!(rows.insert(pl.start[0]), "two fallback words share a row");
                assert_eq!(check_selection(&p, &pl.word, pl.start, pl.end), Some((pl.start, pl.end)));
            }
            let mut lens: Vec<usize> = p.words.iter().map(|w| letters_of(w).unwrap().len().min(7)).collect();
            lens.sort();
            assert_eq!(lens, [4, 4, 4, 5, 5, 5, 6, 7]);
        }
    }

    #[test]
    fn random_letter_covers_alphabet_by_weight() {
        let d = dataset();
        let mut rng = SplitMix64::new(7);
        let mut seen = vec![0u64; d.alphabet.len()];
        let draws = 200_000;
        for _ in 0..draws {
            seen[d.random_letter(&mut rng) as usize] += 1;
        }
        let zhi = d.alphabet.iter().position(|l| l == "ழி").unwrap();
        let total = *d.cumulative.last().unwrap() as f64;
        let expected = d.ids.iter().flatten().filter(|&&id| id as usize == zhi).count() as f64 / total;
        let got = seen[zhi] as f64 / draws as f64;
        assert!((got - expected).abs() < 0.01, "ழி share {got:.3}, expected {expected:.3}");
    }

    #[test]
    fn dataset_parse_cost() {
        let runs = 50;
        let mut times: Vec<std::time::Duration> = (0..runs)
            .map(|_| {
                let t = std::time::Instant::now();
                let d = Dataset::parse(DATASET_JSON);
                let e = t.elapsed();
                assert_eq!(d.words.len(), 100);
                e
            })
            .collect();
        times.sort();
        println!("dataset parse + precompute: best {:?}, median {:?}", times[0], times[runs / 2]);
    }

    #[test]
    fn below_is_in_range() {
        let mut rng = SplitMix64::new(1);
        for n in 1..200usize {
            for _ in 0..50 {
                assert!(rng.below(n) < n);
            }
        }
    }
}
