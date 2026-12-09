use crate::id::OrderId;
use crate::report::{Phase, Report, Shares};

/// Bound on the history [`Order::log`] records.
///
/// Six entries hold a partial-fill cancel from placement to the request:
/// placement, one entry per acceptance snapshot, one per fill, and the cancel
/// request. Every entry changes what the order holds; a redelivered snapshot is
/// an entry here too, and one this bound can refuse.
///
/// The transition that ends a cancel wait is not history. It may add the fill
/// its terminal status carries and the status itself past this bound, so nothing
/// a wait reads can take the ending's own slots. What a wait reads costs it
/// nothing either: a report that changes nothing is an observation, and an
/// observation is never an entry.
///
/// The log still stops at `MAX_LOG + 2`. Every exempt ending is preceded by the
/// [`Applied::CancelRequested`] entry that opened its wait, and that entry is
/// charged, so the log is at most `MAX_LOG` when an ending begins and reaches at
/// most `MAX_LOG + 2` when it commits. A deviant reducer that revives a finished
/// order does start a second ending, since a revival is a recording transition;
/// it pays for another wait entry first, which is what keeps the second ending
/// inside the same bound.
///
/// What six does not hold: every fill is its own entry, so a history with two
/// acceptance snapshots and three distinct fills, and a hold cycle, a hold and
/// its release plus a fill and the request, are both seven.
/// [`Order::request_cancel`] then answers [`ApplyError::LogFull`] with the phase
/// left live and nothing written, so such an order can only be ended by the
/// broker: the caller has to read the open orders and drop the tag once the
/// broker no longer reports it, which is what `Client::cancel`'s doc already
/// tells it to do.
///
/// A wait that refuses a fill also refuses its ending, until the ending carries
/// that fill; the rule and its bound are on [`Order`]'s `refused_fill`.
///
/// A report that would overflow the history is refused with
/// [`ApplyError::LogFull`], not applied with its entry dropped. Every invariant
/// in [`crate::checker`] reads the log as the order's whole history, so a log
/// that quietly stopped recording would let a rule agree with a state it could
/// no longer explain. Refusing also bounds the model, since a reconnect loop
/// otherwise grows the log forever.
pub const MAX_LOG: usize = 6;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum LivePhase {
    ApiPending,
    PreSubmitted,
    Submitted,
    /// Accepted, but parked by a system or exchange condition.
    Inactive,
}

impl LivePhase {
    #[must_use]
    pub const fn from_phase(phase: Phase) -> Option<Self> {
        match phase {
            Phase::ApiPending => Some(Self::ApiPending),
            Phase::PreSubmitted => Some(Self::PreSubmitted),
            Phase::Submitted => Some(Self::Submitted),
            Phase::Inactive => Some(Self::Inactive),
            Phase::Unknown
            | Phase::PendingSubmit
            | Phase::PendingCancel
            | Phase::Cancelled
            | Phase::ApiCancelled
            | Phase::Filled => None,
        }
    }

    #[must_use]
    pub const fn as_phase(self) -> Phase {
        match self {
            Self::ApiPending => Phase::ApiPending,
            Self::PreSubmitted => Phase::PreSubmitted,
            Self::Submitted => Phase::Submitted,
            Self::Inactive => Phase::Inactive,
        }
    }

    /// Position in the acceptance order, or `None` for [`Self::Inactive`],
    /// which sits outside it because an order leaves a hold into whichever
    /// phase it held before.
    #[must_use]
    pub const fn rank(self) -> Option<u8> {
        match self {
            Self::ApiPending => Some(0),
            Self::PreSubmitted => Some(1),
            Self::Submitted => Some(2),
            Self::Inactive => None,
        }
    }

    /// Whether a report naming `next` may move an order out of `self`.
    ///
    /// The client re-receives every open order's snapshot after a reconnect,
    /// and those snapshots can arrive behind a newer one. A report naming a
    /// phase the order already left is stale, and following it would invent a
    /// regression the broker never reported. A hold and its release are the
    /// exception, since they move in both directions by design.
    #[must_use]
    pub const fn advances_to(self, next: Self) -> bool {
        match (self.rank(), next.rank()) {
            (Some(current), Some(reported)) => reported >= current,
            _ => true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Outcome {
    Filled,
    Cancelled,
    Rejected,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TrackedPhase {
    /// Written by the client and transmitted, not yet acknowledged by TWS.
    PendingSubmit,
    Live(LivePhase),
    /// The client asked to cancel and waits for an answer. TWS never reports
    /// this phase, so only [`Order::request_cancel`] can enter it.
    PendingCancel,
    Done(Outcome),
}

impl TrackedPhase {
    #[must_use]
    pub const fn is_done(self) -> bool {
        matches!(self, Self::Done(_))
    }

    /// The wire phase a reconnect replays for this state.
    ///
    /// A rejection has no status of its own. It arrives as an error, and IB
    /// answers a reconnect with nothing rather than with a `Cancelled`.
    #[must_use]
    pub const fn as_phase(self) -> Option<Phase> {
        match self {
            Self::PendingSubmit => Some(Phase::PendingSubmit),
            Self::Live(live) => Some(live.as_phase()),
            Self::PendingCancel => Some(Phase::PendingCancel),
            Self::Done(Outcome::Filled) => Some(Phase::Filled),
            Self::Done(Outcome::Cancelled) => Some(Phase::Cancelled),
            Self::Done(Outcome::Rejected) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Snapshot {
    pub phase: TrackedPhase,
    pub filled: Shares,
}

impl Snapshot {
    const fn new(phase: TrackedPhase, filled: Shares) -> Self {
        Self { phase, filled }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum IgnoredReport {
    LateAfterDone,
    /// `PendingSubmit` or `PendingCancel`, which the client sets and TWS never
    /// sends.
    ClientSetPhase(Phase),
    UnknownPhase,
    UnhandledError {
        code: i32,
    },
}

/// What a report or command did to an order.
///
/// Every variant but [`Self::Ignored`] is a log entry; an ignored report is the
/// observation the reducer produced instead of one.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Applied {
    Placed,
    CancelRequested,
    PhaseReport(Phase),
    /// The cumulative fill exactly as the report stated it, never a delta.
    Filled(Shares),
    Rejected {
        code: i32,
    },
    CancelledByBroker {
        code: Option<i32>,
    },
    /// A report that changed nothing, and the state that found it.
    Duplicate {
        at: Snapshot,
    },
    Ignored(IgnoredReport),
}

impl Applied {
    /// Whether the broker ended the order, as opposed to the order ending
    /// because its last share filled.
    ///
    /// The two readings matter to the checker's rules, which keep the quantity
    /// and the closing status apart so one broken reducer fails one rule.
    #[must_use]
    pub const fn broker_ended(&self) -> bool {
        match self {
            Self::PhaseReport(phase) => phase.is_terminal(),
            Self::Rejected { .. } | Self::CancelledByBroker { .. } => true,
            Self::Placed
            | Self::CancelRequested
            | Self::Filled(_)
            | Self::Duplicate { .. }
            | Self::Ignored(_) => false,
        }
    }
}

/// Why the tracker refused a report or a command.
///
/// Every variant leaves the order's phase, fill, and log as they were, so a
/// caller that retries reads the same order. [`Self::LogFull`] during a cancel
/// wait also records the refused fill, so that wait's own ending is refused too.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApplyError {
    UnknownOrder(Option<OrderId>),
    AlreadyDone,
    InconsistentFill {
        reported: Shares,
        total: Shares,
    },
    /// The log cannot record the report, so the order does not either.
    LogFull,
    DuplicateOrder(OrderId),
}

impl core::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::UnknownOrder(Some(id)) => write!(f, "order {} was never placed", id.get()),
            Self::UnknownOrder(None) => f.write_str("report names no order"),
            Self::AlreadyDone => f.write_str("order already finished"),
            Self::InconsistentFill { reported, total } => write!(
                f,
                "reported fill {} does not complete an order of {}",
                reported.get(),
                total.get()
            ),
            Self::LogFull => f.write_str("order has no room for another log entry"),
            Self::DuplicateOrder(id) => write!(f, "order {} is already placed", id.get()),
        }
    }
}

impl core::error::Error for ApplyError {}

/// Which reducer the tracker runs.
///
/// The lifecycle is the product, so its known deviations live beside it as one
/// changed expression each, rather than as a second reducer inside the model.
/// [`crate::checker`] runs one variant per model and asserts that the property
/// named for it catches it. Production callers only ever get
/// [`Strategy::Correct`], the default.
///
/// The variants after the spec's mutant table are not in it. They exist so that
/// `duplicate_report_changes_nothing`, `cancel_after_done_is_refused`,
/// `no_fill_after_done` and `phase_never_regresses` each have a reducer that can
/// fail them: an invariant no mutation can break proves nothing.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum Strategy {
    #[default]
    Correct,
    /// Adds the reported cumulative fill instead of taking the maximum.
    DoubleCountsRedeliveredFill,
    /// Lets a `PreSubmitted` or `Submitted` report move a finished order.
    RevivesAfterDone,
    /// Lets a later cancellation replace the recorded outcome.
    AcceptsSecondOutcome,
    /// Adds one share to a report that should have added nothing.
    OverfillsOnDuplicate,
    /// Rolls the phase back to a snapshot the order already passed.
    RephasesOnDuplicate,
    CancelsAfterDone,
    FillsAfterDone,
    /// Follows a snapshot that names a phase the order already passed.
    FollowsStalePhase,
    /// Relabels a finished order with a live phase, keeping the closing entry.
    RelabelsAfterDone,
}

impl Strategy {
    const fn counts_deltas(self) -> bool {
        matches!(self, Self::DoubleCountsRedeliveredFill)
    }

    /// A finished order may be moved back to a live phase.
    const fn revives(self) -> bool {
        matches!(self, Self::RevivesAfterDone)
    }

    /// A finished order may be relabelled with a live phase, entry and all.
    const fn relabels_after_done(self) -> bool {
        matches!(self, Self::RelabelsAfterDone)
    }

    const fn overwrites_outcome(self) -> bool {
        matches!(self, Self::AcceptsSecondOutcome)
    }

    const fn overfills(self) -> bool {
        matches!(self, Self::OverfillsOnDuplicate)
    }

    const fn rephases(self) -> bool {
        matches!(self, Self::RephasesOnDuplicate)
    }

    const fn cancels_after_done(self) -> bool {
        matches!(self, Self::CancelsAfterDone)
    }

    const fn fills_after_done(self) -> bool {
        matches!(self, Self::FillsAfterDone)
    }

    const fn follows_stale(self) -> bool {
        matches!(self, Self::FollowsStalePhase)
    }
}

struct Step {
    applied: Applied,
    at: Snapshot,
}

struct Transition {
    steps: Vec<Step>,
    phase: TrackedPhase,
    filled: Shares,
}

/// What the reducer decided about one report or command: the entries to record,
/// or the observation to hand back.
enum Planned {
    /// Entries the order records, one history snapshot each.
    Record(Transition),
    /// The report changed nothing the order holds, so it is handed back to the
    /// caller and recorded nowhere.
    Observe(Applied),
}

impl Planned {
    fn one(phase: TrackedPhase, filled: Shares, applied: Applied) -> Self {
        let at = Snapshot::new(phase, filled);
        Self::Record(Transition {
            steps: vec![Step { applied, at }],
            phase,
            filled,
        })
    }
}

/// What the client believes about one order, and why.
///
/// `history` holds one snapshot per log entry, the state the order held just
/// after that entry. The rules in [`crate::checker`] read it as the order's past;
/// rebuilding that past from the log alone would need a second copy of the
/// reducer's reasoning, and a copy that disagreed with the reducer would make a
/// rule fail for the wrong reason.
///
/// `strategy` is the one field the lifecycle rules do not read: it selects a
/// known deviation so the model checker can prove the invariants catch it.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Order {
    phase: TrackedPhase,
    filled: Shares,
    total: Shares,
    log: Vec<Applied>,
    history: Vec<Snapshot>,
    /// The largest fill a report carried when the order refused it during a
    /// cancel wait, clamped to the order size.
    ///
    /// The log cannot hold that fill, so a closing transition whose fill is
    /// below it is refused while this stands: the order stays `PendingCancel`,
    /// a retry meets the same refusal, and it never ends below the quantity the
    /// broker sent. An ending that carries at least this much reconciles the log
    /// and closes it. Clamping matters because the quantity is unvalidated on
    /// this path; an order must not be wedged open by a status past its size.
    refused_fill: Shares,
    strategy: Strategy,
}

impl Order {
    #[must_use]
    pub fn place(total: Shares) -> Self {
        let at = Snapshot::new(TrackedPhase::PendingSubmit, Shares::ZERO);
        Self {
            phase: TrackedPhase::PendingSubmit,
            filled: Shares::ZERO,
            total,
            log: vec![Applied::Placed],
            history: vec![at],
            refused_fill: Shares::ZERO,
            strategy: Strategy::Correct,
        }
    }

    #[must_use]
    pub const fn with_strategy(mut self, strategy: Strategy) -> Self {
        self.strategy = strategy;
        self
    }

    #[must_use]
    pub const fn phase(&self) -> TrackedPhase {
        self.phase
    }

    #[must_use]
    pub const fn filled(&self) -> Shares {
        self.filled
    }

    #[must_use]
    pub const fn total(&self) -> Shares {
        self.total
    }

    #[must_use]
    pub fn log(&self) -> &[Applied] {
        &self.log
    }

    /// The state the order held just before log entry `index`.
    ///
    /// Entry zero is preceded by the placed state, which is what makes the
    /// duplicate rule able to compare the first entry against something.
    #[must_use]
    pub fn state_before(&self, index: usize) -> Snapshot {
        index
            .checked_sub(1)
            .and_then(|previous| self.history.get(previous).copied())
            .unwrap_or_else(|| Snapshot::new(TrackedPhase::PendingSubmit, Shares::ZERO))
    }

    /// Every state the order passed through, oldest first.
    ///
    /// A rule about "what happened before" reads this instead of the current
    /// state, which is the whole reason the history is part of the order.
    #[must_use]
    pub fn history(&self) -> &[Snapshot] {
        &self.history
    }

    /// The status a reconnect replays for this order, or `None` when it
    /// finished on an error and has no status to replay.
    #[must_use]
    pub fn snapshot(&self) -> Option<(Phase, Shares, Shares)> {
        let phase = self.phase.as_phase()?;
        Some((phase, self.filled, self.total.saturating_sub(self.filled)))
    }

    /// # Errors
    ///
    /// [`ApplyError::AlreadyDone`] once the order finished, and
    /// [`ApplyError::LogFull`] when the log is full. Both leave it untouched.
    pub fn request_cancel(&mut self) -> Result<Applied, ApplyError> {
        if self.phase == TrackedPhase::PendingCancel {
            return self.commit(Planned::one(
                self.phase,
                self.filled,
                Applied::Duplicate {
                    at: Snapshot::new(self.phase, self.filled),
                },
            ));
        }
        // The deviation records the request against the phase the order already
        // holds, so the entry is the only thing that contradicts the rule rather
        // than the rule plus a revived phase.
        let phase = if self.phase.is_done() {
            if !self.strategy.cancels_after_done() {
                return Err(ApplyError::AlreadyDone);
            }
            self.phase
        } else {
            TrackedPhase::PendingCancel
        };
        self.commit(Planned::one(phase, self.filled, Applied::CancelRequested))
    }

    /// The observation this report produced, or the entry it recorded.
    ///
    /// # Errors
    ///
    /// [`ApplyError::InconsistentFill`] for a `Filled` report whose quantity
    /// falls short of the order size, and [`ApplyError::LogFull`] when the log is
    /// full or, during a cancel wait, when an earlier report was refused. Every
    /// refusal leaves the order's phase, fill, and log as they were.
    pub fn apply(&mut self, report: &Report) -> Result<Applied, ApplyError> {
        let planned = self.plan(report)?;
        self.commit(planned)
    }

    fn plan(&self, report: &Report) -> Result<Planned, ApplyError> {
        match report {
            Report::Status { phase, filled, .. } => self.plan_status(*phase, *filled),
            // The single-outcome rule covers errors too. A 202 that arrives behind
            // the fill it cancelled describes an order that already closed, and
            // recording it would hand the order a second outcome.
            Report::Error { .. } if self.phase.is_done() => {
                Ok(Self::ignored(IgnoredReport::LateAfterDone))
            }
            Report::Error { code, .. } => Ok(self.plan_error(*code)),
        }
    }

    fn plan_status(&self, reported: Phase, filled: Shares) -> Result<Planned, ApplyError> {
        if self.phase.is_done() {
            return Ok(self
                .revive(reported, filled)
                .unwrap_or_else(|| Self::ignored(IgnoredReport::LateAfterDone)));
        }
        if reported.is_client_set() {
            return Ok(Self::ignored(IgnoredReport::ClientSetPhase(reported)));
        }
        match reported {
            Phase::Filled => self.plan_filled(filled),
            Phase::Cancelled | Phase::ApiCancelled => Ok(self.plan_cancelled(reported, filled)),
            Phase::ApiPending | Phase::PreSubmitted | Phase::Submitted | Phase::Inactive => {
                Ok(self.plan_live(reported, filled))
            }
            Phase::Unknown => Ok(Self::ignored(IgnoredReport::UnknownPhase)),
            Phase::PendingSubmit | Phase::PendingCancel => {
                Ok(Self::ignored(IgnoredReport::ClientSetPhase(reported)))
            }
        }
    }

    /// The ways a finished order can still move, each under the strategy that
    /// exists to prove an invariant notices.
    ///
    /// The revival and the outcome overwrite both leave the fill alone, so neither
    /// can also be read as a fill the log fails to explain.
    fn revive(&self, reported: Phase, filled: Shares) -> Option<Planned> {
        // This deviation leaves the closing entry in place and records a live
        // phase after it, so the history re-opens an order the log says closed.
        // It is the only mutant that reaches that arm of `single_outcome`.
        if self.strategy.relabels_after_done()
            && let Some(live) = LivePhase::from_phase(reported)
        {
            return Some(Planned::one(
                TrackedPhase::Live(live),
                self.filled,
                Applied::PhaseReport(reported),
            ));
        }
        if self.strategy.revives()
            && matches!(reported, Phase::PreSubmitted | Phase::Submitted)
            && let Some(live) = LivePhase::from_phase(reported)
        {
            return Some(Planned::one(
                TrackedPhase::Live(live),
                self.filled,
                Applied::PhaseReport(reported),
            ));
        }
        if self.strategy.overwrites_outcome()
            && matches!(reported, Phase::Cancelled | Phase::ApiCancelled)
        {
            return Some(Planned::one(
                TrackedPhase::Done(Outcome::Cancelled),
                self.filled,
                Applied::PhaseReport(reported),
            ));
        }
        // The deviation records whatever a finished order's report carries and
        // leaves the phase alone, so the entry is the only trace it leaves. It
        // records even when the quantity does not advance, which is why it reads
        // a settled amount rather than comparing: a comparison here would have a
        // branch no input can separate from the other.
        if self.strategy.fills_after_done() {
            let settled = self.filled.max(filled);
            return Some(Planned::one(self.phase, settled, Applied::Filled(settled)));
        }
        None
    }

    fn plan_filled(&self, filled: Shares) -> Result<Planned, ApplyError> {
        if filled != self.total {
            return Err(ApplyError::InconsistentFill {
                reported: filled,
                total: self.total,
            });
        }
        // The fill never moves backwards. A deviation can carry it past the size
        // before this report arrives, and overwriting it with the size would
        // record a decrease the log cannot explain.
        let settled = self.filled.max(filled);
        Ok(Planned::one(
            TrackedPhase::Done(Outcome::Filled),
            settled,
            Applied::Filled(settled),
        ))
    }

    fn plan_cancelled(&self, reported: Phase, filled: Shares) -> Planned {
        // A cancellation carrying the whole quantity means the fill won the race
        // against the client's cancel. The phase label is then stale against the
        // quantity in the same message, and the quantity decides.
        if filled == self.total {
            return Planned::one(
                TrackedPhase::Done(Outcome::Filled),
                filled,
                Applied::Filled(filled),
            );
        }
        let mut steps = Vec::new();
        if filled > self.filled {
            steps.push(Step {
                applied: Applied::Filled(filled),
                at: Snapshot::new(self.phase, filled),
            });
        }
        let phase = TrackedPhase::Done(Outcome::Cancelled);
        let settled = self.filled.max(filled);
        // A cancellation the client asked for is the expected reply to its own
        // cancel. One that arrives with no cancel outstanding came from IB or
        // the destination, and an operator has to tell the two apart.
        //
        // The terminal step's snapshot carries the same quantity as the fill step
        // above on purpose: `reported_filled_is_monotonic` reads the entries and
        // the per-entry history separately, so the ending has to state the fill in
        // both places rather than leave one of them to infer it.
        steps.push(Step {
            applied: if self.phase == TrackedPhase::PendingCancel {
                Applied::PhaseReport(reported)
            } else {
                Applied::CancelledByBroker { code: None }
            },
            at: Snapshot::new(phase, settled),
        });
        Planned::Record(Transition {
            steps,
            phase,
            filled: settled,
        })
    }

    fn plan_live(&self, reported: Phase, filled: Shares) -> Planned {
        let advance = self.advance_fill(filled);
        if advance == Some(self.total) {
            return Planned::one(
                TrackedPhase::Done(Outcome::Filled),
                self.total,
                Applied::Filled(filled),
            );
        }
        let progressed = advance.unwrap_or(self.filled);
        let next = self.advance_phase(reported);
        let mut steps = Vec::new();
        if advance.is_some() {
            steps.push(Step {
                applied: Applied::Filled(filled),
                at: Snapshot::new(self.phase, progressed),
            });
        }
        if let Some(live) = next {
            steps.push(Step {
                applied: Applied::PhaseReport(live.as_phase()),
                at: Snapshot::new(TrackedPhase::Live(live), progressed),
            });
            return Planned::Record(Transition {
                steps,
                phase: TrackedPhase::Live(live),
                filled: progressed,
            });
        }
        if !steps.is_empty() {
            return Planned::Record(Transition {
                steps,
                phase: self.phase,
                filled: progressed,
            });
        }
        self.duplicate(reported)
    }

    fn duplicate(&self, reported: Phase) -> Planned {
        if self.strategy.overfills() {
            // The deviation counts the repeated snapshot as a new fill. It adds
            // one share and leaves the phase alone, so the order stays live with
            // a quantity past its size instead of the addition also closing it.
            let next = self
                .filled
                .checked_add(Shares::new(1))
                .unwrap_or(self.filled);
            return Planned::one(self.phase, next, Applied::Filled(next));
        }
        if self.phase == TrackedPhase::PendingCancel {
            // A snapshot the broker replays while the cancel is outstanding
            // reads, and changes, nothing. Recording it would let the wait spend
            // the entry its own ending, or the fill it reports, needs.
            return Planned::Observe(Applied::Duplicate {
                at: Snapshot::new(self.phase, self.filled),
            });
        }
        let phase = if self.strategy.rephases() {
            rollback(self.phase, reported).map_or(self.phase, TrackedPhase::Live)
        } else {
            self.phase
        };
        let at = Snapshot::new(phase, self.filled);
        Planned::one(phase, self.filled, Applied::Duplicate { at })
    }

    /// The cumulative fill after this report, or `None` when it adds nothing.
    ///
    /// Fills arrive as cumulative snapshots, so a redelivered or out-of-order
    /// snapshot must not move the number. Adding the reported value instead of
    /// taking the maximum counts the same shares once per delivery, which is
    /// what [`Strategy::DoubleCountsRedeliveredFill`] does.
    fn advance_fill(&self, reported: Shares) -> Option<Shares> {
        let next = if self.strategy.counts_deltas() {
            self.filled.checked_add(reported).unwrap_or(self.filled)
        } else {
            self.filled.max(reported)
        };
        if next > self.filled { Some(next) } else { None }
    }

    /// The live phase a report moves to, when the rules allow a move.
    ///
    /// A live report never leaves `PendingCancel`: the client's cancel is still
    /// outstanding, and IBKR ends that wait with a terminal status or an error,
    /// never with a status that means the cancel was forgotten. The fill such a
    /// report carries is still recorded.
    ///
    /// A report naming the phase the order already holds is not a move, so it
    /// contributes no entry. Otherwise a repeated snapshot would log a phase
    /// change it did not make.
    ///
    /// A report naming a phase the order already passed is not a move either,
    /// since [`LivePhase::advances_to`] refuses it. The reducer only reaches
    /// that refusal because a reconnect replays snapshots whose order the client
    /// cannot rely on, and following one would show a regression no broker
    /// reported.
    fn advance_phase(&self, reported: Phase) -> Option<LivePhase> {
        let next = LivePhase::from_phase(reported)?;
        match self.phase {
            TrackedPhase::PendingSubmit => Some(next),
            TrackedPhase::Live(current)
                if current != next
                    && (self.strategy.follows_stale() || current.advances_to(next)) =>
            {
                Some(next)
            }
            TrackedPhase::Live(_) | TrackedPhase::PendingCancel | TrackedPhase::Done(_) => None,
        }
    }

    fn plan_error(&self, code: i32) -> Planned {
        match code {
            // 201 means the order was rejected before it became active.
            201 if self.phase == TrackedPhase::PendingSubmit => Planned::one(
                TrackedPhase::Done(Outcome::Rejected),
                self.filled,
                Applied::Rejected { code },
            ),
            // 202 means IB cancelled an order that was already active.
            202 => Planned::one(
                TrackedPhase::Done(Outcome::Cancelled),
                self.filled,
                Applied::CancelledByBroker { code: Some(code) },
            ),
            _ => Self::ignored(IgnoredReport::UnhandledError { code }),
        }
    }

    const fn ignored(reason: IgnoredReport) -> Planned {
        Planned::Observe(Applied::Ignored(reason))
    }

    fn commit(&mut self, planned: Planned) -> Result<Applied, ApplyError> {
        let transition = match planned {
            Planned::Observe(applied) => return Ok(applied),
            Planned::Record(transition) => transition,
        };
        // The transition that ends a wait is safe to exempt because the wait it
        // closes was already charged for its `CancelRequested` entry; `MAX_LOG`
        // carries the rest of why the log still stops at `MAX_LOG + 2`.
        let closes = self.phase == TrackedPhase::PendingCancel && transition.phase.is_done();
        if closes && transition.filled < self.refused_fill {
            return Err(ApplyError::LogFull);
        }
        let Some(applied) = transition.steps.last().map(|step| step.applied) else {
            return Err(ApplyError::LogFull);
        };
        if !closes && self.log.len() + transition.steps.len() > MAX_LOG {
            // Only a refused report that carries a fill past the recorded one
            // leaves the ending something to answer for. A refused repeat of the
            // cancel request moves no quantity, so the ending still records
            // whatever fill the broker sends.
            //
            // The marker takes `transition.filled`, the quantity the order would
            // hold, not the step's raw report: a deviant reducer's `Filled` step
            // can carry the report's own number while the order accumulates
            // something else, and the ending has to reconcile what the order
            // would hold.
            if self.phase == TrackedPhase::PendingCancel && transition.filled > self.filled {
                self.refused_fill = self.refused_fill.max(transition.filled.min(self.total));
            }
            return Err(ApplyError::LogFull);
        }
        self.phase = transition.phase;
        self.filled = transition.filled;
        if closes {
            // The ending answered the marker, so clear it rather than leave a
            // finished order depending on a value nothing can read.
            self.refused_fill = Shares::ZERO;
        }
        for step in transition.steps {
            self.log.push(step.applied);
            self.history.push(step.at);
        }
        Ok(applied)
    }
}

/// One id's worth of order book.
///
/// A reused id is a protocol error the client must refuse before it reaches the
/// broker, so the slot is explicit rather than an `Option` a caller could forget
/// to check.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum OrderSlot {
    Free,
    Placed(Order),
}

impl OrderSlot {
    #[must_use]
    pub const fn order(&self) -> Option<&Order> {
        match self {
            Self::Free => None,
            Self::Placed(order) => Some(order),
        }
    }

    const fn order_mut(&mut self) -> Option<&mut Order> {
        match self {
            Self::Free => None,
            Self::Placed(order) => Some(order),
        }
    }
}

/// An empty book for `capacity` ids starting at id zero.
#[must_use]
pub fn slots(capacity: usize) -> Vec<OrderSlot> {
    vec![OrderSlot::Free; capacity]
}

/// # Errors
///
/// [`ApplyError::UnknownOrder`] when the id names no slot this client was
/// given, and [`ApplyError::DuplicateOrder`] when the slot already holds an
/// order.
pub fn place_order(
    orders: &mut [OrderSlot],
    id: OrderId,
    total: Shares,
    strategy: Strategy,
) -> Result<&Order, ApplyError> {
    let slot = slot_mut(orders, id).ok_or(ApplyError::UnknownOrder(Some(id)))?;
    match slot {
        OrderSlot::Free => {
            *slot = OrderSlot::Placed(Order::place(total).with_strategy(strategy));
            match slot {
                OrderSlot::Placed(order) => Ok(&*order),
                OrderSlot::Free => Err(ApplyError::DuplicateOrder(id)),
            }
        }
        OrderSlot::Placed(_) => Err(ApplyError::DuplicateOrder(id)),
    }
}

/// # Errors
///
/// [`ApplyError::UnknownOrder`] when the id names no placed order, plus what
/// [`Order::request_cancel`] returns.
pub fn request_cancel(orders: &mut [OrderSlot], id: OrderId) -> Result<Applied, ApplyError> {
    let slot = slot_mut(orders, id).ok_or(ApplyError::UnknownOrder(Some(id)))?;
    slot.order_mut()
        .ok_or(ApplyError::UnknownOrder(Some(id)))?
        .request_cancel()
}

/// # Errors
///
/// [`ApplyError::UnknownOrder`] when the report names no placed order, plus what
/// [`Order::apply`] returns.
pub fn deliver(orders: &mut [OrderSlot], report: &Report) -> Result<Applied, ApplyError> {
    let id = report.order_id().ok_or(ApplyError::UnknownOrder(None))?;
    let slot = slot_mut(orders, id).ok_or(ApplyError::UnknownOrder(Some(id)))?;
    slot.order_mut()
        .ok_or(ApplyError::UnknownOrder(Some(id)))?
        .apply(report)
}

/// The live phase a duplicate rolls an order back to, or `None` when `reported`
/// names no live phase, names one that is not behind `current`, or arrives
/// while the order is not [`TrackedPhase::Live`].
///
/// It answers the same question [`Order::advance_phase`] does, backwards.
fn rollback(current: TrackedPhase, reported: Phase) -> Option<LivePhase> {
    let next = LivePhase::from_phase(reported)?;
    match current {
        TrackedPhase::Live(current) if !current.advances_to(next) => Some(next),
        TrackedPhase::PendingSubmit
        | TrackedPhase::Live(_)
        | TrackedPhase::PendingCancel
        | TrackedPhase::Done(_) => None,
    }
}

fn slot_mut(orders: &mut [OrderSlot], id: OrderId) -> Option<&mut OrderSlot> {
    usize::try_from(id.get())
        .ok()
        .and_then(|index| orders.get_mut(index))
}

#[cfg(test)]
// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#[allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::{
        Applied, ApplyError, IgnoredReport, MAX_LOG, Order, Phase, Planned, Report, Shares,
        Snapshot, TrackedPhase, rollback,
    };

    const TOTAL: Shares = Shares::new(10);

    fn unhandled(code: i32) -> Report {
        Report::Error {
            order_id: Some(crate::id::OrderId::new(1)),
            code,
            message: String::new(),
        }
    }

    fn status(phase: Phase, filled: Shares) -> Report {
        Report::Status {
            order_id: crate::id::OrderId::new(1),
            phase,
            filled,
            remaining: TOTAL.saturating_sub(filled),
        }
    }

    /// Fills the log with entries a duplicate keeps producing, since a
    /// client-set status is an observation and records nothing.
    ///
    /// The count is fixed rather than a loop on the length, so a reducer that
    /// stops recording fails the assertion instead of spinning.
    fn fill_log(order: &mut Order) {
        order
            .apply(&status(Phase::Submitted, Shares::ZERO))
            .expect("a phase move records");
        for _ in 0..MAX_LOG - 2 {
            order
                .apply(&status(Phase::Submitted, Shares::ZERO))
                .expect("a duplicate records");
        }
        assert_eq!(order.log().len(), MAX_LOG, "the fixture fills the log");
    }

    /// A live order whose log is full and which is waiting on a cancel, with
    /// the given fill already recorded.
    ///
    /// `Placed`, both acceptance snapshots, one fill, a second fill, and the
    /// cancel request are exactly `MAX_LOG`.
    fn full_waiting() -> Order {
        let mut order = Order::place(TOTAL);
        order
            .apply(&status(Phase::PreSubmitted, Shares::ZERO))
            .expect("an acceptance");
        order
            .apply(&status(Phase::Submitted, Shares::ZERO))
            .expect("a transmission");
        order
            .apply(&status(Phase::Submitted, Shares::new(1)))
            .expect("a fill");
        order
            .apply(&status(Phase::Submitted, Shares::new(2)))
            .expect("a second fill");
        order.request_cancel().expect("cancel is legal while live");
        assert_eq!(order.log().len(), MAX_LOG, "the fixture fills the log");
        assert_eq!(order.phase(), TrackedPhase::PendingCancel);
        assert_eq!(order.filled, Shares::new(2));
        order
    }

    #[test]
    fn a_refused_fill_below_the_recorded_one_leaves_the_marker_alone() {
        // A fill at or below the recorded one is a duplicate, which the wait
        // answers as an observation and never reaches the bound with, so the
        // marker can only move on a fill the log would have had to record. This
        // is the state the guard exists for: a fill past the recorded one that
        // the full log refuses.
        let mut order = full_waiting();
        assert_eq!(order.refused_fill, Shares::ZERO);

        assert_eq!(
            order.apply(&status(Phase::Submitted, Shares::new(3))),
            Err(ApplyError::LogFull)
        );

        assert_eq!(
            order.refused_fill,
            Shares::new(3),
            "a refused fill past the recorded one is what the ending must answer"
        );
        // The ending at the recorded quantity no longer reconciles, because the
        // broker has reported more.
        assert_eq!(
            order.apply(&status(Phase::Cancelled, Shares::new(2))),
            Err(ApplyError::LogFull)
        );
        // One that carries the refused fill does.
        assert_eq!(
            order.apply(&status(Phase::Cancelled, Shares::new(3))),
            Ok(Applied::PhaseReport(Phase::Cancelled))
        );
        assert_eq!(order.phase(), TrackedPhase::Done(super::Outcome::Cancelled));
    }

    #[test]
    fn a_fill_at_the_recorded_quantity_does_not_move_the_marker() {
        // The comparison is strict. A report that repeats the recorded quantity
        // is a duplicate and books no refusal, so the marker stays at zero and
        // the ending at that quantity still reconciles. `>=` would raise the
        // marker to a number the broker already sent, and refuse the ending.
        let mut order = full_waiting();

        assert_eq!(
            order.apply(&status(Phase::Submitted, Shares::new(2))),
            Ok(Applied::Duplicate {
                at: Snapshot::new(TrackedPhase::PendingCancel, Shares::new(2))
            })
        );
        assert_eq!(order.refused_fill, Shares::ZERO);

        assert_eq!(
            order.apply(&status(Phase::Cancelled, Shares::new(2))),
            Ok(Applied::PhaseReport(Phase::Cancelled))
        );
    }

    #[test]
    fn a_refused_fill_on_a_live_order_does_not_arm_the_ending() {
        // The marker answers for a wait: it is what a closing transition has to
        // carry. A live order that is not waiting has no ending to reconcile, so
        // a fill its full log refuses must leave the marker at zero. The `&&`
        // there is what keeps the live path out of it; a `||` would arm a marker
        // this order can never answer, and the next wait would refuse an ending
        // the bound does not require.
        let mut order = Order::place(Shares::new(20));
        order
            .apply(&status(Phase::PreSubmitted, Shares::ZERO))
            .expect("an acceptance");
        order
            .apply(&status(Phase::Submitted, Shares::ZERO))
            .expect("a transmission");
        // `Placed` and the two acceptance snapshots take three slots, two
        // duplicates take the next two, and the fill takes the last.
        for _ in 0..2 {
            order
                .apply(&status(Phase::Submitted, Shares::ZERO))
                .expect("a duplicate records");
        }
        order
            .apply(&status(Phase::Submitted, Shares::new(1)))
            .expect("a fill");
        assert_eq!(order.log().len(), MAX_LOG, "the log is full");
        assert_ne!(
            order.phase(),
            TrackedPhase::PendingCancel,
            "the fixture is live, not waiting"
        );
        assert_eq!(order.refused_fill, Shares::ZERO);

        // A fill the order would record, short of its size so it does not close.
        // `Filled` is the phase for the whole size, so a working snapshot with a
        // larger cumulative count is the step a live order records.
        assert_eq!(
            order.apply(&status(Phase::Submitted, Shares::new(9))),
            Err(ApplyError::LogFull)
        );

        assert_eq!(
            order.refused_fill,
            Shares::ZERO,
            "a live refusal is not a wait's marker"
        );
        assert_eq!(
            order.phase(),
            TrackedPhase::Live(super::LivePhase::Submitted)
        );
    }

    #[test]
    fn a_refused_duplicate_cancel_records_no_fill() {
        // A second cancel request while the log is full is refused, and it
        // carries no new quantity: its fill is the one already recorded. The
        // marker's contract is the largest fill a *refused report* carried, so a
        // refused duplicate has nothing to record and must leave it at zero. A
        // `>=` in place of `>` would arm the marker from a repeated quantity.
        let mut order = full_waiting();
        assert_eq!(order.refused_fill, Shares::ZERO);
        assert_eq!(order.log().len(), MAX_LOG, "the log is full");

        assert_eq!(order.request_cancel(), Err(ApplyError::LogFull));

        assert_eq!(
            order.refused_fill,
            Shares::ZERO,
            "a refused duplicate cancel carried no new fill"
        );
        assert_eq!(order.phase(), TrackedPhase::PendingCancel);
    }

    #[test]
    fn an_observation_commits_nothing() {
        // The observation arm is what keeps a wait's own reads off the log, so
        // committing one has to leave both bounded fields exactly as they were.
        let mut order = Order::place(TOTAL);
        let before = order.clone();

        let planned = order.plan(&unhandled(399)).expect("an error plans");

        assert!(matches!(planned, Planned::Observe(_)));
        assert_eq!(
            order.commit(planned).expect("an observation commits"),
            Applied::Ignored(IgnoredReport::UnhandledError { code: 399 })
        );
        assert_eq!(order.log(), before.log());
        assert_eq!(order.history(), before.history());
        assert_eq!(order.phase(), before.phase());
    }

    #[test]
    fn an_observation_commits_even_with_no_room() {
        // A wait does not spend the log, so the bound it could once exhaust no
        // longer refuses the report that would have filled it.
        let mut order = Order::place(TOTAL);
        fill_log(&mut order);

        let planned = order.plan(&unhandled(110)).expect("an error plans");

        assert_eq!(
            order.commit(planned).expect("no room is not needed"),
            Applied::Ignored(IgnoredReport::UnhandledError { code: 110 })
        );
        assert_eq!(order.log().len(), MAX_LOG);
        assert_eq!(order.history().len(), order.log().len());
        assert_eq!(
            order.phase(),
            TrackedPhase::Live(super::LivePhase::Submitted)
        );
    }

    #[test]
    fn a_recorded_step_keeps_the_history_the_same_length_as_the_log() {
        // Every checker rule reads `history()[i]` against `log()[i + 1]`, so the
        // two vectors have to stay the same length whatever the plan was.
        let mut order = Order::place(TOTAL);
        order.apply(&unhandled(161)).expect("an observation");
        order
            .apply(&status(Phase::Submitted, Shares::ZERO))
            .expect("a phase move records");

        assert_eq!(order.log().len(), order.history().len());
        assert_eq!(
            order.log().last(),
            Some(&Applied::PhaseReport(Phase::Submitted))
        );
        assert_eq!(
            order.history().last().map(|at| at.phase),
            Some(TrackedPhase::Live(super::LivePhase::Submitted))
        );
    }

    #[test]
    fn a_full_log_still_refuses_a_recording() {
        // The bound is unchanged for entries the order does record, which is
        // what keeps the model finite.
        let mut order = Order::place(TOTAL);
        fill_log(&mut order);

        assert_eq!(
            order.apply(&status(Phase::Submitted, Shares::ZERO)),
            Err(ApplyError::LogFull)
        );
    }

    #[test]
    fn the_rephase_deviation_only_rolls_back() {
        // `duplicate_report_changes_nothing` is the rule the deviation has to
        // break, and a forward move is a change the reducer already records, so
        // it answers only for a snapshot the acceptance order refuses. The
        // mutant relationship lives here rather than on `rollback`'s doc, which
        // says what the function returns.
        let submitted = TrackedPhase::Live(super::LivePhase::Submitted);
        assert_eq!(
            rollback(submitted, Phase::PreSubmitted),
            Some(super::LivePhase::PreSubmitted)
        );
        assert_eq!(rollback(submitted, Phase::Submitted), None);
        assert_eq!(rollback(submitted, Phase::Unknown), None);
        assert_eq!(
            rollback(TrackedPhase::PendingSubmit, Phase::Submitted),
            None
        );
        assert_eq!(
            rollback(TrackedPhase::PendingCancel, Phase::PreSubmitted),
            None
        );
        assert_eq!(
            rollback(
                TrackedPhase::Done(crate::tracker::Outcome::Filled),
                Phase::Submitted
            ),
            None
        );
    }
}
