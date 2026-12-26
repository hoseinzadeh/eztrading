# Market-data providers

EZTrading reads prices through **provider mappings**: JSON files that describe a
data API (where it is, which keys it needs, how to ask for bars and quotes, and
where the numbers are in its replies). One generic engine (`core/data`) runs
every mapping, so adding a provider is writing a file, not code.

Nothing is built in. Every provider is a record you add yourself: with one of the
buttons in Studio's **Settings → Market data**, by importing its mapping as a JSON
file, or by writing it in the dashboard. A button imports one of the examples in
`examples/data-providers/` when you press **Connect**; nothing loads them
automatically:

| Example | History | Live prices | Key |
| --- | --- | --- | --- |
| `twelvedata.json` | 1min to 1month (`/time_series`) | WebSocket stream; `/price` quotes | `TWELVEDATA_API_KEY` |
| `alpaca.json` | 1min to 1h, 1day (`/v2/stocks/{symbol}/bars`) | WebSocket stream of trades; latest trade | `ALPACA_KEY_ID`, `ALPACA_SECRET_KEY` |
| `tradier.json` | 1/5/15min (`/v1/markets/timesales`), 1day/1week/1month (`/v1/markets/history`) | polled quotes (`/v1/markets/quotes`) | `TRADIER_TOKEN` |
| `massive.json` | 1min to 1h, 1day (`/v2/aggs`) | polled snapshot (paid plans) | `MASSIVE_API_KEY` |
| `tiingo.json` | 1min to 30min (`/iex`), 1day (`/tiingo/daily`) | polled quotes (`/iex`) | `TIINGO_TOKEN` |
| `eodhd.json` | 1/5min, 1h (`/intraday`, paid plans), 1day (`/eod`) | polled delayed quotes (`/real-time`) | `EODHD_API_TOKEN` |
| `coinbase.json` | 1/5/15min, 1h, 6h, 1day (`/products/{symbol}/candles`) | WebSocket stream; ticker | none |
| `binanceus.json` | 1min to 12h, 1day (`/api/v3/klines`) | polled price | none |

All eight are tested only against local stand-ins
(`core/data/tests/providers.rs`), **not against the real services**. What each
plan includes is from the providers' own pages in December 2026, and may change.

* **Alpaca**: on the free plan, bars under a day and live prices come from the
  IEX exchange alone, a small part of all trades. With a paid data plan, change
  `feed` to `sip` in the mapping and `/v2/iex` to `/v2/sip` in the stream's
  address. Daily bars cover the whole market.
* **Tradier**: the example points at the sandbox (`https://sandbox.tradier.com`),
  whose data is delayed by 15 minutes. For real-time data set its API address to
  `https://api.tradier.com` and enter your production token.
* **Massive** (formerly Polygon.io): the free plan has two years of end-of-day
  history and 5 requests a minute. When that runs out, a load waits and goes on.
* **Tiingo**: daily bars are adjusted for splits and dividends. Each plan has an
  hourly and a daily limit.
* **EODHD**: the free plan has a year of end-of-day history and 20 requests a
  day. A symbol without an exchange is read as a US one (`AAPL` is `AAPL.US`).
  Daily bars are adjusted; bars under a day are not.
* **Coinbase**, **Binance.US**: public prices only; neither can trade. Write
  pairs as `BTC/USD`.

Some well-known services have no example because their API doesn't fit this
engine or a backtest: Finnhub (a free key has no price history, and bars come as
separate columns), Alpha Vantage (a free key gets the latest 100 daily bars, and
no date range), Kraken (only the latest 720 bars of each size) and Marketstack
(100 requests a month on the free plan).

## Where mappings and keys are stored

Provider mappings and the settings of their keys are records in the platform
database (see [database.md](database.md)), read through one interface,
`ezt_data::ConfigSource`. Two kinds are used, and both are checked when saved or
imported (`ezt-db kinds` lists them):

| Kind | One record per provider |
| --- | --- |
| `data_provider` | the mapping |
| `data_provider_keys` | where each of its keys comes from, and the address it was set for |

A key value typed in Studio is not kept in the key record. It is a database
secret named `data_provider/<provider>/<KEY>`, encrypted with the master key
(AES-256-GCM), and the record only refers to it (`{"$secret": "..."}`). With a
shared database, saving a value needs the master key (`EZTRADING_MASTER_KEY`,
`master_key_file` or `master_key_command`); keys read from an environment variable
or a file work without one. For its own database (no `--db-url`) Studio needs no
setup: if no master key is set it makes one and keeps it in
`<workspace>/.studio/master.key`, readable only by its user. That key sits beside
the database, so it protects no more than the file permissions do; set
`EZTRADING_MASTER_KEY` to keep it elsewhere.

Studio uses the database given with `--db-url`. Without one it keeps a SQLite
database in the workspace (`<workspace>/.studio/data.db`, folder owner-only).
The data server uses the database options every server takes (`--db-url`, see
[database.md](database.md)); with srvman it gets the same database as the rest
of the cluster.

To add a provider:

* **Dashboard**: **Settings → Market data**: pick a provider and paste its key.
  For any other, *Import a file* to paste or pick an import file (or one mapping,
  or a list), or *Write one by hand*.
* **API**: `POST /api/data-providers/import` with an import file, one mapping or
  a list, or `PUT /api/data-providers/{name}`.
* **Command line**: `ezt-db import examples/data-providers/tradier.json`.
* **Data server**: `datasrv --import /path/to/my-provider.json` (repeatable;
  `import = [...]` in `system.toml`). Imported providers are stored, so later
  runs need only `--provider`.

An import checks everything in it before it stores any of it.

### Import files

The examples are import files, the format `ezt-db export` writes:

```json
{
  "format": "eztrading-config",
  "version": 1,
  "configs": [
    {"kind": "data_provider", "name": "my-provider", "body": {"name": "my-provider", "base_url": "https://api.example.com", "...": "..."}},
    {"kind": "data_provider_keys", "name": "my-provider", "body": {"MY_KEY": {"value": {"$secret": "data_provider/my-provider/MY_KEY"}}, "host": "api.example.com"}}
  ],
  "secrets": {"data_provider/my-provider/MY_KEY": "the value"}
}
```

A file imported through Studio or the data server can't make a key come from an
environment variable or a file (`{"env": ...}`, `{"file": ...}`, in a key record
or under `secrets`): whoever wrote the file would choose what the server reads.
Choose those in Studio's settings, in `[servers.datasrv.keys]`, or with
`ezt-db import` on a file you wrote yourself. These imports also take only the
two kinds above and secrets named `data_provider/...`; other settings go through
`ezt-db import` or Studio's settings import.

Keys are chosen for each provider: the value itself (an encrypted database
secret, never sent back to the browser), an environment variable of the server,
or a file on the server. The data server also takes `--key-file NAME=/path` and
`--key-env NAME=VARIABLE`; with srvman, the `[servers.datasrv.keys]` table of
`system.toml`.

### Rules for keys

A mapping only **names** its keys (`"keys": [{"name": "MY_KEY"}]`) and refers to
them as `${MY_KEY}` in headers, query parameters or stream settings. A value is
looked up in this order:

1. given explicitly to the program (`datasrv --key-file` / `--key-env`);
2. set in Studio for this provider (the value, or the environment variable or
   file to read it from), **only while the provider still points at the address
   it was set for** (change the address and you must set the key again, so an
   edited mapping cannot carry a key to another server);
3. the environment variable of the same name, **only if** you allowed it with
   `EZT_DATA_KEYS=MY_KEY,OTHER_KEY`, or every address the provider uses came
   from your own `*_URL` variables (a local stand-in). No provider is trusted
   with an environment key otherwise.

These are the same three choices a brokerage connection offers for its
credentials (environment variable, file on the server, or a secret the server
saves). Key files must be absolute paths; at most 16 KiB is read and
surrounding whitespace is ignored.

A mapping can only use keys it declares, can only send requests to its own
`base_url` host (absolute URLs elsewhere are refused, redirects are not
followed), and key values are removed from every error message. Keys are never
written to the mapping, the deployment, the logs or the command line.

## Writing a mapping

The smallest useful mapping: a quote endpoint.

```json
{
  "name": "myprovider",
  "description": "Stocks from Example Data.",
  "base_url": "https://api.example.com",
  "keys": [{ "name": "EXAMPLE_KEY", "label": "API key", "help": "Account page > API" }],
  "headers": { "Authorization": "Bearer ${EXAMPLE_KEY}" },
  "quote": { "path": "/v1/quote", "query": { "symbol": "{symbol}" }, "at": "data", "map": { "last": "price" } }
}
```

### Top level

| Field | Meaning |
| --- | --- |
| `name` | Lower-case letters, digits, `-` and `_`; the name the provider is stored and chosen under. |
| `description`, `docs_url` | Shown in Settings. |
| `base_url` | Root of the REST API. |
| `base_url_env` | Environment variables (ending in `_URL`) that replace `base_url` on the server, e.g. for a local stand-in. |
| `keys` | The secrets the API needs: `name` (upper case), `label`, `help`. |
| `headers`, `query` | Sent with every request; may use `${KEY}`. |
| `timeout_secs` | Per request (default 15). |
| `min_request_interval_ms` | Spacing between requests, for rate limits. |
| `rate_limit_wait_ms` | How long to wait before asking again when the API answers HTTP 429 (at most 5 times). Without it, 429 is an error. |
| `time_zone` | IANA zone of times written without an offset, in requests and replies (default UTC). |
| `symbols` | `case` (`as_is`, `upper`, `lower`) and `rename` (`{"BTC/USD": "BTCUSD"}`); `slash`, what `/` becomes (`"-"` makes `BTC/USD` into `BTC-USD`, `""` into `BTCUSD`); `suffix`, added to a symbol that has no `.` (`".US"`). |
| `bar_sizes` | Sizes the API serves itself: our name → the API's word, e.g. `{"1min": "1min", "1day": "daily"}`. |
| `errors` | `when` (condition marking an error reply that came with HTTP 200), `message` (where its text is), `no_data` (condition for "no bars in this range", treated as an empty page). |
| `history`, `quote`, `earliest`, `markets`, `trading_hours`, `stream` | Endpoints, below. |

**Bar sizes** are written `<count><unit>` with units `s`, `min`, `h`, `day`,
`week`, `month` (`1min`, `15min`, `4h`, `1day`, `1week`). Any size that is a
whole multiple of one the API serves is built by merging bars: minutes and hours
are aligned to the Unix epoch (UTC), weeks start on Monday, months on the 1st.

### Requests

Every endpoint is a request: `path` (joined to `base_url`), optional `method`
(`GET` by default), `query`, `body` (JSON, for POST APIs) and `at`, the place in
the reply where the useful object or list is.

**Paths** into replies use dots and indexes (`data.items[0].price`), and `|` for
alternatives tried in order (`timestamp|time`). **Conditions** are `path=value`,
`path!=value`, `path~text` (contains, ignoring case) or a bare `path` (present
and not empty/false), joined with `&`.

**Placeholders** in paths, query values and bodies: `{symbol}`, `{bar_size}`
(the API's word), `{start}`, `{end}`, `{limit}`, and `{symbols}` or
`{each_symbol}` in stream subscriptions.

### `history` (a list)

One entry per endpoint; use `bar_sizes` on an entry when the API has different
endpoints for different sizes (as Tradier does).

| Field | Meaning |
| --- | --- |
| `bar_sizes` | Sizes this endpoint serves (default: all). |
| `time_format` | How `{start}`/`{end}` are written: `unix`, `unix_ms`, or a strftime pattern like `%Y-%m-%d %H:%M:%S`. |
| `limit`, `page` | Most bars per reply, and whether the API returns the newest (`backward`, default) or oldest (`forward`) part of a range that is too long. Further pages are fetched automatically. A range that needs more than 500 requests is refused with a message, never cut short. |
| `more` | Condition on the whole reply that says there is another page, for APIs that say so (`next_page_token`) instead of filling every page. |
| `window_bars`, `window_days` | The longest range one request may ask for, in bars or in days. Longer ranges are fetched in pieces, newest first. |
| `map` | Paths inside each bar: `time`, `close` (required), `open`, `high`, `low`, `volume`, `time_format`, `adjusted_close`. Times may be Unix seconds or milliseconds, or text (detected; a plain date is midnight UTC). `"time_format": "utc_date"` keeps only the date, for daily bars stamped at another hour. With `adjusted_close`, all four prices are scaled by adjusted close / close. |
| `meta` | Descriptive fields from the whole reply (exchange, currency…). |

### `quote`

`map` has `last` (or `bid` and `ask`, whose middle is used) and optionally
`open high low close volume time`. `poll_secs` says how often live prices may be
polled.

### `earliest`, `markets` (optional)

`earliest` finds the first time the API has history for (`time`: path).
`markets` lists markets with `name` and `open` (required) and `code country
opens_in closes_in opens_at closes_at`; the data server uses it to skip fetches
while a market is closed.

### `trading_hours` (optional)

Where the API says when its market is open, for
[trading calendars](settings.md#filled-from-a-provider). Brokerage mappings have the same part. The
request is as above; `at` is the list of days.

```json
"trading_hours": {
  "name": "us-stocks",
  "path": "/v1/markets/calendar",
  "query": { "year": "{year}", "month": "{month}" },
  "at": "calendar.days.day",
  "time_zone": "America/New_York",
  "closed_when": "status=closed",
  "map": { "date": "date", "open": "open.start", "close": "open.end" },
  "days_back": 365
}
```

| Field | Meaning |
| --- | --- |
| `name` | What to call the calendar, unless you give it another name. |
| placeholders | `{start}` and `{end}` (`YYYY-MM-DD`); or `{year}`, with or without `{month}`, for an API that answers a year or a month at a time: it is then asked once for each. |
| `time_zone` | The market's own (IANA name). |
| `map` | Of each day: `date` (`$key` when the list is an object whose keys are the dates), `open`, `close` (`09:30`, `0930`, or a full time with its offset). |
| `when` | Use only the days that meet this condition, e.g. `exchange=NYSE`. |
| `closed_when` | Condition that marks a day without a session. |
| `hours` | For an API that lists only the days that differ: the regular hours, e.g. `["Mon-Fri 09:30-16:00"]`. |
| `regular` | The same, for an API that has the regular hours in its reply: paths to `days`, `open` and `close`. |
| `days_back`, `days_ahead` | How far to ask (730 and 365). |

Without `hours` and `regular` the API is taken to list every trading day: the weekly hours are
worked out from the list, and a day it leaves out is closed. If the API refuses a far-off month,
the calendar ends before it.

### `stream` (optional)

Live prices over a WebSocket: `url`, `url_env`, `query`, `headers`, `subscribe`
(the message sent after connecting; `{symbols}` joined with `separator`, or a
list like `["{each_symbol}"]`, which gets one item per symbol),
`heartbeat` (`every_secs`, `message`), `at`, `when` (which messages are prices),
`map` (`symbol`, `price` required; `time`, `volume`) and `volume`
(`cumulative` for a day's running total, or per trade). `error_when` (a
condition on a message) ends the stream with the text at `error_message`. Without a stream, live
prices are polled from `quote`.

The full schema is served by Studio at `GET /api/data-providers/schema` and
comes from `ezt_data::Spec::schema()`.

## Settings

Studio's API, for the Settings page:

| Route | |
| --- | --- |
| `GET /api/data-providers` | `providers` (status of each) and `settings` (the section described below) |
| `GET /api/data-providers/schema` | JSON Schema of a mapping |
| `GET/PUT/DELETE /api/data-providers/{name}` | read, create or replace (body: the mapping), remove (also removes its saved keys) |
| `PUT/DELETE /api/data-providers/{name}/keys/{KEY}` | set where a key comes from (`{"value": "..."}`, `{"env": "VARIABLE"}` or `{"file": "/path"}`) or clear it; a value is never returned |
| `POST /api/data-providers/import` | store one mapping or a list (`{"imported": [...], "providers": [...]}`) |
| `POST /api/data-providers/{name}/test` | ask for a quote (or the latest bars, also when the key's plan has no live quotes) for `{"symbol": "AAPL"}`; the symbol is required |

`settings` has the same shape as the database section (`com::db::settings_schema`):

```json
{ "section": "data", "title": "Market data", "key": "provider",
  "backends": [ { "name": "tradier", "label": "tradier", "help": "...", "ready": false, "bar_sizes": ["1min", "..."],
                  "fields": [ { "key": "TRADIER_TOKEN", "label": "Access token", "kind": "secret", "required": true,
                                "help": "...", "sources": ["env", "file", "store"],
                                "set": false, "origin": null, "source": null, "note": null },
                              { "key": "base_url", "label": "API address", "kind": "text", "default": "https://sandbox.tradier.com" } ] } ],
  "common": [ { "key": "mapping", "label": "API mapping", "kind": "json" } ],
  "mapping_schema": { "...": "JSON Schema of a mapping" },
  "actions": [ { "id": "test_connection" }, { "id": "add" }, { "id": "import", "label": "Import JSON" }, { "id": "remove" } ] }
```

`secret` fields never carry a value: `set` says whether one exists, `origin`
where it comes from (`settings`, `environment`, `file` or `explicit`) and
`source` which variable or file the settings name. `sources` lists the choices a
page can offer, as for brokerage credentials.

## Using a provider

* **Studio live deployments**: feed *Market-data provider*. Pick the provider,
  the symbols, and either *latest quote at each poll* (each poll is one bar) or
  a bar size (each finished bar is applied once). Deployments saved with the old
  `twelve_data` feed load as quotes from a provider you added under the name
  `twelvedata`; without one they report that it is missing.
* **Studio backtests**: source *Data provider* in the Backtest tab loads a
  symbol's history for a date range or the most recent bars, and saves it in
  the database (kind `data_history_cache`) so the same backtest later needs no
  request; see [studio.md](studio.md#history-from-a-data-provider).
* **Data server**: `datasrv --provider tradier --symbols AAPL,MSFT --bar-sizes 1min,5min,1day
  --history-bars 5000 --key-file TRADIER_TOKEN=/etc/eztrading/tradier-token`
  (or `provider`, `bar_sizes`, `history_bars` and a `[servers.datasrv.keys]`
  table in `system.toml`, e.g. `TRADIER_TOKEN = { file = "/etc/eztrading/tradier-token" }`).
  `--provider` and `--symbols` are required; there is no default provider.
  Bar sizes default to those the provider serves; others that are multiples of
  them are built. A key written as a plain value in `system.toml` is passed in
  the data server's environment over SSH, so prefer `file` or `env`.
  If the live feed fails, the data server reconnects after `--reconnect-secs`
  (default 5) and keeps trying. Its own websocket, where clients get live
  prices, listens on `--ws-addr` (default `127.0.0.1:9231`, this machine only;
  `ws_addr` and `reconnect_secs` in `system.toml`). The data server has no
  built-in database password; it reads providers and keys from the database.
* **Library**: `ezt_data::Registry::with_config(com::db::DataConfig::open(&db_config)?).open("tradier")?.history("AAPL", &"5min".parse()?, start, end)`;
  `registry.history_cached(...)` and `registry.last_bars_cached(...)` do the
  same through the saved history
  (`ezt_data::MemoryConfig` keeps records in memory, for tests).

## Testing a mapping without a key

Point it at a local stand-in through its `*_URL` variable, e.g.
`TWELVEDATA_API_URL=http://127.0.0.1:3030` with `tools/fake_twelvedata.py` for
the imported Twelve Data example, and
look at `core/data/tests/providers.rs` for stand-ins written in Rust.
