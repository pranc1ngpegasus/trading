//! One currency for the account and every figure the session will read.
//!
//! Comparison is the code's bytes, in order. There is no alias table and no
//! conversion. An empty code is an error on its own, not a mismatch.

use std::fmt;

/// Which number a currency code was attached to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FigureKind {
    /// A mark price.
    Mark,
    /// A bar's close.
    Bar,
    /// A cash balance.
    Cash,
}

impl fmt::Display for FigureKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Mark => "mark",
            Self::Bar => "bar",
            Self::Cash => "cash",
        })
    }
}

/// The currency codes on the marks, bars, and cash figures of one read.
///
/// An empty slice means the read had none of that figure. The account
/// currency is not repeated here; [`same_currency`] takes it separately.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Figures<'a> {
    /// Currency code of each mark.
    pub marks: &'a [&'a str],
    /// Currency code of each bar series.
    pub bars: &'a [&'a str],
    /// Currency code of each cash figure.
    pub cash: &'a [&'a str],
}

/// Why the account and the figures are not one currency.
///
/// On every variant the caller does not build a `StepRequest`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error<'a> {
    /// The account currency code is empty.
    EmptyAccount,
    /// A mark, bar, or cash figure has an empty code.
    Empty(FigureKind),
    /// `code` is not the account currency.
    Mismatch {
        /// Which figure carried `code`.
        kind: FigureKind,
        /// The account currency the figure had to match.
        account: &'a str,
        /// The code the figure carried.
        code: &'a str,
    },
}

impl fmt::Display for Error<'_> {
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

impl std::error::Error for Error<'_> {}

/// Require `account` on every mark, bar, and cash code in `others`.
///
/// Comparison is exact. `JPY` matches `JPY` and does not match `USD`, `jpy`,
/// or a code with different bytes. Nothing maps one code onto another.
///
/// # Errors
///
/// [`Error::EmptyAccount`] when `account` is empty, [`Error::Empty`] when a
/// figure's code is empty, and [`Error::Mismatch`] when a code differs. The
/// account is checked first, then marks, then bars, then cash, each in the
/// order given. The first failure is the error. The caller does not build a
/// `StepRequest` from it.
pub fn same_currency<'a>(account: &'a str, others: Figures<'a>) -> Result<(), Error<'a>> {
    if account.is_empty() {
        return Err(Error::EmptyAccount);
    }
    check(account, FigureKind::Mark, others.marks)?;
    check(account, FigureKind::Bar, others.bars)?;
    check(account, FigureKind::Cash, others.cash)?;
    Ok(())
}

/// Reject an empty code, then a code that is not `account`.
fn check<'a>(account: &'a str, kind: FigureKind, codes: &[&'a str]) -> Result<(), Error<'a>> {
    for code in codes {
        if code.is_empty() {
            return Err(Error::Empty(kind));
        }
        if *code != account {
            return Err(Error::Mismatch {
                kind,
                account,
                code,
            });
        }
    }
    Ok(())
}
