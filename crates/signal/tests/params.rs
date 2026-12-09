// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use signal::params::{MAX_WEIGHT_MAX, MAX_WEIGHT_MIN, SignalParams};
use signal::{Admitted, ParamError, admit};

#[test]
fn an_admitted_set_keeps_the_per_name_cap_it_was_given() {
    assert!((Admitted::standard().max_weight() - 0.20).abs() < f64::EPSILON);

    for cap in [MAX_WEIGHT_MIN, MAX_WEIGHT_MAX] {
        let admitted = admit(SignalParams {
            max_weight: cap,
            ..SignalParams::standard()
        })
        .expect("both edges admit");
        assert!(
            (admitted.max_weight() - cap).abs() < f64::EPSILON,
            "max_weight() must report the admitted cap {cap}"
        );
    }
}

#[test]
fn every_param_error_names_the_bound_it_missed() {
    let expected = [
        (ParamError::SlowLookback, "slow lookback is outside the box"),
        (ParamError::FastLookback, "fast lookback is outside the box"),
        (
            ParamError::VolLookback,
            "volatility lookback is outside the box",
        ),
        (
            ParamError::Horizon,
            "fast lookback must be at most half the slow lookback",
        ),
        (ParamError::Enter, "entry t-stat is outside the box"),
        (ParamError::Exit, "exit t-stat is outside the box"),
        (
            ParamError::Hysteresis,
            "entry t-stat must clear the exit t-stat by the hysteresis gap",
        ),
        (
            ParamError::TargetVol,
            "volatility target is outside the box",
        ),
        (
            ParamError::MaxWeight,
            "per-name weight cap is outside the box",
        ),
        (ParamError::GrossCap, "gross cap is outside the box"),
    ];
    for (error, message) in expected {
        assert_eq!(error.to_string(), message);
    }
}
