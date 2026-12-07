// Test helpers included through `#[path]`, so they carry their own lint header.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_used,
    dead_code,
    clippy::trivially_copy_pass_by_ref
)]

//! A Stateright model of the core's three state machines, driven in `model.rs`.
//!
//! The types under test are the shipping ones: [`RebalanceState`] from
//! [`trading_core::policy`] and [`Intent`] from [`trading_core::intent`]. The model
//! supplies only what a live loop cannot choose.
//!
//! - Breaker: the NAV each session sees, and what the shell did with the emitted
//!   target before the next session. A shell that never reconciles is a flatten
//!   that never fills, which is exactly the case a cooldown started too early
//!   would spend by mistake.
//! - Memory: one state per candidate [`RebalanceMemory`], with `restore` as the
//!   only action. A snapshot crosses a process boundary, so `restore` is a guard
//!   over data no live loop wrote, and the rules are about that boundary: a
//!   refused memory must name the fault it has, and an accepted one must export
//!   back to the fields it came in with.
//! - Intent: what a venue reports for each order, and when.
//!
//! Every rule is a `Property::always`, so each is a predicate on one state. A rule
//! about order therefore reads a bounded log the state carries. `tests/model.rs`
//! also drives each predicate onto a hand-built violating state through
//! [`is_not_vacuous`], so no rule can pass by never being exercised.
//!
//! `RebalanceState` keeps a private turnover ring and `f64`s, so the checker state
//! cannot wrap it directly. The state instead records each session's action, and
//! [`BreakerState::sessions`] replays the whole series through the production
//! reducer on demand. That keeps the reducer under test the shipping one, at the
//! cost of an O(n) rebuild per property read, where `n` is bounded by [`SESSIONS`].

use stateright::{Model, Property};

use trading_core::intent::{Action as IntentAction, Intent, OrderTag, Work, next_action};
use trading_core::policy::{
    Breaker, BreakerAction, BreakerConfig, CivilDate, Decision, MemoryError, Reason,
    RebalanceMemory, RebalancePolicy, RebalanceState, Schedule, Session, TURNOVER_WINDOW, Tick,
};
use trading_core::{Instrument, TargetWeights};

/// Sessions a modelled series runs for.
pub const SESSIONS: u32 = 5;

/// NAVs the breaker model explores. `TROUGH` is a 40% loss against `PEAK`, past a
/// breaker set to trip below `-0.10`.
pub const PEAK: f64 = 1_000_000.0;
pub const TROUGH: f64 = 600_000.0;

pub const MAX_DRAWDOWN: f64 = -0.10;

/// A cooldown long enough that two sessions must count down before re-entry.
pub const COOLDOWN: u32 = 2;

/// The order size floor the policy uses, so a bypass is observable.
pub const MIN_TRADE_WEIGHT: f64 = 0.10;

// ---------------------------------------------------------------------------
// Breaker
// ---------------------------------------------------------------------------

/// What the shell did with a decision's target before the next session.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Shell {
    /// Sent nothing, so nothing can reconcile.
    Idle,
    /// Sent orders; still working.
    Submitted,
    /// Sent orders and the book now matches the target.
    Reconciled,
}

/// One session of the series.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Step {
    pub nav: u64,
    pub shell: Shell,
}

const fn policy(cooldown: u32) -> RebalancePolicy {
    RebalancePolicy {
        schedule: Schedule::MonthEnd,
        drift: None,
        signal_change: None,
        min_trade_weight: MIN_TRADE_WEIGHT,
        max_annual_turnover: None,
        breaker: Some(BreakerConfig {
            max_drawdown: MAX_DRAWDOWN,
            action: BreakerAction::Flatten,
            cooldown_sessions: cooldown,
        }),
    }
}

/// The model's policy and books for [`COOLDOWN`], for tests that drive the reducer
/// directly at the same settings the search uses.
#[must_use]
pub const fn policy_for_test() -> RebalancePolicy {
    policy(COOLDOWN)
}

/// The model's two books: the full target and the flat book.
#[must_use]
pub fn books_for_test() -> (TargetWeights, TargetWeights) {
    books()
}

/// The model's tick for one session index and NAV.
#[must_use]
pub const fn tick_for_test<'a>(
    index: u32,
    nav: f64,
    target: &'a TargetWeights,
    realized: &'a TargetWeights,
) -> Tick<'a> {
    tick(index, nav, target, realized)
}

fn books() -> (TargetWeights, TargetWeights) {
    let target = TargetWeights::new([(Instrument::new("AAA"), 1.0)]).expect("one finite weight");
    let flat = TargetWeights::new([]).expect("an empty book is valid");
    (target, flat)
}

const fn tick<'a>(
    index: u32,
    nav: f64,
    target: &'a TargetWeights,
    realized: &'a TargetWeights,
) -> Tick<'a> {
    Tick {
        session: Session {
            index,
            date: CivilDate {
                year: 2026,
                month: 11,
                day: 30,
            },
        },
        // The series ends here, so month-end is reachable without a next session.
        next_session: None,
        nav,
        target,
        realized,
    }
}

/// One session's production output.
///
/// `breaker` is the machine as the session's own `step` call found it, *before*
/// the shell acted. `decision` is that call's answer. The shell's effect on the
/// machine shows up as the next session's `breaker`, which is what makes every rule
/// below a comparison of adjacent entries.
#[derive(Clone, Debug, PartialEq)]
pub struct Session1 {
    pub decision: Decision,
    pub breaker: Breaker,
    /// The peak after the shell acted, for the one rule about when it may fall.
    pub peak: f64,
}

impl Session1 {
    /// Whether this session emitted trades, so a reconcile has something to reach.
    #[must_use]
    pub const fn trades(&self) -> bool {
        trades(self.decision.reason)
    }
}

/// The breaker model: a bounded log of what the loop did.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BreakerModel {
    pub cooldown: u32,
}

impl BreakerModel {
    #[must_use]
    pub const fn new(cooldown: u32) -> Self {
        Self { cooldown }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct BreakerState {
    pub steps: Vec<Step>,
}

impl BreakerState {
    /// Replay the series through the production reducer.
    ///
    /// One rebuild of the machine, one `step`, one `record_submitted` and one
    /// `record_reconciled` per logged step, in order. The peak per session is
    /// returned beside the decision so a rule can see when it fell.
    #[must_use]
    pub fn sessions(&self, cooldown: u32) -> Vec<Session1> {
        let policy = policy(cooldown);
        let (target, flat) = books();
        let mut state = RebalanceState::new();
        let mut out = Vec::with_capacity(self.steps.len());

        for (index, step) in self.steps.iter().enumerate() {
            let nav = f64::from_bits(step.nav);
            // The machine as this session finds it, before the shell acts.
            let breaker = state.breaker();
            let decision = state.step(
                &policy,
                &tick(
                    u32::try_from(index).unwrap_or(u32::MAX),
                    nav,
                    &target,
                    &flat,
                ),
            );

            match step.shell {
                Shell::Idle => {}
                Shell::Submitted => state.record_submitted(decision.reason),
                Shell::Reconciled => {
                    state.record_submitted(decision.reason);
                    state.record_reconciled(decision.reason, cooldown);
                }
            }

            out.push(Session1 {
                decision,
                breaker,
                peak: state.peak_nav(),
            });
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Action {
    /// Run one session at `nav`, with the shell idle afterwards.
    Session { nav: u64 },
    /// The shell sent the previous decision's orders.
    Submit,
    /// The shell got the previous decision's target to the book.
    Reconcile,
}

impl Model for BreakerModel {
    type State = BreakerState;
    type Action = Action;

    fn init_states(&self) -> Vec<Self::State> {
        vec![BreakerState { steps: Vec::new() }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.steps.len() >= SESSIONS as usize {
            return;
        }
        if state
            .steps
            .last()
            .is_some_and(|step| step.shell == Shell::Submitted)
        {
            // A working target can reconcile, or stay working into the next
            // session, which the `Session` actions below model.
            actions.push(Action::Reconcile);
        }
        for nav in [PEAK, TROUGH] {
            actions.push(Action::Session { nav: nav.to_bits() });
        }
        if state
            .steps
            .last()
            .is_some_and(|step| step.shell == Shell::Idle)
        {
            actions.push(Action::Submit);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        match action {
            Action::Session { nav } => {
                if next.steps.len() >= SESSIONS as usize {
                    return None;
                }
                next.steps.push(Step {
                    nav,
                    shell: Shell::Idle,
                });
                Some(next)
            }
            Action::Submit => {
                let last = next.steps.last_mut()?;
                if last.shell != Shell::Idle {
                    return None;
                }
                last.shell = Shell::Submitted;
                Some(next)
            }
            Action::Reconcile => {
                let last = next.steps.last_mut()?;
                if last.shell != Shell::Submitted {
                    return None;
                }
                last.shell = Shell::Reconciled;
                Some(next)
            }
        }
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always(
                "cooldown_holds_after_a_reconciled_exit",
                cooldown_after_exit,
            ),
            Property::always(
                "no_decision_while_a_target_works",
                no_decision_while_working,
            ),
            Property::always("reentry_from_the_last_cooling_session", reentry_last),
            Property::always("breaker_sessions_bypass_the_size_floor", bypasses_floor),
        ]
    }

    fn within_boundary(&self, state: &Self::State) -> bool {
        state.steps.len() <= SESSIONS as usize
    }
}

/// A cooldown only ever begins from an exit that reconciled.
///
/// This is the rule the whole model exists to prove, so it is stated as the
/// reducer's own precondition rather than re-deriving its transitions. Reading
/// `sessions` in order, a session that finds the machine cooling must have been
/// preceded by a breaker session whose shell reported the exit reconciled. Nothing
/// else can enter `Cooldown`, which is why a flatten that never fills spends no
/// hold.
fn cooldown_after_exit(model: &BreakerModel, state: &BreakerState) -> bool {
    let sessions = state.sessions(model.cooldown);
    sessions.iter().enumerate().all(|(index, session)| {
        if !matches!(session.breaker, Breaker::Cooldown { .. }) {
            return true;
        }
        // Session zero starts armed, so a cooling machine has an earlier session.
        let Some(before) = index.checked_sub(1) else {
            return false;
        };
        let previous = &sessions[before];
        let entered = previous.decision.reason == Reason::Breaker
            && state
                .steps
                .get(before)
                .is_some_and(|step| step.shell == Shell::Reconciled);
        let still_cooling = matches!(previous.breaker, Breaker::Cooldown { .. });
        entered || still_cooling
    })
}

/// A session that runs while a flatten's orders are still working does not trade.
///
/// This is the guard that keeps a half-finished exit from being replaced by a new
/// risk-adding intent. "Still working" is read from the shell's marker on the previous
/// session, not from a re-derived breaker value.
fn no_decision_while_working(_model: &BreakerModel, state: &BreakerState) -> bool {
    let sessions = state.sessions(COOLDOWN);
    sessions.iter().enumerate().all(|(index, session)| {
        let Some(previous) = index.checked_sub(1) else {
            return true;
        };
        let working = state
            .steps
            .get(previous)
            .is_some_and(|step| step.shell == Shell::Submitted);
        if !working {
            return true;
        }
        // The machine the session found is `pending` only if the previous decision was
        // an exit or a re-entry, since nothing else is parked.
        let parked = matches!(
            sessions
                .get(previous)
                .map(|previous| previous.decision.reason),
            Some(Reason::Breaker | Reason::PostCooldown)
        );
        !parked || !session.trades()
    })
}

/// Re-entry is emitted only by a session that found the last cooling slot.
fn reentry_last(_model: &BreakerModel, state: &BreakerState) -> bool {
    state
        .sessions(COOLDOWN)
        .iter()
        .all(|session| match session.breaker {
            Breaker::Cooldown { left } => {
                left <= 1 || session.decision.reason != Reason::PostCooldown
            }
            _ => session.decision.reason != Reason::PostCooldown,
        })
}

/// The breaker and its re-entry bypass the minimum-trade floor, so a flatten is never
/// suppressed for being small.
fn bypasses_floor(model: &BreakerModel, state: &BreakerState) -> bool {
    state
        .sessions(model.cooldown)
        .iter()
        .all(|session| match session.decision.reason {
            Reason::Breaker | Reason::PostCooldown => {
                session.decision.min_trade_weight(MIN_TRADE_WEIGHT) == 0.0
            }
            _ => true,
        })
}
const fn trades(reason: Reason) -> bool {
    matches!(
        reason,
        Reason::Initial
            | Reason::Calendar
            | Reason::SignalChange
            | Reason::Drift
            | Reason::Breaker
            | Reason::PostCooldown
    )
}

// ---------------------------------------------------------------------------
// Memory
// ---------------------------------------------------------------------------

/// The one session every stored memory names, so two cases differ only in the
/// field one of them corrupts.
pub const MEMORY_SESSION: Session = Session {
    index: 3,
    date: CivilDate {
        year: 2026,
        month: 11,
        day: 30,
    },
};

/// The fault a candidate's builder injected, as the model records it.
///
/// A candidate from [`MemoryCandidate::honest`] carries the fault its builder
/// really injected, which is what lets a rule compare production's verdict
/// against it. [`MemoryCase::build`] pairs the two in one function, so the record
/// cannot drift from the snapshot; `tests/model.rs` builds a record that is
/// deliberately wrong to show each rule can reject a state.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Claim {
    /// Nothing was corrupted, so `restore` must accept the memory.
    Accepted,
    Turnover,
    Weight,
    Breaker,
    Target,
    Peak,
    Date,
}

impl Claim {
    /// The error this claim predicts, or `None` when it predicts acceptance.
    #[must_use]
    pub const fn error(self) -> Option<MemoryError> {
        match self {
            Self::Accepted => None,
            Self::Turnover => Some(MemoryError::Turnover),
            Self::Weight => Some(MemoryError::Weight),
            Self::Breaker => Some(MemoryError::Breaker),
            Self::Target => Some(MemoryError::Target),
            Self::Peak => Some(MemoryError::Peak),
            Self::Date => Some(MemoryError::Date),
        }
    }
}

/// A snapshot a shell could hand [`RebalanceState::restore`], named by what it
/// gets wrong.
///
/// Each variant sets exactly one field wrong, or is a shape the gate really
/// writes. The accepted ones include the boundaries the guard compares: a
/// cooldown of one session left, a weight exactly at the ceiling, a ring whose
/// next slot is the last one.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum MemoryCase {
    /// A gate that has run no session.
    Fresh,
    /// A gate that has run a session, armed, with a target and a ring.
    Seasoned,
    /// The last cooling session, so re-entry is next.
    LastCooldown,
    /// A cooldown with sessions left.
    Cooling,
    /// The re-entry orders are still working.
    ReentryPending,
    /// A ring whose next slot is the last one.
    RingAtEnd,
    /// A session on the last day of a year.
    YearEnd,
    /// A stored weight exactly at the gate's ceiling.
    AtCeiling,
    /// A ring slot is NaN.
    NanSlot,
    /// A ring slot is negative.
    NegativeSlot,
    /// The next slot is one past the ring.
    NextPastEnd,
    /// A stored weight is NaN.
    NanWeight,
    /// A stored weight is negative.
    NegativeWeight,
    /// A stored weight is past the gate's ceiling.
    Overweight,
    /// A cooldown with nothing left.
    EmptyCooldown,
    /// No session, but a breaker that is not armed.
    BreakerWithoutSession,
    /// No session, but a target.
    TargetWithoutSession,
    /// No session, but a peak.
    PeakWithoutSession,
    /// A session with a NaN peak.
    NanPeak,
    /// A session with a zero peak.
    ZeroPeak,
    /// A session whose month is outside 1..=12.
    BadMonth,
    /// A session whose day is outside 1..=31.
    BadDay,
}

impl MemoryCase {
    pub const ALL: [Self; 22] = [
        Self::Fresh,
        Self::Seasoned,
        Self::LastCooldown,
        Self::Cooling,
        Self::ReentryPending,
        Self::RingAtEnd,
        Self::YearEnd,
        Self::AtCeiling,
        Self::NanSlot,
        Self::NegativeSlot,
        Self::NextPastEnd,
        Self::NanWeight,
        Self::NegativeWeight,
        Self::Overweight,
        Self::EmptyCooldown,
        Self::BreakerWithoutSession,
        Self::TargetWithoutSession,
        Self::PeakWithoutSession,
        Self::NanPeak,
        Self::ZeroPeak,
        Self::BadMonth,
        Self::BadDay,
    ];

    /// The snapshot this case hands `restore`, and the fault that built it.
    ///
    /// Every arm starts from [`seasoned`] and changes the one field it names, so
    /// the pair in the return value cannot drift from the snapshot: the claim is
    /// written beside the edit that makes it true.
    #[must_use]
    pub fn build(self) -> (RebalanceMemory, Claim) {
        match self {
            Self::Fresh => (RebalanceState::new().export(), Claim::Accepted),
            Self::Seasoned => (seasoned(), Claim::Accepted),
            Self::LastCooldown => (with_breaker(Breaker::Cooldown { left: 1 }), Claim::Accepted),
            Self::Cooling => (
                with_breaker(Breaker::Cooldown { left: COOLDOWN }),
                Claim::Accepted,
            ),
            Self::ReentryPending => (with_breaker(Breaker::ReentryPending), Claim::Accepted),
            Self::RingAtEnd => (with_next(TURNOVER_WINDOW - 1), Claim::Accepted),
            Self::YearEnd => (
                with_session(Session {
                    index: 9,
                    date: CivilDate {
                        year: 2026,
                        month: 12,
                        day: 31,
                    },
                }),
                Claim::Accepted,
            ),
            Self::AtCeiling => (with_weight(10.0), Claim::Accepted),
            Self::NanSlot => (with_slot(5, f64::NAN), Claim::Turnover),
            Self::NegativeSlot => (with_slot(5, -0.5), Claim::Turnover),
            Self::NextPastEnd => (with_next(TURNOVER_WINDOW), Claim::Turnover),
            // `TargetWeights::new` refuses both, so a scaled book is the only way
            // to hand the guard a weight `new` would have rejected.
            Self::NanWeight => (
                with_target(weight_book(1.0).scaled(f64::NAN)),
                Claim::Weight,
            ),
            Self::NegativeWeight => (with_weight(-0.1), Claim::Weight),
            Self::Overweight => (with_target(weight_book(1.0).scaled(11.0)), Claim::Weight),
            Self::EmptyCooldown => (with_breaker(Breaker::Cooldown { left: 0 }), Claim::Breaker),
            // No session, so the only breaker the gate can be in is `Armed`.
            Self::BreakerWithoutSession => (
                RebalanceMemory {
                    breaker: Breaker::ExitPending,
                    ..RebalanceState::new().export()
                },
                Claim::Breaker,
            ),
            Self::TargetWithoutSession => (
                RebalanceMemory {
                    previous_target: Some(weight_book(0.25)),
                    ..RebalanceState::new().export()
                },
                Claim::Target,
            ),
            Self::PeakWithoutSession => (
                RebalanceMemory {
                    peak_nav: 1.0,
                    ..RebalanceState::new().export()
                },
                Claim::Peak,
            ),
            Self::NanPeak => (with_peak(f64::NAN), Claim::Peak),
            Self::ZeroPeak => (with_peak(0.0), Claim::Peak),
            Self::BadMonth => (
                with_session(Session {
                    index: 9,
                    date: CivilDate {
                        year: 2026,
                        month: 13,
                        day: 1,
                    },
                }),
                Claim::Date,
            ),
            Self::BadDay => (
                with_session(Session {
                    index: 9,
                    date: CivilDate {
                        year: 2026,
                        month: 1,
                        day: 32,
                    },
                }),
                Claim::Date,
            ),
        }
    }
}

fn weight_book(weight: f64) -> TargetWeights {
    // `TargetWeights::new` refuses what the gate's own guard refuses, so a weight
    // this constructor takes is always one `validate_memory` has to judge.
    TargetWeights::new([(Instrument::new("AAA"), weight)]).expect("a finite weight")
}

/// A gate that has run one session: a peak, an armed breaker, a target, a date
/// and a ring with two slots filled.
fn seasoned() -> RebalanceMemory {
    let mut memory = RebalanceMemory {
        peak_nav: PEAK,
        breaker: Breaker::Armed,
        previous_target: Some(weight_book(0.25)),
        previous_session: Some(MEMORY_SESSION),
        turnover_next: 3,
        turnover: [0.0; TURNOVER_WINDOW],
    };
    memory.turnover[0] = 0.25;
    memory.turnover[TURNOVER_WINDOW - 1] = 0.125;
    memory
}

fn with_breaker(breaker: Breaker) -> RebalanceMemory {
    RebalanceMemory {
        breaker,
        ..seasoned()
    }
}

fn with_session(session: Session) -> RebalanceMemory {
    RebalanceMemory {
        previous_session: Some(session),
        ..seasoned()
    }
}

fn with_next(turnover_next: usize) -> RebalanceMemory {
    RebalanceMemory {
        turnover_next,
        ..seasoned()
    }
}

fn with_weight(weight: f64) -> RebalanceMemory {
    with_target(weight_book(weight))
}

fn with_target(target: TargetWeights) -> RebalanceMemory {
    RebalanceMemory {
        previous_target: Some(target),
        ..seasoned()
    }
}

fn with_peak(peak_nav: f64) -> RebalanceMemory {
    RebalanceMemory {
        peak_nav,
        ..seasoned()
    }
}

fn with_slot(index: usize, value: f64) -> RebalanceMemory {
    let mut memory = seasoned();
    memory.turnover[index] = value;
    memory
}

/// One snapshot and the fault its builder recorded.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MemoryCandidate {
    pub case: MemoryCase,
    pub claim: Claim,
}

impl MemoryCandidate {
    /// The candidate whose claim is the fault its builder injected.
    #[must_use]
    pub fn honest(case: MemoryCase) -> Self {
        Self {
            case,
            claim: case.build().1,
        }
    }
}

/// The memory model: a candidate snapshot arrives and `restore` decides about
/// it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MemoryModel;

/// Whether the gate has loaded a snapshot, and which one.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct MemoryState {
    pub loaded: Option<MemoryCandidate>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum MemoryStep {
    Restore(MemoryCase),
}

impl Model for MemoryModel {
    type State = MemoryState;
    type Action = MemoryStep;

    fn init_states(&self) -> Vec<Self::State> {
        vec![MemoryState { loaded: None }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.loaded.is_none() {
            actions.extend(MemoryCase::ALL.map(MemoryStep::Restore));
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        if state.loaded.is_some() {
            return None;
        }
        let MemoryStep::Restore(case) = action;
        Some(MemoryState {
            loaded: Some(MemoryCandidate::honest(case)),
        })
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("restore_names_the_fault_it_refuses", names_fault),
            Property::always("an_accepted_memory_exports_its_fields", exports_fields),
        ]
    }
}

/// A snapshot the gate should refuse is refused for the field it corrupts.
fn names_fault(_model: &MemoryModel, state: &MemoryState) -> bool {
    let Some(candidate) = state.loaded else {
        return true;
    };
    let Some(expected) = candidate.claim.error() else {
        return true;
    };
    let (memory, _) = candidate.case.build();
    matches!(
        RebalanceState::restore(memory),
        Err(error) if error == expected
    )
}

/// A snapshot the gate should accept survives `restore` and `export` unchanged.
///
/// The whole memory is compared, so the ring, the peak, the breaker, the previous
/// target and the previous session all have to come back as they arrived. A field
/// the guard drops or rewrites is a snapshot the next process would act on with
/// the wrong drawdown baseline.
fn exports_fields(_model: &MemoryModel, state: &MemoryState) -> bool {
    let Some(candidate) = state.loaded else {
        return true;
    };
    if candidate.claim != Claim::Accepted {
        return true;
    }
    let (memory, _) = candidate.case.build();
    let Ok(restored) = RebalanceState::restore(memory.clone()) else {
        return false;
    };
    restored.export() == memory
}

// ---------------------------------------------------------------------------
// Intent
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Report {
    Working,
    Filled,
    Refused,
    Cancelled,
}

impl Report {
    pub const ALL: [Self; 4] = [Self::Working, Self::Filled, Self::Refused, Self::Cancelled];

    const fn work(self) -> Work {
        match self {
            Self::Working => Work::Working,
            Self::Filled => Work::Filled,
            Self::Refused => Work::Refused,
            Self::Cancelled => Work::Cancelled,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct IntentModel {
    pub tags: u8,
}

impl IntentModel {
    #[must_use]
    pub const fn new(tags: u8) -> Self {
        Self { tags }
    }

    fn target() -> TargetWeights {
        TargetWeights::new([(Instrument::new("AAA"), 1.0)]).expect("one finite weight")
    }

    fn moved() -> TargetWeights {
        TargetWeights::new([(Instrument::new("AAA"), 0.5)]).expect("one finite weight")
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct IntentState {
    pub submitted: Vec<OrderTag>,
    pub venue: Vec<(OrderTag, Work)>,
    pub moved: bool,
    pub last: Option<IntentAction>,
}

impl IntentState {
    fn status(&self, tag: OrderTag) -> Option<Work> {
        self.venue
            .iter()
            .find(|(known, _)| *known == tag)
            .map(|(_, work)| *work)
    }

    fn set(&mut self, tag: OrderTag, work: Work) {
        if let Some(entry) = self.venue.iter_mut().find(|(known, _)| *known == tag) {
            entry.1 = work;
        } else {
            self.venue.push((tag, work));
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum IntentStep {
    Submit { tag: OrderTag, moved: bool },
    Report { tag: OrderTag, report: Report },
    Move,
    Decide,
}

impl Model for IntentModel {
    type State = IntentState;
    type Action = IntentStep;

    fn init_states(&self) -> Vec<Self::State> {
        vec![IntentState {
            submitted: Vec::new(),
            venue: Vec::new(),
            moved: false,
            last: None,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        for index in 0..self.tags {
            let tag = OrderTag::new(u64::from(index));
            if !state.submitted.contains(&tag) {
                for moved in [false, true] {
                    actions.push(IntentStep::Submit { tag, moved });
                }
            }
            for report in Report::ALL {
                actions.push(IntentStep::Report { tag, report });
            }
        }
        actions.push(IntentStep::Move);
        actions.push(IntentStep::Decide);
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        match action {
            IntentStep::Submit { tag, moved } => {
                if next.submitted.len() >= usize::from(self.tags) || next.submitted.contains(&tag) {
                    return None;
                }
                next.submitted.push(tag);
                next.moved = moved;
                next.set(tag, Work::Working);
                next.last = None;
                Some(next)
            }
            IntentStep::Report { tag, report } => {
                if !next.submitted.contains(&tag) {
                    return None;
                }
                next.set(tag, report.work());
                next.last = None;
                Some(next)
            }
            IntentStep::Move => {
                if next.moved {
                    return None;
                }
                next.moved = true;
                next.last = None;
                Some(next)
            }
            IntentStep::Decide => {
                let desired = if next.moved {
                    Self::moved()
                } else {
                    Self::target()
                };
                let venue = next.venue.clone();
                let mut intent = Intent::begin(Self::target());
                intent.record_submitted(next.submitted.iter().copied());
                let action = next_action(&intent, &desired, |tag| {
                    venue
                        .iter()
                        .find(|(known, _)| *known == tag)
                        .map(|(_, work)| *work)
                })
                .ok()?;
                next.last = Some(action);
                Some(next)
            }
        }
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("submit_only_when_nothing_is_working", submit_when_idle),
            Property::always(
                "replace_cancels_exactly_the_working_tags",
                replace_cancels_live,
            ),
            Property::always("done_only_when_every_order_resolved", done_when_resolved),
            Property::always(
                "a_cancel_list_names_only_working_tags",
                cancel_names_working,
            ),
        ]
    }

    fn within_boundary(&self, state: &Self::State) -> bool {
        state.submitted.len() <= usize::from(self.tags)
            && state.venue.len() <= usize::from(self.tags)
    }
}

fn submit_when_idle(_model: &IntentModel, state: &IntentState) -> bool {
    if state.last != Some(IntentAction::Submit) {
        return true;
    }
    !state
        .venue
        .iter()
        .any(|(tag, work)| state.submitted.contains(tag) && work.is_working())
}

fn replace_cancels_live(_model: &IntentModel, state: &IntentState) -> bool {
    let Some(IntentAction::Replace { cancel }) = &state.last else {
        return true;
    };
    let live: Vec<OrderTag> = state
        .submitted
        .iter()
        .copied()
        .filter(|tag| state.status(*tag).is_some_and(Work::is_working))
        .collect();
    *cancel == live
}

fn done_when_resolved(_model: &IntentModel, state: &IntentState) -> bool {
    if state.last != Some(IntentAction::Done) {
        return true;
    }
    state.submitted.iter().all(|tag| {
        matches!(
            state.status(*tag),
            Some(Work::Filled | Work::Refused | Work::Cancelled)
        )
    })
}

fn cancel_names_working(_model: &IntentModel, state: &IntentState) -> bool {
    let Some(IntentAction::Replace { cancel }) = &state.last else {
        return true;
    };
    cancel.iter().all(|tag| {
        state.submitted.contains(tag) && state.status(*tag).is_some_and(Work::is_working)
    })
}

// ---------------------------------------------------------------------------
// Non-vacuity
// ---------------------------------------------------------------------------

/// Whether `property` rejects `state`.
///
/// `tests/model.rs` builds a state that breaks each rule by hand and asserts this
/// returns `true`, so a rule cannot pass merely because the search never reached
/// the shape it describes. The checkers' own runs cannot do that, because a
/// correct reducer never produces a violating state.
pub fn is_not_vacuous<M: Model>(model: &M, property: &'static str, state: &M::State) -> bool {
    !(model.property(property).condition)(model, state)
}
