// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::collections::BTreeMap;

use driver::{Read, RequestError, prepare};
use trading_core::{FLAT_TOLERANCE, Instrument, Pending, Session};

fn name(symbol: &str) -> Instrument {
    Instrument::new(symbol)
}

fn book(entries: &[(&str, f64)]) -> BTreeMap<Instrument, f64> {
    entries
        .iter()
        .map(|(symbol, value)| (name(symbol), *value))
        .collect()
}

fn closes(entries: &[(&str, &[f64])]) -> BTreeMap<Instrument, Vec<f64>> {
    entries
        .iter()
        .map(|(symbol, series)| (name(symbol), series.to_vec()))
        .collect()
}

fn rising() -> Vec<f64> {
    vec![100.0, 101.0, 103.0, 102.0, 106.0]
}

/// A read with one funded name, one rising tape, and no pending orders.
const fn funded<'a>(
    positions: &'a BTreeMap<Instrument, f64>,
    marks: &'a BTreeMap<Instrument, f64>,
    universe: &'a [Instrument],
    closes: &'a BTreeMap<Instrument, Vec<f64>>,
) -> Read<'a> {
    Read {
        session: Session {
            index: 0,
            date: trading_core::CivilDate {
                year: 2026,
                month: 12,
                day: 7,
            },
        },
        next_session: None,
        nav: 1_000_000.0,
        cash: 250_000.0,
        positions,
        marks,
        pending: &[],
        universe,
        closes,
    }
}

#[test]
fn a_funded_read_becomes_the_tape_it_was_given() {
    let positions = book(&[("AAA", 100.0)]);
    let marks = book(&[("AAA", 106.0)]);
    let universe = [name("AAA")];
    let closes = closes(&[("AAA", &rising())]);
    let read = funded(&positions, &marks, &universe, &closes);

    let prepared = prepare(read).expect("read prepares");
    let request = prepared.request();

    assert_eq!(request.tapes.len(), 1);
    assert_eq!(request.tapes[0].instrument, &universe[0]);
    assert_eq!(request.tapes[0].closes, rising().as_slice());
    assert_eq!(request.account.nav, read.nav);
    assert_eq!(request.account.cash, read.cash);
    assert_eq!(request.session, read.session);
    assert_eq!(request.next_session, read.next_session);
    assert_eq!(request.pending, read.pending);
}

#[test]
fn tapes_follow_the_universe_order_and_keep_their_own_closes() {
    let positions = book(&[]);
    let marks = book(&[]);
    let universe = [name("BBB"), name("AAA")];
    let closes = closes(&[("AAA", &[1.0, 2.0, 3.0]), ("BBB", &[9.0, 8.0])]);
    let read = funded(&positions, &marks, &universe, &closes);

    let prepared = prepare(read).expect("read prepares");
    let request = prepared.request();

    assert_eq!(request.tapes.len(), 2);
    assert_eq!(request.tapes[0].instrument, &name("BBB"));
    assert_eq!(request.tapes[0].closes, &[9.0, 8.0]);
    assert_eq!(request.tapes[1].instrument, &name("AAA"));
    assert_eq!(request.tapes[1].closes, &[1.0, 2.0, 3.0]);
}

#[test]
fn a_known_next_session_is_forwarded() {
    let positions = book(&[]);
    let marks = book(&[]);
    let universe = [name("AAA")];
    let closes = closes(&[("AAA", &rising())]);
    let mut read = funded(&positions, &marks, &universe, &closes);
    read.next_session = Some(Session {
        index: 1,
        date: trading_core::CivilDate {
            year: 2027,
            month: 1,
            day: 4,
        },
    });

    let prepared = prepare(read).expect("read prepares");
    assert_eq!(prepared.request().next_session, read.next_session);
}

#[test]
fn a_held_name_without_a_mark_is_an_error() {
    let positions = book(&[("AAA", 100.0)]);
    let marks = book(&[]);
    let universe = [name("AAA")];
    let closes = closes(&[("AAA", &rising())]);
    let read = funded(&positions, &marks, &universe, &closes);

    let error = prepare(read).expect_err("a held name needs a mark");
    assert_eq!(error, RequestError::Unmarked(name("AAA")));
}

#[test]
fn a_universe_name_absent_from_closes_keeps_an_empty_tape() {
    let positions = book(&[]);
    let marks = book(&[]);
    let universe = [name("AAA"), name("BBB")];
    let closes = closes(&[("BBB", &[])]);
    let read = funded(&positions, &marks, &universe, &closes);

    let prepared = prepare(read).expect("read prepares");
    let request = prepared.request();

    assert_eq!(request.tapes.len(), 2);
    assert_eq!(request.tapes[0].instrument, &name("AAA"));
    assert_eq!(request.tapes[0].closes, []);
    assert_eq!(request.tapes[1].instrument, &name("BBB"));
    assert_eq!(request.tapes[1].closes, []);
}

#[test]
fn a_small_nav_still_builds_a_request() {
    let positions = book(&[]);
    let marks = book(&[]);
    let universe = [name("AAA")];
    let closes = closes(&[("AAA", &rising())]);
    let mut read = funded(&positions, &marks, &universe, &closes);
    read.nav = 10.0;

    let prepared = prepare(read).expect("read prepares");
    assert_eq!(prepared.request().account.nav, 10.0);
}

#[test]
fn pending_orders_survive_the_build() {
    let positions = book(&[]);
    let marks = book(&[]);
    let universe = [name("AAA")];
    let closes = closes(&[("AAA", &rising())]);
    let pending = [Pending {
        instrument: name("AAA"),
        delta: 25.0,
    }];
    let mut read = funded(&positions, &marks, &universe, &closes);
    read.pending = &pending;

    let prepared = prepare(read).expect("read prepares");
    let request = prepared.request();

    assert_eq!(request.pending.len(), 1);
    assert_eq!(request.pending[0], pending[0]);
}

#[test]
fn a_dust_position_needs_no_mark() {
    let dust = FLAT_TOLERANCE / 2.0;
    let positions = book(&[("AAA", dust)]);
    let marks = book(&[]);
    let universe = [name("AAA")];
    let closes = closes(&[("AAA", &rising())]);
    let read = funded(&positions, &marks, &universe, &closes);

    let prepared = prepare(read).expect("a flat position needs no mark");
    assert_eq!(prepared.request().account.position(&name("AAA")), dust);
}
