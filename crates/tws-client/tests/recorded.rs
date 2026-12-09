//! Recorded TWS frames. Nothing here opens a socket.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::cell::{Cell, RefCell};
use std::io::{self, Cursor, Read, Write};
use std::rc::Rc;

use ibkr_adapter::{OrderOptions, Outbound, Tif, order, tag_of};
use order_lifecycle::{Applied, ApplyError, OrderId, Phase as OrderPhase, Shares};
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

/// A stream that reads from a script and refuses the cancel frame alone.
///
/// A message reaches the writer as its length, its wire id, and then its
/// payload, so the four-byte buffer that is exactly the cancel id is that
/// message's id. Rejecting it fails the cancel and leaves every other write,
/// and the handshake before them, recorded as usual. `refused` counts the
/// rejections, so a test can show the cancel never reached the stream.
#[derive(Debug)]
struct NoCancelWrite {
    incoming: Cursor<Vec<u8>>,
    outgoing: Rc<RefCell<Vec<u8>>>,
    refused: Rc<Cell<usize>>,
}

impl Read for NoCancelWrite {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.incoming.read(buf)
    }
}

impl Write for NoCancelWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf == (4 + PROTO_OFFSET).to_be_bytes() {
            self.refused.set(self.refused.get() + 1);
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "cancel refused"));
        }
        self.outgoing.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A stream whose cancel write fails with a kind that is neither a drop nor a
/// timeout, so the client reports [`Error::Io`] rather than [`Error::Dropped`].
#[derive(Debug)]
struct BrokenWrite {
    incoming: Cursor<Vec<u8>>,
    outgoing: Rc<RefCell<Vec<u8>>>,
}

impl Read for BrokenWrite {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.incoming.read(buf)
    }
}

impl Write for BrokenWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf == (4 + PROTO_OFFSET).to_be_bytes() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad write"));
        }
        self.outgoing.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A stream that answers from a script, then times out on every later read.
#[derive(Debug)]
struct Dries {
    incoming: Cursor<Vec<u8>>,
    outgoing: Rc<RefCell<Vec<u8>>>,
}

impl Read for Dries {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.incoming.read(buf)?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
        }
        Ok(read)
    }
}

impl Write for Dries {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.outgoing.borrow_mut().extend_from_slice(buf);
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

fn portfolio_in(
    account: &str,
    symbol: &str,
    quantity: &str,
    mark: Option<f64>,
    currency: &str,
) -> proto::PortfolioValue {
    let mut priced = contract(symbol);
    priced.currency = Some(currency.into());
    proto::PortfolioValue {
        contract: Some(priced).into(),
        position: Some(quantity.into()),
        market_price: mark,
        account_name: Some(account.into()),
        ..proto::PortfolioValue::default()
    }
}

fn bar(date: &str, close: f64) -> proto::HistoricalDataBar {
    proto::HistoricalDataBar {
        date: Some(date.into()),
        open: Some(close),
        high: Some(close),
        low: Some(close),
        close: Some(close),
        volume: Some("100".into()),
        ..proto::HistoricalDataBar::default()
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
fn a_read_status_refusal_is_a_book_answer_and_closes_the_session() {
    // A refusal here is the reducer's, not the stream's: the frame was read
    // whole and the order is untouched, so `work` still answers what the book
    // holds and `breaks_stream` says the bytes are in sync. `read_status` closes
    // the session by design, because it answers one report and holds nothing
    // worth reading on from; that `Err(Closed)` is how a caller tells this book
    // answer from a broken socket. A cancel's refusal is the one that leaves the
    // same client reading, which `a_cancel_on_a_held_order_that_filled_*` shows.
    let mut bytes = frame(3, &order_status(7, "PreSubmitted", "0", "10"));
    bytes.extend(frame(3, &order_status(7, "Submitted", "0", "10")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "2", "8")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "5", "5")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "8", "2")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "9", "1")));
    let (mut client, _) = open_session(bytes);
    let tag = place_aapl(&mut client);
    for _ in 0..5 {
        client.read_status().expect("a status that fits the log");
    }

    let refusal = client
        .read_status()
        .expect_err("the sixth history entry has no slot");

    assert_eq!(refusal, Error::Lifecycle(ApplyError::LogFull));
    assert!(
        !refusal.breaks_stream(),
        "a book answer leaves bytes in sync"
    );
    assert!(
        client.work(tag).is_some_and(Work::is_working),
        "still working"
    );
    assert_eq!(
        client.read_status().expect_err("closed by design"),
        Error::Closed
    );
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
fn place_aapl<S: Read + Write>(client: &mut Client<S>) -> OrderTag {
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

#[test]
fn a_cancel_answered_by_cancelled_returns_ok() {
    let (mut client, written) = open_session(frame(3, &order_status(7, "Cancelled", "0", "10")));
    let tag = place_aapl(&mut client);
    client.cancel(tag).expect("the order ended cancelled");
    assert_eq!(client.work(tag), Some(Work::Cancelled));
    let cancels = frames_after_handshake(&written.borrow())
        .into_iter()
        .filter(|(id, _)| *id == 4)
        .count();
    assert_eq!(cancels, 1);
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
        "a broken stream closes the client like a failed read"
    );
}

#[test]
fn a_cancel_answered_by_a_broker_error_returns_err_and_stays_usable() {
    let (mut client, written) = open_session(frame(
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
    // The error named no order and the stream is in sync, so a retry still
    // reaches the wire rather than answering `Closed`.
    let before = frames_after_handshake(&written.borrow())
        .into_iter()
        .filter(|(id, _)| *id == 4)
        .count();
    assert_eq!(client.cancel(tag).expect_err("dropped"), Error::Dropped);
    let after = frames_after_handshake(&written.borrow())
        .into_iter()
        .filter(|(id, _)| *id == 4)
        .count();
    assert_eq!(after, before + 1, "the retry wrote a second cancel");
}

#[test]
fn a_cancel_the_broker_ends_with_202_returns_ok() {
    // A 202 is the broker ending the order, so the cancellation counts as done.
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
fn a_cancel_whose_order_filled_returns_err_and_stays_usable() {
    let (mut client, _) = open_session(frame(3, &order_status(7, "Filled", "10", "0")));
    let tag = place_aapl(&mut client);
    let error = client.cancel(tag).expect_err("filled");
    assert_eq!(error, Error::NotCancelled);
    assert_eq!(client.work(tag), Some(Work::Filled));
    // `NotCancelled` is a logical answer, not a broken stream.
    assert_eq!(
        client.cancel(tag).expect_err("already done"),
        Error::Lifecycle(ApplyError::AlreadyDone)
    );
}

#[test]
fn a_cancel_already_done_is_refused_before_the_write() {
    let (mut client, written) = open_session(frame(3, &order_status(7, "Filled", "10", "0")));
    let tag = place_aapl(&mut client);
    client.read_status().expect("the fill");
    assert_eq!(client.work(tag), Some(Work::Filled));

    let error = client.cancel(tag).expect_err("already done");
    assert_eq!(error, Error::Lifecycle(ApplyError::AlreadyDone));
    let cancels = frames_after_handshake(&written.borrow())
        .into_iter()
        .filter(|(id, _)| *id == 4)
        .count();
    assert_eq!(cancels, 0, "a refused cancel writes nothing");
    assert_eq!(
        client.work(tag),
        Some(Work::Filled),
        "the phase did not move"
    );
    assert_eq!(
        client.cancel(tag).expect_err("still done"),
        Error::Lifecycle(ApplyError::AlreadyDone),
        "a refusal does not poison the client"
    );
}

#[test]
fn a_cancel_after_a_partial_fill_returns_ok() {
    // Placement, both acceptance snapshots, the partial fill, the cancel
    // request, and the terminal `Cancelled` are the whole `MAX_LOG`. The cancel
    // is the entry that used to have no slot.
    let mut bytes = frame(3, &order_status(7, "PreSubmitted", "0", "10"));
    bytes.extend(frame(3, &order_status(7, "Submitted", "0", "10")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "4", "6")));
    bytes.extend(frame(3, &order_status(7, "Cancelled", "4", "6")));
    let (mut client, _) = open_session(bytes);
    let tag = place_aapl(&mut client);
    for _ in 0..3 {
        client.read_status().expect("a status before the cancel");
    }
    assert!(client.work(tag).is_some_and(Work::is_working), "working");

    client.cancel(tag).expect("the cancel is recorded");
    assert_eq!(client.work(tag), Some(Work::Cancelled));
}

#[test]
fn a_cancel_wait_through_several_order_errors_returns_ok() {
    // Every one of these is order-scoped and not a 202, so the reducer only
    // observes it. With an observation charged against the log these six would
    // take the slot the terminal `Cancelled` needs.
    let codes = [103, 110, 161, 201, 399, 10147];
    let mut bytes = frame(3, &order_status(7, "Submitted", "0", "10"));
    for code in codes {
        bytes.extend(frame(
            4,
            &proto::ErrorMessage {
                error_code: Some(code),
                error_msg: Some("a condition on the order".into()),
                id: Some(7),
                ..proto::ErrorMessage::default()
            },
        ));
    }
    bytes.extend(frame(3, &order_status(7, "Cancelled", "0", "10")));
    let (mut client, _) = open_session(bytes);
    let tag = place_aapl(&mut client);
    client.read_status().expect("the working status");

    client
        .cancel(tag)
        .expect("the wait ends on the terminal status");
    assert_eq!(client.work(tag), Some(Work::Cancelled));
}

#[test]
fn a_cancel_after_a_partial_fill_and_errors_returns_ok() {
    // Both effects of the bound in one wait: a history that already reaches
    // `MAX_LOG` before the cancel, and order-scoped errors the broker sends
    // while the cancel outstanding. The history leaves the terminal `Cancelled`
    // one slot, and the errors must not spend it.
    let mut bytes = frame(3, &order_status(7, "PreSubmitted", "0", "10"));
    bytes.extend(frame(3, &order_status(7, "Submitted", "0", "10")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "4", "6")));
    for code in [103, 110, 161, 201, 399, 10147] {
        bytes.extend(frame(
            4,
            &proto::ErrorMessage {
                error_code: Some(code),
                error_msg: Some("a condition on the order".into()),
                id: Some(7),
                ..proto::ErrorMessage::default()
            },
        ));
    }
    bytes.extend(frame(3, &order_status(7, "Cancelled", "4", "6")));
    let (mut client, _) = open_session(bytes);
    let tag = place_aapl(&mut client);
    for _ in 0..3 {
        client.read_status().expect("a status before the cancel");
    }
    assert!(client.work(tag).is_some_and(Work::is_working), "working");

    client
        .cancel(tag)
        .expect("the wait ends on the terminal status");
    assert_eq!(client.work(tag), Some(Work::Cancelled));
}

#[test]
fn a_cancel_waits_through_the_log_bound_and_reports_it() {
    // The history reaches `MAX_LOG` at the cancel request: `Placed`, one entry
    // per acceptance snapshot, one per fill, and the request itself. The ending
    // is not history, so the terminal status may add the fill it carries and
    // itself past the bound. Before that rule this exact shape was refused at
    // `request_cancel` with nothing written.
    let mut bytes = frame(3, &order_status(7, "PreSubmitted", "0", "10"));
    bytes.extend(frame(3, &order_status(7, "Submitted", "0", "10")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "2", "8")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "4", "6")));
    // The answer to the cancel fills more than the history had seen.
    bytes.extend(frame(3, &order_status(7, "Cancelled", "7", "3")));
    let (mut client, written) = open_session(bytes);
    let tag = place_aapl(&mut client);
    for _ in 0..4 {
        client.read_status().expect("a status before the cancel");
    }
    assert!(client.work(tag).is_some_and(Work::is_working), "working");

    client.cancel(tag).expect("the ending has its own entries");

    assert_eq!(client.work(tag), Some(Work::Cancelled));
    let cancels = frames_after_handshake(&written.borrow())
        .into_iter()
        .filter(|(id, _)| *id == 4)
        .count();
    assert_eq!(cancels, 1, "the cancel request reached the wire");
}

#[test]
fn a_cancel_on_a_held_order_that_filled_is_refused_before_the_write() {
    // What the bound still refuses: a hold cycle costs the history two entries
    // the partial-fill path does not, so `Placed`, both acceptance snapshots,
    // the hold, its release, and one fill are the whole `MAX_LOG` and the
    // request has no slot. Nothing is written, and the order stays live and
    // working; the caller has to read the open orders to see it end.
    let mut bytes = frame(3, &order_status(7, "PreSubmitted", "0", "10"));
    bytes.extend(frame(3, &order_status(7, "Submitted", "0", "10")));
    bytes.extend(frame(3, &order_status(7, "Inactive", "0", "10")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "0", "10")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "4", "6")));
    // One frame past the fixture's own reads, for the trailing `read_status`.
    bytes.extend(frame(3, &order_status(7, "Submitted", "4", "6")));
    let (mut client, written) = open_session(bytes);
    let tag = place_aapl(&mut client);
    for _ in 0..5 {
        client.read_status().expect("a status before the cancel");
    }

    let error = client.cancel(tag).expect_err("the log is full");

    assert_eq!(error, Error::Lifecycle(ApplyError::LogFull));
    let cancels = frames_after_handshake(&written.borrow())
        .into_iter()
        .filter(|(id, _)| *id == 4)
        .count();
    assert_eq!(cancels, 0, "a refused cancel writes nothing");
    // A full log is a book answer, not a broken stream, and the phase did not
    // move, so the order is still the working one the caller must retry or drop.
    // The second attempt refuses the same way, which a closed client could not.
    assert!(client.work(tag).is_some_and(Work::is_working), "working");
    assert_eq!(
        client.cancel(tag).expect_err("still full"),
        Error::Lifecycle(ApplyError::LogFull)
    );
    // A cancel's refusal leaves the session reading, unlike `read_status`'s. The
    // next status is the order's own and has no slot either, which is a book
    // answer on a usable client rather than a closed one.
    assert_eq!(
        client.read_status().expect_err("the next status"),
        Error::Lifecycle(ApplyError::LogFull)
    );
}

#[test]
fn a_fill_refused_during_the_wait_refuses_the_terminal_too() {
    // The history reaches `MAX_LOG` before the cancel, so the wait cannot record
    // `Submitted(8)`. Recording the terminal `Cancelled` over that would end the
    // order at 5 while the broker reported 8, and no rule reads the gap: the
    // log's largest fill and the order's fill would both say 5. The ending is
    // refused instead, and a retry meets the same answer.
    let mut bytes = frame(3, &order_status(7, "PreSubmitted", "0", "10"));
    bytes.extend(frame(3, &order_status(7, "Submitted", "0", "10")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "2", "8")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "5", "5")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "8", "2")));
    bytes.extend(frame(3, &order_status(7, "Cancelled", "0", "10")));
    let (mut client, written) = open_session(bytes);
    let tag = place_aapl(&mut client);
    for _ in 0..4 {
        client.read_status().expect("a status before the cancel");
    }

    assert_eq!(
        client
            .cancel(tag)
            .expect_err("the mid-wait fill has no slot"),
        Error::Lifecycle(ApplyError::LogFull)
    );
    assert_eq!(
        client
            .cancel(tag)
            .expect_err("the terminal has no slot either"),
        Error::Lifecycle(ApplyError::LogFull)
    );
    // The order never ended, so it never carries a fill below the broker's 8.
    // That is the open-orders recovery's case, not a silently short cancel.
    assert!(
        client.work(tag).is_some_and(Work::is_working),
        "still waiting for a cancel the book can record"
    );
    let cancels = frames_after_handshake(&written.borrow())
        .into_iter()
        .filter(|(id, _)| *id == 4)
        .count();
    assert_eq!(cancels, 2, "each attempt reached the wire");
}

#[test]
fn a_terminal_that_reconciles_the_refused_fill_still_ends_the_order() {
    // A wait that refused a fill the log could not keep still ends when the
    // terminal carries that fill: the ending's own entries are exempt, so the
    // order closes at the broker's number rather than staying stuck.
    let mut bytes = frame(3, &order_status(7, "PreSubmitted", "0", "10"));
    bytes.extend(frame(3, &order_status(7, "Submitted", "0", "10")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "2", "8")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "5", "5")));
    bytes.extend(frame(3, &order_status(7, "Submitted", "8", "2")));
    bytes.extend(frame(3, &order_status(7, "Cancelled", "8", "2")));
    let (mut client, _) = open_session(bytes);
    let tag = place_aapl(&mut client);
    for _ in 0..4 {
        client.read_status().expect("a status before the cancel");
    }

    assert_eq!(
        client
            .cancel(tag)
            .expect_err("the mid-wait fill has no slot"),
        Error::Lifecycle(ApplyError::LogFull)
    );
    // The retry reads the terminal, which carries the fill the wait refused, so
    // the order closes at the broker's 8 and the cancel answers for it.
    client
        .cancel(tag)
        .expect("the terminal reconciles the refused fill");
    assert_eq!(client.work(tag), Some(Work::Cancelled));
}

#[test]
fn three_cancel_attempts_still_end_on_the_terminal_cancelled() {
    // `Placed` and `Submitted` are the log's first two entries. The first two
    // attempts are answered by an error that names no order, so neither changes
    // the book. With a `request_cancel` entry charged per attempt the log fills
    // at attempt three and the terminal frame has no slot; with the repeat
    // skipped, it has one.
    let mut bytes = frame(3, &order_status(7, "Submitted", "0", "10"));
    for _ in 0..2 {
        bytes.extend(frame(
            4,
            &proto::ErrorMessage {
                error_code: Some(504),
                error_msg: Some("Not connected".into()),
                ..proto::ErrorMessage::default()
            },
        ));
    }
    bytes.extend(frame(3, &order_status(7, "Cancelled", "0", "10")));
    let (mut client, written) = open_session(bytes);
    let tag = place_aapl(&mut client);
    client.read_status().expect("the working status");
    assert!(client.work(tag).is_some_and(Work::is_working), "working");

    for _ in 0..2 {
        let error = client.cancel(tag).expect_err("no order named");
        assert!(
            matches!(error, Error::Broker { code: 504, .. }),
            "{error:?}"
        );
        assert!(client.work(tag).is_some_and(Work::is_working), "working");
    }

    client
        .cancel(tag)
        .expect("the third attempt ends the order");
    assert_eq!(client.work(tag), Some(Work::Cancelled));
    let attempts = frames_after_handshake(&written.borrow())
        .into_iter()
        .filter(|(id, _)| *id == 4)
        .count();
    assert_eq!(attempts, 3, "each attempt reached the wire");
}

#[test]
fn a_cancel_write_failure_poisons_the_client() {
    let mut incoming = preamble(7);
    incoming.extend(frame(3, &order_status(7, "Cancelled", "0", "10")));
    let outgoing = Rc::new(RefCell::new(Vec::new()));
    let refused = Rc::new(Cell::new(0));
    let mut client = Client::start(
        NoCancelWrite {
            incoming: Cursor::new(incoming),
            outgoing: Rc::clone(&outgoing),
            refused: Rc::clone(&refused),
        },
        1,
    )
    .expect("session");
    let tag = place_aapl(&mut client);

    let error = client.cancel(tag).expect_err("the write failed");
    assert_eq!(error, Error::Dropped, "the writer's own error");
    assert_eq!(refused.get(), 1, "the cancel frame was the one refused");
    assert_eq!(client.work(tag), Some(Work::Working), "still working");
    assert_eq!(
        client.cancel(tag).expect_err("closed"),
        Error::Closed,
        "a write failure is a stream failure"
    );
}

#[test]
fn a_cancel_that_times_out_mid_wait_poisons_the_client() {
    // The handshake reads; the cancel's wait finds a stream that stops
    // answering.
    let outgoing = Rc::new(RefCell::new(Vec::new()));
    let mut client = Client::start(
        Dries {
            incoming: Cursor::new(preamble(7)),
            outgoing: Rc::clone(&outgoing),
        },
        1,
    )
    .expect("session");
    let tag = place_aapl(&mut client);
    let error = client.cancel(tag).expect_err("timed out");
    assert_eq!(error, Error::Timeout);
    assert_eq!(client.cancel(tag).expect_err("closed"), Error::Closed);
}

#[test]
fn a_cancel_write_failure_of_another_kind_also_poisons_the_client() {
    // `Io` covers a socket error that is neither a drop nor a timeout, so it
    // reaches the same close path as `Dropped` and keeps its own variant.
    let mut incoming = preamble(7);
    incoming.extend(frame(3, &order_status(7, "Cancelled", "0", "10")));
    let outgoing = Rc::new(RefCell::new(Vec::new()));
    let mut client = Client::start(
        BrokenWrite {
            incoming: Cursor::new(incoming),
            outgoing: Rc::clone(&outgoing),
        },
        1,
    )
    .expect("session");
    let tag = place_aapl(&mut client);
    let error = client.cancel(tag).expect_err("the write failed");
    assert_eq!(error, Error::Io(io::ErrorKind::InvalidInput));
    assert_eq!(
        client.cancel(tag).expect_err("closed"),
        Error::Closed,
        "any socket error closes the session"
    );
}

#[test]
fn a_cancel_that_meets_a_bad_frame_length_poisons_the_client() {
    // A zero length is not a message, so `read_frame` fails before it consumes a
    // body. This is the claim `breaks_stream`'s `Frame` arm makes, and the reason
    // it closes the session where `Parse` does not.
    let mut incoming = preamble(7);
    incoming.extend([0u8; 4]);
    let outgoing = Rc::new(RefCell::new(Vec::new()));
    let mut client = Client::start(
        Script {
            incoming: Cursor::new(incoming),
            outgoing: Rc::clone(&outgoing),
        },
        1,
    )
    .expect("session");
    let tag = place_aapl(&mut client);
    let error = client.cancel(tag).expect_err("not a frame");
    assert_eq!(error, Error::Frame);
    assert_eq!(
        client.cancel(tag).expect_err("closed"),
        Error::Closed,
        "a bad length is a stream failure"
    );
}

#[test]
fn a_cancel_that_meets_a_body_it_cannot_decode_stays_usable() {
    // `read_frame` consumed the whole body, so the next frame still starts where
    // the length said. A body that does not decode is logical here, not a broken
    // stream, and the script has nothing after it.
    let (mut client, _) = open_session(raw_frame(3, &[0xff, 0xff, 0xff]));
    let tag = place_aapl(&mut client);
    let error = client.cancel(tag).expect_err("undecodable status");
    assert_eq!(error, Error::Parse);
    assert_eq!(
        client.cancel(tag).expect_err("dropped"),
        Error::Dropped,
        "the body was consumed whole, so the client is still usable"
    );
}

#[test]
fn a_cancel_that_meets_an_unexpected_frame_poisons_the_client() {
    // A frame this read does not accept is not a report, so the wait cannot go
    // on and the client closes.
    let (mut client, _) = open_session(raw_frame(17, &[0x08, 0x01]));
    let tag = place_aapl(&mut client);
    let error = client.cancel(tag).expect_err("unexpected");
    assert_eq!(error, Error::Unexpected { id: 17 });
    assert_eq!(
        client.cancel(tag).expect_err("closed"),
        Error::Closed,
        "an unexpected frame is a stream failure"
    );
}

#[test]
fn a_cancel_answered_by_a_code_less_error_stays_usable() {
    // The frame decoded, so the stream is at a known offset. An error with no
    // code is unusable, not a broken stream.
    let (mut client, _) = open_session(frame(
        4,
        &proto::ErrorMessage {
            error_msg: Some("no code".into()),
            ..proto::ErrorMessage::default()
        },
    ));
    let tag = place_aapl(&mut client);
    let error = client.cancel(tag).expect_err("no code");
    assert_eq!(
        error,
        Error::Broker {
            code: 0,
            message: Some("no code".into()),
        }
    );
    assert!(client.work(tag).is_some_and(Work::is_working), "working");
    assert_eq!(
        client.cancel(tag).expect_err("dropped"),
        Error::Dropped,
        "the client answered a second call instead of `Closed`"
    );
}

#[test]
fn a_cancel_reads_past_a_notice_and_finishes() {
    // A data-farm notice is not this order's answer, so the wait skips it. Three
    // frames go in front of the terminal status, one per kind `noise`
    // recognises: `ManagedAccounts`, a 21xx error, and `AccountTime`.
    let mut bytes = frame(
        15,
        &proto::ManagedAccounts {
            accounts_list: Some("DU123".into()),
            ..proto::ManagedAccounts::default()
        },
    );
    bytes.extend(frame(
        4,
        &proto::ErrorMessage {
            error_code: Some(2104),
            error_msg: Some("Market data farm connection is OK".into()),
            ..proto::ErrorMessage::default()
        },
    ));
    bytes.extend(frame(
        8,
        &proto::AccountUpdateTime {
            time_stamp: Some("07:00".into()),
            ..proto::AccountUpdateTime::default()
        },
    ));
    bytes.extend(frame(3, &order_status(7, "Cancelled", "0", "10")));
    let (mut client, _) = open_session(bytes);
    let tag = place_aapl(&mut client);
    client.cancel(tag).expect("the notice is not the answer");
    assert_eq!(client.work(tag), Some(Work::Cancelled));
}

#[test]
fn a_cancel_ignores_another_orders_report() {
    // Order 7 is the one being cancelled. Order 8's status arrives first and
    // this book does not hold it, so a refusal of it must not end the wait.
    let mut bytes = frame(3, &order_status(8, "Cancelled", "0", "10"));
    bytes.extend(frame(3, &order_status(7, "Cancelled", "0", "10")));
    let (mut client, _) = open_session(bytes);
    let tag = place_aapl(&mut client);
    client.cancel(tag).expect("order 7 still ended cancelled");
    assert_eq!(client.work(tag), Some(Work::Cancelled));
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
fn a_tag_above_the_order_id_range_is_unknown() {
    let (mut client, _) = open_session(Vec::new());
    let huge = OrderTag::new(u64::from(u32::MAX) + 1);
    assert_eq!(client.work(huge), None);
    assert_eq!(
        client.cancel(huge).expect_err("no such id"),
        Error::TagRange { tag: huge },
        "the tag names no id here, which is what `work`'s `None` means"
    );
}

#[test]
fn a_status_carries_the_cumulative_fill_and_its_average_price() {
    // Two statuses for one order. Each is a cumulative reading, so the latest
    // replaces the earlier one, and its average comes through unchanged.
    let mut bytes = frame(
        3,
        &proto::OrderStatus {
            order_id: Some(7),
            status: Some("Submitted".into()),
            filled: Some("100".into()),
            remaining: Some("50".into()),
            avg_fill_price: Some(10.0),
            ..proto::OrderStatus::default()
        },
    );
    bytes.extend(frame(
        3,
        &proto::OrderStatus {
            order_id: Some(7),
            status: Some("Filled".into()),
            filled: Some("150".into()),
            remaining: Some("0".into()),
            avg_fill_price: Some(12.0),
            ..proto::OrderStatus::default()
        },
    ));
    let (mut client, _) = open_session(bytes);
    client
        .place(
            &planned(Side::Buy, 150.0),
            &Outbound::Market,
            &day(),
            &contract("AAPL"),
        )
        .expect("place");

    client.read_status().expect("first status");
    client.read_status().expect("second status");

    let fills = client.drain_fills();
    assert_eq!(fills.len(), 1, "one order, one cumulative reading");
    assert_eq!(fills[0].order_id, OrderId::new(7));
    assert_eq!(
        fills[0].filled.get(),
        150,
        "the latest cumulative count wins"
    );
    assert_eq!(fills[0].average, Some(12.0));
    assert_eq!(
        client.drain_fills(),
        [],
        "a drained reading is not handed out twice"
    );
}

#[test]
fn one_open_order_snapshot_with_two_orders_drains_two_readings() {
    // The buffer holds one reading per order, so a snapshot that carries two
    // placed orders must hand both back. Dropping either loses its notional.
    let mut bytes = nav("A");
    bytes.extend(frame(5, &open_order("A", 99, "BUY")));
    bytes.extend(frame(
        5,
        &proto::OpenOrder {
            order_id: Some(4),
            contract: Some(contract("AAPL")).into(),
            order: Some(proto::Order {
                client_id: Some(99),
                action: Some("SELL".into()),
                account: Some("A".into()),
                ..proto::Order::default()
            })
            .into(),
            ..proto::OpenOrder::default()
        },
    ));
    bytes.extend(frame(
        3,
        &proto::OrderStatus {
            order_id: Some(3),
            status: Some("Submitted".into()),
            filled: Some("150".into()),
            remaining: Some("10".into()),
            avg_fill_price: Some(12.0),
            ..proto::OrderStatus::default()
        },
    ));
    bytes.extend(frame(
        3,
        &proto::OrderStatus {
            order_id: Some(4),
            status: Some("Submitted".into()),
            filled: Some("80".into()),
            remaining: Some("20".into()),
            avg_fill_price: Some(25.0),
            ..proto::OrderStatus::default()
        },
    ));
    bytes.extend(frame(53, &proto::OpenOrdersEnd::default()));
    let (mut client, _) = open_session(bytes);
    client.read_account().expect("account");
    client.read_open_orders().expect("orders");

    let fills = client.drain_fills();
    assert_eq!(fills.len(), 2, "one reading per order");
    let mut by_id: Vec<(i32, u64, Option<f64>)> = fills
        .iter()
        .map(|fill| (fill.order_id.get(), fill.filled.get(), fill.average))
        .collect();
    by_id.sort_unstable_by_key(|(id, _, _)| *id);
    assert_eq!(
        by_id,
        [(3, 150, Some(12.0)), (4, 80, Some(25.0))],
        "both orders' cumulative readings come back"
    );
}

#[test]
fn a_fractional_filled_skips_the_reading_and_leaves_the_client_usable() {
    // An unparseable share count means this status carries no reading, not
    // that the snapshot failed. Failing `read_open_orders` here would poison
    // the client and take the daily-bar read and every later call with it.
    let mut bytes = nav("A");
    bytes.extend(frame(5, &open_order("A", 99, "BUY")));
    bytes.extend(frame(
        3,
        &proto::OrderStatus {
            order_id: Some(3),
            status: Some("Submitted".into()),
            filled: Some("150.0".into()),
            remaining: Some("10".into()),
            avg_fill_price: Some(12.0),
            ..proto::OrderStatus::default()
        },
    ));
    bytes.extend(frame(53, &proto::OpenOrdersEnd::default()));
    // A second snapshot on the same client: if the first read poisoned it,
    // this one fails with `Error::Closed`.
    bytes.extend(frame(5, &open_order("A", 99, "BUY")));
    bytes.extend(frame(
        3,
        &proto::OrderStatus {
            order_id: Some(3),
            status: Some("Submitted".into()),
            filled: Some("40".into()),
            remaining: Some("10".into()),
            avg_fill_price: Some(11.0),
            ..proto::OrderStatus::default()
        },
    ));
    bytes.extend(frame(53, &proto::OpenOrdersEnd::default()));
    let (mut client, _) = open_session(bytes);
    client.read_account().expect("account");

    let orders = client
        .read_open_orders()
        .expect("a bad filled does not fail the snapshot");
    assert_eq!(orders.len(), 1, "the open order is still reported");
    assert_eq!(
        client.drain_fills(),
        [],
        "the unreadable status carries no reading"
    );

    // Not poisoned: the same client answers the next snapshot, whose good
    // count is a reading.
    client
        .read_open_orders()
        .expect("the same client answers the next read");
    let fills = client.drain_fills();
    assert_eq!(fills.len(), 1, "the good status is a reading");
    assert_eq!(fills[0].filled.get(), 40);
    assert_eq!(fills[0].average, Some(11.0));
}

#[test]
fn an_open_order_read_turns_its_status_into_a_fill_reading() {
    // The production read is `read_open_orders`: its frames carry the same
    // order status the fill buffer is built from. Without the fill recorded
    // there, `drain_fills` would always be empty in the binary.
    let mut bytes = nav("A");
    bytes.extend(frame(5, &open_order("A", 99, "BUY")));
    bytes.extend(frame(
        3,
        &proto::OrderStatus {
            order_id: Some(3),
            status: Some("Submitted".into()),
            filled: Some("150".into()),
            remaining: Some("10".into()),
            avg_fill_price: Some(12.0),
            ..proto::OrderStatus::default()
        },
    ));
    bytes.extend(frame(53, &proto::OpenOrdersEnd::default()));
    let (mut client, _) = open_session(bytes);
    client.read_account().expect("account");

    let orders = client.read_open_orders().expect("orders");
    assert_eq!(orders.len(), 1, "the snapshot still reports the open order");

    let fills = client.drain_fills();
    assert_eq!(fills.len(), 1, "the status frame became a reading");
    assert_eq!(fills[0].order_id, OrderId::new(3));
    assert_eq!(fills[0].filled.get(), 150);
    assert_eq!(fills[0].average, Some(12.0));
}

#[test]
fn a_status_the_lifecycle_refuses_is_still_a_fill_reading() {
    // The buffer is what the venue reported, validated or not, so a status for
    // an order the tracker rejects is still a reading. The lifecycle's own
    // refusal is what stops the send, not the buffer.
    let bytes = frame(
        3,
        &proto::OrderStatus {
            order_id: Some(7),
            status: Some("Submitted".into()),
            filled: Some("100".into()),
            remaining: Some("50".into()),
            avg_fill_price: Some(10.0),
            ..proto::OrderStatus::default()
        },
    );
    let (mut client, _) = open_session(bytes);

    // No `place`, so the client's book does not hold order 7.
    let refusal = client.read_status().expect_err("the order is unknown");
    assert!(
        matches!(refusal, Error::Lifecycle(_)),
        "the reducer refused the status: {refusal:?}"
    );
    let fills = client.drain_fills();
    assert_eq!(fills.len(), 1, "the status was still read");
    assert_eq!(fills[0].filled.get(), 100);
    assert_eq!(fills[0].average, Some(10.0));
}

#[test]
fn a_negative_average_still_yields_a_reading_and_leaves_the_client_usable() {
    // An unusable price is the tracker's problem, not the read's: `Client::fail`
    // would poison the session on an error, so the reading carries no price and
    // the same client answers the next status.
    let mut bytes = frame(
        3,
        &proto::OrderStatus {
            order_id: Some(7),
            status: Some("Submitted".into()),
            filled: Some("100".into()),
            remaining: Some("50".into()),
            avg_fill_price: Some(-10.0),
            ..proto::OrderStatus::default()
        },
    );
    bytes.extend(frame(
        3,
        &proto::OrderStatus {
            order_id: Some(7),
            status: Some("Submitted".into()),
            filled: Some("120".into()),
            remaining: Some("30".into()),
            avg_fill_price: Some(11.0),
            ..proto::OrderStatus::default()
        },
    ));
    let (mut client, _) = open_session(bytes);
    client
        .place(
            &planned(Side::Buy, 150.0),
            &Outbound::Market,
            &day(),
            &contract("AAPL"),
        )
        .expect("place");

    let update = client
        .read_status()
        .expect("a bad price does not fail the read");
    assert_eq!(update.id, OrderId::new(7));

    let fills = client.drain_fills();
    assert_eq!(fills.len(), 1, "the status is still a reading");
    assert_eq!(fills[0].order_id, OrderId::new(7));
    assert_eq!(fills[0].filled.get(), 100);
    assert_eq!(fills[0].average, None, "the bad price reads as absent");

    // Not poisoned: the same client reads the next status.
    let update = client.read_status().expect("the client still answers");
    assert_eq!(update.id, OrderId::new(7));
    let fills = client.drain_fills();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].filled.get(), 120);
    assert_eq!(fills[0].average, Some(11.0));
}

#[test]
fn a_status_that_omits_the_average_is_still_a_reading_without_one() {
    let bytes = frame(
        3,
        &proto::OrderStatus {
            order_id: Some(7),
            status: Some("Submitted".into()),
            filled: Some("100".into()),
            remaining: Some("50".into()),
            ..proto::OrderStatus::default()
        },
    );
    let (mut client, _) = open_session(bytes);
    client
        .place(
            &planned(Side::Buy, 150.0),
            &Outbound::Market,
            &day(),
            &contract("AAPL"),
        )
        .expect("place");
    client.read_status().expect("status");

    let fills = client.drain_fills();
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].filled.get(), 100);
    assert_eq!(
        fills[0].average, None,
        "a missing average is not filled in as zero"
    );
}

#[test]
fn an_unpriced_status_does_not_replace_a_priced_reading_for_the_same_order() {
    // `avgFillPrice` is optional on the wire, and IB documents it as valid only
    // when `filled` is above zero: "Otherwise, the price parameter will be
    // zero." So "no price" arrives spelled two ways, absent and `0.0`, and both
    // have to leave a priced reading alone. A terminal frame that carried the
    // fills without a usable price would otherwise cost the whole notional: the
    // driver rejects an unpriced reading and drops the baseline with the tag.
    for (label, terminal) in [
        (
            "absent",
            proto::OrderStatus {
                order_id: Some(7),
                status: Some("Cancelled".into()),
                filled: Some("4".into()),
                remaining: Some("6".into()),
                ..proto::OrderStatus::default()
            },
        ),
        (
            "zero",
            proto::OrderStatus {
                order_id: Some(7),
                status: Some("Cancelled".into()),
                filled: Some("4".into()),
                remaining: Some("6".into()),
                avg_fill_price: Some(0.0),
                ..proto::OrderStatus::default()
            },
        ),
    ] {
        let mut bytes = frame(
            3,
            &proto::OrderStatus {
                order_id: Some(7),
                status: Some("Submitted".into()),
                filled: Some("4".into()),
                remaining: Some("6".into()),
                avg_fill_price: Some(12.0),
                ..proto::OrderStatus::default()
            },
        );
        bytes.extend(frame(3, &terminal));
        let (mut client, _) = open_session(bytes);
        client
            .place(
                &planned(Side::Buy, 10.0),
                &Outbound::Market,
                &day(),
                &contract("AAPL"),
            )
            .expect("place");

        client.read_status().expect("the priced partial");
        client.read_status().expect("the unpriced terminal");

        let fills = client.drain_fills();
        assert_eq!(fills.len(), 1, "{label}: one order, one cumulative reading");
        assert_eq!(fills[0].filled.get(), 4);
        assert_eq!(
            fills[0].average,
            Some(12.0),
            "{label}: the terminal frame kept the price instead of clearing it"
        );
    }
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

#[test]
fn work_reads_the_phase_of_an_order_this_client_placed() {
    let status = frame(
        3,
        &proto::OrderStatus {
            order_id: Some(7),
            status: Some("Filled".into()),
            filled: Some("10".into()),
            remaining: Some("0".into()),
            ..proto::OrderStatus::default()
        },
    );
    let (mut client, _) = open_session(status);
    let id = client
        .place(
            &planned(Side::Buy, 10.0),
            &Outbound::Market,
            &day(),
            &contract("AAPL"),
        )
        .expect("place");
    assert_eq!(id, OrderId::new(7));
    assert_eq!(client.work(OrderTag::new(7)), Some(Work::Working));
    assert_eq!(client.work(OrderTag::new(8)), None);
    client.read_status().expect("status");
    assert_eq!(client.work(OrderTag::new(7)), Some(Work::Filled));
}

#[test]
fn an_account_end_that_names_another_account_fails_the_read() {
    let mut bytes = frame(
        6,
        &account_value("A", "NetLiquidation", "1000000", Some("USD")),
    );
    bytes.extend(frame(
        54,
        &proto::AccountDataEnd {
            account_name: Some("B".into()),
            ..proto::AccountDataEnd::default()
        },
    ));
    bytes.extend(frame(62, &proto::PositionEnd::default()));
    let (mut client, _) = open_session(bytes);
    assert_eq!(
        client.read_account().expect_err("two accounts"),
        Error::AccountScope
    );
}

#[test]
fn a_value_that_names_a_second_account_fails_the_read() {
    let mut bytes = frame(
        6,
        &account_value("A", "NetLiquidation", "1000000", Some("USD")),
    );
    bytes.extend(frame(
        6,
        &account_value("B", "TotalCashValue", "250000", Some("USD")),
    ));
    bytes.extend(account_ends("A"));
    let (mut client, _) = open_session(bytes);
    assert_eq!(
        client.read_account().expect_err("two accounts"),
        Error::AccountScope
    );
}

#[test]
fn each_daily_series_asks_with_its_own_request_id() {
    let mut bytes = frame(
        17,
        &proto::HistoricalData {
            req_id: Some(1),
            historical_data_bars: vec![bar("1700000000", 10.5)],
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
    bytes.extend(frame(
        17,
        &proto::HistoricalData {
            req_id: Some(2),
            historical_data_bars: vec![bar("1700000000", 20.5)],
            ..proto::HistoricalData::default()
        },
    ));
    bytes.extend(frame(
        108,
        &proto::HistoricalDataEnd {
            req_id: Some(2),
            ..proto::HistoricalDataEnd::default()
        },
    ));
    let (mut client, written) = open_session(bytes);
    let series = client
        .read_daily_bars(&[contract("AAPL"), contract("MSFT")], "2 Y")
        .expect("bars");
    assert_eq!(series.len(), 2);
    assert_eq!(series[0].instrument, Instrument::new("AAPL"));
    assert_eq!(series[0].bars[0].close, 10.5);
    assert_eq!(series[1].instrument, Instrument::new("MSFT"));
    assert_eq!(series[1].bars[0].close, 20.5);

    let frames = frames_after_handshake(&written.borrow());
    let ids: Vec<i32> = frames
        .iter()
        .filter(|(id, _)| *id == 20)
        .map(|(_, payload)| {
            proto::HistoricalDataRequest::decode_from_slice(payload)
                .unwrap()
                .req_id
                .unwrap()
        })
        .collect();
    assert_eq!(ids, [1, 2]);
}

#[test]
fn a_position_with_no_portfolio_line_is_still_held() {
    let mut bytes = frame(
        6,
        &account_value("A", "NetLiquidation", "1000000", Some("USD")),
    );
    bytes.extend(frame(61, &position("A", "MSFT", "7")));
    bytes.extend(account_ends("A"));
    let (mut client, _) = open_session(bytes);
    let account = client.read_account().expect("account");
    assert_eq!(
        account.positions.get(&Instrument::new("MSFT")).copied(),
        Some(7.0)
    );
    assert!(account.marks.is_empty());
}

#[test]
fn a_mark_that_is_not_positive_fails_the_read() {
    let mut bytes = frame(
        6,
        &account_value("A", "NetLiquidation", "1000000", Some("USD")),
    );
    bytes.extend(frame(7, &portfolio("A", "AAPL", "10", Some(0.0))));
    bytes.extend(account_ends("A"));
    let (mut client, _) = open_session(bytes);
    assert_eq!(
        client.read_account().expect_err("zero mark"),
        Error::Mark {
            instrument: Instrument::new("AAPL"),
        }
    );
}

#[test]
fn a_second_mark_at_another_price_fails_the_read() {
    let mut bytes = frame(
        6,
        &account_value("A", "NetLiquidation", "1000000", Some("USD")),
    );
    bytes.extend(frame(7, &portfolio("A", "AAPL", "10", Some(190.5))));
    bytes.extend(frame(7, &portfolio("A", "AAPL", "10", Some(191.0))));
    bytes.extend(account_ends("A"));
    let (mut client, _) = open_session(bytes);
    assert_eq!(
        client.read_account().expect_err("two prices"),
        Error::Mark {
            instrument: Instrument::new("AAPL"),
        }
    );
}

#[test]
fn a_second_mark_in_another_currency_fails_the_read() {
    let mut bytes = frame(
        6,
        &account_value("A", "NetLiquidation", "1000000", Some("USD")),
    );
    bytes.extend(frame(7, &portfolio("A", "AAPL", "10", Some(190.5))));
    bytes.extend(frame(
        7,
        &portfolio_in("A", "AAPL", "10", Some(190.5), "JPY"),
    ));
    bytes.extend(account_ends("A"));
    let (mut client, _) = open_session(bytes);
    assert_eq!(
        client.read_account().expect_err("two currencies"),
        Error::Mark {
            instrument: Instrument::new("AAPL"),
        }
    );
}

#[test]
fn two_positions_that_disagree_fail_the_read() {
    let mut bytes = frame(
        6,
        &account_value("A", "NetLiquidation", "1000000", Some("USD")),
    );
    bytes.extend(frame(61, &position("A", "AAPL", "10")));
    bytes.extend(frame(61, &position("A", "AAPL", "11")));
    bytes.extend(account_ends("A"));
    let (mut client, _) = open_session(bytes);
    assert_eq!(
        client.read_account().expect_err("two quantities"),
        Error::Position {
            instrument: Instrument::new("AAPL"),
        }
    );
}

#[test]
fn a_buy_open_order_reserves_positive_shares() {
    let mut bytes = nav("A");
    bytes.extend(frame(5, &open_order("A", 99, "BUY")));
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
    let (mut client, _) = open_session(bytes);
    client.read_account().expect("account");
    let orders = client.read_open_orders().expect("orders");
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].remaining, 4.0);
}

#[test]
fn a_remaining_quantity_that_is_not_finite_fails_the_read() {
    let mut bytes = nav("A");
    bytes.extend(frame(5, &open_order("A", 99, "BUY")));
    bytes.extend(frame(
        3,
        &proto::OrderStatus {
            order_id: Some(3),
            status: Some("Submitted".into()),
            filled: Some("0".into()),
            remaining: Some("inf".into()),
            ..proto::OrderStatus::default()
        },
    ));
    bytes.extend(frame(53, &proto::OpenOrdersEnd::default()));
    let (mut client, _) = open_session(bytes);
    client.read_account().expect("account");
    assert_eq!(
        client.read_open_orders().expect_err("not finite"),
        Error::Quantity
    );
}

#[test]
fn a_series_for_another_request_fails_the_read() {
    let mut bytes = frame(
        17,
        &proto::HistoricalData {
            req_id: Some(2),
            historical_data_bars: vec![bar("1700000000", 10.5)],
            ..proto::HistoricalData::default()
        },
    );
    bytes.extend(frame(
        108,
        &proto::HistoricalDataEnd {
            req_id: Some(2),
            ..proto::HistoricalDataEnd::default()
        },
    ));
    let (mut client, _) = open_session(bytes);
    assert_eq!(
        client
            .read_daily_bars(&[contract("AAPL")], "2 Y")
            .expect_err("wrong request"),
        Error::RequestId
    );
}

#[test]
fn bars_that_share_a_date_are_oldest_first() {
    let mut bytes = frame(
        17,
        &proto::HistoricalData {
            req_id: Some(1),
            historical_data_bars: vec![bar("1700000000", 10.5), bar("1700000000", 11.0)],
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
    let (mut client, _) = open_session(bytes);
    let series = client
        .read_daily_bars(&[contract("AAPL")], "2 Y")
        .expect("bars");
    assert_eq!(series[0].bars.len(), 2);
    assert_eq!(series[0].bars[1].close, 11.0);
}

#[test]
fn a_fill_up_to_the_placed_quantity_is_applied() {
    let status = frame(
        3,
        &proto::OrderStatus {
            order_id: Some(7),
            status: Some("Filled".into()),
            filled: Some("10".into()),
            remaining: Some("0".into()),
            ..proto::OrderStatus::default()
        },
    );
    let (mut client, _) = open_session(status);
    client
        .place(
            &planned(Side::Buy, 10.0),
            &Outbound::Market,
            &day(),
            &contract("AAPL"),
        )
        .expect("place");
    let update = client.read_status().expect("status");
    assert_eq!(update.id, OrderId::new(7));
    assert_eq!(update.applied, Applied::Filled(Shares::new(10)));
}
