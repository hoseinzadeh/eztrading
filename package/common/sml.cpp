// The SML standard library for compiled strategies. See package/inc/sml.h. Every rule here
// mirrors Studio's interpreter (core/studio/src/sim*), so a strategy behaves the same in a
// backtest and in a deployment; tests/parity checks that they agree.
#include <pthread.h>
#include <eztrading.h>
#include <sml.h>

#include <array>
#include <atomic>
#include <charconv>
#include <cstdio>
#include <cstring>
#include <ctime>
#include <limits>
#include <mutex>
#include <set>
#include <shared_mutex>
#include <tuple>
#include <unordered_map>
#include <sstream>

namespace sml {

// ---- host hooks ------------------------------------------------------------------------------

namespace {
struct Hooks {
    std::mutex m;
    void (*log)(void *, int, const char *) = nullptr;
    void *log_ctx = nullptr;
    int (*ask)(void *, const char *, const char *, const char *, void *, void (*)(void *, const char *, size_t)) = nullptr;
    void *ask_ctx = nullptr;
    std::atomic<bool> stopped{false};
    std::atomic<double> bar_secs{0.0};
    void (*fill)(void *, unsigned, const char *, double, double, long long) = nullptr;
    void *fill_ctx = nullptr;
    void (*saved)(void *, unsigned, const char *) = nullptr;
    void *saved_ctx = nullptr;
    int (*order)(void *, unsigned, const char *, int, double, double, double *, double *) = nullptr;
    void *order_ctx = nullptr;
    void (*replayed)(void *, unsigned, unsigned long long) = nullptr;
    void *replayed_ctx = nullptr;
    std::shared_ptr<const Calendar> calendar;
};
Hooks &hooks() {
    static Hooks h;
    return h;
}
} // namespace

// ---- per-run settings -------------------------------------------------------------------------

namespace {
/// What the host set up for the next run launched on this thread (`ezt_next_machine`).
struct Pending {
    bool set = false;
    AskFn ask = nullptr;
    void *ctx = nullptr;
    bool ai_stopped = false;
    double bar_secs = 0.0;
};
thread_local Pending pending;
thread_local unsigned pending_run = 0;
thread_local std::shared_ptr<const Calendar> pending_calendar;
thread_local double pending_capital = 0;
thread_local std::string pending_snapshot;
thread_local bool pending_brokered = false;
/// Trades of the next bot that happened after its saved state was written.
thread_local std::vector<machine::Replay> pending_replays;
/// What orders did to accounts during the wake running on this thread.
struct Change {
    const Book *book;
    std::string sym;
    double shares, cash;
};
thread_local std::vector<Change> changes;
/// Whether the wake on this thread has ordered something, and whether the thread could be
/// cancelled (by a stop, or the job deadline) before it did.
thread_local bool wake_ordered = false;
/// The same for the state that is running: a wake runs several when they `goto X now`.
thread_local bool state_ordered = false;
/// The process whose wake is running on this thread.
thread_local Worker *current_wake = nullptr;

thread_local machine *bound = nullptr;
} // namespace

machine::machine() {
    run_id_.store(pending_run);
    pending_run = 0;
    calendar_ = std::move(pending_calendar);
    pending_calendar.reset();
    if (pending_capital > 0) book_.open(pending_capital);
    pending_capital = 0;
    if (!pending_snapshot.empty()) {
        load_snapshot(pending_snapshot);
        pending_snapshot.clear();
    }
    book_.brokered = pending_brokered;
    pending_brokered = false;
    replays_ = std::move(pending_replays);
    pending_replays.clear();
    for (auto &[key, entry] : restore_)
        if (!key.empty()) unwoken_.insert(key);
    if (pending.set) {
        ask_ = pending.ask;
        ask_ctx_ = pending.ctx;
        ai_stopped_.store(pending.ai_stopped);
        bar_secs_.store(pending.bar_secs > 0 ? pending.bar_secs : 0.0);
        pending = Pending{};
    }
}

// Lines of `proc <key>`, `state <name>`, `var <name> <value>` (tab separated), then the account.
void machine::load_snapshot(const std::string &text) {
    std::istringstream in(text);
    std::string line, key;
    while (std::getline(in, line)) {
        const size_t a = line.find('\t');
        if (a == std::string::npos) continue;
        const std::string what = line.substr(0, a), rest = line.substr(a + 1);
        const size_t b = rest.find('\t');
        const std::string first = snapshot::unescape(rest.substr(0, b));
        const std::string second = b == std::string::npos ? std::string() : snapshot::unescape(rest.substr(b + 1));
        if (what == "proc") {
            key = first;
            restore_[key];
        } else if (what == "state") {
            restore_[key].state = first;
        } else if (what == "var") {
            restore_[key].vars[first] = second;
        } else if (what == "cash") {
            std::lock_guard<std::mutex> lock(book_.m);
            book_.tracked = true;
            book_.cash = cash_ = std::strtod(first.c_str(), nullptr);
        } else if (what == "pos") {
            std::lock_guard<std::mutex> lock(book_.m);
            const double shares = std::strtod(second.c_str(), nullptr);
            book_.positions[first].shares = (float)shares;
            held_[first] = shares;
        }
    }
    // A process that has not woken again keeps what it had.
    snap_ = restore_;
}

snapshot::Reader machine::restored(const std::string &key) {
    std::lock_guard<std::mutex> lock(snap_m_);
    if (!members_restored_) {
        members_restored_ = true;
        {
            // What is committed starts as the account now, before any process has acted.
            std::lock_guard<std::mutex> book(book_.m);
            cash_ = book_.cash;
            held_.clear();
            for (auto &[sym, pos] : book_.positions)
                if (pos.shares != 0) held_[sym] = pos.shares;
        }
        auto members = restore_.find("");
        if (members != restore_.end()) __load_members(snapshot::Reader{&members->second});
    }
    auto found = restore_.find(key);
    return snapshot::Reader{found == restore_.end() ? nullptr : &found->second};
}

// Only this process's own orders go into the committed account: another process of the bot may be
// part way through a wake, and its orders belong with its variables, at its own commit.
void machine::commit(const std::string &key, const snapshot::Writer &process) {
    // Runs when the commit is done, saved or not: a stop waiting for this order may go on.
    struct OrderDone {
        machine &m;
        ~OrderDone() {
            state_ordered = false;
            if (wake_ordered) {
                wake_ordered = false;
                {
                    std::lock_guard<std::mutex> lock(m.order_m_);
                    m.ordering_--;
                }
                m.order_cv_.notify_all();
            }
        }
    } done{*this};
    std::lock_guard<std::mutex> committing(commit_m_);
    settle_replays(key);
    snapshot::Writer members;
    __save_members(members);
    bool durable = false;
    {
        std::lock_guard<std::mutex> lock(snap_m_);
        auto before = snap_.find(key);
        durable = process.entry.state != (before == snap_.end() ? std::string() : before->second.state);
        snap_[key] = process.entry;
        snap_[""] = std::move(members.entry);
        for (auto it = changes.begin(); it != changes.end();) {
            if (it->book != &book_) {
                ++it;
                continue;
            }
            durable = true;
            cash_ += it->cash;
            double &shares = held_[it->sym];
            shares += it->shares;
            if (std::abs(shares) < 1e-9) held_.erase(it->sym);
            it = changes.erase(it);
        }
        snap_version_++;
    }
    if (!durable) return;
    auto &h = hooks();
    void (*fn)(void *, unsigned, const char *);
    void *ctx;
    {
        std::lock_guard<std::mutex> lock(h.m);
        fn = h.saved;
        ctx = h.saved_ctx;
    }
    if (fn && run_id()) fn(ctx, run_id(), snapshot_text().c_str());
}

// The host is told that replay `id` is now on the account.
static void replayed(unsigned run, unsigned long long id) {
    auto &h = hooks();
    void (*fn)(void *, unsigned, unsigned long long);
    void *ctx;
    {
        std::lock_guard<std::mutex> lock(h.m);
        fn = h.replayed;
        ctx = h.replayed_ctx;
    }
    if (fn) fn(ctx, run, id);
}

bool machine::take_replay(const std::string &sym, bool buy, double &filled, double &price) {
    unsigned long long id;
    {
        std::lock_guard<std::mutex> lock(replay_m_);
        auto it = std::find_if(replays_.begin(), replays_.end(), [&](const Replay &r) { return r.sym == sym && (r.shares > 0) == buy; });
        if (it == replays_.end()) return false;
        id = it->id;
        filled = std::abs(it->shares);
        price = it->price;
        replays_.erase(it);
    }
    replayed(run_id(), id);
    return true;
}

void machine::add_replay(const Replay &r) {
    std::lock_guard<std::mutex> lock(replay_m_);
    replays_.push_back(r);
}

// Once every process has had the wake it would have re-run, what none of them ordered again is
// put on the account as it is: it did happen.
void machine::settle_replays(const std::string &key) {
    std::vector<Replay> left;
    {
        std::lock_guard<std::mutex> lock(replay_m_);
        if (!unwoken_.empty()) {
            unwoken_.erase(key);
            if (!unwoken_.empty()) return;
        } else if (restore_.empty() && woken_.insert(key).second) {
            // With nothing saved, which processes there are isn't known: one waking a second
            // time says they have all had a turn.
            return;
        }
        left.swap(replays_);
    }
    for (auto &r : left) {
        {
            std::lock_guard<std::mutex> lock(book_.m);
            book_.positions[r.sym].shares += (float)r.shares;
            book_.cash -= r.shares * r.price;
        }
        changes.push_back({&book_, r.sym, r.shares, -r.shares * r.price});
        replayed(run_id(), r.id);
        report_fill(run_id(), r.sym, r.shares, r.price, 0);
    }
}

void machine::apply_fill(const std::string &sym, double shares, double price) {
    std::lock_guard<std::mutex> committing(commit_m_);
    {
        std::lock_guard<std::mutex> lock(book_.m);
        book_.positions[sym].shares += (float)shares;
        book_.cash -= shares * price;
    }
    {
        std::lock_guard<std::mutex> lock(snap_m_);
        cash_ -= shares * price;
        double &held = held_[sym];
        held += shares;
        if (std::abs(held) < 1e-9) held_.erase(sym);
        snap_version_++;
    }
    report_fill(run_id(), sym, shares, price, 0);
    auto &h = hooks();
    void (*fn)(void *, unsigned, const char *);
    void *ctx;
    {
        std::lock_guard<std::mutex> lock(h.m);
        fn = h.saved;
        ctx = h.saved_ctx;
    }
    if (fn && run_id()) fn(ctx, run_id(), snapshot_text().c_str());
}

bool take_replay(const std::string &sym, bool buy, double &filled, double &price) {
    machine *m = machine::current();
    return m && m->take_replay(sym, buy, filled, price);
}

bool place_order(const std::string &sym, bool buy, double wanted, double allowed, double &filled, double &price) {
    auto &h = hooks();
    int (*fn)(void *, unsigned, const char *, int, double, double, double *, double *);
    void *ctx;
    {
        std::lock_guard<std::mutex> lock(h.m);
        fn = h.order;
        ctx = h.order_ctx;
    }
    // nothing to place it with: never pretend it traded
    return fn && fn(ctx, current_run(), sym.c_str(), buy ? 1 : 0, wanted, allowed, &filled, &price) != 0;
}

std::string machine::snapshot_text() const {
    std::lock_guard<std::mutex> lock(snap_m_);
    std::string out = "ezt-snapshot\t1\n";
    out += "cash\t" + snapshot::num_text(cash_) + "\n";
    for (auto &[sym, shares] : held_) out += "pos\t" + snapshot::escape(sym) + "\t" + snapshot::num_text(shares) + "\n";
    for (auto &[key, entry] : snap_) {
        out += "proc\t" + snapshot::escape(key) + "\n";
        if (!entry.state.empty()) out += "state\t" + snapshot::escape(entry.state) + "\n";
        for (auto &[name, value] : entry.vars) out += "var\t" + snapshot::escape(name) + "\t" + snapshot::escape(value) + "\n";
    }
    return out;
}

bool machine::begin_order() {
    if (current_wake && current_wake->expired.load()) return false;
    std::lock_guard<std::mutex> lock(order_m_);
    if (halted_) return false;
    state_ordered = true;
    if (!wake_ordered) {
        wake_ordered = true;
        ordering_++;
    }
    return true;
}

bool machine::halt(std::chrono::milliseconds wait) {
    std::unique_lock<std::mutex> lock(order_m_);
    halted_ = true;
    return order_cv_.wait_for(lock, wait, [this] { return ordering_ == 0; });
}

machine *machine::current() { return bound; }
void machine::bind(machine *m) { bound = m; }

void log(int level, const std::string &text) {
    machine *m = machine::current();
    const std::string line = m && m->run_id() ? "[bot " + std::to_string(m->run_id()) + "] " + text : text;
    auto &h = hooks();
    void (*fn)(void *, int, const char *);
    void *ctx;
    {
        std::lock_guard<std::mutex> lock(h.m);
        fn = h.log;
        ctx = h.log_ctx;
    }
    if (fn) fn(ctx, level, line.c_str());
    else if (level == LOG) std::fprintf(stdout, "%s\n", line.c_str());
    else std::fprintf(stderr, "%s: %s\n", level == WARNING ? "warning" : "error", line.c_str());
}

void report(const std::string &where, const std::string &what) { log(ERROR, where.empty() ? what : where + ": " + what); }

[[noreturn]] void fail(const std::string &msg) { throw Error(msg); }

// ---- numbers as text -------------------------------------------------------------------------

std::string show_num(double x) {
    if (std::isnan(x)) return "NaN";
    if (std::isinf(x)) return x > 0 ? "inf" : "-inf";
    char buf[512];
    auto r = std::to_chars(buf, buf + sizeof(buf), x, std::chars_format::fixed);
    return std::string(buf, r.ptr);
}

double from_float(float f) {
    if (!std::isfinite(f)) return (double)f;
    char buf[64];
    auto r = std::to_chars(buf, buf + sizeof(buf), f);
    double d = 0;
    std::from_chars(buf, r.ptr, d);
    return d;
}

bool total_less(double a, double b) {
    auto key = [](double x) {
        int64_t i;
        std::memcpy(&i, &x, sizeof(i));
        return i ^ (int64_t)((uint64_t)(i >> 63) >> 1);
    };
    return key(a) < key(b);
}

// ---- Value -----------------------------------------------------------------------------------

Value::Value(const List &list) : k(LIST), l(std::make_shared<List>(list)) {}
Value::Value(std::initializer_list<Value> items) : k(LIST), l(std::make_shared<List>(items)) {}
Value::Value(const Ind &i) : k(NUM), n(i.value()) {}
Value::Value(const Value &o) : k(o.k), n(o.n), b(o.b), s(o.s) {
    if (o.l) l = std::make_shared<List>(*o.l);
    if (o.m) m = std::make_shared<Map<Value>>(*o.m);
}
Value &Value::operator=(const Value &o) {
    if (this != &o) {
        Value copy(o);
        *this = std::move(copy);
    }
    return *this;
}

void Value::check() const {
    if (k == MISSING) no_key(s);
}

const char *Value::kind() const {
    switch (k) {
    case UNIT: return "an uninitialised value";
    case NUM: return "a number";
    case BOOL: return "a boolean";
    case STR: return "a string";
    case LIST: return "a list";
    case MAP: return "a map";
    default: return "a missing value";
    }
}

double Value::num() const {
    switch (kind_of()) {
    case NUM: return n;
    case BOOL: return b ? 1.0 : 0.0;
    default: fail(std::string("expected a number but found ") + kind());
    }
}

const std::string &Value::str() const {
    if (kind_of() != STR) fail(std::string("expected a string but found ") + kind());
    return s;
}
List &Value::list() {
    if (kind_of() != LIST) fail(std::string("expected a list but found ") + kind());
    return *l;
}
const List &Value::list() const {
    if (kind_of() != LIST) fail(std::string("expected a list but found ") + kind());
    return *l;
}
Map<Value> &Value::map() {
    if (kind_of() != MAP) fail(std::string("expected a map but found ") + kind());
    return *m;
}
const Map<Value> &Value::map() const {
    if (kind_of() != MAP) fail(std::string("expected a map but found ") + kind());
    return *m;
}

std::string Value::show() const {
    switch (kind_of()) {
    case NUM: return show_num(n);
    case BOOL: return b ? "true" : "false";
    case STR: return s;
    case LIST: {
        std::string out = "[";
        for (size_t i = 0; i < l->size(); i++) out += (i ? ", " : "") + (*l)[(double)i].show();
        return out + "]";
    }
    case MAP: {
        std::string out = "{";
        bool first = true;
        for (auto &[key, v] : m->items) {
            if (v.is_missing()) continue;
            out += (first ? "" : ", ") + key + ": " + v.show();
            first = false;
        }
        return out + "}";
    }
    default: return kind();
    }
}

bool Value::truthy() const {
    switch (kind_of()) {
    case BOOL: return b;
    case NUM: return n != 0.0;
    default: fail(std::string("expected a condition but found ") + kind());
    }
}

bool Value::equals(const Value &o) const {
    Kind a = kind_of(), c = o.kind_of();
    if (a != c) return false;
    switch (a) {
    case UNIT: return true;
    case NUM: return n == o.n;
    case BOOL: return b == o.b;
    case STR: return s == o.s;
    case LIST:
        if (l->size() != o.l->size()) return false;
        for (size_t i = 0; i < l->size(); i++)
            if (!(*l)[(double)i].equals((*o.l)[(double)i])) return false;
        return true;
    case MAP: {
        auto x = m->keys(), y = o.m->keys();
        if (x != y) return false;
        for (auto &key : x)
            if (!m->get(Value(key)).equals(o.m->get(Value(key)))) return false;
        return true;
    }
    default: return false;
    }
}

Value Value::operator[](const Value &idx) const {
    switch (kind_of()) {
    case LIST: return (*l)[idx.num()];
    case MAP: return (*m)[idx];
    case STR: return Value(Text(s)[idx.num()]);
    default: fail(std::string("cannot index ") + kind() + " with " + idx.kind());
    }
}
Value &Value::operator[](const char *key) { return (*this)[std::string(key)]; }
Value &Value::operator[](const std::string &key) { return map()[Value(key)]; }

long long Value::len() const { return sml::len(*this); }

Value add(const Value &a, const Value &b) {
    if (a.is_str() || b.is_str()) return Value(a.show() + b.show());
    if (a.is_list() && b.is_list()) {
        List out = a.list();
        out.extend(b.list());
        return Value(out);
    }
    return Value(a.num() + b.num());
}
double sub(const Value &a, const Value &b) {
    if (a.is_str() || b.is_str()) fail("strings support `+` (joining), comparisons, `==` and `!=`");
    return a.num() - b.num();
}
double mul(const Value &a, const Value &b) {
    if (a.is_str() || b.is_str()) fail("strings support `+` (joining), comparisons, `==` and `!=`");
    return a.num() * b.num();
}
int cmp(const Value &a, const Value &b) {
    if (a.is_str() && b.is_str()) return a.str() < b.str() ? -1 : a.str() > b.str() ? 1 : 0;
    if (a.is_str() || b.is_str()) fail("strings support `+` (joining), comparisons, `==` and `!=`");
    double x = a.num(), y = b.num();
    return x < y ? -1 : x > y ? 1 : 0; // NaN compares false either way, as in Studio
}

double quotient(double a, double b) {
    if (b == 0.0) fail("division by zero");
    return a / b;
}
double rem(double a, double b) {
    if (b == 0.0) fail("division by zero");
    return std::fmod(a, b);
}
double div(double a, double b) {
    double rest = rem(a, b);
    return std::round((a - rest) / b) + 0.0; // + 0.0: no "-0"
}

// ---- Text ------------------------------------------------------------------------------------

namespace {
// UTF-8 character boundaries, so lengths and indexes count characters like Rust's `chars()`.
std::vector<std::string> chars_of(const std::string &s) {
    std::vector<std::string> out;
    for (size_t i = 0; i < s.size();) {
        unsigned char c = (unsigned char)s[i];
        size_t n = c < 0x80 ? 1 : (c >> 5) == 6 ? 2 : (c >> 4) == 14 ? 3 : (c >> 3) == 30 ? 4 : 1;
        out.push_back(s.substr(i, n));
        i += n;
    }
    return out;
}
bool is_space(unsigned char c) { return c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\f' || c == '\v'; }
} // namespace

long long Text::len() const { return (long long)chars_of(*this).size(); }
Text Text::upper() const {
    Text t = *this;
    for (auto &c : t) c = (char)std::toupper((unsigned char)c);
    return t;
}
Text Text::lower() const {
    Text t = *this;
    for (auto &c : t) c = (char)std::tolower((unsigned char)c);
    return t;
}
Text Text::trim() const {
    size_t a = 0, b = size();
    while (a < b && is_space((unsigned char)std::string::operator[](a))) a++;
    while (b > a && is_space((unsigned char)std::string::operator[](b - 1))) b--;
    return Text(substr(a, b - a));
}
Text Text::replace(const std::string &from, const std::string &to) const {
    std::string out;
    if (from.empty()) { // Rust: "abc".replace("", "-") == "-a-b-c-"
        out = to;
        for (auto &c : chars_of(*this)) out += c + to;
        return Text(out);
    }
    size_t i = 0, j;
    while ((j = find(from, i)) != npos) {
        out.append(*this, i, j - i);
        out += to;
        i = j + from.size();
    }
    out.append(*this, i, npos);
    return Text(out);
}
List Text::split(const std::string &sep) const {
    if (sep.empty()) fail("`split` needs a separator");
    List out;
    size_t i = 0, j;
    while ((j = find(sep, i)) != npos) {
        out.push_back(Value(substr(i, j - i)));
        i = j + sep.size();
    }
    out.push_back(Value(substr(i)));
    return out;
}

namespace {
// Rust's `str::parse::<f64>()`: no surrounding spaces, "inf"/"infinity"/"nan" in any case, a
// leading '+', and no hex.
bool parse_f64(const std::string &s, double &out) {
    if (s.empty()) return false;
    std::string t = s;
    size_t start = (t[0] == '+' || t[0] == '-') ? 1 : 0;
    std::string body = t.substr(start);
    std::string low;
    for (char c : body) low += (char)std::tolower((unsigned char)c);
    if (low == "inf" || low == "infinity" || low == "nan") {
        out = low == "nan" ? NAN : INFINITY;
        if (t[0] == '-') out = -out;
        return true;
    }
    for (char c : body)
        if (!(std::isdigit((unsigned char)c) || c == '.' || c == 'e' || c == 'E' || c == '+' || c == '-')) return false;
    if (body.empty() || body == ".") return false;
    if (t[0] == '+') t = body;
    auto r = std::from_chars(t.data(), t.data() + t.size(), out, std::chars_format::general);
    return r.ec == std::errc() && r.ptr == t.data() + t.size();
}
} // namespace

double Text::num() const {
    double x;
    if (!parse_f64(trim(), x)) fail("`" + *this + "` is not a number");
    return x;
}

Text Text::operator[](double i) const {
    auto cs = chars_of(*this);
    i = std::floor(i);
    if (i < 0) i += (double)cs.size();
    if (i < 0 || i >= (double)cs.size()) fail("string index out of range");
    return Text(cs[(size_t)i]);
}

Text operator+(const Text &a, const Text &b) { return Text(static_cast<const std::string &>(a) + static_cast<const std::string &>(b)); }
Text operator+(const Text &a, const char *b) { return Text(static_cast<const std::string &>(a) + b); }
Text operator+(const char *a, const Text &b) { return Text(a + static_cast<const std::string &>(b)); }
Text operator+(const Text &a, const std::string &b) { return Text(static_cast<const std::string &>(a) + b); }
Text operator+(const std::string &a, const Text &b) { return Text(a + static_cast<const std::string &>(b)); }
Text operator+(const Text &a, const Value &b) { return Text(static_cast<const std::string &>(a) + b.show()); }
Text operator+(const Value &a, const Text &b) { return Text(a.show() + static_cast<const std::string &>(b)); }

// ---- lists and maps --------------------------------------------------------------------------

double list_index(double i, size_t len, bool) {
    i = std::floor(i);
    double k = i < 0 ? (double)len + i : i;
    if (k < 0 || k >= (double)len) fail("list index out of range");
    return k;
}
void list_too_long(size_t len) {
    if (len >= 1000000) fail("the list is too long (1,000,000 items)");
}
std::string key_of(const Value &k) { return k.is_str() ? k.str() : k.show(); }
void no_key(const std::string &key) {
    fail("the map has no key `" + key + "` (use .get(key, default) when it may be missing)");
}

// ---- builtins --------------------------------------------------------------------------------

double abs(double x) { return std::fabs(x); }
double sqrt(double x) {
    if (x < 0) fail("sqrt of a negative number");
    return std::sqrt(x);
}
static double positive(const char *name, double x) {
    if (x <= 0) fail(std::string("`") + name + "` needs a positive number");
    return x;
}
double ln(double x) { return std::log(positive("ln", x)); }
double log(double x) { return std::log(positive("log", x)); }
double log10(double x) { return std::log10(positive("log10", x)); }
double exp(double x) { return std::exp(x); }
double floor(double x) { return std::floor(x); }
double ceil(double x) { return std::ceil(x); }
double sign(double x) { return x > 0 ? 1.0 : x < 0 ? -1.0 : 0.0; }
bool is_nan(double x) { return std::isnan(x); }
double round(double x) { return std::round(x); }
double round(double x, double digits) {
    int d = (int)std::clamp(digits, 0.0, 12.0);
    double f = std::pow(10.0, d);
    return std::round(x * f) / f;
}
double pow(double x, double y) { return std::pow(x, y); }
double clamp(double x, double lo, double hi) {
    if (lo > hi) fail("`clamp(x, lo, hi)` needs lo <= hi");
    return std::isnan(x) ? x : std::min(std::max(x, lo), hi);
}
double reduce(const char *name, const List &items) {
    std::vector<double> xs;
    for (auto &v : items) xs.push_back(v.num());
    std::string n = name;
    if (xs.empty()) {
        if (n == "sum") return 0;
        fail("`" + n + "` of nothing");
    }
    if (n == "min") {
        double r = INFINITY;
        for (double x : xs) r = std::fmin(r, x);
        return r;
    }
    if (n == "max") {
        double r = -INFINITY;
        for (double x : xs) r = std::fmax(r, x);
        return r;
    }
    double s = 0;
    for (double x : xs) s += x;
    return n == "sum" ? s : s / (double)xs.size();
}

long long len(const Value &v) {
    switch (v.kind_of()) {
    case Value::STR: return Text(v.str()).len();
    case Value::LIST: return v.list().len();
    case Value::MAP: return v.map().len();
    default: fail(std::string(v.kind()) + " has no length");
    }
}
long long len(const std::string &s) { return Text(s).len(); }
long long len(const char *s) { return Text(s).len(); }
std::string show_of(const Value &v) { return v.show(); }
double num_of(const Value &v) { return v.is_str() ? Text(v.str()).num() : v.num(); }

std::string format_values(const std::string &fmt, const List &args) {
    size_t next = 0;
    std::string out;
    auto cs = chars_of(fmt);
    for (size_t i = 0; i < cs.size(); i++) {
        if (cs[i] != "%") {
            out += cs[i];
            continue;
        }
        auto peek = [&]() -> char { return i + 1 < cs.size() && cs[i + 1].size() == 1 ? cs[i + 1][0] : '\0'; };
        if (peek() == '%') {
            i++;
            out += '%';
            continue;
        }
        // Flags and width are accepted and ignored; precision is honoured.
        int precision = -1;
        while (std::strchr("-+ #0123456789", peek()) && peek()) i++;
        if (peek() == '.') {
            i++;
            std::string digits;
            while (peek() && std::isdigit((unsigned char)peek())) digits += cs[++i];
            precision = digits.empty() ? 0 : std::stoi(digits);
        }
        while (peek() && std::strchr("lhz", peek())) i++;
        char conv = peek();
        if (i + 1 < cs.size()) i++;
        else conv = '\0';
        if (next >= args.size()) continue;
        const Value &v = args[(double)next++];
        bool numeric = v.kind_of() == Value::NUM;
        if (numeric && std::strchr("diu", conv) && conv) out += std::to_string((long long)std::trunc(v.num()));
        else if (numeric && conv && std::strchr("feg", conv) && precision >= 0) {
            char buf[512];
            auto r = std::to_chars(buf, buf + sizeof(buf), v.num(), std::chars_format::fixed, precision);
            out += std::string(buf, r.ptr);
        } else out += v.show();
    }
    return out;
}

thread_local long long current_bar = -1;

void print_line(const List &args) {
    std::string text;
    if (args.empty() || !args[0.0].is_str()) {
        for (size_t i = 0; i < args.size(); i++) text += (i ? " " : "") + args[(double)i].show();
    } else {
        text = format_values(args[0.0].str(), List(args.begin() + 1, args.end()));
        // Studio drops "\n" from a printf line: each call is one line of the log.
        std::string clean;
        for (size_t i = 0; i < text.size(); i++) {
            if (text[i] == '\n') continue;
            if (text[i] == '\\' && i + 1 < text.size() && text[i + 1] == 'n') {
                i++;
                continue;
            }
            clean += text[i];
        }
        while (!clean.empty() && is_space((unsigned char)clean.back())) clean.pop_back();
        text = clean;
    }
    log(LOG, text);
}

// ---- indicators ------------------------------------------------------------------------------

namespace {
struct Bar {
    int64_t ts;
    double open, high, low, close, volume;
};
struct Series {
    std::vector<Bar> bars;
    // EMA/RSI/ATR running values per (kind, period), as in Studio's memo
    std::map<std::pair<int, long long>, std::vector<std::array<double, 2>>> memo;
};
struct Market {
    std::shared_mutex m;
    std::unordered_map<std::string, Series> series;
    long long bar = -1;
};
Market &market() {
    static Market mk;
    return mk;
}
const long long MAX_PERIOD = 10000;

std::array<double, 2> step(IndKind kind, long long n, const std::vector<Bar> &bars, size_t j, std::array<double, 2> prev) {
    const std::array<double, 2> nan = {NAN, NAN};
    double k = (double)n;
    size_t un = (size_t)n;
    switch (kind) {
    case EMA:
        if (j + 1 < un) return nan;
        if (j + 1 == un) {
            double s = 0;
            for (size_t i = 0; i < un; i++) s += bars[i].close;
            return {s / k, 0.0};
        } else {
            double a = 2.0 / (k + 1.0);
            return {a * bars[j].close + (1.0 - a) * prev[0], 0.0};
        }
    case RSI: {
        auto change = [&](size_t i) { return bars[i].close - bars[i - 1].close; };
        if (j < un) return nan;
        if (j == un) {
            double g = 0, l = 0;
            for (size_t i = 1; i <= un; i++) {
                double c = change(i);
                g = g + std::fmax(c, 0.0);
                l = l + std::fmax(-c, 0.0);
            }
            return {g / k, l / k};
        }
        double c = change(j);
        return {(prev[0] * (k - 1.0) + std::fmax(c, 0.0)) / k, (prev[1] * (k - 1.0) + std::fmax(-c, 0.0)) / k};
    }
    case ATR: {
        auto tr = [&](size_t i) {
            double h = bars[i].high, l = bars[i].low, pc = bars[i - 1].close;
            return std::fmax(std::fmax(h - l, std::fabs(h - pc)), std::fabs(l - pc));
        };
        if (j < un) return nan;
        if (j == un) {
            double s = 0;
            for (size_t i = 1; i <= un; i++) s += tr(i);
            return {s / k, 0.0};
        }
        return {(prev[0] * (k - 1.0) + tr(j)) / k, 0.0};
    }
    default: return nan;
    }
}

const char *ind_names[] = {"sma", "ema", "rsi", "stddev", "highest", "lowest", "atr", "change", "pct_change"};
} // namespace

void record_bar(const std::string &sym, int64_t ts, double open, double high, double low, double close, double volume) {
    auto &mk = market();
    std::unique_lock lock(mk.m);
    Series &s = mk.series[sym];
    Bar bar{ts, open, high, low, close, volume};
    if (!s.bars.empty() && s.bars.back().ts == ts) {
        s.bars.back() = bar;
        // the last bar changed: drop running values that included it
        for (auto &[key, vals] : s.memo)
            if (vals.size() >= s.bars.size()) vals.resize(s.bars.size() - 1);
    } else {
        s.bars.push_back(bar);
    }
    mk.bar = std::max(mk.bar, (long long)s.bars.size() - 1);
}

/// The latest bars of every symbol: `symbol ts open high low close volume`, tab separated.
std::string save_bars(size_t keep) {
    auto &mk = market();
    std::shared_lock lock(mk.m);
    std::string out;
    for (auto &[sym, s] : mk.series) {
        for (size_t i = s.bars.size() > keep ? s.bars.size() - keep : 0; i < s.bars.size(); i++) {
            const Bar &b = s.bars[i];
            out += snapshot::escape(sym) + "\t" + std::to_string(b.ts);
            for (double v : {b.open, b.high, b.low, b.close, b.volume}) out += "\t" + snapshot::num_text(v);
            out += "\n";
        }
    }
    return out;
}

/// Puts saved bars before whatever has arrived since.
void load_bars(const std::string &text) {
    std::unordered_map<std::string, std::vector<Bar>> saved;
    std::istringstream in(text);
    std::string line;
    while (std::getline(in, line)) {
        std::istringstream cells(line);
        std::string sym, ts, v[5];
        std::getline(cells, sym, '\t');
        std::getline(cells, ts, '\t');
        for (auto &x : v) std::getline(cells, x, '\t');
        saved[snapshot::unescape(sym)].push_back(Bar{std::strtoll(ts.c_str(), nullptr, 10), std::strtod(v[0].c_str(), nullptr), std::strtod(v[1].c_str(), nullptr),
                                                     std::strtod(v[2].c_str(), nullptr), std::strtod(v[3].c_str(), nullptr), std::strtod(v[4].c_str(), nullptr)});
    }
    auto &mk = market();
    std::unique_lock lock(mk.m);
    for (auto &[sym, bars] : saved) {
        Series &s = mk.series[sym];
        for (const Bar &b : s.bars)
            if (bars.empty() || b.ts > bars.back().ts) bars.push_back(b);
        if (bars.size() <= s.bars.size()) continue; // already holds as much
        s.bars = std::move(bars);
        s.memo.clear();
        mk.bar = std::max(mk.bar, (long long)s.bars.size() - 1);
    }
}

void reset_bars() {
    auto &mk = market();
    std::unique_lock lock(mk.m);
    mk.series.clear();
    mk.bar = -1;
}

long long bar_index() {
    auto &mk = market();
    std::shared_lock lock(mk.m);
    return std::max(mk.bar, 0LL);
}

double bar_seconds(const std::string &sym) {
    if (machine *m = machine::current(); m && m->bar_seconds() > 0) return m->bar_seconds();
    double host = hooks().bar_secs.load();
    if (host > 0) return host;
    auto &mk = market();
    std::shared_lock lock(mk.m);
    auto it = mk.series.find(sym);
    if (it != mk.series.end() && it->second.bars.size() >= 2) {
        auto &b = it->second.bars;
        double d = (double)(b[b.size() - 1].ts - b[b.size() - 2].ts);
        if (d > 0) return d;
    }
    return 86400.0;
}

namespace {
std::string utc_date(int64_t t) {
    std::time_t at = (std::time_t)t;
    std::tm tm{};
    gmtime_r(&at, &tm);
    char buf[40];
    std::snprintf(buf, sizeof buf, "%04d-%02d-%02d", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday);
    return buf;
}
} // namespace

Session session() {
    machine *m = machine::current();
    std::shared_ptr<const Calendar> cal = m ? m->calendar() : nullptr;
    if (!cal) {
        std::lock_guard<std::mutex> lock(hooks().m);
        cal = hooks().calendar;
    }
    if (!cal) fail("`session` needs a trading calendar: choose one for this market in Settings, under Trading calendars");
    std::string sym;
    int64_t start = std::numeric_limits<int64_t>::min();
    {
        auto &mk = market();
        std::shared_lock lock(mk.m);
        for (auto &[s, series] : mk.series)
            if (!series.bars.empty() && series.bars.back().ts > start) {
                start = series.bars.back().ts;
                sym = s;
            }
    }
    if (sym.empty()) fail("`session` has no price yet");
    return cal->at(start, bar_seconds(sym), (int64_t)std::time(nullptr));
}

// Kept in agreement with core/data/src/calendar.rs, which writes the table and answers Studio.
Session Calendar::at(int64_t start, double secs, int64_t now) const {
    const int64_t day = 86400, end = start + (int64_t)std::llround(secs);
    auto outside = [] [[noreturn]] () { fail("the trading calendar does not reach the date of this bar"); };
    auto moment = [&](const Day &d, bool open, bool last, int64_t read_at) {
        Session s;
        s.date = d.date;
        if (!d.trades()) return s;
        const long long length = (d.close - d.open) / 60;
        s.minute = std::max<int64_t>(std::min(read_at, d.close) - d.open, 0) / 60;
        s.minutes_left = length - s.minute;
        s.is_open = open;
        s.is_last_bar = last;
        return s;
    };
    // a bar of a day or longer is the whole session of its date
    auto whole = [&](const Day &d) { return moment(d, true, true, std::min(now, d.close)); };
    if (secs >= (double)day && start % day == 0) {
        // a date names a day, not an instant
        const std::string date = utc_date(start);
        auto d = std::lower_bound(days.begin(), days.end(), date, [](const Day &a, const std::string &b) { return a.date < b; });
        if (d == days.end() || d->date != date) outside();
        return whole(*d);
    }
    // the last day that has begun
    auto it = std::upper_bound(days.begin(), days.end(), start, [](int64_t t, const Day &d) { return t < d.midnight; });
    if (it == days.begin() || (it == days.end() && start >= days.back().midnight + day)) outside();
    const size_t i = (size_t)(it - days.begin()) - 1;
    if (secs >= (double)day) return whole(days[i]);
    for (size_t k = i; k <= i + 1 && k < days.size(); k++)
        // a price before the open does not belong to the session, though its bar will
        if (days[k].trades() && start < days[k].close && (start >= days[k].open || std::min(now, end) > days[k].open)) return moment(days[k], true, end >= days[k].close, std::min(now, end));
    return moment(days[i], false, false, end);
}

std::shared_ptr<const Calendar> Calendar::read(const char *text) {
    if (!text || !*text) return nullptr;
    // bots with the same calendar share it
    static std::mutex m;
    static std::unordered_map<std::string, std::weak_ptr<const Calendar>> known;
    std::lock_guard<std::mutex> lock(m);
    if (auto it = known.find(text); it != known.end())
        if (auto kept = it->second.lock()) return kept;
    std::erase_if(known, [](const auto &e) { return e.second.expired(); });
    auto cal = std::make_shared<Calendar>();
    std::istringstream in{std::string(text)};
    Day d;
    while (in >> d.date >> d.midnight >> d.open >> d.close) cal->days.push_back(d);
    if (cal->days.empty()) return nullptr;
    known[text] = cal;
    return cal;
}

const std::string &symbol_of(const Signal<Ticker> &sig) {
    for (auto &[sym, s] : Tickers)
        if (&s == &sig) return sym;
    fail("this value is not a ticker from `Tickers`");
}

TickerAt bar_at(const std::string &sym, long long off) {
    auto &mk = market();
    std::shared_lock lock(mk.m);
    auto it = mk.series.find(sym);
    if (it == mk.series.end()) fail("no price data for symbol `" + sym + "`");
    auto &bars = it->second.bars;
    long long last = (long long)bars.size() - 1;
    long long idx = last + off;
    if (idx < 0) throw NoHistory{};
    if (idx > last) fail("a strategy cannot look into the future");
    const Bar &b = bars[(size_t)idx];
    TickerAt at{};
    at.bar.timestamp = b.ts;
    at.bar.open = (float)b.open;
    at.bar.high = (float)b.high;
    at.bar.low = (float)b.low;
    at.bar.close = (float)b.close;
    at.bar.volume = (int)b.volume;
    return at;
}

// ---- accounts: what each bot holds, and the fills the host is told about -----------------------

Book &current_book() {
    static Book shared;
    machine *m = machine::current();
    return m ? m->book() : shared;
}

unsigned current_run() {
    machine *m = machine::current();
    return m ? m->run_id() : 0;
}

bool last_price(const std::string &sym, double &price, int64_t &ts) {
    auto &mk = market();
    std::shared_lock lock(mk.m);
    auto it = mk.series.find(sym);
    if (it == mk.series.end() || it->second.bars.empty()) return false;
    const Bar &b = it->second.bars.back();
    price = b.close;
    ts = b.ts;
    return std::isfinite(price);
}

bool wake_has_ordered() { return state_ordered; }
void next_state() { state_ordered = false; }

bool begin_order() {
    machine *m = machine::current();
    return !m || m->begin_order();
}

void note_change(const Book &book, const std::string &sym, double shares, double cash) {
    changes.push_back({&book, sym, shares, cash});
}

void report_fill(unsigned run, const std::string &sym, double shares, double price, int64_t ts) {
    auto &h = hooks();
    void (*fn)(void *, unsigned, const char *, double, double, long long);
    void *ctx;
    {
        std::lock_guard<std::mutex> lock(h.m);
        fn = h.fill;
        ctx = h.fill_ctx;
    }
    if (fn && run) fn(ctx, run, sym.c_str(), shares, price, (long long)ts);
}

void warn(const std::string &text) { log(WARNING, text); }

Ind indicator(const std::string &sym, const char *method, const List &args) {
    int kind = -1;
    for (int i = 0; i < 9; i++)
        if (!std::strcmp(ind_names[i], method)) kind = i;
    if (kind < 0) fail(std::string("a ticker has no indicator `") + method + "`");
    long long n;
    if (args.empty()) n = (kind == RSI || kind == ATR) ? 14 : (kind == CHANGE || kind == PCT_CHANGE) ? 1 : 20;
    else if (args.size() == 1) {
        double x = args[0.0].num();
        if (!(std::isfinite(x) && x >= 1.0)) fail(std::string("`") + method + "` needs a period of at least 1 bar");
        n = (long long)std::round(x);
    } else fail(std::string("`") + method + "` takes one period (bars, or a duration such as 5 days)");
    if (n <= 0 || n > MAX_PERIOD) fail(std::string("`") + method + "` needs a period between 1 bar and 10000 bars");
    return Ind{(IndKind)kind, sym, n, 0};
}

double Ind::value() const {
    auto &mk = market();
    std::unique_lock lock(mk.m); // the memo grows as values are read
    auto it = mk.series.find(sym);
    if (it == mk.series.end()) fail("no price data for symbol `" + sym + "`");
    auto &bars = it->second.bars;
    long long last = (long long)bars.size() - 1;
    long long idx = last + off;
    if (idx < 0) throw NoHistory{};
    if (idx > last) fail("a strategy cannot look into the future");
    size_t i = (size_t)idx, un = (size_t)n;
    auto window = [&](auto f) {
        if (i + 1 < un) return (double)NAN;
        return f(i + 1 - un, i);
    };
    double v = NAN;
    switch (kind) {
    case SMA:
        v = window([&](size_t a, size_t b) { double s = 0; for (size_t k = a; k <= b; k++) s += bars[k].close; return s / (double)n; });
        break;
    case STDDEV:
        v = window([&](size_t a, size_t b) {
            double s = 0;
            for (size_t k = a; k <= b; k++) s += bars[k].close;
            double mean = s / (double)n, q = 0;
            for (size_t k = a; k <= b; k++) q += std::pow(bars[k].close - mean, 2);
            return std::sqrt(q / (double)n);
        });
        break;
    case HIGHEST:
        v = window([&](size_t a, size_t b) { double r = -INFINITY; for (size_t k = a; k <= b; k++) r = std::fmax(r, bars[k].high); return r; });
        break;
    case LOWEST:
        v = window([&](size_t a, size_t b) { double r = INFINITY; for (size_t k = a; k <= b; k++) r = std::fmin(r, bars[k].low); return r; });
        break;
    case CHANGE: v = i >= un ? bars[i].close - bars[i - un].close : NAN; break;
    case PCT_CHANGE: v = i >= un && bars[i - un].close != 0.0 ? (bars[i].close / bars[i - un].close - 1.0) * 100.0 : NAN; break;
    case EMA:
    case RSI:
    case ATR: {
        auto &series = it->second.memo[{(int)kind, n}];
        while (series.size() <= i) {
            size_t j = series.size();
            std::array<double, 2> prev = series.empty() ? std::array<double, 2>{NAN, NAN} : series.back();
            series.push_back(step(kind, n, bars, j, prev));
        }
        auto [a, b] = series[i];
        if (kind == RSI) v = std::isnan(a) ? NAN : b == 0.0 ? (a == 0.0 ? 50.0 : 100.0) : 100.0 - 100.0 / (1.0 + a / b);
        else v = a;
        break;
    }
    }
    if (std::isnan(v)) throw NoHistory{};
    return v;
}

Then then_of(const Ind &i) { return {i.value(), i[-1].value()}; }
Then then_of(const Signal<Ticker> &t) {
    Ind close{SMA, symbol_of(t), 1, 0}; // the close is a 1-bar average
    return {close.value(), close[-1].value()};
}
Then then_of(const Value &v) { return {v.num(), v.num()}; }
bool crosses_above(Then a, Then b) { return a.then <= b.then && a.now > b.now; }
bool crosses_below(Then a, Then b) { return a.then >= b.then && a.now < b.now; }

// ---- AI --------------------------------------------------------------------------------------

namespace {
thread_local std::string ai_last_error;
thread_local bool ai_failed = false;
std::mutex reported_m;
std::set<std::string> reported;

struct Answer {
    int status; // 0 answered, 1 failed (fallback), 2 fatal
    std::string text;
};

Answer ask_ai(const std::string &conn, const std::string &system, const std::string &prompt) {
    auto &h = hooks();
    machine *m = machine::current();
    if (h.stopped.load() || (m && m->ai_stopped())) return {1, "the kill switch is on, so AI calls are stopped"};
    AskFn fn = nullptr;
    void *ctx = nullptr;
    if (m) std::tie(fn, ctx) = m->inference();
    if (!fn) {
        std::lock_guard<std::mutex> lock(h.m);
        fn = h.ask;
        ctx = h.ask_ctx;
    }
    if (!fn) return {1, "AI calls are off in this run"};
    std::string out;
    int st = fn(ctx, conn.c_str(), system.c_str(), prompt.c_str(), &out,
                [](void *sink, const char *s, size_t n) { static_cast<std::string *>(sink)->append(s, n); });
    if (st == 2) fail(out);
    if (st != 0) return {1, out};
    return {0, Text(out).trim()};
}

Value fall_back(const std::string &why, const Value &fallback) {
    std::string note = "AI: " + why + "; the fallback was used";
    {
        std::lock_guard<std::mutex> lock(reported_m);
        if (reported.size() < 50 && reported.insert(note).second) log(WARNING, note);
    }
    ai_failed = true;
    ai_last_error = why;
    return fallback;
}

Answer call(const std::string &conn, const std::string &system, const std::string &prompt) {
    Answer a = ask_ai(conn, system, prompt);
    if (a.status == 0) {
        ai_failed = false;
        ai_last_error.clear();
    }
    return a;
}

bool is_alnum(const std::string &c) { return c.size() > 1 || std::isalnum((unsigned char)c[0]); }
std::string lower_str(std::string s) {
    for (auto &c : s) c = (char)std::tolower((unsigned char)c);
    return s;
}
std::string normalise(const std::string &s) {
    auto cs = chars_of(Text(s).trim());
    size_t a = 0, b = cs.size();
    while (a < b && !is_alnum(cs[a])) a++;
    while (b > a && !is_alnum(cs[b - 1])) b--;
    std::string out;
    for (size_t i = a; i < b; i++) out += cs[i];
    return lower_str(out);
}
} // namespace

std::string text_arg(const Value &v) { return v.show(); }

static long pick_option(const std::string &answer, const std::vector<std::string> &opts) {
    std::string a = normalise(answer);
    for (size_t i = 0; i < opts.size(); i++)
        if (normalise(opts[i]) == a) return (long)i;
    std::vector<std::string> words;
    std::string cur;
    for (auto &c : chars_of(answer)) {
        if (is_alnum(c) || c == "_" || c == "-") cur += c;
        else {
            words.push_back(lower_str(cur));
            cur.clear();
        }
    }
    words.push_back(lower_str(cur));
    long hit = -1, hits = 0;
    for (size_t i = 0; i < opts.size(); i++)
        if (std::find(words.begin(), words.end(), normalise(opts[i])) != words.end()) {
            hit = (long)i;
            hits++;
        }
    return hits == 1 ? hit : -1;
}

static bool first_number(const std::string &s, double &out) {
    long start = -1;
    for (size_t i = 0; i <= s.size(); i++) {
        char c = i < s.size() ? s[i] : '\0';
        if (i < s.size() && (std::isdigit((unsigned char)c) || c == '.' || ((c == '-' || c == '+') && start < 0))) {
            if (start < 0) start = (long)i;
        } else if (start >= 0) {
            if (parse_f64(s.substr((size_t)start, i - (size_t)start), out)) return true;
            start = -1;
        }
    }
    return false;
}

static int yes_no(const std::string &s) {
    std::string cur;
    for (auto &c : chars_of(s)) {
        if (is_alnum(c)) cur += c;
        else if (!cur.empty()) break;
    }
    cur = lower_str(cur);
    if (cur == "yes" || cur == "true" || cur == "y") return 1;
    if (cur == "no" || cur == "false" || cur == "n") return 0;
    return -1;
}

namespace {
// A strict JSON reader (like serde_json) for AI answers. Null values are dropped.
struct Json {
    const std::string &s;
    size_t i = 0;
    void ws() { while (i < s.size() && (s[i] == ' ' || s[i] == '\t' || s[i] == '\n' || s[i] == '\r')) i++; }
    bool lit(const char *w) {
        size_t n = std::strlen(w);
        if (s.compare(i, n, w) == 0) { i += n; return true; }
        return false;
    }
    bool str(std::string &out) {
        if (i >= s.size() || s[i] != '"') return false;
        i++;
        while (i < s.size() && s[i] != '"') {
            unsigned char c = (unsigned char)s[i];
            if (c < 0x20) return false;
            if (c != '\\') { out += s[i++]; continue; }
            if (++i >= s.size()) return false;
            char e = s[i++];
            switch (e) {
            case '"': out += '"'; break;
            case '\\': out += '\\'; break;
            case '/': out += '/'; break;
            case 'b': out += '\b'; break;
            case 'f': out += '\f'; break;
            case 'n': out += '\n'; break;
            case 'r': out += '\r'; break;
            case 't': out += '\t'; break;
            case 'u': {
                auto hex4 = [&](unsigned &cp) {
                    if (i + 4 > s.size()) return false;
                    cp = 0;
                    for (int k = 0; k < 4; k++) {
                        char h = s[i++];
                        cp = cp * 16 + (std::isdigit((unsigned char)h) ? h - '0' : (std::tolower(h) >= 'a' && std::tolower(h) <= 'f') ? std::tolower(h) - 'a' + 10 : 99);
                        if (cp > 0xFFFF) return false;
                    }
                    return true;
                };
                unsigned cp;
                if (!hex4(cp)) return false;
                if (cp >= 0xD800 && cp < 0xDC00) {
                    unsigned lo;
                    if (!(lit("\\u") && hex4(lo) && lo >= 0xDC00 && lo < 0xE000)) return false;
                    cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                } else if (cp >= 0xDC00 && cp < 0xE000) return false;
                if (cp < 0x80) out += (char)cp;
                else if (cp < 0x800) { out += (char)(0xC0 | (cp >> 6)); out += (char)(0x80 | (cp & 0x3F)); }
                else if (cp < 0x10000) { out += (char)(0xE0 | (cp >> 12)); out += (char)(0x80 | ((cp >> 6) & 0x3F)); out += (char)(0x80 | (cp & 0x3F)); }
                else { out += (char)(0xF0 | (cp >> 18)); out += (char)(0x80 | ((cp >> 12) & 0x3F)); out += (char)(0x80 | ((cp >> 6) & 0x3F)); out += (char)(0x80 | (cp & 0x3F)); }
                break;
            }
            default: return false;
            }
        }
        if (i >= s.size()) return false;
        i++;
        return true;
    }
    // returns false on a syntax error; `present` is false for null
    bool value(Value &out, bool &present) {
        ws();
        present = true;
        if (i >= s.size()) return false;
        char c = s[i];
        if (c == '{') {
            i++;
            Map<Value> m;
            ws();
            if (i < s.size() && s[i] == '}') { i++; out = Value(m); return true; }
            while (true) {
                ws();
                std::string k;
                if (!str(k)) return false;
                ws();
                if (i >= s.size() || s[i++] != ':') return false;
                Value v;
                bool p;
                if (!value(v, p)) return false;
                if (p) m.set(Value(k), v);
                else m.remove(Value(k)); // a later null removes nothing earlier in serde either way
                ws();
                if (i < s.size() && s[i] == ',') { i++; continue; }
                if (i < s.size() && s[i] == '}') { i++; break; }
                return false;
            }
            out = Value(m);
            return true;
        }
        if (c == '[') {
            i++;
            List l;
            ws();
            if (i < s.size() && s[i] == ']') { i++; out = Value(l); return true; }
            while (true) {
                Value v;
                bool p;
                if (!value(v, p)) return false;
                if (p) l.push_back(v);
                ws();
                if (i < s.size() && s[i] == ',') { i++; continue; }
                if (i < s.size() && s[i] == ']') { i++; break; }
                return false;
            }
            out = Value(l);
            return true;
        }
        if (c == '"') {
            std::string t;
            if (!str(t)) return false;
            out = Value(t);
            return true;
        }
        if (lit("true")) { out = Value(true); return true; }
        if (lit("false")) { out = Value(false); return true; }
        if (lit("null")) { present = false; return true; }
        // number: -?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?
        size_t st = i;
        if (s[i] == '-') i++;
        if (i < s.size() && s[i] == '0') i++;
        else if (i < s.size() && s[i] >= '1' && s[i] <= '9') while (i < s.size() && std::isdigit((unsigned char)s[i])) i++;
        else return false;
        if (i < s.size() && s[i] == '.') {
            i++;
            if (!(i < s.size() && std::isdigit((unsigned char)s[i]))) return false;
            while (i < s.size() && std::isdigit((unsigned char)s[i])) i++;
        }
        if (i < s.size() && (s[i] == 'e' || s[i] == 'E')) {
            i++;
            if (i < s.size() && (s[i] == '+' || s[i] == '-')) i++;
            if (!(i < s.size() && std::isdigit((unsigned char)s[i]))) return false;
            while (i < s.size() && std::isdigit((unsigned char)s[i])) i++;
        }
        double x;
        std::from_chars(s.data() + st, s.data() + i, x);
        out = Value(x);
        return true;
    }
};

bool json_object(const std::string &s, Map<Value> &out) {
    size_t a = s.find('{'), b = s.rfind('}');
    if (a == std::string::npos || b == std::string::npos || b < a) return false;
    std::string body = s.substr(a, b - a + 1);
    Json j{body};
    Value v;
    bool p;
    if (!j.value(v, p) || !p) return false;
    j.ws();
    if (j.i != body.size() || !v.is_map()) return false;
    out = v.map();
    return true;
}

std::string join(const std::vector<std::string> &xs) {
    std::string out;
    for (size_t i = 0; i < xs.size(); i++) out += (i ? ", " : "") + xs[i];
    return out;
}
} // namespace

Text AI::ask(const Value &prompt, const Value &fallback) const {
    Answer a = call(conn, "Answer briefly and plainly.", text_arg(prompt));
    if (a.status == 0 && !a.text.empty()) return Text(a.text);
    return Text(fall_back(a.status == 0 ? "the answer was empty" : a.text, fallback));
}

Text AI::choose(const Value &prompt, const List &options, const Value &fallback) const {
    std::vector<std::string> opts;
    for (auto &o : options) opts.push_back(text_arg(o));
    if (opts.empty()) fail("`choose` needs at least one option");
    Answer a = call(conn, "Answer with exactly one of these options and nothing else: " + join(opts) + ".", text_arg(prompt));
    if (a.status != 0) return Text(fall_back(a.text, fallback));
    long i = pick_option(a.text, opts);
    if (i < 0) return Text(fall_back("the answer was not one of the options", fallback));
    return Text(options[(double)i]);
}

double AI::score(const Value &prompt, const Value &low, const Value &high, const Value &fallback) const {
    double lo = low.num(), hi = high.num();
    if (!(lo < hi)) fail("`score(prompt, low, high, fallback)` needs low < high");
    Answer a = call(conn, "Answer with a single number from " + show_num(lo) + " to " + show_num(hi) + " and nothing else.", text_arg(prompt));
    if (a.status != 0) return fall_back(a.text, fallback).num();
    double x;
    if (!first_number(a.text, x)) return fall_back("the answer was not a number", fallback).num();
    if (!(x >= lo && x <= hi)) return fall_back("the score was out of range", fallback).num();
    return x;
}

bool AI::yes(const Value &prompt, const Value &fallback) const {
    Answer a = call(conn, "Answer with yes or no and nothing else.", text_arg(prompt));
    if (a.status != 0) return fall_back(a.text, fallback).truthy();
    int y = yes_no(a.text);
    if (y < 0) return fall_back("the answer was not yes or no", fallback).truthy();
    return y == 1;
}

Map<Value> AI::json(const Value &prompt, const List &fields) const { return json(prompt, fields, Value(Map<Value>())); }

Map<Value> AI::json(const Value &prompt, const List &fields, const Value &fallback) const {
    std::vector<std::string> names;
    for (auto &f : fields) names.push_back(text_arg(f));
    Answer a = call(conn, "Answer with one JSON object with exactly these fields and nothing else: " + join(names) + ".", text_arg(prompt));
    if (a.status != 0) return fall_back(a.text, fallback).map();
    Map<Value> obj;
    if (!json_object(a.text, obj)) return fall_back("the answer was not a JSON object", fallback).map();
    Map<Value> out;
    for (auto &name : names)
        if (obj.has(Value(name))) out.set(Value(name), obj.get(Value(name)));
    if (out.len() == 0 && !names.empty()) return fall_back("the JSON answer had none of the fields", fallback).map();
    return out;
}

void checkpoint() {
    if (current_wake && current_wake->expired.load(std::memory_order_relaxed))
        throw std::runtime_error("one wake ran longer than the scheduler allows");
}

void Wake::begin(Worker *process) {
    current_wake = process;
    ai_failed = ai_failed_;
    ai_last_error = ai_error_;
}

void Wake::end() {
    ai_failed_ = ai_failed;
    ai_error_ = ai_last_error;
    current_wake = nullptr;
}

bool AI::ok() const { return !ai_failed; }
Text AI::error() const { return Text(ai_failed ? ai_last_error : std::string()); }

// ---- call depth ------------------------------------------------------------------------------

static thread_local int depth = 0;
CallDepth::CallDepth() {
    if (++depth > 32) {
        depth--;
        fail("calls are nested more than 32 deep (runaway recursion?)");
    }
}
CallDepth::~CallDepth() { depth--; }

} // namespace sml

extern "C" void ezt_next_run_id(unsigned id) { sml::pending_run = id; }

extern "C" void ezt_set_log(void (*fn)(void *ctx, int level, const char *line), void *ctx) {
    auto &h = sml::hooks();
    std::lock_guard<std::mutex> lock(h.m);
    h.log = fn;
    h.log_ctx = ctx;
}

extern "C" void ezt_set_inference(int (*ask)(void *, const char *, const char *, const char *, void *, void (*)(void *, const char *, size_t)),
                                  void *ctx) {
    auto &h = sml::hooks();
    std::lock_guard<std::mutex> lock(h.m);
    h.ask = ask;
    h.ask_ctx = ctx;
}

extern "C" void ezt_ai_set_stopped(int stopped) { sml::hooks().stopped.store(stopped != 0); }

extern "C" void ezt_set_bar_seconds(double seconds) { sml::hooks().bar_secs.store(seconds); }

extern "C" void ezt_next_calendar(const char *days) { sml::pending_calendar = sml::Calendar::read(days); }

extern "C" void ezt_set_calendar(const char *days) {
    auto cal = sml::Calendar::read(days);
    std::lock_guard<std::mutex> lock(sml::hooks().m);
    sml::hooks().calendar = std::move(cal);
}

extern "C" void ezt_next_machine(sml::AskFn ask, void *ctx, int ai_stopped, double bar_seconds) {
    sml::pending = sml::Pending{true, ask, ctx, ai_stopped != 0, bar_seconds};
}

extern "C" void ezt_machine_ai_set_stopped(sml::machine *m, int stopped) {
    if (m) m->set_ai_stopped(stopped != 0);
}

extern "C" void ezt_machine_set_bar_seconds(sml::machine *m, double seconds) {
    if (m) m->set_bar_seconds(seconds);
}

TickerAt bars_ago(const Signal<Ticker> &ticker, long long offset) {
    return sml::bar_at(sml::symbol_of(ticker), offset);
}

extern "C" void ezt_next_capital(double capital) { sml::pending_capital = capital; }

extern "C" void ezt_next_snapshot(const char *text) { sml::pending_snapshot = text ? text : ""; }

extern "C" unsigned long long ezt_machine_snapshot(sml::machine *m, void (*write)(void *, const char *, size_t), void *ctx) {
    if (!m) return 0;
    const auto between = m->between_commits();
    if (!between) return 0; // a commit is under way: it keeps what matters itself
    const unsigned long long version = m->snapshot_version();
    if (write) {
        const std::string text = m->snapshot_text();
        write(ctx, text.data(), text.size());
    }
    return version;
}

extern "C" int ezt_machine_halt(sml::machine *m, unsigned wait_ms) {
    return !m || m->halt(std::chrono::milliseconds(wait_ms));
}

extern "C" void ezt_set_saved_hook(void (*fn)(void *, unsigned, const char *), void *ctx) {
    auto &h = sml::hooks();
    std::lock_guard<std::mutex> lock(h.m);
    h.saved = fn;
    h.saved_ctx = ctx;
}

extern "C" void ezt_set_order_hook(int (*fn)(void *, unsigned, const char *, int, double, double, double *, double *), void *ctx) {
    auto &h = sml::hooks();
    std::lock_guard<std::mutex> lock(h.m);
    h.order = fn;
    h.order_ctx = ctx;
}

extern "C" void ezt_next_brokered(int brokered) { sml::pending_brokered = brokered != 0; }

extern "C" void ezt_next_replay(unsigned long long id, const char *sym, double shares, double price) {
    if (sym) sml::pending_replays.push_back({id, sym, shares, price});
}

extern "C" void ezt_machine_replay(sml::machine *m, unsigned long long id, const char *sym, double shares, double price) {
    if (m && sym) m->add_replay({id, sym, shares, price});
}

extern "C" void ezt_set_replayed_hook(void (*fn)(void *, unsigned, unsigned long long), void *ctx) {
    auto &h = sml::hooks();
    std::lock_guard<std::mutex> lock(h.m);
    h.replayed = fn;
    h.replayed_ctx = ctx;
}

extern "C" void ezt_machine_fill(sml::machine *m, const char *sym, double shares, double price) {
    if (m && sym) m->apply_fill(sym, shares, price);
}

extern "C" void ezt_set_fill_hook(void (*fn)(void *, unsigned, const char *, double, double, long long), void *ctx) {
    auto &h = sml::hooks();
    std::lock_guard<std::mutex> lock(h.m);
    h.fill = fn;
    h.fill_ctx = ctx;
}

extern "C" double ezt_machine_book(sml::machine *m, void (*held)(void *, const char *, double, double), void *ctx) {
    if (!m) return -1;
    Book &b = m->book();
    std::lock_guard<std::mutex> lock(b.m);
    if (!b.tracked) return -1;
    for (auto &[sym, pos] : b.positions) {
        if (pos.shares == 0) continue;
        double price = NAN;
        int64_t ts = 0;
        sml::last_price(sym, price, ts);
        if (held) held(ctx, sym.c_str(), pos.shares, price);
    }
    return b.cash;
}

extern "C" void ezt_history_save(void (*write)(void *, const char *, size_t), void *ctx) {
    const std::string text = sml::save_bars(2000);
    write(ctx, text.data(), text.size());
}

extern "C" void ezt_history_load(const char *text) {
    if (text) sml::load_bars(text);
}
