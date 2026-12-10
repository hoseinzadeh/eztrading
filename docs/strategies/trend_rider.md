# Trend rider: results on Studio's synthetic data

[`examples/trend_rider.sm`](../../examples/trend_rider.sm) is a long-only trend
follower built to behave sensibly on real prices rather than to score high on one
synthetic pattern. It uses rules that are common in trend following and sizes each
position to a volatility target:

* **Entry.** The close is above its `trend_bars` average (default 50) **and** beats
  the highest close of the `entry_bars` bars before it (default 20). The breakout
  compares with `highest(entry_bars)[-1]`, the previous bars' high, because
  `highest(n)` includes the current bar and a close can never be above it.
* **Size.** The share of capital is `target_vol` (default 25% a year) divided by
  the symbol's volatility over the last `vol_bars` (default 20), capped at
  `max_invest` (default 100%). A symbol that swings 40% a year gets about 62% of
  capital; a quiet one gets all of it.
* **Exits**, whichever comes first: the close falls `stop_atr` (default 4) average
  true ranges below the best close since entry (trailing stop); the close falls
  `max_loss` (default 10%) below the entry price (hard stop); the close falls
  below the trend average.

It decides on a bar's close and trades on the next bar's close. It keeps its own
running capital (`capital`, default $100,000, plus closed-trade profits) instead of
reading the account's cash, so it runs the same in Studio and in the compiled C++
engine, which does not track cash. With several symbols, set `capital` to the
amount each symbol may use. Every entry and exit is written to the log.

## Results

Backtests in Studio's simulator, $100,000 starting cash, default generator
settings (start 100, volatility 1.5% per bar, drift 0.03% per bar, cycle 60 bars,
amplitude 25%). Medians over seeds. "In market" is the share of bars with a
position open; "beat B&H" counts the seeds where the strategy finished above
buy-and-hold.

The defaults were chosen by looking at seeds 1 to 40. **Seeds 41 to 240 were not
looked at while choosing them**, so they are the fair test.

### 250 bars (about a year of daily bars)

| Pattern | Return | Buy and hold | Max drawdown | B&H max drawdown | Fills | In market | Beat B&H |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Random walk | +2.1% | +11.0% | 11.4% | 19.6% | 7.5 | 34% | 73/200 |
| Oscillating (`sine`) | +35.5% | +20.3% | 9.1% | 42.8% | 7.0 | 33% | 200/200 |
| Uptrend | +38.6% | +67.8% | 6.1% | 7.3% | 5.2 | 63% | 3/200 |
| Downtrend | −2.7% | −38.0% | 4.7% | 40.1% | 3.3 | 5% | 200/200 |
| Crash | −9.5% | −21.8% | 18.0% | 41.4% | 6.7 | 25% | 135/200 |

### 1,000 bars (about four years)

| Pattern | Return | Buy and hold | Max drawdown | B&H max drawdown | Fills | In market | Beat B&H |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Random walk | +2.9% | +40.5% | 24.6% | 35.1% | 35.1 | 40% | 58/200 |
| Oscillating (`sine`) | +185.2% | −20.1% | 11.0% | 43.7% | 32.0 | 39% | 200/200 |
| Uptrend | +333.4% | +657.6% | 9.4% | 10.0% | 24.0 | 74% | 0/200 |
| Downtrend | −12.7% | −86.1% | 14.7% | 86.7% | 14.8 | 7% | 200/200 |
| Crash | −4.1% | −1.0% | 31.4% | 51.9% | 34.0 | 38% | 106/200 |

With a fee of 10 basis points per fill the medians move by less than a point at
250 bars (random walk +1.6%, uptrend +37.9%, crash −10.1%) and by a few points at
1,000 bars (random walk −0.8%, uptrend +324.3%, crash −7.3%).

At twice the volatility (3% per bar, 250 bars), the volatility target keeps the
position smaller: random walk +1.6% against +14.4% for buy-and-hold, with a 13.1%
drawdown against 36.9%; crash −5.0% against −19.4%, drawdown 17.2% against 52.8%.

## What this shows, and what it does not

* **It does not beat buy-and-hold on rising data.** Every pattern here except
  Oscillating draws each bar's change independently of the past. On such data no
  rule that reads past prices can predict the next bar, so being out of the market
  part of the time only gives up return. On the random walk it keeps only a small
  part of buy-and-hold's gain, and on the uptrend about half.
* **What it does is limit losses.** It cuts the largest drawdown by 30% to 60%
  on the random walk and crash patterns and by about 90% in a steady fall, where it
  stays out nearly all the time. (The uptrend barely falls, so there is little to
  cut.) Its stops and sizing shrink the damage of the −35% crash day.
* **Oscillating is not a market.** The sine pattern is a fixed cycle, so any trend
  rule profits from it. Its gain here is smaller than the
  [regime switch](regime_switch.md)'s because this strategy is not tuned to the
  cycle, which is the point.
* **The bet it makes** is that real prices trend for months at a time more often
  than a random walk does, and that big falls tend to come in stretches of high
  volatility. These synthetic tests cannot show whether that holds. Real history
  can test it, and even a good result on past prices does not prove an edge for
  the future. Paper-trade it (for example in a brokerage sandbox) before using real
  money.
* **What the simulator leaves out.** Fills are at the bar's close with no slippage
  or spread, and gaps through a stop fill at the next close
  (see [studio.md](../studio.md#what-the-simulator-does-and-does-not-do)).

## Real prices

These results use only Studio's synthetic data: no real price history could be
downloaded where these backtests were run. To test on real history, load daily
bars into Studio (a CSV, or history from a market-data provider), choose the
strategy and press Run backtest, or save the bars as CSV files and run the sweep
on them:

```sh
cargo run -p studio --release --example sweep -- examples/trend_rider.sm \
    --csv spy.csv,orcl.csv,aapl.csv
```

With a year of daily bars, the first 50 bars are a warm-up for the trend average,
so the strategy cannot enter before then. Use several symbols and several years,
including at least one long fall, before drawing any conclusion.

## Reproduce

From the repository root:

```sh
# Every pattern, held-out seeds 41-240
cargo run -p studio --release --example sweep -- examples/trend_rider.sm --seeds 41-240
cargo run -p studio --release --example sweep -- examples/trend_rider.sm --seeds 41-240 --bars 1000

# With a 10 bps fee per fill, and at 3% volatility per bar
cargo run -p studio --release --example sweep -- examples/trend_rider.sm --seeds 41-240 --fee-bps 10
cargo run -p studio --release --example sweep -- examples/trend_rider.sm --seeds 41-240 --vol 0.03 \
    --kinds random_walk,crash

# Other settings, for example a slower trend and a tighter stop
cargo run -p studio --release --example sweep -- examples/trend_rider.sm --seeds 41-240 \
    --params '{"trend_bars":100,"stop_atr":3}'
```

The compiled engine makes the same trades as Studio on the same prices; the
parity test `trend_rider_trades_the_same` in `core/transpiler/tests/parity.rs`
checks it (`cargo test -p compile --test parity`).

In Studio: copy `examples/trend_rider.sm` into your workspace folder and open it,
leave Equities empty (it then trades every symbol in the data), choose your data
and press Run backtest.
