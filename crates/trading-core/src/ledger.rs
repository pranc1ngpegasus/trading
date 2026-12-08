use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use crate::instrument::{Instrument, Specs};

/// Why an [`AccountSnapshot`] could not be built.
///
/// Each variant names the instrument whose value failed, except for the two
/// account-level fields. `Display` repeats it, so a caller that logs the error
/// alone still knows which name was bad.
#[derive(Clone, Debug, PartialEq)]
pub enum SnapshotError {
    /// Net liquidation was not finite or was zero or negative.
    Nav(f64),
    /// Cash was not finite.
    Cash(f64),
    /// A position quantity was not finite.
    Position { instrument: Instrument, value: f64 },
    /// A mark price was not finite or was zero or negative.
    Price { instrument: Instrument, value: f64 },
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nav(value) => write!(formatter, "nav must be finite and positive, got {value}"),
            Self::Cash(value) => write!(formatter, "cash must be finite, got {value}"),
            Self::Position { instrument, value } => {
                write!(
                    formatter,
                    "position in {instrument} must be finite, got {value}"
                )
            }
            Self::Price { instrument, value } => {
                write!(
                    formatter,
                    "price of {instrument} must be finite and positive, got {value}"
                )
            }
        }
    }
}

impl Error for SnapshotError {}

/// One broker account as the loop sees it at the top of a session.
///
/// The only validation boundary in the crate. Past `new`, every quantity, price
/// and total is finite by construction, so sizing and risk divide without a
/// guard.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountSnapshot {
    /// Net liquidation value. Positive and finite.
    pub nav: f64,
    /// Cash balance. Finite, but signed: a margin account can owe.
    pub cash: f64,
    /// Signed position quantities by instrument.
    pub positions: BTreeMap<Instrument, f64>,
    /// Mark prices. An absent instrument has no usable mark.
    pub prices: BTreeMap<Instrument, f64>,
}

impl AccountSnapshot {
    /// # Errors
    ///
    /// [`SnapshotError::Nav`] when `nav` is not finite or not positive,
    /// [`SnapshotError::Cash`] when `cash` is not finite,
    /// [`SnapshotError::Position`] when a quantity is not finite, and
    /// [`SnapshotError::Price`] when a mark is not finite or not positive.
    pub fn new(
        nav: f64,
        cash: f64,
        positions: impl IntoIterator<Item = (Instrument, f64)>,
        prices: impl IntoIterator<Item = (Instrument, f64)>,
    ) -> Result<Self, SnapshotError> {
        if !nav.is_finite() || nav <= 0.0 {
            return Err(SnapshotError::Nav(nav));
        }
        if !cash.is_finite() {
            return Err(SnapshotError::Cash(cash));
        }
        let positions = positions
            .into_iter()
            .map(|(instrument, value)| {
                if value.is_finite() {
                    Ok((instrument, value))
                } else {
                    Err(SnapshotError::Position { instrument, value })
                }
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let prices = prices
            .into_iter()
            .map(|(instrument, value)| {
                if value.is_finite() && value > 0.0 {
                    Ok((instrument, value))
                } else {
                    Err(SnapshotError::Price { instrument, value })
                }
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        Ok(Self {
            nav,
            cash,
            positions,
            prices,
        })
    }

    /// The signed quantity held, or `0.0` when the name is not in the book.
    #[must_use]
    pub fn position(&self, instrument: &Instrument) -> f64 {
        self.positions.get(instrument).copied().unwrap_or(0.0)
    }

    /// The mark price, or `None` when the feed has none.
    #[must_use]
    pub fn price(&self, instrument: &Instrument) -> Option<f64> {
        self.prices.get(instrument).copied()
    }

    /// `cash + sum(position_value)`, the identity a broker's reported net
    /// liquidation is reconciled against.
    ///
    /// A holding is worth what sizing bought it with,
    /// [`ContractSpec::unit_notional`](crate::instrument::ContractSpec::unit_notional),
    /// so this total and a weight derived from it agree with the book.
    ///
    /// A position with no mark contributes zero, as `ledger.py:245-258` does,
    /// so a missing mark moves this total rather than failing it. A position
    /// with no usable spec contributes zero too. That zero is this crate's own
    /// rule, not the reference's, which has no spec. It differs from the
    /// machine, which fails closed on a held name with no spec: a
    /// broker-reported NAV can fall back, while a weight cannot.
    #[must_use]
    pub fn marked_nav(&self, specs: &Specs) -> f64 {
        self.positions
            .iter()
            .map(|(instrument, quantity)| self.value(instrument, *quantity, specs))
            .sum::<f64>()
            + self.cash
    }

    /// `sum(|position_value|)`, skipping names with no mark or no usable spec.
    #[must_use]
    pub fn gross_exposure(&self, specs: &Specs) -> f64 {
        self.positions
            .iter()
            .map(|(instrument, quantity)| self.value(instrument, *quantity, specs).abs())
            .sum()
    }

    /// The signed notional a holding is worth, or zero when the book cannot
    /// price it.
    ///
    /// One helper because `marked_nav` and `gross_exposure` are the same value
    /// under two reductions; a second copy would be a second definition of it.
    fn value(&self, instrument: &Instrument, quantity: f64, specs: &Specs) -> f64 {
        self.price(instrument)
            .zip(specs.get(instrument))
            .and_then(|(price, spec)| spec.position_value(quantity, price))
            .unwrap_or(0.0)
    }
}
