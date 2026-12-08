use core::fmt;

use tws_api::proto;

use crate::id::OrderId;
use crate::report::{Phase, Report, Shares};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WireError {
    MissingOrderId,
    MissingStatus,
    /// A `filled` or `remaining` string that is not an unsigned integer.
    BadQuantity(String),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingOrderId => f.write_str("message has no order id"),
            Self::MissingStatus => f.write_str("message has no order status"),
            Self::BadQuantity(quantity) => write!(f, "quantity is not a share count: {quantity:?}"),
        }
    }
}

impl core::error::Error for WireError {}

/// # Errors
///
/// A [`WireError`] when the message omits the order id or the status string,
/// or carries a quantity that is not an unsigned integer.
pub fn parse_status(msg: &proto::OrderStatus) -> Result<Report, WireError> {
    let order_id = msg
        .order_id
        .map(OrderId::new)
        .ok_or(WireError::MissingOrderId)?;
    let status = msg.status.as_deref().ok_or(WireError::MissingStatus)?;
    let filled = parse_quantity(msg.filled.as_deref())?;
    let remaining = parse_quantity(msg.remaining.as_deref())?;
    Ok(Report::Status {
        order_id,
        phase: Phase::from_wire(status),
        filled,
        remaining,
    })
}

/// The cumulative fill one status carries, beside the lifecycle's own report.
///
/// A status carries a filled count and an average price, and a caller booking
/// notional needs both. [`parse_fill`] reads `filled` the way [`parse_status`]
/// does; the two differ only on an empty string, which [`parse_fill`]
/// documents.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StatusFill {
    /// The order the status named.
    pub order_id: OrderId,
    /// Cumulative shares filled so far, not a delta.
    pub filled: Shares,
    /// Average price over those shares. `None` when the field is absent or
    /// carries a value no notional can use.
    pub average: Option<f64>,
}

/// Parses the cumulative fill a status carries, or `None` when it names none.
///
/// A message with no order id or no filled count is not a reading: the first
/// cannot be attributed to an order, and the second is a state change with
/// nothing filled yet. An empty `filled` reads as no filled count, which is
/// where this differs from [`parse_status`]: that one treats an empty string as
/// a malformed quantity, while here it is the same "nothing filled yet" the
/// tracker already reads.
///
/// A present but unusable average reads as `None`, so the consumer rejects that
/// one update and keeps going; a bad price is not worth failing the read. That
/// includes zero: IB documents `avgFillPrice` as valid only while `filled` is
/// above zero, "otherwise the price parameter will be zero", so a zero average
/// is the wire's spelling of "no price" rather than a free fill.
/// [`trading_core::fill::usable`] is the rule.
///
/// # Errors
///
/// A [`WireError`] when the message omits the order id, or carries a `filled`
/// string that is not an unsigned integer.
pub fn parse_fill(msg: &proto::OrderStatus) -> Result<Option<StatusFill>, WireError> {
    let Some(order_id) = msg.order_id.map(OrderId::new) else {
        return Err(WireError::MissingOrderId);
    };
    let Some(raw) = msg.filled.as_deref().filter(|filled| !filled.is_empty()) else {
        return Ok(None);
    };
    let filled = parse_quantity(Some(raw))?;
    let average = msg
        .avg_fill_price
        .filter(|average| trading_core::fill::usable(*average));
    Ok(Some(StatusFill {
        order_id,
        filled,
        average,
    }))
}

/// Parses an error message. The 201/202 mapping belongs to the tracker, so a
/// rejection and a cancellation reach it as the same `Error` report.
#[must_use]
pub fn parse_error(msg: &proto::ErrorMessage) -> Report {
    let order_id = msg.id.map(OrderId::new);
    let code = msg.error_code.unwrap_or_default();
    Report::Error {
        order_id,
        code,
        message: msg.error_msg.clone().unwrap_or_default(),
    }
}

/// Builds the request the client transmits. The contract and order are passed
/// through untouched: this crate models the lifecycle, not the order itself.
#[must_use]
pub fn place_request(
    id: OrderId,
    contract: &proto::Contract,
    order: &proto::Order,
) -> proto::PlaceOrderRequest {
    proto::PlaceOrderRequest {
        order_id: Some(id.get()),
        contract: Some(contract.clone()).into(),
        order: Some(order.clone()).into(),
        ..proto::PlaceOrderRequest::default()
    }
}

#[must_use]
pub fn cancel_request(id: OrderId) -> proto::CancelOrderRequest {
    proto::CancelOrderRequest {
        order_id: Some(id.get()),
        ..proto::CancelOrderRequest::default()
    }
}

/// A missing field is zero shares: TWS omits the string rather than sending
/// `"0"`, and an order that has not started filling reports nothing.
fn parse_quantity(raw: Option<&str>) -> Result<Shares, WireError> {
    let Some(raw) = raw else {
        return Ok(Shares::ZERO);
    };
    raw.parse::<u64>()
        .map(Shares::new)
        .map_err(|_| WireError::BadQuantity(raw.to_owned()))
}
