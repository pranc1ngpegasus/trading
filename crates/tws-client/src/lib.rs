//! One session with TWS or Gateway.
//!
//! The socket lives here. [`ibkr_adapter`] parses account, position, portfolio,
//! and bar messages, and builds an order from a plan the caller already made.
//! [`order_lifecycle`] reduces the status messages that come back. This crate
//! does not choose a side, a quantity, or a weight, and it does not retry an
//! order. A cancel it sends only reports success once the lifecycle says the
//! order ended cancelled.
//!
//! A dropped connection, a timeout, or a message that does not parse fails the
//! read. Positions from another account are not mixed into this account's
//! values. Open orders are requested for every client; an empty list is
//! returned only when that request ends with no orders. A row with nothing left
//! to fill is not an open order, so it is left out. An order on this account
//! with no remaining quantity at all fails the read and closes the session, so
//! a later place does not run.
//!
//! What to request, whether to send, and the session index belong to the caller.

mod client;
mod error;
// Hidden: public so the crate's integration tests can drive each frame
// function, not part of the crate's API.
#[doc(hidden)]
pub mod wire;

pub use client::{Account, Client, DailyBars, Mark, Session, StatusUpdate, WorkingOrder};
pub use error::Error;
pub use order_lifecycle::StatusFill;
