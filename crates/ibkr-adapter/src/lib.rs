//! IBKR's wire format, and nothing else.
//!
//! This is the only crate in the workspace that names `tws_api::proto`. It
//! translates in both directions between the wire and [`trading_core`]'s typed
//! model: inbound messages become an account snapshot, target weights, marks and
//! order state, and a planned order becomes a `proto::Order`.
//!
//! A field IBKR always sends is required: a missing one is an error, never a
//! default. A field IBKR documents as optional is `Option` in the parsed type, and
//! the site says why.
//!
//! # What stays here
//!
//! [`orders`] holds the parsing and order building, [`lifecycle`] maps IBKR's
//! order states onto [`trading_core::intent::Work`]. Nothing else belongs: a rule
//! about what to buy or how much is a [`trading_core`] rule and must not need
//! this crate to compile.

pub mod lifecycle;

pub use lifecycle::{tag_of, work_of, work_of_slot};

pub use orders::{
    AccountValues, Bar, Bracket, BracketError, OrderError, OrderOptions, Outbound, Protective, Tif,
    WireError, order, orders, parse_bar, parse_portfolio, parse_position,
};

mod orders;
