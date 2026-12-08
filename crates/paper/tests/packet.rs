// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The packet is one frozen record of one replay.
//!
//! The keys are fixed and ordered, the counts come from the reports, and the
//! coefficients are the set the machine held at the start rather than anything
//! fitted on the way through.

use machine::{Capital, Tape};
use paper::{Coefficients, Replay, ReplayRequest, decode_coefficients, encode};
use trading_core::{ContractSpec, Instrument, Reason, Specs};

fn name(symbol: &str) -> Instrument {
    Instrument::new(symbol)
}

fn equity(symbols: &[&str]) -> Specs {
    Specs::new(
        symbols
            .iter()
            .map(|symbol| (name(symbol), ContractSpec::equity())),
    )
}

/// One close more than the standard signal's longest window.
const BARS: usize = 127;

/// A deterministic price path with a drift and a wobble.
fn path(len: usize, drift: f64) -> Vec<f64> {
    (0..len)
        .map(|t| {
            let x = f64::from(u32::try_from(t).unwrap_or(u32::MAX));
            100.0 * 0.02f64.mul_add((x * 0.37).sin(), drift * x).exp()
        })
        .collect()
}

fn tapes<'a>(names: &'a [Instrument], series: &[&'a [f64]]) -> Vec<Tape<'a>> {
    names
        .iter()
        .zip(series)
        .map(|(instrument, closes)| Tape { instrument, closes })
        .collect()
}

const fn request<'a>(
    nav: f64,
    universe: &'a [Instrument],
    specs: &'a Specs,
    sessions: &'a [Vec<Tape<'a>>],
) -> ReplayRequest<'a> {
    ReplayRequest {
        nav,
        universe,
        specs,
        sessions,
    }
}

/// The value on a `key value...` line.
fn value<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))
        .unwrap_or_else(|| panic!("the packet has {key}"))
}

fn u32_value(text: &str, key: &str) -> u32 {
    value(text, key).parse().expect("an integer field")
}

fn f64_value(text: &str, key: &str) -> f64 {
    f64::from_bits(u64::from_str_radix(value(text, key), 16).expect("a hex field"))
}

/// One session of a rising path, so the initial trade is the only decision.
fn one_session() -> Replay {
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let closes = path(BARS, 0.002);
    let row = tapes(&universe, &[&closes]);
    paper::replay(&request(1_000_000.0, &universe, &specs, &[row])).expect("one session applies")
}

#[test]
fn one_session_writes_every_fixed_key_in_order() {
    let replay = one_session();
    let text = encode(&replay);
    let keys: Vec<&str> = text
        .lines()
        .map(|line| line.split(' ').next().unwrap_or(line))
        .collect();
    assert_eq!(
        keys,
        [
            "version",
            "fill",
            "frozen",
            "start-nav",
            "end-nav",
            "peak-nav",
            "sessions",
            "closed-floor",
            "breaker",
            "turnover",
            "slow",
            "fast",
            "vol",
            "z-enter",
            "z-exit",
            "target-vol",
            "max-weight",
            "gross-cap",
            "session",
            "end",
        ],
        "a key out of order is not a packet"
    );
    assert_eq!(
        text,
        "version 1\n\
         fill next-close\n\
         frozen true\n\
         start-nav 412e848000000000\n\
         end-nav 412e848000000000\n\
         peak-nav 412e848000000000\n\
         sessions 1\n\
         closed-floor 0\n\
         breaker 0\n\
         turnover 0000000000000000\n\
         slow 126\n\
         fast 21\n\
         vol 21\n\
         z-enter 3fe0000000000000\n\
         z-exit 0000000000000000\n\
         target-vol 3fb47ae147ae147b\n\
         max-weight 3fc999999999999a\n\
         gross-cap 3fd999999999999a\n\
         session 0 2026 1 1 412e848000000000 initial 1\n\
         end\n",
        "the layout is fixed down to the bytes"
    );
}

#[test]
fn a_replay_that_flattens_on_the_floor_counts_it_and_still_ends() {
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    // Session 0 opens just above the floor, session 1 fills it at the same
    // mark, session 2 gaps through the floor and orders the flatten, and
    // session 3 fills it.
    let mut closes = path(BARS, 0.002);
    let peak = closes[BARS - 1];
    closes.push(peak);
    closes.push(peak * 0.90);
    closes.push(peak * 0.90);
    let rows: Vec<Vec<Tape<'_>>> = (BARS..BARS + 4)
        .map(|bars| tapes(&universe, &[&closes[..bars]]))
        .collect();
    let nav = machine::SURVIVAL_MIN_NAV + 10.0;
    let replay = paper::replay(&request(nav, &universe, &specs, &rows)).expect("the run applies");

    let flattened = replay
        .sessions
        .iter()
        .filter(|session| matches!(session.report.capital, Capital::Closed { .. }))
        .count();
    assert_eq!(
        flattened, 2,
        "the crossing and the session after it are closed"
    );
    let text = encode(&replay);
    assert_eq!(
        u32_value(&text, "closed-floor"),
        u32::try_from(flattened).expect("a session count fits a packet integer")
    );
    assert_eq!(u32_value(&text, "sessions"), 4);
    assert!(text.ends_with("end\n"), "the packet still closes");
}

#[test]
fn a_replay_that_never_broke_down_writes_breaker_zero() {
    let replay = one_session();
    let never_broke = replay
        .sessions
        .iter()
        .all(|session| session.report.decision.reason != Reason::Breaker);
    assert!(never_broke, "the fixture has to run without a breaker");
    assert_eq!(u32_value(&encode(&replay), "breaker"), 0);
}

#[test]
fn a_replay_that_tripped_counts_the_breaker_sessions() {
    // A held long gaps down past the drawdown limit, so one session decides
    // `Breaker` and the packet has to count it.
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let mut closes = path(BARS, 0.002);
    let peak = closes[BARS - 1];
    closes.push(peak);
    let crash = peak * 0.4;
    closes.push(crash);
    for step in 1..=3 {
        closes.push(crash * 0.002f64.mul_add(f64::from(step), 1.0));
    }
    let rows: Vec<Vec<Tape<'_>>> = (BARS..closes.len())
        .map(|bars| tapes(&universe, &[&closes[..bars]]))
        .collect();
    let replay =
        paper::replay(&request(1_000_000.0, &universe, &specs, &rows)).expect("the crash applies");
    let tripped = replay
        .sessions
        .iter()
        .filter(|session| session.report.decision.reason == Reason::Breaker)
        .count();
    assert_eq!(tripped, 1, "the fixture has to trip exactly once");
    assert_eq!(u32_value(&encode(&replay), "breaker"), 1);
}

#[test]
fn the_decoded_coefficients_are_the_ones_the_run_traded_on() {
    let replay = one_session();
    let params = replay.state.params;
    let decoded = decode_coefficients(&encode(&replay)).expect("the packet carries them");
    assert_eq!(
        decoded,
        Coefficients {
            slow: params.slow_lookback,
            fast: params.fast_lookback,
            vol: params.vol_lookback,
            z_enter: params.z_enter,
            z_exit: params.z_exit,
            target_vol: params.target_vol,
            max_weight: params.max_weight,
            gross_cap: params.gross_cap,
        }
    );
    // `replay` never offers a proposal, so the held set is the standard one.
    // Anything else here would mean the encoder read a set fitted on the way
    // through rather than the one the run traded on.
    assert_eq!(
        decoded,
        Coefficients {
            slow: 126,
            fast: 21,
            vol: 21,
            z_enter: 0.50,
            z_exit: 0.0,
            target_vol: 0.08,
            max_weight: 0.20,
            gross_cap: 0.40,
        }
    );
    assert_eq!(
        decoded.z_enter.to_bits(),
        params.z_enter.to_bits(),
        "a coefficient round trips on its bits"
    );
}

#[test]
fn the_packet_is_the_sum_of_the_ring_and_the_marks_of_the_book() {
    let replay = one_session();
    let text = encode(&replay);
    let turnover: f64 = replay.state.memory.turnover.iter().sum();
    assert_eq!(f64_value(&text, "turnover").to_bits(), turnover.to_bits());
    assert_eq!(
        f64_value(&text, "end-nav").to_bits(),
        replay.book.nav.to_bits()
    );
    assert_eq!(
        f64_value(&text, "start-nav").to_bits(),
        replay.start_nav.to_bits()
    );
    assert_eq!(
        f64_value(&text, "peak-nav").to_bits(),
        replay.state.memory.peak_nav.to_bits()
    );
}

#[test]
fn the_same_replay_encodes_the_same_bytes() {
    let replay = one_session();
    assert_eq!(encode(&replay), encode(&replay));
}

#[test]
fn a_coefficient_that_is_not_where_the_layout_puts_it_is_not_decoded() {
    let replay = one_session();
    let text = encode(&replay);
    let without_slow: String = text.lines().filter(|line| !line.starts_with("slow ")).fold(
        String::new(),
        |mut text, line| {
            text.push_str(line);
            text.push('\n');
            text
        },
    );
    assert!(decode_coefficients(&without_slow).is_none());
}
