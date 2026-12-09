// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The command line, the decision it names, and the universe it splits.
//!
//! Nothing here opens a socket. `--decision reject` reads a snapshot, so the
//! index it names is pinned against an empty directory and against one the
//! loop itself wrote.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use driver::{Decision, Market, Reading, Venue};
use trading_core::{CivilDate, ContractSpec, Instrument, OrderTag, Planned, Work};
use tradingd::{Arguments, UsageError, from_flag, specs, symbols_of};

fn name(symbol: &str) -> Instrument {
    Instrument::new(symbol)
}

fn parse(arguments: &[&str]) -> Result<Arguments, UsageError> {
    Arguments::parse(arguments.iter().map(|argument| (*argument).to_owned()))
}

/// A directory of this test's own, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("tradingd-args-{}-{n}", std::process::id()));
        fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A funded account on one rising tape, so the first session opens a position
/// and the loop writes a snapshot.
fn reading() -> Reading {
    let closes: Vec<f64> = (0..400)
        .map(|t| {
            let x = f64::from(u32::try_from(t).unwrap_or(u32::MAX));
            100.0 * 0.008f64.mul_add(x, 1.0)
        })
        .collect();
    let price = *closes.last().expect("tape");
    Reading {
        close: CivilDate {
            year: 2026,
            month: 12,
            day: 8,
        },
        currency: "USD".to_owned(),
        nav: 1_000_000.0,
        cash: 1_000_000.0,
        positions: BTreeMap::new(),
        marks: BTreeMap::from([(name("AAA"), (price, "USD".to_owned()))]),
        bars: BTreeMap::from([(name("AAA"), (closes, "USD".to_owned()))]),
        open_orders: Vec::new(),
    }
}

/// One read, then no orders. The decision under test holds the batch, so the
/// venue is never asked to send one.
struct Broker {
    reading: Option<Reading>,
}

impl Market for Broker {
    type Error = &'static str;

    fn read(&mut self, _universe: &[Instrument]) -> Result<Reading, Self::Error> {
        self.reading.take().ok_or("one read")
    }
}

impl Venue for Broker {
    type Error = &'static str;

    fn place(&mut self, _order: &Planned) -> Result<OrderTag, Self::Error> {
        Err("no order is sent")
    }

    fn cancel(&mut self, _tag: OrderTag) -> Result<(), Self::Error> {
        Err("no order is cancelled")
    }

    fn work(&mut self, _tag: OrderTag) -> Option<Work> {
        None
    }

    fn readings(&mut self) -> Vec<driver::FillReading> {
        Vec::new()
    }
}

/// Run one session so the directory holds a snapshot at index 0.
fn session(directory: &Path) {
    let universe = vec![name("AAA")];
    let mut broker = Broker {
        reading: Some(reading()),
    };
    driver::run_session(
        directory,
        specs(&universe),
        &universe,
        &directory.join("proposal.txt"),
        &mut broker,
        Decision::Undecided,
    )
    .expect("session runs");
}

#[test]
fn every_flag_is_read_into_the_arguments() {
    let scratch = Scratch::new();
    let arguments = parse(&[
        "--dir",
        scratch.path().to_str().expect("path is text"),
        "--proposal",
        "/elsewhere/params.txt",
        "--host",
        "127.0.0.1",
        "--port",
        "7497",
        "--client-id",
        "3",
        "--symbols",
        " AAA , BBB ",
        "--bars",
        "2 Y",
        "--decision",
        "hold",
    ])
    .expect("the command line names a session");

    assert_eq!(arguments.directory, scratch.path());
    assert_eq!(arguments.proposal, PathBuf::from("/elsewhere/params.txt"));
    assert_eq!(arguments.host, "127.0.0.1");
    assert_eq!(arguments.port, 7497);
    assert_eq!(arguments.client_id, 3);
    assert_eq!(arguments.symbols, vec![name("AAA"), name("BBB")]);
    assert_eq!(arguments.bars, "2 Y");
    assert_eq!(arguments.decision, Decision::Undecided);
}

#[test]
fn the_proposal_defaults_to_the_directory() {
    let scratch = Scratch::new();
    let arguments = parse(&[
        "--dir",
        scratch.path().to_str().expect("path is text"),
        "--symbols",
        "AAA",
        "--host",
        "127.0.0.1",
        "--port",
        "7497",
        "--client-id",
        "3",
        "--bars",
        "2 Y",
        "--decision",
        "hold",
    ])
    .expect("the command line names a session");

    assert_eq!(arguments.proposal, scratch.path().join("proposal.txt"));
}

#[test]
fn a_missing_flag_names_the_flag() {
    let scratch = Scratch::new();
    let directory = scratch.path().to_str().expect("path is text");
    let full = [
        "--dir",
        directory,
        "--proposal",
        "/p.txt",
        "--host",
        "127.0.0.1",
        "--port",
        "7497",
        "--client-id",
        "3",
        "--symbols",
        "AAA",
        "--bars",
        "2 Y",
        "--decision",
        "hold",
    ];
    for flag in [
        "--dir",
        "--host",
        "--port",
        "--client-id",
        "--symbols",
        "--bars",
        "--decision",
    ] {
        let mut without = Vec::new();
        let mut skip = false;
        for argument in full {
            if skip {
                skip = false;
                continue;
            }
            if argument == flag {
                skip = true;
                continue;
            }
            without.push(argument);
        }
        let Err(error) = parse(&without) else {
            panic!("{flag} is not optional");
        };
        assert_eq!(error, UsageError::Missing(flag), "leaving out {flag}");
        assert_eq!(error.to_string(), format!("{flag} is required"));
    }
}

#[test]
fn a_dangling_flag_says_a_value_is_missing() {
    let error = parse(&["--dir"]).expect_err("--dir carries no value");
    assert_eq!(error, UsageError::Missing("a value"));
    assert_eq!(error.to_string(), "a value is required");
}

#[test]
fn an_unknown_flag_is_refused_by_name() {
    let error = parse(&["--nope"]).expect_err("--nope is not a flag");
    assert_eq!(error, UsageError::Unknown("--nope".to_owned()));
    assert_eq!(
        error.to_string(),
        "--nope is not a flag this binary takes".to_owned()
    );
}

#[test]
fn a_repeated_decision_is_refused() {
    let scratch = Scratch::new();
    let error = parse(&[
        "--dir",
        scratch.path().to_str().expect("path is text"),
        "--symbols",
        "AAA",
        "--decision",
        "hold",
        "--decision",
        "hold",
    ])
    .expect_err("two decisions are not one");

    assert_eq!(error, UsageError::Decision);
    assert_eq!(
        error.to_string(),
        "--decision takes hold or reject, and exactly one of them"
    );
}

#[test]
fn a_decision_other_than_hold_or_reject_is_refused() {
    let scratch = Scratch::new();
    let error = parse(&[
        "--dir",
        scratch.path().to_str().expect("path is text"),
        "--symbols",
        "AAA",
        "--decision",
        "approve",
    ])
    .expect_err("there is no approve");

    assert_eq!(error, UsageError::Decision);
}

#[test]
fn a_non_numeric_port_names_the_flag_and_the_value() {
    let error = parse(&["--port", "http", "7497"]).expect_err("http is not a port");

    assert_eq!(
        error,
        UsageError::Value {
            flag: "--port",
            value: "http".to_owned(),
            expected: "a port",
        }
    );
    assert_eq!(
        error.to_string(),
        "--port does not take \"http\", expected a port"
    );
}

#[test]
fn a_port_outside_the_range_is_refused() {
    let error = parse(&["--port", "70000"]).expect_err("70000 is not a port");

    assert_eq!(
        error,
        UsageError::Value {
            flag: "--port",
            value: "70000".to_owned(),
            expected: "a port",
        }
    );
}

#[test]
fn a_non_numeric_client_id_names_the_flag_and_the_value() {
    let error = parse(&["--client-id", "3.5"]).expect_err("3.5 is not an integer");

    assert_eq!(
        error,
        UsageError::Value {
            flag: "--client-id",
            value: "3.5".to_owned(),
            expected: "an integer",
        }
    );
    assert_eq!(
        error.to_string(),
        "--client-id does not take \"3.5\", expected an integer"
    );
}

#[test]
fn symbols_are_trimmed_and_empty_entries_dropped() {
    assert_eq!(
        symbols_of("AAA, ,BBB,,").expect("two names"),
        vec![name("AAA"), name("BBB")]
    );
    assert_eq!(symbols_of("  CCC  ").expect("one name"), vec![name("CCC")]);
    assert_eq!(
        symbols_of(",,,").expect_err("no names"),
        UsageError::Symbols
    );
    assert_eq!(
        symbols_of(" , ").expect_err("no names").to_string(),
        "--symbols must name at least one symbol"
    );
}

#[test]
fn empty_symbols_on_the_command_line_are_refused() {
    let scratch = Scratch::new();
    let error = parse(&[
        "--dir",
        scratch.path().to_str().expect("path is text"),
        "--symbols",
        ",",
    ])
    .expect_err("no name is not a universe");

    assert_eq!(error, UsageError::Symbols);
}

#[test]
fn from_flag_parses_or_names_the_flag() {
    assert_eq!(
        from_flag::<u16>("--port", "7497", "a port").expect("a port"),
        7497
    );
    assert_eq!(
        from_flag::<i32>("--client-id", "-7", "an integer").expect("an integer"),
        -7
    );
    assert_eq!(
        from_flag::<u16>("--port", "http", "a port").expect_err("not a port"),
        UsageError::Value {
            flag: "--port",
            value: "http".to_owned(),
            expected: "a port",
        }
    );
}

#[test]
fn every_name_is_a_cash_equity() {
    let specs = specs(&[name("AAA"), name("BBB")]);

    assert_eq!(specs.get(&name("AAA")), Some(&ContractSpec::equity()));
    assert_eq!(specs.get(&name("BBB")), Some(&ContractSpec::equity()));
    assert_eq!(specs.get(&name("CCC")), None);
    let equity = specs.get(&name("AAA")).expect("AAA is sized");
    assert!((equity.multiplier - 1.0).abs() < f64::EPSILON);
    assert!((equity.quantity_step - 1.0).abs() < f64::EPSILON);
}

#[test]
fn hold_releases_nothing() {
    let scratch = Scratch::new();
    let arguments = parse(&[
        "--dir",
        scratch.path().to_str().expect("path is text"),
        "--symbols",
        "AAA",
        "--host",
        "127.0.0.1",
        "--port",
        "7497",
        "--client-id",
        "3",
        "--bars",
        "2 Y",
        "--decision",
        "hold",
    ])
    .expect("hold is a decision");

    assert_eq!(arguments.decision, Decision::Undecided);
}

#[test]
fn reject_with_no_snapshot_names_session_zero() {
    let scratch = Scratch::new();
    let arguments = parse(&[
        "--dir",
        scratch.path().to_str().expect("path is text"),
        "--symbols",
        "AAA",
        "--host",
        "127.0.0.1",
        "--port",
        "7497",
        "--client-id",
        "3",
        "--bars",
        "2 Y",
        "--decision",
        "reject",
    ])
    .expect("reject is a decision");

    assert_eq!(arguments.decision, Decision::Reject { index: 0 });
}

#[test]
fn reject_names_the_last_session_plus_one() {
    let scratch = Scratch::new();
    session(scratch.path());

    let arguments = parse(&[
        "--dir",
        scratch.path().to_str().expect("path is text"),
        "--symbols",
        "AAA",
        "--host",
        "127.0.0.1",
        "--port",
        "7497",
        "--client-id",
        "3",
        "--bars",
        "2 Y",
        "--decision",
        "reject",
    ])
    .expect("reject is a decision");

    assert_eq!(arguments.decision, Decision::Reject { index: 1 });
}
