//! One session with TWS or Gateway.
//!
//! The socket lives here. [`ibkr_adapter`] parses account, position, portfolio,
//! and bar messages, and builds an order from a plan the caller already made.
//! [`order_lifecycle`] reduces the status messages that come back. This crate
//! does not choose a side, a quantity, or a weight, and it does not retry or
//! cancel.
//!
//! A dropped connection, a timeout, or a message that does not parse fails the
//! read. An empty open-order list is returned only when the broker sends the
//! end marker and no orders. A failed read closes the session, so a later call
//! cannot answer that failure with an empty book.
//!
//! What to request, whether to send, and the session index belong to the caller.

mod client;
mod error;
mod wire;

pub use client::{Account, Client, DailyBars, Session, StatusUpdate, WorkingOrder};
pub use error::Error;
