//! The shell around one session: parse the arguments, open the broker, and hand
//! both to [`driver::run_session`].
//!
//! Everything a session decides lives in `driver`, `machine`, and
//! `trading-core`. This crate reads a command line, builds the contracts the
//! client wants, and implements [`Market`] and [`Venue`] over
//! [`tws_client::Client`]. It contains no ticker list: the names arrive on the
//! command line.
//!
//! The account read comes first because the contracts the bar read needs carry
//! the account currency, and the account currency is what that read returns.
//! Nothing here invents a currency, a fill, or a cancel.
//!
//! Two seams are deliberately open. [`Venue::cancel`] returns
//! [`ClientError::NoCancel`] because the client has no cancel call, and sending
//! the wire message here without a status read, an ack, and a lifecycle
//! transition would be a second protocol. [`Venue::fills`] returns nothing
//! because the client reports a cumulative share count, not the notional a fill
//! moved; the turnover ring therefore stays empty until the client exposes one.

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fmt;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::time::Duration;

use driver::{Decision, Fill, Market, Reading, RunError, Venue, load, run_session};
use ibkr_adapter::{OrderOptions, Outbound, Tif, tag_of};
use trading_core::{CivilDate, ContractSpec, Instrument, OrderTag, Pending, Planned, Specs, Work};
use tws_api::proto;
use tws_client::{Client, Error as ClientError};

/// How long the connect and every read may take.
const TIMEOUT: Duration = Duration::from_secs(10);

fn main() -> ExitCode {
    match run(std::env::args().skip(1)) {
        Ok(outcome) => {
            println!("{outcome}");
            ExitCode::SUCCESS
        }
        Err(failure) => {
            eprintln!("{failure}");
            ExitCode::FAILURE
        }
    }
}

/// Parse the flags, open the broker, and run one session.
fn run(arguments: impl Iterator<Item = String>) -> Result<Outcome, Failure> {
    let arguments = Arguments::parse(arguments)?;
    let universe = arguments.symbols.clone();
    let client = Client::connect(
        &arguments.host,
        arguments.port,
        arguments.client_id,
        TIMEOUT,
    )
    .map_err(Failure::Connect)?;
    let mut broker = Broker {
        client,
        duration: arguments.bars,
        open: Vec::new(),
    };
    let outcome = run_session(
        &arguments.directory,
        specs(&universe),
        &universe,
        &arguments.proposal,
        &mut broker,
        arguments.decision,
    )
    .map_err(Failure::Session)?;
    Ok(report(outcome))
}

/// What the binary prints for one completed session.
fn report(outcome: driver::Outcome) -> Outcome {
    let submitted = outcome.submitted;
    Outcome {
        session: outcome.session,
        waiting: outcome.waiting,
        proposal: outcome.proposal,
        refusal: outcome.refusal,
        placed: submitted.as_ref().map(|submitted| submitted.placed.len()),
        unconfirmed: submitted
            .as_ref()
            .map_or(0, |submitted| submitted.unconfirmed.len()),
    }
}

/// What the binary reports on a completed session.
struct Outcome {
    session: u32,
    waiting: usize,
    proposal: driver::ProposalFate,
    refusal: Option<driver::DecisionError>,
    placed: Option<usize>,
    /// Tags the venue answered nothing for. They block a new send until a
    /// status read resolves them, and nothing here reads status.
    unconfirmed: usize,
}

impl fmt::Display for Outcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "session {}", self.session)?;
        write!(formatter, ", proposal: {}", self.proposal)?;
        write!(formatter, ", {} order(s) waiting", self.waiting)?;
        match self.placed {
            Some(placed) => write!(formatter, ", {placed} submitted")?,
            None => formatter.write_str(", nothing submitted")?,
        }
        if self.unconfirmed > 0 {
            write!(formatter, ", {} order(s) unconfirmed", self.unconfirmed)?;
        }
        if let Some(refusal) = &self.refusal {
            write!(formatter, ", decision refused: {refusal}")?;
        }
        Ok(())
    }
}

/// What the command line asked for.
struct Arguments {
    directory: PathBuf,
    proposal: PathBuf,
    host: String,
    port: u16,
    client_id: i32,
    symbols: Vec<Instrument>,
    bars: String,
    decision: Decision,
}

/// Why the command line did not name a session.
#[derive(Debug)]
enum UsageError {
    Missing(&'static str),
    Value {
        flag: &'static str,
        value: String,
        expected: &'static str,
    },
    Unknown(String),
    Symbols,
    Decision,
}

impl fmt::Display for UsageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(flag) => write!(formatter, "{flag} is required"),
            Self::Value {
                flag,
                value,
                expected,
            } => write!(
                formatter,
                "{flag} does not take {value:?}, expected {expected}"
            ),
            Self::Unknown(flag) => write!(formatter, "{flag} is not a flag this binary takes"),
            Self::Symbols => formatter.write_str("--symbols must name at least one symbol"),
            Self::Decision => {
                formatter.write_str("--decision takes hold or reject, and exactly one of them")
            }
        }
    }
}

impl StdError for UsageError {}

impl Arguments {
    /// Read the flags. `--proposal` defaults to `proposal.txt` in `--dir`.
    fn parse(arguments: impl Iterator<Item = String>) -> Result<Self, UsageError> {
        let mut directory = None;
        let mut proposal = None;
        let mut host = None;
        let mut port = None;
        let mut client_id = None;
        let mut symbols = None;
        let mut bars = None;
        let mut decision = None;
        let mut rest = arguments;
        while let Some(flag) = rest.next() {
            let mut value = || rest.next().ok_or(UsageError::Missing("a value"));
            match flag.as_str() {
                "--dir" => directory = Some(PathBuf::from(value()?)),
                "--proposal" => proposal = Some(PathBuf::from(value()?)),
                "--host" => host = Some(value()?),
                "--port" => port = Some(from_flag("--port", &value()?, "a port")?),
                "--client-id" => {
                    client_id = Some(from_flag("--client-id", &value()?, "an integer")?);
                }
                "--symbols" => symbols = Some(symbols_of(&value()?)?),
                "--bars" => bars = Some(value()?),
                "--decision" => {
                    if decision.is_some() {
                        return Err(UsageError::Decision);
                    }
                    decision = Some(value()?);
                }
                other => return Err(UsageError::Unknown(other.to_owned())),
            }
        }
        let directory = directory.ok_or(UsageError::Missing("--dir"))?;
        let symbols = symbols.ok_or(UsageError::Missing("--symbols"))?;
        let flag = decision.ok_or(UsageError::Missing("--decision"))?;
        Ok(Self {
            proposal: proposal.unwrap_or_else(|| directory.join("proposal.txt")),
            decision: decision_of(&flag, &directory, &symbols)?,
            directory,
            host: host.ok_or(UsageError::Missing("--host"))?,
            port: port.ok_or(UsageError::Missing("--port"))?,
            client_id: client_id.ok_or(UsageError::Missing("--client-id"))?,
            symbols,
            bars: bars.ok_or(UsageError::Missing("--bars"))?,
        })
    }
}

/// The decision the flag names.
///
/// `--decision hold` releases nothing and leaves the batch pending.
/// `--decision reject` refuses the batch this run's step will write, which is
/// the file's last index plus one.
///
/// There is no `approve`. [`driver::decide`] releases a batch only when the
/// approval names the session index and the order list the file holds, and this
/// run's list does not exist until after the step. A command line cannot carry a
/// list a person read from a file that has not been written yet, so this binary
/// does not pretend to.
fn decision_of(
    flag: &str,
    directory: &std::path::Path,
    symbols: &[Instrument],
) -> Result<Decision, UsageError> {
    match flag {
        "hold" => Ok(Decision::Undecided),
        "reject" => {
            let last = load(directory, specs(symbols), symbols.iter().cloned())
                .ok()
                .flatten()
                .and_then(|loaded| loaded.machine.export().index);
            Ok(Decision::Reject {
                index: last.map_or(0, |index| index.saturating_add(1)),
            })
        }
        _ => Err(UsageError::Decision),
    }
}

/// Parse one flag's value, naming the flag in the error.
fn from_flag<T: FromStr>(
    flag: &'static str,
    raw: &str,
    expected: &'static str,
) -> Result<T, UsageError> {
    raw.parse().map_err(|_| UsageError::Value {
        flag,
        value: raw.to_owned(),
        expected,
    })
}

/// Split `AAA,BBB`, dropping empty entries.
fn symbols_of(raw: &str) -> Result<Vec<Instrument>, UsageError> {
    let symbols: Vec<Instrument> = raw
        .split(',')
        .map(str::trim)
        .filter(|symbol| !symbol.is_empty())
        .map(Instrument::new)
        .collect();
    if symbols.is_empty() {
        return Err(UsageError::Symbols);
    }
    Ok(symbols)
}

/// Every universe name is a cash equity at this point in the project.
fn specs(symbols: &[Instrument]) -> Specs {
    Specs::new(
        symbols
            .iter()
            .map(|symbol| (symbol.clone(), ContractSpec::equity())),
    )
}

/// One stock contract per name, asking for each listing in the account currency.
///
/// A historical bar carries no currency, so `tws-client` reads the series' code
/// off the contract the caller sent and fails when that contract has none. This
/// is the shell's choice, made in one place: the binary asks for the listing in
/// the account's own currency, and the code a series reports is therefore the
/// account code. The mark is the figure that can still catch a position in
/// another currency, and it does, because a portfolio message carries its
/// contract and [`Mark`](tws_client::Mark) keeps that contract's code.
fn contracts(symbols: &[Instrument], currency: &str) -> Vec<proto::Contract> {
    symbols
        .iter()
        .map(|symbol| proto::Contract {
            symbol: Some(symbol.as_str().to_owned()),
            sec_type: Some("STK".to_owned()),
            exchange: Some("SMART".to_owned()),
            currency: Some(currency.to_owned()),
            ..proto::Contract::default()
        })
        .collect()
}

/// Why one session stopped.
#[derive(Debug)]
enum Failure {
    Usage(UsageError),
    Connect(ClientError),
    Session(RunError<ClientError>),
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(error) => write!(formatter, "{error}"),
            Self::Connect(error) => write!(formatter, "connect: {error}"),
            Self::Session(error) => write!(formatter, "{error}"),
        }
    }
}

impl StdError for Failure {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Usage(error) => Some(error),
            Self::Connect(error) => Some(error),
            Self::Session(error) => Some(error),
        }
    }
}

impl From<UsageError> for Failure {
    fn from(error: UsageError) -> Self {
        Self::Usage(error)
    }
}

/// The broker, over one client.
struct Broker {
    client: Client<TcpStream>,
    duration: String,
    /// The tags of the open orders the last read returned.
    open: Vec<OrderTag>,
}

impl Market for Broker {
    type Error = ClientError;

    fn read(&mut self, universe: &[Instrument]) -> Result<Reading, Self::Error> {
        let account = self.client.read_account()?;
        let currency = account
            .values
            .currency()
            .ok_or(ClientError::AccountScope)?
            .to_owned();
        let nav = account
            .values
            .net_liquidation()
            .ok_or(ClientError::NetLiquidation)?;
        let cash = account.values.total_cash().ok_or(ClientError::Cash)?;
        let orders = self.client.read_open_orders()?;
        let series = self
            .client
            .read_daily_bars(&contracts(universe, &currency), &self.duration)?;
        self.open = open_tags(&orders);
        reading(&currency, nav, cash, account, orders, series)
    }
}

impl Venue for Broker {
    type Error = ClientError;

    fn place(&mut self, order: &Planned) -> Result<OrderTag, Self::Error> {
        let contract = proto::Contract {
            symbol: Some(order.instrument.as_str().to_owned()),
            sec_type: Some("STK".to_owned()),
            exchange: Some("SMART".to_owned()),
            ..proto::Contract::default()
        };
        let outbound = Outbound::Market;
        let options = OrderOptions {
            tif: Tif::Day,
            outside_rth: false,
        };
        self.client
            .place(order, &outbound, &options, &contract)
            .map(tag_of)
    }

    /// The client has no cancel call, and inventing a wire message here would
    /// be a second protocol in the shell. The loop reports this.
    fn cancel(&mut self, _tag: OrderTag) -> Result<(), Self::Error> {
        Err(ClientError::NoCancel)
    }

    fn work(&mut self, tag: OrderTag) -> Option<Work> {
        resolved_work(&self.open, tag, self.client.work(tag))
    }

    /// The client exposes order state but no per-fill notional, so the turnover
    /// ring records nothing rather than a number this shell made up.
    fn fills(&mut self) -> Vec<Fill> {
        Vec::new()
    }
}

/// Assemble the session's one read.
fn reading(
    currency: &str,
    nav: f64,
    cash: f64,
    account: tws_client::Account,
    open_orders: Vec<tws_client::WorkingOrder>,
    series: Vec<tws_client::DailyBars>,
) -> Result<Reading, ClientError> {
    let marks = account
        .marks
        .into_iter()
        .map(|(instrument, mark)| (instrument, (mark.price, mark.currency)))
        .collect();
    let mut bars = BTreeMap::new();
    let mut close: Option<CivilDate> = None;
    for one in series {
        // One series per name, and a name the broker has no bar for that day
        // ends on an earlier date. The session is dated by the latest tape, so
        // one suspended name does not stall the loop; that name's shorter
        // series is exactly what the signal reads.
        close = match (close, one.last_date) {
            (Some(kept), Some(date)) => Some(kept.max(date)),
            (kept, date) => kept.or(date),
        };
        let closes = one.bars.iter().map(|bar| bar.close).collect();
        bars.insert(one.instrument, (closes, one.currency));
    }
    Ok(Reading {
        close: close.ok_or(ClientError::BarDate)?,
        currency: currency.to_owned(),
        nav,
        cash,
        positions: account.positions,
        marks,
        bars,
        open_orders: open_orders
            .into_iter()
            .map(|order| Pending {
                instrument: order.instrument,
                delta: order.remaining,
            })
            .collect(),
    })
}

/// The tags of the open orders the venue reported, in its order.
///
/// [`tag_of`] is the one place the broker's `i32` id becomes the intent's opaque
/// `u64`, so this projection is where a restart's tag is recognised.
fn open_tags(orders: &[tws_client::WorkingOrder]) -> Vec<OrderTag> {
    orders.iter().map(|order| tag_of(order.id)).collect()
}

/// The state of `tag`, from the open orders the broker reported and the
/// client's own answer.
///
/// An order the broker still reports open is working, and that answer wins: the
/// client's book is built empty on every connect, so it knows nothing about a
/// tag a previous process placed.
fn resolved_work(open: &[OrderTag], tag: OrderTag, client: Option<Work>) -> Option<Work> {
    if open.contains(&tag) {
        Some(Work::Working)
    } else {
        client
    }
}

#[cfg(test)]
mod tests {
    use super::{open_tags, report, resolved_work};
    use order_lifecycle::OrderId;
    use trading_core::{Instrument, OrderTag, Work};
    use tws_client::WorkingOrder;

    fn working(id: i32) -> WorkingOrder {
        WorkingOrder {
            id: OrderId::new(id),
            instrument: Instrument::new("AAA"),
            remaining: 10.0,
        }
    }

    #[test]
    fn open_tags_projects_every_id_through_tag_of() {
        let tags = open_tags(&[working(3), working(99)]);
        assert_eq!(tags, [OrderTag::new(3), OrderTag::new(99)]);
        assert_eq!(open_tags(&[]), []);
    }

    #[test]
    fn an_open_tag_is_working_whatever_the_client_says() {
        let open = [OrderTag::new(4), OrderTag::new(7)];
        // The client's empty book answers `None` for a tag a previous process
        // placed. The open list is the only source that covers it.
        assert_eq!(
            resolved_work(&open, OrderTag::new(7), None),
            Some(Work::Working)
        );
        // A stale client view cannot make an open order look finished.
        assert_eq!(
            resolved_work(&open, OrderTag::new(4), Some(Work::Filled)),
            Some(Work::Working)
        );
    }

    #[test]
    fn a_tag_the_open_read_does_not_hold_falls_back_to_the_client() {
        assert_eq!(
            resolved_work(&[OrderTag::new(4)], OrderTag::new(9), Some(Work::Cancelled)),
            Some(Work::Cancelled)
        );
        assert_eq!(resolved_work(&[], OrderTag::new(4), None), None);
    }

    #[test]
    fn the_outcome_line_names_an_unconfirmed_wait() {
        let outcome = super::Outcome {
            session: 2,
            waiting: 0,
            proposal: driver::ProposalFate::Absent,
            refusal: None,
            placed: Some(0),
            unconfirmed: 1,
        };
        let text = outcome.to_string();
        assert!(text.contains(", 1 order(s) unconfirmed"), "{text}");

        let quiet = super::Outcome {
            unconfirmed: 0,
            ..outcome
        };
        assert!(
            !quiet.to_string().contains("unconfirmed"),
            "a confirmed run says nothing about it"
        );
    }

    #[test]
    fn report_forwards_the_session_it_was_handed() {
        let submitted = driver::Submitted {
            placed: Vec::new(),
            cancelled: Vec::new(),
            fills: 0,
            unconfirmed: vec![OrderTag::new(7)],
        };
        let reported = report(driver::Outcome {
            session: 3,
            waiting: 2,
            proposal: driver::ProposalFate::Admitted,
            refusal: Some(driver::DecisionError::Orders),
            submitted: Some(submitted),
        });
        assert_eq!(reported.session, 3, "the session is the driver's");
        assert_eq!(reported.waiting, 2, "the waiting count is the driver's");
        assert!(
            matches!(reported.proposal, driver::ProposalFate::Admitted),
            "the proposal fate is the driver's"
        );
        assert_eq!(
            reported.refusal,
            Some(driver::DecisionError::Orders),
            "the refusal is the driver's"
        );
        assert_eq!(reported.placed, Some(0));
        assert_eq!(reported.unconfirmed, 1, "the driver's list is counted");

        // No submit path reached means nothing was read as unknown.
        let quiet = report(driver::Outcome {
            session: 0,
            waiting: 0,
            proposal: driver::ProposalFate::Absent,
            refusal: None,
            submitted: None,
        });
        assert_eq!(quiet.unconfirmed, 0);
        assert_eq!(quiet.placed, None);
    }
}
