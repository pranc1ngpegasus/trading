//! Target weights from closes.
//!
//! This crate sits in front of `trading-core`. The core decides whether a
//! session trades a book and how the orders are sized. It does not decide
//! what the book wants. That decision is here, and it is a function of closes
//! and an admitted coefficient set.
//!
//! A model does not pick a side and does not pick a weight. It may propose a
//! [`SignalParams`]. [`admit`] returns it as an [`Admitted`] only when every
//! coefficient is inside the box compiled into [`params`]. Anything else is
//! an error, and the caller keeps the set it already had. With no admitted
//! proposal the set is [`Admitted::standard`].
//!
//! The rule is long-only time-series momentum, sized by inverse volatility.
//! A name with a bad price, a short history, or a zero-variance window is
//! flat, and a previous long on that name is cleared. The book is then scaled
//! so its gross is at most the admitted cap. The cap itself cannot exceed
//! half of NAV, and that limit is not a coefficient.
//!
//! # What this does not claim
//!
//! The sign of past momentum is a hypothesis. It is allowed to be wrong.
//! Nothing here is a proof that the book makes money. The inequalities are
//! about size: no shorts, no single name above its cap, no book above its
//! gross cap.

mod momentum;
pub mod params;

pub use momentum::{Assessment, Fault, Regime, allocate, assess, replay};
pub use params::{Admitted, ParamError, SignalParams, admit};
