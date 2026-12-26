# Settings

Everything you can adjust in EZTrading is in Studio's **Settings** page: servers, limits, the
service cluster, the AI assistant, the compiler, and the connections to outside services
(data providers, brokerages, databases, inference providers). Nothing needs to be changed in
the code.

The page is built from a schema. Each part of the platform registers its own **sections**, and
the page, the API, validation, storage and secret handling come for free.

## Where a value comes from

For each field, the first of these that is set wins:

1. A command-line flag (for example `ezt-studio --port 9000`). The page shows the field as
   locked, with "set by command line".
2. The value saved in Settings.
3. The field's environment variable, if it has one (listed under the field and below).
4. The default.

A field marked **restart** takes effect the next time Studio starts; the page says which
sections are waiting for a restart. Everything else applies at once.

The page has two groups. **Connections** holds what you connect: AI, market data, brokerage
accounts, notifications and the database. **Studio** holds how Studio itself works, and rarely
needs a change.

## Studio's own sections

| Section | Fields (environment variable) |
| --- | --- |
| Server | listen address (`127.0.0.1`), port (`8787`), extra host names, largest request (2048 KiB). All need a restart. |
| Accounts (the owner's only) | who can create an account on the sign-in page: `off`, `approval` (default) or `open` (`EZT_SIGN_UP`); the email notification channel that sends password-reset links (`EZT_ACCOUNT_EMAIL_CHANNEL`; `terminal` prints them in Studio's output, for trying it on `localhost`); the address in emailed links (`EZT_SITE_URL`, default: the address the request came to). Applied at once. See [studio.md](studio.md#accounts-and-sign-in). |
| Limits | largest strategy or test file (256 KiB), tests per file (200), deployments kept (50), deployments running at once (10), bars per deployment, activity events kept in memory, feed failures in a row before pausing, largest deployed strategy; and how many [backtests of connected apps](ai-apps.md#what-an-app-can-do) are kept (30), the space they may take together (50 MiB) and for how long (48 hours). Applied at once. |
| Parameter sweeps | for [sweeps](ai-apps.md#trying-many-parameter-values): most combinations (200), longest run time (45 s), backtests side by side (2), the share of prices kept for the test period (30%), and when to warn: under this many closed trades (20) and over this gap between training and test (50%). Applied at once. |
| Simulated trading costs | the fee and the slippage of a trade, both in basis points (100 bps is 1%; 0). Used by backtests and practice bots that do not name their own. Also when a backtest's market orders fill: `same_close` (default) or `next_open` ([the difference](studio.md#when-orders-fill)). A bot keeps the costs it started with. Orders at a brokerage never get them. |
| Service cluster | srvman address (`EZT_SRVMAN`), request timeout (20 s), build timeout (300 s), deploy tasks kept (50), subscription length (365 days). Has a **Test** button. |
| Strategy assistant (in the AI section, with the AI connections) | on/off, AI connection (empty = the default one), model (empty = the connection's), longest answer per turn (16000 tokens), temperature, reasoning effort, timeout (600 s), retries, wait for the connection's rate limit, turns per task, largest strategy, longest description (8000 characters), prompts folder. Applied to the next request. Keys belong to the [AI connections](inference.md), not to this section. |
| AI connections | The AI providers (provider mappings) and the connections that use them: add, edit, copy, remove and test them, and see each connection's key source, today's usage and cost limit. Keys are entered here and never shown again. See [AI connections](inference.md#the-settings-page). |
| Trading calendars | The trading hours of each market, for strategies that read `session`. See [below](#trading-calendars). |
| Compiler | compiler path (`EZT_COMPILER`), standard library folder (`EZT_STDLIB`, `package/libs`), compile timeout (30 s). Restart. |

The defaults are the values that used to be in the code, so an existing setup behaves the same.

## Trading calendars

A strategy can ask where it is in the trading day with
[`session`](sml-language.md#the-trading-session). The hours are yours to set: Studio comes with
none. Add a calendar for each market under **Settings → Trading calendars**:

| Field | Example |
| --- | --- |
| Time zone | `America/New_York` (summer time is taken care of), `UTC` |
| Regular hours, one line per day or range of days | `Mon-Fri 09:30-16:00`, or `24 hours` for a market that never closes. Hours that end at or before they start open the evening before: `Mon-Fri 18:00-17:00`. |
| Closed days | `2026-12-25` |
| Days with other hours | `2026-12-24 09:30-13:00` |
| Symbols | The symbols it is for; `*` stands for any text: `*/USD` |
| Use for symbols that no calendar lists | For the market you trade most |

**Test** shows the next seven days as the strategy will see them. Mistakes are refused when you
save.

Two files to start from are in [`examples/calendars/`](../examples/calendars/): `us-stocks.json`
(New York Stock Exchange, closed and half days of 2026 to 2028, as the exchange published them) and
`around-the-clock.json`. Use **Import JSON**; nothing loads them by itself. For prices from other
years, add those years' dates, and add new ones as the exchange publishes them.

A bot keeps the calendar it started with, also when it restarts. Changes apply to runs you start
afterwards.

## Where settings are kept, and JSON files

Settings go through one storage interface, `SettingsStore` (`load` and `save` of two JSON
documents: the values, and the secrets kept apart). Start Studio with `--db-url` (or
`EZTRADING_DB_URL`), for example `ezt-studio --db-url mysql://ez@127.0.0.1:3306/eztrading`, and it
keeps every section and connection in the platform database through `com::db::DbSettingsStore`,
shared with the servers, with secrets encrypted under the master key (`EZTRADING_MASTER_KEY`; see
[database.md](database.md)). Only the database's own connection stays in the environment. Without
`--db-url`, Studio uses `FileStore`, files in the workspace's `.studio/` folder, and the Settings
page says so. A connection added here and a record imported with `ezt-db import` are the same
thing, so either way of setting things up shows in both. A store can also report a problem to fix
(`SettingsStore::warning`): when the database has no master key, secrets can't be saved, and the
page says so at the top with how to set one.

**Export JSON** downloads every saved value as `eztrading-settings.json`
(`{"format": "eztrading-settings/1", "sections": {...}}`). Secret values are never in it; a
secret that reads an environment variable is written as `"${NAME}"`. **Import JSON** loads such
a file: values are replaced, connections with the same name are edited and new ones added. Every
value is checked as if typed on the page and, if any is invalid, nothing changes. Sections this
Studio doesn't have are skipped and listed. A file you write by hand may give secrets as values;
they are stored like secrets typed on the page.

## Secrets

Fields of kind `secret` (API keys, passwords, tokens) are handled differently from everything else:

* **Write-only.** The browser can set or clear a secret, never read it. The page and
  `GET /api/settings` only say whether it is set and where it comes from.
* **Stored apart.** Ordinary values are saved in `<workspace>/.studio/settings.toml`; secrets in
  `<workspace>/.studio/secrets.toml`, which is created owner-only (`0600`) inside an owner-only
  folder (`0700`). The folder has a `.gitignore` of `*`, so neither file is committed even when
  the workspace is inside a repository. Both are written atomically.
* **Or not stored at all.** Instead of the value, type `${NAME}` to read it from the environment
  variable `NAME` when it is needed. Only the reference is saved.
* **Not sent to the wrong place.** When you change a connection's address or URL (or its type)
  and do not re-enter its secrets, the saved secrets are removed rather than sent to the new
  address. The same rule applies to the **Test** button.
* **Not logged.** Secrets are never printed, and test results are scrubbed of them.

**Saved secrets by id.** Code that refers to a secret by name rather than through a field reads
it from **Settings → Saved secrets**, kept in the same owner-only `secrets.toml`. They are
write-only too: the page lists the ids, never the values. In Rust, `settings.secret_store()` is
the lookup function to hand over. (Brokerage accounts don't need this: they are connections in
the **Brokerage accounts** section, so their keys are secret fields like any other.)

Secrets are not encrypted at rest: the protection is the file's permissions, the same as an
`~/.ssh` key or a `.env` file. If you need more, use `${NAME}` references and keep the values in
your secret manager or service environment.

## Who can change settings

Besides [signing in](studio.md#accounts-and-sign-in), settings can be changed from the page only when:

* Studio listens on loopback (`127.0.0.1`, `::1` or `localhost`), the default; or
* Studio was started with the environment variable `EZT_SETTINGS_TOKEN`. Then every change and
  every test must carry that token in the `X-Settings-Token` header. The page asks for it once
  and keeps it only for the browser tab. Tokens are compared in constant time.

When Studio listens beyond loopback without a token, the page is read-only. Tests count as
changes, because they use the saved secrets to contact other services.

## HTTP API

| Endpoint | Purpose |
| --- | --- |
| `GET /api/settings` | The schema, every value (secrets as `{set, source}`), whether the page may edit, and the sections waiting for a restart |
| `PUT /api/settings/{section}` `{values}` | Change fields of a section. A key left out is kept; `null` resets it to the default (or clears a secret). |
| `POST /api/settings/{section}/connections` `{name, type, values}` | Add a connection |
| `PUT /api/settings/{section}/connections/{name}` `{type?, rename?, values}` | Edit, rename or change its type |
| `DELETE /api/settings/{section}/connections/{name}` | Remove it, with its secrets |
| `POST /api/settings/{section}/test` `{name?, type?, values}` | Test values before saving (for a saved connection, empty secrets come from it) |
| `POST /api/settings/{section}/connections/{name}/test` | Test a saved connection |
| `PUT /api/settings/saved-secrets/{id}` `{value}` | Save a secret by id (1 to 40 letters, digits, `-` or `_`) |
| `DELETE /api/settings/saved-secrets/{id}` | Remove a saved secret |
| `GET /api/settings/export` | Every saved value as JSON, without secret values (needs the token like a change) |
| `POST /api/settings/import` `{format?, sections}` | Merge a JSON file in, all or nothing |

Errors: 400 for an invalid value, 403 without permission, 404 for an unknown section or
connection, 409 for a duplicate name.

## Adding a section (for other parts of the platform)

A section is either a single form (`Section::single`) or a list of named connections
(`Section::connections`) whose entries each have a **type**: for example a *Data providers*
section with types *Twelve Data*, *Polygon* and *Custom REST*. Register it at start-up, next to
`config::register` in `core/studio/src/main.rs`:

```rust
use studio::settings::{ConnectionType, Field, Section, Settings, TestStep};

pub fn register(s: &Settings) {
    s.register(
        Section::connections("data", "Data providers", vec![
            ConnectionType::new("twelvedata", "Twelve Data", vec![
                Field::url("rest_url", "REST address").default("https://api.twelvedata.com").required(),
                Field::url("ws_url", "Streaming address").default("wss://ws.twelvedata.com/v1/quotes/price"),
                Field::secret("api_key", "API key").env("TWELVEDATA_API_KEY").required(),
                Field::integer("max_symbols", "Symbols per stream").default(8).range(1.0, 1000.0),
            ])
            .description("Prices from twelvedata.com"),
        ])
        .description("Where market data comes from")
        .order(20),
    );
    // Another module can add a type to the same section later:
    // s.register_type("data", "Data providers", ConnectionType::new("polygon", "Polygon", fields));

    s.register_tester("data", "twelvedata", std::sync::Arc::new(|c| {
        let key = c.str("api_key"); // the real value, for the test only
        vec![TestStep { name: "reach the API".into(), ok: true, detail: format!("{} answered", c.str("rest_url")) }]
    }));
    s.on_change("data", std::sync::Arc::new(|s: &Settings| {
        // re-read s.connections("data") and reconnect
    }));
}
```

Then read values where they are used: `s.connections("data")` or `s.connection("data", name)`
return each connection with its secrets resolved (`Resolved::str/int/bool/list`), and
`s.str(section, key)`, `s.int`, `s.bool`, `s.list` read single sections. Never copy a resolved
secret into a log, a message or a response.

Field kinds: `text`, `integer`, `number`, `bool`, `select` (with options), `secret`, `url`
(`http`, `https`, `ws`, `wss`), `address` (`host:port`, IPv6 as `[::1]:80`), `path`, `list`, `map` (names mapped to text, entered as
`name = value` lines).
Builders: `.default()`, `.range(min, max)`, `.help()`, `.placeholder()`, `.env("NAME")`,
`.required()`, `.restart()`. Use lowercase letters, digits and `_` for section and type ids and field keys. Connection names
are 1 to 40 letters, digits, `-` or `_`. `Section::max_connections(1)` makes a section where you
set up exactly one backend.

### Describing a section as JSON

Code that shouldn't depend on Studio can describe its settings as data and Studio registers it
with `s.register_json(&schema)`. This is the shape `com::db::settings_schema()` returns:

```json
{ "section": "database", "title": "Database", "key": "backend",
  "backends": [ { "name": "mysql", "label": "MySQL / MariaDB", "help": "...",
                  "fields": [ { "key": "host", "label": "Host", "kind": "text", "required": true, "default": "127.0.0.1" } ] } ],
  "common":  [ { "key": "tables", "label": "Table names", "kind": "map" } ],
  "actions": [ { "id": "test_connection", "label": "Test connection" } ],
  "multiple": false }
```

- Each backend becomes a connection type, with the `common` fields added after its own.
- Without `"multiple": true` you pick one backend (one connection); with it you keep a list,
  as for brokerage accounts or data providers.
- A form with no backends uses `"fields": [...]` instead.
- An action with id `test_connection` shows a **Test** button. Register the test with
  `s.register_tester(section, "", tester)` (empty type: one tester for every backend).
- A field takes `key`, `label`, `kind`, `required`, `default`, `help`, `options` (for `select`),
  and optionally `placeholder`, `env`, `min`, `max` and `restart`. A `secret` can't have a default.

The tester and the code that uses the settings get the values back with
`resolved.to_json("backend")`: one JSON object with the backend under `backend`, ready to
deserialize into the owner's own config type (for the database, `DbConfig`). It holds secrets, so
never log it.

A tester runs on a worker thread, may make network calls, and should return quickly (use its own
timeouts). Each step has a name, whether it passed, and a one-line detail.

## The server cluster

The cluster servers (srvman, datasrv, jobsrv, codesrv) are configured by `system.toml`, not by
Studio. See [cluster.md](cluster.md#configuration).
