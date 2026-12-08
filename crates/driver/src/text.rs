//! Versions 1 and 2 of `state.snap`.
//!
//! Records are lines, in one order. A key out of order, a duplicate, a missing
//! key, or a byte after `end` is corrupt. The coefficient box is not checked
//! here: the numbers are copied through, and [`machine::Machine::restore`]
//! runs them through [`signal::admit`].
//!
//! Version 2 adds the live intent and its fill baselines between the machine
//! section and the trailer. A version-1 file has no intent, which is not
//! corrupt.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use machine::MachineState;
use signal::{Regime, SignalParams};
use trading_core::{
    Breaker, CivilDate, Instrument, Intent, OrderTag, Reason, RebalanceMemory, Session, Side,
    TURNOVER_WINDOW, TargetWeights,
};

use crate::{Approval, Corrupt, FillBaseline, LiveIntent, SnapshotError, Unsent, UnsentOrder};

/// Version 1 is a 252-slot ring. A different window is a different version.
const _: () = assert!(TURNOVER_WINDOW == 252);

pub struct Decoded {
    pub state: MachineState,
    pub unsent: Unsent,
    pub live: Option<LiveIntent>,
}

struct Cursor<'a> {
    lines: Vec<&'a str>,
    at: usize,
}

impl<'a> Cursor<'a> {
    fn next(&mut self) -> Result<&'a str, SnapshotError> {
        let line = self
            .lines
            .get(self.at)
            .copied()
            .ok_or(SnapshotError::Corrupt(Corrupt::Truncated))?;
        self.at += 1;
        Ok(line)
    }

    const fn remaining(&self) -> usize {
        self.lines.len().saturating_sub(self.at)
    }

    fn peek(&self) -> Option<&'a str> {
        self.lines.get(self.at).copied()
    }

    fn finish(self) -> Result<(), SnapshotError> {
        if self.at == self.lines.len() {
            Ok(())
        } else {
            Err(SnapshotError::Corrupt(Corrupt::Trailing))
        }
    }
}

pub fn encode(
    state: &MachineState,
    unsent: &Unsent,
    live: Option<&LiveIntent>,
) -> Result<String, SnapshotError> {
    if !symbols_are_tokens(state, unsent, live) {
        return Err(SnapshotError::Symbol);
    }
    unsent_ok(state.index, unsent)?;
    live_ok(state.index, live)?;
    let mut out = String::new();
    write_admitted(&mut out, &state.params);
    write_gate(&mut out, state);
    write_intent(&mut out, live);
    write_trailer(&mut out, unsent);
    Ok(out)
}

pub fn decode(text: &str) -> Result<Decoded, SnapshotError> {
    let mut cursor = Cursor {
        lines: split_lines(text)?,
        at: 0,
    };
    let version = parse_version(&mut cursor)?;
    let params = parse_admitted(&mut cursor)?;
    let index = parse_index(&mut cursor)?;
    let peak_nav = parse_f64(one(&mut cursor, &["peak"])?)?;
    let breaker = parse_breaker(&mut cursor)?;
    let previous_session = parse_session(&mut cursor)?;
    let previous_target = parse_target(&mut cursor)?;
    let regimes = parse_regimes(&mut cursor)?;
    let turnover_next = parse_turnover_next(&mut cursor)?;
    let turnover = parse_turnover(&mut cursor)?;
    // A version-1 file was written before the intent was in the file, so it
    // has none to read. That is a complete file, not a truncated one.
    let live = if version == 2 {
        parse_intent(&mut cursor)?
    } else {
        None
    };
    let unsent = parse_trailer(&mut cursor)?;
    parse_end(&mut cursor)?;
    cursor.finish()?;
    unsent_ok(index, &unsent)?;
    live_ok(index, live.as_ref())?;
    Ok(Decoded {
        state: MachineState {
            params,
            index,
            memory: RebalanceMemory {
                peak_nav,
                breaker,
                previous_target,
                previous_session,
                turnover_next,
                turnover,
            },
            regimes,
        },
        unsent,
        live,
    })
}

fn write_admitted(out: &mut String, params: &SignalParams) {
    emit(out, format_args!("version 2"));
    emit(out, format_args!("admitted slow {}", params.slow_lookback));
    emit(out, format_args!("admitted fast {}", params.fast_lookback));
    emit(out, format_args!("admitted vol {}", params.vol_lookback));
    emit_hex(out, "admitted z-enter", params.z_enter);
    emit_hex(out, "admitted z-exit", params.z_exit);
    emit_hex(out, "admitted target-vol", params.target_vol);
    emit_hex(out, "admitted max-weight", params.max_weight);
    emit_hex(out, "admitted gross-cap", params.gross_cap);
}

fn write_gate(out: &mut String, state: &MachineState) {
    match state.index {
        None => emit(out, format_args!("index none")),
        Some(index) => emit(out, format_args!("index {index}")),
    }
    emit_hex(out, "peak", state.memory.peak_nav);
    write_breaker(out, state.memory.breaker);
    match state.memory.previous_session {
        None => emit(out, format_args!("session none")),
        Some(session) => {
            let CivilDate { year, month, day } = session.date;
            emit(
                out,
                format_args!("session {} {year} {month} {day}", session.index),
            );
        }
    }
    write_target(out, state.memory.previous_target.as_ref());
    emit(out, format_args!("regimes {}", state.regimes.len()));
    for (instrument, regime) in &state.regimes {
        let word = match regime {
            Regime::Flat => "flat",
            Regime::Long => "long",
        };
        let symbol = instrument.as_str();
        emit(out, format_args!("regime {symbol} {word}"));
    }
    emit(
        out,
        format_args!("turnover-next {}", state.memory.turnover_next),
    );
    for slot in state.memory.turnover {
        emit_hex(out, "turnover", slot);
    }
}

fn write_breaker(out: &mut String, breaker: Breaker) {
    match breaker {
        Breaker::Armed => emit(out, format_args!("breaker armed")),
        Breaker::ExitPending => emit(out, format_args!("breaker exit-pending")),
        Breaker::ReentryPending => emit(out, format_args!("breaker reentry-pending")),
        Breaker::Cooldown { left } => emit(out, format_args!("breaker cooldown {left}")),
    }
}

fn write_target(out: &mut String, target: Option<&TargetWeights>) {
    match target {
        None => emit(out, format_args!("target none")),
        Some(target) => write_weights(out, "target", target),
    }
}

fn write_weights(out: &mut String, header: &str, weights: &TargetWeights) {
    let rows: Vec<_> = weights.iter().collect();
    emit(out, format_args!("{header} {}", rows.len()));
    for (instrument, weight) in rows {
        let symbol = instrument.as_str();
        let bits = weight.to_bits();
        emit(out, format_args!("weight {symbol} {bits:016x}"));
    }
}

fn write_intent(out: &mut String, live: Option<&LiveIntent>) {
    let Some(live) = live else {
        emit(out, format_args!("intent none"));
        return;
    };
    write_weights(out, "intent", live.intent.weights());
    for tag in live.intent.tags() {
        emit(out, format_args!("intent-tag {}", tag.get()));
    }
    for (tag, baseline) in &live.baselines {
        let bits = baseline.price.to_bits();
        emit(
            out,
            format_args!("baseline {} {} {bits:016x}", tag.get(), baseline.shares),
        );
    }
}

fn write_trailer(out: &mut String, unsent: &Unsent) {
    emit(out, format_args!("reason {}", reason_word(unsent.reason)));
    emit(out, format_args!("orders {}", unsent.orders.len()));
    for order in &unsent.orders {
        let side = match order.side {
            Side::Buy => "buy",
            Side::Sell => "sell",
        };
        let symbol = order.instrument.as_str();
        let bits = order.quantity.to_bits();
        emit(out, format_args!("order {side} {symbol} {bits:016x}"));
    }
    emit(
        out,
        format_args!("approval {}", approval_word(unsent.approval)),
    );
    emit(out, format_args!("end"));
}

const fn reason_word(reason: Option<Reason>) -> &'static str {
    match reason {
        None => "none",
        Some(Reason::Initial) => "initial",
        Some(Reason::Calendar) => "calendar",
        Some(Reason::SignalChange) => "signal-change",
        Some(Reason::Drift) => "drift",
        Some(Reason::Breaker) => "breaker",
        Some(Reason::PostCooldown) => "post-cooldown",
        Some(Reason::NoTrigger) => "no-trigger",
        Some(Reason::Cooldown) => "cooldown",
        Some(Reason::TurnoverBudget) => "turnover-budget",
    }
}

const fn approval_word(approval: Approval) -> &'static str {
    match approval {
        Approval::None => "none",
        Approval::Pending => "pending",
        Approval::Approved => "approved",
        Approval::Rejected => "rejected",
    }
}

fn parse_version(cursor: &mut Cursor<'_>) -> Result<u8, SnapshotError> {
    let value = one(cursor, &["version"])?;
    match value {
        "1" => Ok(1),
        "2" => Ok(2),
        _ => Err(SnapshotError::Corrupt(Corrupt::Version)),
    }
}

fn parse_admitted(cursor: &mut Cursor<'_>) -> Result<SignalParams, SnapshotError> {
    Ok(SignalParams {
        slow_lookback: parse_u32(one(cursor, &["admitted", "slow"])?)?,
        fast_lookback: parse_u32(one(cursor, &["admitted", "fast"])?)?,
        vol_lookback: parse_u32(one(cursor, &["admitted", "vol"])?)?,
        z_enter: parse_f64(one(cursor, &["admitted", "z-enter"])?)?,
        z_exit: parse_f64(one(cursor, &["admitted", "z-exit"])?)?,
        target_vol: parse_f64(one(cursor, &["admitted", "target-vol"])?)?,
        max_weight: parse_f64(one(cursor, &["admitted", "max-weight"])?)?,
        gross_cap: parse_f64(one(cursor, &["admitted", "gross-cap"])?)?,
    })
}

fn parse_index(cursor: &mut Cursor<'_>) -> Result<Option<u32>, SnapshotError> {
    match one(cursor, &["index"])? {
        "none" => Ok(None),
        raw => Ok(Some(parse_u32(raw)?)),
    }
}

fn parse_breaker(cursor: &mut Cursor<'_>) -> Result<Breaker, SnapshotError> {
    let line = cursor.next()?;
    let parts = tokens(line)?;
    match parts.as_slice() {
        ["breaker", "armed"] => Ok(Breaker::Armed),
        ["breaker", "exit-pending"] => Ok(Breaker::ExitPending),
        ["breaker", "reentry-pending"] => Ok(Breaker::ReentryPending),
        ["breaker", "cooldown", raw] => Ok(Breaker::Cooldown {
            left: parse_u32(raw)?,
        }),
        _ => Err(SnapshotError::Corrupt(Corrupt::Record)),
    }
}

fn parse_session(cursor: &mut Cursor<'_>) -> Result<Option<Session>, SnapshotError> {
    let line = cursor.next()?;
    let parts = tokens(line)?;
    match parts.as_slice() {
        ["session", "none"] => Ok(None),
        ["session", index, year, month, day] => Ok(Some(Session {
            index: parse_u32(index)?,
            date: CivilDate {
                year: parse_i32(year)?,
                month: parse_u8(month)?,
                day: parse_u8(day)?,
            },
        })),
        _ => Err(SnapshotError::Corrupt(Corrupt::Record)),
    }
}

fn parse_target(cursor: &mut Cursor<'_>) -> Result<Option<TargetWeights>, SnapshotError> {
    let line = cursor.next()?;
    let parts = tokens(line)?;
    match parts.as_slice() {
        ["target", "none"] => Ok(None),
        ["target", raw] => read_weights(cursor, raw).map(Some),
        _ => Err(SnapshotError::Corrupt(Corrupt::Record)),
    }
}

fn read_weights(cursor: &mut Cursor<'_>, raw: &str) -> Result<TargetWeights, SnapshotError> {
    let count = count_of(cursor, raw)?;
    let mut symbols = Vec::with_capacity(count);
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let row = expect(cursor, &["weight"], 2)?;
        symbols.push(row[0]);
        entries.push((Instrument::new(row[0]), parse_f64(row[1])?));
    }
    if !strictly_increasing(&symbols) {
        return Err(SnapshotError::Corrupt(Corrupt::Record));
    }
    TargetWeights::new(entries).map_err(|_| SnapshotError::Corrupt(Corrupt::Weight))
}

fn parse_regimes(cursor: &mut Cursor<'_>) -> Result<BTreeMap<Instrument, Regime>, SnapshotError> {
    let raw = one(cursor, &["regimes"])?;
    let count = count_of(cursor, raw)?;
    let mut symbols = Vec::with_capacity(count);
    let mut rows = Vec::with_capacity(count);
    for _ in 0..count {
        let row = expect(cursor, &["regime"], 2)?;
        let regime = match row[1] {
            "flat" => Regime::Flat,
            "long" => Regime::Long,
            _ => return Err(SnapshotError::Corrupt(Corrupt::Record)),
        };
        symbols.push(row[0]);
        rows.push((Instrument::new(row[0]), regime));
    }
    if !strictly_increasing(&symbols) {
        return Err(SnapshotError::Corrupt(Corrupt::Record));
    }
    Ok(rows.into_iter().collect())
}

fn parse_turnover_next(cursor: &mut Cursor<'_>) -> Result<usize, SnapshotError> {
    let value = parse_u32(one(cursor, &["turnover-next"])?)?;
    usize::try_from(value).map_err(|_| SnapshotError::Corrupt(Corrupt::Integer))
}

fn parse_turnover(cursor: &mut Cursor<'_>) -> Result<[f64; TURNOVER_WINDOW], SnapshotError> {
    let mut turnover = [0.0; TURNOVER_WINDOW];
    for slot in &mut turnover {
        *slot = parse_f64(one(cursor, &["turnover"])?)?;
    }
    Ok(turnover)
}

fn parse_intent(cursor: &mut Cursor<'_>) -> Result<Option<LiveIntent>, SnapshotError> {
    let line = cursor.next()?;
    let parts = tokens(line)?;
    match parts.as_slice() {
        ["intent", "none"] => Ok(None),
        ["intent", raw] => {
            let weights = read_weights(cursor, raw)?;
            let tags = parse_intent_tags(cursor)?;
            let baselines = parse_baselines(cursor, &tags)?;
            let mut intent = Intent::begin(weights);
            intent.record_submitted(tags);
            Ok(Some(LiveIntent { intent, baselines }))
        }
        _ => Err(SnapshotError::Corrupt(Corrupt::Record)),
    }
}

/// `intent-tag` lines until a line that is not one. A duplicate tag is corrupt;
/// a tag with no integer id is a malformed record.
fn parse_intent_tags(cursor: &mut Cursor<'_>) -> Result<Vec<OrderTag>, SnapshotError> {
    let mut tags = Vec::new();
    let mut seen = BTreeSet::new();
    while cursor
        .peek()
        .is_some_and(|line| line.starts_with("intent-tag "))
    {
        let raw = one(cursor, &["intent-tag"])?;
        let tag = OrderTag::new(parse_u64(raw)?);
        if !seen.insert(tag) {
            return Err(SnapshotError::Corrupt(Corrupt::Record));
        }
        tags.push(tag);
    }
    Ok(tags)
}

/// `baseline` lines in tag order. Each names a tag the intent holds, and a
/// tag's shares never go backwards: a lower cumulative count is not a file any
/// writer of this version produced.
fn parse_baselines(
    cursor: &mut Cursor<'_>,
    tags: &[OrderTag],
) -> Result<BTreeMap<OrderTag, FillBaseline>, SnapshotError> {
    let mut baselines = BTreeMap::new();
    let mut last: Option<(OrderTag, u64)> = None;
    while cursor
        .peek()
        .is_some_and(|line| line.starts_with("baseline "))
    {
        let row = expect(cursor, &["baseline"], 3)?;
        let tag = OrderTag::new(parse_u64(row[0])?);
        let shares = parse_u64(row[1])?;
        let price = parse_f64(row[2])?;
        if !tags.contains(&tag) {
            return Err(SnapshotError::Corrupt(Corrupt::Record));
        }
        if !baseline_ok(shares, price) {
            return Err(SnapshotError::Corrupt(Corrupt::Float));
        }
        if let Some((previous, before)) = last {
            if tag < previous {
                return Err(SnapshotError::Corrupt(Corrupt::Record));
            }
            if tag == previous {
                return Err(if shares < before {
                    SnapshotError::Corrupt(Corrupt::Baseline)
                } else {
                    SnapshotError::Corrupt(Corrupt::Record)
                });
            }
        }
        last = Some((tag, shares));
        baselines.insert(tag, FillBaseline { shares, price });
    }
    Ok(baselines)
}

/// A price is finite and nonnegative. Zero is allowed, because a tag baselined
/// at zero shares carries a zero price.
const fn price_ok(price: f64) -> bool {
    price.is_finite() && price >= 0.0
}

/// Whether a baseline could be one this writer reached.
///
/// A baseline with shares carries the price they filled at, so a zero price
/// beside a positive share count is not a state this writer produces: the
/// usability rule rejects a zero average before it can become a baseline. Such a
/// file came from an older writer that accepted it, and loading it would book the
/// whole cumulative notional on the next reading instead of the increment, so the
/// load refuses it rather than trusting a value nothing can price.
fn baseline_ok(shares: u64, price: f64) -> bool {
    price_ok(price) && (shares == 0 || price > 0.0)
}

fn parse_trailer(cursor: &mut Cursor<'_>) -> Result<Unsent, SnapshotError> {
    let reason = parse_reason(cursor)?;
    let orders = parse_orders(cursor)?;
    let approval = parse_approval(cursor)?;
    Ok(Unsent {
        reason,
        orders,
        approval,
    })
}

fn parse_reason(cursor: &mut Cursor<'_>) -> Result<Option<Reason>, SnapshotError> {
    match one(cursor, &["reason"])? {
        "none" => Ok(None),
        "initial" => Ok(Some(Reason::Initial)),
        "calendar" => Ok(Some(Reason::Calendar)),
        "signal-change" => Ok(Some(Reason::SignalChange)),
        "drift" => Ok(Some(Reason::Drift)),
        "breaker" => Ok(Some(Reason::Breaker)),
        "post-cooldown" => Ok(Some(Reason::PostCooldown)),
        "no-trigger" => Ok(Some(Reason::NoTrigger)),
        "cooldown" => Ok(Some(Reason::Cooldown)),
        "turnover-budget" => Ok(Some(Reason::TurnoverBudget)),
        _ => Err(SnapshotError::Corrupt(Corrupt::Record)),
    }
}

fn parse_orders(cursor: &mut Cursor<'_>) -> Result<Vec<UnsentOrder>, SnapshotError> {
    let raw = one(cursor, &["orders"])?;
    let count = count_of(cursor, raw)?;
    let mut orders = Vec::with_capacity(count);
    for _ in 0..count {
        let row = expect(cursor, &["order"], 3)?;
        let side = match row[0] {
            "buy" => Side::Buy,
            "sell" => Side::Sell,
            _ => return Err(SnapshotError::Corrupt(Corrupt::Record)),
        };
        orders.push(UnsentOrder {
            side,
            instrument: Instrument::new(row[1]),
            quantity: parse_f64(row[2])?,
        });
    }
    Ok(orders)
}

fn parse_approval(cursor: &mut Cursor<'_>) -> Result<Approval, SnapshotError> {
    match one(cursor, &["approval"])? {
        "none" => Ok(Approval::None),
        "pending" => Ok(Approval::Pending),
        "approved" => Ok(Approval::Approved),
        "rejected" => Ok(Approval::Rejected),
        _ => Err(SnapshotError::Corrupt(Corrupt::Record)),
    }
}

fn parse_end(cursor: &mut Cursor<'_>) -> Result<(), SnapshotError> {
    let line = cursor.next()?;
    if tokens(line)?.as_slice() == ["end"] {
        Ok(())
    } else {
        Err(SnapshotError::Corrupt(Corrupt::Record))
    }
}

/// `none` is the only approval of an empty batch, and a batch exists only after a session.
fn unsent_ok(index: Option<u32>, unsent: &Unsent) -> Result<(), SnapshotError> {
    if !unsent.orders.is_empty() && index.is_none() {
        return Err(SnapshotError::Corrupt(Corrupt::Orders));
    }
    if unsent.approval == Approval::None && !unsent.orders.is_empty() {
        return Err(SnapshotError::Corrupt(Corrupt::Approval));
    }
    if index.is_none() && (unsent.reason.is_some() || unsent.approval != Approval::None) {
        return Err(SnapshotError::Corrupt(Corrupt::Trailer));
    }
    if unsent
        .orders
        .iter()
        .any(|order| !(order.quantity.is_finite() && order.quantity > 0.0))
    {
        return Err(SnapshotError::Corrupt(Corrupt::Quantity));
    }
    Ok(())
}

fn symbols_are_tokens(state: &MachineState, unsent: &Unsent, live: Option<&LiveIntent>) -> bool {
    let weights = state
        .memory
        .previous_target
        .iter()
        .flat_map(|target| target.iter().map(|(instrument, _)| instrument.as_str()));
    let live_weights = live.iter().flat_map(|live| {
        live.intent
            .weights()
            .iter()
            .map(|(instrument, _)| instrument.as_str())
    });
    let regimes = state.regimes.keys().map(Instrument::as_str);
    let orders = unsent.orders.iter().map(|order| order.instrument.as_str());
    weights
        .chain(live_weights)
        .chain(regimes)
        .chain(orders)
        .all(single_token)
}

/// What a live intent may hold, on either side of the file.
///
/// A baseline names a tag the intent holds, no tag appears twice, a baseline is
/// one this writer could have reached (see [`baseline_ok`]), and a tag exists
/// only after a session placed one.
fn live_ok(index: Option<u32>, live: Option<&LiveIntent>) -> Result<(), SnapshotError> {
    let Some(live) = live else {
        return Ok(());
    };
    let tags = live.intent.tags();
    let held: BTreeSet<OrderTag> = tags.iter().copied().collect();
    if held.len() != tags.len() {
        return Err(SnapshotError::Corrupt(Corrupt::Record));
    }
    if live.baselines.keys().any(|tag| !held.contains(tag)) {
        return Err(SnapshotError::Corrupt(Corrupt::Record));
    }
    if live
        .baselines
        .values()
        .any(|baseline| !baseline_ok(baseline.shares, baseline.price))
    {
        return Err(SnapshotError::Corrupt(Corrupt::Float));
    }
    if index.is_none() && !tags.is_empty() {
        return Err(SnapshotError::Corrupt(Corrupt::Tag));
    }
    Ok(())
}

fn single_token(symbol: &str) -> bool {
    !symbol.is_empty() && !symbol.chars().any(char::is_whitespace)
}

fn split_lines(text: &str) -> Result<Vec<&str>, SnapshotError> {
    if text.is_empty() {
        return Err(SnapshotError::Corrupt(Corrupt::Truncated));
    }
    if text.as_bytes().contains(&b'\r') {
        return Err(SnapshotError::Corrupt(Corrupt::Record));
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    // A second trailing newline is a blank line after `end`.
    if body.is_empty() || body.ends_with('\n') {
        return Err(SnapshotError::Corrupt(Corrupt::Trailing));
    }
    Ok(body.split('\n').collect())
}

fn one<'a>(cursor: &mut Cursor<'a>, key: &[&str]) -> Result<&'a str, SnapshotError> {
    let values = expect(cursor, key, 1)?;
    Ok(values[0])
}

fn expect<'a>(
    cursor: &mut Cursor<'a>,
    key: &[&str],
    values: usize,
) -> Result<Vec<&'a str>, SnapshotError> {
    let parts = tokens(cursor.next()?)?;
    if parts.len() != key.len().saturating_add(values) || parts[..key.len()] != key[..] {
        return Err(SnapshotError::Corrupt(Corrupt::Record));
    }
    Ok(parts[key.len()..].to_vec())
}

fn count_of(cursor: &Cursor<'_>, raw: &str) -> Result<usize, SnapshotError> {
    let count = parse_u32(raw)?;
    let count = usize::try_from(count).map_err(|_| SnapshotError::Corrupt(Corrupt::Integer))?;
    if count > cursor.remaining() {
        return Err(SnapshotError::Corrupt(Corrupt::Truncated));
    }
    Ok(count)
}

fn tokens(line: &str) -> Result<Vec<&str>, SnapshotError> {
    if line.is_empty()
        || line.starts_with(' ')
        || line.ends_with(' ')
        || line.contains("  ")
        || line
            .split(' ')
            .any(|part| part.chars().any(char::is_whitespace))
    {
        return Err(SnapshotError::Corrupt(Corrupt::Record));
    }
    Ok(line.split(' ').collect())
}

fn strictly_increasing(symbols: &[&str]) -> bool {
    symbols.windows(2).all(|pair| pair[0] < pair[1])
}

fn parse_f64(token: &str) -> Result<f64, SnapshotError> {
    if token.len() != 16 || !token.bytes().all(is_lower_hex) {
        return Err(SnapshotError::Corrupt(Corrupt::Float));
    }
    let Ok(bits) = u64::from_str_radix(token, 16) else {
        return Err(SnapshotError::Corrupt(Corrupt::Float));
    };
    Ok(f64::from_bits(bits))
}

fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

fn parse_u64(token: &str) -> Result<u64, SnapshotError> {
    if !canonical_digits(token) {
        return Err(SnapshotError::Corrupt(Corrupt::Integer));
    }
    token
        .parse()
        .map_err(|_| SnapshotError::Corrupt(Corrupt::Integer))
}

fn parse_u32(token: &str) -> Result<u32, SnapshotError> {
    u32::try_from(parse_u64(token)?).map_err(|_| SnapshotError::Corrupt(Corrupt::Integer))
}

fn parse_u8(token: &str) -> Result<u8, SnapshotError> {
    let value = parse_u32(token)?;
    u8::try_from(value).map_err(|_| SnapshotError::Corrupt(Corrupt::Integer))
}

fn parse_i32(token: &str) -> Result<i32, SnapshotError> {
    let (negative, digits) = token
        .strip_prefix('-')
        .map_or((false, token), |rest| (true, rest));
    if !canonical_digits(digits) {
        return Err(SnapshotError::Corrupt(Corrupt::Integer));
    }
    let Ok(magnitude) = digits.parse::<i64>() else {
        return Err(SnapshotError::Corrupt(Corrupt::Integer));
    };
    if negative && magnitude == 0 {
        return Err(SnapshotError::Corrupt(Corrupt::Integer));
    }
    let signed = if negative { -magnitude } else { magnitude };
    i32::try_from(signed).map_err(|_| SnapshotError::Corrupt(Corrupt::Integer))
}

fn canonical_digits(digits: &str) -> bool {
    let Some(first) = digits.as_bytes().first() else {
        return false;
    };
    first.is_ascii_digit()
        && (digits.len() == 1 || *first != b'0')
        && digits.bytes().all(|byte| byte.is_ascii_digit())
}

/// `String`'s formatter does not fail.
fn emit(out: &mut String, args: std::fmt::Arguments<'_>) {
    out.write_fmt(args).unwrap_or(());
    out.push('\n');
}

fn emit_hex(out: &mut String, prefix: &str, value: f64) {
    let bits = value.to_bits();
    emit(out, format_args!("{prefix} {bits:016x}"));
}
