// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The packet is one frozen record of one replay.
//!
//! The keys are fixed and ordered, the counts come from the reports, and the
//! coefficients are the set the machine held at the start rather than anything
//! fitted on the way through.

use machine::{Capital, SignalParams, Tape};
use paper::{Replay, ReplayRequest, decode_coefficients, encode, is_frozen_next_close};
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

/// The `session` lines, split on their spaces.
fn session_rows(text: &str) -> Vec<Vec<&str>> {
    text.lines()
        .filter(|line| line.starts_with("session "))
        .map(|line| line.split(' ').collect())
        .collect()
}

/// The whole run encoded, built fresh from `request`.
fn encode_request(
    nav: f64,
    universe: &[Instrument],
    specs: &Specs,
    rows: &[Vec<Tape<'_>>],
) -> String {
    let replay = paper::replay(&request(nav, universe, specs, rows)).expect("the run applies");
    encode(&replay)
}

/// One session of a rising path, so the initial trade is the only decision.
fn one_session() -> Replay {
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let closes = path(BARS, 0.002);
    let row = tapes(&universe, &[&closes]);
    paper::replay(&request(1_000_000.0, &universe, &specs, &[row])).expect("one session applies")
}

/// Four sessions that open above the floor, then gap through it and flatten.
///
/// Session 0 opens just above the floor, session 1 fills it at the same mark,
/// session 2 gaps through the floor and orders the flatten, and session 3
/// fills it. The gap moves NAV and the fills leave the ring nonzero, so a
/// field swap or a single-slot turnover reads differently.
fn floor_run() -> Replay {
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let mut closes = path(BARS, 0.002);
    let peak = closes[BARS - 1];
    closes.push(peak);
    closes.push(peak * 0.90);
    closes.push(peak * 0.90);
    let rows: Vec<Vec<Tape<'_>>> = (BARS..BARS + 4)
        .map(|bars| tapes(&universe, &[&closes[..bars]]))
        .collect();
    let nav = machine::SURVIVAL_MIN_NAV + 10.0;
    paper::replay(&request(nav, &universe, &specs, &rows)).expect("the run applies")
}

/// Five sessions whose held long gaps down past the drawdown limit.
///
/// One session decides `Breaker`, the fill at the next close leaves two
/// nonzero turnover slots, and NAV moves off the starting figure.
fn breaker_run() -> Replay {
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
    paper::replay(&request(1_000_000.0, &universe, &specs, &rows)).expect("the crash applies")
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

/// Four sessions whose long rises past the starting NAV, then falls back.
///
/// The fill at session 1 is worth more at session 2's close, so the peak moves
/// above the starting NAV, and session 3's close marks the book below both.
/// The three NAV keys are therefore distinct, which is what a swap needs to be
/// visible.
fn rise_then_fall_run() -> Replay {
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let mut closes = path(BARS, 0.002);
    let peak = closes[BARS - 1];
    closes.push(peak);
    closes.push(peak * 1.10);
    closes.push(peak * 1.05);
    let rows: Vec<Vec<Tape<'_>>> = (BARS..BARS + 4)
        .map(|bars| tapes(&universe, &[&closes[..bars]]))
        .collect();
    paper::replay(&request(1_000_000.0, &universe, &specs, &rows)).expect("the run applies")
}

#[test]
fn the_encoder_writes_a_header_the_predicate_accepts() {
    // The predicate and `encode` share the three header constants, so this
    // fails if either side is edited alone.
    assert!(is_frozen_next_close(&encode(&one_session())));
    assert!(is_frozen_next_close(&encode(&floor_run())));
    assert!(is_frozen_next_close(&encode(&breaker_run())));
}

#[test]
fn a_run_whose_nav_moves_writes_a_second_byte_exact_packet() {
    // The one-session fixture has one NAV on all three keys and a zero ring, so
    // it cannot tell those keys apart. This one pins a packet whose ending NAV
    // and peak both differ from the start, and whose ring has two nonzero
    // slots. The start and peak coincide here, so
    // `a_run_that_rises_past_its_start_pins_all_three_nav_keys` separates them.
    let replay = floor_run();
    let text = encode(&replay);
    assert_ne!(
        f64_value(&text, "start-nav").to_bits(),
        f64_value(&text, "end-nav").to_bits(),
        "the fixture has to move NAV for a swap to change the bytes"
    );
    assert_ne!(
        f64_value(&text, "end-nav").to_bits(),
        f64_value(&text, "peak-nav").to_bits(),
        "the peak has to differ from the ending NAV too"
    );
    let nonzero = replay
        .state
        .memory
        .turnover
        .iter()
        .filter(|slot| **slot != 0.0)
        .count();
    assert!(nonzero >= 2, "the fixture needs two filled ring slots");
    let sum: f64 = replay.state.memory.turnover.iter().sum();
    assert_ne!(
        sum.to_bits(),
        replay.state.memory.turnover[0].to_bits(),
        "the sum has to differ from slot zero, or a slot read would pass"
    );
    assert_eq!(
        text,
        "\
version 1\n\
fill next-close\n\
frozen true\n\
start-nav 40f86aa000000000\n\
end-nav 40f7f4157ab9d111\n\
peak-nav 40f86aa000000000\n\
sessions 4\n\
closed-floor 2\n\
breaker 0\n\
turnover 3fd745b0128fa799\n\
slow 126\n\
fast 21\n\
vol 21\n\
z-enter 3fe0000000000000\n\
z-exit 0000000000000000\n\
target-vol 3fb47ae147ae147b\n\
max-weight 3fc999999999999a\n\
gross-cap 3fd999999999999a\n\
session 0 2026 1 1 40f86aa000000000 initial 1\n\
session 1 2026 1 2 40f86aa000000000 no-trigger 0\n\
session 2 2026 1 3 40f7f4157ab9d111 signal-change 1\n\
session 3 2026 1 4 40f7f4157ab9d111 no-trigger 0\n\
end\n",
        "the layout is fixed down to the bytes"
    );
}

#[test]
fn the_session_lines_are_one_per_session_in_index_order() {
    for replay in [floor_run(), breaker_run()] {
        let text = encode(&replay);
        let rows = session_rows(&text);
        assert_eq!(
            rows.len(),
            replay.sessions.len(),
            "one session line per replayed session"
        );
        assert_eq!(
            u32::try_from(rows.len()).expect("a session count"),
            u32_value(&text, "sessions"),
            "the header counts the session lines"
        );
        let indexes: Vec<u32> = rows
            .iter()
            .map(|row| row.get(1).expect("an index").parse().expect("an integer"))
            .collect();
        let expected: Vec<u32> = (0..indexes.len())
            .map(|index| u32::try_from(index).expect("an index fits"))
            .collect();
        assert_eq!(indexes, expected, "the lines are in index order");
        for (row, session) in rows.iter().zip(&replay.sessions) {
            assert_eq!(row.len(), 8, "index, date, nav, reason, orders");
            assert_eq!(
                row[5],
                format!("{:016x}", session.nav.to_bits()),
                "the line marks the session NAV"
            );
            assert_eq!(
                row[6],
                session.report.decision.reason.word(),
                "the line carries the decision's reason"
            );
        }
    }
}

#[test]
fn a_replay_that_flattens_on_the_floor_counts_it_and_still_ends() {
    let replay = floor_run();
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
    let replay = breaker_run();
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
        decoded, params,
        "the block is the held set, field for field"
    );
    // `replay` never offers a proposal, so the held set is the standard one.
    // Anything else here would mean the encoder read a set fitted on the way
    // through rather than the one the run traded on.
    assert_eq!(
        decoded,
        SignalParams {
            slow_lookback: 126,
            fast_lookback: 21,
            vol_lookback: 21,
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
fn the_turnover_field_is_the_ring_summed_and_not_one_slot() {
    // `breaker_run` fills two slots, so the sum and slot zero differ and an
    // encoder that wrote a single slot would fail here.
    let replay = breaker_run();
    let ring = &replay.state.memory.turnover;
    let sum: f64 = ring.iter().sum();
    assert_ne!(
        sum.to_bits(),
        ring[0].to_bits(),
        "the fixture needs a sum that differs from slot zero"
    );
    let text = encode(&replay);
    assert_eq!(f64_value(&text, "turnover").to_bits(), sum.to_bits());
    assert_ne!(
        f64_value(&text, "turnover").to_bits(),
        ring[0].to_bits(),
        "the packet writes the sum, not the first slot"
    );
}

#[test]
fn the_packet_reads_the_nav_keys_from_the_figures_they_name() {
    let replay = breaker_run();
    let text = encode(&replay);
    assert_eq!(
        f64_value(&text, "start-nav").to_bits(),
        replay.start_nav.to_bits()
    );
    assert_eq!(
        f64_value(&text, "end-nav").to_bits(),
        replay.book.nav.to_bits()
    );
    assert_eq!(
        f64_value(&text, "peak-nav").to_bits(),
        replay.state.memory.peak_nav.to_bits()
    );
}

#[test]
fn two_runs_of_the_same_request_encode_the_same_bytes() {
    // Two separate replays, not one value encoded twice, so ordered iteration
    // over a fixture with more than one session is what the bytes pin.
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let mut closes = path(BARS, 0.002);
    let peak = closes[BARS - 1];
    closes.push(peak);
    closes.push(peak * 0.4);
    let rows: Vec<Vec<Tape<'_>>> = (BARS..closes.len())
        .map(|bars| tapes(&universe, &[&closes[..bars]]))
        .collect();
    let first = encode_request(1_000_000.0, &universe, &specs, &rows);
    let second = encode_request(1_000_000.0, &universe, &specs, &rows);
    assert_eq!(first, second);
    assert!(session_rows(&first).len() > 1, "the fixture has sessions");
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

#[test]
fn a_truncated_or_overlong_text_is_not_decoded() {
    let text = encode(&one_session());
    let truncated = text.strip_suffix("end\n").expect("the packet ends");
    assert!(decode_coefficients(truncated).is_none());
    let trailing = format!("{text}session 1 2026 1 2 0 no-trigger 0\n");
    assert!(decode_coefficients(&trailing).is_none());
    let wrong_version = text.replacen("version 1", "version 2", 1);
    assert!(decode_coefficients(&wrong_version).is_none());
}
#[test]
fn a_run_that_rises_past_its_start_pins_all_three_nav_keys() {
    // Every other fixture starts at its peak, so `start-nav` and `peak-nav`
    // carry the same number and a swap between them reads identically. Here
    // session 2's close marks the long above the starting NAV and session 3's
    // marks it back below, so all three keys differ and a swap changes bytes.
    let replay = rise_then_fall_run();
    let text = encode(&replay);
    let start = f64_value(&text, "start-nav").to_bits();
    let end = f64_value(&text, "end-nav").to_bits();
    let peak = f64_value(&text, "peak-nav").to_bits();
    assert_eq!(start, replay.start_nav.to_bits());
    assert_eq!(end, replay.book.nav.to_bits());
    assert_eq!(peak, replay.state.memory.peak_nav.to_bits());
    assert_ne!(start, end, "the run has to end off its starting NAV");
    assert_ne!(start, peak, "the peak has to rise above the starting NAV");
    assert_ne!(end, peak, "the peak has to differ from the ending NAV");
    assert_eq!(
        text,
        "\
version 1\n\
fill next-close\n\
frozen true\n\
start-nav 412e848000000000\n\
end-nav 412eceb08e96aa17\n\
peak-nav 412f18e11d2d542d\n\
sessions 4\n\
closed-floor 0\n\
breaker 0\n\
turnover 3fc84f7b279f0901\n\
slow 126\n\
fast 21\n\
vol 21\n\
z-enter 3fe0000000000000\n\
z-exit 0000000000000000\n\
target-vol 3fb47ae147ae147b\n\
max-weight 3fc999999999999a\n\
gross-cap 3fd999999999999a\n\
session 0 2026 1 1 412e848000000000 initial 1\n\
session 1 2026 1 2 412e848000000000 no-trigger 0\n\
session 2 2026 1 3 412f18e11d2d542d no-trigger 0\n\
session 3 2026 1 4 412eceb08e96aa17 no-trigger 0\n\
end\n",
        "the layout is fixed down to the bytes"
    );
}
