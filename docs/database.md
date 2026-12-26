# Database

EZTrading keeps its users, plugins, subscriptions, running bots and all of its configuration (data
providers, brokers, servers, Studio's settings) in a database, with API keys and other secrets
encrypted. The only thing outside the database is how to reach it. Nothing about the database is
fixed in the code: the backend, the connection, the table names and even the SQL come
from configuration, and a new backend plugs in without touching the servers.

Three backends ship with EZTrading, each behind a Cargo feature (all on by default):

| Backend | `backend =` | Use it for |
|---|---|---|
| MySQL / MariaDB | `mysql` (or `mariadb`) | The default, and what existing clusters run: one server every EZTrading machine connects to. |
| PostgreSQL | `postgres` (or `postgresql`) | Managed hosting (RDS, Cloud SQL, Supabase, Neon and the like) and Postgres-compatible databases. |
| SQLite | `sqlite` | One machine, trying EZTrading out, and tests. No server to run; the tables are created on first start. |

Build with fewer backends with `cargo build --no-default-features --features postgres` (for example).

## Configuring the database

`srvman` reads the `[database]` section of `system.toml` and passes the database on to every server
it starts. Each server also takes it on its own command line (`--db-url`, or the `EZTRADING_DB_URL`
environment variable).

```toml
[database]
backend = "postgres"
host = "db.example.com"
port = 5432
name = "eztrading"
user = "ez"
tls = "require"
```

The same connection as one URL:

```toml
[database]
url = "postgres://ez@db.example.com:5432/eztrading?tls=require"
```

| Key | Meaning |
|---|---|
| `backend` | Which backend to use. Defaults to `mysql` when the section has a `host`. |
| `url` | The whole connection as a URL. Keys written next to it win over the URL. |
| `host`, `port` | The database server. |
| `name` (or `database`) | The database to use (default `eztrading`). |
| `user` | The database user. |
| `path` | SQLite only: the database file, or `:memory:`. |
| `tls` | `disable`, `prefer` (default) or `require`. |
| `password_env` | The environment variable that holds the password (default `EZTRADING_DB_PASSWORD`). |
| `password_file` | A file whose first line is the password. `~/` is the user's home. |
| `connect_timeout` | Seconds to wait for the server. |
| `init_schema` | Create missing tables on start. On by default for SQLite, off otherwise. |
| `tables` | Table names, when your database uses other names (see below). |
| `statements` | A file of your own SQL statements (see below). |
| `driver` | The driver to use when `backend` is a name of your own (see below). |
| `options` | Extra options passed to the driver, such as `mode = "ro"` or `journal_mode = "wal"` for SQLite, or the MySQL driver's URL options. |

URL query options set the same keys: `?tls=require&connect_timeout=5&table.users=ez_users`.
Anything else in the query goes to `options`.

URL forms:

```
mysql://root@127.0.0.1:3306/eztrading
postgres://ez@db.example.com/eztrading?tls=require
sqlite:///var/lib/eztrading/eztrading.db     (absolute path)
sqlite:data/eztrading.db                     (relative to the server's working directory)
sqlite::memory:
```

### The password

The password is never written in the repository, printed in logs, or shown in a URL. A server takes
it from, in order:

1. `password` in `[database]` (or `--db-password`). Possible, but avoid it: it sits in a file and
   `srvman` passes it on the command line of each server it starts.
2. The environment variable named by `password_env`, `EZTRADING_DB_PASSWORD` by default.
3. The file named by `password_file` (or `--db-password-file`).

A URL with `password=` in its query is refused. When the password is not in `system.toml`, set
`EZTRADING_DB_PASSWORD` or the password file on every machine that runs a server. For a cluster,
prefer `password_file` (readable only by its owner, `chmod 600`): srvman starts the servers over
SSH, where variables set in shell startup files are often not loaded. `srvman` passes
`password_file` on to every server, never the password itself unless it is written in
`system.toml`.

Older `system.toml` files keep working: a `[database]` section with `host`, `port`, `user` and
`pswd` is read as MySQL with the database `eztrading`. So do the old `--db`, `--db-user` and
`--db-password` options.

### Table names

Every statement refers to its tables by key, so a database with other table names works without
changing any SQL:

```toml
[database.tables]
users = "ez_users"
permissions = "ez_permissions"
plugins = "ez_plugins"
subscriptions = "ez_subscriptions"
bots = "ez_bots"
```

Names must be plain identifiers (letters, digits and `_`).

## Creating the tables

- SQLite creates them on first start.
- For MySQL or PostgreSQL, set `init_schema = true` once (or keep it on), or load the schema by hand.
  For MySQL, `db/schema.sql` still works: `mysql -uroot -p < db/schema.sql`.

The `schema` statements in each backend's statement file are what `init_schema` runs; they only
create tables that don't exist yet.

## Migrations

Changes to the tables come as numbered migrations, kept in each backend's statement file
(`[[migrations]]`, with an `id`, a `name` and the `up` statements). Each server applies the ones not
yet applied when it starts, and records them in the `schema_migrations` table, so an existing database
is brought up to date without a dump and reload. Turn that off with `migrate = false` (for example
where only a database administrator may change tables) and run `ezt-db migrate` instead. Two servers
starting at once is safe: a migration runs in a transaction, and the second one sees it applied.

| Migration | Adds |
| --- | --- |
| 1 | `configs` and `secrets`: configuration records and encrypted secrets |
| 2 | `ai_answers`: every AI answer (or failure) a bot or backtest got, by connection and a hash of the question, so a backtest or a rerun can replay it (see [AI connections](inference.md#bots-on-the-cluster)) |
| 3 | `owner` and `shared` on `configs`: whose each record is, and whether the admin lets others use it |

### Owners and sharing

Every configuration record and saved secret belongs to an owner: 0 is the admin, any other number
is a user's id. A connection to the database reads and writes one owner's records only
(`Store::set_owner`), so the servers, which stay on owner 0, see what they always did. The admin
can mark a record as shared, and every user can learn which records are (`Store::config_shared`).
`ezt-db export` covers the admin's records only. Nothing saves records for other users yet; the
cluster's access for Studio is the next step.

## Configuration in the database

Every connection the platform uses (a market data provider, a broker account, a server, Studio's
settings) is a configuration record: a `kind` (such as `data` or `broker`), a `name` (such as
`twelvedata`), a JSON `body`, a `version` that goes up by one on each change, and when it was made and
last changed. Nothing about providers or brokers is built in: each adapter reads its records, and
users set them up in Studio's Settings or from a JSON file.

Market-data providers use the kinds `data_provider` (the mapping) and `data_provider_keys` (where
each key comes from), with key values kept as secrets named `data_provider/<provider>/<KEY>`; see
[data-providers.md](data-providers.md). History that backtests loaded from a provider is kept as
records of kind `data_history_cache`, named `<provider>/<symbol>/<bar size>`; they can be large, are
safe to delete (they are fetched again), and you may want to leave them out of an export
(`ezt-db export --kind data_provider`, for example).

A record never holds a secret. Where it needs one, it holds a reference, `{"$secret": "name"}`, and
the secret is stored apart, encrypted:

```json
{ "type": "rest",
  "values": { "url": "https://api.twelvedata.com", "api_key": { "$secret": "data/twelvedata/api_key" } } }
```

### Secrets and the master key

- Secrets are encrypted with AES-256-GCM, with a new random nonce on every write and the secret's
  name bound in, so a stored value can't be copied to another name. A copy of the database alone
  gives nothing away.
- The master key is 32 random bytes, written as base64 (or 64 hex digits). Make one with
  `ezt-db master-key new`. It never goes in the database or the repository. Each server reads it, in
  this order, from the environment variable `EZTRADING_MASTER_KEY` (rename it with `master_key_env`),
  from the file `master_key_file`, or from the output of `master_key_command`, which is how to use a
  keychain:
  - macOS: `security add-generic-password -s eztrading -a eztrading -w "$(ezt-db master-key new)"`, then
    `master_key_command = "security find-generic-password -s eztrading -w"`
  - Linux: `secret-tool store --label=eztrading service eztrading`, then
    `master_key_command = "secret-tool lookup service eztrading"`
- Every server that uses secrets needs the same key. srvman passes `master_key_file`,
  `master_key_command` and `master_key_env` on to the servers it starts (they are part of the
  database URL, which holds no secret), so put the key file or keychain entry on each machine, or set
  `EZTRADING_MASTER_KEY` in each machine's environment. As with the password, SSH's non-interactive
  shells often skip rc files, so a key file is the surer choice on a cluster.
- With no key set, nothing can read or save a secret: those calls fail with a message that says how
  to set one. Records without secrets still work.
- Each stored secret keeps the id of the key that sealed it (a hash, not the key). To change keys, set
  the new key in `EZTRADING_MASTER_KEY`, the old one in `EZTRADING_MASTER_KEY_PREVIOUS`
  (comma-separated if several), and run `ezt-db secret rotate`.
- Listing and exporting never show secret values, only names.

### Importing and exporting

A configuration file is JSON:

```json
{
  "format": "eztrading-config",
  "version": 1,
  "configs": [
    { "kind": "data", "name": "twelvedata",
      "body": { "type": "rest", "values": { "url": "https://api.twelvedata.com",
                                            "api_key": { "$secret": "data/twelvedata/api_key" } } } }
  ],
  "secrets": {
    "data/twelvedata/api_key": { "env": "TWELVEDATA_API_KEY" }
  }
}
```

A secret's value can be given as text, as `{"env": "NAME"}` (read from that environment variable when
importing) or as `{"file": "path"}`. Prefer the last two, so the file itself holds no secrets. A list
of records, or a single record, is accepted too. An import runs in one transaction: all of it is saved
or none of it.

`ezt-db export` writes the same format, with the secrets listed by name only
(`{"name": ..., "stored": true}`), so an export can be checked into a repository or shared, and
imported elsewhere once those secrets are set there.

### `ezt-db`

`ezt-db` (in `servers/dbtool`) works on the database the servers use. It takes `--db-url` (or
`EZTRADING_DB_URL`), or `--config system.toml` to read its `[database]` table.

| Command | Does |
|---|---|
| `ezt-db test` | Connects and runs the `ping` statement. |
| `ezt-db migrate` | Applies the migrations not yet applied. |
| `ezt-db import FILE [--keep] [--dry-run]` | Loads records and secrets. `--keep` leaves existing records alone; `--dry-run` only says what would change. |
| `ezt-db export [--kind KIND] [-o FILE]` | Writes records as JSON, secrets by name only. |
| `ezt-db list [KIND]`, `get KIND NAME [--resolve]`, `put KIND NAME FILE`, `delete KIND NAME` | Work on single records. `--resolve` fills in secrets. |
| `ezt-db kinds` | Lists the kinds of record the servers have registered. |
| `ezt-db secret set NAME` | Saves a secret, reading the value from standard input so it stays out of shell history. |
| `ezt-db secret list`, `secret delete NAME`, `secret rotate` | Names and key ids only; rotation as above. |
| `ezt-db master-key new`, `master-key id` | Makes a key; prints the id of the key that is set. |

### In code

```rust
use com::db::{self, Configs, Vault};

let mut store = db::open(&cfg)?;                       // runs migrations unless `migrate = false`
let mut configs = Configs::with_vault(store.as_mut(), Vault::for_config(&cfg)?);
let body = configs.resolved("data", "twelvedata")?;    // the record with its secrets filled in
configs.put("data", "polygon", &serde_json::json!({ "type": "rest", "values": {} }), None)?;
```

- `Store` has `config_get`, `config_list`, `config_put` (with `expected_version`: `Some(n)` only
  writes over version `n`, `Some(0)` only creates, and a mismatch fails with `ErrorCode::Conflict`),
  `config_delete`, and `secret_put` / `secret_get` / `secret_list` / `secret_delete` for sealed values.
- `Configs` adds name checks, per-kind validation, secrets through the vault, `resolve`, `import` and
  `export`. `Configs::new(store)` without a vault works on records only.
- An adapter can register its kind with `com::db::configs::register_kind(KindSpec { kind, label,
  help, validate })`, so bad records are refused when they are saved, not when they are used.
- `Vault::for_config(&cfg)` fails with the no-key message when no master key is set.

### Studio's settings

`com::db::DbSettingsStore` keeps Studio's Settings in the database, so every Studio and every server
shares them. `load()` returns and `save()` takes Settings' two documents, the settings without secret
values and the secrets, and `describe()` says where they are kept, for the Settings page.

- A single section's values are a record of kind `settings` named after the section.
- A connection is a record whose kind is its section and whose name is the connection's, with body
  `{"type", "values", "position"}`. So a broker account added in Settings and one imported from a file
  are the same record, and records imported from a file show up in Settings.
- Each secret is stored encrypted as `settings/<bucket>/<key>`, and the record refers to it under the
  same key, so `Configs::resolved` gives an adapter the value.
- `save` replaces everything in one transaction, and removes records and secrets that Settings no
  longer has. It leaves alone records that aren't settings or connections.

### Studio's accounts

With a database, Studio keeps its accounts there too (see [studio.md](studio.md#accounts-and-sign-in)):
a record of kind `studio_account` per account, named after it (salted scrypt password hash, passkeys'
public halves, email address, owner, waiting for approval); `studio_session` per sign-in session and
`studio_reset` per unused password-reset link, each named by the SHA-256 of its token. An AI app
someone connected ([ai-apps.md](ai-apps.md)) is a `studio_app`, with hashes of its tokens, and an app
that registered to ask is a `studio_app_client`. Only the
records that change are written. The first time Studio opens a database with no accounts, it moves
the ones in `<workspace>/.auth/` into it.

## Statement files

The SQL lives in TOML files, one per backend, in `servers/com/sql/` (`mysql.toml`, `postgres.toml`,
`sqlite.toml`). Each statement uses `:name` parameters and `{table}` placeholders:

```toml
[plugins]
by_name = "SELECT id, user_id, name, version, contents, published FROM {plugins} WHERE name = :name"
```

To change a statement, or to run EZTrading on a database that speaks a different SQL, point
`statements` at a file of your own. It only needs the statements you change; the rest come from the
built-in file for the driver. Columns are read by name, so a statement may return them in any order.
On start, EZTrading checks that every statement it needs is there and names any that are missing.

## A database that speaks one of the built-in protocols

Many databases speak the MySQL or PostgreSQL protocol (TiDB, SingleStore, CockroachDB, YugabyteDB,
Amazon Aurora and others). Use the matching driver, with your own statements where the SQL differs:

```toml
[database]
backend = "cockroach"
driver = "postgres"
url = "postgres://ez@crdb.example.com:26257/eztrading?tls=require"
statements = "/etc/eztrading/cockroach.toml"
```

Without a `statements` file, a backend name that isn't built in must give every statement, so a
mistake shows on start rather than in the middle of a trade.

## Adding a backend in code

Everything the servers do with the database goes through the `com::db::Store` trait. A backend is a
function that opens a `Box<dyn Store>` from a `DbConfig`:

- For an SQL database, implement the small `SqlDriver` trait (execute, query, insert, batch) and reuse
  `SqlStore`, which supplies transactions, statements, table names and row decoding. See
  `servers/com/src/db/drivers/` for the three built-in drivers.
- For anything else (a document store, an HTTP API), implement `Store` directly.

Register it before the servers open the database:

```rust
com::db::register_backend(com::db::Backend {
    info: com::db::BackendInfo { name: "mydb".into(), label: "My DB".into(), help: "...".into(), fields: vec![] },
    open: std::sync::Arc::new(|cfg| my_backend::open(cfg)),
});
```

Run the shared test suite against it: `com::db::testing::conformance(store.as_mut(), "mydb")`.

## Settings page

In Studio only the owner sees the Database section. Other accounts have no access to it.

`com::db::settings_schema()` describes the database settings as JSON, for a settings page to draw:

```json
{
  "section": "database",
  "title": "Database",
  "key": "backend",
  "backends": [
    { "name": "mysql", "label": "MySQL / MariaDB", "help": "...",
      "fields": [
        { "key": "host", "label": "Host", "kind": "text", "required": true, "default": "127.0.0.1", "help": "..." },
        { "key": "password", "label": "Password", "kind": "secret", "required": false, "help": "..." },
        { "key": "tls", "label": "Encryption (TLS)", "kind": "select", "options": ["prefer", "require", "disable"] }
      ] }
  ],
  "common": [ { "key": "tables", "kind": "map" }, { "key": "statements", "kind": "path" } ],
  "actions": [ { "id": "test_connection", "label": "Test connection" } ]
}
```

Field kinds are `text`, `number`, `secret`, `path`, `bool`, `select` and `map`. A settings page should
never send a `secret` back to the browser once it is saved. `com::db::test_connection(&config)` backs the Test connection
button: it connects, runs the `ping` statement and returns the error text if it fails.

## Tests

`cargo test --workspace` runs the shared suite on SQLite, in memory and in a file with renamed
tables. To run it against real servers too, give their URLs (with the password in the URL's
environment variable as usual):

```sh
EZTRADING_TEST_MYSQL_URL=mysql://ez@127.0.0.1:3306/eztest \
EZTRADING_TEST_POSTGRES_URL=postgres://postgres@127.0.0.1:5432/eztest \
EZTRADING_DB_PASSWORD=... cargo test -p com db::
```

Use empty databases made for testing: the suite writes rows to them.
