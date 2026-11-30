// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! Every error type's `Display` is read by an operator out of a log, so each arm
//! is pinned by its own test. A mutation that makes `fmt` return `Ok` or swaps
//! one arm's message for another has to fail one of these.

use live_trading::boundary::{BracketError, OrderError, WireError};
use live_trading::intent::IntentError;
use live_trading::{Instrument, Rejection, RiskError, SnapshotError, WeightError};
use order_lifecycle::OrderId;

fn message(display: &impl core::fmt::Display) -> String {
    format!("{display}")
}

#[test]
fn wire_errors_name_the_field_and_the_value() {
    assert_eq!(message(&WireError::MissingSymbol), "contract has no symbol");
    assert_eq!(
        message(&WireError::Missing("position")),
        "message has no position"
    );
    assert_eq!(
        message(&WireError::BadNumber {
            field: "position",
            value: "lots".to_owned(),
        }),
        "position is not a finite number: \"lots\""
    );
    assert_eq!(
        message(&WireError::NonFinite("close")),
        "close is not finite"
    );
}

#[test]
fn order_errors_are_distinct_from_each_other() {
    assert_eq!(message(&OrderError::Instrument), "order has no instrument");
    assert_eq!(
        message(&OrderError::Quantity),
        "quantity is not finite and positive"
    );
    assert_eq!(
        message(&OrderError::Price),
        "price is not finite and positive"
    );
}

#[test]
fn bracket_errors_are_distinct_from_each_other() {
    for (error, expected) in [
        (BracketError::Empty, "bracket has no protective leg"),
        (
            BracketError::Quantity,
            "quantity is not finite and positive",
        ),
        (BracketError::Price, "price is not finite and positive"),
        (BracketError::OcaGroupEmpty, "bracket has no ocaGroup"),
        (
            BracketError::Instrument,
            "contract does not name the instrument",
        ),
    ] {
        assert_eq!(message(&error), expected);
    }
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
fn an_unknown_order_names_its_id() {
    assert_eq!(
        message(&IntentError::UnknownOrder(OrderId::new(42))),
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
        "no contract spec for ES"
    );
    assert_eq!(
        message(&RiskError::Unmarkable(Instrument::new("MSFT"))),
        "no usable mark for MSFT"
    );
}
