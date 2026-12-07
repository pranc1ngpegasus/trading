//! Recorded TWS frames. Nothing here opens a socket.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::cell::RefCell;
use std::io::{self, Cursor, Read, Write};
use std::rc::Rc;

use ibkr_adapter::{OrderOptions, Outbound, Tif, order, tag_of};
use order_lifecycle::{Applied, ApplyError, OrderId, Phase as OrderPhase};
use trading_core::instrument::Instrument;
use trading_core::intent::{OrderTag, Work};
use trading_core::sizing::{Phase, Planned, Side};
use tws_api::buffa::Message;
use tws_api::proto;
use tws_client::{Client, Error};

const TIME: &str = "20261207 07:00:00 EST";
const PROTO_OFFSET: i32 = 200;

#[derive(Debug)]
struct Script {
    incoming: Cursor<Vec<u8>>,
    outgoing: Rc<RefCell<Vec<u8>>>,
}

impl Read for Script {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.incoming.read(buf)
    }
}

impl Write for Script {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.outgoing.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct Stall;

impl Read for Stall {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"))
    }
}

impl Write for Stall {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn frame(id: i32, message: &impl Message) -> Vec<u8> {
    let payload = message.encode_to_vec();
    let mut out = Vec::new();
    let len = u32::try_from(payload.len() + 4).unwrap();
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&(id + PROTO_OFFSET).to_be_bytes());
    out.extend_from_slice(&payload);
    out
}

fn raw_frame(id: i32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let len = u32::try_from(payload.len() + 4).unwrap();
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&(id + PROTO_OFFSET).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn greeting(version: i32) -> Vec<u8> {
    let text = format!("{version}\0{TIME}\0");
    let mut out = Vec::new();
    let len = u32::try_from(text.len()).unwrap();
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    out
}

fn preamble(next_id: i32) -> Vec<u8> {
    let mut bytes = greeting(226);
    bytes.extend(frame(
        15,
        &proto::ManagedAccounts {
            accounts_list: Some("DU123".into()),
            ..proto::ManagedAccounts::default()
        },
    ));
    bytes.extend(frame(
        9,
        &proto::NextValidId {
            order_id: Some(next_id),
            ..proto::NextValidId::default()
        },
    ));
    bytes
}

fn open_session(extra: Vec<u8>) -> (Client<Script>, Rc<RefCell<Vec<u8>>>) {
    let mut incoming = preamble(7);
    incoming.extend(extra);
    let outgoing = Rc::new(RefCell::new(Vec::new()));
    let script = Script {
        incoming: Cursor::new(incoming),
        outgoing: Rc::clone(&outgoing),
    };
    let client = Client::start(script, 1).expect("session");
    (client, outgoing)
}

fn contract(symbol: &str) -> proto::Contract {
    proto::Contract {
        symbol: Some(symbol.into()),
        sec_type: Some("STK".into()),
        exchange: Some("SMART".into()),
        currency: Some("USD".into()),
        ..proto::Contract::default()
    }
}

fn account_value(
    account: &str,
    key: &str,
    value: &str,
    currency: Option<&str>,
) -> proto::AccountValue {
    proto::AccountValue {
        key: Some(key.into()),
        value: Some(value.into()),
        currency: currency.map(str::to_owned),
        account_name: Some(account.into()),
        ..proto::AccountValue::default()
    }
}

fn position(account: &str, symbol: &str, quantity: &str) -> proto::Position {
    proto::Position {
        account: Some(account.into()),
        contract: Some(contract(symbol)).into(),
        position: Some(quantity.into()),
        ..proto::Position::default()
    }
}

fn portfolio(
    account: &str,
    symbol: &str,
    quantity: &str,
    mark: Option<f64>,
) -> proto::PortfolioValue {
    proto::PortfolioValue {
        contract: Some(contract(symbol)).into(),
        position: Some(quantity.into()),
        market_price: mark,
        account_name: Some(account.into()),
        ..proto::PortfolioValue::default()
    }
}

fn account_ends(account: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend(frame(
        54,
        &proto::AccountDataEnd {
            account_name: Some(account.into()),
            ..proto::AccountDataEnd::default()
        },
    ));
    bytes.extend(frame(62, &proto::PositionEnd::default()));
    bytes
}

fn nav(account: &str) -> Vec<u8> {
    let mut bytes = frame(
        6,
        &account_value(account, "NetLiquidation", "1000000", Some("USD")),
    );
    bytes.extend(account_ends(account));
    bytes
}

fn open_order(account: &str, client_id: i32, action: &str) -> proto::OpenOrder {
    proto::OpenOrder {
        order_id: Some(3),
        contract: Some(contract("AAPL")).into(),
        order: Some(proto::Order {
            client_id: Some(client_id),
            action: Some(action.into()),
            account: Some(account.into()),
            ..proto::Order::default()
        })
        .into(),
        ..proto::OpenOrder::default()
    }
}

fn take_frame(bytes: &[u8]) -> (&[u8], &[u8]) {
    let len = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
    (&bytes[4..4 + len], &bytes[4 + len..])
}

fn frames_after_handshake(bytes: &[u8]) -> Vec<(i32, Vec<u8>)> {
    assert!(bytes.starts_with(b"API\0"));
    let (version, mut rest) = take_frame(&bytes[4..]);
    assert_eq!(version, b"v100..226");
    let mut frames = Vec::new();
    while !rest.is_empty() {
        let (body, next) = take_frame(rest);
        let id = i32::from_be_bytes(body[..4].try_into().unwrap());
        frames.push((id - PROTO_OFFSET, body[4..].to_vec()));
        rest = next;
    }
    frames
}

fn planned(side: Side, quantity: f64) -> Planned {
    Planned {
        instrument: Instrument::new("AAPL"),
        side,
        quantity,
        phase: Phase::Rebalance,
    }
}

const fn day() -> OrderOptions {
    OrderOptions {
        tif: Tif::Day,
        outside_rth: false,
    }
}

#[test]
fn the_next_valid_id_bytes_are_the_protobuf_encoding() {
    let encoded = proto::NextValidId {
        order_id: Some(7),
        ..proto::NextValidId::default()
    }
    .encode_to_vec();
    assert_eq!(encoded, [0x08, 0x07]);
}

#[test]
fn a_recorded_account_read_keeps_currency_positions_and_marks() {
    let mut bytes = frame(
        4,
        &proto::ErrorMessage {
            error_code: Some(2104),
            error_msg: Some("Market data farm connection is OK".into()),
            ..proto::ErrorMessage::default()
        },
    );
    bytes.extend(frame(
        8,
        &proto::AccountUpdateTime {
            time_stamp: Some("07:00".into()),
            ..proto::AccountUpdateTime::default()
        },
    ));
    bytes.extend(frame(
        6,
        &account_value("A", "NetLiquidation", "1000000.50", Some("USD")),
    ));
    bytes.extend(frame(
        6,
        &account_value("A", "TotalCashValue", "250000", Some("USD")),
    ));
    bytes.extend(frame(7, &portfolio("A", "AAPL", "10", Some(190.5))));
    bytes.extend(frame(61, &position("A", "AAPL", "10")));
    bytes.extend(account_ends("A"));

    let (mut client, written) = open_session(bytes);
    let account = client.read_account().expect("account");
    assert_eq!(account.values.net_liquidation(), Some(1_000_000.50));
    assert_eq!(account.values.total_cash(), Some(250_000.0));
    assert_eq!(account.values.currency(), Some("USD"));
    assert_eq!(account.values.currency_of("NetLiquidation"), Some("USD"));
    assert_eq!(account.values.currency_of("TotalCashValue"), Some("USD"));
    assert_eq!(
        account.positions.get(&Instrument::new("AAPL")).copied(),
        Some(10.0)
    );
    assert_eq!(
        account.marks.get(&Instrument::new("AAPL")),
        Some(&tws_client::Mark {
            price: 190.5,
            currency: "USD".into(),
        })
    );
    assert_eq!(client.server_version(), 226);
    assert_eq!(client.connection_time(), TIME);

    let frames = frames_after_handshake(&written.borrow());
    let ids: Vec<i32> = frames.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, [71, 6, 61, 6, 64]);
    let start = proto::StartApiRequest::decode_from_slice(&frames[0].1).unwrap();
    assert_eq!(start.client_id, Some(1));
    assert_eq!(start.optional_capabilities, None);
    let subscribe = proto::AccountDataRequest::decode_from_slice(&frames[1].1).unwrap();
    assert_eq!(subscribe.subscribe, Some(true));
    assert_eq!(subscribe.acct_code, None);
    let unsubscribe = proto::AccountDataRequest::decode_from_slice(&frames[3].1).unwrap();
    assert_eq!(unsubscribe.subscribe, Some(false));
}

#[test]
fn a_read_that_omits_net_liquidation_fails() {
    let mut bytes = frame(
        6,
        &account_value("A", "TotalCashValue", "250000", Some("USD")),
    );
    bytes.extend(account_ends("A"));
    let (mut client, _) = open_session(bytes);
    let error = client.read_account().expect_err("no nav");
    assert_eq!(error, Error::NetLiquidation);
}

#[test]
fn a_value_with_no_currency_fails_the_read() {
    let mut bytes = frame(6, &account_value("A", "NetLiquidation", "5", None));
    bytes.extend(account_ends("A"));
    let (mut client, _) = open_session(bytes);
    let error = client.read_account().expect_err("no currency");
    assert!(matches!(
        error,
        Error::Account(ibkr_adapter::AccountError::MissingCurrency { .. })
    ));
}

#[test]
fn two_currencies_fail_the_read() {
    let mut bytes = frame(6, &account_value("A", "NetLiquidation", "5", Some("USD")));
    bytes.extend(frame(
        6,
        &account_value("A", "TotalCashValue", "1", Some("JPY")),
    ));
    bytes.extend(account_ends("A"));
    let (mut client, _) = open_session(bytes);
    let error = client.read_account().expect_err("mixed");
    assert_eq!(
        error,
        Error::Account(ibkr_adapter::AccountError::MixedCurrency {
            kept: "USD".into(),
            other: "JPY".into(),
        })
    );
}

#[test]
fn a_position_on_another_account_is_not_mixed() {
    let mut bytes = frame(
        6,
        &account_value("A", "NetLiquidation", "1000000", Some("USD")),
    );
    bytes.extend(frame(7, &portfolio("A", "AAPL", "10", Some(190.5))));
    bytes.extend(frame(7, &portfolio("B", "AAPL", "50", Some(1.0))));
    bytes.extend(frame(61, &position("A", "AAPL", "10")));
    bytes.extend(frame(61, &position("B", "AAPL", "50")));
    bytes.extend(frame(61, &position("B", "MSFT", "7")));
    bytes.extend(account_ends("A"));

    let (mut client, _) = open_session(bytes);
    let account = client.read_account().expect("account");
    assert_eq!(
        account.positions.get(&Instrument::new("AAPL")).copied(),
        Some(10.0)
    );
    assert_eq!(account.positions.len(), 1);
    assert_eq!(
        account.marks.get(&Instrument::new("AAPL")),
        Some(&tws_client::Mark {
            price: 190.5,
            currency: "USD".into(),
        })
    );
    assert_eq!(account.marks.len(), 1);
}

#[test]
fn an_open_order_read_reserves_another_clients_unfilled_sell() {
    let mut bytes = nav("A");
    bytes.extend(frame(5, &open_order("A", 99, "SELL")));
    bytes.extend(frame(
        3,
        &proto::OrderStatus {
            order_id: Some(3),
            status: Some("Submitted".into()),
            filled: Some("0".into()),
            remaining: Some("4".into()),
            ..proto::OrderStatus::default()
        },
    ));
    bytes.extend(frame(53, &proto::OpenOrdersEnd::default()));
    let (mut client, written) = open_session(bytes);
    client.read_account().expect("account");
    let orders = client.read_open_orders().expect("orders");
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].id, OrderId::new(3));
    assert_eq!(orders[0].instrument, Instrument::new("AAPL"));
    assert_eq!(orders[0].remaining, -4.0);
    assert_all_open_orders(&written.borrow());
}

#[test]
fn an_unreservable_order_from_another_client_stops_the_decision() {
    let mut bytes = nav("A");
    bytes.extend(frame(5, &open_order("A", 99, "SELL")));
    bytes.extend(frame(53, &proto::OpenOrdersEnd::default()));
    let (mut client, written) = open_session(bytes);
    client.read_account().expect("account");
    let error = client.read_open_orders().expect_err("cannot reserve");
    assert_eq!(error, Error::Quantity);
    let stopped = client
        .place(
            &planned(Side::Buy, 10.0),
            &Outbound::Market,
            &day(),
            &contract("AAPL"),
        )
        .expect_err("decision");
    assert_eq!(stopped, Error::Closed);
    assert_all_open_orders(&written.borrow());
}

#[test]
fn an_open_order_with_nothing_left_to_fill_is_not_reserved() {
    let mut bytes = nav("A");
    bytes.extend(frame(5, &open_order("A", 99, "BUY")));
    bytes.extend(frame(
        3,
        &proto::OrderStatus {
            order_id: Some(3),
            status: Some("Filled".into()),
            filled: Some("10".into()),
            remaining: Some("0".into()),
            ..proto::OrderStatus::default()
        },
    ));
    bytes.extend(frame(53, &proto::OpenOrdersEnd::default()));
    let (mut client, _) = open_session(bytes);
    client.read_account().expect("account");
    let orders = client.read_open_orders().expect("orders");
    assert!(orders.is_empty(), "a filled row is not an open order");
}

fn assert_all_open_orders(written: &[u8]) {
    let frames = frames_after_handshake(written);
    let ids: Vec<i32> = frames.iter().map(|(id, _)| *id).collect();
    assert!(ids.contains(&16), "{ids:?}");
    assert!(!ids.contains(&5), "{ids:?}");
    let request = frames
        .iter()
        .find(|(id, _)| *id == 16)
        .expect("all open orders");
    proto::AllOpenOrdersRequest::decode_from_slice(&request.1).unwrap();
}

#[test]
fn an_empty_open_order_book_is_the_end_marker() {
    let (mut client, written) = open_session(frame(53, &proto::OpenOrdersEnd::default()));
    let orders = client.read_open_orders().expect("empty");
    assert_eq!(orders, []);
    assert_all_open_orders(&written.borrow());
}

#[test]
fn a_failed_open_order_read_is_not_an_empty_book() {
    let bytes = frame(
        4,
        &proto::ErrorMessage {
            error_code: Some(504),
            error_msg: Some("Not connected".into()),
            ..proto::ErrorMessage::default()
        },
    );
    let (mut client, _) = open_session(bytes);
    let error = client.read_open_orders().expect_err("broker");
    assert_eq!(
        error,
        Error::Broker {
            code: 504,
            message: Some("Not connected".into()),
        }
    );
    let again = client.read_open_orders().expect_err("closed");
    assert_eq!(again, Error::Closed);
}

#[test]
fn an_open_order_without_a_remaining_quantity_fails() {
    let mut bytes = nav("A");
    bytes.extend(frame(5, &open_order("A", 1, "BUY")));
    bytes.extend(frame(53, &proto::OpenOrdersEnd::default()));
    let (mut client, _) = open_session(bytes);
    client.read_account().expect("account");
    let error = client.read_open_orders().expect_err("no remaining");
    assert_eq!(error, Error::Quantity);
}

#[test]
fn a_dropped_connection_fails_the_read() {
    let (mut client, _) = open_session(Vec::new());
    let error = client.read_account().expect_err("dropped");
    assert_eq!(error, Error::Dropped);
    assert_eq!(
        client.read_open_orders().expect_err("still closed"),
        Error::Closed
    );
}

#[test]
fn a_parse_error_fails_the_read() {
    let (mut client, _) = open_session(raw_frame(6, &[0xff, 0xff, 0xff]));
    assert_eq!(client.read_account().expect_err("parse"), Error::Parse);
}

#[test]
fn a_daily_series_stays_oldest_first() {
    let name = contract("AAPL");
    let mut bytes = frame(
        17,
        &proto::HistoricalData {
            req_id: Some(1),
            historical_data_bars: vec![
                proto::HistoricalDataBar {
                    date: Some("1700000000".into()),
                    open: Some(10.0),
                    high: Some(11.0),
                    low: Some(9.0),
                    close: Some(10.5),
                    volume: Some("100".into()),
                    ..proto::HistoricalDataBar::default()
                },
                proto::HistoricalDataBar {
                    date: Some("1700086400".into()),
                    open: Some(10.5),
                    high: Some(12.0),
                    low: Some(10.0),
                    close: Some(11.0),
                    volume: Some("80".into()),
                    ..proto::HistoricalDataBar::default()
                },
            ],
            ..proto::HistoricalData::default()
        },
    );
    bytes.extend(frame(
        108,
        &proto::HistoricalDataEnd {
            req_id: Some(1),
            ..proto::HistoricalDataEnd::default()
        },
    ));
    let (mut client, written) = open_session(bytes);
    let series = client
        .read_daily_bars(std::slice::from_ref(&name), "2 Y")
        .expect("bars");
    assert_eq!(series.len(), 1);
    assert_eq!(series[0].instrument, Instrument::new("AAPL"));
    assert_eq!(series[0].currency, "USD");
    assert_eq!(
        series[0].last_date,
        Some(trading_core::CivilDate::from_epoch_days(
            1_700_086_400 / 86_400
        ))
    );
    assert_eq!(series[0].bars.len(), 2);
    assert_eq!(series[0].bars[0].close, 10.5);
    assert_eq!(series[0].bars[1].close, 11.0);

    let frames = frames_after_handshake(&written.borrow());
    let request = frames
        .iter()
        .find(|(id, _)| *id == 20)
        .expect("historical request");
    let decoded = proto::HistoricalDataRequest::decode_from_slice(&request.1).unwrap();
    assert_eq!(decoded.req_id, Some(1));
    assert_eq!(decoded.bar_size_setting.as_deref(), Some("1 day"));
    assert_eq!(decoded.duration.as_deref(), Some("2 Y"));
    assert_eq!(decoded.what_to_show.as_deref(), Some("TRADES"));
    assert_eq!(decoded.use_rth, Some(true));
    assert_eq!(decoded.keep_up_to_date, Some(false));
    assert_eq!(decoded.format_date, Some(2));
    assert_eq!(decoded.end_date_time, None);
    let sent = decoded.contract.as_option().unwrap();
    assert_eq!(sent.symbol.as_deref(), Some("AAPL"));
    assert_eq!(sent.currency.as_deref(), Some("USD"));
}

#[test]
fn bars_that_are_not_oldest_first_fail() {
    let bytes = frame(
        17,
        &proto::HistoricalData {
            req_id: Some(1),
            historical_data_bars: vec![
                proto::HistoricalDataBar {
                    date: Some("1700086400".into()),
                    open: Some(1.0),
                    high: Some(1.0),
                    low: Some(1.0),
                    close: Some(1.0),
                    ..proto::HistoricalDataBar::default()
                },
                proto::HistoricalDataBar {
                    date: Some("1700000000".into()),
                    open: Some(1.0),
                    high: Some(1.0),
                    low: Some(1.0),
                    close: Some(2.0),
                    ..proto::HistoricalDataBar::default()
                },
            ],
            ..proto::HistoricalData::default()
        },
    );
    let mut with_end = bytes;
    with_end.extend(frame(
        108,
        &proto::HistoricalDataEnd {
            req_id: Some(1),
            ..proto::HistoricalDataEnd::default()
        },
    ));
    let (mut client, _) = open_session(with_end);
    let error = client
        .read_daily_bars(std::slice::from_ref(&contract("AAPL")), "2 Y")
        .expect_err("order");
    assert_eq!(error, Error::BarOrder);
}

#[test]
fn an_order_status_is_handed_to_the_lifecycle() {
    let status = frame(
        3,
        &proto::OrderStatus {
            order_id: Some(7),
            status: Some("Submitted".into()),
            filled: Some("0".into()),
            remaining: Some("10".into()),
            ..proto::OrderStatus::default()
        },
    );
    let (mut client, written) = open_session(status);
    let wrong = client
        .place(
            &planned(Side::Buy, 10.0),
            &Outbound::Market,
            &day(),
            &contract("MSFT"),
        )
        .expect_err("wrong name");
    assert_eq!(wrong, Error::Instrument);

    let id = client
        .place(
            &planned(Side::Buy, 10.0),
            &Outbound::Market,
            &day(),
            &contract("AAPL"),
        )
        .expect("place");
    assert_eq!(id, OrderId::new(7));
    assert_eq!(client.next_order_id(), Some(OrderId::new(8)));

    let update = client.read_status().expect("status");
    assert_eq!(update.id, OrderId::new(7));
    assert_eq!(update.applied, Applied::PhaseReport(OrderPhase::Submitted));

    let built = order(&planned(Side::Buy, 10.0), &Outbound::Market, &day()).unwrap();
    let frames = frames_after_handshake(&written.borrow());
    assert!(frames.iter().all(|(id, _)| *id != 4));
    let place = frames
        .iter()
        .find(|(frame_id, _)| *frame_id == 3)
        .expect("place");
    let request = proto::PlaceOrderRequest::decode_from_slice(&place.1).unwrap();
    assert_eq!(request.order_id, Some(7));
    let sent = request.order.as_option().unwrap();
    assert_eq!(sent.action, built.action);
    assert_eq!(sent.total_quantity, built.total_quantity);
    assert_eq!(sent.order_type, built.order_type);
    assert_eq!(
        request.contract.as_option().unwrap().symbol.as_deref(),
        Some("AAPL")
    );
}

fn order_status(order_id: i32, status: &str, filled: &str, remaining: &str) -> proto::OrderStatus {
    proto::OrderStatus {
        order_id: Some(order_id),
        status: Some(status.into()),
        filled: Some(filled.into()),
        remaining: Some(remaining.into()),
        ..proto::OrderStatus::default()
    }
}

/// Places one buy through the harness's session and returns its tag.
fn place_aapl(client: &mut Client<Script>) -> OrderTag {
    let id = client
        .place(
            &planned(Side::Buy, 10.0),
            &Outbound::Market,
            &day(),
            &contract("AAPL"),
        )
        .expect("place");
    tag_of(id)
}

fn cancel_frames(written: &[u8]) -> Vec<Vec<u8>> {
    frames_after_handshake(written)
        .into_iter()
        .filter(|(id, _)| *id == 4)
        .map(|(_, payload)| payload)
        .collect()
}

#[test]
fn a_cancel_answered_by_cancelled_returns_ok() {
    let (mut client, written) = open_session(frame(3, &order_status(7, "Cancelled", "0", "10")));
    let tag = place_aapl(&mut client);
    client.cancel(tag).expect("the order ended cancelled");
    assert_eq!(client.work(tag), Some(Work::Cancelled));
    assert_eq!(cancel_frames(&written.borrow()).len(), 1);
}

#[test]
fn a_cancel_answered_by_api_cancelled_returns_ok() {
    let (mut client, _) = open_session(frame(3, &order_status(7, "ApiCancelled", "0", "10")));
    let tag = place_aapl(&mut client);
    client.cancel(tag).expect("the order ended cancelled");
    assert_eq!(client.work(tag), Some(Work::Cancelled));
}

#[test]
fn the_cancel_bytes_are_a_cancel_order_request_for_that_id() {
    let (mut client, written) = open_session(frame(3, &order_status(7, "Cancelled", "0", "10")));
    let tag = place_aapl(&mut client);
    client.cancel(tag).expect("the order ended cancelled");

    let frames = frames_after_handshake(&written.borrow());
    let ids: Vec<i32> = frames.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, [71, 3, 4], "the place went first, then the cancel");
    let request = proto::CancelOrderRequest::decode_from_slice(&frames[2].1).expect("cancel");
    assert_eq!(request.order_id, Some(7));
    assert!(
        request.order_cancel.as_option().is_none(),
        "no cancel detail is sent"
    );
}

#[test]
fn a_cancel_whose_reports_never_end_it_is_an_error() {
    let mut bytes = frame(3, &order_status(7, "Submitted", "0", "10"));
    bytes.extend(frame(3, &order_status(7, "Submitted", "0", "10")));
    let (mut client, _) = open_session(bytes);
    let tag = place_aapl(&mut client);
    let error = client.cancel(tag).expect_err("still working");
    assert_eq!(error, Error::Dropped);
    assert_eq!(client.work(tag), Some(Work::Working), "still working");
    assert_eq!(
        client.cancel(tag).expect_err("closed"),
        Error::Closed,
        "a failed cancel poisons the client like a failed read"
    );
}

#[test]
fn a_cancel_answered_by_a_broker_error_is_an_error() {
    let (mut client, _) = open_session(frame(
        4,
        &proto::ErrorMessage {
            error_code: Some(504),
            error_msg: Some("Not connected".into()),
            ..proto::ErrorMessage::default()
        },
    ));
    let tag = place_aapl(&mut client);
    let error = client.cancel(tag).expect_err("broker");
    assert_eq!(
        error,
        Error::Broker {
            code: 504,
            message: Some("Not connected".into()),
        }
    );
    assert_eq!(client.work(tag), Some(Work::Working), "still working");
}

#[test]
fn a_cancel_the_broker_ends_with_202_returns_ok() {
    // The reducer reads 202 as the broker ending an active order, so the phase
    // is cancelled and the caller's withdraw happened. Reporting an error here
    // would leave the tag in the intent and retry the cancel forever.
    let (mut client, _) = open_session(frame(
        4,
        &proto::ErrorMessage {
            error_code: Some(202),
            error_msg: Some("Order cancelled".into()),
            id: Some(7),
            ..proto::ErrorMessage::default()
        },
    ));
    let tag = place_aapl(&mut client);
    client.cancel(tag).expect("the broker ended it");
    assert_eq!(client.work(tag), Some(Work::Cancelled));
}

#[test]
fn a_cancel_whose_order_filled_is_an_error() {
    let (mut client, _) = open_session(frame(3, &order_status(7, "Filled", "10", "0")));
    let tag = place_aapl(&mut client);
    let error = client.cancel(tag).expect_err("filled");
    assert_eq!(error, Error::NotCancelled);
    assert_eq!(client.work(tag), Some(Work::Filled));
}

#[test]
fn an_unknown_tag_is_an_error_and_writes_nothing() {
    let (mut client, written) = open_session(Vec::new());
    let error = client.cancel(OrderTag::new(7)).expect_err("never placed");
    assert_eq!(
        error,
        Error::Lifecycle(ApplyError::UnknownOrder(Some(OrderId::new(7))))
    );
    assert_eq!(client.work(OrderTag::new(7)), None);
    let ids: Vec<i32> = frames_after_handshake(&written.borrow())
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids, [71], "nothing but the handshake's StartApi");
    assert_eq!(
        client.cancel(OrderTag::new(7)).expect_err("still unknown"),
        Error::Lifecycle(ApplyError::UnknownOrder(Some(OrderId::new(7)))),
        "a tag the book never held fails nothing else"
    );
}

#[test]
fn an_old_server_is_refused() {
    let outgoing = Rc::new(RefCell::new(Vec::new()));
    let script = Script {
        incoming: Cursor::new(greeting(200)),
        outgoing,
    };
    let error = Client::start(script, 1).expect_err("old");
    assert_eq!(error, Error::ServerVersion { version: 200 });
}

#[test]
fn a_timeout_fails_the_session() {
    assert_eq!(
        Client::start(Stall, 1).expect_err("timeout"),
        Error::Timeout
    );
}

#[test]
fn the_client_does_not_depend_on_signal_machine_or_driver() {
    let manifest = include_str!("../Cargo.toml");
    let mut section = String::new();
    for line in manifest.lines() {
        let trimmed = line.trim();
        if let Some(header) = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            header.clone_into(&mut section);
            continue;
        }
        if !section.contains("dependencies") || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let name = trimmed.split(['=', ' ']).next().unwrap();
        assert!(
            !matches!(name, "signal" | "machine" | "driver"),
            "{name} is a decision crate"
        );
    }
}
