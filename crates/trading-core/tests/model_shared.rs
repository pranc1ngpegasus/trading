// Test helpers included through `#[path]`, so they carry their own lint header.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_used,
    dead_code,
    clippy::trivially_copy_pass_by_ref
)]

//! A Stateright model of the core's two state machines, driven in `model.rs`.
//!
//! The types under test are the shipping ones: [`RebalanceState`] from
//! [`trading_core::policy`] and [`Intent`] from [`trading_core::intent`]. The model
//! supplies only what a live loop cannot choose.
//!
//! - Breaker: the NAV each session sees, and what the shell did with the emitted
//!   target before the next session. A shell that never reconciles is a flatten
//!   that never fills, which is exactly the case a cooldown started too early
//!   would spend by mistake.
//! - Intent: what a venue reports for each order, and when.
//!
//! Every rule is a `Property::always`, so each is a predicate on one state. A rule
//! about order therefore reads a bounded log the state carries. `tests/model.rs`
//! also drives each predicate onto a hand-built violating state through
//! [`is_not_vacuous`], so no rule can pass by never being exercised.
//!
//! `RebalanceState` keeps a private turnover ring and `f64`s, so the checker state
//! cannot wrap it directly. The state instead records each session's action, and
//! [`BreakerState::machine`] replays the whole series through the production
//! reducer on demand. That keeps the reducer under test the shipping one, at the
//! cost of an O(n) rebuild per property read, where `n` is bounded by [`SESSIONS`].

use stateright::{Model, Property};

use trading_core::intent::{Action as IntentAction, Intent, OrderTag, Work, next_action};
use trading_core::policy::{
    Breaker, BreakerAction, BreakerConfig, CivilDate, Decision, Reason, RebalancePolicy,
    RebalanceState, Schedule, Session, Tick,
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
