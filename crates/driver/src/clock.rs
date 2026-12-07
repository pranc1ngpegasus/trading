//! Session index from the previous session and a close date.
//!
//! The index counts sessions the strategy has run. It is not a count of
//! calendar days, so a holiday between two closes does not skip an index.

use std::cmp::Ordering;
use std::fmt;

use trading_core::{CivilDate, Session};

/// Why [`next_session`] did not produce a session.
///
/// On every variant the caller keeps the previous session. Nothing is advanced.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The previous index is [`u32::MAX`], which has no successor.
    ///
    /// Returned only when the close date is strictly later. A close that is
    /// not later is [`Self::SameDate`] or [`Self::Earlier`] even at the last
    /// index.
    Exhausted,
    /// `close_date` is the previous session's date.
    SameDate(CivilDate),
    /// `close_date` is before the previous session's date.
    Earlier {
        /// The date of the session that was already applied.
        previous: CivilDate,
        /// The close that was offered.
        close: CivilDate,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exhausted => formatter.write_str("session index has no successor after u32::MAX"),
            Self::SameDate(date) => write!(
                formatter,
                "close date {} repeats the previous session",
                Date(*date)
            ),
            Self::Earlier { previous, close } => write!(
                formatter,
                "close date {} is before {}",
                Date(*close),
                Date(*previous)
            ),
        }
    }
}

impl std::error::Error for Error {}

/// A date rendered as `year-month-day` for [`Error`]'s display.
struct Date(CivilDate);

impl fmt::Display for Date {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{:04}-{:02}-{:02}",
            self.0.year, self.0.month, self.0.day
        )
    }
}

/// The session that follows `last`, dated `close_date`.
///
/// No previous session is index 0 on `close_date`. Otherwise the index is the
/// previous index plus one, and `close_date` has to be strictly after the
/// previous date. A gap of more than one calendar day is allowed. The index
/// still advances by one: a holiday is not a skipped session.
///
/// # Errors
///
/// [`Error::SameDate`] when `close_date` equals the previous date,
/// [`Error::Earlier`] when it is before that date, and [`Error::Exhausted`]
/// when the previous index is [`u32::MAX`] and the date is later. The date is
/// checked first, so a close that is not later does not report an exhausted
/// index.
pub fn next_session(last: Option<Session>, close_date: CivilDate) -> Result<Session, Error> {
    last.map_or(
        Ok(Session {
            index: 0,
            date: close_date,
        }),
        |previous| advance(previous, close_date),
    )
}

/// The session after `previous`, or why the close does not qualify.
fn advance(previous: Session, close_date: CivilDate) -> Result<Session, Error> {
    match close_date.cmp(&previous.date) {
        Ordering::Equal => Err(Error::SameDate(close_date)),
        Ordering::Less => Err(Error::Earlier {
            previous: previous.date,
            close: close_date,
        }),
        Ordering::Greater => previous
            .index
            .checked_add(1)
            .map_or(Err(Error::Exhausted), |index| {
                Ok(Session {
                    index,
                    date: close_date,
                })
            }),
    }
}
