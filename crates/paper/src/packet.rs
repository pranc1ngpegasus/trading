//! One frozen record of a finished [`Replay`].
//!
//! The packet is the only thing a later reader sees. It is one pass with the
//! coefficients the run traded on, written once at the end: [`encode`] never
//! steps the machine and never fits a second set of coefficients. A number the
//! replay did not compute is not in the file, which is why there is no Sharpe,
//! no cost, and no sentence.
//!
//! # Layout
//!
//! Fixed keys, one record per line, in the order below. A missing key, a key
//! out of order, or a line after `end` is not a packet. Floats are the 16 hex
//! digits of [`f64::to_bits`], the same encoding the state file uses, so a
//! coefficient survives without moving by an ulp.
//!
//! [`is_frozen_next_close`] reads the first three lines only. A packet that
//! stops after them is accepted there, so a caller that gates on the header
//! accepts a file the replay never finished writing. `decode_coefficients` is
//! the check that also needs the body.
//!
//! `session` repeats once per replayed session, in index order. `closed-floor`
//! counts the sessions whose report capital was closed, and `breaker` counts
//! the sessions whose decision reason was `Breaker`. `turnover` is the ring
//! summed at the end, which is the figure the budget reads.
//!
//! The reason words are [`Reason::word`]'s, the same spelling the state file
//! writes, so one vocabulary covers both files.

use std::fmt::Write;

use machine::{Capital, SignalParams};
use trading_core::Reason;

use crate::Replay;

/// Line number of `slow`, the first coefficient, in an encoded packet.
const COEFFICIENTS_AT: usize = 10;

/// The three lines that open every packet. [`encode`] writes them and
/// [`is_frozen_next_close`] reads them, so the writer and the predicate cannot
/// disagree about the header.
const VERSION_LINE: &str = "version 1";
const FILL_LINE: &str = "fill next-close";
const FROZEN_LINE: &str = "frozen true";

/// Write `replay` as one packet.
///
/// Every figure comes from the replay: the starting NAV, the ending book's
/// NAV, the machine's peak and ring, and each session's own report. The
/// coefficients are `state.params`, which are the set the run traded on
/// because [`replay`](crate::replay) never offers a proposal. Nothing here
/// runs a second pass, so the same [`Replay`] always writes the same bytes.
#[must_use]
pub fn encode(replay: &Replay) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{VERSION_LINE}");
    let _ = writeln!(out, "{FILL_LINE}");
    let _ = writeln!(out, "{FROZEN_LINE}");
    write_hex(&mut out, "start-nav", replay.start_nav);
    write_hex(&mut out, "end-nav", replay.book.nav);
    write_hex(&mut out, "peak-nav", replay.state.memory.peak_nav);
    // Counts print as `usize`: a replay cannot hold more sessions than the
    // `u32` session index that dates it, so the decimal is the field's value
    // with no cast that could saturate and contradict the session lines.
    let _ = writeln!(out, "sessions {}", replay.sessions.len());
    let closed = replay
        .sessions
        .iter()
        .filter(|session| matches!(session.report.capital, Capital::Closed { .. }))
        .count();
    let _ = writeln!(out, "closed-floor {closed}");
    let broke = replay
        .sessions
        .iter()
        .filter(|session| session.report.decision.reason == Reason::Breaker)
        .count();
    let _ = writeln!(out, "breaker {broke}");
    write_hex(
        &mut out,
        "turnover",
        replay.state.memory.turnover.iter().sum(),
    );
    let params = replay.state.params;
    let _ = writeln!(out, "slow {}", params.slow_lookback);
    let _ = writeln!(out, "fast {}", params.fast_lookback);
    let _ = writeln!(out, "vol {}", params.vol_lookback);
    write_hex(&mut out, "z-enter", params.z_enter);
    write_hex(&mut out, "z-exit", params.z_exit);
    write_hex(&mut out, "target-vol", params.target_vol);
    write_hex(&mut out, "max-weight", params.max_weight);
    write_hex(&mut out, "gross-cap", params.gross_cap);
    for session in &replay.sessions {
        let date = session.session.date;
        // `orders` is the report's approved list, which is what the replay
        // submits and fills; `refused` is a separate field, so a session that
        // decided to trade and was refused reads `orders 0`. The decision
        // carries no order count of its own.
        let _ = writeln!(
            out,
            "session {} {} {} {} {:016x} {} {}",
            session.session.index,
            date.year,
            date.month,
            date.day,
            session.nav.to_bits(),
            session.report.decision.reason.word(),
            session.report.orders.len(),
        );
    }
    let _ = writeln!(out, "end");
    out
}

/// Whether `text` opens with the three lines [`encode`] writes for a frozen
/// next-close version-1 packet.
///
/// Only the header is read, and a text that carries the header and nothing
/// else still answers `true`: the body belongs to the replay that wrote it.
#[must_use]
pub fn is_frozen_next_close(text: &str) -> bool {
    let mut lines = text.lines();
    lines.next() == Some(VERSION_LINE)
        && lines.next() == Some(FILL_LINE)
        && lines.next() == Some(FROZEN_LINE)
}

/// The eight coefficients a packet records.
///
/// `None` when the text is not a packet at all, or when the coefficient block
/// is not where the fixed layout puts it, a key there is missing or out of
/// order, or a value is not that coefficient's number. It is not a parser: the
/// whole-file check is the first line and the last, and only the coefficient
/// block is read in between.
#[must_use]
pub fn decode_coefficients(text: &str) -> Option<SignalParams> {
    // A truncated packet and a packet with a line after `end` are both "not a
    // packet", and this is the crate's only decoder, so it refuses both.
    let lines: Vec<&str> = text.lines().collect();
    if lines.first() != Some(&VERSION_LINE) || lines.last() != Some(&"end") {
        return None;
    }
    let block = lines.get(COEFFICIENTS_AT..COEFFICIENTS_AT + 8)?;
    let mut block = block.iter().copied();
    Some(SignalParams {
        slow_lookback: read_u32(block.next(), "slow")?,
        fast_lookback: read_u32(block.next(), "fast")?,
        vol_lookback: read_u32(block.next(), "vol")?,
        z_enter: read_f64(block.next(), "z-enter")?,
        z_exit: read_f64(block.next(), "z-exit")?,
        target_vol: read_f64(block.next(), "target-vol")?,
        max_weight: read_f64(block.next(), "max-weight")?,
        gross_cap: read_f64(block.next(), "gross-cap")?,
    })
}

/// Write one `key <hex>` line.
///
/// Kept as a helper because nine lines spell the same `to_bits` and
/// sixteen-digit format; a copy at each call site is what would drift.
fn write_hex(out: &mut String, key: &str, value: f64) {
    let _ = writeln!(out, "{key} {:016x}", value.to_bits());
}

/// The value on the `key value` line, when the line carries exactly that key.
fn after_key<'a>(line: Option<&'a str>, key: &str) -> Option<&'a str> {
    line?.strip_prefix(key)?.strip_prefix(' ')
}

fn read_u32(line: Option<&str>, key: &str) -> Option<u32> {
    after_key(line, key)?.parse().ok()
}

fn read_f64(line: Option<&str>, key: &str) -> Option<f64> {
    let hex = after_key(line, key)?;
    if hex.len() != 16 {
        return None;
    }
    u64::from_str_radix(hex, 16).ok().map(f64::from_bits)
}

#[cfg(test)]
// Assertions report failure by panicking, which the workspace lint set bans in
// library code.
#[allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
mod tests {
    use super::{decode_coefficients, is_frozen_next_close};

    /// A packet-shaped text with a hand-written coefficient block, so a value
    /// test does not depend on the encoder.
    fn packet_with(coefficients: &str) -> String {
        format!(
            "version 1\nfill next-close\nfrozen true\nstart-nav 0\nend-nav 0\npeak-nav 0\n\
             sessions 0\nclosed-floor 0\nbreaker 0\nturnover 0\n{coefficients}end\n"
        )
    }

    #[test]
    fn a_negative_coefficient_keeps_its_sign() {
        let text = packet_with(
            "slow 126\nfast 21\nvol 21\nz-enter bfe0000000000000\nz-exit 0000000000000000\n\
             target-vol 3fb47ae147ae147b\nmax-weight 3fc999999999999a\ngross-cap 3fd999999999999a\n",
        );
        let decoded = decode_coefficients(&text).expect("the block is intact");
        assert_eq!(decoded.z_enter.to_bits(), (-0.5_f64).to_bits());
        assert!(decoded.z_enter < 0.0, "the sign bit has to survive");
    }

    #[test]
    fn the_frozen_next_close_header_is_recognised() {
        let complete = packet_with(
            "slow 126\nfast 21\nvol 21\nz-enter 3fe0000000000000\nz-exit 0000000000000000\n\
             target-vol 3fb47ae147ae147b\nmax-weight 3fc999999999999a\ngross-cap 3fd999999999999a\n",
        );
        assert!(is_frozen_next_close(&complete));
        assert!(
            is_frozen_next_close("version 1\nfill next-close\nfrozen true\n"),
            "the header alone answers the check"
        );
        assert!(!is_frozen_next_close(
            "version 2\nfill next-close\nfrozen true\n"
        ));
        assert!(!is_frozen_next_close(
            "version 1\nfill next-open\nfrozen true\n"
        ));
        assert!(!is_frozen_next_close(
            "version 1\nfill next-close\nfrozen false\n"
        ));
        assert!(!is_frozen_next_close(""));
        assert!(!is_frozen_next_close("version 1\nfill next-close\n"));
    }

    #[test]
    fn a_truncated_packet_has_no_coefficients() {
        assert!(decode_coefficients("").is_none());
        assert!(decode_coefficients("version 1\nslow 126\n").is_none());
    }

    #[test]
    fn a_packet_that_does_not_end_is_not_decoded() {
        let complete = packet_with(
            "slow 126\nfast 21\nvol 21\nz-enter 3fe0000000000000\nz-exit 0000000000000000\n\
             target-vol 3fb47ae147ae147b\nmax-weight 3fc999999999999a\ngross-cap 3fd999999999999a\n",
        );
        let truncated = complete.strip_suffix("end\n").expect("the fixture ends");
        assert!(
            decode_coefficients(truncated).is_none(),
            "a text with no end line is not a packet"
        );
        let trailing = format!("{complete}after\n");
        assert!(
            decode_coefficients(&trailing).is_none(),
            "a line after end is not a packet"
        );
    }
}
