// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The process status a run reports.
//!
//! A command line that names no session exits through the same `finish` a
//! completed run does, and it gets there before the client is built, so the
//! failing case runs the real binary with no socket. The success case is the
//! pure seam: the status `finish` returns for a completed session, without a
//! broker to complete one.

use std::process::{Command, ExitCode};

use driver::ProposalFate;
use tradingd::{Failure, Outcome, UsageError, finish};

const fn outcome() -> Outcome {
    Outcome {
        session: 0,
        waiting: 0,
        proposal: ProposalFate::Absent,
        refusal: None,
        placed: None,
        unconfirmed: 0,
    }
}

#[test]
fn a_bad_command_line_exits_with_failure() {
    let output = Command::new(env!("CARGO_BIN_EXE_tradingd"))
        .args([
            "--dir",
            "/tmp",
            "--symbols",
            "AAA",
            "--port",
            "7497",
            "--client-id",
            "1",
            "--bars",
            "2 Y",
            "--decision",
            "hold",
        ])
        .output()
        .expect("the binary runs");

    assert_eq!(output.status.code(), Some(1), "a usage failure is status 1");
    let stderr = String::from_utf8(output.stderr).expect("stderr is text");
    assert!(stderr.contains("--host is required"), "{stderr}");
    let stdout = String::from_utf8(output.stdout).expect("stdout is text");
    assert!(stdout.is_empty(), "a failure prints no outcome: {stdout}");
}

#[test]
fn a_completed_session_exits_with_success() {
    assert_eq!(finish(Ok(outcome())), ExitCode::SUCCESS);
}

#[test]
fn a_failed_run_exits_with_failure() {
    assert_eq!(
        finish(Err(Failure::Usage(UsageError::Missing("--dir")))),
        ExitCode::FAILURE
    );
}

#[test]
fn a_connect_failure_exits_with_failure() {
    assert_eq!(
        finish(Err(Failure::Connect(tws_client::Error::Timeout))),
        ExitCode::FAILURE
    );
}
