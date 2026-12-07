// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The pure helpers a model cannot reach cleanly: `realized_weights`,
//! `cash_block`, and `single_token`.
//!
//! `realized_weights` and `cash_block` are private, so they are exercised
//! through `step` and the report's `orders` and `refused`. Each property is
//! stated as an equality or an inequality on what a caller can see.

use machine::{Capital, Machine, RefusalReason, StepRequest, Tape};
use proptest::prelude::*;
use trading_core::{
    AccountSnapshot, ContractSpec, FLAT_TOLERANCE, Instrument, Session, Side, Specs, TargetWeights,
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

const fn session(index: u32) -> Session {
    Session {
        index,
        date: trading_core::CivilDate {
            year: 2026,
            month: 3,
            day: 2,
        },
    }
}

fn uptrend(len: usize) -> Vec<f64> {
    (0..len)
        .map(|t| {
            let x = f64::from(u32::try_from(t).unwrap_or(u32::MAX));
            100.0 * 0.02f64.mul_add((x * 0.37).sin(), 0.002 * x).exp()
        })
        .collect()
}

/// One session of a single-name machine, with the tape rising so the signal
/// wants a long. Returns the report.
fn run(
    nav: f64,
    cash: f64,
    quantity: f64,
    price: f64,
    specs: &Specs,
    universe: &[Instrument],
) -> machine::Report {
    let instrument = name("AAA");
    let closes = uptrend(130);
    let account = AccountSnapshot::new(
        nav,
        cash,
        [(instrument.clone(), quantity)],
        [(instrument.clone(), price)],
    )
    .expect("the probe account validates");
    let mut machine = Machine::conservative(specs.clone(), universe.iter().cloned());
    machine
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
        .expect("a funded account applies")
}

// ---------------------------------------------------------------------------
// realized_weights: quantity * price / nav
// ---------------------------------------------------------------------------

proptest! {
    /// The realized weight is `quantity * price / nav`.
    ///
    /// The signal's own weight for the name is read from a flat session's
    /// report, then a book is built holding exactly that weight. If the
    /// realized weight were anything else, that book would be off-target and
    /// the session would plan an order against it; on-target, it plans none.
    #[test]
    fn a_realized_weight_is_quantity_times_price_over_nav(
        price in 1.0f64..1_000.0,
        nav in 1_000_000.0f64..10_000_000.0,
    ) {
        let instrument = name("AAA");
        let flat = run(nav, nav, 0.0, price, &equity(&["AAA"]), std::slice::from_ref(&instrument));
        let weight = flat.signal.get(&instrument);
        prop_assume!(weight > 0.0, "the tape has to make the signal want the name");

        let at_target = run(
            nav,
            nav * (1.0 - weight),
            weight * nav / price,
            price,
            &equity(&["AAA"]),
            std::slice::from_ref(&instrument),
        );
        prop_assert!(
            at_target.orders.is_empty(),
            "a book at the signal's own {} is on target; got {:?}",
            weight,
            at_target.orders
        );

        // Twice the quantity is twice the weight, which is well off the target
        // and is sold down. A `+` or a `/` for the `*` would put this book at a
        // different weight, and a different order.
        let doubled = run(
            nav,
            2.0f64.mul_add(-weight, 1.0) * nav,
            2.0 * weight * nav / price,
            price,
            &equity(&["AAA"]),
            std::slice::from_ref(&instrument),
        );
        let sold = doubled
            .orders
            .iter()
            .find(|order| order.instrument == instrument);
        let Some(order) = sold else {
            return Err(TestCaseError::fail(format!(
                "a book at {} of NAV against a {} target must be sold down",
                2.0 * weight,
                weight
            )));
        };
        prop_assert_eq!(order.side, Side::Sell);
        prop_assert!(
            (order.quantity - weight * nav / price).abs() <= 1.0,
            "the sell is the excess over the target: {} vs {}",
            order.quantity,
            weight * nav / price
        );
    }

    /// A holding at or below the flat tolerance contributes nothing. The
    /// observable form is that the session does not see it as a position to
    /// close, so no sell is planned for it.
    #[test]
    fn a_dust_holding_is_flat(
        dust in -FLAT_TOLERANCE..=FLAT_TOLERANCE,
        nav in 1_000_000.0f64..10_000_000.0,
        price in 1.0f64..1_000.0,
    ) {
        let report = run(
            nav,
            nav,
            dust,
            price,
            &equity(&["AAA"]),
            &[name("AAA")],
        );
        prop_assert!(
            report.orders.iter().all(|order| order.side != Side::Sell),
            "a dust holding of {dust} must not be sold"
        );
    }

    /// A weight above the type's limit is a unit error, not a position. The
    /// step fails closed rather than planning a trade on it.
    #[test]
    fn a_realized_weight_above_ten_is_a_step_error(
        excess in 1.0f64..100.0,
        nav in 1_000_000.0f64..10_000_000.0,
        price in 1.0f64..1_000.0,
    ) {
        let quantity = (10.0 + excess) * nav / price;
        let instrument = name("AAA");
        let closes = uptrend(130);
        let account = AccountSnapshot::new(
            nav,
            0.0,
            [(instrument.clone(), quantity)],
            [(instrument.clone(), price)],
        )
        .expect("the probe account validates");
        let mut machine = Machine::conservative(equity(&["AAA"]), [instrument.clone()]);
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
            .expect_err("a weight above the limit is not a position");
        prop_assert!(matches!(error, machine::StepError::Realized(_)));
        prop_assert_eq!(machine.export().index, None, "the step left no memory");
    }
}

// ---------------------------------------------------------------------------
// cash_block: quantity * unit against cash plus slack
// ---------------------------------------------------------------------------

proptest! {
    /// A buy's cost is `quantity * unit`, and the verdict flips on the cash.
    ///
    /// The plan's quantity does not depend on cash, so the two runs share it:
    /// one with cash a whole unit short of the cost, which must refuse, and one
    /// with cash exactly the cost, which must approve.
    #[test]
    fn a_buy_is_refused_exactly_when_its_notional_exceeds_the_cash(
        price in 1.0f64..1_000.0,
        nav in 1_000_000.0f64..10_000_000.0,
    ) {
        let funded = run(nav, nav, 0.0, price, &equity(&["AAA"]), &[name("AAA")]);
        let Some(order) = funded.orders.iter().find(|order| order.side == Side::Buy) else {
            // No target for this name at this sizing, so there is no buy to
            // fund and nothing to compare.
            return Ok(());
        };
        // `unit` is the price for an equity, so this is the cost of the buy.
        let cost = order.quantity * price;
        let quantity = order.quantity;

        let short = run(nav, cost - 1.0, 0.0, price, &equity(&["AAA"]), &[name("AAA")]);
        prop_assert!(
            short.refused.iter().any(|refusal| {
                refusal.order.side == Side::Buy
                    && refusal.order.quantity.to_bits() == quantity.to_bits()
                    && matches!(refusal.reason, RefusalReason::Cash { .. })
            }),
            "a buy costing {cost} against {} must be refused, got {:?}",
            cost - 1.0,
            short.orders
        );

        let exact = run(nav, cost, 0.0, price, &equity(&["AAA"]), &[name("AAA")]);
        prop_assert!(
            exact
                .orders
                .iter()
                .any(|order| order.side == Side::Buy && order.quantity.to_bits() == quantity.to_bits()),
            "a buy costing exactly the cash must be approved, got {:?}",
            exact.refused
        );
    }

    /// A holding at or below the flat tolerance contributes nothing. The
    /// observable form is that the session does not see it as a position to
    /// close, so no sell is planned for it.
    #[test]
    fn a_dust_holding_is_flat_in_the_batch(
        dust in -FLAT_TOLERANCE..=FLAT_TOLERANCE,
        nav in 1_000_000.0f64..10_000_000.0,
        price in 1.0f64..1_000.0,
    ) {
        let report = run(
            nav,
            nav,
            dust,
            price,
            &equity(&["AAA"]),
            &[name("AAA")],
        );
        prop_assert!(
            report.orders.iter().all(|order| order.side != Side::Sell),
            "a dust holding of {dust} must not be sold"
        );
    }
}

// ---------------------------------------------------------------------------
// single_token, through `restore`
// ---------------------------------------------------------------------------

proptest! {
    /// A symbol is one token exactly when it is non-empty and has no
    /// whitespace. `restore` refuses the rest and leaves the machine alone.
    #[test]
    fn a_symbol_restores_exactly_when_it_is_one_token(
        symbol in "[A-Za-z0-9._-]{0,8}",
        pad_left in 0usize..2,
        pad_right in 0usize..2,
        inner in 0usize..2,
    ) {
        let padded = format!(
            "{}{symbol}{}{}",
            " ".repeat(pad_left),
            " ".repeat(inner),
            " ".repeat(pad_right)
        );
        let valid = !padded.is_empty() && !padded.chars().any(char::is_whitespace);

        let mut machine = Machine::conservative(equity(&["AAA"]), [name("AAA")]);
        let peak = machine.peak_nav().to_bits();
        let mut memory = machine.export();
        memory.regimes.insert(Instrument::new(&padded), signal::Regime::Long);
        memory.index = Some(0);
        memory.memory.previous_session = Some(session(0));
        memory.memory.peak_nav = 1.0;

        let result = machine.restore(memory);
        if valid {
            prop_assert!(result.is_ok(), "{padded:?} is one token: {result:?}");
            prop_assert_eq!(machine.export().regimes.len(), 1);
        } else {
            prop_assert_eq!(result, Err(machine::RestoreError::Symbol), "{}", format!("{padded:?}"));
            prop_assert!(machine.export().regimes.is_empty());
            prop_assert_eq!(machine.peak_nav().to_bits(), peak);
        }
    }

    /// The same rule holds for a name in the stored target, not only the
    /// regimes: `state_symbols_are_tokens` walks both.
    #[test]
    fn a_stored_target_symbol_is_checked_too(
        symbol in "[A-Za-z0-9._-]{0,8}",
        pad in 0usize..3,
    ) {
        let padded = format!("{}{symbol}", " ".repeat(pad));
        let valid = !padded.is_empty() && !padded.chars().any(char::is_whitespace);

        let weights = TargetWeights::new([(Instrument::new(&padded), 0.1)])
            .expect("a weight map accepts any name");
        let mut machine = Machine::conservative(equity(&["AAA"]), [name("AAA")]);
        let mut memory = machine.export();
        memory.memory.previous_target = Some(weights);
        memory.index = Some(0);
        memory.memory.previous_session = Some(session(0));
        memory.memory.peak_nav = 1.0;

        let result = machine.restore(memory);
        prop_assert_eq!(
            result,
            if valid { Ok(()) } else { Err(machine::RestoreError::Symbol) },
            "{}",
            format!("{padded:?}")
        );
    }
}

// ---------------------------------------------------------------------------
// The floor boundary
// ---------------------------------------------------------------------------

proptest! {
    /// The floor is closed strictly below it and open at it or above.
    #[test]
    fn the_floor_is_a_strict_boundary(slack in -100_000.0f64..100_000.0) {
        let nav = machine::SURVIVAL_MIN_NAV + slack;
        let report = run(nav, nav, 0.0, 100.0, &equity(&["AAA"]), &[name("AAA")]);
        let expected_closed = nav < machine::SURVIVAL_MIN_NAV;
        prop_assert_eq!(
            matches!(report.capital, Capital::Closed { .. }),
            expected_closed,
            "nav {}",
            nav
        );
    }
}
