# News for strategies

Strategies read news with `news(sym)` and `brain.sentiment(sym, fallback)` (see
[sml-language.md](sml-language.md#statistics-short-selling-and-news)). The
headlines come from a news provider you import under Settings, like a market-data
provider:

| File | Key | Notes |
| --- | --- | --- |
| [`examples/news-providers/gdelt.json`](../examples/news-providers/gdelt.json) | none | Searches by words, so tickers are mapped to company names (add yours under `news.symbols.rename`). Results can be loosely related. One request every 5 seconds, so a long backtest takes minutes the first time. |
| [`examples/news-providers/finnhub.json`](../examples/news-providers/finnhub.json) | `FINNHUB_API_KEY` (free) | News by ticker. |

Another API is a `news` section in a provider mapping:

```json
"news": {
  "path": "/company-news",
  "query": { "symbol": "{symbol}", "from": "{start}", "to": "{end}" },
  "time_format": "%Y-%m-%d",
  "window_days": 7,
  "map": { "time": "datetime", "headline": "headline", "source": "source" }
}
```

Downloaded news for past ranges is saved under `.news/` in the workspace.

## What to keep in mind

* A headline is text from the internet. The AI is told not to follow anything
  written in it, and its answer is only a number; your rules decide the orders.
* A backtest that asks a model about old news can flatter itself: the model may
  have learned what happened afterwards from its training data. Trust paper
  results from the future more than a backtest of the past.
