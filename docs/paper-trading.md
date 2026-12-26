# Paper trading (Tradier sandbox)

A **paper run** is a live deployment that only ever trades practice money: Studio's own
simulated account, or a brokerage **sandbox** connection such as Tradier's. It runs on real
(delayed) market prices, day after day, and keeps every day's results in the database so you
can watch it for weeks and compare it with simply buying and holding the same stocks.

Paper runs exist so a strategy earns trust before real money is involved. Backtests alone are
not enough: on 2024 to 2026 daily prices the trend rider made about +11% while buying and
holding the S&P 500 made about +53% (a laptop test, not re-checked here). Real-money trading
stays off: start Studio with `--paper-only` and nothing can reach a live account.

## What makes it safe

* **Sandbox only.** A paper run refuses any connection whose environment is `live`, and any
  connection whose address is one of its mapping's live hosts (for Tradier,
  `api.tradier.com`), for orders and for prices. The check runs when the run starts and again
  every time Studio restarts it.
* **`--paper-only`.** With this flag every deployment Studio starts is a paper run, whatever
  the request says, and `--allow-live` cannot be given with it.
* **No keys in files.** The Tradier sandbox token is typed into Studio's Settings and saved
  encrypted in the database with your master key, which lives in the macOS keychain. It is
  never in the repository, a script or a log.

## What you see

The **Paper** tab lists every run with its days so far and its return next to buy and hold.
Open one to see:

* account value, profit or loss, return, what trading cost and the return before those costs, worst drop, number of trades, share of winning trades;
* the same figures for buying and holding the same symbols with the same starting cash
  (equal amounts in each, bought at the first day's close);
* a chart of both account values and a chart of both drops from their highest point;
* open positions and every trade.

Results are kept as records of kind `paper_run` and `paper_point` in the database Studio uses
(the workspace's `.studio/data.db`, or the database given with `--db-url`). They stay after the
deployment is stopped or deleted, until you delete them in the Paper tab.

## How a run works

* **Daily bars.** A paper run takes finished daily bars from a market-data provider (Tradier's
  sandbox market data by default). Studio checks every few minutes (300 s by default) and
  applies each day once, after it has finished. Tradier's daily bars are dated in New York time,
  so a day counts as finished at midnight New York time (9 PM Pacific).
* **Warm-up.** Strategies such as the trend rider need weeks of history (its 50-day average)
  before they act. A paper run starts with the last 120 days (adjustable, at most 1000) from the
  same provider, so it can act on its first live day. These days are saved in the deployment's
  log, so a restart rebuilds the same state without asking for them again; they are not counted
  in the results.
* **Orders.** The strategy decides on a day's close and its orders go out after that. In the
  sandbox they fill on Tradier's delayed paper market; on the simulated account they fill at the
  next price Studio sees.
* **Restarts.** After a restart a paper run picks up after the last day it applied: the newest
  finished day is applied if it is new, and never twice. Only the newest day is fetched, so if
  Studio was off for several days, the days in between are skipped.

## Set it up on a Mac

You do these steps yourself; nothing here needs a password or token in a file.

1. **A master key in the keychain** (once). It encrypts the token in the database.

   ```sh
   cargo build --release -p studio -p dbtool
   security add-generic-password -s eztrading -a eztrading -w "$(target/release/ezt-db master-key new)"
   ```

2. **Start Studio in paper-only mode.** [`scripts/paper-studio.sh`](../scripts/paper-studio.sh)
   reads the key from the keychain into the environment and starts Studio with `--paper-only`
   on <http://127.0.0.1:8787>:

   ```sh
   scripts/paper-studio.sh --import examples/brokers/tradier.json   # the first time
   scripts/paper-studio.sh                                          # every later time
   ```

   The first start saves the Tradier mapping and the `tradier-sandbox` connection.

3. **The Tradier sandbox token** (once). With a Tradier brokerage account, open
   <https://web.tradier.com/user/api> and copy the sandbox access token and account number. In
   Studio open **Settings**:
   * **Brokerage accounts → tradier-sandbox**: type the token and the account number, save,
     then **Test**. The test only reads the account; it never places an order.
   * **Import JSON** (in the Settings sidebar): pick `examples/data-providers/tradier.json`.
     The `tradier` market-data provider then shows under **Settings → Market data**; type the same
     sandbox token as its key there and **Test** it.

4. **Start a paper run.** Open **Paper**. The defaults are the trend rider on `SPY`, orders to
   `tradier-sandbox`, prices from `tradier`, 120 warm-up days. Change the symbols if you like
   (separated by commas) and press **Start paper run**. With the sandbox, returns are measured
   against the sandbox account's balance when the run starts; the starting cash box only applies
   to Studio's simulated account. The trend rider sizes its trades with its own `capital`
   setting ($100,000 by default).

5. **Leave it running.** Results only build up while Studio runs. On a laptop that means
   keeping it awake and Studio open (for example `caffeinate -i scripts/paper-studio.sh`). To
   start Studio when you log in, a LaunchAgent can run the script; save this as
   `~/Library/LaunchAgents/com.eztrading.paper.plist` with your own paths, then run
   `launchctl load ~/Library/LaunchAgents/com.eztrading.paper.plist`:

   ```xml
   <?xml version="1.0" encoding="UTF-8"?>
   <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
   <plist version="1.0"><dict>
     <key>Label</key><string>com.eztrading.paper</string>
     <key>ProgramArguments</key><array><string>/Users/YOU/eztrading/scripts/paper-studio.sh</string></array>
     <key>WorkingDirectory</key><string>/Users/YOU/eztrading</string>
     <key>RunAtLoad</key><true/>
     <key>KeepAlive</key><true/>
     <key>StandardOutPath</key><string>/Users/YOU/Library/Logs/eztrading-paper.log</string>
     <key>StandardErrorPath</key><string>/Users/YOU/Library/Logs/eztrading-paper.log</string>
   </dict></plist>
   ```

   When a sleeping Mac wakes, Studio applies the newest finished day; days it slept through
   are skipped, not applied late. For an unbroken record use a machine that stays on (a small
   server running the same script works the same way).

## Limits

* Tradier's sandbox market data is delayed 15 minutes and its fills are simulated, so results
  will not match what real orders would get.
* The Tradier adapter was tested against a local stand-in built from Tradier's documentation,
  not the real sandbox ([tradier.md](tradier.md)). Run the connection test first and look at the
  first few sandbox orders.
* Past and paper results don't predict real-money results.
