use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use crate::instrument::{Instrument, Specs};
use crate::ledger::AccountSnapshot;
use crate::sizing::Planned;

/// Positions at or below this size are treated as flat. Matches the
/// reference's short threshold (`pre_trade.py`).
///
/// The machine's holding filter and the request builder's mark check both
/// read it.
pub const FLAT_TOLERANCE: f64 = 1e-12;

/// The risk limits a plan is checked against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RiskLimits {
    /// Fraction of NAV that initial margin may consume.
    pub max_margin_utilization: Option<f64>,
    /// Gross notional over NAV.
    pub max_gross_leverage: Option<f64>,
    pub allow_short: bool,
    /// Count working orders' unfilled remainder as already in the book.
    pub reserve_pending: bool,
}

/// An order already at the broker with shares still unfilled.
#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    pub instrument: Instrument,
    /// Signed shares not yet filled.
    pub delta: f64,
}

/// Margin and gross leverage of one hypothetical book.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Projection {
    /// Initial margin. Infinite when a held name has no usable mark.
    pub margin: f64,
    /// Gross notional over NAV.
    pub gross_leverage: f64,
}

/// Why a planned order was refused.
#[derive(Clone, Debug, PartialEq)]
pub enum Rejection {
    /// The order quantity was not finite and positive.
    Quantity,
    /// The order would leave a short position while shorts are disallowed.
    Short(Instrument),
    /// Initial margin would exceed the limit.
    Margin { projected: f64, limit: f64 },
    /// Gross leverage would exceed the limit.
    Leverage { projected: f64, limit: f64 },
}

impl fmt::Display for Rejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Quantity => formatter.write_str("order quantity must be finite and positive"),
            Self::Short(instrument) => {
                write!(formatter, "short positions are disabled for {instrument}")
            }
            Self::Margin { projected, limit } => write!(
                formatter,
                "projected margin {projected} exceeds limit {limit}"
            ),
            Self::Leverage { projected, limit } => write!(
                formatter,
                "projected gross leverage {projected} exceeds limit {limit}"
            ),
        }
    }
}

impl Error for Rejection {}

/// Why a plan could not be projected at all.
#[derive(Clone, Debug, PartialEq)]
pub enum RiskError {
    /// A held or pending name has no usable contract spec, so its margin is
    /// unknown. A zero multiplier is no usable spec.
    MissingSpec(Instrument),
    /// A held or pending name has no usable mark, so its margin is unknown.
    ///
    /// The reference returns an infinite projection here, and its
    /// `projected <= current` test then reads `inf <= inf` as risk-reducing and
    /// approves the order (`pre_trade.py:263-272`, `115-120`). One stale mark
    /// would switch every limit off. This crate reports the gap instead.
    Unmarkable(Instrument),
}

impl fmt::Display for RiskError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSpec(instrument) => {
                write!(formatter, "no usable contract spec for {instrument}")
            }
            Self::Unmarkable(instrument) => {
                write!(formatter, "no usable mark for {instrument}")
            }
        }
    }
}

impl Error for RiskError {}

/// Project margin and gross leverage for a hypothetical position set.
///
/// # Errors
///
/// [`RiskError::MissingSpec`] when a non-flat name has no usable contract spec,
/// and [`RiskError::Unmarkable`] when one has no usable mark.
pub fn project(
    account: &AccountSnapshot,
    specs: &Specs,
    positions: &BTreeMap<Instrument, f64>,
) -> Result<Projection, RiskError> {
    let mut margin = 0.0;
    let mut gross = 0.0;
    for (instrument, quantity) in positions {
        if quantity.abs() <= FLAT_TOLERANCE {
            continue;
        }
        let spec = specs
            .get(instrument)
            .ok_or_else(|| RiskError::MissingSpec(instrument.clone()))?;
        let price = account
            .price(instrument)
            .ok_or_else(|| RiskError::Unmarkable(instrument.clone()))?;
        let unit = spec
            .unit_notional(price)
            .ok_or_else(|| RiskError::MissingSpec(instrument.clone()))?;
        let per_contract = spec.margin_per_contract;
        margin = f64::mul_add(quantity.abs(), per_contract.unwrap_or(unit), margin);
        gross = f64::mul_add(quantity.abs(), unit, gross);
    }
    let nav = account.nav.abs();
    let gross_leverage = if nav > FLAT_TOLERANCE {
        gross / nav
    } else if gross <= FLAT_TOLERANCE {
        0.0
    } else {
        f64::INFINITY
    };
    Ok(Projection {
        margin,
        gross_leverage,
    })
}

/// Check one planned order against the limits, given everything already at
/// the broker.
///
/// `Ok(Ok(()))` approves, `Ok(Err(rejection))` refuses this order, and
/// `Err(RiskError)` means the book itself cannot be projected.
///
/// # Errors
///
/// [`RiskError::MissingSpec`] when a held or pending name has no usable
/// contract spec, and [`RiskError::Unmarkable`] when one has no usable mark.
pub fn check(
    limits: &RiskLimits,
    planned: &Planned,
    account: &AccountSnapshot,
    specs: &Specs,
    pending: &[Pending],
) -> Result<Result<(), Rejection>, RiskError> {
    if !planned.quantity.is_finite() || planned.quantity <= 0.0 {
        return Ok(Err(Rejection::Quantity));
    }

    let mut current = account.positions.clone();
    if limits.reserve_pending {
        for order in pending {
            *current.entry(order.instrument.clone()).or_insert(0.0) += order.delta;
        }
    }
    let mut projected = current.clone();
    *projected.entry(planned.instrument.clone()).or_insert(0.0) += planned.delta();

    let projected_quantity = projected.get(&planned.instrument).copied().unwrap_or(0.0);
    if !limits.allow_short && projected_quantity < -FLAT_TOLERANCE {
        return Ok(Err(Rejection::Short(planned.instrument.clone())));
    }

    let current_projection = project(account, specs, &current)?;
    let projected_projection = project(account, specs, &projected)?;

    // A trade that lowers margin stays executable even when the book already
    // sits outside a limit, which is the only way to trade back inside one.
    let risk_reducing = projected_projection.margin <= current_projection.margin;
    if risk_reducing {
        return Ok(Ok(()));
    }

    if let Some(limit) = limits.max_margin_utilization {
        let allowed = account.nav.max(0.0) * limit;
        if projected_projection.margin > allowed {
            return Ok(Err(Rejection::Margin {
                projected: projected_projection.margin,
                limit: allowed,
            }));
        }
    }

    if let Some(limit) = limits.max_gross_leverage
        && projected_projection.gross_leverage > limit
    {
        return Ok(Err(Rejection::Leverage {
            projected: projected_projection.gross_leverage,
            limit,
        }));
    }

    Ok(Ok(()))
}
