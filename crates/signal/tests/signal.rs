// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use signal::params::{
    FAST_MAX, FAST_MIN, GROSS_CAP_MAX, GROSS_CAP_MIN, HYSTERESIS_GAP, MAX_WEIGHT_MAX,
    MAX_WEIGHT_MIN, SLOW_MAX, SLOW_MIN, TARGET_VOL_MAX, TARGET_VOL_MIN, VOL_MAX, VOL_MIN,
    Z_ENTER_MAX, Z_ENTER_MIN, Z_EXIT_MAX, Z_EXIT_MIN,
};
use signal::{Admitted, Fault, ParamError, Regime, SignalParams, admit, allocate, assess, replay};
use trading_core::Instrument;

const fn standard() -> Admitted {
    Admitted::standard()
}

/// A smooth uptrend with a small wave, so the variance is positive and the
/// drift dominates both windows.
fn path(len: usize, drift: f64) -> Vec<f64> {
    (0..len)
        .map(|t| {
            let x = f64::from(u32::try_from(t).unwrap_or(u32::MAX));
            100.0 * 0.02f64.mul_add((x * 0.37).sin(), drift * x).exp()
        })
        .collect()
}

fn crash_after_uptrend() -> Vec<f64> {
    let mut prices = path(280, 0.002);
    let last = prices[prices.len() - 1];
    for step in 1..=80 {
        let down = f64::from(step);
        prices.push(last * (-0.02 * down).exp());
    }
    prices
}

#[test]
fn the_standard_coefficients_are_inside_the_box() {
    let admitted = admit(SignalParams::standard()).expect("standard admits");
    assert_eq!(admitted, standard());
    assert_eq!(
        admitted,
        admit(SignalParams::default()).expect("default admits")
    );
}

type Edit = fn(&mut SignalParams);
type Rejection = (Edit, ParamError);

#[test]
fn each_bound_is_accepted_on_the_edge() {
    let accepted: [Edit; 16] = [
        (|params: &mut SignalParams| params.slow_lookback = SLOW_MIN),
        (|params: &mut SignalParams| params.slow_lookback = SLOW_MAX),
        (|params: &mut SignalParams| {
            params.slow_lookback = SLOW_MAX;
            params.fast_lookback = FAST_MAX;
        }),
        (|params: &mut SignalParams| params.fast_lookback = FAST_MIN),
        (|params: &mut SignalParams| params.vol_lookback = VOL_MIN),
        (|params: &mut SignalParams| params.vol_lookback = VOL_MAX),
        (|params: &mut SignalParams| params.z_enter = Z_ENTER_MIN),
        (|params: &mut SignalParams| params.z_enter = Z_ENTER_MAX),
        (|params: &mut SignalParams| {
            params.z_enter = Z_EXIT_MAX + HYSTERESIS_GAP;
            params.z_exit = Z_EXIT_MAX;
        }),
        (|params: &mut SignalParams| params.z_exit = Z_EXIT_MIN),
        (|params: &mut SignalParams| params.target_vol = TARGET_VOL_MIN),
        (|params: &mut SignalParams| params.target_vol = TARGET_VOL_MAX),
        (|params: &mut SignalParams| params.max_weight = MAX_WEIGHT_MIN),
        (|params: &mut SignalParams| params.max_weight = MAX_WEIGHT_MAX),
        (|params: &mut SignalParams| params.gross_cap = GROSS_CAP_MIN),
        (|params: &mut SignalParams| params.gross_cap = GROSS_CAP_MAX),
    ];
    for edit in accepted {
        let mut params = SignalParams::standard();
        edit(&mut params);
        assert!(admit(params).is_ok(), "edge should admit: {params:?}");
    }

    // slow 63 with fast 31 is the largest fast that still satisfies 2 * fast <= slow.
    let mut tight = SignalParams::standard();
    tight.slow_lookback = SLOW_MIN;
    tight.fast_lookback = 31;
    assert!(admit(tight).is_ok(), "2 * 31 <= 63");
}

#[test]
fn one_step_outside_a_bound_is_rejected() {
    let rejected: [Rejection; 19] = [
        (
            |params: &mut SignalParams| params.slow_lookback = SLOW_MIN - 1,
            ParamError::SlowLookback,
        ),
        (
            |params: &mut SignalParams| params.slow_lookback = SLOW_MAX + 1,
            ParamError::SlowLookback,
        ),
        (
            |params: &mut SignalParams| params.fast_lookback = FAST_MIN - 1,
            ParamError::FastLookback,
        ),
        (
            |params: &mut SignalParams| params.fast_lookback = FAST_MAX + 1,
            ParamError::FastLookback,
        ),
        (
            |params: &mut SignalParams| params.vol_lookback = VOL_MIN - 1,
            ParamError::VolLookback,
        ),
        (
            |params: &mut SignalParams| params.vol_lookback = VOL_MAX + 1,
            ParamError::VolLookback,
        ),
        (
            |params: &mut SignalParams| params.z_enter = Z_ENTER_MIN - 0.01,
            ParamError::Enter,
        ),
        (
            |params: &mut SignalParams| params.z_enter = Z_ENTER_MAX + 0.01,
            ParamError::Enter,
        ),
        (
            |params: &mut SignalParams| params.z_enter = f64::NAN,
            ParamError::Enter,
        ),
        (
            |params: &mut SignalParams| params.z_exit = Z_EXIT_MIN - 0.01,
            ParamError::Exit,
        ),
        (
            |params: &mut SignalParams| params.z_exit = Z_EXIT_MAX + 0.01,
            ParamError::Exit,
        ),
        (
            |params: &mut SignalParams| {
                params.slow_lookback = SLOW_MIN;
                params.fast_lookback = 32;
            },
            ParamError::Horizon,
        ),
        (
            |params: &mut SignalParams| {
                // Both ends are inside their own ranges, and the gap is one
                // step short of the hysteresis the box requires.
                params.z_exit = 0.25;
                params.z_enter = 0.49;
            },
            ParamError::Hysteresis,
        ),
        (
            |params: &mut SignalParams| params.target_vol = TARGET_VOL_MIN - 0.01,
            ParamError::TargetVol,
        ),
        (
            |params: &mut SignalParams| params.target_vol = TARGET_VOL_MAX + 0.01,
            ParamError::TargetVol,
        ),
        (
            |params: &mut SignalParams| params.max_weight = MAX_WEIGHT_MIN - 0.01,
            ParamError::MaxWeight,
        ),
        (
            |params: &mut SignalParams| params.max_weight = MAX_WEIGHT_MAX + 0.01,
            ParamError::MaxWeight,
        ),
        (
            |params: &mut SignalParams| params.gross_cap = GROSS_CAP_MIN - 0.01,
            ParamError::GrossCap,
        ),
        (
            |params: &mut SignalParams| params.gross_cap = GROSS_CAP_MAX + 0.01,
            ParamError::GrossCap,
        ),
    ];
    for (edit, error) in rejected {
        let mut params = SignalParams::standard();
        edit(&mut params);
        assert_eq!(admit(params), Err(error));
    }
}

#[test]
fn an_uptrend_ends_long_and_a_decline_never_enters() {
    let params = standard();
    let up = replay(&path(400, 0.002), &params);
    let last = up.last().expect("series");
    assert_eq!(last.fault, None);
    assert_eq!(last.regime, Regime::Long);
    assert!(last.weight > 0.0);
    assert!(last.weight <= params.max_weight() + 1e-12);

    let down = replay(&path(400, -0.002), &params);
    assert!(
        down.iter()
            .all(|assessment| assessment.regime == Regime::Flat),
        "a one-sided decline must not open a long"
    );
}

#[test]
fn a_crash_after_an_uptrend_leaves_the_long() {
    let params = standard();
    let played = replay(&crash_after_uptrend(), &params);
    assert!(
        played
            .iter()
            .any(|assessment| assessment.regime == Regime::Long),
        "the rise has to be long before the crash can exit it"
    );
    let last = played.last().expect("series");
    assert_eq!(last.regime, Regime::Flat);
    assert_eq!(last.fault, None);
    assert!((last.weight - 0.0).abs() < f64::EPSILON);
}

#[test]
fn a_bad_price_or_a_short_or_flat_series_clears_a_previous_long() {
    let params = standard();
    let constant = vec![100.0; 200];
    let stuck = assess(&constant, Regime::Long, &params);
    assert_eq!(stuck.fault, Some(Fault::Degenerate));
    assert_eq!(stuck.regime, Regime::Flat);

    let mut bad = path(200, 0.001);
    bad[10] = -1.0;
    let priced = assess(&bad, Regime::Long, &params);
    assert_eq!(priced.fault, Some(Fault::Price));
    assert_eq!(priced.regime, Regime::Flat);
    assert!(priced.slow_t.is_none());

    // 126 closes is one short of the 127 a 126-bar return window needs.
    let short = assess(&path(126, 0.002), Regime::Long, &params);
    assert_eq!(short.fault, Some(Fault::History));
    assert_eq!(short.regime, Regime::Flat);
}

#[test]
fn the_same_closes_replay_to_the_same_regimes() {
    let params = standard();
    let prices = path(180, 0.001);
    assert_eq!(replay(&prices, &params), replay(&prices, &params));
}

#[test]
fn gross_is_capped_and_a_short_weight_is_dropped() {
    let params = standard();
    let book = allocate(
        [
            (Instrument::new("AAA"), 0.20),
            (Instrument::new("BBB"), 0.20),
            (Instrument::new("CCC"), 0.20),
            (Instrument::new("DDD"), -0.50),
            (Instrument::new("EEE"), f64::NAN),
        ],
        &params,
    );
    let sum: f64 = book.iter().map(|(_, weight)| weight).sum();
    assert!((sum - params.gross_cap()).abs() < 1e-9);
    assert!(book.iter().all(|(_, weight)| weight > 0.0));
    assert_eq!(book.get(&Instrument::new("DDD")), 0.0);
    assert_eq!(book.get(&Instrument::new("EEE")), 0.0);
    assert!(book.iter().all(|(_, weight)| weight <= 0.20 + 1e-12));
}

mod properties {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn an_admitted_proposal_stays_inside_the_inequalities(
            slow in 0u32..400,
            fast in 0u32..200,
            vol in 0u32..80,
            z_enter in -1.0..3.0_f64,
            z_exit in -1.0..1.0_f64,
            target_vol in -0.05..0.4_f64,
            max_weight in -0.05..1.0_f64,
            gross_cap in -0.05..1.5_f64,
        ) {
            let params = SignalParams {
                slow_lookback: slow,
                fast_lookback: fast,
                vol_lookback: vol,
                z_enter,
                z_exit,
                target_vol,
                max_weight,
                gross_cap,
            };
            if let Ok(admitted) = admit(params) {
                let got = admitted.params();
                prop_assert!(got.fast_lookback.saturating_mul(2) <= got.slow_lookback);
                prop_assert!(got.z_enter >= got.z_exit + HYSTERESIS_GAP - 1e-12);
                prop_assert!(got.gross_cap <= GROSS_CAP_MAX);
                prop_assert!(got.max_weight <= MAX_WEIGHT_MAX);
                prop_assert_eq!(admitted, admit(got).expect("admitted params re-admit"));
            }
        }

        #[test]
        fn a_positive_series_never_shorts_or_exceeds_the_name_cap(
            prices in prop::collection::vec(0.5_f64..500.0, 0..320),
            start_long in proptest::bool::ANY,
        ) {
            let params = standard();
            let prev = if start_long { Regime::Long } else { Regime::Flat };
            let assessment = assess(&prices, prev, &params);
            prop_assert!(assessment.weight.is_finite());
            prop_assert!(assessment.weight >= 0.0);
            prop_assert!(assessment.weight <= params.max_weight() + 1e-12);
            if assessment.fault.is_some() {
                prop_assert_eq!(assessment.regime, Regime::Flat);
                prop_assert!(assessment.weight.abs() < f64::EPSILON);
                prop_assert!(assessment.slow_t.is_none());
            }
            if assessment.regime == Regime::Flat {
                prop_assert!(assessment.weight.abs() < f64::EPSILON);
            }
        }
    }
}
