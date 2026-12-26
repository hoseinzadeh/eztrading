# Trading through Tradier (stocks and options)

EZTrading trades through [Tradier](https://tradier.com)'s brokerage API with a
mapping, read by the same generic adapter as every other brokerage ([brokers.md](brokers.md#connections-and-mappings)).
It trades US stocks, single options and option spreads of 2 to 4 legs, and starts
in Tradier's **sandbox** (paper money). Nothing about Tradier is built into
EZTrading: you import the example file, or write your own mapping.

> **Status:** tested against a local stand-in written from Tradier's public API
> documentation (`core/broker/tests/tradier.rs`), and briefly against the real
> sandbox on 2026-12-13 with the market closed: account, positions, quote, one
> market order (accepted and left working), finding it again by its tag, and
> cancelling it. **Fills, options and spreads have not been tried there yet.**

## 1. Credentials (local only)

With a Tradier brokerage account, open <https://web.tradier.com/user/api> and copy the sandbox
access token and account number. Either type them into Settings later (they are saved
encrypted and never shown again), or keep them in your shell or a `.env` file,
which is git-ignored (start from [`.env.example`](../.env.example)):

```sh
cp .env.example .env          # then edit .env
set -a; . ./.env; set +a      # export TRADIER_TOKEN and TRADIER_ACCOUNT
```

The example connection in [`tradier.json`](../examples/brokers/tradier.json) only
names the variables (`"credentials.token": {"env": "TRADIER_TOKEN"}`), never their
values. The token is sent only to Tradier's hosts and is redacted from every error.

## 2. Try it

```sh
# once: save the Tradier mapping and the tradier-sandbox connection in the configuration store
cargo run -p studio -- --import examples/brokers/tradier.json
# later starts need no --import
cargo run -p studio            # http://127.0.0.1:8787
```

[`examples/brokers/tradier.json`](../examples/brokers/tradier.json) holds the
mapping (a `broker_mapping` record) and the sandbox connection (a `brokers`
record); see [brokers.md](brokers.md#the-import-file). You can also import it from
the dashboard (`POST /api/brokers/import`), and add or edit Tradier accounts under
Settings → **Brokerage accounts**, where the token can be typed in or given as
`${TRADIER_TOKEN}`.

Open **Live → Brokerage accounts → tradier-sandbox → Test** (or **Test** on the
connection in Settings). The test only reads (balances, positions, open orders, a
quote) and never places an order. Then deploy a strategy with *Orders go to:
tradier-sandbox* and a broker price feed. The sandbox's market data is delayed, so
fills will not match live prices.

## What the mapping does

| | |
| --- | --- |
| Sandbox by default | `environment: "paper"` always talks to `https://sandbox.tradier.com` and cannot be pointed at `api.tradier.com`. |
| Open or close is inferred | A strategy says buy or sell. The adapter reads the position and sends `buy`/`sell`/`buy_to_cover` for shares and `buy_to_open`, `sell_to_close`, `sell_to_open`, `buy_to_close` for options. An order that would cross through zero (long to short in one go) is refused. |
| No short stock | A share sale larger than what is held is refused (it would be a short sale). |
| Whole shares | Tradier trades whole shares: a fractional size is rounded **down** (with a note in the activity log); option contracts must be whole. |
| No duplicate orders | Every order carries its client id as the Tradier `tag`. Before placing, the adapter looks for an order with that tag today and returns it instead of sending a second one; after an outage it looks again before calling the outcome unknown. Placements are never retried blindly. |
| Real state, not "ok" | Tradier answers `200 ok` before its own checks; the adapter reads every new order back, so a later rejection shows as a `rejected` order with Tradier's reason. |
| Contract terms per contract | Each option's contract size and expiry date come from Tradier's quote, so adjusted contracts are valued at their real size. |
| Open orders | Tradier lists the whole day's orders, 25 to a page unless asked for more; the adapter reads every page (`paging` in the mapping) and reports only working ones as open. |

Options use OCC symbols (`SPY250117C00500000`: root, `YYMMDD`, `C`/`P`, strike × 1000).
A spread is placed with `Broker::place_multileg` (`MultiLegRequest`: legs, a net
`debit`/`credit`/`even`/`market` price, time in force, client id).

## Safety checks for options

`Guarded` (the layer every deployment trades through) now also:

* values options per contract (× the contract size Tradier reports, 100 by default)
  for `max_order_value` and `max_position_value`;
* refuses any sell larger than the position held, for shares and options, so no
  strategy can open a short or an **uncovered (naked) short option**;
* for spreads, requires every opening short contract to be covered by a long
  contract of the same right (calls or puts) in the same order, and values the
  spread at the larger of the premium paid and its worst-case loss
  (widest strike distance × contract size per short contract);
* with the kill switch on, allows only spreads that close existing positions.

## Real money (opt-in)

Live trading needs all of these, on purpose:

1. add a live connection: import [`tradier-live.json.example`](../examples/brokers/tradier-live.json.example)
   after `tradier.json` (`--import examples/brokers/tradier-live.json.example`) and set
   `TRADIER_LIVE_TOKEN` and `TRADIER_LIVE_ACCOUNT` (separate from the sandbox ones),
   or add one in Settings with environment *live* and type its token there;
2. start Studio with `--allow-live`;
3. keep both `max_order_value` and `max_position_value` set;
4. use a real price feed and type `tradier-live` in the Deploy dialog.

## Not done yet

* **Expiry is simulated in cash.** SML strategies trade options through Tradier
  ([brokers.md](brokers.md#options-in-sml)), but Studio books an option still held
  at expiry as settled in cash; Tradier exercises or assigns it into shares, which
  Studio does not track yet. Close options before they expire.
* **Expiry time and Studio's own book are assumed.** The safety checks use the
  contract size Tradier reports, but Studio's position book still uses the
  configured contract size (100), and Tradier gives only an expiry date, so the
  time of day comes from `expiry_hour_utc` (4 pm New York).
* **Index weeklies are not listed.** `call_option` asks for the underlying's own
  root, so `SPXW`-style roots are not offered for `SPX`.
* The option endpoints (expirations, strikes, chains with greeks, multi-leg orders) are tested against
  a stand-in server built from Tradier's documentation, not against the sandbox.
* No streaming (Tradier's streaming API is a separate session API); quotes are polled.
* No OCO/OTO/bracket orders, no order changes (cancel and re-place instead).
* Only the [order server](orders.md) keeps to Tradier's request limits (`per_minute` in the
  mapping). Studio does not; each of its placements makes about four calls (position, tag
  lookup, place, read back).
