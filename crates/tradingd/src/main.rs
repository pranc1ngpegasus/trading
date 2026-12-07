//! The shell around one session: parse the flags, open the broker, and hand both
//! to [`driver::run_session`].
//!
//! This file holds the process and the connect. The command line, the
//! contracts, the broker over a stream, and the session's one read live in the
//! library beside it, where a test can reach them.

use std::process::ExitCode;

use driver::run_session;
use tradingd::{Arguments, Broker, Failure, Outcome, TIMEOUT, finish, report, specs};
use tws_client::Client;

fn main() -> ExitCode {
    finish(run(std::env::args().skip(1)))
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
