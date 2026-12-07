// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use driver::{Approval, Corrupt, SNAPSHOT_NAME, SnapshotError, Unsent, UnsentOrder, load, save};
use machine::{Machine, StepError, StepRequest, Tape};
use signal::{Regime, SignalParams};
use trading_core::{
    AccountSnapshot, Breaker, CivilDate, ContractSpec, Instrument, Reason, Session, Specs,
};

fn name(symbol: &str) -> Instrument {
    Instrument::new(symbol)
}

fn equity(symbols: &[&str]) -> Specs {
    Specs::new(
        symbols
            .iter()
            .map(|symbol| (name(symbol), ContractSpec::equity())),
    )
}

fn book(nav: f64, cash: f64, positions: &[(&str, f64)], prices: &[(&str, f64)]) -> AccountSnapshot {
    AccountSnapshot::new(
        nav,
        cash,
        positions
            .iter()
            .map(|(symbol, quantity)| (name(symbol), *quantity)),
        prices.iter().map(|(symbol, price)| (name(symbol), *price)),
    )
    .expect("snapshot validates")
}

const fn session(index: u32, month: u8, day: u8) -> Session {
    Session {
        index,
        date: CivilDate {
            year: 2026,
            month,
            day,
        },
    }
}

fn path_of(len: usize, drift: f64) -> Vec<f64> {
    (0..len)
        .map(|t| {
            let x = f64::from(u32::try_from(t).unwrap_or(u32::MAX));
            100.0 * 0.02f64.mul_add((x * 0.37).sin(), drift * x).exp()
        })
        .collect()
}

fn step<'a>(
    machine: &mut Machine,
    index: u32,
    month: u8,
    day: u8,
    account: &'a AccountSnapshot,
    tapes: &'a [Tape<'a>],
) -> machine::Report {
    machine
        .step(&StepRequest {
            session: session(index, month, day),
            next_session: None,
            account,
            tapes,
            pending: &[],
        })
        .expect("session applies")
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("state-snap-{}-{n}", std::process::id()));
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

fn fresh() -> (Scratch, Specs, Vec<Instrument>, Machine) {
    let universe = vec![name("AAA")];
    let specs = equity(&["AAA"]);
    let machine = Machine::conservative(specs.clone(), universe.clone());
    (Scratch::new(), specs, universe, machine)
}

const fn idle() -> Unsent {
    Unsent {
        reason: None,
        orders: Vec::new(),
        approval: Approval::None,
    }
}

fn snap(dir: &Path) -> PathBuf {
    dir.join(SNAPSHOT_NAME)
}

/// Corrupt input is an error, the bytes stay, and no machine comes back.
fn assert_rejected(
    dir: &Path,
    specs: &Specs,
    universe: &[Instrument],
    before: &[u8],
    expected: Corrupt,
) {
    match load(dir, specs.clone(), universe.iter().cloned()) {
        Ok(None) => panic!("corrupt file was treated as a first start"),
        Ok(Some(_)) => panic!("corrupt file produced a machine"),
        Err(SnapshotError::Corrupt(corrupt)) => {
            assert_eq!(corrupt, expected, "wrong fault: {corrupt}");
        }
        Err(error) => panic!("unexpected {error}"),
    }
    assert_eq!(fs::read(snap(dir)).expect("file remains"), before);
}

#[test]
fn a_missing_file_is_a_first_start_and_a_temp_file_is_not_a_snapshot() {
    let universe = vec![name("AAA")];
    let specs = equity(&["AAA"]);
    let empty = Scratch::new();
    assert!(
        load(empty.path(), specs.clone(), universe.clone())
            .expect("missing file")
            .is_none()
    );
    assert!(!snap(empty.path()).exists());

    let crashed = Scratch::new();
    fs::write(crashed.path().join("state.snap.tmp"), "version 1\n").expect("tmp");
    assert!(
        load(crashed.path(), specs, universe)
            .expect("tmp is not the snapshot")
            .is_none()
    );
}

#[test]
fn a_fresh_machine_round_trips_and_the_temp_file_is_renamed_away() {
    let (dir, specs, universe, machine) = fresh();
    let unsent = idle();
    save(dir.path(), &machine, &unsent).expect("fresh save");
    assert!(!dir.path().join("state.snap.tmp").exists());
    let first = fs::read(snap(dir.path())).expect("snap");

    let loaded = load(dir.path(), specs, universe)
        .expect("fresh file")
        .expect("present");
    assert_eq!(loaded.machine.export().index, None);
    assert_eq!(loaded.machine.peak_nav().to_bits(), 0.0_f64.to_bits());
    assert_eq!(loaded.machine.breaker(), Breaker::Armed);
    assert!(loaded.machine.export().regimes.is_empty());
    assert_eq!(loaded.machine.admitted(), machine.admitted());
    assert_eq!(loaded.unsent, unsent);

    let again = Scratch::new();
    save(again.path(), &loaded.machine, &loaded.unsent).expect("second save");
    assert_eq!(fs::read(snap(again.path())).expect("second snap"), first);
}

struct BreakerCase {
    specs: Specs,
    universe: Vec<Instrument>,
    machine: Machine,
    unsent: Unsent,
    closes: Vec<f64>,
    open: AccountSnapshot,
}

fn breaker_case() -> BreakerCase {
    let universe = vec![name("AAA"), name("BBB")];
    let specs = equity(&["AAA", "BBB"]);
    let mut machine = Machine::conservative(specs.clone(), universe.clone());
    let closes = path_of(400, 0.002);
    let price = *closes.last().expect("tape");
    let aaa = universe[0].clone();
    let bbb = universe[1].clone();
    let tapes = [
        Tape {
            instrument: &aaa,
            closes: &closes,
        },
        Tape {
            instrument: &bbb,
            closes: &closes,
        },
    ];
    let nav = 1_000_000.0;
    let open = book(nav, nav, &[], &[("AAA", price), ("BBB", price)]);
    step(&mut machine, 0, 3, 2, &open, &tapes);
    machine.record_fill(nav * 0.25, nav);
    machine.record_fill(nav * 0.10, nav);

    let held = book(
        890_000.0,
        890_000.0,
        &[("AAA", 1.0)],
        &[("AAA", price), ("BBB", price)],
    );
    let tripped = step(&mut machine, 1, 3, 3, &held, &tapes);
    assert_eq!(tripped.decision.reason, Reason::Breaker);
    machine.record_submitted(Reason::Breaker);
    assert_eq!(machine.breaker(), Breaker::ExitPending);

    let mut proposal = SignalParams::standard();
    proposal.slow_lookback = 200;
    proposal.fast_lookback = 40;
    machine.offer(proposal).expect("inside the box");
    assert!(
        machine
            .export()
            .regimes
            .values()
            .any(|regime| *regime == Regime::Long)
    );

    let unsent = Unsent {
        reason: Some(Reason::Breaker),
        orders: tripped
            .orders
            .iter()
            .map(|order| UnsentOrder {
                instrument: order.instrument.clone(),
                side: order.side,
                quantity: order.quantity,
            })
            .collect(),
        approval: Approval::Pending,
    };
    assert!(
        !unsent.orders.is_empty(),
        "the flatten has to be in the file"
    );
    BreakerCase {
        specs,
        universe,
        machine,
        unsent,
        closes,
        open,
    }
}

#[test]
fn a_stepped_offered_breaker_round_trips_through_the_file() {
    let case = breaker_case();
    let aaa = case.universe[0].clone();
    let bbb = case.universe[1].clone();
    let tapes = [
        Tape {
            instrument: &aaa,
            closes: &case.closes,
        },
        Tape {
            instrument: &bbb,
            closes: &case.closes,
        },
    ];
    let dir = Scratch::new();
    save(dir.path(), &case.machine, &case.unsent).expect("save");
    let bytes = fs::read(snap(dir.path())).expect("snap");
    let loaded = load(dir.path(), case.specs, case.universe)
        .expect("load")
        .expect("present");

    assert_eq!(loaded.machine.admitted(), case.machine.admitted());
    assert_eq!(
        loaded.machine.admitted().params().target_vol.to_bits(),
        case.machine.admitted().params().target_vol.to_bits()
    );
    assert_eq!(loaded.machine.breaker(), Breaker::ExitPending);
    assert_eq!(
        loaded.machine.peak_nav().to_bits(),
        case.machine.peak_nav().to_bits()
    );
    let left = case.machine.export();
    let right = loaded.machine.export();
    assert_eq!(left.index, Some(1));
    assert_eq!(left.index, right.index);
    assert_eq!(left.regimes, right.regimes);
    assert_eq!(left.memory.previous_session, right.memory.previous_session);
    assert_eq!(left.memory.turnover_next, right.memory.turnover_next);
    assert_eq!(
        left.memory.turnover.map(f64::to_bits),
        right.memory.turnover.map(f64::to_bits)
    );
    assert_eq!(weight_bits(&left), weight_bits(&right));
    assert_eq!(loaded.unsent.reason, case.unsent.reason);
    assert_eq!(loaded.unsent.approval, Approval::Pending);
    assert_eq!(loaded.unsent.orders.len(), case.unsent.orders.len());
    for (loaded_order, original) in loaded.unsent.orders.iter().zip(&case.unsent.orders) {
        assert_eq!(loaded_order.instrument, original.instrument);
        assert_eq!(loaded_order.side, original.side);
        assert_eq!(loaded_order.quantity.to_bits(), original.quantity.to_bits());
    }

    let mut probe = loaded.machine.clone();
    let early = probe.step(&StepRequest {
        session: session(0, 3, 4),
        next_session: None,
        account: &case.open,
        tapes: &tapes,
        pending: &[],
    });
    assert_eq!(
        early.expect_err("not a fresh machine"),
        StepError::SessionOrder
    );
    probe
        .step(&StepRequest {
            session: session(2, 3, 4),
            next_session: None,
            account: &case.open,
            tapes: &tapes,
            pending: &[],
        })
        .expect("next index is 2");

    let rewritten = Scratch::new();
    save(rewritten.path(), &loaded.machine, &loaded.unsent).expect("rewrite");
    assert_eq!(fs::read(snap(rewritten.path())).expect("canonical"), bytes);
}

#[test]
fn a_restart_keeps_the_turnover_the_ring_adds_up_to() {
    let universe = vec![name("AAA")];
    let specs = equity(&["AAA"]);
    let mut machine = Machine::conservative(specs.clone(), universe.clone());
    let instrument = universe[0].clone();
    let nav = 1_000_000.0;
    let account = book(nav, nav, &[], &[("AAA", 100.0)]);
    let tapes = [Tape {
        instrument: &instrument,
        closes: &[100.0],
    }];
    step(&mut machine, 0, 3, 2, &account, &tapes);
    machine.record_fill(nav * 2.0, nav);

    let dir = Scratch::new();
    save(dir.path(), &machine, &idle()).expect("save");
    let mut loaded = load(dir.path(), specs, universe)
        .expect("load")
        .expect("present")
        .machine;
    let report = step(&mut loaded, 1, 4, 1, &account, &tapes);
    assert_eq!(report.decision.reason, Reason::TurnoverBudget);
}

#[test]
fn a_truncated_file_an_unknown_version_and_a_bad_coefficient_produce_no_machine() {
    let (dir, specs, universe, machine) = fresh();
    save(dir.path(), &machine, &idle()).expect("save");
    let text = fs::read_to_string(snap(dir.path())).expect("text");

    let truncated = Scratch::new();
    let lines: Vec<&str> = text.lines().collect();
    let half = lines[..lines.len() / 2].join("\n");
    fs::write(snap(truncated.path()), &half).expect("write");
    assert_rejected(
        truncated.path(),
        &specs,
        &universe,
        half.as_bytes(),
        Corrupt::Truncated,
    );

    let version = Scratch::new();
    let unknown = text.replacen("version 1\n", "version 2\n", 1);
    assert_ne!(unknown, text);
    fs::write(snap(version.path()), &unknown).expect("write");
    assert_rejected(
        version.path(),
        &specs,
        &universe,
        unknown.as_bytes(),
        Corrupt::Version,
    );

    let coefficient = Scratch::new();
    let outside = text.replacen("admitted slow 126\n", "admitted slow 10\n", 1);
    assert_ne!(outside, text);
    fs::write(snap(coefficient.path()), &outside).expect("write");
    assert_rejected(
        coefficient.path(),
        &specs,
        &universe,
        outside.as_bytes(),
        Corrupt::Coefficients,
    );
}

#[test]
fn a_nan_peak_and_a_hand_edited_turnover_slot_produce_no_machine() {
    let (dir, specs, universe, machine) = fresh();
    save(dir.path(), &machine, &idle()).expect("save");
    let text = fs::read_to_string(snap(dir.path())).expect("text");

    let nan_dir = Scratch::new();
    let nan = format!("{:016x}", f64::NAN.to_bits());
    let nan_peak = text.replacen("peak 0000000000000000\n", &format!("peak {nan}\n"), 1);
    assert_ne!(nan_peak, text);
    fs::write(snap(nan_dir.path()), &nan_peak).expect("write");
    assert_rejected(
        nan_dir.path(),
        &specs,
        &universe,
        nan_peak.as_bytes(),
        Corrupt::Peak,
    );

    // The file has no sum. The sum is the ring, so the way to forge one is to
    // edit a slot. A negative contribution is not a slot the ring can hold.
    let edited = Scratch::new();
    let negative = format!("{:016x}", (-1.0_f64).to_bits());
    let forged = text.replacen(
        "turnover 0000000000000000",
        &format!("turnover {negative}"),
        1,
    );
    assert_ne!(forged, text);
    fs::write(snap(edited.path()), &forged).expect("write");
    assert_rejected(
        edited.path(),
        &specs,
        &universe,
        forged.as_bytes(),
        Corrupt::Turnover,
    );
}

#[test]
fn bytes_after_end_and_weights_out_of_symbol_order_are_corrupt() {
    let (dir, specs, universe, machine) = fresh();
    save(dir.path(), &machine, &idle()).expect("save");
    let text = fs::read_to_string(snap(dir.path())).expect("text");
    let trailing_dir = Scratch::new();
    let trailing = format!("{text}x");
    fs::write(snap(trailing_dir.path()), &trailing).expect("write");
    assert_rejected(
        trailing_dir.path(),
        &specs,
        &universe,
        trailing.as_bytes(),
        Corrupt::Trailing,
    );

    let tripped = tripped_text();
    let swapped = swap_weight_lines(&tripped.text);
    let copy = Scratch::new();
    fs::write(snap(copy.path()), &swapped).expect("write");
    assert_rejected(
        copy.path(),
        &tripped.specs,
        &tripped.universe,
        swapped.as_bytes(),
        Corrupt::Record,
    );
}

#[test]
fn approval_none_with_orders_is_corrupt_and_a_spaced_symbol_is_not_written() {
    let tripped = tripped_text();
    assert!(
        tripped.text.contains("approval pending\n"),
        "the fixture's approval line moved"
    );
    let lied = tripped
        .text
        .replace("approval pending\n", "approval none\n");
    let copy = Scratch::new();
    fs::write(snap(copy.path()), &lied).expect("write");
    assert_rejected(
        copy.path(),
        &tripped.specs,
        &tripped.universe,
        lied.as_bytes(),
        Corrupt::Approval,
    );

    let symbol = name("A A");
    let specs = Specs::new([(symbol.clone(), ContractSpec::equity())]);
    let mut machine = Machine::conservative(specs, [symbol.clone()]);
    let account = book(1_000_000.0, 1_000_000.0, &[], &[("A A", 100.0)]);
    machine
        .step(&StepRequest {
            session: session(0, 3, 2),
            next_session: None,
            account: &account,
            tapes: &[Tape {
                instrument: &symbol,
                closes: &[100.0],
            }],
            pending: &[],
        })
        .expect("a space in the name is still a session");
    let dir = Scratch::new();
    let error = save(
        dir.path(),
        &machine,
        &Unsent {
            reason: Some(Reason::Initial),
            orders: Vec::new(),
            approval: Approval::None,
        },
    )
    .expect_err("whitespace is a save error");
    assert!(matches!(error, SnapshotError::Symbol));
    assert!(!snap(dir.path()).exists());
    assert!(!dir.path().join("state.snap.tmp").exists());
}

struct Tripped {
    specs: Specs,
    universe: Vec<Instrument>,
    text: String,
}

fn tripped_text() -> Tripped {
    let universe = vec![name("AAA"), name("BBB")];
    let specs = equity(&["AAA", "BBB"]);
    let mut machine = Machine::conservative(specs.clone(), universe.clone());
    let closes = path_of(400, 0.002);
    let price = *closes.last().expect("tape");
    let aaa = universe[0].clone();
    let bbb = universe[1].clone();
    let tapes = [
        Tape {
            instrument: &aaa,
            closes: &closes,
        },
        Tape {
            instrument: &bbb,
            closes: &closes,
        },
    ];
    let open = book(
        1_000_000.0,
        1_000_000.0,
        &[],
        &[("AAA", price), ("BBB", price)],
    );
    step(&mut machine, 0, 3, 2, &open, &tapes);
    let held = book(
        890_000.0,
        890_000.0,
        &[("AAA", 1.0)],
        &[("AAA", price), ("BBB", price)],
    );
    let report = step(&mut machine, 1, 3, 3, &held, &tapes);
    let unsent = Unsent {
        reason: Some(report.decision.reason),
        orders: report
            .orders
            .iter()
            .map(|order| UnsentOrder {
                instrument: order.instrument.clone(),
                side: order.side,
                quantity: order.quantity,
            })
            .collect(),
        approval: Approval::Pending,
    };
    let dir = Scratch::new();
    save(dir.path(), &machine, &unsent).expect("fixture");
    let text = fs::read_to_string(snap(dir.path())).expect("text");
    assert!(
        text.lines()
            .filter(|line| line.starts_with("weight "))
            .count()
            >= 2,
        "swapping weights needs two names"
    );
    Tripped {
        specs,
        universe,
        text,
    }
}

fn swap_weight_lines(text: &str) -> String {
    let mut lines: Vec<&str> = text.lines().collect();
    let weights: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("weight "))
        .map(|(index, _)| index)
        .collect();
    lines.swap(weights[0], weights[1]);
    let mut out = lines.join("\n");
    if text.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn weight_bits(state: &machine::MachineState) -> Option<Vec<(String, u64)>> {
    state.memory.previous_target.as_ref().map(|book| {
        book.iter()
            .map(|(instrument, weight)| (instrument.as_str().to_owned(), weight.to_bits()))
            .collect()
    })
}
