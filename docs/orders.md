# Real orders from cluster bots

A bot on the [server cluster](cluster.md) normally has a simulated account. Given the name of a
brokerage account, its `account.buy` and `account.sell` place real market orders there, through
one program: the **order server** (`ordersrv`). Only it needs the brokerage credentials.

> **Tested only against the stand-in brokerage** (`ezt-fakebroker`), on one machine with SQLite.
> Never against a real brokerage or its sandbox. Try the sandbox before any real money.

## Set it up

`accounts.json`, on the order server's machine:

```json
{ "mappings": { "alpaca": { "...": "the body of the broker_mapping record in examples/brokers/alpaca.json" } },
  "connections": [
    { "name": "paper", "mapping": "alpaca", "environment": "paper", "users": [1],
      "credentials": { "key_id": "ALPACA_KEY_ID", "secret_key": "ALPACA_SECRET_KEY" },
      "limits": { "max_order_value": 2000, "max_position_value": 5000 } } ] }
```

A connection is written as in [brokers.md](brokers.md#connections-and-mappings), plus `users`: the
cluster users whose bots may trade on it. Credentials are read from environment variables or files.

```sh
openssl rand -hex 24 > order.token && chmod 600 order.token
ordersrv --accounts accounts.json --token-file order.token --halt-file /etc/eztrading/halt \
  --db-url sqlite:///path/to/the/cluster.db          # the database the cluster uses
```

Give each job server the address and a copy of the token, in `system.toml`:

```toml
[servers.jobsrv.1]
ordersrv = "127.0.0.1:2040"
order_token_file = "/etc/eztrading/order.token"
```

Then start a bot on the account: `launch <machine> --user 1 --broker paper` in the CLI, or the
**Trading account** field when deploying from Studio. A strategy built before this has to be built
again. A real-money connection (`"environment": "live"`) is refused unless the order server is
started with `--allow-live` and the connection has both value limits.

`touch` the halt file to stop all buying at once (selling still works); remove it to allow it again.

## On a server set up with `deploy/setup-server.sh`

With `--with-cluster` the order server is installed as `eztrading-orders`, with no accounts. To add
a Tradier sandbox account, put this in the `connections` list of `/etc/eztrading/accounts.json`,
with your own user's number (shown as `#1` beside **Run as user** in Studio):

```json
{ "name": "tradier-sandbox", "mapping": "tradier", "environment": "paper", "users": [1],
  "credentials": { "token": "TRADIER_TOKEN", "account": "TRADIER_ACCOUNT" },
  "limits": { "max_order_value": 500, "max_position_value": 1000 } }
```

Add `TRADIER_TOKEN=...` and `TRADIER_ACCOUNT=...` to `/etc/eztrading/orders.env` (only root can
read it), then `sudo systemctl restart eztrading-orders`, and deploy with **Trading account**
`tradier-sandbox`.

## What a strategy sees

* `buy` and `sell` place a market order and wait up to 2 seconds for it to fill. What filled, at the
  brokerage's price, goes on the bot's account. A buy is cut to whole shares its cash covers, a sell
  to what the bot holds.
* An order that hasn't filled by then is applied when it does. Until it is finished, the bot can't
  place another for the same symbol. **Decide what to do from `account.position(sym)`**, not from a
  flag set when you called `buy`.
* A refused order (limits, halt, the brokerage) changes nothing; the reason is in the bot's log.

## What keeps a bot from trading twice

* **Recorded before sent.** Each order is in the database, under an id never used again, before it
  goes to the brokerage. If it can't be written, it isn't sent.
* **Never sent twice.** Repeating a request returns the same order. A lost reply, or a restart half
  way, leaves it `unknown`: the order server asks the brokerage by its id until it finds it, or,
  after a minute without it, marks it as never received.
* **No order on old holdings.** A fill can reach the order server before the bot (a slow
  database, a lost reply). Until the bot's account has it, the bot's next order is refused.
* **One holder.** A job server that takes charge of a bot shuts out every earlier one, so an old
  copy that is still running can't trade.
* **Crash between a trade and the save.** The restarted bot runs the same wake again and gets the
  earlier trade when it asks for it, without a new order. If it no longer asks, the trade is put on
  its account once each of its processes has had a wake.
* **No state, no orders.** While a bot's state can't be saved, it orders nothing.

## Sharing the brokerage's answers

The order server reads each account's order list and positions once for all its bots, and uses
what it read for a few seconds (3 on Tradier's sandbox, 1.5 live, from the mapping's
`per_minute`). So a fill can show a few seconds after it happens. A sell that looks too large
is checked against a fresh read before it is refused. A change made at the brokerage by hand
is seen at the next read.

## Changing a running bot

Deploying a strategy again under the same name moves the running bot to the new version: it keeps
its cash, positions and variables (those with the same names), and takes the new parameters. Its
account and starting money can't change this way; choose **Start over** to stop it (which cancels
its working orders) and start a new one. Positions at the brokerage are not sold by stopping a bot.

## Limits

* Market orders for shares through `buy`/`sell` only: no limit or stop orders in the C++ runtime.
* There is one order server. While it is down, bots place nothing. It runs beside the cluster;
  srvman does not start or watch it.
* Requests carry a token but are **not encrypted**. Keep job servers and the order server on a
  private network.
* Orders on one account are sent one at a time.
* The brokerage's request limit is the ceiling. Tradier takes 60 order placements and cancels a
  minute with one token; past that an order is refused (nothing is sent) and the bot can try again.
  Buys leave a tenth of the limit for selling. The order server must be the only one using the
  token: it can't count another program's requests.
* The order record grows and is read whole when the order server starts.
* A brokerage that can't look orders up by their id can't recover a lost reply.
