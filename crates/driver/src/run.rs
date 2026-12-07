//! One session, start to finish, with no model in the process.
//!
//! [`run_session`] is the loop. It loads the snapshot, offers the proposal,
//! reads the broker once, passes the clock and the currency gate, steps the
//! machine, writes the file, and only then lets an approval reach
//! [`submit`](crate::submit). Nothing here chooses a coefficient or a weight,
//! and the only order that can leave is one a person approved for this session.
//!
//! A failure before the step moves nothing: no step, no write, no session
//! index. [`Market::read`] therefore runs before the clock, so a read that
//! failed cannot leave a file that claims a session ran.
//!
//! [`Market`] stands where the broker's read stands, beside
//! [`Venue`](crate::Venue). An adapter implements both, and this crate still
//! names no venue and opens no socket.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::Path;

use machine::{Machine, Report};
use trading_core::{CivilDate, Instrument, Pending, Specs};

use crate::{
    Approval, ClockError, CurrencyError, Decision, DecisionError, FigureKind, Figures, LiveIntent,
    Loaded, ProposalFate, Read, RequestError, SnapshotError, Submitted, Unsent, Venue, decide,
    load, next_session, offer_proposal, prepare, same_currency, save, submit,
};

/// The session's inputs, as the loop reads them from wherever they live.
pub trait Market {
    /// Why a read failed.
    type Error;

    /// One read of everything a session needs, already in the account currency.
    ///
    /// # Errors
    ///
    /// [`Self::Error`] when the venue cannot answer. The loop stops there,
    /// before the clock, so nothing is stepped or written.
    fn read(&mut self, universe: &[Instrument]) -> Result<Reading, Self::Error>;
}

/// One broker read, with the currency code that came with every figure.
///
/// The codes are carried rather than assumed because [`same_currency`]
/// compares bytes: a mark in another currency is a real mismatch, and filling
/// in the account code for it would hide that.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    /// Date of the last bar in the series, which is the close the clock is keyed on.
    pub close: CivilDate,
    /// Account currency, as the broker reported it.
    pub currency: String,
    /// Net liquidation.
    pub nav: f64,
    /// Cash.
    pub cash: f64,
    /// Signed quantities held.
    pub positions: BTreeMap<Instrument, f64>,
    /// Mark price and the currency code that came with it, per name.
    pub marks: BTreeMap<Instrument, (f64, String)>,
    /// Close series and the currency code, oldest first, per name.
    pub bars: BTreeMap<Instrument, (Vec<f64>, String)>,
    /// Open orders at the broker.
    pub open_orders: Vec<Pending>,
}

/// What one completed session did.
///
/// A refused decision and a rejected proposal are information, not failures:
/// both are reported here and the file is left as the run left it.
#[derive(Debug)]
pub struct Outcome {
    /// Session index the step applied.
    pub session: u32,
    /// Orders the session left for a person.
    pub waiting: usize,
    /// What the proposal file did to the coefficients.
    pub proposal: ProposalFate,
    /// Why the decision did not apply, when it did not.
    pub refusal: Option<DecisionError>,
    /// What reached the venue, or [`None`] when the submit path was not reached.
    pub submitted: Option<Submitted>,
}

/// A currency code that disagreed, owned past the read it came from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CurrencyFault {
    /// The account currency code was empty.
    EmptyAccount,
    /// A mark, bar, or cash figure has an empty code.
    Empty(FigureKind),
    /// A figure is not in the account currency.
    Mismatch {
        /// Which figure carried a different code.
        kind: FigureKind,
        /// The account currency the figure had to match.
        account: String,
        /// The code the figure carried.
        code: String,
    },
}

impl fmt::Display for CurrencyFault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyAccount => formatter.write_str("account currency is empty"),
            Self::Empty(kind) => write!(formatter, "{kind} currency is empty"),
            Self::Mismatch {
                kind,
                account,
                code,
            } => write!(
                formatter,
                "{kind} currency {code:?} is not the account currency {account:?}"
            ),
        }
    }
}

impl std::error::Error for CurrencyFault {}

impl From<CurrencyError<'_>> for CurrencyFault {
    fn from(error: CurrencyError<'_>) -> Self {
        match error {
            CurrencyError::EmptyAccount => Self::EmptyAccount,
            CurrencyError::Empty(kind) => Self::Empty(kind),
            CurrencyError::Mismatch {
                kind,
                account,
                code,
            } => Self::Mismatch {
                kind,
                account: account.to_owned(),
                code: code.to_owned(),
            },
        }
    }
}

/// Why a session did not complete.
///
/// Every variant before [`Self::Submit`] means no session was stepped, or no
/// order left, and the state file was left as it was.
#[derive(Debug)]
pub enum Error<E> {
    /// The snapshot could not be read or written. A corrupt file halts here.
    Snapshot(SnapshotError),
    /// The broker read failed.
    Market(E),
    /// The close date does not advance the session index.
    Clock(ClockError),
    /// A figure is not in the account currency.
    Currency(CurrencyFault),
    /// The read did not become a request.
    Request(RequestError),
    /// The machine refused the session.
    Step(machine::StepError),
    /// The submit path stopped.
    Submit(crate::SubmitError<E>),
}

impl<E: fmt::Display> fmt::Display for Error<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Snapshot(error) => write!(formatter, "snapshot: {error}"),
            Self::Market(error) => write!(formatter, "market read: {error}"),
            Self::Clock(error) => write!(formatter, "clock: {error}"),
            Self::Currency(error) => write!(formatter, "currency: {error}"),
            Self::Request(error) => write!(formatter, "request: {error}"),
            Self::Step(error) => write!(formatter, "step: {error}"),
            Self::Submit(error) => write!(formatter, "submit: {error}"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for Error<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Snapshot(error) => Some(error),
            Self::Market(error) => Some(error),
            Self::Clock(error) => Some(error),
            Self::Currency(error) => Some(error),
            Self::Request(error) => Some(error),
            Self::Step(error) => Some(error),
            Self::Submit(error) => Some(error),
        }
    }
}

/// Run one session of the live loop and report what it did.
///
/// `directory` holds [`SNAPSHOT_NAME`](crate::SNAPSHOT_NAME). `proposal` is the
/// coefficient file, which may be absent. `universe` is the names the signal
/// may open, and `specs` sizes them. The live intent is read from the file and
/// written back with every save, so the next process sees the tags this one
/// placed. `decision` answers the batch this session leaves.
///
/// The pass is the ticket's order: load, offer, read, gate, step, save, then
/// decide, save again, submit. The decided record is read back from the file
/// before it can reach the venue, so the submit sees what was written.
///
/// # Errors
///
/// [`Error::Snapshot`] when the file is corrupt, or when a write fails before
/// an approval is sent. [`Error::Market`] when the read fails. [`Error::Clock`]
/// or [`Error::Currency`] when the read fails a gate. [`Error::Request`] when
/// the read cannot become a request. [`Error::Step`] when the machine refuses
/// the session. [`Error::Submit`] when the venue or the intent stops the send.
/// A corrupt file and every failure through [`Error::Step`] leave the file as
/// it was, and the session index does not move.
// The specs arrive by value so a caller can hand `run_session` the same ones
// `load` and `Machine::conservative` take.
#[allow(clippy::needless_pass_by_value)]
pub fn run_session<B>(
    directory: &Path,
    specs: Specs,
    universe: &[Instrument],
    proposal: &Path,
    broker: &mut B,
    decision: Decision,
) -> Result<Outcome, Error<<B as Market>::Error>>
where
    B: Market + Venue<Error = <B as Market>::Error>,
{
    let (mut machine, live) = match load(directory, specs.clone(), universe.iter().cloned()) {
        Ok(Some(loaded)) => (loaded.machine, loaded.live),
        Ok(None) => (
            Machine::conservative(specs.clone(), universe.iter().cloned()),
            None,
        ),
        Err(error) => return Err(Error::Snapshot(error)),
    };
    let proposal = offer_proposal(&mut machine, proposal);

    let reading = broker.read(universe).map_err(Error::Market)?;
    let session = next_session(machine.export().memory.previous_session, reading.close)
        .map_err(Error::Clock)?;
    let marks: Vec<&str> = reading
        .marks
        .values()
        .map(|(_, code)| code.as_str())
        .collect();
    let bars: Vec<&str> = reading
        .bars
        .values()
        .map(|(_, code)| code.as_str())
        .collect();
    // The cash figure carries no code of its own: the account stream refuses a
    // second currency, so the code it arrived with is the account's.
    let cash = [reading.currency.as_str()];
    same_currency(
        &reading.currency,
        Figures {
            marks: &marks,
            bars: &bars,
            cash: &cash,
        },
    )
    .map_err(|error| Error::Currency(error.into()))?;

    let mark_prices = reading
        .marks
        .iter()
        .map(|(instrument, (price, _))| (instrument.clone(), *price))
        .collect();
    let closes = reading
        .bars
        .iter()
        .map(|(instrument, (series, _))| (instrument.clone(), series.clone()))
        .collect();
    let prepared = prepare(Read {
        session,
        next_session: None,
        nav: reading.nav,
        cash: reading.cash,
        positions: &reading.positions,
        marks: &mark_prices,
        pending: &reading.open_orders,
        universe,
        closes: &closes,
    })
    .map_err(Error::Request)?;
    let report = machine.step(&prepared.request()).map_err(Error::Step)?;

    save(
        directory,
        &machine,
        &Unsent::pending(&report),
        live.as_ref(),
    )
    .map_err(Error::Snapshot)?;
    let mut outcome = Outcome {
        session: session.index,
        waiting: report.orders.len(),
        proposal,
        refusal: None,
        submitted: None,
    };
    if report.orders.is_empty() {
        return Ok(outcome);
    }

    let pending = read_back(directory, &specs, universe).map_err(Error::Snapshot)?;
    let decided = match decide(&pending, decision) {
        Ok(unsent) => unsent,
        Err(refusal) => {
            outcome.refusal = Some(refusal);
            return Ok(outcome);
        }
    };
    if decided != pending.unsent {
        save(directory, &machine, &decided, live.as_ref()).map_err(Error::Snapshot)?;
    }
    if decided.approval != Approval::Approved {
        return Ok(outcome);
    }

    let mut approved = read_back(directory, &specs, universe).map_err(Error::Snapshot)?;
    let (live, result) = send(&mut machine, &mut approved, &report, reading.nav, broker);
    // `submit` moved the machine on every accepted tag and every fill, and the
    // breaker's deferred transition lives in that move. The next session reads
    // it from the file, so it is written even when the send stopped early.
    save(directory, &machine, &decided, live.as_ref()).map_err(Error::Snapshot)?;
    outcome.submitted = Some(result.map_err(Error::Submit)?);
    Ok(outcome)
}

/// Hand `approved`'s batch to the venue and return the intent it left.
///
/// The intent is the one that read wrote, so `submit` reasons from the file and
/// not from a copy. A tag `submit` cancelled leaves the intent, and its
/// baseline leaves the file with it.
fn send<B: Venue>(
    machine: &mut Machine,
    approved: &mut Loaded,
    report: &Report,
    nav: f64,
    broker: &mut B,
) -> (
    Option<LiveIntent>,
    Result<Submitted, crate::SubmitError<B::Error>>,
) {
    let (mut intent, mut baselines) = approved.live.take().map_or_else(
        || (None, BTreeMap::new()),
        |live| (Some(live.intent), live.baselines),
    );
    let result = submit(machine, &mut intent, approved, report, nav, broker);
    if let Some(intent) = &intent {
        baselines.retain(|tag, _| intent.tags().contains(tag));
    }
    (
        intent.map(|intent| LiveIntent { intent, baselines }),
        result,
    )
}

/// The file this run just wrote, read back so the caller cannot submit a
/// record the disk does not hold.
fn read_back(
    directory: &Path,
    specs: &Specs,
    universe: &[Instrument],
) -> Result<Loaded, SnapshotError> {
    match load(directory, specs.clone(), universe.iter().cloned()) {
        Ok(Some(loaded)) => Ok(loaded),
        // The save above returned, so an absent file means something else
        // removed it between the rename and this read.
        Ok(None) => Err(SnapshotError::Io(io::ErrorKind::NotFound.into())),
        Err(error) => Err(error),
    }
}
