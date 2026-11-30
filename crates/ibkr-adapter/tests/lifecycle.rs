// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! IBKR's order states, read as the core's broker-neutral `Work`.
//!
//! This mapping is the reason the two crates are separate: the core asks "is this
//! order still moving the book", and only the adapter knows which IBKR spellings
//! answer yes. Every state the lifecycle crate can hold is pinned here.

use ibkr_adapter::{lifecycle, work_of, work_of_slot};
use order_lifecycle::tracker::{deliver, place_order, slots};
use order_lifecycle::{LivePhase, OrderId, Outcome, Phase, Report, Shares, Strategy, TrackedPhase};
use trading_core::intent::{Action, Intent, Work, next_action};
use trading_core::{Instrument, TargetWeights};

#[test]
fn every_live_phase_is_working() {
    for live in [
        LivePhase::ApiPending,
        LivePhase::PreSubmitted,
        LivePhase::Submitted,
        LivePhase::Inactive,
    ] {
        assert_eq!(
            work_of(TrackedPhase::Live(live)),
            Work::Working,
            "{live:?} can still fill"
        );
    }
}

#[test]
fn a_parked_order_is_still_working() {
    // IBKR calls `Inactive` a condition the order is *currently* unable to work
    // under, so it can resume. Reading it as ended would let the next tick submit
    // the same trade over a position that may still fill.
    assert_eq!(
        work_of(TrackedPhase::Live(LivePhase::Inactive)),
        Work::Working
    );
}

#[test]
fn a_pending_client_cancel_is_still_working() {
    assert_eq!(work_of(TrackedPhase::PendingCancel), Work::Working);
    assert_eq!(work_of(TrackedPhase::PendingSubmit), Work::Working);
}

#[test]
fn a_fill_is_filled() {
    assert_eq!(work_of(TrackedPhase::Done(Outcome::Filled)), Work::Filled);
}

#[test]
fn a_cancellation_keeps_the_retry_and_a_rejection_keeps_the_abandon() {
    // The reference retries a cancelled intent, because the book never moved,
    // and abandons a rejected one, because resubmitting would be refused again.
    // The two must not collapse into one `Work`.
    assert_eq!(
        work_of(TrackedPhase::Done(Outcome::Cancelled)),
        Work::Cancelled
    );
    assert_eq!(
        work_of(TrackedPhase::Done(Outcome::Rejected)),
        Work::Refused
    );
}

#[test]
fn an_empty_slot_has_no_work() {
    let book = slots(4);
    // Slot 0 is id 0, which no test places; `order_lifecycle` indexes the book
    // by id, not by insertion order.
    assert_eq!(work_of_slot(book.first()), None);
}

#[test]
fn a_placed_slot_reads_through_to_its_phase() {
    let id = OrderId::new(1);
    let mut book = slots(4);
    place_order(&mut book, id, Shares::new(10), Strategy::Correct).expect("slot is free");
    let slot = book.get(1);
    // A fresh order is pending submit, which is working.
    assert_eq!(work_of_slot(slot), Some(Work::Working));

    deliver(
        &mut book,
        &Report::Status {
            order_id: id,
            phase: Phase::Filled,
            filled: Shares::new(10),
            remaining: Shares::ZERO,
        },
    )
    .expect("fill applies");
    assert_eq!(work_of_slot(book.get(1)), Some(Work::Filled));
}

#[test]
fn a_tag_survives_the_round_trip_from_the_lifecycle_id() {
    let id = OrderId::new(7);
    assert_eq!(lifecycle::tag_of(id).get(), 7);
    assert_eq!(lifecycle::tag_of(id).to_string(), "7");
}

/// The whole path the shell runs: an intent holds two tags, and a status source
/// built from an `order_lifecycle` book answers for them.
#[test]
fn the_core_decides_from_a_lifecycle_book() {
    let (first, second) = (OrderId::new(1), OrderId::new(2));
    let mut book = slots(4);
    place_order(&mut book, first, Shares::new(10), Strategy::Correct).expect("free");
    deliver(
        &mut book,
        &Report::Status {
            order_id: first,
            phase: Phase::Filled,
            filled: Shares::new(10),
            remaining: Shares::ZERO,
        },
    )
    .expect("fill applies");
    place_order(&mut book, second, Shares::new(10), Strategy::Correct).expect("free");

    let target = TargetWeights::new([(Instrument::new("AAPL"), 0.5)]).expect("weights validate");
    let mut intent = Intent::begin(target.clone());
    intent.record_submitted([lifecycle::tag_of(first), lifecycle::tag_of(second)]);

    let action = next_action(&intent, &target, |tag| {
        let index = usize::try_from(tag.get()).ok()?;
        work_of_slot(book.get(index))
    })
    .expect("book answers");

    // One filled, one working, so the intent waits; nothing new is submitted.
    assert_eq!(action, Action::Await);
}
