//! One session of the survival loop.
//!
//! [`signal`] decides the book. [`trading_core`] decides whether this session
//! trades it, how large the orders are, and which of those orders the risk
//! limits refuse. This crate is the order those stages run in, plus the
//! floors the model is not allowed to move.
//!
//! The shell owns the broker. [`Machine::step`] returns orders and does not
//! submit them. Before those orders are sent, the shell has to ask
//! [`trading_core::next_action`] what to do with the one live intent, so a
//! re-plan does not double a working order. This crate never sees an order tag.
//!
//! A model enters only through [`Machine::offer`]. A proposal [`signal::admit`]
//! rejects is discarded. The coefficients already in force stay, and when
//! nothing has ever been admitted those coefficients are
//! [`signal::Admitted::standard`]. The loop does not wait on the model.
//!
//! [`Machine::export`] copies the coefficients, regimes, peak, breaker,
//! turnover ring, and session index out. [`Machine::restore`] copies them
//! back. The universe and the contract specs stay the ones
//! [`Machine::conservative`] was given. Closes, marks, and pending orders are
//! the next [`Machine::step`], not part of that memory. This crate does not
//! parse a snapshot; a caller that wants bytes owns the encoding.
//!
//! `tests/model.rs` is a Stateright model of one session sequence. Its states
//! are the scenes a session can find (funded, long, tight, short, a dip, and
//! closed) plus what the shell did with the previous target, and its rules are
//! `Property::always` predicates over the replayed series. Each rule is driven
//! onto a hand-built violating state, so none passes by never being reached.
//!
//! # What this does not claim
//!
//! A flatten ten percent under the peak does not bind a gap that opens through
//! that level. Marks and net liquidation are one currency; nothing here
//! converts. The momentum sign is a hypothesis and is allowed to be wrong.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;

use signal::{Admitted, Assessment, ParamError, Regime, admit, allocate, assess};
use trading_core::risk::check;
use trading_core::{
    AccountSnapshot, Breaker, BreakerAction, BreakerConfig, DEFAULT_CASH_BUFFER, Decision,
    DriftThreshold, FLAT_TOLERANCE, Instrument, MemoryError, Pending, PlanError, PlanRequest,
    Planned, Reason, RebalanceMemory, RebalancePolicy, RebalanceState, Rejection, RiskError,
    RiskLimits, Schedule, Session, Side, Specs, TargetWeights, Tick, WeightError, plan,
};

/// The coefficient type [`MachineState`] carries, re-exported so a caller
/// reading coefficients out of a snapshot need not depend on `signal`.
pub use signal::SignalParams;

/// Net liquidation, in account currency, below which the target is replaced
/// with flat. Opens do not happen. A held name is still closed.
pub const SURVIVAL_MIN_NAV: f64 = 100_000.0;

/// Peak-to-NAV loss that flattens the book. The comparison in the policy is
/// strict, so a drawdown of exactly this level does not trip.
pub const BREAKER_DRAWDOWN: f64 = -0.10;

/// Sessions the breaker holds flat after the exit orders reconcile.
pub const BREAKER_COOLDOWN_SESSIONS: u32 = 21;

/// Absolute drift, signal-change, and the minimum trade, as fractions of NAV.
const REBALANCE_BAND: f64 = 0.05;
const MIN_TRADE_WEIGHT: f64 = 0.02;

/// Rolling one-year turnover budget, in NAV multiples.
const MAX_ANNUAL_TURNOVER: f64 = 1.5;

/// Margin and gross-leverage caps. Both sit on top of the signal's own gross
/// cap, so a bug that skipped the signal still cannot lever the book.
const MAX_MARGIN_UTILIZATION: f64 = 0.50;
const MAX_GROSS_LEVERAGE: f64 = 0.50;

/// Cash slack, in account currency. A buy that exceeds cash by less than this
/// is rounding, not a spend the account cannot fund.
const CASH_SLACK: f64 = 1e-4;

/// Whether this session may open risk.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Capital {
    /// NAV is at or above [`SURVIVAL_MIN_NAV`].
    Open,
    /// NAV was below the floor. `nav` is the value that failed it.
    Closed { nav: f64 },
}

/// Why one planned order was not approved.
#[derive(Clone, Debug, PartialEq)]
pub enum RefusalReason {
    /// The core risk check refused the order.
    Risk(Rejection),
    /// The book could not be projected, so the order is not sent.
    Projection(RiskError),
    /// A cash-funded buy cost more than the cash left after earlier sells.
    Cash { notional: f64, cash: f64 },
}

/// A planned order this session will not send.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    /// The order the checks refused.
    pub order: Planned,
    /// Which check refused it.
    pub reason: RefusalReason,
}

/// One name's signal, so a shell can log the t-stat without recomputing it.
#[derive(Clone, Debug, PartialEq)]
pub struct NameView {
    /// The instrument the tape was for.
    pub instrument: Instrument,
    /// The assessment, including a fault when the name was forced flat.
    pub assessment: Assessment,
}

/// What one session decided, and the orders a shell may submit.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// Whether the capital floor replaced the target.
    pub capital: Capital,
    /// Signal weights after the cash buffer and before the floor. Empty when
    /// every name was flat. This is what the model is not allowed to replace
    /// with a side of its own.
    pub signal: TargetWeights,
    /// The policy's decision, including the flat book a breaker or the floor
    /// forced.
    pub decision: Decision,
    /// Orders that passed risk and the cash check, reductions first.
    pub orders: Vec<Planned>,
    /// Orders the batch dropped. The shell does not submit these.
    pub refused: Vec<Refusal>,
    /// Per-name signal state, in symbol order.
    pub names: Vec<NameView>,
}

/// Why a session was not applied.
///
/// On every variant the machine is left as it was: the breaker, the regime,
/// and the session counter do not move.
#[derive(Clone, Debug, PartialEq)]
pub enum StepError {
    /// The session index was not the next integer after the last applied one,
    /// or the first call was not index zero.
    SessionOrder,
    /// A held name had no finite positive mark, so the realized book is unknown.
    Unmarkable(Instrument),
    /// A held name had no usable contract spec, so its weight is unknown.
    Unweighable(Instrument),
    /// The realized book was not a valid weight map.
    Realized(WeightError),
    /// Sizing could not name an order, and nothing is sent.
    Plan(PlanError),
}

impl fmt::Display for StepError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionOrder => {
                formatter.write_str("session index must arrive as 0, then 1, then 2")
            }
            Self::Unmarkable(instrument) => {
                write!(formatter, "no usable mark for held {instrument}")
            }
            Self::Unweighable(instrument) => {
                write!(formatter, "no usable contract spec for held {instrument}")
            }
            Self::Realized(error) => write!(formatter, "realized book: {error}"),
            Self::Plan(error) => write!(formatter, "plan: {error}"),
        }
    }
}

impl Error for StepError {}

/// Closes for one instrument, oldest first, ending at this session.
#[derive(Clone, Copy, Debug)]
pub struct Tape<'a> {
    /// Name the closes belong to. A name outside the machine's universe is ignored.
    pub instrument: &'a Instrument,
    /// Oldest first. The last close is the mark the signal uses, not the
    /// account mark sizing uses; the shell passes that mark on the account.
    pub closes: &'a [f64],
}

/// Everything one session reads. The machine stores none of it.
#[derive(Clone, Copy, Debug)]
pub struct StepRequest<'a> {
    /// Must be index 0 on the first applied call, then one greater each time.
    pub session: Session,
    /// The next session, when the shell knows it. Month-end is not the
    /// schedule this machine uses; the field is still forwarded.
    pub next_session: Option<Session>,
    /// Broker snapshot. Marks, cash, and NAV are one currency.
    pub account: &'a AccountSnapshot,
    /// Closes by name. The first tape for a name wins.
    pub tapes: &'a [Tape<'a>],
    /// Working orders already at the broker. Reserved against the risk limits.
    pub pending: &'a [Pending],
}

/// Coefficients, regimes, and gate memory, without the harness or the universe.
///
/// [`Machine::restore`] runs `params` through [`admit`]. The fields are plain
/// so a snapshot can carry them without this crate learning a parser.
#[derive(Clone, Debug, PartialEq)]
pub struct MachineState {
    /// Coefficients, checked only when restored.
    pub params: SignalParams,
    /// Last applied session index. Absent before the first session.
    pub index: Option<u32>,
    /// Peak, breaker, previous book, and the turnover ring.
    pub memory: RebalanceMemory,
    /// Regime carried into the next session.
    pub regimes: BTreeMap<Instrument, Regime>,
}

/// Why [`Machine::restore`] left the machine as it was.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestoreError {
    /// [`admit`] rejected the coefficients.
    Coefficients(ParamError),
    /// The gate refused the peak, breaker, date, turnover, or a weight.
    Memory(MemoryError),
    /// The session index and the stored session did not agree, or a machine
    /// with no session carried regimes.
    Index,
    /// A symbol was empty or contained whitespace.
    Symbol,
}

impl fmt::Display for RestoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Coefficients(error) => write!(formatter, "coefficients: {error}"),
            Self::Memory(error) => write!(formatter, "gate memory: {error}"),
            Self::Index => formatter.write_str("session index does not match the stored session"),
            Self::Symbol => formatter.write_str("symbol is not a single token"),
        }
    }
}

impl Error for RestoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Coefficients(error) => Some(error),
            Self::Memory(error) => Some(error),
            Self::Index | Self::Symbol => None,
        }
    }
}

/// The loop.
///
/// `universe` is the names the signal is allowed to open. A held name that is
/// not in the universe and not in `specs` fails the step, so a position cannot
/// be invisible to sizing.
#[derive(Clone, Debug)]
pub struct Machine {
    specs: Specs,
    universe: Vec<Instrument>,
    policy: RebalancePolicy,
    limits: RiskLimits,
    state: RebalanceState,
    admitted: Admitted,
    regimes: BTreeMap<Instrument, Regime>,
    last_index: Option<u32>,
}

impl Machine {
    /// Standard coefficients, the fixed harness, and the names in `universe`.
    ///
    /// Duplicate names are collapsed. The universe is sorted, so a plan does
    /// not depend on the order the caller listed the names.
    #[must_use]
    pub fn conservative(specs: Specs, universe: impl IntoIterator<Item = Instrument>) -> Self {
        let universe = universe
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Self {
            specs,
            universe,
            policy: harness_policy(),
            limits: harness_limits(),
            state: RebalanceState::new(),
            admitted: Admitted::standard(),
            regimes: BTreeMap::new(),
            last_index: None,
        }
    }

    /// Replace the coefficients when the proposal is inside the box.
    ///
    /// # Errors
    ///
    /// [`ParamError`] when the proposal is outside the box. The coefficients
    /// already in force are kept.
    pub fn offer(&mut self, proposal: SignalParams) -> Result<(), ParamError> {
        self.admitted = admit(proposal)?;
        Ok(())
    }

    /// The coefficients the next session will use.
    #[must_use]
    pub const fn admitted(&self) -> Admitted {
        self.admitted
    }

    /// Where the drawdown breaker sits.
    #[must_use]
    pub const fn breaker(&self) -> Breaker {
        self.state.breaker()
    }

    /// The drawdown baseline. Zero until a session has been applied.
    #[must_use]
    pub const fn peak_nav(&self) -> f64 {
        self.state.peak_nav()
    }

    /// Start the breaker's deferred transition once its orders are away.
    ///
    /// `reason` is the decision that produced those orders. Any other reason
    /// is ignored by the policy, which is what keeps an ordinary fill from
    /// starting a cooldown.
    pub const fn record_submitted(&mut self, reason: Reason) {
        self.state.record_submitted(reason);
    }

    /// Finish the breaker's deferred transition once the book matches it.
    ///
    /// The cooldown length is the harness constant. The caller cannot pass a
    /// shorter one.
    pub fn record_reconciled(&mut self, reason: Reason) {
        self.state
            .record_reconciled(reason, BREAKER_COOLDOWN_SESSIONS);
    }

    /// Record a fill in the rolling turnover window.
    pub fn record_fill(&mut self, notional: f64, nav: f64) {
        self.state.record_fill(notional, nav);
    }

    /// Coefficients, regimes, peak, breaker, turnover ring, and session index.
    ///
    /// Specs and the universe are not copied. They belong to
    /// [`Self::conservative`].
    #[must_use]
    pub fn export(&self) -> MachineState {
        MachineState {
            params: self.admitted.params(),
            index: self.last_index,
            memory: self.state.export(),
            regimes: self.regimes.clone(),
        }
    }

    /// Replace the memory [`Self::export`] copies out.
    ///
    /// Specs, the universe, and the harness are left as they were, including
    /// when this returns an error. The turnover sum is the ring added back up.
    ///
    /// # Errors
    ///
    /// [`RestoreError`] when `state` is not memory this machine could have
    /// reached. A coefficient outside the box is refused by [`admit`], which
    /// is the box; this function does not keep a second copy of the bounds.
    pub fn restore(&mut self, state: MachineState) -> Result<(), RestoreError> {
        let admitted = admit(state.params).map_err(RestoreError::Coefficients)?;
        if !state_symbols_are_tokens(&state) {
            return Err(RestoreError::Symbol);
        }
        match (state.index, state.memory.previous_session) {
            (None, None) => {
                if !state.regimes.is_empty() {
                    return Err(RestoreError::Index);
                }
            }
            (Some(index), Some(session)) if index == session.index => {}
            _ => return Err(RestoreError::Index),
        }
        let gate = RebalanceState::restore(state.memory).map_err(RestoreError::Memory)?;
        self.admitted = admitted;
        self.state = gate;
        self.regimes = state.regimes;
        self.last_index = state.index;
        Ok(())
    }

    /// Run one session.
    ///
    /// # Errors
    ///
    /// [`StepError::SessionOrder`] when the index is not the next one,
    /// [`StepError::Unmarkable`], [`StepError::Unweighable`] or
    /// [`StepError::Realized`] when the held book cannot be written as
    /// weights, and [`StepError::Plan`] when sizing cannot name the orders.
    /// None of these change the machine.
    pub fn step(&mut self, request: &StepRequest<'_>) -> Result<Report, StepError> {
        if !self.index_is_next(request.session.index) {
            return Err(StepError::SessionOrder);
        }

        let tapes = index_tapes(request.tapes);
        let names = self.view(&tapes);
        let signal_book = self.signal_book(&names);
        let capital = capital_of(request.account.nav);
        let policy_target = match capital {
            Capital::Open => signal_book.clone(),
            Capital::Closed { .. } => TargetWeights::default(),
        };
        let realized = realized_weights(request.account, &self.specs)?;

        let mut trial = self.state.clone();
        let decision = trial.step(
            &self.policy,
            &Tick {
                session: request.session,
                next_session: request.next_session,
                nav: request.account.nav,
                target: &policy_target,
                realized: &realized,
            },
        );

        let planned = if decision.trade() {
            plan(&PlanRequest {
                weights: &decision.weights,
                account: request.account,
                specs: &self.specs,
                min_trade_weight: decision.min_trade_weight(self.policy.min_trade_weight),
            })
            .map_err(StepError::Plan)?
        } else {
            Vec::new()
        };
        let (orders, refused) = approve(
            &self.limits,
            &self.specs,
            request.pending,
            planned,
            request.account,
        );

        self.state = trial;
        self.regimes = names
            .iter()
            .map(|view| (view.instrument.clone(), view.assessment.regime))
            .collect();
        self.last_index = Some(request.session.index);

        Ok(Report {
            capital,
            signal: signal_book,
            decision,
            orders,
            refused,
            names,
        })
    }

    /// `true` when `index` is 0 on the first call and exactly one greater after.
    fn index_is_next(&self, index: u32) -> bool {
        self.last_index.map_or(index == 0, |previous| {
            previous.checked_add(1) == Some(index)
        })
    }

    /// Assess every name in the universe. A missing tape is an empty series,
    /// which is a history fault and therefore flat.
    fn view(&self, tapes: &BTreeMap<&Instrument, &[f64]>) -> Vec<NameView> {
        self.universe
            .iter()
            .map(|instrument| {
                let closes = tapes.get(instrument).copied().unwrap_or(&[]);
                let prev = self
                    .regimes
                    .get(instrument)
                    .copied()
                    .unwrap_or(Regime::Flat);
                NameView {
                    instrument: instrument.clone(),
                    assessment: assess(closes, prev, &self.admitted),
                }
            })
            .collect()
    }

    /// Admitted signal, then the cash buffer. The buffer is the core's
    /// default, not a coefficient.
    fn signal_book(&self, names: &[NameView]) -> TargetWeights {
        let raw = names
            .iter()
            .map(|view| (view.instrument.clone(), view.assessment.weight));
        allocate(raw, &self.admitted).scaled(1.0 - DEFAULT_CASH_BUFFER)
    }
}

/// A symbol is one token. Whitespace would split it, and an empty token is not a name.
fn single_token(symbol: &str) -> bool {
    !symbol.is_empty() && !symbol.chars().any(char::is_whitespace)
}

/// Every stored name, in the target and in the regimes.
fn state_symbols_are_tokens(state: &MachineState) -> bool {
    let weights = state
        .memory
        .previous_target
        .iter()
        .flat_map(|target| target.iter().map(|(instrument, _)| instrument.as_str()));
    let regimes = state.regimes.keys().map(Instrument::as_str);
    weights.chain(regimes).all(single_token)
}

/// Month-start, a wide no-trade band, a tight drawdown flatten.
const fn harness_policy() -> RebalancePolicy {
    RebalancePolicy {
        schedule: Schedule::MonthStart,
        drift: Some(DriftThreshold::Absolute(REBALANCE_BAND)),
        signal_change: Some(REBALANCE_BAND),
        min_trade_weight: MIN_TRADE_WEIGHT,
        max_annual_turnover: Some(MAX_ANNUAL_TURNOVER),
        breaker: Some(BreakerConfig {
            max_drawdown: BREAKER_DRAWDOWN,
            action: BreakerAction::Flatten,
            cooldown_sessions: BREAKER_COOLDOWN_SESSIONS,
        }),
    }
}

/// No shorts, half of NAV, working orders count as if they had filled.
const fn harness_limits() -> RiskLimits {
    RiskLimits {
        max_margin_utilization: Some(MAX_MARGIN_UTILIZATION),
        max_gross_leverage: Some(MAX_GROSS_LEVERAGE),
        allow_short: false,
        reserve_pending: true,
    }
}

/// Below the floor the session may only reduce.
fn capital_of(nav: f64) -> Capital {
    if nav < SURVIVAL_MIN_NAV {
        Capital::Closed { nav }
    } else {
        Capital::Open
    }
}

/// Held weights, `quantity * unit_notional / nav`.
///
/// A position is weighed against the unit notional sizing bought it with, so a
/// contract at a multiplier other than one is not understated by that factor.
///
/// # Errors
///
/// [`StepError::Unmarkable`] when a non-dust holding has no mark,
/// [`StepError::Unweighable`] when one has no usable contract spec, and
/// [`StepError::Realized`] when a weight is not a finite number inside the
/// core's limit.
fn realized_weights(account: &AccountSnapshot, specs: &Specs) -> Result<TargetWeights, StepError> {
    let mut entries = Vec::new();
    for (instrument, quantity) in &account.positions {
        if quantity.abs() <= FLAT_TOLERANCE {
            continue;
        }
        let spec = specs
            .get(instrument)
            .ok_or_else(|| StepError::Unweighable(instrument.clone()))?;
        let price = account
            .price(instrument)
            .ok_or_else(|| StepError::Unmarkable(instrument.clone()))?;
        // `AccountSnapshot::new` refuses a price that cannot mark anything, so
        // a `None` past that check is the spec's multiplier, not the mark.
        let value = spec
            .position_value(*quantity, price)
            .ok_or_else(|| StepError::Unweighable(instrument.clone()))?;
        entries.push((instrument.clone(), value / account.nav));
    }
    TargetWeights::new(entries).map_err(StepError::Realized)
}

/// First tape for each name. Later tapes for the same name are ignored, so a
/// duplicated feed cannot change the book by arriving twice.
fn index_tapes<'a>(tapes: &'a [Tape<'a>]) -> BTreeMap<&'a Instrument, &'a [f64]> {
    let mut indexed = BTreeMap::new();
    for tape in tapes {
        indexed.entry(tape.instrument).or_insert(tape.closes);
    }
    indexed
}

/// Approve in plan order, against a shadow account each approval updates.
///
/// The shadow is how two buys in one batch can exceed a limit together even
/// though each one, checked against the original book, would pass.
fn approve(
    limits: &RiskLimits,
    specs: &Specs,
    pending: &[Pending],
    planned: Vec<Planned>,
    account: &AccountSnapshot,
) -> (Vec<Planned>, Vec<Refusal>) {
    let mut shadow = account.clone();
    let mut orders = Vec::new();
    let mut refused = Vec::new();
    for order in planned {
        match check(limits, &order, &shadow, specs, pending) {
            Ok(Ok(())) => {
                if let Some(reason) = cash_block(&order, &shadow, specs) {
                    refused.push(Refusal { order, reason });
                } else {
                    apply(&mut shadow, &order, specs);
                    orders.push(order);
                }
            }
            Ok(Err(rejection)) => refused.push(Refusal {
                order,
                reason: RefusalReason::Risk(rejection),
            }),
            Err(error) => refused.push(Refusal {
                order,
                reason: RefusalReason::Projection(error),
            }),
        }
    }
    (orders, refused)
}

/// A cash-funded buy that the remaining cash cannot pay.
///
/// Futures, which carry a per-contract margin, are left to the margin check.
/// Charging them full notional against cash would refuse every contract.
fn cash_block(order: &Planned, account: &AccountSnapshot, specs: &Specs) -> Option<RefusalReason> {
    if order.side != Side::Buy {
        return None;
    }
    let spec = specs.get(&order.instrument)?;
    if spec.margin_per_contract.is_some() {
        return None;
    }
    let price = account.price(&order.instrument)?;
    let notional = spec.position_value(order.quantity, price)?;
    if !notional.is_finite() {
        return Some(RefusalReason::Projection(RiskError::Unmarkable(
            order.instrument.clone(),
        )));
    }
    if notional > account.cash + CASH_SLACK {
        return Some(RefusalReason::Cash {
            notional,
            cash: account.cash,
        });
    }
    None
}

/// Apply an approved order to the shadow book the next check will read.
fn apply(account: &mut AccountSnapshot, order: &Planned, specs: &Specs) {
    *account
        .positions
        .entry(order.instrument.clone())
        .or_insert(0.0) += order.delta();
    let Some(spec) = specs.get(&order.instrument) else {
        return;
    };
    if spec.margin_per_contract.is_some() {
        return;
    }
    let Some(price) = account.price(&order.instrument) else {
        return;
    };
    let Some(notional) = spec.position_value(order.quantity, price) else {
        return;
    };
    if order.side == Side::Buy {
        account.cash -= notional;
    } else {
        account.cash += notional;
    }
}

#[cfg(test)]
// Assertions report failure by panicking, which the workspace lint set bans in
// library code.
#[allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::realized_weights;
    use trading_core::{AccountSnapshot, ContractSpec, Instrument, Specs};

    #[test]
    fn a_multiplied_holding_weighs_at_the_unit_notional_it_was_sized_with() {
        let aaa = Instrument::new("AAA");
        let spec = ContractSpec {
            multiplier: 10.0,
            ..ContractSpec::equity()
        };
        let specs = Specs::new([(aaa.clone(), spec)]);
        // 1,000,000 * 0.19 / 999 is 190.19, not an integer, so the unit step
        // truncates and the assertion below exercises the rounding bound.
        let (nav, price, target) = (1_000_000.0, 99.9, 0.19);
        let unit = spec.unit_notional(price).expect("a positive price");
        let raw = nav * target / unit;
        assert_ne!(
            raw,
            raw.trunc(),
            "the weight has to exercise the quantity step's truncation"
        );
        let quantity = spec.round_quantity(raw);
        let account = AccountSnapshot::new(
            nav,
            quantity.mul_add(-unit, nav),
            [(aaa.clone(), quantity)],
            [(aaa.clone(), price)],
        )
        .expect("the book validates");
        let realized = realized_weights(&account, &specs).expect("the book weighs");
        let rounding = spec.quantity_step * unit / nav;
        assert!((realized.get(&aaa) - target).abs() <= rounding);
        assert!(realized.get(&aaa) < target, "truncation can only read low");
    }
}
