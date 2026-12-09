# Database

EZTrading keeps its users, plugins, subscriptions and running bots in a database. Nothing about the
database is fixed in the code: the backend, the connection, the table names and even the SQL come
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
