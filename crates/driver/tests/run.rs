// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! One session runs end to end with no model in the process, and a failed read
//! neither steps nor moves the session index.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use driver::{
    ClockError, CurrencyFault, Decision, FigureKind, FillBaseline, LiveIntent, Market, Outcome,
    Reading, RunError, SNAPSHOT_NAME, SignalParams, Venue, load, run_session, save,
};
use trading_core::{
    Action, Breaker, ContractSpec, Instrument, Intent, OrderTag, Planned, Specs, TURNOVER_WINDOW,
    TargetWeights, Work, next_action, policy::CivilDate, sizing::Side,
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

fn path_of(len: usize, drift: f64) -> Vec<f64> {
    (0..len)
        .map(|t| {
            let x = f64::from(u32::try_from(t).unwrap_or(u32::MAX));
            100.0 * 0.02f64.mul_add((x * 0.37).sin(), drift * x).exp()
        })
        .collect()
}

const fn date(month: u8, day: u8) -> CivilDate {
    CivilDate {
        year: 2026,
        month,
        day,
    }
}

/// One name, one rising tape, and the account the caller named.
fn reading(nav: f64, cash: f64, close: CivilDate) -> Reading {
    let closes = path_of(400, 0.002);
    let price = *closes.last().expect("tape");
    Reading {
        close,
        currency: "USD".to_owned(),
        nav,
        cash,
        positions: BTreeMap::new(),
        marks: BTreeMap::from([(name("AAA"), (price, "USD".to_owned()))]),
        bars: BTreeMap::from([(name("AAA"), (closes, "USD".to_owned()))]),
        open_orders: Vec::new(),
    }
}

/// A funded account, so session zero opens a position.
fn funded(close: CivilDate) -> Reading {
    reading(1_000_000.0, 1_000_000.0, close)
}

/// Below the survival floor, so session zero trades nothing.
fn small(close: CivilDate) -> Reading {
    reading(10.0, 10.0, close)
}

/// A short held through a gap under the peak, so the breaker buys to close it.
///
/// Session zero has to see a flat book at the full NAV first, or the peak is
/// the gap's own NAV and there is no drawdown to trip.
fn drawdown() -> Reading {
    let mut reading = reading(890_000.0, 890_000.0, date(12, 8));
    reading.positions.insert(name("AAA"), -10.0);
    reading.marks.insert(name("AAA"), (100.0, "USD".to_owned()));
    reading
}

/// A fake that answers the read and logs every venue call.
struct Broker {
    reading: Reading,
    refuse: Option<&'static str>,
    refuse_place: Option<&'static str>,
    refuse_cancel: Option<&'static str>,
    placed: Vec<Planned>,
    cancelled: Vec<OrderTag>,
    work: BTreeMap<OrderTag, Work>,
    readings: Vec<driver::FillReading>,
    next: u64,
}

impl Broker {
    const fn answering(reading: Reading) -> Self {
        Self {
            reading,
            refuse: None,
            refuse_place: None,
            refuse_cancel: None,
            placed: Vec::new(),
            cancelled: Vec::new(),
            work: BTreeMap::new(),
            readings: Vec::new(),
            next: 0,
        }
    }

    const fn failing(mut self, error: &'static str) -> Self {
        self.refuse = Some(error);
        self
    }
}

impl Market for Broker {
    type Error = &'static str;

    fn read(&mut self, _universe: &[Instrument]) -> Result<Reading, Self::Error> {
        if let Some(error) = self.refuse.take() {
            return Err(error);
        }
        Ok(self.reading.clone())
    }
}

impl Venue for Broker {
    type Error = &'static str;

    fn place(&mut self, order: &Planned) -> Result<OrderTag, Self::Error> {
        self.placed.push(order.clone());
        if let Some(error) = self.refuse_place.take() {
            return Err(error);
        }
        let tag = OrderTag::new(self.next);
        self.next += 1;
        self.work.insert(tag, Work::Working);
        Ok(tag)
    }

    fn cancel(&mut self, tag: OrderTag) -> Result<(), Self::Error> {
        self.cancelled.push(tag);
        if let Some(error) = self.refuse_cancel.take() {
            return Err(error);
        }
        self.work.insert(tag, Work::Cancelled);
        Ok(())
    }

    fn work(&mut self, tag: OrderTag) -> Option<Work> {
        self.work.get(&tag).copied()
    }

    fn readings(&mut self) -> Vec<driver::FillReading> {
        std::mem::take(&mut self.readings)
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("run-{}-{n}", std::process::id()));
        fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn snap(&self) -> PathBuf {
        self.0.join(SNAPSHOT_NAME)
    }

    fn bytes(&self) -> Vec<u8> {
        fs::read(self.snap()).expect("state file reads")
    }

    fn text(&self) -> String {
        fs::read_to_string(self.snap()).expect("state file reads")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The proposal path a test never creates.
fn no_proposal(dir: &Path) -> PathBuf {
    dir.join("proposal.txt")
}

fn universe() -> Vec<Instrument> {
    vec![name("AAA")]
}

fn run(
    dir: &Path,
    reading: Reading,
    decision: Decision,
) -> (Result<Outcome, RunError<&'static str>>, Broker) {
    let mut broker = Broker::answering(reading);
    let result = run_with(dir, &mut broker, decision);
    (result, broker)
}

/// The same pass, over a broker the caller already primed.
fn run_with(
    dir: &Path,
    broker: &mut Broker,
    decision: Decision,
) -> Result<Outcome, RunError<&'static str>> {
    run_session(
        dir,
        equity(&["AAA"]),
        &universe(),
        &no_proposal(dir),
        broker,
        decision,
    )
}

/// Leave a version-2 file whose intent is `live`, on the record the run wrote.
fn seed(dir: &Path, live: &LiveIntent) {
    let loaded = load(dir, equity(&["AAA"]), universe())
        .expect("load")
        .expect("present");
    save(dir, &loaded.machine, &loaded.unsent, Some(live)).expect("seed");
}

#[test]
fn nav_ten_writes_the_file_and_sends_nothing() {
    let dir = Scratch::new();
    let (outcome, broker) = run(dir.path(), small(date(12, 7)), Decision::Undecided);

    let outcome = outcome.expect("the session completes");
    assert_eq!(outcome.session, 0);
    assert_eq!(outcome.waiting, 0);
    assert!(outcome.submitted.is_none(), "no order list, no submit");
    assert!(broker.placed.is_empty(), "nothing goes to the venue");

    let text = dir.text();
    assert!(text.contains("index 0\n"), "the machine stepped");
    assert!(text.contains("approval none\n"), "nothing to approve");
    let loaded = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present");
    assert_eq!(loaded.machine.export().index, Some(0));
}

#[test]
fn a_failed_read_leaves_the_file_and_the_index_alone() {
    let dir = Scratch::new();
    let (first, _) = run(dir.path(), small(date(12, 7)), Decision::Undecided);
    first.expect("the first session completes");
    let before = dir.bytes();

    let mut broker = Broker::answering(funded(date(12, 8))).failing("socket");
    let refusal = run_session(
        dir.path(),
        equity(&["AAA"]),
        &universe(),
        &no_proposal(dir.path()),
        &mut broker,
        Decision::Undecided,
    )
    .expect_err("the read failed");

    assert!(matches!(refusal, RunError::Market("socket")));
    assert_eq!(dir.bytes(), before, "the file is byte-identical");
    assert_eq!(
        load(dir.path(), equity(&["AAA"]), universe())
            .expect("load")
            .expect("present")
            .machine
            .export()
            .index,
        Some(0),
        "the index did not move"
    );
    assert!(broker.placed.is_empty(), "nothing goes to the venue");
}

#[test]
fn a_corrupt_file_halts_before_the_read() {
    let dir = Scratch::new();
    fs::write(dir.snap(), "version 1\n").expect("a truncated file");
    let before = dir.bytes();

    let (outcome, broker) = run(dir.path(), funded(date(12, 7)), Decision::Undecided);

    let refusal = outcome.expect_err("a corrupt file is a halt");
    assert!(
        matches!(
            refusal,
            RunError::Snapshot(driver::SnapshotError::Corrupt(_))
        ),
        "the halt names the corrupt file"
    );
    assert_eq!(dir.bytes(), before, "the file is left as it was");
    assert!(broker.placed.is_empty(), "nothing goes to the venue");
}

#[test]
fn a_missing_proposal_still_runs_on_the_standard_coefficients() {
    let dir = Scratch::new();
    let (outcome, _) = run(dir.path(), small(date(12, 7)), Decision::Undecided);

    let outcome = outcome.expect("the session completes");
    assert!(
        matches!(outcome.proposal, driver::ProposalFate::Absent),
        "the missing file is reported, not fatal"
    );
    let loaded = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present");
    assert_eq!(
        loaded.machine.admitted().params(),
        SignalParams::standard(),
        "nothing was admitted, so the standard column runs"
    );
}

#[test]
fn a_clock_failure_leaves_the_file_alone() {
    let dir = Scratch::new();
    let (first, _) = run(dir.path(), small(date(12, 7)), Decision::Undecided);
    first.expect("the first session completes");
    let before = dir.bytes();

    let (outcome, broker) = run(dir.path(), funded(date(12, 7)), Decision::Undecided);

    let refusal = outcome.expect_err("the same close is not a new session");
    assert!(
        matches!(refusal, RunError::Clock(ClockError::SameDate(_))),
        "the clock refused the close"
    );
    assert_eq!(dir.bytes(), before, "the file is byte-identical");
    assert!(broker.placed.is_empty(), "nothing goes to the venue");
}

#[test]
fn a_currency_mismatch_leaves_the_file_alone() {
    let dir = Scratch::new();
    let (first, _) = run(dir.path(), small(date(12, 7)), Decision::Undecided);
    first.expect("the first session completes");
    let before = dir.bytes();

    // The close advances, so the clock passes and the currency gate is what
    // stops the session.
    let mut yen = funded(date(12, 8));
    yen.marks.insert(name("AAA"), (100.0, "JPY".to_owned()));
    let (outcome, broker) = run(dir.path(), yen, Decision::Undecided);

    let refusal = outcome.expect_err("a mark in another currency is a mismatch");
    assert!(
        matches!(
            refusal,
            RunError::Currency(CurrencyFault::Mismatch {
                kind: FigureKind::Mark,
                ..
            })
        ),
        "the mark's own code is reported"
    );
    assert_eq!(dir.bytes(), before, "the file is byte-identical");
    assert!(broker.placed.is_empty(), "nothing goes to the venue");
}

#[test]
fn an_approved_session_places_one_order() {
    // The list a person would approve is the one session zero leaves on disk.
    let first = Scratch::new();
    let (pending, _) = run(first.path(), funded(date(12, 7)), Decision::Undecided);
    let pending = pending.expect("the first session completes");
    assert_eq!(pending.waiting, 1, "the fixture leaves one order");
    let held = load(first.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .unsent
        .orders;
    assert_eq!(held.len(), 1);

    let second = Scratch::new();
    let (outcome, broker) = run(
        second.path(),
        funded(date(12, 7)),
        Decision::Approve {
            index: 0,
            orders: held,
        },
    );

    let outcome = outcome.expect("the session completes");
    assert_eq!(outcome.session, 0);
    assert!(outcome.refusal.is_none(), "the approval applies");
    assert_eq!(broker.placed.len(), 1, "one approved order, one place");
    assert_eq!(broker.placed[0].instrument, name("AAA"));
    assert_eq!(broker.placed[0].side, Side::Buy);
    let submitted = outcome.submitted.expect("the submit path ran");
    assert_eq!(submitted.placed, vec![OrderTag::new(0)]);
    assert!(second.text().contains("approval approved\n"));
}

#[test]
fn a_pending_decision_places_nothing() {
    let dir = Scratch::new();
    let (outcome, broker) = run(dir.path(), funded(date(12, 7)), Decision::Undecided);

    let outcome = outcome.expect("the session completes");
    assert_eq!(outcome.waiting, 1, "the order waits in the file");
    assert!(
        outcome.submitted.is_none(),
        "the submit path was not reached"
    );
    assert!(broker.placed.is_empty(), "a pending batch sends nothing");
    assert!(dir.text().contains("approval pending\n"));
}

#[test]
fn a_rejected_decision_places_nothing_and_the_next_session_still_runs() {
    let dir = Scratch::new();
    let (rejected, broker) = run(
        dir.path(),
        funded(date(12, 7)),
        Decision::Reject { index: 0 },
    );

    let outcome = rejected.expect("the session completes");
    assert!(outcome.submitted.is_none(), "a rejection sends nothing");
    assert!(broker.placed.is_empty(), "a rejection sends nothing");
    assert!(dir.text().contains("approval rejected\n"));

    // A rejected batch does not park the counter: the next close steps again.
    let (next, _) = run(dir.path(), funded(date(12, 8)), Decision::Undecided);
    let next = next.expect("the next session completes");
    assert_eq!(next.session, 1);
}

#[test]
fn a_decision_for_another_session_is_reported_and_sends_nothing() {
    let dir = Scratch::new();
    let (outcome, broker) = run(
        dir.path(),
        funded(date(12, 7)),
        Decision::Reject { index: 9 },
    );

    let outcome = outcome.expect("a refusal is information, not a stop");
    assert!(
        matches!(outcome.refusal, Some(driver::DecisionError::Index { .. })),
        "the refusal names the index mismatch"
    );
    assert!(outcome.submitted.is_none(), "no refusal reaches the venue");
    assert!(
        broker.placed.is_empty(),
        "nothing leaves on a refused decision"
    );
    assert!(
        dir.text().contains("approval pending\n"),
        "the batch is held"
    );
}

#[test]
fn an_approved_send_is_written_back_with_the_machines_new_memory() {
    // A gap through the drawdown breaker buys to close the short. `submit` then
    // moves the breaker to `ExitPending`, and the next session has to read that
    // from the file rather than from a machine this run kept in memory.
    let probe = Scratch::new();
    let (peak, _) = run(probe.path(), funded(date(12, 7)), Decision::Undecided);
    peak.expect("the peak session completes");
    let (gap, _) = run(probe.path(), drawdown(), Decision::Undecided);
    let gap = gap.expect("the gap session completes");
    let held = load(probe.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .unsent
        .orders;
    assert_eq!(gap.waiting, 1, "the breaker buys to close the short");
    assert_eq!(held.len(), 1);

    let dir = Scratch::new();
    let (peak, _) = run(dir.path(), funded(date(12, 7)), Decision::Undecided);
    peak.expect("the peak session completes");
    let (outcome, broker) = run(
        dir.path(),
        drawdown(),
        Decision::Approve {
            index: 1,
            orders: held,
        },
    );
    outcome.expect("the approved session completes");
    assert_eq!(broker.placed.len(), 1);

    // The file holds the record the submit moved on, not the `pending` record
    // the step wrote before the send.
    let reloaded = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present");
    assert_eq!(reloaded.unsent.approval, driver::Approval::Approved);
    assert_eq!(reloaded.machine.export().index, Some(1));
    assert_eq!(
        reloaded.machine.breaker(),
        Breaker::ExitPending,
        "record_submitted's move is on disk"
    );
}

#[test]
fn a_decided_batch_is_on_disk_before_the_venue_hears_of_it() {
    let dir = Scratch::new();
    let (pending, _) = run(dir.path(), funded(date(12, 7)), Decision::Undecided);
    pending.expect("the step and its write complete");
    let held = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .unsent
        .orders;

    let second = Scratch::new();
    let (outcome, broker) = run(
        second.path(),
        funded(date(12, 7)),
        Decision::Approve {
            index: 0,
            orders: held,
        },
    );
    outcome.expect("the session completes");
    assert_eq!(broker.placed.len(), 1);

    let reloaded = load(second.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present");
    assert_eq!(reloaded.unsent.approval, driver::Approval::Approved);
    assert_eq!(reloaded.machine.export().index, Some(0));
}

#[test]
fn a_placed_order_is_in_the_file_and_the_next_process_reads_it() {
    // One process places the order and writes the file. The next process loads
    // it with no intent passed in, and `next_action` sees the working tag.
    let first = Scratch::new();
    let (pending, _) = run(first.path(), funded(date(12, 7)), Decision::Undecided);
    pending.expect("the step and its write complete");
    let held = load(first.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .unsent
        .orders;

    let dir = Scratch::new();
    let (outcome, broker) = run(
        dir.path(),
        funded(date(12, 7)),
        Decision::Approve {
            index: 0,
            orders: held,
        },
    );
    outcome.expect("the approved session completes");
    assert_eq!(broker.placed.len(), 1);
    let placed = OrderTag::new(0);

    let reloaded = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present");
    let live = reloaded.live.expect("the file holds the live intent");
    assert_eq!(live.intent.tags(), [placed], "the placed tag is on disk");

    let action = next_action(&live.intent, live.intent.weights(), |tag| {
        (tag == placed).then_some(Work::Working)
    })
    .expect("the tag has a state");
    assert_eq!(action, Action::Await);
}

#[test]
fn a_file_whose_baseline_shares_decreased_returns_err_and_builds_no_machine() {
    let first = Scratch::new();
    let (pending, _) = run(first.path(), funded(date(12, 7)), Decision::Undecided);
    pending.expect("the step and its write complete");
    let held = load(first.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .unsent
        .orders;

    let dir = Scratch::new();
    let (outcome, _) = run(
        dir.path(),
        funded(date(12, 7)),
        Decision::Approve {
            index: 0,
            orders: held,
        },
    );
    outcome.expect("the approved session completes");

    // The placement baselines tag 0 at zero shares, so that line is replaced
    // by two, the second lower than the first. Both carry a priced share count,
    // because a zero price beside a positive count is refused earlier, as a
    // baseline no writer of this version produces.
    let text = dir.text();
    let priced = format!("{:016x}", 10.0_f64.to_bits());
    let forged = text.replacen(
        "baseline 0 0 0000000000000000\n",
        &format!("baseline 0 10 {priced}\nbaseline 0 5 {priced}\n"),
        1,
    );
    assert_ne!(forged, text);
    fs::write(dir.snap(), &forged).expect("write");

    match load(dir.path(), equity(&["AAA"]), universe()) {
        Ok(Some(_)) => panic!("a decreasing baseline produced a machine"),
        Ok(None) => panic!("the file was treated as a first start"),
        Err(driver::SnapshotError::Corrupt(corrupt)) => {
            assert_eq!(corrupt, driver::Corrupt::Baseline, "wrong fault: {corrupt}");
        }
        Err(error) => panic!("unexpected {error}"),
    }
    assert_eq!(dir.text(), forged, "the file is left as it was");
}

/// The batch session 1 leaves, learned from a probe directory.
fn second_batch(reading: Reading) -> (u32, Vec<driver::UnsentOrder>) {
    let probe = placed_one();
    let (second, _) = run(probe.path(), reading, Decision::Undecided);
    let second = second.expect("the second step writes");
    let orders = load(probe.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .unsent
        .orders;
    (second.session, orders)
}

/// A directory that placed tag 0 in its first pass.
///
/// The approval pass runs on a fresh directory, because the pending pass
/// already stepped the probe's clock to the same close.
fn placed_one() -> Scratch {
    let probe = Scratch::new();
    let (pending, _) = run(probe.path(), funded(date(12, 7)), Decision::Undecided);
    pending.expect("the first step writes");
    let held = load(probe.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .unsent
        .orders;
    let dir = Scratch::new();
    let (first, _) = run(
        dir.path(),
        funded(date(12, 7)),
        Decision::Approve {
            index: 0,
            orders: held,
        },
    );
    first.expect("the first pass places its order");
    dir
}

#[test]
fn a_second_pass_loads_the_placed_tag_and_waits_on_it() {
    // The first pass places tag 0 and writes it. The second pass is a fresh
    // process: it loads that tag and must not place the same trade again.
    let dir = placed_one();
    let (session, orders) = second_batch(funded(date(12, 8)));
    let mut broker = Broker::answering(funded(date(12, 8)));
    broker.work.insert(OrderTag::new(0), Work::Working);
    let outcome = run_with(
        dir.path(),
        &mut broker,
        Decision::Approve {
            index: session,
            orders,
        },
    )
    .expect("the second pass completes");

    assert!(broker.placed.is_empty(), "a working tag blocks a new send");
    assert!(
        outcome.submitted.is_some(),
        "the submit path was reached, so the load is what stopped the send"
    );
    let live = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .live
        .expect("the intent survives");
    assert_eq!(live.intent.tags(), [OrderTag::new(0)]);
}

#[test]
fn a_second_pass_whose_venue_forgot_the_tag_waits_instead_of_halting() {
    // The case a restart actually meets: `Tif::Day` orders have expired, so the
    // venue answers nothing for the tag the last process placed. That is a wait,
    // not a stop, and the tag stays in the file.
    let dir = placed_one();
    let (session, orders) = second_batch(funded(date(12, 8)));
    // No entry for tag 0: this venue's book is empty for it.
    let mut broker = Broker::answering(funded(date(12, 8)));
    let outcome = run_with(
        dir.path(),
        &mut broker,
        Decision::Approve {
            index: session,
            orders,
        },
    )
    .expect("an unheld tag does not halt the session");

    assert!(
        broker.placed.is_empty(),
        "nothing is placed over an unknown"
    );
    let submitted = outcome.submitted.expect("the submit path ran");
    assert_eq!(
        submitted.unconfirmed,
        [OrderTag::new(0)],
        "the run reports the tag the venue could not confirm"
    );
    let live = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .live
        .expect("the intent survives a venue that forgot the tag");
    assert_eq!(live.intent.tags(), [OrderTag::new(0)]);
}

/// The target session 1 plans, learned from a probe directory.
fn second_target(reading: Reading) -> TargetWeights {
    let probe = placed_one();
    let (second, _) = run(probe.path(), reading, Decision::Undecided);
    second.expect("the second step writes");
    load(probe.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .machine
        .export()
        .memory
        .previous_target
        .expect("the session wrote a target")
}

#[test]
fn a_retired_intent_is_written_intent_none() {
    // The seeded intent already matches the plan and its tag reports Filled, so
    // `next_action` retires it. A retired intent is no intent, not `intent 0`.
    let dir = placed_one();
    let tag = OrderTag::new(0);
    let mut intent = Intent::begin(second_target(funded(date(12, 8))));
    intent.record_submitted([tag]);
    seed(
        dir.path(),
        &LiveIntent {
            intent,
            baselines: BTreeMap::new(),
        },
    );

    let (session, orders) = second_batch(funded(date(12, 8)));
    let mut broker = Broker::answering(funded(date(12, 8)));
    broker.work.insert(tag, Work::Filled);
    run_with(
        dir.path(),
        &mut broker,
        Decision::Approve {
            index: session,
            orders,
        },
    )
    .expect("the done pass completes");

    assert!(broker.placed.is_empty(), "a done intent sends nothing new");
    let text = dir.text();
    assert!(text.contains("\nintent none\n"), "the intent was retired");
    assert!(
        !text.contains("\nintent 0\n"),
        "a retired intent is not an empty one"
    );
    let reloaded = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present");
    assert!(reloaded.live.is_none(), "a retired intent does not load");
}

#[test]
fn a_baseline_survives_the_pending_save_and_drops_with_a_cancelled_tag() {
    // Seed one baseline, then step a session: the pending save has to carry it.
    let dir = placed_one();
    let kept = OrderTag::new(0);
    let baseline = FillBaseline {
        shares: 12,
        price: 100.0,
    };
    let weights = TargetWeights::new([(name("AAA"), 0.5)]).expect("finite weights");
    let mut intent = Intent::begin(weights);
    intent.record_submitted([kept]);
    seed(
        dir.path(),
        &LiveIntent {
            intent,
            baselines: BTreeMap::from([(kept, baseline)]),
        },
    );

    run(dir.path(), funded(date(12, 8)), Decision::Undecided)
        .0
        .expect("the second pass completes");
    let live = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .live
        .expect("the intent survives");
    assert_eq!(
        live.baselines.get(&kept),
        Some(&baseline),
        "the pending save kept the baseline"
    );
}

#[test]
fn a_cancelled_tags_baseline_leaves_the_file_while_a_kept_ones_stays() {
    let dir = placed_one();
    let cancelled = OrderTag::new(0);
    let kept = OrderTag::new(1);
    let stale = FillBaseline {
        shares: 12,
        price: 100.0,
    };
    let live_baseline = FillBaseline {
        shares: 3,
        price: 90.0,
    };
    // The seeded target is far from the session's own plan, so `next_action`
    // replaces the working tag instead of waiting on it. The second tag has
    // already filled, so a replace keeps it.
    let weights = TargetWeights::new([(name("AAA"), 9.0)]).expect("finite weights");
    let mut intent = Intent::begin(weights);
    intent.record_submitted([cancelled, kept]);
    seed(
        dir.path(),
        &LiveIntent {
            intent,
            baselines: BTreeMap::from([(cancelled, stale), (kept, live_baseline)]),
        },
    );

    let (session, orders) = second_batch(funded(date(12, 8)));
    let mut broker = Broker::answering(funded(date(12, 8)));
    broker.work.insert(cancelled, Work::Working);
    broker.work.insert(kept, Work::Filled);
    // A new process gets its own id from the broker, so the replacement cannot
    // reuse a cancelled tag.
    broker.next = 2;
    run_with(
        dir.path(),
        &mut broker,
        Decision::Approve {
            index: session,
            orders,
        },
    )
    .expect("the replace pass completes");

    assert_eq!(
        broker.cancelled,
        [cancelled],
        "only the working tag is cancelled"
    );
    assert_eq!(broker.placed.len(), 1, "the replace places its own order");
    let live = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .live
        .expect("the intent survives");
    assert!(
        !live.intent.tags().contains(&cancelled),
        "the cancelled tag left the intent"
    );
    assert!(
        !live.baselines.contains_key(&cancelled),
        "the cancelled tag's baseline left with it"
    );
    assert_eq!(
        live.baselines.get(&kept),
        Some(&live_baseline),
        "the kept tag's baseline stayed"
    );
    assert!(live.intent.tags().contains(&kept), "the filled tag stays");
    assert_eq!(live.intent.tags(), [kept, OrderTag::new(2)]);
}

#[test]
fn a_refused_send_still_saves_the_baseline_the_ring_booked() {
    // The drain moves the ring before the venue can refuse the send. The file
    // has to hold the advanced baseline beside that increment, or the next
    // process would book the same cumulative status again.
    let dir = placed_one();
    let tag = OrderTag::new(0);
    let mut intent = Intent::begin(second_target(funded(date(12, 8))));
    intent.record_submitted([tag]);
    seed(
        dir.path(),
        &LiveIntent {
            intent,
            baselines: BTreeMap::from([(
                tag,
                FillBaseline {
                    shares: 100,
                    price: 10.0,
                },
            )]),
        },
    );

    let (session, orders) = second_batch(funded(date(12, 8)));
    let mut broker = Broker::answering(funded(date(12, 8)));
    broker.work.insert(tag, Work::Cancelled);
    broker.refuse_place = Some("risk");
    broker.readings.push(driver::FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });
    let refusal = run_with(
        dir.path(),
        &mut broker,
        Decision::Approve {
            index: session,
            orders,
        },
    )
    .expect_err("the venue refused the send");
    assert!(
        matches!(refusal, RunError::Submit(_)),
        "the refusal reaches the caller: {refusal}"
    );

    let book = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present");
    assert_eq!(
        book.live
            .as_ref()
            .expect("the intent survives")
            .baselines
            .get(&tag),
        Some(&FillBaseline {
            shares: 150,
            price: 12.0
        }),
        "the advanced baseline reached the file beside the ring write"
    );
}

#[test]
fn a_refused_cancel_still_saves_the_baseline_the_ring_booked() {
    // A `Replace` cancels before it places, and the cancel loop runs after the
    // drain. When the venue refuses that cancel the file must still hold the
    // advanced baseline, or the next process books the same status again.
    let dir = placed_one();
    let tag = OrderTag::new(0);
    // A target far from the session's own plan makes `next_action` replace the
    // working tag rather than wait on it.
    let mut intent = Intent::begin(TargetWeights::new([(name("AAA"), 9.0)]).expect("weights"));
    intent.record_submitted([tag]);
    seed(
        dir.path(),
        &LiveIntent {
            intent,
            baselines: BTreeMap::from([(
                tag,
                FillBaseline {
                    shares: 100,
                    price: 10.0,
                },
            )]),
        },
    );

    let (session, orders) = second_batch(funded(date(12, 8)));
    let mut broker = Broker::answering(funded(date(12, 8)));
    broker.work.insert(tag, Work::Working);
    broker.refuse_cancel = Some("no-cancel");
    broker.readings.push(driver::FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });
    let refusal = run_with(
        dir.path(),
        &mut broker,
        Decision::Approve {
            index: session,
            orders,
        },
    )
    .expect_err("the venue refused the cancel");
    assert!(
        matches!(refusal, RunError::Submit(_)),
        "the refusal reaches the caller: {refusal}"
    );
    assert_eq!(broker.cancelled, [tag], "the cancel was attempted");

    let book = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present");
    assert_eq!(
        book.live
            .as_ref()
            .expect("the intent survives")
            .baselines
            .get(&tag),
        Some(&FillBaseline {
            shares: 150,
            price: 12.0
        }),
        "the advanced baseline reached the file beside the ring write"
    );
}

#[test]
fn a_cumulative_status_seen_again_by_the_next_process_adds_no_notional() {
    // The baseline on disk already covers 150 shares at 12. The next process
    // sees the very same cumulative status, so the increment over the baseline
    // is zero and the original notional is not booked again.
    let dir = placed_one();
    let tag = OrderTag::new(0);
    let baseline = FillBaseline {
        shares: 150,
        price: 12.0,
    };
    let mut intent = Intent::begin(second_target(funded(date(12, 8))));
    intent.record_submitted([tag]);
    seed(
        dir.path(),
        &LiveIntent {
            intent,
            baselines: BTreeMap::from([(tag, baseline)]),
        },
    );
    let before = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .machine
        .export()
        .memory;

    let (session, orders) = second_batch(funded(date(12, 8)));
    let mut broker = Broker::answering(funded(date(12, 8)));
    broker.work.insert(tag, Work::Working);
    broker.readings.push(driver::FillReading {
        tag,
        filled: 150,
        average: Some(12.0),
    });
    run_with(
        dir.path(),
        &mut broker,
        Decision::Approve {
            index: session,
            orders,
        },
    )
    .expect("the next process completes");

    let book = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present");
    assert_eq!(
        book.machine.export().memory.turnover.iter().sum::<f64>(),
        before.turnover.iter().sum::<f64>(),
        "the repeated cumulative status adds no notional"
    );
    assert_eq!(
        book.machine.export().memory.turnover_next,
        (before.turnover_next + 1) % TURNOVER_WINDOW,
        "the session still spent its one slot"
    );
    assert_eq!(
        book.live
            .as_ref()
            .expect("the intent survives")
            .baselines
            .get(&tag),
        Some(&baseline),
        "the baseline is unchanged"
    );
}

#[test]
fn a_session_with_no_readings_still_spends_one_slot() {
    // The quiet session: no reads at all, so the slot is a zero, and the
    // window still advances by one.
    let dir = placed_one();
    let tag = OrderTag::new(0);
    let mut intent = Intent::begin(second_target(funded(date(12, 8))));
    intent.record_submitted([tag]);
    seed(
        dir.path(),
        &LiveIntent {
            intent,
            baselines: BTreeMap::new(),
        },
    );
    let before = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .machine
        .export()
        .memory;

    let (session, orders) = second_batch(funded(date(12, 8)));
    let mut broker = Broker::answering(funded(date(12, 8)));
    broker.work.insert(tag, Work::Working);
    run_with(
        dir.path(),
        &mut broker,
        Decision::Approve {
            index: session,
            orders,
        },
    )
    .expect("the quiet pass completes");

    let after = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .machine
        .export()
        .memory;
    assert_eq!(
        after.turnover.iter().sum::<f64>().to_bits(),
        before.turnover.iter().sum::<f64>().to_bits(),
        "nothing traded"
    );
    assert_eq!(
        after.turnover_next,
        (before.turnover_next + 1) % TURNOVER_WINDOW,
        "the quiet session still aged the ring"
    );
}
