#pragma once

#include <sig.h>
#include <unordered_map>

/***** Temporary *****/

typedef std::string Symbol;

class Ticker {
public:
    int64_t timestamp;
    float open, high, low, close;
    int volume;

    operator const float() const { return close; }
    bool operator<(const float &val) { return close < val; }
    bool operator>(const float &val) { return close > val; }
    bool operator<=(const float &val) { return close <= val; }
    bool operator>=(const float &val) { return close >= val; }
    bool operator==(const float &val) { return close == val; }
    bool operator!=(const float &val) { return close != val; }
};

extern std::unordered_map<Symbol, Signal<Ticker>> Tickers;

/// A past bar, usable like the current one: `Tickers[sym][-3]->close`.
struct TickerAt {
    Ticker bar;
    const Ticker *operator->() const { return &bar; }
    const Ticker &operator*() const { return bar; }
    operator float() const { return bar.close; }
};

/// The bar `offset` bars from the newest one (0 or negative), from the recorded bars.
TickerAt bars_ago(const Signal<Ticker> &ticker, long long offset);