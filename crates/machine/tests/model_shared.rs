// Test helpers included through `#[path]`, so they carry their own lint header.
// `trivially_copy_pass_by_ref` is allowed because `Property::always` takes the
// model by reference, which is the signature every rule has to match.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_used,
    clippy::trivially_copy_pass_by_ref
)]

//! A Stateright model of the machine's session loop, driven in `model.rs`.
//!
//! The type under test is the shipping one: [`Machine`] from the crate. The
//! model supplies only what a live shell chooses, which the reducer cannot: the
//! account each session sees, and what the shell did with the emitted orders
//! before the next session.
//!
//! Three parts of the loop are in scope, because each is a guard a shell cannot
//! enforce from outside:
//!
//! - The capital floor. Below [`SURVIVAL_MIN_NAV`] the target becomes flat, so a
//!   closed session may only reduce.
//! - The approval batch. `approve` walks the plan against a shadow account, and a
//!   later buy only sees the cash an earlier sell left behind.
//! - The drawdown breaker. A trip needs a reconciled exit before its cooldown
//!   spends anything.
//!
//! The model state is a bounded log of scenes plus the session observations the
//! production `step` produced for them. [`Obs`] is that output reduced to plain
//! integers, so the state is `Eq + Hash`; `Machine` itself is not, because it
//! carries `f64`s and a 252-slot ring.
//!
//! Every rule is a `Property::always`, so each is a predicate on one state.
//! `model.rs` drives each predicate onto a hand-built violating state through
//! [`is_not_vacuous`], so no rule can pass by never being exercised.

use std::sync::OnceLock;

use machine::{
    BREAKER_COOLDOWN_SESSIONS, BREAKER_DRAWDOWN, Machine, SURVIVAL_MIN_NAV, StepRequest, Tape,
};
pub use machine::{Capital, RefusalReason};
use stateright::{Model, Property};
use trading_core::{
    AccountSnapshot, CivilDate, ContractSpec, Instrument, Session, Specs, TargetWeights,
};
pub use trading_core::{Breaker, Reason, Side};

/// Sessions a modelled series runs for. Three is the shortest series that
/// reaches a breaker trip and the cooling session after it.
pub const SESSIONS: usize = 3;

/// Bars in every tape. The standard slow window is 126 bars, so a tape must
/// carry 127 closes before the signal will take a side.
pub const BARS: usize = 130;

/// The mark every name carries, in account currency.
pub const PRICE: f64 = 100.0;

/// Cash slack the crate allows a buy to exceed cash by, restated here because
/// the constant is private.
pub const CASH_SLACK: f64 = 1e-4;

/// The cooldown length the harness compiles in, restated so `model.rs` can read
/// it without importing the crate root again.
pub const COOLDOWN: u32 = BREAKER_COOLDOWN_SESSIONS;

/// The account a session sees, before the machine decides anything.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Scene {
    /// Funded and flat, so the signal's whole book is payable.
    Funded,
    /// Fully invested in the down name with no cash, so the buys need the sell.
    Long,
    /// Cash one slack below the first buy, so the buy sits on the boundary.
    Tight,
    /// Short an up name, so the plan emits a close leg and an open leg on the
    /// same symbol and the second one reads the shadow's position.
    Short,
    /// Eleven percent under the peak, which is past the breaker's trigger.
    Dip,
    /// Under the capital floor, holding one name.
    Closed,
}

/// NAV of the scenes that set the peak.
pub const PEAK_NAV: f64 = 1_000_000.0;
/// NAV of the dipper, eleven percent under [`PEAK_NAV`].
pub const DIP_NAV: f64 = 890_000.0;
/// NAV of the closed scene, half the floor.
pub const CLOSED_NAV: f64 = 50_000.0;
/// A buy of the up name at [`PRICE`]: 1266 shares, which is 0.1266 of NAV.
pub const BUY_NOTIONAL: f64 = 126_600.0;

impl Scene {
    pub const ALL: [Self; 6] = [
        Self::Funded,
        Self::Long,
        Self::Tight,
        Self::Short,
        Self::Dip,
        Self::Closed,
    ];

    /// `(nav, cash, held)` where `held` is a symbol index and a signed quantity.
    #[must_use]
    pub const fn account(self) -> (f64, f64, Option<(u8, f64)>) {
        match self {
            Self::Funded => (PEAK_NAV, PEAK_NAV, None),
            Self::Long => (PEAK_NAV, 0.0, Some((DOWN, 3000.0))),
            // One slack under the notional, so `notional > cash + slack` is false
            // by exactly zero and the order is fundable.
            Self::Tight => (PEAK_NAV, BUY_NOTIONAL - CASH_SLACK, None),
            Self::Short => (PEAK_NAV, 300_000.0, Some((1, -1000.0))),
            Self::Dip => (DIP_NAV, DIP_NAV, None),
            Self::Closed => (CLOSED_NAV, 0.0, Some((DOWN, 500.0))),
        }
    }
}

/// What the shell did with a decision's orders before the next session.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Shell {
    /// Sent nothing.
    Idle,
    /// Sent the orders; still working.
    Submitted,
    /// Sent the orders and the book now matches the target.
    Reconciled,
}

/// One session of the modelled series.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Step {
    pub scene: Scene,
    pub shell: Shell,
}

/// What one plan leg got from the approval batch.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Outcome {
    Approved,
    RefusedCash,
    RefusedRisk,
}

/// One leg of a session's approval batch, in plan order.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Leg {
    /// Index into [`names`].
    pub name: u8,
    pub buy: bool,
    /// Share count, as bits.
    pub quantity: u64,
    pub outcome: Outcome,
}

impl Leg {
    /// Notional at the model's one mark, which is what the cash rule is about.
    #[must_use]
    pub fn notional(&self) -> f64 {
        f64::from_bits(self.quantity) * PRICE
    }
}

/// One session's production output, reduced to hashable integers.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Obs {
    pub step: Step,
    /// `Some(nav)` when the floor closed the session.
    pub closed: Option<u64>,
    pub reason: Reason,
    /// The approval batch in plan order.
    pub legs: Vec<Leg>,
    /// The policy's target, scaled by the floor or the breaker.
    pub target: Vec<(u8, u64)>,
    /// The signal book before the floor.
    pub signal: Vec<(u8, u64)>,
    /// The breaker after the shell acted.
    pub breaker: Breaker,
    /// The peak after the session, which is the baseline its drawdown was
    /// measured against.
    pub peak: u64,
}

/// A bounded log of scenes and the sessions they produced.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct MachineState {
    pub steps: Vec<Step>,
    pub obs: Vec<Obs>,
}

impl MachineState {
    fn previous(&self, index: usize) -> Option<&Obs> {
        index.checked_sub(1).and_then(|before| self.obs.get(before))
    }
}

/// The machine model. It has no parameters: the scenes are compiled in.
#[derive(Clone, Copy, Debug, Default)]
pub struct MachineModel;

impl Model for MachineModel {
    type State = MachineState;
    type Action = Step;

    fn init_states(&self) -> Vec<Self::State> {
        vec![MachineState::default()]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.steps.len() >= SESSIONS {
            return;
        }
        for scene in Scene::ALL {
            for shell in [Shell::Idle, Shell::Submitted, Shell::Reconciled] {
                actions.push(Step { scene, shell });
            }
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        if state.steps.len() >= SESSIONS {
            return None;
        }
        let mut next = state.clone();
        let index = u32::try_from(next.steps.len()).ok()?;
        let mut machine = replay(&next.steps);
        let obs = observe(&mut machine, action, index);
        next.steps.push(action);
        next.obs.push(obs);
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("the_floor_closes_exactly_below_it", floor_matches_nav),
            Property::always("a_closed_session_opens_nothing", closed_opens_nothing),
            Property::always("a_batch_spends_only_cash_it_has", batch_cash_sound),
            Property::always(
                "an_affordable_buy_is_not_refused_for_cash",
                batch_cash_complete,
            ),
            Property::always(
                "a_signal_sized_plan_is_never_refused_by_risk",
                no_risk_refusal,
            ),
            Property::always(
                "a_cooldown_starts_only_from_a_reconciled_exit",
                cooldown_after_exit,
            ),
            Property::always("a_trip_is_a_drawdown_past_the_trigger", trip_past_trigger),
        ]
    }

    fn within_boundary(&self, state: &Self::State) -> bool {
        state.steps.len() <= SESSIONS && state.obs.len() == state.steps.len()
    }
}

// ---------------------------------------------------------------------------
// The model's fixed inputs
// ---------------------------------------------------------------------------

/// The universe, in symbol order. Index [`DOWN`] trends down, so it is only ever
/// traded when a scene already holds it.
pub fn names() -> &'static [Instrument; 4] {
    static NAMES: OnceLock<[Instrument; 4]> = OnceLock::new();
    NAMES.get_or_init(|| {
        [
            Instrument::new("AAA"),
            Instrument::new("BBB"),
            Instrument::new("CCC"),
            Instrument::new("DDD"),
        ]
    })
}

/// Index of the one name every model tape trends down.
pub const DOWN: u8 = 0;

fn closes() -> &'static (Vec<f64>, Vec<f64>) {
    static CLOSES: OnceLock<(Vec<f64>, Vec<f64>)> = OnceLock::new();
    CLOSES.get_or_init(|| (drift(0.002), drift(-0.003)))
}

fn drift(slope: f64) -> Vec<f64> {
    (0..BARS)
        .map(|t| {
            let x = f64::from(u32::try_from(t).unwrap_or(u32::MAX));
            100.0 * 0.02f64.mul_add((x * 0.37).sin(), slope * x).exp()
        })
        .collect()
}

fn specs() -> Specs {
    Specs::new(
        names()
            .iter()
            .map(|name| (name.clone(), ContractSpec::equity())),
    )
}

/// The account one scene presents.
///
/// # Panics
///
/// When the scene's own fields do not form a valid account, which would be a bug
/// in this module rather than a case the machine has to handle.
#[must_use]
pub fn account(scene: Scene) -> AccountSnapshot {
    let (nav, cash, held) = scene.account();
    let names = names();
    let positions: Vec<_> = match held {
        Some((index, quantity)) => vec![(names[usize::from(index)].clone(), quantity)],
        None => Vec::new(),
    };
    AccountSnapshot::new(
        nav,
        cash,
        positions,
        names.iter().map(|name| (name.clone(), PRICE)),
    )
    .expect("the model's accounts validate")
}

const fn session(index: u32) -> Session {
    Session {
        index,
        date: CivilDate {
            year: 2026,
            month: 3,
            day: 2,
        },
    }
}

/// Rebuild the machine a log leaves behind, by replaying it through `step`.
#[must_use]
pub fn replay(steps: &[Step]) -> Machine {
    let mut machine = Machine::conservative(specs(), names().iter().cloned());
    for (index, step) in steps.iter().enumerate() {
        let index = u32::try_from(index).unwrap_or(u32::MAX);
        let report = step_once(&mut machine, *step, index);
        act(&mut machine, step.shell, report.decision.reason);
    }
    machine
}

/// Run a series and return each session's report, for behaviour tests that want
/// the orders rather than the reduced observation.
#[must_use]
pub fn reports(steps: &[Step]) -> Vec<machine::Report> {
    let mut machine = Machine::conservative(specs(), names().iter().cloned());
    steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            let index = u32::try_from(index).unwrap_or(u32::MAX);
            let report = step_once(&mut machine, *step, index);
            act(&mut machine, step.shell, report.decision.reason);
            report
        })
        .collect()
}

fn step_once(machine: &mut Machine, step: Step, index: u32) -> machine::Report {
    let account = account(step.scene);
    let (up, down) = closes();
    let names = names();
    let tapes = [
        Tape {
            instrument: &names[0],
            closes: down,
        },
        Tape {
            instrument: &names[1],
            closes: up,
        },
        Tape {
            instrument: &names[2],
            closes: up,
        },
        Tape {
            instrument: &names[3],
            closes: up,
        },
    ];
    machine
        .step(&StepRequest {
            session: session(index),
            next_session: None,
            account: &account,
            tapes: &tapes,
            pending: &[],
        })
        .expect("every model scene applies")
}

/// What the shell did with a decision's orders.
pub fn act(machine: &mut Machine, shell: Shell, reason: Reason) {
    match shell {
        Shell::Idle => {}
        Shell::Submitted => machine.record_submitted(reason),
        Shell::Reconciled => {
            machine.record_submitted(reason);
            machine.record_reconciled(reason);
        }
    }
}

/// Reduce one session's report to the observation the rules read.
fn observe(machine: &mut Machine, step: Step, index: u32) -> Obs {
    let report = step_once(machine, step, index);
    act(machine, step.shell, report.decision.reason);

    let mut legs: Vec<Leg> = report
        .orders
        .iter()
        .map(|order| Leg {
            name: index_of(order.instrument.as_str()),
            buy: order.side == Side::Buy,
            quantity: order.quantity.to_bits(),
            outcome: Outcome::Approved,
        })
        .collect();
    for refusal in &report.refused {
        let outcome = match refusal.reason {
            RefusalReason::Cash { .. } => Outcome::RefusedCash,
            RefusalReason::Risk(_) | RefusalReason::Projection(_) => Outcome::RefusedRisk,
        };
        legs.push(Leg {
            name: index_of(refusal.order.instrument.as_str()),
            buy: refusal.order.side == Side::Buy,
            quantity: refusal.order.quantity.to_bits(),
            outcome,
        });
    }

    Obs {
        step,
        closed: match report.capital {
            Capital::Open => None,
            Capital::Closed { nav } => Some(nav.to_bits()),
        },
        reason: report.decision.reason,
        legs,
        target: bits(&report.decision.weights),
        signal: bits(&report.signal),
        breaker: machine.breaker(),
        peak: machine.peak_nav().to_bits(),
    }
}

fn bits(book: &TargetWeights) -> Vec<(u8, u64)> {
    book.iter()
        .map(|(instrument, weight)| (index_of(instrument.as_str()), weight.to_bits()))
        .collect()
}

/// The index a symbol has in [`names`].
///
/// # Panics
///
/// When the symbol is not one the model carries, which would be a session naming
/// something the universe never had.
#[must_use]
pub fn index_of(symbol: &str) -> u8 {
    names()
        .iter()
        .position(|name| name.as_str() == symbol)
        .and_then(|index| u8::try_from(index).ok())
        .unwrap_or_else(|| panic!("{symbol} is not in the model's universe"))
}

// ---------------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------------

/// The floor closes exactly the sessions under it, and reports the NAV that
/// failed.
fn floor_matches_nav(_model: &MachineModel, state: &MachineState) -> bool {
    state.obs.iter().all(|obs| {
        let (nav, _, _) = obs.step.scene.account();
        let closed = nav < SURVIVAL_MIN_NAV;
        obs.closed.is_some() == closed
            && obs
                .closed
                .is_none_or(|recorded| f64::from_bits(recorded).to_bits() == nav.to_bits())
    })
}

/// A closed session's target is flat and no buy reaches the shell.
fn closed_opens_nothing(_model: &MachineModel, state: &MachineState) -> bool {
    state.obs.iter().all(|obs| {
        obs.closed.is_none()
            || (obs.target.is_empty()
                && obs
                    .legs
                    .iter()
                    .all(|leg| !leg.buy || leg.outcome != Outcome::Approved))
    })
}

/// Walk a batch the way `approve` does, returning the cash each leg saw.
///
/// Sells come first in a plan, and an approved sell adds its notional to the
/// shadow's cash. A buy that is not approved spends nothing.
fn walk_batch(obs: &Obs) -> impl Iterator<Item = (Leg, f64)> + '_ {
    let (_, cash, _) = obs.step.scene.account();
    let mut available = cash;
    obs.legs.iter().copied().map(move |leg| {
        let seen = available;
        if leg.buy {
            if leg.outcome == Outcome::Approved {
                available -= leg.notional();
            }
        } else if leg.outcome == Outcome::Approved {
            available += leg.notional();
        }
        (leg, seen)
    })
}

/// No approved buy costs more than the batch's cash has at that point.
fn batch_cash_sound(_model: &MachineModel, state: &MachineState) -> bool {
    state.obs.iter().all(|obs| {
        walk_batch(obs).all(|(leg, cash)| {
            !(leg.buy && leg.outcome == Outcome::Approved) || leg.notional() <= cash + CASH_SLACK
        })
    })
}

/// Every buy the batch can pay for is approved.
fn batch_cash_complete(_model: &MachineModel, state: &MachineState) -> bool {
    state.obs.iter().all(|obs| {
        walk_batch(obs).all(|(leg, cash)| {
            !leg.buy || leg.outcome != Outcome::RefusedCash || leg.notional() > cash + CASH_SLACK
        })
    })
}

/// The harness limits sit above any book the signal sizes, so a session never
/// refuses a plan leg on a risk measure.
///
/// The signal caps gross at half of NAV and the cash buffer takes another five
/// percent off it; the margin and gross limits are both half of NAV. A refusal
/// here means the shadow book the risk check read was not the book the earlier
/// orders in the same batch made.
fn no_risk_refusal(_model: &MachineModel, state: &MachineState) -> bool {
    state.obs.iter().all(|obs| {
        obs.legs
            .iter()
            .all(|leg| leg.outcome != Outcome::RefusedRisk)
    })
}

/// A cooldown only ever begins from an exit that reconciled, holds for the
/// harness's count, and trades nothing while it holds.
fn cooldown_after_exit(_model: &MachineModel, state: &MachineState) -> bool {
    state.obs.iter().enumerate().all(|(index, obs)| {
        let Breaker::Cooldown { left } = obs.breaker else {
            return obs.reason != Reason::Cooldown;
        };
        // A session that finds the breaker already cooling trades nothing. The
        // trip session itself is the entry and does emit its exit.
        if obs.reason == Reason::Cooldown && !obs.legs.is_empty() {
            return false;
        }
        // The entry session is the trip itself, once its exit reconciled.
        let entered = left == BREAKER_COOLDOWN_SESSIONS
            && obs.reason == Reason::Breaker
            && obs.step.shell == Shell::Reconciled;
        // A cooling session spends exactly one slot, and only a cooling session
        // can precede one.
        let continued = state.previous(index).is_some_and(|previous| {
            matches!(
                previous.breaker,
                Breaker::Cooldown { left: before } if left.checked_add(1) == Some(before)
            )
        });
        entered || continued
    })
}

/// A trip is only ever a drawdown past the trigger, measured against the peak
/// the same session just set.
fn trip_past_trigger(_model: &MachineModel, state: &MachineState) -> bool {
    state.obs.iter().all(|obs| {
        if obs.reason != Reason::Breaker {
            return true;
        }
        let (nav, _, _) = obs.step.scene.account();
        nav / f64::from_bits(obs.peak) - 1.0 < BREAKER_DRAWDOWN
    })
}

// ---------------------------------------------------------------------------
// Non-vacuity
// ---------------------------------------------------------------------------

/// Whether `property` rejects `state`.
///
/// `model.rs` builds a state that breaks each rule by hand and asserts this
/// returns `true`, so a rule cannot pass merely because the search never reached
/// the shape it describes.
pub fn is_not_vacuous<M: Model>(model: &M, property: &'static str, state: &M::State) -> bool {
    !(model.property(property).condition)(model, state)
}
