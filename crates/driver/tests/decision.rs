// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! A session's orders are held until a person approves them, and the approval
//! is a field of the same file the machine state is renamed into.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use driver::{
    Approval, Decision, DecisionError, SNAPSHOT_NAME, Unsent, UnsentOrder, decide, load, save,
};
use machine::{Machine, StepRequest, Tape};
use trading_core::{AccountSnapshot, CivilDate, ContractSpec, Instrument, Session, Side, Specs};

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
        let path = std::env::temp_dir().join(format!("decision-{}-{n}", std::process::id()));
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

fn snap(dir: &Path) -> PathBuf {
    dir.join(SNAPSHOT_NAME)
}

/// `load` again, with the startup config the fixture was built from.
fn reload(fix: &Fixture, dir: &Path) -> driver::Loaded {
    load(dir, fix.specs.clone(), fix.universe.clone())
        .expect("file loads")
        .expect("file is present")
}

/// One funded name and one rising tape, so session zero buys.
struct Fixture {
    specs: Specs,
    universe: Vec<Instrument>,
    closes: Vec<f64>,
    account: AccountSnapshot,
}

fn fixture() -> Fixture {
    let universe = vec![name("AAA")];
    let specs = equity(&["AAA"]);
    let closes = path_of(400, 0.002);
    let price = *closes.last().expect("tape");
    let account = book(1_000_000.0, 1_000_000.0, &[], &[("AAA", price)]);
    Fixture {
        specs,
        universe,
        closes,
        account,
    }
}

fn order_of(unsent: &Unsent) -> UnsentOrder {
    let [order] = unsent.orders.as_slice() else {
        panic!(
            "the fixture has to leave exactly one order, not {}",
            unsent.orders.len()
        );
    };
    order.clone()
}

#[test]
fn a_pending_buy_survives_a_restart_and_releases_nothing() {
    let fix = fixture();
    let aaa = fix.universe[0].clone();
    let tapes = [Tape {
        instrument: &aaa,
        closes: &fix.closes,
    }];
    let mut machine = Machine::conservative(fix.specs.clone(), fix.universe.clone());
    let report = step(&mut machine, 0, 3, 2, &fix.account, &tapes);
    let unsent = Unsent::pending(&report);
    assert_eq!(unsent.approval, Approval::Pending);
    assert_eq!(unsent.orders.len(), 1);

    let dir = Scratch::new();
    save(dir.path(), &machine, &unsent, None).expect("save before the person answers");

    // No decision yet, and the process came back: nothing may be sent.
    let loaded = reload(&fix, dir.path());
    assert_eq!(loaded.unsent.approval, Approval::Pending);
    assert_eq!(loaded.unsent.orders, unsent.orders);
    assert_eq!(loaded.unsent.released(), []);
    let undecided = decide(&loaded, Decision::Undecided).expect("silence applies");
    assert_eq!(undecided.approval, Approval::Pending);
    assert_eq!(undecided.released(), []);
    let text = fs::read_to_string(snap(dir.path())).expect("text");
    assert!(
        text.contains("approval pending\n"),
        "silence writes nothing"
    );
    assert!(
        text.contains(&format!(
            "order buy AAA {:016x}\n",
            unsent.orders[0].quantity.to_bits()
        )),
        "the buy is still the one the file holds"
    );
    let again = reload(&fix, dir.path());
    assert_eq!(again.unsent.released(), []);
}

#[test]
fn approving_an_index_the_file_does_not_hold_is_refused() {
    let fix = fixture();
    let aaa = fix.universe[0].clone();
    let tapes = [Tape {
        instrument: &aaa,
        closes: &fix.closes,
    }];
    let mut machine = Machine::conservative(fix.specs.clone(), fix.universe.clone());
    let mut unsent = Unsent::pending(&step(&mut machine, 0, 3, 2, &fix.account, &tapes));
    for (index, month) in [(1_u32, 4_u8), (2, 5), (3, 6), (4, 7)] {
        unsent = Unsent::pending(&step(&mut machine, index, month, 1, &fix.account, &tapes));
    }
    assert!(!unsent.orders.is_empty(), "session 4 has to leave orders");

    let dir = Scratch::new();
    save(dir.path(), &machine, &unsent, None).expect("save");
    let loaded = reload(&fix, dir.path());
    assert_eq!(loaded.machine.export().index, Some(4));

    let refusal = decide(
        &loaded,
        Decision::Approve {
            index: 3,
            orders: unsent.orders,
        },
    )
    .expect_err("an older session is not the file's session");
    assert_eq!(
        refusal,
        DecisionError::Index {
            file: Some(4),
            named: 3,
        }
    );
    let after = reload(&fix, dir.path());
    assert_eq!(after.unsent.approval, Approval::Pending);
    assert_eq!(after.unsent.released(), []);
}

#[test]
fn approving_the_right_index_with_a_different_quantity_is_refused() {
    let fix = fixture();
    let aaa = fix.universe[0].clone();
    let tapes = [Tape {
        instrument: &aaa,
        closes: &fix.closes,
    }];
    let mut machine = Machine::conservative(fix.specs.clone(), fix.universe.clone());
    let unsent = Unsent::pending(&step(&mut machine, 0, 3, 2, &fix.account, &tapes));

    let dir = Scratch::new();
    save(dir.path(), &machine, &unsent, None).expect("save");
    let loaded = reload(&fix, dir.path());

    let mut resized = vec![order_of(&unsent)];
    resized[0].quantity *= 2.0;
    assert_eq!(
        decide(
            &loaded,
            Decision::Approve {
                index: 0,
                orders: resized,
            }
        ),
        Err(DecisionError::Orders)
    );
    // One bit is enough to make it a different list.
    let mut nudged = vec![order_of(&unsent)];
    nudged[0].quantity = f64::from_bits(nudged[0].quantity.to_bits() + 1);
    assert_eq!(
        decide(
            &loaded,
            Decision::Approve {
                index: 0,
                orders: nudged,
            }
        ),
        Err(DecisionError::Orders)
    );

    // The same size on the other side is a different order, not the one the
    // file holds.
    let mut flipped = vec![order_of(&unsent)];
    flipped[0].side = match flipped[0].side {
        Side::Buy => Side::Sell,
        Side::Sell => Side::Buy,
    };
    assert_eq!(
        decide(
            &loaded,
            Decision::Approve {
                index: 0,
                orders: flipped,
            }
        ),
        Err(DecisionError::Orders)
    );

    // As is another symbol at the same size.
    let mut renamed = vec![order_of(&unsent)];
    renamed[0].instrument = name("BBB");
    assert_eq!(
        decide(
            &loaded,
            Decision::Approve {
                index: 0,
                orders: renamed,
            }
        ),
        Err(DecisionError::Orders)
    );
    assert_eq!(loaded.unsent.released(), []);
}

#[test]
fn a_matching_approval_is_written_and_releases_the_batch() {
    let fix = fixture();
    let aaa = fix.universe[0].clone();
    let tapes = [Tape {
        instrument: &aaa,
        closes: &fix.closes,
    }];
    let mut machine = Machine::conservative(fix.specs.clone(), fix.universe.clone());
    let unsent = Unsent::pending(&step(&mut machine, 0, 3, 2, &fix.account, &tapes));

    let dir = Scratch::new();
    save(dir.path(), &machine, &unsent, None).expect("save");
    let loaded = reload(&fix, dir.path());

    let approved = decide(
        &loaded,
        Decision::Approve {
            index: 0,
            orders: unsent.orders.clone(),
        },
    )
    .expect("the file's own list approves");
    assert_eq!(approved.approval, Approval::Approved);
    assert_eq!(approved.released(), unsent.orders.as_slice());
    save(dir.path(), &machine, &approved, None).expect("the decision joins the machine rename");

    let reloaded = reload(&fix, dir.path());
    assert_eq!(reloaded.unsent.approval, Approval::Approved);
    assert_eq!(reloaded.unsent.released(), unsent.orders.as_slice());
}

#[test]
fn a_rejection_is_written_without_sending_and_the_next_session_still_runs() {
    let fix = fixture();
    let aaa = fix.universe[0].clone();
    let tapes = [Tape {
        instrument: &aaa,
        closes: &fix.closes,
    }];
    let mut machine = Machine::conservative(fix.specs.clone(), fix.universe.clone());
    let unsent = Unsent::pending(&step(&mut machine, 0, 3, 2, &fix.account, &tapes));

    let dir = Scratch::new();
    save(dir.path(), &machine, &unsent, None).expect("save");
    let loaded = reload(&fix, dir.path());

    let rejected = decide(&loaded, Decision::Reject { index: 0 }).expect("a rejection applies");
    assert_eq!(rejected.approval, Approval::Rejected);
    assert_eq!(rejected.orders, unsent.orders);
    assert_eq!(rejected.released(), []);
    save(dir.path(), &machine, &rejected, None).expect("the rejection joins the machine rename");

    let mut next = reload(&fix, dir.path());
    assert_eq!(next.unsent.approval, Approval::Rejected);
    assert_eq!(next.unsent.released(), []);
    assert_eq!(next.machine.export().index, Some(0));

    // A rejected batch does not park the session counter: the next one runs.
    let report = step(&mut next.machine, 1, 4, 1, &fix.account, &tapes);
    let pending = Unsent::pending(&report);
    assert_eq!(pending.approval, Approval::Pending);
    save(dir.path(), &next.machine, &pending, None).expect("the next session's batch");
    let reloaded = reload(&fix, dir.path());
    assert_eq!(reloaded.machine.export().index, Some(1));
    let approved = decide(
        &reloaded,
        Decision::Approve {
            index: 1,
            orders: reloaded.unsent.orders.clone(),
        },
    )
    .expect("the next session's own list approves");
    assert_eq!(approved.approval, Approval::Approved);
    assert_ne!(approved.released(), []);

    // A decided batch is not pending again, even at the same index.
    save(dir.path(), &next.machine, &approved, None).expect("the approval lands");
    let decided = reload(&fix, dir.path());
    assert_eq!(
        decide(&decided, Decision::Reject { index: 1 }),
        Err(DecisionError::Decided)
    );
}

#[test]
fn an_empty_batch_is_written_approval_none_and_asks_for_no_send() {
    let universe = vec![name("AAA")];
    let specs = equity(&["AAA"]);
    let mut machine = Machine::conservative(specs.clone(), universe.clone());
    let aaa = universe[0].clone();
    let flat_nav = book(10.0, 10.0, &[], &[("AAA", 100.0)]);
    let tapes = [Tape {
        instrument: &aaa,
        closes: &[100.0],
    }];
    let report = step(&mut machine, 0, 3, 2, &flat_nav, &tapes);
    assert!(report.orders.is_empty(), "the floor flattened the book");
    let unsent = Unsent::pending(&report);
    assert_eq!(unsent.approval, Approval::None);

    let dir = Scratch::new();
    save(dir.path(), &machine, &unsent, None).expect("an empty batch still persists");
    let text = fs::read_to_string(snap(dir.path())).expect("text");
    assert!(text.contains("approval none\n"), "the file says none");
    assert!(text.contains("index 0\n"), "the machine still stepped");

    let loaded = load(dir.path(), specs, universe)
        .expect("load")
        .expect("present");
    assert_eq!(loaded.unsent.approval, Approval::None);
    assert_eq!(loaded.unsent.released(), []);
    // Nothing to approve, so the same index leaves the file as it was.
    let approved =
        decide(&loaded, Decision::Reject { index: 0 }).expect("an empty batch takes no decision");
    assert_eq!(approved.approval, Approval::None);
    assert_eq!(approved.released(), []);
    // A decision that names another session is still refused.
    assert_eq!(
        decide(&loaded, Decision::Reject { index: 1 }),
        Err(DecisionError::Index {
            file: Some(0),
            named: 1,
        })
    );
}
