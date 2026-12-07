// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The wire-error messages an operator reads out of a log, one test per arm.
//! These types live in the adapter, so their tests do too.

use ibkr_adapter::{AccountError, BracketError, OrderError, WireError};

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
fn account_errors_name_the_currencies() {
    assert_eq!(
        message(&AccountError::MissingCurrency {
            tag: "NetLiquidation".to_owned(),
        }),
        "NetLiquidation has no currency"
    );
    assert_eq!(
        message(&AccountError::MixedCurrency {
            kept: "USD".to_owned(),
            other: "JPY".to_owned(),
        }),
        "account value in JPY follows one in USD"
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
