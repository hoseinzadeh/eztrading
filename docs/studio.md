# Strategy Studio

Strategy Studio is a browser-based editor for SML strategies. It runs on your
machine as a single Rust binary (`ezt-studio`) and gives you, next to the code:

* **live diagnostics** as you type, with the exact line and column;
* a **state-machine diagram** of the strategy, redrawn on every edit;
* a **backtest simulator** with price, equity, drawdown and state-timeline charts
  and a trade list;
* **strategy tests**: declare a price path and the behaviour you expect, run
  them in one click, or capture a backtest as a regression test;
* an **Assistant** that writes, fixes and explains strategies (the same agent as
  [`ezt-agent`](agent.md));
* **deployment**: press **⬆ Deploy** to run a strategy continuously on the server
  against a price feed, then monitor, manage and audit it in the **Live** tab
  (paper trading; see [live.md](live.md)).

![The editor with the state-machine diagram](img/studio-diagram.png)

The first time you open it, a **Get started** panel lists the first steps: run a
backtest on made-up prices (nothing to set up), connect an AI, connect market
data, start a paper run. Steps already done are ticked. Hide it when you no
longer need it; **More → Get started** brings it back.

The header holds what you use most: **Editor**, **Paper**, **Live** and
**Settings**, with **Compare**, **Options** and **Cluster** under **More**. Next
to **Backtest** and **Deploy**, the **⋯** button holds **Run tests**,
**Compile** and, with a cluster, **Deploy to the cluster**.

## Run it

```sh
cargo build --workspace          # builds the SML compiler that ⋯ → Compile uses
cargo run -p studio              # then open http://127.0.0.1:8787
```

Run it from the repository root (it reads the standard library from
`package/libs`). The first start creates `./strategies/` and fills it with the
example strategies and their tests; point `--dir` somewhere else to use your own
folder.

Everything below, and more (limits, timeouts, the AI client), can also be set in
the **Settings** page; see [settings.md](settings.md). A flag overrides what is
saved there, and an environment variable is used when nothing is saved.

| Option | Environment | Default | Meaning |
| --- | --- | --- | --- |
| `--dir` | | `strategies` | Workspace folder with your `.sm` and `.test.json` files. Settings are kept in its `.studio` folder. |
| `--host`, `--port` | | `127.0.0.1`, `8787` | Where to listen. Keep it on loopback (see [Security](#security)). |
| `--allow-host` | | | Extra `Host` name to accept (behind a reverse proxy). Repeatable. |
| `--compiler` | `EZT_COMPILER` | `compile` next to `ezt-studio`, then `PATH` | SML compiler binary |
| `--stdlib` | `EZT_STDLIB` | `package/libs` | Standard library folder |
| `--assistant-connection` | | the one chosen in Settings | AI connection for the assistant |
| `--model`, `--effort` | | the ones chosen in Settings | Model and reasoning effort for the assistant |
| `--no-ai` | | | Disable the assistant even if an AI connection is set up |
| `--srvman` | `EZT_SRVMAN` | | Address of the server cluster's srvman: adds the Cluster tab and deploy button ([cluster.md](cluster.md)) |
| `--allow-live` | | | Allow brokerage connections that trade real money ([brokers.md](brokers.md)) |
| | `EZT_SETTINGS_TOKEN` | | Lets the Settings page make changes when Studio listens beyond loopback ([settings.md](settings.md#who-can-change-settings)) |

The page loads three libraries from the jsDelivr CDN at pinned versions, so
**the first load needs internet access**: [Monaco](https://microsoft.github.io/monaco-editor/)
0.50.0 (editor), [Mermaid](https://mermaid.js.org) 10.9.1 (diagrams) and
[Chart.js](https://www.chartjs.org) 4.4.3 (charts). The three entry scripts are
integrity-checked (SRI); Monaco loads its remaining modules from the same pinned
package.

## Diagnostics

Problems come from four places and appear in the **Problems** list and as
squiggles in the editor:

| Source | When | Examples |
| --- | --- | --- |
| Parser | as you type | `syntax error: unexpected `of`, expected …` with line and column |
| Analysis | as you type | `goto` to a state that does not exist; `launch` of an unknown process; unreachable states; a process that is never launched; unused parameters; orders in a state whose transitions are all guarded (they repeat on every wake-up; not reported for orders in `on enter { }`, nor when a guard asks for what the order answered); a `now` that does nothing; a field or method that a ticker, the account, a position or an order does not have, with the likely name (`clsoe`: did you mean `close`?) |
| Compiler | **⋯ → Compile** | whatever the real `compile` binary rejects |
| Simulator | after a failed backtest | the line of a construct it cannot run |

The real compiler checks only syntax and a few names; it accepts a `goto` to a
state that does not exist. The analysis exists to cover that gap, so look at both.
`ezt-studio --check my_strategy.sm` prints the analysis in a terminal and exits with
status 1 if there are errors.

## Diagram

The **Diagram** tab draws one box per state (with its actions), one arrow per
`goto` (labelled with its guard), a dot for the state each process is launched
in, and numbers the transitions of a state in the order they are tried.
Terminal states are dashed. If the source has a syntax error the last valid
diagram stays visible, dimmed.

## Backtest

The **Backtest** tab runs the strategy on price data and shows the result.

* **Prices**: **made-up prices** (random walk, up and down, rising, falling,
  crash; the same seed gives the same prices), **real history** from a market-data
  provider you set up (below), or **your CSV file** (`close`, `date,close` or
  `date,open,high,low,close,volume`; header optional).
* **Starting cash**.
* **Strategy settings** (folded): a form generated from the machine's `param`s.
  Leave a field empty for the default; values such as `5 min` are parsed as SML
  expressions.
* **More options** (folded): the bar size, the number of bars, seed, start price
  and volatility of made-up prices, fee and slippage in basis points per fill,
  and whether orders fill at the same close or the next open
  (left empty, they are those of **Settings → Simulated trading costs**),
  news, AI calls and, for real history, the provider and how much history.
* **Results**: return vs buy-and-hold, what trading cost and the return before
  those costs, with a sentence that says which costs were counted (or that none were), final equity, max drawdown, fills, win
  rate, realised P&L, time invested; charts of price with buy/sell markers, a
  **state timeline** (the state each process was in on each bar, aligned with the
  price axis), equity vs buy-and-hold, and drawdown; the trade list with per-trade
  P&L; and anything the strategy printed with `printf`.

### History from a data provider

Choose **Real history** as the prices to backtest on a provider's real bars:
any provider you added under **Settings → Market data** (Twelve Data, Alpaca, Coinbase and others, or a
mapping of your own, see [data-providers.md](data-providers.md)), with the keys
you set for it there. Nothing is built in.

* **Data from** (under More options), **Symbols** and **Bar size**: any size the provider serves or can
  build from one it serves (`1day`, `1h`, `15min`, `3min` from `1min`...). The
  bar size of the backtest is the provider's bar size.
* **History**: a **date range** (From, and To or nothing for up to now) or the
  **most recent bars** (the newest finished bars; the one still forming is left
  out). At most 20,000 bars.
* Times are UTC. A date means the whole day in UTC. Through the API, `start`
  and `end` also take a date and time (`2024-01-02 09:30`, read in `time_zone`,
  an IANA name, UTC by default), an RFC 3339 time or Unix seconds.
* Long ranges are fetched page by page when the provider sends fewer bars per
  reply (the mapping's `limit`); you don't need to split them.

**Loaded history is saved** in the database (the platform database with
`--db-url`, otherwise the workspace's own), one record of kind
`data_history_cache` per provider, symbol and bar size. A later backtest takes
what is saved and asks the provider only for what is missing, so running the
same backtest again needs no request and gives the same bars and the same
result. Ranges that had no bars (weekends, holidays) are remembered too. Bars
from the last day (or the last two bars, for larger sizes) may still change, so
they are only reused for one bar, at most 15 minutes: the strategies of a
comparison get the same prices and the provider is asked once. After that they
are fetched again. Saved history stops counting when you edit
the provider's mapping (other than its description) or point it at another
address, and it is deleted with the provider. Tick **Fetch again** to replace
it. Up to 200,000 bars are kept per provider, symbol and size. Saved history
holds no keys, and history you have saved can be read again without the key.
Keep to what your data provider's terms allow you to store.

Errors name the symbol and provider and say what is wrong: a missing key, an
unknown symbol (the provider's own message), a bar size the provider cannot
provide, a range with no bars, or a range longer than a backtest takes.

![A backtest with charts and the state timeline](img/studio-backtest.png)

> The charts above use synthetic data and prove nothing about a strategy.

### What the simulator does, and does not do

It interprets the strategy and follows the execution model of the generated C++
(see [sml-language.md](sml-language.md#processes-and-states)): a process wakes on
its interval (every bar if it `listen`s), runs the actions of its current state,
then tries the `goto`s in order, and the new state runs on the next wake-up, or in
the same one after [`goto X now`](sml-language.md#acting-on-the-same-bar). The state
timeline shows the state each bar began in, so a state that was only passed through
is not in it; the trades name the state that ordered.

| Behaviour | In the simulator |
| --- | --- |
| Time | One step per bar. `every 3 days` on daily bars wakes every 3rd bar; a process that `listen`s wakes every bar. A time of day (`at 09:30`) is ignored, with a warning in the editor; use [`session`](sml-language.md#the-trading-session) instead. |
| Trading day | `session` reads the [trading calendar](settings.md#trading-calendars) of the first symbol, or the one named in `calendar` of the request. Prices without real dates stop the run with an error. |
| Orders | `account.buy/sell(sym, shares)` fill at the bar's **close**, or at the next bar's **open** if the run asks for it ([when orders fill](#when-orders-fill)), against a simulated cash balance (a buy is reduced, with a warning, if cash runs out), minus the fee. With slippage set, market and stop orders fill that much worse than the price (buys higher, sells lower); limit orders do not. Limit and stop orders (`buy_limit`, `sell_stop`, ...) rest and fill when a later bar's high/low range reaches them. The gap between buying and selling prices, and how much can be traded at a price, are not simulated beyond that. See [brokers.md](brokers.md#orders-in-sml). |
| History | `ticker[-1 day]` looks back by `duration / bar size` bars. Until enough history exists the process simply does not act. Looking into the future is an error. |
| `SandBox` | The runtime's `SandBox` only counts shares; the cash and P&L here exist only in the simulator. |
| Events, `for`, `while`, `loop`, `if`, `static`, `printf` | Supported (`while` and `loop` stop with an error after 10,000 iterations, since SML has no `break`). |
| Not simulated | Inline C++ (`{% %}`), `Ticker.history()`, `record`, `emit`, generic types. These **stop the run with an error naming the line**; nothing is skipped silently. `fn` and `class` are not modelled at all: calling one fails as an unknown function. |

### When orders fill

A strategy reads a bar's close and then sends its order, so filling that order at
the same close is a little too kind. A backtest can use either rule:

| | `same_close` (the default) | `next_open` |
| --- | --- | --- |
| Market orders | fill at the close the strategy has just read | wait, and fill at the open of the next bar |
| Limit and stop orders, spreads | can fill from the next bar on; at once if the close already allows it | can fill from the next bar on |
| Slippage and fee | added to that price | added to that price |
| What `account.buy` returns | the position after the fill | the position there will be once the waiting orders fill; `account.position(sym)` is what is held now |
| Size limits | cash and shares at that moment | checked when ordering, counting the orders that wait, and again at the open: if the price jumped, fewer shares are bought and a warning says so |
| Orders of the last bar | fill | are listed as unfilled, with a warning |

The results say which rule was used. The default is a setting, **Settings →
Simulated trading costs**. Prices that come as closes only have no real opens:
each bar opens at the close before it, so `next_open` then gives the same prices
one bar later. Tests use `same_close` unless they say otherwise. Practice bots act on the latest price and
fill at it, whichever rule Settings name.

### Days, holdings and reasons

Beside the statistics and the trades, a backtest shows:

| | |
| --- | --- |
| Profit and loss per day | What the account's value changed by, positions still held included; the part that came from sales; and what was held after the day's last bar, so a position kept overnight is easy to see. A day is a date of the symbol's [trading calendar](settings.md#trading-calendars), or a UTC date without one. Prices without dates count as `day 1`, `day 2`... |
| Longest holding | The position that was held longest, from its first buy until it was closed, in time and in bars. |
| Sales by reason | How many sales each reason had, how many made a profit, and their profit and loss together, for strategies that [give one](brokers.md#orders-in-sml): `account.sell(sym, n, "stop loss")`. A buy that closes a short counts as well. |

It is a preview, not the C++ engine: treat a good backtest as "the logic does
what I meant", not as evidence of future performance.

## Charts

The charts of the Backtest, Compare, Live and Cluster views work the same way.

| To | Do |
|---|---|
| Zoom | Pinch, or ⌘/Ctrl + scroll; in full window plain scrolling zooms too. **＋** / **－** |
| Move along time | Drag with **Pan**, or scroll sideways when zoomed |
| Stretch the value scale | Drag or scroll on the numbers at the left |
| Show everything again | **Fit**, or double-click |
| Fill the window | **Expand**; Esc goes back |
| Compare points | **Compare**, then click: a table shows each line's value and the change between the points. Click a point again to remove it |
| Draw | **Line**, **Level**, **Box**, **Note**; **Erase** one, **Undo** the last, **Clear** all |
| Settings | Grid, crosshair, values under the pointer, buy/sell markers and their prices, logarithmic scale, which charts are shown |

Every buy and sell is drawn: buys point up from below the price, sells down from
above it, and trades close together are stacked. With several symbols, choose
the price chart's symbol at the left of the toolbar. A click on a row of the
trades table shows that trade. Trades that have no price chart (options, or the
other symbols of a live run) are marked on the equity chart. Settings and
drawings are kept in the browser.

## Tests

The **Tests** tab edits `name.test.json`, the tests of `name.sm`:

```json
{ "tests": [ {
    "name": "buys below the floor and sells above the ceiling",
    "prices": [12, 11, 9, 9.5, 16, 17],
    "params": { "floor": 10, "ceiling": 15 },
    "expect": {
      "trades": [ { "bar": 3, "side": "buy", "price": 9.5 }, { "bar": 5, "side": "sell" } ],
      "final_shares": 0,
      "final_state": { "watch(TEST)": "WAIT" }
    }
} ] }
```

| Field | Meaning |
| --- | --- |
| `prices` | Close prices, one per bar, for the symbol `TEST` (or `symbol`). Each bar opens at the close before it |
| `bars` | Whole bars in place of `prices`: `{ "time", "open", "high", "low", "close" }` and optionally `volume` ([more](sml-guide.md#prices-or-whole-bars)) |
| `bar_size` | Length of a bar, such as `1min` (a day when left out) |
| `fee_bps`, `slippage_bps` | Trading costs in basis points of an order's value (0 when left out) |
| `fill` | When market orders fill: `same_close` (when left out) or `next_open` ([when orders fill](#when-orders-fill)) |
| `params`, `machine` | Parameter overrides; which machine when the file has several |
| `expect.trades` | The exact sequence of fills; only the fields you give (`bar`, `side`, `shares`, `price`, `reason`) are compared |
| `expect.min_trades`, `max_trades` | Bounds on the number of fills |
| `expect.final_shares` | Shares held of the symbol after the last bar |
| `expect.final_state` | State of each process instance at the end, e.g. `"watch(TEST)": "WAIT"` |
| `expect.final_equity_at_least`, `max_drawdown_pct_at_most` | Result bounds |

A failing test says what differed (`expected a sell but it was a buy`,
`expected it on bar 2 but it happened on bar 3`). **Run on save** re-runs the tests
every time you save. After a backtest, **Save as test** pins its prices, trades and
final state as a regression test, which is a quick way to lock in behaviour you
have checked by eye.

![Strategy tests](img/studio-tests.png)

The same files are checked in CI for the shipped examples
(`cargo test -p studio`).

## Options

The **Options** tab shows an option chain and the option positions you hold.

**Chain.** Pick where it comes from, a symbol and an expiry, then **Load**:

* **Simulated**: the chain a backtest would trade, priced with the Black–Scholes
  model. Enter the underlying's price, or pick a data provider to read the last
  close from, and the volatility to price with (blank: measured from the last 64
  daily closes, else 30%).
* **A brokerage connection** (the Tradier sandbox, for example): the brokerage's
  own expiries, strikes, bids, asks, volume and open interest, with its implied
  volatility and greeks where it sends them. Greeks it does not send are worked out
  from the mid price and marked with `*`. Reading a chain never places an order.

Calls are on the left, puts on the right, strikes in the middle, and the line in
the table marks the underlying's price. In-the-money contracts are shaded. Each
side shows bid, ask, last, volume, open interest, implied volatility, delta and
theta (per day); hover over a row for gamma and vega. The table keeps the
`strikes around` nearest strikes on each side of the price (default 15).

**Positions** lists the option contracts held by every deployment (simulated or
through a brokerage) and, when a brokerage connection is picked as the source, by
that account, with contracts, average cost, last price, the underlying's price,
value and unrealised P&L. Backtest trades and the deployment views show option
symbols as `SPY 2025-02-21 500 call` rather than their OCC code.

[`examples/trend_spreads.sm`](../examples/trend_spreads.sm) is an options strategy
to try it with; its backtests are in
[strategies/trend_spreads.md](strategies/trend_spreads.md).

## Assistant

Once an [AI connection](inference.md) is set up (any provider whose mapping
has a `chat` section), the tab can **generate** a strategy from a description,
**fix** the problems in the editor, or **explain** the strategy and its risks.
It is the [`ezt-agent`](agent.md) loop: the model proposes, the real compiler
checks, the model repairs, and only an accepted strategy comes back. Review the
result, run the tests and paper-trade before using real money. Each request
makes several calls to the provider, counted against the connection's limits;
the token use is shown with the result.

The **AI assistant** section of the Settings page chooses the connection (empty
uses the default one) and model, the per-turn answer size, temperature and
reasoning effort, timeouts and retries, the turn limit, the largest strategy and
description, and an optional prompts folder inside the workspace whose files
replace the built-in prompts. It is stored with the other settings (in the
database when Studio has one) and read again for every request, so changes apply
at once. Nothing names a provider or a model by default.

## Accounts and sign-in

The first time you open Studio it asks you to create an account. That first
account is the **owner**: it uses the workspace Studio was started with, so your
existing strategies, settings and deployments are there.

The owner adds other people under the account button (top right). Each of them
gets a workspace of their own in `<workspace>/.users/<name>/`: strategies,
settings, API keys, market data, AI connections and deployments. Their
workspaces cannot read the server's environment variables, and cannot trade real
money even with `--allow-live`. Removing a person stops their deployments and
sets their folder aside; nothing is deleted.

* **Passkeys**: under the account button, *Add a passkey* to sign in with Touch ID,
  Face ID, Windows Hello or a security key. Nothing outside Studio is involved.
  A passkey belongs to a host name, so open Studio as `http://localhost:8787`, not
  `http://127.0.0.1:8787`. The password keeps working.
* A session ends after 7 days without use, or 30 days after signing in. The
  account window lists where you are signed in and can sign those out.
  Changing your password signs out your other sessions and disconnects your
  [AI apps](ai-apps.md).
* After 5 wrong passwords in a row an account waits a minute.
* Accounts, sessions and reset links are kept in the platform database when Studio
  has one (`--db-url` or `EZTRADING_DB_URL`, as on a server set up with
  `deploy/setup-server.sh`): one record per account (kind `studio_account`), per
  session (`studio_session`), per reset link (`studio_reset`), and per connected AI app
  (`studio_app`, `studio_app_client`; see [ai-apps.md](ai-apps.md)). Without a
  database they are owner-only files in `<workspace>/.auth/`. Passwords are stored
  as salted scrypt hashes, and sessions and reset links only as the SHA-256 of their
  token, so what is stored cannot be used to sign in.
* The first time Studio opens a database with no accounts, the accounts in
  `<workspace>/.auth/` move into it, with their passwords, passkeys, email
  addresses and sessions, so nobody has to sign in again. The old files are kept as
  `*.json.moved`. `ezt-studio --has-accounts` tells a script whether there is an
  account (exit status 0) or none (1).
* Forgot the owner's password, with no email address on the account or no email
  channel? Stop Studio and remove the owner's record (`studio_account`, named after
  the account) from the database, or without a database the folder
  `<workspace>/.auth/`, then start it again to create the owner anew. Then add the
  others again if they went too; a person added under the same name finds their
  files.
* `--no-login` turns sign-in off (for scripts, such as `tools/cluster_e2e.py`).

Accounts keep the work of people who trust each other apart. They are not a
sandbox against a hostile user: some settings can name files on the server.

### Sign-up

The sign-in page has *Create an account*. Who may use it is up to the owner, in
**Settings > Accounts > Who can create an account** (or `EZT_SIGN_UP`):

| Value | What happens |
| --- | --- |
| `approval` (default) | Anyone can ask for an account with a username, an email address and a password. It cannot sign in until the owner presses **Approve** under the account button > People (or **Decline**). |
| `open` | The account works at once. Only for a Studio whose visitors you trust: accounts are not a sandbox. |
| `off` | No sign-up; only the owner adds people. |

At most 20 accounts are made by sign-up in an hour, and at most 50 wait for
approval at once. When the owner's account has an email address and an email
channel is set (below), the owner is emailed about each request, and the person
is emailed when it is approved.

### Forgot password

*Forgot your password?* on the sign-in page takes a username or an email
address and emails a link to choose a new password. The link works once, for an
hour, and only the newest one works; choosing a new password signs the account
out everywhere and signs it in. The page answers the same whether or not the
account exists. One account gets at most one email a minute and five an hour.

Email goes through one of the **owner's** notification channels
([Notifications](#notifications), for example *Email (Resend)* or *Email
(SendGrid)*), named in **Settings > Accounts > Email channel for account
emails** (or `EZT_ACCOUNT_EMAIL_CHANNEL`). Its *From* and key are used; its *To* is
replaced by each person's own address. Nothing is built in: without a channel
there is no reset by email. Links point to **Address in emailed links**
(`EZT_SITE_URL`, for example `https://eztrading.cc`), or else to the address the
request came to.

Everyone sets their own email address under the account button > Email (it asks
for the password). The owner can give one when adding a person. The link is
`<site>/reset#<token>`: the token stays in the browser and never reaches a server
log, and only its SHA-256 is kept.

To try sign-up and reset on your own computer without an email provider, set
**Email channel for account emails** to `terminal`: the emails, with their links,
are printed in Studio's output instead of being sent. This works only when Studio
is opened as `localhost` (or `127.0.0.1`), so a public Studio set this way offers
no password reset.

## Security

* It listens on `127.0.0.1` by default and answers only to the `Host` names
  `localhost`, `127.0.0.1`, `[::1]` and any `--allow-host` you add, which blocks
  DNS-rebinding attacks from other web pages.
* Mutating requests must be `application/json`, so another website cannot
  trigger them without a CORS preflight, which is never granted. A request that
  carries an `Origin` header must come from one of Studio's own origins, which
  also covers the cross-site "simple" requests that skip preflight.
* It reads and writes only `*.sm` and `*.test.json` files **directly inside** the
  workspace folder (no subfolders, no `..`), at most 256 KiB each (adjustable in Settings).
* Settings can be changed from the page only on loopback, or with `EZT_SETTINGS_TOKEN`.
  Secrets entered there are write-only and kept in an owner-only file
  ([settings.md](settings.md#secrets)).
* Diagram labels are escaped and rendered by Mermaid in strict mode; all other
  text is inserted into the page as text.
* Studio speaks plain HTTP, so beyond your own computer put it behind an HTTPS proxy
  (`--host 0.0.0.0` prints a warning). The compiler is only ever asked to
  translate SML to C++; nothing is built or executed.

## One-click services

**Settings** has a button for each well-known service: AI services under **AI**,
brokers under **Brokerage**, data providers under **Market data**, and databases under **Database** (the owner only). A
press opens the ordinary form, filled in from a setup file, with short steps
beside it and a link to the page where the service gives out keys. The press
alone connects nothing: you paste your own key, press **Test**, then **Save**, and
the records are yours like any others. For market data, one press of **Connect**
saves the key and tests it, and Coinbase and Binance.US need no key.

* The setup files are in `examples/` (`connections/`, `brokers/`, `data-providers/` and
  `deepseek-connection.json`), in the same format as an import file, and hold no
  keys. The steps are in `core/studio/gallery/<id>.json`.
* If you already have a provider or broker mapping with the same name and
  different contents, yours is kept and the new one is saved as `name-2`. For
  market data, the button uses yours.
* Pressing the button of a service you already connected opens your connection,
  with its saved key left alone.
* A long list shows its first eight buttons, and **Show all** the rest.
* The logos are the owners' own files, unaltered. Names and logos belong to their
  owners, and EZTrading is not affiliated with them or endorsed by them.
  `core/studio/gallery/logos/README.md` says where each came from and what its
  owner asks. A service without a logo there shows its first letter.

To add a service, write its setup file and its steps, and list both in `ENTRIES`
in `core/studio/src/gallery.rs`. The tests there check every entry.

## From Claude, ChatGPT, Muse and other AI apps

Studio is also an MCP server: an AI app you already use can write, test and
backtest strategies here and run them as practice bots, never with real money.
See [ai-apps.md](ai-apps.md).

## HTTP API

The page is a thin client over a JSON API you can script (the deployment
endpoints are in [live.md](live.md#http-api)):

| Endpoint | Purpose |
| --- | --- |
| `GET /api/files`, `GET`/`PUT /api/files/{name}` | List, read, write workspace files |
| `POST /api/analyze` `{source, machine?}` | Diagnostics, diagram (JSON + Mermaid), parameters |
| `POST /api/compile` `{source}` | Run the real compiler |
| `POST /api/backtest` `{source, params, data, bar_seconds, initial_cash, fee_bps?, slippage_bps?, fill?}` | Simulate; returns the backtest and a captured test. Without `fee_bps`, `slippage_bps` or `fill` (`same_close`, `next_open`), those of Settings are used; `backtest.stats.fill` says when orders filled and `backtest.unfilled` lists those of the last bar that did not; `results` has the profit and loss per day, the longest holding and the sales by reason; `backtest.stats.costs` says which rates were used, what was paid and the return before costs. `data` is `{"kind": "generate", symbol, generator}`, `{"kind": "csv", symbol, csv}` or `{"kind": "provider", provider, symbol, bar_size, start, end?, time_zone?, refresh?}` (or `bars: N` in place of `start`); provider history also returns `data` with the range loaded and how many bars were saved (`from_cache`) or fetched |
| `POST /api/test` `{source, tests}` | Run a `.test.json` document against a strategy |
| `GET /api/ai/status`, `POST /api/ai/{generate,fix,explain}` | AI features |
| `GET /api/options/sources` | Where a chain can come from: `simulated`, the brokerage connections and the data providers |
| `POST /api/options/chain` `{source, symbol, expiry?, spot?, volatility?, provider?, strikes_around?}` | One expiry's chain with greeks; `source` is `simulated` or a connection name. Read-only |
| `GET /api/options/positions?source=` | Option positions of every deployment, and of the named connection's account |
| `GET /api/gallery` | The one-click services: steps, links and setup files (no keys) |
| `POST /mcp` | The same for AI apps, as MCP tools ([ai-apps.md](ai-apps.md)) |
| `GET /api/settings` and the routes in [settings.md](settings.md#http-api) | Settings |

Domain errors (a strategy that cannot be simulated) come back as HTTP 200 with
`"ok": false` and a message; malformed requests are HTTP 400.

## Code map

`core/studio/src`: `syntax.rs` (the compiler's grammar, reused), `ast.rs` /
`model.rs` (strategy structure), `analyze.rs`, `diagram.rs`, `market.rs` (CSV and
generators), `sim.rs` (interpreter, the incremental `Engine`, backtest), `testing.rs`,
`feed.rs` and `live.rs` (price feeds and the deployment manager), `options_view.rs`
(option chains and positions for the Options tab), `gallery.rs` (the one-click
services), `session.rs` and `calendar_fill.rs` (trading calendars, and filling them from a
provider), `server.rs` (API) and `server/mcp.rs` (the same as tools for AI apps),
`auth.rs` and `accounts.rs` (sign-in) and `auth/connect.rs` and `accounts/apps.rs`
(sign-in for AI apps); the UI is
`core/studio/assets/` (`index.html`, `app.js`, `gallery.js`, `calendars.js`, `options.js`, `app.css`,
`sml-language.js`), embedded in the binary.
