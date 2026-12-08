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
//! `session` repeats once per replayed session, in index order. `closed-floor`
//! counts the sessions whose report capital was closed, and `breaker` counts
//! the sessions whose decision reason was `Breaker`. `turnover` is the ring
//! summed at the end, which is the figure the budget reads.
//!
//! The reason words are the state file's: this encoder spells them the way
//! `crates/driver` writes them, so one vocabulary covers both files.

use std::fmt::Write;

use machine::Capital;
use trading_core::Reason;

use crate::Replay;

/// Line number of `slow`, the first coefficient, in an encoded packet.
const COEFFICIENTS_AT: usize = 10;

/// The eight coefficients as a packet stores them.
///
/// This is plain data rather than `signal`'s coefficient type, which is not on
/// this crate's dependency path. A caller that wants a machine built from these
/// values gives them to `machine`, which runs its own admission.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Coefficients {
    /// Bars in the slow momentum sum.
    pub slow: u32,
    /// Bars in the confirming momentum sum.
    pub fast: u32,
    /// Bars in the realized-volatility estimate.
    pub vol: u32,
    /// Slow t-stat required to enter from flat.
    pub z_enter: f64,
    /// Slow t-stat below which a long is closed.
    pub z_exit: f64,
    /// Annualized volatility the long is sized toward.
    pub target_vol: f64,
    /// Largest weight one name may hold.
    pub max_weight: f64,
    /// Largest gross weight the book may hold.
    pub gross_cap: f64,
}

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
    emit(&mut out, format_args!("version 1"));
    emit(&mut out, format_args!("fill next-close"));
    emit(&mut out, format_args!("frozen true"));
    emit_hex(&mut out, "start-nav", replay.start_nav);
    emit_hex(&mut out, "end-nav", replay.book.nav);
    emit_hex(&mut out, "peak-nav", replay.state.memory.peak_nav);
    emit(
        &mut out,
        format_args!("sessions {}", count(replay.sessions.len())),
    );
    emit(
        &mut out,
        format_args!(
            "closed-floor {}",
            count(
                replay
                    .sessions
                    .iter()
                    .filter(|session| matches!(session.report.capital, Capital::Closed { .. }))
                    .count()
            )
        ),
    );
    emit(
        &mut out,
        format_args!(
            "breaker {}",
            count(
                replay
                    .sessions
                    .iter()
                    .filter(|session| session.report.decision.reason == Reason::Breaker)
                    .count()
            )
        ),
    );
    emit_hex(
        &mut out,
        "turnover",
        replay.state.memory.turnover.iter().sum(),
    );
    let params = replay.state.params;
    emit(&mut out, format_args!("slow {}", params.slow_lookback));
    emit(&mut out, format_args!("fast {}", params.fast_lookback));
    emit(&mut out, format_args!("vol {}", params.vol_lookback));
    emit_hex(&mut out, "z-enter", params.z_enter);
    emit_hex(&mut out, "z-exit", params.z_exit);
    emit_hex(&mut out, "target-vol", params.target_vol);
    emit_hex(&mut out, "max-weight", params.max_weight);
    emit_hex(&mut out, "gross-cap", params.gross_cap);
    for session in &replay.sessions {
        let date = session.session.date;
        // `orders` is the report's approved list, which is what the replay
        // submits and fills. The decision carries no order count of its own.
        emit(
            &mut out,
            format_args!(
                "session {} {} {} {} {:016x} {} {}",
                session.session.index,
                date.year,
                date.month,
                date.day,
                session.nav.to_bits(),
                reason_word(session.report.decision.reason),
                count(session.report.orders.len()),
            ),
        );
    }
    emit(&mut out, format_args!("end"));
    out
}

/// The eight coefficients a packet records.
///
/// `None` when the coefficient block is not where the fixed layout puts it, a
/// key is missing or out of order there, or a value is not that coefficient's
/// number. This reads only the coefficient block: a packet-wide parser is not
/// part of this record's contract.
#[must_use]
pub fn decode_coefficients(text: &str) -> Option<Coefficients> {
    let lines: Vec<&str> = text.lines().collect();
    let block = lines.get(COEFFICIENTS_AT..COEFFICIENTS_AT + 8)?;
    let mut block = block.iter().copied();
    Some(Coefficients {
        slow: read_u32(block.next(), "slow")?,
        fast: read_u32(block.next(), "fast")?,
        vol: read_u32(block.next(), "vol")?,
        z_enter: read_f64(block.next(), "z-enter")?,
        z_exit: read_f64(block.next(), "z-exit")?,
        target_vol: read_f64(block.next(), "target-vol")?,
        max_weight: read_f64(block.next(), "max-weight")?,
        gross_cap: read_f64(block.next(), "gross-cap")?,
    })
}

/// The state file's spelling of a reason, so both files read alike.
const fn reason_word(reason: Reason) -> &'static str {
    match reason {
        Reason::Initial => "initial",
        Reason::Calendar => "calendar",
        Reason::SignalChange => "signal-change",
        Reason::Drift => "drift",
        Reason::Breaker => "breaker",
        Reason::PostCooldown => "post-cooldown",
        Reason::NoTrigger => "no-trigger",
        Reason::Cooldown => "cooldown",
        Reason::TurnoverBudget => "turnover-budget",
    }
}

/// A length as a packet integer. A replay cannot hold more sessions than the
/// index field, so the clamp is unreachable and keeps the encoder total.
fn count(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn emit(out: &mut String, args: std::fmt::Arguments<'_>) {
    out.write_fmt(args).unwrap_or(());
    out.push('\n');
}

fn emit_hex(out: &mut String, key: &str, value: f64) {
    emit(out, format_args!("{key} {:016x}", value.to_bits()));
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
    use trading_core::Reason;

    use super::{decode_coefficients, reason_word};

    #[test]
    fn the_reason_words_are_the_state_files() {
        assert_eq!(reason_word(Reason::Initial), "initial");
        assert_eq!(reason_word(Reason::Calendar), "calendar");
        assert_eq!(reason_word(Reason::SignalChange), "signal-change");
        assert_eq!(reason_word(Reason::Drift), "drift");
        assert_eq!(reason_word(Reason::Breaker), "breaker");
        assert_eq!(reason_word(Reason::PostCooldown), "post-cooldown");
        assert_eq!(reason_word(Reason::NoTrigger), "no-trigger");
        assert_eq!(reason_word(Reason::Cooldown), "cooldown");
        assert_eq!(reason_word(Reason::TurnoverBudget), "turnover-budget");
    }

    #[test]
    fn a_truncated_packet_has_no_coefficients() {
        assert!(decode_coefficients("").is_none());
        let short = "version 1\nslow 126\n";
        assert!(decode_coefficients(short).is_none());
    }
}
