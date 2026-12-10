//! Generation speed. Run with `cargo test --release --test timing -- --nocapture` to see figures.
//! Workers' free plan allows ~10 ms CPU per request in total, so generation must stay far below.

use std::time::{Duration, Instant};
use zhi_game::{generate_puzzle, letters_of};

fn time_one(seed: u64) -> Duration {
    let t = Instant::now();
    let p = generate_puzzle(seed);
    let elapsed = t.elapsed();
    assert_eq!(p.words.len(), 8);
    elapsed
}

#[test]
fn generate_1000_puzzles_fast() {
    // First use parses the embedded dataset (once per isolate). The parse alone is timed in the
    // crate's unit tests; this includes first-touch costs of a cold process.
    let t = Instant::now();
    assert!(letters_of("வழி").is_some());
    let first_use = t.elapsed();

    let seeds: Vec<u64> = (0..1_000u64)
        .map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA076_1D64_78BD_642F)
        .collect();

    // Single runs, as a request would see them (includes OS noise on a busy machine).
    let mut single: Vec<Duration> = seeds.iter().map(|&s| time_one(s)).collect();
    single.sort();
    let avg_single = single.iter().sum::<Duration>() / single.len() as u32;
    let worst_single = *single.last().unwrap();

    // Best of 5 runs per seed: the cost of the algorithm itself, without pre-emption spikes.
    let mut best: Vec<Duration> = seeds
        .iter()
        .map(|&s| (0..5).map(|_| time_one(s)).min().unwrap())
        .collect();
    best.sort();
    let avg = best.iter().sum::<Duration>() / best.len() as u32;
    let p50 = best[best.len() / 2];
    let p99 = best[best.len() * 99 / 100];
    let worst = *best.last().unwrap();

    let mode = if cfg!(debug_assertions) { "debug" } else { "release" };
    println!(
        "[{mode}] first use {first_use:?}; 1000 puzzles, best of 5 per seed: avg {avg:?}, p50 {p50:?}, \
         p99 {p99:?}, worst {worst:?}; single runs: avg {avg_single:?}, worst {worst_single:?}"
    );

    if !cfg!(debug_assertions) {
        assert!(avg < Duration::from_micros(500), "average {avg:?}");
        assert!(worst < Duration::from_millis(1), "worst {worst:?}");
    }
}
