# Regime switch: results on Studio's synthetic data

[`examples/regime_switch.sm`](../../examples/regime_switch.sm) is a long-only
strategy that combines two rules on log prices:

* **Short-term slope.** A least-squares line through the last `cycle_bars`
  closes (default 6). A positive slope means the price is turning up.
* **Regime.** A t-statistic of the log returns over `regime_bars` (default 60):
  the total log return divided by its noise. Above `trend_t` (default 1.0) it
  treats the market as trending up and holds; below `-trend_t` it treats it as
  trending down and stays in cash; in between it holds only while the
  short-term slope is positive.

It decides on a bar's close and trades on the next bar's close, so it never uses
a price it could not have seen. It needs the Studio library from PR #8
(functions, `bar_index()`, `ln`, `clamp`), so it runs in Studio, not yet in the
C++ runtime.

## Results

Backtests in Studio's simulator, 250 daily bars, $100,000 starting cash, all
cash invested on each entry, default generator settings (start 100, volatility
1.5% per bar, drift 0.03% per bar, cycle 60 bars, amplitude 25%). Medians over
seeds; "beat B&H" counts the seeds where the strategy finished above
buy-and-hold.

The defaults were chosen by looking at seeds 1 to 40. **Seeds 41 to 240 were
not looked at while choosing them**, so they are the fair test:

| Pattern | Return (median) | Buy and hold (median) | Max drawdown (median) | Fills per run | Beat B&H |
| --- | ---: | ---: | ---: | ---: | ---: |
| Oscillating (`sine`) | **+505.5%** | +20.3% | 6.3% | 10.8 | 200/200 |
| Random walk | +6.8% | +11.0% | 14.1% | 33.0 | 80/200 |
| Uptrend | +54.2% | +67.8% | 6.8% | 17.3 | 12/200 |
| Downtrend | −7.4% | −38.0% | 9.5% | 18.7 | 199/200 |
| Crash | −10.0% | −21.8% | 31.5% | 32.5 | 130/200 |

With a fee of 10 basis points per fill the picture is the same (Oscillating
+499%, random walk +3.0%, uptrend +51.4%, downtrend −9.0%, crash −12.8%), because
it trades only 10 to 35 times in 250 bars.

Studio's default data (seed 7) gives, for a quick check in the browser:
Oscillating **+514.1%** vs +16.5% buy-and-hold (max drawdown 5.2%, 11 fills);
random walk +9.5% vs −3.4%; uptrend +46.9% vs +53.0%; downtrend +3.2% vs
−43.5%; crash +9.7% vs −31.9%.

### Other cycle lengths

The regime test should span about one full cycle. With the default 60-bar test
(100 held-out seeds each):

| Cycle length | Default `regime_bars` = 60 | `regime_bars` = cycle length | Buy and hold |
| --- | ---: | ---: | ---: |
| 30 bars | +1,387% | +1,309% | +23.8% |
| 90 bars | −10.4% | +167.6% | −24.8% |
| 120 bars | +48.1% | +153.6% | +11.4% |

So when you change "Cycle (bars)" in Studio, set "Bars in the trend test" to the
same number.

## Where the return comes from, and what it means

Read the high number for what it is.

* **Oscillating is not a market.** Studio's `sine` pattern is a fixed sine wave
  with independent noise added to each bar. The noise does not accumulate, so
  the cycle never drifts, and once the six-bar slope turns up, the price will
  very likely keep rising for the rest of the half cycle. That makes it highly
  predictable, and nearly all of the +500% comes from it. Real prices have no
  fixed cycle, so this result says the logic catches cycles when they exist,
  not that it will make 500% anywhere.
* **Random walk has nothing to find.** Each bar's change there is independent
  of the past, so no strategy that only reads past prices can beat buy-and-hold
  on average; in-and-out trading only lowers the time invested. The strategy
  roughly halves exposure and ends a little behind buy-and-hold on most seeds.
  Any strategy that shows a large gain on a random walk got it from luck on
  that seed.
* **Trends and crashes.** It keeps most of a steady rise (it is out at the
  start until the trend test has enough history, and on some dips), and it
  avoids most of a steady fall. The crash pattern is a random walk with a single
  −35% day at 60% of the run; the strategy holds about half the time, so
  whether it takes the hit depends on the seed, and its median loss is about
  half of buy-and-hold's.
* **What the simulator leaves out.** Fills are at the bar's close with no
  slippage or spread (see [studio.md](../studio.md#what-the-simulator-does-and-does-not-do)).

## Reproduce

From the repository root, on this branch:

```sh
# Every pattern, held-out seeds 41-240, in the same simulator as Studio's Backtest tab
cargo run -p studio --release --example sweep -- examples/regime_switch.sm \
    --seeds 41-240

# Same, with a 10 bps fee per fill
cargo run -p studio --release --example sweep -- examples/regime_switch.sm \
    --seeds 41-240 --fee-bps 10

# Other cycle lengths
cargo run -p studio --release --example sweep -- examples/regime_switch.sm \
    --params '{"regime_bars":90}' --kinds sine --period 90 --seeds 41-140

# One line per run
cargo run -p studio --release --example sweep -- examples/regime_switch.sm \
    --seeds 7 --detail
```

In Studio: copy `examples/regime_switch.sm` into your workspace folder and open
it, leave Equities empty (it then trades every symbol in the data), choose
Prices *Made-up prices*, Pattern *Up and down* (seed 7, the default), and press Run backtest.

`core/studio/examples/sweep.rs` runs any strategy this way; its options are
listed at the top of the file.
