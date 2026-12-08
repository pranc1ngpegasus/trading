//! The shell around a session: the close date, one currency, the request
//! build, the proposal file, and the machine snapshot.
//!
//! The machine trusts the [`trading_core::Session`] and the numbers it is
//! given. [`next_session`] turns a close date into that session, and
//! [`same_currency`] requires every mark, bar, and cash figure to carry the
//! account currency. A currency error means the caller does not build a
//! `StepRequest`. Neither check opens a socket or names a venue. Reading an
//! account and sizing an order are not here.
//!
//! [`prepare`] turns that gated read into the [`StepRequest`] the machine
//! takes. It owns the [`AccountSnapshot`] and the tapes, so the request borrows
//! numbers that live as long as the builder. A held name with no mark is an
//! error there, so the machine never receives a book it cannot mark. NAV is not
//! checked: [`Machine::step`] owns the capital floor.
//!
//! The model's only product is a [`SignalParams`]. It is not on the session
//! path. This crate parses the proposal file and calls [`offer_proposal`]. It
//! does not choose the coefficients, it does not open a socket, and it does
//! not name a model SDK.
//!
//! A missing proposal is not an error. [`read_proposal`] returns `Ok(None)`,
//! and [`offer_proposal`] does not call `offer`. A file that does not parse, a
//! file that cannot be read, and a proposal `offer` rejects all leave the
//! coefficients already in force. The caller still runs the session.
//!
//! # Proposal file
//!
//! One `name = value` line per coefficient, in any order:
//!
//! - `slow_lookback`, `fast_lookback`, `vol_lookback` are whole numbers
//! - `z_enter`, `z_exit`, `target_vol`, `max_weight`, `gross_cap` are decimals
//!
//! A blank line is not a coefficient. A missing key, an unknown key, a
//! duplicate key, or a value that is not that coefficient's number is a
//! [`ParseError`]. `NaN` and the infinities parse. They are not a second box:
//! [`machine::Machine::offer`] is the only admission, and it rejects a
//! non-finite float with the bound the float belongs to.
//!
//! The loop reads the file once. It does not wait for a writer to finish, so
//! a half-written file fails the parse and the previous coefficients stay.
//!
//! # Snapshot
//!
//! The machine keeps its coefficients, regimes, drawdown peak, breaker,
//! turnover ring, and session index in memory. A process that came back
//! through [`Machine::conservative`] would be session 0, which the policy
//! treats as an initial trade, and its peak would be 0, so a drawdown that
//! already happened would be invisible.
//!
//! This crate is the only encoder of that memory. [`trading_core`] does not
//! learn a parser, and neither does [`machine`]: the gate exposes its private
//! fields as [`RebalanceMemory`], and [`Machine::export`] / [`Machine::restore`]
//! move a plain [`MachineState`]. Floats are the 16 hex digits of
//! [`f64::to_bits`], so a round trip does not move a weight by a ulp. The
//! turnover sum is not stored. Restore adds the ring back up, so the file
//! cannot claim a budget the slots do not hold.
//!
//! The file is [`SNAPSHOT_NAME`] in a directory the caller owns. A write goes
//! to `state.snap.tmp`, is fsynced, and is renamed over `state.snap`. A crash
//! before the rename leaves the previous file. The approval and the unsent
//! orders are fields of that same file, because two files could be renamed
//! apart.
//!
//! The live intent and its fill baselines are fields of that same file, written
//! in the same rename as the machine, so the next process knows which tags are
//! still working. A version-1 file has no intent, and that is not corrupt. A
//! version-2 file writes `intent none` or the intent's weights, its tags, and
//! one cumulative fill baseline per tag. No baseline is not a zero baseline: a
//! tag with none is baselined by its first reading and books nothing for it,
//! so a restart never books an order's whole cumulative total a second time.
//! A tag this session placed is baselined at zero shares when it is accepted.
//!
//! A missing snapshot is a first start. Anything else that is not a complete
//! version-1 or version-2 snapshot is an error. The file is left where it is,
//! and no machine is returned in its place.
//!
//! The harness is not in the file. Drawdown, caps, the cooldown length, the
//! cash buffer, and the coefficient box are code. Universe and contract specs
//! are the arguments of [`Machine::conservative`]; [`load`] passes them through
//! and restore does not replace them. Closes, marks, and pending broker orders
//! are the next read.
//!
//! # Approval
//!
//! `step` runs and the file is written before a person decides, because
//! holding the step open would freeze the session index. [`Unsent::pending`]
//! is that write: the orders just produced, and `approval pending` over them.
//! An empty list is written `approval none`, so nothing is asked of a person
//! when there is nothing to approve.
//!
//! [`decide`] applies the answer to the record [`load`] returned, and the
//! caller saves the result under the next rename of the same file. Silence,
//! which is `pending` and [`Decision::Undecided`], releases nothing. So does a
//! rejection. An approval has to name the session index and the order list the
//! file holds, compared on side, symbol, and quantity bits, so a review of an
//! older session or a hand-edited quantity is refused rather than sent. Only
//! [`Unsent::released`] returns orders, and it returns them for an approved
//! batch alone.
//!
//! # Submit
//!
//! [`submit`] is the one path from an approved order to a wire order. It sends
//! [`Unsent::released`] and nothing else, and [`trading_core::next_action`]
//! decides each call from the live [`LiveIntent`] the file holds and the
//! venue's own order state. A tag that is still working, or one the venue does
//! not hold, blocks a new send rather than joining it, so a second plan cannot
//! double the first. [`Venue`] stands where the broker stands: an
//! adapter implements it, and this crate still names no venue and opens no
//! socket.
//!
//! `record_submitted` runs per accepted order, after the venue returned its
//! tag, with the decision's reason. A refused or unsent order never reaches it.
//! `record_fill` runs once per session that drains readings, against the
//! session NAV the caller passes, because the approved record does not carry
//! one. The venue reports a cumulative share count and an average price per
//! tag, so one call sums the notional each tag added over its baseline in the
//! file and books that sum in a single slot. A send that cancels drains again
//! after its waits, because a cancel waits for its order to end and the status
//! carrying that order's last fill arrives during the wait. A session whose
//! readings add nothing books a zero, so the ring still ages by one. A session
//! that ends before its approval never reaches [`submit`], so it does not age
//! the ring. `record_reconciled` runs when the lifecycle reports the intent done
//! and the book matches.
//!
//! # The loop
//!
//! [`run_session`] runs the whole pass in that order: load, offer the
//! proposal, read the broker through [`Market`], gate the clock and the
//! currency, step, write the file, answer the approval, and submit. No model
//! sits in the process. A failed read, clock, or currency leaves the file and
//! the session index where they were. The decided record is read back from the
//! file before it can reach [`submit`], so the submit path sees what was
//! written rather than what was intended.
//!
//! [`Machine`]: machine::Machine
//! [`Machine::conservative`]: machine::Machine::conservative
//! [`Machine::export`]: machine::Machine::export
//! [`Machine::restore`]: machine::Machine::restore
//! [`Machine::step`]: machine::Machine::step
//! [`MachineState`]: machine::MachineState
//! [`RebalanceMemory`]: trading_core::RebalanceMemory
//! [`AccountSnapshot`]: trading_core::AccountSnapshot
//! [`StepRequest`]: machine::StepRequest
//! [`trading_core`]: trading_core
//! [`machine`]: machine

mod clock;
mod currency;
mod decision;
mod proposal;
mod request;
mod run;
mod submit;
mod text;

pub use clock::{Error as ClockError, next_session};
pub use currency::{Error as CurrencyError, FigureKind, Figures, same_currency};
pub use decision::{Decision, Error as DecisionError, decide};
pub use proposal::{
    ParseError, ProposalFate, ReadError, offer_proposal, parse_proposal, read_proposal,
};
pub use request::{Error as RequestError, Prepared, Read, prepare};
pub use run::{CurrencyFault, Error as RunError, Market, Outcome, Reading, run_session};
pub use signal::{ParamError, SignalParams};
pub use submit::{Error as SubmitError, FillReading, Submitted, Venue, submit};

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

use machine::{Machine, RestoreError};
use trading_core::{Instrument, Intent, MemoryError, OrderTag, Reason, Side, Specs};

use text::{decode, encode};

/// File name of the snapshot inside the directory passed to [`save`] and [`load`].
pub const SNAPSHOT_NAME: &str = "state.snap";

/// Temp name in that same directory. Readers never open it.
const TEMPORARY_NAME: &str = "state.snap.tmp";

/// One order the driver has not released to the broker.
#[derive(Clone, Debug, PartialEq)]
pub struct UnsentOrder {
    /// Name being bought or sold.
    pub instrument: Instrument,
    /// Direction.
    pub side: Side,
    /// Positive quantity, in the contract's own units.
    pub quantity: f64,
}

/// What the driver has decided about the unsent orders, as one decision for the batch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Approval {
    /// No orders, so nothing is waiting.
    None,
    /// Orders are held until something accepts or rejects them.
    Pending,
    /// The batch may be sent.
    Approved,
    /// The batch must not be sent.
    Rejected,
}

/// The driver's half of the snapshot: why the last session decided what it
/// did, the orders not yet sent, and the approval that covers all of them.
#[derive(Clone, Debug, PartialEq)]
pub struct Unsent {
    /// Absent before the first session.
    pub reason: Option<Reason>,
    /// Empty when the session sent nothing, or before the first session.
    pub orders: Vec<UnsentOrder>,
    /// [`Approval::None`] only when [`Self::orders`] is empty.
    pub approval: Approval,
}

/// Cumulative fill for one tag, as the file records it.
///
/// Shares and price are what the venue had reported when the file was written,
/// so a later process can tell how much a still-working order has already
/// filled. A tag with no entry has no baseline; that is not a zero baseline.
/// A tag this session baselined at zero shares carries no price yet.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FillBaseline {
    /// Cumulative filled shares.
    pub shares: u64,
    /// Average fill price at that cumulative share count.
    pub price: f64,
}

/// The one live intent, kept in `state.snap` beside the machine.
///
/// The intent holds the target it moves to and the tags it placed. The
/// baselines hold what each of those tags had filled when the file was
/// written, so the next process can compute the shares a new fill added.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveIntent {
    /// Target book and the tags placed for it.
    pub intent: Intent,
    /// One baseline per tag the intent holds that has filled. Ordered by tag.
    pub baselines: BTreeMap<OrderTag, FillBaseline>,
}

/// A snapshot that passed every check, turned back into a machine.
///
/// Specs and the universe are the ones [`load`] was given, not whatever was
/// current when the file was written.
#[derive(Clone, Debug)]
pub struct Loaded {
    /// Memory from the file, harness from the caller.
    pub machine: Machine,
    /// Orders and approval that share the file with the machine.
    pub unsent: Unsent,
    /// The live intent and its fill baselines. Absent before the first order
    /// and for a version-1 file.
    pub live: Option<LiveIntent>,
}

/// Why a snapshot was not written, or not turned back into a machine.
#[derive(Debug)]
pub enum SnapshotError {
    /// The directory could not be read, or the temp file could not be fsynced or renamed.
    Io(io::Error),
    /// A symbol was empty or contained whitespace. Nothing was written.
    Symbol,
    /// The bytes are not a complete version-1 or version-2 snapshot. The file was not deleted.
    Corrupt(Corrupt),
}

/// What was wrong with a file that is not a complete version-1 or version-2 snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Corrupt {
    /// The file ended inside the record list.
    Truncated,
    /// The version was present and was not 1 or 2.
    Version,
    /// A key was missing, repeated, out of order, or not the record it should be.
    Record,
    /// Bytes followed `end`.
    Trailing,
    /// A float was not 16 lower-case hex digits.
    Float,
    /// An integer was not a canonical decimal.
    Integer,
    /// A weight was not finite or was outside the weight type's limit.
    Weight,
    /// Reason, orders, or approval disagreed with a machine that has not started.
    Trailer,
    /// `approval none` was paired with orders.
    Approval,
    /// Orders were present before the first session.
    Orders,
    /// A quantity was not finite and greater than zero.
    Quantity,
    /// [`signal::admit`] rejected the coefficients.
    Coefficients,
    /// The session index and the stored session did not agree.
    Index,
    /// The peak was not a finite drawdown baseline.
    Peak,
    /// The breaker was not a state the gate could be in.
    Breaker,
    /// The session date was not a month and a day.
    Date,
    /// A turnover slot was not a finite nonnegative fraction, or the next index missed the ring.
    Turnover,
    /// A target was stored before any session.
    Target,
    /// A fill baseline's cumulative shares went backwards.
    Baseline,
    /// A placed tag was stored before any session.
    Tag,
}

impl std::fmt::Display for Corrupt {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Truncated => "file ended before end",
            Self::Version => "version is not 1 or 2",
            Self::Record => "record is missing, repeated, or out of order",
            Self::Trailing => "bytes follow end",
            Self::Float => "float is not 16 lower-case hex digits",
            Self::Integer => "integer is not canonical",
            Self::Weight => "weight is not a finite value the weight type accepts",
            Self::Trailer => "reason or approval does not match an unstarted machine",
            Self::Approval => "approval is none while orders are present",
            Self::Orders => "orders are present before the first session",
            Self::Quantity => "order quantity is not finite and positive",
            Self::Coefficients => "coefficients are outside the box",
            Self::Index => "session index does not match the stored session",
            Self::Peak => "peak is not a finite drawdown baseline",
            Self::Breaker => "breaker is not a state the gate could be in",
            Self::Date => "session date is not a month and a day",
            Self::Turnover => "turnover ring is not a window of finite fractions",
            Self::Target => "a target was stored before any session",
            Self::Baseline => "a fill baseline's shares went backwards",
            Self::Tag => "a placed tag was stored before any session",
        };
        formatter.write_str(text)
    }
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "snapshot: {error}"),
            Self::Symbol => formatter.write_str("symbol is not a single token"),
            Self::Corrupt(corrupt) => write!(formatter, "snapshot is corrupt: {corrupt}"),
        }
    }
}

impl std::error::Error for SnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Symbol | Self::Corrupt(_) => None,
        }
    }
}

impl From<io::Error> for SnapshotError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<RestoreError> for SnapshotError {
    fn from(error: RestoreError) -> Self {
        match error {
            RestoreError::Symbol => Self::Symbol,
            RestoreError::Coefficients(_) => Self::Corrupt(Corrupt::Coefficients),
            RestoreError::Index => Self::Corrupt(Corrupt::Index),
            RestoreError::Memory(MemoryError::Peak) => Self::Corrupt(Corrupt::Peak),
            RestoreError::Memory(MemoryError::Breaker) => Self::Corrupt(Corrupt::Breaker),
            RestoreError::Memory(MemoryError::Date) => Self::Corrupt(Corrupt::Date),
            RestoreError::Memory(MemoryError::Turnover) => Self::Corrupt(Corrupt::Turnover),
            RestoreError::Memory(MemoryError::Weight) => Self::Corrupt(Corrupt::Weight),
            RestoreError::Memory(MemoryError::Target) => Self::Corrupt(Corrupt::Target),
        }
    }
}

/// Write `state.snap` by renaming a fsynced temp file over it.
///
/// The bytes are the machine's [`Machine::export`], `unsent`, and `live`, all
/// under the same rename. A symbol that is not one token is
/// [`SnapshotError::Symbol`] and nothing is written. The previous `state.snap`
/// is left in place until the rename.
///
/// # Errors
///
/// [`SnapshotError::Symbol`] when a stored name is empty or contains
/// whitespace, [`SnapshotError::Corrupt`] when `unsent` disagrees with the
/// machine or `live` is not a state a session could have written
/// ([`Corrupt::Record`], [`Corrupt::Float`], [`Corrupt::Tag`]), and
/// [`SnapshotError::Io`] when the temp file cannot be written or renamed.
///
/// [`Machine::export`]: machine::Machine::export
pub fn save(
    directory: &Path,
    machine: &Machine,
    unsent: &Unsent,
    live: Option<&LiveIntent>,
) -> Result<(), SnapshotError> {
    let state = machine.export();
    let text = encode(&state, unsent, live)?;
    atomic_replace(directory, text.as_bytes())
}

/// Read `state.snap`, or report a first start when the file is absent.
///
/// `specs` and `universe` are the startup config. They are not read from the
/// file. On any error the file is left where it is, and the `Err` carries no
/// machine: a corrupt snapshot is not replaced with a fresh one.
///
/// # Errors
///
/// [`SnapshotError::Corrupt`] when the file is not a complete version-1 or
/// version-2 snapshot, including coefficients [`signal::admit`] rejects, and
/// [`SnapshotError::Io`] when the file exists but cannot be read.
pub fn load(
    directory: &Path,
    specs: Specs,
    universe: impl IntoIterator<Item = Instrument>,
) -> Result<Option<Loaded>, SnapshotError> {
    let path = directory.join(SNAPSHOT_NAME);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let decoded = decode(&text)?;
    let mut machine = Machine::conservative(specs, universe);
    // `admit` runs inside restore. A failure here drops this fresh machine
    // instead of returning it.
    machine.restore(decoded.state)?;
    Ok(Some(Loaded {
        machine,
        unsent: decoded.unsent,
        live: decoded.live,
    }))
}

/// `state.snap.tmp`, fsync, then rename over `state.snap` in the same directory.
fn atomic_replace(directory: &Path, bytes: &[u8]) -> Result<(), SnapshotError> {
    let temporary = directory.join(TEMPORARY_NAME);
    let destination = directory.join(SNAPSHOT_NAME);
    write_synced(&temporary, bytes)?;
    fs::rename(temporary, destination)?;
    Ok(())
}

/// The file is closed, and therefore synced, before the caller renames it.
fn write_synced(path: &Path, bytes: &[u8]) -> Result<(), SnapshotError> {
    let mut file = File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}
