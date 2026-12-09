// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use trading_core::sizing::Phase;
use trading_core::{
    AccountSnapshot, ContractSpec, Instrument, PlanError, PlanRequest, Planned, Side, Specs,
    TargetWeights, plan,
};

fn name(symbol: &str) -> Instrument {
    Instrument::new(symbol)
}

fn specs(names: &[&str]) -> Specs {
    Specs::new(
        names
            .iter()
            .map(|symbol| (name(symbol), ContractSpec::equity())),
    )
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

fn weights(entries: &[(&str, f64)]) -> TargetWeights {
    TargetWeights::new(
        entries
            .iter()
            .map(|(symbol, weight)| (name(symbol), *weight)),
    )
    .expect("weights validate")
}

fn plan_for(
    weights: &TargetWeights,
    account: &AccountSnapshot,
    specs: &Specs,
    min_trade_weight: f64,
) -> Vec<Planned> {
    plan(&PlanRequest {
        weights,
        account,
        specs,
        min_trade_weight,
    })
    .expect("plan builds")
}

#[test]
fn a_ten_percent_weight_on_a_million_dollars_is_a_thousand_shares() {
    let target = weights(&[("AAPL", 0.10)]);
    let book = account(1_000_000.0, &[], &[("AAPL", 100.0)]);
    let orders = plan_for(&target, &book, &specs(&["AAPL"]), 0.0);

    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].side, Side::Buy);
    assert!((orders[0].quantity - 1000.0).abs() < f64::EPSILON);
}

#[test]
fn a_target_below_one_share_rounds_down_and_never_up() {
    let target = weights(&[("AAPL", 0.10)]);
    let book = account(999_999.0, &[], &[("AAPL", 100.0)]);
    let orders = plan_for(&target, &book, &specs(&["AAPL"]), 0.0);

    // 999.999 shares of target; truncation toward zero is what keeps the trade
    // inside the target instead of one share past it.
    assert_eq!(orders.len(), 1);
    assert!((orders[0].quantity - 999.0).abs() < f64::EPSILON);
}

#[test]
fn the_minimum_trade_weight_blocks_a_trade_below_it_and_allows_it_at_zero() {
    let target = weights(&[("AAPL", 0.10)]);
    let book = account(1_000_000.0, &[("AAPL", 999.0)], &[("AAPL", 100.0)]);

    assert!(
        plan_for(&target, &book, &specs(&["AAPL"]), 1e-3).is_empty(),
        "a one-share trade is below the 0.001 floor on a million-dollar book"
    );
    assert_eq!(plan_for(&target, &book, &specs(&["AAPL"]), 0.0).len(), 1);
}

#[test]
fn a_held_long_with_a_negative_target_splits_into_close_then_open() {
    // The product `current * target` is negative, so this is the sign-flip arm
    // and not the ordinary delta arm.
    let target = weights(&[("AAPL", -0.10)]);
    let book = account(1_000_000.0, &[("AAPL", 500.0)], &[("AAPL", 100.0)]);
    let orders = plan_for(&target, &book, &specs(&["AAPL"]), 0.0);

    assert_eq!(
        orders.len(),
        2,
        "a flip is two orders, not a combined delta"
    );
}

#[test]
fn a_held_long_with_a_positive_target_takes_the_single_delta_arm() {
    let target = weights(&[("AAPL", 0.20)]);
    let book = account(1_000_000.0, &[("AAPL", 500.0)], &[("AAPL", 100.0)]);
    let orders = plan_for(&target, &book, &specs(&["AAPL"]), 0.0);

    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].side, Side::Buy);
    assert!((orders[0].quantity - 1500.0).abs() < f64::EPSILON);
}

#[test]
fn a_name_targeted_at_exactly_zero_is_still_planned_against_the_book() {
    let target = weights(&[("AAPL", 0.0)]);
    let book = account(1_000_000.0, &[("AAPL", 100.0)], &[("AAPL", 100.0)]);

    // A zero target with a held position must still produce the sell, so the
    // "both zero" skip cannot be an `>=` on the weight alone.
    let orders = plan_for(&target, &book, &specs(&["AAPL"]), 0.0);
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].side, Side::Sell);
}

#[test]
fn the_minimum_trade_weight_compares_against_the_notional_delta() {
    let target = weights(&[("AAPL", 0.10)]);
    // A one-share delta on a million-dollar book is 1e-4 of NAV.
    let book = account(1_000_000.0, &[("AAPL", 999.0)], &[("AAPL", 100.0)]);

    // Exactly at the floor: the plan keeps it, because the comparison is `<`.
    assert_eq!(plan_for(&target, &book, &specs(&["AAPL"]), 1e-4).len(), 1);
    // Just past it in the other direction: dropped.
    assert!(
        plan_for(&target, &book, &specs(&["AAPL"]), 2e-4).is_empty(),
        "a one-share trade is below the 0.0002 floor on a million-dollar book"
    );
}

#[test]
fn a_reduction_keeps_its_place_ahead_of_a_lower_symbol_increase() {
    // AAA grows and BBB shrinks, so reductions-first reorders them relative to
    // symbol order. Any test where the reducing name happens to sort first
    // passes even if nothing is ever classified as a reduction.
    let target = weights(&[("AAA", 0.30), ("BBB", 0.10)]);
    let book = account(
        1_000_000.0,
        &[("AAA", 1000.0), ("BBB", 3000.0)],
        &[("AAA", 100.0), ("BBB", 100.0)],
    );
    let orders = plan_for(&target, &book, &specs(&["AAA", "BBB"]), 0.0);

    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].instrument, name("BBB"), "the sale funds the buy");
    assert_eq!(orders[0].side, Side::Sell);
    assert_eq!(orders[1].instrument, name("AAA"));
    assert_eq!(orders[1].side, Side::Buy);
}

#[test]
fn a_target_of_the_same_size_as_the_holding_is_not_a_reduction() {
    // The two magnitudes are equal here, so the delta is zero and no order is
    // emitted. This is the boundary of the reduction test: `<` keeps an equal
    // target out of reductions, and a `<=` would need an order that does not
    // exist to classify.
    let target = weights(&[("AAPL", 0.10)]);
    let book = account(1_000_000.0, &[("AAPL", 1000.0)], &[("AAPL", 100.0)]);

    assert!(
        plan_for(&target, &book, &specs(&["AAPL"]), 0.0).is_empty(),
        "a holding already at target needs no order"
    );

    // An equal magnitude with the opposite sign is a flip, which the sign test
    // routes to the close-then-open arm before the comparison. Both shapes of an
    // equal magnitude stop short of the reduction branch.
    let opposite = weights(&[("AAPL", 0.10)]);
    let short_book = account(1_000_000.0, &[("AAPL", -1000.0)], &[("AAPL", 100.0)]);
    let flip = plan_for(&opposite, &short_book, &specs(&["AAPL"]), 0.0);
    assert_eq!(flip.len(), 2, "a flip is a close and an open");
    assert_eq!(flip[0].phase, Phase::Close);
    assert_eq!(flip[1].phase, Phase::Open);
}

#[test]
fn two_short_positions_order_their_delta_by_magnitude_not_by_sign() {
    // Held -3000 and target -1000, so the delta is +2000, a buy, yet it cuts
    // the position. It has to land in reductions so the sale-then-buy ordering
    // still holds for a short book.
    let target = weights(&[("AAA", -0.10), ("BBB", -0.20)]);
    let book = account(
        1_000_000.0,
        &[("AAA", -3000.0), ("BBB", -1000.0)],
        &[("AAA", 100.0), ("BBB", 100.0)],
    );
    let orders = plan_for(&target, &book, &specs(&["AAA", "BBB"]), 0.0);

    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].instrument, name("AAA"));
    assert_eq!(orders[0].side, Side::Buy);
    assert_eq!(orders[1].instrument, name("BBB"));
    assert_eq!(orders[1].side, Side::Sell);
}

#[test]
fn a_sign_flip_closes_before_it_opens() {
    let target = weights(&[("AAPL", -0.10)]);
    let book = account(1_000_000.0, &[("AAPL", 1000.0)], &[("AAPL", 100.0)]);
    let orders = plan_for(&target, &book, &specs(&["AAPL"]), 0.0);

    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].side, Side::Sell);
    assert_eq!(orders[1].side, Side::Sell);
    assert!((orders[0].quantity - 1000.0).abs() < f64::EPSILON);
    assert!((orders[1].quantity - 1000.0).abs() < f64::EPSILON);
}

#[test]
fn reductions_are_listed_before_increases() {
    let target = weights(&[("AAA", 0.20), ("BBB", 0.20)]);
    let book = account(
        1_000_000.0,
        &[("AAA", 3000.0), ("BBB", 1000.0)],
        &[("AAA", 100.0), ("BBB", 100.0)],
    );
    let orders = plan_for(&target, &book, &specs(&["AAA", "BBB"]), 0.0);

    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].instrument, name("AAA"));
    assert_eq!(orders[0].side, Side::Sell);
    assert_eq!(orders[1].instrument, name("BBB"));
    assert_eq!(orders[1].side, Side::Buy);
}

#[test]
fn a_name_with_no_mark_is_skipped_rather_than_traded_blind() {
    let target = weights(&[("AAPL", 0.10)]);
    let book = account(1_000_000.0, &[], &[]);

    assert!(
        plan_for(&target, &book, &specs(&["AAPL"]), 0.0).is_empty(),
        "an unmarkable name gets no order"
    );
}

#[test]
fn a_held_name_with_no_spec_is_unknown_to_the_strategy() {
    let target = weights(&[]);
    let book = account(1_000_000.0, &[("AAPL", 100.0)], &[("AAPL", 100.0)]);

    // A zero weight with a live position is a name the strategy dropped, not a
    // targeted name that lost its spec, so the two variants are distinct.
    let error = plan(&PlanRequest {
        weights: &target,
        account: &book,
        specs: &Specs::default(),
        min_trade_weight: 0.0,
    })
    .expect_err("no spec for a held name");

    assert_eq!(error, PlanError::UnknownInstrument(name("AAPL")));
}

#[test]
fn a_targeted_name_with_no_spec_is_a_missing_spec() {
    let target = weights(&[("AAPL", 0.5)]);
    let book = account(1_000_000.0, &[], &[("AAPL", 100.0)]);

    let error = plan(&PlanRequest {
        weights: &target,
        account: &book,
        specs: &Specs::default(),
        min_trade_weight: 0.0,
    })
    .expect_err("no spec for a targeted name");

    assert_eq!(error, PlanError::MissingSpec(name("AAPL")));
}

#[test]
fn a_zero_multiplier_spec_is_a_missing_spec_rather_than_a_silent_skip() {
    let target = weights(&[("AAPL", 0.5)]);
    let book = account(1_000_000.0, &[], &[("AAPL", 100.0)]);
    let specs = Specs::new([(
        name("AAPL"),
        ContractSpec {
            multiplier: 0.0,
            ..ContractSpec::equity()
        },
    )]);

    let error = plan(&PlanRequest {
        weights: &target,
        account: &book,
        specs: &specs,
        min_trade_weight: 0.0,
    })
    .expect_err("a zero multiplier cannot size an order");

    assert_eq!(error, PlanError::MissingSpec(name("AAPL")));
}

#[test]
fn a_zero_multiplier_fails_closed_even_with_no_mark() {
    // An absent mark is a feed gap and gets no order, but a corrupt spec is a
    // data fault, so it fails closed whether or not the name has a mark.
    let target = weights(&[("AAPL", 0.5)]);
    let book = account(1_000_000.0, &[], &[]);
    let specs = Specs::new([(
        name("AAPL"),
        ContractSpec {
            multiplier: 0.0,
            ..ContractSpec::equity()
        },
    )]);

    let error = plan(&PlanRequest {
        weights: &target,
        account: &book,
        specs: &specs,
        min_trade_weight: 0.0,
    })
    .expect_err("a corrupt spec fails closed without a mark too");

    assert_eq!(error, PlanError::MissingSpec(name("AAPL")));
}

#[test]
fn a_short_holding_with_a_zero_target_closes_in_one_order() {
    // `current * target` is `-0.0` here, which is not negative, so this is the
    // ordinary delta arm. Dividing instead of multiplying would make it `-inf`
    // and route it through the flip arm, which also emits a zero-size open.
    let target = weights(&[]);
    let book = account(1_000_000.0, &[("AAPL", -100.0)], &[("AAPL", 100.0)]);
    let orders = plan_for(&target, &book, &specs(&["AAPL"]), 0.0);

    assert_eq!(orders.len(), 1, "one close, no zero-size open");
    assert_eq!(orders[0].side, Side::Buy);
    assert!((orders[0].quantity - 100.0).abs() < f64::EPSILON);
}

#[test]
fn a_held_name_with_no_spec_fails_the_plan() {
    let target = weights(&[]);
    let book = account(1_000_000.0, &[("AAPL", 100.0)], &[("AAPL", 100.0)]);

    let error = plan(&PlanRequest {
        weights: &target,
        account: &book,
        specs: &Specs::default(),
        min_trade_weight: 0.0,
    })
    .expect_err("no spec for a held name");

    assert!(format!("{error}").contains("AAPL"));
}

#[test]
fn an_unheld_untargeted_name_needs_no_spec() {
    let target = weights(&[("AAPL", 0.10)]);
    let book = account(1_000_000.0, &[], &[("AAPL", 100.0)]);

    // The universe carries a name the book does not hold; it is the strategy's
    // business, not the plan's, so a missing spec there is not an error.
    let orders = plan_for(&target, &book, &specs(&["AAPL"]), 0.0);
    assert_eq!(orders.len(), 1);
}

#[test]
fn a_futures_multiplier_scales_the_contract_count() {
    let futures = Specs::new([(
        name("ES"),
        ContractSpec {
            multiplier: 50.0,
            quantity_step: 1.0,
            min_quantity: 1.0,
            margin_per_contract: Some(15_840.0),
        },
    )]);
    let target = weights(&[("ES", 0.50)]);
    // 500_000 / (5000 * 50) = 2 contracts.
    let book = account(1_000_000.0, &[], &[("ES", 5000.0)]);
    let orders = plan_for(&target, &book, &futures, 0.0);

    assert_eq!(orders.len(), 1);
    assert!((orders[0].quantity - 2.0).abs() < f64::EPSILON);
}

#[test]
fn a_zero_target_closes_the_position() {
    let target = weights(&[]);
    let book = account(1_000_000.0, &[("AAPL", 500.0)], &[("AAPL", 100.0)]);
    let orders = plan_for(&target, &book, &specs(&["AAPL"]), 0.0);

    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].side, Side::Sell);
    assert!((orders[0].quantity - 500.0).abs() < f64::EPSILON);
}

#[test]
fn the_plan_is_deterministic_for_the_same_inputs() {
    let target = weights(&[("AAPL", 0.1), ("MSFT", 0.1), ("NVDA", 0.1)]);
    let book = account(
        1_000_000.0,
        &[],
        &[("NVDA", 500.0), ("AAPL", 100.0), ("MSFT", 200.0)],
    );
    let specs = specs(&["AAPL", "MSFT", "NVDA"]);

    let first = plan_for(&target, &book, &specs, 0.0);
    let second = plan_for(&target, &book, &specs, 0.0);
    assert_eq!(first, second);
}

mod properties {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn applying_a_plan_lands_within_one_share_of_target(
            nav in 1e3..1e9_f64,
            weight in -1.0..1.0_f64,
            price in 1.0..1e4_f64,
        ) {
            let target = weights(&[("AAPL", weight)]);
            let book = account(nav, &[], &[("AAPL", price)]);
            let orders = plan_for(&target, &book, &specs(&["AAPL"]), 0.0);
            let filled: f64 = orders.iter().map(Planned::delta).sum();
            let unit = price;
            let realized_weight = filled * unit / nav;

            prop_assert!(
                (realized_weight - weight).abs() * nav / unit <= 1.0 + 1e-9,
                "landed {realized_weight} for target {weight}"
            );
            prop_assert!(
                realized_weight.abs() <= weight.abs() + 1e-12,
                "overshot target {weight} with {realized_weight}"
            );
        }

        #[test]
        fn a_plan_never_trades_a_name_without_a_mark(
            nav in 1e3..1e9_f64,
            weight in -1.0..1.0_f64,
        ) {
            let target = weights(&[("AAPL", weight)]);
            let book = account(nav, &[("AAPL", 10.0)], &[]);
            let orders = plan_for(&target, &book, &specs(&["AAPL"]), 0.0);
            prop_assert!(orders.is_empty());
        }

        #[test]
        fn every_planned_quantity_is_positive_and_finite(
            nav in 1e3..1e9_f64,
            weight in -1.0..1.0_f64,
            price in 1.0..1e4_f64,
            held in 0.0..10_000.0_f64,
        ) {
            let target = weights(&[("AAPL", weight)]);
            let book = account(nav, &[("AAPL", held)], &[("AAPL", price)]);
            for order in plan_for(&target, &book, &specs(&["AAPL"]), 0.0) {
                prop_assert!(order.quantity.is_finite());
                prop_assert!(order.quantity > 0.0);
            }
        }
    }
}
