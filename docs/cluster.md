# The server cluster

Besides running strategies inside Studio, eztrading has a set of servers that compile strategies to
native plugins and run them as long-lived **bots**, several at a time, on several machines. This page
says how to start the cluster, how to use it from the CLI and from Studio, and what was and was not
tested.

```
Studio / CLI ──► srvman ──ssh──► starts datasrv, codesrv, jobsrv (any number, on any machines)
                  │ │ │
                  │ │ └──► jobsrv ◄── prices ── datasrv ◄── data provider (REST + websocket)
                  │ └────► codesrv   compiles SML → C++ → a plugin (.so), stores it in the database
                  └──────► database  users, plugins, subscriptions, bots, data providers
```

* **srvman** reads `system.toml`, starts the other servers over SSH, restarts the ones that die,
  and is the single address clients talk to (default port 2022).
* **datasrv** streams prices (from a provider mapping: Twelve Data, Tradier or your own) to every job server that asked for a symbol.
* **codesrv** turns an uploaded strategy into a plugin with `compile` + `g++` and stores it.
* **jobsrv** loads plugins, launches machines (bots) with their parameters, feeds them prices and
  restarts the bots stored for it after a restart.

> **Status.** This runs end to end on one machine (several server processes on localhost), against a
> local stand-in for Twelve Data. It was **not** tested on several machines, with the real Twelve Data
> service, under load, or for long periods. The protocol between servers has no authentication beyond
> a handshake token: **never expose the cluster ports**. A strategy with inline C++ (`{% ... %}`) runs as
> native code on the cluster. See [Limits](#limits).

## Set it up

You need: Rust, `g++` (C++20), `clang`, OpenSSL, `ssh`, and a database: MySQL/MariaDB, PostgreSQL, or SQLite for one machine (see [database.md](database.md)).

1. **Build** everything and the scheduler library the job servers load:

   ```sh
   cargo build --workspace
   make scheduler CC=g++          # writes package/common/scheduler.so
   secret/generate.sh             # a self-signed certificate (data server websocket, srvman HTTPS)
   ```

2. **Database**: for MySQL/MariaDB, create the schema and a development user:

   ```sh
   mysql -uroot -p < db/schema.sql         # database `eztrading`, tables, and a development user #1
   ```

   For PostgreSQL, create an empty `eztrading` database and set `init_schema = true`. For SQLite,
   set `url = "sqlite:///absolute/path/eztrading.db"`: the tables are created on first start. See
   [database.md](database.md).

3. **SSH**: srvman starts servers with `ssh user@host`. For one machine, make
   `ssh localhost true` work without a password (a key in `authorized_keys`).

4. **Configure**: copy `system.example.toml` to `system.toml` in the repository root, fill in the database,
   your user, and **absolute paths** (the commands run in the SSH user's home directory).
   Nothing is built in: set the data server's `provider` (a name you choose) and the `symbols` it
   streams (both required; bots can only listen to symbols the data server streams). The provider is
   a record in the database: add it in Studio's Market data settings, with `ezt-db import`, or with
   `import` in `system.toml` (an import file; examples in `examples/data-providers/`, see
   [data-providers.md](data-providers.md)). Its key is stored encrypted in the database, or read from
   a file or variable named in `[servers.datasrv.keys]`.
   Keep the database password out of `system.toml`: put it in a file readable only by your user
   (`chmod 600`) on every machine and set `password_file` in `[database]`, or set
   `EZTRADING_DB_PASSWORD` where you start srvman and add `EZTRADING_DB_PASSWORD = "${EZTRADING_DB_PASSWORD}"`
   under `[env]`. srvman sends `[env]` over SSH's input, so it doesn't show in `ps`; variables set
   in your shell's startup files on the servers are often not loaded. srvman passes its own
   `EZTRADING_MASTER_KEY` (the key that encrypts stored secrets) to the servers the same way.
   All options are under [Configuration](#configuration).

5. **Start**:

   ```sh
   scripts/cluster.sh up           # starts srvman, which starts the rest; logs in ~/.eztrading/ (log_dir)
   cargo run -p cli -- -s 127.0.0.1:2022
   ```

   To try it without a provider account, import `examples/data-providers/twelvedata.json`, run its
   local stand-in (`pip install websockets; python3 tools/fake_twelvedata.py`) and tell the data server where it is with
   `TWELVEDATA_API_URL = "http://127.0.0.1:3030"` and `TWELVEDATA_WS_URL = "ws://127.0.0.1:3030"`
   under `[env]` (or `[servers.datasrv.env]`) in `system.toml`. The stand-in imitates the shape of the
   API; it is not the service.

## Configuration

srvman reads `system.toml` from the directory it starts in, or the file given as its first argument
or in `EZT_SYSTEM_CONFIG`. `system.example.toml` lists every key with its default. Beyond the servers
themselves:

| Key | Default | Meaning |
| --- | --- | --- |
| `system.log_dir` | `~/.eztrading` | Folder on each server machine for logs (`<name>.out`, `.err`) and pid files |
| `system.startup_grace` | 300 | Seconds a new server gets to send its first heartbeat |
| `system.restart_grace` | 30 | Seconds a restarted server gets before it can be restarted again |
| `system.ssh`, `system.ssh_options` | `ssh`, none | The ssh program and extra arguments (a key, `BatchMode=yes`, a port). On one server, `deploy/eztrading-local-shell.sh` runs the servers on that machine without ssh, inside srvman's systemd unit and its limits ([deploy.md](deploy.md#add-the-cluster)) |
| `system.tls_cert`, `system.tls_key` | `secret/cert.pem`, `secret/key.pem` | Certificate and key of srvman's HTTPS API |
| `[database]` | MySQL on 127.0.0.1 | The database: backend, host, user, `password_file`, master key and more; see [database.md](database.md) |
| `[env]` | | Environment variables for every server, e.g. `EZT_LISTEN_BACKLOG` |
| `[servers.<kind>.env]` | | Environment variables for one server (`[servers.jobsrv.1.env]`) |

**Secrets do not go on command lines.** srvman hands the database password and the master key
to each server as environment variables (`EZTRADING_DB_PASSWORD` when the password is in
`system.toml`, `EZTRADING_MASTER_KEY` when srvman has one, and any data-provider key written as a
value in `[servers.datasrv.keys]`),
together with the `env` tables, over the ssh connection's standard input. They no longer show in
`ps` on the server machines or in ssh logs. An `env` value written as `"${NAME}"` is
copied from srvman's own environment, so it doesn't have to be in `system.toml`.

Every server's listen backlog is `EZT_LISTEN_BACKLOG` (default 128; it used to be 2, which refused
connections under any burst), and servers can listen on IPv6 addresses. Run by hand, `jobsrv` and
`codesrv` read the password from `EZTRADING_DB_PASSWORD`, and take `EZT_JOBSRV_WORKSPACE`, `EZT_SCHEDULER_LIB` (default `scheduler.so`, `.dylib` on macOS),
`EZT_CODESRV_ADDR` (default `127.0.0.1:2024`, no longer srvman's 2022), `EZT_CODESRV_WORKSPACE`,
`EZT_CODESRV_TEMPLATE` and `EZT_CODESRV_BUILD_SCRIPT`. The CLI takes `EZT_SERVER` for `-s` and
keeps its history in `EZT_HOME` (default `~/.eztrading`).

## Use it from the CLI

```
list servers | users | plugins | bots | machines
upload examples/pricelog.sm --user 1      # stores the source (syntax-checked)
build 1                                   # compiles it on a code server (a minute)
subscribe --user 1 --plugin 1 --expire 365
load 1                                    # loads the plugin on every job server
launch plugin_1::PriceLog --user 1 --set "equities=AAPL,BTC/USD"
launch plugin_1::PriceLog --user 1 --bar 300 --no-ai   # 5-minute bars, AI calls stopped
ai-stop 3                                 # stop bot 3's AI calls (it keeps running)
ai-start 3                                # allow them again
stop 3                                    # a bot id from `list bots`
```

`--bar` sets the bot's bar size in seconds (its indicators and `[-1 days]`-style history use it;
default: the engine's). A bot's bar size and AI switch are kept with it (configuration records of kind
`bot_options`, named by the bot id) and apply again after a restart. See [AI connections](inference.md#bots-on-the-cluster).

`--set "name=value ..."` sets parameters of type `float`, `double`, `int`, `bool` and `Vec<Symbol>`
(comma-separated). Others keep their defaults.

## Use it from Studio

Start Studio with the srvman address:

```sh
cargo run -p studio -- --srvman 127.0.0.1:2022      # or EZT_SRVMAN=..., or Settings > Service cluster
```

![The Cluster tab](img/studio-cluster.png)

A **Cluster** tab shows the servers, the running bots (with their bar size, a Stop AI / Allow AI button and
a Stop button) and the plugins, and the editor gets a **⬆ Cluster** button. It asks for a plugin name, the
machine, the user, the parameters, the bar size and whether to start with AI calls stopped, then
runs the same steps as above and shows each one: upload, compile, subscribe, load, launch. Deploying a
strategy again under the same name moves the running bot to the new version, keeping what it holds
(**Start over** replaces it instead; see [orders.md](orders.md#changing-a-running-bot)). Strategies with
inline C++ are refused. Studio endpoints: `GET /api/cluster`, `POST /api/cluster/deploy`,
`GET /api/cluster/tasks[/{id}]`, `POST /api/cluster/bots/{id}/stop`, `POST /api/cluster/bots/{id}/ai`
(`{"stopped": true|false}`).

`tools/cluster_e2e.py` runs the whole path against a running cluster and Studio (deploy, wait for a real
price in the job server's log, redeploy, stop).

### How the bots are doing

Every bot has its own account in the engine: it starts with a capital (100,000 unless the
deployment says otherwise), `account.buy` and `account.sell` fill at the latest price and change
the cash (a buy is cut to what the cash allows, as in a backtest), and `account.cash()` and
`account.equity()` answer for that bot only. The job server looks at each account every 15 seconds
and keeps one record per run in the database (`bot_perf` records): the account's value over time,
every trade, the holdings and the numbers of a backtest report (profit, return, largest drop,
trades, share of closing trades in profit). The record stays after the bot stops, so the history is
kept for 180 days; a bot that is started again after a restart begins a new record.

In Studio's Cluster tab, **Running bots** shows each bot's value and return, and **Performance
history** lists every run with a small curve. **Details** shows the account's value with the buys
and sells marked, the holdings, the trades, and a CSV download of the trades. People see only their
own runs; the owner account sees all. A strategy that has to run on every new price needs
`listen Tickers[sym];` in its process (Studio's simulation wakes it on every bar anyway).

A plugin built before this has no account: deploy it again to get a record.

### Who sees what

With [sign-in](studio.md#accounts-and-sign-in) on, the owner is the cluster's
admin: they see the servers and every bot. Everyone else sees only their own
bots, plugins and deployments, and can read the log of, stop, or stop the AI of
only those. Each account gets a cluster user of its own the first time it is
needed. Their bots start with AI calls stopped, and only the admin can allow
them, because the job servers' AI connections are the admin's. Removing an
account stops its bots.

This is enforced by Studio. The cluster itself has no authentication: anyone who
can reach srvman's port (with the CLI, say) can do anything, so keep it private.

**Logs:** the *Log* button on a bot shows what it printed (`printf`), warnings
and errors, up to the last 500 lines. They are kept in the job server's memory,
so a restart clears them.

### Data providers kept on the cluster

With a srvman configured, the Live view's **Market data** list has a **Providers on** choice:
*This computer* (Studio's own, the default) or *Cluster* (the cluster's database). Without the
cluster, or if it can't be reached, this computer's are used.

To turn it on, give the cluster a token and give Studio the same one:

1. Make a token file, `openssl rand -base64 32 > studio.token`, and name it in `system.toml`:
   `studio_token_file` under `[system]`.
2. In Studio, **Settings > Server cluster > Cluster token** (or `EZT_CLUSTER_TOKEN`).

A server set up with `deploy/setup-server.sh --with-cluster` has both already.

* Saved keys stay on the cluster; Studio is never sent one.
* The owner of Studio is the cluster's admin. Every other account sees its own providers and the
  ones the admin marked **Share**, which it can use but not read or change. Its own providers may
  only call public `https` addresses, and it can only paste keys, not have the server read them
  from a variable or a file.
* **The token is the admin's key to every user's records.** A Studio that has it says who the user
  is, and the cluster believes it. Give it only to Studios you run.
* The connection to srvman is not encrypted. From another machine, go through a tunnel
  (`ssh -L 2022:127.0.0.1:2022 you@server`) or a VPN.
* Backtests and deployments on your computer use your computer's providers.

The same things can be done from a command line, which asks srvman. Every command of `cli`
can be typed in its shell or given after `cli -s HOST:PORT` to run once (the exit status says
whether it worked). `provider` and `dataserver` need the token:

```sh
export EZT_CLUSTER_TOKEN_FILE=/etc/eztrading/studio.token
cli -s 127.0.0.1:2022 list providers
cli -s 127.0.0.1:2022 provider import my-provider.json
cli -s 127.0.0.1:2022 provider set-key my-provider MY_PROVIDER_API_KEY   # asks for it
cli -s 127.0.0.1:2022 provider test my-provider AAPL
cli -s 127.0.0.1:2022 provider share my-provider                         # also unshare, remove
cli -s 127.0.0.1:2022 dataserver use my-provider --symbols AAPL,MSFT
cli -s 127.0.0.1:2022 dataserver show                                    # or reset
```

**Where the cluster's bots get prices**: `dataserver use` (or **Use for bots** on a provider in
Studio) replaces `provider` and `symbols` of `[servers.datasrv]`, from the next restart of the
cluster. `dataserver reset` goes back to `system.toml`, which also still gives the data server
its other settings, and its key files in `[servers.datasrv.keys]` come before saved keys.

## What a bot is, and what happens on a restart

A bot is a launched machine. Launching stores a row in `bots` (with the job server's id) and starts the
machine on a scheduler thread; the job server asks the data server for the symbols in the machine's
`Vec<Symbol>` parameters, and every price update wakes the processes that `listen` to it.

Bots do not have threads of their own. A process is a C++ coroutine that holds only its variables
between wakes, and each job server runs the wakes that are due on one pool of threads: `cap` in
`system.toml` (`--capacity`), or one for each core. The processes of one bot never run at the same
time, since they share its variables; different bots run in parallel.

The scheduler wakes a timed process (`every 10 ms`, `every 5 min`) at its due time and a price wakes
its listeners straight away. A process that is due again while it is still waiting or running is run
once more, not once for every time it was asked, so a slow bot does not build up a backlog.

A wake that runs longer than the job deadline stops its bot with an error (`job_deadline_ms` per job
server in `system.toml`, or `--job-deadline-ms`; default 5000, 0 for no limit). The compiler puts a
check for this in every loop, and it refuses that wake's later orders. A call that blocks, such as an
AI question or `sleep`, cannot be interrupted: a spare thread takes its place while other work waits.

`scripts/test-scheduler.sh` builds the runtime's scheduler on its own, checks these limits and prints
wakes per second with one thread and with every core. It fails if the 99th percentile of timed or
event wake-ups passes 20 ms (`EZT_MAX_TIMED_LATE_MS`, `EZT_MAX_EVENT_LATE_MS`; CI allows 50 ms).

A plugin built for an older version of the runtime is refused when the job server loads it. After an
upgrade that changes the runtime, deploy those strategies again: a bot that is still stored carries on
from its saved state.

After a restart a
job server loads the plugins of its stored bots and starts them again; srvman numbers servers by the
sorted names in `system.toml` so the ids are stable.

A bot **carries on where it was**: its process states and variables (see
[what a restarted bot keeps](sml-language.md#what-a-restarted-bot-keeps)), cash, positions and price
history are saved in the database and loaded before the bot is launched again.

* A wake that trades or changes a process's state does not end until the new state is written, in
  one transaction with the trade's performance record (`bot_state`, `bot_perf`). This adds a
  database write to that wake; it counts toward the job deadline.
* Changes to variables alone are written about once a second, and only if something differs.
* The price history (`bot_history`) is looked at once a minute and written if it changed, so up to
  a minute of bars can be missing after a crash.

Stopping a bot first refuses further orders, then waits (up to 10 s) for a trade under way to be
saved, so that it is in the bot's history.

Stopping or replacing a bot removes these records. Where states are kept is one interface
(`StateStore` in `servers/jobsrv/src/jobsrv/state.rs`), so another store can be added. What
is not saved, and other limits, are in [deploy.md](deploy.md#what-without-interrupting-means). Plugins are written to a new file on every load (a
loaded library must never be overwritten).

## Limits

* **The C++ runtime is much simpler than Studio's.** Its accounts know cash and market fills, and can
  place real market orders ([orders.md](orders.md)), but have no fees, limit or stop orders. Those exist
  only in Studio's runtime ([brokers.md](brokers.md)). Strategies using `buy_limit` etc. do not compile
  for the cluster.
* Parameters of type `duration`, `Account` and others cannot be set from text and keep their defaults.
* Prices are the last trade (open = high = low = close). A symbol the data server does not stream gets
  no updates.
* `list machines` and parameter queries ask any one job server.
* The wire protocol has no request ids; Studio skips answers of the wrong kind, but a second client
  talking at the same moment is not something it was designed for.
* There is no authentication or authorization: any client that reaches srvman can launch anything. The
  SSH key used by srvman is a powerful credential. Run the cluster on a private network.
* srvman's HTTPS API (port 8080) is still the original placeholder.
* Not tested: several machines, the real Twelve Data service, many bots, long runs, database replication.

## Fixes this work needed

For the record, running the cluster end to end uncovered things that had never worked, now fixed: the C++
runtime did not compile with a current compiler (and the Makefile hard-coded `g++-10`); srvman answered
every `list` request except machines with `todo!()` and crashed; jobsrv ignored the prices pushed by
datasrv and launched machines with the plugin's default parameters instead of the user's; launching never
committed the `bots` row; `Vec<Symbol>` parameters were raw memory images that no client could create;
member access on a signal (`Tickers[sym].close`) produced C++ that did not compile; and reloading a plugin
overwrote the mapped library and killed the job server.
