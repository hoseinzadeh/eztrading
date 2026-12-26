# Use EZTrading from Claude, ChatGPT and other AI apps

An AI app you already use can work in your Studio: you say what you want, and it writes the
strategy, checks it with the real compiler, tests and backtests it, and runs it as a practice bot.
Studio is an [MCP](https://modelcontextprotocol.io) server for this. The app uses your subscription
with its maker; no API key is involved.

## Connect an app

1. In Studio, open **Settings**, **AI**, **Use EZTrading from Claude or ChatGPT**, and copy the
   address. It is Studio's own address with `/mcp` at the end.
2. Give it to the app:
   * **Claude**: open <https://claude.ai/customize/connectors>, choose **Add**, then **Add custom
     connector**, and paste the address.
   * **ChatGPT**: open <https://chatgpt.com/plugins>, choose **+**, then **Add custom MCP server**,
     paste the address and pick **OAuth**.
   * **Claude Code**: `claude mcp add --transport http eztrading <address>`, then `/mcp` to sign in.
   * Any other app that takes a remote MCP server ("Streamable HTTP") with OAuth.
3. The app opens Studio. Sign in, check which site you will go back to, and allow it.

Claude and ChatGPT in the browser connect from their makers' servers, so they need a Studio with a
public `https` address ([deploy.md](deploy.md)). A Studio on your own computer works with apps on
that computer.

Then ask for something: *"Write an EZTrading strategy that buys SPY when it crosses above its
50-day average, backtest it over the last two years, and start it as a practice bot."*

## What an app can do

| Tool | What it does |
| --- | --- |
| `read_guide` | The [language guide](sml-guide.md), the [reference](sml-language.md) and example strategies |
| `list_strategies`, `read_strategy` | Your strategies and their tests |
| `write_strategy` | Saves one and checks it. Writes over an existing file only when told to replace it |
| `check_strategy`, `run_tests`, `backtest` | The same checks, tests and backtests as on the page |
| `list_data_providers` | The names of the market-data providers you set up |
| `list_bots`, `get_bot` | How your bots are doing, what they hold and their latest trades |
| `start_bot`, `control_bot` | Starts, pauses, resumes and stops **practice bots**, if you allowed that |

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
  `localhost`, where the port may change.
* `/connect` is the page you allow it on. It needs your Studio session, shows the site you go back
  to, and hands the app a code that works once, for five minutes, with the app's PKCE proof (S256).
* `/connect/token` gives an access token for one hour and a renewal token that changes each time. A
  code or an old renewal token used a second time ends the connection.
* An access token opens `/mcp` and nothing else in Studio, and a browser session does not open
  `/mcp`. Only hashes of the tokens are kept.

Permissions (scopes): `strategies`, and `practice-bots` for `start_bot` and `control_bot`.

A Studio started with `--no-login` has no accounts, so `/mcp` needs no sign-in there: like the rest
of such a Studio, it is open to every program on the computer.

## What was tested

The whole sign-in and every tool in automated tests, and end to end against a running Studio with
the official MCP Python SDK as the app. Claude and ChatGPT themselves have **not** been tried: they
need a public address.
