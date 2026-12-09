// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use order_lifecycle::boundary::{
    cancel_request, parse_error, parse_fill, parse_status, place_request,
};
use order_lifecycle::{
    Applied, ApplyError, IgnoredReport, LivePhase, Order, OrderId, Outcome, Phase, Report, Shares,
    StatusFill, TrackedPhase, WireError,
};
use tws_api::buffa::Message;
use tws_api::proto;

const ID: OrderId = OrderId::new(7);
const TOTAL: Shares = Shares::new(10);

const fn status(phase: Phase, filled: u64) -> Report {
    Report::Status {
        order_id: ID,
        phase,
        filled: Shares::new(filled),
        remaining: TOTAL.saturating_sub(Shares::new(filled)),
    }
}

fn order() -> Order {
    Order::place(TOTAL)
}

fn apply(order: &mut Order, report: &Report) -> Applied {
    order.apply(report).expect("report applies")
}

#[test]
fn happy_path_walks_from_pending_submit_to_filled() {
    let mut order = order();
    assert_eq!(order.phase(), TrackedPhase::PendingSubmit);

    apply(&mut order, &status(Phase::PreSubmitted, 0));
    assert_eq!(order.phase(), TrackedPhase::Live(LivePhase::PreSubmitted));

    apply(&mut order, &status(Phase::Submitted, 0));
    assert_eq!(order.phase(), TrackedPhase::Live(LivePhase::Submitted));

    apply(&mut order, &status(Phase::Filled, 10));
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Filled));
    assert_eq!(order.filled(), TOTAL);
}

#[test]
fn a_partial_fill_then_a_full_fill() {
    let mut order = order();
    apply(&mut order, &status(Phase::Submitted, 0));
    assert_eq!(
        apply(&mut order, &status(Phase::Submitted, 4)),
        Applied::Filled(Shares::new(4))
    );
    assert_eq!(order.filled(), Shares::new(4));
    assert_eq!(order.phase(), TrackedPhase::Live(LivePhase::Submitted));

    apply(&mut order, &status(Phase::Filled, 10));
    assert_eq!(order.filled(), TOTAL);
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Filled));
}

#[test]
fn a_full_fill_carried_on_a_working_snapshot_closes_the_order() {
    // TWS can report the final quantity while the status still reads
    // `Submitted`, because the status field and the quantity update separately.
    let mut order = order();
    apply(&mut order, &status(Phase::Submitted, 10));
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Filled));
}

#[test]
fn a_cancel_that_a_fill_beats_says_the_order_filled() {
    let mut order = order();
    apply(&mut order, &status(Phase::Submitted, 0));
    order.request_cancel().expect("cancel is legal while live");

    apply(&mut order, &status(Phase::Submitted, 10));
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Filled));
    assert_eq!(order.filled(), TOTAL);
}

#[test]
fn a_fill_that_a_cancel_beats_says_the_order_cancelled() {
    let mut order = order();
    apply(&mut order, &status(Phase::Submitted, 0));
    order.request_cancel().expect("cancel is legal while live");

    let applied = apply(&mut order, &status(Phase::Cancelled, 4));
    assert_eq!(applied, Applied::PhaseReport(Phase::Cancelled));
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Cancelled));
    assert_eq!(order.filled(), Shares::new(4));
}

#[test]
fn a_cancel_confirmed_with_the_whole_quantity_is_a_fill() {
    let mut order = order();
    apply(&mut order, &status(Phase::Submitted, 0));
    order.request_cancel().expect("cancel is legal while live");
    apply(&mut order, &status(Phase::Cancelled, 10));
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Filled));
}

#[test]
fn a_redelivered_snapshot_changes_nothing() {
    let mut order = order();
    apply(&mut order, &status(Phase::Submitted, 4));
    let before = order.clone();

    let applied = apply(&mut order, &status(Phase::Submitted, 4));

    assert!(matches!(applied, Applied::Duplicate { .. }));
    assert_eq!(order.phase(), before.phase());
    assert_eq!(order.filled(), before.filled());
}

#[test]
fn a_redelivered_snapshot_during_a_wait_records_nothing() {
    let mut order = order();
    apply(&mut order, &status(Phase::Submitted, 4));
    order.request_cancel().expect("cancel is legal while live");
    let recorded = order.log().len();

    let applied = apply(&mut order, &status(Phase::Submitted, 4));

    assert!(matches!(applied, Applied::Duplicate { .. }));
    assert_eq!(order.log().len(), recorded);
}

#[test]
fn a_stale_snapshot_arriving_after_a_newer_one_changes_nothing() {
    let mut order = order();
    apply(&mut order, &status(Phase::PreSubmitted, 0));
    apply(&mut order, &status(Phase::Submitted, 6));
    let before = order.clone();

    let applied = apply(&mut order, &status(Phase::PreSubmitted, 2));

    assert!(matches!(applied, Applied::Duplicate { .. }));
    assert_eq!(order.phase(), before.phase());
    assert_eq!(order.filled(), before.filled());
}

#[test]
fn a_hold_and_its_release_both_move_the_order() {
    let mut order = order();
    apply(&mut order, &status(Phase::Submitted, 0));
    apply(&mut order, &status(Phase::Inactive, 0));
    assert_eq!(order.phase(), TrackedPhase::Live(LivePhase::Inactive));

    apply(&mut order, &status(Phase::Submitted, 0));
    assert_eq!(order.phase(), TrackedPhase::Live(LivePhase::Submitted));
}

#[test]
fn error_201_rejects_a_pending_order() {
    let mut order = order();
    let applied = apply(
        &mut order,
        &Report::Error {
            order_id: Some(ID),
            code: 201,
            message: "rejected".into(),
        },
    );
    assert_eq!(applied, Applied::Rejected { code: 201 });
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Rejected));
}

#[test]
fn error_201_on_a_live_order_is_recorded_and_ignored() {
    // A live order has already passed the point 201 describes.
    let mut order = order();
    apply(&mut order, &status(Phase::Submitted, 0));
    let applied = apply(
        &mut order,
        &Report::Error {
            order_id: Some(ID),
            code: 201,
            message: "rejected".into(),
        },
    );
    assert_eq!(
        applied,
        Applied::Ignored(IgnoredReport::UnhandledError { code: 201 })
    );
    assert_eq!(order.phase(), TrackedPhase::Live(LivePhase::Submitted));
}

#[test]
fn error_202_cancels_a_live_order() {
    let mut order = order();
    apply(&mut order, &status(Phase::Submitted, 0));
    let applied = apply(
        &mut order,
        &Report::Error {
            order_id: Some(ID),
            code: 202,
            message: "cancelled by IB".into(),
        },
    );
    assert_eq!(applied, Applied::CancelledByBroker { code: Some(202) });
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Cancelled));
}

#[test]
fn a_cancel_after_the_outcome_is_refused_and_changes_nothing() {
    let mut order = order();
    apply(&mut order, &status(Phase::Filled, 10));
    let before = order.clone();

    assert_eq!(order.request_cancel(), Err(ApplyError::AlreadyDone));
    assert_eq!(order, before);
}

#[test]
fn a_second_cancel_while_one_is_outstanding_is_a_duplicate() {
    let mut order = order();
    apply(&mut order, &status(Phase::Submitted, 0));
    order.request_cancel().expect("cancel is legal while live");
    let before = order.clone();

    let applied = order.request_cancel().expect("a repeat cancel");

    assert!(matches!(applied, Applied::Duplicate { .. }));
    assert_eq!(order.phase(), before.phase());
    assert_eq!(order.filled(), before.filled());
}

#[test]
fn a_report_for_an_unknown_order_is_refused() {
    let mut orders = order_lifecycle::tracker::slots(2);
    let report = status(Phase::Submitted, 0);
    assert_eq!(
        order_lifecycle::tracker::deliver(&mut orders, &report),
        Err(ApplyError::UnknownOrder(Some(ID)))
    );
}

#[test]
fn a_filled_report_short_of_the_total_is_refused() {
    let mut order = order();
    let before = order.clone();
    assert_eq!(
        order.apply(&status(Phase::Filled, 4)),
        Err(ApplyError::InconsistentFill {
            reported: Shares::new(4),
            total: TOTAL,
        })
    );
    assert_eq!(order, before);
}

#[test]
fn a_report_that_fills_the_log_is_refused_and_changes_nothing() {
    // A fixed count, so a reducer that stops recording fails here rather than
    // spinning.
    let mut order = order();
    for _ in 0..order_lifecycle::tracker::MAX_LOG - 1 {
        apply(&mut order, &status(Phase::Submitted, 0));
    }
    assert_eq!(order.log().len(), order_lifecycle::tracker::MAX_LOG);
    let before = order.clone();

    assert_eq!(
        order.apply(&status(Phase::Submitted, 0)),
        Err(ApplyError::LogFull)
    );
    assert_eq!(order, before);
}

#[test]
fn a_closed_order_holds_no_refused_fill() {
    // The marker is cleared by the ending that answered it, so a finished order
    // depends on nothing but its phase, fill, and log. The model keys states on
    // the whole order, so a marker left standing would multiply the finished
    // states per value it could still hold; this asserts two orders that reach
    // `Done` with different markers on the way are equal.
    let mut via_gap = order();
    apply(&mut via_gap, &status(Phase::PreSubmitted, 0));
    apply(&mut via_gap, &status(Phase::Submitted, 0));
    apply(&mut via_gap, &status(Phase::Submitted, 2));
    apply(&mut via_gap, &status(Phase::Submitted, 5));
    via_gap
        .request_cancel()
        .expect("cancel is legal while live");
    assert_eq!(
        via_gap.apply(&status(Phase::Submitted, 8)),
        Err(ApplyError::LogFull)
    );
    apply(&mut via_gap, &status(Phase::Cancelled, 8));

    let mut direct = order();
    apply(&mut direct, &status(Phase::PreSubmitted, 0));
    apply(&mut direct, &status(Phase::Submitted, 0));
    apply(&mut direct, &status(Phase::Submitted, 2));
    apply(&mut direct, &status(Phase::Submitted, 5));
    direct.request_cancel().expect("cancel is legal while live");
    apply(&mut direct, &status(Phase::Cancelled, 8));

    assert_eq!(via_gap.phase(), TrackedPhase::Done(Outcome::Cancelled));
    assert_eq!(via_gap, direct);
}

#[test]
fn a_cancel_after_a_partial_fill_is_recorded() {
    // `Placed`, `PreSubmitted`, `Submitted`, the partial fill, the cancel
    // request, and the terminal `Cancelled` are the whole bound.
    let mut order = order();
    apply(&mut order, &status(Phase::PreSubmitted, 0));
    apply(&mut order, &status(Phase::Submitted, 0));
    apply(&mut order, &status(Phase::Submitted, 4));
    order.request_cancel().expect("cancel is legal while live");

    let applied = apply(&mut order, &status(Phase::Cancelled, 4));

    assert_eq!(applied, Applied::PhaseReport(Phase::Cancelled));
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Cancelled));
    assert_eq!(order.log().len(), order_lifecycle::tracker::MAX_LOG);
}

#[test]
fn a_cancel_that_terminal_status_carries_a_larger_fill_is_recorded() {
    // The terminal status repeats the fill already in the history, so the
    // history's last entry is the cancel request. The ending may still add the
    // fill it carries and itself past the bound: the wait does not spend the
    // entries its own answer needs.
    let mut order = order();
    apply(&mut order, &status(Phase::PreSubmitted, 0));
    apply(&mut order, &status(Phase::Submitted, 0));
    apply(&mut order, &status(Phase::Submitted, 4));
    order.request_cancel().expect("cancel is legal while live");

    let applied = apply(&mut order, &status(Phase::Cancelled, 7));

    assert_eq!(applied, Applied::PhaseReport(Phase::Cancelled));
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Cancelled));
    assert_eq!(order.filled(), Shares::new(7));
}

#[test]
fn a_fill_during_the_wait_does_not_take_the_ending_slot() {
    let mut order = order();
    apply(&mut order, &status(Phase::PreSubmitted, 0));
    apply(&mut order, &status(Phase::Submitted, 0));
    apply(&mut order, &status(Phase::Submitted, 4));
    order.request_cancel().expect("cancel is legal while live");

    apply(&mut order, &status(Phase::Submitted, 7));
    let applied = apply(&mut order, &status(Phase::Cancelled, 7));

    assert_eq!(applied, Applied::PhaseReport(Phase::Cancelled));
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Cancelled));
    assert_eq!(order.filled(), Shares::new(7));
}

#[test]
fn a_duplicate_during_the_wait_does_not_take_the_ending_slot() {
    let mut order = order();
    apply(&mut order, &status(Phase::PreSubmitted, 0));
    apply(&mut order, &status(Phase::Submitted, 0));
    apply(&mut order, &status(Phase::Submitted, 4));
    order.request_cancel().expect("cancel is legal while live");

    let applied = apply(&mut order, &status(Phase::Submitted, 4));

    assert!(matches!(applied, Applied::Duplicate { .. }));
    let applied = apply(&mut order, &status(Phase::Cancelled, 4));

    assert_eq!(applied, Applied::PhaseReport(Phase::Cancelled));
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Cancelled));
}

#[test]
fn a_cancel_on_a_held_order_that_filled_is_refused() {
    // The hold and its release cost the history two entries a partial-fill
    // cancel does not, so this history is past `MAX_LOG`. The refusal is at the
    // request, before anything reaches the wire, and it leaves the order live
    // and untouched.
    let mut order = order();
    apply(&mut order, &status(Phase::PreSubmitted, 0));
    apply(&mut order, &status(Phase::Submitted, 0));
    apply(&mut order, &status(Phase::Inactive, 0));
    apply(&mut order, &status(Phase::Submitted, 0));
    apply(&mut order, &status(Phase::Submitted, 4));
    let before = order.clone();

    assert_eq!(order.request_cancel(), Err(ApplyError::LogFull));
    assert_eq!(order.phase(), TrackedPhase::Live(LivePhase::Submitted));
    assert_eq!(order, before);
}

#[test]
fn a_cancel_after_three_partial_fills_is_refused() {
    // Every fill is its own entry, so three of them reach the bound without a
    // hold cycle: `Placed`, both acceptance snapshots, three fills, and the
    // request are seven. The fills are the ordinary case, not a rare one.
    let mut order = order();
    apply(&mut order, &status(Phase::PreSubmitted, 0));
    apply(&mut order, &status(Phase::Submitted, 0));
    apply(&mut order, &status(Phase::Submitted, 2));
    apply(&mut order, &status(Phase::Submitted, 5));
    apply(&mut order, &status(Phase::Submitted, 8));
    assert_eq!(order.log().len(), order_lifecycle::tracker::MAX_LOG);
    let before = order.clone();

    assert_eq!(order.request_cancel(), Err(ApplyError::LogFull));
    assert_eq!(order.phase(), TrackedPhase::Live(LivePhase::Submitted));
    assert_eq!(order, before);
}

#[test]
fn a_fill_refused_during_a_wait_also_refuses_the_ending() {
    // The wait cannot record the fill the broker sent, so the log no longer
    // explains the order. Recording the terminal over that would end the order
    // at 5 while the broker reported 8, and `reported_filled_is_monotonic`
    // cannot see it because the log's maximum and the order's fill agree.
    let mut order = order();
    apply(&mut order, &status(Phase::PreSubmitted, 0));
    apply(&mut order, &status(Phase::Submitted, 0));
    apply(&mut order, &status(Phase::Submitted, 2));
    apply(&mut order, &status(Phase::Submitted, 5));
    order.request_cancel().expect("cancel is legal while live");
    assert_eq!(order.log().len(), order_lifecycle::tracker::MAX_LOG);

    let broker_reported = Shares::new(8);
    assert_eq!(
        order.apply(&status(Phase::Submitted, 8)),
        Err(ApplyError::LogFull)
    );

    // A terminal below the refused fill is refused rather than recorded, and it
    // stays refused, so no sequence of reads ends the order under the broker's
    // number.
    assert_eq!(
        order.apply(&status(Phase::Cancelled, 0)),
        Err(ApplyError::LogFull)
    );
    assert_eq!(
        order.apply(&status(Phase::Cancelled, 5)),
        Err(ApplyError::LogFull)
    );
    assert_eq!(order.phase(), TrackedPhase::PendingCancel);
    assert_eq!(order.filled(), Shares::new(5));
    assert_eq!(order.log().len(), order_lifecycle::tracker::MAX_LOG);

    // A terminal that carries the refused fill reconciles the log and ends the
    // order at the broker's number, so the wait is not stuck forever.
    let applied = apply(&mut order, &status(Phase::Cancelled, 8));

    assert_eq!(applied, Applied::PhaseReport(Phase::Cancelled));
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Cancelled));
    assert!(order.filled() >= broker_reported);
}

#[test]
fn a_refused_fill_past_the_order_size_does_not_wedge_the_ending() {
    // The quantity on a refused report is not validated against the order size,
    // so a nonsense status must not become a floor above anything the broker can
    // legitimately send. The marker is clamped to the order, so the worst it can
    // demand is a terminal carrying the whole size, which always ends the order.
    let mut order = order();
    apply(&mut order, &status(Phase::PreSubmitted, 0));
    apply(&mut order, &status(Phase::Submitted, 0));
    apply(&mut order, &status(Phase::Submitted, 2));
    apply(&mut order, &status(Phase::Submitted, 5));
    order.request_cancel().expect("cancel is legal while live");

    assert_eq!(
        order.apply(&status(Phase::Submitted, 100)),
        Err(ApplyError::LogFull)
    );

    // Before the clamp, `Cancelled(10)` was refused forever and only
    // `Cancelled(100)` closed the order, at a fill the order never had.
    apply(&mut order, &status(Phase::Cancelled, 10));

    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Filled));
    assert_eq!(order.filled(), TOTAL, "an order never ends above its size");
}

#[test]
fn a_cancel_confirmed_with_a_partial_fill_at_the_bound_is_recorded() {
    // A third acceptance snapshot is the case that overflows without the ending
    // exemption: `ApiPending`, `PreSubmitted`, `Submitted`, one fill, and the
    // request are the whole bound, and the terminal status carries a fill the
    // history does not have. Both entries belong to the ending.
    let mut order = order();
    apply(&mut order, &status(Phase::ApiPending, 0));
    apply(&mut order, &status(Phase::PreSubmitted, 0));
    apply(&mut order, &status(Phase::Submitted, 0));
    apply(&mut order, &status(Phase::Submitted, 4));
    order.request_cancel().expect("cancel is legal while live");
    assert_eq!(order.log().len(), order_lifecycle::tracker::MAX_LOG);

    let applied = apply(&mut order, &status(Phase::Cancelled, 7));

    assert_eq!(applied, Applied::PhaseReport(Phase::Cancelled));
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Cancelled));
    assert_eq!(order.filled(), Shares::new(7));
}

#[test]
fn ignored_reports_during_a_cancel_wait_spend_no_log_entry() {
    // Each of these is an order-scoped error the reducer only observes, so a
    // broker that sends several before the terminal status costs the order
    // nothing. A 201 on a live order is in the list because the reducer ignores
    // it there too.
    let mut order = order();
    apply(&mut order, &status(Phase::Submitted, 0));
    order.request_cancel().expect("cancel is legal while live");
    let recorded = order.log().len();
    for code in [103, 110, 161, 201, 399, 10147] {
        let applied = apply(
            &mut order,
            &Report::Error {
                order_id: Some(ID),
                code,
                message: "a condition on the order".into(),
            },
        );
        assert_eq!(
            applied,
            Applied::Ignored(IgnoredReport::UnhandledError { code })
        );
        assert_eq!(order.log().len(), recorded, "code {code} recorded nothing");
    }

    apply(&mut order, &status(Phase::Cancelled, 0));
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Cancelled));
}

#[test]
fn a_cancel_after_a_partial_fill_survives_errors_during_the_wait() {
    // Both effects at once, which is what a broker produces when it reports a
    // condition on a partially filled order before answering the cancel: the
    // history already reaches the bound the terminal status needs, and every
    // order-scoped error the wait reads still has to cost nothing.
    let mut order = order();
    apply(&mut order, &status(Phase::PreSubmitted, 0));
    apply(&mut order, &status(Phase::Submitted, 0));
    apply(&mut order, &status(Phase::Submitted, 4));
    order.request_cancel().expect("cancel is legal while live");

    for code in [103, 110, 161, 201, 399, 10147] {
        let applied = apply(
            &mut order,
            &Report::Error {
                order_id: Some(ID),
                code,
                message: "a condition on the order".into(),
            },
        );
        assert_eq!(
            applied,
            Applied::Ignored(IgnoredReport::UnhandledError { code })
        );
    }

    let applied = apply(&mut order, &status(Phase::Cancelled, 4));

    assert_eq!(applied, Applied::PhaseReport(Phase::Cancelled));
    assert_eq!(order.phase(), TrackedPhase::Done(Outcome::Cancelled));
    assert_eq!(order.log().len(), order_lifecycle::tracker::MAX_LOG);
}

#[test]
fn a_client_set_phase_from_the_wire_is_ignored() {
    let mut order = order();
    let applied = apply(&mut order, &status(Phase::PendingCancel, 0));
    assert_eq!(
        applied,
        Applied::Ignored(IgnoredReport::ClientSetPhase(Phase::PendingCancel))
    );
    assert_eq!(order.phase(), TrackedPhase::PendingSubmit);
}

#[test]
fn an_unknown_status_string_is_ignored() {
    let mut order = order();
    apply(&mut order, &status(Phase::Submitted, 0));
    let applied = apply(&mut order, &status(Phase::Unknown, 0));
    assert_eq!(applied, Applied::Ignored(IgnoredReport::UnknownPhase));
    assert_eq!(order.phase(), TrackedPhase::Live(LivePhase::Submitted));
}

#[test]
fn a_report_after_the_outcome_is_ignored() {
    let mut order = order();
    apply(&mut order, &status(Phase::Filled, 10));
    let before = order.clone();

    let applied = apply(&mut order, &status(Phase::Submitted, 0));

    assert_eq!(applied, Applied::Ignored(IgnoredReport::LateAfterDone));
    assert_eq!(order.phase(), before.phase());
    assert_eq!(order.filled(), before.filled());
}

#[test]
fn the_wire_status_strings_map_to_the_documented_phases() {
    let cases = [
        ("PendingSubmit", Phase::PendingSubmit),
        ("PendingCancel", Phase::PendingCancel),
        ("ApiPending", Phase::ApiPending),
        ("PreSubmitted", Phase::PreSubmitted),
        ("Submitted", Phase::Submitted),
        ("Cancelled", Phase::Cancelled),
        ("ApiCancelled", Phase::ApiCancelled),
        ("Filled", Phase::Filled),
        ("Inactive", Phase::Inactive),
        ("PreCancelled", Phase::Unknown),
        ("WarnState", Phase::Unknown),
        ("", Phase::Unknown),
    ];
    for (wire, expected) in cases {
        assert_eq!(Phase::from_wire(wire), expected, "wire value {wire:?}");
    }
}

#[test]
fn inactivity_is_terminal_by_neither_predicate() {
    // The client helper calls Inactive terminal; the callback documentation
    // calls it a pause. This model keeps it live, so both predicates are false.
    assert!(!Phase::Inactive.is_active());
    assert!(!Phase::Inactive.is_terminal());
    assert!(Phase::Submitted.is_active());
    assert!(Phase::Filled.is_terminal());
    assert!(Phase::ApiCancelled.is_terminal());
}

#[test]
fn quantities_reject_a_negative_or_fractional_value() {
    let negative = proto::OrderStatus::default()
        .with_order_id(7)
        .with_status("Submitted")
        .with_filled("-1");
    assert_eq!(
        parse_status(&negative),
        Err(WireError::BadQuantity("-1".into()))
    );

    let fractional = proto::OrderStatus::default()
        .with_order_id(7)
        .with_status("Submitted")
        .with_filled("1.5");
    assert_eq!(
        parse_status(&fractional),
        Err(WireError::BadQuantity("1.5".into()))
    );
}

#[test]
fn a_status_message_without_an_order_id_is_refused() {
    let message = proto::OrderStatus::default().with_status("Submitted");
    assert_eq!(parse_status(&message), Err(WireError::MissingOrderId));
}

#[test]
fn a_status_message_without_a_status_is_refused() {
    let message = proto::OrderStatus::default().with_order_id(7);
    assert_eq!(parse_status(&message), Err(WireError::MissingStatus));
}

#[test]
fn absent_quantities_parse_as_zero() {
    // TWS omits the quantity strings rather than sending "0".
    let message = proto::OrderStatus::default()
        .with_order_id(7)
        .with_status("Submitted");
    assert_eq!(
        parse_status(&message),
        Ok(Report::Status {
            order_id: ID,
            phase: Phase::Submitted,
            filled: Shares::ZERO,
            remaining: Shares::ZERO,
        })
    );
}

#[test]
fn an_error_without_an_order_id_parses_without_naming_one() {
    let message = proto::ErrorMessage::default()
        .with_error_code(1100)
        .with_error_msg("connectivity lost");
    assert_eq!(
        parse_error(&message),
        Report::Error {
            order_id: None,
            code: 1100,
            message: "connectivity lost".into(),
        }
    );
}

#[test]
fn an_error_carries_its_order_id_and_body() {
    let message = proto::ErrorMessage::default()
        .with_id(7)
        .with_error_code(201)
        .with_error_msg("order rejected");
    assert_eq!(
        parse_error(&message),
        Report::Error {
            order_id: Some(ID),
            code: 201,
            message: "order rejected".into(),
        }
    );
}

#[test]
fn a_status_survives_an_encode_and_decode() {
    let message = proto::OrderStatus::default()
        .with_order_id(7)
        .with_status("Submitted")
        .with_filled("3")
        .with_remaining("7");
    let decoded = proto::OrderStatus::decode_from_slice(&message.encode_to_vec())
        .expect("decoding an encoded OrderStatus");
    assert_eq!(decoded, message);
    assert_eq!(
        parse_status(&decoded),
        Ok(Report::Status {
            order_id: ID,
            phase: Phase::Submitted,
            filled: Shares::new(3),
            remaining: Shares::new(7),
        })
    );
}

#[test]
fn a_place_request_carries_the_id_and_the_order() {
    let contract = proto::Contract {
        symbol: Some("AAPL".into()),
        ..proto::Contract::default()
    };
    let order = proto::Order {
        action: Some("BUY".into()),
        total_quantity: Some("10".into()),
        ..proto::Order::default()
    };
    let request = place_request(ID, &contract, &order);
    assert_eq!(request.order_id, Some(7));
    assert_eq!(
        request.contract.as_option().map(|c| c.symbol.as_deref()),
        Some(Some("AAPL"))
    );
    assert_eq!(
        request.order.as_option().map(|o| o.action.as_deref()),
        Some(Some("BUY"))
    );
}

#[test]
fn a_cancel_request_carries_only_the_id() {
    let request = cancel_request(ID);
    assert_eq!(request.order_id, Some(7));
    assert!(request.order_cancel.as_option().is_none());
}

#[test]
fn each_refusal_says_which_contract_it_broke() {
    let rendered = [
        (ApplyError::AlreadyDone, "order already finished"),
        (
            ApplyError::LogFull,
            "order has no room for another log entry",
        ),
        (ApplyError::UnknownOrder(None), "report names no order"),
        (
            ApplyError::InconsistentFill {
                reported: Shares::new(4),
                total: TOTAL,
            },
            "reported fill 4 does not complete an order of 10",
        ),
    ];
    for (error, expected) in rendered {
        assert_eq!(error.to_string(), expected);
    }
    assert_eq!(
        ApplyError::UnknownOrder(Some(ID)).to_string(),
        "order 7 was never placed"
    );
    assert_eq!(
        ApplyError::DuplicateOrder(ID).to_string(),
        "order 7 is already placed"
    );
}

#[test]
fn each_wire_error_names_the_field_it_could_not_read() {
    assert_eq!(
        WireError::MissingOrderId.to_string(),
        "message has no order id"
    );
    assert_eq!(
        WireError::MissingStatus.to_string(),
        "message has no order status"
    );
    assert_eq!(
        WireError::BadQuantity("1.5".into()).to_string(),
        "quantity is not a share count: \"1.5\""
    );
}

#[test]
fn a_wire_quantity_parses_into_its_share_count() {
    // The two accessors bridge the typed count back out, so a status that goes
    // through the boundary has to land on the number the wire carried.
    let message = proto::OrderStatus::default()
        .with_order_id(7)
        .with_status("Submitted")
        .with_filled("42");
    let Ok(Report::Status { filled, .. }) = parse_status(&message) else {
        panic!("a complete status parses");
    };
    assert_eq!(filled.get(), 42);
    assert_eq!(i32::from(ID), 7);
}

#[test]
fn a_status_fill_parses_its_shares_and_average() {
    // The reading the turnover ring books is this boundary's, so the `filled`
    // field must parse here exactly as `parse_status` parses it.
    let message = proto::OrderStatus::default()
        .with_order_id(7)
        .with_filled("150")
        .with_avg_fill_price(12.0);
    assert_eq!(
        parse_fill(&message),
        Ok(Some(StatusFill {
            order_id: ID,
            filled: Shares::new(150),
            average: Some(12.0),
        }))
    );
}

#[test]
fn a_status_with_no_filled_count_is_not_a_fill() {
    let message = proto::OrderStatus::default()
        .with_order_id(7)
        .with_status("Submitted");
    assert_eq!(parse_fill(&message), Ok(None));
}

#[test]
fn a_status_fill_reuses_the_wire_quantity_error() {
    // One owner for the `filled` parse: a bad count fails the same way
    // `parse_status` fails it rather than being silently dropped.
    let message = proto::OrderStatus::default()
        .with_order_id(7)
        .with_filled("not-a-count");
    assert_eq!(
        parse_fill(&message),
        Err(WireError::BadQuantity("not-a-count".into()))
    );
    let nameless = proto::OrderStatus::default().with_filled("10");
    assert_eq!(parse_fill(&nameless), Err(WireError::MissingOrderId));
}

#[test]
fn a_status_fill_reads_an_unusable_average_as_absent() {
    // A zero, negative or non-finite price cannot become a notional. Zero is the
    // one that matters on the wire: IB reports `avgFillPrice` as zero whenever
    // nothing has filled. The reading is still produced with no price, so the
    // consumer rejects that one update rather than the whole read.
    for average in [0.0, -12.0, f64::INFINITY, f64::NAN] {
        let message = proto::OrderStatus::default()
            .with_order_id(7)
            .with_filled("150")
            .with_avg_fill_price(average);
        assert_eq!(
            parse_fill(&message),
            Ok(Some(StatusFill {
                order_id: ID,
                filled: Shares::new(150),
                average: None,
            })),
            "average {average} reads as absent"
        );
    }
}

#[test]
fn an_empty_filled_diverges_from_the_tracker_parser_by_design() {
    // `parse_fill` reads an empty string as "nothing filled yet", the case a
    // working order reports; `parse_status` calls it a malformed quantity.
    // Both are pinned so a later edit cannot silently move either one.
    let empty = proto::OrderStatus::default()
        .with_order_id(7)
        .with_status("Submitted")
        .with_filled("");
    assert_eq!(parse_fill(&empty), Ok(None), "empty is nothing filled");
    assert_eq!(
        parse_status(&empty),
        Err(WireError::BadQuantity(String::new())),
        "the tracker's parser calls it a bad quantity"
    );

    // A malformed count is the one case the two do agree on.
    let bad = proto::OrderStatus::default()
        .with_order_id(7)
        .with_status("Submitted")
        .with_filled("x");
    assert_eq!(parse_fill(&bad), Err(WireError::BadQuantity("x".into())));
    assert_eq!(parse_status(&bad), Err(WireError::BadQuantity("x".into())));
}

#[test]
fn a_place_request_named_by_its_id_encodes_that_id() {
    // The id is the only field the tracker keys on, so a request that dropped it
    // would address a different order than the one the client believes it sent.
    let request = place_request(ID, &proto::Contract::default(), &proto::Order::default());
    let decoded = proto::PlaceOrderRequest::decode_from_slice(&request.encode_to_vec())
        .expect("decoding an encoded PlaceOrderRequest");
    assert_eq!(decoded.order_id, Some(7));
}

#[test]
fn a_cancel_request_named_by_its_id_encodes_that_id() {
    let request = cancel_request(ID);
    let decoded = proto::CancelOrderRequest::decode_from_slice(&request.encode_to_vec())
        .expect("decoding an encoded CancelOrderRequest");
    assert_eq!(decoded.order_id, Some(7));
}

#[test]
fn only_the_client_set_phases_are_ones_the_client_writes() {
    assert!(Phase::PendingSubmit.is_client_set());
    assert!(Phase::PendingCancel.is_client_set());
    for wire in [
        Phase::ApiPending,
        Phase::PreSubmitted,
        Phase::Submitted,
        Phase::Cancelled,
        Phase::ApiCancelled,
        Phase::Filled,
        Phase::Inactive,
        Phase::Unknown,
    ] {
        assert!(!wire.is_client_set(), "{wire:?} comes from the wire");
    }
}

#[test]
fn a_reconnect_replays_the_phase_the_order_holds() {
    // The replay is what the client sends itself after the socket drops, so each
    // phase an order can sit in has to name the status that phase means.
    let mut order = order();
    assert_eq!(
        order.snapshot(),
        Some((Phase::PendingSubmit, Shares::ZERO, TOTAL))
    );

    apply(&mut order, &status(Phase::Submitted, 4));
    assert_eq!(
        order.snapshot(),
        Some((Phase::Submitted, Shares::new(4), Shares::new(6)))
    );

    order.request_cancel().expect("cancel is legal while live");
    assert_eq!(
        order.snapshot(),
        Some((Phase::PendingCancel, Shares::new(4), Shares::new(6)))
    );

    apply(&mut order, &status(Phase::Filled, 10));
    assert_eq!(order.snapshot(), Some((Phase::Filled, TOTAL, Shares::ZERO)));
}

#[test]
fn a_rejection_has_no_status_to_replay() {
    // A rejection arrives as an error, so IB answers a reconnect with nothing
    // rather than with a status the client never saw.
    let mut order = order();
    apply(
        &mut order,
        &Report::Error {
            order_id: Some(ID),
            code: 201,
            message: "rejected".into(),
        },
    );
    assert_eq!(order.snapshot(), None);
}

#[test]
fn every_phase_names_the_wire_status_it_replays() {
    assert_eq!(
        TrackedPhase::PendingSubmit.as_phase(),
        Some(Phase::PendingSubmit)
    );
    assert_eq!(
        TrackedPhase::PendingCancel.as_phase(),
        Some(Phase::PendingCancel)
    );
    for live in [
        LivePhase::ApiPending,
        LivePhase::PreSubmitted,
        LivePhase::Submitted,
        LivePhase::Inactive,
    ] {
        assert_eq!(TrackedPhase::Live(live).as_phase(), Some(live.as_phase()));
    }
    assert_eq!(
        TrackedPhase::Done(Outcome::Filled).as_phase(),
        Some(Phase::Filled)
    );
    assert_eq!(
        TrackedPhase::Done(Outcome::Cancelled).as_phase(),
        Some(Phase::Cancelled)
    );
    assert_eq!(TrackedPhase::Done(Outcome::Rejected).as_phase(), None);
}
