use std::collections::BTreeMap;

use trading_core::{Instrument, TargetWeights};

use crate::params::{Admitted, BARS_PER_YEAR};

/// Whether a name is held by the signal.
///
/// There is no short arm. A decline is flat, which is cash, not a borrow.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Regime {
    /// No position from this signal.
    Flat,
    /// Long, sized by the volatility target.
    Long,
}

/// Why a name was forced flat before a t-stat was trusted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    /// A close was non-finite, or not strictly positive, or a log return was not finite.
    Price,
    /// Fewer closes than the longest window plus one.
    History,
    /// The volatility window had no positive sample variance, so a t-stat would divide by nothing.
    Degenerate,
}

/// One name at one session, before the book is scaled to the gross cap.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Assessment {
    /// Regime after this session's closes. A [`Fault`] clears a previous long.
    pub regime: Regime,
    /// Pre-gross weight. Zero unless the regime is [`Regime::Long`].
    pub weight: f64,
    /// Slow t-stat, when one could be computed.
    pub slow_t: Option<f64>,
    /// Fast t-stat, when one could be computed.
    pub fast_t: Option<f64>,
    /// Annualized sample volatility, when the window had a usable variance.
    pub annual_vol: Option<f64>,
    /// Set when the name was forced flat. The stats are then absent.
    pub fault: Option<Fault>,
}

/// Decide one name from its closes and the regime the previous session left.
///
/// `closes` is oldest first. The last element is the session being decided.
/// The function reads no clock and keeps no state: the caller passes `prev`.
#[must_use]
pub fn assess(closes: &[f64], prev: Regime, params: &Admitted) -> Assessment {
    if closes
        .iter()
        .any(|price| !price.is_finite() || *price <= 0.0)
    {
        return flat(Fault::Price);
    }

    let coefficients = params.params();
    let need = coefficients
        .slow_lookback
        .max(coefficients.fast_lookback)
        .max(coefficients.vol_lookback);
    let Ok(need_bars) = usize::try_from(need) else {
        return flat(Fault::History);
    };
    // One extra close, because a return consumes a pair.
    if closes.len() < need_bars.saturating_add(1) {
        return flat(Fault::History);
    }

    let Some(returns) = log_returns(closes) else {
        return flat(Fault::Price);
    };
    let Some(vol_window) = tail(&returns, coefficients.vol_lookback) else {
        return flat(Fault::History);
    };
    let Some(vol) = sample_stdev(vol_window) else {
        return flat(Fault::Degenerate);
    };
    let Some(slow_window) = tail(&returns, coefficients.slow_lookback) else {
        return flat(Fault::History);
    };
    let Some(fast_window) = tail(&returns, coefficients.fast_lookback) else {
        return flat(Fault::History);
    };
    let (Some(slow_t), Some(fast_t)) = (t_stat(slow_window, vol), t_stat(fast_window, vol)) else {
        return flat(Fault::Degenerate);
    };

    let regime = next_regime(
        prev,
        slow_t,
        fast_t,
        coefficients.z_enter,
        coefficients.z_exit,
    );
    let annual_vol = vol * f64::from(BARS_PER_YEAR).sqrt();
    let weight = long_weight(
        regime,
        annual_vol,
        coefficients.target_vol,
        coefficients.max_weight,
    );
    if !weight.is_finite() {
        return flat(Fault::Degenerate);
    }

    Assessment {
        regime: if weight > 0.0 { regime } else { Regime::Flat },
        weight,
        slow_t: Some(slow_t),
        fast_t: Some(fast_t),
        annual_vol: Some(annual_vol),
        fault: None,
    }
}

/// Fold [`assess`] from the first close, starting flat.
///
/// This is the pure form of the state the live loop stores. A live session
/// calls [`assess`] once with the stored regime; replaying the whole tape
/// must land on the same regime.
#[must_use]
pub fn replay(closes: &[f64], params: &Admitted) -> Vec<Assessment> {
    let mut regime = Regime::Flat;
    let mut out = Vec::with_capacity(closes.len());
    for end in 1..=closes.len() {
        let assessment = assess(&closes[..end], regime, params);
        regime = assessment.regime;
        out.push(assessment);
    }
    out
}

/// Scale positive weights so the gross is at most the admitted cap.
///
/// A non-finite, negative, or above-cap weight is dropped or clipped before
/// the scale, so a caller that did not go through [`assess`] still cannot
/// short or lever the book. Names that land at zero are omitted; an absent
/// name reads as zero in [`TargetWeights`].
#[must_use]
pub fn allocate(
    names: impl IntoIterator<Item = (Instrument, f64)>,
    params: &Admitted,
) -> TargetWeights {
    let mut raw = BTreeMap::<Instrument, f64>::new();
    for (instrument, weight) in names {
        let capped = usable(weight, params.max_weight());
        if capped > 0.0 {
            raw.insert(instrument, capped);
        }
    }

    let sum: f64 = raw.values().sum();
    let cap = params.gross_cap();
    let factor = if sum > cap && sum.is_finite() && cap > 0.0 {
        cap / sum
    } else {
        1.0
    };

    let kept = raw
        .into_iter()
        .map(|(instrument, weight)| (instrument, weight * factor))
        .filter(|(_, weight)| weight.is_finite() && *weight > 0.0);
    // Every kept weight is finite and at most the gross cap, which is below
    // the weight type's absolute limit of 10. Default is that constructor's
    // empty book, not a case these inputs produce.
    TargetWeights::new(kept).unwrap_or_default()
}

/// A faulted name is flat, with no statistic a caller could trade on.
const fn flat(fault: Fault) -> Assessment {
    Assessment {
        regime: Regime::Flat,
        weight: 0.0,
        slow_t: None,
        fast_t: None,
        annual_vol: None,
        fault: Some(fault),
    }
}

/// Enter only when both horizons agree and the slow t-stat clears the hurdle.
/// Leave when they stop agreeing, or when the slow t-stat falls through the exit.
fn next_regime(prev: Regime, slow_t: f64, fast_t: f64, z_enter: f64, z_exit: f64) -> Regime {
    let aligned = slow_t > 0.0 && fast_t > 0.0;
    match prev {
        Regime::Flat => {
            if aligned && slow_t >= z_enter {
                Regime::Long
            } else {
                Regime::Flat
            }
        }
        Regime::Long => {
            if !aligned || slow_t < z_exit {
                Regime::Flat
            } else {
                Regime::Long
            }
        }
    }
}

/// Inverse-volatility size of a long, clipped to the per-name cap. Anything
/// else is zero, including a long whose annualized volatility is not usable.
fn long_weight(regime: Regime, annual_vol: f64, target_vol: f64, max_weight: f64) -> f64 {
    if regime != Regime::Long || !annual_vol.is_finite() || annual_vol <= 0.0 {
        return 0.0;
    }
    (target_vol / annual_vol).clamp(0.0, max_weight)
}

/// Drop a weight the book is not allowed to hold.
fn usable(weight: f64, max_weight: f64) -> f64 {
    if weight.is_finite() && weight > 0.0 {
        weight.min(max_weight)
    } else {
        0.0
    }
}

/// Log returns of a series that has already been checked positive and finite.
///
/// `None` when a ratio's logarithm is not finite, which a huge jump can do
/// even though both prices were finite.
fn log_returns(closes: &[f64]) -> Option<Vec<f64>> {
    let mut returns = Vec::with_capacity(closes.len().saturating_sub(1));
    for pair in closes.windows(2) {
        let ret = (pair[1] / pair[0]).ln();
        if !ret.is_finite() {
            return None;
        }
        returns.push(ret);
    }
    Some(returns)
}

/// The last `count` values, or `None` when the slice is shorter than that.
fn tail(values: &[f64], count: u32) -> Option<&[f64]> {
    let count = usize::try_from(count).ok()?;
    if values.len() < count {
        return None;
    }
    Some(&values[values.len() - count..])
}

/// Unbiased sample standard deviation.
///
/// Zero and non-finite variances return `None`. A constant series must not
/// be sized as if it had a tiny volatility.
fn sample_stdev(values: &[f64]) -> Option<f64> {
    if values.len() < 2 {
        return None;
    }
    let count = f64::from(u32::try_from(values.len()).ok()?);
    let mean = values.iter().sum::<f64>() / count;
    let mut square = 0.0;
    for value in values {
        let delta = value - mean;
        square = delta.mul_add(delta, square);
    }
    let variance = square / (count - 1.0);
    if !variance.is_finite() || variance <= 0.0 {
        return None;
    }
    let deviation = variance.sqrt();
    deviation.is_finite().then_some(deviation)
}

/// `sum / (sigma * sqrt(n))` of one window.
fn t_stat(window: &[f64], vol: f64) -> Option<f64> {
    if !vol.is_finite() || vol <= 0.0 {
        return None;
    }
    let count = u32::try_from(window.len()).ok()?;
    if count == 0 {
        return None;
    }
    let sum: f64 = window.iter().sum();
    let stat = sum / (vol * f64::from(count).sqrt());
    stat.is_finite().then_some(stat)
}

/// The helpers below are private, so their documented contracts are pinned from
/// inside the module. `assess` cannot reach them with the inputs these cover:
/// an admitted `vol_lookback` is at least [`crate::params::VOL_MIN`], and the
/// volatility `sample_stdev` hands on is always positive.
#[cfg(test)]
mod helper_contracts {
    #![allow(clippy::expect_used)]

    use super::{Regime, long_weight, sample_stdev, t_stat, usable};

    #[test]
    fn a_two_sample_window_still_has_a_deviation() {
        // `sample_stdev` refuses only a window shorter than two. A two-value
        // window is the boundary the `< 2` guard has to keep computing at.
        let deviation = sample_stdev(&[1.0, 2.0]).expect("two values have a deviation");
        assert!(
            (deviation - 0.707_106_781_186_547_5).abs() < 1e-15,
            "{deviation}"
        );
    }

    #[test]
    fn a_constant_window_has_no_deviation() {
        // A constant series must not be sized as if it had a tiny volatility,
        // so its zero variance is a refusal rather than `Some(0.0)`.
        assert_eq!(sample_stdev(&[2.0, 2.0, 2.0]), None);
        assert_eq!(sample_stdev(&[1.0]), None);
        assert_eq!(sample_stdev(&[]), None);
    }

    #[test]
    fn a_t_stat_needs_a_positive_volatility() {
        // The guard refuses a zero and a negative sigma alike. Only the
        // conjunction of the two conditions refuses both.
        assert_eq!(t_stat(&[1.0, 2.0], 0.0), None);
        assert_eq!(t_stat(&[1.0, 2.0], -1.0), None);
        assert_eq!(t_stat(&[1.0, 2.0], f64::NAN), None);
    }

    #[test]
    fn a_long_is_sized_by_inverse_volatility() {
        // The happy path: a long with a usable volatility gets
        // `target_vol / annual_vol`, clipped to the name cap.
        assert!((long_weight(Regime::Long, 1.0, 0.08, 0.2) - 0.08).abs() < 1e-15);
        assert!((long_weight(Regime::Long, 0.4, 0.08, 0.2) - 0.2).abs() < 1e-15);
    }

    #[test]
    fn anything_but_a_usable_long_weighs_nothing() {
        // Each disjunct of the guard is enough on its own, so a zero
        // volatility, a non-finite one, and a flat regime all weigh zero.
        assert_eq!(long_weight(Regime::Long, 0.0, 0.08, 0.2), 0.0);
        assert_eq!(long_weight(Regime::Long, f64::INFINITY, 0.08, 0.2), 0.0);
        assert_eq!(long_weight(Regime::Flat, 1.0, 0.08, 0.2), 0.0);
    }

    #[test]
    fn a_positive_weight_is_kept_up_to_the_cap() {
        assert_eq!(usable(0.1, 0.2), 0.1);
        assert_eq!(usable(0.3, 0.2), 0.2);
    }

    #[test]
    fn a_non_positive_or_non_finite_weight_is_dropped() {
        // Zero, a negative, an infinity, and a NaN all weigh nothing. A zero
        // is the boundary the `> 0.0` guard has to keep dropping.
        assert_eq!(usable(0.0, 0.2), 0.0);
        // `-0.0` is not greater than zero, so it lands on `+0.0`. A `>=` guard
        // would hand back `-0.0`, which the sign bit distinguishes.
        assert!(usable(-0.0, 0.2).is_sign_positive());
        assert_eq!(usable(-0.1, 0.2), 0.0);
        assert_eq!(usable(f64::INFINITY, 0.2), 0.0);
        assert!(usable(f64::NAN, 0.2).abs() < f64::EPSILON);
    }
}
