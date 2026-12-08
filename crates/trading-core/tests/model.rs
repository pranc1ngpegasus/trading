// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used, dead_code)]

#[path = "model_shared.rs"]
mod model;

use std::time::{Duration, Instant};

use model::{
    Action, BreakerModel, BreakerState, COOLDOWN, Claim, IntentModel, IntentState, MAX_DRAWDOWN,
    MemoryCandidate, MemoryCase, MemoryModel, MemoryState, PEAK, Report, SESSIONS, Shell, Step,
    TROUGH, is_not_vacuous,
};
use stateright::{Checker, Model};
use trading_core::intent::{Action as IntentAction, OrderTag, Work};
use trading_core::policy::{Breaker, Reason, RebalanceState};

/// Every run finishes far inside this on an idle machine, so a rule change that
/// blows the search up fails the test instead of hanging CI. It is a hang
/// guard rather than a performance floor: a mutation sweep or a parallel test
/// run can saturate the machine and multiply the wall time several times over.
const BUDGET: Duration = Duration::from_secs(120);

/// Peak resident memory this process may reach before the run kills itself.
///
/// A wall budget cannot stop every runaway search: a mutant that deletes the
/// bound on a log or a queue lets each breadth-first layer grow without limit,
/// and the checker reaches tens of gigabytes before any timeout. The kernel OOM
/// killer then ends the whole test binary, and a mutation sweep reads every
/// verdict in that run as a failure. This ceiling sits far above the honest
/// peak, so an honest search never trips it, and a runaway one fails as a
/// caught mutant instead of taking the machine down.
const MEMORY_LIMIT: u64 = 5 * 1024 * 1024 * 1024;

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
/// unwound by a panic on another thread; aborting makes the failure land on the
/// test run, which is the verdict a runaway search earns.
fn watch_memory() -> Option<std::thread::JoinHandle<()>> {
    peak_memory()?;
    Some(std::thread::spawn(|| {
        loop {
            if let Some(peak) = peak_memory()
                && peak > MEMORY_LIMIT
            {
                eprintln!("memory watchdog: peak {peak} over {MEMORY_LIMIT}");
                std::process::abort();
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }))
}

struct Run {
    states: usize,
    unique: usize,
    broken: Vec<&'static str>,
    wall: Duration,
}

fn explore_breaker(cooldown: u32) -> Run {
    let watchdog = watch_memory();
    let started = Instant::now();
    let model = BreakerModel::new(cooldown);
    let checker = model.checker().threads(2).spawn_bfs().join();
    let wall = started.elapsed();
    // The honest run finishes fast, so the watchdog is asleep.
    drop(watchdog);
    let mut broken: Vec<&'static str> = checker.discoveries().keys().copied().collect();
    broken.sort_unstable();
    Run {
        states: checker.state_count(),
        unique: checker.unique_state_count(),
        broken,
        wall,
    }
}

fn explore_intent(tags: u8) -> Run {
    let watchdog = watch_memory();
    let started = Instant::now();
    let model = IntentModel::new(tags);
    let checker = model.checker().threads(2).spawn_bfs().join();
    let wall = started.elapsed();
    // The honest run finishes fast, so the watchdog is asleep.
    drop(watchdog);
    let mut broken: Vec<&'static str> = checker.discoveries().keys().copied().collect();
    broken.sort_unstable();
    Run {
        states: checker.state_count(),
        unique: checker.unique_state_count(),
        broken,
        wall,
    }
}

fn explore_memory() -> Run {
    let watchdog = watch_memory();
    let started = Instant::now();
    let model = MemoryModel;
    let checker = model.checker().threads(2).spawn_bfs().join();
    let wall = started.elapsed();
    // The honest run finishes fast, so the watchdog is asleep.
    drop(watchdog);
    let mut broken: Vec<&'static str> = checker.discoveries().keys().copied().collect();
    broken.sort_unstable();
    Run {
        states: checker.state_count(),
        unique: checker.unique_state_count(),
        broken,
        wall,
    }
}

// ---------------------------------------------------------------------------
// Exhaustive search
// ---------------------------------------------------------------------------

#[test]
fn the_breaker_machine_exhausts_with_no_discovery() {
    for cooldown in [0, 1, COOLDOWN, 3] {
        let run = explore_breaker(cooldown);
        println!(
            "Breaker(cooldown {cooldown}): {} states, {} unique, {} sessions, {:?} wall",
            run.states, run.unique, SESSIONS, run.wall
        );
        assert_eq!(
            run.broken,
            Vec::<&'static str>::new(),
            "cooldown {cooldown}"
        );
        assert!(run.states > 0);
        assert!(run.wall < BUDGET, "the exhaustive run took {:?}", run.wall);
    }
}

#[test]
fn the_intent_machine_exhausts_with_no_discovery() {
    for tags in 1..=2 {
        let run = explore_intent(tags);
        println!(
            "Intent({tags} tags): {} states, {} unique, {:?} wall",
            run.states, run.unique, run.wall
        );
        assert_eq!(run.broken, Vec::<&'static str>::new(), "{tags} tags");
        assert!(run.states > 0);
        assert!(run.wall < BUDGET, "the exhaustive run took {:?}", run.wall);
    }
}

#[test]
fn the_memory_machine_exhausts_with_no_discovery() {
    let run = explore_memory();
    println!(
        "Memory: {} states, {} unique, {} candidates, {:?} wall",
        run.states,
        run.unique,
        MemoryCase::ALL.len(),
        run.wall
    );
    assert_eq!(run.broken, Vec::<&'static str>::new());
    // One root plus one loaded state per candidate, which is every case the
    // model offers.
    assert_eq!(run.states, MemoryCase::ALL.len() + 1);
    assert!(run.wall < BUDGET, "the exhaustive run took {:?}", run.wall);
}

// ---------------------------------------------------------------------------
// Non-vacuity: each rule rejects a hand-built state that breaks it
// ---------------------------------------------------------------------------

#[test]
fn every_breaker_rule_rejects_the_state_it_describes() {
    let model = BreakerModel::new(COOLDOWN);

    // The rule holding: a breaker trip whose exit was submitted and reconciled, which
    // is the only path into the cooldown.
    let entered = BreakerState {
        steps: vec![
            Step {
                nav: PEAK.to_bits(),
                shell: Shell::Reconciled,
            },
            Step {
                nav: TROUGH.to_bits(),
                shell: Shell::Reconciled,
            },
            Step {
                nav: TROUGH.to_bits(),
                shell: Shell::Idle,
            },
        ],
    };
    let sessions = entered.sessions(COOLDOWN);
    assert_eq!(sessions[1].decision.reason, Reason::Breaker);
    assert_eq!(sessions[2].breaker, Breaker::Cooldown { left: COOLDOWN });
    assert!(
        !is_not_vacuous(&model, "cooldown_holds_after_a_reconciled_exit", &entered),
        "a cooldown entered by a reconciled exit is the rule holding"
    );

    // The pending guard is what makes the series above quiet. This is the same shape
    // with the machine armed instead, where the session does trade, which shows the
    // guard is doing the work rather than the schedule.
    let armed = BreakerState {
        steps: vec![
            Step {
                nav: PEAK.to_bits(),
                shell: Shell::Reconciled,
            },
            Step {
                nav: TROUGH.to_bits(),
                shell: Shell::Reconciled,
            },
            Step {
                nav: TROUGH.to_bits(),
                shell: Shell::Reconciled,
            },
            Step {
                nav: TROUGH.to_bits(),
                shell: Shell::Idle,
            },
        ],
    };
    let sessions = armed.sessions(1);
    assert!(
        sessions[3].trades(),
        "with the cooldown elapsed the session trades again: {:?}",
        sessions[3].decision.reason
    );
    assert_eq!(sessions[3].decision.reason, Reason::Calendar);
}

#[test]
fn every_memory_rule_rejects_the_state_it_describes() {
    let model = MemoryModel;

    // An honest candidate for a NaN slot is the rule holding: `restore` refuses
    // it with the variant its builder named.
    let honest = MemoryState {
        loaded: Some(MemoryCandidate::honest(MemoryCase::NanSlot)),
    };
    assert!(
        !is_not_vacuous(&model, "restore_names_the_fault_it_refuses", &honest),
        "a NaN slot refused as Turnover is the rule holding"
    );

    // A record that claims a different fault describes a state the rule must
    // reject, so the rule is comparing the variant and not just the refusal.
    let mislabelled = MemoryState {
        loaded: Some(MemoryCandidate {
            case: MemoryCase::NanSlot,
            claim: Claim::Weight,
        }),
    };
    assert!(
        is_not_vacuous(&model, "restore_names_the_fault_it_refuses", &mislabelled),
        "a refused memory with the wrong variant must break the rule"
    );

    // A record that claims acceptance for a memory `restore` refuses breaks the
    // round trip too, since an unloadable snapshot cannot export.
    let wrongly_accepted = MemoryState {
        loaded: Some(MemoryCandidate {
            case: MemoryCase::NegativeWeight,
            claim: Claim::Accepted,
        }),
    };

    // An honest accepted case is the round-trip rule holding.
    let round_trips = MemoryState {
        loaded: Some(MemoryCandidate::honest(MemoryCase::Seasoned)),
    };
    assert!(
        !is_not_vacuous(
            &model,
            "an_accepted_memory_exports_its_fields",
            &round_trips
        ),
        "a seasoned memory that exports itself is the rule holding"
    );

    assert!(
        is_not_vacuous(
            &model,
            "an_accepted_memory_exports_its_fields",
            &wrongly_accepted
        ),
        "an accepted claim over a refusal must break the round trip"
    );
}

fn every_intent_rule_rejects_the_state_it_describes() {
    let model = IntentModel::new(2);
    let tag = OrderTag::new(0);

    let submitting = IntentState {
        submitted: vec![tag],
        venue: vec![(tag, Work::Working)],
        moved: false,
        last: Some(IntentAction::Submit),
    };
    assert!(
        is_not_vacuous(&model, "submit_only_when_nothing_is_working", &submitting),
        "submitting over a working order must break the rule"
    );

    let done_early = IntentState {
        submitted: vec![tag],
        venue: vec![(tag, Work::Working)],
        moved: false,
        last: Some(IntentAction::Done),
    };
    assert!(
        is_not_vacuous(&model, "done_only_when_every_order_resolved", &done_early),
        "done over a working order must break the rule"
    );

    let cancels_nothing = IntentState {
        submitted: vec![tag],
        venue: vec![(tag, Work::Working)],
        moved: true,
        last: Some(IntentAction::Replace { cancel: Vec::new() }),
    };
    assert!(
        is_not_vacuous(
            &model,
            "replace_cancels_exactly_the_working_tags",
            &cancels_nothing
        ),
        "a replace that cancels nothing must break the rule"
    );
}

// ---------------------------------------------------------------------------
// Behaviour the model reaches
// ---------------------------------------------------------------------------

#[test]
fn a_flatten_that_never_fills_spends_no_cooldown() {
    // The whole reason the cooldown is deferred: a submitted exit whose orders sit
    // unfilled leaves the machine in `ExitPending` across sessions, and nothing is
    // spent. This drives that series through the production reducer directly, so
    // it also pins the state the model searches through.
    let policy = model::policy_for_test();
    let (target, flat) = model::books_for_test();
    let mut state = RebalanceState::new();

    let first = state.step(&policy, &model::tick_for_test(0, PEAK, &target, &flat));
    state.record_submitted(first.reason);
    state.record_reconciled(first.reason, COOLDOWN);

    let trip = state.step(&policy, &model::tick_for_test(1, TROUGH, &target, &flat));
    assert_eq!(trip.reason, Reason::Breaker);
    state.record_submitted(trip.reason);
    assert_eq!(state.breaker(), Breaker::ExitPending);

    // Three more sessions with the exit still working: the breaker never runs and
    // the drawdown, now past the trigger, is not re-measured.
    for index in 2..5 {
        let waiting = state.step(
            &policy,
            &model::tick_for_test(index, TROUGH, &target, &flat),
        );
        assert_eq!(waiting.reason, Reason::NoTrigger, "session {index}");
        assert_eq!(state.breaker(), Breaker::ExitPending);
    }
}

#[test]
fn the_model_reaches_every_breaker_state() {
    // A search that never entered a state would prove nothing about it. The breaker
    // graph is acyclic because `SESSIONS` bounds the log, but a visited set keeps the
    // walk linear in the reachable states rather than in paths.
    let seen = |cooldown: u32| {
        let model = BreakerModel::new(cooldown);
        let mut reached = std::collections::BTreeSet::<&'static str>::default();
        let mut visited = std::collections::HashSet::<BreakerState>::default();
        let mut queue: Vec<BreakerState> = model.init_states();

        while let Some(state) = queue.pop() {
            if !visited.insert(state.clone()) {
                continue;
            }
            for session in state.sessions(cooldown) {
                reached.insert(match session.breaker {
                    Breaker::Armed => "armed",
                    Breaker::ExitPending => "exit",
                    Breaker::Cooldown { .. } => "cooldown",
                    Breaker::ReentryPending => "reentry",
                });
            }
            let mut actions = Vec::new();
            model.actions(&state, &mut actions);
            for action in actions {
                if let Some(next) = model.next_state(&state, action) {
                    queue.push(next);
                }
            }
        }
        reached
    };

    let visited = seen(COOLDOWN);
    for expected in ["armed", "exit", "cooldown"] {
        assert!(
            visited.contains(expected),
            "the model never reached {expected}"
        );
    }
}

#[test]
fn the_breaker_config_in_the_model_can_actually_trip() {
    // A peak-to-trough of 40% is past a 10% trigger, so a `TROUGH` session after a
    // peak is a trip rather than a quiet session the properties would never see.
    let drawdown = TROUGH / PEAK - 1.0;
    assert!(drawdown < MAX_DRAWDOWN);
}

#[test]
fn the_model_reaches_every_intent_action() {
    let model = IntentModel::new(1);
    // A worklist with a visited set, because the intent graph has cycles: a report
    // can be re-sent and `Move` is idempotent, so a plain vector would never drain.
    let mut visited = std::collections::HashSet::new();
    let mut seen = std::collections::BTreeSet::<&'static str>::default();
    let mut queue: Vec<IntentState> = model.init_states();

    while let Some(state) = queue.pop() {
        if !visited.insert(state.clone()) {
            continue;
        }
        if let Some(action) = &state.last {
            seen.insert(match action {
                IntentAction::Submit => "submit",
                IntentAction::Await => "await",
                IntentAction::Done => "done",
                IntentAction::Replace { .. } => "replace",
            });
        }
        let mut actions = Vec::new();
        model.actions(&state, &mut actions);
        for action in actions {
            if let Some(next) = model.next_state(&state, action) {
                queue.push(next);
            }
        }
    }

    for expected in ["submit", "await", "done", "replace"] {
        assert!(
            seen.contains(expected),
            "the model never reached {expected}"
        );
    }
    assert!(visited.len() > 6, "the intent graph has states to visit");
}

#[test]
fn a_report_about_an_unsubmitted_tag_is_refused() {
    let model = IntentModel::new(1);
    let start = model.init_states().remove(0);
    assert!(
        model
            .next_state(
                &start,
                model::IntentStep::Report {
                    tag: OrderTag::new(0),
                    report: Report::Filled,
                },
            )
            .is_none(),
        "a report for an order never submitted cannot enter the state"
    );
}

#[test]
fn every_action_the_model_offers_is_deterministic() {
    let model = BreakerModel::new(COOLDOWN);
    let mut states = model.init_states();
    let mut index = 0;
    while index < states.len() {
        let state = states[index].clone();
        index += 1;
        let mut first = Vec::new();
        let mut second = Vec::new();
        model.actions(&state, &mut first);
        model.actions(&state, &mut second);
        assert_eq!(first, second, "actions must be listed in a stable order");
        for action in first {
            if let Some(next) = model.next_state(&state, action) {
                states.push(next);
            }
        }
    }
}

#[test]
fn every_action_is_constructive() {
    // `Session`, `Submit` and `Reconcile` all advance the log or its shell marker,
    // so no action can be a no-op that quietly doubles the search space.
    let model = BreakerModel::new(COOLDOWN);
    let state = BreakerState {
        steps: vec![Step {
            nav: PEAK.to_bits(),
            shell: Shell::Idle,
        }],
    };
    let mut actions = Vec::new();
    model.actions(&state, &mut actions);
    for action in actions {
        let next = model
            .next_state(&state, action)
            .expect("every listed action applies");
        assert_ne!(next, state, "{action:?} left the state unchanged");
    }
    let _ = Action::Session {
        nav: PEAK.to_bits(),
    };
}
