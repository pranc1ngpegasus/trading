# Trading logic inventory

Every trading rule this workspace implements, with the reference line it came
from, in [quantjourney-bt](https://github.com/QuantJourneyOrg/quantjourney-bt).
The rules live in `crates/trading-core`, which is pure and has no broker
dependency; `crates/ibkr-adapter` translates between IBKR's wire format and that
model. See each crate's docs for where the split falls.

## Layout

```
crates/
  signal/          closes to target weights; admitted coefficients only
  machine/         one session: signal, floor, policy, sizing, risk
  driver/          session clock, one currency, request build, proposal, snapshot
  paper/           replay the machine on a book that fills at the next close
  proposer/        one frozen packet to the next proposal file, outside the loop
  trading-core/    what to trade and how much; no broker, no protos, no dependencies
  ibkr-adapter/    IBKR wire parsing, order building, and order-state mapping
  order-lifecycle/ the TWS order lifecycle reducer and its Stateright model
  tws-api/         Rust types generated from the IBKR protos
  tws-client/      one TWS session: read inputs, write the caller's orders
```

## Verification

Three layers, each one a different kind of evidence.

- **Exhaustive search.** `order-lifecycle` models the TWS order lifecycle,
  `trading-core` models the breaker and the one live intent, and `machine`
  models one session sequence. Each is a Stateright model over the shipping
  reducer, with rules as `Property::always`. Every rule is also driven onto a
  hand-built violating state, so a rule cannot pass by never being reached, and
  every run prints its state count and wall time.
- **Properties.** `proptest` covers the numerics no finite model enumerates:
  the signal's statistics and allocation, the sizing arithmetic, the risk
  limits, the session clock, and the snapshot parser's decode-or-reject
  behavior.
- **Mutation.** `mutator --all --fail-on-survived --threshold 100` is the
  gate, run by `.github/workflows/mutants.yaml`. A surviving mutant is a line
  no test observes, so the gate holds the score at 100%. Seven mutants are
  recorded in `mutator.accepted.json` with the proof that no input can observe
  them. Re-run the gate with `nix develop --command mutator --all`.

## Pipeline

The reference backtester starts from target weights:

```
target weights -> policy gate -> sizing -> risk -> intent
```

This repository produces those weights. That stage is not from the reference;
it is specified under "Signal and the survival loop" below.

```
closes -> admit(params) -> signal -> cash buffer -> capital floor
       -> policy gate -> sizing -> risk -> intent
```

Each stage is one module of `trading-core`. `ibkr-adapter` sits before and after
the pipeline and nowhere inside it.

## Rules this crate implements

`where` is the `trading-core` module unless it names the adapter. Reference paths
are relative to `backtester/` in quantjourney-bt.

| Rule | Where | Reference |
|---|---|---|
| Cash buffer haircut on target weights (default 0.95) | `weights.rs` | `core.py:1805-1806` |
| Weight validation rejects NaN, inf, and `\|w\| > 10` | `weights.rs` | `core.py:1479-1541` |
| Size from `nav * weight / (price * multiplier)`, never from cash | `sizing.rs` | `simulator.py:510-513` |
| Truncate quantity toward zero to the step, then apply `min_quantity` | `instrument.rs` | `contract_spec.py:289-306` |
| Unit notional `\|price\| * multiplier` (futures, FX, equity) | `instrument.rs` | `contract_spec.py:253-257` |
| Skip a name with no usable mark | `sizing.rs` | `simulator.py:507-508` |
| Sign flip becomes close-then-open, two orders | `sizing.rs` | `simulator.py:515-538` |
| Reductions are submitted before increases | `sizing.rs` | `simulator.py:558` |
| Minimum-trade floor is a weight of NAV | `sizing.rs` | `simulator.py:542-543` |
| Trigger order: breaker, initial, calendar, signal, drift, turnover | `policy.rs` | `rebalance.py:1219-1291` |
| Calendar anchor evaluated on the execution session | `policy.rs` | `rebalance.py:1249` |
| Signal change is `max \|target - previous\| > threshold`, strict | `policy.rs` | `rebalance.py:1386-1392` |
| Drift is absolute or relative, strict, falling back to `\|held\|` at zero target | `policy.rs` | `rebalance.py:519-529`, `1394-1399` |
| Turnover budget over a rolling 252-session window | `policy.rs` | `rebalance.py:1278-1291` |
| Breaker trips strictly below the drawdown, flattens or halves | `policy.rs` | `rebalance.py:1239-1246`, `1418-1423` |
| Breaker cooldown starts when the exit reconciles, not at the trigger | `policy.rs` | `rebalance.py:1164-1178` |
| `cooldown_sessions = N` suppresses N-1 sessions, then re-enters | `policy.rs` | `rebalance.py:1228-1238` |
| Peak NAV reset to the trough on the re-entry session | `policy.rs` | `rebalance.py:1238` |
| Breaker and re-entry bypass the turnover veto and the size floor | `policy.rs`, `risk.rs` | `rebalance.py:1262`, `simulator.py:484-486` |
| Quantity must be finite and positive | `risk.rs` | `pre_trade.py:89-91` |
| Short refused when disallowed, at a 1e-12 tolerance | `risk.rs` | `pre_trade.py:106-113` |
| Margin utilization limit, with risk-reducing orders exempt | `risk.rs` | `pre_trade.py:115-144` |
| Gross leverage limit, same exemption | `risk.rs` | `pre_trade.py:145-159` |
| Per-contract margin for futures, full notional otherwise | `risk.rs` | `contract_spec.py:276-281` |
| Pending orders optionally reserved against the limit | `risk.rs` | `pre_trade.py:96-100` |
| One live intent: wait, replace, or submit | `intent.rs` | `simulator.py:358-431` |
| A moved target cancels only the live tags of the old intent | `intent.rs` | `simulator.py:375` |
| A cancelled intent is retried; a refused one is abandoned | `intent.rs` | `simulator.py:426-431` |
| Order types `MKT`/`LMT`/`STP`/`STP LMT`/`TRAIL` and their fields | `ibkr-adapter/src/orders.rs` | `Order.java` |
| `DAY`/`GTC`/`GTD`, `outsideRth` | `ibkr-adapter/src/orders.rs` | `Order.proto:62,69` |
| Bracket: untransmitted entry, OCA children, last child transmits | `ibkr-adapter/src/orders.rs` | `Order.proto:66,73` |
| Position and portfolio parsing keep the sign, reject a missing symbol | `ibkr-adapter/src/orders.rs` | `Position.proto:33` |
| Net-liquidation, total-cash and available-funds tags | `ibkr-adapter/src/orders.rs` | `account_summary_tags.py` |
| IBKR order state mapped onto the core's `Work` | `ibkr-adapter/src/lifecycle.rs` | `OrderStatus.java` |

## Deliberate differences from the reference

- A held name with no usable mark fails the risk projection with
  `RiskError::Unmarkable`. The reference returns an infinite projection here
  (`pre_trade.py:263-264`), and its `projected_margin <= current_margin` test then
  reads `inf <= inf` as risk-reducing and approves the order
  (`pre_trade.py:130-131`). That would switch every limit off on one stale mark.
- The intent distinguishes a cancellation from a refusal, because the reference
  retries the first and abandons the second. `Work` carries both.

## Not carried from the backtester

Each exists to compensate for a bar sample a live feed never has.

- Bar-derived fills, the stop-before-limit same-bar priority, and the slippage
  models. A live order gets a real fill.
- The volume-participation cap from lagged average volume.
- The partial-rebalance sleeve and the tax-lot holding-period heuristic.
- The tracking-error trigger, which needs a benchmark return series.
- Bar-count expiry for `DAY` and `expires_after_bars`.

## Signal and the survival loop

Not from quantjourney-bt. The rules above start once a target book exists.
`crates/signal` and `crates/machine` are what produces that book, and they are
the only place a model is allowed to touch.

A model does not choose a side or a weight. It may propose `SignalParams`.
`admit` returns the proposal only inside the box below, and `Machine::offer`
keeps the previous admitted set when `admit` returns an error. With no
successful offer the machine runs on the standard column. The box is code.
Changing a bound is a change to the crate, not a coefficient.

The proposal is a file of eight `name = value` lines, one per coefficient.
`crates/driver` parses it and the shell calls `Machine::offer`. A missing file
skips `offer`. A half-written file, an unknown key, a duplicate, an unreadable
value, or a coefficient outside the box leaves the admitted set in place, and
the session still runs. The parser does not reimplement the box and does not
open a socket.

`crates/proposer` writes that file. It reads one frozen packet, runs a command
with the packet on stdin, and renames a parsed eight-line stdout over the
proposal. A refused command, a timeout, or an unparsable stdout leaves the
previous bytes. The binary is not on the session path: `tradingd` does not link
it, so an absent proposer leaves whatever coefficients the machine already
admitted.

| Knob | Box | Standard |
| --- | --- | --- |
| slow lookback | 63..=252 | 126 |
| fast lookback | 10..=126, and `2 * fast <= slow` | 21 |
| vol lookback | 10..=63 | 21 |
| z enter | 0.25..=1.25 | 0.50 |
| z exit | -0.25..=0.25, and `z_enter >= z_exit + 0.25` | 0.0 |
| target vol | 0.04..=0.12 | 0.08 |
| max weight | 0.05..=0.25 | 0.20 |
| gross cap | 0.20..=0.50 | 0.40 |

`bars_per_year` is 252 and is not a knob.

For a close series whose prices are finite and positive, with at least
`max(slow, fast, vol) + 1` closes:

- `r_t = ln(P_t / P_{t-1})`.
- `sigma` is the unbiased sample standard deviation of the last `vol` returns.
  Zero variance is a fault, and a fault is flat.
- `t_slow = sum(last slow returns) / (sigma * sqrt(slow))`, and the same form
  for the fast window.
- Enter from flat only when `t_slow >= z_enter` and `t_fast > 0`.
- Exit a long when `t_fast <= 0` or `t_slow < z_exit`.
- A long weighs `min(max_weight, target_vol / (sigma * sqrt(252)))`. The book
  is then scaled so the gross is at most `gross_cap`.

A short history, a non-positive price, or a zero-variance window forces that
name flat and clears a previous long. The machine does not keep a stale long
across a broken tape.

The harness around that signal is also code, not a knob.

- The core's 0.05 cash buffer is applied to the signal weights before the
  policy sees them.
- NAV below 100_000, in account currency, replaces the target with flat.
  Held names are closed and nothing is opened. Marks and NAV are one currency.
  The machine does not convert.
- Policy: month start, absolute drift 0.05, signal change 0.05, minimum trade
  weight 0.02, annual turnover 1.5, flatten at a drawdown of -0.10, cooldown
  21 sessions. The drawdown comparison is strict.
- Risk: no shorts, margin utilization 0.50, gross leverage 0.50, pending
  orders reserved. A batch is rechecked against a shadow account updated by
  each approved order. A cash-funded name cannot buy for more cash than
  remains after the sells in that batch.
- Session indexes arrive as 0, then 1, then 2. Anything else is refused and
  the state does not move.

`Machine::step` does not submit. The shell passes the orders through
`intent::next_action` before they go to a broker, so a working intent is not
doubled.

A flatten at -0.10 does not bind a gap that opens through that level. The
momentum sign is a hypothesis and is allowed to be wrong. The inequalities
bound leverage and size, not the sign.

## Replay

`crates/paper` runs `Machine::step` over a series of closes and applies only
the orders that step approved. Its module docs own the book model, the
next-close fill, the date mapping, and what the replay leaves out. It reads no
clock and holds no connection.
