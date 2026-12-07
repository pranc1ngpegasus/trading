//! The one path from an approved order to a wire order.
//!
//! [`submit`] sends [`Unsent::released`] and nothing else. [`next_action`]
//! reads the caller's one live [`Intent`] against the venue's own order state,
//! so a tag that is still working, or one the venue does not hold, blocks the
//! new send instead of joining it. [`Venue`] stands where the broker stands: an
//! adapter implements it, and this module names no venue and opens no socket.
//!
//! The intent outlives the batch. A send becomes the live intent on the
//! decision's target: a `Submit` adds its tags to the ones already there, and a
//! `Replace` drops the tags it cancelled and keeps the rest. A `Done` retires
//! the intent, because an intent the book already matches would answer `Done`
//! forever and no later plan could ever submit.
//!
//! A tag the venue does not hold is read as [`Work::Unknown`], not as an
//! error. An unknown tag may still fill, so [`next_action`] waits when the
//! target matches and replaces when it moved, never calling the intent done on
//! no evidence. Only the tags this call cancelled leave the intent: a tag that
//! ended stays, because [`next_action`] reads a whole intent to decide whether
//! a refusal is done and whether a cancellation is worth retrying. Dropping the
//! ended tags would make every intent look fresh and re-submit a refusal.
//!
//! [`Unsent::released`]: crate::Unsent::released
//! [`Intent`]: trading_core::Intent
//! [`next_action`]: trading_core::next_action

use std::collections::BTreeMap;
use std::fmt;

use machine::{Machine, Report};
use trading_core::intent::{Action, Intent, OrderTag, Work, next_action};
use trading_core::sizing::Planned;

use crate::{Loaded, UnsentOrder};

/// One fill the venue learned, as the notional that traded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fill {
    /// The order that filled.
    pub tag: OrderTag,
    /// Signed notional the fill moved, in account currency.
    pub notional: f64,
}

/// The venue, as the submit path needs it.
///
/// [`Self::place`] receives the approved [`Planned`] order unchanged, so the
/// venue never gets a second opinion on the quantity or the side.
pub trait Venue {
    /// Why the venue refused a call.
    type Error;

    /// Hand one planned order to the venue and return the tag it will be known by.
    ///
    /// # Errors
    ///
    /// [`Self::Error`] when the venue refuses the order. Nothing is recorded
    /// for it, and [`submit`] stops before the orders after it.
    fn place(&mut self, order: &Planned) -> Result<OrderTag, Self::Error>;

    /// Withdraw one working order.
    ///
    /// # Errors
    ///
    /// [`Self::Error`] when the venue refuses the cancel. [`submit`] then stops
    /// with the caller's intent unchanged, so a later call retries the cancel.
    fn cancel(&mut self, tag: OrderTag) -> Result<(), Self::Error>;

    /// The broker's state for one tag, or `None` when this view does not hold it.
    fn work(&mut self, tag: OrderTag) -> Option<Work>;

    /// Fills the venue has learned since it was last asked, oldest first.
    fn fills(&mut self) -> Vec<Fill>;
}

/// What one submit did on the wire.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Submitted {
    /// Tags the venue accepted, in submission order.
    pub placed: Vec<OrderTag>,
    /// Tags cancelled before the new orders went out.
    pub cancelled: Vec<OrderTag>,
    /// Fills recorded into the machine's turnover ring.
    pub fills: usize,
    /// Tags still unknown after this call. They were read as [`Work::Unknown`]
    /// and this call did not resolve them: no cancel of theirs went out. They
    /// block a new send and are never called done, so resolving one needs a
    /// status read of its own.
    pub unconfirmed: Vec<OrderTag>,
}

/// Why a submit stopped.
///
/// The record that failed sends no order of its own. A tag the venue already
/// accepted stays in the caller's intent, so a retry does not place it again.
#[derive(Debug)]
pub enum Error<E> {
    /// The venue refused a cancel or a place. Orders before the failed one are
    /// already at the venue and their tags are in the caller's intent.
    Venue(E),
    /// The approval names orders the report does not hold, so it is not the
    /// record of the session just stepped and nothing is sent.
    Orders,
}

impl<E: fmt::Display> fmt::Display for Error<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Venue(error) => write!(formatter, "venue: {error}"),
            Self::Orders => formatter.write_str("approved orders are not the report's orders"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for Error<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Venue(error) => Some(error),
            Self::Orders => None,
        }
    }
}

/// Send the orders `loaded`'s approval released, and no others.
///
/// `report` is the session that produced the approval. Its `decision.weights`
/// is the target a new intent begins on, its reason is what `record_submitted`
/// and `record_reconciled` are told, and its orders are the ones the released
/// record has to name: a record that names anything else is [`Error::Orders`]
/// rather than a send of something else. `nav` is that same session's net
/// liquidation, needed for the turnover ring because the approved record does
/// not carry one.
///
/// Fills are drained first, whatever the approval says, because they arrive on
/// their own schedule rather than with a decision. Then [`next_action`] decides
/// from `live` and the venue's state. `Await` sends nothing. `Done` reconciles
/// the book and retires the intent, because an intent the book already matches
/// would answer `Done` forever. `Submit` and `Replace` send only what
/// [`released`] names, and a `Replace` cancels its tags before the first
/// `place`. Nothing released means nothing placed, so a `Replace` cancels
/// nothing either: a cancel with no approved replacement would empty the book
/// with no order to refill it.
///
/// A tag in `live` the venue does not answer for is read as [`Work::Unknown`].
/// It blocks a new send without ever declaring the intent done, so a restart
/// waits or replaces rather than halting. Those tags are reported in
/// [`Submitted::unconfirmed`].
///
/// A send becomes the live intent on the decision's target. On a `Submit` it
/// extends the old one with the tags it just placed; on a `Replace` the
/// cancelled tags leave and the rest stay.
///
/// # Errors
///
/// [`Error::Venue`] when the venue refuses a cancel or a place, and
/// [`Error::Orders`] when the approval names orders the report does not hold.
///
/// [`released`]: crate::Unsent::released
pub fn submit<V: Venue>(
    machine: &mut Machine,
    live: &mut Option<Intent>,
    loaded: &Loaded,
    report: &Report,
    nav: f64,
    venue: &mut V,
) -> Result<Submitted, Error<V::Error>> {
    let mut submitted = Submitted::default();
    for fill in venue.fills() {
        machine.record_fill(fill.notional, nav);
        submitted.fills += 1;
    }

    let released = loaded.unsent.released();
    if released.is_empty() && live.is_none() {
        return Ok(submitted);
    }

    let desired = &report.decision.weights;
    let current = live
        .clone()
        .unwrap_or_else(|| Intent::begin(desired.clone()));
    // One read per tag, before anything moves, so a cancel cannot change the
    // state `next_action` reasoned from. A tag is unknown both when the venue
    // answers nothing and when it answers `Work::Unknown`: `Tif::Day` orders
    // are gone from the book by the next session, and an adapter reports a
    // phase it cannot read as `Unknown` rather than inventing one.
    let mut unknown = Vec::new();
    let mut works = BTreeMap::new();
    for tag in current.tags() {
        let work = venue.work(*tag).unwrap_or(Work::Unknown);
        if work == Work::Unknown {
            unknown.push(*tag);
        }
        works.insert(*tag, work);
    }
    // Every tag is in the map, so this cannot fail. The list is already filled,
    // so it is reported even on the branch that sends nothing.
    submitted.unconfirmed = unknown;
    let Ok(action) = next_action(&current, desired, |tag| works.get(&tag).copied()) else {
        return Ok(submitted);
    };
    let reason = report.decision.reason;
    let cancel = match action {
        Action::Await => return Ok(submitted),
        Action::Done => {
            machine.record_reconciled(reason);
            *live = None;
            return Ok(submitted);
        }
        Action::Submit => Vec::new(),
        Action::Replace { cancel } => cancel,
    };
    if released.is_empty() {
        return Ok(submitted);
    }
    let named = named(released, &report.orders).ok_or(Error::Orders)?;

    for tag in &cancel {
        venue.cancel(*tag).map_err(Error::Venue)?;
        submitted.cancelled.push(*tag);
    }
    // A tag this call cancelled is resolved: it did not block the send that just
    // went out, and its cancel is the status read it needed. Only the tags left
    // unknown are reported.
    submitted.unconfirmed.retain(|tag| !cancel.contains(tag));

    let mut next = Intent::begin(desired.clone());
    let kept = current
        .tags()
        .iter()
        .filter(|tag| !cancel.contains(tag))
        .copied();
    next.record_submitted(kept);
    for order in named {
        let tag = match venue.place(order) {
            Ok(tag) => tag,
            Err(error) => {
                // Once the wire changed, the intent has to say so, or the retry
                // places an accepted order twice or reasons from a withdrawn
                // tag. A call that changed nothing leaves the caller's intent
                // alone.
                if !submitted.placed.is_empty() || !submitted.cancelled.is_empty() {
                    *live = Some(next);
                }
                return Err(Error::Venue(error));
            }
        };
        next.record_submitted([tag]);
        machine.record_submitted(reason);
        submitted.placed.push(tag);
    }
    *live = Some(next);
    Ok(submitted)
}

/// The report's order for each released record, in the record's order.
///
/// [`Unsent::pending`] writes the report's orders in order and
/// [`decide`](crate::decide) releases only a list equal to that one, so a
/// positional compare is the whole check. A record the report cannot name
/// returns `None`: the approval has to describe the order that goes out, not
/// one that merely shares its size.
fn named<'a>(released: &[UnsentOrder], planned: &'a [Planned]) -> Option<Vec<&'a Planned>> {
    if released.len() != planned.len() {
        return None;
    }
    released
        .iter()
        .zip(planned)
        .map(|(record, order)| {
            (record.side == order.side
                && record.instrument == order.instrument
                && record.quantity.to_bits() == order.quantity.to_bits())
            .then_some(order)
        })
        .collect()
}
