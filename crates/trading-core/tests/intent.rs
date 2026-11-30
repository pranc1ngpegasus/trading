// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::collections::BTreeMap;

use trading_core::intent::{Action, Intent, IntentError, OrderTag, Work, next_action};
use trading_core::{Instrument, TargetWeights};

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

const fn tag(raw: u64) -> OrderTag {
    OrderTag::new(raw)
}

/// A status source that answers for the tags it knows and is silent for the rest.
fn status(entries: &[(OrderTag, Work)]) -> impl Fn(OrderTag) -> Option<Work> {
    let book: BTreeMap<OrderTag, Work> = entries.iter().copied().collect();
    move |tag| book.get(&tag).copied()
}

#[test]
fn an_order_tag_round_trips_its_number() {
    assert_eq!(tag(42).get(), 42);
    assert_eq!(tag(42).to_string(), "42");
}

#[test]
fn an_intent_reports_the_tags_it_was_given_and_its_own_weights() {
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    assert!(intent.tags().is_empty(), "a fresh intent has no orders");
    assert_eq!(intent.weights(), &target);

    intent.record_submitted([tag(3), tag(4)]);
    assert_eq!(intent.tags(), &[tag(3), tag(4)]);
}

#[test]
fn an_intent_with_no_orders_submits() {
    let target = weights(&[("AAPL", 0.5)]);
    let intent = Intent::begin(target.clone());

    assert_eq!(
        next_action(&intent, &target, status(&[])).expect("book reads"),
        Action::Submit
    );
}

#[test]
fn an_intent_whose_orders_still_work_waits() {
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    intent.record_submitted([tag(1)]);

    assert_eq!(
        next_action(&intent, &target, status(&[(tag(1), Work::Working)])).expect("book reads"),
        Action::Await
    );
}

#[test]
fn an_intent_whose_orders_all_filled_is_done() {
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    intent.record_submitted([tag(1)]);

    assert_eq!(
        next_action(&intent, &target, status(&[(tag(1), Work::Filled)])).expect("book reads"),
        Action::Done
    );
}

#[test]
fn a_moved_target_replaces_a_working_intent_and_cancels_only_live_tags() {
    let old = weights(&[("AAPL", 0.5)]);
    let new = weights(&[("AAPL", 0.2)]);
    let mut intent = Intent::begin(old);
    intent.record_submitted([tag(1), tag(2)]);

    assert_eq!(
        next_action(
            &intent,
            &new,
            status(&[(tag(1), Work::Filled), (tag(2), Work::Working)])
        )
        .expect("book reads"),
        Action::Replace {
            cancel: vec![tag(2)]
        }
    );
}

#[test]
fn a_moved_target_with_nothing_live_submits_fresh() {
    let old = weights(&[("AAPL", 0.5)]);
    let new = weights(&[("AAPL", 0.2)]);
    let mut intent = Intent::begin(old);
    intent.record_submitted([tag(1)]);

    assert_eq!(
        next_action(&intent, &new, status(&[(tag(1), Work::Filled)])).expect("book reads"),
        Action::Submit
    );
}

#[test]
fn an_intent_that_ended_without_a_fill_is_retried() {
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    intent.record_submitted([tag(1)]);

    // The book never moved, so the same intent has to try again.
    assert_eq!(
        next_action(&intent, &target, status(&[(tag(1), Work::Cancelled)])).expect("book reads"),
        Action::Submit
    );
}

#[test]
fn a_refused_intent_is_done_so_the_next_tick_replans() {
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    intent.record_submitted([tag(1), tag(2)]);

    assert_eq!(
        next_action(
            &intent,
            &target,
            status(&[(tag(1), Work::Refused), (tag(2), Work::Refused)])
        )
        .expect("book reads"),
        Action::Done
    );
}

#[test]
fn an_unknown_broker_state_counts_as_working() {
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    intent.record_submitted([tag(1)]);

    // A state the core does not model may still fill, so calling the intent done
    // would let the next tick double the position.
    assert_eq!(
        next_action(&intent, &target, status(&[(tag(1), Work::Unknown)])).expect("book reads"),
        Action::Await
    );
    assert!(Work::Unknown.is_working());
}

#[test]
fn an_unknown_tag_fails_instead_of_reading_as_done() {
    let target = weights(&[("AAPL", 0.5)]);
    let mut intent = Intent::begin(target.clone());
    intent.record_submitted([tag(7)]);

    assert_eq!(
        next_action(&intent, &target, status(&[])),
        Err(IntentError::UnknownOrder(tag(7)))
    );
}

#[test]
fn a_weight_change_inside_the_tolerance_is_the_same_intent() {
    let target = weights(&[("AAPL", 0.5)]);
    let nudged = weights(&[("AAPL", 0.5 + 1e-13)]);
    let intent = Intent::begin(target);

    assert_eq!(
        next_action(&intent, &nudged, status(&[])).expect("book reads"),
        Action::Submit
    );
}
