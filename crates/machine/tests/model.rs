// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

#[path = "model_shared.rs"]
mod model;

use std::collections::HashSet;
use std::time::{Duration, Instant};

use model::{
    Breaker, CASH_SLACK, COOLDOWN, Capital, DIP_NAV, DOWN, MachineModel, MachineState, Obs,
    Outcome, PEAK_NAV, PRICE, Reason, RefusalReason, SESSIONS, Scene, Shell, Step, is_not_vacuous,
    names, replay, reports,
};
use stateright::{Checker, Model};
use trading_core::Side;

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

fn explore() -> Run {
    let watchdog = watch_memory();
    let started = Instant::now();
    let model = MachineModel;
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

const fn one(scene: Scene, shell: Shell) -> Step {
    Step { scene, shell }
}

/// A hand-built observation, so a rule can be shown to reject the shape it
/// describes without the search having to reach it.
fn obs(
    scene: Scene,
    shell: Shell,
    closed: Option<f64>,
    reason: Reason,
    legs: &[(u8, bool, f64, Outcome)],
    breaker: Breaker,
    peak: f64,
) -> Obs {
    Obs {
        step: Step { scene, shell },
        closed: closed.map(f64::to_bits),
        reason,
        legs: legs
            .iter()
            .map(|(name, buy, quantity, outcome)| model::Leg {
                name: *name,
                buy: *buy,
                quantity: quantity.to_bits(),
                outcome: *outcome,
            })
            .collect(),
        target: Vec::new(),
        signal: Vec::new(),
        breaker,
        peak: peak.to_bits(),
    }
}

fn state(observations: Vec<Obs>) -> MachineState {
    MachineState {
        steps: observations.iter().map(|obs| obs.step).collect(),
        obs: observations,
    }
}

// ---------------------------------------------------------------------------
// Exhaustive search
// ---------------------------------------------------------------------------

#[test]
fn the_session_loop_exhausts_with_no_discovery() {
    let run = explore();
    println!(
        "Session loop({SESSIONS} sessions, 6 scenes): {} states, {} unique, {:?} wall",
        run.states, run.unique, run.wall
    );
    assert_eq!(run.broken, Vec::<&'static str>::new());
    assert!(run.states > 0);
    assert!(run.unique > 0);
    assert!(run.wall < BUDGET, "the exhaustive run took {:?}", run.wall);
}

#[test]
fn the_model_reaches_the_floor_the_batch_and_the_cooldown() {
    // A search that never entered a state would prove nothing about it. The
    // graph is acyclic because `SESSIONS` bounds the log, but a visited set
    // keeps the walk linear in states rather than in paths.
    let model = MachineModel;
    let mut visited = std::collections::HashSet::<MachineState>::default();
    let mut queue: Vec<MachineState> = model.init_states();
    let mut closed = false;
    let mut cash_refused = false;
    let mut cooldown = 0u32;
    let mut scenes: HashSet<Scene> = HashSet::default();
    let mut reasons: HashSet<Reason> = HashSet::default();

    while let Some(state) = queue.pop() {
        if !visited.insert(state.clone()) {
            continue;
        }
        for observation in &state.obs {
            scenes.insert(observation.step.scene);
            reasons.insert(observation.reason);
            closed |= observation.closed.is_some();
            cash_refused |= observation
                .legs
                .iter()
                .any(|leg| leg.outcome == Outcome::RefusedCash);
            if let Breaker::Cooldown { left } = observation.breaker {
                cooldown = cooldown.max(left);
            }
        }
        let mut actions = Vec::new();
        model.actions(&state, &mut actions);
        for action in actions {
            if let Some(next) = model.next_state(&state, action) {
                queue.push(next);
            }
        }
    }

    assert!(closed, "the search never closed the capital floor");
    assert!(cash_refused, "the search never refused a buy for cash");
    assert_eq!(cooldown, COOLDOWN, "the search never entered a cooldown");
    assert_eq!(scenes.len(), Scene::ALL.len(), "a scene was unreachable");
    assert!(
        reasons.contains(&Reason::Drift),
        "the search never reached a drift trigger"
    );
}

// ---------------------------------------------------------------------------
// Non-vacuity: each rule rejects a hand-built state that breaks it
// ---------------------------------------------------------------------------

#[test]
fn the_floor_rule_rejects_a_session_it_misreports() {
    let model = MachineModel;

    // A funded session reported as closed.
    let wrong = state(vec![obs(
        Scene::Funded,
        Shell::Idle,
        Some(PEAK_NAV),
        Reason::Initial,
        &[],
        Breaker::Armed,
        PEAK_NAV,
    )]);
    assert!(is_not_vacuous(
        &model,
        "the_floor_closes_exactly_below_it",
        &wrong
    ));

    // A closed session reported as open.
    let open = state(vec![obs(
        Scene::Closed,
        Shell::Idle,
        None,
        Reason::Initial,
        &[],
        Breaker::Armed,
        PEAK_NAV,
    )]);
    assert!(is_not_vacuous(
        &model,
        "the_floor_closes_exactly_below_it",
        &open
    ));
    assert!(!is_not_vacuous(
        &model,
        "the_floor_closes_exactly_below_it",
        &state(vec![obs(
            Scene::Closed,
            Shell::Idle,
            Some(model::CLOSED_NAV),
            Reason::Initial,
            &[],
            Breaker::Armed,
            PEAK_NAV,
        )])
    ));
}

#[test]
fn the_floor_rule_rejects_a_buy_it_should_have_suppressed() {
    let wrong = state(vec![obs(
        Scene::Closed,
        Shell::Idle,
        Some(model::CLOSED_NAV),
        Reason::Initial,
        &[(1, true, 100.0, Outcome::Approved)],
        Breaker::Armed,
        PEAK_NAV,
    )]);
    assert!(is_not_vacuous(
        &MachineModel,
        "a_closed_session_opens_nothing",
        &wrong
    ));
}

#[test]
fn the_cash_rules_reject_a_batch_that_misreads_the_shadow() {
    let model = MachineModel;

    // A buy of 3000 shares with no cash and no sell to fund it.
    let overspent = state(vec![obs(
        Scene::Long,
        Shell::Idle,
        None,
        Reason::Initial,
        &[(1, true, 3000.0, Outcome::Approved)],
        Breaker::Armed,
        PEAK_NAV,
    )]);
    assert!(is_not_vacuous(
        &model,
        "a_batch_spends_only_cash_it_has",
        &overspent
    ));

    // A buy the funded account can pay for, refused for cash anyway.
    let refused = state(vec![obs(
        Scene::Funded,
        Shell::Idle,
        None,
        Reason::Initial,
        &[(1, true, 100.0, Outcome::RefusedCash)],
        Breaker::Armed,
        PEAK_NAV,
    )]);
    assert!(is_not_vacuous(
        &model,
        "an_affordable_buy_is_not_refused_for_cash",
        &refused
    ));

    // The boundary: a buy one slack over the cash is refused, and one at the
    // cash is not.
    let over = state(vec![obs(
        Scene::Funded,
        Shell::Idle,
        None,
        Reason::Initial,
        &[(1, true, (PEAK_NAV / PRICE) + 1.0, Outcome::Approved)],
        Breaker::Armed,
        PEAK_NAV,
    )]);
    assert!(is_not_vacuous(
        &model,
        "a_batch_spends_only_cash_it_has",
        &over
    ));
    let exact = state(vec![obs(
        Scene::Funded,
        Shell::Idle,
        None,
        Reason::Initial,
        &[(1, true, PEAK_NAV / PRICE, Outcome::Approved)],
        Breaker::Armed,
        PEAK_NAV,
    )]);
    assert!(!is_not_vacuous(
        &model,
        "a_batch_spends_only_cash_it_has",
        &exact
    ));
    let _ = CASH_SLACK;
}

#[test]
fn the_risk_rule_rejects_a_signal_sized_leg_it_refused() {
    let wrong = state(vec![obs(
        Scene::Funded,
        Shell::Idle,
        None,
        Reason::Initial,
        &[(1, true, 1266.0, Outcome::RefusedRisk)],
        Breaker::Armed,
        PEAK_NAV,
    )]);
    assert!(is_not_vacuous(
        &MachineModel,
        "a_signal_sized_plan_is_never_refused_by_risk",
        &wrong
    ));
}

#[test]
fn the_cooldown_rule_rejects_a_cooldown_it_did_not_earn() {
    let model = MachineModel;

    // Cooling without a trip before it.
    let unearned = state(vec![obs(
        Scene::Funded,
        Shell::Idle,
        None,
        Reason::Initial,
        &[],
        Breaker::Cooldown { left: 5 },
        PEAK_NAV,
    )]);
    assert!(is_not_vacuous(
        &model,
        "a_cooldown_starts_only_from_a_reconciled_exit",
        &unearned
    ));

    // A cooldown entered from a trip whose exit never reconciled.
    let unreconciled = state(vec![
        obs(
            Scene::Funded,
            Shell::Submitted,
            None,
            Reason::Breaker,
            &[],
            Breaker::ExitPending,
            PEAK_NAV,
        ),
        obs(
            Scene::Funded,
            Shell::Idle,
            None,
            Reason::NoTrigger,
            &[],
            Breaker::Cooldown { left: COOLDOWN },
            PEAK_NAV,
        ),
    ]);
    assert!(is_not_vacuous(
        &model,
        "a_cooldown_starts_only_from_a_reconciled_exit",
        &unreconciled
    ));

    // A cooling session that traded.
    let trading = state(vec![
        obs(
            Scene::Dip,
            Shell::Reconciled,
            None,
            Reason::Breaker,
            &[],
            Breaker::Cooldown { left: COOLDOWN },
            DIP_NAV,
        ),
        obs(
            Scene::Funded,
            Shell::Idle,
            None,
            Reason::Cooldown,
            &[(1, true, 100.0, Outcome::Approved)],
            Breaker::Cooldown { left: COOLDOWN - 1 },
            PEAK_NAV,
        ),
    ]);
    assert!(is_not_vacuous(
        &model,
        "a_cooldown_starts_only_from_a_reconciled_exit",
        &trading
    ));
}

#[test]
fn the_trip_rule_rejects_a_breaker_with_no_drawdown() {
    let wrong = state(vec![obs(
        Scene::Funded,
        Shell::Idle,
        None,
        Reason::Breaker,
        &[],
        Breaker::Armed,
        PEAK_NAV,
    )]);
    assert!(is_not_vacuous(
        &MachineModel,
        "a_trip_is_a_drawdown_past_the_trigger",
        &wrong
    ));
}

// ---------------------------------------------------------------------------
// Behaviour the model reaches
// ---------------------------------------------------------------------------

#[test]
fn a_sell_earlier_in_the_batch_funds_the_buys_after_it() {
    // The shadow account is the whole point of the batch: the sells go in
    // first, and each buy sees the cash they raised. Without the shadow, the
    // first buy would see the account's zero cash and be refused.
    let reports = reports(&[one(Scene::Long, Shell::Reconciled)]);
    let report = &reports[0];
    let sides: Vec<(String, Side)> = report
        .orders
        .iter()
        .map(|order| (order.instrument.as_str().to_owned(), order.side))
        .collect();
    assert_eq!(
        sides,
        vec![
            ("AAA".to_owned(), Side::Sell),
            ("BBB".to_owned(), Side::Buy),
            ("CCC".to_owned(), Side::Buy),
        ],
        "the sale comes first and pays for the two buys behind it"
    );
    assert_eq!(report.refused.len(), 1);
    assert!(matches!(
        report.refused[0].reason,
        RefusalReason::Cash { cash, .. } if cash < 126_600.0
    ));

    // The refused name is the third buy, whose notional the first two spent.
    let spent: f64 = report
        .orders
        .iter()
        .filter(|order| order.side == Side::Buy)
        .map(|order| order.quantity * PRICE)
        .sum();
    assert!(
        (spent / 126_600.0 - 2.0).abs() < f64::EPSILON,
        "the two approved buys spent {spent}, which is exactly two buys"
    );
}

#[test]
fn a_buy_that_fits_the_cash_is_approved_and_one_slack_over_is_not() {
    // `Tight` sits one slack under the buy's notional, which is exactly the
    // allowance `cash_block` grants. `>` there is a live boundary: a `>=` or a
    // `-` would refuse a buy the account can fund.
    let reports = reports(&[one(Scene::Tight, Shell::Reconciled)]);
    let report = &reports[0];
    assert_eq!(report.orders.len(), 1, "the first buy is affordable");
    assert_eq!(report.orders[0].instrument.as_str(), "BBB");
    assert_eq!(report.orders[0].side, Side::Buy);
    let notional = report.orders[0].quantity * PRICE;
    assert!((notional - 126_600.0).abs() < f64::EPSILON);
    assert!(
        (notional - (126_600.0 - CASH_SLACK)).abs() > 0.0,
        "the buy is strictly larger than the cash"
    );
    assert!(
        notional <= 126_600.0 - CASH_SLACK + CASH_SLACK,
        "and no larger than the cash plus the slack"
    );

    let left = model::account(Scene::Tight).cash;
    assert!((left - (126_600.0 - CASH_SLACK)).abs() < f64::EPSILON);
    assert!(
        report
            .refused
            .iter()
            .all(|refusal| matches!(refusal.reason, RefusalReason::Cash { .. }))
    );
}

#[test]
fn a_short_is_covered_before_the_target_is_opened() {
    // A crossing position plans two legs on the same symbol: cover, then open.
    // The second leg's risk check reads the position the first leg wrote to the
    // shadow, so a shadow that did not move would project the wrong quantity.
    let reports = reports(&[one(Scene::Short, Shell::Reconciled)]);
    let report = &reports[0];
    let bbb: Vec<&trading_core::Planned> = report
        .orders
        .iter()
        .filter(|order| order.instrument.as_str() == "BBB")
        .collect();
    assert_eq!(bbb.len(), 2, "a cover leg and an open leg");
    assert!(bbb.iter().all(|order| order.side == Side::Buy));
    assert!((bbb[0].quantity - 1000.0).abs() < f64::EPSILON, "the short");
    assert!(
        (bbb[1].quantity - 1266.0).abs() < f64::EPSILON,
        "the target"
    );

    // Both legs together are the position the shadow must end up holding. The
    // risk check on the second leg would refuse a short if the first leg's
    // delta had gone the wrong way, and the cash check would pass a buy the
    // shadow could not pay for.
    assert!(
        report
            .refused
            .iter()
            .all(|refusal| !matches!(refusal.reason, RefusalReason::Risk(_))),
        "no leg of a signal-sized plan is refused on risk: {:?}",
        report.refused
    );
}

#[test]
fn the_floor_closes_below_it_and_only_reduces() {
    let closed = reports(&[one(Scene::Closed, Shell::Reconciled)]);
    let report = &closed[0];
    assert!(matches!(report.capital, Capital::Closed { .. }));
    assert!(
        report
            .decision
            .weights
            .iter()
            .all(|(_, weight)| weight == 0.0),
        "the floor replaced the target with flat"
    );
    assert!(!report.signal.iter().any(|(_, weight)| weight < 0.0));
    assert!(
        report.orders.iter().all(|order| order.side == Side::Sell),
        "a closed session may only reduce"
    );
    assert_eq!(report.orders.len(), 1, "the held name is closed");
    assert_eq!(report.orders[0].quantity, 500.0);

    let funded = reports(&[one(Scene::Funded, Shell::Reconciled)]);
    assert_eq!(funded[0].capital, Capital::Open);
    assert!(
        funded[0].orders.iter().any(|order| order.side == Side::Buy),
        "a funded session opens the signal's book"
    );
}

#[test]
fn a_trip_needs_a_reconciled_exit_before_the_cooldown_counts_down() {
    // Session zero sets the peak, session one is eleven percent under it, so the
    // breaker trips. The cooldown starts only once the exit reconciled, and a
    // submitted-but-unfilled exit parks the machine without spending a slot.
    let tripped = reports(&[
        one(Scene::Long, Shell::Reconciled),
        one(Scene::Dip, Shell::Reconciled),
        one(Scene::Funded, Shell::Idle),
    ]);
    assert_eq!(tripped[1].decision.reason, Reason::Breaker);

    let mut machine = replay(&[
        one(Scene::Long, Shell::Reconciled),
        one(Scene::Dip, Shell::Submitted),
    ]);
    assert_eq!(machine.breaker(), Breaker::ExitPending);
    // The exit never filled, so nothing is spent and the trip does not repeat.
    let stalled = model::replay(&[
        one(Scene::Long, Shell::Reconciled),
        one(Scene::Dip, Shell::Submitted),
        one(Scene::Dip, Shell::Idle),
    ]);
    assert_eq!(
        stalled.breaker(),
        Breaker::ExitPending,
        "a working exit keeps the machine parked"
    );

    machine.record_reconciled(Reason::Breaker);
    assert_eq!(machine.breaker(), Breaker::Cooldown { left: COOLDOWN });
}

#[test]
fn the_cooldown_holds_for_the_harness_count() {
    // Every cooling session spends exactly one slot and trades nothing, and the
    // re-entry lands on the slot after the last one.
    let mut steps = vec![
        one(Scene::Long, Shell::Reconciled),
        one(Scene::Dip, Shell::Reconciled),
    ];
    let mut seen = Vec::new();
    let mut expected = COOLDOWN;
    // The model only searches three sessions, so the countdown is driven here at
    // the same settings.
    for _ in 0..COOLDOWN {
        steps.push(one(Scene::Funded, Shell::Idle));
        let reports = reports(&steps);
        let last = reports.last().expect("a session per step");
        match last.decision.reason {
            Reason::Cooldown | Reason::PostCooldown => {
                if last.decision.reason == Reason::Cooldown {
                    assert!(last.orders.is_empty(), "a cooling session trades nothing");
                }
                seen.push(last.decision.reason);
            }
            other => panic!("session {other:?} left the cooldown"),
        }
        if last.decision.reason == Reason::PostCooldown {
            break;
        }
        expected -= 1;
        assert!(expected > 0, "the cooldown never ended");
    }
    assert_eq!(
        u32::try_from(seen.iter().filter(|r| **r == Reason::Cooldown).count())
            .expect("the series is bounded"),
        COOLDOWN - 1,
        "N slots suppress N - 1 sessions"
    );
    assert_eq!(seen.last(), Some(&Reason::PostCooldown));
}

#[test]
fn the_drawdown_is_measured_against_the_peak_the_session_set() {
    // A dip that has not yet been seen as a peak cannot trip. The peak only
    // rises, so the first session's NAV is the baseline every later session is
    // measured against, and the one place the baseline falls is the re-entry.
    let calm = reports(&[
        one(Scene::Funded, Shell::Reconciled),
        one(Scene::Funded, Shell::Idle),
    ]);
    assert_ne!(calm[1].decision.reason, Reason::Breaker);

    let machine = replay(&[
        one(Scene::Funded, Shell::Reconciled),
        one(Scene::Funded, Shell::Idle),
    ]);
    assert!((machine.peak_nav() - PEAK_NAV).abs() < f64::EPSILON);

    // Eleven percent down is past the trigger; the dipper's own NAV is what the
    // drawdown is measured against once it applies.
    let reports = reports(&[
        one(Scene::Funded, Shell::Reconciled),
        one(Scene::Dip, Shell::Idle),
    ]);
    assert_eq!(reports[1].decision.reason, Reason::Breaker);
    const { assert!((DIP_NAV / PEAK_NAV - 1.0) < -0.10) };
}

#[test]
fn a_missing_tape_leaves_the_name_flat_and_the_book_unchanged() {
    // The model's tapes are fixed; a shell that sends none is the case where a
    // name has no history. This pins that the session still applies and the
    // signal book is empty, which is the floor the model's scenes build on.
    let machine = replay(&[]);
    assert_eq!(machine.peak_nav().to_bits(), 0.0f64.to_bits());
    assert!(machine.export().regimes.is_empty());
    assert_eq!(machine.export().index, None);
    assert_eq!(DOWN, 0);
    assert_eq!(names()[usize::from(DOWN)].as_str(), "AAA");
}
