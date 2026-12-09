// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! Only the orders an approval released reach the venue, and only when
//! [`next_action`] says to send them.

use std::collections::BTreeMap;

use driver::{
    Approval, Decision, FillBaseline, FillReading, LiveIntent, Loaded, Submitted, Unsent, Venue,
    decide, submit,
};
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

/// The notional between two cumulative readings, spelled as the ticket writes
/// it.
///
/// The plain subtract-and-multiply is the point: a reader can check
/// `new_filled * new_avg - old_filled * old_avg` against the ticket, which a
/// fused multiply-add would hide.
#[allow(clippy::suboptimal_flops)]
fn notional(new_filled: f64, new_avg: f64, old_filled: f64, old_avg: f64) -> f64 {
    new_filled * new_avg - old_filled * old_avg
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
    /// Readings `readings` hands out once.
    readings: Vec<FillReading>,
    /// Readings `readings` hands out only before `work` has been asked anything.
    ///
    /// `survey` calls `work` once per held tag and runs between the two drains,
    /// so a reading placed here is visible to the top drain alone. That is what
    /// pins a `Submit` booking from the top drain: delete it and the reading is
    /// gone before the second drain runs.
    before_survey: Vec<FillReading>,
    /// Every `work` call this venue saw.
    works: usize,
    /// Statuses a cancel's wait delivers, keyed by order and delivered at that
    /// order's own cancel. A later status for a tag replaces an earlier one,
    /// the way `Client`'s `fills` buffer does.
    during_cancel: BTreeMap<OrderTag, FillReading>,
    /// Every reading this venue handed out, in delivery order, so a test can see
    /// what reached a drain.
    delivered: Vec<FillReading>,
    /// The next `place` is refused with this error.
    refuse: Option<&'static str>,
    /// `place` refuses the attempt at this zero-based index, and no other.
    refuse_at: Option<usize>,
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
        let attempt = self.placed.len() - 1;
        let refused = self.refuse_at.is_none_or(|at| at == attempt);
        if refused && let Some(error) = self.refuse.take() {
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
        // The wait reads what the venue reported for this order while it ran.
        if let Some(reading) = self.during_cancel.remove(&tag) {
            self.readings.push(reading);
        }
        Ok(())
    }

    fn work(&mut self, tag: OrderTag) -> Option<Work> {
        self.works += 1;
        self.work.get(&tag).copied()
    }

    fn readings(&mut self) -> Vec<FillReading> {
        let mut taken = std::mem::take(&mut self.readings);
        if self.works == 0 {
            taken.append(&mut self.before_survey);
        }
        self.delivered.extend(taken.iter().copied());
        taken
    }
}

/// An intent already holding `tags`, on the report's target.
fn with_tags(session: &Stepped, tags: &[OrderTag]) -> LiveIntent {
    let mut intent = Intent::begin(session.report.decision.weights.clone());
    intent.record_submitted(tags.iter().copied());
    LiveIntent {
        intent,
        baselines: BTreeMap::new(),
    }
}

/// The live intent's tags, for the assertions that only care about those.
fn tags_of(live: Option<&LiveIntent>) -> Vec<OrderTag> {
    live.map_or_else(Vec::new, |live| live.intent.tags().to_vec())
}

/// Session zero on a funded flat book with two names: the plan buys `AAA` and
/// `BBB`, so the send has a second order after the first.
fn buying_two() -> Stepped {
    let universe = vec![name("AAA"), name("BBB")];
    let mut machine = Machine::conservative(equity(&["AAA", "BBB"]), universe.clone());
    let closes = path_of(400, 0.002);
    let price = *closes.last().expect("tape");
    let account = book(
        1_000_000.0,
        1_000_000.0,
        &[],
        &[("AAA", price), ("BBB", price)],
    );
    let tapes: Vec<Tape<'_>> = universe
        .iter()
        .map(|instrument| Tape {
            instrument,
            closes: &closes,
        })
        .collect();
    let report = step(&mut machine, 0, 3, 2, &account, &tapes);
    assert_eq!(report.orders.len(), 2, "the fixture buys two names");
    assert!(report.orders.iter().all(|order| order.side == Side::Buy));
    Stepped {
        machine,
        report,
        nav: account.nav,
    }
}

#[test]
fn a_refused_second_place_keeps_the_tag_the_venue_accepted() {
    // The first order reached the wire and the second did not. The intent has
    // to say so, or the retry places the first one twice.
    let mut session = buying_two();
    let loaded = approved(&session);
    let mut live = None;
    let mut venue = Fake {
        refuse_at: Some(1),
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
    .expect_err("the venue refused the second order");

    assert!(
        matches!(refusal, driver::SubmitError::Venue("risk")),
        "the refusal is the venue's"
    );
    assert_eq!(venue.placed.len(), 2, "the first order was attempted too");
    assert_eq!(
        live.expect("the accepted tag is live").intent.tags(),
        &[OrderTag::new(0)],
        "the wire changed, so the intent says the first order is out"
    );
}

#[test]
fn an_approved_buy_places_one_order_and_moves_the_breaker_once() {
    let mut session = flattening();
    let loaded = approved(&session);
    let order = session.report.orders[0].clone();
    let mut venue = Fake::default();
    let mut live = None;
    let before = next_slot(&session.machine);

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
    let intent = live.expect("a send starts the live intent").intent;
    assert_eq!(intent.tags(), &[OrderTag::new(0)]);
    assert_eq!(intent.weights(), &session.report.decision.weights);
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "a send that places still spends one slot"
    );
}

#[test]
fn a_working_tag_turns_the_same_buy_into_a_wait() {
    let session = flattening();
    let loaded = approved(&session);
    let mut live = Some(with_tags(&session, &[OrderTag::new(7)]));
    let mut venue = Fake::answering(OrderTag::new(7), Work::Working);
    let mut machine = session.machine.clone();
    let before = next_slot(&machine);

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
        next_slot(&machine),
        before + 1,
        "an Await still spends its one session slot"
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
        tags_of(live.as_ref()),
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
    assert!(
        live.is_none(),
        "a refusal with no intent in hand does not invent an empty one"
    );
}

#[test]
fn a_submit_extends_the_intent_it_already_holds() {
    let mut session = buying();
    let loaded = approved(&session);
    // The old order ended without filling, so `next_action` retries the same
    // target rather than replacing it.
    let tag = OrderTag::new(7);
    let mut live = Some(LiveIntent {
        baselines: BTreeMap::from([(
            tag,
            FillBaseline {
                shares: 100,
                price: 10.0,
            },
        )]),
        ..with_tags(&session, &[tag])
    });
    let mut venue = Fake::answering(tag, Work::Cancelled);
    // This reading is gone before `survey` runs, so only the top drain can see
    // it. Deleting that drain loses the reading rather than handing it to the
    // second one, which is what a plain `readings` fixture would do.
    venue.before_survey.push(FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });
    let before = next_slot(&session.machine);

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
        tags_of(live.as_ref()),
        &[tag, OrderTag::new(0)],
        "a Submit adds its tags and keeps the ended one it was given"
    );
    assert_eq!(
        turnover(&session.machine).to_bits(),
        (notional(150.0, 12.0, 100.0, 10.0) / session.nav).to_bits(),
        "the reading books, whichever drain took it"
    );
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "a Submit spends its one slot"
    );
}

#[test]
fn a_replace_cancels_the_working_tag_before_it_places_the_new_batch() {
    // A replace whose wait reports nothing: the second drain takes an empty
    // buffer and the call still spends exactly one slot.
    let mut session = buying();
    let loaded = approved(&session);
    // The next plan moves the target while the old order still works, so that
    // order has to go before the new batch arrives.
    session.report.decision.weights =
        TargetWeights::new([(name("AAA"), 0.1)]).expect("weights validate");
    let held = TargetWeights::new([(name("AAA"), 0.2)]).expect("weights validate");
    let mut intent = Intent::begin(held);
    intent.record_submitted([OrderTag::new(7)]);
    let mut live = Some(LiveIntent {
        intent,
        baselines: BTreeMap::new(),
    });
    let mut venue = Fake::answering(OrderTag::new(7), Work::Working);
    let before = next_slot(&session.machine);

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
        tags_of(live.as_ref()),
        &[OrderTag::new(0)],
        "the cancelled tag left the intent"
    );
    assert_eq!(
        turnover(&session.machine).to_bits(),
        0.0f64.to_bits(),
        "a quiet cancel wait reports no notional"
    );
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "a replace with a quiet wait still spends its one slot"
    );
}

#[test]
fn a_cancels_wait_fill_books_in_the_session_that_ran_the_cancel() {
    // A cancel waits for its order to end, so the status that carries the last
    // partial fill arrives during the wait, after the top drain. The tag leaves
    // the intent with that cancel, so a later drain skips the reading; the
    // session that cancelled is the only one that can book it.
    let mut session = buying();
    let loaded = approved(&session);
    session.report.decision.weights =
        TargetWeights::new([(name("AAA"), 0.1)]).expect("weights validate");
    let tag = OrderTag::new(7);
    let mut intent = Intent::begin(TargetWeights::new([(name("AAA"), 0.2)]).expect("weights"));
    intent.record_submitted([tag]);
    let mut live = Some(LiveIntent {
        intent,
        baselines: BTreeMap::from([(
            tag,
            FillBaseline {
                shares: 100,
                price: 10.0,
            },
        )]),
    });
    let mut venue = Fake::answering(tag, Work::Working);
    venue.during_cancel.insert(
        tag,
        FillReading {
            tag,
            filled: 150,
            average: Some(12.0),
        },
    );
    let before = next_slot(&session.machine);

    submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the book reads");

    let expected = notional(150.0, 12.0, 100.0, 10.0) / session.nav;
    assert_eq!(
        turnover(&session.machine).to_bits(),
        expected.to_bits(),
        "the fill reported during the cancel wait is in the slot"
    );
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "both drains of one call spend one slot"
    );
    assert_eq!(
        tags_of(live.as_ref()),
        &[OrderTag::new(0)],
        "the cancelled tag left the intent"
    );
    assert!(
        !live
            .as_ref()
            .expect("the intent stays")
            .baselines
            .contains_key(&tag),
        "the cancelled tag's baseline left with it"
    );

    // The next session sees the same cumulative status. The tag is no longer
    // held, so it is not this intent's to book.
    let mut second = session.machine.clone();
    let before = turnover(&second);
    let mut venue = Fake::answering(OrderTag::new(0), Work::Working);
    venue.readings.push(FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });
    submit(
        &mut second,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the book reads");
    assert_eq!(
        turnover(&second).to_bits(),
        before.to_bits(),
        "the next session adds nothing for the cancelled tag"
    );
}

#[test]
fn an_unpriced_reading_leaves_the_baseline_where_it_was() {
    // IB reports `avgFillPrice` as zero whenever nothing has filled, so "no
    // price" arrives both absent and as `0.0`. Neither may move a baseline: a
    // zero-priced reading accepted over the zero baseline a placement writes
    // would store its share count at price zero, and the next priced status
    // would then measure from a count no notional ever covered.
    //
    // The retry keeps the tag in the intent, so the baseline survives the call.
    // On a cancel the tag leaves and `baselines.retain` drops it whatever the
    // drain decided, which hides the answer. The baseline is the observable, so
    // the reading is over the zero baseline rather than the priced one: over a
    // positive baseline a zero price yields a negative increment and the
    // negative check would reject it for the wrong reason.
    for (label, average) in [("absent", None), ("zero", Some(0.0))] {
        let mut session = buying();
        let loaded = approved(&session);
        let tag = OrderTag::new(7);
        let mut intent = Intent::begin(session.report.decision.weights.clone());
        intent.record_submitted([tag]);
        let mut live = Some(LiveIntent {
            intent,
            baselines: BTreeMap::from([(
                tag,
                FillBaseline {
                    shares: 0,
                    price: 0.0,
                },
            )]),
        });
        let mut venue = Fake::answering(tag, Work::Cancelled);
        venue.readings.push(FillReading {
            tag,
            filled: 200,
            average,
        });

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
            0.0f64.to_bits(),
            "{label}: an unpriced reading books nothing"
        );
        assert_eq!(
            live.as_ref().expect("the intent stays").baselines.get(&tag),
            Some(&FillBaseline {
                shares: 0,
                price: 0.0
            }),
            "{label}: the unpriced reading left the baseline where it was"
        );
    }
}

#[test]
fn a_cancels_wait_books_the_one_status_its_buffer_kept() {
    // The adapter keeps one cumulative status per order, so a terminal frame
    // replaces the partial before the driver sees either. This pins the
    // driver's half of that: when one reading survives, it books once from the
    // baseline. `two_cumulative_statuses_in_one_session_book_one_slot` covers
    // the other half, where a drain is handed two entries for one tag.
    let mut session = buying();
    let loaded = approved(&session);
    session.report.decision.weights =
        TargetWeights::new([(name("AAA"), 0.1)]).expect("weights validate");
    let tag = OrderTag::new(7);
    let mut intent = Intent::begin(TargetWeights::new([(name("AAA"), 0.2)]).expect("weights"));
    intent.record_submitted([tag]);
    let mut live = Some(LiveIntent {
        intent,
        baselines: BTreeMap::from([(
            tag,
            FillBaseline {
                shares: 100,
                price: 10.0,
            },
        )]),
    });
    let mut venue = Fake::answering(tag, Work::Working);
    // The partial the wait read first, then the terminal status for the same
    // order. Both name one tag, so the fixture keeps one, as the buffer does.
    for reading in [
        FillReading {
            tag,
            filled: 120,
            average: Some(11.0),
        },
        FillReading {
            tag,
            filled: 150,
            average: Some(12.0),
        },
    ] {
        venue.during_cancel.insert(reading.tag, reading);
    }

    submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the book reads");

    assert!(
        venue.during_cancel.is_empty(),
        "the wait's status reached the drain and left the buffer"
    );
    assert_eq!(
        venue.delivered,
        [FillReading {
            tag,
            filled: 150,
            average: Some(12.0)
        }],
        "one tag in the buffer reaches a drain as one reading"
    );
    assert_eq!(
        turnover(&session.machine).to_bits(),
        (notional(150.0, 12.0, 100.0, 10.0) / session.nav).to_bits(),
        "the surviving status books from the baseline, not the partial"
    );
}

#[test]
fn a_fill_before_and_during_the_cancel_wait_sum_into_one_slot() {
    // One status comes with the top drain and another during the wait. Both
    // increments belong to the same session and share its one slot.
    let mut session = buying();
    let loaded = approved(&session);
    session.report.decision.weights =
        TargetWeights::new([(name("AAA"), 0.1)]).expect("weights validate");
    let tag = OrderTag::new(7);
    let mut intent = Intent::begin(TargetWeights::new([(name("AAA"), 0.2)]).expect("weights"));
    intent.record_submitted([tag]);
    let mut live = Some(LiveIntent {
        intent,
        baselines: BTreeMap::from([(
            tag,
            FillBaseline {
                shares: 100,
                price: 10.0,
            },
        )]),
    });
    let mut venue = Fake::answering(tag, Work::Working);
    venue.readings.push(FillReading {
        tag,
        filled: 120,
        average: Some(11.0),
    });
    venue.during_cancel.insert(
        tag,
        FillReading {
            tag,
            filled: 150,
            average: Some(12.0),
        },
    );
    let before = next_slot(&session.machine);

    submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the book reads");

    let expected =
        (notional(120.0, 11.0, 100.0, 10.0) + notional(150.0, 12.0, 120.0, 11.0)) / session.nav;
    assert_eq!(
        turnover(&session.machine).to_bits(),
        expected.to_bits(),
        "both statuses' increments are in the one slot, added together"
    );
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "two drains of one call still spend one slot"
    );
}

#[test]
fn a_refused_place_after_a_cancel_wait_still_books_that_increment() {
    // The wait's increment and the refused place land in the same call. The
    // ring must take the wait's notional, and the baselines the drain measured
    // over have to come back with the intent the cancel already changed.
    let mut session = buying();
    let loaded = approved(&session);
    session.report.decision.weights =
        TargetWeights::new([(name("AAA"), 0.1)]).expect("weights validate");
    let tag = OrderTag::new(7);
    let mut intent = Intent::begin(TargetWeights::new([(name("AAA"), 0.2)]).expect("weights"));
    intent.record_submitted([tag]);
    let mut live = Some(LiveIntent {
        intent,
        baselines: BTreeMap::from([(
            tag,
            FillBaseline {
                shares: 100,
                price: 10.0,
            },
        )]),
    });
    let mut venue = Fake {
        refuse: Some("risk"),
        ..Fake::answering(tag, Work::Working)
    };
    venue.during_cancel.insert(
        tag,
        FillReading {
            tag,
            filled: 150,
            average: Some(12.0),
        },
    );
    let before = next_slot(&session.machine);

    let refusal = submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect_err("the venue refused the replacement");

    assert!(matches!(refusal, driver::SubmitError::Venue("risk")));
    assert_eq!(
        turnover(&session.machine).to_bits(),
        (notional(150.0, 12.0, 100.0, 10.0) / session.nav).to_bits(),
        "the wait's increment is booked even though the place was refused"
    );
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "two drains and a refusal still spend one slot"
    );
    // The cancel resolved the tag, so it left the intent; its baseline left
    // with it, so a later drain cannot book the same status again.
    assert!(
        !live
            .as_ref()
            .expect("the intent stays")
            .baselines
            .contains_key(&tag),
        "the cancelled tag's baseline did not come back"
    );
    assert!(
        !live
            .as_ref()
            .expect("the intent stays")
            .intent
            .tags()
            .contains(&tag),
        "the cancelled tag left the intent"
    );

    // The next session sees the same cumulative status for the cancelled tag.
    let mut second = session.machine.clone();
    let before = turnover(&second);
    let mut venue = Fake::answering(OrderTag::new(0), Work::Working);
    venue.readings.push(FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });
    submit(
        &mut second,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the retry lands");
    assert_eq!(
        turnover(&second).to_bits(),
        before.to_bits(),
        "the same status adds nothing to the next session"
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
    let mut intent = Intent::begin(held);
    intent.record_submitted([OrderTag::new(7)]);
    let mut live = Some(LiveIntent {
        intent,
        baselines: BTreeMap::new(),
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
        tags_of(live.as_ref()),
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
    let mut live = Some(LiveIntent {
        intent: intent.clone(),
        baselines: BTreeMap::new(),
    });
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
    assert_eq!(
        live.map(|live| live.intent),
        Some(intent),
        "the caller's intent is unchanged"
    );
}

#[test]
fn a_refused_cancel_still_hands_back_the_baselines_the_ring_booked() {
    // The cancel loop runs after the drain, so a refused cancel is one of the
    // ways a call returns `Err` with an increment to book. A venue that
    // refuses the cancel takes this path.
    let mut session = buying();
    let loaded = approved(&session);
    session.report.decision.weights =
        TargetWeights::new([(name("AAA"), 0.1)]).expect("weights validate");
    let tag = OrderTag::new(7);
    let mut intent = Intent::begin(TargetWeights::new([(name("AAA"), 0.2)]).expect("weights"));
    intent.record_submitted([tag]);
    let mut live = Some(LiveIntent {
        intent,
        baselines: BTreeMap::from([(
            tag,
            FillBaseline {
                shares: 100,
                price: 10.0,
            },
        )]),
    });
    let mut venue = Fake::answering(tag, Work::Working);
    venue.refuse_cancel = Some("no-cancel");
    venue.readings.push(FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });
    let before = next_slot(&session.machine);

    let refusal = submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect_err("the cancel was refused");

    assert!(matches!(refusal, driver::SubmitError::Venue("no-cancel")));
    assert_eq!(
        turnover(&session.machine).to_bits(),
        (notional(150.0, 12.0, 100.0, 10.0) / session.nav).to_bits(),
        "the drained session booked its increment before the cancel failed"
    );
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "a refused cancel still spends its one session slot"
    );
    assert_eq!(
        live.as_ref()
            .expect("the baselines came back")
            .baselines
            .get(&tag),
        Some(&FillBaseline {
            shares: 150,
            price: 12.0
        }),
        "the advanced baseline travelled with the ring write"
    );

    // The retry sees the same cumulative status and must add nothing.
    let mut second = session.machine.clone();
    let before = next_slot(&second);
    venue.refuse_cancel = None;
    venue.readings.push(FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });
    submit(
        &mut second,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the retry lands");
    assert_eq!(
        turnover(&second).to_bits(),
        (notional(150.0, 12.0, 100.0, 10.0) / session.nav).to_bits(),
        "the same cumulative status is not booked twice"
    );
    assert_eq!(
        next_slot(&second),
        before + 1,
        "the retry spends its own one slot"
    );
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
    let before = next_slot(&session.machine);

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
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "a refused place still spends its one session slot"
    );
}

#[test]
fn a_refused_place_still_hands_back_the_baselines_the_ring_booked() {
    // The drain runs before anything can be refused. If the refused send
    // returned without those advanced baselines, the file would keep the old
    // baseline while the ring kept the increment, and the next delivery of the
    // same cumulative status would book it again.
    let mut session = buying();
    let loaded = approved(&session);
    let tag = OrderTag::new(0);
    let mut live = Some(LiveIntent {
        intent: with_tags(&session, &[tag]).intent,
        baselines: BTreeMap::from([(
            tag,
            FillBaseline {
                shares: 100,
                price: 10.0,
            },
        )]),
    });
    let mut venue = Fake {
        refuse: Some("risk"),
        ..Fake::answering(tag, Work::Cancelled)
    };
    venue.readings.push(FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });

    let refusal = submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect_err("the venue refused the retry");

    assert!(
        matches!(refusal, driver::SubmitError::Venue("risk")),
        "a refusal is the venue's"
    );
    assert_eq!(
        turnover(&session.machine).to_bits(),
        (notional(150.0, 12.0, 100.0, 10.0) / session.nav).to_bits(),
        "the refused session still booked its increment"
    );
    assert_eq!(
        live.as_ref()
            .expect("the baselines came back")
            .baselines
            .get(&tag),
        Some(&FillBaseline {
            shares: 150,
            price: 12.0
        }),
        "the advanced baseline travelled with the ring write"
    );

    // A second call seeing the same cumulative status must add nothing.
    let mut second = session.machine.clone();
    venue.refuse = None;
    venue.readings.push(FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });
    submit(
        &mut second,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the retry lands");
    assert_eq!(
        turnover(&second).to_bits(),
        (notional(150.0, 12.0, 100.0, 10.0) / session.nav).to_bits(),
        "the same cumulative status is not booked twice"
    );
}

#[test]
fn an_approval_that_names_other_orders_still_hands_back_the_advanced_baseline() {
    // The `Error::Orders` return is the other path that would lose the drain,
    // and it still spends its one slot: the ring aged for this session.
    let mut session = buying();
    let loaded = approved(&session);
    let tag = OrderTag::new(0);
    let mut live = Some(LiveIntent {
        intent: with_tags(&session, &[tag]).intent,
        baselines: BTreeMap::from([(
            tag,
            FillBaseline {
                shares: 100,
                price: 10.0,
            },
        )]),
    });
    // The report's order no longer matches the approved record.
    session.report.orders[0].quantity *= 2.0;
    let mut venue = Fake::answering(tag, Work::Cancelled);
    venue.readings.push(FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });
    let before = next_slot(&session.machine);

    let refusal = submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect_err("the record is not the report's");

    assert!(matches!(refusal, driver::SubmitError::Orders));
    assert_eq!(
        turnover(&session.machine).to_bits(),
        (notional(150.0, 12.0, 100.0, 10.0) / session.nav).to_bits(),
        "the Orders return still booked the drain's increment"
    );
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "the Orders return still spends its one session slot"
    );
    assert_eq!(
        live.as_ref()
            .expect("the baselines came back")
            .baselines
            .get(&tag),
        Some(&FillBaseline {
            shares: 150,
            price: 12.0
        }),
        "the advanced baseline travelled out with the Orders error"
    );
}

#[test]
fn a_done_intent_reconciles_the_breaker_and_starts_over() {
    let mut session = flattening();
    let loaded = approved(&session);
    let mut live = Some(with_tags(&session, &[OrderTag::new(7)]));
    let mut venue = Fake::answering(OrderTag::new(7), Work::Filled);
    let before = next_slot(&session.machine);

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
        next_slot(&session.machine),
        before + 1,
        "a Done still spends its one session slot"
    );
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

/// The turnover ring's next slot index, which is how many slots were spent.
fn next_slot(machine: &Machine) -> usize {
    machine.export().memory.turnover_next
}

#[test]
fn two_cumulative_statuses_in_one_session_book_one_slot() {
    // 100 shares at 10, then 150 at 12. The first status is the baseline; the
    // ring spends one slot on 150 * 12 - 100 * 10 rather than one per status.
    let mut session = buying();
    let loaded = approved(&session);
    let tag = OrderTag::new(0);
    let mut venue = Fake::answering(tag, Work::Working);
    venue.readings.push(FillReading {
        tag,
        filled: 100,
        average: Some(10.0),
    });
    venue.readings.push(FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });
    let mut live = Some(with_tags(&session, &[tag]));
    let before = next_slot(&session.machine);

    submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the book reads");

    let expected = notional(150.0, 12.0, 100.0, 10.0) / session.nav;
    assert_eq!(
        turnover(&session.machine).to_bits(),
        expected.to_bits(),
        "one slot holds the whole session's notional"
    );
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "a session of two statuses spends one slot"
    );
    assert_eq!(
        live.expect("the intent stays").baselines.get(&tag),
        Some(&FillBaseline {
            shares: 150,
            price: 12.0
        }),
        "the baseline is the last accepted reading"
    );
}

#[test]
fn a_repeated_cumulative_status_across_a_restart_adds_nothing() {
    // The next process loads the baseline from the file and sees the same
    // cumulative status again. Subtracting the baseline leaves zero, so the
    // original notional is not booked a second time.
    let mut session = buying();
    let loaded = approved(&session);
    let tag = OrderTag::new(0);
    let baseline = FillBaseline {
        shares: 150,
        price: 12.0,
    };
    let mut live = Some(LiveIntent {
        intent: with_tags(&session, &[tag]).intent,
        baselines: BTreeMap::from([(tag, baseline)]),
    });
    let mut venue = Fake::answering(tag, Work::Working);
    venue.readings.push(FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });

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
        0.0f64.to_bits(),
        "the same cumulative status adds no notional"
    );
    assert_eq!(
        live.expect("the intent stays").baselines.get(&tag),
        Some(&baseline),
        "the baseline is unchanged"
    );
}

#[test]
fn a_status_with_no_average_records_nothing_and_keeps_the_baseline() {
    // Two baselines, one already filled and one this session placed. Neither
    // reading carried a price, so neither books a notional and both keep their
    // baseline. The placed one is what catches a fallback to zero: 150 shares
    // at zero from a zero baseline would otherwise look like a valid zero.
    let mut session = buying();
    let loaded = approved(&session);
    let filled = OrderTag::new(0);
    let placed = OrderTag::new(1);
    let baselines = BTreeMap::from([
        (
            filled,
            FillBaseline {
                shares: 100,
                price: 10.0,
            },
        ),
        (
            placed,
            FillBaseline {
                shares: 0,
                price: 0.0,
            },
        ),
    ]);
    let mut live = Some(LiveIntent {
        intent: with_tags(&session, &[filled, placed]).intent,
        baselines: baselines.clone(),
    });
    let mut venue = Fake::answering(filled, Work::Working);
    venue.readings.push(FillReading {
        tag: filled,
        filled: 150,
        average: None,
    });
    venue.readings.push(FillReading {
        tag: placed,
        filled: 150,
        average: None,
    });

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
        0.0f64.to_bits(),
        "no average, no notional"
    );
    assert_eq!(
        live.expect("the intent stays").baselines,
        baselines,
        "the rejected readings left both baselines where they were"
    );
}

#[test]
fn a_reading_with_no_average_does_not_stop_the_readings_after_it() {
    // A missing average rejects one reading, not the batch. The tag is
    // baselined at zero, so the valid reading after the rejected one books.
    let mut session = buying();
    let loaded = approved(&session);
    let tag = OrderTag::new(0);
    let mut live = Some(LiveIntent {
        intent: with_tags(&session, &[tag]).intent,
        baselines: BTreeMap::from([(
            tag,
            FillBaseline {
                shares: 0,
                price: 0.0,
            },
        )]),
    });
    let mut venue = Fake::answering(tag, Work::Working);
    venue.readings.push(FillReading {
        tag,
        filled: 50,
        average: None,
    });
    venue.readings.push(FillReading {
        tag,
        filled: 200,
        average: Some(5.0),
    });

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
        ((200.0 * 5.0) / session.nav).to_bits(),
        "the missing average books nothing and the valid reading still books"
    );
}

#[test]
fn a_negative_average_records_nothing_and_keeps_the_baseline() {
    // A zero-share reading is the case the increment guard cannot catch: the
    // notional is a zero whatever the price, so only the average's own check
    // stops a negative price reaching the baseline and the file.
    let mut session = buying();
    let loaded = approved(&session);
    let tag = OrderTag::new(0);
    let baseline = FillBaseline {
        shares: 0,
        price: 0.0,
    };
    let mut live = Some(LiveIntent {
        intent: with_tags(&session, &[tag]).intent,
        baselines: BTreeMap::from([(tag, baseline)]),
    });
    let mut venue = Fake::answering(tag, Work::Working);
    venue.readings.push(FillReading {
        tag,
        filled: 0,
        average: Some(-12.0),
    });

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
        0.0f64.to_bits(),
        "a negative average books nothing"
    );
    assert_eq!(
        live.expect("the intent stays").baselines.get(&tag),
        Some(&baseline),
        "the rejected reading left the baseline where it was"
    );
}

#[test]
fn a_non_finite_average_records_nothing_and_keeps_the_baseline() {
    // An infinite average on a tag with no baseline. Under a dropped finite
    // check the reading would store `price: inf`, which the next save rejects
    // as corrupt, so this is the case the finite guard alone decides.
    let mut session = buying();
    let loaded = approved(&session);
    let tag = OrderTag::new(0);
    let mut live = Some(with_tags(&session, &[tag]));
    let mut venue = Fake::answering(tag, Work::Working);
    venue.readings.push(FillReading {
        tag,
        filled: 100,
        average: Some(f64::INFINITY),
    });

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
        0.0f64.to_bits(),
        "a non-finite average books nothing"
    );
    assert_eq!(
        live.expect("the intent stays").baselines.get(&tag),
        None,
        "the rejected reading left no baseline behind"
    );
}

#[test]
fn a_non_finite_average_does_not_move_an_existing_baseline() {
    // A finite baseline and a NaN reading: the NaN reaches the increment, so
    // the increment's own guard also fires. Either way the baseline stays.
    let mut session = buying();
    let loaded = approved(&session);
    let tag = OrderTag::new(0);
    let baseline = FillBaseline {
        shares: 0,
        price: 0.0,
    };
    let mut live = Some(LiveIntent {
        intent: with_tags(&session, &[tag]).intent,
        baselines: BTreeMap::from([(tag, baseline)]),
    });
    let mut venue = Fake::answering(tag, Work::Working);
    venue.readings.push(FillReading {
        tag,
        filled: 0,
        average: Some(f64::NAN),
    });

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
        0.0f64.to_bits(),
        "a non-finite average books nothing"
    );
    assert_eq!(
        live.expect("the intent stays").baselines.get(&tag),
        Some(&baseline),
        "the rejected reading left the baseline where it was"
    );
}

#[test]
fn a_quiet_session_still_spends_one_slot() {
    // No readings at all: the sum is a zero, and the window still ages by one.
    let mut session = buying();
    let loaded = approved(&session);
    let tag = OrderTag::new(0);
    let mut live = Some(with_tags(&session, &[tag]));
    let mut venue = Fake::answering(tag, Work::Working);
    let before = next_slot(&session.machine);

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
        0.0f64.to_bits(),
        "nothing traded"
    );
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "a quiet session still ages the ring by one slot"
    );
}

#[test]
fn a_cumulative_count_that_went_backwards_records_nothing() {
    // 50 shares at 30 over a 100-share baseline at 10 would imply a positive
    // 500 notional, so the negative-increment check says nothing here: only
    // the backward-count check keeps the baseline from moving to a smaller
    // cumulative total, which the file would then refuse to load.
    let mut session = buying();
    let loaded = approved(&session);
    let tag = OrderTag::new(0);
    let mut live = Some(LiveIntent {
        intent: with_tags(&session, &[tag]).intent,
        baselines: BTreeMap::from([(
            tag,
            FillBaseline {
                shares: 100,
                price: 10.0,
            },
        )]),
    });
    let mut venue = Fake::answering(tag, Work::Working);
    venue.readings.push(FillReading {
        tag,
        filled: 50,
        average: Some(30.0),
    });
    // A skipped reading must not stop the batch: a later valid reading for the
    // same tag still books from the unchanged baseline.
    venue.readings.push(FillReading {
        tag,
        filled: 150,
        average: Some(10.0),
    });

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
        (notional(150.0, 10.0, 100.0, 10.0) / session.nav).to_bits(),
        "the backward reading books nothing and the valid one after it still books"
    );
    assert_eq!(
        live.expect("the intent stays").baselines.get(&tag),
        Some(&FillBaseline {
            shares: 150,
            price: 10.0
        }),
        "the baseline moved to the valid reading, not the backward one"
    );
}

#[test]
fn a_rejected_reading_does_not_stop_the_readings_after_it() {
    // A lower average over more shares implies a negative notional, which no
    // fill can produce. The rejection must not end the batch, and the baseline
    // must stay so the next good reading measures from the last accepted count.
    let mut session = buying();
    let loaded = approved(&session);
    let tag = OrderTag::new(0);
    let mut live = Some(LiveIntent {
        intent: with_tags(&session, &[tag]).intent,
        baselines: BTreeMap::from([(
            tag,
            FillBaseline {
                shares: 100,
                price: 20.0,
            },
        )]),
    });
    let mut venue = Fake::answering(tag, Work::Working);
    // 101 * 10 < 100 * 20, so the increment is negative.
    venue.readings.push(FillReading {
        tag,
        filled: 101,
        average: Some(10.0),
    });
    // A rejected reading must not stop the batch: this valid one still books.
    // 150 * 20 is above 100 * 20, so it is a positive increment.
    venue.readings.push(FillReading {
        tag,
        filled: 150,
        average: Some(20.0),
    });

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
        (notional(150.0, 20.0, 100.0, 20.0) / session.nav).to_bits(),
        "the rejected reading books nothing and the valid one still books"
    );
    assert_eq!(
        live.expect("the intent stays").baselines.get(&tag),
        Some(&FillBaseline {
            shares: 150,
            price: 20.0
        }),
        "the baseline is the last accepted reading, not the rejected one"
    );
}

#[test]
fn a_reading_for_a_tag_the_intent_does_not_hold_is_ignored() {
    // Another client's order can report a fill on the same account. It is not
    // this intent's to book, and a baseline beside an unheld tag is a file the
    // encoder refuses, so the reading is dropped rather than stored.
    let mut session = buying();
    let loaded = approved(&session);
    let mine = OrderTag::new(0);
    let foreign = OrderTag::new(9);
    let mut live = Some(with_tags(&session, &[mine]));
    let mut venue = Fake::answering(mine, Work::Working);
    venue.readings.push(FillReading {
        tag: foreign,
        filled: 150,
        average: Some(12.0),
    });
    // The skipped reading must not stop the batch. A held tag's first reading
    // is its baseline and books nothing, so a second one proves the batch ran.
    venue.readings.push(FillReading {
        tag: mine,
        filled: 40,
        average: Some(25.0),
    });
    venue.readings.push(FillReading {
        tag: mine,
        filled: 60,
        average: Some(25.0),
    });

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
        (notional(60.0, 25.0, 40.0, 25.0) / session.nav).to_bits(),
        "a foreign tag books nothing and the held tag after it still books"
    );
    let live = live.expect("the intent stays");
    assert!(
        !live.baselines.contains_key(&foreign),
        "no baseline is written for a tag the intent does not hold"
    );
}

#[test]
fn two_tags_of_one_session_add_their_increments_together() {
    // The whole point of the single slot: two orders' notional in one session
    // sums into one slot rather than the last increment winning.
    let mut session = buying();
    let loaded = approved(&session);
    let first = OrderTag::new(0);
    let second = OrderTag::new(1);
    let mut live = Some(LiveIntent {
        intent: with_tags(&session, &[first, second]).intent,
        baselines: BTreeMap::from([
            (
                first,
                FillBaseline {
                    shares: 100,
                    price: 10.0,
                },
            ),
            (
                second,
                FillBaseline {
                    shares: 50,
                    price: 20.0,
                },
            ),
        ]),
    });
    let mut venue = Fake::answering(first, Work::Working);
    venue.work.insert(second, Work::Working);
    venue.readings.push(FillReading {
        tag: first,
        filled: 150,
        average: Some(12.0),
    });
    venue.readings.push(FillReading {
        tag: second,
        filled: 80,
        average: Some(25.0),
    });

    submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the book reads");

    let expected =
        (notional(150.0, 12.0, 100.0, 10.0) + notional(80.0, 25.0, 50.0, 20.0)) / session.nav;
    assert_eq!(
        turnover(&session.machine).to_bits(),
        expected.to_bits(),
        "both tags' increments are in the one slot, added together"
    );
}

#[test]
fn a_tags_first_status_is_the_baseline_and_books_nothing() {
    // A tag this process did not place has no baseline. Its first cumulative
    // status becomes the baseline, and only a later one contributes.
    let mut session = buying();
    let loaded = approved(&session);
    let tag = OrderTag::new(0);
    let mut live = Some(with_tags(&session, &[tag]));
    let mut venue = Fake::answering(tag, Work::Working);
    venue.readings.push(FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });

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
        0.0f64.to_bits(),
        "the first status is a baseline, not a fill"
    );
    assert_eq!(
        live.expect("the intent stays").baselines.get(&tag),
        Some(&FillBaseline {
            shares: 150,
            price: 12.0
        }),
        "the first status became the baseline"
    );
}

#[test]
fn an_order_placed_this_session_is_baselined_at_zero_and_its_fills_count() {
    let mut session = buying();
    let loaded = approved(&session);
    let tag = OrderTag::new(0);
    // No live intent yet, so this call places the order and baselines it.
    let mut live = None;
    let mut venue = Fake::default();

    submit(
        &mut session.machine,
        &mut live,
        &loaded,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("the venue accepts");

    assert_eq!(
        live.as_ref()
            .expect("a send starts the intent")
            .baselines
            .get(&tag),
        Some(&FillBaseline {
            shares: 0,
            price: 0.0
        }),
        "a placed tag is baselined at zero shares"
    );

    // The next session's reading for that tag now counts from zero.
    venue.readings.push(FillReading {
        tag,
        filled: 40,
        average: Some(25.0),
    });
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
        ((40.0 * 25.0) / session.nav).to_bits(),
        "the placed order's fills count from its zero baseline"
    );
}

#[test]
fn a_pending_record_with_a_live_intent_still_hands_back_the_advanced_baseline() {
    // The `released.is_empty()` return is reachable with a live intent: a
    // `pending` record over a tag the venue reports cancelled leaves
    // `next_action` on `Submit` with nothing released, and that return still
    // has to carry the baselines the drain advanced.
    let mut session = buying();
    let pending = session.loaded(Unsent::pending(&session.report));
    let tag = OrderTag::new(0);
    let mut live = Some(LiveIntent {
        intent: with_tags(&session, &[tag]).intent,
        baselines: BTreeMap::from([(
            tag,
            FillBaseline {
                shares: 100,
                price: 10.0,
            },
        )]),
    });
    let mut venue = Fake::answering(tag, Work::Cancelled);
    venue.readings.push(FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });
    let before = next_slot(&session.machine);

    let submitted = submit(
        &mut session.machine,
        &mut live,
        &pending,
        &session.report,
        session.nav,
        &mut venue,
    )
    .expect("a pending record sends nothing");

    assert_eq!(submitted, Submitted::default(), "nothing goes out");
    assert!(
        venue.placed.is_empty(),
        "a pending record releases no order"
    );
    assert_eq!(
        turnover(&session.machine).to_bits(),
        (notional(150.0, 12.0, 100.0, 10.0) / session.nav).to_bits(),
        "the drained session booked its increment"
    );
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "the released-is-empty return still spends its one session slot"
    );
    assert_eq!(
        live.as_ref().expect("the intent stays").baselines.get(&tag),
        Some(&FillBaseline {
            shares: 150,
            price: 12.0
        }),
        "the advanced baseline came back on the released-is-empty return"
    );
}

#[test]
fn a_pending_or_rejected_record_sends_nothing() {
    let mut session = buying();
    let pending = session.loaded(Unsent::pending(&session.report));

    let mut live = None;
    let mut venue = Fake::default();
    let before = next_slot(&session.machine);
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
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "a call with no intent and nothing released still spends one slot"
    );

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
    let before = next_slot(&session.machine);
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
    assert_eq!(
        next_slot(&session.machine),
        before + 1,
        "a rejected call still spends one slot"
    );
}
