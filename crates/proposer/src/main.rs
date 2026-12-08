//! One packet in, one proposal out.
//!
//! The binary reads one `paper` packet, runs a command with the packet on
//! stdin, and writes the command's stdout over the proposal file when that
//! stdout is the eight `name = value` lines [`driver::parse_proposal`] accepts.
//! Every other outcome writes nothing and leaves the previous file in place,
//! including when the file is absent.
//!
//! The packet must open with the three lines a frozen next-close version-1
//! packet carries, which [`paper::is_frozen_next_close`] answers. The command
//! is `sh -c`, so the model is whatever string the caller passes and this crate
//! never names one.
//!
//! Nothing here admits the proposal. `Machine::offer` on the next live session
//! is the admission, and it is the only place a number outside the box is
//! refused. This binary also does not replay the proposal: one packet goes in
//! and one stdout comes out.
//!
//! The write is a fsynced temp file renamed over the proposal, the same shape
//! as the state snapshot. A command that exits non-zero, times out, prints a
//! line [`driver::parse_proposal`] rejects, or is empty leaves the previous
//! bytes untouched. A child that does not exit by the deadline is killed with
//! `SIGKILL` and reaped; a process the command started and left running is not
//! killed with it, because this process waits only for its own child.

use std::error::Error as StdError;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// How often the wait loop asks whether the command has exited.
const POLL: Duration = Duration::from_millis(10);

fn main() -> ExitCode {
    match run(std::env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("{failure}");
            ExitCode::FAILURE
        }
    }
}

/// Read the packet, run the command, and replace the proposal when it parses.
fn run(arguments: impl Iterator<Item = String>) -> Result<(), Failure> {
    let arguments = Arguments::parse(arguments).map_err(Failure::Usage)?;
    let packet = fs::read_to_string(&arguments.packet).map_err(Failure::Packet)?;
    if !paper::is_frozen_next_close(&packet) {
        return Err(Failure::NotFrozen);
    }
    let text = invoke(&packet, &arguments.command, arguments.timeout)?;
    driver::parse_proposal(&text).map_err(Failure::Proposal)?;
    replace(&arguments.proposal, text.as_bytes()).map_err(Failure::Write)
}

/// Run `command` with `packet` on stdin and return its stdout after a zero exit.
///
/// stdin is written on its own thread, so a command that never reads it cannot
/// stall the parent on a packet larger than the pipe buffer. stdout is drained
/// on its own thread for the same reason, and the parent takes the text from a
/// channel within the deadline, so a command that leaves a grandchild holding
/// the pipe open is a timeout rather than a hang.
fn invoke(packet: &str, command: &str, timeout: Duration) -> Result<String, Failure> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(Failure::Spawn)?;
    let Some(mut stdin) = child.stdin.take() else {
        return Err(Failure::Stdio);
    };
    let Some(mut stdout) = child.stdout.take() else {
        return Err(Failure::Stdio);
    };
    let bytes = packet.to_owned();
    let _writer = thread::spawn(move || {
        let _ = stdin.write_all(bytes.as_bytes());
    });
    let (sender, receiver) = mpsc::channel();
    let _reader = thread::spawn(move || {
        let mut text = String::new();
        let _ = sender.send(stdout.read_to_string(&mut text).map(|_| text));
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(Failure::Spawn)? {
            break status;
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Failure::Timeout);
        }
        thread::sleep(POLL);
    };
    if !status.success() {
        return Err(Failure::Exit(status));
    }
    match receiver.recv_timeout(timeout.saturating_sub(started.elapsed())) {
        Ok(Ok(text)) => Ok(text),
        Ok(Err(error)) => Err(Failure::Read(error)),
        Err(_) => Err(Failure::Timeout),
    }
}

/// Write `bytes` to `destination.tmp`, fsync, then rename over `destination`.
fn replace(destination: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut temporary = destination.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = Path::new(&temporary);
    write_synced(temporary, bytes)?;
    fs::rename(temporary, destination)
}

/// The file is closed, and therefore synced, before the caller renames it.
fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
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
    Empty(&'static str),
    Unknown(String),
    Value {
        flag: &'static str,
        value: String,
        expected: &'static str,
    },
}

impl fmt::Display for UsageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(flag) => write!(formatter, "{flag} is required"),
            Self::Empty(flag) => write!(formatter, "{flag} must not be empty"),
            Self::Unknown(flag) => write!(formatter, "{flag} is not a flag this binary takes"),
            Self::Value {
                flag,
                value,
                expected,
            } => write!(
                formatter,
                "{flag} does not take {value:?}, expected {expected}"
            ),
        }
    }
}

impl StdError for UsageError {}

impl Arguments {
    fn parse(arguments: impl Iterator<Item = String>) -> Result<Self, UsageError> {
        let mut packet = None;
        let mut proposal = None;
        let mut command = None;
        let mut timeout = None;
        let mut rest = arguments;
        while let Some(flag) = rest.next() {
            let mut value = || rest.next().ok_or(UsageError::Missing("a value"));
            match flag.as_str() {
                "--packet" => packet = Some(PathBuf::from(value()?)),
                "--proposal" => proposal = Some(PathBuf::from(value()?)),
                "--command" => {
                    let raw = value()?;
                    // An empty command is `sh -c ""`, which succeeds and prints
                    // nothing. Rejecting it here keeps "writes nothing" from
                    // looking like a proposal the model declined to make.
                    if raw.trim().is_empty() {
                        return Err(UsageError::Empty("--command"));
                    }
                    command = Some(raw);
                }
                "--timeout" => timeout = Some(seconds("--timeout", &value()?)?),
                other => return Err(UsageError::Unknown(other.to_owned())),
            }
        }
        Ok(Self {
            packet: packet.ok_or(UsageError::Missing("--packet"))?,
            proposal: proposal.ok_or(UsageError::Missing("--proposal"))?,
            command: command.ok_or(UsageError::Missing("--command"))?,
            timeout: timeout.ok_or(UsageError::Missing("--timeout"))?,
        })
    }
}

/// A positive whole number of seconds.
fn seconds(flag: &'static str, raw: &str) -> Result<Duration, UsageError> {
    match raw.parse::<u64>() {
        Ok(0) | Err(_) => Err(UsageError::Value {
            flag,
            value: raw.to_owned(),
            expected: "a positive number of seconds",
        }),
        Ok(seconds) => Ok(Duration::from_secs(seconds)),
    }
}

/// Why one run wrote no proposal.
#[derive(Debug)]
enum Failure {
    Usage(UsageError),
    Packet(io::Error),
    NotFrozen,
    Spawn(io::Error),
    Stdio,
    Timeout,
    Exit(ExitStatus),
    Read(io::Error),
    Proposal(driver::ParseError),
    Write(io::Error),
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(error) => write!(formatter, "{error}"),
            Self::Packet(error) => write!(formatter, "packet: {error}"),
            Self::NotFrozen => {
                formatter.write_str("packet is not a frozen next-close version-1 packet")
            }
            Self::Spawn(error) => write!(formatter, "command: {error}"),
            Self::Stdio => formatter.write_str("command has no stdin or stdout pipe"),
            Self::Timeout => formatter.write_str("command timed out and was killed"),
            Self::Exit(status) => write!(formatter, "command exited with {status}"),
            Self::Read(error) => write!(formatter, "command stdout: {error}"),
            Self::Proposal(error) => write!(formatter, "command stdout is not a proposal: {error}"),
            Self::Write(error) => write!(formatter, "proposal: {error}"),
        }
    }
}

impl StdError for Failure {}
