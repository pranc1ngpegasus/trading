use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;

use crate::instrument::{Instrument, Specs};
use crate::ledger::AccountSnapshot;
use crate::weights::TargetWeights;

/// Which leg of an intent an order belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    /// Flat the opposite side before opening the target.
    Close,
    /// Open the target side after the close leg.
    Open,
    /// Move an existing same-sign position to target.
    Rebalance,
}

/// The direction an order works in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Buy,
    Sell,
}

/// One order the plan asks for, in signed-origin, positive-quantity form.
///
/// `quantity` is always positive; `side` carries the direction, which is what
/// the broker's `Order.action` wants.
#[derive(Clone, Debug, PartialEq)]
pub struct Planned {
    pub instrument: Instrument,
    pub side: Side,
    pub quantity: f64,
    pub phase: Phase,
}

impl Planned {
    /// The signed quantity this order adds to the position.
    #[must_use]
    pub fn delta(&self) -> f64 {
        match self.side {
            Side::Buy => self.quantity,
            Side::Sell => -self.quantity,
        }
    }
}

/// Why [`plan`] refused to produce orders.
#[derive(Clone, Debug, PartialEq)]
pub enum PlanError {
    /// A name that is held or has a non-zero target has no usable contract
    /// spec, including one whose multiplier is zero.
    MissingSpec(Instrument),
    /// A position sits in a name the strategy no longer targets and cannot be
    /// resized without a spec, so the plan cannot say how much to close.
    UnknownInstrument(Instrument),
}

impl fmt::Display for PlanError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSpec(instrument) => {
                write!(formatter, "no usable contract spec for {instrument}")
            }
            Self::UnknownInstrument(instrument) => {
                write!(
                    formatter,
                    "{instrument} is in the book but not the strategy"
                )
            }
        }
    }
}

impl Error for PlanError {}

/// Everything [`plan`] reads.
#[derive(Clone, Copy, Debug)]
pub struct PlanRequest<'a> {
    pub weights: &'a TargetWeights,
    pub account: &'a AccountSnapshot,
    pub specs: &'a Specs,
    /// Order-size floor, as a fraction of NAV. `0.0` disables it.
    pub min_trade_weight: f64,
}

/// Turn target weights into the orders that move the marked book onto them.
///
/// Sells and closes come first, then buys, each group in symbol order, so a
/// sale funds the purchase it enables.
///
/// # Errors
///
/// [`PlanError::MissingSpec`] when a held or targeted name has no usable
/// contract spec, and [`PlanError::UnknownInstrument`] for a held name the
/// strategy does not target.
pub fn plan(request: &PlanRequest<'_>) -> Result<Vec<Planned>, PlanError> {
    let mut reductions = Vec::new();
    let mut increases = Vec::new();

    for instrument in universe(request) {
        let weight = request.weights.get(&instrument);
        let current = request.account.position(&instrument);
        if weight == 0.0 && current == 0.0 {
            // A name in the strategy universe but not in the book needs no
            // spec and gets no order.
            continue;
        }
        let spec = request.specs.get(&instrument).ok_or_else(|| {
            if weight == 0.0 {
                PlanError::UnknownInstrument(instrument.clone())
            } else {
                PlanError::MissingSpec(instrument.clone())
            }
        })?;
        // A valid price cannot yield `None` here, so this probes the spec's own
        // multiplier. A corrupt spec fails closed even when the name has no
        // mark; a valid spec with no mark is a feed gap and gets no order.
        spec.unit_notional(1.0)
            .ok_or_else(|| PlanError::MissingSpec(instrument.clone()))?;
        let Some(price) = request.account.price(&instrument) else {
            continue;
        };
        let unit = spec
            .unit_notional(price)
            .ok_or_else(|| PlanError::MissingSpec(instrument.clone()))?;
        let target = spec.round_quantity(request.account.nav * weight / unit);

        if current * target < 0.0 {
            let close = Planned {
                instrument: instrument.clone(),
                side: side_of(-current),
                quantity: current.abs(),
                phase: Phase::Close,
            };
            let open = Planned {
                instrument: instrument.clone(),
                side: side_of(target),
                quantity: target.abs(),
                phase: Phase::Open,
            };
            reductions.push(close);
            increases.push(open);
            continue;
        }

        let delta = target - current;
        if delta == 0.0 {
            continue;
        }
        if delta.abs() * unit / request.account.nav < request.min_trade_weight {
            continue;
        }
        let order = Planned {
            instrument: instrument.clone(),
            side: side_of(delta),
            quantity: delta.abs(),
            phase: Phase::Rebalance,
        };
        // Compare magnitudes after rounding, not the delta's sign: on two short
        // positions a positive delta is a reduction (`simulator.py:551-557`).
        if target.abs() < current.abs() {
            reductions.push(order);
        } else {
            increases.push(order);
        }
    }

    reductions.extend(increases);
    Ok(reductions)
}

/// Every name the plan must consider: the target's keys plus the book's.
///
/// The book is walked in symbol order, so the union is stable and a plan for
/// the same inputs is byte-identical.
fn universe(request: &PlanRequest<'_>) -> Vec<Instrument> {
    let mut names: BTreeSet<&Instrument> = request.weights.iter().map(|(i, _)| i).collect();
    names.extend(request.account.positions.keys());
    names.into_iter().cloned().collect()
}

/// The side a signed delta works in.
///
/// Every caller passes a non-zero delta: the zero cases are skipped above, and
/// a close leg passes `-current` with `current != 0`. `is_sign_positive` states
/// that precondition outright instead of leaving a comparison whose boundary
/// no caller can reach.
const fn side_of(signed: f64) -> Side {
    if signed.is_sign_positive() {
        Side::Buy
    } else {
        Side::Sell
    }
}
