//! Puzzle generation and selection checks, through the public API only.

use std::collections::{BTreeMap, HashSet};
use zhi_game::{check_selection, generate_puzzle, letters_of, Cell, Placement, Puzzle};

const SEEDS: u64 = 5_000;
const FORWARD_DIRS: [(isize, isize); 4] = [(0, 1), (1, 0), (1, 1), (-1, 1)];
const ALL_DIRS: [(isize, isize); 8] = [(0, 1), (1, 0), (1, 1), (-1, 1), (0, -1), (-1, 0), (-1, -1), (1, -1)];

/// Seeds spread over the whole u64 range, as the Worker's crypto seeds would be.
fn seeds(n: u64) -> impl Iterator<Item = u64> {
    (0..n).map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03)
}

fn dataset_letters() -> HashSet<String> {
    let json: serde_json::Value = serde_json::from_str(include_str!("../../data/zhi-words.json")).unwrap();
    json["words"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|e| e["letters"].as_array().unwrap().iter().map(|l| l.as_str().unwrap().to_string()))
        .collect()
}

fn letters(word: &str) -> &'static [String] {
    letters_of(word).unwrap_or_else(|| panic!("{word} is not in the dataset"))
}

fn offset(c: Cell, d: (isize, isize), k: isize, size: usize) -> Option<Cell> {
    let r = c[0] as isize + d.0 * k;
    let col = c[1] as isize + d.1 * k;
    let inside = |x: isize| (0..size as isize).contains(&x);
    (inside(r) && inside(col)).then_some([r as usize, col as usize])
}

/// Unit step and length of a straight placement, or None if not straight.
fn step_and_len(start: Cell, end: Cell) -> Option<((isize, isize), usize)> {
    let dr = end[0] as isize - start[0] as isize;
    let dc = end[1] as isize - start[1] as isize;
    let straight = (dr, dc) != (0, 0) && (dr == 0 || dc == 0 || dr.abs() == dc.abs());
    straight.then(|| ((dr.signum(), dc.signum()), dr.abs().max(dc.abs()) as usize + 1))
}

fn cells_of(p: &Placement) -> Vec<Cell> {
    let (step, len) = step_and_len(p.start, p.end).unwrap();
    (0..len).map(|k| offset(p.start, step, k as isize, 10).unwrap()).collect()
}

fn contains_run(hay: &[String], needle: &[String]) -> bool {
    needle.len() <= hay.len() && hay.windows(needle.len()).any(|w| w == needle)
}

/// Independent reference for check_selection: walk every cell of the line.
fn reference(p: &Puzzle, word: &str, start: Cell, end: Cell) -> Option<(Cell, Cell)> {
    if !p.words.iter().any(|w| w == word) || start[0] >= p.size || start[1] >= p.size || end[0] >= p.size || end[1] >= p.size {
        return None;
    }
    let (step, len) = step_and_len(start, end)?;
    let want = letters(word);
    if len != want.len() {
        return None;
    }
    let line: Vec<&String> = (0..len).map(|k| {
        let c = offset(start, step, k as isize, p.size).unwrap();
        &p.grid[c[0]][c[1]]
    }).collect();
    if line.iter().zip(want).all(|(a, b)| *a == b) {
        Some((start, end))
    } else if line.iter().rev().zip(want).all(|(a, b)| *a == b) {
        Some((end, start))
    } else {
        None
    }
}

/// Distinct places the grid spells `word` (any of the 8 directions), found via check_selection.
fn occurrences(p: &Puzzle, word: &str) -> usize {
    let span = letters(word).len() as isize - 1;
    let mut found = HashSet::new();
    for r in 0..p.size {
        for c in 0..p.size {
            for d in ALL_DIRS {
                if let Some(end) = offset([r, c], d, span, p.size) {
                    if let Some(hit) = check_selection(p, word, [r, c], end) {
                        found.insert(hit);
                    }
                }
            }
        }
    }
    found.len()
}

fn validate(p: &Puzzle, alphabet: &HashSet<String>, seed: u64) {
    let ctx = || format!("seed {seed}");

    // Grid: 10 × 10, every cell a dataset letter.
    assert_eq!(p.size, 10, "{}", ctx());
    assert_eq!(p.grid.len(), 10, "{}", ctx());
    for row in &p.grid {
        assert_eq!(row.len(), 10, "{}", ctx());
        for cell in row {
            assert!(!cell.is_empty() && alphabet.contains(cell), "{}: bad cell {cell:?}", ctx());
        }
    }

    // Words: 8 distinct, bucket sizes 3×4, 3×5, 1×6, 1×(7–8).
    assert_eq!(p.words.len(), 8, "{}", ctx());
    assert_eq!(p.words.iter().collect::<HashSet<_>>().len(), 8, "{}: duplicate words", ctx());
    let mut lens: Vec<usize> = p.words.iter().map(|w| letters(w).len()).collect();
    lens.sort();
    assert_eq!(&lens[..7], &[4, 4, 4, 5, 5, 5, 6], "{}: {lens:?}", ctx());
    assert!(lens[7] == 7 || lens[7] == 8, "{}: {lens:?}", ctx());

    // No chosen word's letters inside another's (also checked backwards).
    for a in &p.words {
        for b in &p.words {
            if a != b {
                let rev: Vec<String> = letters(a).iter().rev().cloned().collect();
                assert!(!contains_run(letters(b), letters(a)), "{}: {a} inside {b}", ctx());
                assert!(!contains_run(letters(b), &rev), "{}: {a} reversed inside {b}", ctx());
            }
        }
    }

    // Placements: one per word, same order, in bounds, forward direction, spelling the word.
    assert_eq!(p.placements.len(), 8, "{}", ctx());
    let mut dir_count = BTreeMap::new();
    for (pl, w) in p.placements.iter().zip(&p.words) {
        assert_eq!(&pl.word, w, "{}: placements not in word order", ctx());
        assert!(pl.start[0] < 10 && pl.start[1] < 10 && pl.end[0] < 10 && pl.end[1] < 10, "{}: out of bounds", ctx());
        let (step, len) = step_and_len(pl.start, pl.end).unwrap_or_else(|| panic!("{}: {pl:?} not straight", ctx()));
        assert!(FORWARD_DIRS.contains(&step), "{}: {pl:?} runs backwards", ctx());
        *dir_count.entry(step).or_insert(0) += 1;
        let want = letters(w);
        assert_eq!(len, want.len(), "{}: {pl:?} wrong length", ctx());
        for (k, cell) in cells_of(pl).iter().enumerate() {
            assert_eq!(p.grid[cell[0]][cell[1]], want[k], "{}: {pl:?} letter {k}", ctx());
        }
    }
    // Same difficulty shape: each direction exactly twice.
    assert!(dir_count.values().all(|&n| n == 2) && dir_count.len() == 4, "{}: {dir_count:?}", ctx());

    // Each word appears exactly once in the whole grid, reading in any of the 8 directions.
    for w in &p.words {
        let n = occurrences(p, w);
        assert_eq!(n, 1, "{}: {w} appears {n} times", ctx());
    }

    // Two words share at most one cell (never overlap along the same line).
    for (i, a) in p.placements.iter().enumerate() {
        for b in &p.placements[i + 1..] {
            let ca = cells_of(a);
            let shared = cells_of(b).iter().filter(|c| ca.contains(c)).count();
            assert!(shared <= 1, "{}: {a:?} and {b:?} share {shared} cells", ctx());
        }
    }
}

/// Selection checks for every placement; returns how many same-length shifted windows happened
/// to spell the word somewhere else (allowed: any occurrence counts).
fn check_selections(p: &Puzzle, seed: u64) -> usize {
    let ctx = || format!("seed {seed}");
    let mut extra_occurrences = 0;
    for pl in &p.placements {
        let (s, e, w) = (pl.start, pl.end, pl.word.as_str());
        let (step, len) = step_and_len(s, e).unwrap();
        let back = (-step.0, -step.1);

        // Accepted forwards and backwards, always returned first-letter first.
        assert_eq!(check_selection(p, w, s, e), Some((s, e)), "{}: forward {pl:?}", ctx());
        assert_eq!(check_selection(p, w, e, s), Some((s, e)), "{}: backward {pl:?}", ctx());

        // Single cell.
        assert_eq!(check_selection(p, w, s, s), None, "{}", ctx());
        assert_eq!(check_selection(p, w, e, e), None, "{}", ctx());

        // Off by one: one end one cell too far or too short, in either selection order.
        let variants = [
            (offset(s, back, 1, 10), Some(e)),
            (offset(s, step, 1, 10), Some(e)),
            (Some(s), offset(e, step, 1, 10)),
            (Some(s), offset(e, back, 1, 10)),
        ];
        for (a, b) in variants {
            if let (Some(a), Some(b)) = (a, b) {
                assert_eq!(check_selection(p, w, a, b), None, "{}: off-by-one {a:?}-{b:?} for {pl:?}", ctx());
                assert_eq!(check_selection(p, w, b, a), None, "{}: off-by-one {b:?}-{a:?} for {pl:?}", ctx());
            }
        }

        // Bent: either end nudged to any neighbour that leaves the line (all 8 neighbours give a
        // non-straight line or a different length, since every word has 4+ letters).
        for d in ALL_DIRS {
            if let Some(e2) = offset(e, d, 1, 10) {
                assert_eq!(check_selection(p, w, s, e2), None, "{}: bent end {e2:?} for {pl:?}", ctx());
            }
            if let Some(s2) = offset(s, d, 1, 10) {
                assert_eq!(check_selection(p, w, s2, e), None, "{}: bent start {s2:?} for {pl:?}", ctx());
            }
        }
        // Bent further: the end swung a quarter turn about the start, if that is not straight.
        let swung = offset(s, (step.1, -step.0), len as isize - 1, 10);
        if let Some(t) = swung.filter(|&t| step_and_len(s, t).is_some_and(|(_, l)| l == len)) {
            // A quarter turn of a straight line is still straight; check it agrees with the grid.
            assert_eq!(check_selection(p, w, s, t), reference(p, w, s, t), "{}", ctx());
        }
        let knight = offset(e, (step.1, -step.0), 2, 10);
        if let Some(t) = knight {
            assert_eq!(check_selection(p, w, s, t), None, "{}: bent {t:?} for {pl:?}", ctx());
        }

        // Shifted window of the same length: must agree with the independent reference (and, as
        // every word appears once, is never a match).
        for d in ALL_DIRS {
            if let (Some(a), Some(b)) = (offset(s, d, 1, 10), offset(e, d, 1, 10)) {
                let got = check_selection(p, w, a, b);
                assert_eq!(got, reference(p, w, a, b), "{}: shifted {a:?}-{b:?} for {pl:?}", ctx());
                extra_occurrences += got.is_some() as usize;
            }
        }

        // Wrong word: every other puzzle word, and a dataset word that is not in this puzzle.
        for other in p.words.iter().filter(|o| *o != w) {
            assert_eq!(check_selection(p, other, s, e), None, "{}: {other} accepted on {pl:?}", ctx());
            assert_eq!(check_selection(p, other, e, s), None, "{}", ctx());
        }
        assert_eq!(check_selection(p, "வழி", s, e), None, "{}", ctx());
        assert_eq!(check_selection(p, "not a word", s, e), None, "{}", ctx());

        // Out of bounds.
        assert_eq!(check_selection(p, w, s, [10, e[1]]), None, "{}", ctx());
        assert_eq!(check_selection(p, w, [s[0], usize::MAX], e), None, "{}", ctx());
    }
    extra_occurrences
}

#[test]
fn five_thousand_seeds_follow_the_rules() {
    let alphabet = dataset_letters();
    let mut extra = 0;
    let mut fill_cells = 0usize;
    let mut fill_zhi = 0usize;
    for seed in seeds(SEEDS) {
        let p = generate_puzzle(seed);
        validate(&p, &alphabet, seed);
        extra += check_selections(&p, seed);

        let word_cells: HashSet<Cell> = p.placements.iter().flat_map(cells_of).collect();
        for r in 0..10 {
            for c in 0..10 {
                if !word_cells.contains(&[r, c]) {
                    fill_cells += 1;
                    fill_zhi += (p.grid[r][c] == "ழி") as usize;
                }
            }
        }
    }
    let share = fill_zhi as f64 / fill_cells as f64;
    println!("{SEEDS} seeds ok; shifted windows that spelled the word elsewhere: {extra}; ழி share of fill cells: {:.1}%", share * 100.0);
    assert_eq!(extra, 0);
    // ழி is 102 of the dataset's 454 letters (22.5%), so it should be about that common as filler.
    assert!((0.20..0.25).contains(&share), "ழி share of fill {share:.3}");
}

#[test]
fn same_seed_same_puzzle() {
    for seed in seeds(200) {
        let a = serde_json::to_string(&generate_puzzle(seed)).unwrap();
        let b = serde_json::to_string(&generate_puzzle(seed)).unwrap();
        assert_eq!(a, b, "seed {seed}");
    }
}

#[test]
fn different_seeds_different_puzzles() {
    let mut grids = HashSet::new();
    let mut word_sets = HashSet::new();
    for seed in 0..2_000u64 {
        let p = generate_puzzle(seed);
        assert!(grids.insert(p.grid.clone()), "seed {seed} repeats an earlier grid");
        let mut words = p.words.clone();
        words.sort();
        word_sets.insert(words);
    }
    // Consecutive small seeds must not collapse onto the same few word choices either.
    assert!(word_sets.len() > 1_900, "only {} distinct word sets", word_sets.len());
}

#[test]
fn words_are_shown_in_shuffled_order() {
    // Display order should not simply follow length.
    let sorted_by_len = seeds(500)
        .map(generate_puzzle)
        .filter(|p| p.words.windows(2).all(|w| letters(&w[0]).len() >= letters(&w[1]).len()))
        .count();
    assert!(sorted_by_len < 25, "{sorted_by_len} of 500 puzzles list words longest first");
}

#[test]
fn every_word_and_direction_gets_used() {
    let mut used = HashSet::new();
    let mut dirs = HashSet::new();
    for seed in seeds(3_000) {
        let p = generate_puzzle(seed);
        used.extend(p.words.iter().cloned());
        for pl in &p.placements {
            dirs.insert(step_and_len(pl.start, pl.end).unwrap().0);
        }
    }
    // 39 + 25 + 11 + 10 words of 4–8 letters are eligible.
    assert_eq!(used.len(), 85, "only {} distinct words ever chosen", used.len());
    assert_eq!(dirs.len(), 4);
}

#[test]
fn serde_round_trip_keeps_shape() {
    let p = generate_puzzle(42);
    let json = serde_json::to_value(&p).unwrap();
    assert_eq!(json["size"], 10);
    assert_eq!(json["grid"].as_array().unwrap().len(), 10);
    assert!(json["placements"][0]["start"].is_array());
    let back: Puzzle = serde_json::from_value(json).unwrap();
    assert_eq!(back.grid, p.grid);
    assert_eq!(back.words, p.words);
    assert_eq!(back.placements, p.placements);
}

/// Hand-built grid: any occurrence counts, all 8 selection directions, palindrome-safe, and odd
/// inputs (ragged rows, unknown words) never panic.
#[test]
fn check_selection_on_a_hand_built_grid() {
    let w = "வழிபாடு"; // வ ழி பா டு
    let mut grid = vec![vec!["க".to_string(); 10]; 10];
    let put = |grid: &mut Vec<Vec<String>>, cells: [[usize; 2]; 4]| {
        for (cell, l) in cells.iter().zip(letters(w)) {
            grid[cell[0]][cell[1]] = l.clone();
        }
    };
    put(&mut grid, [[0, 0], [0, 1], [0, 2], [0, 3]]); // placed, →
    put(&mut grid, [[9, 9], [8, 8], [7, 7], [6, 6]]); // second occurrence, written ↖
    put(&mut grid, [[2, 9], [3, 8], [4, 7], [5, 6]]); // third, written ↙
    let p = Puzzle {
        size: 10,
        grid,
        words: vec![w.to_string()],
        placements: vec![Placement { word: w.to_string(), start: [0, 0], end: [0, 3] }],
    };
    assert_eq!(check_selection(&p, w, [0, 0], [0, 3]), Some(([0, 0], [0, 3])));
    assert_eq!(check_selection(&p, w, [0, 3], [0, 0]), Some(([0, 0], [0, 3])));
    assert_eq!(check_selection(&p, w, [6, 6], [9, 9]), Some(([9, 9], [6, 6])));
    assert_eq!(check_selection(&p, w, [9, 9], [6, 6]), Some(([9, 9], [6, 6])));
    assert_eq!(check_selection(&p, w, [5, 6], [2, 9]), Some(([2, 9], [5, 6])));
    assert_eq!(check_selection(&p, w, [2, 9], [5, 6]), Some(([2, 9], [5, 6])));
    assert_eq!(check_selection(&p, w, [0, 0], [0, 4]), None);
    assert_eq!(check_selection(&p, w, [0, 0], [1, 3]), None);
    assert_eq!(check_selection(&p, w, [0, 0], [3, 3]), None);
    assert_eq!(check_selection(&p, "வழிமுறை", [0, 0], [0, 3]), None);

    // Ragged or empty grids must not panic.
    let mut ragged = p.clone();
    ragged.grid[3].truncate(2);
    assert_eq!(check_selection(&ragged, w, [0, 0], [0, 3]), Some(([0, 0], [0, 3])));
    assert_eq!(check_selection(&ragged, w, [2, 9], [5, 6]), None);
    let empty = Puzzle { size: 10, grid: vec![], words: vec![w.to_string()], placements: vec![] };
    assert_eq!(check_selection(&empty, w, [0, 0], [0, 3]), None);
}

#[test]
fn letters_of_known_and_unknown() {
    assert_eq!(letters_of("கோழிக்குஞ்சு").unwrap(), ["கோ", "ழி", "க்", "கு", "ஞ்", "சு"]);
    assert_eq!(letters_of("வழி").unwrap(), ["வ", "ழி"]);
    assert_eq!(letters_of("hello"), None);
    assert_eq!(letters_of(""), None);
}
