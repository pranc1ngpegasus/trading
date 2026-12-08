// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use order_lifecycle::checker::{
    Action, Command, Lifecycle, MAX_QUEUED_COMMANDS, MAX_QUEUED_REPORTS, SystemState, TOTAL,
};
use order_lifecycle::tracker::{MAX_LOG, OrderSlot};
use order_lifecycle::{Order, OrderId, Report, Shares, Strategy};
use stateright::{Checker, Model};
use std::time::{Duration, Instant};

/// One order id. Every rule relates an order to its own history, never to
/// another order, so a second id explores the same rules against a larger
/// product: two ids take minutes and add no reachable violation that one id
/// misses.
const ORDERS: u8 = 1;

/// Every run finishes far inside this on an idle machine, so a rule change that
/// blows the search up fails the test instead of hanging CI. It is a hang
/// guard rather than a performance floor: a mutation sweep or a parallel test
/// run can saturate the machine and multiply the wall time several times over.
const BUDGET: Duration = Duration::from_secs(120);

/// Peak resident memory this process may reach before the run kills itself.
///
/// A wall budget cannot stop every runaway search. A mutant that deletes both
/// queue bounds lets each breadth-first layer grow without limit, and the
/// checker reaches 50 GB in about three seconds, so the kernel OOM killer fires
/// before any timeout. That ends the whole test binary, and a mutation sweep
/// then reads every verdict in the run as a failure. The honest run peaks at
/// 3.8 GB, measured, so this ceiling leaves a third again for a slower or more
/// loaded machine and still trips a runaway one within seconds.
const MEMORY_LIMIT: u64 = 5 * 1024 * 1024 * 1024;

/// Poll interval for the watchdog.
const MEMORY_POLL: Duration = Duration::from_millis(50);

struct Run {
    states: usize,
    unique: usize,
    broken: Vec<&'static str>,
    wall: Duration,
}

/// Peak resident set of this process, in bytes, from `/proc/self/status`.
///
/// Linux only. Every other host returns `None`, which leaves the wall budget as
/// the only guard there.
fn peak_memory() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kilobytes| kilobytes.parse::<u64>().ok())
        .map(|kilobytes| kilobytes.saturating_mul(1024))
}

/// Abort this process if it passes [`MEMORY_LIMIT`].
///
/// `abort` rather than a panic because the checker's worker threads are not
/// unwound by a panic in another thread; aborting makes the failure land on the
/// test run, which is the verdict a runaway search earns.
fn start_memory_watchdog() -> Option<std::thread::JoinHandle<()>> {
    peak_memory()?;
    Some(std::thread::spawn(|| {
        loop {
            if let Some(peak) = peak_memory()
                && peak > MEMORY_LIMIT
            {
                eprintln!("memory watchdog: peak {peak} over {MEMORY_LIMIT}");
                std::process::abort();
            }
            std::thread::sleep(MEMORY_POLL);
        }
    }))
}

fn explore(strategy: Strategy) -> Run {
    let watchdog = start_memory_watchdog();
    let started = Instant::now();
    let model = Lifecycle::new(strategy, ORDERS);
    let checker = model.checker().threads(2).spawn_bfs().join();
    let wall = started.elapsed();
    // The honest run finishes in seconds, so the watchdog is still sleeping.
    // Ending it is a courtesy; a detached sleeper would keep the process alive.
    if let Some(watchdog) = watchdog {
        drop(watchdog);
    }
    let mut broken: Vec<&'static str> = checker.discoveries().keys().copied().collect();
    broken.sort_unstable();
    Run {
        states: checker.state_count(),
        unique: checker.unique_state_count(),
        broken,
        wall,
    }
}

#[test]
fn correct_exhausts_with_no_discovery() {
    let run = explore(Strategy::Correct);
    println!(
        "Correct: {} states, {} unique, {} order id(s), log bound {}, \
         {} commands and {} reports queued, {:?} wall",
        run.states, run.unique, ORDERS, MAX_LOG, MAX_QUEUED_COMMANDS, MAX_QUEUED_REPORTS, run.wall
    );
    assert_eq!(run.broken, Vec::<&'static str>::new());
    assert!(run.states > 0);
    assert!(run.wall < BUDGET, "the exhaustive run took {:?}", run.wall);
}

#[test]
fn the_bounds_let_a_partial_fill_and_a_full_fill_both_happen() {
    // The bounds are only meaningful if a partial fill leaves a share for the
    // full one to take, and the log can hold a whole lifecycle plus the cancel
    // that ends it.
    assert_eq!(TOTAL, 2);
    assert_eq!(MAX_QUEUED_COMMANDS, 2);
    assert_eq!(MAX_QUEUED_REPORTS, 4);
    const {
        // Six is also a ceiling, and the refusal is the debug profile's, which is
        // the one CI builds: at seven several of the slowest model tests run past
        // `BUDGET`. Release at seven finishes inside the budget but costs about
        // three times the memory of six (13.2-13.6 GiB against 4.6 GiB on this
        // machine), which a constrained runner has to carry rather than a limit
        // the suite trips.
        assert!(
            MAX_LOG >= 6,
            "the log has to hold a placement, the acceptance snapshots, a fill and the cancel"
        );
    };
}

#[test]
fn double_counting_a_redelivered_fill_breaks_monotonicity() {
    let run = explore(Strategy::DoubleCountsRedeliveredFill);
    assert_eq!(run.broken, vec!["reported_filled_is_monotonic"]);
    assert!(run.wall < BUDGET, "{:?}", run.wall);
}

#[test]
fn reviving_a_finished_order_breaks_the_single_outcome() {
    let run = explore(Strategy::RevivesAfterDone);
    assert_eq!(run.broken, vec!["single_outcome"]);
    assert!(run.wall < BUDGET, "{:?}", run.wall);
}

#[test]
fn accepting_a_second_outcome_breaks_the_single_outcome() {
    let run = explore(Strategy::AcceptsSecondOutcome);
    assert_eq!(run.broken, vec!["single_outcome"]);
    assert!(run.wall < BUDGET, "{:?}", run.wall);
}

#[test]
fn overfilling_on_a_duplicate_breaks_the_total() {
    let run = explore(Strategy::OverfillsOnDuplicate);
    assert_eq!(run.broken, vec!["filled_within_total"]);
    assert!(run.wall < BUDGET, "{:?}", run.wall);
}

#[test]
fn rephasing_on_a_duplicate_breaks_the_duplicate_rule() {
    let run = explore(Strategy::RephasesOnDuplicate);
    assert_eq!(run.broken, vec!["duplicate_report_changes_nothing"]);
    assert!(run.wall < BUDGET, "{:?}", run.wall);
}

#[test]
fn cancelling_a_finished_order_breaks_the_cancel_rule() {
    let run = explore(Strategy::CancelsAfterDone);
    assert_eq!(run.broken, vec!["cancel_after_done_is_refused"]);
    assert!(run.wall < BUDGET, "{:?}", run.wall);
}

#[test]
fn filling_a_finished_order_breaks_the_no_fill_rule() {
    // The spec lists `no_fill_after_done` as the rule `RevivesAfterDone` may
    // break, and that mutant does break `single_outcome`. This variant exists so
    // the no-fill rule has a reducer that can fail it on its own: an invariant
    // no mutation can break proves nothing.
    let run = explore(Strategy::FillsAfterDone);
    assert_eq!(run.broken, vec!["no_fill_after_done"]);
    assert!(run.wall < BUDGET, "{:?}", run.wall);
}

#[test]
fn following_a_stale_phase_breaks_the_acceptance_order() {
    // Only an acceptance that arrives as a stream puts two live phases in the
    // queue for one order, so without the two-snapshot reply this mutant has no
    // stale snapshot to follow and the guard is untested.
    let run = explore(Strategy::FollowsStalePhase);
    assert_eq!(run.broken, vec!["phase_never_regresses"]);
    assert!(run.wall < BUDGET, "{:?}", run.wall);
}

#[test]
fn relabelling_a_finished_order_breaks_the_single_outcome() {
    // The closing entry stays in the log and a live phase is written after it,
    // so the log says the order closed once while the history says it re-opened.
    let run = explore(Strategy::RelabelsAfterDone);
    assert_eq!(run.broken, vec!["single_outcome"]);
    assert!(run.wall < BUDGET, "{:?}", run.wall);
}

/// The model's initial state, before any action.
fn fresh(order_ids: u8) -> SystemState {
    Lifecycle::new(Strategy::Correct, order_ids)
        .init_states()
        .pop()
        .expect("the model has an initial state")
}

fn actions_of(state: &SystemState) -> Vec<Action> {
    let mut actions = Vec::new();
    Lifecycle::new(Strategy::Correct, ORDERS).actions(state, &mut actions);
    actions
}

#[test]
fn placing_needs_room_in_the_command_queue() {
    // At the bound the client may not write another command, and the broker is
    // still the one that answers what is already queued.
    let mut state = fresh(ORDERS);
    state.to_broker = vec![
        Command::Place {
            id: OrderId::new(0)
        };
        MAX_QUEUED_COMMANDS
    ];

    let actions = actions_of(&state);

    assert!(!actions.iter().any(|a| matches!(a, Action::Place { .. })));
    assert!(!actions.iter().any(|a| matches!(a, Action::Cancel { .. })));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::BrokerAccept { .. }))
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::BrokerHold { .. }))
    );
}

#[test]
fn cancelling_needs_room_in_the_command_queue() {
    // A placed order is cancellable only while the queue has room for the
    // command, so a full queue must offer the cancel path nothing.
    let mut state = fresh(ORDERS);
    state.orders = vec![OrderSlot::Placed(Order::place(Shares::new(TOTAL)))];
    state.to_broker = vec![
        Command::Place {
            id: OrderId::new(0)
        };
        MAX_QUEUED_COMMANDS
    ];

    assert!(
        !actions_of(&state)
            .iter()
            .any(|a| matches!(a, Action::Cancel { .. }))
    );
}

#[test]
fn a_full_report_queue_offers_no_reply() {
    // The room check is a sum, not a product. With the queue exactly full even a
    // one-report reply has no room, and the two-report streams never do.
    let mut state = fresh(ORDERS);
    state.to_broker = vec![Command::Place {
        id: OrderId::new(0),
    }];
    state.to_client = vec![
        Report::Error {
            order_id: None,
            code: 0,
            message: String::new(),
        };
        MAX_QUEUED_REPORTS
    ];

    assert!(
        !actions_of(&state)
            .iter()
            .any(|a| matches!(a, Action::BrokerAccept { .. }))
    );
}

#[test]
fn the_boundary_admits_exactly_its_own_bounds() {
    // This is the termination guarantee for every run, so both halves have to be
    // enforced: a queue one past its bound stays outside the search.
    let model = Lifecycle::new(Strategy::Correct, ORDERS);
    let at = |commands: usize, reports: usize| {
        let mut state = fresh(ORDERS);
        state.to_broker = vec![
            Command::Place {
                id: OrderId::new(0)
            };
            commands
        ];
        state.to_client = vec![
            Report::Error {
                order_id: None,
                code: 0,
                message: String::new(),
            };
            reports
        ];
        state
    };

    assert!(model.within_boundary(&at(MAX_QUEUED_COMMANDS, MAX_QUEUED_REPORTS)));
    assert!(!model.within_boundary(&at(MAX_QUEUED_COMMANDS + 1, MAX_QUEUED_REPORTS)));
    assert!(!model.within_boundary(&at(MAX_QUEUED_COMMANDS, MAX_QUEUED_REPORTS + 1)));
}

#[test]
fn a_reply_needs_room_for_its_whole_stream() {
    // One reply appends every report it carries, so a partially fitting stream
    // would overflow the queue. A reply of width one still fits when only one
    // slot is left.
    let mut state = fresh(ORDERS);
    state.to_broker = vec![Command::Place {
        id: OrderId::new(0),
    }];
    let room = MAX_QUEUED_REPORTS - 1;
    state.to_client = vec![
        Report::Error {
            order_id: None,
            code: 0,
            message: String::new(),
        };
        room
    ];

    let actions = actions_of(&state);

    // Every width-one reply fits; the two-snapshot acceptance and the two-report
    // firm cancellation do not.
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::BrokerAccept { .. }))
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::BrokerAcceptThenTransmit { .. }))
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::BrokerCancelByFirm { .. }))
    );
}

#[test]
fn reconnecting_needs_room_in_the_report_queue() {
    let mut state = fresh(ORDERS);
    let id = OrderId::new(0);
    state.orders = vec![OrderSlot::Placed(order_lifecycle::Order::place(
        Shares::new(TOTAL),
    ))];

    assert!(
        actions_of(&state)
            .iter()
            .any(|a| matches!(a, Action::Reconnect { id: seen } if *seen == id))
    );

    state.to_client = vec![
        Report::Error {
            order_id: None,
            code: 0,
            message: String::new(),
        };
        MAX_QUEUED_REPORTS
    ];

    assert!(
        !actions_of(&state)
            .iter()
            .any(|a| matches!(a, Action::Reconnect { .. }))
    );
}
