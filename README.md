# eztrading

eztrading is a platform for writing, building and running automated trading
strategies. Strategies are written in **SML**, a small state-machine language
that compiles to C++; a set of cooperating servers builds them into plugins,
feeds them market data and runs them for users.

It also ships **`ezt-agent`**: an AI agent that writes, repairs and explains SML
strategies from plain-language descriptions, with every answer checked by the
real compiler.

> **Status: early prototype, not production software.** eztrading started in
> 2023 as a research/product prototype and is now open source. It is not
> audited, strategies can lose money, and nothing here is financial advice.
> Strategies can trade on a simulated account or, through a small JSON description,
> on a brokerage's API ([docs/brokers.md](docs/brokers.md)); that was only tested
> against local imitations, never a real brokerage. See
> [Project status](#project-status) for what works and what does not.

```sml
machine Threshold {
    param equities: Vec<Symbol> as "Equities";
    param account: Account = SandBox as "Brokerage Account";
    param floor: float = 10.0 as "Buy below";
    param ceiling: float = 15.0 as "Sell above";
    ...
    process watch(sym: Symbol) every 5 min {
        state WAIT: goto BUY on Tickers[sym] < floor;
        state BUY:  goto HOLD { pos = account.buy(sym, invest / Tickers[sym].close); }
        state HOLD: goto SELL on Tickers[sym] > ceiling;
        state SELL: goto WAIT { pos = account.sell(sym, pos.shares); }
    }
}
```

Full file: [`examples/threshold.sm`](examples/threshold.sm). To read and write SML yourself, or to
teach it to an AI agent, see [SML in five minutes](docs/sml-guide.md).

## Quick start

You need a recent stable Rust toolchain (<https://rustup.rs>), nothing else.

```sh
cargo build --workspace
cargo test --workspace

# Compile and lint a strategy (no API key needed)
cargo run -p agent -- check examples/threshold.sm

# Let the agent write one, with any AI provider (here an OpenAI-compatible one;
# see docs/agent.md for saved connections, Anthropic, Gemini, Ollama and others)
export OPENAI_API_KEY=...
cargo run -p agent -- generate "Buy AAPL after two consecutive down days, \
  sell at +10% or if it falls 5% below my entry" \
  --provider openai-chat --model <model-id> -o my_strategy.sm
```

`ezt-agent` is documented in [docs/agent.md](docs/agent.md). You can also let Claude, ChatGPT,
Muse or another AI app write, test and practise strategies in your Studio over MCP:
[docs/ai-apps.md](docs/ai-apps.md).

### Strategy Studio

A browser editor for SML with live diagnostics, a state-machine diagram, a
backtest simulator with charts, strategy tests and the AI agent built in. It can
also **deploy** a strategy to run continuously on the server against a price feed
and give you a live dashboard to monitor, pause, flatten and audit it. Orders go to
a simulated account by default, or to a brokerage connection with limits, a kill
switch and restart recovery ([docs/brokers.md](docs/brokers.md)):

```sh
cargo run -p studio          # then open http://127.0.0.1:8787
```

![Strategy Studio: backtest](docs/img/studio-backtest.png)

![Strategy Studio: live deployments](docs/img/studio-live.png)

![Strategy Studio: a deployment trading through a brokerage connection](docs/img/studio-broker-live.png)

*Synthetic data, for illustration.* Details: [docs/studio.md](docs/studio.md) and
[docs/live.md](docs/live.md).

To try a strategy on real (delayed) prices with practice money only, in Tradier's sandbox, and
follow its results for weeks, see [docs/paper-trading.md](docs/paper-trading.md).

## What is in the repository

| Path | What it is |
| --- | --- |
| `core/transpiler` | The SML compiler (`compile` binary): SML → C++. Grammar in `eztrading.pest`. |
| `core/agent` | `ezt-agent`, the AI strategy agent. |
| `core/broker` | Brokerage abstraction: `Broker` trait, paper broker, one generic adapter driven by JSON mappings kept in the configuration store (examples in `examples/brokers/`), limits and kill switch, record/replay, fake brokerages (`ezt-fakebroker`). |
| `core/studio` | Strategy Studio (`ezt-studio`): the browser editor with diagnostics, diagrams, backtests, tests and AI. |
| `core/engine` | Placeholder for the strategy execution engine. |
| `servers/com` | Shared library: wire protocol, data types, database access (MySQL, PostgreSQL, SQLite or your own backend), market-data providers' interfaces. |
| `servers/srvman` | Service manager: reads `system.toml`, starts and monitors the other servers, serves the HTTPS API. |
| `core/data` | Generic market-data engine: any data API described by a JSON mapping (eight examples ship, such as Twelve Data, Alpaca and Coinbase). [docs/data-providers.md](docs/data-providers.md) |
| `servers/datasrv` | Market-data server: streams prices and keeps bars from a provider mapping. |
| `servers/jobsrv` | Runs compiled strategies for users on a pool of threads. |
| `servers/codesrv` | Builds uploaded SML source into loadable plugins. |
| `servers/cli` | Interactive command-line client for the servers. |
| `package/` | C++ runtime headers/sources and the SML standard library (`libs/std.sm`) that generated code links against. |
| `docs/` | Documentation and the original design document, LaTeX source in `docs/Description` (build it yourself with `latexmk`). |
| `examples/`, `tests/` | Example strategies (with `.test.json` tests) and test fixtures. |

How the pieces fit together: [docs/architecture.md](docs/architecture.md).
The language: [SML in five minutes](docs/sml-guide.md), then the full [reference](docs/sml-language.md).
Coding agents start at [AGENTS.md](AGENTS.md).

## Running the full platform

The servers are started by `srvman` from a `system.toml`:

```sh
cp system.example.toml system.toml      # then edit: database, paths, data provider and its key
secret/generate.sh                      # self-signed dev certificate (needs openssl)
# add your data provider: import its mapping (system.toml `import`) and set its key in [servers.datasrv.keys]
cargo build --workspace
cargo run -p srvman
```

Requirements and caveats you should know about before trying:

* **Database.** The servers use MySQL/MariaDB by default, or PostgreSQL or SQLite,
  set in `[database]` in `system.toml`. SQLite needs no server and creates its tables
  itself; for MySQL load `db/schema.sql` or set `init_schema = true`. See
  [docs/database.md](docs/database.md).
* **C++ toolchain.** Building strategy plugins runs `pack.sh` and `make`, which
  need `clang` and a C++20 `g++`. The paths in `package/Makefile` and `pack.sh`
  assume a Unix system; `compile` itself is portable.
* **SSH.** srvman starts the other servers over SSH, so key-based login to the
  configured user and host must work (also for `localhost`).
* [docs/orders.md](docs/orders.md): real orders from cluster bots, through the order server.
* [docs/cluster.md](docs/cluster.md) has the full setup, how to use the cluster
  from the CLI and Studio (`--srvman`), and what was and was not tested.

## Project status

| Area | State |
| --- | --- |
| SML compiler (`compile`) | Builds on current Rust; parses and generates C++ for the examples. Reports syntax errors with line/column and exits non-zero on failure. **Semantic checking is shallow**: member access, call arguments and `goto` targets are not verified (Studio's analysis covers members and targets). |
| `ezt-agent` | Unit-tested; the agent loop was exercised end to end against a local stand-in for the API. It has **not** been evaluated against the live API on a benchmark of requests. |
| Live deployments | Run inside Studio on a simulated account; restart recovery is tested bit for bit. Market-data providers (the eight examples, or your own mapping) were tested only against local stand-ins, not the real services. Not connected to `srvman`/`jobsrv` ([docs/live.md](docs/live.md)). |
| Brokerage connections | A `Broker` trait, a paper broker, one generic adapter that any brokerage plugs into with a JSON mapping, limits, kill switch and replay-based recovery ([docs/brokers.md](docs/brokers.md)). Tested only against local imitations of brokerage APIs; nothing is built in: mappings and connections live in the configuration store (the database when one is set up), imported from JSON or added in Settings, and brokerages with an MCP server and a browser sign-in work too ([docs](docs/brokers.md#brokerages-with-an-mcp-server)), and the example Alpaca, Robinhood and Tradier mappings (Tradier: stocks, options and spreads, [docs/tradier.md](docs/tradier.md)) are **unverified** against the real services. Real-money use is gated behind `--allow-live`. |
| Strategy Studio | Unit-tested (parser, analysis, diagram, simulator, tests, API) and driven end to end in a real browser. The simulator is a preview of the C++ runtime, not the runtime itself (see [docs/studio.md](docs/studio.md#what-the-simulator-does-and-does-not-do)). |
| `srvman`, `datasrv`, `jobsrv`, `codesrv`, `cli` | Run end to end on one machine (upload, compile, load, launch, prices, restart recovery, CLI and Studio) with `db/schema.sql` and a local stand-in for Twelve Data. Not tested on several machines, with the real Twelve Data service, under load or for long. No authentication between clients and servers. See [docs/cluster.md](docs/cluster.md). |

Known limitations and a good place to start contributing: semantic checks in the compiler, a larger SML standard library
(indicators, order types), Windows support, and tests for the servers.

## Security

* Never commit credentials. `system.toml`, `.env` files and `secret/*` are
  git-ignored; use the `*.example` files as templates.
* Strategies can embed raw C++ (`{% ... %}`). That code runs natively inside the
  job server, so treat uploaded strategies as untrusted code and sandbox
  `codesrv`/`jobsrv` accordingly. `ezt-agent` refuses to emit inline C++ by default.
* See [SECURITY.md](SECURITY.md) to report a vulnerability.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Issues and pull requests are welcome.

## License

EZTrading is source-available under the
[Sustainable Use License 1.0](LICENSE) (SPDX `SUL-1.0`), the same license n8n
uses. You can use, modify and self-host it for your own use, personal or inside
your own business, and share it with others free of charge for non-commercial
purposes. You can't sell it or offer it to others as a paid or commercial
service.

Earlier versions stay MIT: everything up to and including commit
[`b1c5dd3`](https://github.com/hoseinzadeh/eztrading/tree/b1c5dd39343f89df8e52cb2193370111985a987e)
was released under the [MIT License](https://github.com/hoseinzadeh/eztrading/blob/b1c5dd39343f89df8e52cb2193370111985a987e/LICENSE)
and remains available under it. The Sustainable Use License applies to later
versions.

To run it on a server with accounts, HTTPS and automatic deploys, see [docs/deploy.md](docs/deploy.md).
