use core::fmt;

use std::io::ErrorKind;

use ibkr_adapter::{AccountError, OrderError};
use order_lifecycle::ApplyError;
use trading_core::instrument::Instrument;

/// Why a session read or write stopped.
///
/// A variant here is the read's result. Nothing in the client fills a missing
/// field with a stand-in and continues.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    /// The TCP connection was not established.
    Connect(ErrorKind),
    /// A socket call failed for a reason other than a drop or a timeout.
    Io(ErrorKind),
    /// The peer closed the socket before the read reached its end marker.
    Dropped,
    /// The read or write exceeded the caller's timeout.
    Timeout,
    /// The length prefix was not a frame this client will accept.
    Frame,
    /// The frame was not a protobuf message of the kind its id names.
    Parse,
    /// The server's greeting did not carry a version and a time.
    Handshake,
    /// The server is older than the protobuf messages this client sends.
    ServerVersion {
        /// The version the server announced.
        version: i32,
    },
    /// A previous read failed, so this client will not answer another one.
    Closed,
    /// The account stream ended with no finite positive net liquidation.
    NetLiquidation,
    /// An account value had no currency, or the stream named two.
    Account(AccountError),
    /// A position or an order could not be confined to the account this read is for.
    AccountScope,
    /// A position, a portfolio line, or a bar failed to parse.
    Wire(ibkr_adapter::WireError),
    /// An order status failed to parse.
    Report(order_lifecycle::WireError),
    /// The broker sent an error instead of the read's end.
    Broker {
        /// The broker's error code.
        code: i32,
        /// The broker's text, when it sent one.
        message: Option<String>,
    },
    /// A message arrived that this read does not accept.
    Unexpected {
        /// The message id, with the protobuf offset removed.
        id: i32,
    },
    /// An id the protocol requires was absent, or place ran out of ids.
    OrderId,
    /// The lifecycle reducer refused the report.
    Lifecycle(ApplyError),
    /// [`ibkr_adapter::order`] refused the caller's order.
    Order(OrderError),
    /// The contract named no symbol.
    Symbol,
    /// The contract's symbol is not the planned instrument.
    Instrument,
    /// A share count was absent or not a finite non-negative number.
    Quantity,
    /// An open order named an action other than buy or sell.
    Action,
    /// A response named a different request than the one in flight.
    RequestId,
    /// A bar did not carry a date this client can order.
    BarDate,
    /// The bar dates are not oldest first.
    BarOrder,
    /// A portfolio mark was not a finite positive price, or it disagreed.
    Mark {
        /// The instrument whose mark failed.
        instrument: Instrument,
    },
    /// Two reports named different quantities for one instrument.
    Position {
        /// The instrument whose quantity disagreed.
        instrument: Instrument,
    },
    /// A daily-bar request was made with an empty duration.
    Duration,
    /// The account read returned no total cash value.
    Cash,
    /// The caller asked this client to cancel, which it has no call for.
    ///
    /// The wire message exists. Sending it without a status read, an ack, and a
    /// lifecycle transition is a second protocol, so this client refuses rather
    /// than half-cancelling an order.
    NoCancel,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(kind) => write!(f, "could not connect ({kind:?})"),
            Self::Io(kind) => write!(f, "socket error ({kind:?})"),
            Self::Dropped => f.write_str("connection closed before the read finished"),
            Self::Timeout => f.write_str("the read timed out"),
            Self::Frame => f.write_str("frame length is not a message"),
            Self::Parse => f.write_str("message could not be parsed"),
            Self::Handshake => f.write_str("handshake did not carry a server version and a time"),
            Self::ServerVersion { version } => {
                write!(f, "server version {version} does not speak these messages")
            }
            Self::Closed => f.write_str("the session already failed a read"),
            Self::NetLiquidation => {
                f.write_str("account read has no finite positive net liquidation")
            }
            Self::Account(error) => write!(f, "{error}"),
            Self::AccountScope => f.write_str("the read is not confined to one account"),
            Self::Wire(error) => write!(f, "{error}"),
            Self::Report(error) => write!(f, "{error}"),
            Self::Broker {
                code,
                message: Some(message),
            } => {
                write!(f, "broker error {code}: {message}")
            }
            Self::Broker {
                code,
                message: None,
            } => write!(f, "broker error {code}"),
            Self::Unexpected { id } => write!(f, "message {id} is not part of this read"),
            Self::OrderId => f.write_str("message has no order id"),
            Self::Lifecycle(error) => write!(f, "{error}"),
            Self::Order(error) => write!(f, "{error}"),
            Self::Symbol => f.write_str("contract has no symbol"),
            Self::Instrument => f.write_str("contract does not name the instrument"),
            Self::Quantity => f.write_str("quantity is not a finite share count"),
            Self::Action => f.write_str("order has no buy or sell action"),
            Self::RequestId => f.write_str("response does not name this request"),
            Self::BarDate => f.write_str("bar has no usable date"),
            Self::BarOrder => f.write_str("bars are not oldest first"),
            Self::Mark { instrument } => {
                write!(f, "portfolio mark for {instrument} is not usable")
            }
            Self::Position { instrument } => {
                write!(f, "position in {instrument} was reported twice")
            }
            Self::Duration => f.write_str("daily bars need a duration"),
            Self::Cash => f.write_str("account read has no total cash value"),
            Self::NoCancel => f.write_str("this client has no cancel call"),
        }
    }
}

impl core::error::Error for Error {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Account(error) => Some(error),
            Self::Wire(error) => Some(error),
            Self::Report(error) => Some(error),
            Self::Lifecycle(error) => Some(error),
            Self::Order(error) => Some(error),
            _ => None,
        }
    }
}

pub fn io_error(error: &std::io::Error) -> Error {
    match error.kind() {
        ErrorKind::UnexpectedEof
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::BrokenPipe => Error::Dropped,
        ErrorKind::TimedOut | ErrorKind::WouldBlock => Error::Timeout,
        kind => Error::Io(kind),
    }
}
