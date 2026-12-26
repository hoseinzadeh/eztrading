# Brokerage connections and orders

Strategy Studio can send a strategy's orders to a brokerage instead of its
built-in simulated account. Every brokerage is described by a **mapping** (a JSON
description of its API) and each account by a **connection** in Settings (which
mapping, paper or live, its credentials and its limits). Both are kept in the
platform's configuration store, the database when one is set up. No code is needed
for a brokerage with a conventional HTTP API; see [Connections and mappings](#connections-and-mappings).

![A deployment trading through a brokerage connection](img/studio-broker-live.png)

> **Read this first.**
>
> * Nothing is built in: Studio starts with no brokerage at all, and you add the
>   mappings and connections you want (by importing JSON, or in Settings).
> * Everything here was tested against **local imitations** of three brokerage APIs
>   (`ezt-fakebroker`), never against a real brokerage. The example Alpaca, Robinhood and
>   Tradier mappings in [`examples/brokers/`](../examples/brokers/) (see [tradier.md](tradier.md))
>   were written from those services' public documentation and are **unverified**. Use the **Test** button, then the paper
>   or sandbox environment, before trusting any connection.
> * Real-money connections are off by default and need four separate things (see
>   [Real money](#real-money)).
> * The order API in SML (`buy_limit`, `cancel`, ...) runs in **Studio's runtime**.
>   The C++ runtime's `SandBox` still only has `buy`/`sell`; a strategy that uses
>   the new calls will not compile for it.
> * You are responsible for what your strategy does. These controls limit the
>   damage of a bug; they do not make a strategy profitable or safe.

## Quick try, no account needed

```sh
cargo run -p broker --bin ezt-fakebroker -- --flavor alpaca --key demo --price ACME=100 &
cat > /tmp/demo.json <<'JSON'
{ "format": "eztrading-config", "version": 1, "configs": [
  { "kind": "brokers", "name": "demo", "body": { "type": "alpaca", "values": {
      "environment": "paper", "base_url": "http://127.0.0.1:18900",
      "credentials.key_id": { "env": "ALPACA_KEY_ID" },
      "credentials.secret_key": { "env": "ALPACA_SECRET_KEY" } } } } ] }
JSON
ALPACA_KEY_ID=demo ALPACA_SECRET_KEY=x cargo run -p studio -- \
  --import examples/brokers/alpaca.json --import /tmp/demo.json
```

The import is saved, so later starts need no `--import`. `alpaca.json` brings the
Alpaca mapping and an `alpaca-paper` connection; `/tmp/demo.json` adds `demo`,
pointed at the local stand-in.

Open **Live → Brokerage accounts → Test**, deploy a strategy with *Orders go
to: demo*, and move the market:

```sh
curl -X POST localhost:18900/__control/price -d '{"symbol":"ACME","price":90}'
curl -X POST localhost:18900/__control/bar   -d '{"symbol":"ACME","open":90,"high":95,"low":88,"close":94}'
curl -X POST localhost:18900/__control/fail  -d '{"count":3}'      # next 3 requests answer 503
```

## Orders in SML

On the account (`account` in the examples, the `SandBox` parameter):

| Call | Meaning |
| --- | --- |
| `account.buy(sym, shares)` / `account.sell(sym, shares)` | Market order. Returns the `Position`. A buy is reduced to what cash and `max_position_value` allow; a sell to what *this strategy* holds. |
| `account.buy_limit(sym, shares, price)` / `sell_limit` | Resting order; returns an `Order`. |
| `account.buy_stop(sym, shares, price)` / `sell_stop` | Becomes a market order when the price trades through `price` (a stop loss is a `sell_stop`). Returns an `Order`. |
| `account.cancel(order)` / `account.cancel_all()` | Cancel one or every working order (`cancel_all` returns how many). |
| `account.cash()`, `equity()`, `buying_power()` | The account's numbers (the brokerage's, for a connection). |
| `account.bid(sym)`, `ask(sym)`, `last(sym)` | A quote from the broker. |
| `account.position(sym)` | What **this strategy** bought and still holds. |
| `account.open_orders()` | List of the strategy's working orders. |
| `order.status()` | `open`, `partially_filled`, `filled`, `canceled`, `rejected` or `expired`. |
| `order.is_open()`, `is_filled()`, `filled()`, `price()`, `remaining()`, `cancel()` | Inspect or cancel. |

Every call that places an order also takes a **reason** as its last argument, such as
`account.sell(sym, shares, "stop loss")`. It changes nothing about the order and is not sent to the
brokerage. Trades show it, and a backtest adds up the sales [by reason](studio.md#days-holdings-and-reasons).

Order state is refreshed **at the start of each wake-up**, so a strategy sees a
fill on the next bar after it happens. See [`examples/bracket.sm`](../examples/bracket.sm)
for a limit entry with a stop-loss and a profit target.

Rules worth knowing:

* A refusal by the brokerage or by a safety limit is **not an error of the
  strategy**: you get an `Order` whose status is `rejected` (with the reason in
  the activity log) and the strategy carries on.
* An outage, bad credentials or a nonsensical reply **stops the deployment**
  (status *error*). The wake-up may have been half done, so check the account
  before deploying again.
* A strategy only sees and sells what it bought itself, so several deployments can
  share a brokerage account without selling each other's positions. Positions the
  account held before are not visible to strategies (the deploy log says when
  there are some).
* Two exits placed together (a stop and a target, as in the example) are **not**
  linked as OCO orders: if both trigger on the same bar the second one is
  refused because nothing is left to sell.
* Backtests and simulated deployments use the same calls against a simulated
  broker: market orders fill at the bar's close (a backtest can choose the
  [next bar's open](studio.md#when-orders-fill)); limit and stop orders rest and
  fill when a later bar's range reaches them (at the limit/stop price, or at the
  open if the bar gapped past it). "Day" orders are treated as good-till-cancelled.

## Options in SML

An option contract is a `Symbol` holding its OCC code (`SPY240216C00500000`: root,
`YYMMDD` expiry, `C`/`P`, strike × 1000). Get one from the account, then trade it with
the calls above: `buy`, `sell`, `buy_limit`, `sell_stop`, `position`, `bid`/`ask`/`last`
all take a contract, and quantities count **contracts**.

| Call | Meaning |
| --- | --- |
| `account.call_option(sym, strike, time)` / `put_option` | The listed contract that expires first on or after `time` from now (`30 days`, or a number of days; `0` is the nearest expiry), at the listed strike nearest `strike` (the lower one on a tie). Asks the broker for its expiries and strikes. |
| `c.strike()`, `c.expiry()`, `c.days_left()` | Strike, expiry date (`YYYY-MM-DD`) and days until the contract stops trading (fractional). |
| `c.is_call()`, `c.is_put()`, `c.is_option()`, `c.underlying()` | What kind of symbol it is; `underlying()` of a share is the share itself. |
| `account.buy_spread(a, b, n, max_debit)` | Buy `n` of `a` and sell `n` of `b` as **one order** that fills together or not at all, for a net debit of at most `max_debit` per share. Returns an `Order`. |
| `account.sell_spread(a, b, n, min_credit)` | Sell `a` and buy `b` together for a net credit of at least `min_credit`. Closes a spread bought with `buy_spread(a, b, ...)`, or opens a credit spread. |

```
call = account.call_option(sym, Tickers[sym].close * 1.05, 45 days);
pos = account.buy(call, 2);                    // two contracts
...
goto EXIT on call.days_left() <= 7;
```

Rules worth knowing:

* A contract is worth `price × contract size` (100 shares by default). Cash,
  `position(c).value()`, the position cap and P&L all use it; fractional contracts
  are rounded down, with a note.
* A single option is never sold short: `sell` sells at most what the strategy holds.
  The only short options are the sold legs of spreads, and the broker refuses a
  spread that would leave a short leg uncovered.
* An option still held when it expires is settled **in cash at its intrinsic value**
  against the underlying's last close, and shows as a trade by `expiry`. A real
  brokerage usually exercises or assigns an in-the-money option into shares instead,
  so close options before expiry when trading through one (Studio says so in the log).
* Positions are per account symbol: two processes trading the same contract share
  one position, so give each process its own contracts (see the two machines in
  [`examples/options.sm`](../examples/options.sm)).
* These calls are **Studio-runtime only**, like the rest of the order API above.

### How a simulated account lists and prices options

Backtests and simulated deployments price options with a Black–Scholes model on the
underlying's last close. Nothing is fixed: every rule is a setting under `options`
in the backtest/deploy request and in a test case (`"options": {...}` in a
`.test.json`), with these defaults:

| Setting | Default | Meaning |
| --- | --- | --- |
| `contract_size` | `100` | Shares per contract. |
| `expiry_hour_utc` | `21` | When contracts stop trading on their expiry date (4 pm New York). |
| `expiry_weekdays` | `[5]` | Weekdays with an expiry, 1 = Monday ... 7 = Sunday. |
| `listing_days` | `730` | How far ahead expiries are listed. |
| `strike_range` | `[0.5, 2.0]` | Strikes listed from half to twice the price. |
| `strike_steps` | `[[25, 0.5], [200, 1], [1000, 5], [1000000, 10]]` | Strike spacing by price: `[up to price, step]`. |
| `volatility` | unset | A fixed yearly volatility (`0.3` = 30%). Unset: measured from recent closes. |
| `default_volatility` | `0.3` | Used until enough closes have been seen. |
| `volatility_window`, `min_returns` | `30`, `10` | Closes used to measure volatility, and the fewest returns needed. |
| `rate` | `0.04` | Yearly interest rate in the model. |

With a brokerage connection, expiries and strikes come from the brokerage (the
mapping's `option_expirations` and `option_strikes`), and the safety checks value
each contract at the size the brokerage reports for it (`contract_size` in the
mapping's quote). Studio's own position book still uses the `contract_size` and
`expiry_hour_utc` settings; a brokerage that gives only an expiry date (Tradier
does) leaves the hour to `expiry_hour_utc`.

### Option chains and greeks

`Broker::option_chain(underlying, expiry)` returns every listed contract of one
expiry with its quote, volume, open interest, implied volatility and greeks. Studio's
Options view shows it (see [studio.md](studio.md#options)); strategies do not use it.

* A mapping with an `option_chain` endpoint gets the whole chain in one request,
  greeks included when the brokerage sends them (Tradier does, with `greeks=true`).
* Without it, the chain is built from `option_strikes` and one `quote` per
  contract, which is slower and has no greeks from the brokerage.
* Where the brokerage gives no implied volatility or greeks, they are worked out
  from the contract's mid price with the Black–Scholes model and marked as model
  values (`greeks_source: "model"`), never passed off as the brokerage's.
* A simulated account lists every strike it would trade, priced with its model and
  the volatility it uses.

## Connections and mappings

* A **mapping** describes one brokerage's API: where it lives, which credentials it
  needs, and how its requests and replies look. It is a configuration record of kind
  `broker_mapping`, named after its `api`.
* A **connection** is one account at one brokerage: which mapping, paper or live,
  its credentials and its limits. It is a connection in the **Brokerage accounts**
  section of Settings (section `brokers`), so the Settings page adds, edits, tests
  and removes them like any other connection there, and its record in the store is
  of kind `brokers` with the body `{"type": "<mapping api>", "values": {...}}`.

**Nothing is built in.** Both live in the configuration store: the database when
Studio is started with `--db-url` (see [database.md](database.md)), otherwise
files in the workspace's `.studio` folder (mappings in `.studio/config.json`,
connections with the rest of Settings). Studio registers the two kinds with the
store, so every record of either kind that Studio saves is checked first: a broken
mapping or a connection with unknown keys is refused with the reason. `ezt-db
import` runs in its own process and stores records without that check; Studio then
lists a broken one with its error and never trades through it.

There are four ways to put them there:

* `ezt-studio --import <file or folder>` (may be repeated), for files in the
  format below. A folder imports every `.json` file in it.
* `POST /api/brokers/import` takes the same JSON from the dashboard (a `file`
  credential is refused there: only the command line reads files on the server).
* `ezt-db import`, which writes any configuration records into the database.
* Settings → **Brokerage accounts** adds, edits, tests and removes connections;
  `PUT /api/brokers/mappings/{api}` adds or replaces a mapping (see [API](#api)).

The example files in [`examples/brokers/`](../examples/brokers/) are only examples:
nothing loads them unless you import them. [`tradier.json`](../examples/brokers/tradier.json)
and [`alpaca.json`](../examples/brokers/alpaca.json) each hold a mapping and a paper
connection. [`robinhood.json`](../examples/brokers/robinhood.json) opens with a sign-in in the
browser and has real money only ([below](#robinhood)).
[`tradier-live.json.example`](../examples/brokers/tradier-live.json.example) is a real-money
Tradier connection, to import after `tradier.json` (see [tradier.md](tradier.md)).

### The import file

```json
{
  "format": "eztrading-config",
  "version": 1,
  "configs": [
    { "kind": "broker_mapping", "name": "tradier", "body": { "api": "tradier", "format": 1, "...": "..." } },
    { "kind": "brokers", "name": "tradier-sandbox", "body": {
        "type": "tradier",
        "values": {
          "environment": "paper",
          "description": "Tradier sandbox (paper money)",
          "credentials.token":   { "env": "TRADIER_TOKEN" },
          "credentials.account": { "env": "TRADIER_ACCOUNT" },
          "limits.max_order_value": 2000, "limits.max_position_value": 5000, "limits.max_orders": 200 } } }
  ],
  "secrets": { "my-token": "..." }
}
```

Mappings are saved first, so an API and its accounts can come in one file. Records
of other kinds are skipped with a note (import them with `ezt-db import` or in
Settings). A file may also hold a single `{kind, name, body}` record, a list of them,
or an older mapping (it has an `api`) or connection (it has a `mapping`) document.

A connection's `values` are the fields of its Settings form, keyed by their dotted
name:

| Value | Meaning |
| --- | --- |
| `environment` | `paper` (the default; sandbox money) or `live` (real money, see [Real money](#real-money)). It picks the mapping's matching environment and its hosts. |
| `credentials.<slot>` | One per credential slot the mapping declares. See below. |
| `limits.max_order_value`, `limits.max_position_value`, `limits.max_orders`, `limits.symbols` | See [Safety](#safety). |
| `description` | Shown in the dashboard. |
| `base_url` | Optional, **paper only**: sends every request (and every named URL of the mapping) to a test server instead, such as `ezt-fakebroker`. It must be `http://127.0.0.1`, `http://localhost` or an `https` host that is not one of the mapping's live hosts. A live connection always uses the mapping's own hosts. Changing it clears the connection's saved credentials. |

Credentials are kept like every other secret in Settings. In the form, or in a
file's `values`, a credential is one of:

* `{"env": "NAME"}` or `"${NAME}"`: read from the Studio server's environment
  variable `NAME` each time it is needed. Nothing is saved.
* a value typed into the form, or `{"value": "..."}` / `{"$secret": "my-token"}`
  (a key of the file's `secrets`) in a file: saved **encrypted** with the
  database's master key (or, without a database, in an owner-only file), and never
  shown again.
* `{"file": "/abs/path"}`, command-line import only: the file is read once (at
  most 16 KiB, surrounding whitespace ignored) and its contents saved as above.

Credentials are read only from what the connection gives: a mapping cannot read
the server's environment (a `${NAME}` in a mapping is refused) or use a slot it did
not declare. Values are sent only to the hosts the mapping declares for that
environment, never in a redirect (redirects are not followed), never written to a
log, file or recording, and never sent to the browser; they are removed from every
error message, including their URL-encoded form. Studio shows which credentials are
missing, by name. An older connection document's `{"store": "KEY"}` credential is
refused on import; type the value in Settings instead.

Every brokerage, Tradier included, goes through the same generic adapter
(`RestBroker`, `core/broker/src/rest.rs`) driven by its mapping, whether the
brokerage has an HTTP API or an MCP server. There is no brokerage-specific code.

A mapping that a connection still uses cannot be removed through the API, and
neither can a connection a running deployment trades or reads quotes through. (The
Settings page's **Remove** does not yet check running deployments: pause them
first.) A document may be at most 64 KiB (`Brokers::with_max_document_bytes`
changes this). A workspace from before configuration moved to the store may still
have a `brokers/` folder; Studio no longer reads it and says so once, and its files
can be imported with `--import`.

### Writing a mapping

A mapping is JSON with `"format": 1` (the `body` of a `broker_mapping` record). Start from the example
[`alpaca.json`](../examples/brokers/alpaca.json) (stocks, JSON bodies) or
[`tradier.json`](../examples/brokers/tradier.json) (stocks, options and spreads,
form bodies). Studio checks a mapping when it is imported or saved and names the
field at fault; an unknown field or placeholder is an error, not ignored.

**Who it is and where it lives**

```json
"api": "tradier",
"title": "Tradier",
"environments": {
  "paper": { "base_url": "https://sandbox.tradier.com", "label": "Sandbox (paper money)" },
  "live":  { "base_url": "https://api.tradier.com", "urls": { "data": "https://data.example" }, "label": "Live (real money)" }
},
"credentials": {
  "token":   { "label": "Access token", "help": "From the API Access page" },
  "account": { "label": "Account number", "secret": false, "charset": "alnum" }
},
"headers": { "Authorization": "Bearer {cred.token}" },
"auth_status": [401, 403],
"auth_hint": "check the token, and that it belongs to this environment",
"error_paths": ["errors.error", "message"]
```

* `environments`: `paper` and/or `live`, each with an `https` `base_url` and any
  other named URLs (`urls`), used in paths as `{url.NAME}`. These are the only hosts
  a connection ever talks to.
* `credentials`: the slots a connection fills in, used as `{cred.NAME}` in headers,
  paths, queries and bodies. `secret` (default `true`) marks a value to redact and
  hide; `optional` makes it not required; `charset` (`any`, `alnum`, `alnum_dash`,
  `alnum_dash_underscore`, `digits`) is checked before anything is sent, so a value
  cannot change the shape of a URL.
* `auth_status`: HTTP statuses that mean bad credentials (the deployment stops and
  says so, with `auth_hint`). Other 4xx answers are the brokerage refusing an
  order, which a strategy sees as a `rejected` order.
* `error_paths`: where the brokerage puts its error text.
* `timeout_secs`: optional, per request.

**Reading** (`account`, `positions`, `quote`, `order`, `open_orders`, and the
optional `order_by_client_id`, `option_expirations`, `option_strikes`, `option_chain`,
`trading_hours`)

```json
"quote": {
  "path": "/v1/markets/quotes",
  "query": { "symbols": "{symbol}" },
  "at": "quotes.quote",
  "find": "symbol",
  "map": { "bid": "bid", "ask": "ask", "last": "last", "contract_size": "contract_size", "expires_at": "expiration_date" }
}
```

* `method` (default `GET`), `path` (relative to `base_url`, or `{url.NAME}/...`),
  `query`, `body`.
* `at`: where the useful object or list is in the reply. A list may be an array, a
  single object or the string `"null"`, since some APIs answer all three.
* `find`: for a list, take the item whose field at this path equals what is being
  looked up (the symbol for `quote`, the client id for `order_by_client_id`).
* `paging` (`open_orders` and `order_by_client_id`): for a list that comes in
  pages, the query parameters for the page number and size, and the size to ask
  for, e.g. `{"page": "page", "size": "limit", "per_page": 1000}`. Pages are read
  from 1 until one is not full.
* `map`: our field name to a path in the reply. Paths are dotted with `[n]`
  indices; `a.b|c.d` takes the first that is present and not empty. Numbers may be
  JSON numbers or numeric strings.

| Endpoint | Fields in `map` |
| --- | --- |
| `account` | `cash`, `equity`, `buying_power` (default: cash), `currency` (default USD) |
| `positions` | `symbol`, `qty`, and `avg_cost` or `cost_basis` (total; divided by quantity × contract size), `market_value` |
| `quote` | `bid`, `ask`, `last` (default: the mid), `contract_size`, `expires_at` |
| `option_expirations` | none: `at` points at the list of dates (`YYYY-MM-DD`); `{underlying}` is filled in |
| `option_strikes` | none: `at` points at the list of strikes; `{underlying}` and `{expiry}` are filled in |
| `option_chain` | `symbol` (OCC), or `right` (call/put, C/P) and `strike` to build it; `bid`, `ask`, `last`, `volume`, `open_interest`, `contract_size`, `iv` (a fraction: 0.25 = 25%), `delta`, `gamma`, `theta` (per day), `vega` (per volatility point). `{underlying}` (also `{symbol}`) and `{expiry}` are filled in. Optional: without it a chain is built from `option_strikes` and one `quote` per contract |

`trading_hours` says how the brokerage is asked when its market is open, to fill a
[trading calendar](settings.md#filled-from-a-provider). Its fields are the same as in a
[market-data mapping](data-providers.md#trading_hours-optional). The Alpaca and Tradier
examples have it.

**Contract terms come from the brokerage.** For an option, `contract_size` (shares
per contract) and `expires_at` (a date, or a date and time) are read from the
quote, per contract. The safety checks value an option with that size, so adjusted
and non-standard contracts are valued correctly. Without them the 100-share
default and the configured expiry hour are used. Positions use the same size to
turn a total cost basis into a price.

**Orders** (`place_order`, the optional `place_multileg`, `cancel_order`)

```json
"place_order": {
  "path": "/v1/accounts/{cred.account}/orders",
  "body_format": "form",
  "market": { "class": "{class}", "symbol": "{underlying}", "option_symbol": "{option_symbol?}", "side": "{side}", "quantity": "{qty}", "type": "market", "duration": "{tif}", "tag": "{client_id}" },
  "limit":  { "...": "as market, plus \"price\": \"{limit}\"" },
  "stop":   { "...": "as market, plus \"stop\": \"{stop}\"" },
  "at": "order",
  "refetch": true,
  "lookup_first": true
}
```

* One body template per order kind. `body_format` is `json` (default) or `form`.
* Placeholders: `{symbol}`, `{underlying}` (the share for an option),
  `{option_symbol}` (the OCC code, empty for a share), `{class}` (equity, option or
  multileg, through `vocab`), `{side}`, `{qty}`, `{tif}`, `{client_id}`, `{limit}`,
  `{stop}`, `{price}` (a spread's net price), `{id}`, `{expiry}`, `{cred.NAME}`,
  `{url.NAME}`. A whole string `"{qty:number}"` is sent as a JSON number;
  `"{option_symbol?}"` drops the field when it is empty.
* `refetch`: read the order back after placing it, for APIs that answer with only
  an id (or say "ok" before their own checks).
* `environments.<name>.per_minute` (`{"orders", "reads", "quotes"}`): the requests the API
  takes in a minute with one token, and `throttle_text`: what a "too many requests" refusal
  says when it isn't a 429. The order server keeps to them.
* `lookup_first`: before placing, ask `order_by_client_id` whether the order is
  already there, and return it instead of sending a second one.
* `place_multileg` has `market`, `debit`, `credit` and optional `even` bodies and a
  `legs` template: `"style": "indexed"` merges fields named per leg
  (`"side[{i}]": "{leg.side}"`) into the body; `"style": "array"` puts a list of leg
  objects at `field`. `{leg.symbol}`, `{leg.side}`, `{leg.qty}` and `{i}` are filled in.
  Without `place_multileg`, spreads are refused.

**Translating words and rules**

| Field | Meaning |
| --- | --- |
| `order_map` | Where an order's fields are: `id`, `client_id`, `symbol`, `side`, `qty`, `filled_qty`, `avg_price`, `fees`, `state`, `message` (a rejection reason), `type` with `kinds` (their words to market/limit/stop), `limit_price`, `stop_price`, `tif`; for spreads `net_side` (debit = buy), `legs` and `leg`. |
| `states` | Their status words (lower-cased) to `open`, `partially_filled`, `filled`, `canceled`, `rejected`, `expired`. An unknown word is treated as `open`, with a note naming it, so the order is still watched. |
| `vocab` | Their words for `buy`, `sell`, `day`, `gtc`, `equity`, `option`, `multileg`. |
| `sides` | For APIs that need opening and closing words: per class, `open_long`, `close_long`, `open_short`, `close_short`. The adapter reads the position and picks one; an order that would cross through zero is refused, and a missing word (no `open_short` for shares) means that kind of order is refused. Without `sides`, plain buy and sell are sent. |
| `quantity` | Per class: `any` (fractions allowed), `whole` (refused otherwise), `round_down` (rounded down with a note). |
| `client_id` | `charset`, `replace` and `max_len`: our client ids are rewritten to fit what the brokerage accepts. |
| `order_id` | `charset` of the brokerage's order ids, checked before an id goes into a path. |
| `price_decimals` | Prices are rounded to this many decimals before sending. |

Reads are retried once; an order is never re-sent unless the brokerage confirms it
does not have it. After a timeout or lost reply the adapter asks
`order_by_client_id`; without it the order is reported as "may or may not have
been placed" and the deployment stops.

**Not expressible in a mapping:** a browser sign-in for an API that is not an MCP
server, streaming APIs (websockets), FIX, and request signing (HMAC). A brokerage
that needs one of these needs Rust code: implement the `Broker` trait (see below).

### Brokerages with an MCP server

Some brokerages let programs trade through an MCP server (the
[Model Context Protocol](https://modelcontextprotocol.io)), a list of named tools
that AI assistants also use. A bot can use one like any other brokerage: the strategy
decides, and Studio calls the tools itself. No AI model takes part, and the same
limits, kill switch, emergency stop and restart rules apply. A mapping says
`"protocol": "mcp"`, gives the server's address as `base_url`, and names a `tool` with its
`arguments` where another mapping has a `path` with its `query` or `body`:

```json
"protocol": "mcp",
"environments": { "live": { "base_url": "https://agent.example.com/mcp/trading" } },
"sign_in": { "scopes": ["trade"], "help": "Opens Example in your browser" },
"quote": {
  "tool": "get_equity_quotes",
  "arguments": { "symbols": ["{symbol}"] },
  "at": "data.results", "find": "quote.symbol",
  "map": { "last": "quote.last_trade_price", "bid": "quote.bid_price", "ask": "quote.ask_price" }
},
"place_order": {
  "tool": "place_equity_order",
  "market": { "symbol": "{symbol}", "side": "{side}", "quantity": "{qty}", "type": "market", "ref_id": "{client_id}" }
}
```

| Field | Meaning |
| --- | --- |
| `tool`, `arguments` | The tool to call and what to give it. An order's `market`, `limit` and `stop` templates are its arguments. `at`, `find` and `map` then read the answer as usual, from the tool's structured content or from JSON in its text. |
| `cursor` | For a list in pages: `{"send": "cursor", "next": "data.next_cursor"}`, the argument to send and where the next one is in the answer. |
| `sign_in` | The server wants a sign-in in the browser. `scopes` are asked for (the server's own list when left out); `help` is shown in Settings. Leave `sign_in` out for a server that takes a key in `headers`. |
| `outage_text` | Words in a tool's error that mean the brokerage is down or busy. Any other error of a tool that places an order is a refusal, which the strategy sees as a `rejected` order. |
| `quantity.equity_decimals` | With `any`: how many decimals of a share the brokerage takes. The rest is cut off, with a note. |
| `client_id.uuid` | The brokerage wants a UUID: one is worked out from our client id, always the same one. |

Before it places an order, the adapter checks that the server still offers the tools the
mapping uses, with the arguments the mapping gives them. If one changed, orders are held
back until the mapping is updated. The **Test** button shows the same check. An order
whose answer was lost is never sent again.

**The sign-in.** Save the connection, then press **Sign in** next to it. The
brokerage's own page opens in a new tab, and Studio gets a key for this one connection when
you allow it: your password never reaches Studio. The key is kept like every other secret
(encrypted in the database), goes only to the server it was made for, and is
renewed by itself. When the brokerage takes it back, deployments stop and say
"sign in to ... in Settings". **Clear** in the connection's form removes it here; to end it at
the brokerage, remove EZTrading there. The server must offer OAuth 2.1 with PKCE and let
programs register themselves, as the MCP specification describes.

* The browser is sent back to this Studio (`/broker-sign-in`), at the address you opened it
  with. Some brokerages accept only programs on your own computer: a hosted Studio is then
  told so by the brokerage, and shows it.
* A sign-in cannot be put in a file or exported.
* Only deployments in Studio can use such a connection. The order server of a cluster cannot
  yet: it reports that the connection is not signed in.

#### Robinhood

[`robinhood.json`](../examples/brokers/robinhood.json), also a button in Settings →
Brokerage accounts, connects a Robinhood *agentic account*: a separate account
that holds only what you move into it. US stocks only, no options and no short selling.

**It is real money from the first order**: Robinhood describes no practice mode for it.
So Studio must run with `--allow-live`, and the connection needs both value limits (see
[Real money](#real-money)); the file starts with $100 per order and $300 per position.
The mapping was written from public descriptions of Robinhood's tools and tested only
against an imitation of them. **Nobody has tried it on a real account.** Press Test first (it only
reads), then start with an amount you can afford to lose.

To try everything without an account, run the imitation:

```sh
cargo run -p broker --bin ezt-fakebroker -- --flavor mcp --price ACME=100
```

Then add a `paper` environment with the address it prints to a copy of the mapping
(`"paper": { "base_url": "http://127.0.0.1:18900/mcp/trading" }`), import it, and sign in.

### In Settings

Every mapping describes the form for its connections, so Settings lists
brokerages and adds, edits, tests and removes accounts without knowing any of
them. Studio registers the **Brokerage accounts** section with one backend per
stored mapping, and registers it again whenever a mapping is saved or removed.

* `GET /api/settings` shows the section and its connections (a credential shows
  only where it comes from and whether it is set, never its value);
* `POST /api/settings/brokers/connections`, `PUT` and `DELETE
  /api/settings/brokers/connections/{name}` add, edit and remove one;
* `POST /api/settings/brokers/connections/{name}/test` runs the read-only
  connection test below;
* `GET /api/brokers/schema` gives the section on its own, in the same shape:

```json
{
  "section": "brokers", "title": "Brokerage accounts", "key": "mapping", "multiple": true,
  "backends": [
    { "name": "tradier", "label": "Tradier", "help": "...",
      "fields": [
        { "key": "credentials.token", "label": "Access token", "kind": "secret", "required": false, "needed": true,
          "help": "... Saved encrypted and never shown again; or type ${NAME} to read the server's environment variable NAME" },
        { "key": "credentials.account", "label": "Account number", "kind": "secret", "required": false, "needed": true, "help": "..." }
      ],
      "environments": [
        { "id": "paper", "label": "Sandbox (paper money)", "real_money": false, "hosts": ["sandbox.tradier.com"], "default": true },
        { "id": "live", "label": "Live brokerage account (real money)", "real_money": true, "hosts": ["api.tradier.com"], "default": false }
      ],
      "capabilities": { "options": true, "multileg": true, "lookup_by_client_id": true, "option_listings": true } }
  ],
  "common": [
    { "key": "environment", "kind": "select", "options": ["paper", "live"], "default": "paper", ... },
    { "key": "limits.max_order_value", "kind": "number", "required_for_live": true, ... },
    { "key": "limits.max_orders", "kind": "integer", "min": 0, ... },
    ...
  ],
  "actions": [ { "id": "test_connection", "label": "Test connection" } ]
}
```

A credential is `required: false` so a connection can be saved before its keys are
at hand; `needed: true` marks the ones it cannot trade without, which the
dashboard lists as missing. Every credential is a `secret` field, account numbers
included. `GET /api/brokers/{name}/settings` gives one connection's current values
(`{name, description, mapping, environment, real_money, hosts, credentials,
limits, missing}`, credential sources only).

## Safety

Several layers, all enforced by the server outside the strategy:

| Layer | What it does |
| --- | --- |
| Connection `limits` + the Deploy dialog | `max_order_value`, `max_position_value`, `max_orders`, `symbols`. Both apply and the **stricter** wins; a deployment can tighten a connection's limits but never loosen them. A breach is refused before any request is sent. |
| Kill switch | Global. While on, no deployment can **buy**; selling and cancelling still work so positions can be closed. |
| Emergency stop | Kill switch on, every brokerage deployment paused, its working orders cancelled. Positions stay open; use **Flatten** per deployment to close them. Resuming is refused until the kill switch is turned off. |
| Pause, stop | Working orders at the brokerage are cancelled first, so nothing a strategy can no longer manage is left resting. Positions are left alone unless you choose to close them. |
| Max drawdown | Cancels working orders, closes positions and pauses (as for any deployment). |
| Sizing | Buys are cut to the account's buying power; sells to what the strategy holds (no accidental shorting). The guard also refuses any sell larger than what the account holds **minus sells already working**, so two resting exits for the same shares (a stop and a take-profit) cannot both be placed: the second is refused. Use one exit at a time until one-cancels-other orders are supported. |
| Options | Values are per contract (× the contract size the brokerage reports, 100 by default); uncovered short options are refused; spreads must cover every short leg ([tradier.md](tradier.md#safety-checks-for-options)). |
| No silent retries | Only reads are retried (once). An order is never re-sent unless the brokerage confirms it does not have it. |

Limits apply per run of the server: after a restart `max_orders` counts from
zero again.

### Real money

A connection with `"environment": "live"` can only be used when **all** of these
hold:

1. the server was started with `--allow-live`;
2. the connection has both `max_order_value` and `max_position_value` (its own or
   from the deployment);
3. the deployment uses a real price feed (a broker or market-data provider feed), not a
   simulated or replayed one;
4. you type the connection's name in the Deploy dialog to confirm.

A live deployment is **not resumed automatically** after a server restart: it
comes back paused and says so. Do not run Studio on a network you do not
control: it speaks plain HTTP (see [studio.md](studio.md#security)).

## What happens on a restart

Orders are placed with a client id (`<deployment>-<n>`). Every call to the
brokerage and its answer is written to the deployment's `log.jsonl` next to the
bars. After a restart the engine is rebuilt by replaying the bars with those
**recorded answers**, so nothing is sent again and the strategy is back in the
same state with the same positions and orders. If the log ends in the middle of a
wake-up (a crash between sending an order and writing its answer), the replay
**never sends it again**: it looks the order up by its client id, and uses it if
the brokerage has it. If the brokerage has no such order, or cannot look orders
up by client id, nothing is sent and the deployment stops with an error asking
you to check the account. Reads and cancels past the end of the log still go
through, since they cannot add risk. Only once the whole log has replayed does
the deployment talk to the brokerage normally. If the strategy now asks for something
different from what was recorded the deployment stops with "restart recovery
diverged" rather than guess. If the credentials are missing after a restart, the
deployment is restored (state from the log) but stays paused, saying why.

## API

| Request | Purpose |
| --- | --- |
| `GET /api/brokers` | Connections (mapping, paper or live, hosts, limits), readiness, missing credentials, `kill_switch`, `allow_live` |
| `GET /api/brokers/schema` | The Brokerage accounts section of Settings: every mapping's form ([above](#in-settings)) |
| `GET /api/brokers/{name}/settings` | One connection's settings: credential sources, never values |
| `POST /api/brokers/import` `file or [files]` | Save mappings and connections from `eztrading-config` JSON; replies with what was saved and what was refused, and why |
| `PUT /api/brokers/connections/{name}` `{"type", "values"}` | Add or edit a connection (a `name` in the body must match); values left out are kept |
| `DELETE /api/brokers/connections/{name}` | Remove a connection no running deployment uses |
| `GET` / `PUT` / `DELETE /api/brokers/mappings/{api}` | Read, add or replace (its `api` must match), or remove a mapping no connection uses |
| `POST /api/brokers/connections/{name}/sign-in` | Start a sign-in in the browser; replies with the address to `open` |
| `POST /api/brokers/sign-in` `{"state", "code", "iss"?}` | Finish it, with what the browser came back to `/broker-sign-in` with |
| `POST /api/brokers/{name}/test` `{"symbol"?}` | Read-only check: credentials, account, positions, open orders, a quote. Never places an order. |
| `POST /api/brokers/kill` `{"on": true\|false}` | Kill switch |
| `POST /api/live/emergency-stop` | Kill switch on, pause and cancel as above |
| `POST /api/live` with `"execution": {"kind":"broker","broker":"name","limits":{...},"confirm":"name"}` | Deploy through a connection; `feed` may be `{"kind":"broker","broker":"name","symbols":[...],"tick_ms":60000}` |
| `POST /api/live/{id}/cancel-orders` | Cancel the deployment's working orders |

## Writing an adapter in Rust

Only for what a mapping cannot express (see above). Implement `ezt_broker::Broker`
(`account`, `positions`, `quote`, `place_order`, `cancel_order`, `order`,
`open_orders`; optionally `place_multileg`, `option_expirations`, `option_strikes`,
`option_chain`, `trading_hours`;
`on_bar` for simulated brokers). Wrap it
in `Guarded`, `Recording` and `Replay` exactly as `Brokers::trading` does in
`core/studio/src/brokers.rs` to get limits and restart recovery.
`PaperBroker` is the reference implementation, and `ezt_broker::fake` is a
stateful fake brokerage you can test against.

## What was tested

* Unit and integration tests for the paper broker (market/limit/stop, gaps, cash
  and holdings limits, idempotent client ids), the guard, record/replay and
  divergence detection, and the generic adapter with the example Alpaca and
  Tradier mappings against two fake brokerages with different dialects (errors vs
  outages, lost replies, wrong credentials, secret redaction, single-object/`"null"`
  lists, options, spreads, per-contract sizes); mapping and connection checks
  (credentials only from the names given, requests only to the mapping's hosts,
  live connections never redirected).
* The MCP side against a local imitation of Robinhood's server (`ezt_broker::fake_mcp`):
  reads, orders, lost replies, tools that changed, the whole sign-in, renewal by several
  deployments at once, a sign-in taken back, and a bot trading through it.
* Studio tests: orders reaching a broker, strategy trading through a brokerage,
  restart recovery without re-sending, a crash between sending and logging an
  order, outages, missing credentials after a restart, limits, the kill switch and
  emergency stop, the live-money gate, and the HTTP API.
* A browser run against `ezt-fakebroker`: test button, deploy dialog, orders and
  fills, cancel, kill switch and emergency stop.

**Not tested:** any real brokerage, real money, market-hours behaviour,
rate limits, partial fills from a real venue, long soak runs.
