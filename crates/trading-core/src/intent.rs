use std::error::Error;
use std::fmt;

use crate::weights::TargetWeights;

/// Two weight books count as the same intent within this tolerance, matching
/// the reference's `_weights_equal`.
const SAME_WEIGHTS: f64 = 1e-12;

/// A client-side order identifier, opaque to this crate.
///
/// The broker assigns the numbers and only the adapter knows their range, so
/// the core treats one as a token it can store and hand back. A newtype keeps an
/// order tag from passing where a quantity or a weight belongs.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct OrderTag(u64);

impl OrderTag {
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for OrderTag {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// What the broker says about one order this intent placed.
///
/// A broker-neutral reading of an order's state. The adapter maps its own
/// lifecycle vocabulary onto these, so the core never learns a broker's status
/// names.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Work {
    /// Still working; the book may change on its own.
    Working,
    Filled,
    /// Ended having done nothing, and the venue never accepted it: refused or
    /// expired. A single one of these abandons the intent.
    Refused,
    /// Withdrawn before it could fill.
    ///
    /// Kept apart from [`Work::Refused`] because the reference retries a
    /// cancelled intent, since the book never moved, and abandons a rejected one
    /// because re-submitting the same refusal would spin.
    Cancelled,
    /// A status this crate does not model.
    ///
    /// Kept apart from [`Work::Working`] so a caller can log it, and treated as
    /// working by [`next_action`]: an order whose state is unknown may still
    /// fill, and declaring the intent done would let the next tick double it.
    Unknown,
}

impl Work {
    /// Whether the order can still change the book.
    #[must_use]
    pub const fn is_working(self) -> bool {
        matches!(self, Self::Working | Self::Unknown)
    }
}

/// What the loop should do with the intent it holds.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Action {
    /// No orders submitted yet for this intent.
    Submit,
    /// Orders for this intent are still working; change nothing.
    Await,
    /// The book matches the intent.
    Done,
    /// A new intent replaces the old one; cancel these tags first, then submit.
    Replace { cancel: Vec<OrderTag> },
}

/// Why [`next_action`] could not read the intent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntentError {
    /// A tag this intent recorded has no state in the status set it was given.
    UnknownOrder(OrderTag),
}

impl fmt::Display for IntentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOrder(tag) => write!(formatter, "order {tag} is not in the book"),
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
    tags: Vec<OrderTag>,
}

impl Intent {
    #[must_use]
    pub const fn begin(weights: TargetWeights) -> Self {
        Self {
            weights,
            tags: Vec::new(),
        }
    }

    #[must_use]
    pub const fn weights(&self) -> &TargetWeights {
        &self.weights
    }

    /// Record the tags the broker accepted, in submission order.
    pub fn record_submitted(&mut self, tags: impl IntoIterator<Item = OrderTag>) {
        self.tags.extend(tags);
    }

    #[must_use]
    pub fn tags(&self) -> &[OrderTag] {
        &self.tags
    }
}

/// Decide what to do with the one live intent, given what the broker reports
/// about the orders it placed.
///
/// `status` answers for one tag, or `None` when the caller's view does not hold
/// it, which is [`IntentError::UnknownOrder`] rather than a silent "done".
///
/// # Errors
///
/// [`IntentError::UnknownOrder`] when `status` returns `None` for a tag this
/// intent recorded.
pub fn next_action(
    intent: &Intent,
    desired: &TargetWeights,
    status: impl Fn(OrderTag) -> Option<Work>,
) -> Result<Action, IntentError> {
    let works = works_of(intent, &status)?;
    let same = intent.weights.max_abs_difference(desired) <= SAME_WEIGHTS;

    if works.iter().any(|work| work.is_working()) {
        return Ok(if same {
            Action::Await
        } else {
            Action::Replace {
                cancel: live_tags(intent, &works),
            }
        });
    }

    if works.is_empty() {
        return Ok(Action::Submit);
    }

    if !same {
        return Ok(Action::Submit);
    }

    // An intent that ended without a single fill left the book where it was, so
    // a cancelled one is retried. A refusal is abandoned, because re-submitting
    // it would only be refused again; the next tick re-plans from the realized
    // book instead (`simulator.py:426-431`).
    if works.contains(&Work::Filled) || works.contains(&Work::Refused) {
        return Ok(Action::Done);
    }
    Ok(Action::Submit)
}

fn works_of(
    intent: &Intent,
    status: &impl Fn(OrderTag) -> Option<Work>,
) -> Result<Vec<Work>, IntentError> {
    intent
        .tags
        .iter()
        .map(|tag| status(*tag).ok_or(IntentError::UnknownOrder(*tag)))
        .collect()
}

fn live_tags(intent: &Intent, works: &[Work]) -> Vec<OrderTag> {
    intent
        .tags
        .iter()
        .zip(works)
        .filter(|(_, work)| work.is_working())
        .map(|(tag, _)| *tag)
        .collect()
}
