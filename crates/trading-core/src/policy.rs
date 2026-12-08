use core::num::NonZeroU32;
use std::error::Error;
use std::fmt;

use crate::weights::TargetWeights;

/// Slots in the rolling turnover window, one trading year.
pub const TURNOVER_WINDOW: usize = 252;

/// A calendar date in the proleptic Gregorian calendar.
///
/// The loop carries dates as plain integers so the crate can read no clock;
/// the shell converts a TWS timestamp once and everything downstream compares
/// month ends on this.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CivilDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

impl CivilDate {
    /// The date `days` after 1970-01-01.
    ///
    /// Howard Hinnant's `civil_from_days`, which is exact for every day a
    /// trading calendar can name.
    #[must_use]
    pub fn from_epoch_days(days: i64) -> Self {
        let shifted = days + 719_468;
        let era = if shifted >= 0 {
            shifted
        } else {
            shifted - 146_096
        } / 146_097;
        let day_of_era = shifted - era * 146_097;
        let year_of_era =
            (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let year = year_of_era + era * 400;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let month_position = (5 * day_of_year + 2) / 153;
        let day = day_of_year - (153 * month_position + 2) / 5 + 1;
        let month = if month_position < 10 {
            month_position + 3
        } else {
            month_position - 9
        };
        Self {
            year: i32::try_from(year + i64::from(month <= 2)).unwrap_or(i32::MAX),
            month: u8::try_from(month).unwrap_or(1),
            day: u8::try_from(day).unwrap_or(1),
        }
    }

    /// The epoch day [`Self::from_epoch_days`] maps back to.
    #[must_use]
    pub fn epoch_days(self) -> i64 {
        let year = i64::from(self.year) - i64::from(self.month <= 2);
        let era = if year >= 0 { year } else { year - 399 } / 400;
        let year_of_era = year - era * 400;
        let month = i64::from(self.month);
        let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5
            + i64::from(self.day)
            - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        era * 146_097 + day_of_era - 719_468
    }

    /// Day of week, Monday `0` through Sunday `6`.
    #[must_use]
    pub fn weekday(self) -> u8 {
        // 1970-01-01 was a Thursday, which is 3 on a Monday-zero week.
        u8::try_from((self.epoch_days() + 3).rem_euclid(7)).unwrap_or(0)
    }

    /// `(year, month)`.
    #[must_use]
    pub const fn month(self) -> (i32, u8) {
        (self.year, self.month)
    }
}

/// One trading session the loop is deciding in.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Session {
    /// Position in the strategy's session series, zero based.
    pub index: u32,
    pub date: CivilDate,
}

/// When the calendar alone forces a rebalance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Schedule {
    /// Trade every session.
    EverySession,
    /// Trade every `n` sessions, counting from session zero. `NonZeroU32`
    /// keeps "every zero sessions" out of the type.
    EverySessions(NonZeroU32),
    /// Trade on the last session of a month.
    MonthEnd,
    /// Trade on the first session of a month.
    MonthStart,
}

/// How far the realized book may drift from target before trading.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DriftThreshold {
    /// `|realized - target|` in weight points.
    Absolute(f64),
    /// `|realized - target| / |target|`.
    Relative(f64),
}

/// What the drawdown breaker does to the target.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BreakerAction {
    Flatten,
    Halve,
}

/// The drawdown breaker: trip below a peak-to-nav loss, then sit out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BreakerConfig {
    /// Fractional drawdown that trips the breaker, e.g. `-0.20`.
    pub max_drawdown: f64,
    pub action: BreakerAction,
    /// Sessions to hold the breaker's target before re-entering.
    pub cooldown_sessions: u32,
}

/// The trading rules that decide whether a session trades and what it trades
/// toward.
#[derive(Clone, Debug, PartialEq)]
pub struct RebalancePolicy {
    pub schedule: Schedule,
    pub drift: Option<DriftThreshold>,
    /// Trade when the target moved more than this from the previous target.
    pub signal_change: Option<f64>,
    /// Smallest delta weight worth an order. `0.0` disables the floor.
    pub min_trade_weight: f64,
    /// Rolling one-year budget on traded weight, in NAV multiples.
    pub max_annual_turnover: Option<f64>,
    pub breaker: Option<BreakerConfig>,
}

/// Why [`RebalanceState::step`] returned the decision it did.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Reason {
    /// The first session of the series.
    Initial,
    /// The schedule's date arrived.
    Calendar,
    /// The target moved past the signal threshold.
    SignalChange,
    /// The realized book drifted past the band.
    Drift,
    /// The drawdown breaker tripped.
    Breaker,
    /// The cooldown ended and the book re-enters.
    PostCooldown,
    /// Nothing fired.
    NoTrigger,
    /// The breaker is still cooling down.
    Cooldown,
    /// Trading would exceed the rolling turnover budget.
    TurnoverBudget,
}

impl Reason {
    /// The word the snapshot and the packet write for this reason.
    ///
    /// Both files are read by the same person, so the spelling lives here,
    /// beside the enum, rather than being copied into each encoder.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Calendar => "calendar",
            Self::SignalChange => "signal-change",
            Self::Drift => "drift",
            Self::Breaker => "breaker",
            Self::PostCooldown => "post-cooldown",
            Self::NoTrigger => "no-trigger",
            Self::Cooldown => "cooldown",
            Self::TurnoverBudget => "turnover-budget",
        }
    }

    /// The reason [`Self::word`] spells, or `None` for a word it does not
    /// write. `none` is not a reason: a file with no reason writes that word
    /// without naming one.
    #[must_use]
    pub fn from_word(word: &str) -> Option<Self> {
        Some(match word {
            "initial" => Self::Initial,
            "calendar" => Self::Calendar,
            "signal-change" => Self::SignalChange,
            "drift" => Self::Drift,
            "breaker" => Self::Breaker,
            "post-cooldown" => Self::PostCooldown,
            "no-trigger" => Self::NoTrigger,
            "cooldown" => Self::Cooldown,
            "turnover-budget" => Self::TurnoverBudget,
            _ => return None,
        })
    }
}

/// One session's inputs to the gate.
#[derive(Clone, Copy, Debug)]
pub struct Tick<'a> {
    pub session: Session,
    /// The session that follows, when the shell knows it. A missing next
    /// session is what makes a month-end fire on the last bar of the series.
    pub next_session: Option<Session>,
    pub nav: f64,
    pub target: &'a TargetWeights,
    pub realized: &'a TargetWeights,
}

/// Whether the session trades, and the weights to trade toward.
#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub reason: Reason,
    /// The target, scaled by the breaker action when the breaker fired.
    pub weights: TargetWeights,
}

impl Decision {
    /// Whether this reason carries trades. `Cooldown`, `NoTrigger` and
    /// `TurnoverBudget` return the target for the record without trading it.
    #[must_use]
    pub const fn trade(&self) -> bool {
        matches!(
            self.reason,
            Reason::Initial
                | Reason::Calendar
                | Reason::SignalChange
                | Reason::Drift
                | Reason::Breaker
                | Reason::PostCooldown
        )
    }

    /// The order-size floor to size this decision with.
    ///
    /// The breaker and its re-entry bypass the floor, so a flatten is never
    /// suppressed for being too small to be worth the commission
    /// (`simulator.py:_min_trade_weight`).
    #[must_use]
    pub const fn min_trade_weight(&self, policy_min: f64) -> f64 {
        match self.reason {
            Reason::Breaker | Reason::PostCooldown => 0.0,
            Reason::Initial
            | Reason::Calendar
            | Reason::SignalChange
            | Reason::Drift
            | Reason::NoTrigger
            | Reason::Cooldown
            | Reason::TurnoverBudget => policy_min,
        }
    }
}

/// Where the drawdown breaker is in its cycle.
///
/// The reference defers each transition until the target it emitted is met, so
/// the cooldown clock starts when the book is flat, not when the breaker trips.
/// [`RebalanceState::record_submitted`] and [`RebalanceState::record_reconciled`]
/// are those two deferred transitions.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Breaker {
    /// Watching the drawdown; may trip.
    Armed,
    /// The flatten or halve orders are working, so the drawdown is not
    /// re-measured (`rebalance.py:1219-1221`).
    ExitPending,
    /// Sitting out. The counter decrements once per session.
    Cooldown {
        /// Sessions still to spend here, before the re-entry session.
        left: u32,
    },
    /// The re-entry orders are working, so ordinary rules stay parked
    /// (`rebalance.py:1223-1225`).
    ReentryPending,
}

/// The gate's memory as plain fields.
///
/// [`RebalanceState`] keeps the same data private, so a caller cannot lower
/// the peak and hide a drawdown. [`RebalanceState::export`] copies it out and
/// [`RebalanceState::restore`] copies it back. The rolling sum is not a field:
/// restore adds the ring up, so the memory cannot claim a budget the slots do
/// not hold.
#[derive(Clone, Debug, PartialEq)]
pub struct RebalanceMemory {
    /// Drawdown baseline. Zero before the first session.
    pub peak_nav: f64,
    /// Where the breaker sits.
    pub breaker: Breaker,
    /// Target the previous session saw, once a session has run.
    pub previous_target: Option<TargetWeights>,
    /// Previous session, once one has run.
    pub previous_session: Option<Session>,
    /// Next slot the ring will overwrite.
    pub turnover_next: usize,
    /// Traded fraction of NAV in slot order.
    pub turnover: [f64; TURNOVER_WINDOW],
}

/// Why [`RebalanceState::restore`] refused a [`RebalanceMemory`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemoryError {
    /// The peak was not a finite baseline, or it disagreed with whether a session exists.
    Peak,
    /// The breaker could not be where a session left it, or a cooldown had nothing left.
    Breaker,
    /// The session's month was outside 1..=12 or its day was outside 1..=31.
    Date,
    /// A turnover slot was not a finite nonnegative fraction, or the next index missed the ring.
    Turnover,
    /// A weight was not finite, was negative, or was above 10.
    Weight,
    /// A target was stored for a gate that has not had a session.
    Target,
}

impl fmt::Display for MemoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Peak => "peak is not a finite drawdown baseline",
            Self::Breaker => "breaker is not a state the gate could be in",
            Self::Date => "session date is not a month and a day",
            Self::Turnover => "turnover ring is not a window of finite fractions",
            Self::Weight => "stored weight is not a finite long weight",
            Self::Target => "a target was stored before any session",
        };
        formatter.write_str(text)
    }
}

impl Error for MemoryError {}

/// The state the gate carries between sessions.
///
/// The fields stay private. [`Self::export`] and [`Self::restore`] are the way
/// a snapshot crosses a process boundary. There is no setter for the peak.
#[derive(Clone, Debug, PartialEq)]
pub struct RebalanceState {
    /// Zero until a session has set it.
    peak_nav: f64,
    breaker: Breaker,
    previous_target: Option<TargetWeights>,
    previous_session: Option<Session>,
    turnover_ring: [f64; TURNOVER_WINDOW],
    turnover_next: usize,
    turnover_sum: f64,
}

impl Default for RebalanceState {
    fn default() -> Self {
        Self::new()
    }
}

impl RebalanceState {
    /// A state that has seen no session: no peak, no previous target.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            peak_nav: 0.0,
            breaker: Breaker::Armed,
            previous_target: None,
            previous_session: None,
            turnover_ring: [0.0; TURNOVER_WINDOW],
            turnover_next: 0,
            turnover_sum: 0.0,
        }
    }

    /// Where the breaker sits, for the caller's logging and for tests.
    #[must_use]
    pub const fn breaker(&self) -> Breaker {
        self.breaker
    }

    /// The drawdown baseline, for the checker's rule about when it may fall.
    ///
    /// The peak is otherwise private: no trading rule reads it, and a caller that
    /// could set it could mask a drawdown the breaker should see.
    #[must_use]
    pub const fn peak_nav(&self) -> f64 {
        self.peak_nav
    }

    /// Decide one session. First matching rule wins, in reference order
    /// (`rebalance.py:1219-1291`).
    pub fn step(&mut self, policy: &RebalancePolicy, tick: &Tick<'_>) -> Decision {
        let decision = self.evaluate(policy, tick);
        self.previous_target = Some(tick.target.clone());
        self.previous_session = Some(tick.session);
        decision
    }

    /// Start the deferred transition a [`Reason::Breaker`] or
    /// [`Reason::PostCooldown`] decision needs once its orders are away.
    ///
    /// Call with the reason of the decision that produced the ids.
    pub const fn record_submitted(&mut self, reason: Reason) {
        match reason {
            Reason::Breaker => self.breaker = Breaker::ExitPending,
            Reason::PostCooldown => self.breaker = Breaker::ReentryPending,
            Reason::Initial
            | Reason::Calendar
            | Reason::SignalChange
            | Reason::Drift
            | Reason::NoTrigger
            | Reason::Cooldown
            | Reason::TurnoverBudget => {}
        }
    }

    /// Finish the deferred transition once the book matches what the decision
    /// asked for.
    ///
    /// Call with the reason of the decision whose target was reached, including
    /// the case where it needed no orders. A `PostCooldown` that reached its
    /// target with no orders re-arms here; a `Breaker` that was already flat
    /// starts its cooldown here, on the same session.
    pub fn record_reconciled(&mut self, reason: Reason, cooldown_sessions: u32) {
        match reason {
            // The reference floors the hold at one session, so a zero
            // `cooldown_sessions` still parks the book for the re-entry session.
            Reason::Breaker => {
                self.breaker = Breaker::Cooldown {
                    left: cooldown_sessions.max(1),
                };
            }
            Reason::PostCooldown => self.breaker = Breaker::Armed,
            Reason::Initial
            | Reason::Calendar
            | Reason::SignalChange
            | Reason::Drift
            | Reason::NoTrigger
            | Reason::Cooldown
            | Reason::TurnoverBudget => {}
        }
    }

    fn evaluate(&mut self, policy: &RebalancePolicy, tick: &Tick<'_>) -> Decision {
        self.peak_nav = if self.peak_nav == 0.0 {
            tick.nav
        } else {
            self.peak_nav.max(tick.nav)
        };

        match self.breaker {
            Breaker::ExitPending | Breaker::ReentryPending => {
                return Decision {
                    reason: Reason::NoTrigger,
                    weights: tick.target.clone(),
                };
            }
            Breaker::Cooldown { left } => {
                let left = left.saturating_sub(1);
                if left > 0 {
                    self.breaker = Breaker::Cooldown { left };
                    return Decision {
                        reason: Reason::Cooldown,
                        weights: tick.target.clone(),
                    };
                }
                // Re-entry resets the drawdown baseline to the trough, which is
                // the only place the peak ever falls (`rebalance.py:1238`).
                self.breaker = Breaker::Armed;
                self.peak_nav = tick.nav;
                return Decision {
                    reason: Reason::PostCooldown,
                    weights: tick.target.clone(),
                };
            }
            Breaker::Armed => {
                if policy
                    .breaker
                    .is_some_and(|breaker| self.drawdown_breached(tick.nav, breaker.max_drawdown))
                {
                    let factor = match policy.breaker.map(|breaker| breaker.action) {
                        Some(BreakerAction::Halve) => 0.5,
                        Some(BreakerAction::Flatten) | None => 0.0,
                    };
                    return Decision {
                        reason: Reason::Breaker,
                        weights: tick.target.scaled(factor),
                    };
                }
            }
        }

        let reason = if tick.session.index == 0 {
            Reason::Initial
        } else if Self::calendar_due(policy.schedule, tick, self.previous_session) {
            Reason::Calendar
        } else if policy.signal_change.is_some_and(|threshold| {
            self.previous_target
                .as_ref()
                .is_some_and(|previous| tick.target.max_abs_difference(previous) > threshold)
        }) {
            Reason::SignalChange
        } else if policy
            .drift
            .is_some_and(|drift| Self::drift_breached(drift, tick.target, tick.realized))
        {
            Reason::Drift
        } else {
            Reason::NoTrigger
        };

        // The budget vetoes a trigger, it does not replace one. It sits here
        // rather than inside the cascade so a calendar or drift session still
        // reports itself when it is affordable, and bar zero is exempt because
        // there is no prior book to have spent anything against
        // (`rebalance.py:1278-1291`).
        if tick.session.index > 0
            && reason != Reason::NoTrigger
            && policy.max_annual_turnover.is_some_and(|budget| {
                self.turnover() + tick.target.turnover_to(tick.realized) > budget
            })
        {
            return Decision {
                reason: Reason::TurnoverBudget,
                weights: tick.target.clone(),
            };
        }

        Self::trade(reason, tick)
    }

    fn trade(reason: Reason, tick: &Tick<'_>) -> Decision {
        Decision {
            reason,
            weights: tick.target.clone(),
        }
    }

    fn drawdown_breached(&self, nav: f64, max_drawdown: f64) -> bool {
        // Every session sets a positive peak before this runs, so the ratio is
        // defined. A hand-built zero NAV yields NaN here, which compares false.
        nav / self.peak_nav - 1.0 < max_drawdown
    }

    fn calendar_due(schedule: Schedule, tick: &Tick<'_>, previous: Option<Session>) -> bool {
        match schedule {
            Schedule::EverySession => true,
            Schedule::EverySessions(n) => tick.session.index.is_multiple_of(n.get()),
            Schedule::MonthEnd => tick
                .next_session
                .is_none_or(|next| next.date.month() != tick.session.date.month()),
            Schedule::MonthStart => {
                tick.session.index == 0
                    || previous
                        .is_some_and(|previous| previous.date.month() != tick.session.date.month())
            }
        }
    }

    fn drift_breached(
        drift: DriftThreshold,
        target: &TargetWeights,
        realized: &TargetWeights,
    ) -> bool {
        let (threshold, relative) = match drift {
            DriftThreshold::Absolute(value) => (value, false),
            DriftThreshold::Relative(value) => (value, true),
        };
        target
            .union(realized)
            .map(|instrument| {
                let (held, wanted) = (realized.get(instrument), target.get(instrument));
                if !relative {
                    return (held - wanted).abs();
                }
                if wanted == 0.0 {
                    // No target to divide by, so the unwanted holding's own
                    // size is the drift.
                    return held.abs();
                }
                (held - wanted).abs() / wanted.abs()
            })
            .fold(0.0, f64::max)
            > threshold
    }

    /// Record a fill's traded notional as a fraction of NAV in the rolling
    /// window.
    ///
    /// This is the only writer to the window, so a session that traded nothing
    /// still rolls it by recording a zero.
    pub fn record_fill(&mut self, notional: f64, nav: f64) {
        if nav == 0.0 {
            return;
        }
        let traded = (notional / nav).abs();
        if !traded.is_finite() {
            return;
        }
        self.turnover_ring[self.turnover_next] = traded;
        self.turnover_next = (self.turnover_next + 1) % TURNOVER_WINDOW;
        // Recomputed rather than accumulated, so no rounding error survives
        // 252 add-then-subtract cycles.
        self.turnover_sum = self.turnover_ring.iter().sum();
    }

    /// Traded weight over the rolling window, in NAV multiples.
    #[must_use]
    pub const fn turnover(&self) -> f64 {
        self.turnover_sum
    }

    /// Copy the private fields out. The sum is not included.
    #[must_use]
    pub fn export(&self) -> RebalanceMemory {
        RebalanceMemory {
            peak_nav: self.peak_nav,
            breaker: self.breaker,
            previous_target: self.previous_target.clone(),
            previous_session: self.previous_session,
            turnover_next: self.turnover_next,
            turnover: self.turnover_ring,
        }
    }

    /// Copy [`RebalanceMemory`] back, adding the ring up into the sum.
    ///
    /// # Errors
    ///
    /// [`MemoryError`] when the peak, breaker, date, weights, or turnover ring
    /// could not have been produced by [`Self::step`] and [`Self::record_fill`].
    pub fn restore(memory: RebalanceMemory) -> Result<Self, MemoryError> {
        validate_memory(&memory)?;
        let turnover_sum = memory.turnover.iter().sum();
        Ok(Self {
            peak_nav: memory.peak_nav,
            breaker: memory.breaker,
            previous_target: memory.previous_target,
            previous_session: memory.previous_session,
            turnover_ring: memory.turnover,
            turnover_next: memory.turnover_next,
            turnover_sum,
        })
    }
}

/// Reject a memory the gate's own methods would not write.
fn validate_memory(memory: &RebalanceMemory) -> Result<(), MemoryError> {
    if memory.turnover_next >= TURNOVER_WINDOW
        || memory
            .turnover
            .iter()
            .any(|slot| !slot.is_finite() || *slot < 0.0)
    {
        return Err(MemoryError::Turnover);
    }
    if let Some(target) = &memory.previous_target
        && target
            .iter()
            .any(|(_, weight)| !weight.is_finite() || !(0.0..=10.0).contains(&weight))
    {
        return Err(MemoryError::Weight);
    }
    if let Breaker::Cooldown { left } = memory.breaker
        && left < 1
    {
        return Err(MemoryError::Breaker);
    }
    match memory.previous_session {
        None => {
            if memory.breaker != Breaker::Armed {
                return Err(MemoryError::Breaker);
            }
            if memory.previous_target.is_some() {
                return Err(MemoryError::Target);
            }
            if memory.peak_nav != 0.0 {
                return Err(MemoryError::Peak);
            }
        }
        Some(session) => {
            if !(1..=12).contains(&session.date.month) || !(1..=31).contains(&session.date.day) {
                return Err(MemoryError::Date);
            }
            if !memory.peak_nav.is_finite() || memory.peak_nav <= 0.0 {
                return Err(MemoryError::Peak);
            }
        }
    }
    Ok(())
}
