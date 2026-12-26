# Deploying and monitoring strategies (paper trading)

Strategy Studio can **deploy** a strategy: run it continuously on the server
against a price feed, keep it running when you close the browser, and let you
watch, manage and audit it from the **Live** tab.

![The Live dashboard](img/studio-live.png)

> **By default this is paper trading.** Orders are simulated against the feed at
> the latest price with a simulated cash balance. A deployment can instead send
> its orders to a brokerage connection; see [brokers.md](brokers.md) for that and
> for its safety limits. The strategy runs in Studio's
> preview simulator (see [studio.md](studio.md#what-the-simulator-does-and-does-not-do)),
> not in the C++ runtime or the `srvman`/`jobsrv` servers: deployments are not
> connected to them yet.

## Deploy

Open a strategy in the editor and press **⬆ Deploy**. The dialog asks for:

![The Deploy dialog](img/studio-deploy.png)

| Section | What you choose |
| --- | --- |
| Name | A label |
| Prices | Made-up live prices, real prices, prices from the brokerage account, or a replay of a history (below) |
| Orders go to | A practice account (no real money), or a brokerage account you connected |
| Starting cash, stop at drop | The practice account's cash, and the **max drawdown %** at which everything is sold and the deployment pauses |
| Strategy settings (folded) | The strategy's `param`s |
| More options (folded) | Whether it starts running or waits paused, **max position value**, fee and slippage (left empty, those of **Settings → Simulated trading costs**), speed, market time per bar, and the shape of made-up prices |
| Market time per bar (More options) | What one bar means to the strategy, so `every 5 min` / `every 1 day` map to a number of bars exactly as in a backtest (live quotes use the poll interval; streams use real time) |

The deployment gets a snapshot of the editor's current text (unsaved changes
included), so later edits do not affect it. To change a deployment, deploy the
new version and stop the old one. Deploying is refused with the reason if the
strategy has a syntax error or an analysis error (for example a `goto` to a state
that does not exist).

### Feeds

| Feed | Behaviour |
| --- | --- |
| **Made-up live prices** | An endless synthetic stream (random walk, oscillating, trends, crash), one bar per interval. Deterministic for a seed, so it can be resumed exactly after a restart. |
| **Replay** | Plays a generated or pasted CSV history one bar per interval, then the deployment is *finished*. The quickest way to watch a strategy live through a past market. |
| **Real prices** | Prices from a provider set up under **Settings → Market data** (none are built in; add any API with a mapping, or import one, see [data-providers.md](data-providers.md)). Every `interval_secs` (5 s to 24 h) it either polls the latest quote of each symbol (one bar per poll, open = high = low = close) or, with a bar size (`1min`, `5min`, `1h`, `1day`…), applies each newly finished bar once. Keys are never stored with the deployment or sent to the browser, and are stripped from error messages. Deployments saved with the older `twelve_data` feed load as quotes from a provider you added under the name `twelvedata`. |

| **Stream (each price as it arrives)** | Offered for a provider whose mapping has a `stream` section. Prices are pushed over the provider's WebSocket and each one wakes the strategy straight away (one step per price, open = high = low = close, labelled to the millisecond). See *Reacting to each price* below. |

### Reacting to each price

With a stream feed the deployment runs on the wall clock instead of a bar
count:

* A process that `listen`s to a symbol wakes on every new price of it.
* A timed process (`every 50 ms`, `every 2 s`, `every 5 min`…) wakes when that
  much real time has passed, between prices too. Wake-ups missed while the
  server was busy are not repeated; the next one is scheduled from the
  original start, so the cadence does not drift.
* **Minimum time between steps** (`min_step_ms`, default 0): when prices
  arrive faster than this, the ones in between are merged and the strategy
  sees the latest. Use it to cap how often a fast symbol wakes a strategy.
* **Reconnect delay** (`reconnect_ms`, default 1000, 10 ms to 10 min): a
  dropped stream is logged in the activity feed and reopened after this wait.
* Both are set per deployment in the Deploy dialog. The provider's stream
  address, subscription message and field mapping live in its market-data
  mapping ([data-providers.md](data-providers.md)).

Each step's arrival time is recorded, so a restart replays the same steps at
the same times and the state comes back exactly, as for other feeds.

The deployment's detail shows how fast it reacts: the time from a price
arriving to the strategy waking (median and 99th percentile over the last
4,096 steps), and to the end of the step. The tests use a local WebSocket
stand-in, with no keys or network: on a developer machine 300 prices sent 2 ms
apart woke the strategy within 0.06 ms at the median and 0.5 ms at the 99th
percentile (`cargo test -p studio live::push -- --nocapture` prints the
figures). Backtests and replays are unchanged and stay deterministic bar by
bar.

Every step counts toward the 100,000-step limit below, so a stream on a busy
symbol can reach it within hours; a minimum time between steps slows that.

Providers are covered by tests against local stand-ins for their APIs; **they
have not been exercised against the real services**. Market hours,
rate limits and missed polls are not handled specially: a failed poll is logged
and retried on the next interval, and after 10 failures in a row the deployment
pauses itself.

### Paper runs

A deployment with `"paper": true` only trades practice money: the simulated account or a
sandbox (paper) brokerage connection; a real-money connection is refused for orders and prices.
`"warmup_bars": n` starts it with the last `n` finished bars from its market-data feed, so a
strategy that needs history acts on its first live bar. Every bar's results are saved in the
database and shown in the Paper tab (`GET /api/paper`, `GET /api/paper/{id}`,
`DELETE /api/paper/{id}`). Start Studio with `--paper-only` to make every deployment a paper
run. See [paper-trading.md](paper-trading.md).

## Monitor

Select a deployment in the list (status, return, equity, sparkline and the state
of each process at a glance). The detail view shows:

* **KPIs**: equity, return against buy-and-hold, current and maximum drawdown,
  realised and unrealised P&L, cash, fills (and win rate), time invested, bars
  processed.
* **Charts**: price with buy/sell markers, a **state timeline** per process,
  equity against buy-and-hold, drawdown. They update every second.
* **Positions** (size, average cost, last price, value, unrealised P&L) and
  **processes** (current state, how often each wakes).
* **Activity**: the audit trail, newest first, filterable. Every fill, every
  state transition, anything the strategy `printf`s, risk-limit actions,
  warnings (such as cash running out), feed errors, and every control action
  (deployed, started, paused, resumed, flattened, limits changed, stopped,
  restored after a restart).
* **Trades**: every fill with its P&L.

### Trading costs

A bot's market orders fill at the latest price, plus slippage. The choice between the same close and
the next open is for [backtests](studio.md#when-orders-fill) only.

A bot on a practice account pays the fee and slippage it was started with, on every fill, exactly
like a backtest with the same prices and costs. They are saved with the bot, so a restart gives the
same fills, and changing the default in Settings changes only bots started later. The page of a bot
shows what trading has cost and the return before those costs. Bots started before slippage could be
set have none and stay as they were. At a brokerage nothing is added: its fills and fees are taken as
it reports them.

## Manage

| Action | Effect |
| --- | --- |
| **Pause** / **Resume** | Stops/restarts the clock. The bar being fetched at that moment is still processed. Pausing a brokerage deployment cancels its working orders. |
| **Flatten** | Sells every open position at the latest price; the strategy keeps running (and may open new positions). |
| **Stop…** | Final. Working orders at the brokerage are cancelled first. Choose to close positions first or leave them open in the record. A stopped deployment cannot be resumed; deploy it again. |
| **Limits** | Change the drawdown and position limits while running. |
| **Open source** | Loads the deployed snapshot into the editor (as an unsaved buffer). |
| **Delete** | Removes a finished deployment and its history from the server. |

Statuses: **running**, **paused** (by you, by the drawdown limit, or after
repeated feed failures; the reason is shown), **stopped** (by you),
**finished** (a replay reached its end, or the 100,000-bar limit), **error** (the
strategy failed at run time; the message and line are shown). Stopped, finished
and error are final.

### Risk limits

* **Max drawdown %**: when the equity falls this far below its peak, the
  deployment closes all positions and pauses, and says so in the activity log. It
  triggers once per breach (it re-arms when the drawdown is back under the
  limit), so resuming while still below the limit does not loop.
* **Max position value**: a buy that would take a position above this value is
  reduced to fit, and the reduction is logged.

These are enforced by the engine on every bar. For a deployment that trades
through a brokerage there are further limits enforced outside the strategy
(order value, position value, order count, kill switch); see
[brokers.md](brokers.md#safety).

## Persistence and recovery

Each deployment lives in `<workspace>/.live/<id>/`:

| File | Content |
| --- | --- |
| `deployment.json` | Configuration, the strategy snapshot and the current status |
| `log.jsonl` | Append-only: every bar or streamed price delivered (with its arrival time) and every manual command that affects the engine (flatten, position-limit change), in order |
| `events.jsonl` | The activity log |

The engine is deterministic, so after a restart each deployment is **rebuilt by
replaying `log.jsonl`**: positions, cash, equity and process states come back
exactly (this is tested bit for bit), and a deployment that was running simply
continues. Paused and final deployments stay as they were; if a feed cannot be
reopened (for example the provider's key is gone), the deployment comes back
paused with the reason. A write cut off by a crash leaves at most one torn last
line, which is ignored. The restart is recorded in the activity log.

What recovery cannot do: bars that a live-quote feed would have delivered while
the server was down are gone, so the strategy sees consecutive polls across the
gap.

A lock file keeps two Studio servers from running the same workspace's
deployments.

## Notifications

Each account can be told about its own deployments by email, SMS, push, chat or webhook
(**Settings → Notifications**): see [deploy.md](deploy.md#notifications).

## Limits

At most 50 deployments (10 running at once), 20 symbols per feed, and 100,000
bars per deployment (after which it finishes). Each deployment runs in its own
thread. Events beyond the newest 20,000 stay in `events.jsonl` but drop out of
memory.

## HTTP API

| Endpoint | Purpose |
| --- | --- |
| `GET /api/live` | All deployments (summaries, each with its trading `costs`), the server's limits and the default costs (`simulated_costs`) |
| `POST /api/live` | Deploy (`name`, `source`, `strategy_file?`, `machine?`, `params`, `feed`, `bar_seconds?`, `initial_cash`, `fee_bps?`, `slippage_bps?`, `max_position_value?`, `max_drawdown_pct?`, `start`) |
| `GET /api/live/{id}?bars_from=&trades_from=&after_seq=&tail=` | Detail. The cursors return only what is new, which is how the UI polls once a second. |
| `POST /api/live/{id}/{pause,resume,stop,flatten,cancel-orders}` | Control (`stop` takes `{"flatten": true}`) |
| `POST /api/live` with `execution` | Trade through a brokerage connection instead of the simulated account ([brokers.md](brokers.md#api)) |
| `PUT /api/live/{id}/limits` | Set `max_drawdown_pct` / `max_position_value` (`null` removes a limit; omit to leave it) |
| `GET /api/live/{id}/source` | The deployed snapshot |
| `DELETE /api/live/{id}` | Delete a final deployment |

Writes must be `application/json` and, if the browser sends an `Origin`, it must
be one of Studio's own. Together with the `Host` allow-list this stops other web
pages from controlling your deployments (see [studio.md](studio.md#security)).

## What is not here

A tested adapter for any real brokerage (the example Alpaca and Tradier files in `examples/brokers/` are
unverified), running deployments on `jobsrv`, alerts and notifications, user
accounts and permissions, and live tick data. The deployment engine is a good
seam for `jobsrv`: a backend there would replace the in-process stepping while
keeping the lifecycle, audit log and UI.
