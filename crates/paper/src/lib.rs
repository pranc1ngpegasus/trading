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
//! mark. The book starts flat with cash equal to NAV. NAV at a session is
//! `cash + sum(quantity * close)`, the identity
//! [`AccountSnapshot::marked_nav`] uses. A run is one currency; nothing here
//! converts. An approved order with no close at the session it fills in is
//! [`ReplayError::Unpriced`], and a held name with no close at the session that
//! steps is [`StepError::Unmarkable`], which this crate returns unchanged.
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
//! The ring is written only by a session that fills something. A live shell
//! writes a zero on a quiet session to age the window, so a replay's 252 slots
//! span more than 252 sessions of the tape, and an old trade of the tape stays
//! in its turnover sum longer than it would live.
//!
//! A fill that would take cash below zero is not applied. The replay stops
//! with [`ReplayError::Cash`] rather than borrowing the difference.
//!
//! A NAV below [`machine::SURVIVAL_MIN_NAV`] still runs. The floor is the
//! machine's, and a closed book is a report like any other.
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

use machine::{Machine, Report, StepError, StepRequest, Tape};
use trading_core::{
    AccountSnapshot, CivilDate, Instrument, Planned, Reason, Session, SnapshotError, Specs,
};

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

/// What one session decided, with the session it decided in.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionReport {
    /// The index and the date [`FIRST_DATE`] maps it to.
    pub session: Session,
    /// The machine's report for that session.
    pub report: Report,
}

/// The book at the last close.
#[derive(Clone, Debug, PartialEq)]
pub struct Book {
    /// Cash left after every applied fill.
    pub cash: f64,
    /// Signed quantities. A name sold back to nothing stays at zero.
    pub positions: BTreeMap<Instrument, f64>,
    /// `cash + sum(quantity * close)`.
    pub nav: f64,
    /// The last session's marks.
    pub prices: BTreeMap<Instrument, f64>,
}

/// One replay's reports and the book the last close left.
#[derive(Clone, Debug, PartialEq)]
pub struct Replay {
    /// Oldest first. Position `i` is the session with index `i`.
    pub sessions: Vec<SessionReport>,
    /// The book after the last session. Its orders are not in it.
    pub book: Book,
}

/// Why a replay stopped.
#[derive(Clone, Debug, PartialEq)]
pub enum ReplayError {
    /// An approved order's name had no usable close in the session it fills
    /// in, so the fill cannot be priced.
    Unpriced(Instrument),
    /// A session's book was not a valid snapshot.
    Snapshot(SnapshotError),
    /// The machine refused a session, or could not mark a held name.
    Step(StepError),
    /// A buy would have taken cash below zero. `cash` is what was left before
    /// that order, and `notional` is what it needed.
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

/// Orders one session released, waiting for the next close.
struct Held {
    reason: Reason,
    orders: Vec<Planned>,
}

/// The book one session's held orders left, and what they traded.
#[derive(Debug)]
struct Filled {
    cash: f64,
    positions: BTreeMap<Instrument, f64>,
    notional: f64,
}

/// Run the machine over every session in `request`.
///
/// Slippage, commission, and partial fills are out of scope. A fill is the
/// whole planned quantity at the next session's close and nothing else.
///
/// # Errors
///
/// [`ReplayError::Step`] when the machine refuses a session,
/// [`ReplayError::Snapshot`] when a session's book is not a valid snapshot,
/// [`ReplayError::Unpriced`] when an approved order cannot be priced at the
/// close it fills in, and [`ReplayError::Cash`] when a buy would overdraw.
pub fn replay(request: &ReplayRequest<'_>) -> Result<Replay, ReplayError> {
    let mut machine = Machine::conservative(request.specs.clone(), request.universe.to_vec());
    let mut cash = request.nav;
    let mut positions = BTreeMap::<Instrument, f64>::new();
    let mut held: Option<Held> = None;
    let mut reports = Vec::with_capacity(request.sessions.len());

    for (position, tapes) in request.sessions.iter().enumerate() {
        let prices = marks(tapes);
        if let Some(waiting) = held.take() {
            let filled = settle(
                &mut machine,
                &waiting,
                &prices,
                request.specs,
                cash,
                &positions,
            )?;
            cash = filled.cash;
            positions = filled.positions;
        }

        let session = session_at(position);
        let account = snapshot(
            book_nav(cash, &positions, &prices),
            cash,
            &positions,
            &prices,
        )?;
        let report = machine
            .step(&StepRequest {
                session,
                next_session: next_session(position, request.sessions.len()),
                account: &account,
                tapes: tapes.as_slice(),
                pending: &[],
            })
            .map_err(ReplayError::Step)?;
        if !report.orders.is_empty() {
            machine.record_submitted(report.decision.reason);
            held = Some(Held {
                reason: report.decision.reason,
                orders: report.orders.clone(),
            });
        }
        reports.push(SessionReport { session, report });
    }

    let prices = request
        .sessions
        .last()
        .map_or_else(BTreeMap::new, |tapes| marks(tapes));
    let nav = book_nav(cash, &positions, &prices);
    Ok(Replay {
        sessions: reports,
        book: Book {
            cash,
            positions,
            nav,
            prices,
        },
    })
}

/// The session `index` carries, dated one calendar day per index.
fn session_at(index: usize) -> Session {
    let index = u32::try_from(index).unwrap_or(u32::MAX);
    Session {
        index,
        date: CivilDate::from_epoch_days(FIRST_DATE.epoch_days() + i64::from(index)),
    }
}

/// The session after `session`: the next index, the next calendar day.
fn session_after(session: Session) -> Session {
    Session {
        index: session.index.saturating_add(1),
        date: CivilDate::from_epoch_days(session.date.epoch_days() + 1),
    }
}

/// The session after `position`, or `None` when it is the last of `sessions`.
fn next_session(position: usize, sessions: usize) -> Option<Session> {
    (position + 1 < sessions).then(|| session_after(session_at(position)))
}

/// The last close of each named tape, which is that session's mark.
///
/// A tape with no close marks nothing. A name that appears twice keeps its
/// first tape, as [`Machine::step`] does.
fn marks(tapes: &[Tape<'_>]) -> BTreeMap<Instrument, f64> {
    let mut prices = BTreeMap::new();
    for tape in tapes {
        if let Some(close) = tape.closes.last() {
            prices.entry(tape.instrument.clone()).or_insert(*close);
        }
    }
    prices
}

/// `cash + sum(quantity * close)`, with an unmarked holding worth zero.
///
/// A held name with no mark is the machine's [`StepError::Unmarkable`], so this
/// only counts zero for a name the book no longer holds.
fn book_nav(
    cash: f64,
    positions: &BTreeMap<Instrument, f64>,
    prices: &BTreeMap<Instrument, f64>,
) -> f64 {
    let marked: f64 = positions
        .iter()
        .map(|(instrument, quantity)| quantity * prices.get(instrument).copied().unwrap_or(0.0))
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

/// Apply one session's held orders at this session's closes, then tell the
/// machine.
///
/// The turnover ring takes the summed notional against the NAV the fills left,
/// which is the book the orders produced rather than the one they were sized
/// on. The reconcile follows the fill, so a breaker that tripped on an exit
/// starts its cooldown only once the book shows that exit.
fn settle(
    machine: &mut Machine,
    held: &Held,
    prices: &BTreeMap<Instrument, f64>,
    specs: &Specs,
    cash: f64,
    positions: &BTreeMap<Instrument, f64>,
) -> Result<Filled, ReplayError> {
    let filled = fill(&held.orders, prices, specs, cash, positions)?;
    machine.record_fill(
        filled.notional,
        book_nav(filled.cash, &filled.positions, prices),
    );
    machine.record_reconciled(held.reason);
    Ok(filled)
}

/// Apply a session's held orders at this session's closes.
///
/// The orders arrive reductions first, so a sale funds the buy that follows
/// it. A buy that would leave cash below zero stops the batch: [`Filled`] is
/// only built when every order fitted, so the caller keeps the book it passed.
fn fill(
    orders: &[Planned],
    prices: &BTreeMap<Instrument, f64>,
    specs: &Specs,
    cash: f64,
    positions: &BTreeMap<Instrument, f64>,
) -> Result<Filled, ReplayError> {
    let mut after_cash = cash;
    let mut after_positions = positions.clone();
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
        *after_positions
            .entry(order.instrument.clone())
            .or_insert(0.0) += order.delta();
        after_cash = remaining;
        notional += signed.abs();
    }
    Ok(Filled {
        cash: after_cash,
        positions: after_positions,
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
        Breaker, CivilDate, ContractSpec, Instrument, Planned, Reason, Session, Side,
        SnapshotError, Specs, sizing::Phase,
    };

    use super::{
        Held, ReplayError, book_nav, fill, marks, next_session, session_after, session_at, settle,
    };

    fn name(symbol: &str) -> Instrument {
        Instrument::new(symbol)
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
    }

    #[test]
    fn the_session_after_advances_the_index_and_the_day() {
        let next = session_after(session_at(0));
        assert_eq!(next.index, 1);
        assert_eq!(next.date.day, 2);
        let last = Session {
            index: u32::MAX,
            date: CivilDate {
                year: 2026,
                month: 1,
                day: 1,
            },
        };
        assert_eq!(session_after(last).index, u32::MAX);
    }

    #[test]
    fn only_a_session_with_a_later_close_has_a_next_session() {
        assert_eq!(next_session(0, 3).map(|next| next.index), Some(1));
        assert_eq!(next_session(1, 3).map(|next| next.index), Some(2));
        assert!(next_session(2, 3).is_none());
        assert!(next_session(0, 1).is_none());
    }

    #[test]
    fn a_mark_is_the_last_close_of_a_tape() {
        let aaa = name("AAA");
        let bbb = name("BBB");
        let closes = [100.0, 101.0, 102.0];
        let empty: [f64; 0] = [];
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
        let prices = marks(&tapes);
        assert_eq!(prices.len(), 1);
        assert!((prices[&aaa] - 102.0).abs() < f64::EPSILON);
        assert!(marks(&[]).is_empty());
    }

    #[test]
    fn a_duplicated_name_keeps_its_first_tape() {
        let aaa = name("AAA");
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
        let prices = marks(&tapes);
        assert_eq!(prices.len(), 1);
        assert!((prices[&aaa] - 101.0).abs() < f64::EPSILON);
    }

    #[test]
    fn nav_marks_each_holding_and_counts_an_unmarked_one_as_zero() {
        let positions = [(name("AAA"), 2.0), (name("BBB"), 3.0)]
            .into_iter()
            .collect();
        let prices = [(name("AAA"), 10.0)].into_iter().collect();
        assert!((book_nav(100.0, &positions, &prices) - 120.0).abs() < f64::EPSILON);
        assert!((book_nav(100.0, &positions, &BTreeMap::new()) - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_sale_adds_its_notional_and_a_buy_spends_it() {
        let specs = Specs::new([(name("AAA"), ContractSpec::equity())]);
        let prices = [(name("AAA"), 100.0)].into_iter().collect();
        let orders = [
            Planned {
                instrument: name("AAA"),
                side: Side::Sell,
                quantity: 4.0,
                phase: Phase::Close,
            },
            Planned {
                instrument: name("AAA"),
                side: Side::Buy,
                quantity: 1.0,
                phase: Phase::Rebalance,
            },
        ];
        let filled = fill(&orders, &prices, &specs, 1_000.0, &BTreeMap::new())
            .expect("1,000 funds a 100 buy");
        assert!((filled.cash - 1_300.0).abs() < f64::EPSILON);
        assert!((filled.notional - 500.0).abs() < f64::EPSILON);
        assert!((filled.positions[&name("AAA")] + 3.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_buy_past_the_cash_names_the_numbers() {
        let specs = Specs::new([(name("AAA"), ContractSpec::equity())]);
        let prices = [(name("AAA"), 100.0)].into_iter().collect();
        let orders = [Planned {
            instrument: name("AAA"),
            side: Side::Buy,
            quantity: 2.0,
            phase: Phase::Open,
        }];
        let error = fill(&orders, &prices, &specs, 150.0, &BTreeMap::new())
            .expect_err("300 does not fit in 150");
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
    fn an_order_with_no_close_cannot_be_filled() {
        let specs = Specs::new([(name("AAA"), ContractSpec::equity())]);
        let orders = [Planned {
            instrument: name("AAA"),
            side: Side::Buy,
            quantity: 1.0,
            phase: Phase::Open,
        }];
        assert_eq!(
            fill(&orders, &BTreeMap::new(), &specs, 100.0, &BTreeMap::new()).expect_err("no mark"),
            ReplayError::Unpriced(name("AAA"))
        );
    }

    #[test]
    fn a_fill_that_spends_the_last_cent_is_allowed() {
        let specs = Specs::new([(name("AAA"), ContractSpec::equity())]);
        let prices = [(name("AAA"), 100.0)].into_iter().collect();
        let orders = [Planned {
            instrument: name("AAA"),
            side: Side::Buy,
            quantity: 2.0,
            phase: Phase::Open,
        }];
        let filled = fill(&orders, &prices, &specs, 200.0, &BTreeMap::new())
            .expect("exactly 200 funds a 200 buy");
        assert_eq!(filled.cash.to_bits(), 0.0_f64.to_bits());
    }

    #[test]
    fn settling_books_the_notional_against_the_nav_the_fill_left() {
        // A multiplier of two spends 200 on one share marked at 100, so the
        // pre-fill NAV of 1,000 and the post-fill NAV of 900 differ, and the
        // ring says which one was used.
        let specs = Specs::new([(
            name("AAA"),
            ContractSpec {
                multiplier: 2.0,
                ..ContractSpec::equity()
            },
        )]);
        let prices = [(name("AAA"), 100.0)].into_iter().collect();
        let held = Held {
            reason: Reason::Breaker,
            orders: vec![Planned {
                instrument: name("AAA"),
                side: Side::Buy,
                quantity: 1.0,
                phase: Phase::Open,
            }],
        };
        let mut machine = Machine::conservative(specs.clone(), [name("AAA")]);
        let filled = settle(
            &mut machine,
            &held,
            &prices,
            &specs,
            1_000.0,
            &BTreeMap::new(),
        )
        .expect("the buy fits");
        assert_eq!(filled.cash.to_bits(), 800.0_f64.to_bits());
        assert_eq!(filled.notional.to_bits(), 200.0_f64.to_bits());
        let memory = machine.export().memory;
        assert_eq!(memory.turnover_next, 1);
        assert_eq!(memory.turnover[0].to_bits(), (200.0_f64 / 900.0).to_bits());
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
