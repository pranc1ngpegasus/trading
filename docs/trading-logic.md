# Trading logic inventory

Every trading rule this workspace implements, with the reference line it came
from, in [quantjourney-bt](https://github.com/QuantJourneyOrg/quantjourney-bt).
The rules live in `crates/trading-core`, which is pure and has no broker
dependency; `crates/ibkr-adapter` translates between IBKR's wire format and that
model. See each crate's docs for where the split falls.

## Layout

```
crates/
  trading-core/    what to trade and how much; no broker, no protos, no dependencies
  ibkr-adapter/    IBKR wire parsing, order building, and order-state mapping
  order-lifecycle/ the TWS order lifecycle reducer and its Stateright model
  tws-api/         Rust types generated from the IBKR protos
```

## Pipeline

```
target weights -> policy gate -> sizing -> risk -> intent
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
