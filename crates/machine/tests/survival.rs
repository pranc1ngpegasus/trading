// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use machine::{
    BREAKER_COOLDOWN_SESSIONS, Capital, Machine, RefusalReason, SURVIVAL_MIN_NAV, StepError,
    StepRequest, Tape,
};
use signal::{ParamError, SignalParams};
use trading_core::{
    AccountSnapshot, Breaker, CivilDate, ContractSpec, Instrument, Reason, Session, Side, Specs,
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

const fn session(index: u32, day: u8) -> Session {
    Session {
        index,
        date: CivilDate {
            year: 2026,
            month: 3,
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

fn step_with<'a>(
    machine: &mut Machine,
    index: u32,
    day: u8,
    account: &'a AccountSnapshot,
    instrument: &'a Instrument,
    closes: &'a [f64],
) -> machine::Report {
    machine
        .step(&StepRequest {
            session: session(index, day),
            next_session: None,
            account,
            tapes: &[Tape { instrument, closes }],
            pending: &[],
        })
        .expect("session applies")
}

#[test]
fn an_unfunded_account_opens_nothing_and_a_holding_is_only_closed() {
    let instrument = name("AAA");
    let closes = path(400, 0.002);
    let price = closes[closes.len() - 1];
    let mut machine = Machine::conservative(equity(&["AAA"]), [instrument.clone()]);

    let flat = book(10.0, 10.0, &[], &[("AAA", price)]);
    let idle = step_with(&mut machine, 0, 2, &flat, &instrument, &closes);
    let Capital::Closed { nav } = idle.capital else {
        panic!("nav 10 must close the floor, got {:?}", idle.capital);
    };
    assert!((nav - 10.0).abs() < f64::EPSILON);
    assert!(
        idle.signal.iter().any(|(_, weight)| weight > 0.0),
        "the signal still wants the uptrend; the floor is what suppresses it"
    );
    assert!(idle.orders.is_empty(), "nav 10 must not open");
    assert!(
        idle.decision
            .weights
            .iter()
            .all(|(_, weight)| weight == 0.0)
    );

    // The mark is in account currency. One share at the tape's last price
    // would be more than ten times NAV, which the weight type rejects as a
    // unit error rather than a position the floor can close.
    let held = book(10.0, 10.0, &[("AAA", 5.0)], &[("AAA", 1.0)]);
    let closing = step_with(&mut machine, 1, 3, &held, &instrument, &closes);
    assert!(closing.orders.iter().all(|order| order.side == Side::Sell));
    assert_eq!(closing.orders.len(), 1);
    assert!((closing.orders[0].quantity - 5.0).abs() < f64::EPSILON);
}

#[test]
fn the_floor_is_closed_below_and_open_at_the_bound() {
    let instrument = name("AAA");
    let closes = path(400, 0.002);
    let price = closes[closes.len() - 1];

    let mut below = Machine::conservative(equity(&["AAA"]), [instrument.clone()]);
    let under = book(
        SURVIVAL_MIN_NAV - 0.01,
        SURVIVAL_MIN_NAV - 0.01,
        &[],
        &[("AAA", price)],
    );
    let under_floor = step_with(&mut below, 0, 2, &under, &instrument, &closes);
    assert!(matches!(under_floor.capital, Capital::Closed { .. }));
    assert!(
        under_floor.orders.is_empty(),
        "below the floor nothing opens"
    );

    let mut at = Machine::conservative(equity(&["AAA"]), [instrument.clone()]);
    let exact = book(SURVIVAL_MIN_NAV, SURVIVAL_MIN_NAV, &[], &[("AAA", price)]);
    let open = step_with(&mut at, 0, 2, &exact, &instrument, &closes);
    assert_eq!(open.capital, Capital::Open);
    assert!(
        open.orders.iter().any(|order| order.side == Side::Buy),
        "exactly at the floor the uptrend is buyable"
    );
}

#[test]
fn a_funded_uptrend_buys_within_cash() {
    let instrument = name("AAA");
    let closes = path(400, 0.002);
    let price = closes[closes.len() - 1];
    let nav = 10_000_000.0;
    let mut machine = Machine::conservative(equity(&["AAA"]), [instrument.clone()]);
    let account = book(nav, nav, &[], &[("AAA", price)]);
    let report = step_with(&mut machine, 0, 2, &account, &instrument, &closes);

    assert_eq!(report.capital, Capital::Open);
    assert_eq!(report.orders.len(), 1);
    assert_eq!(report.orders[0].side, Side::Buy);
    let notional = report.orders[0].quantity * price;
    assert!(
        notional <= nav + 1e-4,
        "spent {notional} against cash {nav}"
    );
    assert!(report.refused.is_empty(), "a funded buy is not refused");
}

#[test]
fn a_cash_funded_buy_with_no_cash_is_refused() {
    let instrument = name("AAA");
    let closes = path(400, 0.002);
    let price = closes[closes.len() - 1];
    let mut machine = Machine::conservative(equity(&["AAA"]), [instrument.clone()]);
    let account = book(10_000_000.0, 0.0, &[], &[("AAA", price)]);
    let report = step_with(&mut machine, 0, 2, &account, &instrument, &closes);

    assert!(report.orders.is_empty(), "no cash, so no buy is sent");
    assert!(
        report
            .refused
            .iter()
            .any(|refusal| matches!(refusal.reason, RefusalReason::Cash { .. })),
        "expected a cash refusal, got {:?}",
        report.refused
    );
}

#[test]
fn eleven_percent_under_peak_flattens_and_exactly_ten_does_not() {
    let instrument = name("AAA");
    let mut machine = Machine::conservative(equity(&["AAA"]), [instrument.clone()]);
    let quiet = [100.0];

    let peak = book(1_000_000.0, 1_000_000.0, &[], &[("AAA", 100.0)]);
    let first = step_with(&mut machine, 0, 2, &peak, &instrument, &quiet);
    assert_eq!(first.decision.reason, Reason::Initial);
    assert!((machine.peak_nav() - 1_000_000.0).abs() < f64::EPSILON);

    // -10% exactly is not strictly below the breaker.
    let exact = book(900_000.0, 900_000.0, &[], &[("AAA", 100.0)]);
    let held = step_with(&mut machine, 1, 3, &exact, &instrument, &quiet);
    assert_ne!(held.decision.reason, Reason::Breaker);

    let gap = book(890_000.0, 800_000.0, &[("AAA", 10.0)], &[("AAA", 100.0)]);
    let tripped = step_with(&mut machine, 2, 4, &gap, &instrument, &quiet);
    assert_eq!(tripped.decision.reason, Reason::Breaker);
    assert!(
        tripped
            .decision
            .weights
            .iter()
            .all(|(_, weight)| weight == 0.0)
    );
    assert!(tripped.orders.iter().any(|order| order.side == Side::Sell));

    machine.record_submitted(tripped.decision.reason);
    assert_eq!(machine.breaker(), Breaker::ExitPending);
    machine.record_reconciled(Reason::Breaker);
    assert_eq!(
        machine.breaker(),
        Breaker::Cooldown {
            left: BREAKER_COOLDOWN_SESSIONS
        }
    );

    let mut cooled = 0u32;
    let mut index = 3u32;
    let mut day = 5u8;
    let flat = book(890_000.0, 890_000.0, &[], &[("AAA", 100.0)]);
    loop {
        let report = step_with(&mut machine, index, day, &flat, &instrument, &quiet);
        index += 1;
        day += 1;
        if report.decision.reason == Reason::PostCooldown {
            break;
        }
        assert_eq!(report.decision.reason, Reason::Cooldown);
        cooled += 1;
        assert!(cooled < 40, "cooldown did not end");
    }
    // `cooldown_sessions = N` suppresses N - 1 sessions, then re-enters.
    assert_eq!(cooled, BREAKER_COOLDOWN_SESSIONS - 1);
}

#[test]
fn a_rejected_offer_keeps_the_admitted_coefficients() {
    let mut machine = Machine::conservative(equity(&["AAA"]), [name("AAA")]);
    let before = machine.admitted();
    let mut proposal = SignalParams::standard();
    proposal.slow_lookback = 10;
    assert_eq!(machine.offer(proposal), Err(ParamError::SlowLookback));
    assert_eq!(machine.admitted(), before);

    proposal.slow_lookback = 200;
    machine
        .offer(proposal)
        .expect("200 is inside the slow window");
    assert_eq!(machine.admitted().params().slow_lookback, 200);
}

#[test]
fn a_session_out_of_order_does_not_move_the_peak() {
    let instrument = name("AAA");
    let mut machine = Machine::conservative(equity(&["AAA"]), [instrument.clone()]);
    let account = book(1_000_000.0, 1_000_000.0, &[], &[("AAA", 100.0)]);
    let request = StepRequest {
        session: session(1, 2),
        next_session: None,
        account: &account,
        tapes: &[Tape {
            instrument: &instrument,
            closes: &[100.0],
        }],
        pending: &[],
    };
    assert_eq!(machine.step(&request).unwrap_err(), StepError::SessionOrder);
    assert!((machine.peak_nav() - 0.0).abs() < f64::EPSILON);

    let ok = StepRequest {
        session: session(0, 2),
        ..request
    };
    machine.step(&ok).expect("index 0 applies");
    let skipped = StepRequest {
        session: session(2, 4),
        ..request
    };
    assert_eq!(machine.step(&skipped).unwrap_err(), StepError::SessionOrder);
    assert!((machine.peak_nav() - 1_000_000.0).abs() < f64::EPSILON);
}

#[test]
fn a_held_name_with_no_spec_fails_closed() {
    let instrument = name("AAA");
    let mut machine = Machine::conservative(Specs::default(), []);
    let account = book(
        1_000_000.0,
        1_000_000.0,
        &[("AAA", 10.0)],
        &[("AAA", 100.0)],
    );
    let error = machine
        .step(&StepRequest {
            session: session(0, 2),
            next_session: None,
            account: &account,
            tapes: &[Tape {
                instrument: &instrument,
                closes: &[100.0, 101.0],
            }],
            pending: &[],
        })
        .expect_err("no spec");
    assert_eq!(error, StepError::Unweighable(instrument));
    assert!((machine.peak_nav() - 0.0).abs() < f64::EPSILON);
}

#[test]
fn a_quiet_session_with_a_specless_holding_fails_on_the_weigh_stage() {
    // Session 0 is flat, so it applies and names the target. Session 1 then
    // holds AAA exactly at that target, so the policy would report NoTrigger,
    // plus a spec-less ZZZ the machine cannot weigh.
    let aaa = name("AAA");
    let zzz = name("ZZZ");
    let nav = 1_000_000.0;
    let closes = path(400, 0.002);
    let price = 100.0;
    let mut machine = Machine::conservative(equity(&["AAA"]), [aaa.clone()]);
    let flat = book(nav, nav, &[], &[("AAA", price)]);
    let first = step_with(&mut machine, 0, 2, &flat, &aaa, &closes);
    let target = first.decision.weights.get(&aaa);
    let quantity = nav * target / price;
    let cash = (-quantity).mul_add(price, nav);
    let held = book(
        nav,
        cash,
        &[("AAA", quantity), ("ZZZ", 1.0)],
        &[("AAA", price), ("ZZZ", price)],
    );

    // The same book without the spec-less name is genuinely quiet.
    let mut quiet = Machine::conservative(equity(&["AAA"]), [aaa.clone()]);
    let clean = book(nav, cash, &[("AAA", quantity)], &[("AAA", price)]);
    step_with(&mut quiet, 0, 2, &flat, &aaa, &closes);
    let quiet_report = step_with(&mut quiet, 1, 3, &clean, &aaa, &closes);
    assert_eq!(
        quiet_report.decision.reason,
        Reason::NoTrigger,
        "the fixture has to be a quiet session for this test to mean anything"
    );

    let error = machine
        .step(&StepRequest {
            session: session(1, 3),
            next_session: None,
            account: &held,
            tapes: &[Tape {
                instrument: &aaa,
                closes: &closes,
            }],
            pending: &[],
        })
        .expect_err("a holding with no spec cannot be weighed");
    assert_eq!(error, StepError::Unweighable(zzz.clone()));
    assert_eq!(
        error.to_string(),
        format!("no usable contract spec for held {zzz}"),
        "the message has to name the held name and the gap"
    );
    assert!(
        (machine.peak_nav() - nav).abs() < f64::EPSILON,
        "the failed session leaves the machine as it was"
    );
}

#[test]
fn a_held_name_with_no_mark_fails_closed() {
    let mut machine = Machine::conservative(equity(&["AAA"]), [name("AAA")]);
    let account = book(1_000_000.0, 1_000_000.0, &[("AAA", 10.0)], &[]);
    let error = machine
        .step(&StepRequest {
            session: session(0, 2),
            next_session: None,
            account: &account,
            tapes: &[],
            pending: &[],
        })
        .expect_err("no mark");
    assert!(matches!(error, StepError::Unmarkable(_)));
    assert!((machine.peak_nav() - 0.0).abs() < f64::EPSILON);
}
