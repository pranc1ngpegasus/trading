// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The replay's contract: next-close fills, a refused buy that spends nothing,
//! a shortfall that stops the run, and a book the floor does not suppress.

use machine::{Capital, Report, Tape};
use paper::{FIRST_DATE, Replay, ReplayError, ReplayRequest};
use trading_core::{
    AccountSnapshot, ContractSpec, Instrument, Planned, Reason, Side, SnapshotError, Specs,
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

/// A deterministic price path with a drift and a wobble, built the way
/// `crates/machine` builds its tapes.
fn path(len: usize, drift: f64) -> Vec<f64> {
    (0..len)
        .map(|t| {
            let x = f64::from(u32::try_from(t).unwrap_or(u32::MAX));
            100.0 * 0.02f64.mul_add((x * 0.37).sin(), drift * x).exp()
        })
        .collect()
}

/// A constant series, which the signal reads as a degenerate volatility and
/// therefore holds flat.
fn still(len: usize, price: f64) -> Vec<f64> {
    vec![price; len]
}

fn tapes<'a>(names: &'a [Instrument], series: &[&'a [f64]]) -> Vec<Tape<'a>> {
    names
        .iter()
        .zip(series)
        .map(|(instrument, closes)| Tape { instrument, closes })
        .collect()
}

/// The signed quantity one report's orders add to `instrument`.
fn ordered(report: &Report, instrument: &Instrument) -> f64 {
    report
        .orders
        .iter()
        .filter(|order: &&Planned| order.instrument == *instrument)
        .map(Planned::delta)
        .sum()
}

const fn request<'a>(
    nav: f64,
    universe: &'a [Instrument],
    specs: &'a Specs,
    sessions: &'a [Vec<Tape<'a>>],
) -> ReplayRequest<'a> {
    ReplayRequest {
        nav,
        universe,
        specs,
        sessions,
    }
}

/// `AAA` rises through every session. `BBB` is flat for the first two and only
/// turns up in the third, so the last session is one that places an order of
/// its own and has no later close to fill it.
struct Rise {
    universe: [Instrument; 2],
    specs: Specs,
    aaa: Vec<f64>,
    bbb_still: Vec<f64>,
    bbb_rising: Vec<f64>,
}

/// One close more than the standard signal's longest window.
const BARS: usize = 127;

impl Rise {
    fn new() -> Self {
        Self {
            universe: [name("AAA"), name("BBB")],
            specs: equity(&["AAA", "BBB"]),
            aaa: path(BARS + 4, 0.002),
            bbb_still: still(BARS + 4, 100.0),
            bbb_rising: path(BARS + 4, 0.002),
        }
    }

    /// Session `index` sees `BARS + index` closes of each name.
    fn session(&self, index: usize) -> Vec<Tape<'_>> {
        let bars = BARS + index;
        let bbb: &[f64] = if index < 2 {
            &self.bbb_still[..bars]
        } else {
            &self.bbb_rising[..bars]
        };
        tapes(&self.universe, &[&self.aaa[..bars], bbb])
    }

    fn replay(&self, nav: f64, sessions: usize) -> Result<Replay, ReplayError> {
        let rows: Vec<Vec<Tape<'_>>> = (0..sessions).map(|index| self.session(index)).collect();
        paper::replay(&request(nav, &self.universe, &self.specs, &rows))
    }
}

#[test]
fn three_sessions_step_with_indexes_zero_to_two() {
    let rise = Rise::new();
    let replay = rise.replay(1_000_000.0, 3).expect("the tape applies");
    let indexes: Vec<u32> = replay
        .sessions
        .iter()
        .map(|report| report.session.index)
        .collect();
    assert_eq!(indexes, vec![0, 1, 2]);
    let dates: Vec<(i32, u8, u8)> = replay
        .sessions
        .iter()
        .map(|report| {
            let date = report.session.date;
            (date.year, date.month, date.day)
        })
        .collect();
    assert_eq!(dates, vec![(2026, 1, 1), (2026, 1, 2), (2026, 1, 3)]);
    assert_eq!(
        replay.sessions[0].session.date, FIRST_DATE,
        "session zero is the documented first date"
    );
}

#[test]
fn a_session_is_the_day_after_the_one_it_follows() {
    let rise = Rise::new();
    let replay = rise.replay(1_000_000.0, 3).expect("the tape applies");
    for pair in replay.sessions.windows(2) {
        let (earlier, later) = (&pair[0].session, &pair[1].session);
        assert_eq!(later.index, earlier.index + 1);
        assert_eq!(later.date.epoch_days(), earlier.date.epoch_days() + 1);
    }
}

#[test]
fn a_session_zero_order_is_absent_at_its_close_and_present_after_the_next() {
    let rise = Rise::new();
    let nav = 1_000_000.0;
    let aaa = name("AAA");
    let quantity = {
        let alone = rise.replay(nav, 1).expect("one session applies");
        let report = &alone.sessions[0].report;
        assert!(
            report.orders.iter().any(|order| order.instrument == aaa),
            "session zero is the initial trade, so it has to order"
        );
        assert_eq!(alone.book.positions.get(&aaa).copied().unwrap_or(0.0), 0.0);
        assert_eq!(alone.book.cash.to_bits(), nav.to_bits());
        assert_eq!(alone.book.nav.to_bits(), nav.to_bits());
        ordered(report, &aaa)
    };

    let next = rise.replay(nav, 2).expect("two sessions apply");
    let mark = rise.aaa[BARS];
    let position = next.book.positions[&aaa];
    assert_eq!(position.to_bits(), quantity.to_bits());
    let spent = quantity * mark;
    let marked = position * mark;
    assert_eq!(next.book.cash.to_bits(), (nav - spent).to_bits());
    assert_eq!(next.book.nav.to_bits(), (nav - spent + marked).to_bits());
}

#[test]
fn the_last_session_leaves_its_orders_unfilled() {
    let rise = Rise::new();
    let nav = 1_000_000.0;
    let aaa = name("AAA");
    let bbb = name("BBB");
    let replay = rise.replay(nav, 3).expect("three sessions apply");
    let last = &replay.sessions.last().expect("three sessions").report;
    assert!(
        last.orders
            .iter()
            .any(|order| order.instrument == bbb && order.side == Side::Buy),
        "the last session has to order {bbb} for this to prove anything"
    );
    assert_eq!(
        replay.book.positions.get(&bbb).copied().unwrap_or(0.0),
        0.0,
        "an order decided at the last close has no later close to fill at"
    );
    let filled: f64 = replay.sessions[..2]
        .iter()
        .map(|session| ordered(&session.report, &aaa))
        .sum();
    assert_eq!(replay.book.positions[&aaa].to_bits(), filled.to_bits());
}

#[test]
fn a_buy_the_report_refused_does_not_change_cash() {
    let universe = [name("AAA")];
    // Margin far above NAV refuses the buy, so the order is still cash-funded
    // and the refusal is the risk check's rather than the machine's cash check.
    let specs = Specs::new([(
        name("AAA"),
        ContractSpec {
            margin_per_contract: Some(10_000_000.0),
            ..ContractSpec::equity()
        },
    )]);
    let closes = path(BARS, 0.002);
    let row = tapes(&universe, &[&closes]);
    let nav = 1_000_000.0;
    let replay = paper::replay(&request(nav, &universe, &specs, &[row])).expect("one session");
    let report = &replay.sessions[0].report;
    assert!(
        report
            .refused
            .iter()
            .any(|refusal| refusal.order.side == Side::Buy),
        "the margin check has to refuse the buy"
    );
    assert_eq!(
        report.orders.len(),
        0,
        "a refused buy leaves nothing to send"
    );
    assert_eq!(replay.book.cash.to_bits(), nav.to_bits());
    assert_eq!(replay.book.positions.len(), 0, "nothing was bought");
}

#[test]
fn a_fill_that_would_overdraw_stops_the_replay() {
    let rise = Rise::new();
    let nav = 1_000_000.0;
    let quantity = {
        let alone = rise.replay(nav, 1).expect("one session applies");
        ordered(&alone.sessions[0].report, &name("AAA"))
    };
    assert!(quantity > 0.0, "the shortfall test needs a buy");

    // The next close is ten times the price the order was sized at, so the
    // full planned quantity no longer fits in cash.
    let mut gap = still(BARS, rise.aaa[BARS - 1]);
    gap.push(rise.aaa[BARS - 1] * 10.0);
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let first = tapes(&universe, &[&rise.aaa[..BARS]]);
    let second = tapes(&universe, &[&gap]);
    let error = paper::replay(&request(nav, &universe, &specs, &[first, second]))
        .expect_err("ten times the planned notional cannot fit");
    assert_eq!(
        error,
        ReplayError::Cash {
            instrument: name("AAA"),
            notional: quantity * gap[BARS],
            cash: nav,
        }
    );
}

#[test]
fn a_nav_under_the_floor_still_runs() {
    let rise = Rise::new();
    let nav = machine::SURVIVAL_MIN_NAV / 2.0;
    let replay = rise.replay(nav, 3).expect("the floor is the machine's");
    assert_eq!(replay.sessions.len(), 3);
    assert_eq!(replay.sessions[0].report.capital, Capital::Closed { nav });
    assert_eq!(
        replay.book.positions.len(),
        0,
        "a closed book opens nothing"
    );
    assert_eq!(replay.book.cash.to_bits(), nav.to_bits());
    assert_eq!(replay.book.nav.to_bits(), nav.to_bits());
}

#[test]
fn the_ending_book_marks_every_name_at_the_last_close() {
    let rise = Rise::new();
    let replay = rise.replay(1_000_000.0, 3).expect("three sessions apply");
    let prices = &replay.book.prices;
    assert_eq!(prices[&name("AAA")].to_bits(), rise.aaa[BARS + 1].to_bits());
    assert_eq!(
        prices[&name("BBB")].to_bits(),
        rise.bbb_rising[BARS + 1].to_bits()
    );
    let marked = AccountSnapshot::new(
        replay.book.nav,
        replay.book.cash,
        replay
            .book
            .positions
            .iter()
            .map(|(instrument, quantity)| (instrument.clone(), *quantity)),
        prices
            .iter()
            .map(|(instrument, price)| (instrument.clone(), *price)),
    )
    .expect("the ending book is a valid snapshot");
    assert_eq!(marked.marked_nav().to_bits(), replay.book.nav.to_bits());
}

#[test]
fn the_breaker_runs_through_submitted_fills_and_reconciled() {
    // A held long gaps down far past the drawdown limit, so the fill at the
    // next close leaves a loss the breaker has to flatten. Cooldown can only
    // follow if the session that filled also reconciled, and the exit only
    // flattens if the session that placed it recorded the submission.
    let aaa = name("AAA");
    let universe = [aaa.clone()];
    let specs = equity(&["AAA"]);
    let mut closes = path(BARS, 0.002);
    let peak = closes[BARS - 1];
    closes.push(peak);
    let crash = peak * 0.4;
    closes.push(crash);
    for step in 1..=30 {
        closes.push(crash * 0.002f64.mul_add(f64::from(step), 1.0));
    }
    let rows: Vec<Vec<Tape<'_>>> = (BARS..closes.len())
        .map(|bars| tapes(&universe, &[&closes[..bars]]))
        .collect();
    let replay =
        paper::replay(&request(1_000_000.0, &universe, &specs, &rows)).expect("the crash fills");
    let reasons: Vec<Reason> = replay
        .sessions
        .iter()
        .map(|session| session.report.decision.reason)
        .collect();
    assert_eq!(
        reasons[..5],
        [
            Reason::Initial,
            Reason::NoTrigger,
            Reason::Breaker,
            Reason::Cooldown,
            Reason::Cooldown
        ]
    );
    // The reconcile lands on the first cooldown session and its decrement is
    // spent before that session reports, so one fewer Cooldown shows than the
    // cooldown length, and the re-entry follows it.
    let held = reasons
        .iter()
        .filter(|reason| **reason == Reason::Cooldown)
        .count();
    assert_eq!(held, machine::BREAKER_COOLDOWN_SESSIONS as usize - 1);
    assert_eq!(
        reasons[machine::BREAKER_COOLDOWN_SESSIONS as usize + 2],
        Reason::PostCooldown
    );
    assert_eq!(
        reasons
            .iter()
            .filter(|reason| **reason == Reason::PostCooldown)
            .count(),
        1
    );
    assert_eq!(replay.book.positions[&aaa].to_bits(), 0.0_f64.to_bits());
}

#[test]
fn a_held_name_with_no_close_stops_the_replay() {
    let aaa = name("AAA");
    let universe = [aaa.clone()];
    let specs = equity(&["AAA"]);
    let closes = path(BARS, 0.002);
    // Session 0 places a buy and session 1 fills it at the same close, so the
    // holding survives into session 2, which has no tape to mark it with.
    let first = tapes(&universe, &[&closes]);
    let second = tapes(&universe, &[&closes]);
    let third: Vec<Tape<'_>> = Vec::new();
    assert_eq!(
        paper::replay(&request(
            1_000_000.0,
            &universe,
            &specs,
            &[first, second, third]
        ))
        .expect_err("an unmarked holding cannot be stepped"),
        ReplayError::Step(machine::StepError::Unmarkable(aaa))
    );
}

#[test]
fn an_order_with_no_close_at_its_fill_session_stops_the_replay() {
    let aaa = name("AAA");
    let universe = [aaa.clone()];
    let specs = equity(&["AAA"]);
    let closes = path(BARS, 0.002);
    // Session 1 carries a tape for AAA, but it is empty, so the buy session 0
    // placed has nothing to fill at while the book holds nothing yet.
    let first = tapes(&universe, &[&closes]);
    let empty: [f64; 0] = [];
    let second = tapes(&universe, &[&empty]);
    assert_eq!(
        paper::replay(&request(1_000_000.0, &universe, &specs, &[first, second]))
            .expect_err("a buy with no close cannot fill"),
        ReplayError::Unpriced(aaa)
    );
}

#[test]
fn an_empty_run_returns_the_starting_book() {
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let nav = 1_000_000.0;
    let replay = paper::replay(&request(nav, &universe, &specs, &[])).expect("no sessions");
    assert_eq!(replay.sessions.len(), 0);
    assert_eq!(replay.book.cash.to_bits(), nav.to_bits());
    assert_eq!(replay.book.nav.to_bits(), nav.to_bits());
    assert_eq!(replay.book.positions.len(), 0);
    assert_eq!(replay.book.prices.len(), 0);
}

#[test]
fn a_close_that_cannot_mark_a_name_is_a_snapshot_error() {
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let mut closes = path(BARS, 0.002);
    *closes.last_mut().expect("a close") = 0.0;
    let row = tapes(&universe, &[&closes]);
    assert_eq!(
        paper::replay(&request(1_000_000.0, &universe, &specs, &[row]))
            .expect_err("a zero close marks nothing"),
        ReplayError::Snapshot(SnapshotError::Price {
            instrument: name("AAA"),
            value: 0.0,
        })
    );
}
