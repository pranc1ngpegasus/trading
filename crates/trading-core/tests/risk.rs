// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use trading_core::sizing::Phase;
use trading_core::{
    AccountSnapshot, ContractSpec, Instrument, Pending, Planned, Rejection, RiskError, RiskLimits,
    Side, Specs,
    risk::{check, project},
};

fn name(symbol: &str) -> Instrument {
    Instrument::new(symbol)
}

fn specs() -> Specs {
    Specs::new([(name("AAPL"), ContractSpec::equity())])
}

fn futures_specs() -> Specs {
    Specs::new([(
        name("ES"),
        ContractSpec {
            multiplier: 50.0,
            quantity_step: 1.0,
            min_quantity: 1.0,
            margin_per_contract: Some(15_840.0),
        },
    )])
}

fn account(nav: f64, positions: &[(&str, f64)], prices: &[(&str, f64)]) -> AccountSnapshot {
    AccountSnapshot::new(
        nav,
        0.0,
        positions
            .iter()
            .map(|(symbol, quantity)| (name(symbol), *quantity)),
        prices.iter().map(|(symbol, price)| (name(symbol), *price)),
    )
    .expect("snapshot validates")
}

fn order(symbol: &str, side: Side, quantity: f64) -> Planned {
    Planned {
        instrument: name(symbol),
        side,
        quantity,
        phase: Phase::Rebalance,
    }
}

const fn limits() -> RiskLimits {
    RiskLimits {
        max_margin_utilization: None,
        max_gross_leverage: None,
        allow_short: true,
        reserve_pending: false,
    }
}

#[test]
fn an_empty_limit_set_approves_any_finite_order() {
    let book = account(1_000_000.0, &[], &[("AAPL", 100.0)]);
    let verdict = check(
        &limits(),
        &order("AAPL", Side::Buy, 100.0),
        &book,
        &specs(),
        &[],
    )
    .expect("book projects");
    assert_eq!(verdict, Ok(()));
}

#[test]
fn a_non_positive_quantity_is_refused() {
    let book = account(1_000_000.0, &[], &[("AAPL", 100.0)]);
    for quantity in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        let verdict = check(
            &limits(),
            &order("AAPL", Side::Buy, quantity),
            &book,
            &specs(),
            &[],
        )
        .expect("book projects");
        assert_eq!(verdict, Err(Rejection::Quantity), "quantity {quantity}");
    }
}

#[test]
fn a_nav_exactly_at_the_tolerance_is_not_a_dust_nav() {
    // `nav > TOLERANCE` is the branch that divides. A NAV of exactly 1e-12 is
    // not greater, so it takes the near-zero branch and reports unbounded
    // leverage for a holding rather than a finite, enormous ratio.
    use std::collections::BTreeMap;

    let book = account(1e-12, &[("AAPL", 1.0)], &[("AAPL", 100.0)]);
    let positions = BTreeMap::from([(name("AAPL"), 1.0)]);
    let projection = project(&book, &specs(), &positions).expect("marked book projects");

    assert_eq!(projection.gross_leverage, f64::INFINITY);
}

#[test]
fn a_dust_position_in_a_dust_nav_book_projects_a_finite_ratio() {
    // NAV just above the tolerance takes the ordinary divide; the ratio is
    // large but finite, which is the difference from the near-zero branch.
    use std::collections::BTreeMap;

    let book = account(2e-12, &[("AAPL", 1.0)], &[("AAPL", 100.0)]);
    let positions = BTreeMap::from([(name("AAPL"), 1.0)]);
    let projection = project(&book, &specs(), &positions).expect("marked book projects");

    assert!(projection.gross_leverage.is_finite());
    assert!((projection.gross_leverage - 50_000_000_000_000.0).abs() < 1.0);
}

#[test]
fn a_short_of_exactly_the_tolerance_is_still_flat() {
    // The boundary is a projected position of exactly `-1e-12`. A held 1e-12
    // with a full-size sell projects to it, and `<` treats that as flat while
    // `<=` would refuse it as a short. A dust position like this is what a
    // broker reports after a rounding residue.
    let book = account(1_000_000.0, &[("AAPL", 1e-12)], &[("AAPL", 100.0)]);
    let mut strict = limits();
    strict.allow_short = false;
    let sell = order("AAPL", Side::Sell, 2e-12);

    assert_eq!(
        check(&strict, &sell, &book, &specs(), &[]).expect("book projects"),
        Ok(())
    );
}

#[test]
fn the_short_tolerance_is_a_hair_above_flat() {
    let book = account(1_000_000.0, &[("AAPL", 100.0)], &[("AAPL", 100.0)]);
    let mut strict = limits();
    strict.allow_short = false;

    // Selling the whole position lands exactly flat and stays legal.
    assert_eq!(
        check(
            &strict,
            &order("AAPL", Side::Sell, 100.0),
            &book,
            &specs(),
            &[]
        )
        .expect("book projects"),
        Ok(())
    );
    // One share past it is a short and is refused.
    assert_eq!(
        check(
            &strict,
            &order("AAPL", Side::Sell, 101.0),
            &book,
            &specs(),
            &[]
        )
        .expect("book projects"),
        Err(Rejection::Short(name("AAPL")))
    );
}

#[test]
fn margin_utilization_is_inclusive_at_the_limit_and_strict_past_it() {
    let book = account(1_000_000.0, &[], &[("AAPL", 100.0)]);
    let mut capped = limits();
    capped.max_margin_utilization = Some(0.5);

    // Exactly 50% of NAV in margin is allowed; the reference's `>` is not `>=`.
    assert_eq!(
        check(
            &capped,
            &order("AAPL", Side::Buy, 5000.0),
            &book,
            &specs(),
            &[]
        )
        .expect("book projects"),
        Ok(())
    );
    assert!(matches!(
        check(
            &capped,
            &order("AAPL", Side::Buy, 5001.0),
            &book,
            &specs(),
            &[]
        )
        .expect("book projects"),
        Err(Rejection::Margin { .. })
    ));
}

#[test]
fn gross_leverage_is_inclusive_at_the_limit_and_strict_past_it() {
    let book = account(1_000_000.0, &[], &[("AAPL", 100.0)]);
    let mut capped = limits();
    capped.max_gross_leverage = Some(1.0);

    assert_eq!(
        check(
            &capped,
            &order("AAPL", Side::Buy, 10_000.0),
            &book,
            &specs(),
            &[]
        )
        .expect("book projects"),
        Ok(())
    );
    assert!(matches!(
        check(
            &capped,
            &order("AAPL", Side::Buy, 10_001.0),
            &book,
            &specs(),
            &[]
        )
        .expect("book projects"),
        Err(Rejection::Leverage { .. })
    ));
}

#[test]
fn a_near_zero_nav_projects_an_unbounded_leverage_rather_than_a_ratio() {
    use std::collections::BTreeMap;

    // A dust NAV is the only way into the near-zero branch, since the snapshot
    // boundary already refuses a non-positive one. With nothing held the ratio
    // is zero, and with anything held it is unbounded.
    let empty = account(1e-300, &[], &[]);
    let flat = project(&empty, &specs(), &BTreeMap::new()).expect("empty book projects");
    assert_eq!(flat.gross_leverage, 0.0);

    let held = account(1e-300, &[("AAPL", 1.0)], &[("AAPL", 100.0)]);
    let positions = BTreeMap::from([(name("AAPL"), 1.0)]);
    let unbounded = project(&held, &specs(), &positions).expect("marked book projects");
    assert_eq!(unbounded.gross_leverage, f64::INFINITY);
}

#[test]
fn a_negative_pending_delta_offsets_a_buy_before_the_limit_is_checked() {
    let book = account(1_000_000.0, &[("AAPL", 6000.0)], &[("AAPL", 100.0)]);
    let mut capped = limits();
    capped.max_margin_utilization = Some(0.5);
    capped.reserve_pending = true;
    // A working sell of 3000 shares plus a new buy of 1000 leaves 4000 held, so
    // the projected margin is under the cap: 400_000 on a 500_000 limit.
    let pending = [Pending {
        instrument: name("AAPL"),
        delta: -3000.0,
    }];

    assert_eq!(
        check(
            &capped,
            &order("AAPL", Side::Buy, 1000.0),
            &book,
            &specs(),
            &pending
        )
        .expect("book projects"),
        Ok(())
    );
}

#[test]
fn a_short_is_refused_only_when_shorts_are_disallowed() {
    let book = account(1_000_000.0, &[("AAPL", 100.0)], &[("AAPL", 100.0)]);
    let sell = order("AAPL", Side::Sell, 500.0);

    let mut strict = limits();
    strict.allow_short = false;
    assert_eq!(
        check(&strict, &sell, &book, &specs(), &[]).expect("book projects"),
        Err(Rejection::Short(name("AAPL")))
    );

    assert_eq!(
        check(&limits(), &sell, &book, &specs(), &[]).expect("book projects"),
        Ok(())
    );
}

#[test]
fn margin_utilization_refuses_an_opening_trade() {
    let book = account(1_000_000.0, &[], &[("AAPL", 100.0)]);
    let mut capped = limits();
    capped.max_margin_utilization = Some(0.5);

    // 9000 shares at 100 is 90% of NAV in margin under a cash-equity spec.
    let verdict = check(
        &capped,
        &order("AAPL", Side::Buy, 9000.0),
        &book,
        &specs(),
        &[],
    )
    .expect("book projects");

    match verdict {
        Err(Rejection::Margin { projected, limit }) => {
            assert!((projected - 900_000.0).abs() < 1.0);
            assert!((limit - 500_000.0).abs() < 1.0);
        }
        other => panic!("expected a margin rejection, got {other:?}"),
    }
}

#[test]
fn a_risk_reducing_trade_is_allowed_even_outside_the_limit() {
    // 90% invested against a 50% cap: the book is already over, and the only
    // way back inside is to let it sell.
    let book = account(1_000_000.0, &[("AAPL", 9000.0)], &[("AAPL", 100.0)]);
    let mut capped = limits();
    capped.max_margin_utilization = Some(0.5);

    let verdict = check(
        &capped,
        &order("AAPL", Side::Sell, 4000.0),
        &book,
        &specs(),
        &[],
    )
    .expect("book projects");
    assert_eq!(verdict, Ok(()));
}

#[test]
fn gross_leverage_refuses_an_opening_trade() {
    let book = account(1_000_000.0, &[], &[("AAPL", 100.0)]);
    let mut capped = limits();
    capped.max_gross_leverage = Some(1.0);

    // 15_000 shares is 1.5x NAV gross.
    let verdict = check(
        &capped,
        &order("AAPL", Side::Buy, 15_000.0),
        &book,
        &specs(),
        &[],
    )
    .expect("book projects");

    match verdict {
        Err(Rejection::Leverage { projected, limit }) => {
            assert!((projected - 1.5).abs() < 1e-9);
            assert!((limit - 1.0).abs() < f64::EPSILON);
        }
        other => panic!("expected a leverage rejection, got {other:?}"),
    }
}

#[test]
fn futures_use_per_contract_margin_rather_than_full_notional() {
    let book = account(1_000_000.0, &[], &[("ES", 5000.0)]);
    let mut capped = limits();
    capped.max_margin_utilization = Some(0.05);

    // 3 contracts is 47_520 of margin, 4.7% of NAV, under the 5% cap. Full
    // notional would be 750_000 and would be refused.
    let verdict = check(
        &capped,
        &order("ES", Side::Buy, 3.0),
        &book,
        &futures_specs(),
        &[],
    )
    .expect("book projects");
    assert_eq!(verdict, Ok(()));
}

#[test]
fn a_held_name_with_no_mark_fails_the_projection_instead_of_disabling_limits() {
    let book = account(1_000_000.0, &[("AAPL", 100.0)], &[]);
    let mut capped = limits();
    capped.max_margin_utilization = Some(0.01);

    let error = check(
        &capped,
        &order("AAPL", Side::Buy, 10.0),
        &book,
        &specs(),
        &[],
    )
    .expect_err("an unmarked holding cannot be projected");

    assert_eq!(error, RiskError::Unmarkable(name("AAPL")));
}

#[test]
fn a_held_name_with_no_spec_fails_the_projection() {
    let book = account(1_000_000.0, &[("MSFT", 100.0)], &[("MSFT", 100.0)]);

    let error = check(
        &limits(),
        &order("AAPL", Side::Buy, 10.0),
        &book,
        &specs(),
        &[],
    )
    .expect_err("a held name needs a spec");

    assert_eq!(error, RiskError::MissingSpec(name("MSFT")));
}

#[test]
fn a_zero_multiplier_spec_fails_the_projection() {
    let book = account(1_000_000.0, &[("ES", 1.0)], &[("ES", 5_000.0)]);
    let specs = Specs::new([(
        name("ES"),
        ContractSpec {
            multiplier: 0.0,
            ..ContractSpec::equity()
        },
    )]);

    let error = check(
        &limits(),
        &order("AAPL", Side::Buy, 10.0),
        &book,
        &specs,
        &[],
    )
    .expect_err("a zero multiplier has no notional to project");

    assert_eq!(error, RiskError::MissingSpec(name("ES")));
}

#[test]
fn reserving_pending_orders_counts_them_against_the_limit() {
    let book = account(1_000_000.0, &[], &[("AAPL", 100.0)]);
    let mut capped = limits();
    capped.max_margin_utilization = Some(0.5);
    capped.reserve_pending = true;
    let pending = [Pending {
        instrument: name("AAPL"),
        delta: 8000.0,
    }];

    // 8000 working + 2000 more would be 100% of NAV against a 50% cap.
    let verdict = check(
        &capped,
        &order("AAPL", Side::Buy, 2000.0),
        &book,
        &specs(),
        &pending,
    )
    .expect("book projects");
    assert!(matches!(verdict, Err(Rejection::Margin { .. })));
}

#[test]
fn an_unreserved_pending_order_leaves_the_limit_alone() {
    let book = account(1_000_000.0, &[], &[("AAPL", 100.0)]);
    let mut capped = limits();
    capped.max_margin_utilization = Some(0.5);
    let pending = [Pending {
        instrument: name("AAPL"),
        delta: 8000.0,
    }];

    let verdict = check(
        &capped,
        &order("AAPL", Side::Buy, 2000.0),
        &book,
        &specs(),
        &pending,
    )
    .expect("book projects");
    assert_eq!(verdict, Ok(()));
}

mod properties {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn an_approved_opening_trade_never_pushes_margin_past_the_limit(
            quantity in 1.0..50_000.0_f64,
            utilization in 0.01..1.0_f64,
        ) {
            let book = account(1_000_000.0, &[], &[("AAPL", 100.0)]);
            let mut capped = limits();
            capped.max_margin_utilization = Some(utilization);

            let verdict = check(
                &capped,
                &order("AAPL", Side::Buy, quantity),
                &book,
                &specs(),
                &[],
            )
            .expect("book projects");

            if verdict.is_ok() {
                let projected = quantity * 100.0;
                prop_assert!(projected <= 1_000_000.0f64.mul_add(utilization, 1e-9));
            }
        }

        #[test]
        fn leverage_and_margin_never_approve_a_larger_book_than_the_previous_one(
            held in 0.0..20_000.0_f64,
            delta in -20_000.0..20_000.0_f64,
        ) {
            let book = account(1_000_000.0, &[("AAPL", held)], &[("AAPL", 100.0)]);
            let mut capped = limits();
            capped.max_gross_leverage = Some(1.0);
            let side = if delta >= 0.0 { Side::Buy } else { Side::Sell };

            let verdict = check(
                &capped,
                &order("AAPL", side, delta.abs()),
                &book,
                &specs(),
                &[],
            )
            .expect("book projects");

            if verdict.is_ok() {
                let projected = (held + delta).abs() * 100.0 / 1_000_000.0;
                let current = held.abs() * 100.0 / 1_000_000.0;
                prop_assert!(projected <= 1.0 + 1e-9 || projected < current);
            }
        }
    }
}
