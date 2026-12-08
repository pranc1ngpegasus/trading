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
//! The turnover ring is a session's, not a fill's. The venue reports a
//! cumulative share count and an average price per tag, never a per-fill
//! notional, so the notional a tag added is what its reading is worth minus
//! what its baseline was worth. Every reading in one call sums into one
//! [`Machine::record_fill`], and a call with no readings still records a zero,
//! so the ring ages once per session that drains fills. A send that cancels
//! drains once more after its cancels return. Only a session that reaches
//! [`submit`] ages the ring: a run that ends before its approval does not spend
//! a slot.
//!
//! [`Unsent::released`]: crate::Unsent::released
//! [`Intent`]: trading_core::Intent
//! [`next_action`]: trading_core::next_action

use std::collections::BTreeMap;
use std::fmt;

use machine::{Machine, Report};
use trading_core::intent::{Action, Intent, OrderTag, Work, next_action};
use trading_core::sizing::Planned;

use crate::{FillBaseline, LiveIntent, Loaded, UnsentOrder};

/// One order status's cumulative fill, as the venue reported it.
///
/// The venue knows how many shares have filled and the average price over
/// them, not the notional of each fill, so this is a reading and not a fill.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FillReading {
    /// The order the status named.
    pub tag: OrderTag,
    /// Cumulative shares filled so far, not a delta.
    pub filled: u64,
    /// Average price over those shares. [`None`] when the status carried none.
    pub average: Option<f64>,
}

/// The zero baseline a tag gets when this session places it.
///
/// An order accepted now has filled nothing, so it starts at zero shares. That
/// zero is what lets its later readings count in the session that drains them.
const ORIGIN: FillBaseline = FillBaseline {
    shares: 0,
    price: 0.0,
};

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

    /// Order-status readings the venue has learned since it was last asked.
    ///
    /// One reading per order, so the order is unspecified and the consumer
    /// treats the list as the set of cumulative totals seen since the last
    /// drain.
    fn readings(&mut self) -> Vec<FillReading>;
}

/// What one submit did on the wire.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Submitted {
    /// Tags the venue accepted, in submission order.
    pub placed: Vec<OrderTag>,
    /// Tags cancelled before the new orders went out.
    pub cancelled: Vec<OrderTag>,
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
/// not carry one. It must be positive: the ring refuses a zero, so a zero NAV
/// would book nothing.
///
/// Readings are drained first, whatever the approval says, because they arrive
/// on their own schedule rather than with a decision. A send that cancels
/// drains once more after its cancels return, before the cancelled tags leave
/// the intent. The ring takes one slot per call: the sum of what the drains
/// added, or a zero when they added nothing, so a quiet session still ages the
/// window. Then [`next_action`] decides from `live` and the venue's state.
/// `Await` sends nothing. `Done` reconciles the book and retires the intent,
/// because an intent the book already matches would answer `Done` forever.
/// `Submit` and `Replace` send only what [`released`] names, and a `Replace`
/// cancels its tags before the first `place`. Nothing released means nothing
/// placed, so a `Replace` cancels nothing either: a cancel with no approved
/// replacement would empty the book with no order to refill it.
///
/// A tag in `live` the venue does not answer for is read as [`Work::Unknown`].
/// It blocks a new send without ever declaring the intent done, so a restart
/// waits or replaces rather than halting. Those tags are reported in
/// [`Submitted::unconfirmed`].
///
/// A send becomes the live intent on the decision's target. On a `Submit` it
/// extends the old one with the tags it just placed; on a `Replace` the
/// cancelled tags leave and the rest stay. A tag placed here is baselined at
/// zero shares, so its fills count in the session that drains them without a
/// restart booking the whole cumulative total again.
///
/// # Errors
///
/// [`Error::Venue`] when the venue refuses a cancel or a place, and
/// [`Error::Orders`] when the approval names orders the report does not hold.
///
/// [`released`]: crate::Unsent::released
pub fn submit<V: Venue>(
    machine: &mut Machine,
    live: &mut Option<LiveIntent>,
    loaded: &Loaded,
    report: &Report,
    nav: f64,
    venue: &mut V,
) -> Result<Submitted, Error<V::Error>> {
    let (outcome, total) = send(machine, live, loaded, report, venue);
    // One slot per session that reaches submit, and a zero when the readings
    // add nothing, so a quiet session still ages the ring. Both drains land in
    // one total here, so the ring moves once whichever path returned.
    machine.record_fill(total, nav);
    outcome
}

/// The send itself, and the notional it drained.
///
/// [`submit`] writes that notional to the ring once, after this returns, so
/// every exit here leaves the ring moved exactly once and the baselines it
/// measured over have to reach the caller on that same exit.
fn send<V: Venue>(
    machine: &mut Machine,
    live: &mut Option<LiveIntent>,
    loaded: &Loaded,
    report: &Report,
    venue: &mut V,
) -> (Result<Submitted, Error<V::Error>>, f64) {
    let desired = &report.decision.weights;
    let released = loaded.unsent.released();
    // Copy the intent out, and write the advanced baselines back on every
    // exit. Leaving them in the caller would save an old baseline against a
    // booked increment, and the next delivery of that status would book it
    // again.
    let held = live.as_ref().map(|live| live.intent.clone());
    let had_intent = held.is_some();
    let mut baselines = live
        .as_ref()
        .map_or_else(BTreeMap::new, |live| live.baselines.clone());
    // An absent intent holds no tag, so it books no reading: an empty list says
    // that without building an intent the call may never use.
    let mut total = drain(
        &mut baselines,
        held.as_ref().map_or(&[], |held| held.tags()),
        venue,
    );
    let outcome = 'send: {
        if !had_intent && released.is_empty() {
            break 'send Ok(Submitted::default());
        }
        let current = held.unwrap_or_else(|| Intent::begin(desired.clone()));

        let (works, unknown) = survey(&current, venue);
        // Every tag is in the map, so this cannot fail. The list is filled, so
        // it is reported even on the branch that sends nothing. An unreadable
        // state is a wait, not a stop, so the intent is kept.
        let mut submitted = Submitted {
            unconfirmed: unknown,
            ..Submitted::default()
        };
        let action =
            next_action(&current, desired, |tag| works.get(&tag).copied()).unwrap_or(Action::Await);
        let reason = report.decision.reason;
        let cancel = match action {
            Action::Await => {
                keep(live, current, baselines);
                break 'send Ok(submitted);
            }
            Action::Done => {
                machine.record_reconciled(reason);
                *live = None;
                break 'send Ok(submitted);
            }
            Action::Submit => Vec::new(),
            Action::Replace { cancel } => cancel,
        };
        if released.is_empty() {
            keep(live, current, baselines);
            break 'send Ok(submitted);
        }
        let Some(named) = named(released, &report.orders) else {
            // The batch is not this session's, but this drain's increment is
            // booked when the ring is written below, so the baselines it
            // measured over have to reach the caller too.
            if had_intent {
                keep(live, current, baselines);
            }
            break 'send Err(Error::Orders);
        };

        for tag in &cancel {
            if let Err(error) = venue.cancel(*tag) {
                // A failed cancel stops the send with the intent unchanged, so
                // a later call retries it. The baselines still have to reach
                // the caller: the drain's increment is booked either way.
                keep(live, current, baselines);
                break 'send Err(Error::Venue(error));
            }
            submitted.cancelled.push(*tag);
        }
        // The cancel waited for each order to end, so the status carrying its
        // last fill may have arrived after the drain above. Those tags leave the
        // intent below, and their baselines leave with them, so this session is
        // the only one that can book that increment. Without a cancel nothing
        // touched the wire between the drains, so there is nothing new to read.
        if !cancel.is_empty() {
            total += drain(&mut baselines, current.tags(), venue);
        }
        // A tag this call cancelled is resolved: it did not block the send that
        // just went out, and its cancel is the status read it needed. Only the
        // tags left unknown are reported.
        submitted.unconfirmed.retain(|tag| !cancel.contains(tag));

        let mut next = Intent::begin(desired.clone());
        let kept = current.tags().iter().filter(|tag| !cancel.contains(tag));
        next.record_submitted(kept.copied());
        baselines.retain(|tag, _| !cancel.contains(tag));
        for order in named {
            let tag = match venue.place(order) {
                Ok(tag) => tag,
                Err(error) => {
                    // Once the wire changed, the intent has to say so, or the
                    // retry places an accepted order twice or reasons from a
                    // withdrawn tag. The baselines go with it whenever an
                    // intent exists, because the drain's increment is booked
                    // either way.
                    if had_intent || !submitted.placed.is_empty() || !submitted.cancelled.is_empty()
                    {
                        keep(live, next, baselines);
                    }
                    break 'send Err(Error::Venue(error));
                }
            };
            next.record_submitted([tag]);
            // A placed tag starts at zero shares so this session's later
            // readings count it.
            baselines.insert(tag, ORIGIN);
            machine.record_submitted(reason);
            submitted.placed.push(tag);
        }
        keep(live, next, baselines);
        Ok(submitted)
    };
    (outcome, total)
}

/// Put `intent` and its baselines back in the caller's `live`.
///
/// Every exit of [`send`] leaves them here, because [`submit`] books the
/// notional they measure over and the file has to record the same baseline.
fn keep(
    live: &mut Option<LiveIntent>,
    intent: Intent,
    baselines: BTreeMap<OrderTag, FillBaseline>,
) {
    *live = Some(LiveIntent { intent, baselines });
}

/// Read every held tag once, and name the ones that answered nothing.
///
/// One read per tag, before anything moves, so a cancel cannot change the
/// state [`next_action`] reasoned from. A tag is unknown both when the venue
/// answers nothing and when it answers [`Work::Unknown`]: `Tif::Day` orders are
/// gone from the book by the next session, and an adapter reports a phase it
/// cannot read as `Unknown` rather than inventing one.
fn survey<V: Venue>(intent: &Intent, venue: &mut V) -> (BTreeMap<OrderTag, Work>, Vec<OrderTag>) {
    let mut unknown = Vec::new();
    let mut works = BTreeMap::new();
    for tag in intent.tags() {
        let work = venue.work(*tag).unwrap_or(Work::Unknown);
        if work == Work::Unknown {
            unknown.push(*tag);
        }
        works.insert(*tag, work);
    }
    (works, unknown)
}

/// The notional `readings` add over `baselines`, updating each baseline in place.
///
/// A reading for a tag outside `held` is skipped: the order is not this
/// intent's to book, and its baseline could not be written beside the intent.
/// A tag with no baseline is one whose history this process cannot attribute,
/// so its first reading becomes the baseline and contributes nothing. The
/// explicit zero baseline a placement writes is what makes a placed order's
/// later readings count.
///
/// A reading whose average is missing, non-finite, or negative leaves its
/// baseline and books nothing, and so does a cumulative count that went
/// backwards or a notional that came out negative. Rejecting without moving the
/// baseline keeps the next good reading measured from the last accepted count.
fn drain<V: Venue>(
    baselines: &mut BTreeMap<OrderTag, FillBaseline>,
    held: &[OrderTag],
    venue: &mut V,
) -> f64 {
    let mut total = 0.0;
    for reading in venue.readings() {
        // A reading for a tag no live intent holds is not this session's to
        // book, and `text::live_ok` would refuse a baseline beside an unheld
        // tag, so it is skipped rather than stored.
        if !held.contains(&reading.tag) {
            continue;
        }
        let average = match reading.average {
            Some(average) if average.is_finite() && average >= 0.0 => average,
            _ => continue,
        };
        let before = baselines.get(&reading.tag).copied();
        if let Some(before) = before
            && reading.filled < before.shares
        {
            continue;
        }
        let increment = before.map_or(0.0, |before| {
            shares(reading.filled).mul_add(average, -(shares(before.shares) * before.price))
        });
        if !increment.is_finite() || increment < 0.0 {
            continue;
        }
        baselines.insert(
            reading.tag,
            FillBaseline {
                shares: reading.filled,
                price: average,
            },
        );
        total += increment;
    }
    total
}

/// Cumulative shares as a float, for the notional product.
///
/// A share count past 2^53 is beyond what an `f64` product can hold, and no
/// single order fills that many.
#[allow(clippy::cast_precision_loss)]
const fn shares(count: u64) -> f64 {
    count as f64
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
