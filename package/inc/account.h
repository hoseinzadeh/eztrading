#pragma once

#include <mutex>
#include <unordered_map>
#include <ticker.h>

class Position {
public:
    Ticker *ticker;
    float shares;

    Position(Ticker *ticker = NULL): ticker(ticker), shares(0) {}

    float value() {
        if (ticker) return ticker->close * shares;
        return 0;
    }

    operator const float() const { return shares; }
    template <class T> bool  operator<(const T &val) { return shares < val; }
    template <class T> bool  operator>(const T &val) { return shares > val; }
    template <class T> bool operator<=(const T &val) { return shares <= val; }
    template <class T> bool operator>=(const T &val) { return shares >= val; }
    template <class T> bool operator==(const T &val) { return shares == val; }
    template <class T> bool operator!=(const T &val) { return shares != val; }
};

/// One bot's holdings and cash; the bot's machine owns it, so bots never share holdings.
/// The host opens it with the bot's starting capital; from then on buys are limited to the cash
/// and every fill is reported to the host. A book nobody opened (a plain test) just counts shares.
struct Book {
    std::mutex m;
    std::unordered_map<std::string, Position> positions;
    double cash = 0;
    bool tracked = false;
    bool warned = false;
    /// Orders go to a real brokerage account: the host places them (see `ezt_set_order_hook`).
    bool brokered = false;

    void open(double capital) {
        std::lock_guard<std::mutex> lock(m);
        tracked = true;
        cash = capital;
    }
};

namespace sml {
/// The book of the bot whose process is on this thread (a shared one outside any bot).
Book &current_book();
/// The number of that bot (0: none).
unsigned current_run();
/// The newest close and bar time of `sym` (false: no prices yet).
bool last_price(const std::string &sym, double &price, int64_t &ts);
/// Before an order changes a bot's account: false if the bot is being stopped.
bool begin_order();
/// Whether the state running on this thread has ordered something in this wake.
bool wake_has_ordered();
/// The process goes on to another state in the same wake (`goto X now`).
void next_state();
/// Note what an order did to a bot's account during this wake, for its next saved state.
void note_change(const Book &book, const std::string &sym, double shares, double cash);
/// Tell the host about a fill (see `ezt_set_fill_hook`).
void report_fill(unsigned run, const std::string &sym, double shares, double price, int64_t ts);
void warn(const std::string &text);
/// A trade this brokered bot made before it was restarted, which its saved state doesn't have:
/// taken as the outcome of this order (false: there is none).
bool take_replay(const std::string &sym, bool buy, double &filled, double &price);
/// Places a brokered bot's order. `wanted` shares were asked for, `allowed` is what its cash or
/// holding covers. True if `filled` shares traded at `price`.
bool place_order(const std::string &sym, bool buy, double wanted, double allowed, double &filled, double &price);
}

class Account {
private:
    float cash_ = 0; // the broker layer sets it; the sandbox account starts empty
public:
    /// Cash available, as `account.cash()` in SML.
    float cash() const;
    /// Cash plus what the holdings are worth at the latest prices.
    float equity() const;
    float buying_power() const { return cash(); }
    void set_cash(float c) { cash_ = c; }
    // TODO: Change there to place order
    //  signal order;
    //  listen order;
    //  state PLACE: goto WAIT on order.is_placed() {
    //      order = account.request(Buy(sym, shares));
    //  }
    //  state WAIT: goto DONE on order.is_executed();
    Position &buy(const Symbol &sym, float shares, Worker *job);
    Position &buy(const Symbol &sym, float shares, float &purchased, Worker *job);
    Position &sell(const Symbol &sym, float shares, Worker *job);
    // With the reason of the order, `account.sell(sym, n, "stop loss")`: Studio's results add up
    // the sales by reason; here it changes nothing.
    Position &buy(const Symbol &sym, float shares, const std::string &, Worker *job) { return buy(sym, shares, job); }
    Position &sell(const Symbol &sym, float shares, const std::string &, Worker *job) { return sell(sym, shares, job); }
    Position &position(const Symbol &sym);
};

extern Account SandBox;

