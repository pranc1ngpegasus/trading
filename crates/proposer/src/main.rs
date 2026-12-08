//! One packet in, one proposal out.
//!
//! This binary only parses arguments and calls [`proposer::replace`]. The
//! packet gate, the command timeout, the parse, and the rename live there.
//! Nothing here chooses a coefficient, opens a socket, or waits for the live
//! loop.

use std::error::Error as StdError;
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use proposer::{Error as ProposerError, Outcome, replace};

fn main() -> ExitCode {
    match run(std::env::args().skip(1)) {
        Ok(outcome) => {
            println!("{outcome}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// Parse the arguments and run one replacement.
fn run(arguments: impl Iterator<Item = String>) -> Result<Outcome, Failure> {
    let arguments = Arguments::parse(arguments)?;
    Ok(replace(
        &arguments.packet,
        &arguments.proposal,
        &arguments.command,
        arguments.timeout,
    )?)
}

/// What the command line asked for.
struct Arguments {
    packet: PathBuf,
    proposal: PathBuf,
    command: String,
    timeout: Duration,
}

/// Why the command line did not name a run.
#[derive(Debug)]
enum UsageError {
    Missing(&'static str),
    Value(&'static str),
    Unknown(String),
    Timeout(String),
    Extra(String),
}

impl fmt::Display for UsageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(flag) => write!(formatter, "{flag} is required"),
            Self::Value(flag) => write!(formatter, "{flag} needs a value"),
            Self::Unknown(flag) => write!(formatter, "{flag} is not a flag this binary takes"),
            Self::Timeout(value) => {
                write!(
                    formatter,
                    "{value:?} is not a timeout in seconds or milliseconds"
                )
            }
            Self::Extra(value) => write!(formatter, "unexpected argument {value:?}"),
        }
    }
}

impl StdError for UsageError {}

impl Arguments {
    /// Read the four values, as flags or as the four positional arguments.
    ///
    /// Flags are `--packet`, `--proposal`, `--command`, and `--timeout`.
    /// `--` ends flag parsing and makes the rest the command, with its words
    /// joined by one space.
    fn parse(arguments: impl Iterator<Item = String>) -> Result<Self, UsageError> {
        let arguments: Vec<String> = arguments.collect();
        let mut packet = None;
        let mut proposal = None;
        let mut command = None;
        let mut timeout = None;
        let mut positional = Vec::new();
        let mut index = 0;
        while index < arguments.len() {
            let flag = arguments[index].as_str();
            index += 1;
            match flag {
                "--packet" => {
                    packet = Some(PathBuf::from(value(&arguments, &mut index, "--packet")?));
                }
                "--proposal" => {
                    proposal = Some(PathBuf::from(value(&arguments, &mut index, "--proposal")?));
                }
                "--command" => command = Some(value(&arguments, &mut index, "--command")?),
                "--timeout" => {
                    timeout = Some(timeout_of(&value(&arguments, &mut index, "--timeout")?)?);
                }
                "--" => {
                    let rest = &arguments[index..];
                    if rest.is_empty() {
                        return Err(UsageError::Value("--"));
                    }
                    command = Some(rest.join(" "));
                    index = arguments.len();
                }
                other if other.starts_with('-') => {
                    return Err(UsageError::Unknown(other.to_owned()));
                }
                other => positional.push(other.to_owned()),
            }
        }

        let mut positional = positional.into_iter();
        let packet = packet
            .or_else(|| positional.next().map(PathBuf::from))
            .ok_or(UsageError::Missing("--packet"))?;
        let proposal = proposal
            .or_else(|| positional.next().map(PathBuf::from))
            .ok_or(UsageError::Missing("--proposal"))?;
        let command = match command {
            Some(command) => command,
            None => positional.next().ok_or(UsageError::Missing("--command"))?,
        };
        let timeout = match timeout {
            Some(timeout) => timeout,
            None => timeout_of(&positional.next().ok_or(UsageError::Missing("--timeout"))?)?,
        };
        if let Some(extra) = positional.next() {
            return Err(UsageError::Extra(extra));
        }
        Ok(Self {
            packet,
            proposal,
            command,
            timeout,
        })
    }
}

/// One flag's value.
fn value(
    arguments: &[String],
    index: &mut usize,
    flag: &'static str,
) -> Result<String, UsageError> {
    let value = arguments
        .get(*index)
        .ok_or(UsageError::Value(flag))?
        .clone();
    *index += 1;
    Ok(value)
}

/// A bare number is seconds. A `s` suffix is seconds and `ms` is milliseconds.
fn timeout_of(raw: &str) -> Result<Duration, UsageError> {
    let (number, scale) = raw.strip_suffix("ms").map_or_else(
        || {
            raw.strip_suffix('s')
                .map_or((raw, 1.0), |number| (number, 1.0))
        },
        |number| (number, 0.001),
    );
    let seconds: f64 = number
        .parse()
        .map_err(|_| UsageError::Timeout(raw.to_owned()))?;
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(UsageError::Timeout(raw.to_owned()));
    }
    Duration::try_from_secs_f64(seconds * scale).map_err(|_| UsageError::Timeout(raw.to_owned()))
}

/// Why the binary did not finish.
#[derive(Debug)]
enum Failure {
    Usage(UsageError),
    Propose(ProposerError),
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(error) => write!(formatter, "{error}"),
            Self::Propose(error) => write!(formatter, "{error}"),
        }
    }
}

impl StdError for Failure {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Usage(error) => Some(error),
            Self::Propose(error) => Some(error),
        }
    }
}

impl From<UsageError> for Failure {
    fn from(error: UsageError) -> Self {
        Self::Usage(error)
    }
}

impl From<ProposerError> for Failure {
    fn from(error: ProposerError) -> Self {
        Self::Propose(error)
    }
}
