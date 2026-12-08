//! The session: handshake, one snapshot, the caller's orders, their status.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use ibkr_adapter::{
    AccountValues, Bar, OrderOptions, Outbound, contract_currency, order, parse_bar,
    parse_portfolio, parse_position, work_of,
};
use order_lifecycle::boundary::{
    cancel_request, parse_error, parse_fill, parse_status, place_request,
};
use order_lifecycle::{
    Applied, ApplyError, OrderId, Outcome, Report, Shares, StatusFill, TrackedPhase,
};
use trading_core::instrument::Instrument;
use trading_core::intent::{OrderTag, Work};
use trading_core::policy::CivilDate;
use trading_core::sizing::Planned;
use tws_api::proto;

use crate::error::Error;
use crate::wire::{
    ACCOUNT_DATA, ALL_OPEN_ORDERS, CANCEL_ORDER, CANCEL_POSITIONS, HISTORICAL_REQUEST, Incoming,
    PLACE_ORDER, POSITIONS, START_API, broker, is_notice, read_handshake, read_incoming,
    write_message, write_preamble,
};

/// Format `2` on a historical request: bar dates come back as epoch seconds.
const EPOCH_DATE: i32 = 2;

/// Account values, positions, and portfolio marks from one snapshot.
///
/// [`AccountValues`] keeps the currency on each tag. A read that returns has a
/// finite positive net liquidation; the currency is the one the values carried.
#[derive(Clone, Debug)]
pub struct Account {
    /// Tags, numbers, and currencies.
    pub values: AccountValues,
    /// Signed share counts. A name the broker did not report is absent.
    pub positions: BTreeMap<Instrument, f64>,
    /// Positive marks, each with the currency its contract carried.
    pub marks: BTreeMap<Instrument, Mark>,
}

/// A portfolio mark and the currency code the wire said it was in.
///
/// The code is kept rather than assumed: a mark in another currency is what a
/// caller's currency gate has to see, and filling the account code in here
/// would hide it.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    /// Positive price of one unit.
    pub price: f64,
    /// The contract's currency code.
    pub currency: String,
}

/// An order the broker still has working, for a later risk reservation.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkingOrder {
    /// The broker's order id.
    pub id: OrderId,
    /// The contract's symbol.
    pub instrument: Instrument,
    /// Signed shares still unfilled. A buy is positive and a sell is negative.
    pub remaining: f64,
}

/// One name's daily bars, oldest first.
#[derive(Clone, Debug, PartialEq)]
pub struct DailyBars {
    /// The contract's symbol.
    pub instrument: Instrument,
    /// The currency the request named for this contract, echoed from it.
    ///
    /// A historical message carries no currency of its own, so the code here is
    /// the one on the contract the caller sent. An unset code fails the read
    /// rather than passing an empty one to a caller's gate.
    pub currency: String,
    /// Parsed bars. The close is the field a signal reads.
    pub bars: Vec<Bar>,
    /// Date of the last bar, which is the close a session clock is keyed on.
    ///
    /// [`None`] when the series is empty.
    pub last_date: Option<CivilDate>,
}

/// What one session's reads returned.
#[derive(Clone, Debug)]
pub struct Session {
    /// The account snapshot.
    pub account: Account,
    /// Open orders. Empty only when the broker reported none.
    pub open_orders: Vec<WorkingOrder>,
    /// One series per requested name, in the request's order.
    pub bars: Vec<DailyBars>,
}

/// One status or error after it has been handed to [`order_lifecycle`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusUpdate {
    /// The order the report named.
    pub id: OrderId,
    /// What the reducer did with the report: the entry it recorded, or the
    /// observation it produced without recording one.
    pub applied: Applied,
}

/// A connection to TWS or Gateway.
///
/// [`Self::connect`] is the constructor that opens a socket. [`Self::start`]
/// runs the same handshake on a stream the caller already holds.
#[derive(Debug)]
pub struct Client<S> {
    stream: S,
    server_version: i32,
    connection_time: String,
    next_id: Option<OrderId>,
    next_request: i32,
    /// The account whose values this session read. Positions and open orders
    /// outside it are not part of that account's book.
    account: Option<String>,
    book: BTreeMap<OrderId, order_lifecycle::Order>,
    /// The latest cumulative fill per order, from every status read.
    ///
    /// Keyed by order because a status reports a cumulative total: only the
    /// latest one per order can move a notional. A status enters this buffer as
    /// the venue reported it, whether or not the lifecycle accepted it, with one
    /// exception: a status that carries no usable average price does not replace
    /// a priced one for the same order ([`note_fill`]). [`Self::drain_fills`]
    /// hands the set out and clears it.
    fills: BTreeMap<OrderId, StatusFill>,
    poisoned: bool,
}

impl Client<TcpStream> {
    /// Opens a TCP connection to `host` and `port` and completes the handshake.
    ///
    /// `timeout` bounds the connect and every later read and write. Zero is
    /// refused: a timeout of nothing cannot finish a read.
    ///
    /// # Errors
    ///
    /// [`Error::Timeout`] when `timeout` is zero, [`Error::Connect`] when no
    /// address accepts the connection, and whatever [`Self::start`] returns
    /// once the socket is up.
    pub fn connect(
        host: &str,
        port: u16,
        client_id: i32,
        timeout: Duration,
    ) -> Result<Self, Error> {
        if timeout.is_zero() {
            return Err(Error::Timeout);
        }
        let stream = dial(host, port, timeout)?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|error| Error::Io(error.kind()))?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|error| Error::Io(error.kind()))?;
        stream
            .set_nodelay(true)
            .map_err(|error| Error::Io(error.kind()))?;
        Self::start(stream, client_id)
    }
}

impl<S: Read + Write> Client<S> {
    /// Completes the handshake on `stream` and waits for `NextValidId`.
    ///
    /// # Errors
    ///
    /// [`Error::Handshake`] when the greeting is not a version and a time,
    /// [`Error::ServerVersion`] when the server is too old for these messages,
    /// [`Error::Dropped`] or [`Error::Timeout`] when the stream fails, and
    /// [`Error::OrderId`] when `NextValidId` omits the id.
    pub fn start(mut stream: S, client_id: i32) -> Result<Self, Error> {
        write_preamble(&mut stream)?;
        let (server_version, connection_time) = read_handshake(&mut stream)?;
        write_message(
            &mut stream,
            START_API,
            &proto::StartApiRequest {
                client_id: Some(client_id),
                ..proto::StartApiRequest::default()
            },
        )?;
        let next_id = read_next_id(&mut stream)?;
        Ok(Self {
            stream,
            server_version,
            connection_time,
            next_id: Some(next_id),
            next_request: 1,
            account: None,
            book: BTreeMap::new(),
            fills: BTreeMap::new(),
            poisoned: false,
        })
    }

    /// The server version from the handshake.
    #[must_use]
    pub const fn server_version(&self) -> i32 {
        self.server_version
    }

    /// The connection time from the handshake, as the server sent it.
    #[must_use]
    pub fn connection_time(&self) -> &str {
        &self.connection_time
    }

    /// The next order id, from `NextValidId` and advanced once per place.
    #[must_use]
    pub const fn next_order_id(&self) -> Option<OrderId> {
        self.next_id
    }

    /// Reads the account, the open orders, and one daily series per name.
    ///
    /// # Errors
    ///
    /// [`Error::Duration`] when `duration` is empty, [`Error::Symbol`] when a
    /// name has no symbol, and whatever the three reads return. A failure
    /// closes the session.
    pub fn read_session(
        &mut self,
        names: &[proto::Contract],
        duration: &str,
    ) -> Result<Session, Error> {
        self.live()?;
        if duration.is_empty() {
            return Err(Error::Duration);
        }
        for name in names {
            instrument_of(name)?;
        }
        Ok(Session {
            account: self.read_account()?,
            open_orders: self.read_open_orders()?,
            bars: self.read_daily_bars(names, duration)?,
        })
    }

    /// Account values, positions, and portfolio marks.
    ///
    /// The account code is left unset, so the broker answers for the session
    /// account. No currency is filled in. `reqPositions` also delivers every
    /// associated account; a position is kept only when its account is the one
    /// named on the values. After the snapshot the client unsubscribes, so the
    /// next read is not a stream of updates.
    ///
    /// # Errors
    ///
    /// [`Error::NetLiquidation`] when the stream ends without a finite positive
    /// net liquidation, [`Error::Account`] when a value has no currency or the
    /// stream names two, [`Error::AccountScope`] when a value or a position has
    /// no account or the values name two accounts, [`Error::Dropped`] when the
    /// socket closes first, and [`Error::Closed`] when a previous read already
    /// failed.
    pub fn read_account(&mut self) -> Result<Account, Error> {
        self.live()?;
        if let Err(error) = self.subscribe_account() {
            return self.fail(error);
        }
        let collected = self.collect_account();
        let (account_id, account) = self.finish(collected)?;
        self.account = Some(account_id);
        if let Err(error) = self.unsubscribe_account() {
            return self.fail(error);
        }
        Ok(account)
    }

    /// Open orders on the account this session read, so a later risk check can
    /// reserve the unfilled shares.
    ///
    /// The request is `reqAllOpenOrders`. `reqOpenOrders` would return only
    /// this client's orders, and an empty answer from it would not mean the
    /// account has no order from another client. An empty vector is returned
    /// only after `OpenOrdersEnd` when the broker sent no orders. An order for
    /// another account is left out. A row whose remaining quantity is zero is
    /// left out too, because it is not an open order. An order with no account,
    /// or one on this account with no remaining quantity at all, fails the
    /// read. The session then closes, so a later [`Self::place`] does not run.
    ///
    /// # Errors
    ///
    /// [`Error::AccountScope`], [`Error::Quantity`], [`Error::Dropped`],
    /// [`Error::Broker`], and [`Error::Closed`].
    pub fn read_open_orders(&mut self) -> Result<Vec<WorkingOrder>, Error> {
        self.live()?;
        if let Err(error) = write_message(
            &mut self.stream,
            ALL_OPEN_ORDERS,
            &proto::AllOpenOrdersRequest::default(),
        ) {
            return self.fail(error);
        }
        let collected = self.collect_open_orders();
        self.finish(collected)
    }

    /// One daily `TRADES` series per name, oldest first.
    ///
    /// The bar size is `1 day`, regular hours only, ending at the broker's
    /// present. `duration` is the caller's IBKR duration string and is sent
    /// unchanged. Dates must be epoch seconds and non-decreasing; this client
    /// does not reorder a series.
    ///
    /// # Errors
    ///
    /// [`Error::Duration`] when `duration` is empty, [`Error::Symbol`] when a
    /// name has no symbol, [`Error::BarOrder`] when the dates run backwards,
    /// and [`Error::BarDate`] when a bar has no date.
    pub fn read_daily_bars(
        &mut self,
        names: &[proto::Contract],
        duration: &str,
    ) -> Result<Vec<DailyBars>, Error> {
        self.live()?;
        if duration.is_empty() {
            return Err(Error::Duration);
        }
        for name in names {
            instrument_of(name)?;
        }
        let mut series = Vec::with_capacity(names.len());
        for name in names {
            let one = self.read_one_series(name, duration);
            series.push(self.finish(one)?);
        }
        Ok(series)
    }

    /// Sends one order the caller already specified.
    ///
    /// The wire order is [`ibkr_adapter::order`] of `planned`, `outbound`, and
    /// `options`. The side and the quantity come from `planned`. The id is the
    /// next one the broker handed out. A fractional quantity is refused,
    /// because the lifecycle tracks whole shares, and nothing is sent.
    ///
    /// # Errors
    ///
    /// [`Error::Symbol`] or [`Error::Instrument`] when the contract does not
    /// name `planned`'s instrument, [`Error::Order`] when the adapter refuses
    /// the order, [`Error::Quantity`] when the quantity is not a whole positive
    /// share count, and [`Error::OrderId`] when no id is left.
    pub fn place(
        &mut self,
        planned: &Planned,
        outbound: &Outbound,
        options: &OrderOptions,
        contract: &proto::Contract,
    ) -> Result<OrderId, Error> {
        self.live()?;
        let symbol = contract
            .symbol
            .as_deref()
            .filter(|symbol| !symbol.is_empty())
            .ok_or(Error::Symbol)?;
        if symbol != planned.instrument.as_str() {
            return Err(Error::Instrument);
        }
        let built = order(planned, outbound, options).map_err(Error::Order)?;
        let shares = whole_shares(built.total_quantity.as_deref())?;
        let Some(id) = self.next_id else {
            return Err(Error::OrderId);
        };
        if self.book.contains_key(&id) {
            return Err(Error::Lifecycle(ApplyError::DuplicateOrder(id)));
        }
        let request = place_request(id, contract, &built);
        if let Err(error) = write_message(&mut self.stream, PLACE_ORDER, &request) {
            return self.fail(error);
        }
        self.book.insert(id, order_lifecycle::Order::place(shares));
        self.next_id = id.get().checked_add(1).map(OrderId::new);
        Ok(id)
    }

    /// Withdraws one order this client placed and waits for it to end.
    ///
    /// The cancel is recorded in the lifecycle before the request is written,
    /// so an answer that arrives first still finds an order waiting for it. The
    /// status and error reports that come back go through the same reducer
    /// [`Self::read_status`] uses. A timeout, a drop, or a wait whose order ends
    /// any other way is a failure: bytes on the socket did not cancel the order,
    /// and the caller's intent still has to retry it.
    ///
    /// A report for another order, and one this client's book refuses for that
    /// other order, are read past: this call answers for `tag` alone.
    ///
    /// # Errors
    ///
    /// [`Error::TagRange`] when `tag` cannot name an order id at all,
    /// [`Error::Lifecycle`] when the book does not hold `tag` or the reducer
    /// refuses the cancel, with nothing written and nothing changed;
    /// [`Error::Closed`] when a previous read or write already failed; and
    /// [`Error::NotCancelled`] when the order ended any way but cancelled.
    ///
    /// A `202` naming the order is the broker ending it, and returns `Ok`. A
    /// `202` with no id is [`Error::Broker`].
    ///
    /// The wait cannot spend the log it needs. A report the reducer only
    /// observes, an order-scoped error it does not handle included, is returned
    /// to the caller and recorded nowhere, so a broker that answers a cancel with
    /// a string of errors before the terminal status costs the order nothing. The
    /// terminal status that ends the wait is likewise exempt from the bound, so
    /// nothing the wait reads can take the entries its own ending needs.
    ///
    /// What remains bounded is the history the order recorded before the cancel.
    /// An order whose log is already full, which takes more entries than a
    /// placement, two acceptance snapshots, three distinct fills and the cancel,
    /// answers [`ApplyError::LogFull`] to the cancel request itself, with nothing
    /// written and the phase unchanged. The broker may have cancelled the order
    /// regardless once a request does reach it. A caller must not read either
    /// refusal as "not cancelled". The recovery is the open-orders read: drop the
    /// tag from the caller's intent once [`Self::read_open_orders`] no longer
    /// reports it, which is what that read already answers at the start of the
    /// next session.
    ///
    /// A wait that could not record a fill the broker sent refuses its own
    /// ending too, so [`Self::cancel`] returns [`ApplyError::LogFull`] for the
    /// terminal status and the order stays in `PendingCancel`. The rule is on
    /// `Order`'s `refused_fill`; the caller's recovery is the same open-orders
    /// read, not a trust in a short fill.
    ///
    /// A retry on an order already waiting for its cancel reuses the
    /// [`Applied::CancelRequested`] entry the first call recorded, so repeated
    /// attempts cost the log nothing and the terminal status still has a slot.
    ///
    /// Only a broken stream closes the client ([`Error::breaks_stream`]). A
    /// logical answer leaves it usable, so [`Self::work`], [`Self::read_status`],
    /// and a second [`Self::cancel`] all still answer.
    pub fn cancel(&mut self, tag: OrderTag) -> Result<(), Error> {
        self.live()?;
        let Ok(raw) = i32::try_from(tag.get()) else {
            return Err(Error::TagRange { tag });
        };
        let id = OrderId::new(raw);
        let Some(order) = self.book.get_mut(&id) else {
            return Err(Error::Lifecycle(ApplyError::UnknownOrder(Some(id))));
        };
        // The reducer charges every `request_cancel` against the log, a repeat
        // in `PendingCancel` included. The first call's entry still covers this
        // one, so a retry must not spend another slot.
        if order.phase() != TrackedPhase::PendingCancel {
            order.request_cancel().map_err(Error::Lifecycle)?;
        }
        let written = write_message(&mut self.stream, CANCEL_ORDER, &cancel_request(id));
        self.close_on(written)?;
        let ended = self.collect_until_end(id);
        if matches!(self.close_on(ended)?, Outcome::Cancelled) {
            Ok(())
        } else {
            Err(Error::NotCancelled)
        }
    }

    /// The broker's state for one order this client placed, as the core's
    /// [`Work`], or [`None`] when this client's book does not hold the tag.
    ///
    /// The mapping is [`ibkr_adapter::work_of`], so a phase this client cannot
    /// read is [`Work::Unknown`] rather than a fabricated status.
    #[must_use]
    pub fn work(&self, tag: OrderTag) -> Option<Work> {
        let id = OrderId::new(i32::try_from(tag.get()).ok()?);
        self.book.get(&id).map(|order| work_of(order.phase()))
    }

    /// Reads one order status or order error and hands it to the lifecycle.
    ///
    /// The report is applied to this client's book and returned as the applied
    /// result [`StatusUpdate`] carries: the entry it recorded, or the
    /// observation it produced. The client does not retry the order.
    ///
    /// A status that names a filled share count also becomes a
    /// [`StatusFill`], which [`Self::drain_fills`] hands out once.
    ///
    /// Unlike [`Self::cancel`], this closes the session on any failure, a
    /// logical one included. It answers one report and holds nothing worth
    /// preserving past it, so a caller reconnects rather than reading on from a
    /// report this client has already refused.
    ///
    /// # Errors
    ///
    /// [`Error::Report`] when the status does not parse, [`Error::Lifecycle`]
    /// when the reducer refuses it, and [`Error::Broker`] when the error names
    /// no order this client placed.
    pub fn read_status(&mut self) -> Result<StatusUpdate, Error> {
        self.live()?;
        let collected = self.collect_status();
        self.finish(collected)
    }

    /// The latest cumulative fill per order seen since this was last called.
    ///
    /// One entry per order, because a status carries a cumulative total. The
    /// caller subtracts each reading's baseline to get the notional it added.
    /// Draining clears the buffer, so a fill is never booked twice.
    pub fn drain_fills(&mut self) -> Vec<StatusFill> {
        std::mem::take(&mut self.fills).into_values().collect()
    }

    const fn live(&self) -> Result<(), Error> {
        if self.poisoned {
            Err(Error::Closed)
        } else {
            Ok(())
        }
    }

    const fn fail<T>(&mut self, error: Error) -> Result<T, Error> {
        self.poisoned = true;
        Err(error)
    }

    fn finish<T>(&mut self, result: Result<T, Error>) -> Result<T, Error> {
        match result {
            Ok(value) => Ok(value),
            Err(error) => self.fail(error),
        }
    }

    fn subscribe_account(&mut self) -> Result<(), Error> {
        write_message(
            &mut self.stream,
            ACCOUNT_DATA,
            &proto::AccountDataRequest {
                subscribe: Some(true),
                ..proto::AccountDataRequest::default()
            },
        )?;
        write_message(
            &mut self.stream,
            POSITIONS,
            &proto::PositionsRequest::default(),
        )
    }

    fn unsubscribe_account(&mut self) -> Result<(), Error> {
        write_message(
            &mut self.stream,
            ACCOUNT_DATA,
            &proto::AccountDataRequest {
                subscribe: Some(false),
                ..proto::AccountDataRequest::default()
            },
        )?;
        write_message(
            &mut self.stream,
            CANCEL_POSITIONS,
            &proto::CancelPositions::default(),
        )
    }

    fn collect_account(&mut self) -> Result<(String, Account), Error> {
        let mut values = AccountValues::default();
        let mut account_id = None;
        let mut portfolios = Vec::new();
        let mut positions = Vec::new();
        let mut account_done = false;
        let mut positions_done = false;
        while !account_done || !positions_done {
            let incoming = read_incoming(&mut self.stream)?;
            if noise(&incoming) {
                continue;
            }
            match incoming {
                Incoming::AccountValue(msg) => {
                    keep_account(&mut account_id, msg.account_name.as_deref())?;
                    values.insert(&msg).map_err(Error::Account)?;
                }
                Incoming::Portfolio(msg) => portfolios.push(msg),
                Incoming::AccountEnd(name) => {
                    if name.as_deref().is_some_and(|name| !name.is_empty()) {
                        keep_account(&mut account_id, name.as_deref())?;
                    }
                    account_done = true;
                }
                Incoming::Position(msg) => positions.push(msg),
                Incoming::PositionEnd => positions_done = true,
                Incoming::Error(msg) => return Err(broker(msg)),
                other => return Err(Error::Unexpected { id: other.id() }),
            }
        }
        let account_id = account_id.ok_or(Error::AccountScope)?;
        let mut positions_held = BTreeMap::new();
        let mut marks = BTreeMap::new();
        apply_holdings(
            &account_id,
            &portfolios,
            &positions,
            &mut positions_held,
            &mut marks,
        )?;
        if values.net_liquidation().is_none() {
            return Err(Error::NetLiquidation);
        }
        Ok((
            account_id,
            Account {
                values,
                positions: positions_held,
                marks,
            },
        ))
    }

    fn collect_open_orders(&mut self) -> Result<Vec<WorkingOrder>, Error> {
        let mut seen = BTreeMap::new();
        loop {
            let incoming = read_incoming(&mut self.stream)?;
            if noise(&incoming) {
                continue;
            }
            match incoming {
                Incoming::OpenOrder(msg) => note_open(&mut seen, &msg)?,
                Incoming::OrderStatus(msg) => {
                    note_status(&mut seen, &msg)?;
                    note_fill(&mut self.fills, &msg);
                }
                Incoming::OpenOrderEnd => break,
                Incoming::Error(msg) => return Err(broker(msg)),
                other => return Err(Error::Unexpected { id: other.id() }),
            }
        }
        finish_open(self.account.as_deref(), seen)
    }

    fn read_one_series(
        &mut self,
        contract: &proto::Contract,
        duration: &str,
    ) -> Result<DailyBars, Error> {
        let instrument = instrument_of(contract)?;
        let currency = contract_currency(Some(contract)).map_err(Error::Wire)?;
        let req_id = self.request_id()?;
        write_message(
            &mut self.stream,
            HISTORICAL_REQUEST,
            &historical_request(req_id, contract, duration),
        )?;
        let mut bars = Vec::new();
        loop {
            let incoming = read_incoming(&mut self.stream)?;
            if noise(&incoming) {
                continue;
            }
            match incoming {
                Incoming::Historical(msg) => {
                    expect_req(msg.req_id, req_id)?;
                    bars.extend(msg.historical_data_bars);
                }
                Incoming::HistoricalEnd(msg) => {
                    expect_req(msg.req_id, req_id)?;
                    break;
                }
                Incoming::Error(msg) => return Err(broker(msg)),
                other => return Err(Error::Unexpected { id: other.id() }),
            }
        }
        let (parsed, last_date) = bars_oldest_first(&bars)?;
        Ok(DailyBars {
            instrument,
            currency,
            bars: parsed,
            last_date,
        })
    }

    fn request_id(&mut self) -> Result<i32, Error> {
        let id = self.next_request;
        self.next_request = id.checked_add(1).ok_or(Error::RequestId)?;
        Ok(id)
    }

    fn collect_status(&mut self) -> Result<StatusUpdate, Error> {
        let report = self.next_report()?;
        self.apply_report(&report)
    }

    /// Reads frames until one is an order report, and parses it.
    ///
    /// The report is returned rather than applied, so [`Self::cancel`] can drop
    /// one that names another order before it reaches the book.
    fn next_report(&mut self) -> Result<Report, Error> {
        loop {
            let incoming = read_incoming(&mut self.stream)?;
            if noise(&incoming) {
                continue;
            }
            match incoming {
                Incoming::OrderStatus(msg) => {
                    // The buffer records what the venue reported, so it takes
                    // the status before the lifecycle decides anything.
                    note_fill(&mut self.fills, &msg);
                    return parse_status(&msg).map_err(Error::Report);
                }
                Incoming::Error(msg) => {
                    // The frame decoded, so the stream is at a known offset. An
                    // error that carries no code is unusable, not a broken
                    // stream, so it does not close the client.
                    if msg.error_code.is_none() {
                        return Err(Error::Broker {
                            code: 0,
                            message: msg.error_msg,
                        });
                    }
                    let report = parse_error(&msg);
                    if report.order_id().is_some() {
                        return Ok(report);
                    }
                    return Err(broker(msg));
                }
                other => return Err(Error::Unexpected { id: other.id() }),
            }
        }
    }

    /// Reads reports until the order `id` ends, and returns how it ended.
    ///
    /// Every report goes through [`Self::apply_report`], the reducer
    /// [`Self::read_status`] uses, so a cancel cannot read a status the place
    /// path reads differently. A book refusal of another order's report is not
    /// this cancel's answer, so it is read past rather than ending the wait; a
    /// refusal of this order's own report is returned. `apply_report` answers
    /// from the book alone, so a refusal here never broke the stream.
    fn collect_until_end(&mut self, id: OrderId) -> Result<Outcome, Error> {
        loop {
            let report = self.next_report()?;
            if let Err(error) = self.apply_report(&report)
                && report.order_id() == Some(id)
            {
                return Err(error);
            }
            let order = self
                .book
                .get(&id)
                .ok_or(Error::Lifecycle(ApplyError::UnknownOrder(Some(id))))?;
            if let TrackedPhase::Done(outcome) = order.phase() {
                return Ok(outcome);
            }
        }
    }

    /// Closes the client only when `error` broke the stream.
    ///
    /// A broker answer that left the connection in sync is returned to the
    /// caller with the session still usable, so a retry can read the next
    /// report. Only [`Error::breaks_stream`] sets the poison bit.
    fn close_on<T>(&mut self, result: Result<T, Error>) -> Result<T, Error> {
        match result {
            Ok(value) => Ok(value),
            Err(error) if error.breaks_stream() => self.fail(error),
            Err(error) => Err(error),
        }
    }

    fn apply_report(&mut self, report: &Report) -> Result<StatusUpdate, Error> {
        let id = report.order_id().ok_or(Error::OrderId)?;
        let Some(order) = self.book.get_mut(&id) else {
            return Err(Error::Lifecycle(ApplyError::UnknownOrder(Some(id))));
        };
        let applied = order.apply(report).map_err(Error::Lifecycle)?;
        Ok(StatusUpdate { id, applied })
    }
}

fn dial(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, Error> {
    let addresses = (host, port)
        .to_socket_addrs()
        .map_err(|error| Error::Connect(error.kind()))?;
    let mut last = Error::Connect(std::io::ErrorKind::NotFound);
    for address in addresses {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Error::Connect(error.kind()),
        }
    }
    Err(last)
}

fn read_next_id<R: Read>(reader: &mut R) -> Result<OrderId, Error> {
    loop {
        let incoming = read_incoming(reader)?;
        if noise(&incoming) {
            continue;
        }
        match incoming {
            Incoming::NextValidId(msg) => {
                return msg.order_id.map(OrderId::new).ok_or(Error::OrderId);
            }
            Incoming::Error(msg) => return Err(broker(msg)),
            other => return Err(Error::Unexpected { id: other.id() }),
        }
    }
}

fn noise(incoming: &Incoming) -> bool {
    match incoming {
        Incoming::ManagedAccounts | Incoming::AccountTime => true,
        Incoming::Error(msg) if is_notice(msg) => true,
        _ => false,
    }
}

fn keep_account(current: &mut Option<String>, name: Option<&str>) -> Result<(), Error> {
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        return Err(Error::AccountScope);
    };
    match current {
        Some(kept) if kept == name => Ok(()),
        Some(_) => Err(Error::AccountScope),
        None => {
            *current = Some(name.to_owned());
            Ok(())
        }
    }
}

fn apply_holdings(
    account: &str,
    portfolios: &[Box<proto::PortfolioValue>],
    positions: &[Box<proto::Position>],
    quantities: &mut BTreeMap<Instrument, f64>,
    marks: &mut BTreeMap<Instrument, Mark>,
) -> Result<(), Error> {
    for portfolio in portfolios {
        if portfolio_names_another(account, portfolio.account_name.as_deref()) {
            continue;
        }
        record_portfolio(quantities, marks, portfolio)?;
    }
    for position in positions {
        if !position_in_account(account, position.account.as_deref())? {
            continue;
        }
        record_position(quantities, position)?;
    }
    Ok(())
}

fn portfolio_names_another(account: &str, name: Option<&str>) -> bool {
    name.filter(|name| !name.is_empty())
        .is_some_and(|name| name != account)
}

fn position_in_account(account: &str, name: Option<&str>) -> Result<bool, Error> {
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        return Err(Error::AccountScope);
    };
    Ok(name == account)
}

fn record_portfolio(
    positions: &mut BTreeMap<Instrument, f64>,
    marks: &mut BTreeMap<Instrument, Mark>,
    msg: &proto::PortfolioValue,
) -> Result<(), Error> {
    let (instrument, quantity, mark) = parse_portfolio(msg).map_err(Error::Wire)?;
    note_quantity(positions, &instrument, quantity)?;
    note_mark(marks, &instrument, mark, msg.contract.as_option())
}

fn record_position(
    positions: &mut BTreeMap<Instrument, f64>,
    msg: &proto::Position,
) -> Result<(), Error> {
    let (instrument, quantity) = parse_position(msg).map_err(Error::Wire)?;
    note_quantity(positions, &instrument, quantity)
}

fn note_quantity(
    positions: &mut BTreeMap<Instrument, f64>,
    instrument: &Instrument,
    quantity: f64,
) -> Result<(), Error> {
    if let Some(existing) = positions.get(instrument)
        && !same_number(*existing, quantity)
    {
        return Err(Error::Position {
            instrument: instrument.clone(),
        });
    }
    positions.entry(instrument.clone()).or_insert(quantity);
    Ok(())
}

fn note_mark(
    marks: &mut BTreeMap<Instrument, Mark>,
    instrument: &Instrument,
    mark: Option<f64>,
    contract: Option<&proto::Contract>,
) -> Result<(), Error> {
    let Some(price) = mark else {
        return Ok(());
    };
    if !price.is_finite() || price <= 0.0 {
        return Err(Error::Mark {
            instrument: instrument.clone(),
        });
    }
    let currency = contract_currency(contract).map_err(Error::Wire)?;
    let held = Mark { price, currency };
    if let Some(existing) = marks.get(instrument)
        && (existing.price.to_bits() != held.price.to_bits() || existing.currency != held.currency)
    {
        return Err(Error::Mark {
            instrument: instrument.clone(),
        });
    }
    marks.entry(instrument.clone()).or_insert(held);
    Ok(())
}

const fn same_number(left: f64, right: f64) -> bool {
    left.to_bits() == right.to_bits()
}

fn instrument_of(contract: &proto::Contract) -> Result<Instrument, Error> {
    contract
        .symbol
        .as_deref()
        .filter(|symbol| !symbol.is_empty())
        .map(Instrument::new)
        .ok_or(Error::Symbol)
}

#[derive(Default)]
struct OpenBits {
    instrument: Option<Instrument>,
    action: Option<String>,
    remaining: Option<f64>,
    account: Option<String>,
}

fn note_open(seen: &mut BTreeMap<OrderId, OpenBits>, msg: &proto::OpenOrder) -> Result<(), Error> {
    let id = msg.order_id.map(OrderId::new).ok_or(Error::OrderId)?;
    if seen.get(&id).is_some_and(|bits| bits.instrument.is_some()) {
        return Err(Error::Lifecycle(ApplyError::DuplicateOrder(id)));
    }
    let contract = msg.contract.as_option().ok_or(Error::Symbol)?;
    let instrument = instrument_of(contract)?;
    let order = msg.order.as_option().ok_or(Error::AccountScope)?;
    let action = order
        .action
        .as_deref()
        .filter(|action| !action.is_empty())
        .ok_or(Error::Action)?;
    let bits = seen.entry(id).or_default();
    bits.instrument = Some(instrument);
    bits.action = Some(action.to_owned());
    bits.account.clone_from(&order.account);
    Ok(())
}

/// Keep the cumulative fill a status carried, for [`Client::drain_fills`].
///
/// [`order_lifecycle::boundary::parse_fill`] owns the wire parse. A status it
/// refuses, or one that names no filled count, carries no reading: the buffer
/// skips it and the read continues. Failing the read here would poison the
/// client on one malformed `filled`, taking the whole snapshot and every later
/// call with it.
///
/// A status that names fills but no price does not replace a priced reading for
/// the same order. [`order_lifecycle::boundary::parse_fill`] is where usability
/// is decided: it maps a zero, negative or non-finite average to `None`, so
/// "no price" reaches this buffer only as `None`, whichever way the wire spelled
/// it. A terminal frame carrying the fills without a price would otherwise cost
/// the whole notional: the drain rejects an unpriced reading, and the baseline is
/// dropped with the tag. Keeping the priced reading books what can be priced;
/// inventing a price for the rest would be a second source.
fn note_fill(fills: &mut BTreeMap<OrderId, StatusFill>, msg: &proto::OrderStatus) {
    let Ok(Some(reading)) = parse_fill(msg) else {
        return;
    };
    if reading.average.is_none()
        && fills
            .get(&reading.order_id)
            .is_some_and(|held| held.average.is_some())
    {
        return;
    }
    fills.insert(reading.order_id, reading);
}

fn note_status(
    seen: &mut BTreeMap<OrderId, OpenBits>,
    msg: &proto::OrderStatus,
) -> Result<(), Error> {
    let id = msg.order_id.map(OrderId::new).ok_or(Error::OrderId)?;
    if seen.get(&id).is_some_and(|bits| bits.remaining.is_some()) {
        return Err(Error::Quantity);
    }
    let raw = msg
        .remaining
        .as_deref()
        .filter(|remaining| !remaining.is_empty())
        .ok_or(Error::Quantity)?;
    let remaining = parse_remaining(raw)?;
    seen.entry(id).or_default().remaining = Some(remaining);
    Ok(())
}

fn finish_open(
    scope: Option<&str>,
    seen: BTreeMap<OrderId, OpenBits>,
) -> Result<Vec<WorkingOrder>, Error> {
    let mut orders = Vec::with_capacity(seen.len());
    for (id, bits) in seen {
        let Some(named) = bits.account.as_deref().filter(|name| !name.is_empty()) else {
            return Err(Error::AccountScope);
        };
        let Some(scope) = scope else {
            return Err(Error::AccountScope);
        };
        if named != scope {
            continue;
        }
        let instrument = bits.instrument.ok_or(Error::Symbol)?;
        let action = bits.action.ok_or(Error::Action)?;
        let remaining = bits.remaining.ok_or(Error::Quantity)?;
        // A row with nothing left to fill is not an open order. Keeping it
        // would reserve zero shares and answer `Working` for a tag that ended.
        if remaining <= 0.0 {
            continue;
        }
        orders.push(WorkingOrder {
            id,
            instrument,
            remaining: sign_remaining(&action, remaining)?,
        });
    }
    Ok(orders)
}

fn sign_remaining(action: &str, remaining: f64) -> Result<f64, Error> {
    match action {
        "BUY" => Ok(remaining),
        "SELL" => Ok(-remaining),
        _ => Err(Error::Action),
    }
}

fn parse_remaining(raw: &str) -> Result<f64, Error> {
    let value = raw.parse::<f64>().map_err(|_| Error::Quantity)?;
    if value.is_finite() && value >= 0.0 {
        Ok(value)
    } else {
        Err(Error::Quantity)
    }
}

fn historical_request(
    req_id: i32,
    contract: &proto::Contract,
    duration: &str,
) -> proto::HistoricalDataRequest {
    proto::HistoricalDataRequest {
        req_id: Some(req_id),
        contract: Some(contract.clone()).into(),
        bar_size_setting: Some("1 day".to_owned()),
        duration: Some(duration.to_owned()),
        use_rth: Some(true),
        what_to_show: Some("TRADES".to_owned()),
        format_date: Some(EPOCH_DATE),
        keep_up_to_date: Some(false),
        ..proto::HistoricalDataRequest::default()
    }
}

fn expect_req(got: Option<i32>, expected: i32) -> Result<(), Error> {
    if got == Some(expected) {
        Ok(())
    } else {
        Err(Error::RequestId)
    }
}

fn bars_oldest_first(
    bars: &[proto::HistoricalDataBar],
) -> Result<(Vec<Bar>, Option<CivilDate>), Error> {
    let mut previous = None;
    let mut last_date = None;
    let mut parsed = Vec::with_capacity(bars.len());
    for bar in bars {
        let epoch = bar_date(bar)?;
        if let Some(earlier) = previous
            && epoch < earlier
        {
            return Err(Error::BarOrder);
        }
        previous = Some(epoch);
        // Format `2` is epoch seconds, which is the day the close belongs to.
        last_date = Some(CivilDate::from_epoch_days(epoch.div_euclid(86_400)));
        parsed.push(parse_bar(bar).map_err(Error::Wire)?);
    }
    Ok((parsed, last_date))
}

fn bar_date(bar: &proto::HistoricalDataBar) -> Result<i64, Error> {
    let raw = bar
        .date
        .as_deref()
        .filter(|date| !date.is_empty())
        .ok_or(Error::BarDate)?;
    raw.parse().map_err(|_| Error::BarDate)
}

fn whole_shares(raw: Option<&str>) -> Result<Shares, Error> {
    let Some(raw) = raw else {
        return Err(Error::Quantity);
    };
    let count = raw.parse::<u64>().map_err(|_| Error::Quantity)?;
    if count == 0 {
        Err(Error::Quantity)
    } else {
        Ok(Shares::new(count))
    }
}
