// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The text the process prints, and the error chain behind it.
//!
//! `Outcome` is the one line a completed session reports, `UsageError` is the
//! one line a bad command line reports, and `Failure` wraps both plus a connect
//! or session error. A person reads these on a terminal, so the exact words are
//! the contract, and the chain is what a person sees under `RUST_BACKTRACE`.

use std::error::Error as StdError;

use driver::{ClockError, DecisionError, ParamError, ProposalFate, RunError};
use trading_core::CivilDate;
use tradingd::{Failure, Outcome, UsageError};
use tws_client::Error as ClientError;

const fn outcome(placed: Option<usize>, refusal: Option<DecisionError>) -> Outcome {
    Outcome {
        session: 4,
        waiting: 2,
        proposal: ProposalFate::Admitted,
        refusal,
        placed,
        unconfirmed: 0,
    }
}

#[test]
fn a_submitted_session_reports_the_count() {
    assert_eq!(
        outcome(Some(3), None).to_string(),
        "session 4, proposal: proposal admitted, 2 order(s) waiting, 3 submitted"
    );
}

#[test]
fn a_session_that_submitted_nothing_says_so() {
    assert_eq!(
        outcome(None, None).to_string(),
        "session 4, proposal: proposal admitted, 2 order(s) waiting, nothing submitted"
    );
}

#[test]
fn a_refused_decision_is_appended() {
    assert_eq!(
        outcome(
            None,
            Some(DecisionError::Index {
                file: None,
                named: 4,
            })
        )
        .to_string(),
        "session 4, proposal: proposal admitted, 2 order(s) waiting, nothing submitted, \
         decision refused: decision names session 4, none has run"
    );
}

#[test]
fn an_absent_proposal_is_reported_as_absent() {
    let reported = Outcome {
        proposal: ProposalFate::Absent,
        ..outcome(None, None)
    };

    assert_eq!(
        reported.to_string(),
        "session 4, proposal: no proposal file, 2 order(s) waiting, nothing submitted"
    );
}

#[test]
fn a_rejected_proposal_reports_the_rejection() {
    let reported = Outcome {
        proposal: ProposalFate::Rejected(ParamError::Enter),
        ..outcome(None, None)
    };

    assert!(
        reported
            .to_string()
            .starts_with("session 4, proposal: proposal rejected: "),
        "{reported}"
    );
}

#[test]
fn a_missing_required_flag_renders_its_flag() {
    assert_eq!(
        UsageError::Missing("--dir").to_string(),
        "--dir is required"
    );
    assert_eq!(
        UsageError::Missing("a value").to_string(),
        "a value is required"
    );
}

#[test]
fn a_bad_value_renders_the_flag_the_value_and_what_it_takes() {
    assert_eq!(
        UsageError::Value {
            flag: "--client-id",
            value: "x".to_owned(),
            expected: "an integer",
        }
        .to_string(),
        "--client-id does not take \"x\", expected an integer"
    );
}

#[test]
fn an_unknown_flag_and_a_bad_symbol_list_each_render_their_line() {
    assert_eq!(
        UsageError::Unknown("--nope".to_owned()).to_string(),
        "--nope is not a flag this binary takes"
    );
    assert_eq!(
        UsageError::Symbols.to_string(),
        "--symbols must name at least one symbol"
    );
    assert_eq!(
        UsageError::Decision.to_string(),
        "--decision takes hold or reject, and exactly one of them"
    );
}

#[test]
fn a_usage_failure_renders_the_usage_error_and_chains_to_it() {
    let failure = Failure::Usage(UsageError::Missing("--host"));

    assert_eq!(failure.to_string(), "--host is required");
    let source = failure.source().expect("the usage error is the source");
    assert_eq!(source.to_string(), "--host is required");
    assert!(source.source().is_none(), "a usage error has no cause");
}

#[test]
fn a_connect_failure_prefixes_the_client_error_and_chains_to_it() {
    let failure = Failure::Connect(ClientError::Timeout);

    assert_eq!(failure.to_string(), "connect: the read timed out");
    let source = failure.source().expect("the client error is the source");
    assert_eq!(source.to_string(), "the read timed out");
    assert!(source.source().is_none(), "a timeout has no cause");
}

#[test]
fn a_session_failure_renders_the_run_error_and_chains_to_it() {
    let close = CivilDate {
        year: 2026,
        month: 12,
        day: 8,
    };
    let failure = Failure::Session(RunError::<ClientError>::Clock(ClockError::SameDate(close)));

    assert_eq!(
        failure.to_string(),
        "clock: close date 2026-12-08 repeats the previous session"
    );
    let source = failure.source().expect("the run error is the source");
    assert_eq!(
        source.to_string(),
        "clock: close date 2026-12-08 repeats the previous session"
    );
    let cause = source.source().expect("the clock error is the cause");
    assert_eq!(
        cause.to_string(),
        "close date 2026-12-08 repeats the previous session"
    );
    assert!(cause.source().is_none(), "a clock error has no cause");
}

#[test]
fn a_usage_error_becomes_a_usage_failure() {
    let failure: Failure = UsageError::Symbols.into();

    assert!(matches!(failure, Failure::Usage(UsageError::Symbols)));
}

#[test]
fn an_unconfirmed_wait_is_counted_on_the_line() {
    // One order the venue answered nothing for is named, and a run that had
    // none says nothing about it. The boundary is strict: zero is silence.
    let one = Outcome {
        unconfirmed: 1,
        ..outcome(Some(2), None)
    };
    assert!(
        one.to_string().ends_with(", 1 order(s) unconfirmed"),
        "{one}"
    );

    let many = Outcome {
        unconfirmed: 3,
        ..outcome(None, None)
    };
    assert!(
        many.to_string().ends_with(", 3 order(s) unconfirmed"),
        "{many}"
    );
    let none = Outcome {
        unconfirmed: 0,
        ..outcome(Some(0), None)
    };
    assert!(
        !none.to_string().contains("unconfirmed"),
        "a confirmed run says nothing: {none}"
    );
}
