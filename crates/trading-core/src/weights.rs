use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use crate::instrument::Instrument;

/// The share of NAV a strategy leaves uninvested as a cash buffer.
///
/// The reference default (`core.py:1805-1806`): a 0.05 buffer scales target
/// weights by 0.95.
pub const DEFAULT_CASH_BUFFER: f64 = 0.05;

/// Why a [`TargetWeights`] could not be built.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WeightError {
    /// A weight was NaN or infinite.
    NonFinite,
    /// A weight exceeded 10 in absolute value, which is a unit error rather
    /// than a leverage choice.
    TooLarge,
}

impl fmt::Display for WeightError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFinite => formatter.write_str("weight must be finite"),
            Self::TooLarge => formatter.write_str("weight must not exceed 10 in absolute value"),
        }
    }
}

impl Error for WeightError {}

/// A book of target weights, keyed by instrument.
///
/// An absent name reads as `0.0`. Ordered, so every union and sum below
/// iterates in symbol order and a plan is reproducible.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TargetWeights(BTreeMap<Instrument, f64>);

impl TargetWeights {
    /// # Errors
    ///
    /// [`WeightError::NonFinite`] when a weight is NaN or infinite, and
    /// [`WeightError::TooLarge`] when one exceeds 10 in absolute value.
    pub fn new(weights: impl IntoIterator<Item = (Instrument, f64)>) -> Result<Self, WeightError> {
        let mut book = BTreeMap::new();
        for (instrument, weight) in weights {
            if !weight.is_finite() {
                return Err(WeightError::NonFinite);
            }
            if weight.abs() > 10.0 {
                return Err(WeightError::TooLarge);
            }
            // Summing duplicates keeps the last write, matching a re-sent
            // target for one name.
            book.insert(instrument, weight);
        }
        Ok(Self(book))
    }

    /// The weight for `instrument`, or `0.0` when absent.
    #[must_use]
    pub fn get(&self, instrument: &Instrument) -> f64 {
        self.0.get(instrument).copied().unwrap_or(0.0)
    }

    /// Weights in symbol order.
    pub fn iter(&self) -> impl Iterator<Item = (&Instrument, f64)> {
        self.0
            .iter()
            .map(|(instrument, weight)| (instrument, *weight))
    }

    /// Every weight multiplied by `factor`, for the cash buffer and the
    /// breaker actions.
    #[must_use]
    pub fn scaled(&self, factor: f64) -> Self {
        Self(
            self.0
                .iter()
                .map(|(instrument, weight)| (instrument.clone(), weight * factor))
                .collect(),
        )
    }

    /// The largest `|self - other|` over the union of both key sets.
    ///
    /// A name in one book and not the other compares against `0.0`, so an
    /// added or dropped name counts as movement.
    #[must_use]
    pub fn max_abs_difference(&self, other: &Self) -> f64 {
        self.union(other)
            .map(|instrument| (self.get(instrument) - other.get(instrument)).abs())
            .fold(0.0, f64::max)
    }

    /// `sum |self - realized|` over the union, the one-way trade cost of
    /// moving from `realized` to this book.
    #[must_use]
    pub fn turnover_to(&self, realized: &Self) -> f64 {
        self.union(realized)
            .map(|instrument| (self.get(instrument) - realized.get(instrument)).abs())
            .sum()
    }

    /// Both key sets merged, each name once.
    pub(crate) fn union<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a Instrument> {
        self.0.keys().chain(
            other
                .0
                .keys()
                .filter(|instrument| !self.0.contains_key(*instrument)),
        )
    }
}
