//! The shell's checks before a session is applied, and the proposal file.
//!
//! The machine trusts the [`trading_core::Session`] and the numbers it is
//! given. [`next_session`] turns a close date into that session, and
//! [`same_currency`] requires every mark, bar, and cash figure to carry the
//! account currency. A currency error means the caller does not build a
//! `StepRequest`. Neither check opens a socket or names a venue. Reading an
//! account, sizing an order, and the approval decision are not here.
//!
//! The model's only product is a [`SignalParams`]. It is not on the session
//! path. This crate parses the file and calls [`offer_proposal`]. It does not
//! choose the coefficients, it does not open a socket, and it does not name a
//! model SDK.
//!
//! A missing file is not an error. [`read_proposal`] returns `Ok(None)`, and
//! [`offer_proposal`] does not call `offer`. A file that does not parse, a
//! file that cannot be read, and a proposal `offer` rejects all leave the
//! coefficients already in force. The caller still runs the session.
//!
//! # File
//!
//! One `name = value` line per coefficient, in any order:
//!
//! - `slow_lookback`, `fast_lookback`, `vol_lookback` are whole numbers
//! - `z_enter`, `z_exit`, `target_vol`, `max_weight`, `gross_cap` are decimals
//!
//! A blank line is not a coefficient. A missing key, an unknown key, a
//! duplicate key, or a value that is not that coefficient's number is a
//! [`ParseError`]. `NaN` and the infinities parse. They are not a second box:
//! [`machine::Machine::offer`] is the only admission, and it rejects a
//! non-finite float with the bound the float belongs to.
//!
//! The loop reads the file once. It does not wait for a writer to finish, so
//! a half-written file fails the parse and the previous coefficients stay.

mod clock;
mod currency;
mod proposal;

pub use clock::{Error as ClockError, next_session};
pub use currency::{Error as CurrencyError, FigureKind, Figures, same_currency};
pub use proposal::{
    ParseError, ProposalFate, ReadError, offer_proposal, parse_proposal, read_proposal,
};
pub use signal::{ParamError, SignalParams};
