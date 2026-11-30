// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use live_trading::intent::{Action, Intent, IntentError, next_action};
use live_trading::{Instrument, TargetWeights};
use order_lifecycle::tracker::{deliver, place_order, slots};
use order_lifecycle::{OrderId, OrderSlot, Phase, Report, Shares, Strategy};

fn name(symbol: &str) -> Instrument {
    Instrument::new(symbol)
}

fn weights(entries: &[(&str, f64)]) -> TargetWeights {
    TargetWeights::new(
        entries
            .iter()
            .map(|(symbol, weight)| (name(symbol), *weight)),
    )
    .expect("weights validate")
}

const fn report(id: OrderId, phase: Phase, filled: u64) -> Report {
    Report::Status {
        order_id: id,
        phase,
        filled: Shares::new(filled),
        remaining: Shares::new(10_u64.saturating_sub(filled)),
    }
}

/// A book with `id` placed for ten shares and nothing delivered yet.
fn book_with(id: OrderId) -> Vec<OrderSlot> {
    let mut book = slots(8);
    place_order(&mut book, id, Shares::new(10), Strategy::Correct).expect("id is free");
    book
}

#[test]
fn an_intent_reports_the_ids_it_was_given_and_its_own_weights() {
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    assert!(intent.ids().is_empty(), "a fresh intent has no orders");
    assert_eq!(intent.weights(), &target);

    intent.record_submitted([OrderId::new(3), OrderId::new(4)]);
    assert_eq!(intent.ids(), &[OrderId::new(3), OrderId::new(4)]);
}

#[test]
fn an_intent_with_no_orders_submits() {
    let target = weights(&[("AAPL", 0.5)]);
    let intent = Intent::begin(target.clone());
    let book = slots(8);

    assert_eq!(
        next_action(&intent, &target, &book).expect("book reads"),
        Action::Submit
    );
}

#[test]
fn an_intent_whose_orders_still_work_waits() {
    let id = OrderId::new(1);
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    intent.record_submitted([id]);

    let book = book_with(id);
    assert_eq!(
        next_action(&intent, &target, &book).expect("book reads"),
        Action::Await
    );
}

#[test]
fn an_intent_whose_orders_all_filled_is_done() {
    let id = OrderId::new(1);
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    intent.record_submitted([id]);

    let mut book = book_with(id);
    deliver(&mut book, &report(id, Phase::Filled, 10)).expect("fill applies");

    assert_eq!(
        next_action(&intent, &target, &book).expect("book reads"),
        Action::Done
    );
}

#[test]
fn a_moved_target_replaces_a_working_intent_and_cancels_only_live_ids() {
    let (first, second) = (OrderId::new(1), OrderId::new(2));
    let old = weights(&[("AAPL", 0.5)]);
    let new = weights(&[("AAPL", 0.2)]);
    let mut intent = Intent::begin(old);
    intent.record_submitted([first, second]);

    let mut book = book_with(first);
    place_order(&mut book, second, Shares::new(10), Strategy::Correct).ok();
    deliver(&mut book, &report(first, Phase::Filled, 10)).expect("fill applies");

    assert_eq!(
        next_action(&intent, &new, &book).expect("book reads"),
        Action::Replace {
            cancel: vec![second]
        }
    );
}

#[test]
fn a_moved_target_with_nothing_live_submits_fresh() {
    let id = OrderId::new(1);
    let old = weights(&[("AAPL", 0.5)]);
    let new = weights(&[("AAPL", 0.2)]);
    let mut intent = Intent::begin(old);
    intent.record_submitted([id]);

    let mut book = book_with(id);
    deliver(&mut book, &report(id, Phase::Filled, 10)).expect("fill applies");

    assert_eq!(
        next_action(&intent, &new, &book).expect("book reads"),
        Action::Submit
    );
}

#[test]
fn a_cancelled_intent_without_a_fill_is_retried() {
    let id = OrderId::new(1);
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    intent.record_submitted([id]);

    let mut book = book_with(id);
    deliver(&mut book, &report(id, Phase::Cancelled, 0)).expect("cancel applies");

    // The book never moved, so the same intent has to try again.
    assert_eq!(
        next_action(&intent, &target, &book).expect("book reads"),
        Action::Submit
    );
}

#[test]
fn a_rejected_intent_is_done_so_the_next_tick_replans() {
    let id = OrderId::new(1);
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    intent.record_submitted([id]);

    let mut book = book_with(id);
    deliver(
        &mut book,
        &Report::Error {
            order_id: Some(id),
            code: 201,
            message: "rejected".to_owned(),
        },
    )
    .expect("error applies");

    assert_eq!(
        next_action(&intent, &target, &book).expect("book reads"),
        Action::Done
    );
}

#[test]
fn a_partially_filled_order_still_counts_as_working() {
    let id = OrderId::new(1);
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    intent.record_submitted([id]);

    let mut book = book_with(id);
    deliver(&mut book, &report(id, Phase::Submitted, 4)).expect("partial applies");

    assert_eq!(
        next_action(&intent, &target, &book).expect("book reads"),
        Action::Await
    );
}

#[test]
fn an_unknown_id_fails_instead_of_reading_as_done() {
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    intent.record_submitted([OrderId::new(7)]);
    let book = slots(2);

    assert_eq!(
        next_action(&intent, &target, &book),
        Err(IntentError::UnknownOrder(OrderId::new(7)))
    );
}

#[test]
fn a_weight_change_inside_the_tolerance_is_the_same_intent() {
    let target = weights(&[("AAPL", 0.5)]);
    let nudged = weights(&[("AAPL", 0.5 + 1e-13)]);
    let intent = Intent::begin(target);

    assert_eq!(
        next_action(&intent, &nudged, &slots(8)).expect("book reads"),
        Action::Submit
    );
}
