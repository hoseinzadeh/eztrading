# Use EZTrading from Claude, ChatGPT, Muse and other AI apps

An AI app you already use can work in your Studio: you say what you want, and it writes the
strategy, checks it with the real compiler, tests and backtests it, and runs it as a practice bot.
Studio is an [MCP](https://modelcontextprotocol.io) server for this. The app uses your subscription
with its maker; no API key is involved.

## Connect an app

1. In Studio, open **Settings**, **AI**, **Use EZTrading from Claude, ChatGPT, Muse and other
   AI apps**, and copy the address. It is Studio's own address with `/mcp` at the end.
2. Give it to the app:
   * **Claude**: open <https://claude.ai/customize/connectors>, choose **Add**, then **Add custom
     connector**, and paste the address.
   * **ChatGPT**: open <https://chatgpt.com/plugins>, choose **+**, then **Add custom MCP server**,
     paste the address and pick **OAuth**.
   * **Muse** (Meta): open **Settings**, then **Connectors**, add a custom connector and paste the
     address.
   * **Gemini**: open <https://gemini.google.com/apps>, find **Custom apps**, choose **Add a custom
     app** and paste the address.
   * **Grok**: open <https://grok.com/connectors>, choose **New Connector**, then **Custom**, and paste
     the address.
   * **Mistral**: open **Connectors**, choose **Add Connector**, then **Custom MCP Connector**, name it
     `eztrading` and paste the address.
   * **Perplexity**: open **Plugins**, choose **Add custom**, then **Add MCP connector**, then
     **Remote**, and paste the address.
   * **Claude Code**: `claude mcp add --transport http eztrading <address>`, then `/mcp` to sign in.
   * **Codex**: `codex mcp add eztrading --url <address>`, then `codex mcp login eztrading`.
   * **Gemini CLI**: `gemini mcp add --transport http eztrading <address>`, then `/mcp auth eztrading`.
   * **Cursor**: put `{"mcpServers": {"eztrading": {"url": "<address>"}}}` in `~/.cursor/mcp.json`.
   * **VS Code**: run the command **MCP: Add Server**, choose **HTTP** and paste the address.
   * Any other app that takes a remote MCP server ("Streamable HTTP") with OAuth.
3. The app opens Studio. Sign in, check which site you will go back to, and allow it.

Claude, ChatGPT, Muse and the other apps on the web connect from their makers' servers, so they need
a Studio with a public `https` address ([deploy.md](deploy.md)). A Studio on your own computer works
with apps on that computer. Which apps take a connector of your own depends on your plan and country:
Muse and Gemini, for example, offered it only in some countries in December 2026.

Then ask for something: *"Write an EZTrading strategy that buys SPY when it crosses above its
50-day average, backtest it over the last two years, and start it as a practice bot."*

## What an app can do

| Tool | What it does |
| --- | --- |
| `read_guide` | The [language guide](sml-guide.md), the [reference](sml-language.md) and example strategies |
| `list_strategies`, `read_strategy` | Your strategies and their tests |
| `write_strategy` | Saves one and checks it. Writes over an existing file only when told to replace it |
| `check_strategy`, `run_tests`, `backtest` | The same checks, tests and backtests as on the page |
| `sweep` | Tries many parameter values on a training period and checks them on a later test period |
| `read_backtest` | Every trade, log line, day and bar of a backtest the app ran, and every combination of a sweep, page by page |
| `list_data_providers` | The names of the market-data providers you set up |
| `list_bots`, `get_bot` | How your bots are doing, what they hold and their latest trades |
| `start_bot`, `control_bot` | Starts, pauses, resumes and stops **practice bots**, if you allowed that |

`backtest` answers with a short summary: the statistics, the best and worst day, the longest time
something was held, the totals per [reason](sml-guide.md#cheat-sheet) of a sale, and the first and last
trades. It also gives a `run`, with which `read_backtest` reads the rest. Runs are files in your own
workspace, so no other account can read them. They are removed after 48 hours, and earlier if there
are more than 30 or they take more than 50 MiB; change these numbers in **Settings → Limits**. Expired
runs can't be read; their files go when the next run is made or read, or when Studio starts.

### Trying many parameter values

`sweep` takes a list of values for each parameter, such as `fast` 5, 10, 20 and `slow` 50, 100, and
runs every combination. The prices are loaded once and split in two:

* The **training period** comes first. The combinations are ranked by it alone, by their return or by
  their return for the largest fall on the way.
* The **test period** comes after it, by default the last 30% of the bars. Its results are shown
  beside the ranking, with the place each combination would have had there, and don't change the order.

Every period starts with the full cash and nothing held. The strategy can read the prices before it,
so averages work from the first bar. What it still holds at the end is counted at the last price.

With `roll_forward`, both periods move on by one test period at a time up to the last bar
(walk-forward). Each test period is traded with the values that were best in the training period
before it, and the answer gives all test periods together.

The best of many tries is partly luck, and the more are tried, the more so. That is why the answer
always says how many combinations were tried, and warns when

* the best values closed fewer than 20 trades in training or in the test,
* the two results are far apart, with the training result scaled to the length of the test: more than
  50% of the larger one,
* the sweep ran out of time, or some values stopped with a mistake.

A test period that was looked at to choose new values is no longer a test. Keep some prices that no
sweep has seen, or practice with a bot, before you believe a result.

A sweep tries at most 200 combinations and runs for at most 45 seconds after the prices are loaded;
one that takes longer is stopped and reports what it has. Only one runs at a time in an account. All
these numbers are in **Settings → Parameter sweeps**. In a sweep, AI calls get their fallback answers.

What it cannot do, whatever it asks for:

* **Trade real money, or use a brokerage account at all.** A bot it starts trades simulated money
  inside Studio. A bot that trades at a brokerage, a practice account there included, is only shown
  to it; you start and stop those in Studio.
* See or change keys, connections, settings or accounts.
* Start a bot whose strategy asks an AI while it runs, since that costs money on your own AI
  connection. In a backtest such calls get their fallback answers.

An app works in the account of the person who allowed it. Backtests and bots on real prices use that
person's market-data provider and count toward its limits.

## Disconnect

The same place in Settings lists the connected apps, when each was last used, and **Disconnect**.
Bots an app started keep running until you stop them. Changing or resetting your password
disconnects every app, and a connection that is not used for 60 days ends by itself.

## How the sign-in works

OAuth 2.1 as the MCP authorization specification describes it, for apps without a secret:

* `POST /mcp` without a token answers 401 and names
  `/.well-known/oauth-protected-resource/mcp`, which names Studio itself as the sign-in server
  (`/.well-known/oauth-authorization-server`).
* The app registers at `/connect/register`. Its return addresses must be `https`, or `http` on
  `localhost`, where the port may change. Cursor's own `cursor://` address is the one exception. An
  app that lists several gets only the usable ones.
* `/connect` is the page you allow it on. It needs your Studio session, shows the site you go back
  to, and hands the app a code that works once, for five minutes, with the app's PKCE proof (S256).
* `/connect/token` gives an access token for one hour and a renewal token that changes each time. A
  code or an old renewal token used a second time ends the connection. The app gives its id in the
  form or in an HTTP Basic header; Studio gives out no secrets and ignores one that is sent.
* An access token opens `/mcp` and nothing else in Studio, and a browser session does not open
  `/mcp`. Only hashes of the tokens are kept.

Permissions (scopes): `strategies`, and `practice-bots` for `start_bot` and `control_bot`.
An app that asks for neither by name leaves the choice to you on the page.
`offline_access` is accepted too and adds nothing: every connection can be renewed.

When an app cannot connect and does not say why, look in Studio's log
(`journalctl -u eztrading-studio` on a server). Lines that start with `app sign-in:` say which apps
registered and why a request was refused. They hold no codes, tokens or full addresses.

A Studio started with `--no-login` has no accounts, so `/mcp` needs no sign-in there: like the rest
of such a Studio, it is open to every program on the computer.

## What was tested

The whole sign-in and every tool in automated tests, and end to end against a running Studio with
the official MCP Python SDK as the app. The way Cursor registers, the permission Muse asks
for, its return addresses and an id in a Basic header are imitated in the tests. None of the apps
above has been tried itself: the steps come from their makers' help pages and, for Muse, partly from
another company's guide, and they may change.
