# SML in five minutes

SML is the small language that eztrading strategies are written in. This page is
all a person needs to read a strategy, and all an AI agent needs to write one. To
use it with an agent, give it this one file. The full list of features is in the
[language reference](sml-language.md).

## The idea

A strategy is a set of **states** and the **conditions** that move it from one to
the next. This one buys below $10 and sells above $15:

```mermaid
stateDiagram-v2
    [*] --> WAIT
    WAIT --> BUY: price < 10
    BUY --> HOLD: buys
    HOLD --> SELL: price > 15
    SELL --> WAIT: sells
```

In SML, each arrow is a `goto`:

```sml
state WAIT: goto BUY on Tickers[sym] < 10;
state BUY:  goto HOLD { pos = account.buy(sym, 5); }
state HOLD: goto SELL on Tickers[sym] > 15;
state SELL: goto WAIT { pos = account.sell(sym, pos.shares); }
```

Read a line as: *in this state, do what is in `{ }`, then go to that state when the
condition after `on` is true.* With no `on`, it always goes.

## A complete strategy

Copy this and change it. It buys when a fast average rises above a slow one, and
sells at a profit target, at a stop loss, or when the averages cross back.

```sml
use std::*;

machine TrendWithStops {
    // Settings a person can change without touching the code.
    param equities: Vec<Symbol> as "Symbols";
    param account: Account = SandBox as "Brokerage account";
    param invest: float = 1000.0 as "Money per trade";
    param fast: int = 10 as "Fast average (bars)";
    param slow: int = 30 as "Slow average (bars)";
    param target: float = 0.10 as "Profit target";
    param stop: float = 0.05 as "Stop loss";

    // One copy of the process for each symbol, starting in FLAT.
    init { launch (trade(sym), FLAT) for sym in equities; }

    process trade(sym: Symbol) every 1 day {
        let pos: Position;           // kept from one wake-up to the next
        let entry: float;

        listen Tickers[sym];         // also wake up when the price changes

        state FLAT:
            goto BUY on crosses_above(Tickers[sym].sma(fast), Tickers[sym].sma(slow));

        state BUY: goto LONG {
            entry = Tickers[sym].close;
            pos = account.buy(sym, invest / entry);      // shares, not money
        }

        state LONG:                                      // the first true line wins
            goto SELL on Tickers[sym] <= entry * (1 - stop),
            goto SELL on Tickers[sym] >= entry * (1 + target),
            goto SELL on crosses_below(Tickers[sym].sma(fast), Tickers[sym].sma(slow));

        state SELL: goto FLAT { pos = account.sell(sym, pos.shares); }
    }
}
```

## Four rules that explain everything

1. **A process sleeps until it is woken**, by `every ...` or by a price it
   `listen`s to. Give it at least one of the two.
2. **On each wake-up it runs only its current state:** first the `{ }` block, then
   the `goto`s from top to bottom. The first one that is true moves it.
3. **The new state runs on the next wake-up**, not right away. A signal on one bar
   buys on the next. To act on the same bar, write `now` after the state's name:

   ```sml
   state FLAT: goto BUY now on Tickers[sym] < floor;
   ```

   `BUY` then runs at once, on the same prices. Each state runs at most once per
   wake-up, so states that send each other on with `now` cannot go round for ever.
4. **The `{ }` block runs on every wake-up spent in that state.** Put an order in a
   state of its own whose `goto` has no `on`, as `BUY` and `SELL` do above.
   Otherwise the order repeats on every bar. Or put it in `on enter { }`, which runs
   once each time the state is entered:

   ```sml
   state LONG: goto SELL on Tickers[sym] >= entry * 1.02 {
       on enter {
           entry = Tickers[sym].close;
           pos = account.buy(sym, floor(invest / entry));
       }
   }
   ```

   `on enter` comes first in the block. A `goto` to the same state enters it again.

## Cheat sheet

`T` is short for `Tickers[sym]` in this table only. Write it out in a strategy.

| You want | Write |
| --- | --- |
| The price now | `T.close`, or just `T` in a comparison |
| The price one bar ago, three bars ago | `T[-1].close`, `T[-3].close` |
| Averages | `T.sma(20)`, `T.ema(20)` |
| RSI, ATR, standard deviation | `T.rsi(14)`, `T.atr(14)`, `T.stddev(20)` |
| Highest and lowest of N bars | `T.highest(20)`, `T.lowest(20)` |
| An indicator one bar ago | `T.highest(20)[-1]` |
| Change over the last bar, in percent | `T.pct_change(1)` |
| One line crossing another | `crosses_above(a, b)`, `crosses_below(a, b)` |
| Buy an amount of money | `pos = account.buy(sym, invest / T.close);` |
| Whole days in a bar count | `let day = div(bar, bars_per_day);` and `let into_day = bar % bars_per_day;` (`/` keeps the fraction) |
| Buy whole shares only | `pos = account.buy(sym, floor(invest / T.close));` |
| Sell everything held | `pos = account.sell(sym, pos.shares);` |
| Say why, to see totals per reason | `pos = account.sell(sym, pos.shares, "stop loss");` |
| Buy with a limit order (Studio only) | `let o = account.buy_limit(sym, 5, T.close * 0.98);` |
| Sell short (Studio's simulated account only) | `pos = account.short(sym, 5);` |
| Act once on entering a state | `state LONG: goto SELL on ... { on enter { pos = account.buy(sym, 5); } }` |
| Act on the bar of the signal, not the next | `state FLAT: goto BUY now on ...;` |
| Remember a value | `let entry: float;` next to `listen`, outside the states |
| A setting | `param stop: float = 0.05 as "Stop loss";` |
| How often to wake | `every 5 min`, `every 1 day`, `every day at 09:30` |
| Minutes since the market opened, and until it closes | `session.minute`, `session.minutes_left` |
| A helper | `fn half(x: float) -> float { return x / 2; }` |
| Print to the log | `printf("%s at %.2f\n", sym, T.close);` |

Combine conditions with `&&` (and), `||` (or) and `!` (not).

An indicator has no value until it has enough bars. A condition that reads it is
simply false until then, so no extra check is needed.

## Mistakes to avoid

| Mistake | What happens | Do this |
| --- | --- | --- |
| `account.buy(sym, 1000)` to spend $1,000 | It buys 1,000 **shares** | Divide by the price |
| `let day = bar / bars_per_day;` for a day number | `/` keeps the fraction, so 389 / 390 is 0.9974 (see below) | `div(bar, bars_per_day)` |
| An order in a state whose `goto` has an `on` | It orders again on every bar | Give the order its own state, or put it in `on enter { }` |
| No `every` and no `listen` | It never wakes up on a cluster | Add one |
| A made-up field or function, such as `T.macd()` or `T.time` | Studio and the connector report it with its line. The compiler alone **accepts** it, and the run stops with an error when it gets there | Use only what this page or the reference lists, and check with Studio |
| A variable called `top`, `ref`, `event`, `signal`, `on` or `every` | `... is a reserved word` | Use `top_price`, `trigger` and so on |
| The words `and`, `or`, `not` | A syntax error | Use the symbols shown under the cheat sheet |
| `5%` | A syntax error | `0.05` |
| A missing `;` | A syntax error, often reported just after the spot | End every statement with `;` |

### Dividing whole numbers

`/` always gives the exact quotient, also when both sides are whole numbers.
Code that expects whole days goes wrong without an error:

```sml
let bar_day = bar / bars_per_day;            // 389 / 390 = 0.9974
let into_day = bar - bar_day * bars_per_day; // always 0
```

* `div(a, b)` divides whole numbers and drops the rest: `div(389, 390)` is `0`,
  `div(7, 2)` is `3` and `div(-7, 2)` is `-3` (toward zero).
* `a % b` is what is left over: `389 % 390` is `389`, `-7 % 2` is `-1`.
* `floor(a / b)` rounds down: `floor(7 / 2)` is `3`, `floor(-7 / 2)` is `-4`.

So the lines above are `let bar_day = div(bar, bars_per_day);` and
`let into_day = bar % bars_per_day;`. The checker warns when the result of
dividing two whole numbers is stored as it is. If you do want the fraction, say
so: `let share: float = wins / trades;`.

## Check it, then test it

The compiler finds syntax errors and states that don't exist. Studio's check (the
page, the `check_strategy` tool and `--check` below) also finds misspelt fields and
methods of a price, the account, a position or an order: `clsoe`: did you mean
`close`? Neither finds a strategy that never trades, so **always run a test too**.

A test is a list of prices and what should happen. This one belongs to the
strategy above. In a workspace it is saved beside it, as `NAME.test.json`:

```json
{
  "tests": [
    {
      "name": "buys the crossover and takes profit",
      "prices": [10, 9, 8, 7, 8, 10, 11, 12.5, 13],
      "params": { "fast": 2, "slow": 3 },
      "expect": {
        "trades": [
          { "bar": 6, "side": "buy", "price": 11 },
          { "bar": 8, "side": "sell", "price": 13 }
        ],
        "final_shares": 0
      }
    },
    {
      "name": "sells at the stop loss",
      "prices": [10, 9, 8, 7, 8, 10, 11, 10, 9.5],
      "params": { "fast": 2, "slow": 3 },
      "expect": {
        "trades": [
          { "bar": 6, "side": "buy", "price": 11 },
          { "bar": 8, "side": "sell", "price": 9.5 }
        ]
      }
    },
    {
      "name": "stays out while the price falls",
      "prices": [15, 14, 13, 12, 11, 10, 9],
      "params": { "fast": 2, "slow": 3 },
      "expect": { "max_trades": 0 }
    }
  ]
}
```

Bars count from 0 and the test symbol is `TEST`. The buy is on bar 6 because the
averages cross on bar 5 (rule 3).

### Prices or whole bars

`prices` are closing prices, one per bar. Each becomes a bar that **opens at the
close before it** (the first opens at its own close), with the higher of the two
as its high, the lower as its low and no volume. A bar lasts a day, from
2024-01-01 on, unless the test has a `bar_size`. So nothing in between is
tested: no high above both closes, no gap at the open, no time of day.

Where that matters (limit and stop orders, indicators that read the high or low,
short bars), give `bars` in place of `prices`:

```json
{
  "tests": [
    {
      "name": "the last two minutes of the day",
      "bar_size": "1min",
      "bars": [
        { "time": "2026-12-14T20:58:00Z", "open": 100, "high": 101, "low": 100, "close": 101 },
        { "time": "2026-12-14T20:59:00Z", "open": 101, "high": 101, "low": 98.5, "close": 99, "volume": 1200 }
      ],
      "fee_bps": 1,
      "slippage_bps": 5,
      "expect": { "max_trades": 0 }
    }
  ]
}
```

* `time` is when the bar starts, with its zone: `Z` for UTC or an offset such as
  `2026-12-14T15:58:00-05:00`. Daily bars can use a date, `2026-12-14`.
* `bar_size` is `30s`, `1min`, `5min`, `1h`, `1day` and so on, a day if left out.
  Gaps between bars are fine (nights, weekends, a missing bar).
* A test has either `prices` or `bars`. Bars that cannot be (a high below the
  close, a time that is not later than the one before) are an error.
* `fee_bps` and `slippage_bps` charge trading costs, in hundredths of a percent
  of each order's value. Both are 0 if left out. Slippage moves the fill price.
* `"fill": "next_open"` fills market orders at the open of the next bar instead of
  the close the strategy has just read (`"same_close"`, used if left out). It needs
  `bars` to mean much: with `prices` every bar opens at the close before it. An order
  of the last bar then has nothing to fill at; `"unfilled": 1` in `expect` checks that.

### Tests of a strategy that reads `session`

`session` tells a strategy where it is in the trading day
([all its values](sml-language.md#the-trading-session)). A test gives the hours itself, in
`calendar`, and needs `bars`, because closes alone have no dates:

```json
"calendar": {
  "time_zone": "America/New_York",
  "hours": ["Mon-Fri 09:30-16:00"],
  "closed": ["2026-11-26"],
  "special": ["2026-11-27 09:30-13:00"]
}
```

[`examples/end_of_day.sm`](../examples/end_of_day.sm) sells before the close, and
[its tests](../examples/end_of_day.test.json) include a half day.

* **In [Strategy Studio](studio.md):** errors show as you type. **Run tests**
  runs the tests, and **Backtest** tries the strategy on real or made-up prices.
* **From a terminal**, at the top of this repository:

  ```sh
  cargo build --workspace                               # once
  cargo run -q -p agent -- check my_strategy.sm         # syntax and states, with the compiler
  cargo run -q -p studio -- --check my_strategy.sm      # misspelt names and other mistakes
  ```

  To run tests without the page, start a Studio for scripts in one terminal:

  ```sh
  cargo run -q -p studio -- --no-login --port 8787
  ```

  and send it both files from another:

  ```sh
  jq -n --rawfile source my_strategy.sm --rawfile tests my_strategy.test.json \
    '{source: $source, tests: $tests}' |
    curl -s http://127.0.0.1:8787/api/test -H 'content-type: application/json' -d @-
  ```

  `"failed": 0` means every test passed. If not, `failures` and `error` say what
  differed.

## If you are an AI agent

1. Start from the complete strategy above and change as little as you need to.
2. Use only functions listed on this page or in the
   [reference](sml-language.md). If something isn't there, say so. Don't invent it.
3. Make amounts, thresholds and periods `param`s with sensible defaults, and leave
   the account on `SandBox`, which trades no real money.
4. Check, read the first error, fix it, and check again until it passes.
5. Write at least three tests: one that trades and wins, one that hits the stop, and
   one that must not trade. Run them.
6. Tell the person in plain words when it buys, when it sells, how much it can lose
   in one trade, and that a price gap can jump past a stop. Never promise a profit.

If you can't run anything, say that the strategy is unchecked, and ask the person to
paste it into Studio and send you back what it says.
