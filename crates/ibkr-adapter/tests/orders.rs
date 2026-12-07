// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use ibkr_adapter::{
    AccountError, AccountValues, Bar, Bracket, BracketError, OrderError, OrderOptions, Outbound,
    Protective, Tif, WireError, contract_currency, order, orders, parse_bar, parse_portfolio,
    parse_position,
};
use order_lifecycle::OrderId;
use trading_core::instrument::Instrument;
use trading_core::sizing::{Phase, Planned, Side};
use tws_api::proto;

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

fn contract(symbol: &str) -> proto::Contract {
    proto::Contract {
        symbol: Some(symbol.into()),
        ..proto::Contract::default()
    }
}

fn position(symbol: Option<&str>, quantity: Option<&str>) -> proto::Position {
    proto::Position {
        contract: symbol.map(contract).into(),
        position: quantity.map(Into::into),
        ..proto::Position::default()
    }
}

fn portfolio(
    symbol: Option<&str>,
    quantity: Option<&str>,
    mark: Option<f64>,
) -> proto::PortfolioValue {
    proto::PortfolioValue {
        contract: symbol.map(contract).into(),
        position: quantity.map(Into::into),
        market_price: mark,
        ..proto::PortfolioValue::default()
    }
}

fn account_value(key: &str, value: &str) -> proto::AccountValue {
    proto::AccountValue {
        key: Some(key.into()),
        value: Some(value.into()),
        currency: Some("USD".into()),
        ..proto::AccountValue::default()
    }
}

fn bracket(entry: Outbound) -> Bracket {
    Bracket {
        side: Side::Buy,
        entry,
        quantity: 100.0,
        take_profit: Some(Protective {
            kind: Outbound::Limit { price: 110.0 },
            quantity: 100.0,
        }),
        stop_loss: Some(Protective {
            kind: Outbound::Stop { stop: 90.0 },
            quantity: 100.0,
        }),
        oca_group: "brk-1".into(),
    }
}

#[test]
fn market_order_carries_a_decimal_quantity_and_a_day_tif() {
    let message = order(&planned(Side::Buy, 100.0), &Outbound::Market, &day()).expect("order");
    assert_eq!(message.action.as_deref(), Some("BUY"));
    assert_eq!(message.order_type.as_deref(), Some("MKT"));
    assert_eq!(message.total_quantity.as_deref(), Some("100"));
    assert_eq!(message.tif.as_deref(), Some("DAY"));
    assert_eq!(message.lmt_price, None);
    assert_eq!(message.aux_price, None);
    // A lone order is transmitted by IBKR's default, so the field stays unset.
    assert_eq!(message.transmit, None);
}

#[test]
fn sell_side_maps_to_sell_and_fractional_quantity_stays_decimal() {
    let message = order(&planned(Side::Sell, 1.5), &Outbound::Market, &day()).expect("order");
    assert_eq!(message.action.as_deref(), Some("SELL"));
    assert_eq!(message.total_quantity.as_deref(), Some("1.5"));
}

#[test]
fn limit_order_sets_lmt_price_and_nothing_else() {
    let message = order(
        &planned(Side::Buy, 10.0),
        &Outbound::Limit { price: 101.25 },
        &day(),
    )
    .expect("order");
    assert_eq!(message.order_type.as_deref(), Some("LMT"));
    assert_eq!(message.lmt_price, Some(101.25));
    assert_eq!(message.aux_price, None);
    assert_eq!(message.trailing_percent, None);
}

#[test]
fn stop_order_sets_aux_price() {
    let message = order(
        &planned(Side::Sell, 10.0),
        &Outbound::Stop { stop: 95.0 },
        &day(),
    )
    .expect("order");
    assert_eq!(message.order_type.as_deref(), Some("STP"));
    assert_eq!(message.aux_price, Some(95.0));
    assert_eq!(message.lmt_price, None);
}

#[test]
fn stop_limit_order_uses_the_ibkr_two_word_order_type() {
    let message = order(
        &planned(Side::Sell, 10.0),
        &Outbound::StopLimit {
            stop: 95.0,
            limit: 94.0,
        },
        &day(),
    )
    .expect("order");
    assert_eq!(message.order_type.as_deref(), Some("STP LMT"));
    assert_eq!(message.aux_price, Some(95.0));
    assert_eq!(message.lmt_price, Some(94.0));
}

#[test]
fn trailing_order_sends_an_amount_or_a_percent_never_both() {
    let amount = order(
        &planned(Side::Sell, 10.0),
        &Outbound::Trailing {
            amount: Some(2.5),
            percent: None,
        },
        &day(),
    )
    .expect("order");
    assert_eq!(amount.order_type.as_deref(), Some("TRAIL"));
    assert_eq!(amount.aux_price, Some(2.5));
    assert_eq!(amount.trailing_percent, None);

    let percent = order(
        &planned(Side::Sell, 10.0),
        &Outbound::Trailing {
            amount: None,
            percent: Some(1.0),
        },
        &day(),
    )
    .expect("order");
    assert_eq!(percent.order_type.as_deref(), Some("TRAIL"));
    assert_eq!(percent.trailing_percent, Some(1.0));
    assert_eq!(percent.aux_price, None);
}

#[test]
fn trailing_order_refuses_both_forms_and_neither() {
    for kind in [
        Outbound::Trailing {
            amount: Some(2.5),
            percent: Some(1.0),
        },
        Outbound::Trailing {
            amount: None,
            percent: None,
        },
    ] {
        let error = order(&planned(Side::Sell, 10.0), &kind, &day()).expect_err("both or neither");
        assert_eq!(error, OrderError::Price);
    }
}

#[test]
fn tif_maps_to_gtd_with_its_date() {
    let options = OrderOptions {
        tif: Tif::Gtd("20261231 16:00:00".into()),
        outside_rth: true,
    };
    let message = order(&planned(Side::Buy, 1.0), &Outbound::Market, &options).expect("order");
    assert_eq!(message.tif.as_deref(), Some("GTD"));
    assert_eq!(message.good_till_date.as_deref(), Some("20261231 16:00:00"));
    assert_eq!(message.outside_rth, Some(true));

    let gtc = order(
        &planned(Side::Buy, 1.0),
        &Outbound::Market,
        &OrderOptions {
            tif: Tif::Gtc,
            outside_rth: false,
        },
    )
    .expect("order");
    assert_eq!(gtc.tif.as_deref(), Some("GTC"));
    assert_eq!(gtc.good_till_date, None);
    assert_eq!(gtc.outside_rth, None);
}

#[test]
fn order_refuses_a_bad_quantity_or_price() {
    assert_eq!(
        order(&planned(Side::Buy, 0.0), &Outbound::Market, &day()).expect_err("zero"),
        OrderError::Quantity
    );
    assert_eq!(
        order(
            &planned(Side::Buy, 10.0),
            &Outbound::Limit { price: f64::NAN },
            &day()
        )
        .expect_err("nan price"),
        OrderError::Price
    );
    assert_eq!(
        order(
            &planned(Side::Buy, 10.0),
            &Outbound::Stop { stop: -1.0 },
            &day()
        )
        .expect_err("negative stop"),
        OrderError::Price
    );
    // Zero is not a price: a limit of 0 would be read by TWS as "no limit".
    assert_eq!(
        order(
            &planned(Side::Buy, 10.0),
            &Outbound::Limit { price: 0.0 },
            &day()
        )
        .expect_err("zero limit price"),
        OrderError::Price
    );
    // The smallest positive price is accepted, so the guard is `> 0` and not
    // `>= 0` or something stricter.
    let smallest = f64::MIN_POSITIVE;
    let message = order(
        &planned(Side::Buy, 10.0),
        &Outbound::Limit { price: smallest },
        &day(),
    )
    .expect("the smallest positive price is a price");
    assert_eq!(message.lmt_price, Some(smallest));
}

#[test]
fn bracket_links_children_and_only_the_last_transmits() {
    let messages = orders(
        &bracket(Outbound::Market),
        &Instrument::new("AAPL"),
        &contract("AAPL"),
        OrderId::new(42),
    )
    .expect("bracket");

    assert_eq!(messages.len(), 3);
    let [entry, take_profit, stop_loss] = messages.as_slice() else {
        panic!("a bracket with two legs is three messages");
    };

    assert_eq!(entry.order_type.as_deref(), Some("MKT"));
    assert_eq!(entry.transmit, Some(false));
    assert_eq!(entry.parent_id, None);
    assert_eq!(entry.oca_group, None);

    assert_eq!(take_profit.order_type.as_deref(), Some("LMT"));
    assert_eq!(take_profit.action.as_deref(), Some("SELL"));
    assert_eq!(take_profit.parent_id, Some(42));
    assert_eq!(take_profit.oca_group.as_deref(), Some("brk-1"));
    assert_eq!(take_profit.oca_type, Some(1));
    assert_eq!(take_profit.transmit, Some(false));

    assert_eq!(stop_loss.order_type.as_deref(), Some("STP"));
    assert_eq!(stop_loss.parent_id, Some(42));
    assert_eq!(stop_loss.oca_group.as_deref(), Some("brk-1"));
    assert_eq!(stop_loss.oca_type, Some(1));
    assert_eq!(stop_loss.transmit, Some(true));
}

#[test]
fn bracket_carries_the_planned_quantity_on_every_leg() {
    let messages = orders(
        &bracket(Outbound::Limit { price: 100.0 }),
        &Instrument::new("AAPL"),
        &contract("AAPL"),
        OrderId::new(7),
    )
    .expect("bracket");
    let quantities: Vec<&str> = messages
        .iter()
        .filter_map(|message| message.total_quantity.as_deref())
        .collect();
    assert_eq!(quantities, ["100", "100", "100"]);
}

#[test]
fn bracket_takes_the_opposite_side_of_a_short_entry() {
    let mut short = bracket(Outbound::Market);
    short.side = Side::Sell;
    short.stop_loss = None;
    let messages = orders(
        &short,
        &Instrument::new("AAPL"),
        &contract("AAPL"),
        OrderId::new(9),
    )
    .expect("bracket with one leg");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].action.as_deref(), Some("SELL"));
    assert_eq!(messages[1].action.as_deref(), Some("BUY"));
    assert_eq!(messages[1].transmit, Some(true));
}

#[test]
fn bracket_refuses_an_empty_or_unnamed_group() {
    let mut empty = bracket(Outbound::Market);
    empty.take_profit = None;
    empty.stop_loss = None;
    let error = orders(
        &empty,
        &Instrument::new("AAPL"),
        &contract("AAPL"),
        OrderId::new(1),
    )
    .expect_err("no legs");
    assert_eq!(error, BracketError::Empty);

    let mut unnamed = bracket(Outbound::Market);
    unnamed.oca_group = String::new();
    let error = orders(
        &unnamed,
        &Instrument::new("AAPL"),
        &contract("AAPL"),
        OrderId::new(1),
    )
    .expect_err("no group");
    assert_eq!(error, BracketError::OcaGroupEmpty);
}

#[test]
fn bracket_refuses_a_contract_for_another_instrument() {
    let error = orders(
        &bracket(Outbound::Market),
        &Instrument::new("AAPL"),
        &contract("MSFT"),
        OrderId::new(1),
    )
    .expect_err("wrong contract");
    assert_eq!(error, BracketError::Instrument);
}

#[test]
fn position_keeps_its_sign() {
    let (instrument, long) = parse_position(&position(Some("AAPL"), Some("250"))).expect("long");
    assert_eq!(instrument, Instrument::new("AAPL"));
    assert_eq!(long, 250.0);

    let (_, short) = parse_position(&position(Some("AAPL"), Some("-40"))).expect("short");
    assert_eq!(short, -40.0);
}

#[test]
fn position_rejects_a_missing_symbol_or_a_non_numeric_quantity() {
    assert_eq!(
        parse_position(&position(None, Some("10"))).expect_err("no symbol"),
        WireError::MissingSymbol
    );
    assert_eq!(
        parse_position(&position(Some("AAPL"), Some("ten"))).expect_err("bad quantity"),
        WireError::BadNumber {
            field: "position",
            value: "ten".into()
        }
    );
    assert_eq!(
        parse_position(&position(Some("AAPL"), None)).expect_err("no quantity"),
        WireError::Missing("position")
    );
}

#[test]
fn portfolio_keeps_its_sign_and_tolerates_an_absent_mark() {
    let (instrument, quantity, mark) =
        parse_portfolio(&portfolio(Some("AAPL"), Some("-12"), Some(101.5))).expect("marked");
    assert_eq!(instrument, Instrument::new("AAPL"));
    assert_eq!(quantity, -12.0);
    assert_eq!(mark, Some(101.5));

    // IBKR sends no market price for a name it has no price for.
    let (_, _, mark) =
        parse_portfolio(&portfolio(Some("AAPL"), Some("12"), None)).expect("unmarked");
    assert_eq!(mark, None);
}

#[test]
fn portfolio_rejects_a_missing_symbol_or_a_non_numeric_quantity() {
    assert_eq!(
        parse_portfolio(&portfolio(None, Some("1"), Some(1.0))).expect_err("no symbol"),
        WireError::MissingSymbol
    );
    assert_eq!(
        parse_portfolio(&portfolio(Some("AAPL"), Some("NaN"), Some(1.0)))
            .expect_err("nan quantity"),
        WireError::BadNumber {
            field: "position",
            value: "NaN".into()
        }
    );
}

#[test]
fn portfolio_rejects_a_non_finite_mark() {
    assert_eq!(
        parse_portfolio(&portfolio(Some("AAPL"), Some("1"), Some(f64::INFINITY)))
            .expect_err("infinite mark"),
        WireError::NonFinite("marketPrice")
    );
}

#[test]
fn bar_parses_ohlc_and_an_optional_volume() {
    let bar = parse_bar(&proto::HistoricalDataBar {
        open: Some(100.0),
        high: Some(103.0),
        low: Some(99.0),
        close: Some(102.0),
        volume: Some("12345".into()),
        ..proto::HistoricalDataBar::default()
    })
    .expect("bar");
    assert_eq!(
        bar,
        Bar {
            open: 100.0,
            high: 103.0,
            low: 99.0,
            close: 102.0,
            volume: Some(12345.0),
        }
    );

    let unquoted = parse_bar(&proto::HistoricalDataBar {
        open: Some(1.0),
        high: Some(1.0),
        low: Some(1.0),
        close: Some(1.0),
        ..proto::HistoricalDataBar::default()
    })
    .expect("bar");
    assert_eq!(unquoted.volume, None);
}

#[test]
fn bar_rejects_a_missing_price_or_a_non_numeric_volume() {
    assert_eq!(
        parse_bar(&proto::HistoricalDataBar {
            open: Some(1.0),
            high: Some(1.0),
            low: Some(1.0),
            ..proto::HistoricalDataBar::default()
        })
        .expect_err("no close"),
        WireError::Missing("close")
    );
    assert_eq!(
        parse_bar(&proto::HistoricalDataBar {
            open: Some(1.0),
            high: Some(f64::NAN),
            low: Some(1.0),
            close: Some(1.0),
            ..proto::HistoricalDataBar::default()
        })
        .expect_err("nan high"),
        WireError::NonFinite("high")
    );
    assert_eq!(
        parse_bar(&proto::HistoricalDataBar {
            open: Some(1.0),
            high: Some(1.0),
            low: Some(1.0),
            close: Some(1.0),
            volume: Some("lots".into()),
            ..proto::HistoricalDataBar::default()
        })
        .expect_err("bad volume"),
        WireError::BadNumber {
            field: "volume",
            value: "lots".into()
        }
    );
}

#[test]
fn account_values_read_the_three_tags_the_ledger_needs() {
    let mut values = AccountValues::default();
    for (key, value) in [
        ("NetLiquidation", "1000000.50"),
        ("TotalCashValue", "250000"),
        ("AvailableFunds", "-1500.25"),
    ] {
        values.insert(&account_value(key, value)).expect("value");
    }
    assert_eq!(values.net_liquidation(), Some(1_000_000.50));
    assert_eq!(values.total_cash(), Some(250_000.0));
    assert_eq!(values.available_funds(), Some(-1500.25));
    assert_eq!(values.currency(), Some("USD"));
    assert_eq!(values.currency_of("NetLiquidation"), Some("USD"));
    assert_eq!(values.currency_of("TotalCashValue"), Some("USD"));
}

#[test]
fn account_values_ignore_a_non_finite_or_absent_value() {
    let mut values = AccountValues::default();
    values
        .insert(&account_value("NetLiquidation", "NaN"))
        .expect("value");
    values
        .insert(&account_value("TotalCashValue", "inf"))
        .expect("value");
    values
        .insert(&account_value("AvailableFunds", ""))
        .expect("value");
    // IBKR can report a non-positive net liquidation on a wiped-out account.
    values
        .insert(&account_value("NetLiquidation", "0"))
        .expect("value");
    assert_eq!(values.net_liquidation(), None);
    assert_eq!(values.total_cash(), None);
    assert_eq!(values.available_funds(), None);
}

#[test]
fn account_values_ignore_a_message_with_no_key() {
    let mut values = AccountValues::default();
    values
        .insert(&account_value("NetLiquidation", "5"))
        .expect("value");
    values
        .insert(&proto::AccountValue {
            value: Some("6".into()),
            currency: Some("JPY".into()),
            ..proto::AccountValue::default()
        })
        .expect("no key");
    assert_eq!(values.net_liquidation(), Some(5.0));
    assert_eq!(values.currency(), Some("USD"));
}

#[test]
fn account_values_keep_the_currency_and_refuse_a_missing_one() {
    let mut values = AccountValues::default();
    let missing = values
        .insert(&proto::AccountValue {
            key: Some("NetLiquidation".into()),
            value: Some("5".into()),
            ..proto::AccountValue::default()
        })
        .expect_err("no currency");
    assert_eq!(
        missing,
        AccountError::MissingCurrency {
            tag: "NetLiquidation".into()
        }
    );
    assert_eq!(values.net_liquidation(), None);
    assert_eq!(values.currency(), None);

    let empty = values
        .insert(&proto::AccountValue {
            key: Some("NetLiquidation".into()),
            value: Some("5".into()),
            currency: Some(String::new()),
            ..proto::AccountValue::default()
        })
        .expect_err("empty currency");
    assert_eq!(
        empty,
        AccountError::MissingCurrency {
            tag: "NetLiquidation".into()
        }
    );
}

#[test]
fn account_values_refuse_a_second_currency() {
    let mut values = AccountValues::default();
    values
        .insert(&account_value("NetLiquidation", "5"))
        .expect("usd");
    let mixed = values
        .insert(&proto::AccountValue {
            key: Some("TotalCashValue".into()),
            value: Some("1".into()),
            currency: Some("JPY".into()),
            ..proto::AccountValue::default()
        })
        .expect_err("second currency");
    assert_eq!(
        mixed,
        AccountError::MixedCurrency {
            kept: "USD".into(),
            other: "JPY".into()
        }
    );
    assert_eq!(values.total_cash(), None);
    assert_eq!(values.currency(), Some("USD"));
    assert_eq!(values.net_liquidation(), Some(5.0));
}

#[test]
fn a_contract_currency_is_echoed_and_an_absent_one_fails() {
    let named = proto::Contract {
        symbol: Some("AAPL".into()),
        currency: Some("USD".into()),
        ..proto::Contract::default()
    };
    assert_eq!(
        contract_currency(Some(&named)).expect("named"),
        "USD".to_owned()
    );
    assert_eq!(
        contract_currency(Some(&contract("AAPL"))).expect_err("no currency"),
        WireError::Missing("currency")
    );
    assert_eq!(
        contract_currency(None).expect_err("no contract"),
        WireError::Missing("currency")
    );
}
