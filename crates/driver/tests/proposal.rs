// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::fs;
use std::path::PathBuf;
use std::process;

use driver::{
    ParamError, ParseError, ProposalFate, SignalParams, offer_proposal, parse_proposal,
    read_proposal,
};
use machine::{Machine, StepRequest};
use trading_core::{AccountSnapshot, CivilDate, Session, Specs};

const STANDARD: &str = "\
slow_lookback = 126
fast_lookback = 21
vol_lookback = 21
z_enter = 0.5
z_exit = 0
target_vol = 0.08
max_weight = 0.2
gross_cap = 0.4
";

/// A prior admission that is not the standard set, so a rejected file cannot
/// look like a success by leaving the default in place.
const ADMITTED_SLOW: u32 = 200;

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("trading-driver-{name}-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        Self { dir }
    }

    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.dir.join(name);
        fs::write(&path, text).expect("write proposal");
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn admitted() -> Machine {
    let mut machine = Machine::conservative(Specs::default(), []);
    let mut proposal = SignalParams::standard();
    proposal.slow_lookback = ADMITTED_SLOW;
    machine
        .offer(proposal)
        .expect("200 is inside the slow window");
    machine
}

fn assert_still_admitted(machine: &Machine) {
    assert_eq!(
        machine.admitted().params().slow_lookback,
        ADMITTED_SLOW,
        "a rejected proposal replaced the coefficients"
    );
}

fn step_once(machine: &mut Machine) {
    let account = AccountSnapshot::new(1_000_000.0, 1_000_000.0, [], []).expect("account");
    machine
        .step(&StepRequest {
            session: Session {
                index: 0,
                date: CivilDate {
                    year: 2026,
                    month: 3,
                    day: 2,
                },
            },
            next_session: None,
            account: &account,
            tapes: &[],
            pending: &[],
        })
        .expect("session applies");
    assert!(
        (machine.peak_nav() - 1_000_000.0).abs() < f64::EPSILON,
        "the session did not apply"
    );
}

fn with_slow(slow: u32) -> String {
    STANDARD.replacen("slow_lookback = 126", &format!("slow_lookback = {slow}"), 1)
}

fn keeps_and_steps(name: &str, text: &str, check: impl Fn(&ProposalFate)) {
    let scratch = Scratch::new(name);
    let path = scratch.file("proposal", text);
    let mut machine = admitted();
    let fate = offer_proposal(&mut machine, &path);
    check(&fate);
    assert_still_admitted(&machine);
    step_once(&mut machine);
}

#[test]
fn the_standard_coefficients_parse_and_offer_accepts_them() {
    let parsed = parse_proposal(STANDARD).expect("standard text parses");
    assert_eq!(parsed, SignalParams::standard());

    // Any order. The file does not encode a sequence.
    let reversed = "\
gross_cap = 0.4
max_weight = 0.2
target_vol = 0.08
z_exit = 0
z_enter = 0.5
vol_lookback = 21
fast_lookback = 21
slow_lookback = 126
";
    assert_eq!(
        parse_proposal(reversed).expect("reversed text parses"),
        SignalParams::standard()
    );

    let scratch = Scratch::new("standard");
    let path = scratch.file("proposal", STANDARD);
    let mut machine = admitted();
    assert!(matches!(
        offer_proposal(&mut machine, &path),
        ProposalFate::Admitted
    ));
    assert_eq!(machine.admitted().params(), SignalParams::standard());
}

#[test]
fn a_missing_file_is_not_an_error_and_offer_is_skipped() {
    let scratch = Scratch::new("missing");
    let path = scratch.dir.join("no-such-proposal");
    assert!(!path.exists());

    let read = read_proposal(&path).expect("absence is not an error");
    assert!(
        read.is_none(),
        "a missing file must not invent coefficients"
    );

    let mut machine = admitted();
    assert!(matches!(
        offer_proposal(&mut machine, &path),
        ProposalFate::Absent
    ));
    assert_still_admitted(&machine);
}

#[test]
fn a_half_written_file_keeps_the_coefficients_and_the_session_steps() {
    // The writer stopped mid-token. `z_ex` is not a key, and the rest of the
    // file is not there. One read, no wait.
    let torn = "\
slow_lookback = 126
fast_lookback = 21
vol_lookback = 21
z_enter = 0.5
z_ex
";
    assert_eq!(
        parse_proposal(torn).expect_err("torn"),
        ParseError::Malformed { line: 5 }
    );
    keeps_and_steps("half", torn, |fate| {
        assert!(matches!(
            fate,
            ProposalFate::Unparsed(ParseError::Malformed { line: 5 })
        ));
    });
}

#[test]
fn an_unknown_key_keeps_the_coefficients_and_the_session_steps() {
    let text = format!("{STANDARD}horizon = 1\n");
    assert_eq!(
        parse_proposal(&text).expect_err("unknown"),
        ParseError::Unknown { line: 9 }
    );
    keeps_and_steps("unknown", &text, |fate| {
        assert!(matches!(
            fate,
            ProposalFate::Unparsed(ParseError::Unknown { line: 9 })
        ));
    });
}

#[test]
fn a_slow_lookback_outside_the_box_keeps_the_coefficients_and_the_session_steps() {
    let text = with_slow(10);
    let parsed = parse_proposal(&text).expect("the parser does not apply the box");
    assert_eq!(parsed.slow_lookback, 10);
    keeps_and_steps("outside", &text, |fate| {
        assert!(matches!(
            fate,
            ProposalFate::Rejected(ParamError::SlowLookback)
        ));
    });
}

#[test]
fn a_duplicate_key_is_a_parse_error() {
    let text = format!("slow_lookback = 200\n{STANDARD}");
    assert_eq!(
        parse_proposal(&text).expect_err("duplicate"),
        ParseError::Duplicate {
            key: "slow_lookback"
        }
    );
}

#[test]
fn an_unreadable_value_is_a_parse_error() {
    let text = STANDARD.replacen("z_enter = 0.5", "z_enter = no", 1);
    assert_eq!(
        parse_proposal(&text).expect_err("unreadable"),
        ParseError::Value { key: "z_enter" }
    );

    let lookback = STANDARD.replacen("slow_lookback = 126", "slow_lookback = 126.5", 1);
    assert_eq!(
        parse_proposal(&lookback).expect_err("fractional lookback"),
        ParseError::Value {
            key: "slow_lookback"
        }
    );
}

#[test]
fn a_missing_key_is_a_parse_error() {
    let text = STANDARD.replacen("gross_cap = 0.4\n", "", 1);
    assert_eq!(
        parse_proposal(&text).expect_err("missing"),
        ParseError::Missing { key: "gross_cap" }
    );
    assert_eq!(
        parse_proposal("").expect_err("empty"),
        ParseError::Missing {
            key: "slow_lookback"
        }
    );
}

#[test]
fn a_non_finite_decimal_parses_and_offer_rejects_it() {
    let text = STANDARD.replacen("z_enter = 0.5", "z_enter = NaN", 1);
    let parsed = parse_proposal(&text).expect("NaN is a parsed float, not a second box");
    assert!(parsed.z_enter.is_nan());
    keeps_and_steps("nan", &text, |fate| {
        assert!(matches!(fate, ProposalFate::Rejected(ParamError::Enter)));
    });
}

#[test]
fn an_unreadable_path_keeps_the_coefficients_and_the_session_steps() {
    let scratch = Scratch::new("unreadable");
    let mut machine = admitted();
    // A directory is not a proposal and not a missing file.
    let fate = offer_proposal(&mut machine, &scratch.dir);
    assert!(
        matches!(fate, ProposalFate::Unreadable(_)),
        "directory read should fail closed, got {fate}"
    );
    assert_still_admitted(&machine);
    step_once(&mut machine);

    let bytes = scratch.dir.join("bytes");
    fs::write(&bytes, [0xff, 0xfe, 0x00]).expect("write bytes");
    let mut machine = admitted();
    let fate = offer_proposal(&mut machine, &bytes);
    assert!(
        matches!(fate, ProposalFate::Unreadable(_)),
        "invalid utf-8 should fail closed, got {fate}"
    );
    assert_still_admitted(&machine);
    step_once(&mut machine);
}
