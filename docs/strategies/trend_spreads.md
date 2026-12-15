# Trend call spreads: results on Studio's synthetic data

[`examples/trend_spreads.sm`](../../examples/trend_spreads.sm) trades the
[trend rider's](trend_rider.md) entry signal with a **bull call debit spread**
instead of shares, so the most any one trade can lose is what it paid.

* **Entry.** The close is above its `trend_bars` average (default 50) **and** beats
  the highest close of the `entry_bars` bars before it (default 20).
* **The trade.** Buy the call nearest the price and sell the call about
  `spread_width` (default 5%) higher, both about `days_out` (default 45 days) from
  expiry, as one order. The number of spreads is the most whose cost stays within
  `risk` (default 5%) of the running capital.
* **Exits**, whichever comes first: the spread is worth `take_profit` (default
  80%) of its width, which is the most it can ever be worth; it lost `stop_loss`
  (default 50%) of what it cost; the close falls below the trend average;
  `exit_days` (default 10) or fewer days are left to expiry.
* **Roll.** After a close, if the close is still above the trend average and the
  stop loss did not fire, it opens a new spread at the new price straight away.
  Otherwise it waits for the next breakout.

It is bullish only and long only: a spread is bought, and the sold call is always
covered by the bought one. It keeps its own running capital (`capital`, default
$100,000, plus closed-trade profits) and writes every entry and exit to the log.
Options run in **Studio's runtime only**, not in the compiled C++ engine.

## How options are priced in these backtests

There is no real option data here. Studio's simulated account lists contracts the
way US equity options are listed (Friday expiries, strike steps by price) and
prices every one with the **Black-Scholes model** on the symbol's recent realised
volatility (30 bars), with a 4% rate. See
[brokers.md](../brokers.md#how-a-simulated-account-lists-and-prices-options).
That is kinder to an option buyer than a real market in three ways:

1. **No bid/ask spread.** Every contract fills at the model price. Real option
   spreads cost from about 1% of the premium on the busiest contracts to 10% or
   more on thin ones, on every leg, both ways.
2. **No volatility premium.** Real options usually trade at an implied
   volatility above the volatility that follows, which makes buying them dearer.
   Here they are priced at exactly the volatility just seen.
3. **Smooth prices.** The synthetic series have no gaps, earnings or news jumps.

The two cost checks below put a number on the first two.

## Results

Backtests in Studio's simulator, $100,000 starting cash, default generator
settings (start 100, volatility 1.5% per bar, so about 24% a year, drift 0.03% per
bar, cycle 60 bars, amplitude 25%). Seeds 1 to 100, medians. The defaults were
set before any backtest and **not tuned** on these results. "Fills" counts each
leg, so one spread opened and closed is four fills. "In market" is the share of
bars with a spread open; "beat B&H" counts the seeds that finished above
buy-and-hold, which has all its cash in the shares the whole time.

### 250 bars (about a year of daily bars)

| Pattern | Spreads | Trend rider (shares) | Buy and hold | Spreads max DD | B&H max DD | In market | Beat B&H |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Random walk | +0.6% | +1.6% | +11.6% | 6.3% | 20.5% | 36% | 30/100 |
| Oscillating (`sine`) | +9.3% | +35.0% | +20.1% | 4.2% | 42.8% | 31% | 0/100 |
| Uptrend | +26.4% | +38.5% | +68.4% | 5.5% | 7.5% | 59% | 0/100 |
| Downtrend | −2.0% | −2.2% | −37.8% | 3.4% | 40.1% | 6% | 100/100 |
| Crash | −0.8% | −11.0% | −21.4% | 7.1% | 43.0% | 26% | 92/100 |

### 1,000 bars (about four years)

| Pattern | Spreads | Trend rider (shares) | Buy and hold | Spreads max DD | B&H max DD | In market | Beat B&H |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Random walk | +4.5% | +4.4% | +40.8% | 14.5% | 35.5% | 42% | 29/100 |
| Oscillating (`sine`) | +28.1% | +180.5% | −20.2% | 5.0% | 43.7% | 36% | 100/100 |
| Uptrend | +190.9% | +333.7% | +658.5% | 8.0% | 10.4% | 71% | 0/100 |
| Downtrend | −11.4% | −12.8% | −86.1% | 13.0% | 86.7% | 7% | 100/100 |
| Crash | +3.0% | −4.2% | −0.8% | 15.0% | 52.1% | 40% | 54/100 |

### What costs do to it (median return)

| Pattern, bars | Model prices | 1% of premium per leg, each way | Options priced at 35% volatility |
| --- | ---: | ---: | ---: |
| Random walk, 250 | +0.6% | −1.5% | +0.7% |
| Uptrend, 250 | +26.4% | +23.9% | +16.9% |
| Random walk, 1,000 | +4.5% | −5.8% | +5.7% |
| Oscillating, 1,000 | +28.1% | −1.9% | +25.6% |
| Uptrend, 1,000 | +190.9% | +172.4% | +99.2% |
| Crash, 1,000 | +3.0% | −5.9% | +2.4% |

The middle column uses `--fee-bps 100` as a stand-in for crossing the bid/ask
spread. At 3% per leg (`--fee-bps 300`, 20 seeds) the 500-bar random walk falls to about
−13% and the oscillating series to about −27%. The last column prices options at
a fixed 35% while the prices move about 24% a year, a rough stand-in for the
volatility premium.

## What this says

* **It risks little and earns little.** With 5% of capital per trade its largest
  drawdown is a fraction of buy-and-hold's, and it loses little in falls. It
  also captures only a part of rises, because the sold call caps each trade at
  the spread's width and only 5% of capital is at work.
* **On a random walk it is close to break-even before costs** and negative after
  realistic ones. A trend signal does not predict prices, and trading options
  more often than shares makes costs matter more: one round trip is four fills.
* **The oscillating series flatters it**, as it does the trend rider: the
  generator's smooth 60-bar cycle is an artifact, not a market pattern.
* **Leverage changes the size, not the edge.** In a 20-seed, 500-bar check,
  `risk` 0.10 about doubled the drawdowns and more than doubled the uptrend result;
  at 0.20 the uptrend median was about +500% and the random-walk drawdown about
  39%. The random-walk median stayed near zero or below (+0.4%, −0.5%, −6.2% at
  0.05, 0.10 and 0.20).

Nothing here shows the strategy would make money on real prices. The next step
is to run it on a Tradier sandbox account, where real option quotes, with real
bid/ask spreads, decide every fill.

## Reproduce

```sh
cargo run -p studio --release --example sweep -- examples/trend_spreads.sm --seeds 1-100 --bars 1000
# costs and volatility premium
cargo run -p studio --release --example sweep -- examples/trend_spreads.sm --seeds 1-100 --bars 1000 --fee-bps 100
cargo run -p studio --release --example sweep -- examples/trend_spreads.sm --seeds 1-100 --bars 1000 --options '{"volatility": 0.35}'
# more capital per trade
cargo run -p studio --release --example sweep -- examples/trend_spreads.sm --seeds 1-20 --bars 500 --params '{"risk": 0.2}'
```

`--options` takes any of the simulated account's option settings (see
[brokers.md](../brokers.md#how-a-simulated-account-lists-and-prices-options)).
In Studio, the same settings go under `options` in a backtest's config or a
`.test.json` test.
