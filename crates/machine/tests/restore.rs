// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::error::Error;

use machine::{Machine, RestoreError, StepError, StepRequest, Tape};
use signal::{ParamError, Regime};
use trading_core::{ContractSpec, Instrument, MemoryError, PlanError, Side, Specs, WeightError};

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

fn book(
    nav: f64,
    cash: f64,
    positions: &[(&str, f64)],
    prices: &[(&str, f64)],
) -> trading_core::AccountSnapshot {
    trading_core::AccountSnapshot::new(
        nav,
        cash,
        positions
            .iter()
            .map(|(symbol, quantity)| (name(symbol), *quantity)),
        prices.iter().map(|(symbol, price)| (name(symbol), *price)),
    )
    .expect("snapshot validates")
}

const fn session(index: u32) -> trading_core::Session {
    trading_core::Session {
        index,
        date: trading_core::CivilDate {
            year: 2026,
            month: 3,
            day: 2,
        },
    }
}

/// A long enough rising series that the signal wants the name, so the plan has
/// an order to size.
fn uptrend() -> Vec<f64> {
    (0..400)
        .map(|t| {
            let x = f64::from(u32::try_from(t).unwrap_or(u32::MAX));
            100.0 * 0.02f64.mul_add((x * 0.37).sin(), 0.002 * x).exp()
        })
        .collect()
}

fn stepped() -> Machine {
    let mut machine = Machine::conservative(equity(&["AAA"]), [name("AAA")]);
    let account = book(1_000_000.0, 1_000_000.0, &[], &[("AAA", 100.0)]);
    let instrument = name("AAA");
    machine
        .step(&StepRequest {
            session: session(0),
            next_session: None,
            account: &account,
            tapes: &[Tape {
                instrument: &instrument,
                closes: &[100.0],
            }],
            pending: &[],
        })
        .expect("a first session applies");
    machine
}

/// Peak, admitted coefficients, index, regimes, and whether a session was
/// stored, so a rejected restore can be shown to have changed none of them.
struct Fingerprint {
    peak: u64,
    params: [u32; 2],
    index: Option<u32>,
    regimes: Vec<(String, Regime)>,
    session: bool,
}

impl std::fmt::Debug for Fingerprint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Fingerprint")
            .field("peak", &self.peak)
            .field("params", &self.params)
            .field("index", &self.index)
            .field("regimes", &self.regimes)
            .field("session", &self.session)
            .finish()
    }
}

impl PartialEq for Fingerprint {
    fn eq(&self, other: &Self) -> bool {
        self.peak == other.peak
            && self.params == other.params
            && self.index == other.index
            && self.regimes == other.regimes
            && self.session == other.session
    }
}

fn fingerprint(machine: &Machine) -> Fingerprint {
    let state = machine.export();
    let params = state.params;
    Fingerprint {
        peak: machine.peak_nav().to_bits(),
        params: [params.slow_lookback, params.fast_lookback],
        index: state.index,
        regimes: state
            .regimes
            .iter()
            .map(|(instrument, regime)| (instrument.as_str().to_owned(), *regime))
            .collect(),
        session: state.memory.previous_session.is_some(),
    }
}

// ---------------------------------------------------------------------------
// The two index guards in `restore`
// ---------------------------------------------------------------------------

#[test]
fn a_fresh_machine_restores_a_fresh_memory() {
    // `(None, None)`: neither side has seen a session, so there is nothing to
    // disagree about and an empty regime map is the state a fresh machine is in.
    let saved = Machine::conservative(equity(&["AAA"]), [name("AAA")]).export();
    let mut machine = Machine::conservative(equity(&["AAA"]), [name("AAA")]);
    machine.restore(saved).expect("a fresh memory restores");

    assert_eq!(machine.export().index, None);
    assert_eq!(machine.peak_nav().to_bits(), 0.0f64.to_bits());
    assert!(machine.export().regimes.is_empty());
}

#[test]
fn a_memory_with_no_session_but_a_regime_is_refused() {
    // A regime is only ever written by a session, so carrying one without an
    // index is a state the loop cannot reach.
    let mut memory = Machine::conservative(equity(&["AAA"]), [name("AAA")]).export();
    memory.regimes.insert(name("AAA"), Regime::Long);

    let mut machine = stepped();
    let before = fingerprint(&machine);
    assert_eq!(machine.restore(memory), Err(RestoreError::Index));
    assert_eq!(fingerprint(&machine), before);
}

#[test]
fn an_index_that_disagrees_with_the_stored_session_is_refused() {
    let source = stepped();
    let mut machine = Machine::conservative(equity(&["AAA"]), [name("AAA")]);
    let before = fingerprint(&machine);

    let mut ahead = source.export();
    ahead.index = Some(1);
    assert_eq!(ahead.memory.previous_session.map(|s| s.index), Some(0));
    assert_eq!(machine.restore(ahead), Err(RestoreError::Index));
    assert_eq!(fingerprint(&machine), before);

    let mut behind = source.export();
    behind.index = Some(0);
    behind.memory.previous_session = Some(session(3));
    assert_eq!(machine.restore(behind), Err(RestoreError::Index));
    assert_eq!(fingerprint(&machine), before);

    // A session on one side and nothing on the other is the same disagreement.
    let mut half = source.export();
    half.index = None;
    assert_eq!(machine.restore(half), Err(RestoreError::Index));
    assert_eq!(fingerprint(&machine), before);

    let mut other = source.export();
    other.memory.previous_session = None;
    assert_eq!(machine.restore(other), Err(RestoreError::Index));
    assert_eq!(fingerprint(&machine), before);

    // The agreeing pair is the one that does restore.
    machine
        .restore(source.export())
        .expect("index and session agree");
    assert_eq!(machine.export().index, Some(0));
}

// ---------------------------------------------------------------------------
// The symbol guard
// ---------------------------------------------------------------------------

#[test]
fn a_symbol_that_is_not_one_token_is_refused() {
    for symbol in ["", " ", "AAA ", " AA", "AA A", "A\tB"] {
        let mut machine = Machine::conservative(equity(&["AAA"]), [name("AAA")]);
        let before = fingerprint(&machine);
        let mut memory = machine.export();
        memory.regimes.insert(Instrument::new(symbol), Regime::Long);
        assert_eq!(
            machine.restore(memory),
            Err(RestoreError::Symbol),
            "{symbol:?} is not one token"
        );
        assert_eq!(fingerprint(&machine), before, "{symbol:?}");
    }
}

#[test]
fn a_symbol_in_the_stored_target_is_checked_too() {
    let mut machine = Machine::conservative(equity(&["AAA"]), [name("AAA")]);
    let mut memory = machine.export();
    memory.memory.previous_target = Some(
        trading_core::TargetWeights::new([(Instrument::new("AA A"), 0.1)])
            .expect("a weight map accepts any name"),
    );
    assert_eq!(machine.restore(memory), Err(RestoreError::Symbol));
}

#[test]
fn a_single_token_symbol_restores() {
    let mut machine = Machine::conservative(equity(&["AAA"]), [name("AAA")]);
    let mut memory = machine.export();
    memory.regimes.insert(name("AAA"), Regime::Long);
    memory.index = Some(4);
    memory.memory.previous_session = Some(session(4));
    memory.memory.peak_nav = 1.0;
    machine.restore(memory).expect("AAA is one token");
    assert_eq!(machine.export().regimes.len(), 1);
}

// ---------------------------------------------------------------------------
// The error surface a caller logs
// ---------------------------------------------------------------------------

#[test]
fn a_restore_error_names_the_field_that_failed() {
    let cases = [
        (
            RestoreError::Coefficients(ParamError::SlowLookback),
            "coefficients: slow lookback is outside the box",
        ),
        (
            RestoreError::Memory(MemoryError::Peak),
            "gate memory: peak is not a finite drawdown baseline",
        ),
        (
            RestoreError::Index,
            "session index does not match the stored session",
        ),
        (RestoreError::Symbol, "symbol is not a single token"),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
}

#[test]
fn a_wrapped_restore_error_exposes_its_cause() {
    let coefficients = RestoreError::Coefficients(ParamError::SlowLookback);
    let source = coefficients.source().expect("a boxed bound is the cause");
    assert_eq!(source.to_string(), ParamError::SlowLookback.to_string());

    let memory = RestoreError::Memory(MemoryError::Turnover);
    let source = memory.source().expect("a rejected ring is the cause");
    assert_eq!(source.to_string(), MemoryError::Turnover.to_string());

    assert!(RestoreError::Index.source().is_none());
    assert!(RestoreError::Symbol.source().is_none());
}

#[test]
fn a_step_error_names_the_stage_that_failed() {
    let cases = [
        (
            StepError::SessionOrder,
            "session index must arrive as 0, then 1, then 2",
        ),
        (
            StepError::Unmarkable(name("AAA")),
            "no usable mark for held AAA",
        ),
        (
            StepError::Realized(WeightError::NonFinite),
            "realized book: weight must be finite",
        ),
        (
            StepError::Plan(PlanError::MissingSpec(name("AAA"))),
            "plan: no contract spec for AAA",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
}

#[test]
fn a_targeted_name_with_no_spec_fails_the_step() {
    // The plan stage is the one error path a caller has to see to know nothing
    // was sent. A name the signal wants and sizing cannot contract lands here.
    let mut machine = Machine::conservative(Specs::default(), [name("AAA")]);
    let account = book(1_000_000.0, 1_000_000.0, &[], &[("AAA", 100.0)]);
    let instrument = name("AAA");
    let closes = uptrend();
    let error = machine
        .step(&StepRequest {
            session: session(0),
            next_session: None,
            account: &account,
            tapes: &[Tape {
                instrument: &instrument,
                closes: &closes,
            }],
            pending: &[],
        })
        .expect_err("a wanted name with no spec cannot be sized");
    assert_eq!(error.to_string(), "plan: no contract spec for AAA");
    assert!(matches!(error, StepError::Plan(PlanError::MissingSpec(_))));
    assert_eq!(machine.export().index, None);
}

#[test]
fn a_held_name_outside_the_strategy_fails_the_step() {
    // The other plan variant: a held name the signal no longer targets and the
    // machine has no spec for, so even the close leg cannot be sized.
    let mut machine = Machine::conservative(Specs::default(), []);
    let account = book(
        1_000_000.0,
        1_000_000.0,
        &[("AAA", 10.0)],
        &[("AAA", 100.0)],
    );
    let error = machine
        .step(&StepRequest {
            session: session(0),
            next_session: None,
            account: &account,
            tapes: &[],
            pending: &[],
        })
        .expect_err("a held name outside the strategy cannot be sized");
    assert_eq!(
        error.to_string(),
        "plan: AAA is in the book but not the strategy"
    );
    assert!(matches!(
        error,
        StepError::Plan(PlanError::UnknownInstrument(_))
    ));
}

#[test]
fn a_realized_book_the_weight_type_rejects_is_a_step_error() {
    // `quantity * price / nav` must be the realized weight. A weight above the
    // type's limit is a unit error in the mark, and the session fails closed.
    let mut machine = Machine::conservative(equity(&["AAA"]), [name("AAA")]);
    let account = book(1_000_000.0, 0.0, &[("AAA", 1e8)], &[("AAA", 100.0)]);
    let error = machine
        .step(&StepRequest {
            session: session(0),
            next_session: None,
            account: &account,
            tapes: &[],
            pending: &[],
        })
        .expect_err("a 10x book is not a weight");
    assert_eq!(error, StepError::Realized(WeightError::TooLarge));
    assert_eq!(
        error.to_string(),
        "realized book: weight must not exceed 10 in absolute value"
    );
}

#[test]
fn a_close_is_sized_off_the_realized_weight() {
    // One share at the mark is 1/100_000 of NAV. That is under the flat
    // tolerance of the weight type, so the book is still flat and nothing is
    // sold; the same holding valued at ten times NAV is not.
    let mut machine = Machine::conservative(equity(&["AAA"]), [name("AAA")]);
    let instrument = name("AAA");
    let account = book(1_000_000.0, 0.0, &[("AAA", 10.0)], &[("AAA", 100.0)]);
    let report = machine
        .step(&StepRequest {
            session: session(0),
            next_session: None,
            account: &account,
            tapes: &[Tape {
                instrument: &instrument,
                closes: &[100.0],
            }],
            pending: &[],
        })
        .expect("a 0.001-weight holding is sizeable");
    assert!(
        report.orders.iter().all(|order| order.side == Side::Buy),
        "a 0.001 book is far below the 0.19 target, so the session buys rather than sells"
    );
}
