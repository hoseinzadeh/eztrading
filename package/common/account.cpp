#include <account.h>
#include <algorithm>
#include <cmath>

std::unordered_map<Symbol, Signal<Ticker>> Tickers;
Account SandBox;

float Account::cash() const {
    Book &b = sml::current_book();
    std::lock_guard<std::mutex> lock(b.m);
    return b.tracked ? (float)b.cash : cash_;
}

float Account::equity() const {
    Book &b = sml::current_book();
    std::lock_guard<std::mutex> lock(b.m);
    if (!b.tracked) return cash_;
    double total = b.cash;
    for (auto &[sym, pos] : b.positions) {
        double price = 0;
        int64_t ts = 0;
        if (pos.shares != 0 && sml::last_price(sym, price, ts)) total += pos.shares * price;
    }
    return (float)total;
}

Position &Account::buy(const Symbol &sym, float shares, Worker *job) {
    float purchased;
    return buy(sym, shares, purchased, job);
}

// A brokered bot's order: the brokerage says what traded, and only that goes on the account.
// No lock is held while the order is placed.
static Position &brokered(Book &b, const Symbol &sym, bool buy, float shares, float &traded, bool preprocessing) {
    traded = 0;
    double allowed = shares;
    Position *pos;
    {
        std::lock_guard<std::mutex> lock(b.m);
        pos = &b.positions[sym];
        double price = 0;
        int64_t ts = 0;
        if (!buy) allowed = std::min(pos->shares, shares);
        else if (sml::last_price(sym, price, ts) && price > 0 && (double)shares > b.cash / price)
            allowed = std::floor(std::max(0.0, b.cash / price));
    }
    if (preprocessing || !sml::begin_order()) return *pos;
    double filled = 0, price = 0;
    // Made before a restart: it is this order, and nothing is sent.
    if (!sml::take_replay(sym, buy, filled, price) && !sml::place_order(sym, buy, shares, allowed, filled, price)) return *pos;
    if (filled <= 0) return *pos;
    traded = (float)filled;
    const double change = buy ? filled : -filled;
    {
        std::lock_guard<std::mutex> lock(b.m);
        pos->shares += (float)change;
        b.cash -= change * price;
        sml::note_change(b, sym, change, -change * price);
    }
    sml::report_fill(sml::current_run(), sym, change, price, 0);
    return *pos;
}

Position &Account::buy(const Symbol &sym, float shares, float &purchased, Worker *job) {
    Book &b = sml::current_book();
    if (b.brokered) return brokered(b, sym, true, shares, purchased, job->is_preprocessing);
    double price = 0;
    int64_t ts = 0;
    float q = shares;
    bool fill = false;
    Position *pos;
    {
        std::lock_guard<std::mutex> lock(b.m);
        pos = &b.positions[sym];
        purchased = 0;
        if (job->is_preprocessing || !sml::begin_order()) return *pos;
        bool priced = b.tracked && sml::last_price(sym, price, ts) && price > 0;
        if (priced) {
            float affordable = (float)std::max(0.0, b.cash / price);
            if (q > affordable) {
                if (!b.warned) {
                    b.warned = true;
                    sml::warn("not enough cash: a buy of " + std::to_string(shares) + " " + sym + " was reduced to " + std::to_string(affordable));
                }
                q = affordable;
            }
        }
        const float before = pos->shares;
        const double cash_before = b.cash;
        pos->shares += purchased = q;
        if (priced && q > 0) {
            b.cash -= (double)q * price;
            fill = true;
        }
        if (pos->shares != before) sml::note_change(b, sym, (double)pos->shares - before, b.cash - cash_before);
    }
    if (fill) sml::report_fill(sml::current_run(), sym, q, price, ts);
    return *pos;
}

Position &Account::sell(const Symbol &sym, float shares, Worker *job) {
    Book &b = sml::current_book();
    float traded;
    if (b.brokered) return brokered(b, sym, false, shares, traded, job->is_preprocessing);
    double price = 0;
    int64_t ts = 0;
    float val = 0;
    bool fill = false;
    Position *pos;
    {
        std::lock_guard<std::mutex> lock(b.m);
        pos = &b.positions[sym];
        if (job->is_preprocessing || !sml::begin_order()) return *pos;
        val = std::min(pos->shares, shares);
        const float before = pos->shares;
        const double cash_before = b.cash;
        if (b.tracked && val > 0 && sml::last_price(sym, price, ts) && price > 0) {
            b.cash += (double)val * price;
            fill = true;
        }
        pos->shares -= val;
        if (pos->shares != before) sml::note_change(b, sym, (double)pos->shares - before, b.cash - cash_before);
    }
    if (fill) sml::report_fill(sml::current_run(), sym, -val, price, ts);
    return *pos;
}

Position &Account::position(const Symbol &sym) {
    Book &b = sml::current_book();
    std::lock_guard<std::mutex> lock(b.m);
    return b.positions[sym];
}
