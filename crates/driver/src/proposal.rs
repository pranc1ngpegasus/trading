//! Eight coefficients, one `name = value` line each.
//!
//! Nothing here decides whether a number is inside the box. That is
//! [`Machine::offer`].

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::str::FromStr;

use machine::Machine;
use signal::{ParamError, SignalParams};

/// Why the text was not a proposal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseError {
    /// Line `line` (1-based) was not a single `name = value` pair.
    Malformed { line: u32 },
    /// Line `line` named something other than the eight coefficients.
    Unknown { line: u32 },
    /// `key` appeared more than once.
    Duplicate { key: &'static str },
    /// The value for `key` was not that coefficient's number.
    Value { key: &'static str },
    /// `key` was not in the file.
    Missing { key: &'static str },
}

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed { line } => {
                write!(formatter, "line {line} is not a name = value pair")
            }
            Self::Unknown { line } => {
                write!(formatter, "line {line} names an unknown coefficient")
            }
            Self::Duplicate { key } => write!(formatter, "{key} is repeated"),
            Self::Value { key } => write!(formatter, "{key} has an unreadable value"),
            Self::Missing { key } => write!(formatter, "{key} is missing"),
        }
    }
}

impl Error for ParseError {}

/// Why a path did not yield a proposal.
#[derive(Debug)]
pub enum ReadError {
    /// The path exists but could not be read.
    Io(io::Error),
    /// The bytes are not eight coefficient lines.
    Parse(ParseError),
}

impl fmt::Display for ReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "proposal file: {error}"),
            Self::Parse(error) => write!(formatter, "{error}"),
        }
    }
}

impl Error for ReadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Parse(error) => Some(error),
        }
    }
}

/// What the shell did with the proposal file.
///
/// Every variant means the session continues. [`Self::Admitted`] is the only
/// one that replaces the coefficients.
#[derive(Debug)]
#[must_use = "the session still runs; the fate says whether the coefficients changed"]
pub enum ProposalFate {
    /// The path is not there. [`Machine::offer`] was not called.
    Absent,
    /// [`Machine::offer`] accepted the file.
    Admitted,
    /// The file is not a proposal. The admitted coefficients were kept.
    Unparsed(ParseError),
    /// [`Machine::offer`] rejected the file. The admitted coefficients were kept.
    Rejected(ParamError),
    /// The path could not be read. The admitted coefficients were kept.
    Unreadable(io::Error),
}

impl fmt::Display for ProposalFate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Absent => formatter.write_str("no proposal file"),
            Self::Admitted => formatter.write_str("proposal admitted"),
            Self::Unparsed(error) => write!(formatter, "proposal unparsed: {error}"),
            Self::Rejected(error) => write!(formatter, "proposal rejected: {error}"),
            Self::Unreadable(error) => write!(formatter, "proposal unreadable: {error}"),
        }
    }
}

/// Parse one proposal.
///
/// # Errors
///
/// [`ParseError`] when a line is not a pair, a key is unknown, repeated, or
/// missing, or a value is not that coefficient's number. A number outside the
/// box is not one of these: the text parsed, and [`Machine::offer`] decides.
pub fn parse_proposal(text: &str) -> Result<SignalParams, ParseError> {
    let mut slots = Slots::default();
    for (index, line) in text.lines().enumerate() {
        let line_no = line_number(index);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Err(ParseError::Malformed { line: line_no });
        }
        let Some((name, value)) = pair(trimmed) else {
            return Err(ParseError::Malformed { line: line_no });
        };
        let Some(coeff) = Coeff::parse(name) else {
            return Err(ParseError::Unknown { line: line_no });
        };
        assign(&mut slots, coeff, value)?;
    }
    finish(&slots)
}

/// Read a proposal file.
///
/// `Ok(None)` when `path` does not exist. That is not an error, and the
/// caller skips [`Machine::offer`]. One read, with no retry: a writer that
/// has not finished looks like a parse error, not like a file to wait on.
///
/// # Errors
///
/// [`ReadError::Io`] when the path exists but cannot be read, and
/// [`ReadError::Parse`] when the text is not a proposal.
pub fn read_proposal(path: &Path) -> Result<Option<SignalParams>, ReadError> {
    match fs::read_to_string(path) {
        Ok(text) => parse_proposal(&text).map(Some).map_err(ReadError::Parse),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ReadError::Io(error)),
    }
}

/// Offer the proposal at `path` when the file is one.
///
/// A missing file skips [`Machine::offer`]. A parse failure does not call
/// `offer`. A proposal `offer` rejects leaves the previous coefficients in
/// place, which is what `offer` already does. None of these stop the session
/// the caller is about to run.
pub fn offer_proposal(machine: &mut Machine, path: &Path) -> ProposalFate {
    match read_proposal(path) {
        Ok(None) => ProposalFate::Absent,
        Ok(Some(params)) => match machine.offer(params) {
            Ok(()) => ProposalFate::Admitted,
            Err(error) => ProposalFate::Rejected(error),
        },
        Err(ReadError::Parse(error)) => ProposalFate::Unparsed(error),
        Err(ReadError::Io(error)) => ProposalFate::Unreadable(error),
    }
}

#[derive(Clone, Copy)]
enum Coeff {
    Slow,
    Fast,
    Vol,
    Enter,
    Exit,
    Target,
    MaxWeight,
    Gross,
}

impl Coeff {
    const fn name(self) -> &'static str {
        match self {
            Self::Slow => "slow_lookback",
            Self::Fast => "fast_lookback",
            Self::Vol => "vol_lookback",
            Self::Enter => "z_enter",
            Self::Exit => "z_exit",
            Self::Target => "target_vol",
            Self::MaxWeight => "max_weight",
            Self::Gross => "gross_cap",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "slow_lookback" => Self::Slow,
            "fast_lookback" => Self::Fast,
            "vol_lookback" => Self::Vol,
            "z_enter" => Self::Enter,
            "z_exit" => Self::Exit,
            "target_vol" => Self::Target,
            "max_weight" => Self::MaxWeight,
            "gross_cap" => Self::Gross,
            _ => return None,
        })
    }
}

#[derive(Default)]
struct Slots {
    slow_lookback: Option<u32>,
    fast_lookback: Option<u32>,
    vol_lookback: Option<u32>,
    z_enter: Option<f64>,
    z_exit: Option<f64>,
    target_vol: Option<f64>,
    max_weight: Option<f64>,
    gross_cap: Option<f64>,
}

fn assign(slots: &mut Slots, coeff: Coeff, raw: &str) -> Result<(), ParseError> {
    let key = coeff.name();
    match coeff {
        Coeff::Slow => fill(&mut slots.slow_lookback, key, raw),
        Coeff::Fast => fill(&mut slots.fast_lookback, key, raw),
        Coeff::Vol => fill(&mut slots.vol_lookback, key, raw),
        Coeff::Enter => fill(&mut slots.z_enter, key, raw),
        Coeff::Exit => fill(&mut slots.z_exit, key, raw),
        Coeff::Target => fill(&mut slots.target_vol, key, raw),
        Coeff::MaxWeight => fill(&mut slots.max_weight, key, raw),
        Coeff::Gross => fill(&mut slots.gross_cap, key, raw),
    }
}

fn fill<T: FromStr>(slot: &mut Option<T>, key: &'static str, raw: &str) -> Result<(), ParseError> {
    if slot.is_some() {
        return Err(ParseError::Duplicate { key });
    }
    *slot = Some(raw.parse().map_err(|_| ParseError::Value { key })?);
    Ok(())
}

fn finish(slots: &Slots) -> Result<SignalParams, ParseError> {
    Ok(SignalParams {
        slow_lookback: required(slots.slow_lookback, Coeff::Slow.name())?,
        fast_lookback: required(slots.fast_lookback, Coeff::Fast.name())?,
        vol_lookback: required(slots.vol_lookback, Coeff::Vol.name())?,
        z_enter: required(slots.z_enter, Coeff::Enter.name())?,
        z_exit: required(slots.z_exit, Coeff::Exit.name())?,
        target_vol: required(slots.target_vol, Coeff::Target.name())?,
        max_weight: required(slots.max_weight, Coeff::MaxWeight.name())?,
        gross_cap: required(slots.gross_cap, Coeff::Gross.name())?,
    })
}

fn required<T>(value: Option<T>, key: &'static str) -> Result<T, ParseError> {
    value.ok_or(ParseError::Missing { key })
}

/// `name = value`, with whitespace around the name, the equals, and the value.
///
/// An empty name is not a pair. An empty value is a pair whose value then
/// fails to parse, which is the unreadable-value error rather than a
/// malformed line.
fn pair(line: &str) -> Option<(&str, &str)> {
    let (name, value) = line.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Some((name, value.trim()))
}

/// 1-based. A file with more lines than `u32` can count still reports a line.
fn line_number(index: usize) -> u32 {
    u32::try_from(index.saturating_add(1)).unwrap_or(u32::MAX)
}
