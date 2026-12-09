// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! Every core error type's `Display` is read by an operator out of a log, so each
//! arm is pinned by its own test. The adapter's wire errors are pinned next to
//! their definitions in `ibkr-adapter/tests/wire.rs`.

use trading_core::intent::IntentError;
use trading_core::{
    Instrument, MemoryError, OrderTag, PlanError, Rejection, RiskError, SnapshotError, WeightError,
};

fn message(display: &impl core::fmt::Display) -> String {
    format!("{display}")
}

#[test]
fn weight_errors_are_distinct_from_each_other() {
    assert_eq!(message(&WeightError::NonFinite), "weight must be finite");
    assert_eq!(
        message(&WeightError::TooLarge),
        "weight must not exceed 10 in absolute value"
    );
}

#[test]
fn an_unknown_order_names_its_tag() {
    assert_eq!(
        message(&IntentError::UnknownOrder(OrderTag::new(42))),
        "order 42 is not in the book"
    );
}

#[test]
fn snapshot_errors_name_what_failed() {
    assert_eq!(
        message(&SnapshotError::Nav(-1.0)),
        "nav must be finite and positive, got -1"
    );
    assert_eq!(
        message(&SnapshotError::Cash(f64::NAN)),
        "cash must be finite, got NaN"
    );
    assert_eq!(
        message(&SnapshotError::Position {
            instrument: Instrument::new("AAPL"),
            value: f64::INFINITY,
        }),
        "position in AAPL must be finite, got inf"
    );
    assert_eq!(
        message(&SnapshotError::Price {
            instrument: Instrument::new("MSFT"),
            value: 0.0,
        }),
        "price of MSFT must be finite and positive, got 0"
    );
}

#[test]
fn every_rejection_says_what_it_refused() {
    assert_eq!(
        message(&Rejection::Quantity),
        "order quantity must be finite and positive"
    );
    assert_eq!(
        message(&Rejection::Short(Instrument::new("AAPL"))),
        "short positions are disabled for AAPL"
    );
    assert_eq!(
        message(&Rejection::Margin {
            projected: 900_000.0,
            limit: 500_000.0,
        }),
        "projected margin 900000 exceeds limit 500000"
    );
    assert_eq!(
        message(&Rejection::Leverage {
            projected: 1.5,
            limit: 1.0,
        }),
        "projected gross leverage 1.5 exceeds limit 1"
    );
}

#[test]
fn risk_errors_name_the_instrument_and_the_gap() {
    assert_eq!(
        message(&RiskError::MissingSpec(Instrument::new("ES"))),
        "no usable contract spec for ES"
    );
    assert_eq!(
        message(&RiskError::Unmarkable(Instrument::new("MSFT"))),
        "no usable mark for MSFT"
    );
}

#[test]
fn every_memory_error_says_what_the_snapshot_broke() {
    assert_eq!(
        message(&MemoryError::Peak),
        "peak is not a finite drawdown baseline"
    );
    assert_eq!(
        message(&MemoryError::Breaker),
        "breaker is not a state the gate could be in"
    );
    assert_eq!(
        message(&MemoryError::Date),
        "session date is not a month and a day"
    );
    assert_eq!(
        message(&MemoryError::Turnover),
        "turnover ring is not a window of finite fractions"
    );
    assert_eq!(
        message(&MemoryError::Weight),
        "stored weight is not a finite long weight"
    );
    assert_eq!(
        message(&MemoryError::Target),
        "a target was stored before any session"
    );
}

#[test]
fn plan_errors_name_the_instrument_and_the_gap() {
    assert_eq!(
        message(&PlanError::MissingSpec(Instrument::new("ES"))),
        "no usable contract spec for ES"
    );
    assert_eq!(
        message(&PlanError::UnknownInstrument(Instrument::new("AAPL"))),
        "AAPL is in the book but not the strategy"
    );
}
