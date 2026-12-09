//! One packet in, one proposal out.
//!
//! The binary reads one `paper` packet, runs a command with the packet on
//! stdin, and writes the command's stdout over the proposal file when that
//! stdout is the eight `name = value` lines [`driver::parse_proposal`] accepts.
//! Every other outcome writes nothing and leaves the previous file in place,
//! including when the file is absent.
//!
//! The packet must open with the three lines a frozen next-close version-1
//! packet carries, which [`paper::is_frozen_next_close`] answers. Only those
//! lines are checked: a packet that stops after the header is accepted, because
//! the replay that wrote it owns the body, not this binary. The command is
//! `sh -c --`, so the model is whatever string the caller passes and this crate
//! never names one.
//!
//! Nothing here admits the proposal. `Machine::offer` on the next live session
//! is the admission, and it is the only place a number outside the box is
//! refused. This binary also does not replay the proposal: one packet goes in
//! and one stdout comes out.
//!
//! The write is a fsynced temp file renamed over the proposal, the same shape
//! as the state snapshot, with three consequences it shares with
//! `driver::atomic_replace`. The renamed file is fresh at the process umask's
//! mode, so a `0600` proposal becomes `0644`. A `--proposal` that is a symlink
//! is replaced rather than followed. The temp name is derived from the
//! destination, so one invocation per proposal path is required: two runs for
//! the same path would share the temp file. Unlike the snapshot, the temp is
//! unlinked and opened with `create_new`, so a symlink planted at that path is
//! refused instead of followed. A command that exits non-zero, times out,
//! prints a line [`driver::parse_proposal`] rejects, or is empty leaves the
//! previous bytes untouched.
//!
//! A child that does not exit by the deadline is killed with `SIGKILL` and
//! reaped. A process it started and left running is not killed with it, because
//! this process waits only for its own child. When such a grandchild keeps the
//! stdout pipe open after the child exits, the reader never reaches EOF and the
//! run reports that the pipe was held once its short drain budget is spent; the
//! grandchild survives.
//!
//! The command line is read with `std::env::args`, as `tradingd` does, so an
//! argument that is not valid UTF-8 aborts the process before any run.

use std::error::Error as StdError;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// How often the wait loop asks whether the command has exited.
const POLL: Duration = Duration::from_millis(10);

/// Budget for the reader thread once the child is reaped. The pipe reaches EOF
/// with the exit, so this is slack for the handoff, not the deadline again.
const DRAIN: Duration = Duration::from_millis(100);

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
    let text = invoke(packet, &arguments.command, arguments.timeout)?;
    driver::parse_proposal(&text).map_err(Failure::Proposal)?;
    replace(&arguments.proposal, text.as_bytes()).map_err(Failure::Write)
}

/// Run `command` with `packet` on stdin and return its stdout after a zero exit.
///
/// stdin is written on its own thread, so a command that never reads it cannot
/// stall the parent on a packet larger than the pipe buffer. stdout is drained
/// on its own thread for the same reason. The deadline covers how long the
/// child may live; a fixed drain budget after it is reaped covers the handoff,
/// so a child that finishes near the deadline still gets its stdout read.
///
/// A child that closes stdout and keeps running cannot be caught by the reader,
/// which sees EOF immediately, so the poll is the only thing that ends it. The
/// poll also bounds the deadline's slack: a child that exited is accepted one
/// interval late at most, and one still running at a poll past the deadline is
/// killed. A held pipe is reported as [`Failure::HeldStdout`], not as a kill.
fn invoke(packet: String, command: &str, timeout: Duration) -> Result<String, Failure> {
    let mut child = Command::new("sh")
        .arg("-c")
        // Without `--`, `sh` reads a command string that starts with `-` as
        // its own options and rejects it as an invalid option.
        .arg("--")
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(Failure::Spawn)?;
    let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(Failure::Stdio);
    };
    let bytes = packet.into_bytes();
    let _writer = thread::spawn(move || {
        let _ = stdin.write_all(&bytes);
    });
    let (sender, receiver) = mpsc::channel();
    let _reader = thread::spawn(move || {
        let mut text = String::new();
        let _ = sender.send(stdout.read_to_string(&mut text).map(|_| text));
    });
    let started = Instant::now();
    let status = loop {
        // Checked first, so a child the poll sees as exited is accepted even
        // when the reading lands just past the deadline: it finished, and
        // killing it would throw away a stdout. `POLL` bounds how late that
        // reading can be, so the slack is one interval, not a whole run.
        if let Some(status) = child.try_wait().map_err(Failure::Wait)? {
            break status;
        }
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Failure::Timeout);
        }
        thread::sleep(POLL);
    };
    if !status.success() {
        return Err(Failure::Exit(status));
    }
    match receiver.recv_timeout(DRAIN) {
        Ok(Ok(text)) => Ok(text),
        Ok(Err(error)) => Err(Failure::Read(error)),
        // The child exited zero and was never killed; a process it started is
        // holding the stdout pipe, and it outlives this run.
        Err(RecvTimeoutError::Timeout) => Err(Failure::HeldStdout),
        Err(RecvTimeoutError::Disconnected) => {
            Err(Failure::Read(io::Error::other("stdout reader stopped")))
        }
    }
}

/// Write `bytes` to `destination.tmp`, fsync, then rename over `destination`.
fn replace(destination: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut temporary = destination.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = Path::new(&temporary);
    // `File::create` follows a symlink at the temp path, so a planted link
    // would write through it before the rename. Unlinking, then creating with
    // `create_new`, refuses a link planted in between as well: the second call
    // fails with `AlreadyExists` rather than opening it.
    match fs::remove_file(temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Err(error) = write_synced(temporary, bytes) {
        let _ = fs::remove_file(temporary);
        return Err(error);
    }
    if let Err(error) = fs::rename(temporary, destination) {
        let _ = fs::remove_file(temporary);
        return Err(error);
    }
    Ok(())
}

/// The file is created exclusively, closed, and therefore synced, before the
/// caller renames it.
fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// The four flags this binary takes.
const FLAGS: &[&str] = &["--packet", "--proposal", "--command", "--timeout"];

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
    /// The argument after `flag` was one of this binary's other flags.
    Misplaced {
        flag: &'static str,
        value: String,
    },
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
            Self::Misplaced { flag, value } => {
                write!(formatter, "{flag} does not take {value} as a value")
            }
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
            let mut value = |flag: &'static str| match rest.next() {
                // Another flag where a value should be is not a path that
                // happens to start with dashes, so it is reported as such.
                Some(next) if FLAGS.contains(&next.as_str()) => {
                    Err(UsageError::Misplaced { flag, value: next })
                }
                Some(next) => Ok(next),
                None => Err(UsageError::Missing(flag)),
            };
            match flag.as_str() {
                "--packet" => packet = Some(PathBuf::from(value("--packet")?)),
                "--proposal" => proposal = Some(PathBuf::from(value("--proposal")?)),
                "--command" => {
                    // A command may be named exactly like one of the flags, so
                    // this value skips the lookahead the path flags use.
                    let raw = rest.next().ok_or(UsageError::Missing("--command"))?;
                    // An empty command is `sh -c -- ""`, which succeeds and
                    // prints nothing. Rejecting it here keeps "writes nothing"
                    // from looking like a proposal the model declined to make.
                    if raw.trim().is_empty() {
                        return Err(UsageError::Empty("--command"));
                    }
                    command = Some(raw);
                }
                "--timeout" => timeout = Some(seconds("--timeout", &value("--timeout")?)?),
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
    /// Unreachable after `Stdio::piped()`, kept because the handles are
    /// `Option`s in std and the lint set forbids an unwrap.
    Stdio,
    Wait(io::Error),
    Timeout,
    /// The child exited zero but a process it left behind still holds stdout.
    HeldStdout,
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
            Self::Spawn(error) => write!(formatter, "command spawn: {error}"),
            Self::Stdio => formatter.write_str("command has no stdin or stdout pipe"),
            Self::Wait(error) => write!(formatter, "command wait: {error}"),
            Self::Timeout => formatter.write_str("command timed out and was killed"),
            Self::HeldStdout => {
                formatter.write_str("command exited and left a process holding its stdout")
            }
            Self::Exit(status) => write!(formatter, "command exited with {status}"),
            Self::Read(error) => write!(formatter, "command stdout: {error}"),
            Self::Proposal(error) => write!(formatter, "command stdout is not a proposal: {error}"),
            Self::Write(error) => write!(formatter, "proposal: {error}"),
        }
    }
}

impl StdError for Failure {}

#[cfg(test)]
// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#[allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
mod tests {
    use std::fs;
    use std::io::{self, Write};

    use super::replace;

    /// A scratch directory that removes itself.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "trading-proposer-{label}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("scratch directory");
            Self(path)
        }

        fn join(&self, name: &str) -> std::path::PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The temporary path `replace` writes through, beside the destination.
    fn temporary_of(destination: &std::path::Path) -> std::path::PathBuf {
        let mut temporary = destination.as_os_str().to_owned();
        temporary.push(".tmp");
        std::path::PathBuf::from(temporary)
    }

    #[test]
    fn replace_writes_the_bytes_and_leaves_no_temporary() {
        let scratch = Scratch::new("writes");
        let destination = scratch.join("proposal");
        replace(&destination, b"slow_lookback = 5\n").expect("first write");
        assert_eq!(
            fs::read(&destination).expect("the proposal"),
            b"slow_lookback = 5\n"
        );
        assert!(
            !temporary_of(&destination).exists(),
            "the rename consumed the temporary"
        );
    }

    #[test]
    fn replace_overwrites_an_existing_file() {
        let scratch = Scratch::new("overwrites");
        let destination = scratch.join("proposal");
        fs::write(&destination, b"old\n").expect("an existing proposal");
        replace(&destination, b"new\n").expect("replace");
        assert_eq!(fs::read(&destination).expect("the proposal"), b"new\n");
    }

    #[test]
    fn replace_removes_a_stale_temporary_first() {
        // A crash between the unlink and the rename leaves `.tmp` behind. The
        // next run has to clear it, or `create_new` refuses and every later
        // write fails.
        let scratch = Scratch::new("stale");
        let destination = scratch.join("proposal");
        let temporary = temporary_of(&destination);
        let mut stale = fs::File::create(&temporary).expect("a stale temporary");
        stale.write_all(b"half written").expect("stale bytes");
        drop(stale);

        replace(&destination, b"fresh\n").expect("replace over a stale temporary");

        assert_eq!(fs::read(&destination).expect("the proposal"), b"fresh\n");
        assert!(!temporary.exists(), "the stale temporary is gone");
    }

    #[test]
    fn replace_reports_a_stale_temporary_that_cannot_be_removed() {
        // Only a missing temporary is ignorable. One that exists but cannot be
        // unlinked is a real fault, and reporting it is what keeps the next
        // step from surfacing as a misleading `AlreadyExists`.
        let scratch = Scratch::new("unremovable");
        let destination = scratch.join("proposal");
        let temporary = temporary_of(&destination);
        fs::create_dir(&temporary).expect("a directory where the temporary goes");

        let error = replace(&destination, b"bytes\n").expect_err("an unremovable temporary");

        assert_ne!(
            error.kind(),
            io::ErrorKind::AlreadyExists,
            "the removal fault is reported, not the create that follows it"
        );
        assert!(!destination.exists(), "nothing was written");
    }
}
