// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use signal::params::SignalParams;
use signal::{Regime, admit, assess};

/// Closes at exact powers of two, so every log return is an exact `delta * ln 2`.
fn closes(deltas: &[i32]) -> Vec<f64> {
    let mut price = 1.0_f64;
    let mut closes = Vec::with_capacity(deltas.len() + 1);
    closes.push(price);
    for delta in deltas {
        price *= 2.0_f64.powi(*delta);
        closes.push(price);
    }
    closes
}

fn admitted(slow: u32, fast: u32, vol: u32, z_enter: f64, z_exit: f64) -> signal::Admitted {
    admit(SignalParams {
        slow_lookback: slow,
        fast_lookback: fast,
        vol_lookback: vol,
        z_enter,
        z_exit,
        ..SignalParams::standard()
    })
    .expect("params inside the box")
}

#[test]
fn a_slow_stat_short_of_the_hurdle_does_not_enter() {
    // 63 returns alternating +1/-1: 32 up, 31 down. Slow t = 1/8, fast t > 0.
    let deltas: Vec<i32> = (0..63).map(|i| if i % 2 == 0 { 1 } else { -1 }).collect();
    let params = admitted(63, 11, 63, 0.5, 0.0);
    let assessment = assess(&closes(&deltas), Regime::Flat, &params);
    assert_eq!(assessment.fault, None);
    assert_eq!(assessment.regime, Regime::Flat);
    assert_eq!(assessment.weight, 0.0);
}

#[test]
fn a_zero_fast_stat_blocks_entry_even_when_slow_clears_the_hurdle() {
    // 53 rises, then ten returns pairing +1 with -1, so the fast sum is exactly
    // zero while the slow sum is 53 * ln 2.
    let deltas: Vec<i32> = (0..63)
        .map(|i| if i < 53 || (i - 53) % 2 == 0 { 1 } else { -1 })
        .collect();
    let params = admitted(63, 10, 63, 0.25, 0.0);
    let assessment = assess(&closes(&deltas), Regime::Flat, &params);
    assert_eq!(assessment.fault, None);
    assert_eq!(
        assessment.regime,
        Regime::Flat,
        "both horizons must point up before a long opens"
    );
    assert_eq!(assessment.weight, 0.0);
}

#[test]
fn a_zero_fast_stat_leaves_a_long_flat() {
    // Same tape, entered from a long: the horizons no longer agree.
    let deltas: Vec<i32> = (0..63)
        .map(|i| if i < 53 || (i - 53) % 2 == 0 { 1 } else { -1 })
        .collect();
    let params = admitted(63, 10, 63, 0.25, 0.0);
    let assessment = assess(&closes(&deltas), Regime::Long, &params);
    assert_eq!(assessment.fault, None);
    assert_eq!(assessment.regime, Regime::Flat);
}

#[test]
fn a_zero_slow_stat_leaves_a_long_flat() {
    // 31 (-1, +1) pairs and a final flat close: the slow sum is exactly zero,
    // the fast window is five (+1, -1) pairs plus that flat close, so fast t > 0.
    let deltas: Vec<i32> = (0..63)
        .map(|i| match i {
            62 => 0,
            _ if i % 2 == 0 => -1,
            _ => 1,
        })
        .collect();
    let params = admitted(63, 10, 63, 0.5, 0.0);
    let assessment = assess(&closes(&deltas), Regime::Long, &params);
    assert_eq!(assessment.fault, None);
    assert_eq!(
        assessment.regime,
        Regime::Flat,
        "a slow t-stat of zero is not a positive one"
    );
}

#[test]
fn a_long_exits_when_the_slow_stat_falls_through_the_exit() {
    // Slow t = 1/8, exit threshold 1/4: strictly below, so the long closes.
    let deltas: Vec<i32> = (0..63).map(|i| if i % 2 == 0 { 1 } else { -1 }).collect();
    let params = admitted(63, 11, 63, 0.5, 0.25);
    let assessment = assess(&closes(&deltas), Regime::Long, &params);
    assert_eq!(assessment.fault, None);
    assert_eq!(assessment.regime, Regime::Flat);
    assert_eq!(assessment.weight, 0.0);
}

#[test]
fn a_long_survives_a_slow_stat_sitting_exactly_on_the_exit() {
    // The same tape with the exit set to 1/8, which the slow t-stat equals.
    // The exit is strict, so sitting on it keeps the long.
    let deltas: Vec<i32> = (0..63).map(|i| if i % 2 == 0 { 1 } else { -1 }).collect();
    let params = admitted(63, 11, 63, 0.375, 0.125);
    let assessment = assess(&closes(&deltas), Regime::Long, &params);
    assert_eq!(assessment.fault, None);
    assert_eq!(assessment.regime, Regime::Long);
    assert!(assessment.weight > 0.0);
}

#[test]
fn a_flat_name_stays_flat_while_both_stats_sit_below_the_hurdle() {
    // Slow t = 1/8 against an entry of 1/4 must not open, even though it is
    // positive and both horizons align.
    let deltas: Vec<i32> = (0..63).map(|i| if i % 2 == 0 { 1 } else { -1 }).collect();
    let params = admitted(63, 11, 63, 0.25, 0.0);
    let assessment = assess(&closes(&deltas), Regime::Flat, &params);
    assert_eq!(assessment.fault, None);
    assert_eq!(assessment.regime, Regime::Flat);
}
