use std::error::Error;
use std::fmt;

use order_lifecycle::{OrderId, OrderSlot, Outcome, TrackedPhase};

use crate::weights::TargetWeights;

/// Two weight books count as the same intent within this tolerance, matching
/// the reference's `_weights_equal`.
const SAME_WEIGHTS: f64 = 1e-12;

/// What the loop should do with the intent it holds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    /// No orders submitted yet for this intent.
    Submit,
    /// Orders for this intent are still working; change nothing.
    Await,
    /// The book matches the intent.
    Done,
    /// A new intent replaces the old one; cancel these ids first, then submit.
    Replace { cancel: Vec<OrderId> },
}

/// Why [`next_action`] could not read the intent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntentError {
    /// An id this intent recorded has no placed order in the book.
    UnknownOrder(OrderId),
}

impl fmt::Display for IntentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOrder(id) => write!(formatter, "order {} is not in the book", id.get()),
        }
    }
}

impl Error for IntentError {}

/// One live intent: the target weights it moves to, and the orders it placed.
///
/// Kept as one value so a re-plan compares against the intent it is already
/// pursuing instead of submitting the same trade twice.
#[derive(Clone, Debug, PartialEq)]
pub struct Intent {
    weights: TargetWeights,
    ids: Vec<OrderId>,
}

impl Intent {
    #[must_use]
    pub const fn begin(weights: TargetWeights) -> Self {
        Self {
            weights,
            ids: Vec::new(),
        }
    }

    #[must_use]
    pub const fn weights(&self) -> &TargetWeights {
        &self.weights
    }

    /// Record ids the broker accepted, in submission order.
    pub fn record_submitted(&mut self, ids: impl IntoIterator<Item = OrderId>) {
        self.ids.extend(ids);
    }

    #[must_use]
    pub fn ids(&self) -> &[OrderId] {
        &self.ids
    }
}

/// Decide what to do with the one live intent, given the broker's book.
///
/// # Errors
///
/// [`IntentError::UnknownOrder`] when an id this intent recorded has no placed
/// order in `book`.
pub fn next_action(
    intent: &Intent,
    desired: &TargetWeights,
    book: &[OrderSlot],
) -> Result<Action, IntentError> {
    let phases = phases_of(intent, book)?;
    let same = intent.weights.max_abs_difference(desired) <= SAME_WEIGHTS;

    if phases.iter().any(|phase| !phase.is_done()) {
        return Ok(if same {
            Action::Await
        } else {
            Action::Replace {
                cancel: live_ids(intent, &phases),
            }
        });
    }

    if phases.is_empty() {
        return Ok(Action::Submit);
    }

    if !same {
        return Ok(Action::Submit);
    }

    // An intent that ended without a single fill left the book where it was,
    // so it is retried rather than declared done. A rejection is the
    // exception: the reference abandons it, and the next tick re-plans.
    let filled = phases.contains(&TrackedPhase::Done(Outcome::Filled));
    let all_rejected = phases
        .iter()
        .all(|phase| *phase == TrackedPhase::Done(Outcome::Rejected));
    if filled || all_rejected {
        return Ok(Action::Done);
    }
    Ok(Action::Submit)
}

/// The tracked phase of every id this intent recorded.
fn phases_of(intent: &Intent, book: &[OrderSlot]) -> Result<Vec<TrackedPhase>, IntentError> {
    intent
        .ids
        .iter()
        .map(|id| {
            usize::try_from(id.get())
                .ok()
                .and_then(|index| book.get(index))
                .and_then(OrderSlot::order)
                .map(order_lifecycle::Order::phase)
                .ok_or(IntentError::UnknownOrder(*id))
        })
        .collect()
}

fn live_ids(intent: &Intent, phases: &[TrackedPhase]) -> Vec<OrderId> {
    intent
        .ids
        .iter()
        .zip(phases)
        .filter(|(_, phase)| !phase.is_done())
        .map(|(id, _)| *id)
        .collect()
}
