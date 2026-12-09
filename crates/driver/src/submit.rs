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
//! so the ring ages once per session that drains fills. Every call drains after
//! its cancels as well, because a cancel waits for its order to end and the
//! status carrying that order's last fill arrives during the wait. Only a
//! session that reaches [`submit`] ages the ring: a run that ends before its
//! approval does not spend a slot.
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
/// on their own schedule rather than with a decision. The cancels then run, and
/// every call drains once more after them: a cancel waits for its order to end,
/// so the status carrying that order's last fill arrives during the wait. With
/// no cancel that second drain finds the buffer the first one emptied.
///
/// The ring takes one slot per call: the sum of what the drains added, or a
/// zero when they added nothing, so a quiet session still ages the window. Then
/// [`next_action`] decides from `live` and the venue's state. `Await` sends
/// nothing. `Done` reconciles the book and retires the intent, because an intent
/// the book already matches would answer `Done` forever. `Submit` and `Replace`
/// send only what [`released`] names, and a `Replace` cancels its tags before the
/// first `place`. Nothing released means nothing placed, so a `Replace` cancels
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
    let desired = &report.decision.weights;
    let released = loaded.unsent.released();
    // Copy the intent out, and put the advanced baselines back on every exit
    // that keeps an intent, because the ring is about to book the notional they
    // measure over. `Done` retires the intent instead, and an exit that never
    // had one leaves it absent. Leaving a baseline behind would save it against
    // a booked increment, and the next delivery of that status would book it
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
                *live = Some(LiveIntent {
                    intent: current,
                    baselines,
                });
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
            *live = Some(LiveIntent {
                intent: current,
                baselines,
            });
            break 'send Ok(submitted);
        }
        let Some(named) = named(released, &report.orders) else {
            // The batch is not this session's, so nothing goes out, and the
            // intent is left as it was when there is one.
            if had_intent {
                *live = Some(LiveIntent {
                    intent: current,
                    baselines,
                });
            }
            break 'send Err(Error::Orders);
        };

        for tag in &cancel {
            if let Err(error) = venue.cancel(*tag) {
                // A failed cancel stops the send with the intent unchanged, so
                // a later call retries it.
                *live = Some(LiveIntent {
                    intent: current,
                    baselines,
                });
                break 'send Err(Error::Venue(error));
            }
            submitted.cancelled.push(*tag);
        }
        // The cancel waited for each order to end, so the status carrying its
        // last fill may have arrived after the drain above. Those tags leave the
        // intent below, and their baselines leave with them, so this session is
        // the only one that can book that increment. Without a cancel the venue
        // wrote nothing, so this drain sees the same empty buffer as the first.
        total += drain(&mut baselines, current.tags(), venue);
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
                    // withdrawn tag.
                    if had_intent || !submitted.placed.is_empty() || !submitted.cancelled.is_empty()
                    {
                        *live = Some(LiveIntent {
                            intent: next,
                            baselines,
                        });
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
        *live = Some(LiveIntent {
            intent: next,
            baselines,
        });
        Ok(submitted)
    };
    // One slot per session that reaches submit, and a zero when the readings
    // add nothing, so a quiet session still ages the ring.
    machine.record_fill(total, nav);
    outcome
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
/// A reading whose average is not [`usable`](trading_core::fill::usable) leaves
/// its baseline and books nothing, and so does a cumulative count that went
/// backwards or a notional that came out negative. Zero is unusable, not free:
/// IB reports `avgFillPrice` as zero whenever nothing has filled, so a zero here
/// is "this status carried no price" rather than a fill that cost nothing.
/// Rejecting without moving the baseline keeps the next good reading measured
/// from the last accepted count. The zero baseline a placement writes is a
/// baseline, not a reading, so it is not judged by this rule.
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
            Some(average) if trading_core::fill::usable(average) => average,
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

/// `drain` is private and reads only the venue's readings, so its own
/// contracts are pinned from inside the module. The integration tests reach it
/// through `submit`, which needs a whole stepped session; these cases state the
/// rules on their own.
#[cfg(test)]
mod drain_tests {
    #![allow(clippy::expect_used)]

    use std::collections::BTreeMap;

    use trading_core::intent::OrderTag;

    use super::{FillBaseline, FillReading, Venue, drain};

    /// A venue that answers one fixed list of readings.
    struct Readings(Vec<FillReading>);

    impl Venue for Readings {
        type Error = ();

        fn place(
            &mut self,
            _order: &trading_core::sizing::Planned,
        ) -> Result<OrderTag, Self::Error> {
            Err(())
        }

        fn cancel(&mut self, _tag: OrderTag) -> Result<(), Self::Error> {
            Err(())
        }

        fn work(&mut self, _tag: OrderTag) -> Option<trading_core::intent::Work> {
            None
        }

        fn readings(&mut self) -> Vec<FillReading> {
            std::mem::take(&mut self.0)
        }
    }

    fn reading(tag: OrderTag, filled: u64, average: Option<f64>) -> FillReading {
        FillReading {
            tag,
            filled,
            average,
        }
    }

    #[test]
    fn a_first_reading_becomes_the_baseline_and_books_nothing() {
        let tag = OrderTag::new(1);
        let mut baselines = BTreeMap::new();
        let mut venue = Readings(vec![reading(tag, 10, Some(5.0))]);

        let booked = drain(&mut baselines, &[tag], &mut venue);

        assert_eq!(booked, 0.0, "the first reading has no history to add to");
        assert_eq!(
            baselines.get(&tag).copied(),
            Some(FillBaseline {
                shares: 10,
                price: 5.0
            })
        );
    }

    #[test]
    fn a_second_reading_books_what_it_added() {
        let tag = OrderTag::new(1);
        let mut baselines = BTreeMap::from([(
            tag,
            FillBaseline {
                shares: 10,
                price: 5.0,
            },
        )]);
        // Ten shares at 5.00 is 50.00 booked, then twenty at 6.00 is 120.00, so
        // the reading adds 70.00. The rule is the difference in total notional,
        // not the marginal shares at the new price.
        let mut venue = Readings(vec![reading(tag, 20, Some(6.0))]);

        let booked = drain(&mut baselines, &[tag], &mut venue);

        assert!((booked - 70.0).abs() < 1e-12, "{booked}");
        assert_eq!(baselines.get(&tag).expect("a baseline").shares, 20);
    }

    #[test]
    fn a_tag_no_live_intent_holds_is_not_booked() {
        let mine = OrderTag::new(1);
        let other = OrderTag::new(2);
        let mut baselines = BTreeMap::new();
        let mut venue = Readings(vec![reading(other, 10, Some(5.0))]);

        let booked = drain(&mut baselines, &[mine], &mut venue);

        assert_eq!(booked, 0.0, "another intent's fill is not this session's");
        assert!(
            !baselines.contains_key(&other),
            "a baseline beside an unheld tag would be unwritable"
        );
    }

    #[test]
    fn a_reading_with_no_usable_price_books_nothing_and_keeps_the_baseline() {
        let tag = OrderTag::new(1);
        let before = FillBaseline {
            shares: 10,
            price: 5.0,
        };
        for average in [None, Some(f64::NAN), Some(-1.0)] {
            let mut baselines = BTreeMap::from([(tag, before)]);
            let mut venue = Readings(vec![reading(tag, 20, average)]);

            let booked = drain(&mut baselines, &[tag], &mut venue);

            assert_eq!(booked, 0.0, "{average:?} books nothing");
            assert_eq!(
                baselines.get(&tag).copied(),
                Some(before),
                "{average:?} leaves the baseline where the last good reading put it"
            );
        }
    }

    #[test]
    fn a_count_that_went_backwards_books_nothing_and_keeps_the_baseline() {
        let tag = OrderTag::new(1);
        let before = FillBaseline {
            shares: 20,
            price: 5.0,
        };
        let mut baselines = BTreeMap::from([(tag, before)]);
        let mut venue = Readings(vec![reading(tag, 10, Some(5.0))]);

        let booked = drain(&mut baselines, &[tag], &mut venue);

        assert_eq!(booked, 0.0, "a cumulative count cannot fall");
        assert_eq!(baselines.get(&tag).copied(), Some(before));
    }
}

#[cfg(test)]
mod drain_boundary_tests {
    #![allow(clippy::expect_used)]

    use std::collections::BTreeMap;

    use trading_core::intent::{OrderTag, Work};
    use trading_core::sizing::Planned;

    use super::{FillBaseline, FillReading, Venue, drain};

    struct Readings(Vec<FillReading>);

    impl Venue for Readings {
        type Error = ();

        fn place(&mut self, _order: &Planned) -> Result<OrderTag, Self::Error> {
            Err(())
        }

        fn cancel(&mut self, _tag: OrderTag) -> Result<(), Self::Error> {
            Err(())
        }

        fn work(&mut self, _tag: OrderTag) -> Option<Work> {
            None
        }

        fn readings(&mut self) -> Vec<FillReading> {
            std::mem::take(&mut self.0)
        }
    }

    fn reading(tag: OrderTag, filled: u64, average: Option<f64>) -> FillReading {
        FillReading {
            tag,
            filled,
            average,
        }
    }

    #[test]
    fn a_reading_of_the_same_count_is_not_a_count_that_went_backwards() {
        // The equality case of `filled < before.shares`. A count that repeats is
        // not one that fell, so the reading is accepted and books the price
        // improvement. A `<` that became `==` or `<=` would drop it instead.
        let tag = OrderTag::new(1);
        let before = FillBaseline {
            shares: 10,
            price: 5.0,
        };
        let mut baselines = BTreeMap::from([(tag, before)]);
        let mut venue = Readings(vec![reading(tag, 10, Some(8.0))]);

        let booked = drain(&mut baselines, &[tag], &mut venue);

        assert!(
            (booked - 30.0).abs() < 1e-12,
            "the price improvement: {booked}"
        );
        assert_eq!(
            baselines.get(&tag).copied(),
            Some(FillBaseline {
                shares: 10,
                price: 8.0
            }),
            "an equal count is accepted, so the baseline follows it"
        );
    }

    #[test]
    fn a_negative_notional_books_nothing_but_a_zero_one_is_accepted() {
        // A price that fell books a negative increment and is refused; a price
        // equal to the baseline's books exactly zero and is kept. Only the
        // disjunction refuses the first and accepts the second.
        let tag = OrderTag::new(1);
        let before = FillBaseline {
            shares: 10,
            price: 10.0,
        };

        let mut baselines = BTreeMap::from([(tag, before)]);
        let mut venue = Readings(vec![reading(tag, 20, Some(5.0))]);
        // 20 shares at 5.00 is 100.00 against a 100.00 baseline, so this is
        // zero rather than negative and is accepted.
        assert_eq!(
            drain(&mut baselines, &[tag], &mut venue),
            0.0,
            "the total is the same"
        );
        assert_eq!(
            baselines.get(&tag).copied().map(|moved| moved.shares),
            Some(20)
        );

        // 20 shares at 1.00 is 20.00 against 100.00, which is negative and is
        // refused with the baseline left where it was. The count rose, so the
        // backward-count guard above is not what refuses it.
        let mut baselines = BTreeMap::from([(tag, before)]);
        let mut venue = Readings(vec![reading(tag, 20, Some(1.0))]);
        assert_eq!(
            drain(&mut baselines, &[tag], &mut venue),
            0.0,
            "a negative notional books nothing"
        );
        assert_eq!(
            baselines.get(&tag).copied(),
            Some(before),
            "a refused reading does not move the baseline"
        );

        let mut baselines = BTreeMap::from([(tag, before)]);
        let mut venue = Readings(vec![reading(tag, 10, Some(10.0))]);
        assert_eq!(
            drain(&mut baselines, &[tag], &mut venue),
            0.0,
            "the same count at the same price adds nothing"
        );
        // A zero increment is accepted, so the baseline records the reading
        // even though it booked nothing. Only a negative increment is refused.
        assert_eq!(baselines.get(&tag).expect("a baseline").price, 10.0);
    }
}
