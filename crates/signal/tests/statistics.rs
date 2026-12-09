// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use signal::params::{BARS_PER_YEAR, SignalParams};
use signal::{Fault, Regime, assess};

/// Closes at exact powers of two, so every log return is `delta * ln 2`.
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

/// The log return of each step, from the price rule rather than from the crate.
fn log_returns(deltas: &[i32]) -> Vec<f64> {
    let ln2 = 2.0_f64.ln();
    deltas.iter().map(|delta| f64::from(*delta) * ln2).collect()
}

/// Unbiased sample standard deviation, written out from its definition.
fn sample_stdev(values: &[f64]) -> f64 {
    let count = f64::from(u32::try_from(values.len()).expect("fits in u32"));
    let mean = values.iter().sum::<f64>() / count;
    let square: f64 = values.iter().map(|value| (value - mean).powi(2)).sum();
    (square / (count - 1.0)).sqrt()
}

fn close_to(got: f64, want: f64) -> bool {
    (got - want).abs() <= 1e-9 * want.abs().max(1.0)
}

/// 105 rises, then 21 returns that alternate up and down so the volatility
/// window is not flat and the fast sum is one bar of drift.
fn one_hundred_and_twenty_six_returns() -> Vec<i32> {
    (0..126)
        .map(|i| if i < 105 || (i - 105) % 2 == 0 { 1 } else { -1 })
        .collect()
}

#[test]
fn exactly_one_close_past_the_longest_window_is_enough_history() {
    let deltas = one_hundred_and_twenty_six_returns();
    let prices = closes(&deltas);
    assert_eq!(prices.len(), 127, "126 returns need 127 closes");

    let assessment = assess(&prices, Regime::Flat, &signal::Admitted::standard());
    assert_eq!(assessment.fault, None, "127 closes clear the 126-bar need");

    let returns = log_returns(&deltas);
    let vol = sample_stdev(&returns[105..]);
    let annual = vol * f64::from(BARS_PER_YEAR).sqrt();
    let slow = assessment.slow_t.expect("slow t-stat");
    let fast = assessment.fast_t.expect("fast t-stat");

    let want_slow = returns[..126].iter().sum::<f64>() / (vol * 126.0_f64.sqrt());
    let want_fast = returns[105..].iter().sum::<f64>() / (vol * 21.0_f64.sqrt());

    assert!(close_to(assessment.annual_vol.expect("vol"), annual));
    assert!(close_to(slow, want_slow), "slow {slow} != {want_slow}");
    assert!(close_to(fast, want_fast), "fast {fast} != {want_fast}");
    assert_eq!(assessment.regime, Regime::Long);
    assert!(assessment.weight > 0.0);
}

#[test]
fn a_long_series_reports_the_same_annualized_volatility() {
    // Longer than the history need, so the volatility window is a strict tail
    // and the annualization is read off a window that starts part-way in.
    let mut deltas = vec![1; 40];
    deltas.extend((0..120).map(|i| if i % 2 == 0 { 1 } else { -1 }));
    let prices = closes(&deltas);

    let assessment = assess(&prices, Regime::Flat, &signal::Admitted::standard());
    assert_eq!(assessment.fault, None);

    let returns = log_returns(&deltas);
    let vol = sample_stdev(&returns[returns.len() - 21..]);
    let annual = vol * f64::from(BARS_PER_YEAR).sqrt();
    assert!(
        close_to(assessment.annual_vol.expect("vol"), annual),
        "annual {} != {annual}",
        assessment.annual_vol.expect("vol")
    );
}

#[test]
fn a_bad_price_outranks_a_short_history() {
    let params = signal::Admitted::standard();
    for bad in [-1.0, f64::NAN, f64::INFINITY] {
        let mut prices = vec![100.0; 6];
        prices[2] = bad;
        let assessment = assess(&prices, Regime::Long, &params);
        assert_eq!(
            assessment.fault,
            Some(Fault::Price),
            "a non-finite or non-positive close is a price fault, not a history fault"
        );
        assert_eq!(assessment.regime, Regime::Flat);
    }
}

#[test]
fn a_constant_series_has_no_volatility_to_size_against() {
    let params = signal::Admitted::standard();
    let assessment = assess(&vec![100.0; 200], Regime::Long, &params);
    assert_eq!(assessment.fault, Some(Fault::Degenerate));
    assert_eq!(assessment.annual_vol, None);
    assert_eq!(assessment.weight, 0.0);
}

#[test]
fn a_flat_volatility_window_is_a_degenerate_fault() {
    // Positive drift early, then a constant tail: the last 21 returns are all
    // zero, so the variance of that window is zero even though the tape moved.
    let mut prices: Vec<f64> = (0..200).map(|i| 100.0 * 1.001_f64.powi(i)).collect();
    prices.extend(std::iter::repeat_n(prices[199], 30));

    let assessment = assess(&prices, Regime::Long, &signal::Admitted::standard());
    assert_eq!(assessment.fault, Some(Fault::Degenerate));
}

#[test]
fn admitted_parameters_drive_the_reported_volatility_target() {
    let standard = SignalParams::standard();
    let params = signal::admit(standard).expect("standard admits");
    let deltas = one_hundred_and_twenty_six_returns();
    let assessment = assess(&closes(&deltas), Regime::Flat, &params);
    let annual = assessment.annual_vol.expect("vol");
    assert!(
        close_to(assessment.weight * annual, standard.target_vol),
        "an uncapped long is target_vol / annual_vol"
    );
}
