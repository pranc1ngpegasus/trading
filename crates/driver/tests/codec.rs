// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The snapshot grammar: the bytes that decode, the fault each rejection names,
//! and that a decoded file re-encodes to itself.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use driver::{Approval, Corrupt, Loaded, SNAPSHOT_NAME, SnapshotError, Unsent, load, save};
use machine::{Machine, StepRequest, Tape};
use trading_core::{
    AccountSnapshot, Breaker, CivilDate, ContractSpec, Instrument, Reason, Session, Specs,
};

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

fn universe() -> Vec<Instrument> {
    vec![name("AAA"), name("BBB")]
}

fn path_of(len: usize, drift: f64) -> Vec<f64> {
    (0..len)
        .map(|t| {
            let x = f64::from(u32::try_from(t).unwrap_or(u32::MAX));
            100.0 * 0.02f64.mul_add((x * 0.37).sin(), drift * x).exp()
        })
        .collect()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("driver-codec-{}-{n}", std::process::id()));
        fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, text: &str) {
        fs::write(self.0.join(SNAPSHOT_NAME), text).expect("snapshot writes");
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The file a stepped, offered machine writes, with no orders in it.
fn stepped_text() -> String {
    let universe = universe();
    let mut machine = Machine::conservative(equity(&["AAA", "BBB"]), universe.clone());
    let closes = path_of(400, 0.002);
    let price = *closes.last().expect("tape");
    let tapes: Vec<Tape<'_>> = universe
        .iter()
        .map(|instrument| Tape {
            instrument,
            closes: &closes,
        })
        .collect();
    let account = AccountSnapshot::new(
        1_000_000.0,
        1_000_000.0,
        [],
        universe
            .iter()
            .map(|instrument| (instrument.clone(), price)),
    )
    .expect("snapshot validates");
    machine
        .step(&StepRequest {
            session: Session {
                index: 0,
                date: CivilDate {
                    year: 2026,
                    month: 3,
                    day: 2,
                },
            },
            next_session: None,
            account: &account,
            tapes: &tapes,
            pending: &[],
        })
        .expect("session applies");
    let dir = Scratch::new();
    save(
        dir.path(),
        &machine,
        &Unsent {
            reason: None,
            orders: Vec::new(),
            approval: Approval::None,
        },
        None,
    )
    .expect("fixture saves");
    fs::read_to_string(dir.path().join(SNAPSHOT_NAME)).expect("fixture reads")
}

/// The file a machine that has never run a session writes.
fn unstarted_text() -> String {
    let machine = Machine::conservative(equity(&["AAA", "BBB"]), universe());
    let dir = Scratch::new();
    save(
        dir.path(),
        &machine,
        &Unsent {
            reason: None,
            orders: Vec::new(),
            approval: Approval::None,
        },
        None,
    )
    .expect("fresh save");
    fs::read_to_string(dir.path().join(SNAPSHOT_NAME)).expect("fresh read")
}

/// `text` with one order in its trailer, on the stepped fixture's session.
fn with_order(text: &str, bits: &str, approval: &str) -> String {
    text.replacen(
        "reason none\norders 0\napproval none\n",
        &format!("reason initial\norders 1\norder buy AAA {bits}\napproval {approval}\n"),
        1,
    )
}

fn load_text(text: &str) -> Result<Option<Loaded>, SnapshotError> {
    let dir = Scratch::new();
    dir.write(text);
    load(dir.path(), equity(&["AAA", "BBB"]), universe())
}

fn accepts(text: &str) -> Loaded {
    load_text(text)
        .expect("the file decodes")
        .expect("an existing file is not a first start")
}

fn rejects(text: &str, fault: Corrupt, what: &str) {
    match load_text(text) {
        Err(SnapshotError::Corrupt(corrupt)) => {
            assert_eq!(corrupt, fault, "{what}: wrong fault");
        }
        Err(error) => panic!("{what}: unexpected {error}"),
        Ok(None) => panic!("{what}: an existing file is not a first start"),
        Ok(Some(_)) => panic!("{what}: corrupt bytes produced a machine"),
    }
}

#[test]
fn the_fixture_is_a_complete_version_one_file() {
    let text = stepped_text();
    let loaded = accepts(&text);
    assert_eq!(loaded.machine.export().index, Some(0));
    assert_eq!(
        loaded.unsent,
        Unsent {
            reason: None,
            orders: Vec::new(),
            approval: Approval::None,
        }
    );
    assert!(text.starts_with("version 2\n"));
    assert!(text.ends_with("approval none\nend\n"));
}

#[test]
fn every_breaker_word_decodes_to_the_state_it_names() {
    let text = stepped_text();
    let cases = [
        ("armed", Breaker::Armed),
        ("exit-pending", Breaker::ExitPending),
        ("reentry-pending", Breaker::ReentryPending),
        ("cooldown 5", Breaker::Cooldown { left: 5 }),
    ];
    for (word, expected) in cases {
        let forged = text.replacen("breaker armed", &format!("breaker {word}"), 1);
        assert_eq!(
            accepts(&forged).machine.breaker(),
            expected,
            "the breaker word {word} is its own state"
        );
    }
    let unknown = text.replacen("breaker armed", "breaker waiting", 1);
    rejects(&unknown, Corrupt::Record, "a breaker word outside the set");
    let bare = text.replacen("breaker armed", "breaker", 1);
    rejects(&bare, Corrupt::Record, "a breaker with no state");
}

#[test]
fn every_reason_word_decodes_to_the_reason_it_names() {
    let text = stepped_text();
    let cases = [
        ("none", None),
        ("initial", Some(Reason::Initial)),
        ("calendar", Some(Reason::Calendar)),
        ("signal-change", Some(Reason::SignalChange)),
        ("drift", Some(Reason::Drift)),
        ("breaker", Some(Reason::Breaker)),
        ("post-cooldown", Some(Reason::PostCooldown)),
        ("no-trigger", Some(Reason::NoTrigger)),
        ("cooldown", Some(Reason::Cooldown)),
        ("turnover-budget", Some(Reason::TurnoverBudget)),
    ];
    for (word, expected) in cases {
        let forged = text.replacen("reason none", &format!("reason {word}"), 1);
        assert_eq!(
            accepts(&forged).unsent.reason,
            expected,
            "the reason word {word} is its own reason"
        );
    }
    let unknown = text.replacen("reason none", "reason maybe", 1);
    rejects(&unknown, Corrupt::Record, "a reason outside the set");
}

#[test]
fn a_count_past_the_lines_left_is_truncated() {
    let text = stepped_text();
    // Five rows are claimed and two lines are left, so the file ended early.
    let over = text.replacen("orders 0", "orders 5", 1);
    rejects(&over, Corrupt::Truncated, "a count past the end");
    // Two rows are claimed and two lines are left: the count fits, and the row
    // that is there is not an order.
    let equal = text.replacen("orders 0", "orders 2", 1);
    rejects(&equal, Corrupt::Record, "a count equal to the lines left");
}

#[test]
fn a_float_is_exactly_sixteen_lower_case_hex_digits() {
    let text = stepped_text();
    let cases = [
        ("412e84800000000", "fifteen digits"),
        ("412e8480000000000", "seventeen digits"),
        ("412E848000000000", "an upper case digit"),
        ("412e84800000000g", "a byte that is not hex"),
        ("-12e848000000000", "a sign"),
    ];
    for (token, what) in cases {
        let forged = text.replacen("peak 412e848000000000", &format!("peak {token}"), 1);
        assert_ne!(forged, text, "the fixture has a peak");
        rejects(&forged, Corrupt::Float, what);
    }
}

#[test]
fn an_integer_is_a_canonical_decimal() {
    let text = stepped_text();
    let cases = [
        ("index 01", "a leading zero"),
        ("index 00", "zero written twice"),
        ("index -1", "a minus sign on an unsigned field"),
        ("index 1_000", "a separator"),
        ("index +1", "a plus sign"),
    ];
    for (line, what) in cases {
        let forged = text.replacen("index 0", line, 1);
        assert_ne!(forged, text, "the fixture has a session index");
        rejects(&forged, Corrupt::Integer, what);
    }
    let month = text.replacen("session 0 2026 3 2", "session 0 2026 03 2", 1);
    rejects(&month, Corrupt::Integer, "a leading zero in the month");
}

#[test]
fn a_signed_year_is_the_date_it_names() {
    let text = stepped_text();
    let negative = text.replacen("session 0 2026 3 2", "session 0 -2026 3 2", 1);
    assert_ne!(negative, text, "the fixture has a session date");
    let loaded = accepts(&negative);
    assert_eq!(
        loaded.machine.export().memory.previous_session,
        Some(Session {
            index: 0,
            date: CivilDate {
                year: -2026,
                month: 3,
                day: 2,
            },
        }),
        "the minus sign reaches the date"
    );

    let zero = text.replacen("session 0 2026 3 2", "session 0 0 3 2", 1);
    assert_eq!(
        accepts(&zero)
            .machine
            .export()
            .memory
            .previous_session
            .map(|session| session.date.year),
        Some(0)
    );

    let negative_zero = text.replacen("session 0 2026 3 2", "session 0 -0 3 2", 1);
    assert_ne!(negative_zero, text, "the fixture has a session date");
    rejects(&negative_zero, Corrupt::Integer, "a negative zero year");
}

#[test]
fn a_record_is_tokens_with_one_space_between_them() {
    let text = stepped_text();
    let cases = [
        ("index 0", " index 0", "a leading space"),
        ("index 0", "index 0 ", "a trailing space"),
        ("index 0", "index  0", "a double space"),
        ("index 0", "index\t0", "a tab between tokens"),
        ("version 2", "version  2", "a double space in the version"),
    ];
    for (from, to, what) in cases {
        let forged = text.replacen(from, to, 1);
        assert_ne!(forged, text, "{what}: the fixture has {from}");
        rejects(&forged, Corrupt::Record, what);
    }
    // A tab inside a symbol is a symbol the parser must not accept: the record
    // itself is one token, and a name is one token too.
    let tabbed = text.replacen("weight AAA ", "weight AA\tA ", 1);
    assert_ne!(tabbed, text, "the fixture has a AAA weight");
    rejects(&tabbed, Corrupt::Record, "a tab inside a symbol");
}

#[test]
fn a_stray_space_in_a_row_is_a_record_fault_not_a_float_fault() {
    // The row still splits into three columns, so a parser that only counted
    // columns would read the empty column as the weight and blame the float.
    // The grammar rejects the row itself.
    let text = stepped_text();
    let trailing = text.replacen("weight AAA 3fc851eb851eb852", "weight AAA ", 1);
    assert!(
        trailing.contains("weight AAA \n"),
        "the row keeps its space"
    );
    rejects(&trailing, Corrupt::Record, "a trailing space on a row");

    let doubled = text.replacen("weight AAA 3fc851eb851eb852", "weight  AAA", 1);
    assert!(
        doubled.contains("weight  AAA\n"),
        "the row keeps two spaces"
    );
    rejects(&doubled, Corrupt::Record, "a double space on a row");
}

#[test]
fn a_duplicate_or_out_of_order_symbol_is_a_record_fault() {
    let text = stepped_text();
    let duplicated = text.replacen("weight BBB ", "weight AAA ", 1);
    assert_ne!(duplicated, text, "the fixture has two target names");
    rejects(&duplicated, Corrupt::Record, "a repeated target symbol");

    let swapped = {
        let mut lines: Vec<&str> = text.lines().collect();
        let weights: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.starts_with("weight "))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(weights.len(), 2, "the fixture has two weights");
        lines.swap(weights[0], weights[1]);
        let mut out = lines.join("\n");
        out.push('\n');
        out
    };
    rejects(&swapped, Corrupt::Record, "target symbols out of order");

    let regimes = text.replacen("regime BBB long", "regime AAA long", 1);
    assert_ne!(regimes, text, "the fixture has two regime names");
    rejects(&regimes, Corrupt::Record, "a repeated regime symbol");
}

#[test]
fn the_file_has_one_text_encoding() {
    let text = stepped_text();
    let empty = Scratch::new();
    empty.write("");
    assert!(
        matches!(
            load(empty.path(), equity(&["AAA", "BBB"]), universe()),
            Err(SnapshotError::Corrupt(Corrupt::Truncated))
        ),
        "an empty file ended before its first line"
    );

    let crlf = text.replace('\n', "\r\n");
    rejects(&crlf, Corrupt::Record, "a CRLF file");

    let two_newlines = format!("{text}\n");
    rejects(&two_newlines, Corrupt::Trailing, "a blank line after end");

    let newline = Scratch::new();
    newline.write("\n");
    assert!(
        matches!(
            load(newline.path(), equity(&["AAA", "BBB"]), universe()),
            Err(SnapshotError::Corrupt(Corrupt::Trailing))
        ),
        "a file of one newline is a blank record"
    );

    // A blank line between two records is empty, and an empty line has no
    // tokens: it is a record fault, not a record of one empty field.
    let blank_middle = text.replacen("breaker armed\n", "breaker armed\n\n", 1);
    assert_ne!(blank_middle, text, "the fixture has a breaker record");
    rejects(
        &blank_middle,
        Corrupt::Record,
        "a blank line between records",
    );
}

#[test]
fn a_quantity_must_be_finite_and_positive() {
    let text = stepped_text();
    let cases = [
        ("0000000000000000", "zero"),
        ("8000000000000000", "negative zero"),
        ("bff0000000000000", "a negative quantity"),
        ("7ff0000000000000", "an infinite quantity"),
        ("7ff8000000000000", "a NaN quantity"),
    ];
    for (bits, what) in cases {
        let forged = with_order(&text, bits, "pending");
        assert_ne!(forged, text, "the fixture has an empty trailer");
        rejects(&forged, Corrupt::Quantity, what);
    }
    // A finite positive quantity is the one shape the trailer holds.
    let accepted = with_order(&text, "3ff0000000000000", "pending");
    let loaded = accepts(&accepted);
    assert_eq!(loaded.unsent.orders.len(), 1);
    assert_eq!(
        loaded.unsent.orders[0].quantity.to_bits(),
        1.0_f64.to_bits()
    );
}

#[test]
fn a_trailer_must_agree_with_an_unstarted_machine() {
    let text = unstarted_text();
    assert!(text.contains("index none\n"), "the fixture has not started");

    let named = text.replacen("reason none", "reason initial", 1);
    rejects(
        &named,
        Corrupt::Trailer,
        "a reason before the first session",
    );

    let approved = text.replacen("approval none", "approval pending", 1);
    rejects(
        &approved,
        Corrupt::Trailer,
        "an approval before the first session",
    );

    let ordered = text.replacen(
        "orders 0\napproval none",
        "orders 1\norder buy AAA 3ff0000000000000\napproval pending",
        1,
    );
    rejects(
        &ordered,
        Corrupt::Orders,
        "an order before the first session",
    );

    let target = text.replacen("target none", "target 0", 1);
    rejects(
        &target,
        Corrupt::Target,
        "a target before the first session",
    );
}

#[test]
fn a_trailer_without_an_approval_is_a_fault() {
    let text = stepped_text();
    let forged = with_order(&text, "3ff0000000000000", "none");
    assert_ne!(forged, text, "the fixture has an empty trailer");
    rejects(&forged, Corrupt::Approval, "orders with no approval");
}

#[test]
fn a_stored_state_restore_refuses_is_a_corrupt_file() {
    // The coefficient box is signal's, not the file's.
    let text = stepped_text();
    let slow = text.replacen("admitted slow 126", "admitted slow 10", 1);
    rejects(&slow, Corrupt::Coefficients, "coefficients outside the box");

    // A key with the right number of columns but not the key.
    let key = text.replacen("admitted slow 126", "admitted sloq 126", 1);
    rejects(&key, Corrupt::Record, "a key that is not the record's key");

    let weight = text.replacen(
        "weight AAA 3fc851eb851eb852",
        "weight AAA 4026000000000000",
        1,
    );
    rejects(&weight, Corrupt::Weight, "a weight above the type's limit");

    let index = text.replacen("index 0", "index 1", 1);
    rejects(&index, Corrupt::Index, "an index that moved alone");

    let breaker = text.replacen("breaker armed", "breaker cooldown 0", 1);
    rejects(&breaker, Corrupt::Breaker, "a cooldown with nothing left");

    let date = text.replacen("session 0 2026 3 2", "session 0 2026 13 2", 1);
    rejects(&date, Corrupt::Date, "a month that is not one");

    let turnover = text.replacen("turnover-next 0", "turnover-next 252", 1);
    rejects(&turnover, Corrupt::Turnover, "a ring index past the window");
}

mod properties {
    use std::sync::OnceLock;

    use proptest::prelude::*;

    use super::*;

    fn fixture() -> &'static str {
        static TEXT: OnceLock<String> = OnceLock::new();
        TEXT.get_or_init(stepped_text)
    }

    /// Bytes a hand edit and a torn write both produce in a text file.
    const DAMAGE: [u8; 8] = *b" \n\r\t0A-g";

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn a_damaged_byte_is_decoded_or_rejected_never_a_panic(
            position in 0usize..4096,
            damage in 0usize..8,
        ) {
            let original = fixture();
            let mut bytes = original.as_bytes().to_vec();
            let at = position % bytes.len();
            bytes[at] = DAMAGE[damage];
            let text = String::from_utf8(bytes).expect("an ASCII byte keeps the text UTF-8");

            let dir = Scratch::new();
            dir.write(&text);
            match load(dir.path(), equity(&["AAA", "BBB"]), universe()) {
                Ok(None) => prop_assert!(false, "an existing file is not a first start"),
                Ok(Some(loaded)) => {
                    // Whatever the damage left behind is a valid file, so it
                    // re-encodes to exactly the bytes that decoded it.
                    let again = Scratch::new();
                    save(again.path(), &loaded.machine, &loaded.unsent, loaded.live.as_ref())
                        .expect("a decoded state encodes");
                    let canonical =
                        fs::read_to_string(again.path().join(SNAPSHOT_NAME)).expect("it reads");
                    prop_assert_eq!(canonical, text, "a decoded file is its own encoding");
                }
                Err(_) => {}
            }
        }

        #[test]
        fn arbitrary_text_is_decoded_or_rejected_never_a_panic(text in any::<String>()) {
            let dir = Scratch::new();
            dir.write(&text);
            let _ = load(dir.path(), equity(&["AAA", "BBB"]), universe());
        }
    }
}
