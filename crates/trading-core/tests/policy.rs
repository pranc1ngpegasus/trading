// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use core::num::NonZeroU32;

use trading_core::{
    Breaker, BreakerAction, BreakerConfig, CivilDate, DriftThreshold, Instrument, MemoryError,
    Reason, RebalanceMemory, RebalancePolicy, RebalanceState, Schedule, Session, TURNOVER_WINDOW,
    TargetWeights, Tick,
};

fn name(symbol: &str) -> Instrument {
    Instrument::new(symbol)
}

fn weights(entries: &[(&str, f64)]) -> TargetWeights {
    TargetWeights::new(
        entries
            .iter()
            .map(|(symbol, weight)| (name(symbol), *weight)),
    )
    .expect("weights validate")
}

const fn session(index: u32, day: u8) -> Session {
    Session {
        index,
        date: CivilDate {
            year: 2026,
            month: 11,
            day,
        },
    }
}

const fn session_in(index: u32, month: u8, day: u8) -> Session {
    Session {
        index,
        date: CivilDate {
            year: 2026,
            month,
            day,
        },
    }
}

const fn policy(schedule: Schedule) -> RebalancePolicy {
    RebalancePolicy {
        schedule,
        drift: None,
        signal_change: None,
        min_trade_weight: 0.0,
        max_annual_turnover: None,
        breaker: None,
    }
}

const fn tick<'a>(
    session: Session,
    next: Option<Session>,
    nav: f64,
    target: &'a TargetWeights,
    realized: &'a TargetWeights,
) -> Tick<'a> {
    Tick {
        session,
        next_session: next,
        nav,
        target,
        realized,
    }
}

#[test]
fn the_first_session_is_always_initial() {
    let target = weights(&[("AAPL", 0.5)]);
    let realized = weights(&[]);
    let mut state = RebalanceState::new();

    let decision = state.step(
        &policy(Schedule::MonthEnd),
        &tick(session(0, 2), Some(session(1, 3)), 1e6, &target, &realized),
    );

    assert_eq!(decision.reason, Reason::Initial);
    assert!(decision.trade());
}

#[test]
fn month_end_fires_only_on_the_last_session_of_a_month() {
    let target = weights(&[("AAPL", 0.5)]);
    let realized = weights(&[("AAPL", 0.5)]);
    let policy = policy(Schedule::MonthEnd);
    let mut state = RebalanceState::new();

    let first = state.step(
        &policy,
        &tick(
            session_in(0, 11, 2),
            Some(session_in(1, 11, 3)),
            1e6,
            &target,
            &realized,
        ),
    );
    assert_eq!(first.reason, Reason::Initial);

    let middle = state.step(
        &policy,
        &tick(
            session_in(1, 11, 3),
            Some(session_in(2, 11, 4)),
            1e6,
            &target,
            &realized,
        ),
    );
    assert_eq!(middle.reason, Reason::NoTrigger);

    let last = state.step(
        &policy,
        &tick(
            session_in(2, 11, 4),
            Some(session_in(3, 12, 1)),
            1e6,
            &target,
            &realized,
        ),
    );
    assert_eq!(last.reason, Reason::Calendar);
}

#[test]
fn month_end_fires_on_the_last_known_session() {
    let target = weights(&[("AAPL", 0.5)]);
    let realized = weights(&[("AAPL", 0.5)]);
    let policy = policy(Schedule::MonthEnd);
    let mut state = RebalanceState::new();

    state.step(
        &policy,
        &tick(
            session_in(0, 11, 2),
            Some(session_in(1, 11, 3)),
            1e6,
            &target,
            &realized,
        ),
    );
    // No next session: the series ends here, so this session is month end.
    let last = state.step(
        &policy,
        &tick(session_in(1, 11, 3), None, 1e6, &target, &realized),
    );

    assert_eq!(last.reason, Reason::Calendar);
}

#[test]
fn month_start_fires_on_the_first_session_of_each_month() {
    let target = weights(&[("AAPL", 0.5)]);
    let realized = weights(&[("AAPL", 0.5)]);
    let policy = policy(Schedule::MonthStart);
    let mut state = RebalanceState::new();

    state.step(
        &policy,
        &tick(
            session_in(0, 11, 30),
            Some(session_in(1, 12, 1)),
            1e6,
            &target,
            &realized,
        ),
    );
    let cross = state.step(
        &policy,
        &tick(
            session_in(1, 12, 1),
            Some(session_in(2, 12, 2)),
            1e6,
            &target,
            &realized,
        ),
    );
    assert_eq!(cross.reason, Reason::Calendar);

    let same = state.step(
        &policy,
        &tick(
            session_in(2, 12, 2),
            Some(session_in(3, 12, 3)),
            1e6,
            &target,
            &realized,
        ),
    );
    assert_eq!(same.reason, Reason::NoTrigger);
}

#[test]
fn every_n_sessions_fires_on_the_multiple() {
    let target = weights(&[("AAPL", 0.5)]);
    let realized = weights(&[("AAPL", 0.5)]);
    let policy = policy(Schedule::EverySessions(NonZeroU32::new(3).expect("three")));
    let mut state = RebalanceState::new();

    let reasons: Vec<Reason> = (0..7)
        .map(|index| {
            state
                .step(
                    &policy,
                    &tick(
                        session(index, 2),
                        Some(session(index + 1, 3)),
                        1e6,
                        &target,
                        &realized,
                    ),
                )
                .reason
        })
        .collect();

    assert_eq!(
        reasons,
        vec![
            Reason::Initial,
            Reason::NoTrigger,
            Reason::NoTrigger,
            Reason::Calendar,
            Reason::NoTrigger,
            Reason::NoTrigger,
            Reason::Calendar,
        ]
    );
}

#[test]
fn signal_change_fires_once_and_not_again_for_the_same_target() {
    let realized = weights(&[("AAPL", 0.2)]);
    let first = weights(&[("AAPL", 0.2)]);
    let moved = weights(&[("AAPL", 0.5)]);
    let mut policy = policy(Schedule::MonthEnd);
    policy.signal_change = Some(0.1);
    let mut state = RebalanceState::new();

    state.step(
        &policy,
        &tick(session(0, 2), Some(session(1, 3)), 1e6, &first, &realized),
    );
    let changed = state.step(
        &policy,
        &tick(session(1, 3), Some(session(2, 4)), 1e6, &moved, &realized),
    );
    assert_eq!(changed.reason, Reason::SignalChange);

    let repeat = state.step(
        &policy,
        &tick(session(2, 4), Some(session(3, 5)), 1e6, &moved, &realized),
    );
    assert_eq!(repeat.reason, Reason::NoTrigger);
}

#[test]
fn the_threshold_is_strict_on_both_signal_and_drift() {
    let realized = weights(&[("AAPL", 0.2)]);
    let at_threshold = weights(&[("AAPL", 0.3)]);
    let mut policy = policy(Schedule::MonthEnd);
    policy.signal_change = Some(0.1);
    policy.drift = Some(DriftThreshold::Absolute(0.1));
    let mut state = RebalanceState::new();

    state.step(
        &policy,
        &tick(
            session(0, 2),
            Some(session(1, 3)),
            1e6,
            &realized,
            &realized,
        ),
    );
    let decision = state.step(
        &policy,
        &tick(
            session(1, 3),
            Some(session(2, 4)),
            1e6,
            &at_threshold,
            &realized,
        ),
    );

    assert_eq!(decision.reason, Reason::NoTrigger);
}

#[test]
fn relative_drift_divides_by_the_target() {
    let target = weights(&[("AAPL", 0.2)]);
    // A 0.1 weight move on a 0.2 target is 50% relative drift: a 0.6 band
    // passes, a 0.4 band trips.
    let realized = weights(&[("AAPL", 0.3)]);
    let mut policy = policy(Schedule::MonthEnd);
    policy.drift = Some(DriftThreshold::Relative(0.6));
    let mut state = RebalanceState::new();
    state.step(
        &policy,
        &tick(session(0, 2), Some(session(1, 3)), 1e6, &target, &realized),
    );
    let looser = state.step(
        &policy,
        &tick(session(1, 3), Some(session(2, 4)), 1e6, &target, &realized),
    );
    assert_eq!(looser.reason, Reason::NoTrigger);

    policy.drift = Some(DriftThreshold::Relative(0.4));
    let mut state = RebalanceState::new();
    state.step(
        &policy,
        &tick(session(0, 2), Some(session(1, 3)), 1e6, &target, &realized),
    );
    let tighter = state.step(
        &policy,
        &tick(session(1, 3), Some(session(2, 4)), 1e6, &target, &realized),
    );
    assert_eq!(tighter.reason, Reason::Drift);
}

#[test]
fn an_exited_position_with_no_target_drifts_by_its_own_size() {
    let target = weights(&[]);
    let realized = weights(&[("AAPL", 0.05)]);
    let mut policy = policy(Schedule::MonthEnd);
    policy.drift = Some(DriftThreshold::Relative(0.01));
    let mut state = RebalanceState::new();
    state.step(
        &policy,
        &tick(session(0, 2), Some(session(1, 3)), 1e6, &target, &realized),
    );

    let decision = state.step(
        &policy,
        &tick(session(1, 3), Some(session(2, 4)), 1e6, &target, &realized),
    );

    assert_eq!(decision.reason, Reason::Drift);
}

#[test]
fn the_turnover_budget_refuses_the_trade_that_would_exceed_it() {
    let target = weights(&[("AAPL", 0.5)]);
    let realized = weights(&[]);
    let mut policy = policy(Schedule::EverySession);
    policy.max_annual_turnover = Some(0.4);
    let mut state = RebalanceState::new();

    let first = state.step(
        &policy,
        &tick(session(0, 2), Some(session(1, 3)), 1e6, &target, &realized),
    );
    assert_eq!(first.reason, Reason::Initial);

    // The trade costs 0.5 of NAV, past the 0.4 budget, so the next session is
    // vetoed instead of submitting it a second time.
    let vetoed = state.step(
        &policy,
        &tick(session(1, 3), Some(session(2, 4)), 1e6, &target, &realized),
    );
    assert_eq!(vetoed.reason, Reason::TurnoverBudget);
    assert!(!vetoed.trade());
}

#[test]
fn a_fill_spends_budget_until_the_window_rolls_it_off() {
    let target = weights(&[("AAPL", 0.5)]);
    let realized = weights(&[]);
    let mut policy = policy(Schedule::EverySession);
    // The trade costs 0.5, so the budget has to sit above that for the roll to
    // be what decides it: 0.05 spent + 0.5 proposed is over 0.52, 0.5 alone is not.
    policy.max_annual_turnover = Some(0.52);
    let mut state = RebalanceState::new();
    state.record_fill(1_000_000.0 * 0.05, 1_000_000.0);
    assert!((state.turnover() - 0.05).abs() < 1e-12);

    // Session zero is exempt from the budget, so the window is rolled from
    // session one: 252 zero fills overwrite every slot, the recorded 0.05
    // included.
    for index in 1..253 {
        let decision = state.step(
            &policy,
            &tick(
                session(index, 2),
                Some(session(index + 1, 3)),
                1e6,
                &target,
                &realized,
            ),
        );
        assert_eq!(decision.reason, Reason::TurnoverBudget, "session {index}");
        state.record_fill(0.0, 1_000_000.0);
    }

    assert_eq!(state.turnover(), 0.0);
    let after = state.step(
        &policy,
        &tick(
            session(253, 2),
            Some(session(254, 3)),
            1e6,
            &target,
            &realized,
        ),
    );
    // The 0.5 trade fits once the 0.05 fill has rolled out of the window.
    assert_eq!(after.reason, Reason::Calendar);
    assert!(after.trade());
}

const fn breaker_policy() -> RebalancePolicy {
    let mut policy = policy(Schedule::MonthEnd);
    policy.breaker = Some(BreakerConfig {
        max_drawdown: -0.10,
        action: BreakerAction::Flatten,
        cooldown_sessions: 3,
    });
    policy
}

#[test]
fn a_zero_signal_threshold_stays_quiet_when_the_target_is_unchanged() {
    // With no movement the difference is exactly 0.0. `>` keeps that quiet and
    // `>=` would fire on every session, re-trading a book that never moved.
    let target = weights(&[("AAPL", 0.2)]);
    let mut policy = policy(Schedule::MonthEnd);
    policy.signal_change = Some(0.0);
    let mut state = RebalanceState::new();
    state.step(
        &policy,
        &tick(session(0, 2), Some(session(1, 3)), 1e6, &target, &target),
    );

    let decision = state.step(
        &policy,
        &tick(session(1, 3), Some(session(2, 4)), 1e6, &target, &target),
    );
    assert_eq!(decision.reason, Reason::NoTrigger);
}

#[test]
fn a_zero_drift_threshold_stays_quiet_when_nothing_drifted() {
    let target = weights(&[("AAPL", 0.2)]);
    let mut policy = policy(Schedule::MonthEnd);
    policy.drift = Some(DriftThreshold::Absolute(0.0));
    let mut state = RebalanceState::new();
    state.step(
        &policy,
        &tick(session(0, 2), Some(session(1, 3)), 1e6, &target, &target),
    );

    let decision = state.step(
        &policy,
        &tick(session(1, 3), Some(session(2, 4)), 1e6, &target, &target),
    );
    assert_eq!(decision.reason, Reason::NoTrigger);
}

#[test]
fn a_drawdown_of_exactly_the_threshold_does_not_trip_the_breaker() {
    // 500_000 / 1_000_000 - 1 is exactly -0.5 in binary, so this is the
    // boundary itself: `-0.5 < -0.5` is false and the breaker must stay quiet.
    let target = weights(&[("AAPL", 1.0)]);
    let mut policy = policy(Schedule::MonthEnd);
    policy.breaker = Some(BreakerConfig {
        max_drawdown: -0.5,
        action: BreakerAction::Flatten,
        cooldown_sessions: 2,
    });
    let mut state = RebalanceState::new();

    state.step(
        &policy,
        &tick(
            session(0, 2),
            Some(session(1, 3)),
            1_000_000.0,
            &target,
            &target,
        ),
    );
    let at_threshold = state.step(
        &policy,
        &tick(
            session(1, 3),
            Some(session(2, 4)),
            500_000.0,
            &target,
            &target,
        ),
    );

    assert_eq!(at_threshold.reason, Reason::NoTrigger);
}

#[test]
fn the_peak_ratchets_up_and_resets_to_the_trough_on_reentry() {
    let target = weights(&[("AAPL", 1.0)]);
    let mut policy = breaker_policy();
    policy.breaker = Some(BreakerConfig {
        max_drawdown: -0.10,
        action: BreakerAction::Flatten,
        cooldown_sessions: 1,
    });
    let mut state = RebalanceState::new();
    assert_eq!(state.peak_nav(), 0.0, "no session has set a peak yet");

    state.step(
        &policy,
        &tick(
            session(0, 2),
            Some(session(1, 3)),
            1_000_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(state.peak_nav(), 1_000_000.0);

    // A lower NAV does not lower the peak; only the re-entry session does.
    let tripped = state.step(
        &policy,
        &tick(
            session(1, 3),
            Some(session(2, 4)),
            800_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(state.peak_nav(), 1_000_000.0);
    state.record_reconciled(tripped.reason, 1);

    let reentry = state.step(
        &policy,
        &tick(
            session(2, 4),
            Some(session(3, 5)),
            800_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(reentry.reason, Reason::PostCooldown);
    assert_eq!(
        state.peak_nav(),
        800_000.0,
        "re-entry resets the baseline to the trough so the frozen drawdown cannot re-trip"
    );
}

#[test]
fn the_breaker_trips_strictly_below_the_drawdown() {
    let target = weights(&[("AAPL", 1.0)]);
    let policy = breaker_policy();
    let mut state = RebalanceState::new();

    state.step(
        &policy,
        &tick(
            session(0, 2),
            Some(session(1, 3)),
            1_000_000.0,
            &target,
            &target,
        ),
    );
    let at_threshold = state.step(
        &policy,
        &tick(
            session(1, 3),
            Some(session(2, 4)),
            900_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(at_threshold.reason, Reason::NoTrigger);

    let below = state.step(
        &policy,
        &tick(
            session(2, 4),
            Some(session(3, 5)),
            899_999.0,
            &target,
            &target,
        ),
    );
    assert_eq!(below.reason, Reason::Breaker);
    assert_eq!(below.weights.get(&name("AAPL")), 0.0);
}

#[test]
fn the_cooldown_starts_when_the_exit_reconciles_and_holds_for_n_minus_one() {
    let target = weights(&[("AAPL", 1.0)]);
    let policy = breaker_policy();
    let mut state = RebalanceState::new();

    state.step(
        &policy,
        &tick(
            session(0, 2),
            Some(session(1, 3)),
            1_000_000.0,
            &target,
            &target,
        ),
    );
    let tripped = state.step(
        &policy,
        &tick(
            session(1, 3),
            Some(session(2, 4)),
            800_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(tripped.reason, Reason::Breaker);
    // The trigger bar only emits; the clock starts when the book is flat.
    assert_eq!(state.breaker(), Breaker::Armed);

    state.record_submitted(tripped.reason);
    assert_eq!(state.breaker(), Breaker::ExitPending);

    // While the exit works, the drawdown is not re-measured even though it is
    // deeper than the trigger.
    let pending = state.step(
        &policy,
        &tick(
            session(2, 4),
            Some(session(3, 5)),
            500_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(pending.reason, Reason::NoTrigger);

    state.record_reconciled(Reason::Breaker, 3);
    assert_eq!(state.breaker(), Breaker::Cooldown { left: 3 });

    let first = state.step(
        &policy,
        &tick(
            session(3, 5),
            Some(session(4, 6)),
            700_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(first.reason, Reason::Cooldown);
    let second = state.step(
        &policy,
        &tick(
            session(4, 6),
            Some(session(5, 7)),
            700_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(second.reason, Reason::Cooldown);

    // cooldown_sessions = 3 suppresses two sessions, then re-enters.
    let reentry = state.step(
        &policy,
        &tick(
            session(5, 7),
            Some(session(6, 8)),
            700_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(reentry.reason, Reason::PostCooldown);
    assert_eq!(reentry.weights.get(&name("AAPL")), 1.0);
}

#[test]
fn a_one_session_cooldown_reenters_on_the_next_session() {
    let target = weights(&[("AAPL", 1.0)]);
    let mut policy = breaker_policy();
    policy.breaker = Some(BreakerConfig {
        max_drawdown: -0.10,
        action: BreakerAction::Flatten,
        cooldown_sessions: 1,
    });
    let mut state = RebalanceState::new();

    state.step(
        &policy,
        &tick(
            session(0, 2),
            Some(session(1, 3)),
            1_000_000.0,
            &target,
            &target,
        ),
    );
    state.step(
        &policy,
        &tick(
            session(1, 3),
            Some(session(2, 4)),
            800_000.0,
            &target,
            &target,
        ),
    );
    state.record_reconciled(Reason::Breaker, 1);

    let reentry = state.step(
        &policy,
        &tick(
            session(2, 4),
            Some(session(3, 5)),
            800_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(reentry.reason, Reason::PostCooldown);
}

#[test]
fn a_breaker_that_needs_no_orders_starts_its_cooldown_on_the_same_session() {
    let flat = weights(&[]);
    let mut policy = breaker_policy();
    policy.breaker = Some(BreakerConfig {
        max_drawdown: -0.10,
        action: BreakerAction::Flatten,
        cooldown_sessions: 2,
    });
    let mut state = RebalanceState::new();

    state.step(
        &policy,
        &tick(
            session(0, 2),
            Some(session(1, 3)),
            1_000_000.0,
            &flat,
            &flat,
        ),
    );
    let tripped = state.step(
        &policy,
        &tick(session(1, 3), Some(session(2, 4)), 800_000.0, &flat, &flat),
    );
    assert_eq!(tripped.reason, Reason::Breaker);

    // Already flat: nothing to submit, so no ExitPending, and the clock starts.
    state.record_reconciled(tripped.reason, 2);
    assert_eq!(state.breaker(), Breaker::Cooldown { left: 2 });
}

#[test]
fn reentry_parks_ordinary_rules_until_its_orders_reconcile() {
    let target = weights(&[("AAPL", 1.0)]);
    let mut policy = breaker_policy();
    policy.breaker = Some(BreakerConfig {
        max_drawdown: -0.10,
        action: BreakerAction::Flatten,
        cooldown_sessions: 1,
    });
    let mut state = RebalanceState::new();

    state.step(
        &policy,
        &tick(
            session(0, 2),
            Some(session(1, 3)),
            1_000_000.0,
            &target,
            &target,
        ),
    );
    state.step(
        &policy,
        &tick(
            session(1, 3),
            Some(session(2, 4)),
            800_000.0,
            &target,
            &target,
        ),
    );
    state.record_reconciled(Reason::Breaker, 1);
    let reentry = state.step(
        &policy,
        &tick(
            session(2, 4),
            Some(session(3, 5)),
            800_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(reentry.reason, Reason::PostCooldown);
    state.record_submitted(reentry.reason);
    assert_eq!(state.breaker(), Breaker::ReentryPending);

    // A calendar-eligible session here must wait for the re-entry to fill, or
    // the book would have two intents working at once.
    let waiting = state.step(
        &policy,
        &tick(
            session_in(3, 11, 30),
            Some(session_in(4, 12, 1)),
            800_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(waiting.reason, Reason::NoTrigger);

    state.record_reconciled(Reason::PostCooldown, 1);
    assert_eq!(state.breaker(), Breaker::Armed);
}

#[test]
fn a_minimum_cooldown_is_one_session() {
    // `record_reconciled` floors the hold at one, so a configured zero still
    // parks the book for one call before re-entering rather than re-entering
    // on the same call.
    let target = weights(&[("AAPL", 1.0)]);
    let policy = breaker_policy();
    let mut state = RebalanceState::new();

    state.record_reconciled(Reason::Breaker, 0);
    assert_eq!(state.breaker(), Breaker::Cooldown { left: 1 });

    let reentry = state.step(
        &policy,
        &tick(
            session(0, 2),
            Some(session(1, 3)),
            1_000_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(reentry.reason, Reason::PostCooldown);
    assert_eq!(state.breaker(), Breaker::Armed);
}

#[test]
fn the_turnover_gate_is_strict_at_the_budget() {
    let target = weights(&[("AAPL", 0.5)]);
    let realized = weights(&[]);
    let mut policy = policy(Schedule::EverySession);
    // The trade costs exactly 0.5, so a 0.5 budget must let it through.
    policy.max_annual_turnover = Some(0.5);
    let mut state = RebalanceState::new();

    let at_budget = state.step(
        &policy,
        &tick(session(1, 2), Some(session(2, 3)), 1e6, &target, &realized),
    );
    assert_eq!(at_budget.reason, Reason::Calendar);
}

#[test]
fn the_signal_threshold_is_strict_at_the_threshold() {
    let realized = weights(&[("AAPL", 0.2)]);
    let first = weights(&[("AAPL", 0.2)]);
    let at_threshold = weights(&[("AAPL", 0.300_000_000_1)]);
    let mut policy = policy(Schedule::MonthEnd);
    policy.signal_change = Some(0.1);
    let mut state = RebalanceState::new();
    state.step(
        &policy,
        &tick(session(0, 2), Some(session(1, 3)), 1e6, &first, &realized),
    );

    // The float difference is one ulp over the threshold, so this fires. The
    // exact-equality case is covered in `the_threshold_is_strict_on_both_signal_and_drift`.
    let decision = state.step(
        &policy,
        &tick(
            session(1, 3),
            Some(session(2, 4)),
            1e6,
            &at_threshold,
            &realized,
        ),
    );
    assert_eq!(decision.reason, Reason::SignalChange);
}

#[test]
fn the_breaker_and_its_reentry_bypass_the_turnover_budget() {
    let target = weights(&[("AAPL", 1.0)]);
    let mut policy = breaker_policy();
    policy.max_annual_turnover = Some(0.0);
    policy.breaker = Some(BreakerConfig {
        max_drawdown: -0.10,
        action: BreakerAction::Flatten,
        cooldown_sessions: 1,
    });
    let mut state = RebalanceState::new();

    let initial = state.step(
        &policy,
        &tick(
            session(0, 2),
            Some(session(1, 3)),
            1_000_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(initial.reason, Reason::Initial);
    assert_eq!(initial.min_trade_weight(0.25), 0.25);

    let tripped = state.step(
        &policy,
        &tick(
            session(1, 3),
            Some(session(2, 4)),
            800_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(tripped.reason, Reason::Breaker);
    assert_eq!(tripped.min_trade_weight(0.25), 0.0);

    state.record_reconciled(Reason::Breaker, 1);
    let reentry = state.step(
        &policy,
        &tick(
            session(2, 4),
            Some(session(3, 5)),
            800_000.0,
            &target,
            &target,
        ),
    );
    assert_eq!(reentry.reason, Reason::PostCooldown);
    assert_eq!(reentry.min_trade_weight(0.25), 0.0);
}

#[test]
fn halve_takes_half_the_target() {
    let target = weights(&[("AAPL", 0.8)]);
    let mut policy = breaker_policy();
    policy.breaker = Some(BreakerConfig {
        max_drawdown: -0.10,
        action: BreakerAction::Halve,
        cooldown_sessions: 5,
    });
    let mut state = RebalanceState::new();

    state.step(
        &policy,
        &tick(
            session(0, 2),
            Some(session(1, 3)),
            1_000_000.0,
            &target,
            &target,
        ),
    );
    let tripped = state.step(
        &policy,
        &tick(
            session(1, 3),
            Some(session(2, 4)),
            800_000.0,
            &target,
            &target,
        ),
    );

    assert_eq!(tripped.reason, Reason::Breaker);
    assert!((tripped.weights.get(&name("AAPL")) - 0.4).abs() < f64::EPSILON);
}

#[test]
fn a_peak_of_zero_never_trips_the_breaker() {
    // NAV 0 cannot come from an account snapshot, but the guard keeps a
    // hand-built tick from dividing by zero and reporting a drawdown.
    let target = weights(&[("AAPL", 0.5)]);
    let policy = breaker_policy();
    let mut state = RebalanceState::new();

    let decision = state.step(
        &policy,
        &tick(session(1, 2), Some(session(2, 3)), 0.0, &target, &target),
    );

    assert_ne!(decision.reason, Reason::Breaker);
}

#[test]
fn the_initial_session_is_exempt_from_the_turnover_budget() {
    let target = weights(&[("AAPL", 0.9)]);
    let realized = weights(&[]);
    let mut policy = policy(Schedule::EverySession);
    // Any positive cost exceeds a zero budget, so only the bar-zero exemption
    // can let this through.
    policy.max_annual_turnover = Some(0.0);
    let mut state = RebalanceState::new();

    let decision = state.step(
        &policy,
        &tick(session(0, 2), Some(session(1, 3)), 1e6, &target, &realized),
    );

    assert_eq!(decision.reason, Reason::Initial);
}

/// A wide sweep of epoch days, both directions. Days before 1970 push the
/// reference's `shifted` negative, and years before 1 CE push `year` negative,
/// so this is what covers the era-correction arithmetic that a modern-date
/// sample never reaches.
#[test]
fn epoch_days_round_trip_across_the_whole_representable_past_and_future() {
    for days in (-1_000_000..=1_000_000).step_by(7) {
        assert_eq!(
            CivilDate::from_epoch_days(days).epoch_days(),
            days,
            "{days}"
        );
    }
    // The neighbours of each era boundary are where a wrong correction is
    // off by a whole 400-year cycle rather than by a day.
    for boundary in [-719_468_i64, -146_097, 0, 146_097, 719_468] {
        for days in (boundary - 3)..=(boundary + 3) {
            assert_eq!(
                CivilDate::from_epoch_days(days).epoch_days(),
                days,
                "{days}"
            );
        }
    }
}

#[test]
fn weekday_is_monday_zero() {
    // 1970-01-01 was a Thursday, 2026-11-30 is a Monday.
    assert_eq!(
        CivilDate {
            year: 1970,
            month: 1,
            day: 1
        }
        .weekday(),
        3
    );
    assert_eq!(
        CivilDate {
            year: 2026,
            month: 11,
            day: 30
        }
        .weekday(),
        0
    );
}

#[test]
fn a_date_round_trips_through_epoch_days() {
    for days in [-10_000_i64, -1, 0, 1, 19_000, 20_800, 100_000] {
        assert_eq!(CivilDate::from_epoch_days(days).epoch_days(), days);
    }
}

/// Every date in a four-year window, including a leap day and both sides of
/// the era boundary, converted both ways. A single arithmetic mutant in the
/// civil-date conversion survives a handful of samples but not this sweep.
#[test]
fn every_day_of_four_years_round_trips_and_lands_in_a_real_month() {
    // 2023-01-01 through 2026-12-31, a window that holds 2024-02-29.
    let start = CivilDate {
        year: 2023,
        month: 1,
        day: 1,
    }
    .epoch_days();
    let end = CivilDate {
        year: 2026,
        month: 12,
        day: 31,
    }
    .epoch_days();

    for days in start..=end {
        let date = CivilDate::from_epoch_days(days);
        assert_eq!(date.epoch_days(), days, "{date:?} round trip");
        assert!((1..=12).contains(&date.month), "{date:?} month");
        assert!((1..=31).contains(&date.day), "{date:?} day");
    }

    // A negative-era date exercises the `shifted < 0` branch.
    let ancient = CivilDate {
        year: 1200,
        month: 2,
        day: 29,
    };
    assert_eq!(CivilDate::from_epoch_days(ancient.epoch_days()), ancient);
}

#[test]
fn restore_adds_the_ring_back_up_and_does_not_keep_a_sum() {
    let mut memory = RebalanceState::new().export();
    memory.turnover[0] = 0.25;
    memory.turnover[251] = 0.5;
    memory.turnover_next = 4;

    let restored = RebalanceState::restore(memory).expect("finite ring");
    // 0.25 and 0.5 are dyadic, so the sum is exact. A stored sum could disagree.
    assert_eq!(restored.turnover().to_bits(), 0.75_f64.to_bits());
}

#[test]
fn restore_rejects_a_memory_the_gate_would_not_write() {
    let mut nan_peak = RebalanceState::new().export();
    nan_peak.peak_nav = f64::NAN;
    assert_eq!(
        RebalanceState::restore(nan_peak).expect_err("nan peak"),
        MemoryError::Peak
    );

    let mut negative_slot = RebalanceState::new().export();
    negative_slot.turnover[3] = -0.01;
    assert_eq!(
        RebalanceState::restore(negative_slot).expect_err("negative slot"),
        MemoryError::Turnover
    );

    let mut outside = RebalanceState::new().export();
    outside.turnover_next = TURNOVER_WINDOW;
    assert_eq!(
        RebalanceState::restore(outside).expect_err("next slot"),
        MemoryError::Turnover
    );

    let mut cooldown = RebalanceState::new().export();
    cooldown.breaker = Breaker::Cooldown { left: 0 };
    assert_eq!(
        RebalanceState::restore(cooldown).expect_err("empty cooldown"),
        MemoryError::Breaker
    );

    let mut short = RebalanceState::new().export();
    short.previous_target = Some(weights(&[("AAA", -0.1)]));
    assert_eq!(
        RebalanceState::restore(short).expect_err("short weight"),
        MemoryError::Weight
    );

    let mut undated = RebalanceState::new().export();
    undated.peak_nav = 1.0;
    undated.previous_session = Some(Session {
        index: 1,
        date: CivilDate {
            year: 2026,
            month: 13,
            day: 1,
        },
    });
    assert_eq!(
        RebalanceState::restore(undated).expect_err("month"),
        MemoryError::Date
    );

    let mut baseless = RebalanceState::new().export();
    baseless.previous_session = Some(session(1, 2));
    assert_eq!(
        RebalanceState::restore(baseless).expect_err("zero peak"),
        MemoryError::Peak
    );
}

#[test]
fn february_twenty_ninth_is_a_leap_day() {
    let leap = CivilDate {
        year: 2024,
        month: 2,
        day: 29,
    };
    assert_eq!(CivilDate::from_epoch_days(leap.epoch_days()), leap);
    let march_first = CivilDate {
        year: 2024,
        month: 3,
        day: 1,
    };
    assert_eq!(leap.epoch_days() + 1, march_first.epoch_days());
}

mod restore_properties {
    use super::*;
    use proptest::prelude::*;

    /// A weight `step` can store: finite, nonnegative, and at most ten.
    fn a_stored_weight() -> impl Strategy<Value = f64> {
        0.0..=10.0_f64
    }

    /// A ring slot `record_fill` can write: finite and nonnegative.
    fn a_slot() -> impl Strategy<Value = f64> {
        prop_oneof![Just(0.0), 0.0..=1e6_f64, Just(f64::MAX)]
    }

    /// A peak `step` can set: finite and positive.
    fn a_peak() -> impl Strategy<Value = f64> {
        5e-324..=1e12_f64
    }

    /// A date inside both ranges `validate_memory` accepts.
    fn a_date() -> impl Strategy<Value = CivilDate> {
        (1u8..=12, 1u8..=31).prop_map(|(month, day)| CivilDate {
            year: 2026,
            month,
            day,
        })
    }

    /// A breaker a session can leave the gate in. A cooldown always has at least
    /// one session left, which is the floor `record_reconciled` applies.
    fn a_breaker() -> impl Strategy<Value = Breaker> {
        prop_oneof![
            Just(Breaker::Armed),
            Just(Breaker::ExitPending),
            Just(Breaker::ReentryPending),
            (1u32..=u32::try_from(TURNOVER_WINDOW).expect("252 fits a u32"))
                .prop_map(|left| Breaker::Cooldown { left }),
        ]
    }

    /// A ring made of `slot` values.
    fn a_ring<R>(slot: R) -> impl Strategy<Value = [f64; TURNOVER_WINDOW]>
    where
        R: Strategy<Value = f64>,
    {
        proptest::collection::vec(slot, TURNOVER_WINDOW).prop_map(|slots| {
            let mut ring = [0.0; TURNOVER_WINDOW];
            for (slot, value) in ring.iter_mut().zip(slots) {
                *slot = value;
            }
            ring
        })
    }

    fn a_session() -> impl Strategy<Value = Session> {
        a_date().prop_map(|date| Session { index: 3, date })
    }

    /// A whole memory the gate's own methods can produce.
    ///
    /// A gate that has run no session has no peak, an armed breaker and no
    /// target; once it has run one, every field below is something `step` and
    /// `record_fill` leave behind.
    fn a_writable_memory() -> impl Strategy<Value = RebalanceMemory> {
        (
            proptest::option::of(a_session()),
            a_breaker(),
            proptest::option::of(a_stored_weight()),
            0usize..TURNOVER_WINDOW,
            a_ring(a_slot()),
        )
            .prop_map(|(session, breaker, weight, next, turnover)| {
                session.map_or(
                    RebalanceMemory {
                        peak_nav: 0.0,
                        breaker: Breaker::Armed,
                        previous_target: None,
                        previous_session: None,
                        turnover_next: next,
                        turnover,
                    },
                    |session| RebalanceMemory {
                        peak_nav: 1_000_000.0,
                        breaker,
                        previous_target: Some(weights(&[("AAA", weight.unwrap_or(0.25))])),
                        previous_session: Some(session),
                        turnover_next: next,
                        turnover,
                    },
                )
            })
    }

    /// A slot value that may be outside what `record_fill` writes.
    fn a_raw_slot() -> impl Strategy<Value = f64> {
        prop_oneof![
            a_slot(),
            Just(f64::NAN),
            Just(f64::INFINITY),
            Just(-1.0),
            Just(-1e-9),
        ]
    }

    /// A weight that may be outside what `step` stores.
    ///
    /// `TargetWeights::new` refuses a negative, oversized or non-finite weight,
    /// so a corrupted book comes from `scaled`, the same route the breaker's own
    /// actions take.
    fn a_raw_target() -> impl Strategy<Value = TargetWeights> {
        (
            a_stored_weight(),
            prop_oneof![Just(1.0), Just(1.5), Just(11.0), Just(-1.0), Just(f64::NAN)],
        )
            .prop_map(|(weight, factor)| weights(&[("AAA", weight)]).scaled(factor))
    }

    /// A peak that may be outside what `step` sets.
    fn a_raw_peak() -> impl Strategy<Value = f64> {
        prop_oneof![a_peak(), Just(f64::NAN), Just(0.0), Just(-1.0)]
    }

    /// A breaker that may be one the gate cannot be left in.
    fn a_raw_breaker() -> impl Strategy<Value = Breaker> {
        prop_oneof![a_breaker(), Just(Breaker::Cooldown { left: 0 })]
    }

    /// A date that may be outside a real month and day.
    fn a_raw_date() -> impl Strategy<Value = CivilDate> {
        prop_oneof![
            a_date(),
            Just(CivilDate {
                year: 2026,
                month: 13,
                day: 1
            }),
            Just(CivilDate {
                year: 2026,
                month: 1,
                day: 32
            })
        ]
    }

    /// Any memory at all, with each field independently allowed to be one the
    /// gate cannot write.
    fn any_memory() -> impl Strategy<Value = RebalanceMemory> {
        (
            a_raw_peak(),
            a_raw_breaker(),
            proptest::option::of(a_raw_target()),
            proptest::option::of(a_raw_date()),
            0usize..=TURNOVER_WINDOW,
            a_ring(a_raw_slot()),
        )
            .prop_map(
                |(peak_nav, breaker, target, date, turnover_next, turnover)| RebalanceMemory {
                    peak_nav,
                    breaker,
                    previous_target: target,
                    previous_session: date.map(|date| Session { index: 3, date }),
                    turnover_next,
                    turnover,
                },
            )
    }

    proptest! {
        /// Every memory the gate writes comes back through `restore` unchanged.
        ///
        /// `export` copies private fields out and `restore` copies them back, so a
        /// round trip is the whole claim the snapshot boundary makes. A guard that
        /// rejects a writable memory, or a restore that rewrites a field, breaks
        /// the next process's drawdown baseline.
        #[test]
        fn a_writable_memory_survives_a_round_trip(memory in a_writable_memory()) {
            let restored = RebalanceState::restore(memory.clone()).expect("the gate can write this");
            prop_assert_eq!(restored.export(), memory);
        }

        /// `restore` refuses exactly the memories the gate's own methods cannot
        /// write, and accepts every other one unchanged.
        ///
        /// The check below re-derives the verdict from the fields alone, so it
        /// pins the bounds rather than the wording: a slot that is not a finite
        /// nonnegative fraction, a next index off the ring, a weight outside
        /// `0..=10`, a cooldown with nothing left, a date outside a month and a
        /// day, a peak that is not a finite baseline, and the fields a session
        /// must be present for.
        #[test]
        fn restore_refuses_exactly_what_the_gate_cannot_write(memory in any_memory()) {
            let bad_ring = memory.turnover.iter().any(|slot| !slot.is_finite() || *slot < 0.0)
                || memory.turnover_next >= TURNOVER_WINDOW;
            let bad_weight = memory.previous_target.as_ref().is_some_and(|target| {
                target
                    .iter()
                    .any(|(_, weight)| !weight.is_finite() || !(0.0..=10.0).contains(&weight))
            });
            let empty_cooldown = matches!(memory.breaker, Breaker::Cooldown { left: 0 });
            let unwritable = if bad_ring || bad_weight || empty_cooldown {
                true
            } else {
                match memory.previous_session {
                    None => {
                        memory.breaker != Breaker::Armed
                            || memory.previous_target.is_some()
                            || memory.peak_nav != 0.0
                    }
                    Some(session) => {
                        !(1..=12).contains(&session.date.month)
                            || !(1..=31).contains(&session.date.day)
                            || !memory.peak_nav.is_finite()
                            || memory.peak_nav <= 0.0
                    }
                }
            };

            match RebalanceState::restore(memory.clone()) {
                Ok(restored) => {
                    prop_assert!(!unwritable, "accepted a memory with an unwritable field: {memory:?}");
                    prop_assert_eq!(restored.export(), memory);
                }
                Err(_) => prop_assert!(unwritable, "refused a writable memory: {memory:?}"),
            }
        }
    }
}

#[test]
fn the_reason_words_are_the_persisted_literals() {
    // These words are the `state.snap` and packet format: a rename in both
    // directions would round trip and still break every file already written,
    // so each one is pinned here by its literal.
    assert_eq!(Reason::Initial.word(), "initial");
    assert_eq!(Reason::Calendar.word(), "calendar");
    assert_eq!(Reason::SignalChange.word(), "signal-change");
    assert_eq!(Reason::Drift.word(), "drift");
    assert_eq!(Reason::Breaker.word(), "breaker");
    assert_eq!(Reason::PostCooldown.word(), "post-cooldown");
    assert_eq!(Reason::NoTrigger.word(), "no-trigger");
    assert_eq!(Reason::Cooldown.word(), "cooldown");
    assert_eq!(Reason::TurnoverBudget.word(), "turnover-budget");
}

#[test]
fn every_reason_word_round_trips_and_no_two_share_one() {
    // The snapshot and the packet both write these words, so a duplicate or a
    // gap here is a file two readers cannot agree on.
    let words: Vec<&str> = [
        Reason::Initial,
        Reason::Calendar,
        Reason::SignalChange,
        Reason::Drift,
        Reason::Breaker,
        Reason::PostCooldown,
        Reason::NoTrigger,
        Reason::Cooldown,
        Reason::TurnoverBudget,
    ]
    .iter()
    .map(|reason| reason.word())
    .collect();
    let unique: std::collections::BTreeSet<&&str> = words.iter().collect();
    assert_eq!(unique.len(), words.len(), "a word spells two reasons");
    for (reason, word) in [
        Reason::Initial,
        Reason::Calendar,
        Reason::SignalChange,
        Reason::Drift,
        Reason::Breaker,
        Reason::PostCooldown,
        Reason::NoTrigger,
        Reason::Cooldown,
        Reason::TurnoverBudget,
    ]
    .iter()
    .zip(&words)
    {
        assert_eq!(Reason::from_word(word), Some(*reason));
    }
    assert_eq!(Reason::from_word("none"), None, "`none` names no reason");
    assert_eq!(Reason::from_word(""), None);
}
