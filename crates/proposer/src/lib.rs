//! Replace the next proposal from one frozen packet.
//!
//! A finished replay writes one packet. This crate hands that packet to the
//! caller's command on stdin, reads the command's stdout, and writes it over
//! the proposal file only when [`driver::parse_proposal`] accepts it. The file
//! is the only thing that changes. The box is still `signal::admit`, and the
//! admission is still `Machine::offer` on the next live session; neither is
//! reimplemented here.
//!
//! A command that exits non-zero, takes longer than its timeout, prints
//! something that is not the eight coefficient lines, or is empty leaves the
//! proposal file exactly as it was, including when there was no file. A packet
//! that is not version 1, is not `frozen true`, or does not fill at the next
//! close never reaches the command.
//!
//! A parsed stdout goes to `<proposal>.tmp`, is fsynced, and is renamed over
//! the proposal. A crash before the rename leaves the previous file. Nothing
//! here replays the packet or calls `Machine::offer`, so one packet produces at
//! most one proposal.

use std::error::Error as StdError;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use driver::{ParseError, SignalParams, parse_proposal};

/// Appended to the proposal path to name the file that is renamed over it.
pub const TEMPORARY_SUFFIX: &str = ".tmp";

/// How often a running command is checked against its deadline.
const POLL: Duration = Duration::from_millis(10);

/// Which frozen-packet field refused the packet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PacketFault {
    /// The first line was not `version 1`.
    Version,
    /// No line was exactly `frozen true`.
    Frozen,
    /// No line was exactly `fill next-close`.
    Fill,
}

impl fmt::Display for PacketFault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Version => "packet is not version 1",
            Self::Frozen => "packet is not frozen",
            Self::Fill => "packet does not fill at the next close",
        })
    }
}

/// What one run did to the proposal file.
///
/// Only [`Self::Written`] changed the file. Every other variant leaves the
/// previous bytes in place.
#[derive(Debug)]
pub enum Outcome {
    /// stdout parsed and was renamed over the proposal.
    Written(SignalParams),
    /// The command was empty, so nothing ran.
    EmptyCommand,
    /// The packet did not carry the three frozen fields.
    Packet(PacketFault),
    /// The command exited non-zero. `stderr` is what it wrote there.
    CommandFailed {
        /// The command's exit status.
        status: ExitStatus,
        /// The command's standard error, unread by this crate.
        stderr: Vec<u8>,
    },
    /// The command did not finish before the timeout.
    TimedOut(Duration),
    /// stdout was not the eight coefficient lines.
    Unparsed(ParseError),
    /// stdout was not UTF-8, so it could not be a proposal.
    NotUtf8,
}

impl fmt::Display for Outcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Written(params) => {
                write!(
                    formatter,
                    "proposal replaced (slow {})",
                    params.slow_lookback
                )
            }
            Self::EmptyCommand => formatter.write_str("empty command"),
            Self::Packet(fault) => write!(formatter, "{fault}"),
            Self::CommandFailed { status, stderr } => {
                write!(formatter, "command failed with {status}")?;
                if !stderr.is_empty() {
                    write!(
                        formatter,
                        ": {}",
                        String::from_utf8_lossy(stderr).trim_end()
                    )?;
                }
                Ok(())
            }
            Self::TimedOut(timeout) => write!(formatter, "command timed out after {timeout:?}"),
            Self::Unparsed(error) => write!(formatter, "stdout is not a proposal: {error}"),
            Self::NotUtf8 => formatter.write_str("stdout is not UTF-8"),
        }
    }
}

/// Why the process could not finish its own work.
#[derive(Debug)]
pub enum Error {
    /// The packet file could not be read.
    Read(io::Error),
    /// The command could not be started.
    Spawn(io::Error),
    /// The command could not be waited on.
    Wait(io::Error),
    /// The temporary file could not be written, fsynced, or renamed.
    Write(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(formatter, "reading packet: {error}"),
            Self::Spawn(error) => write!(formatter, "starting command: {error}"),
            Self::Wait(error) => write!(formatter, "waiting for command: {error}"),
            Self::Write(error) => write!(formatter, "writing proposal: {error}"),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Read(error) | Self::Spawn(error) | Self::Wait(error) | Self::Write(error) => {
                Some(error)
            }
        }
    }
}

/// Check the three packet fields this process is allowed to trust.
///
/// The version is the first line. The other two may appear anywhere else; the
/// packet encoder puts them beside it, and a command that reads the whole
/// packet sees the same lines either way.
///
/// # Errors
///
/// [`PacketFault`] naming the field that was missing or wrong.
pub fn frozen(text: &str) -> Result<(), PacketFault> {
    let mut lines = text.lines();
    if lines.next() != Some("version 1") {
        return Err(PacketFault::Version);
    }
    let mut is_frozen = false;
    let mut fills_next_close = false;
    for line in lines {
        is_frozen |= line == "frozen true";
        fills_next_close |= line == "fill next-close";
    }
    if !is_frozen {
        return Err(PacketFault::Frozen);
    }
    if !fills_next_close {
        return Err(PacketFault::Fill);
    }
    Ok(())
}

/// Run `command` on the packet, and replace `proposal` when stdout parses.
///
/// The command is a shell command line. It receives the packet on stdin. A
/// parsed stdout is written to `<proposal>.tmp`, fsynced, and renamed over
/// `proposal`, so a reader never sees a torn proposal.
///
/// # Errors
///
/// [`Error::Read`] when the packet cannot be read, [`Error::Spawn`] when the
/// command cannot start, [`Error::Wait`] when waiting on it fails, and
/// [`Error::Write`] when the temporary file cannot be written or renamed. A
/// command that fails, times out, or prints something unparsed is an
/// [`Outcome`], not an error: the proposal is simply left alone.
pub fn replace(
    packet: &Path,
    proposal: &Path,
    command: &str,
    timeout: Duration,
) -> Result<Outcome, Error> {
    if command.trim().is_empty() {
        return Ok(Outcome::EmptyCommand);
    }
    let text = fs::read_to_string(packet).map_err(Error::Read)?;
    if let Err(fault) = frozen(&text) {
        return Ok(Outcome::Packet(fault));
    }
    let run = run_command(&text, command, timeout)?;
    let output = match run {
        Finished::Exited(output) => output,
        Finished::TimedOut => return Ok(Outcome::TimedOut(timeout)),
    };
    let Output {
        status,
        stdout,
        stderr,
    } = output;
    if !status.success() {
        return Ok(Outcome::CommandFailed { status, stderr });
    }
    let Ok(proposal_text) = String::from_utf8(stdout) else {
        return Ok(Outcome::NotUtf8);
    };
    let params = match parse_proposal(&proposal_text) {
        Ok(params) => params,
        Err(error) => return Ok(Outcome::Unparsed(error)),
    };
    write_proposal(proposal, &proposal_text).map_err(Error::Write)?;
    Ok(Outcome::Written(params))
}

/// What one command run produced.
struct Output {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Whether the command ended or ran out of time.
enum Finished {
    Exited(Output),
    TimedOut,
}

/// The command's result when it ended, or [`Finished::TimedOut`].
///
/// stdout and stderr are drained on their own threads, so a command that fills
/// a pipe cannot block on it. stdin is written on a thread for the same reason:
/// a command may print its proposal before it reads the packet. A broken stdin
/// pipe is not a failure, because a command is allowed to ignore stdin.
fn run_command(input: &str, command: &str, timeout: Duration) -> Result<Finished, Error> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(Error::Spawn)?;
    let writer = child.stdin.take().map(|mut stdin| {
        let input = input.to_owned();
        thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        })
    });
    let stdout = child
        .stdout
        .take()
        .map(|stdout| thread::spawn(move || read_all(stdout)));
    let stderr = child
        .stderr
        .take()
        .map(|stderr| thread::spawn(move || read_all(stderr)));

    let Some(status) = wait(&mut child, timeout)? else {
        // The writer and readers own the pipes. Joining them here would wait on
        // a grandchild that inherited the pipes after the command itself was
        // killed, so a timeout returns without their output.
        return Ok(Finished::TimedOut);
    };
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let stdout = stdout.map_or_else(Vec::new, |handle| handle.join().unwrap_or_default());
    let stderr = stderr.map_or_else(Vec::new, |handle| handle.join().unwrap_or_default());
    Ok(Finished::Exited(Output {
        status,
        stdout,
        stderr,
    }))
}

/// Wait for the child, or kill it at the deadline. `None` means it timed out.
fn wait(child: &mut Child, timeout: Duration) -> Result<Option<ExitStatus>, Error> {
    let deadline = Instant::now().checked_add(timeout);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::Wait(error));
            }
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        thread::sleep(POLL);
    }
}

/// Drain one pipe. A read error ends the read rather than the process.
fn read_all(mut reader: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = reader.read_to_end(&mut bytes);
    bytes
}

/// Write `text` to `<proposal>.tmp`, fsync it, and rename it over `proposal`.
fn write_proposal(proposal: &Path, text: &str) -> io::Result<()> {
    let temporary = temporary(proposal);
    {
        let mut file = File::create(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(temporary, proposal)
}

/// The path beside `proposal` that the rename replaces.
fn temporary(proposal: &Path) -> PathBuf {
    let mut name = proposal.as_os_str().to_os_string();
    name.push(TEMPORARY_SUFFIX);
    PathBuf::from(name)
}

#[cfg(test)]
// Assertions report failure by panicking, which the workspace lint set bans in
// library code.
#[allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::{PacketFault, frozen, temporary};

    #[test]
    fn the_three_frozen_fields_are_required() {
        assert_eq!(
            frozen("version 1\nfill next-close\nfrozen true\nend\n"),
            Ok(())
        );
        assert_eq!(
            frozen("version 1\nfrozen true\nfill next-close\n"),
            Ok(()),
            "the command sees the same packet whichever order the encoder uses"
        );
        assert_eq!(
            frozen("version 2\nfill next-close\nfrozen true\n"),
            Err(PacketFault::Version)
        );
        assert_eq!(
            frozen("version 1\nfill next-close\nfrozen false\n"),
            Err(PacketFault::Frozen)
        );
        assert_eq!(
            frozen("version 1\nfrozen true\nfill close\n"),
            Err(PacketFault::Fill)
        );
        assert_eq!(frozen(""), Err(PacketFault::Version));
    }

    #[test]
    fn the_temporary_is_beside_the_file_it_replaces() {
        assert_eq!(
            temporary(std::path::Path::new("/tmp/proposal.txt")),
            std::path::PathBuf::from("/tmp/proposal.txt.tmp")
        );
    }
}
