//! Replay [`Machine`] on a paper book.
//!
//! The research loop is the one in `quantjourney-bt`: closes become a signal,
//! the signal becomes orders, orders become fills, and the fills become the
//! next book. This crate is that loop and nothing else. It is not a second
//! strategy, and it never places an order anywhere. It calls [`Machine::step`]
//! once per session and applies only the orders that step approved. Nothing
//! here holds a connection, names a venue, or reads a clock.
//!
//! # Book
//!
//! The caller passes the starting NAV, the universe, the specs, and one entry
//! per session. Each entry is that session's tapes, oldest close first, so the
//! tape is the history the signal reads and its last close is the session's
//! mark. A tape for a name outside the universe is ignored, as
//! [`Machine::step`] ignores it. The book starts flat with cash equal to NAV.
//!
//! A position quantity is in contract units, the same unit
//! [`trading_core::ContractSpec::unit_notional`] scales sizing by and the
//! machine's cash check charges. NAV at a session is therefore
//! `cash + sum(quantity * close * multiplier)`; marking `quantity * close`
//! would value a 10x contract at a tenth of what it cost and lose the rest of
//! the NAV at every fill.
//!
//! The machine does not share that mark. It computes a holding's realized
//! weight as `quantity * close / nav`, with no multiplier, so at any multiplier
//! other than one it understates the position by exactly that factor. Two
//! readers take that weight. The drift gate compares it against the target, so
//! a replay of a book at a multiplier above one reports `Drift` on positions
//! the marks say are on target. The turnover-budget veto also charges the
//! trigger `target.turnover_to(realized)`, so the same blind figure inflates
//! the increment the annual budget is charged and vetoes trades a correct
//! weight would allow; that effect is independent of the drift gate. The risk
//! caps do not have this gap: `risk::project` scales by `unit_notional`, so a
//! contract is sized and capped correctly and then reported to the policy gate
//! at a fraction of its weight. [`AccountSnapshot::marked_nav`] is
//! multiplier-blind for the same reason. Closing the gap means changing
//! `realized_weights` for the live loop as well, which is a `machine` fix and
//! outside this crate; until it lands, a replay at a multiplier other than one
//! decides its drift and turnover-budget sessions from a weight model that
//! disagrees with the book it just marked, and so trades a different amount and
//! not merely labels different sessions. A follow-up issue owns it, and
//! `a_multiplied_holding_is_reported_as_drifted_by_the_machine` pins the
//! current behaviour as that issue's target.
//!
//! A run is one currency; nothing here converts. An approved order with no
//! close at the session it fills in is [`ReplayError::Unpriced`], and a held
//! name with no close at the session that steps is [`StepError::Unmarkable`],
//! which this crate returns unchanged.
//!
//! Cash is full notional, so this is a cash book. A contract with a
//! `margin_per_contract` is charged its notional here while the machine charges
//! nothing for it, so a futures order the machine approves can stop the replay
//! with [`ReplayError::Cash`].
//!
//! # Fill timing
//!
//! An order decided at session `t` fills at session `t+1`'s close, for the
//! full planned quantity: a buy spends `quantity * close * multiplier` and a
//! sell adds it. The fills are applied at the top of session `t+1`, before
//! that session is stepped, so the decision at `t+1` reads the book the fills
//! produced. The orders of the last session never fill, because there is no
//! later close.
//!
//! A session whose report has orders calls [`Machine::record_submitted`] with
//! that decision's reason, and those orders are held until the next close. The
//! session that fills them calls [`Machine::record_fill`] once for the summed
//! notional, against the NAV the fills left, then [`Machine::record_reconciled`]
//! with the reason the orders were submitted on. An order the report lists as
//! refused is never applied, because it is not one of the approved orders.
//!
//! The ring is written only by a session that fills something, while the live
//! shell writes a zero on a quiet session to age the window. Below 252 fill
//! sessions the ring never rotates, so a trade early in the tape stays in the
//! turnover sum for the rest of the run. Because a fill at its own mark leaves
//! NAV unchanged, the NAV after the fills and the session's opening NAV are the
//! same figure, so the two divisors agree. Both divergences are intended for a
//! research loop that trades only on a trigger rather than every session.
//!
//! A fill that would take cash below zero is not applied. The replay stops
//! with [`ReplayError::Cash`] rather than borrowing the difference.
//!
//! A NAV below [`machine::SURVIVAL_MIN_NAV`] still runs. The floor is the
//! machine's, and a closed book is a report like any other.
//!
//! # When the run ends unsettled
//!
//! The last session's orders never fill, so a run that ends on a `Breaker`
//! decision exports [`trading_core::Breaker::ExitPending`]: the machine is
//! still waiting for the flatten to reach the book. Ten more sessions would
//! finish that transition; a replay that stops here has not. A caller reading
//! [`Replay::state`] must treat `ExitPending` or `ReentryPending` as "this
//! series ended mid-transition", not as a settled breaker. [`Replay`] does not
//! hide it, because the state is the machine's and the caller decides whether
//! to extend the tape.
//!
//! # Dates
//!
//! [`StepRequest`] wants a [`Session`] with a date, and the caller's sessions
//! carry closes rather than dates. Session `i` is dated `i` consecutive
//! calendar days after [`FIRST_DATE`], and its `next_session` is the session
//! after it, absent on the last. Consecutive days are enough for the
//! month-start schedule, which asks only whether the month changed: a month
//! boundary falls on a session, and a run of 32 sessions reaches February. The
//! mapping is a function of the index alone, so a replay reads no clock and
//! two replays of the same input decide the same sessions.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use machine::{Machine, MachineState, Report, StepError, StepRequest, Tape};
use trading_core::{
    AccountSnapshot, CivilDate, FLAT_TOLERANCE, Instrument, Planned, Session, SnapshotError, Specs,
};

mod packet;

pub use packet::{Coefficients, decode_coefficients, encode};

/// The date session zero carries. Every later session is the next calendar day.
pub const FIRST_DATE: CivilDate = CivilDate {
    year: 2026,
    month: 1,
    day: 1,
};

/// Everything one replay reads.
#[derive(Clone, Copy, Debug)]
pub struct ReplayRequest<'a> {
    /// Starting net liquidation. Cash starts equal to it and the book is flat.
    pub nav: f64,
    /// Names the signal may open.
    pub universe: &'a [Instrument],
    /// Contract specs the orders are sized and filled with.
    pub specs: &'a Specs,
    /// One entry per session, oldest first. Each is that session's tapes,
    /// oldest close first; the last close of a tape is the session's mark.
    pub sessions: &'a [Vec<Tape<'a>>],
}

/// What one session decided, with the book it decided from.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionReport {
    /// The index and the date [`FIRST_DATE`] maps it to.
    pub session: Session,
    /// The book's NAV when this session stepped, after the previous session's
    /// fills and marked at this session's closes.
    pub nav: f64,
    /// The machine's report for that session.
    pub report: Report,
}

/// One replay's reports, the book the last close left, and the machine's memory.
#[derive(Clone, Debug, PartialEq)]
pub struct Replay {
    /// The NAV the book started with, equal to the starting cash.
    pub start_nav: f64,
    /// Oldest first. Position `i` is the session with index `i`.
    pub sessions: Vec<SessionReport>,
    /// The ending book. The last session's orders are not in it.
    pub book: AccountSnapshot,
    /// The machine after the last session, as [`Machine::export`] copies it.
    ///
    /// `state.params` are the coefficients the run traded on. [`replay`] never
    /// calls [`Machine::offer`], so they are [`machine::Machine::admitted`]'s
    /// standard set. `state.memory.peak_nav` is the drawdown baseline, and
    /// `state.memory.turnover` is the rolling ring; its sum is the turnover the
    /// budget reads, as [`trading_core::RebalanceState::restore`] adds it.
    ///
    /// `state.memory.breaker` can be [`trading_core::Breaker::ExitPending`] or
    /// [`trading_core::Breaker::ReentryPending`], because the last session's
    /// orders never fill and the transition those orders would finish is still
    /// pending. Treat either as an unfinished run, not a settled breaker.
    pub state: MachineState,
}

/// Why a replay stopped.
#[derive(Clone, Debug, PartialEq)]
pub enum ReplayError {
    /// An approved order's name had no usable close in the session it fills
    /// in, so the fill cannot be priced.
    Unpriced(Instrument),
    /// The starting NAV, or a session's book, was not a valid snapshot.
    Snapshot(SnapshotError),
    /// The machine refused a session, or could not mark a held name.
    Step(StepError),
    /// A buy would have taken cash below zero. `cash` is what the batch had
    /// left before that order, and `notional` is what the order needed.
    Cash {
        instrument: Instrument,
        notional: f64,
        cash: f64,
    },
}

impl fmt::Display for ReplayError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unpriced(instrument) => write!(formatter, "no usable close to fill {instrument}"),
            Self::Snapshot(error) => write!(formatter, "book: {error}"),
            Self::Step(error) => write!(formatter, "session: {error}"),
            Self::Cash {
                instrument,
                notional,
                cash,
            } => write!(
                formatter,
                "buying {notional} of {instrument} on {cash} cash"
            ),
        }
    }
}

impl Error for ReplayError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Snapshot(error) => Some(error),
            Self::Step(error) => Some(error),
            Self::Unpriced(_) | Self::Cash { .. } => None,
        }
    }
}

/// The book one session's approved orders left, and what they traded.
#[derive(Debug)]
struct Filled {
    cash: f64,
    positions: BTreeMap<Instrument, f64>,
    notional: f64,
}

/// Run the machine over every session in `request`.
///
/// # Errors
///
/// [`ReplayError::Snapshot`] when the starting NAV or a session's book is not a
/// valid snapshot, [`ReplayError::Step`] when the machine refuses a session,
/// [`ReplayError::Unpriced`] when an approved order cannot be priced at the
/// close it fills in, and [`ReplayError::Cash`] when a buy would overdraw.
pub fn replay(request: &ReplayRequest<'_>) -> Result<Replay, ReplayError> {
    let mut machine = Machine::conservative(request.specs.clone(), request.universe.to_vec());
    let mut cash = request.nav;
    let mut positions = BTreeMap::<Instrument, f64>::new();
    let mut sessions: Vec<SessionReport> = Vec::with_capacity(request.sessions.len());
    // The starting book, so a run with no session still returns a valid one and
    // the starting NAV is checked before the loop. Every session replaces it.
    let mut book = snapshot(request.nav, request.nav, &positions, &BTreeMap::new())?;

    for (index, tapes) in request.sessions.iter().enumerate() {
        let prices = marks(tapes, request.universe);

        // The previous session's orders fill here, before this one is stepped,
        // so this session decides from the book they produced. The book is
        // moved into the fill and only comes back when every order fitted, so
        // a stop leaves the caller's book where the last close put it.
        if let Some(previous) = sessions.last().map(|session| &session.report)
            && !previous.orders.is_empty()
        {
            let filled = fill(&previous.orders, &prices, request.specs, cash, positions)?;
            cash = filled.cash;
            positions = filled.positions;
            // The ring takes the notional against the book the fills produced,
            // and the reconcile follows the fill, so a breaker that tripped on
            // an exit starts its cooldown only once the book shows that exit.
            machine.record_fill(
                filled.notional,
                book_nav(cash, &positions, &prices, request.specs),
            );
            machine.record_reconciled(previous.decision.reason);
        }

        let session = session_at(index);
        book = snapshot(
            book_nav(cash, &positions, &prices, request.specs),
            cash,
            &positions,
            &prices,
        )?;
        let next_session = next_session(index, request.sessions.len());
        let report = step_session(&mut machine, session, next_session, &book, tapes)?;
        sessions.push(SessionReport {
            session,
            nav: book.nav,
            report,
        });
    }

    Ok(Replay {
        start_nav: request.nav,
        sessions,
        book,
        state: machine.export(),
    })
}

/// Step one session, and record the submission its report releases.
fn step_session(
    machine: &mut Machine,
    session: Session,
    next_session: Option<Session>,
    account: &AccountSnapshot,
    tapes: &[Tape<'_>],
) -> Result<Report, ReplayError> {
    let report = machine
        .step(&StepRequest {
            session,
            next_session,
            account,
            tapes,
            pending: &[],
        })
        .map_err(ReplayError::Step)?;
    if !report.orders.is_empty() {
        machine.record_submitted(report.decision.reason);
    }
    Ok(report)
}

/// The session `index` carries, dated one calendar day per index.
fn session_at(index: usize) -> Session {
    let index = u32::try_from(index).unwrap_or(u32::MAX);
    Session {
        index,
        date: CivilDate::from_epoch_days(FIRST_DATE.epoch_days() + i64::from(index)),
    }
}

/// The session after `index`, or `None` when `index` is the last of `sessions`.
///
/// The machine's `MonthStart` schedule reads the previous date rather than this
/// one, so no replay output can observe this field: `None` on a non-final
/// session changes nothing, and the unit test is its only contract. It is
/// filled rather than dropped because [`StepRequest`] documents `next_session`
/// as the caller's to supply, and a future schedule (`MonthEnd`) reads it.
fn next_session(index: usize, sessions: usize) -> Option<Session> {
    (index + 1 < sessions).then(|| session_at(index + 1))
}

/// The last close of each universe name's first tape, which is that session's
/// mark.
///
/// A name that appears twice keeps its first tape, as [`Machine::step`]'s tape
/// index does, so the mark is the last close of the series the signal read. A
/// tape with no close marks nothing.
fn marks(tapes: &[Tape<'_>], universe: &[Instrument]) -> BTreeMap<Instrument, f64> {
    let mut first: BTreeMap<&Instrument, &[f64]> = BTreeMap::new();
    for tape in tapes {
        if universe.contains(tape.instrument) {
            first.entry(tape.instrument).or_insert(tape.closes);
        }
    }
    first
        .into_iter()
        .filter_map(|(instrument, closes)| closes.last().map(|close| (instrument.clone(), *close)))
        .collect()
}

/// `cash + sum(quantity * unit_notional(close))`, with an unmarked name worth
/// zero.
///
/// A holding is worth the same unit notional [`fill`] charged for it, so a fill
/// at a session's own close leaves the NAV unchanged. That unit is
/// `close * multiplier`, because a position quantity is in contract units:
/// [`ContractSpec::unit_notional`] divides NAV by it in sizing, and the
/// machine's cash check charges it.
///
/// The machine's own `realized_weights` does not apply that multiplier, so the
/// total here and the weight the machine derives from it differ at any
/// multiplier other than one. Both the drift gate and the turnover-budget veto
/// read the machine's figure, so the difference reaches the replay's decisions,
/// not only its marks. [`AccountSnapshot::marked_nav`] is likewise
/// multiplier-blind. This function marks what the book is worth; the machine's
/// weight model is a separate fix.
///
/// The zero for a missing mark is only safe for a name the book no longer
/// holds: a held name with no close is the machine's [`StepError::Unmarkable`],
/// and a book whose cash and marks are both zero would report a NAV error
/// first.
fn book_nav(
    cash: f64,
    positions: &BTreeMap<Instrument, f64>,
    prices: &BTreeMap<Instrument, f64>,
    specs: &Specs,
) -> f64 {
    let marked: f64 = positions
        .iter()
        .map(|(instrument, quantity)| {
            let unit = prices
                .get(instrument)
                .and_then(|close| specs.get(instrument)?.unit_notional(*close))
                .unwrap_or(0.0);
            quantity * unit
        })
        .sum();
    marked + cash
}

/// One session's book as the snapshot type the machine reads.
fn snapshot(
    nav: f64,
    cash: f64,
    positions: &BTreeMap<Instrument, f64>,
    prices: &BTreeMap<Instrument, f64>,
) -> Result<AccountSnapshot, ReplayError> {
    AccountSnapshot::new(
        nav,
        cash,
        positions
            .iter()
            .map(|(name, quantity)| (name.clone(), *quantity)),
        prices.iter().map(|(name, price)| (name.clone(), *price)),
    )
    .map_err(ReplayError::Snapshot)
}

/// Apply one session's approved orders at this session's closes.
///
/// The book is taken by value and mutated in place, so a batch costs no copy.
/// A buy that would leave cash below zero stops the batch and the replay: the
/// caller only receives the new book when every order fitted. A position that
/// closes to flat leaves the map, so the ending book carries no zero entries.
fn fill(
    orders: &[Planned],
    prices: &BTreeMap<Instrument, f64>,
    specs: &Specs,
    cash: f64,
    mut positions: BTreeMap<Instrument, f64>,
) -> Result<Filled, ReplayError> {
    let mut after_cash = cash;
    let mut notional = 0.0;
    for order in orders {
        let unit = prices
            .get(&order.instrument)
            .zip(specs.get(&order.instrument))
            .and_then(|(price, spec)| spec.unit_notional(*price))
            .ok_or_else(|| ReplayError::Unpriced(order.instrument.clone()))?;
        let signed = order.delta() * unit;
        let remaining = after_cash - signed;
        if remaining < 0.0 {
            return Err(ReplayError::Cash {
                instrument: order.instrument.clone(),
                notional: signed.abs(),
                cash: after_cash,
            });
        }
        let quantity = positions.entry(order.instrument.clone()).or_insert(0.0);
        *quantity += order.delta();
        if quantity.abs() <= FLAT_TOLERANCE {
            positions.remove(&order.instrument);
        }
        after_cash = remaining;
        notional += signed.abs();
    }
    Ok(Filled {
        cash: after_cash,
        positions,
        notional,
    })
}

#[cfg(test)]
// Assertions report failure by panicking, which the workspace lint set bans in
// library code.
#[allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error;

    use machine::Machine;
    use trading_core::{
        Breaker, CivilDate, ContractSpec, Instrument, Planned, Reason, Side, SnapshotError, Specs,
        sizing::Phase,
    };

    use super::{
        ReplayError, book_nav, fill, marks, next_session, session_at, snapshot, step_session,
    };

    fn name(symbol: &str) -> Instrument {
        Instrument::new(symbol)
    }

    fn equity() -> Specs {
        Specs::new([(name("AAA"), ContractSpec::equity())])
    }

    fn order(side: Side, quantity: f64) -> Planned {
        Planned {
            instrument: name("AAA"),
            side,
            quantity,
            phase: Phase::Rebalance,
        }
    }

    #[test]
    fn a_session_is_one_calendar_day_apart() {
        let first = session_at(0);
        assert_eq!(first.index, 0);
        assert_eq!(
            first.date,
            CivilDate {
                year: 2026,
                month: 1,
                day: 1
            }
        );
        assert_eq!(session_at(1).date.day, 2);
        assert_eq!(session_at(30).date.day, 31);
        assert_eq!(session_at(31).date.month, 2);
        assert_eq!(session_at(31).date.day, 1);
        // 2026 is not a leap year, so March opens on session 59.
        assert_eq!(session_at(58).date.day, 28);
        assert_eq!(session_at(59).date.day, 1);
        assert_eq!(session_at(59).date.month, 3);
        // 2028 is, so the same boundary moves a day later.
        assert_eq!(
            session_at(789).date,
            CivilDate {
                year: 2028,
                month: 2,
                day: 29
            }
        );
        assert_eq!(
            session_at(790).date,
            CivilDate {
                year: 2028,
                month: 3,
                day: 1
            }
        );
    }

    #[test]
    fn only_a_session_with_a_later_close_has_a_next_session() {
        assert_eq!(
            next_session(0, 3).map(|session| (session.index, session.date.day)),
            Some((1, 2))
        );
        assert_eq!(
            next_session(1, 3).map(|session| (session.index, session.date.day)),
            Some((2, 3))
        );
        assert!(next_session(2, 3).is_none());
        assert!(next_session(0, 1).is_none());
    }

    #[test]
    fn a_tape_outside_the_universe_is_not_a_mark() {
        let aaa = name("AAA");
        let zzz = name("ZZZ");
        let closes = [100.0, 101.0];
        let tapes = [
            super::Tape {
                instrument: &aaa,
                closes: &closes,
            },
            super::Tape {
                instrument: &zzz,
                closes: &closes,
            },
        ];
        let prices = marks(&tapes, std::slice::from_ref(&aaa));
        assert_eq!(prices.len(), 1);
        assert!((prices[&aaa] - 101.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_mark_is_the_last_close_of_a_tape() {
        let aaa = name("AAA");
        let bbb = name("BBB");
        let closes = [100.0, 101.0, 102.0];
        let empty: [f64; 0] = [];
        let universe = [aaa.clone(), bbb.clone()];
        let tapes = [
            super::Tape {
                instrument: &aaa,
                closes: &closes,
            },
            super::Tape {
                instrument: &bbb,
                closes: &empty,
            },
        ];
        let prices = marks(&tapes, &universe);
        assert_eq!(prices.len(), 1);
        assert!((prices[&aaa] - 102.0).abs() < f64::EPSILON);
        assert!(marks(&[], &universe).is_empty());
    }

    #[test]
    fn a_duplicated_name_keeps_the_tape_the_signal_read() {
        let aaa = name("AAA");
        let universe = [aaa.clone()];
        let first = [100.0, 101.0];
        let second = [200.0, 300.0];
        let tapes = [
            super::Tape {
                instrument: &aaa,
                closes: &first,
            },
            super::Tape {
                instrument: &aaa,
                closes: &second,
            },
        ];
        let prices = marks(&tapes, &universe);
        assert_eq!(prices.len(), 1);
        assert!((prices[&aaa] - 101.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_duplicated_name_with_an_empty_first_tape_has_no_mark() {
        let aaa = name("AAA");
        let universe = [aaa.clone()];
        let empty: [f64; 0] = [];
        let second = [200.0, 300.0];
        let tapes = [
            super::Tape {
                instrument: &aaa,
                closes: &empty,
            },
            super::Tape {
                instrument: &aaa,
                closes: &second,
            },
        ];
        assert!(
            marks(&tapes, &universe).is_empty(),
            "the machine reads the empty first tape, so the book cannot mark from the second"
        );
    }

    #[test]
    fn nav_marks_each_holding_at_its_unit_notional_and_counts_an_unmarked_one_as_zero() {
        let positions = [(name("AAA"), 2.0), (name("BBB"), 3.0)]
            .into_iter()
            .collect();
        let prices = [(name("AAA"), 10.0)].into_iter().collect();
        let equity = equity();
        assert!((book_nav(100.0, &positions, &prices, &equity) - 120.0).abs() < f64::EPSILON);
        assert!(
            (book_nav(100.0, &positions, &BTreeMap::new(), &equity) - 100.0).abs() < f64::EPSILON
        );
    }

    #[test]
    fn a_multiplier_marks_the_holding_at_what_the_fill_charged() {
        // Sizing divides NAV by `price * multiplier`, so one contract at 100
        // with a multiplier of two is worth 200. Marking `quantity * price`
        // would report 100 and lose 100 of NAV on a fill that never happened.
        let specs = Specs::new([(
            name("AAA"),
            ContractSpec {
                multiplier: 2.0,
                ..ContractSpec::equity()
            },
        )]);
        let positions = [(name("AAA"), 1.0)].into_iter().collect();
        let prices = [(name("AAA"), 100.0)].into_iter().collect();
        assert!((book_nav(800.0, &positions, &prices, &specs) - 1_000.0).abs() < f64::EPSILON);
    }

    #[test]
    fn the_snapshot_nav_is_the_marked_sum() {
        let positions = [(name("AAA"), 2.0)].into_iter().collect();
        let prices = [(name("AAA"), 10.0)].into_iter().collect();
        let book = snapshot(120.0, 100.0, &positions, &prices).expect("the book validates");
        assert_eq!(book.marked_nav().to_bits(), book.nav.to_bits());
    }

    #[test]
    fn a_rejected_starting_nav_is_a_snapshot_error() {
        let error = snapshot(f64::NAN, f64::NAN, &BTreeMap::new(), &BTreeMap::new())
            .expect_err("NaN is not a NAV");
        assert!(matches!(
            error,
            ReplayError::Snapshot(SnapshotError::Nav(_))
        ));
    }

    #[test]
    fn a_sale_adds_its_notional_and_a_buy_spends_it() {
        let prices = [(name("AAA"), 100.0)].into_iter().collect();
        let orders = [order(Side::Sell, 4.0), order(Side::Buy, 1.0)];
        let filled = fill(&orders, &prices, &equity(), 1_000.0, BTreeMap::new())
            .expect("1,000 funds a 100 buy");
        assert!((filled.cash - 1_300.0).abs() < f64::EPSILON);
        assert!((filled.notional - 500.0).abs() < f64::EPSILON);
        assert!((filled.positions[&name("AAA")] + 3.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_sale_funds_the_buy_that_follows_it() {
        let prices = [(name("AAA"), 100.0)].into_iter().collect();
        let orders = [order(Side::Sell, 4.0), order(Side::Buy, 1.0)];
        let filled = fill(&orders, &prices, &equity(), 0.0, BTreeMap::new())
            .expect("the sale pays for the buy");
        assert!((filled.cash - 300.0).abs() < f64::EPSILON);
        assert!((filled.positions[&name("AAA")] + 3.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_fill_merges_into_the_holding_it_was_passed() {
        let prices = [(name("AAA"), 100.0)].into_iter().collect();
        let positions: BTreeMap<_, _> = [(name("AAA"), 6.0)].into_iter().collect();
        let filled = fill(
            &[order(Side::Buy, 1.0)],
            &prices,
            &equity(),
            1_000.0,
            positions.clone(),
        )
        .expect("the buy fits");
        assert!((filled.positions[&name("AAA")] - 7.0).abs() < f64::EPSILON);
        assert!((positions[&name("AAA")] - 6.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_holding_that_closes_leaves_the_book() {
        let prices = [(name("AAA"), 100.0)].into_iter().collect();
        let positions: BTreeMap<_, _> = [(name("AAA"), 2.0)].into_iter().collect();
        let filled = fill(
            &[order(Side::Sell, 2.0)],
            &prices,
            &equity(),
            0.0,
            positions,
        )
        .expect("the sale fits");
        assert!(
            filled.positions.is_empty(),
            "a flatten to zero must not leave a zero entry behind"
        );
    }

    #[test]
    fn a_buy_past_the_cash_names_the_numbers() {
        let prices = [(name("AAA"), 100.0)].into_iter().collect();
        let error = fill(
            &[order(Side::Buy, 2.0)],
            &prices,
            &equity(),
            150.0,
            BTreeMap::new(),
        )
        .expect_err("200 does not fit in 150");
        assert_eq!(
            error,
            ReplayError::Cash {
                instrument: name("AAA"),
                notional: 200.0,
                cash: 150.0,
            }
        );
    }

    #[test]
    fn a_buy_past_the_cash_names_what_the_batch_had_left() {
        let prices = [(name("AAA"), 100.0)].into_iter().collect();
        let orders = [order(Side::Sell, 4.0), order(Side::Buy, 6.0)];
        let error = fill(&orders, &prices, &equity(), 0.0, BTreeMap::new())
            .expect_err("600 does not fit in the 400 the sale left");
        assert_eq!(
            error,
            ReplayError::Cash {
                instrument: name("AAA"),
                notional: 600.0,
                cash: 400.0,
            }
        );
    }

    #[test]
    fn a_fill_that_spends_the_last_cent_is_allowed() {
        let prices = [(name("AAA"), 100.0)].into_iter().collect();
        let filled = fill(
            &[order(Side::Buy, 2.0)],
            &prices,
            &equity(),
            200.0,
            BTreeMap::new(),
        )
        .expect("exactly 200 funds a 200 buy");
        assert_eq!(filled.cash.to_bits(), 0.0_f64.to_bits());
    }

    #[test]
    fn an_order_with_no_close_cannot_be_filled() {
        let error = fill(
            &[order(Side::Buy, 1.0)],
            &BTreeMap::new(),
            &equity(),
            100.0,
            BTreeMap::new(),
        )
        .expect_err("no mark");
        assert_eq!(error, ReplayError::Unpriced(name("AAA")));
    }

    #[test]
    fn a_stepped_breaker_decision_marks_it_submitted() {
        // ExitPending lives only between a Breaker decision's submit and the
        // next session's reconcile, so reading it here is the one way the
        // record is observable. A machine that skipped `record_submitted` would
        // still read Armed.
        let aaa = name("AAA");
        let specs = equity();
        let closes: Vec<f64> = (0..127)
            .map(|bar| f64::from(bar).mul_add(0.01, 100.0))
            .collect();
        let tape = [super::Tape {
            instrument: &aaa,
            closes: &closes,
        }];
        let mut machine = Machine::conservative(specs, [aaa.clone()]);

        let open = snapshot(
            1_000_000.0,
            1_000_000.0,
            &BTreeMap::new(),
            &[(aaa.clone(), 100.0)].into_iter().collect(),
        )
        .expect("the book validates");
        let first = step_session(
            &mut machine,
            session_at(0),
            Some(session_at(1)),
            &open,
            &tape,
        )
        .expect("session zero steps");
        assert_eq!(first.decision.reason, Reason::Initial);
        assert!(!first.orders.is_empty(), "the initial trade has to order");

        // A 54% fall under the peak the first session set.
        let held = snapshot(
            460_000.0,
            100_000.0,
            &[(aaa.clone(), 9_000.0)].into_iter().collect(),
            &[(aaa.clone(), 40.0)].into_iter().collect(),
        )
        .expect("the book validates");
        let tripped = step_session(
            &mut machine,
            session_at(1),
            Some(session_at(2)),
            &held,
            &tape,
        )
        .expect("session one steps");
        assert_eq!(tripped.decision.reason, Reason::Breaker);
        assert!(
            tripped.orders.iter().any(|order| order.side == Side::Sell),
            "the flatten has to release a sell"
        );
        assert_eq!(
            machine.export().memory.breaker,
            Breaker::ExitPending,
            "a Breaker decision with orders is submitted, not reconciled"
        );
    }

    #[test]
    fn settling_conserves_the_book_and_books_the_ring_against_it() {
        // One contract at a multiplier of two costs the 200 the position is
        // then worth, so a fill at its own mark leaves NAV at 1,000. Marking
        // `quantity * price` would report 900 and book the ring against a loss
        // the trade never made.
        let specs = Specs::new([(
            name("AAA"),
            ContractSpec {
                multiplier: 2.0,
                ..ContractSpec::equity()
            },
        )]);
        let prices = [(name("AAA"), 100.0)].into_iter().collect();
        let mut machine = Machine::conservative(specs.clone(), [name("AAA")]);
        machine.record_submitted(Reason::Breaker);
        assert_eq!(
            machine.export().memory.breaker,
            Breaker::ExitPending,
            "a submitted breaker decision waits for its book"
        );
        let filled = fill(
            &[order(Side::Buy, 1.0)],
            &prices,
            &specs,
            1_000.0,
            BTreeMap::new(),
        )
        .expect("the buy fits");
        let nav = book_nav(filled.cash, &filled.positions, &prices, &specs);
        machine.record_fill(filled.notional, nav);
        machine.record_reconciled(Reason::Breaker);
        assert_eq!(filled.cash.to_bits(), 800.0_f64.to_bits());
        assert_eq!(nav.to_bits(), 1_000.0_f64.to_bits());
        let memory = machine.export().memory;
        assert_eq!(memory.turnover_next, 1);
        assert_eq!(
            memory.turnover[0].to_bits(),
            (200.0_f64 / 1_000.0).to_bits()
        );
        assert_eq!(
            memory.breaker,
            Breaker::Cooldown {
                left: machine::BREAKER_COOLDOWN_SESSIONS
            }
        );
    }

    #[test]
    fn every_error_renders_and_names_its_source() {
        let unpriced = ReplayError::Unpriced(name("AAA"));
        assert_eq!(unpriced.to_string(), "no usable close to fill AAA");
        assert!(unpriced.source().is_none());

        let snapshot = ReplayError::Snapshot(SnapshotError::Nav(-1.0));
        assert_eq!(
            snapshot.to_string(),
            "book: nav must be finite and positive, got -1"
        );
        assert!(snapshot.source().is_some());

        let step = ReplayError::Step(machine::StepError::SessionOrder);
        assert_eq!(
            step.to_string(),
            "session: session index must arrive as 0, then 1, then 2"
        );
        assert!(step.source().is_some());

        let cash = ReplayError::Cash {
            instrument: name("AAA"),
            notional: 200.0,
            cash: 150.0,
        };
        assert_eq!(cash.to_string(), "buying 200 of AAA on 150 cash");
        assert!(cash.source().is_none());
    }
}
