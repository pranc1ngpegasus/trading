//! IBKR's wire format, and nothing else.
//!
//! This is the only module that names `tws_api::proto`. Inbound messages are
//! parsed into the typed model, and outbound orders are built from it. A
//! message field that IBKR always sends is required here: a missing one is an
//! error, never a default. A field IBKR documents as optional is `Option` in
//! the parsed type, and the site says why.

use core::fmt;
use std::collections::BTreeMap;

use order_lifecycle::OrderId;
use tws_api::proto;

use trading_core::instrument::Instrument;
use trading_core::sizing::{Planned, Side};

/// IBKR's `ocaType` for "cancel all remaining orders with block", which gives
/// a bracket's two children overfill protection (`Order.proto:73`).
const OCA_TYPE_CANCEL_WITH_BLOCK: i32 = 1;

/// A parsed `HistoricalDataBar`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bar {
    /// Open price.
    pub open: f64,
    /// High price.
    pub high: f64,
    /// Low price.
    pub low: f64,
    /// Close price.
    pub close: f64,
    /// Traded volume, absent for anything that is not trade data
    /// (`HistoricalDataBar.proto:34`).
    pub volume: Option<f64>,
}

/// A message that cannot be parsed into the typed model.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WireError {
    /// The contract carries no `symbol`, so the position cannot be attributed.
    MissingSymbol,
    /// A field IBKR always sends is absent.
    Missing(&'static str),
    /// A decimal string that does not parse to a finite number.
    BadNumber {
        /// The proto field the string came from.
        field: &'static str,
        /// The string as it arrived.
        value: String,
    },
    /// A floating field that is NaN or infinite.
    NonFinite(&'static str),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSymbol => f.write_str("contract has no symbol"),
            Self::Missing(field) => write!(f, "message has no {field}"),
            Self::BadNumber { field, value } => {
                write!(f, "{field} is not a finite number: {value:?}")
            }
            Self::NonFinite(field) => write!(f, "{field} is not finite"),
        }
    }
}

impl core::error::Error for WireError {}

/// One tag as IBKR sent it: the number and the currency, kept apart.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Entry {
    value: String,
    currency: String,
}

/// Why one account-value update was refused.
///
/// The stream keeps the currency on every tag. A missing currency is not filled
/// in, and a second currency does not replace the first.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AccountError {
    /// `tag` arrived with no currency.
    MissingCurrency {
        /// The tag the message named.
        tag: String,
    },
    /// This update names `other` after the stream already holds `kept`.
    MixedCurrency {
        /// The currency already stored.
        kept: String,
        /// The currency this update tried to introduce.
        other: String,
    },
}

impl fmt::Display for AccountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCurrency { tag } => write!(f, "{tag} has no currency"),
            Self::MixedCurrency { kept, other } => {
                write!(f, "account value in {other} follows one in {kept}")
            }
        }
    }
}

impl core::error::Error for AccountError {}

/// The `AccountValue` stream for one account, keyed by IBKR's own tag names.
///
/// Every stored tag keeps the currency it arrived with. [`Self::insert`] refuses
/// a tag with no currency and a currency other than the one already in the
/// stream, so a reader cannot treat a mixed update as one number.
#[derive(Clone, Debug, Default)]
pub struct AccountValues(BTreeMap<String, Entry>);

impl AccountValues {
    /// Records one update, replacing any earlier value for the same key.
    ///
    /// A message with no key is the end-of-stream marker's neighbour and is
    /// ignored. An absent value is stored as the empty string, which no getter
    /// accepts as a number. The currency is stored with the tag; it is never
    /// invented.
    ///
    /// # Errors
    ///
    /// [`AccountError::MissingCurrency`] when the tag has no currency, and
    /// [`AccountError::MixedCurrency`] when it names a different currency from
    /// one already stored. Either leaves the stream unchanged.
    pub fn insert(&mut self, msg: &proto::AccountValue) -> Result<(), AccountError> {
        let Some(key) = &msg.key else {
            return Ok(());
        };
        let Some(currency) = msg
            .currency
            .as_deref()
            .filter(|currency| !currency.is_empty())
        else {
            return Err(AccountError::MissingCurrency { tag: key.clone() });
        };
        if let Some(kept) = self.currency()
            && kept != currency
        {
            return Err(AccountError::MixedCurrency {
                kept: kept.to_owned(),
                other: currency.to_owned(),
            });
        }
        self.0.insert(
            key.clone(),
            Entry {
                value: msg.value.clone().unwrap_or_default(),
                currency: currency.to_owned(),
            },
        );
        Ok(())
    }

    /// The currency shared by every stored tag, when the stream holds one.
    #[must_use]
    pub fn currency(&self) -> Option<&str> {
        self.0.values().next().map(|entry| entry.currency.as_str())
    }

    /// The currency stored with `key`, when that tag arrived.
    #[must_use]
    pub fn currency_of(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(|entry| entry.currency.as_str())
    }

    /// Account net liquidation, absent when IBKR sends no finite positive one.
    #[must_use]
    pub fn net_liquidation(&self) -> Option<f64> {
        self.number("NetLiquidation").filter(|nav| *nav > 0.0)
    }

    /// Total cash value, absent when IBKR sends no finite one.
    #[must_use]
    pub fn total_cash(&self) -> Option<f64> {
        self.number("TotalCashValue")
    }

    /// Available funds, absent when IBKR sends no finite one.
    #[must_use]
    pub fn available_funds(&self) -> Option<f64> {
        self.number("AvailableFunds")
    }

    fn number(&self, key: &str) -> Option<f64> {
        self.0
            .get(key)?
            .value
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
    }
}

/// Parses a `Position` into the instrument and its signed share count.
///
/// # Errors
///
/// [`WireError::MissingSymbol`] when the contract has no symbol,
/// [`WireError::Missing`] when `position` is absent, and
/// [`WireError::BadNumber`] when it is not a finite decimal.
pub fn parse_position(msg: &proto::Position) -> Result<(Instrument, f64), WireError> {
    let instrument = instrument_of(msg.contract.as_option())?;
    let quantity = quantity_of(msg.position.as_deref())?;
    Ok((instrument, quantity))
}

/// Parses a `PortfolioValue` into the instrument, its signed share count, and
/// the mark IBKR reports for it.
///
/// The mark is absent when IBKR omits `marketPrice`, which it does for a name
/// it has no price for; [`crate::ledger::AccountSnapshot`] treats that as no
/// usable mark rather than a zero.
///
/// # Errors
///
/// [`WireError::MissingSymbol`] when the contract has no symbol,
/// [`WireError::Missing`] when `position` is absent,
/// [`WireError::BadNumber`] when it is not a finite decimal, and
/// [`WireError::NonFinite`] when a present `marketPrice` is NaN or infinite.
pub fn parse_portfolio(
    msg: &proto::PortfolioValue,
) -> Result<(Instrument, f64, Option<f64>), WireError> {
    let instrument = instrument_of(msg.contract.as_option())?;
    let quantity = quantity_of(msg.position.as_deref())?;
    let mark = msg
        .market_price
        .map(|price| finite("marketPrice", price))
        .transpose()?;
    Ok((instrument, quantity, mark))
}

/// The currency code a contract carries.
///
/// The code is on the contract, not on the figure that came with it, so a mark
/// or a bar has none unless its contract has one. A read that needs the code
/// fails rather than passing an empty one: an empty code is not a currency, and
/// a caller's gate would read it as a mismatch it cannot explain.
///
/// # Errors
///
/// [`WireError::Missing`] when the contract is absent or carries no currency.
pub fn contract_currency(contract: Option<&proto::Contract>) -> Result<String, WireError> {
    contract
        .and_then(|contract| contract.currency.as_deref())
        .filter(|code| !code.is_empty())
        .map(str::to_owned)
        .ok_or(WireError::Missing("currency"))
}

/// Parses a `HistoricalDataBar`.
///
/// Volume arrives as a decimal string and is absent for anything that is not
/// trade data (`HistoricalDataBar.proto:34`). A present volume that is not a
/// finite decimal is an error, not a zero.
///
/// # Errors
///
/// [`WireError::Missing`] when one of OHLC is absent, [`WireError::NonFinite`]
/// when one of them is NaN or infinite, and [`WireError::BadNumber`] when
/// `volume` is present but not a finite decimal.
pub fn parse_bar(msg: &proto::HistoricalDataBar) -> Result<Bar, WireError> {
    Ok(Bar {
        open: present("open", msg.open)?,
        high: present("high", msg.high)?,
        low: present("low", msg.low)?,
        close: present("close", msg.close)?,
        volume: msg
            .volume
            .as_deref()
            .map(|raw| {
                raw.parse::<f64>()
                    .ok()
                    .filter(|volume| volume.is_finite())
                    .ok_or_else(|| WireError::BadNumber {
                        field: "volume",
                        value: raw.to_owned(),
                    })
            })
            .transpose()?,
    })
}

const fn finite(field: &'static str, value: f64) -> Result<f64, WireError> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(WireError::NonFinite(field))
    }
}

/// A field IBKR always populates. Absent and non-finite are different faults,
/// so they get different variants.
fn present(field: &'static str, value: Option<f64>) -> Result<f64, WireError> {
    finite(field, value.ok_or(WireError::Missing(field))?)
}

fn instrument_of(contract: Option<&proto::Contract>) -> Result<Instrument, WireError> {
    contract
        .and_then(|contract| contract.symbol.as_deref())
        .filter(|symbol| !symbol.is_empty())
        .map(Instrument::new)
        .ok_or(WireError::MissingSymbol)
}

fn quantity_of(position: Option<&str>) -> Result<f64, WireError> {
    let raw = position.ok_or(WireError::Missing("position"))?;
    raw.parse::<f64>()
        .ok()
        .filter(|quantity| quantity.is_finite())
        .ok_or_else(|| WireError::BadNumber {
            field: "position",
            value: raw.to_owned(),
        })
}

/// How an order is priced on the wire.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outbound {
    /// `MKT`, filled at the touch.
    Market,
    /// `LMT` at `price`.
    Limit {
        /// The limit price.
        price: f64,
    },
    /// `STP` triggered at `stop`.
    Stop {
        /// The stop trigger price.
        stop: f64,
    },
    /// `STP LMT` triggered at `stop`, working at `limit`.
    StopLimit {
        /// The stop trigger price.
        stop: f64,
        /// The limit price the order works at once triggered.
        limit: f64,
    },
    /// `TRAIL`, trailing by a fixed `amount` or a `percent` of the price.
    ///
    /// The two are mutually exclusive on the wire (`Order.proto:65`), so
    /// [`order`] refuses a `Trailing` that sets both or neither.
    Trailing {
        /// Fixed trailing amount, sent as `auxPrice`.
        amount: Option<f64>,
        /// Trailing percentage, sent as `trailingPercent`.
        percent: Option<f64>,
    },
}

/// The attributes every order in a submission shares.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OrderOptions {
    /// Time in force.
    pub tif: Tif,
    /// Whether the order may trigger or fill outside regular trading hours.
    pub outside_rth: bool,
}

/// The time in force of an order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Tif {
    /// `DAY`: valid for the trading day only.
    Day,
    /// `GTC`: good until cancelled.
    Gtc,
    /// `GTD`: good until `good_till_date`, in IBKR's `yyyymmdd hh:mm:ss` form.
    Gtd(String),
}

/// A planned order that cannot be expressed as a `proto::Order`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OrderError {
    /// The planned instrument has no name, so no contract can match it.
    Instrument,
    /// The quantity is not a finite positive number.
    Quantity,
    /// A price, stop or trailing amount is not a finite positive number, or a
    /// `Trailing` sets both forms or neither.
    Price,
}

impl fmt::Display for OrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Instrument => f.write_str("order has no instrument"),
            Self::Quantity => f.write_str("quantity is not finite and positive"),
            Self::Price => f.write_str("price is not finite and positive"),
        }
    }
}

impl core::error::Error for OrderError {}

/// Builds the single order described by `outbound` for `planned`.
///
/// `transmit` is left unset, which IBKR documents as transmitting the order
/// (`Order.proto:66`), so a lone order needs no bracket bookkeeping.
///
/// # Errors
///
/// [`OrderError::Instrument`] when the planned instrument has no name,
/// [`OrderError::Quantity`] when the planned quantity is not finite and
/// positive, and [`OrderError::Price`] when the outbound price is not finite
/// and positive.
pub fn order(
    planned: &Planned,
    outbound: &Outbound,
    options: &OrderOptions,
) -> Result<proto::Order, OrderError> {
    if planned.instrument.as_str().is_empty() {
        return Err(OrderError::Instrument);
    }
    let action = match &planned.side {
        Side::Buy => "BUY",
        Side::Sell => "SELL",
    };
    let mut message = build(action, planned.quantity, outbound)?;
    let (tif, good_till_date) = match &options.tif {
        Tif::Day => ("DAY", None),
        Tif::Gtc => ("GTC", None),
        Tif::Gtd(date) => ("GTD", Some(date.clone())),
    };
    message.tif = Some(tif.to_owned());
    message.good_till_date = good_till_date;
    // IBKR's own default is false, so an unset field already means "regular
    // hours only"; set it only when the caller asks for the extension.
    message.outside_rth = options.outside_rth.then_some(true);
    Ok(message)
}

/// One protective leg of a bracket: the exit, and how much of it to exit.
#[derive(Clone, Debug, PartialEq)]
pub struct Protective {
    /// How the exit is priced.
    pub kind: Outbound,
    /// How much of the entry this leg closes. Must be finite and positive;
    /// [`orders`] refuses anything else.
    pub quantity: f64,
}

/// An entry with one or two protective exits, sent as one atomic submission.
#[derive(Clone, Debug)]
pub struct Bracket {
    /// The entry side. The protective legs take the opposite side. The spec's
    /// field list omits a direction, and `orders` has no `Planned` to read one
    /// from, so it lives here.
    pub side: Side,
    /// How the entry is priced.
    pub entry: Outbound,
    /// The entry quantity.
    pub quantity: f64,
    /// The `LMT` or `TRAIL` exit above the entry.
    pub take_profit: Option<Protective>,
    /// The `STP` or `STP LMT` exit below the entry.
    pub stop_loss: Option<Protective>,
    /// The `ocaGroup` shared by the protective legs.
    pub oca_group: String,
}

/// A bracket that cannot be expressed as a list of orders.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BracketError {
    /// Both protective legs are absent, so there is no bracket to send.
    Empty,
    /// An entry or protective quantity is not finite and positive.
    Quantity,
    /// A leg's price, stop or trailing amount is not finite and positive.
    Price,
    /// The `ocaGroup` is empty, so the legs would not cancel each other.
    OcaGroupEmpty,
    /// `contract` names a symbol other than `instrument`, so the orders would
    /// be routed for the wrong contract.
    Instrument,
}

impl fmt::Display for BracketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("bracket has no protective leg"),
            Self::Quantity => f.write_str("quantity is not finite and positive"),
            Self::Price => f.write_str("price is not finite and positive"),
            Self::OcaGroupEmpty => f.write_str("bracket has no ocaGroup"),
            Self::Instrument => f.write_str("contract does not name the instrument"),
        }
    }
}

impl core::error::Error for BracketError {}

/// Builds the orders of one bracket: the entry first, then `take_profit`, then
/// `stop_loss`.
///
/// The entry is untransmitted, and so is every child but the last: TWS releases
/// the bracket only when the final message carries `transmit = true`, so
/// nothing reaches the exchange before all of it exists (`Order.proto:66`).
/// Each child carries `parent_id`, the shared OCA group, and
/// `ocaType = 1` so filling one cancels the other with overfill protection.
/// TWS assigns no time in force here, so the field is unset and the broker
/// default of `DAY` applies (`Order.java:65`).
///
/// # Errors
///
/// [`BracketError::Empty`] when both protective legs are absent,
/// [`BracketError::OcaGroupEmpty`] when `oca_group` is empty,
/// [`BracketError::Instrument`] when `contract` names a symbol other than
/// `instrument`,
/// [`BracketError::Quantity`] when a quantity is not finite and positive, and
/// [`BracketError::Price`] when a leg's price is not finite and positive.
pub fn orders(
    bracket: &Bracket,
    instrument: &Instrument,
    contract: &proto::Contract,
    id: OrderId,
) -> Result<Vec<proto::Order>, BracketError> {
    if bracket.oca_group.is_empty() {
        return Err(BracketError::OcaGroupEmpty);
    }
    let legs: Vec<&Protective> = [bracket.take_profit.as_ref(), bracket.stop_loss.as_ref()]
        .into_iter()
        .flatten()
        .collect();
    if legs.is_empty() {
        return Err(BracketError::Empty);
    }
    if contract
        .symbol
        .as_deref()
        .is_some_and(|symbol| symbol != instrument.as_str())
    {
        return Err(BracketError::Instrument);
    }

    let (entry_action, exit_action) = match &bracket.side {
        Side::Buy => ("BUY", "SELL"),
        Side::Sell => ("SELL", "BUY"),
    };
    let mut messages = Vec::with_capacity(1 + legs.len());
    let mut entry = build(entry_action, bracket.quantity, &bracket.entry).map_err(leg)?;
    entry.transmit = Some(false);
    messages.push(entry);
    for protective in legs {
        let mut message = build(exit_action, protective.quantity, &protective.kind).map_err(leg)?;
        message.parent_id = Some(id.get());
        message.oca_group = Some(bracket.oca_group.clone());
        message.oca_type = Some(OCA_TYPE_CANCEL_WITH_BLOCK);
        message.transmit = Some(false);
        messages.push(message);
    }
    let last = messages.last_mut().ok_or(BracketError::Empty)?;
    last.transmit = Some(true);
    Ok(messages)
}

const fn leg(error: OrderError) -> BracketError {
    match error {
        OrderError::Instrument => BracketError::Instrument,
        OrderError::Quantity => BracketError::Quantity,
        OrderError::Price => BracketError::Price,
    }
}

fn build(action: &str, quantity: f64, outbound: &Outbound) -> Result<proto::Order, OrderError> {
    if !quantity.is_finite() || quantity <= 0.0 {
        return Err(OrderError::Quantity);
    }
    let (order_type, lmt_price, aux_price, trailing_percent) = match outbound {
        Outbound::Market => ("MKT", None, None, None),
        Outbound::Limit { price } => ("LMT", Some(price_of(*price)?), None, None),
        Outbound::Stop { stop } => ("STP", None, Some(price_of(*stop)?), None),
        Outbound::StopLimit { stop, limit } => (
            "STP LMT",
            Some(price_of(*limit)?),
            Some(price_of(*stop)?),
            None,
        ),
        Outbound::Trailing {
            amount: Some(amount),
            percent: None,
        } => ("TRAIL", None, Some(price_of(*amount)?), None),
        Outbound::Trailing {
            amount: None,
            percent: Some(percent),
        } => ("TRAIL", None, None, Some(price_of(*percent)?)),
        Outbound::Trailing { .. } => return Err(OrderError::Price),
    };
    Ok(proto::Order {
        action: Some(action.to_owned()),
        total_quantity: Some(format!("{quantity}")),
        order_type: Some(order_type.to_owned()),
        lmt_price,
        aux_price,
        trailing_percent,
        ..proto::Order::default()
    })
}

fn price_of(price: f64) -> Result<f64, OrderError> {
    if price.is_finite() && price > 0.0 {
        Ok(price)
    } else {
        Err(OrderError::Price)
    }
}
