// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use driver::{
    Approval, Corrupt, FillBaseline, LiveIntent, SNAPSHOT_NAME, SnapshotError, Unsent, UnsentOrder,
    load, save,
};
use machine::{Machine, StepError, StepRequest, Tape};
use signal::{Regime, SignalParams};
use trading_core::{
    AccountSnapshot, Breaker, CivilDate, ContractSpec, Instrument, Intent, OrderTag, Reason,
    Session, Specs, TargetWeights,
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

#[test]
fn only_an_absent_file_is_a_first_start_and_a_directory_is_not_one() {
    let universe = vec![name("AAA")];
    let specs = equity(&["AAA"]);

    // A directory in the snapshot's place exists and cannot be read as text.
    // It is not a missing file, so the caller gets an error and no machine.
    let blocked = Scratch::new();
    fs::create_dir(blocked.path().join(SNAPSHOT_NAME))
        .expect("directory stands where the file goes");
    match load(blocked.path(), specs, universe) {
        Err(SnapshotError::Io(error)) => {
            assert_ne!(
                error.kind(),
                std::io::ErrorKind::NotFound,
                "the directory is there, so the failure is not absence"
            );
        }
        Err(error) => panic!("unexpected {error}"),
        Ok(None) => panic!("a directory was treated as a first start"),
        Ok(Some(_)) => panic!("a directory produced a machine"),
    }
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

/// A refused save leaves no snapshot and no temp file behind.
fn assert_not_written(dir: &Path, error: SnapshotError, expected: Corrupt) {
    match error {
        SnapshotError::Corrupt(corrupt) => {
            assert_eq!(corrupt, expected, "wrong fault: {corrupt}");
        }
        error => panic!("unexpected {error}"),
    }
    assert!(!snap(dir).exists(), "nothing was written");
    assert!(!dir.join("state.snap.tmp").exists(), "no temp file");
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
    save(dir.path(), &machine, &unsent, None).expect("fresh save");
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
    save(again.path(), &loaded.machine, &loaded.unsent, None).expect("second save");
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
    save(dir.path(), &case.machine, &case.unsent, None).expect("save");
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
    save(rewritten.path(), &loaded.machine, &loaded.unsent, None).expect("rewrite");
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
    save(dir.path(), &machine, &idle(), None).expect("save");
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
    save(dir.path(), &machine, &idle(), None).expect("save");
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
    let unknown = text.replacen("version 2\n", "version 3\n", 1);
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
    save(dir.path(), &machine, &idle(), None).expect("save");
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
    save(dir.path(), &machine, &idle(), None).expect("save");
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
    let swapped = swap_lines(&tripped.text, &["weight AAA ", "weight BBB "]);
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
        None,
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
    save(dir.path(), &machine, &unsent, None).expect("fixture");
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

fn weight_bits(state: &machine::MachineState) -> Option<Vec<(String, u64)>> {
    state.memory.previous_target.as_ref().map(|book| {
        book.iter()
            .map(|(instrument, weight)| (instrument.as_str().to_owned(), weight.to_bits()))
            .collect()
    })
}

/// A target book of `AAA` and `BBB`, and an intent that placed two tags.
fn live_intent() -> LiveIntent {
    let weights =
        TargetWeights::new([(name("AAA"), 0.25), (name("BBB"), 0.5)]).expect("finite weights");
    let mut intent = Intent::begin(weights);
    intent.record_submitted([OrderTag::new(0), OrderTag::new(7)]);
    LiveIntent {
        intent,
        baselines: BTreeMap::from([
            (
                OrderTag::new(0),
                FillBaseline {
                    shares: 120,
                    price: 101.25,
                },
            ),
            (
                OrderTag::new(7),
                FillBaseline {
                    shares: 40,
                    price: 99.5,
                },
            ),
        ]),
    }
}

/// A machine one session past the first, so a placed tag is legal.
fn stepped_machine(specs: &Specs, universe: &[Instrument]) -> Machine {
    let mut machine = Machine::conservative(specs.clone(), universe.iter().cloned());
    let account = book(10.0, 10.0, &[], &[("AAA", 100.0), ("BBB", 100.0)]);
    let closes = [100.0];
    let tapes: Vec<Tape<'_>> = universe
        .iter()
        .map(|instrument| Tape {
            instrument,
            closes: &closes,
        })
        .collect();
    step(&mut machine, 0, 3, 2, &account, &tapes);
    machine
}

/// The version-2 file a live intent produces, for tests that edit a line.
///
/// The machine is stepped first, because a tag exists only after a session and
/// the decoder refuses one before the first session.
fn live_text(live: &LiveIntent, specs: &Specs, universe: &[Instrument]) -> (Scratch, String) {
    let dir = Scratch::new();
    let machine = stepped_machine(specs, universe);
    save(dir.path(), &machine, &idle(), Some(live)).expect("live save");
    let text = fs::read_to_string(snap(dir.path())).expect("text");
    (dir, text)
}

/// Replace the only line with this prefix, which keeps the rest in order.
fn replace_line(text: &str, prefix: &str, replacement: &str) -> String {
    let mut lines: Vec<&str> = text.lines().collect();
    let index = lines
        .iter()
        .position(|line| line.starts_with(prefix))
        .expect("line to replace");
    lines[index] = replacement;
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Insert a line after the first line with this prefix.
fn insert_after(text: &str, prefix: &str, line: &str) -> String {
    let mut lines: Vec<&str> = text.lines().collect();
    let index = lines
        .iter()
        .position(|candidate| candidate.starts_with(prefix))
        .expect("line to follow");
    lines.insert(index + 1, line);
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

#[test]
fn a_version_two_intent_round_trips_with_its_tags_and_baselines() {
    let live = live_intent();
    let universe = vec![name("AAA"), name("BBB")];
    let specs = equity(&["AAA", "BBB"]);
    let (dir, text) = live_text(&live, &specs, &universe);
    assert!(text.starts_with("version 2\n"), "the file is version 2");
    assert!(text.contains("\nintent 2\n"), "two target weights");
    assert!(text.contains("\nintent-tag 0\nintent-tag 7\n"));
    assert!(text.contains("\nbaseline 0 120 "));
    assert!(text.contains("\nbaseline 7 40 "));

    let loaded = load(dir.path(), specs, universe)
        .expect("load")
        .expect("present")
        .live
        .expect("the intent is in the file");
    assert_eq!(loaded.intent, live.intent);
    assert_eq!(loaded.baselines.len(), 2);
    let first = loaded.baselines.get(&OrderTag::new(0)).expect("first tag");
    assert_eq!(first.shares, 120);
    assert_eq!(first.price.to_bits(), 101.25_f64.to_bits());
}

#[test]
fn a_version_one_file_loads_with_no_intent_and_no_baselines() {
    let (dir, specs, universe, machine) = fresh();
    save(dir.path(), &machine, &idle(), None).expect("version-2 save");
    let text = fs::read_to_string(snap(dir.path())).expect("text");
    let without_intent: String = text
        .replacen("version 2\n", "version 1\n", 1)
        .lines()
        .filter(|line| *line != "intent none")
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let old = Scratch::new();
    fs::write(snap(old.path()), &without_intent).expect("write");

    let loaded = load(old.path(), specs, universe)
        .expect("a version-1 file still loads")
        .expect("present");
    assert!(loaded.live.is_none(), "a version-1 file has no intent");
    assert_eq!(loaded.unsent, idle());
}

#[test]
fn a_zero_priced_baseline_with_shares_produces_no_machine() {
    // A baseline with shares carries the price they filled at. An older writer
    // accepted a zero average and could persist `shares 200, price 0.0`, and
    // loading it would book the whole cumulative notional on the next reading
    // instead of the increment. No writer of this version produces it, so the
    // load refuses it rather than trusting a value nothing can price.
    let live = live_intent();
    let universe = vec![name("AAA"), name("BBB")];
    let specs = equity(&["AAA", "BBB"]);
    let (_dir, text) = live_text(&live, &specs, &universe);
    let zero_priced = replace_line(&text, "baseline 0 ", "baseline 0 120 0000000000000000");
    let dir = Scratch::new();
    fs::write(snap(dir.path()), &zero_priced).expect("write");
    assert_rejected(
        dir.path(),
        &specs,
        &universe,
        zero_priced.as_bytes(),
        Corrupt::Float,
    );
}

#[test]
fn a_baseline_that_went_backwards_produces_no_machine() {
    let live = live_intent();
    let universe = vec![name("AAA"), name("BBB")];
    let specs = equity(&["AAA", "BBB"]);
    let (_dir, text) = live_text(&live, &specs, &universe);
    let backwards = insert_after(&text, "baseline 0 ", "baseline 0 119 4024000000000000");
    let dir = Scratch::new();
    fs::write(snap(dir.path()), &backwards).expect("write");
    assert_rejected(
        dir.path(),
        &specs,
        &universe,
        backwards.as_bytes(),
        Corrupt::Baseline,
    );
}

#[test]
fn a_bad_intent_section_produces_no_machine() {
    let live = live_intent();
    let universe = vec![name("AAA"), name("BBB")];
    let specs = equity(&["AAA", "BBB"]);
    let (_dir, text) = live_text(&live, &specs, &universe);

    let nan = format!("{:016x}", f64::NAN.to_bits());
    let cases: [(String, Corrupt); 17] = [
        // A duplicate tag, a tag with no id, and a non-canonical tag.
        (
            insert_after(&text, "intent-tag 0", "intent-tag 0"),
            Corrupt::Record,
        ),
        (
            replace_line(&text, "intent-tag 7", "intent-tag"),
            Corrupt::Record,
        ),
        (
            replace_line(&text, "intent-tag 7", "intent-tag 07"),
            Corrupt::Integer,
        ),
        (
            replace_line(&text, "intent-tag 7", "intent-tag seven"),
            Corrupt::Integer,
        ),
        // A baseline for a tag the intent does not hold, and one out of order.
        (
            insert_after(&text, "baseline 0 ", "baseline 9 5 4024000000000000"),
            Corrupt::Record,
        ),
        (
            insert_after(&text, "baseline 7 ", "baseline 0 5 4024000000000000"),
            Corrupt::Record,
        ),
        // A repeat for one tag, equal or higher: a duplicate line, not a fill
        // that moved.
        (
            insert_after(&text, "baseline 0 ", "baseline 0 120 4024000000000000"),
            Corrupt::Record,
        ),
        (
            insert_after(&text, "baseline 0 ", "baseline 0 121 4024000000000000"),
            Corrupt::Record,
        ),
        // A non-canonical share count, a bad float, a NaN price, and a negative
        // price.
        (
            replace_line(&text, "baseline 7 40 ", "baseline 7 040 0000000000000000"),
            Corrupt::Integer,
        ),
        (
            replace_line(&text, "baseline 7 40 ", "baseline 7 40 zzzz"),
            Corrupt::Float,
        ),
        (
            replace_line(&text, "baseline 7 40 ", &format!("baseline 7 40 {nan}")),
            Corrupt::Float,
        ),
        (
            replace_line(
                &text,
                "baseline 7 40 ",
                &format!("baseline 7 40 {:016x}", (-1.0_f64).to_bits()),
            ),
            Corrupt::Float,
        ),
        // A zero-share baseline is the one case `baseline_ok` cannot judge by
        // its own price rule, because the zero-share arm short-circuits it. The
        // price still has to be a float, so these two reach `price_ok` itself.
        (
            replace_line(&text, "baseline 0 120 ", &format!("baseline 0 0 {nan}")),
            Corrupt::Float,
        ),
        (
            replace_line(
                &text,
                "baseline 0 120 ",
                &format!("baseline 0 0 {:016x}", (-1.0_f64).to_bits()),
            ),
            Corrupt::Float,
        ),
        // A weight outside the box.
        (
            replace_line(
                &text,
                "weight AAA ",
                &format!("weight AAA {:016x}", 11.0_f64.to_bits()),
            ),
            Corrupt::Weight,
        ),
        // The intent's own symbol order, before and after a duplicate.
        (
            swap_lines(&text, &["weight AAA ", "weight BBB "]),
            Corrupt::Record,
        ),
        (
            replace_line(
                &text,
                "weight BBB ",
                text.lines()
                    .find(|line| line.starts_with("weight AAA "))
                    .expect("the AAA weight"),
            ),
            Corrupt::Record,
        ),
    ];
    for (case, corrupt) in &cases {
        let dir = Scratch::new();
        fs::write(snap(dir.path()), case).expect("write");
        assert_rejected(dir.path(), &specs, &universe, case.as_bytes(), *corrupt);
    }
}

/// Swap the two whole lines whose prefixes are given, so both stay well formed.
fn swap_lines(text: &str, prefixes: &[&str; 2]) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let first = lines
        .iter()
        .position(|line| line.starts_with(prefixes[0]))
        .expect("the first line");
    let second = lines
        .iter()
        .position(|line| line.starts_with(prefixes[1]))
        .expect("the second line");
    lines.swap(first, second);
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

#[test]
fn a_malformed_intent_header_produces_no_machine() {
    let (dir, specs, universe, machine) = fresh();
    save(dir.path(), &machine, &idle(), None).expect("save");
    let text = fs::read_to_string(snap(dir.path())).expect("text");
    assert!(text.contains("\nintent none\n"), "the fixture shape moved");

    // The header is the only defect: no count, and a token after `none`.
    for header in ["intent", "intent none extra"] {
        let broken = replace_line(&text, "intent none", header);
        let dir = Scratch::new();
        fs::write(snap(dir.path()), &broken).expect("write");
        assert_rejected(
            dir.path(),
            &specs,
            &universe,
            broken.as_bytes(),
            Corrupt::Record,
        );
    }
}

#[test]
fn a_tag_before_any_session_produces_no_machine() {
    let live = live_intent();
    let universe = vec![name("AAA"), name("BBB")];
    let specs = equity(&["AAA", "BBB"]);
    let (_dir, text) = live_text(&live, &specs, &universe);
    // A fresh machine's index is `none`, so the tag has no session that placed
    // it. The trailer already refuses this for an order; the intent matches.
    let fresh = replace_line(&text, "index 0", "index none");
    let dir = Scratch::new();
    fs::write(snap(dir.path()), &fresh).expect("write");
    assert_rejected(
        dir.path(),
        &specs,
        &universe,
        fresh.as_bytes(),
        Corrupt::Tag,
    );
}

#[test]
fn a_baseline_for_an_unheld_tag_that_sorts_last_produces_no_machine() {
    // One held tag, so a trailing baseline can only be refused by the
    // held-tag check and never by the ordering check.
    let weights = TargetWeights::new([(name("AAA"), 0.25)]).expect("finite weights");
    let mut intent = Intent::begin(weights);
    intent.record_submitted([OrderTag::new(0)]);
    let live = LiveIntent {
        intent,
        baselines: BTreeMap::from([(
            OrderTag::new(0),
            FillBaseline {
                shares: 5,
                price: 10.0,
            },
        )]),
    };
    let universe = vec![name("AAA")];
    let specs = equity(&["AAA"]);
    let (_dir, text) = live_text(&live, &specs, &universe);
    // The encoder refuses this baseline, so the file is hand-edited.
    let tail = insert_after(&text, "baseline 0 ", "baseline 9 5 4024000000000000");
    let dir = Scratch::new();
    fs::write(snap(dir.path()), &tail).expect("write");
    assert_rejected(
        dir.path(),
        &specs,
        &universe,
        tail.as_bytes(),
        Corrupt::Record,
    );
}

#[test]
fn zero_shares_with_a_zero_price_round_trips() {
    let weights = TargetWeights::new([(name("AAA"), 0.25)]).expect("finite weights");
    let mut intent = Intent::begin(weights);
    intent.record_submitted([OrderTag::new(3)]);
    let live = LiveIntent {
        intent,
        baselines: BTreeMap::from([(
            OrderTag::new(3),
            FillBaseline {
                shares: 0,
                price: 0.0,
            },
        )]),
    };
    let universe = vec![name("AAA")];
    let specs = equity(&["AAA"]);
    let (dir, text) = live_text(&live, &specs, &universe);
    assert!(text.contains("\nbaseline 3 0 0000000000000000\n"));
    let loaded = load(dir.path(), specs, universe)
        .expect("load")
        .expect("present")
        .live
        .expect("the intent is in the file");
    assert_eq!(
        loaded.baselines.get(&OrderTag::new(3)),
        Some(&FillBaseline {
            shares: 0,
            price: 0.0
        })
    );
}

#[test]
fn a_truncated_intent_section_is_a_corrupt_record() {
    let live = live_intent();
    let universe = vec![name("AAA"), name("BBB")];
    let specs = equity(&["AAA", "BBB"]);
    let (_dir, text) = live_text(&live, &specs, &universe);

    // `intent 2` with one weight line, then `reason`: the weight count still
    // promises a line the section does not hold.
    let one_weight: Vec<&str> = text
        .lines()
        .filter(|line| !line.starts_with("weight BBB "))
        .collect();
    let one_weight = one_weight.join("\n") + "\n";
    let dir = Scratch::new();
    fs::write(snap(dir.path()), &one_weight).expect("write");
    assert_rejected(
        dir.path(),
        &specs,
        &universe,
        one_weight.as_bytes(),
        Corrupt::Record,
    );

    // The file ends inside the block, so the count cannot be met at all.
    let short: Vec<&str> = text
        .lines()
        .take_while(|line| !line.starts_with("weight AAA "))
        .collect();
    let short = short.join("\n") + "\n";
    let dir = Scratch::new();
    fs::write(snap(dir.path()), &short).expect("write");
    assert_rejected(
        dir.path(),
        &specs,
        &universe,
        short.as_bytes(),
        Corrupt::Truncated,
    );
}

#[test]
fn a_saved_intent_with_a_duplicate_tag_or_an_unknown_baseline_is_not_written() {
    let universe = vec![name("AAA")];
    let specs = equity(&["AAA"]);
    let machine = stepped_machine(&specs, &universe);
    let weights = TargetWeights::new([(name("AAA"), 0.25)]).expect("finite weights");

    let mut twice = Intent::begin(weights.clone());
    twice.record_submitted([OrderTag::new(1), OrderTag::new(1)]);
    let dup = LiveIntent {
        intent: twice,
        baselines: BTreeMap::new(),
    };
    let mut placed = Intent::begin(weights);
    placed.record_submitted([OrderTag::new(1)]);
    let unknown = LiveIntent {
        intent: placed,
        baselines: BTreeMap::from([(
            OrderTag::new(2),
            FillBaseline {
                shares: 1,
                price: 1.0,
            },
        )]),
    };

    for live in [&dup, &unknown] {
        let dir = Scratch::new();
        let error = save(dir.path(), &machine, &idle(), Some(live)).expect_err("a bad intent");
        assert_not_written(dir.path(), error, Corrupt::Record);
    }
}

#[test]
fn a_saved_baseline_price_must_be_finite_and_nonnegative() {
    let universe = vec![name("AAA")];
    let specs = equity(&["AAA"]);
    let machine = stepped_machine(&specs, &universe);
    let mut intent = Intent::begin(TargetWeights::new([(name("AAA"), 0.25)]).expect("finite"));
    intent.record_submitted([OrderTag::new(1)]);

    for price in [f64::NAN, -3.0] {
        let live = LiveIntent {
            intent: intent.clone(),
            baselines: BTreeMap::from([(OrderTag::new(1), FillBaseline { shares: 1, price })]),
        };
        let dir = Scratch::new();
        let error = save(dir.path(), &machine, &idle(), Some(&live)).expect_err("a bad price");
        assert_not_written(dir.path(), error, Corrupt::Float);
    }

    // A zero price is allowed: a tag baselined at zero shares carries one.
    let zero = LiveIntent {
        intent,
        baselines: BTreeMap::from([(
            OrderTag::new(1),
            FillBaseline {
                shares: 0,
                price: 0.0,
            },
        )]),
    };
    let dir = Scratch::new();
    save(dir.path(), &machine, &idle(), Some(&zero)).expect("a zero price saves");
    assert!(snap(dir.path()).exists(), "the file was written");
}

#[test]
fn a_saved_tag_before_any_session_or_on_a_spaced_symbol_is_not_written() {
    let specs = equity(&["AAA"]);

    // A fresh machine with a placed tag is the writer's half of the same rule
    // the decoder applies: a tag exists only after a session placed one.
    let fresh = Machine::conservative(specs.clone(), [name("AAA")]);
    let mut tagged = Intent::begin(TargetWeights::new([(name("AAA"), 0.25)]).expect("finite"));
    tagged.record_submitted([OrderTag::new(1)]);
    let before_session = LiveIntent {
        intent: tagged,
        baselines: BTreeMap::new(),
    };
    let dir = Scratch::new();
    let error = save(dir.path(), &fresh, &idle(), Some(&before_session))
        .expect_err("a tag needs a session");
    assert_not_written(dir.path(), error, Corrupt::Tag);

    let machine = stepped_machine(&specs, &[name("AAA")]);
    let spaced_weights = TargetWeights::new([(name("A A"), 0.25)]).expect("finite weights");
    let mut spaced_intent = Intent::begin(spaced_weights);
    spaced_intent.record_submitted([OrderTag::new(1)]);
    let spaced = LiveIntent {
        intent: spaced_intent,
        baselines: BTreeMap::new(),
    };
    let dir = Scratch::new();
    let error =
        save(dir.path(), &machine, &idle(), Some(&spaced)).expect_err("whitespace is a save error");
    assert!(matches!(error, SnapshotError::Symbol));
    assert!(!snap(dir.path()).exists());
    assert!(!dir.path().join("state.snap.tmp").exists());
}

#[test]
fn an_intent_none_and_an_empty_intent_are_different_shapes() {
    // Every fresh file and every file after `Done` writes `intent none`.
    let (dir, specs, universe, machine) = fresh();
    save(dir.path(), &machine, &idle(), None).expect("save");
    let text = fs::read_to_string(snap(dir.path())).expect("text");
    assert!(text.contains("\nintent none\n"));
    let loaded = load(dir.path(), specs.clone(), universe.clone())
        .expect("load")
        .expect("present");
    assert!(loaded.live.is_none(), "`intent none` is no intent");

    // An empty target book with no tags is a live intent, written `intent 0`.
    let empty = LiveIntent {
        intent: Intent::begin(TargetWeights::default()),
        baselines: BTreeMap::new(),
    };
    let dir = Scratch::new();
    save(dir.path(), &machine, &idle(), Some(&empty)).expect("save");
    let text = fs::read_to_string(snap(dir.path())).expect("text");
    assert!(text.contains("\nintent 0\n"));
    let loaded = load(dir.path(), specs, universe)
        .expect("load")
        .expect("present")
        .live
        .expect("an empty intent is still an intent");
    assert!(loaded.intent.tags().is_empty(), "no tag");
    assert_eq!(loaded.intent.weights(), &TargetWeights::default());
}
