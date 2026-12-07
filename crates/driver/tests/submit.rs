// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! Only the orders an approval released reach the venue, and only when
//! [`next_action`] says to send them.

use std::collections::BTreeMap;

use driver::{Approval, Decision, Fill, Loaded, Submitted, Unsent, Venue, decide, submit};
use machine::{Machine, Report, StepRequest, Tape};
use trading_core::{
    AccountSnapshot, Breaker, CivilDate, ContractSpec, Instrument, Intent, OrderTag, Planned,
    Reason, Session, Side, Specs, TargetWeights, Work,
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

fn book(nav: f64, cash: f64, positions: &[(&str, f64)], prices: &[(&str, f64)]) -> AccountSnapshot {
    AccountSnapshot::new(
        nav,
        cash,
        positions
            .iter()
            .map(|(symbol, quantity)| (name(symbol), *quantity)),
        prices.iter().map(|(symbol, price)| (name(symbol), *price)),
    )
    .expect("snapshot validates")
}

const fn session(index: u32, month: u8, day: u8) -> Session {
    Session {
        index,
        date: CivilDate {
            year: 2026,
            month,
            day,
        },
    }
}

fn path_of(len: usize, drift: f64) -> Vec<f64> {
    (0..len)
        .map(|t| {
            let x = f64::from(u32::try_from(t).unwrap_or(u32::MAX));
            100.0 * 0.02f64.mul_add((x * 0.37).sin(), drift * x).exp()
        })
        .collect()
}

fn step<'a>(
    machine: &mut Machine,
    index: u32,
    month: u8,
    day: u8,
    account: &'a AccountSnapshot,
    tapes: &'a [Tape<'a>],
) -> Report {
    machine
        .step(&StepRequest {
            session: session(index, month, day),
            next_session: None,
            account,
            tapes,
            pending: &[],
        })
        .expect("session applies")
}

/// The machine's rolling turnover, summed from the ring it exports.
fn turnover(machine: &Machine) -> f64 {
    machine.export().memory.turnover.iter().sum()
}

/// What one session decided, with the machine it was stepped on.
struct Stepped {
    machine: Machine,
    report: Report,
    nav: f64,
}

impl Stepped {
    fn loaded(&self, unsent: Unsent) -> Loaded {
        Loaded {
            machine: self.machine.clone(),
            unsent,
            live: None,
        }
    }
}

/// Session zero on a funded flat book: the plan buys `AAA`.
fn buying() -> Stepped {
    let universe = vec![name("AAA")];
    let mut machine = Machine::conservative(equity(&["AAA"]), universe.clone());
    let closes = path_of(400, 0.002);
    let price = *closes.last().expect("tape");
    let account = book(1_000_000.0, 1_000_000.0, &[], &[("AAA", price)]);
    let tapes = [Tape {
        instrument: &universe[0],
        closes: &closes,
    }];
    let report = step(&mut machine, 0, 3, 2, &account, &tapes);
    assert_eq!(report.orders[0].side, Side::Buy, "the fixture buys");
    Stepped {
        machine,
        report,
        nav: account.nav,
    }
}

/// Session one after a gap through the drawdown breaker. The plan buys to
/// close a short, and `record_submitted` would move the breaker to
/// `ExitPending`, which makes whether it ran observable.
fn flattening() -> Stepped {
    let universe = vec![name("AAA")];
    let mut machine = Machine::conservative(equity(&["AAA"]), universe.clone());
    let closes = path_of(400, 0.002);
    let tapes = [Tape {
        instrument: &universe[0],
        closes: &closes,
    }];
    let peak = book(1_000_000.0, 1_000_000.0, &[], &[("AAA", 100.0)]);
    step(&mut machine, 0, 2, 2, &peak, &tapes);

    let gap = book(890_000.0, 890_000.0, &[("AAA", -10.0)], &[("AAA", 100.0)]);
    let report = step(&mut machine, 1, 3, 2, &gap, &tapes);
    assert_eq!(report.decision.reason, Reason::Breaker);
    assert_eq!(machine.breaker(), Breaker::Armed, "step defers the move");
    assert_eq!(report.orders[0].side, Side::Buy, "closing a short buys");
    Stepped {
        machine,
        report,
        nav: gap.nav,
    }
}

/// The record a person would approve: the report's own list, for its index.
fn approved(session: &Stepped) -> Loaded {
    let pending = session.loaded(Unsent::pending(&session.report));
    let unsent = decide(
        &pending,
        Decision::Approve {
            index: session.machine.export().index.expect("stepped"),
            orders: pending.unsent.orders.clone(),
        },
    )
    .expect("the report's own list approves");
    assert_eq!(unsent.approval, Approval::Approved);
    session.loaded(unsent)
}

/// One call the venue saw, in the order it saw them.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Call {
    Cancel(OrderTag),
    Place(Instrument),
}

/// A venue that logs every call and answers from a book the test sets.
#[derive(Default)]
struct Fake {
    /// Every call in order, so a test can see a cancel precede a place.
    calls: Vec<Call>,
    /// Every order handed to `place`, refused ones included.
    placed: Vec<Planned>,
    /// Every tag handed to `cancel`.
    cancelled: Vec<OrderTag>,
    /// The state `work` answers for a tag.
    work: BTreeMap<OrderTag, Work>,
    /// Fills `fills` hands out once.
    fills: Vec<Fill>,
    /// The next `place` is refused with this error.
    refuse: Option<&'static str>,
    /// The next `cancel` is refused with this error.
    refuse_cancel: Option<&'static str>,
    /// The tag `place` hands out next.
    next: u64,
}

impl Fake {
    fn answering(tag: OrderTag, work: Work) -> Self {
        let mut fake = Self::default();
        fake.work.insert(tag, work);
        fake
    }
}

impl Venue for Fake {
    type Error = &'static str;

    fn place(&mut self, order: &Planned) -> Result<OrderTag, Self::Error> {
        self.placed.push(order.clone());
        self.calls.push(Call::Place(order.instrument.clone()));
        if let Some(error) = self.refuse.take() {
            return Err(error);
        }
        let tag = OrderTag::new(self.next);
        self.next += 1;
        self.work.insert(tag, Work::Working);
        Ok(tag)
    }

    fn cancel(&mut self, tag: OrderTag) -> Result<(), Self::Error> {
        self.cancelled.push(tag);
        self.calls.push(Call::Cancel(tag));
        if let Some(error) = self.refuse_cancel.take() {
            return Err(error);
        }
        self.work.insert(tag, Work::Cancelled);
        Ok(())
    }

    fn work(&mut self, tag: OrderTag) -> Option<Work> {
        self.work.get(&tag).copied()
    }

    fn fills(&mut self) -> Vec<Fill> {
        std::mem::take(&mut self.fills)
    }
}

/// An intent already holding `tags`, on the report's target.
fn with_tags(session: &Stepped, tags: &[OrderTag]) -> Intent {
    let mut intent = Intent::begin(session.report.decision.weights.clone());
    intent.record_submitted(tags.iter().copied());
    intent
}

#[test]
fn an_approved_buy_places_one_order_and_moves_the_breaker_once() {
    let mut session = flattening();
    let loaded = approved(&session);
    let order = session.report.orders[0].clone();
    let mut venue = Fake::default();
    let mut live = None;

    let submitted = submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the venue accepts");

    assert_eq!(venue.placed.len(), 1, "one approved order, one place");
    assert_eq!(venue.placed[0].side, order.side);
    assert_eq!(venue.placed[0].instrument, order.instrument);
    assert_eq!(venue.placed[0].quantity.to_bits(), order.quantity.to_bits());
    assert_eq!(submitted.placed, vec![OrderTag::new(0)]);
    assert_eq!(
        session.machine.breaker(),
        Breaker::ExitPending,
        "record_submitted ran with the decision's reason"
    );
    assert_eq!(
        session.machine.export().index,
        Some(1),
        "a send is not a session"
    );
    let intent = live.expect("a send starts the live intent");
    assert_eq!(intent.tags(), &[OrderTag::new(0)]);
    assert_eq!(intent.weights(), &session.report.decision.weights);
}

#[test]
fn a_working_tag_turns_the_same_buy_into_a_wait() {
    let session = flattening();
    let loaded = approved(&session);
    let mut live = Some(with_tags(&session, &[OrderTag::new(7)]));
    let mut venue = Fake::answering(OrderTag::new(7), Work::Working);
    let mut machine = session.machine.clone();

    let submitted = submit(
        &mut machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the book reads");

    assert!(venue.placed.is_empty(), "Await sends nothing");
    assert_eq!(
        submitted,
        Submitted::default(),
        "no order, no cancel, no fill"
    );
    assert_eq!(
        machine.breaker(),
        Breaker::Armed,
        "record_submitted did not run"
    );
}

#[test]
fn a_tag_the_venue_does_not_hold_blocks_the_new_send() {
    let session = flattening();
    let loaded = approved(&session);
    let mut live = Some(with_tags(&session, &[OrderTag::new(7)]));
    let mut venue = Fake::default();
    let mut machine = session.machine.clone();

    let submitted = submit(
        &mut machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("an unknown state is a wait, not a stop");

    assert!(venue.placed.is_empty(), "nothing is placed over an unknown");
    assert!(
        venue.cancelled.is_empty(),
        "an unchanged target waits instead of cancelling"
    );
    assert_eq!(submitted.placed, [], "nothing goes out");
    assert_eq!(
        submitted.unconfirmed,
        vec![OrderTag::new(7)],
        "the unconfirmed tag is reported, not silently waited on"
    );
    assert_eq!(
        machine.breaker(),
        Breaker::Armed,
        "record_submitted did not run"
    );
    assert_eq!(
        session.machine.breaker(),
        Breaker::Armed,
        "the intent is not declared done on no evidence"
    );
    assert_eq!(
        live.expect("the intent stays").tags(),
        &[OrderTag::new(7)],
        "the unheld tag is still the live intent"
    );
}

#[test]
fn an_approval_that_names_other_orders_than_the_report_sends_nothing() {
    let mut session = buying();
    let loaded = approved(&session);
    // The approval went to a report whose order was a different size, so the
    // record is not this session's and must not become a wire order.
    session.report.orders[0].quantity *= 2.0;
    let mut live = None;
    let mut venue = Fake::default();
    let mut machine = session.machine.clone();

    let refusal = submit(
        &mut machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect_err("the record is not the report's");

    assert!(
        matches!(refusal, driver::SubmitError::Orders),
        "the approval does not describe the order that would go out"
    );
    assert!(
        venue.placed.is_empty(),
        "nothing is sent for a stale record"
    );
}

#[test]
fn a_submit_extends_the_intent_it_already_holds() {
    let mut session = buying();
    let loaded = approved(&session);
    // The old order ended without filling, so `next_action` retries the same
    // target rather than replacing it.
    let mut live = Some(with_tags(&session, &[OrderTag::new(7)]));
    let mut venue = Fake::answering(OrderTag::new(7), Work::Cancelled);

    submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the book reads");

    assert!(venue.cancelled.is_empty(), "a retry cancels nothing");
    assert_eq!(venue.placed.len(), 1, "the retry places the order");
    assert_eq!(
        live.expect("the retry is live").tags(),
        &[OrderTag::new(7), OrderTag::new(0)],
        "a Submit adds its tags and keeps the ended one it was given"
    );
}

#[test]
fn a_replace_cancels_the_working_tag_before_it_places_the_new_batch() {
    let mut session = buying();
    let loaded = approved(&session);
    // The next plan moves the target while the old order still works, so that
    // order has to go before the new batch arrives.
    session.report.decision.weights =
        TargetWeights::new([(name("AAA"), 0.1)]).expect("weights validate");
    let held = TargetWeights::new([(name("AAA"), 0.2)]).expect("weights validate");
    let mut live = Some({
        let mut intent = Intent::begin(held);
        intent.record_submitted([OrderTag::new(7)]);
        intent
    });
    let mut venue = Fake::answering(OrderTag::new(7), Work::Working);

    let submitted = submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the book reads");

    assert_eq!(venue.cancelled, vec![OrderTag::new(7)]);
    assert_eq!(venue.placed.len(), 1, "the approved order still goes out");
    assert_eq!(submitted.cancelled, vec![OrderTag::new(7)]);
    assert_eq!(
        venue.calls,
        [Call::Cancel(OrderTag::new(7)), Call::Place(name("AAA")),],
        "the cancel reached the venue before the place, for the approved name"
    );
    assert_eq!(
        live.expect("the new batch is live").tags(),
        &[OrderTag::new(0)],
        "the cancelled tag left the intent"
    );
}

#[test]
fn a_venue_that_answers_unknown_is_reported_the_same_as_a_missing_tag() {
    // The adapter's other spelling of the same state. `Client::work` answers
    // `Some(Work::Unknown)` for a phase it cannot read, so a tag in that state
    // must be reported as unconfirmed, not dropped and left silent.
    let session = flattening();
    let loaded = approved(&session);
    let mut live = Some(with_tags(&session, &[OrderTag::new(7)]));
    let mut venue = Fake::answering(OrderTag::new(7), Work::Unknown);
    let mut machine = session.machine.clone();

    let submitted = submit(
        &mut machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("an unknown state is a wait, not a stop");

    assert!(venue.placed.is_empty(), "nothing is placed over an unknown");
    assert_eq!(submitted.placed, [], "nothing goes out");
    assert_eq!(
        submitted.unconfirmed,
        vec![OrderTag::new(7)],
        "an answer of `Work::Unknown` is still unconfirmed"
    );
}

#[test]
fn a_replace_cancels_a_tag_the_venue_cannot_confirm() {
    // The restart case with a moved target. The venue knows nothing about the
    // tag, and because an unknown tag may still fill it must be cancelled
    // before the new batch goes out, not silently waited on.
    let mut session = buying();
    let loaded = approved(&session);
    session.report.decision.weights =
        TargetWeights::new([(name("AAA"), 0.1)]).expect("weights validate");
    let held = TargetWeights::new([(name("AAA"), 0.2)]).expect("weights validate");
    let mut live = Some({
        let mut intent = Intent::begin(held);
        intent.record_submitted([OrderTag::new(7)]);
        intent
    });
    let mut venue = Fake::default();

    let submitted = submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("an unconfirmed tag is replaced, not a halt");

    assert_eq!(
        venue.cancelled,
        vec![OrderTag::new(7)],
        "the tag is cancelled"
    );
    assert_eq!(venue.placed.len(), 1, "the new batch goes out");
    assert_eq!(submitted.cancelled, vec![OrderTag::new(7)]);
    assert!(
        submitted.unconfirmed.is_empty(),
        "the cancel resolved the tag, so nothing is still unconfirmed"
    );
    assert_eq!(
        live.expect("the new batch is live").tags(),
        &[OrderTag::new(0)],
        "the cancelled tag left the intent"
    );
}

#[test]
fn a_refused_cancel_places_nothing_and_leaves_the_intent_alone() {
    let mut session = buying();
    let loaded = approved(&session);
    session.report.decision.weights =
        TargetWeights::new([(name("AAA"), 0.1)]).expect("weights validate");
    let held = TargetWeights::new([(name("AAA"), 0.2)]).expect("weights validate");
    let intent = {
        let mut intent = Intent::begin(held);
        intent.record_submitted([OrderTag::new(7)]);
        intent
    };
    let mut live = Some(intent.clone());
    let mut venue = Fake {
        refuse_cancel: Some("cancel refused"),
        ..Fake::answering(OrderTag::new(7), Work::Working)
    };

    let refusal = submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect_err("the venue refused the cancel");

    assert!(matches!(
        refusal,
        driver::SubmitError::Venue("cancel refused")
    ));
    assert_eq!(venue.cancelled, vec![OrderTag::new(7)]);
    assert!(venue.placed.is_empty(), "a refused cancel places nothing");
    assert_eq!(live, Some(intent), "the caller's intent is unchanged");
}

#[test]
fn a_refused_place_leaves_the_breaker_where_the_step_left_it() {
    let mut session = flattening();
    let loaded = approved(&session);
    let mut live = None;
    let mut venue = Fake {
        refuse: Some("risk"),
        ..Fake::default()
    };

    let refusal = submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect_err("the venue refused");

    assert!(
        matches!(refusal, driver::SubmitError::Venue("risk")),
        "a refusal is the venue's"
    );
    assert_eq!(venue.placed.len(), 1, "the refused order was attempted");
    assert_eq!(
        session.machine.breaker(),
        Breaker::Armed,
        "no tag came back, so record_submitted did not run"
    );
    assert!(live.is_none(), "no accepted tag, so no live intent");
}

#[test]
fn a_done_intent_reconciles_the_breaker_and_starts_over() {
    let mut session = flattening();
    let loaded = approved(&session);
    let mut live = Some(with_tags(&session, &[OrderTag::new(7)]));
    let mut venue = Fake::answering(OrderTag::new(7), Work::Filled);

    let submitted = submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the book reads");

    assert_eq!(submitted, Submitted::default(), "Done sends nothing");
    assert_eq!(
        session.machine.breaker(),
        Breaker::Cooldown {
            left: machine::BREAKER_COOLDOWN_SESSIONS
        },
        "record_reconciled ran with the decision's reason"
    );
    assert!(
        live.is_none(),
        "a retired intent does not answer Done forever"
    );
}

#[test]
fn a_fill_is_recorded_once_against_the_session_nav() {
    let mut session = buying();
    let loaded = approved(&session);
    let notional = 12_345.0;
    let mut venue = Fake::answering(OrderTag::new(0), Work::Working);
    venue.fills.push(Fill {
        tag: OrderTag::new(0),
        notional,
    });
    let mut live = Some(with_tags(&session, &[OrderTag::new(0)]));

    let submitted = submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the book reads");

    assert_eq!(submitted.fills, 1);
    assert_eq!(
        turnover(&session.machine).to_bits(),
        (notional / session.nav).to_bits(),
        "one fill, at the session NAV"
    );

    // The venue hands each fill out once.
    submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the book reads");
    assert_eq!(
        turnover(&session.machine).to_bits(),
        (notional / session.nav).to_bits(),
        "a drained fill is not recorded twice"
    );
}

#[test]
fn a_pending_or_rejected_record_sends_nothing() {
    let mut session = buying();
    let pending = session.loaded(Unsent::pending(&session.report));

    let mut live = None;
    let mut venue = Fake::default();
    let submitted = submit(
        &mut session.machine,
        &mut live,
        &pending,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("a pending record sends nothing");
    assert_eq!(submitted, Submitted::default());
    assert!(venue.placed.is_empty(), "pending releases no order");
    assert!(live.is_none());

    let rejected = decide(
        &pending,
        Decision::Reject {
            index: session.machine.export().index.expect("stepped"),
        },
    )
    .expect("a rejection applies");
    assert_eq!(rejected.approval, Approval::Rejected);
    let rejected = session.loaded(rejected);
    let mut live = None;
    let mut venue = Fake::default();
    let submitted = submit(
        &mut session.machine,
        &mut live,
        &rejected,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("a rejected record sends nothing");
    assert_eq!(submitted, Submitted::default());
    assert!(venue.placed.is_empty(), "a rejection releases no order");
    assert!(live.is_none());
}
