//! What to trade and how much, decided from an account snapshot and target
//! weights, with no broker in the types.
//!
//! This crate is the trading logic. It has no dependencies: no broker client, no
//! protobuf schema, no network stack, no clock. The shell that owns a connection
//! reads an account, calls these functions, and translates the result into
//! whatever its venue expects. `tests/decoupling.rs` fails if a dependency creeps
//! in.
//!
//! Five pure stages, one module each:
//!
//! `weights -> policy -> sizing -> risk -> intent`
//!
//! [`weights`] is the target book a strategy hands in. [`policy`] decides
//! whether one session should trade it at all. [`sizing`] turns target weights
//! into quantity deltas against the account's marked book. [`risk`] projects each
//! delta onto a margin and a gross-exposure measure and refuses the ones over a
//! limit. [`intent`] keeps one submission alive until the book matches it, so a
//! re-plan does not double the position.
//!
//! # Broker neutrality
//!
//! No module here names a venue client, a wire format, a status string, or an
//! order id range; `tests/decoupling.rs` enforces that on the protocol's
//! vocabulary. Two doc comments from before that guard still say TWS in passing
//! ([`instrument`], [`policy`]); neither names a type, a field, or a value.
//! Sizing works in quantity units of an [`instrument::ContractSpec`], and an
//! [`intent::OrderTag`] is an opaque token the caller hands back.
//! [`fill`] carries one rule for every reader of an average fill price; it is
//! stated venue-neutrally, and any crate that prices a notional shares it rather
//! than forking it. The venue's own wording lives where the wire is parsed. Two
//! edges connect this crate to a real broker, and both live in an adapter:
//!
//! - Wire messages are parsed into [`ledger::AccountSnapshot`], [`weights`] and
//!   the price map before any stage runs.
//! - A stage's output is turned into a venue order, and a venue's order state is
//!   mapped onto [`intent::Work`], after the stage returns.
//!
//! # Where the rules come from
//!
//! Every rule mirrors the backtester at `QuantJourneyOrg/quantjourney-bt`, so a
//! backtest and a live run size and gate the same trades. The repository README
//! lists each rule with the reference line it came from.
//!
//! Four reference features stay out, because they exist to compensate for a bar
//! sample a live feed never has:
//!
//! - Bar-derived fills, the stop-before-limit same-bar rule, and the three
//!   slippage models. A live order gets a real fill.
//! - The volume-participation cap from lagged average volume.
//! - The partial-rebalance sleeve and the tax-lot holding-period heuristic. A live
//!   book has real lots and a broker that reports them.
//! - The tracking-error trigger. It needs a benchmark return series, and an
//!   operator who wants it can compute a target weight instead.

pub mod fill;
pub mod instrument;
pub mod intent;
pub mod ledger;
pub mod policy;
pub mod risk;
pub mod sizing;
pub mod weights;

pub use instrument::{ContractSpec, Instrument, Specs};
pub use intent::{Action, Intent, IntentError, OrderTag, Work, next_action};
pub use ledger::{AccountSnapshot, SnapshotError};
pub use policy::{
    Breaker, BreakerAction, BreakerConfig, CivilDate, Decision, DriftThreshold, MemoryError,
    Reason, RebalanceMemory, RebalancePolicy, RebalanceState, Schedule, Session, TURNOVER_WINDOW,
    Tick,
};
pub use risk::{FLAT_TOLERANCE, Pending, Projection, Rejection, RiskError, RiskLimits};
pub use sizing::{PlanError, PlanRequest, Planned, Side, plan};
pub use weights::{DEFAULT_CASH_BUFFER, TargetWeights, WeightError};
