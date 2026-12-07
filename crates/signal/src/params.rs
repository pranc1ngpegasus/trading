use std::error::Error;
use std::fmt;

/// Trading sessions in the year the volatility target is annualized against.
///
/// Fixed. A model that could change it would rescale every weight without
/// touching a named knob.
pub const BARS_PER_YEAR: u32 = 252;

/// Slow-momentum window, in bars.
pub const SLOW_MIN: u32 = 63;
/// Slow-momentum window, in bars.
pub const SLOW_MAX: u32 = 252;
/// Fast-momentum window, in bars.
pub const FAST_MIN: u32 = 10;
/// Fast-momentum window, in bars.
pub const FAST_MAX: u32 = 126;
/// Realized-volatility window, in bars.
pub const VOL_MIN: u32 = 10;
/// Realized-volatility window, in bars.
pub const VOL_MAX: u32 = 63;

/// Minimum slow t-stat that may open a long.
pub const Z_ENTER_MIN: f64 = 0.25;
/// Maximum slow t-stat required to open a long.
pub const Z_ENTER_MAX: f64 = 1.25;
/// Lowest slow t-stat the exit threshold may sit at.
pub const Z_EXIT_MIN: f64 = -0.25;
/// Highest slow t-stat the exit threshold may sit at.
pub const Z_EXIT_MAX: f64 = 0.25;
/// `z_enter` must clear `z_exit` by at least this much, so the two thresholds
/// cannot be set on top of each other.
pub const HYSTERESIS_GAP: f64 = 0.25;

/// Annualized volatility target, as a fraction of NAV.
pub const TARGET_VOL_MIN: f64 = 0.04;
/// Annualized volatility target, as a fraction of NAV.
pub const TARGET_VOL_MAX: f64 = 0.12;
/// Per-name weight cap, as a fraction of NAV.
pub const MAX_WEIGHT_MIN: f64 = 0.05;
/// Per-name weight cap, as a fraction of NAV.
pub const MAX_WEIGHT_MAX: f64 = 0.25;
/// Book gross cap, as a fraction of NAV, before the cash buffer.
pub const GROSS_CAP_MIN: f64 = 0.20;
/// Book gross cap, as a fraction of NAV, before the cash buffer.
pub const GROSS_CAP_MAX: f64 = 0.50;

/// Coefficients a model may propose.
///
/// Plain data. Nothing in here has been checked, and [`admit`] is the only
/// constructor of a set the signal will read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SignalParams {
    /// Bars in the slow momentum sum.
    pub slow_lookback: u32,
    /// Bars in the confirming momentum sum. Must be at most half the slow window.
    pub fast_lookback: u32,
    /// Bars in the realized-volatility estimate.
    pub vol_lookback: u32,
    /// Slow t-stat required to enter from flat.
    pub z_enter: f64,
    /// Slow t-stat below which a long is closed.
    pub z_exit: f64,
    /// Annualized volatility the long is sized toward.
    pub target_vol: f64,
    /// Largest weight one name may hold, before the book is scaled.
    pub max_weight: f64,
    /// Largest gross weight the book may hold, before the cash buffer.
    pub gross_cap: f64,
}

impl SignalParams {
    /// The coefficients the loop runs on when no proposal has been admitted.
    #[must_use]
    pub const fn standard() -> Self {
        Self {
            slow_lookback: 126,
            fast_lookback: 21,
            vol_lookback: 21,
            z_enter: 0.50,
            z_exit: 0.0,
            target_vol: 0.08,
            max_weight: 0.20,
            gross_cap: 0.40,
        }
    }
}

impl Default for SignalParams {
    fn default() -> Self {
        Self::standard()
    }
}

/// A [`SignalParams`] that has passed [`admit`].
///
/// The fields stay private so a caller cannot widen a bound by writing through
/// the value. The signal reads this type and refuses the unchecked one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Admitted {
    params: SignalParams,
}

impl Admitted {
    /// [`SignalParams::standard`], already inside the box.
    #[must_use]
    pub const fn standard() -> Self {
        Self {
            params: SignalParams::standard(),
        }
    }

    /// The coefficients, for logging and for the shell that wants to show them.
    #[must_use]
    pub const fn params(self) -> SignalParams {
        self.params
    }

    /// Per-name cap the allocator enforces again, in case a weight was built
    /// outside [`crate::assess`].
    #[must_use]
    pub const fn max_weight(self) -> f64 {
        self.params.max_weight
    }

    /// Book gross cap.
    #[must_use]
    pub const fn gross_cap(self) -> f64 {
        self.params.gross_cap
    }
}

/// Which bound a proposal missed.
///
/// The variant is the bound, not the value. A model retries from the variant;
/// the box itself is not in the error, because the box is not data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParamError {
    /// `slow_lookback` was outside [`SLOW_MIN`]..=[`SLOW_MAX`].
    SlowLookback,
    /// `fast_lookback` was outside [`FAST_MIN`]..=[`FAST_MAX`].
    FastLookback,
    /// `vol_lookback` was outside [`VOL_MIN`]..=[`VOL_MAX`].
    VolLookback,
    /// The fast window was more than half the slow window.
    Horizon,
    /// `z_enter` was non-finite or outside [`Z_ENTER_MIN`]..=[`Z_ENTER_MAX`].
    Enter,
    /// `z_exit` was non-finite or outside [`Z_EXIT_MIN`]..=[`Z_EXIT_MAX`].
    Exit,
    /// `z_enter` did not clear `z_exit` by [`HYSTERESIS_GAP`].
    Hysteresis,
    /// `target_vol` was non-finite or outside [`TARGET_VOL_MIN`]..=[`TARGET_VOL_MAX`].
    TargetVol,
    /// `max_weight` was non-finite or outside [`MAX_WEIGHT_MIN`]..=[`MAX_WEIGHT_MAX`].
    MaxWeight,
    /// `gross_cap` was non-finite or outside [`GROSS_CAP_MIN`]..=[`GROSS_CAP_MAX`].
    GrossCap,
}

impl fmt::Display for ParamError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::SlowLookback => "slow lookback is outside the box",
            Self::FastLookback => "fast lookback is outside the box",
            Self::VolLookback => "volatility lookback is outside the box",
            Self::Horizon => "fast lookback must be at most half the slow lookback",
            Self::Enter => "entry t-stat is outside the box",
            Self::Exit => "exit t-stat is outside the box",
            Self::Hysteresis => "entry t-stat must clear the exit t-stat by the hysteresis gap",
            Self::TargetVol => "volatility target is outside the box",
            Self::MaxWeight => "per-name weight cap is outside the box",
            Self::GrossCap => "gross cap is outside the box",
        };
        formatter.write_str(text)
    }
}

impl Error for ParamError {}

/// Accept a proposal, or say which bound it missed.
///
/// # Errors
///
/// [`ParamError`] when any coefficient is outside the box. A non-finite float
/// misses the bound it belongs to.
pub fn admit(params: SignalParams) -> Result<Admitted, ParamError> {
    if !in_u32(params.slow_lookback, SLOW_MIN, SLOW_MAX) {
        return Err(ParamError::SlowLookback);
    }
    if !in_u32(params.fast_lookback, FAST_MIN, FAST_MAX) {
        return Err(ParamError::FastLookback);
    }
    if !in_u32(params.vol_lookback, VOL_MIN, VOL_MAX) {
        return Err(ParamError::VolLookback);
    }
    // Saturating, so a huge fast window cannot wrap around the comparison and
    // look shorter than the slow one.
    if params.fast_lookback.saturating_mul(2) > params.slow_lookback {
        return Err(ParamError::Horizon);
    }
    if !in_f64(params.z_enter, Z_ENTER_MIN, Z_ENTER_MAX) {
        return Err(ParamError::Enter);
    }
    if !in_f64(params.z_exit, Z_EXIT_MIN, Z_EXIT_MAX) {
        return Err(ParamError::Exit);
    }
    if params.z_enter < params.z_exit + HYSTERESIS_GAP {
        return Err(ParamError::Hysteresis);
    }
    if !in_f64(params.target_vol, TARGET_VOL_MIN, TARGET_VOL_MAX) {
        return Err(ParamError::TargetVol);
    }
    if !in_f64(params.max_weight, MAX_WEIGHT_MIN, MAX_WEIGHT_MAX) {
        return Err(ParamError::MaxWeight);
    }
    if !in_f64(params.gross_cap, GROSS_CAP_MIN, GROSS_CAP_MAX) {
        return Err(ParamError::GrossCap);
    }
    Ok(Admitted { params })
}

/// `min..=max`, inclusive.
const fn in_u32(value: u32, min: u32, max: u32) -> bool {
    value >= min && value <= max
}

/// `min..=max`, inclusive, and finite. A NaN misses every bound.
const fn in_f64(value: f64, min: f64, max: f64) -> bool {
    value.is_finite() && value >= min && value <= max
}
