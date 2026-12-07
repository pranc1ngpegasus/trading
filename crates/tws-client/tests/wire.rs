//! The frame layer, driven with an in-memory reader and writer.
//!
//! `read_frame`, `split_id`, `decode`, `decode_message`, and `write_all` are
//! private, so each is reached through the public function that calls it.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::io::Cursor;

use tws_api::buffa::Message;
use tws_api::proto;
use tws_client::Error;
use tws_client::wire::{
    Incoming, MAX_CLIENT_VERSION, MIN_CLIENT_VERSION, MIN_SERVER_VERSION, PROTO_OFFSET,
    read_handshake, read_incoming, write_message, write_preamble,
};

const TIME: &str = "20261207 07:00:00 EST";

/// `MAX_FRAME` in `wire.rs`: 16 MiB minus one byte, the official client's
/// maximum frame body (the four-byte id plus the protobuf payload).
const MAX_FRAME: usize = 0x00FF_FFFF;

fn greeting(version: i32) -> Vec<u8> {
    let text = format!("{version}\0{TIME}\0");
    let mut out = Vec::new();
    let len = u32::try_from(text.len()).unwrap();
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    out
}

fn frame(id: i32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let len = u32::try_from(payload.len() + 4).unwrap();
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&(id + PROTO_OFFSET).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn length_prefix(len: usize) -> [u8; 4] {
    u32::try_from(len).unwrap().to_be_bytes()
}

/// A message whose encoded payload is exactly `payload_len` bytes.
///
/// `error_msg` is field 4, so its bytes cost one tag byte, a varint length, and
/// the text itself.
fn message_of_payload(payload_len: usize) -> proto::ErrorMessage {
    let mut text = payload_len;
    loop {
        let message = proto::ErrorMessage {
            error_msg: Some("x".repeat(text)),
            ..proto::ErrorMessage::default()
        };
        let len = message.encode_to_vec().len();
        if len == payload_len {
            return message;
        }
        text -= len.saturating_sub(payload_len);
    }
}

#[test]
fn a_handshake_at_the_minimum_server_version_is_accepted() {
    let mut reader = Cursor::new(greeting(MIN_SERVER_VERSION));
    assert_eq!(
        read_handshake(&mut reader).expect("handshake"),
        (MIN_SERVER_VERSION, TIME.to_owned())
    );
}

#[test]
fn a_server_one_version_below_the_floor_is_refused() {
    let mut reader = Cursor::new(greeting(MIN_SERVER_VERSION - 1));
    assert_eq!(
        read_handshake(&mut reader).expect_err("old server"),
        Error::ServerVersion {
            version: MIN_SERVER_VERSION - 1,
        }
    );
}

#[test]
fn a_handshake_with_no_version_field_is_refused() {
    let text = format!("\0{TIME}\0");
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&length_prefix(text.len()));
    bytes.extend_from_slice(text.as_bytes());
    assert_eq!(
        read_handshake(&mut Cursor::new(bytes)).expect_err("no version"),
        Error::Handshake
    );
}

#[test]
fn a_handshake_with_no_time_field_is_refused() {
    let text = format!("{MIN_SERVER_VERSION}\0\0");
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&length_prefix(text.len()));
    bytes.extend_from_slice(text.as_bytes());
    assert_eq!(
        read_handshake(&mut Cursor::new(bytes)).expect_err("no time"),
        Error::Handshake
    );
}

#[test]
fn the_preamble_bytes_are_the_version_range() {
    let mut out = Vec::new();
    write_preamble(&mut out).expect("preamble");
    let mut expected = Vec::new();
    expected.extend_from_slice(b"API\0");
    expected.extend_from_slice(&length_prefix(9));
    expected.extend_from_slice(b"v100..226");
    assert_eq!(out, expected);
    assert_eq!(
        format!("v{MIN_CLIENT_VERSION}..{MAX_CLIENT_VERSION}"),
        "v100..226"
    );
}

#[test]
fn a_written_message_carries_its_length_id_and_payload() {
    let message = proto::NextValidId {
        order_id: Some(7),
        ..proto::NextValidId::default()
    };
    let mut out = Vec::new();
    write_message(&mut out, 9, &message).expect("write");
    let mut expected = Vec::new();
    expected.extend_from_slice(&length_prefix(6));
    expected.extend_from_slice(&(9 + PROTO_OFFSET).to_be_bytes());
    expected.extend_from_slice(&[0x08, 0x07]);
    assert_eq!(out, expected);
}

#[test]
fn a_body_of_exactly_the_frame_maximum_is_written() {
    let message = message_of_payload(MAX_FRAME - 4);
    let mut out = Vec::new();
    write_message(&mut out, 9, &message).expect("write");
    assert_eq!(out.len(), MAX_FRAME + 4);
    assert_eq!(out[..4], length_prefix(MAX_FRAME));
    assert_eq!(out[4..8], (9 + PROTO_OFFSET).to_be_bytes());
}

#[test]
fn a_body_one_byte_over_the_frame_maximum_is_refused() {
    let message = message_of_payload(MAX_FRAME - 3);
    let mut out = Vec::new();
    assert_eq!(
        write_message(&mut out, 9, &message).expect_err("too long"),
        Error::Frame
    );
    assert_eq!(out, [] as [u8; 0]);
}

#[test]
fn a_zero_length_frame_is_refused() {
    assert_eq!(
        read_handshake(&mut Cursor::new(length_prefix(0))).expect_err("empty frame"),
        Error::Frame
    );
}

#[test]
fn a_frame_of_exactly_the_maximum_length_is_read() {
    let head = format!("{MIN_SERVER_VERSION}\0{TIME}\0");
    let mut text = Vec::with_capacity(MAX_FRAME);
    text.extend_from_slice(head.as_bytes());
    text.resize(MAX_FRAME - 1, b'x');
    text.push(0);
    let mut bytes = Vec::with_capacity(MAX_FRAME + 4);
    bytes.extend_from_slice(&length_prefix(MAX_FRAME));
    bytes.extend_from_slice(&text);
    assert_eq!(
        read_handshake(&mut Cursor::new(bytes)).expect("handshake"),
        (MIN_SERVER_VERSION, TIME.to_owned())
    );
}

#[test]
fn a_frame_one_byte_over_the_maximum_length_is_refused() {
    let bytes = length_prefix(MAX_FRAME + 1);
    assert_eq!(
        read_handshake(&mut Cursor::new(bytes)).expect_err("too long"),
        Error::Frame
    );
}

#[test]
fn a_wire_id_of_exactly_the_proto_offset_reaches_the_decoder() {
    let payload = proto::OrderStatus {
        order_id: Some(7),
        ..proto::OrderStatus::default()
    }
    .encode_to_vec();
    let mut body = Vec::new();
    body.extend_from_slice(&PROTO_OFFSET.to_be_bytes());
    body.extend_from_slice(&payload);
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&length_prefix(body.len()));
    bytes.extend_from_slice(&body);
    // The id is zero, which no read accepts: the frame layer kept it and the
    // decoder refused it. One byte lower is a parse error instead.
    assert_eq!(
        read_incoming(&mut Cursor::new(bytes)).expect_err("id zero"),
        Error::Unexpected { id: 0 }
    );
}

#[test]
fn a_wire_id_below_the_proto_offset_is_refused() {
    let mut body = Vec::new();
    body.extend_from_slice(&(PROTO_OFFSET - 1).to_be_bytes());
    body.extend_from_slice(&[0x08, 0x07]);
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&length_prefix(body.len()));
    bytes.extend_from_slice(&body);
    assert_eq!(
        read_incoming(&mut Cursor::new(bytes)).expect_err("text id"),
        Error::Parse
    );
}

#[test]
fn a_body_shorter_than_a_wire_id_has_none() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&length_prefix(3));
    bytes.extend_from_slice(&[0x00, 0x00, 0x00]);
    assert_eq!(
        read_incoming(&mut Cursor::new(bytes)).expect_err("no id"),
        Error::Frame
    );
}

#[test]
fn an_id_no_read_accepts_is_unexpected() {
    // 1 is `ids` on the wire and belongs to no inbound message here.
    let mut reader = Cursor::new(frame(1, &[0x08, 0x07]));
    assert_eq!(
        read_incoming(&mut reader).expect_err("unknown id"),
        Error::Unexpected { id: 1 }
    );
}

#[test]
fn a_payload_that_is_not_the_named_message_is_a_parse_error() {
    let mut reader = Cursor::new(frame(3, &[0xff, 0xff, 0xff]));
    assert_eq!(read_incoming(&mut reader).expect_err("parse"), Error::Parse);
}

#[test]
fn each_incoming_variant_names_the_wire_id_it_arrived_on() {
    let cases: [(Incoming, i32); 14] = [
        (Incoming::OrderStatus(proto::OrderStatus::default()), 3),
        (Incoming::Error(proto::ErrorMessage::default()), 4),
        (Incoming::OpenOrder(Box::default()), 5),
        (Incoming::OpenOrderEnd, 53),
        (Incoming::AccountValue(proto::AccountValue::default()), 6),
        (Incoming::Portfolio(Box::default()), 7),
        (Incoming::AccountTime, 8),
        (Incoming::AccountEnd(None), 54),
        (Incoming::NextValidId(proto::NextValidId::default()), 9),
        (Incoming::ManagedAccounts, 15),
        (Incoming::Position(Box::default()), 61),
        (Incoming::PositionEnd, 62),
        (Incoming::Historical(proto::HistoricalData::default()), 17),
        (
            Incoming::HistoricalEnd(proto::HistoricalDataEnd::default()),
            108,
        ),
    ];
    for (incoming, id) in cases {
        assert_eq!(incoming.id(), id, "{incoming:?}");
    }
}

#[test]
fn every_message_id_decodes_to_its_variant() {
    let payloads: [(i32, Vec<u8>); 14] = [
        (
            3,
            proto::OrderStatus {
                order_id: Some(1),
                ..proto::OrderStatus::default()
            }
            .encode_to_vec(),
        ),
        (
            4,
            proto::ErrorMessage {
                error_code: Some(504),
                ..proto::ErrorMessage::default()
            }
            .encode_to_vec(),
        ),
        (5, proto::OpenOrder::default().encode_to_vec()),
        (
            6,
            proto::AccountValue {
                key: Some("NetLiquidation".into()),
                ..proto::AccountValue::default()
            }
            .encode_to_vec(),
        ),
        (7, proto::PortfolioValue::default().encode_to_vec()),
        (
            8,
            proto::AccountUpdateTime {
                time_stamp: Some("07:00".into()),
                ..proto::AccountUpdateTime::default()
            }
            .encode_to_vec(),
        ),
        (
            9,
            proto::NextValidId {
                order_id: Some(7),
                ..proto::NextValidId::default()
            }
            .encode_to_vec(),
        ),
        (
            15,
            proto::ManagedAccounts {
                accounts_list: Some("DU123".into()),
                ..proto::ManagedAccounts::default()
            }
            .encode_to_vec(),
        ),
        (
            17,
            proto::HistoricalData {
                req_id: Some(1),
                ..proto::HistoricalData::default()
            }
            .encode_to_vec(),
        ),
        (53, proto::OpenOrdersEnd::default().encode_to_vec()),
        (
            54,
            proto::AccountDataEnd {
                account_name: Some("A".into()),
                ..proto::AccountDataEnd::default()
            }
            .encode_to_vec(),
        ),
        (61, proto::Position::default().encode_to_vec()),
        (62, proto::PositionEnd::default().encode_to_vec()),
        (
            108,
            proto::HistoricalDataEnd {
                req_id: Some(1),
                ..proto::HistoricalDataEnd::default()
            }
            .encode_to_vec(),
        ),
    ];
    for (id, payload) in payloads {
        let mut reader = Cursor::new(frame(id, &payload));
        let incoming = read_incoming(&mut reader).expect("decode");
        assert_eq!(incoming.id(), id, "{incoming:?}");
    }
}

#[test]
fn the_account_end_carries_the_account_name_on_the_wire() {
    let payload = proto::AccountDataEnd {
        account_name: Some("DU123".into()),
        ..proto::AccountDataEnd::default()
    }
    .encode_to_vec();
    let mut reader = Cursor::new(frame(54, &payload));
    match read_incoming(&mut reader).expect("decode") {
        Incoming::AccountEnd(name) => assert_eq!(name.as_deref(), Some("DU123")),
        other => panic!("{other:?}"),
    }
}
