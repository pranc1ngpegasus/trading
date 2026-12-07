//! One [`StepRequest`] from numbers that already passed the earlier gates.
//!
//! [`next_session`] decides the session and [`same_currency`] decides the
//! currency. This module decides whether the numbers can become a request, and
//! [`machine`] decides what that session trades. [`prepare`] owns the
//! [`AccountSnapshot`] and the tapes it hands out, so a request cannot outlive
//! the numbers it borrows.
//!
//! A universe name with no closes becomes an empty tape, which the signal reads
//! as flat.
//!
//! [`AccountSnapshot`]: trading_core::AccountSnapshot
//! [`next_session`]: crate::next_session
//! [`same_currency`]: crate::same_currency
//! [`machine`]: machine

use std::collections::BTreeMap;
use std::fmt;

use machine::{StepRequest, Tape};
use trading_core::{AccountSnapshot, FLAT_TOLERANCE, Instrument, Pending, Session, SnapshotError};

/// Everything one session read, minus the snapshot the request has to own.
///
/// The caller has already turned a close date into [`Self::session`] and
/// checked that every figure is in the account currency.
#[derive(Clone, Copy, Debug)]
pub struct Read<'a> {
    /// The session [`next_session`](crate::next_session) produced.
    pub session: Session,
    /// The next session, when the caller knows it. Forwarded, never invented.
    pub next_session: Option<Session>,
    /// Net liquidation, in account currency. A low value still builds a
    /// request; [`Machine::step`](machine::Machine::step) owns the capital
    /// floor.
    pub nav: f64,
    /// Cash, in account currency.
    pub cash: f64,
    /// Signed quantities held, with no mark required for a zero.
    pub positions: &'a BTreeMap<Instrument, f64>,
    /// Mark price by name. A name absent here has no usable mark.
    pub marks: &'a BTreeMap<Instrument, f64>,
    /// Orders already at the broker. Forwarded unchanged.
    pub pending: &'a [Pending],
    /// The names the request carries a tape for, in the caller's order.
    pub universe: &'a [Instrument],
    /// Closes by name, oldest first. A universe name absent here gets an
    /// empty tape.
    pub closes: &'a BTreeMap<Instrument, Vec<f64>>,
}

/// Why a read did not become a request.
///
/// On every variant no [`StepRequest`] exists, so nothing reaches the machine.
#[derive(Clone, Debug, PartialEq)]
pub enum Error {
    /// The numbers were not a valid [`AccountSnapshot`].
    Snapshot(SnapshotError),
    /// A held name, larger than a flat position, had no mark.
    Unmarked(Instrument),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Snapshot(error) => write!(formatter, "account snapshot: {error}"),
            Self::Unmarked(instrument) => {
                write!(formatter, "held {instrument} has no usable mark")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Snapshot(error) => Some(error),
            Self::Unmarked(_) => None,
        }
    }
}

/// A read that passed the snapshot and mark checks, ready to be borrowed.
///
/// It owns the [`AccountSnapshot`] and one [`Tape`] per universe name, so the
/// request [`Self::request`] returns borrows from this value. Dropping it
/// drops the request with it.
#[derive(Clone, Debug)]
pub struct Prepared<'a> {
    account: AccountSnapshot,
    tapes: Vec<Tape<'a>>,
    pending: &'a [Pending],
    session: Session,
    next_session: Option<Session>,
}

/// Turn a read into the snapshot and tapes a request borrows.
///
/// The snapshot is the boundary that makes every number finite and every
/// present mark finite and positive. Past it, a non-flat holding without a
/// mark is [`Error::Unmarked`], so no request carries a holding the machine
/// cannot mark. A holding at or below [`FLAT_TOLERANCE`] needs no mark.
///
/// # Errors
///
/// [`Error::Snapshot`] when [`AccountSnapshot::new`] refuses the numbers, and
/// [`Error::Unmarked`] when a held name has no mark. The caller does not build
/// a machine or call `step` on either.
///
/// [`AccountSnapshot::new`]: trading_core::AccountSnapshot::new
pub fn prepare(read: Read<'_>) -> Result<Prepared<'_>, Error> {
    let account = AccountSnapshot::new(
        read.nav,
        read.cash,
        read.positions
            .iter()
            .map(|(instrument, quantity)| (instrument.clone(), *quantity)),
        read.marks
            .iter()
            .map(|(instrument, price)| (instrument.clone(), *price)),
    )
    .map_err(Error::Snapshot)?;
    for (instrument, quantity) in &account.positions {
        if quantity.abs() <= FLAT_TOLERANCE {
            continue;
        }
        if account.price(instrument).is_none() {
            return Err(Error::Unmarked(instrument.clone()));
        }
    }
    let tapes = read
        .universe
        .iter()
        .map(|instrument| Tape {
            instrument,
            closes: read.closes.get(instrument).map_or(&[], Vec::as_slice),
        })
        .collect();
    Ok(Prepared {
        account,
        tapes,
        pending: read.pending,
        session: read.session,
        next_session: read.next_session,
    })
}

impl Prepared<'_> {
    /// The request this read describes.
    ///
    /// The account and tapes come from [`Prepared`] itself, so the borrow ends
    /// where the value does.
    #[must_use]
    pub fn request(&self) -> StepRequest<'_> {
        StepRequest {
            session: self.session,
            next_session: self.next_session,
            account: &self.account,
            tapes: &self.tapes,
            pending: self.pending,
        }
    }
}
