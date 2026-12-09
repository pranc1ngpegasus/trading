// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use signal::params::{MAX_WEIGHT_MIN, SignalParams};
use signal::{Admitted, admit, allocate};
use trading_core::Instrument;

fn name(symbol: &str) -> Instrument {
    Instrument::new(symbol)
}

fn close_to(got: f64, want: f64) -> bool {
    (got - want).abs() <= 1e-12
}

#[test]
fn the_per_name_cap_is_the_admitted_one() {
    let standard = Admitted::standard();
    // 0.50 is above the standard cap of 0.20 and the book stays under the gross
    // cap afterwards, so nothing else can shrink it.
    let book = allocate([(name("AAA"), 0.50)], &standard);
    assert!(close_to(book.get(&name("AAA")), 0.20));

    let tight = admit(SignalParams {
        max_weight: MAX_WEIGHT_MIN,
        ..SignalParams::standard()
    })
    .expect("the minimum cap admits");
    let book = allocate([(name("AAA"), 0.20)], &tight);
    assert!(close_to(book.get(&name("AAA")), MAX_WEIGHT_MIN));
}

#[test]
fn a_book_under_the_gross_cap_keeps_its_weights() {
    let book = allocate(
        [(name("AAA"), 0.10), (name("BBB"), 0.10)],
        &Admitted::standard(),
    );
    assert!(close_to(book.get(&name("AAA")), 0.10));
    assert!(close_to(book.get(&name("BBB")), 0.10));
    assert!(close_to(book.iter().map(|(_, weight)| weight).sum(), 0.20));
}

#[test]
fn a_book_over_the_gross_cap_scales_every_name_by_the_same_factor() {
    let params = Admitted::standard();
    let book = allocate(
        [
            (name("AAA"), 0.20),
            (name("BBB"), 0.20),
            (name("CCC"), 0.20),
        ],
        &params,
    );
    let gross: f64 = book.iter().map(|(_, weight)| weight).sum();
    assert!(close_to(gross, params.gross_cap()));
    let factor = params.gross_cap() / 0.60;
    assert!(close_to(book.get(&name("AAA")), 0.20 * factor));
    assert!(close_to(book.get(&name("CCC")), 0.20 * factor));
}

#[test]
fn an_infinite_weight_is_dropped_not_capped() {
    let book = allocate(
        [(name("AAA"), f64::INFINITY), (name("BBB"), 0.10)],
        &Admitted::standard(),
    );
    assert_eq!(book.get(&name("AAA")), 0.0);
    assert_eq!(book.iter().count(), 1);
    assert!(close_to(book.get(&name("BBB")), 0.10));
}

#[test]
fn a_repeated_name_takes_its_last_usable_weight() {
    // The second weight is not usable, so it cannot erase the first.
    let book = allocate(
        [(name("AAA"), 0.20), (name("AAA"), -0.50)],
        &Admitted::standard(),
    );
    assert!(close_to(book.get(&name("AAA")), 0.20));
}

#[test]
fn a_weight_that_scales_to_zero_is_omitted() {
    // Four names at 0.20 gross 0.80, so the factor is 0.50. The smallest
    // positive weight times 0.50 rounds to zero, and a zero has no name in the
    // book; reading it back is indistinguishable from an absent name only by
    // iterating.
    let tiny = f64::from_bits(1);
    let book = allocate(
        [
            (name("AAA"), 0.20),
            (name("BBB"), 0.20),
            (name("CCC"), 0.20),
            (name("DDD"), 0.20),
            (name("ZERO"), tiny),
        ],
        &Admitted::standard(),
    );
    assert_eq!(book.get(&name("ZERO")), 0.0);
    assert_eq!(book.iter().count(), 4);
    assert!(close_to(book.get(&name("AAA")), 0.10));
}
