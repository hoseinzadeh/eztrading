# SML — the State Machine Language

SML is the language eztrading strategies are written in. A strategy is a set of
**machines**; a machine runs one or more **processes**; a process is a **state
machine** whose transitions fire when a condition on market data becomes true.
The `compile` binary (`core/transpiler`) turns `.sm` files into C++, which
`codesrv` builds into a plugin that `jobsrv` schedules.

New to SML? Read [SML in five minutes](sml-guide.md) first.

This page documents what the compiler actually accepts (see
`core/transpiler/src/eztrading.pest` for the grammar and `package/libs/std.sm`
for the built-in library). Each construct below was checked against the
compiler (`compile -I package/libs file.sm`); snippets with `...` are abbreviated.

> **What the compiler checks.** It checks *syntax* and resolves names it
> knows about. It does **not** check member access (`pos.shares`), call
> arguments, or that a `goto` target exists. `ezt-agent` adds a small lint for
> the last one. Studio's analysis (the page, the `check_strategy` tool, the
> assistant and `ezt-studio --check file.sm`) also reports a field or method that a
> ticker, an indicator, the account, a position or an order does not have, when it
> can tell which of these the value is. A value it cannot tell (a map, a function's
> result) is left alone, and a wrong name there stops the run when it is reached.
> Always read generated strategies before trading real money.

## File layout

```sml
// Line comment
/* Block comment */

use std::*;          // bring the standard library into scope

machine Name { ... } // one or more machines
event name(...) { ... }   // reusable conditions (top level)
```

Statements end with `;`. Blocks use `{ }`. Identifiers are `[A-Za-z_][A-Za-z0-9_]*`
and must not be keywords: `if else for in machine static process param init
signal let state goto on event return ref top fn const launch emit attach
listen every class pub use mut transient`, plus the primitive type names.

## Machines

A machine groups parameters, an `init` block and processes.

```sml
machine Threshold {
    param equities: Vec<Symbol> as "Equities";
    param account: Account = SandBox as "Brokerage Account";
    param invest: float = 500.0 as "How Much to Invest";
    param interval: duration = 5 min as "Interval" options {
        5 mins as "Every 5 Minutes",
        1 hour as "Hourly"
    };

    init { launch (watch(sym), WAIT) for sym in equities; }

    process watch(sym: Symbol) every 5 min { ... }
}
```

* `param name: type = default as "Display name";` — a user-editable setting.
  `options { value as "Label", ... }` restricts the choices.
* `init { launch (process(args), STATE) [for x in xs]; }` — starts processes in
  their first state. Only `launch` statements are allowed in `init`.

## Processes and states

```sml
process watch(sym: Symbol) every 5 min {
    let pos: Position;        // local variable
    static count = 0;         // kept from wake to wake; each symbol's process has its own
    listen Tickers[sym];      // subscribe to a signal (re-evaluates on updates)

    state WAIT: goto BUY on Tickers[sym] < floor;     // guarded transition

    state BUY: goto HOLD {                            // unconditional, with an action
        pos = account.buy(sym, invest / Tickers[sym].close);
    }

    state HOLD:
        goto SELL on Tickers[sym] > ceiling,          // several transitions,
        goto STOP on Tickers[sym] < stop_loss;        // tried in order

    state SELL: goto WAIT { pos = account.sell(sym, pos.shares); }
    state STOP: goto WAIT { pos = account.sell(sym, pos.shares); }
}
```

* `every <interval>` sets how often the process is evaluated: `every 5 min`,
  `every 1 s`, `every 100 ms`, `every interval` (a `duration` parameter),
  `every day at 09:30` (a bare unit may take `at HH:MM`), or `continuously`.
  Units: `ms s min hour day week month yr` (plural allowed).
  The time of day works in the C++ engine only: a simulation ignores it, and the checker warns.
  To act at a time of the trading day everywhere, use [`session`](#the-trading-session).
* `state NAME: goto TARGET [now] [on condition], ... { actions }`.
* **Execution model.** A process wakes up every `every <interval>` (and when a
  signal it `listen`s to changes). On each wake-up it runs the code of its
  *current* state: first the action block, then the `goto`s **in order**. The
  first `goto` that has no guard, or whose guard is true, changes the state; the
  new state runs on the *next* wake-up, unless the `goto` says
  [`now`](#acting-on-the-same-bar). If no `goto` fires the process stays in
  the state. A state with no `goto` therefore never changes state.
* Consequence: **an action block runs on every wake-up while the process is in
  that state**, not only once on entry. A state such as
  `state BUY: goto HOLD on pos > 0 { pos = account.buy(...); }` buys again on each
  wake-up until the guard becomes true. Prefer an unguarded `goto` after a
  one-shot action (as `BUY` does in the first example), guard on something the
  action changes, or put the action in `on enter`.
* **`on enter { ... }`** runs once each time the state is entered: at the first
  wake-up in the state, before the rest of its block and before its `goto`s. It is
  written once, as the first thing in the state's block:

  ```sml
  state LONG: goto EXIT on Tickers[sym] >= entry * 1.02 {
      on enter {
          entry = Tickers[sym].close;
          pos = account.buy(sym, floor(invest / entry));
      }
      // what stands here still runs on every wake-up
  }
  ```

  * A state is entered by the `launch` that starts the process in it and by every
    `goto` to it. **A `goto` to the state the process is already in enters it again**,
    so the block runs again at the next wake-up. Staying because no `goto` fired does not.
  * A bot that restarts does not run the block again for the state it is in.
  * If an indicator in the block has too few bars yet, the wake-up ends there, as it
    does anywhere, and the block is tried again from its start at the next one. Once it
    has placed an order it is not tried again, so an order is never repeated: read
    indicators before you order.
  * Variables declared in the block with `let` end with it.
* **`goto TARGET now`** runs the new state in the same wake-up: see
  [Acting on the same bar](#acting-on-the-same-bar).
* Guards are plain boolean expressions, evaluated each wake-up (they are *not*
  edge-triggered). `state NAME;` is a state with no actions and no transitions.
* The first state passed to `launch` is where the process starts. The name
  `INIT` is just a convention; any identifier works.

### Acting on the same bar

Without `now`, a signal seen on one bar is acted on at the next, because the new
state waits for its own wake-up. `goto TARGET now` runs the new state at once, in
the same wake-up and on the same prices:

```sml
state WAIT: goto BUY now on Tickers[sym] < floor;     // BUY orders on this bar

state BUY: goto HOLD {                                // no `now`: HOLD runs on the next bar
    pos = account.buy(sym, floor(invest / Tickers[sym].close));
}
```

* It is chosen for each `goto`. A `goto` without it works as it always has.
* **The new state sees nothing new.** It reads the same bar as the state that sent
  it there, so it cannot know a later price. Its market orders fill as any order of
  that bar does: at that bar's close (`same_close`) or at the next bar's open
  (`next_open`), one bar earlier than without `now`.
* The whole state runs: its `on enter` block, the rest of its block, then its
  `goto`s. One of those may say `now` too, so a wake-up can pass through several states.
* **Each state runs at most once per wake-up.** A `goto ... now` to a state that has
  already run in this wake-up still changes the state, but that state runs at the
  next wake-up, as after a plain `goto`. So a ring of them ends, no order is
  repeated within a wake-up, and `now` on a `goto` to the same state does nothing (the
  checker says so).
* If an indicator in the new state has too few bars yet, the wake-up ends there. The
  process stays in the new state, and tries it again at the next wake-up.
* `now` is not a reserved word: a variable or a state may still be called `now`.

### What a restarted bot keeps

A bot on the cluster that restarts (after a crash or an upgrade) gets back its cash and positions,
each process's state, and every variable a process or the machine keeps from one wake to the next:
the `let` and `static` ones declared directly in the process or the machine. Numbers, booleans,
text, positions, bars, lists and maps of these can be saved.

Mark a variable `transient` when it need not survive: it starts from its initial value again.

```sml
static entry_price = 0.0;            // saved
transient static wakes = 0;          // 0 again after a restart
transient let note: string = "";
```

A variable declared inside a `state` block with `let` is new on every wake and needs no mark.
Signals, indicators, accounts and AI connections are worked out again, so they are never saved.
Any other kind of value (an object of your own class, say) must be `transient`, or the strategy
does not build for the cluster. A `static` array is still one for all processes; use a `Vec`.

In Studio, `transient` changes nothing: a restarted live deployment replays its history.

### The trading session

`session` says where the current bar is in its market's trading day. It has the same values in
Studio and in the C++ engine.

| Value | What it is |
|---|---|
| `session.date` | The date of the trading day, as text: `"2026-12-14"` |
| `session.minute` | Whole minutes since the open (0 before it, the full length after the close) |
| `session.minutes_left` | Whole minutes until the scheduled close (0 after it) |
| `session.is_open` | Whether the bar is in regular trading hours |
| `session.is_last_bar` | Whether no more of the regular session follows this bar |

```sml
state HOLD: goto SELL on session.minutes_left <= 30;      // half an hour before the close
state WAIT: goto BUY on session.is_open && session.minute >= 15;
```

* The hours come from a **trading calendar** in Studio's Settings
  ([Trading calendars](settings.md#trading-calendars)): time zone, weekly hours, closed dates
  and days with other hours. A half day or a change to summer time needs nothing in the strategy.
* The values come from the **time of the bar**, never from counting bars or from later prices. So a
  missing bar changes nothing, and a bot started at noon knows how long the market has been open.
* They are as at the **end of the bar**, when its close is known. With 15-minute bars and a close
  at 16:00, the bar that starts at 15:30 has `minutes_left` 15. While a live bar still forms, it is
  the current time.
* A bar of a day or longer stands for the whole session of its date.
* On a closed day `is_open` is false and both numbers are 0. `is_last_bar` is worked out from the
  schedule: if the day's last bar never arrives, no bar has it. To be safe, also
  compare `session.date` with a date you kept, as
  [`examples/end_of_day.sm`](../examples/end_of_day.sm) does.
* It needs prices with real dates. With generated prices or a bare list of closes, the run stops
  and says so.
* One run has one calendar, chosen by its first symbol unless you name one.

## Expressions and statements

* Literals: `42`, `0.05`, `true`, `"text"`, durations like `5 min`, `2_days`.
* Operators: `+ - * / % << >> & ^ | == != < <= > >= && ||`, unary `! -`,
  conditional `a ? b : c`, member access `.`, scope `::`, indexing `[ ]`
  (`Tickers[sym]`, `ticker[-1 day]` for history).
* `/` always keeps the fraction, also between whole numbers: `7 / 2` is `3.5`.
  See [Division](#division).
* `let x: float = 1.0;` `let y = 2;` `static n = 0;` `const k = 3;`
* `if cond { ... } else if other { ... } else { ... }`, `while cond { ... }`, `loop { ... }`,
  `for i in 0..5 { ... }` (`0..=5` includes the end), `for x in list { ... }`.
* `break;` leaves the innermost loop, `continue;` starts its next round. Both
  are errors outside a loop.
* `return expr;` inside events and functions.
* List literals use braces: `{1, 2, 3}`, `{"buy", "hold", "sell"}`.

### Division

SML has one kind of number, so `/` never rounds. Pick the one that says what
you mean:

| | `7, 2` | `-7, 2` | `6, 3` | |
|---|---|---|---|---|
| `a / b` | `3.5` | `-3.5` | `2` | the exact quotient, with its fraction |
| `floor(a / b)` | `3` | `-4` | `2` | rounded down |
| `div(a, b)` | `3` | `-3` | `2` | whole-number division, rounded toward zero |
| `a % b` | `1` | `-1` | `0` | what is left over; it has the sign of `a` |

`div` and `%` belong together: `div(a, b) * b + a % b` is always `a`. For
negative numbers `floor(a / b)` is the one below. All of them stop the run with
"division by zero" when `b` is 0.

Splitting a bar count into days shows why it matters:

```sml
let bar_day = bar / bars_per_day;            // wrong: 389 / 390 is 0.9974, not 0
let into_day = bar - bar_day * bars_per_day; // so this is always 0

let bar_day = div(bar, bars_per_day);        // right: 0 for bars 0 to 389, then 1
let into_day = bar % bars_per_day;           // 389 on the last bar of the day
```

The checker gives a warning when two whole numbers are divided and the result
is stored. Where the fraction is what you want, declare the variable as one:
`let share: float = wins / trades;`.

## Functions

`fn` defines a function, at the top level (shared by every machine) or inside a
machine. Functions may call each other and themselves (at most 32 calls deep).

```sml
fn position_size(cash: float, price: float, slots: int) -> float {
    if slots <= 0 || price <= 0 {
        return 0;
    }
    return floor(cash / slots / price);
}
```

The checker reports a call to a function that does not exist and a call with
the wrong number of arguments.

## Studio's standard library

Everything in this section runs in [Strategy Studio](studio.md) (backtests,
tests and live deployments) and in the compiled C++ engine. The engine's
library is `package/inc/sml.h` and `package/common/sml.cpp`; the compiler maps
these calls onto it. The parity tests (`core/transpiler/tests/parity.rs`, with
the strategies in `tests/parity/`) run the same strategies in both on the same
prices and check that they print exactly the same lines.

An error (division by zero, a missing map key, runaway recursion) stops the
whole run in both: every process finishes the state it is in and stops, the
error is logged, and the job server can read why with `ezt_run_failure`.

Differences that remain in the compiled engine:

* `m.key` as a short form of `m["key"]` is not supported on maps; use `m["key"]`.
* A map declared with a value type, such as `Map<float>`, returns 0 for a
  missing key instead of an error. An untyped `Map()` behaves as in Studio.
* Text uses double quotes. A single-quoted `'x'` is a C++ character.
* `AI.ask(...)` on the default connection is not available; call it on an `AI`
  parameter (`param brain: AI = "" as "AI connection";`).
* The account is still the simple in-memory one (see `SandBox` below), so
  `cash()` and positions are not kept up to date.

**Math:** `abs`, `sign`, `sqrt`, `pow(x, y)`, `exp`, `ln` (also `log`),
`log10`, `floor`, `ceil`, `round(x)` or `round(x, digits)`, `div(a, b)`
(whole-number [division](#division)), `clamp(x, lo, hi)`,
`is_nan`, and `min`, `max`, `sum`, `mean` over several numbers or one list.

**Text:** `"a" + "b"` joins, `==` and `<` compare. `str(x)` and `num("1.5")`
convert. `format("%s at %.2f (%d%%)", sym, price, n)` formats like `printf`
(`%s %d %f %.Nf %%`). Methods: `len`, `upper`, `lower`, `trim`, `contains`,
`starts_with`, `ends_with`, `index_of`, `replace(a, b)`, `split(sep)`,
`slice(from, to)`, `first`, `last`, `s[i]`.

**Lists:** `{1, 2, 3}`, `list[i]` (`list[-1]` is the last item), `a + b`.
Methods: `len`, `push`, `pop`, `insert(i, x)`, `remove(i)`, `clear`, `sort`,
`reverse`, `extend(other)`, `contains`, `index_of`, `first`, `last`,
`slice(from, to)`, `sum`, `mean`, `min`, `max`. A process or machine variable
keeps its list from bar to bar.

**Maps** (text keys): `let m = Map();` then `m.set("AAPL", 1.5)`,
`m.get("AAPL", 0)` (the second argument is the default), `m["AAPL"]`,
`m.has(k)`, `m.remove(k)`, `m.keys()`, `m.values()`, `m.len()`, `m.clear()`.
A machine-level map is shared by all of the machine's processes.

**Indicators** on a ticker, computed over the bars seen so far:
`Tickers[sym].sma(20)`, `ema(20)`, `rsi(14)`, `stddev(20)`, `highest(20)`,
`lowest(20)`, `atr(14)`, `change(1)` (price difference), `pct_change(1)`
(percent). The period is a number of bars or a duration (`sma(5 days)`).
Index an indicator for its earlier values: `Tickers[sym].sma(20)[-1]` is
yesterday's average. Until there is enough history the value is not a number,
and a guard that reads it is simply false.

**Earlier bars:** `Tickers[sym][-3].close` is the close three bars back
(`[0]` is the current bar). In the compiled engine on the cluster every price
update is a new bar.

**Signals:** `crosses_above(a, b)` and `crosses_below(a, b)` are true on the
bar where `a` moves above (below) `b`, for example two averages.
`bar_index()` is the number of the current bar, from 0.

## Statistics, short selling and news

These run in Studio (backtests, tests and paper deployments), **not** in the
compiled C++ engine.

**Statistics** work on lists of numbers. `Tickers[sym].closes(60)` gives the last
60 closes, oldest first, and `returns(list)` turns prices into per-bar returns
(0.01 = 1%).

| Function | Gives |
| --- | --- |
| `variance(x)`, `stdev(x)` | spread (sample, divides by n-1) |
| `median(x)`, `percentile(x, p)` | p from 0 to 100 |
| `zscore(x)` | how many standard deviations the last value is from the mean |
| `covariance(a, b)`, `correlation(a, b)`, `dot(a, b)` | two lists of equal length |
| `linreg(y)` or `linreg(x, y)` | `Map` with `slope`, `intercept`, `r2` |
| `regress({x1, x2}, y)` | least squares with several inputs: `{intercept, b1, b2}` |
| `solve(matrix, values)` | solves a linear system; a matrix is a list of rows |
| `cov_matrix({r1, r2, r3})` | covariance matrix of several return lists |
| `min_variance_weights(matrix)` | long-only weights that add to 1 with the least risk |

```sml
let ra = returns(Tickers[a].closes(61));
let rb = returns(Tickers[b].closes(61));
let w = min_variance_weights(cov_matrix({ra, rb}));   // w[0] for a, w[1] for b
```

**Short selling.** `account.short(sym, shares)` sells shares you do not hold;
`account.cover(sym, shares)` buys them back (never more than are short). A short
position has negative `shares`. Total short value is limited to the account's
equity, and there is no borrowing fee or margin call. `account.sell` still never
sells more than you hold, and `short` is refused while you hold the stock. Only
the simulated account does this: a brokerage connection refuses the order.

**News.** `news(sym)` is a list of headlines from the last 3 days, newest first
(`news(sym, 7 days)` looks further back). `brain.sentiment(sym, fallback)` or
`brain.sentiment(sym, 7 days, fallback)` asks the AI to score them from -1 (bad
for the price) to 1 (good). With no headlines it returns the fallback without
calling the AI.

```sml
param brain: AI = "" as "AI connection";
...
state OUT: goto BUY on mood > 0.4 {
    mood = brain.sentiment(sym, 3 days, 0);
}
```

A backtest gets news only when you choose a news source (Backtest > News) and
the prices have real dates. A bar sees only what was published before it closed
(daily bars count as closing at 20:00 UTC). Paper and live deployments do not
receive news yet. See [`examples/news_trader.sm`](../examples/news_trader.sm).

**Several symbols.** Type `ORCL, AAPL, MSFT` in the backtest's symbol box. A
`Vec<Symbol>` parameter then holds all of them, and buy-and-hold is an equal mix.

## Asking AI from a strategy

A strategy can ask an AI model for a judgment: whether news reads as good or
bad, which of a few actions fits, a score. Connections to AI providers are set
up in Studio's settings or imported as JSON ([inference.md](inference.md)); a strategy names one
with an `AI` parameter, or uses `AI` for the default connection.

```sml
param brain: AI = "" as "AI connection (empty: the default one)";
...
verdict = brain.choose("NVDA fell 4% on no news. Take a contrarian buy?", {"take", "skip"}, "skip");
```

| Call | Returns |
| --- | --- |
| `brain.ask(question, fallback)` | The answer as text. |
| `brain.choose(question, {options}, fallback)` | One of the options. |
| `brain.yes(question, fallback)` | `true` or `false`. |
| `brain.score(question, lo, hi, fallback)` | A number from `lo` to `hi`. |
| `brain.json(question, {fields}, fallback)` | A `Map` with those fields. |
| `brain.ok()`, `brain.error()` | Whether the last call was answered, and why not. |

Rules that always hold:

* **Every call has a fallback**, and the strategy gets it whenever AI cannot
  give a usable answer: no connection, a timeout, a rate or cost limit, the
  kill switch, an answer in the wrong form, or a run with AI off. Write the
  fallback so the strategy still behaves sensibly without AI.
* **AI answers are values, not orders.** Size positions from parameters and
  account values, never from an AI answer. Every order still passes the risk
  limits and the kill switch.
* **Ask in a state's actions and keep the answer in a variable.** A guard runs
  on every wake-up, so an AI call in a guard asks again on every bar (the
  checker points this out).
* **Backtests do not ask AI unless you choose to.** By default every call uses
  its fallback, which keeps backtests repeatable and free of look-ahead: a model
  asked about the past may already know what happened next. Studio can also
  answer from a cache of earlier answers, or ask for real within a call budget.
* In `.test.json` files, `"ai_answers": [{"match": "text in the question",
  "answer": "..."}]` gives stand-in answers; any other call uses its fallback.
* A live deployment writes each answer to its log. After a restart the answers
  are replayed from the log, never asked again.

## Events (reusable conditions)

An `event` is a function over signals that returns `true` when something
happened. Use it in `goto ... on`.

```sml
event const_positive(const signal ticker: Ticker, percent: float) {
    for i in 0..2 {
        if ticker[-i days] < ticker[-(i+1) days] {
            return false;
        }
    }
    return true;
}

// used as:  state INIT: goto ENTER on const_positive(Tickers[sym], change);
```

## Built-in library (`package/libs/std.sm`)

| Name | Meaning |
| --- | --- |
| `Tickers[sym]` | Live `signal Ticker` for a symbol (`HashMap<Symbol, signal Ticker>`). Has price fields such as `close` and `history(duration)`. |
| `Ticker` | One price series. `ticker[-1 day]` indexes back in time. |
| `Account` | `account.buy(sym, shares)` and `account.sell(sym, shares)` take a **number of shares** (not money; divide an amount by the price, e.g. `invest / Tickers[sym].close`) and return the `Position`. `sell` never sells more than is held. Where orders wait for the next open (a backtest with `next_open`), the returned position is the one the account will have once the waiting orders fill, so `held = p.shares` means the same everywhere; `account.position(sym)` is what is held right now. Every call that places an order takes a reason as one more argument, a text of up to 100 characters: `account.sell(sym, n, "trailing stop")`. Studio shows it with the trade and adds up the sales by reason; the C++ runtime accepts it and does nothing with it. |
| Options | `account.call_option(sym, strike, 30 days)` / `put_option` return a contract (a `Symbol`) that the order calls trade in contracts; `c.strike()`, `c.expiry()`, `c.days_left()`, `c.is_call()`, `c.underlying()`; spreads with `account.buy_spread(a, b, n, max_debit)` / `sell_spread(a, b, n, min_credit)`. See [brokers.md](brokers.md#options-in-sml). **Studio's runtime only.** |
| `Order` and the extended account API | `buy_limit`, `sell_limit`, `buy_stop`, `sell_stop`, `cancel`, `cancel_all`, `cash()`, `equity()`, `bid/ask/last(sym)` and `order.status()/is_filled()/...`, see [brokers.md](brokers.md#orders-in-sml). **Studio's runtime only**: the C++ runtime has just `buy`/`sell`, so a strategy using these will not compile for it. |
| `SandBox` | In the C++ runtime: an in-memory simulation that tracks share counts, without cash, fills or fees. In Studio it is the account name for the simulated account, and a deployment can send the same calls to a brokerage connection instead ([brokers.md](brokers.md)). |
| `Position` | Holdings. `pos.shares` is the share count; `pos.value()` is meant to be `close * shares` at the latest price. **Known bug:** the C++ runtime never sets the position's ticker, so `value()` currently returns 0 there (the Studio simulator computes it correctly). Prefer `Tickers[sym].close * pos.shares` until this is fixed. |
| `Symbol`, `Vec<T>`, `HashMap<K,V>`, `duration` | Basic types. |
| `printf`, `sleep`, `std::rand`, `std::srand`, `std::time` | Utilities. |

The library is deliberately small. Read `package/libs/std.sm` to see exactly
what is available before writing a strategy; do not invent functions.

## Inline C++

`{% ... %}` embeds raw C++ in a block. It is compiled and run with the
privileges of the job server, so **treat any strategy containing it as code,
not configuration**. `ezt-agent` refuses to produce it unless you pass
`--allow-cpp`.

## Examples

* [`examples/threshold.sm`](../examples/threshold.sm) — buy below a floor, sell
  above a ceiling.
* [`examples/momentum.sm`](../examples/momentum.sm) — buy after two up days; sell
  on a profit target or a stop loss. Uses an `event`, history indexing
  (`ticker[-1 day]`) and several guards.
* [`tests/example.sm`](../tests/example.sm) — trailing stop with profit target
  and a heartbeat process.
* [`examples/end_of_day.sm`](../examples/end_of_day.sm) — buy during the day and
  sell before the close, on half days too, with `session`.
* [`examples/rsi_rotation.sm`](../examples/rsi_rotation.sm) — mean reversion
  over several symbols with functions, indicators and a shared map.
* [`examples/trend_rider.sm`](../examples/trend_rider.sm) — trend following with a
  volatility target, a trailing stop and a hard stop; runs in Studio and the C++
  engine. Backtests: [strategies/trend_rider.md](strategies/trend_rider.md).
* [`examples/options.sm`](../examples/options.sm) and
  [`examples/trend_spreads.sm`](../examples/trend_spreads.sm) — options: a call and
  a call spread on two up days, and the trend rider's signal traded with bull call
  spreads (Studio's runtime only). Backtests:
  [strategies/trend_spreads.md](strategies/trend_spreads.md).
* [`examples/ai_news_gate.sm`](../examples/ai_news_gate.sm) — a moving-average
  crossover that asks AI whether to take each trade, with fixed sizing and exits.

The `examples/` strategies come with `.test.json` files and can be opened in
[Strategy Studio](studio.md), which draws the state machine, simulates the
strategy on price data and runs the tests.

## Company financials

`financials(sym, "profit_margin", fallback)` gives a figure from the company's latest
annual report (SEC filings, large US companies, no API key). The figures are
`revenue`, `net_income`, `revenue_growth`, `profit_margin` and `debt_to_equity`;
`0.10` means 10%.

A backtest sees a report only after the day it was filed. The fallback is returned
when there is no figure: a fund, an unknown symbol, or a report older than 18 months.
Paper and live deployments do not load financials yet, so they always get the fallback.
See `examples/quality_growth.sm` for an example.
