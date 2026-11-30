//! The decision logic a live Interactive Brokers trading loop runs between
//! market data and the TWS socket.
//!
//! The pipeline is five pure stages, each its own module:
//!
//! `weights -> policy -> sizing -> risk -> intent`
//!
//! [`weights`] is the target book a strategy hands in. [`policy`] decides
//! whether one session should trade it at all. [`sizing`] turns target weights
//! into share deltas against the account's marked book. [`risk`] projects each
//! delta onto margin and gross leverage and refuses the ones over a limit.
//! [`intent`] keeps one submission alive until the book matches it, so a re-plan
//! does not double the position. [`boundary`] sits outside the stages and is the
//! only module that names `tws_api::proto`; it parses broker messages into the
//! types the rest of the crate uses and builds outbound orders.
//!
//! Nothing here opens a socket, sleeps, or reads the clock. The shell that owns
//! the TWS connection drives these functions.
//!
//! # Where the rules come from
//!
//! Every rule mirrors the backtester at `QuantJourneyOrg/quantjourney-bt`, so a
//! backtest and a live run size and gate the same trades. `README.md` lists each
//! rule with the reference line it came from.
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

pub mod boundary;
pub mod instrument;
pub mod intent;
pub mod ledger;
pub mod policy;
pub mod risk;
pub mod sizing;
pub mod weights;

pub use instrument::{ContractSpec, Instrument, Specs};
pub use ledger::{AccountSnapshot, SnapshotError};
pub use policy::{
    Breaker, BreakerAction, BreakerConfig, CivilDate, Decision, DriftThreshold, Reason,
    RebalancePolicy, RebalanceState, Schedule, Session, Tick,
};
pub use risk::{Pending, Projection, Rejection, RiskError, RiskLimits};
pub use sizing::{PlanError, PlanRequest, Planned, Side, plan};
pub use weights::{DEFAULT_CASH_BUFFER, TargetWeights, WeightError};
