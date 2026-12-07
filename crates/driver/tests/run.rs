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
    ClockError, CurrencyFault, Decision, FigureKind, Market, Outcome, Reading, RunError,
    SNAPSHOT_NAME, SignalParams, Venue, load, run_session,
};
use trading_core::{
    Breaker, ContractSpec, Instrument, OrderTag, Planned, Specs, Work, policy::CivilDate,
    sizing::Side,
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
    placed: Vec<Planned>,
    cancelled: Vec<OrderTag>,
    work: BTreeMap<OrderTag, Work>,
    next: u64,
}

impl Broker {
    const fn answering(reading: Reading) -> Self {
        Self {
            reading,
            refuse: None,
            placed: Vec::new(),
            cancelled: Vec::new(),
            work: BTreeMap::new(),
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
        let tag = OrderTag::new(self.next);
        self.next += 1;
        self.work.insert(tag, Work::Working);
        Ok(tag)
    }

    fn cancel(&mut self, tag: OrderTag) -> Result<(), Self::Error> {
        self.cancelled.push(tag);
        self.work.insert(tag, Work::Cancelled);
        Ok(())
    }

    fn work(&mut self, tag: OrderTag) -> Option<Work> {
        self.work.get(&tag).copied()
    }

    fn fills(&mut self) -> Vec<driver::Fill> {
        Vec::new()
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
    live: &mut Option<trading_core::Intent>,
    decision: Decision,
) -> (Result<Outcome, RunError<&'static str>>, Broker) {
    let mut broker = Broker::answering(reading);
    let result = run_session(
        dir,
        equity(&["AAA"]),
        &universe(),
        &no_proposal(dir),
        live,
        &mut broker,
        decision,
    );
    (result, broker)
}

#[test]
fn nav_ten_writes_the_file_and_sends_nothing() {
    let dir = Scratch::new();
    let mut live = None;
    let (outcome, broker) = run(
        dir.path(),
        small(date(12, 7)),
        &mut live,
        Decision::Undecided,
    );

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
    let mut live = None;
    let (first, _) = run(
        dir.path(),
        small(date(12, 7)),
        &mut live,
        Decision::Undecided,
    );
    first.expect("the first session completes");
    let before = dir.bytes();

    let mut broker = Broker::answering(funded(date(12, 8))).failing("socket");
    let refusal = run_session(
        dir.path(),
        equity(&["AAA"]),
        &universe(),
        &no_proposal(dir.path()),
        &mut live,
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

    let mut live = None;
    let (outcome, broker) = run(
        dir.path(),
        funded(date(12, 7)),
        &mut live,
        Decision::Undecided,
    );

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
    let mut live = None;
    let (outcome, _) = run(
        dir.path(),
        small(date(12, 7)),
        &mut live,
        Decision::Undecided,
    );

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
    let mut live = None;
    let (first, _) = run(
        dir.path(),
        small(date(12, 7)),
        &mut live,
        Decision::Undecided,
    );
    first.expect("the first session completes");
    let before = dir.bytes();

    let (outcome, broker) = run(
        dir.path(),
        funded(date(12, 7)),
        &mut live,
        Decision::Undecided,
    );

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
    let mut live = None;
    let (first, _) = run(
        dir.path(),
        small(date(12, 7)),
        &mut live,
        Decision::Undecided,
    );
    first.expect("the first session completes");
    let before = dir.bytes();

    // The close advances, so the clock passes and the currency gate is what
    // stops the session.
    let mut yen = funded(date(12, 8));
    yen.marks.insert(name("AAA"), (100.0, "JPY".to_owned()));
    let (outcome, broker) = run(dir.path(), yen, &mut live, Decision::Undecided);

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
    let mut live = None;
    let (pending, _) = run(
        first.path(),
        funded(date(12, 7)),
        &mut live,
        Decision::Undecided,
    );
    let pending = pending.expect("the first session completes");
    assert_eq!(pending.waiting, 1, "the fixture leaves one order");
    let held = load(first.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .unsent
        .orders;
    assert_eq!(held.len(), 1);

    let second = Scratch::new();
    let mut live = None;
    let (outcome, broker) = run(
        second.path(),
        funded(date(12, 7)),
        &mut live,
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
    let mut live = None;
    let (outcome, broker) = run(
        dir.path(),
        funded(date(12, 7)),
        &mut live,
        Decision::Undecided,
    );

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
    let mut live = None;
    let (rejected, broker) = run(
        dir.path(),
        funded(date(12, 7)),
        &mut live,
        Decision::Reject { index: 0 },
    );

    let outcome = rejected.expect("the session completes");
    assert!(outcome.submitted.is_none(), "a rejection sends nothing");
    assert!(broker.placed.is_empty(), "a rejection sends nothing");
    assert!(dir.text().contains("approval rejected\n"));

    // A rejected batch does not park the counter: the next close steps again.
    let (next, _) = run(
        dir.path(),
        funded(date(12, 8)),
        &mut live,
        Decision::Undecided,
    );
    let next = next.expect("the next session completes");
    assert_eq!(next.session, 1);
}

#[test]
fn a_decision_for_another_session_is_reported_and_sends_nothing() {
    let dir = Scratch::new();
    let mut live = None;
    let (outcome, broker) = run(
        dir.path(),
        funded(date(12, 7)),
        &mut live,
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
    let mut live = None;
    let (peak, _) = run(
        probe.path(),
        funded(date(12, 7)),
        &mut live,
        Decision::Undecided,
    );
    peak.expect("the peak session completes");
    let (gap, _) = run(probe.path(), drawdown(), &mut live, Decision::Undecided);
    let gap = gap.expect("the gap session completes");
    let held = load(probe.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .unsent
        .orders;
    assert_eq!(gap.waiting, 1, "the breaker buys to close the short");
    assert_eq!(held.len(), 1);

    let dir = Scratch::new();
    let mut live = None;
    let (peak, _) = run(
        dir.path(),
        funded(date(12, 7)),
        &mut live,
        Decision::Undecided,
    );
    peak.expect("the peak session completes");
    let (outcome, broker) = run(
        dir.path(),
        drawdown(),
        &mut live,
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
    let mut live = None;
    let (pending, _) = run(
        dir.path(),
        funded(date(12, 7)),
        &mut live,
        Decision::Undecided,
    );
    pending.expect("the step and its write complete");
    let held = load(dir.path(), equity(&["AAA"]), universe())
        .expect("load")
        .expect("present")
        .unsent
        .orders;

    let second = Scratch::new();
    let mut live = None;
    let (outcome, broker) = run(
        second.path(),
        funded(date(12, 7)),
        &mut live,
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
