//! IBKR's order state, read as the core's broker-neutral [`Work`].
//!
//! The mapping is the adapter's whole reason to exist: `trading_core` decides an
//! intent from "is this order still moving the book", and only this crate knows
//! that IBKR spells the answer `Submitted`, `Inactive` or `Filled`.
//!
//! The lifecycle model itself, including its proof of the reducer's rules, stays
//! in `order_lifecycle`; this module only projects one state onto `Work`.

use order_lifecycle::{OrderSlot, Outcome, TrackedPhase};
use trading_core::intent::{OrderTag, Work};

/// Read a tracked order's phase as [`Work`].
///
/// `Inactive` counts as working. IBKR calls an inactive order one that
/// "currently" cannot work, so it can resume, and declaring the intent done
/// would let the next tick submit the same trade over a position that may still
/// fill (`order_lifecycle::Phase::is_terminal` says the same at the site).
/// `PendingSubmit` on the slot is working: the client's own write is in flight.
#[must_use]
pub const fn work_of(phase: TrackedPhase) -> Work {
    match phase {
        TrackedPhase::PendingSubmit | TrackedPhase::Live(_) | TrackedPhase::PendingCancel => {
            Work::Working
        }
        TrackedPhase::Done(Outcome::Filled) => Work::Filled,
        TrackedPhase::Done(Outcome::Cancelled) => Work::Cancelled,
        TrackedPhase::Done(Outcome::Rejected) => Work::Refused,
    }
}

/// Read one slot of an `order_lifecycle` book as [`Work`].
///
/// `None` when the slot holds no order, which the caller turns into
/// [`trading_core::intent::IntentError::UnknownOrder`].
#[must_use]
pub fn work_of_slot(slot: Option<&OrderSlot>) -> Option<Work> {
    slot.and_then(OrderSlot::order)
        .map(|order| work_of(order.phase()))
}

/// The tag an `order_lifecycle` slot is stored under.
///
/// The lifecycle crate numbers orders as `i32`, and the core carries an opaque
/// `u64`, so this is the one place the two number ranges meet.
#[must_use]
pub fn tag_of(id: order_lifecycle::OrderId) -> OrderTag {
    OrderTag::new(u64::try_from(id.get()).unwrap_or(0))
}
