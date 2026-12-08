// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The replay's contract: next-close fills, a refused buy that spends nothing,
//! a shortfall that stops the run, and a book the floor does not suppress.

use machine::{Capital, RefusalReason, Report, Tape};
use paper::{FIRST_DATE, Replay, ReplayError, ReplayRequest};
use trading_core::{
    AccountSnapshot, ContractSpec, Instrument, Planned, Reason, Rejection, Side, SnapshotError,
    Specs,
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

/// `AAA` and `BBB` both rise through every session, and `BBB` only starts
/// rising in the third, so the last session places an order of its own and has
/// no later close to fill it.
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
        assert_eq!(alone.book.position(&aaa).to_bits(), 0.0_f64.to_bits());
        assert_eq!(alone.book.cash.to_bits(), nav.to_bits());
        assert_eq!(alone.book.nav.to_bits(), nav.to_bits());
        ordered(report, &aaa)
    };

    let next = rise.replay(nav, 2).expect("two sessions apply");
    let mark = rise.aaa[BARS];
    let position = next.book.position(&aaa);
    let spent = quantity * mark;
    assert_eq!(position.to_bits(), quantity.to_bits());
    assert_eq!(next.book.cash.to_bits(), (nav - spent).to_bits());
    let marked = position.mul_add(mark, nav - spent);
    assert_eq!(next.book.nav.to_bits(), marked.to_bits());
    assert_eq!(
        next.sessions[1].nav.to_bits(),
        next.book.nav.to_bits(),
        "a session with no fill reports the book it steps from"
    );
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
        replay.book.position(&bbb).to_bits(),
        0.0_f64.to_bits(),
        "an order decided at the last close has no later close to fill at"
    );
    // Every session that released an order for AAA filled at the next close.
    let filling: f64 = replay.sessions[..2]
        .iter()
        .filter(|session| !session.report.orders.is_empty())
        .map(|session| ordered(&session.report, &aaa))
        .sum();
    assert_eq!(replay.book.position(&aaa).to_bits(), filling.to_bits());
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
    let closes = path(BARS + 1, 0.002);
    let first = tapes(&universe, &[&closes[..BARS]]);
    let second = tapes(&universe, &[&closes]);
    let nav = 1_000_000.0;
    let replay =
        paper::replay(&request(nav, &universe, &specs, &[first, second])).expect("two sessions");
    let report = &replay.sessions[0].report;
    assert_eq!(
        report.orders.len(),
        0,
        "a refused buy leaves nothing to send"
    );
    assert!(
        report.refused.iter().any(|refusal| {
            refusal.order.side == Side::Buy
                && matches!(
                    refusal.reason,
                    RefusalReason::Risk(Rejection::Margin { .. })
                )
        }),
        "the margin check has to refuse the buy, not the cash check"
    );
    assert_eq!(
        replay.book.cash.to_bits(),
        nav.to_bits(),
        "the next close had nothing to fill"
    );
    assert_eq!(replay.book.positions.len(), 0, "nothing was bought");
    // A refused batch is not a fill, so the turnover ring never moves either.
    // Book, cash and ring are three views of the same rule, and a replay that
    // applied the refused order would move all three.
    assert_eq!(
        replay.state.memory.turnover_next, 0,
        "a refused buy books no turnover"
    );
    assert!(
        replay.state.memory.turnover.iter().all(|slot| *slot == 0.0),
        "a refused buy leaves the ring empty"
    );
}

#[test]
fn a_session_that_fills_one_name_still_holds_the_other() {
    let universe = [name("AAA"), name("BBB")];
    // AAA is refused for margin, so only BBB's buy is approved.
    let specs = Specs::new([
        (
            name("AAA"),
            ContractSpec {
                margin_per_contract: Some(10_000_000.0),
                ..ContractSpec::equity()
            },
        ),
        (name("BBB"), ContractSpec::equity()),
    ]);
    let closes = path(BARS + 1, 0.002);
    let first = tapes(&universe, &[&closes[..BARS], &closes[..BARS]]);
    let second = tapes(&universe, &[&closes, &closes]);
    let nav = 1_000_000.0;
    let replay =
        paper::replay(&request(nav, &universe, &specs, &[first, second])).expect("two sessions");
    let aaa = name("AAA");
    let bbb = name("BBB");
    let approved = ordered(&replay.sessions[0].report, &bbb);
    assert!(approved > 0.0, "the approved buy has to be a buy");
    assert!(
        replay.sessions[0]
            .report
            .refused
            .iter()
            .any(|refusal| refusal.order.instrument == aaa),
        "AAA is the name the batch refuses"
    );
    assert_eq!(replay.book.position(&aaa).to_bits(), 0.0_f64.to_bits());
    assert_eq!(replay.book.position(&bbb).to_bits(), approved.to_bits());
    assert_eq!(
        replay.book.cash.to_bits(),
        approved.mul_add(-closes[BARS], nav).to_bits()
    );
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
    // full planned quantity no longer fits in cash. The third session carries a
    // zero close: a replay that stepped past the shortfall would reach it and
    // report a snapshot error instead.
    let mut gap = still(BARS, rise.aaa[BARS - 1]);
    gap.push(rise.aaa[BARS - 1] * 10.0);
    let zero = still(BARS, 0.0);
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let first = tapes(&universe, &[&rise.aaa[..BARS]]);
    let second = tapes(&universe, &[&gap]);
    let third = tapes(&universe, &[&zero]);
    let error = paper::replay(&request(nav, &universe, &specs, &[first, second, third]))
        .expect_err("ten times the planned notional cannot fit");
    assert_eq!(
        error,
        ReplayError::Cash {
            instrument: name("AAA"),
            notional: quantity * gap[BARS],
            cash: nav,
        },
        "the shortfall stops the run before the zero close is read"
    );
}

#[test]
fn a_nav_under_the_floor_still_runs() {
    let rise = Rise::new();
    let nav = machine::SURVIVAL_MIN_NAV / 2.0;
    let replay = rise.replay(nav, 3).expect("the floor is the machine's");
    let capitals: Vec<Capital> = replay
        .sessions
        .iter()
        .map(|session| session.report.capital)
        .collect();
    assert_eq!(capitals, vec![Capital::Closed { nav }; 3]);
    assert_eq!(
        replay.book.positions.len(),
        0,
        "a closed book opens nothing"
    );
    assert_eq!(replay.book.cash.to_bits(), nav.to_bits());
    assert_eq!(replay.book.nav.to_bits(), nav.to_bits());
}

#[test]
fn a_book_that_crosses_the_floor_mid_run_flattens() {
    let aaa = name("AAA");
    let universe = [aaa.clone()];
    let specs = equity(&["AAA"]);
    // Session 0 opens a long just above the floor, session 1 fills it at the
    // same mark, session 2's close gaps down through the floor and orders the
    // flatten, and session 3 fills that flatten at the same trough.
    let mut closes = path(BARS, 0.002);
    let peak = closes[BARS - 1];
    closes.push(peak);
    closes.push(peak * 0.90);
    closes.push(peak * 0.90);
    let rows: Vec<Vec<Tape<'_>>> = (BARS..BARS + 4)
        .map(|bars| tapes(&universe, &[&closes[..bars]]))
        .collect();
    let nav = machine::SURVIVAL_MIN_NAV + 10.0;
    let replay = paper::replay(&request(nav, &universe, &specs, &rows)).expect("the run applies");
    let crossing = replay
        .sessions
        .iter()
        .find(|session| session.report.capital != Capital::Open)
        .expect("the gap takes the book under the floor");
    let Capital::Closed { nav: floor } = crossing.report.capital else {
        panic!("the crossing session has to be closed");
    };
    assert!(floor < machine::SURVIVAL_MIN_NAV);
    assert_eq!(
        crossing.report.decision.reason,
        Reason::SignalChange,
        "the signal also turned, so the reason names that rather than the floor"
    );
    assert!(
        crossing
            .report
            .orders
            .iter()
            .all(|order| order.side == Side::Sell),
        "a closed book may only reduce"
    );
    assert_eq!(
        replay.book.position(&aaa).to_bits(),
        0.0_f64.to_bits(),
        "the flatten filled at the next close"
    );
}

#[test]
fn the_calendar_fires_on_the_first_session_of_a_month() {
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let closes = path(BARS + 40, 0.004);
    let rows: Vec<Vec<Tape<'_>>> = (BARS..BARS + 40)
        .map(|bars| tapes(&universe, &[&closes[..bars]]))
        .collect();
    let replay =
        paper::replay(&request(1_000_000.0, &universe, &specs, &rows)).expect("the run applies");
    assert_eq!(
        replay.sessions[31].session.date,
        trading_core::CivilDate {
            year: 2026,
            month: 2,
            day: 1
        }
    );
    assert_eq!(
        replay.sessions[31].report.decision.reason,
        Reason::Calendar,
        "the month boundary reaches the machine through next_session"
    );
    assert_eq!(
        replay.sessions[30].report.decision.reason,
        Reason::NoTrigger
    );
    assert_eq!(
        replay.sessions[32].report.decision.reason,
        Reason::NoTrigger
    );
}

#[test]
fn the_breaker_runs_through_submitted_fills_and_reconciled() {
    // A held long gaps down far past the drawdown limit, so the fill at the
    // next close leaves a loss the breaker has to flatten. Cooldown only
    // follows if the session that filled also reconciled.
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
    assert_eq!(replay.book.position(&aaa).to_bits(), 0.0_f64.to_bits());
    // Re-entry resets the drawdown baseline to the trough, which is the only
    // place the peak ever falls.
    let reentry = reasons
        .iter()
        .position(|reason| *reason == Reason::PostCooldown)
        .expect("the cooldown ends");
    assert_eq!(
        replay.state.memory.peak_nav.to_bits(),
        replay.sessions[reentry].nav.to_bits()
    );
    assert_eq!(
        replay
            .state
            .memory
            .turnover
            .iter()
            .filter(|slot| **slot > 0.0)
            .count(),
        2,
        "the open and the flatten are the two fills of the run"
    );
}

#[test]
fn the_ring_only_ages_on_a_session_that_fills() {
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    // Session 0 orders, session 1 fills, and session 2 is quiet. If a quiet
    // session wrote a zero slot, turnover_next would be 2.
    let closes = path(BARS + 2, 0.002);
    let rows: Vec<Vec<Tape<'_>>> = (BARS..BARS + 3)
        .map(|bars| tapes(&universe, &[&closes[..bars]]))
        .collect();
    let replay =
        paper::replay(&request(1_000_000.0, &universe, &specs, &rows)).expect("the run applies");
    assert!(
        replay.sessions[2].report.orders.is_empty(),
        "the third session has to be quiet for this to prove anything"
    );
    assert_eq!(
        replay.state.memory.turnover_next, 1,
        "only the session that filled wrote a slot"
    );
    assert!(
        replay.state.memory.turnover[1..]
            .iter()
            .all(|slot| *slot == 0.0)
    );
}

#[test]
fn the_replay_reports_the_state_the_packet_needs() {
    let rise = Rise::new();
    let nav = 1_000_000.0;
    let replay = rise.replay(nav, 3).expect("three sessions apply");
    assert_eq!(replay.start_nav.to_bits(), nav.to_bits());
    // The replay never calls `offer`, so the coefficients are the standard set.
    let params = replay.state.params;
    assert_eq!(params.slow_lookback, 126);
    assert_eq!(params.fast_lookback, 21);
    assert_eq!(params.vol_lookback, 21);
    assert_eq!(params.z_enter.to_bits(), 0.50_f64.to_bits());
    assert_eq!(params.z_exit.to_bits(), 0.0_f64.to_bits());
    assert_eq!(params.target_vol.to_bits(), 0.08_f64.to_bits());
    assert_eq!(params.max_weight.to_bits(), 0.20_f64.to_bits());
    assert_eq!(params.gross_cap.to_bits(), 0.40_f64.to_bits());
    let turnover: f64 = replay.state.memory.turnover.iter().sum();
    assert!(turnover > 0.0, "the fills left turnover in the ring");
    assert!(replay.state.memory.peak_nav >= nav);
    assert_eq!(replay.state.index, Some(2));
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
fn a_held_name_with_no_close_stops_the_replay() {
    let aaa = name("AAA");
    let universe = [aaa.clone()];
    let specs = equity(&["AAA"]);
    let closes = path(BARS, 0.002);
    // Session 0 places a buy and session 1 fills it at session 1's close, so
    // the holding survives into session 2, which has no tape to mark it with.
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

#[test]
fn a_starting_nav_that_cannot_be_a_book_is_refused_before_any_session() {
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    for nav in [0.0, -5.0, f64::NAN, f64::INFINITY] {
        let error = paper::replay(&request(nav, &universe, &specs, &[]))
            .expect_err("a run with no session still has to start from a book");
        // NaN never equals itself, so the variant and the bits are what compare.
        let ReplayError::Snapshot(SnapshotError::Nav(refused)) = error else {
            panic!("nav {nav} was not refused as a NAV");
        };
        assert_eq!(
            refused.to_bits(),
            nav.to_bits(),
            "nav {nav} is not a book and is named in the error"
        );
    }
}

#[test]
fn an_empty_run_returns_the_starting_book() {
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let nav = 1_000_000.0;
    let replay = paper::replay(&request(nav, &universe, &specs, &[])).expect("no sessions");
    assert_eq!(replay.start_nav.to_bits(), nav.to_bits());
    assert_eq!(replay.sessions.len(), 0);
    assert_eq!(replay.book.cash.to_bits(), nav.to_bits());
    assert_eq!(replay.book.nav.to_bits(), nav.to_bits());
    assert_eq!(replay.book.positions.len(), 0);
    assert_eq!(replay.book.prices.len(), 0);
    assert_eq!(replay.state.index, None);
    assert!(
        replay.state.memory.peak_nav.to_bits() == 0.0_f64.to_bits(),
        "a run with no session has no peak"
    );
    assert!(
        replay.state.memory.turnover.iter().all(|slot| *slot == 0.0),
        "a run with no session wrote no turnover"
    );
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
    // `book.nav` and `marked_nav()` are the same multiplier-aware total, so
    // assert both identity and agreement. `Rise` is equity-only; the
    // multiplier-10 weight below covers the case a multiplier changes.
    let marked: f64 = replay
        .book
        .positions
        .iter()
        .map(|(instrument, quantity)| {
            let close = replay.book.prices[instrument];
            let spec = rise
                .specs
                .get(instrument)
                .expect("the fixture specs every name it holds");
            quantity * spec.unit_notional(close).expect("a positive close")
        })
        .sum();
    assert!((replay.book.nav - (replay.book.cash + marked)).abs() < 1e-6);
    assert!(
        (replay.book.marked_nav(&rise.specs) - replay.book.nav).abs() < 1e-6,
        "marked_nav reads the same unit notional the book was marked with"
    );
    let last = replay.sessions.last().expect("three sessions");
    assert_eq!(last.nav.to_bits(), replay.book.nav.to_bits());
}

/// A multiplied holding is weighed against the unit notional it was bought
/// with, so a book on target is not drifted at any multiplier.
///
/// Before the `machine` fix this test pinned the opposite: the machine weighed a
/// held contract at `quantity * close / nav`, and the drift gate read that
/// figure, so at a multiplier of ten its 0.19 target read back as 0.019 and a
/// position on target cleared the 0.05 band. The multiplier-10 column now loses
/// that session, and ordering and drift agree with the multiplier-1 column.
#[test]
fn a_multiplied_holding_is_not_reported_as_drifted_by_the_machine() {
    /// The sessions that drifted, and the sessions that ordered.
    fn outcomes(multiplier: f64) -> (Vec<usize>, Vec<usize>) {
        let aaa = name("AAA");
        let universe = [aaa.clone()];
        let specs = Specs::new([(
            aaa,
            ContractSpec {
                multiplier,
                ..ContractSpec::equity()
            },
        )]);
        let closes = path(BARS + 30, 0.005);
        let rows: Vec<Vec<Tape<'_>>> = (BARS..BARS + 30)
            .map(|bars| tapes(&universe, &[&closes[..bars]]))
            .collect();
        let replay =
            paper::replay(&request(1_000_000.0, &universe, &specs, &rows)).expect("applies");
        let drifted = replay
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| session.report.decision.reason == Reason::Drift)
            .map(|(index, _)| index)
            .collect();
        let ordered = replay
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| !session.report.orders.is_empty())
            .map(|(index, _)| index)
            .collect();
        (drifted, ordered)
    }

    // The tape's true drift stays inside the band, so neither column drifts and
    // the multiplier-10 book orders at the sessions the multiplier-1 book does.
    let (equity_drift, equity_orders) = outcomes(1.0);
    let (levered_drift, levered_orders) = outcomes(10.0);
    assert!(
        equity_drift.is_empty(),
        "an equity book that stays on target cannot drift"
    );
    assert!(
        !equity_orders.is_empty(),
        "the tape has to trade for the order comparison to prove anything"
    );
    assert_eq!(
        levered_drift, equity_drift,
        "a held weight measured against its own unit notional cannot drift the multiplier-10 book"
    );
    assert_eq!(
        levered_orders, equity_orders,
        "the multiplier-10 book trades the sessions the multiplier-1 book does"
    );
}

/// With the drift gate silenced by a true drift inside the band, the turnover
/// veto still charges the trigger `target.turnover_to(realized)`, so a blind
/// realized weight inflates the increment and vetoes trades a correct weight
/// would allow. On this tape the blind weight vetoes 243 sessions against the
/// 139 a correct one does.
#[test]
fn a_multiplied_book_vetoes_the_same_sessions_on_turnover() {
    fn vetoes(multiplier: f64) -> usize {
        let aaa = name("AAA");
        let universe = [aaa.clone()];
        let specs = Specs::new([(
            aaa,
            ContractSpec {
                multiplier,
                ..ContractSpec::equity()
            },
        )]);
        let closes = path(BARS + 400, 0.0005);
        let rows: Vec<Vec<Tape<'_>>> = (BARS..BARS + 400)
            .map(|bars| tapes(&universe, &[&closes[..bars]]))
            .collect();
        let replay =
            paper::replay(&request(1_000_000.0, &universe, &specs, &rows)).expect("applies");
        replay
            .sessions
            .iter()
            .filter(|session| session.report.decision.reason == Reason::TurnoverBudget)
            .count()
    }

    let equity = vetoes(1.0);
    assert!(
        equity > 0,
        "the tape has to veto sessions for this to prove anything"
    );
    assert_eq!(
        vetoes(10.0),
        equity,
        "a weight measured against its own unit notional vetoes the sessions the multiplier-1 book does"
    );
}

#[test]
fn a_tape_outside_the_universe_cannot_halt_the_run() {
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let closes = path(BARS, 0.002);
    let stray = [name("ZZZ")];
    let zero = still(BARS, 0.0);
    let row = tapes(&universe, &[&closes])
        .into_iter()
        .chain(tapes(&stray, &[&zero]))
        .collect::<Vec<_>>();
    let replay = paper::replay(&request(1_000_000.0, &universe, &specs, &[row]))
        .expect("a name the machine ignores cannot stop the replay");
    assert_eq!(replay.book.prices.len(), 1);
    assert!(replay.book.prices.contains_key(&name("AAA")));
    let _: &AccountSnapshot = &replay.book;
}

#[test]
fn a_multiplier_above_one_does_not_lose_value_at_a_fill() {
    let aaa = name("AAA");
    let universe = [aaa.clone()];
    let specs = Specs::new([(
        aaa.clone(),
        ContractSpec {
            multiplier: 10.0,
            ..ContractSpec::equity()
        },
    )]);
    let closes = path(BARS + 2, 0.002);
    let rows: Vec<Vec<Tape<'_>>> = (BARS..BARS + 3)
        .map(|bars| tapes(&universe, &[&closes[..bars]]))
        .collect();
    let nav = 1_000_000.0;
    let replay = paper::replay(&request(nav, &universe, &specs, &rows)).expect("the run applies");
    assert!(
        replay.sessions[0]
            .report
            .orders
            .iter()
            .any(|order| order.instrument == aaa),
        "session zero has to order for this to prove anything"
    );
    assert!(replay.book.position(&aaa) > 0.0, "the buy has to fill");
    // The fill at session one's close buys a contract worth what it charged,
    // so the book does not move. Marking `quantity * close` instead of the unit
    // notional reports 830,049 here, a 17% loss from a trade that never lost.
    assert_eq!(
        replay.sessions[1].nav.to_bits(),
        nav.to_bits(),
        "a fill at its own mark cannot change NAV"
    );
    let close = closes[BARS + 1];
    let marked = (replay.book.position(&aaa) * close).mul_add(10.0, replay.book.cash);
    assert!((replay.book.nav - marked).abs() < 1e-6);
    assert!(
        replay.book.nav > 900_000.0,
        "a 10x contract cannot lose 17% on one trade"
    );
}
