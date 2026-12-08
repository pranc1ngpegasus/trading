// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use trading_core::{
    AccountSnapshot, ContractSpec, Instrument, SnapshotError, Specs, TargetWeights,
};

fn name(symbol: &str) -> Instrument {
    Instrument::new(symbol)
}

fn equity(symbols: &[&str]) -> Specs {
    Specs::new(
        symbols
            .iter()
            .map(|symbol| (name(symbol), ContractSpec::equity())),
    )
}

fn snapshot(
    nav: f64,
    cash: f64,
    positions: &[(&str, f64)],
    prices: &[(&str, f64)],
) -> Result<AccountSnapshot, SnapshotError> {
    AccountSnapshot::new(
        nav,
        cash,
        positions
            .iter()
            .map(|(symbol, quantity)| (name(symbol), *quantity)),
        prices.iter().map(|(symbol, price)| (name(symbol), *price)),
    )
}

#[test]
fn marked_nav_is_cash_plus_the_signed_marked_book() {
    let book = snapshot(
        30_000.0,
        25_000.0,
        &[("AAPL", 100.0), ("MSFT", -40.0)],
        &[("AAPL", 150.0), ("MSFT", 250.0)],
    )
    .expect("snapshot validates");

    // 100 * 150 - 40 * 250 + 25_000 = 15_000 - 10_000 + 25_000.
    assert!((book.marked_nav(&equity(&["AAPL", "MSFT"])) - 30_000.0).abs() < 1e-9);
}

#[test]
fn marked_nav_weighs_a_contract_at_the_unit_notional_sizing_bought_it_with() {
    let account =
        snapshot(1_000.0, 800.0, &[("ES", 1.0)], &[("ES", 100.0)]).expect("snapshot validates");
    let specs = Specs::new([(
        name("ES"),
        ContractSpec {
            multiplier: 2.0,
            ..ContractSpec::equity()
        },
    )]);

    // One contract cost 200 and is worth 200, not the 100 `quantity * price`
    // would report.
    assert!((account.marked_nav(&specs) - 1_000.0).abs() < 1e-9);
    assert!((account.gross_exposure(&specs) - 200.0).abs() < 1e-9);
}

#[test]
fn marked_nav_counts_an_unmarked_position_as_zero() {
    let account = snapshot(
        100_000.0,
        5_000.0,
        &[("AAPL", 100.0), ("MSFT", 40.0)],
        &[("AAPL", 100.0)],
    )
    .expect("snapshot validates");

    // MSFT has no mark, so its 40 shares add nothing rather than failing the
    // total. This is what lets the loop reconcile against a stale feed.
    assert!((account.marked_nav(&equity(&["AAPL", "MSFT"])) - 15_000.0).abs() < 1e-9);
}

#[test]
fn marked_nav_counts_a_name_with_no_spec_as_zero() {
    let account = snapshot(
        100_000.0,
        5_000.0,
        &[("AAPL", 100.0), ("MSFT", 40.0)],
        &[("AAPL", 100.0), ("MSFT", 250.0)],
    )
    .expect("snapshot validates");

    // A name the caller has no spec for cannot be valued, so it contributes
    // nothing, as an unmarked one does.
    assert!((account.marked_nav(&equity(&["AAPL"])) - 15_000.0).abs() < 1e-9);
}

#[test]
fn marked_nav_counts_a_zero_multiplier_spec_as_zero() {
    let account =
        snapshot(100.0, 5.0, &[("AAA", 10.0)], &[("AAA", 100.0)]).expect("snapshot validates");
    let specs = Specs::new([(
        name("AAA"),
        ContractSpec {
            multiplier: 0.0,
            ..ContractSpec::equity()
        },
    )]);

    // A zero multiplier is no unit, not a zero price, so the holding cannot be
    // valued and contributes nothing.
    assert!((account.marked_nav(&specs) - 5.0).abs() < 1e-9);
}

#[test]
fn gross_exposure_sums_absolute_notional_and_skips_unmarked_names() {
    let account = snapshot(
        100_000.0,
        0.0,
        &[("AAPL", 100.0), ("MSFT", -40.0), ("NVDA", 10.0)],
        &[("AAPL", 100.0), ("MSFT", 250.0)],
    )
    .expect("snapshot validates");

    // The short counts by magnitude, and NVDA has no mark.
    assert!((account.gross_exposure(&equity(&["AAPL", "MSFT", "NVDA"])) - 20_000.0).abs() < 1e-9);
}

#[test]
fn turnover_counts_both_a_buy_and_a_sell_of_the_same_size() {
    let target =
        TargetWeights::new([(name("AAPL"), 0.5), (name("MSFT"), -0.2)]).expect("weights validate");
    let realized = TargetWeights::new([
        (name("AAPL"), 0.2),
        (name("MSFT"), 0.1),
        (name("NVDA"), 0.05),
    ])
    .expect("weights validate");

    // 0.3 up, 0.3 down, 0.05 out: every sign counts by magnitude, so a `-` that
    // became `+` would undercount one side.
    assert!((target.turnover_to(&realized) - 0.65).abs() < 1e-12);

    let max_move = target.max_abs_difference(&realized);
    assert!((max_move - 0.3).abs() < 1e-12);
}

#[test]
fn an_instrument_reports_the_symbol_it_was_built_from() {
    let instrument = name("AAPL");
    assert_eq!(instrument.as_str(), "AAPL");
    assert_eq!(instrument.to_string(), "AAPL");
}

#[test]
fn a_missing_name_reads_as_flat_and_unpriced() {
    let account = snapshot(100_000.0, 0.0, &[], &[]).expect("snapshot validates");

    assert_eq!(account.position(&name("AAPL")), 0.0);
    assert_eq!(account.price(&name("AAPL")), None);
}

#[test]
fn the_snapshot_boundary_rejects_what_the_rest_of_the_crate_would_have_to_guard() {
    assert!(matches!(
        snapshot(0.0, 0.0, &[], &[]),
        Err(SnapshotError::Nav(0.0))
    ));
    assert!(matches!(
        snapshot(f64::NAN, 0.0, &[], &[]),
        Err(SnapshotError::Nav(_))
    ));
    assert!(matches!(
        snapshot(100.0, f64::INFINITY, &[], &[]),
        Err(SnapshotError::Cash(_))
    ));
    assert!(matches!(
        snapshot(100.0, 0.0, &[("AAPL", f64::NAN)], &[]),
        Err(SnapshotError::Position { .. })
    ));
    assert!(matches!(
        snapshot(100.0, 0.0, &[], &[("AAPL", 0.0)]),
        Err(SnapshotError::Price { .. })
    ));
    assert!(matches!(
        snapshot(100.0, 0.0, &[], &[("AAPL", -1.0)]),
        Err(SnapshotError::Price { .. })
    ));
}

#[test]
fn a_spec_rounds_toward_zero_onto_its_step() {
    let fractional = ContractSpec {
        multiplier: 1.0,
        quantity_step: 0.01,
        min_quantity: 0.0,
        margin_per_contract: None,
    };

    assert!((fractional.round_quantity(1.239) - 1.23).abs() < 1e-12);
    assert!((fractional.round_quantity(-1.239) + 1.23).abs() < 1e-12);
    // 0.1 is not representable, so this is the case the epsilon exists for.
    let whole = ContractSpec::equity();
    assert!((whole.round_quantity(3.0) - 3.0).abs() < f64::EPSILON);
    assert!((fractional.round_quantity(0.3) - 0.3).abs() < 1e-12);
}

#[test]
fn a_quantity_below_the_minimum_rounds_to_zero() {
    let futures = ContractSpec {
        multiplier: 50.0,
        quantity_step: 1.0,
        min_quantity: 1.0,
        margin_per_contract: None,
    };

    assert_eq!(futures.round_quantity(0.99), 0.0);
    assert!((futures.round_quantity(1.0) - 1.0).abs() < f64::EPSILON);
    // The floor keeps the sign, so a short of less than one contract is none.
    assert_eq!(futures.round_quantity(-0.99), 0.0);
}

#[test]
fn a_non_finite_quantity_or_step_rounds_to_zero_instead_of_panicking() {
    let mut spec = ContractSpec::equity();
    assert_eq!(spec.round_quantity(f64::NAN), 0.0);
    assert_eq!(spec.round_quantity(f64::INFINITY), 0.0);

    spec.quantity_step = 0.0;
    assert_eq!(spec.round_quantity(10.0), 0.0);
    spec.quantity_step = f64::NAN;
    assert_eq!(spec.round_quantity(10.0), 0.0);
}

#[test]
fn a_unit_notional_scales_by_the_multiplier_and_refuses_a_bad_price() {
    let equity = ContractSpec::equity();
    assert_eq!(equity.unit_notional(100.0), Some(100.0));
    assert_eq!(equity.unit_notional(0.0), None);
    assert_eq!(equity.unit_notional(-1.0), None);
    assert_eq!(equity.unit_notional(f64::NAN), None);

    let futures = ContractSpec {
        multiplier: 50.0,
        ..ContractSpec::equity()
    };
    assert_eq!(futures.unit_notional(5_000.0), Some(250_000.0));
}

#[test]
fn a_position_value_is_the_quantity_times_the_unit_notional() {
    let futures = ContractSpec {
        multiplier: 50.0,
        ..ContractSpec::equity()
    };
    assert_eq!(futures.position_value(2.0, 5_000.0), Some(500_000.0));
    assert_eq!(futures.position_value(-2.0, 5_000.0), Some(-500_000.0));
    assert_eq!(futures.position_value(0.0, 5_000.0), Some(0.0));
    assert_eq!(futures.position_value(2.0, 0.0), None);
    assert_eq!(futures.position_value(2.0, f64::NAN), None);
}

#[test]
fn a_negative_multiplier_cannot_flip_the_side_of_every_order() {
    let bad = ContractSpec {
        multiplier: -50.0,
        ..ContractSpec::equity()
    };
    assert_eq!(bad.unit_notional(5_000.0), Some(250_000.0));
}

#[test]
fn a_zero_multiplier_is_no_unit_rather_than_a_zero_one() {
    let bad = ContractSpec {
        multiplier: 0.0,
        ..ContractSpec::equity()
    };
    assert_eq!(bad.unit_notional(100.0), None);
    assert_eq!(bad.position_value(10.0, 100.0), None);
}

#[test]
fn a_non_finite_multiplier_marks_nothing() {
    let bad = ContractSpec {
        multiplier: f64::NAN,
        ..ContractSpec::equity()
    };
    assert_eq!(bad.unit_notional(100.0), None);
}

#[test]
fn specs_look_up_by_symbol_and_report_what_an_insert_replaced() {
    let mut specs = Specs::default();
    assert!(specs.get(&name("AAPL")).is_none());

    assert!(specs.insert(name("AAPL"), ContractSpec::equity()).is_none());
    assert!(specs.get(&name("AAPL")).is_some());

    let replacement = ContractSpec {
        multiplier: 2.0,
        ..ContractSpec::equity()
    };
    let replaced = specs
        .insert(name("AAPL"), replacement)
        .expect("was present");
    assert_eq!(replaced, ContractSpec::equity());
    assert_eq!(specs.get(&name("AAPL")), Some(&replacement));
}
