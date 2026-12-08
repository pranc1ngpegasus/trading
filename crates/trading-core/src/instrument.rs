use std::collections::BTreeMap;
use std::fmt;

/// A broker symbol, as it appears in a TWS position or order.
///
/// A newtype so a symbol can never stand in where a quantity or a weight
/// belongs. Ordered by symbol, which is what keeps a plan's output stable.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Instrument(String);

impl Instrument {
    #[must_use]
    pub fn new(symbol: &str) -> Self {
        Self(symbol.to_owned())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Instrument {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// How one unit of an instrument converts to notional, and how its quantity
/// may be quoted.
///
/// Mirrors `execution/contract_spec.py` in the reference backtester.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContractSpec {
    /// Contract size: `1.0` for an equity, `50.0` for `ES`, `100_000.0` for FX.
    pub multiplier: f64,
    /// Executable quantity increment: `1.0` for an equity, `0.01` for a
    /// fractional share.
    pub quantity_step: f64,
    /// Smallest tradeable size; below it the rounded quantity is zero.
    pub min_quantity: f64,
    /// Initial margin per contract, when the broker quotes one rather than
    /// charging full notional.
    pub margin_per_contract: Option<f64>,
}

impl ContractSpec {
    /// The spec for a cash equity: whole shares, no margin override.
    #[must_use]
    pub const fn equity() -> Self {
        Self {
            multiplier: 1.0,
            quantity_step: 1.0,
            min_quantity: 0.0,
            margin_per_contract: None,
        }
    }

    /// Notional of one contract at `price`, or `None` when the spec or the
    /// price cannot price anything.
    ///
    /// The magnitude is `|price| * multiplier`. `multiplier` is taken
    /// absolutely because a negative contract size is a data fault, and a
    /// negative notional would size every order on the wrong side. A zero or
    /// non-finite multiplier is no unit at all rather than a zero one, so a
    /// corrupt spec is reported instead of silently valuing a holding at zero.
    ///
    /// `None` from a caller that already validated `price` therefore means the
    /// spec has no usable multiplier.
    #[must_use]
    pub fn unit_notional(&self, price: f64) -> Option<f64> {
        if !price.is_finite()
            || price <= 0.0
            || !self.multiplier.is_finite()
            || self.multiplier == 0.0
        {
            return None;
        }
        Some(price * self.multiplier.abs())
    }

    /// The signed notional a holding of `quantity` contracts is worth at
    /// `price`, or `None` when the spec has no usable unit notional.
    ///
    /// The one definition of a position's value: a held weight is this divided
    /// by NAV, which is the same unit notional sizing bought the position with.
    #[must_use]
    pub fn position_value(&self, quantity: f64, price: f64) -> Option<f64> {
        self.unit_notional(price).map(|unit| quantity * unit)
    }

    /// Round `quantity` toward zero onto `quantity_step`, then apply the
    /// `min_quantity` floor.
    ///
    /// Truncation toward zero is deliberate: a negative target rounds to a
    /// less negative number, never past it.
    #[must_use]
    pub fn round_quantity(&self, quantity: f64) -> f64 {
        if !quantity.is_finite() || !self.quantity_step.is_finite() || self.quantity_step <= 0.0 {
            return 0.0;
        }
        // The epsilon absorbs the representation error of the division, so
        // 3.0 / 0.1 does not truncate to 29 steps.
        let bias = quantity.signum() * 1e-12;
        let stepped = (quantity / self.quantity_step + bias).trunc() * self.quantity_step;
        // Twelve places drops the residue the step multiply leaves behind, so
        // the floor below compares an exact step multiple against the minimum.
        let rounded = (stepped * 1e12).round() / 1e12;
        if rounded.abs() < self.min_quantity {
            return 0.0;
        }
        rounded
    }
}

/// The contract specs a book's instruments are sized with.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Specs(BTreeMap<Instrument, ContractSpec>);

impl Specs {
    #[must_use]
    pub fn new(specs: impl IntoIterator<Item = (Instrument, ContractSpec)>) -> Self {
        Self(specs.into_iter().collect())
    }

    #[must_use]
    pub fn get(&self, instrument: &Instrument) -> Option<&ContractSpec> {
        self.0.get(instrument)
    }

    #[must_use]
    pub fn insert(&mut self, instrument: Instrument, spec: ContractSpec) -> Option<ContractSpec> {
        self.0.insert(instrument, spec)
    }
}
