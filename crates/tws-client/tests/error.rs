//! One test per rendered message, one per `source` arm.
//!
//! The variants that wrap another crate's error are built from a real instance
//! of it, so the text and the source are the wrapped error's own.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::io::ErrorKind;

use ibkr_adapter::{AccountError, OrderError, WireError as AdapterWire};
use order_lifecycle::{ApplyError, WireError as LifecycleWire};
use trading_core::instrument::Instrument;
use trading_core::intent::OrderTag;
use tws_client::Error;

fn message(error: &(impl core::fmt::Display + ?Sized)) -> String {
    format!("{error}")
}

fn source(error: &Error) -> Option<&(dyn core::error::Error + 'static)> {
    core::error::Error::source(error)
}

fn missing_currency() -> AccountError {
    AccountError::MissingCurrency {
        tag: "NetLiquidation".to_owned(),
    }
}

const fn adapter_wire() -> AdapterWire {
    AdapterWire::MissingSymbol
}

const fn lifecycle_wire() -> LifecycleWire {
    LifecycleWire::MissingOrderId
}

fn instrument() -> Instrument {
    Instrument::new("AAPL")
}

#[test]
#[allow(clippy::too_many_lines)]
fn every_variant_renders_the_text_its_site_writes() {
    let cases: Vec<(Error, String)> = vec![
        (
            Error::Connect(ErrorKind::ConnectionRefused),
            "could not connect (ConnectionRefused)".to_owned(),
        ),
        (
            Error::Io(ErrorKind::PermissionDenied),
            "socket error (PermissionDenied)".to_owned(),
        ),
        (
            Error::Dropped,
            "connection closed before the read finished".to_owned(),
        ),
        (Error::Timeout, "the read timed out".to_owned()),
        (Error::Frame, "frame length is not a message".to_owned()),
        (Error::Parse, "message could not be parsed".to_owned()),
        (
            Error::Handshake,
            "handshake did not carry a server version and a time".to_owned(),
        ),
        (
            Error::ServerVersion { version: 200 },
            "server version 200 does not speak these messages".to_owned(),
        ),
        (
            Error::Closed,
            "the session already failed a read".to_owned(),
        ),
        (
            Error::NetLiquidation,
            "account read has no finite positive net liquidation".to_owned(),
        ),
        (
            Error::Account(missing_currency()),
            "NetLiquidation has no currency".to_owned(),
        ),
        (
            Error::AccountScope,
            "the read is not confined to one account".to_owned(),
        ),
        (
            Error::Wire(adapter_wire()),
            "contract has no symbol".to_owned(),
        ),
        (
            Error::Report(lifecycle_wire()),
            "message has no order id".to_owned(),
        ),
        (
            Error::Broker {
                code: 504,
                message: Some("Not connected".to_owned()),
            },
            "broker error 504: Not connected".to_owned(),
        ),
        (
            Error::Broker {
                code: 504,
                message: None,
            },
            "broker error 504".to_owned(),
        ),
        (
            Error::Unexpected { id: 1 },
            "message 1 is not part of this read".to_owned(),
        ),
        (Error::OrderId, "message has no order id".to_owned()),
        (
            Error::Lifecycle(ApplyError::AlreadyDone),
            "order already finished".to_owned(),
        ),
        (
            Error::Order(OrderError::Instrument),
            "order has no instrument".to_owned(),
        ),
        (Error::Symbol, "contract has no symbol".to_owned()),
        (
            Error::Instrument,
            "contract does not name the instrument".to_owned(),
        ),
        (
            Error::Quantity,
            "quantity is not a finite share count".to_owned(),
        ),
        (Error::Action, "order has no buy or sell action".to_owned()),
        (
            Error::RequestId,
            "response does not name this request".to_owned(),
        ),
        (Error::BarDate, "bar has no usable date".to_owned()),
        (Error::BarOrder, "bars are not oldest first".to_owned()),
        (
            Error::Mark {
                instrument: instrument(),
            },
            "portfolio mark for AAPL is not usable".to_owned(),
        ),
        (
            Error::Position {
                instrument: instrument(),
            },
            "position in AAPL was reported twice".to_owned(),
        ),
        (Error::Duration, "daily bars need a duration".to_owned()),
        (
            Error::Cash,
            "account read has no total cash value".to_owned(),
        ),
        (
            Error::TagRange {
                tag: OrderTag::new(9),
            },
            "tag 9 is outside the order-id range".to_owned(),
        ),
        (
            Error::NotCancelled,
            "order did not end cancelled".to_owned(),
        ),
    ];
    for (error, text) in cases {
        assert_eq!(message(&error), text, "{error:?}");
    }
}

#[test]
fn the_five_wrapping_variants_are_the_sources() {
    let cases: Vec<Error> = vec![
        Error::Account(missing_currency()),
        Error::Wire(adapter_wire()),
        Error::Report(lifecycle_wire()),
        Error::Lifecycle(ApplyError::AlreadyDone),
        Error::Order(OrderError::Instrument),
    ];
    for error in cases {
        assert!(source(&error).is_some(), "{error:?}");
    }
    assert_eq!(
        message(source(&Error::Account(missing_currency())).unwrap()),
        message(&Error::Account(missing_currency()))
    );
    assert_eq!(
        message(source(&Error::Wire(adapter_wire())).unwrap()),
        message(&Error::Wire(adapter_wire()))
    );
    assert_eq!(
        message(source(&Error::Report(lifecycle_wire())).unwrap()),
        message(&Error::Report(lifecycle_wire()))
    );
    assert_eq!(
        message(source(&Error::Lifecycle(ApplyError::AlreadyDone)).unwrap()),
        message(&Error::Lifecycle(ApplyError::AlreadyDone))
    );
    assert_eq!(
        message(source(&Error::Order(OrderError::Instrument)).unwrap()),
        message(&Error::Order(OrderError::Instrument))
    );
}

#[test]
fn every_other_variant_has_no_source() {
    let cases = [
        Error::Connect(ErrorKind::TimedOut),
        Error::Io(ErrorKind::Other),
        Error::Dropped,
        Error::Timeout,
        Error::Frame,
        Error::Parse,
        Error::Handshake,
        Error::ServerVersion { version: 213 },
        Error::Closed,
        Error::NetLiquidation,
        Error::AccountScope,
        Error::Broker {
            code: 1,
            message: None,
        },
        Error::Unexpected { id: 1 },
        Error::OrderId,
        Error::Symbol,
        Error::Instrument,
        Error::Quantity,
        Error::Action,
        Error::RequestId,
        Error::BarDate,
        Error::BarOrder,
        Error::Mark {
            instrument: instrument(),
        },
        Error::Position {
            instrument: instrument(),
        },
        Error::Duration,
        Error::Cash,
        Error::TagRange {
            tag: OrderTag::new(9),
        },
        Error::NotCancelled,
    ];
    for error in cases {
        assert!(source(&error).is_none(), "{error:?}");
    }
}
