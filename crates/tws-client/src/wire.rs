//! Length-prefixed TWS frames.
//!
//! From server version 100 the body is prefixed by a four-byte big-endian
//! length. From server version 201 the body's first four bytes are the message
//! id, and an id at or above [`PROTO_OFFSET`] is a protobuf message whose real
//! id is that value minus the offset. The greeting before `StartApi` is the
//! one frame that is still text: `version\0time\0`.

use std::io::{Read, Write};

use tws_api::buffa::Message;
use tws_api::proto;

use crate::error::{Error, io_error};

/// Protobuf ids are the text ids plus this offset.
pub const PROTO_OFFSET: i32 = 200;

/// First server version whose `StartApi` and session messages are protobuf.
///
/// Below this the server still speaks the text encoding. This client does not.
pub const MIN_SERVER_VERSION: i32 = 213;

pub const MIN_CLIENT_VERSION: i32 = 100;

/// `UNIFIED_VERSION` in TWS API 10.50. The handshake advertises `v100..226`.
pub const MAX_CLIENT_VERSION: i32 = 226;

/// The official client's maximum frame body, 16 MiB minus one byte.
const MAX_FRAME: u32 = 0x00FF_FFFF;

/// Outbound place-order. Inbound order-status uses the same number.
pub const PLACE_ORDER: i32 = 3;
pub const ORDER_STATUS: i32 = 3;
/// Outbound cancel-order. Inbound error uses the same number.
pub const CANCEL_ORDER: i32 = 4;
pub const ERR_MSG: i32 = 4;
/// Inbound open order. The same number is the narrow request for this client
/// only; this client sends [`ALL_OPEN_ORDERS`] instead.
pub const OPEN_ORDERS: i32 = 5;
/// Every open order on the associated accounts, whichever client placed it.
pub const ALL_OPEN_ORDERS: i32 = 16;
/// Outbound account request. Inbound account value uses the same number.
pub const ACCOUNT_DATA: i32 = 6;
pub const PORTFOLIO_VALUE: i32 = 7;
pub const ACCOUNT_TIME: i32 = 8;
pub const NEXT_VALID_ID: i32 = 9;
pub const MANAGED_ACCOUNTS: i32 = 15;
pub const HISTORICAL_DATA: i32 = 17;
pub const HISTORICAL_REQUEST: i32 = 20;
pub const OPEN_ORDER_END: i32 = 53;
pub const ACCOUNT_END: i32 = 54;
/// Outbound position request. Inbound position uses the same number.
pub const POSITIONS: i32 = 61;
pub const POSITION_END: i32 = 62;
pub const CANCEL_POSITIONS: i32 = 64;
pub const START_API: i32 = 71;
pub const HISTORICAL_END: i32 = 108;

#[derive(Debug)]
pub enum Incoming {
    OrderStatus(proto::OrderStatus),
    Error(proto::ErrorMessage),
    OpenOrder(Box<proto::OpenOrder>),
    OpenOrderEnd,
    AccountValue(proto::AccountValue),
    Portfolio(Box<proto::PortfolioValue>),
    AccountTime,
    AccountEnd(Option<String>),
    NextValidId(proto::NextValidId),
    ManagedAccounts,
    Position(Box<proto::Position>),
    PositionEnd,
    Historical(proto::HistoricalData),
    HistoricalEnd(proto::HistoricalDataEnd),
}

impl Incoming {
    #[must_use]
    pub const fn id(&self) -> i32 {
        match self {
            Self::OrderStatus(_) => ORDER_STATUS,
            Self::Error(_) => ERR_MSG,
            Self::OpenOrder(_) => OPEN_ORDERS,
            Self::OpenOrderEnd => OPEN_ORDER_END,
            Self::AccountValue(_) => ACCOUNT_DATA,
            Self::Portfolio(_) => PORTFOLIO_VALUE,
            Self::AccountTime => ACCOUNT_TIME,
            Self::AccountEnd(_) => ACCOUNT_END,
            Self::NextValidId(_) => NEXT_VALID_ID,
            Self::ManagedAccounts => MANAGED_ACCOUNTS,
            Self::Position(_) => POSITIONS,
            Self::PositionEnd => POSITION_END,
            Self::Historical(_) => HISTORICAL_DATA,
            Self::HistoricalEnd(_) => HISTORICAL_END,
        }
    }
}

pub fn write_preamble<W: Write>(writer: &mut W) -> Result<(), Error> {
    let version = format!("v{MIN_CLIENT_VERSION}..{MAX_CLIENT_VERSION}");
    write_all(writer, b"API\0")?;
    let len = u32::try_from(version.len()).map_err(|_| Error::Frame)?;
    write_all(writer, &len.to_be_bytes())?;
    write_all(writer, version.as_bytes())?;
    writer.flush().map_err(|error| io_error(&error))
}

pub fn read_handshake<R: Read>(reader: &mut R) -> Result<(i32, String), Error> {
    let frame = read_frame(reader)?;
    if !frame.ends_with(&[0]) {
        return Err(Error::Handshake);
    }
    let text = std::str::from_utf8(&frame).map_err(|_| Error::Handshake)?;
    let mut fields = text.split('\0');
    let version = fields
        .next()
        .filter(|field| !field.is_empty())
        .ok_or(Error::Handshake)?;
    let time = fields
        .next()
        .filter(|field| !field.is_empty())
        .ok_or(Error::Handshake)?;
    let version = version.parse::<i32>().map_err(|_| Error::Handshake)?;
    if version < MIN_SERVER_VERSION {
        return Err(Error::ServerVersion { version });
    }
    Ok((version, time.to_owned()))
}

pub fn write_message<W: Write, M: Message>(
    writer: &mut W,
    id: i32,
    message: &M,
) -> Result<(), Error> {
    let payload = message.encode_to_vec();
    let wire_id = id.checked_add(PROTO_OFFSET).ok_or(Error::Frame)?;
    let payload_len = u32::try_from(payload.len()).map_err(|_| Error::Frame)?;
    let body = 4u32.checked_add(payload_len).ok_or(Error::Frame)?;
    if body > MAX_FRAME {
        return Err(Error::Frame);
    }
    write_all(writer, &body.to_be_bytes())?;
    write_all(writer, &wire_id.to_be_bytes())?;
    write_all(writer, &payload)?;
    writer.flush().map_err(|error| io_error(&error))
}

pub fn read_incoming<R: Read>(reader: &mut R) -> Result<Incoming, Error> {
    let frame = read_frame(reader)?;
    let (id, payload) = split_id(&frame)?;
    decode(id, payload)
}

/// Data-farm notices. They are not a request's result and not a failure of it.
#[must_use]
pub fn is_notice(msg: &proto::ErrorMessage) -> bool {
    msg.error_code
        .is_some_and(|code| (2100..2200).contains(&code))
}

#[must_use]
pub fn broker(msg: proto::ErrorMessage) -> Error {
    let Some(code) = msg.error_code else {
        return Error::Parse;
    };
    Error::Broker {
        code,
        message: msg.error_msg,
    }
}

fn write_all<W: Write>(writer: &mut W, bytes: &[u8]) -> Result<(), Error> {
    writer.write_all(bytes).map_err(|error| io_error(&error))
}

fn read_frame<R: Read>(reader: &mut R) -> Result<Vec<u8>, Error> {
    let mut len_bytes = [0u8; 4];
    reader
        .read_exact(&mut len_bytes)
        .map_err(|error| io_error(&error))?;
    let len = u32::from_be_bytes(len_bytes);
    if len == 0 || len > MAX_FRAME {
        return Err(Error::Frame);
    }
    let Ok(size) = usize::try_from(len) else {
        return Err(Error::Frame);
    };
    let mut body = vec![0u8; size];
    reader
        .read_exact(&mut body)
        .map_err(|error| io_error(&error))?;
    Ok(body)
}

const fn split_id(frame: &[u8]) -> Result<(i32, &[u8]), Error> {
    let Some((head, payload)) = frame.split_first_chunk::<4>() else {
        return Err(Error::Frame);
    };
    let wire_id = i32::from_be_bytes(*head);
    if wire_id < PROTO_OFFSET {
        return Err(Error::Parse);
    }
    Ok((wire_id - PROTO_OFFSET, payload))
}

fn decode(id: i32, payload: &[u8]) -> Result<Incoming, Error> {
    match id {
        ORDER_STATUS => Ok(Incoming::OrderStatus(decode_message(payload)?)),
        ERR_MSG => Ok(Incoming::Error(decode_message(payload)?)),
        OPEN_ORDERS => Ok(Incoming::OpenOrder(Box::new(decode_message(payload)?))),
        ACCOUNT_DATA => Ok(Incoming::AccountValue(decode_message(payload)?)),
        PORTFOLIO_VALUE => Ok(Incoming::Portfolio(Box::new(decode_message(payload)?))),
        ACCOUNT_TIME => {
            decode_message::<proto::AccountUpdateTime>(payload)?;
            Ok(Incoming::AccountTime)
        }
        NEXT_VALID_ID => Ok(Incoming::NextValidId(decode_message(payload)?)),
        MANAGED_ACCOUNTS => {
            decode_message::<proto::ManagedAccounts>(payload)?;
            Ok(Incoming::ManagedAccounts)
        }
        HISTORICAL_DATA => Ok(Incoming::Historical(decode_message(payload)?)),
        OPEN_ORDER_END => {
            decode_message::<proto::OpenOrdersEnd>(payload)?;
            Ok(Incoming::OpenOrderEnd)
        }
        ACCOUNT_END => {
            let msg = decode_message::<proto::AccountDataEnd>(payload)?;
            Ok(Incoming::AccountEnd(msg.account_name))
        }
        POSITIONS => Ok(Incoming::Position(Box::new(decode_message(payload)?))),
        POSITION_END => {
            decode_message::<proto::PositionEnd>(payload)?;
            Ok(Incoming::PositionEnd)
        }
        HISTORICAL_END => Ok(Incoming::HistoricalEnd(decode_message(payload)?)),
        _ => Err(Error::Unexpected { id }),
    }
}

fn decode_message<M: Message>(payload: &[u8]) -> Result<M, Error> {
    M::decode_from_slice(payload).map_err(|_| Error::Parse)
}
