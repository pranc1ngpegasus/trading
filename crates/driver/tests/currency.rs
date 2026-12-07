// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use driver::{CurrencyError, FigureKind, Figures, same_currency};

const fn figures<'a>(
    marks: &'a [&'a str],
    bars: &'a [&'a str],
    cash: &'a [&'a str],
) -> Figures<'a> {
    Figures { marks, bars, cash }
}

#[test]
fn jpy_against_jpy_passes() {
    let marks = ["JPY", "JPY"];
    let bars = ["JPY"];
    let cash = ["JPY"];
    assert_eq!(same_currency("JPY", figures(&marks, &bars, &cash)), Ok(()));
}

#[test]
fn an_account_currency_with_no_figures_passes() {
    assert_eq!(same_currency("JPY", figures(&[], &[], &[])), Ok(()));
}

#[test]
fn jpy_against_usd_fails() {
    let jpy = ["JPY"];
    let usd = ["USD"];
    assert_eq!(
        same_currency("JPY", figures(&usd, &jpy, &jpy)),
        Err(CurrencyError::Mismatch {
            kind: FigureKind::Mark,
            account: "JPY",
            code: "USD",
        })
    );
    assert_eq!(
        same_currency("JPY", figures(&jpy, &usd, &jpy)),
        Err(CurrencyError::Mismatch {
            kind: FigureKind::Bar,
            account: "JPY",
            code: "USD",
        })
    );
    assert_eq!(
        same_currency("JPY", figures(&jpy, &jpy, &usd)),
        Err(CurrencyError::Mismatch {
            kind: FigureKind::Cash,
            account: "JPY",
            code: "USD",
        })
    );
}

#[test]
fn an_empty_code_fails() {
    let jpy = ["JPY"];
    let empty = [""];
    assert_eq!(
        same_currency("", figures(&[], &[], &[])),
        Err(CurrencyError::EmptyAccount)
    );
    assert_eq!(
        same_currency("", figures(&jpy, &jpy, &jpy)),
        Err(CurrencyError::EmptyAccount)
    );
    assert_eq!(
        same_currency("JPY", figures(&empty, &jpy, &jpy)),
        Err(CurrencyError::Empty(FigureKind::Mark))
    );
    assert_eq!(
        same_currency("JPY", figures(&jpy, &empty, &jpy)),
        Err(CurrencyError::Empty(FigureKind::Bar))
    );
    assert_eq!(
        same_currency("JPY", figures(&jpy, &jpy, &empty)),
        Err(CurrencyError::Empty(FigureKind::Cash))
    );
}

#[test]
fn comparison_is_exact() {
    let lower = ["jpy"];
    let spaced = ["JPY "];
    let alias = ["YEN"];
    assert_eq!(
        same_currency("JPY", figures(&lower, &[], &[])),
        Err(CurrencyError::Mismatch {
            kind: FigureKind::Mark,
            account: "JPY",
            code: "jpy",
        })
    );
    assert_eq!(
        same_currency("JPY", figures(&spaced, &[], &[])),
        Err(CurrencyError::Mismatch {
            kind: FigureKind::Mark,
            account: "JPY",
            code: "JPY ",
        })
    );
    assert_eq!(
        same_currency("JPY", figures(&alias, &[], &[])),
        Err(CurrencyError::Mismatch {
            kind: FigureKind::Mark,
            account: "JPY",
            code: "YEN",
        })
    );
}
