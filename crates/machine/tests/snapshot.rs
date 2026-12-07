// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use machine::{Machine, RestoreError, StepError, StepRequest, Tape};
use signal::{ParamError, Regime, SignalParams};
use trading_core::{
    AccountSnapshot, Breaker, ContractSpec, Instrument, MemoryError, Reason, Session, Side, Specs,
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

fn book(nav: f64, cash: f64, positions: &[(&str, f64)], prices: &[(&str, f64)]) -> AccountSnapshot {
    AccountSnapshot::new(
        nav,
        cash,
        positions
            .iter()
            .map(|(symbol, quantity)| (name(symbol), *quantity)),
        prices.iter().map(|(symbol, price)| (name(symbol), *price)),
    )
    .expect("snapshot validates")
}

const fn session(index: u32, month: u8, day: u8) -> Session {
    Session {
        index,
        date: trading_core::CivilDate {
            year: 2026,
            month,
            day,
        },
    }
}

fn path(len: usize, drift: f64) -> Vec<f64> {
    (0..len)
        .map(|t| {
            let x = f64::from(u32::try_from(t).unwrap_or(u32::MAX));
            100.0 * 0.02f64.mul_add((x * 0.37).sin(), drift * x).exp()
        })
        .collect()
}

fn step<'a>(
    machine: &mut Machine,
    index: u32,
    month: u8,
    day: u8,
    account: &'a AccountSnapshot,
    tapes: &'a [Tape<'a>],
) -> machine::Report {
    machine
        .step(&StepRequest {
            session: session(index, month, day),
            next_session: None,
            account,
            tapes,
            pending: &[],
        })
        .expect("session applies")
}

#[test]
fn a_stepped_offered_breaker_restores_without_moving_a_weight() {
    let universe = [name("AAA"), name("BBB")];
    let specs = equity(&["AAA", "BBB"]);
    let mut machine = Machine::conservative(specs.clone(), universe.clone());
    let closes = path(400, 0.002);
    let price = *closes.last().expect("tape");
    let aaa = universe[0].clone();
    let bbb = universe[1].clone();
    let tapes = [
        Tape {
            instrument: &aaa,
            closes: &closes,
        },
        Tape {
            instrument: &bbb,
            closes: &closes,
        },
    ];
    let nav = 1_000_000.0;
    let open = book(nav, nav, &[], &[("AAA", price), ("BBB", price)]);
    step(&mut machine, 0, 3, 2, &open, &tapes);
    assert!(
        machine
            .export()
            .regimes
            .values()
            .any(|regime| *regime == Regime::Long),
        "the uptrend has to leave a long, or the round trip is only flats"
    );

    machine.record_fill(nav * 0.25, nav);
    machine.record_fill(nav * 0.10, nav);

    let held = book(
        890_000.0,
        890_000.0,
        &[("AAA", 1.0)],
        &[("AAA", price), ("BBB", price)],
    );
    let tripped = step(&mut machine, 1, 3, 3, &held, &tapes);
    assert_eq!(tripped.decision.reason, Reason::Breaker);
    assert!(tripped.orders.iter().any(|order| order.side == Side::Sell));
    machine.record_submitted(tripped.decision.reason);
    assert_eq!(machine.breaker(), Breaker::ExitPending);

    let mut proposal = SignalParams::standard();
    proposal.slow_lookback = 200;
    proposal.fast_lookback = 40;
    machine.offer(proposal).expect("inside the box");

    let saved = machine.export();
    let mut restored = Machine::conservative(specs, universe);
    restored
        .restore(saved)
        .expect("memory is the machine's own");

    assert_eq!(restored.admitted(), machine.admitted());
    assert_eq!(restored.admitted().params().slow_lookback, 200);
    assert_eq!(
        restored.admitted().params().z_enter.to_bits(),
        machine.admitted().params().z_enter.to_bits()
    );
    assert_eq!(restored.breaker(), machine.breaker());
    assert_eq!(restored.peak_nav().to_bits(), machine.peak_nav().to_bits());

    let left = machine.export();
    let right = restored.export();
    assert_eq!(left.index, right.index);
    assert_eq!(left.index, Some(1));
    assert_eq!(left.regimes, right.regimes);
    assert_eq!(left.memory.turnover_next, right.memory.turnover_next);
    assert_eq!(
        left.memory.turnover.map(f64::to_bits),
        right.memory.turnover.map(f64::to_bits)
    );
    assert_eq!(left.memory.previous_session, right.memory.previous_session);
    assert_eq!(weight_bits(&left), weight_bits(&right));

    let mut probe = restored.clone();
    let rejected = probe.step(&StepRequest {
        session: session(0, 3, 4),
        next_session: None,
        account: &open,
        tapes: &tapes,
        pending: &[],
    });
    assert_eq!(
        rejected.expect_err("index 0 is a new machine"),
        StepError::SessionOrder
    );
    probe
        .step(&StepRequest {
            session: session(2, 3, 4),
            next_session: None,
            account: &open,
            tapes: &tapes,
            pending: &[],
        })
        .expect("the next index is 2");
}

#[test]
fn a_rejected_restore_does_not_move_the_machine() {
    let mut machine = Machine::conservative(equity(&["AAA"]), [name("AAA")]);
    let account = book(1_000_000.0, 1_000_000.0, &[], &[("AAA", 100.0)]);
    let instrument = name("AAA");
    step(
        &mut machine,
        0,
        3,
        2,
        &account,
        &[Tape {
            instrument: &instrument,
            closes: &[100.0],
        }],
    );
    let peak = machine.peak_nav().to_bits();
    let admitted = machine.admitted();

    let mut outside = machine.export();
    outside.params.slow_lookback = 10;
    assert_eq!(
        machine.restore(outside),
        Err(RestoreError::Coefficients(ParamError::SlowLookback))
    );

    let mut hysteresis = machine.export();
    hysteresis.params.z_enter = 0.25;
    hysteresis.params.z_exit = 0.25;
    assert_eq!(
        machine.restore(hysteresis),
        Err(RestoreError::Coefficients(ParamError::Hysteresis))
    );

    let mut nan = machine.export();
    nan.memory.peak_nav = f64::NAN;
    assert_eq!(
        machine.restore(nan),
        Err(RestoreError::Memory(MemoryError::Peak))
    );

    assert_eq!(machine.peak_nav().to_bits(), peak);
    assert_eq!(machine.admitted(), admitted);
    assert_eq!(machine.export().index, Some(0));
}

#[test]
fn the_restored_ring_is_what_the_turnover_budget_reads() {
    let universe = [name("AAA")];
    let specs = equity(&["AAA"]);
    let mut machine = Machine::conservative(specs.clone(), universe.clone());
    let instrument = universe[0].clone();
    let nav = 1_000_000.0;
    let account = book(nav, nav, &[], &[("AAA", 100.0)]);
    let tapes = [Tape {
        instrument: &instrument,
        closes: &[100.0],
    }];
    step(&mut machine, 0, 3, 2, &account, &tapes);
    machine.record_fill(nav * 2.0, nav);

    let saved = machine.export();
    let mut restored = Machine::conservative(specs, universe);
    restored.restore(saved).expect("ring restores");

    let again = step(&mut machine, 1, 4, 1, &account, &tapes);
    let reloaded = step(&mut restored, 1, 4, 1, &account, &tapes);
    assert_eq!(again.decision.reason, Reason::TurnoverBudget);
    assert_eq!(reloaded.decision.reason, Reason::TurnoverBudget);
}

fn weight_bits(state: &machine::MachineState) -> Option<Vec<(String, u64)>> {
    state.memory.previous_target.as_ref().map(|book| {
        book.iter()
            .map(|(instrument, weight)| (instrument.as_str().to_owned(), weight.to_bits()))
            .collect()
    })
}
