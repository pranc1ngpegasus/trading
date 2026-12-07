//! The approval, held in the same file as the orders it covers.
//!
//! The write happens before a person decides: [`Unsent::pending`] is the batch
//! a step leaves in the file, and holding the step open until someone answers
//! would freeze the session index. Nothing is released until [`decide`] turns
//! `pending` into `approved`.
//!
//! Silence is not approval. A batch still `pending`, and a decision of
//! [`Decision::Undecided`], release nothing, so a restart does not turn an
//! unanswered session into a send. An approval names the session index and the
//! order list the person reviewed, and [`decide`] refuses one that names a
//! different session or a different list. The compare is the side, the symbol,
//! and the quantity bits. A rejection writes `rejected` into the same file and
//! leaves the session stepped, so the next session may still run.

use std::fmt;

use machine::Report;

use crate::{Approval, Loaded, Unsent, UnsentOrder};

/// What a person said about the orders the last session left in the file.
///
/// A decision that names an index names the session the person was looking
/// at. [`decide`] compares it with the file, so a review of an older session
/// cannot release newer orders.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    /// Nobody has answered. The batch stays held.
    Undecided,
    /// Accept the batch at `index`, if `orders` is the list the file holds.
    Approve {
        /// Session index the person reviewed.
        index: u32,
        /// Orders the person reviewed, in the file's order.
        orders: Vec<UnsentOrder>,
    },
    /// Refuse the batch at `index`. Nothing is sent.
    Reject {
        /// Session index the person reviewed.
        index: u32,
    },
}

/// Why a decision was refused.
///
/// On every variant nothing is sent and the file is left as it was.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The decision named a session the file does not hold.
    Index {
        /// Session index in the file. [`None`] before the first session.
        file: Option<u32>,
        /// Session index the decision named.
        named: u32,
    },
    /// The decision named an order list the file does not hold.
    Orders,
    /// The file's batch is not [`Approval::Pending`], so this decision does
    /// not apply to it.
    Decided,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Index { file: None, named } => {
                write!(formatter, "decision names session {named}, none has run")
            }
            Self::Index {
                file: Some(file),
                named,
            } => write!(
                formatter,
                "decision names session {named}, the file holds session {file}"
            ),
            Self::Orders => formatter.write_str("decision names orders the file does not hold"),
            Self::Decided => formatter.write_str("the batch is no longer pending"),
        }
    }
}

impl std::error::Error for Error {}

impl Unsent {
    /// The batch a step leaves in the file, before a person decides.
    ///
    /// An empty list has nothing to approve, so it lands [`Approval::None`]
    /// and no decision is asked for. The refusal list is not carried: only an
    /// order the machine approved may reach the submit.
    #[must_use]
    pub fn pending(report: &Report) -> Self {
        let orders: Vec<UnsentOrder> = report
            .orders
            .iter()
            .map(|order| UnsentOrder {
                instrument: order.instrument.clone(),
                side: order.side,
                quantity: order.quantity,
            })
            .collect();
        let approval = if orders.is_empty() {
            Approval::None
        } else {
            Approval::Pending
        };
        Self {
            reason: Some(report.decision.reason),
            orders,
            approval,
        }
    }

    /// The orders a submit may send.
    ///
    /// Only an approved batch releases any, so a caller that walks this slice
    /// cannot send one that is pending, refused, or absent.
    #[must_use]
    pub fn released(&self) -> &[UnsentOrder] {
        if self.approval == Approval::Approved {
            self.orders.as_slice()
        } else {
            &[]
        }
    }
}

/// Apply `decision` to the record [`load`](crate::load) returned, without
/// writing it.
///
/// The returned [`Unsent`] is what the caller saves under the next rename of
/// the same file, so the approval and the machine state cannot be split. An
/// empty batch has no orders to compare, so it stays [`Approval::None`].
///
/// # Errors
///
/// [`Error::Decided`] when the file's batch is not pending, [`Error::Index`]
/// when the decision names a session other than the file's, and
/// [`Error::Orders`] when an approval names a list other than the file's. The
/// file is not written and nothing is released on any of them.
pub fn decide(loaded: &Loaded, decision: Decision) -> Result<Unsent, Error> {
    let unsent = &loaded.unsent;
    let (named, offered) = match decision {
        Decision::Undecided => return Ok(unsent.clone()),
        Decision::Approve { index, orders } => (index, Some(orders)),
        Decision::Reject { index } => (index, None),
    };
    if matches!(unsent.approval, Approval::Approved | Approval::Rejected) {
        return Err(Error::Decided);
    }
    let file = loaded.machine.export().index;
    if file != Some(named) {
        return Err(Error::Index { file, named });
    }
    if unsent.approval == Approval::None {
        return Ok(unsent.clone());
    }
    let approval = match offered {
        Some(orders) if !same_orders(&unsent.orders, &orders) => return Err(Error::Orders),
        Some(_) => Approval::Approved,
        None => Approval::Rejected,
    };
    Ok(Unsent {
        approval,
        ..unsent.clone()
    })
}

/// The compare the approval is held to: side, symbol, and quantity bits.
///
/// Bits rather than `f64` equality, so a quantity that differs below the
/// printed decimal still fails the compare.
fn same_orders(file: &[UnsentOrder], offered: &[UnsentOrder]) -> bool {
    file.len() == offered.len()
        && file.iter().zip(offered).all(|(held, offered)| {
            held.side == offered.side
                && held.instrument == offered.instrument
                && held.quantity.to_bits() == offered.quantity.to_bits()
        })
}
