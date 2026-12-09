// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The session's one read and the contracts it asks for.
//!
//! `reading` is the conversion from what the client returned to the `Reading`
//! the loop gates and steps on: the date the session is keyed on, the series
//! per name, and the pending quantity each working order still owes.
//! `contracts` is the one place a contract is built, so every field it fills is
//! pinned here rather than at the client.

use std::collections::BTreeMap;

use ibkr_adapter::{AccountValues, Bar};
use order_lifecycle::OrderId;
use trading_core::{CivilDate, Instrument, Pending};
use tradingd::{contracts, reading};
use tws_api::proto;
use tws_client::{Account, DailyBars, Mark, WorkingOrder};

fn name(symbol: &str) -> Instrument {
    Instrument::new(symbol)
}

/// One working order, as the client reports it.
fn working(id: i32, symbol: &str, remaining: f64) -> WorkingOrder {
    WorkingOrder {
        id: OrderId::new(id),
        instrument: name(symbol),
        remaining,
    }
}

const fn date(month: u8, day: u8) -> CivilDate {
    CivilDate {
        year: 2026,
        month,
        day,
    }
}

fn account() -> Account {
    let mut values = AccountValues::default();
    for (key, value) in [("NetLiquidation", "1000000"), ("TotalCashValue", "250000")] {
        values
            .insert(&proto::AccountValue {
                key: Some(key.to_owned()),
                value: Some(value.to_owned()),
                currency: Some("USD".to_owned()),
                account_name: Some("DU123".to_owned()),
                ..proto::AccountValue::default()
            })
            .expect("one currency");
    }
    Account {
        values,
        positions: BTreeMap::from([(name("AAA"), 12.0)]),
        marks: BTreeMap::from([(
            name("AAA"),
            Mark {
                price: 101.5,
                currency: "USD".to_owned(),
            },
        )]),
    }
}

const fn bar(close: f64) -> Bar {
    Bar {
        open: close,
        high: close,
        low: close,
        close,
        volume: None,
    }
}

fn series(symbol: &str, closes: &[f64], last: CivilDate) -> DailyBars {
    DailyBars {
        instrument: name(symbol),
        currency: "USD".to_owned(),
        bars: closes.iter().copied().map(bar).collect(),
        last_date: Some(last),
    }
}

#[test]
fn the_read_keeps_the_account_and_its_marks() {
    let read = reading(
        "USD",
        1_000_000.0,
        250_000.0,
        account(),
        Vec::new(),
        vec![series("AAA", &[100.0, 101.5], date(12, 8))],
    )
    .expect("a series carries a date");

    assert_eq!(read.currency, "USD");
    assert_eq!(read.nav, 1_000_000.0);
    assert_eq!(read.cash, 250_000.0);
    assert_eq!(read.positions, BTreeMap::from([(name("AAA"), 12.0)]));
    assert_eq!(
        read.marks,
        BTreeMap::from([(name("AAA"), (101.5, "USD".to_owned()))])
    );
    assert_eq!(
        read.bars,
        BTreeMap::from([(name("AAA"), (vec![100.0, 101.5], "USD".to_owned()))])
    );
}

#[test]
fn the_close_is_the_latest_date_across_series() {
    let read = reading(
        "USD",
        1_000_000.0,
        250_000.0,
        account(),
        Vec::new(),
        vec![
            series("AAA", &[100.0], date(12, 8)),
            series("BBB", &[200.0], date(12, 1)),
            series("CCC", &[300.0], date(11, 30)),
        ],
    )
    .expect("a series carries a date");

    assert_eq!(read.close, date(12, 8));
}

#[test]
fn a_suspended_name_keeps_its_shorter_series_and_does_not_stall_the_date() {
    let read = reading(
        "USD",
        1_000_000.0,
        250_000.0,
        account(),
        Vec::new(),
        vec![
            series("AAA", &[100.0, 101.0, 102.0], date(12, 8)),
            series("SUSP", &[50.0], date(11, 20)),
        ],
    )
    .expect("a series carries a date");

    assert_eq!(read.close, date(12, 8));
    assert_eq!(
        read.bars.get(&name("SUSP")),
        Some(&(vec![50.0], "USD".to_owned()))
    );
    assert_eq!(
        read.bars.get(&name("AAA")),
        Some(&(vec![100.0, 101.0, 102.0], "USD".to_owned()))
    );
}

#[test]
fn the_close_is_the_only_series_date_when_one_series_has_none() {
    let read = reading(
        "USD",
        1_000_000.0,
        250_000.0,
        account(),
        Vec::new(),
        vec![
            DailyBars {
                instrument: name("AAA"),
                currency: "USD".to_owned(),
                bars: Vec::new(),
                last_date: None,
            },
            series("BBB", &[200.0], date(12, 2)),
        ],
    )
    .expect("the other series carries a date");

    assert_eq!(read.close, date(12, 2));
}

#[test]
fn a_read_with_no_bar_date_is_refused() {
    let error = reading(
        "USD",
        1_000_000.0,
        250_000.0,
        account(),
        Vec::new(),
        vec![DailyBars {
            instrument: name("AAA"),
            currency: "USD".to_owned(),
            bars: Vec::new(),
            last_date: None,
        }],
    )
    .expect_err("no series carries a date");

    assert_eq!(error, tws_client::Error::BarDate);
}

#[test]
fn open_orders_become_pending_with_their_remaining_quantity() {
    let read = reading(
        "USD",
        1_000_000.0,
        250_000.0,
        account(),
        vec![working(7, "AAA", 7.0), working(8, "BBB", -4.5)],
        vec![series("AAA", &[100.0], date(12, 8))],
    )
    .expect("a series carries a date");

    assert_eq!(
        read.open_orders,
        vec![
            Pending {
                instrument: name("AAA"),
                delta: 7.0,
            },
            Pending {
                instrument: name("BBB"),
                delta: -4.5,
            },
        ]
    );
}

#[test]
fn a_contract_names_the_symbol_a_stock_a_smart_route_and_the_currency() {
    let built = contracts(&[name("AAA"), name("BBB")], "EUR");

    assert_eq!(built.len(), 2);
    for (contract, symbol) in built.iter().zip(["AAA", "BBB"]) {
        assert_eq!(
            contract,
            &proto::Contract {
                symbol: Some(symbol.to_owned()),
                sec_type: Some("STK".to_owned()),
                exchange: Some("SMART".to_owned()),
                currency: Some("EUR".to_owned()),
                ..proto::Contract::default()
            },
            "{symbol}"
        );
        assert_eq!(contract.con_id, None);
        assert_eq!(contract.last_trade_date_or_contract_month, None);
        assert_eq!(contract.strike, None);
        assert_eq!(contract.right, None);
        assert_eq!(contract.multiplier, None);
        assert_eq!(contract.primary_exch, None);
        assert_eq!(contract.local_symbol, None);
        assert_eq!(contract.trading_class, None);
        assert_eq!(contract.sec_id_type, None);
        assert_eq!(contract.sec_id, None);
        assert_eq!(contract.description, None);
        assert_eq!(contract.issuer_id, None);
        assert_eq!(contract.include_expired, None);
        assert_eq!(contract.combo_legs_descrip, None);
        assert_eq!(contract.combo_legs.len(), 0);
        assert_eq!(contract.last_trade_date, None);
    }
}

#[test]
fn one_contract_per_name_in_the_order_given() {
    let built = contracts(&[name("ZZZ"), name("AAA")], "USD");

    let symbols: Vec<&str> = built
        .iter()
        .filter_map(|contract| contract.symbol.as_deref())
        .collect();
    assert_eq!(symbols, vec!["ZZZ", "AAA"]);
    assert_eq!(contracts(&[], "USD"), Vec::new());
}

#[test]
fn an_empty_account_currency_is_carried_through_as_written() {
    let built = contracts(&[name("AAA")], "");

    assert_eq!(built.len(), 1);
    assert_eq!(built[0].currency.as_deref(), Some(""));
}
