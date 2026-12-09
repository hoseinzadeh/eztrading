# Trading through Tradier (stocks and options)

EZTrading has a native adapter for [Tradier](https://tradier.com)'s brokerage API
(`core/broker/src/tradier.rs`). It trades US stocks, single options and option
spreads of 2 to 4 legs, and starts in Tradier's **sandbox** (paper money).

> **Status:** tested against a local stand-in written from Tradier's public API
> documentation (`core/broker/tests/tradier.rs`), **not yet against the real
> sandbox**. Run the connection test and a few sandbox orders before relying on it.

## 1. Credentials (local only)

Create a sandbox account at <https://developer.tradier.com> and copy its access
token and account number. Put them in your shell or in a `.env` file, which is
git-ignored (start from [`.env.example`](../.env.example)):

```sh
cp .env.example .env          # then edit .env
set -a; . ./.env; set +a      # export TRADIER_TOKEN and TRADIER_ACCOUNT
```

The connection file [`brokers/tradier-sandbox.json`](../brokers/tradier-sandbox.json)
only names the variables (`${TRADIER_TOKEN}`, `${TRADIER_ACCOUNT}`); the adapter
refuses a file that contains a literal token. Values are redacted from every error.

## 2. Try it

```sh
cargo run -p studio            # http://127.0.0.1:8787
```

Open **Live → Brokerage connections → tradier-sandbox → Test**. The test only
reads (balances, positions, open orders, a quote) and never places an order.
Then deploy a strategy with *Orders go to: tradier-sandbox* and a broker price
feed. The sandbox's market data is delayed, so fills will not match live prices.

## What the adapter does

| | |
| --- | --- |
| Sandbox by default | `environment: "paper"` always talks to `https://sandbox.tradier.com` and cannot be pointed at `api.tradier.com`. |
| Open or close is inferred | A strategy says buy or sell. The adapter reads the position and sends `buy`/`sell`/`buy_to_cover` for shares and `buy_to_open`, `sell_to_close`, `sell_to_open`, `buy_to_close` for options. An order that would cross through zero (long to short in one go) is refused. |
| No short stock | A share sale larger than what is held is refused (it would be a short sale). |
| Whole shares | Tradier trades whole shares: a fractional size is rounded **down** (with a note in the activity log); option contracts must be whole. |
| No duplicate orders | Every order carries its client id as the Tradier `tag`. Before placing, the adapter looks for an order with that tag today and returns it instead of sending a second one; after an outage it looks again before calling the outcome unknown. Placements are never retried blindly. |
| Real state, not "ok" | Tradier answers `200 ok` before its own checks; the adapter reads every new order back, so a later rejection shows as a `rejected` order with Tradier's reason. |
| Open orders | Tradier lists the whole day's orders; only working ones are reported as open. |

Options use OCC symbols (`SPY250117C00500000`: root, `YYMMDD`, `C`/`P`, strike × 1000).
A spread is placed with `Broker::place_multileg` (`MultiLegRequest`: legs, a net
`debit`/`credit`/`even`/`market` price, time in force, client id).

## Safety checks for options

`Guarded` (the layer every deployment trades through) now also:

* values options per contract (× 100) for `max_order_value` and `max_position_value`;
* refuses any sell larger than the position held, for shares and options, so no
  strategy can open a short or an **uncovered (naked) short option**;
* for spreads, requires every opening short contract to be covered by a long
  contract of the same right (calls or puts) in the same order, and values the
  spread at the larger of the premium paid and its worst-case loss
  (widest strike distance × 100 per short contract);
* with the kill switch on, allows only spreads that close existing positions.

## Real money (opt-in)

Live trading needs all of these, on purpose:

1. copy [`brokers/tradier-live.json.example`](../brokers/tradier-live.json.example)
   to `brokers/tradier-live.json` (git-ignored) and set `TRADIER_LIVE_TOKEN` and
   `TRADIER_LIVE_ACCOUNT` (separate from the sandbox ones);
2. start Studio with `--allow-live`;
3. keep both `max_order_value` and `max_position_value` set;
4. use a real price feed and type `tradier-live` in the Deploy dialog.

## Not done yet

* **Expiry is simulated in cash.** SML strategies trade options through Tradier
  ([brokers.md](brokers.md#options-in-sml)), but Studio books an option still held
  at expiry as settled in cash; Tradier exercises or assigns it into shares, which
  Studio does not track yet. Close options before they expire.
* **Contract size and expiry time are assumed.** Studio and the safety checks use
  the configured contract size (100) and expiry time (4 pm New York) rather than
  the values Tradier reports per contract, so adjusted and non-standard contracts
  are valued wrongly.
* **Index weeklies are not listed.** `call_option` asks for the underlying's own
  root, so `SPXW`-style roots are not offered for `SPX`.
* The option endpoints (expirations, strikes, multi-leg orders) are tested against
  a stand-in server built from Tradier's documentation, not against the sandbox.
* No streaming (Tradier's streaming API is a separate session API); quotes are polled.
* No OCO/OTO/bracket orders, no order changes (cancel and re-place instead).
* Tradier's rate limits are not tracked; each placement makes about four calls
  (position, tag lookup, place, read back).
