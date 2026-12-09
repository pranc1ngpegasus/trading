// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! Every public error renders one stable sentence and, where it wraps a
//! cause, reports that cause as its source.

use std::fmt;
use std::io;

use driver::{
    ClockError, Corrupt, CurrencyError, CurrencyFault, DecisionError, FigureKind, ParamError,
    ParseError, ProposalFate, ReadError, RequestError, RunError, SnapshotError, SubmitError,
};
use machine::StepError;
use trading_core::{CivilDate, Instrument, SnapshotError as AccountSnapshotError};

/// A venue error the crate never names, so a wrapped cause renders a known line.
#[derive(Clone, Copy, Debug)]
struct TestError(&'static str);

impl fmt::Display for TestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for TestError {}

/// The rendered error and the rendered error it wraps, if any.
fn render(error: &dyn std::error::Error) -> (String, Option<String>) {
    let cause = error.source().map(ToString::to_string);
    (error.to_string(), cause)
}

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "denied")
}

const fn date(year: i32, month: u8, day: u8) -> CivilDate {
    CivilDate { year, month, day }
}

#[test]
fn every_corrupt_variant_names_the_fault() {
    let cases = [
        (Corrupt::Truncated, "file ended before end"),
        (Corrupt::Version, "version is not 1 or 2"),
        (
            Corrupt::Record,
            "record is missing, repeated, or out of order",
        ),
        (Corrupt::Trailing, "bytes follow end"),
        (Corrupt::Float, "float is not 16 lower-case hex digits"),
        (Corrupt::Integer, "integer is not canonical"),
        (
            Corrupt::Weight,
            "weight is not a finite value the weight type accepts",
        ),
        (
            Corrupt::Trailer,
            "reason or approval does not match an unstarted machine",
        ),
        (
            Corrupt::Approval,
            "approval is none while orders are present",
        ),
        (
            Corrupt::Orders,
            "orders are present before the first session",
        ),
        (
            Corrupt::Quantity,
            "order quantity is not finite and positive",
        ),
        (Corrupt::Coefficients, "coefficients are outside the box"),
        (
            Corrupt::Index,
            "session index does not match the stored session",
        ),
        (Corrupt::Peak, "peak is not a finite drawdown baseline"),
        (
            Corrupt::Breaker,
            "breaker is not a state the gate could be in",
        ),
        (Corrupt::Date, "session date is not a month and a day"),
        (
            Corrupt::Turnover,
            "turnover ring is not a window of finite fractions",
        ),
        (Corrupt::Target, "a target was stored before any session"),
    ];
    for (corrupt, text) in cases {
        assert_eq!(corrupt.to_string(), text, "Corrupt's own sentence");
        let wrapped = SnapshotError::Corrupt(corrupt);
        assert_eq!(
            render(&wrapped),
            (format!("snapshot is corrupt: {text}"), None),
            "a corrupt file wraps no cause"
        );
    }
}

#[test]
fn a_snapshot_error_names_its_kind_and_wraps_only_io() {
    let failure = SnapshotError::Io(denied());
    assert_eq!(
        render(&failure),
        ("snapshot: denied".to_owned(), Some("denied".to_owned())),
        "an io failure is the only source"
    );
    assert_eq!(
        render(&SnapshotError::Symbol),
        ("symbol is not a single token".to_owned(), None)
    );
}

#[test]
fn a_figure_kind_names_the_number_it_came_from() {
    assert_eq!(FigureKind::Mark.to_string(), "mark");
    assert_eq!(FigureKind::Bar.to_string(), "bar");
    assert_eq!(FigureKind::Cash.to_string(), "cash");
}

#[test]
fn a_clock_error_renders_the_dates_it_compared() {
    assert_eq!(
        ClockError::Exhausted.to_string(),
        "session index has no successor after u32::MAX"
    );
    assert_eq!(
        ClockError::SameDate(date(2026, 3, 2)).to_string(),
        "close date 2026-03-02 repeats the previous session"
    );
    assert_eq!(
        ClockError::Earlier {
            previous: date(2026, 12, 7),
            close: date(2025, 12, 31),
        }
        .to_string(),
        "close date 2025-12-31 is before 2026-12-07"
    );
    // The date is zero padded to four digits of year and two of month and day.
    assert_eq!(
        ClockError::SameDate(date(987, 1, 2)).to_string(),
        "close date 0987-01-02 repeats the previous session"
    );
}

#[test]
fn a_currency_error_names_the_figure_and_both_codes() {
    assert_eq!(
        CurrencyError::EmptyAccount.to_string(),
        "account currency is empty"
    );
    assert_eq!(
        CurrencyError::Empty(FigureKind::Bar).to_string(),
        "bar currency is empty"
    );
    assert_eq!(
        CurrencyError::Mismatch {
            kind: FigureKind::Mark,
            account: "JPY",
            code: "USD",
        }
        .to_string(),
        "mark currency \"USD\" is not the account currency \"JPY\""
    );
}

#[test]
fn a_decision_error_names_the_session_the_file_holds() {
    assert_eq!(
        DecisionError::Index {
            file: None,
            named: 9,
        }
        .to_string(),
        "decision names session 9, none has run"
    );
    assert_eq!(
        DecisionError::Index {
            file: Some(3),
            named: 9,
        }
        .to_string(),
        "decision names session 9, the file holds session 3"
    );
    assert_eq!(
        DecisionError::Orders.to_string(),
        "decision names orders the file does not hold"
    );
    assert_eq!(
        DecisionError::Decided.to_string(),
        "the batch is no longer pending"
    );
}

#[test]
fn a_parse_error_names_the_line_or_the_coefficient() {
    let cases = [
        (
            ParseError::Malformed { line: 4 },
            "line 4 is not a name = value pair",
        ),
        (
            ParseError::Unknown { line: 9 },
            "line 9 names an unknown coefficient",
        ),
        (
            ParseError::Duplicate { key: "z_enter" },
            "z_enter is repeated",
        ),
        (
            ParseError::Value {
                key: "slow_lookback",
            },
            "slow_lookback has an unreadable value",
        ),
        (
            ParseError::Missing { key: "gross_cap" },
            "gross_cap is missing",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
        assert_eq!(render(&error), (text.to_owned(), None));
    }
}

#[test]
fn a_read_error_wraps_its_cause_and_renders_the_same_parse_sentence() {
    let unreadable = ReadError::Io(denied());
    assert_eq!(
        render(&unreadable),
        (
            "proposal file: denied".to_owned(),
            Some("denied".to_owned())
        )
    );
    let unparsed = ReadError::Parse(ParseError::Missing { key: "z_exit" });
    assert_eq!(
        render(&unparsed),
        (
            "z_exit is missing".to_owned(),
            Some("z_exit is missing".to_owned())
        ),
        "a parse failure is its own sentence and its own cause"
    );
}

#[test]
fn a_proposal_fate_says_what_happened_to_the_coefficients() {
    assert_eq!(ProposalFate::Absent.to_string(), "no proposal file");
    assert_eq!(ProposalFate::Admitted.to_string(), "proposal admitted");
    assert_eq!(
        ProposalFate::Unparsed(ParseError::Malformed { line: 5 }).to_string(),
        "proposal unparsed: line 5 is not a name = value pair"
    );
    assert_eq!(
        ProposalFate::Rejected(ParamError::Enter).to_string(),
        "proposal rejected: entry t-stat is outside the box"
    );
    assert_eq!(
        ProposalFate::Unreadable(denied()).to_string(),
        "proposal unreadable: denied"
    );
}

#[test]
fn a_request_error_names_the_snapshot_or_the_unmarked_holding() {
    let refused = RequestError::Snapshot(AccountSnapshotError::Nav(-1.0));
    assert_eq!(
        render(&refused),
        (
            "account snapshot: nav must be finite and positive, got -1".to_owned(),
            Some("nav must be finite and positive, got -1".to_owned())
        )
    );
    let unmarked = RequestError::Unmarked(Instrument::new("AAA"));
    assert_eq!(
        render(&unmarked),
        ("held AAA has no usable mark".to_owned(), None)
    );
}

#[test]
fn a_currency_fault_names_the_figure_and_both_owned_codes() {
    assert_eq!(
        CurrencyFault::EmptyAccount.to_string(),
        "account currency is empty"
    );
    assert_eq!(
        CurrencyFault::Empty(FigureKind::Cash).to_string(),
        "cash currency is empty"
    );
    assert_eq!(
        CurrencyFault::Mismatch {
            kind: FigureKind::Bar,
            account: "JPY".to_owned(),
            code: "USD".to_owned(),
        }
        .to_string(),
        "bar currency \"USD\" is not the account currency \"JPY\""
    );
}

fn run_errors() -> Vec<RunError<TestError>> {
    vec![
        RunError::Snapshot(SnapshotError::Symbol),
        RunError::Market(TestError("socket")),
        RunError::Clock(ClockError::Exhausted),
        RunError::Currency(CurrencyFault::EmptyAccount),
        RunError::Request(RequestError::Unmarked(Instrument::new("AAA"))),
        RunError::Step(StepError::SessionOrder),
        RunError::Submit(SubmitError::Orders),
    ]
}

#[test]
fn a_run_error_names_the_stage_before_its_cause() {
    let cases = [
        (
            "snapshot: symbol is not a single token",
            "symbol is not a single token",
        ),
        ("market read: socket", "socket"),
        (
            "clock: session index has no successor after u32::MAX",
            "session index has no successor after u32::MAX",
        ),
        (
            "currency: account currency is empty",
            "account currency is empty",
        ),
        (
            "request: held AAA has no usable mark",
            "held AAA has no usable mark",
        ),
        (
            "step: session index must arrive as 0, then 1, then 2",
            "session index must arrive as 0, then 1, then 2",
        ),
        (
            "submit: approved orders are not the report's orders",
            "approved orders are not the report's orders",
        ),
    ];
    let errors = run_errors();
    assert_eq!(errors.len(), cases.len(), "one case per stage");
    for (error, (text, cause)) in errors.iter().zip(cases) {
        assert_eq!(
            render(error),
            (text.to_owned(), Some(cause.to_owned())),
            "every stage keeps its cause"
        );
    }
}

#[test]
fn a_submit_error_names_the_venue_or_the_record() {
    let venue = SubmitError::Venue(TestError("risk"));
    assert_eq!(
        render(&venue),
        ("venue: risk".to_owned(), Some("risk".to_owned()))
    );
    let orders: SubmitError<TestError> = SubmitError::Orders;
    assert_eq!(
        render(&orders),
        (
            "approved orders are not the report's orders".to_owned(),
            None
        )
    );
}
