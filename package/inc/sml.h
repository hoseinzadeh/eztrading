#pragma once
// The SML standard library for compiled strategies: numbers, text, lists, maps, indicators and
// AI calls, with the same behaviour as Studio's interpreter (core/studio/src/sim). The compiler
// calls these as `sml::name(...)` so a strategy's own functions with the same names still win.

#include <algorithm>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <initializer_list>
#include <map>
#include <memory>
#include <stdexcept>
#include <string>
#include <type_traits>
#include <vector>
#include <ticker.h>
#include <account.h>
#include <contents.h>

namespace sml {

/// A strategy error: stops the process that raised it and is reported to the host.
struct Error : std::runtime_error {
    using std::runtime_error::runtime_error;
};

/// An indicator has no value yet (too few bars): the wake is skipped, as in Studio.
struct NoHistory {};

/// Log levels passed to the host's log hook.
enum Level { LOG = 0, WARNING = 1, ERROR = 2 };
void log(int level, const std::string &line);

/// A number as Rust's `{}` prints it (Studio's `show`): shortest form, no exponent.
std::string show_num(double x);
/// The shortest decimal that reads back as `f`, as a double (0.08f -> 0.08, not 0.0799999982).
double from_float(float f);

template <class T> struct is_num : std::bool_constant<std::is_arithmetic_v<T> && !std::is_same_v<T, bool>> {};
template <class T> inline constexpr bool is_num_v = is_num<std::remove_cvref_t<T>>::value;

class Value;
class Text;
class Ind;
template <class T> class Vec;
template <class V> class Map;
using List = Vec<Value>;

// ---------------------------------------------------------------------------------------------
// Value: a dynamic value, used for list items, map values and AI answers.

class Value {
public:
    enum Kind { UNIT, NUM, BOOL, STR, LIST, MAP, MISSING };

    Value() : k(UNIT) {}
    Value(bool b) : k(BOOL), b(b) {}
    Value(float x) : k(NUM), n(from_float(x)) {}
    template <class T, std::enable_if_t<is_num_v<T> && !std::is_same_v<std::remove_cvref_t<T>, float>, int> = 0>
    Value(T x) : k(NUM), n((double)x) {}
    Value(const char *s) : k(STR), s(s) {}
    Value(const std::string &s) : k(STR), s(s) {}
    Value(const List &l);
    template <class T, std::enable_if_t<!std::is_same_v<T, Value>, int> = 0> Value(const Vec<T> &l);
    template <class V> Value(const Map<V> &m);
    // explicit: these already convert to numbers, and two routes to a comparison are ambiguous
    explicit Value(const Ind &i);
    explicit Value(const Ticker &t) : k(NUM), n(from_float(t.close)) {}
    explicit Value(const Position &p) : k(NUM), n(from_float(p.shares)) {}
    Value(std::initializer_list<Value> items);

    Value(const Value &o);
    Value(Value &&o) noexcept = default;
    Value &operator=(const Value &o);
    Value &operator=(Value &&o) noexcept = default;

    static Value missing(const std::string &key) { Value v; v.k = MISSING; v.s = key; return v; }

    Kind kind_of() const { check(); return k; }
    /// Studio's names for kinds, used in error messages.
    const char *kind() const;
    bool is_num() const { return kind_of() == NUM; }
    bool is_str() const { return kind_of() == STR; }
    bool is_list() const { return kind_of() == LIST; }
    bool is_map() const { return kind_of() == MAP; }
    bool is_unit() const { return k == UNIT; }
    bool is_missing() const { return k == MISSING; }

    double num() const;
    const std::string &str() const;
    List &list();
    const List &list() const;
    Map<Value> &map();
    const Map<Value> &map() const;
    std::string show() const;
    bool truthy() const;

    operator double() const { return num(); }
    explicit operator std::string() const { return show(); }
    explicit operator bool() const { return truthy(); }

    bool equals(const Value &o) const;
    Value operator[](const Value &idx) const;
    Value &operator[](const char *key);
    Value &operator[](const std::string &key);

    // methods shared with lists, maps and text (called as `x.len()` on an untyped value)
    long long len() const;

private:
    void check() const;
    Kind k;
    double n = 0;
    bool b = false;
    std::string s;
    std::shared_ptr<List> l;
    std::shared_ptr<Map<Value>> m;
};

// ---------------------------------------------------------------------------------------------
// Text: SML's `string`.

class Text : public std::string {
public:
    using std::string::string;
    Text() = default;
    Text(const std::string &s) : std::string(s) {}
    Text(std::string &&s) : std::string(std::move(s)) {}
    Text(const Value &v) : std::string(v.show()) {}

    long long len() const;
    Text upper() const;
    Text lower() const;
    Text trim() const;
    bool contains(const std::string &x) const { return find(x) != npos; }
    bool starts_with(const std::string &x) const { return compare(0, x.size(), x) == 0 && size() >= x.size(); }
    bool ends_with(const std::string &x) const { return size() >= x.size() && compare(size() - x.size(), x.size(), x) == 0; }
    Text replace(const std::string &from, const std::string &to) const;
    List split(const std::string &sep) const;
    double num() const;
    /// `s[i]`: the i-th character (negative counts from the end).
    Text operator[](double i) const;
};

Text operator+(const Text &a, const Text &b);
Text operator+(const Text &a, const char *b);
Text operator+(const char *a, const Text &b);
Text operator+(const Text &a, const std::string &b);
Text operator+(const std::string &a, const Text &b);
Text operator+(const Text &a, const Value &b);
Text operator+(const Value &a, const Text &b);
template <class T, std::enable_if_t<is_num_v<T> || std::is_same_v<T, bool>, int> = 0>
Text operator+(const Text &a, T b) { return a + Value(b); }
template <class T, std::enable_if_t<is_num_v<T> || std::is_same_v<T, bool>, int> = 0>
Text operator+(T a, const Text &b) { return Value(a) + b; }
inline Text &operator+=(Text &a, const Value &b) { a = a + b; return a; }

// ---------------------------------------------------------------------------------------------
// Value operators. Arithmetic on two numbers stays numeric; `+` joins text and lists.

Value add(const Value &a, const Value &b);
double sub(const Value &a, const Value &b);
double mul(const Value &a, const Value &b);
int cmp(const Value &a, const Value &b); // -1/0/1, numbers or text

inline Value operator+(const Value &a, const Value &b) { return add(a, b); }
template <class T, std::enable_if_t<is_num_v<T>, int> = 0> Value operator+(const Value &a, T b) { return add(a, Value(b)); }
template <class T, std::enable_if_t<is_num_v<T>, int> = 0> Value operator+(T a, const Value &b) { return add(Value(a), b); }
inline Value operator+(const Value &a, const char *b) { return add(a, Value(b)); }
inline Value operator+(const char *a, const Value &b) { return add(Value(a), b); }
inline Value operator+(const Value &a, const std::string &b) { return add(a, Value(b)); }
inline Value operator+(const std::string &a, const Value &b) { return add(Value(a), b); }

#define SML_NUM_OP(op, fn)                                                                                         \
    inline double operator op(const Value &a, const Value &b) { return fn(a, b); }                                   \
    template <class T, std::enable_if_t<is_num_v<T>, int> = 0> double operator op(const Value &a, T b) { return fn(a, Value(b)); } \
    template <class T, std::enable_if_t<is_num_v<T>, int> = 0> double operator op(T a, const Value &b) { return fn(Value(a), b); }
SML_NUM_OP(-, sub)
SML_NUM_OP(*, mul)
#undef SML_NUM_OP

#define SML_CMP_OP(op, expr)                                                                                       \
    inline bool operator op(const Value &a, const Value &b) { return expr; }                                         \
    template <class T, std::enable_if_t<is_num_v<T>, int> = 0> bool operator op(const Value &a, T bb) { Value b(bb); return expr; } \
    template <class T, std::enable_if_t<is_num_v<T>, int> = 0> bool operator op(T aa, const Value &b) { Value a(aa); return expr; } \
    inline bool operator op(const Value &a, const char *bb) { Value b(bb); return expr; }                            \
    inline bool operator op(const char *aa, const Value &b) { Value a(aa); return expr; }                            \
    inline bool operator op(const Value &a, const std::string &bb) { Value b(bb); return expr; }                     \
    inline bool operator op(const std::string &aa, const Value &b) { Value a(aa); return expr; }
SML_CMP_OP(==, a.equals(b))
SML_CMP_OP(!=, !a.equals(b))
SML_CMP_OP(<, cmp(a, b) < 0)
SML_CMP_OP(>, cmp(a, b) > 0)
SML_CMP_OP(<=, cmp(a, b) <= 0)
SML_CMP_OP(>=, cmp(a, b) >= 0)
#undef SML_CMP_OP

inline Value operator-(const Value &a) { return -a.num(); }
inline Value &operator+=(Value &a, const Value &b) { a = add(a, b); return a; }
inline Value &operator-=(Value &a, const Value &b) { a = sub(a, b); return a; }
inline Value &operator*=(Value &a, const Value &b) { a = mul(a, b); return a; }

/// `a / b` and `a % b` as in Studio: real division, and an error when dividing by zero.
double quotient(double a, double b);
double rem(double a, double b);
template <class T> double to_num(const T &x) {
    if constexpr (std::is_arithmetic_v<T>) return (double)x;
    else if constexpr (std::is_same_v<T, Value>) return x.num();
    else return Value(x).num();
}
template <class A, class B> double quotient(const A &a, const B &b) { return quotient(to_num(a), to_num(b)); }
/// The function `div(a, b)`: whole-number division, rounded toward zero to match `%`.
double div(double a, double b);
template <class A, class B> double div(const A &a, const B &b) { return div(to_num(a), to_num(b)); }
template <class A, class B> double rem(const A &a, const B &b) { return rem(to_num(a), to_num(b)); }

// ---------------------------------------------------------------------------------------------
// Lists: std::vector with SML's list methods.

double list_index(double i, size_t len, bool insert = false); // negative counts from the end
void list_too_long(size_t len);
/// Rust's f64::total_cmp order (NaN sorts last).
bool total_less(double a, double b);
[[noreturn]] void fail(const std::string &msg);

template <class T>
class Vec : public std::vector<T> {
    using base = std::vector<T>;
public:
    using base::base;
    Vec() = default;
    Vec(const base &v) : base(v) {}
    template <class U, std::enable_if_t<!std::is_same_v<U, T> && std::is_constructible_v<T, const U &>, int> = 0>
    Vec(const Vec<U> &o) { for (auto &x : o) base::push_back(T(x)); }

    T &operator[](double i) { return base::at((size_t)list_index(i, base::size())); }
    const T &operator[](double i) const { return base::at((size_t)list_index(i, base::size())); }

    long long len() const { return (long long)base::size(); }
    bool contains(const T &x) const { return index_of(x) >= 0; }
    long long index_of(const T &x) const {
        for (size_t i = 0; i < base::size(); i++) if (Value((*this)[(double)i]) == Value(x)) return (long long)i;
        return -1;
    }
    const T &first() const { if (base::empty()) fail("the list is empty"); return base::front(); }
    const T &last() const { if (base::empty()) fail("the list is empty"); return base::back(); }
    Vec slice(double a, double b) const {
        double len = (double)base::size();
        auto norm = [&](double x) { x = std::floor(x); if (x < 0) x += len; return (size_t)std::clamp(x, 0.0, len); };
        size_t i = norm(a), j = norm(b);
        Vec out;
        if (i < j) out.assign(base::begin() + i, base::begin() + j);
        return out;
    }
    long long push(const T &x) { list_too_long(base::size()); base::push_back(x); return len(); }
    T pop() { if (base::empty()) fail("pop from an empty list"); T x = base::back(); base::pop_back(); return x; }
    void insert(double i, const T &x) {
        i = std::floor(i);
        if (i < 0 || (size_t)i > base::size()) fail("insert position out of range");
        base::insert(base::begin() + (size_t)i, x);
    }
    T remove(double i) {
        size_t k = (size_t)list_index(i, base::size());
        T x = base::at(k);
        base::erase(base::begin() + k);
        return x;
    }
    void clear() { base::clear(); }
    void reverse() { std::reverse(base::begin(), base::end()); }
    long long extend(const Vec &more) { base::insert(base::end(), more.begin(), more.end()); return len(); }
    void sort();
    double sum() const;
    double mean() const;
    double min() const;
    double max() const;
};

// ---------------------------------------------------------------------------------------------
// Maps: text keys in sorted order (like Studio's BTreeMap).

std::string key_of(const Value &k);
[[noreturn]] void no_key(const std::string &key);

template <class V = Value>
class Map {
public:
    Map() = default;
    template <class W, std::enable_if_t<!std::is_same_v<W, V>, int> = 0>
    Map(const Map<W> &o) { for (auto &[k, v] : o.items) if (!o.missing(v)) items.emplace(k, convert(v)); }

    long long len() const { long long n = 0; for (auto &[k, v] : items) if (!missing(v)) n++; return n; }
    bool has(const Value &k) const { auto it = items.find(key_of(k)); return it != items.end() && !missing(it->second); }
    V get(const Value &k, const V &dflt) const { auto it = items.find(key_of(k)); return it == items.end() || missing(it->second) ? dflt : it->second; }
    V get(const Value &k) const { auto it = items.find(key_of(k)); if (it == items.end() || missing(it->second)) no_key(key_of(k)); return it->second; }
    Vec<Text> keys() const { Vec<Text> out; for (auto &[k, v] : items) if (!missing(v)) out.push_back(k); return out; }
    Vec<V> values() const { Vec<V> out; for (auto &[k, v] : items) if (!missing(v)) out.push_back(v); return out; }
    void set(const Value &k, const V &v) { items[key_of(k)] = v; }
    bool remove(const Value &k) { auto it = items.find(key_of(k)); bool had = it != items.end() && !missing(it->second); if (it != items.end()) items.erase(it); return had; }
    void clear() { items.clear(); }

    /// Reading a key that is not there is an error, as in Studio; assigning adds it.
    V &operator[](const Value &k) {
        auto key = key_of(k);
        auto it = items.find(key);
        if (it == items.end()) it = items.emplace(key, missing_value(key)).first;
        return it->second;
    }
    const V &operator[](const Value &k) const { auto it = items.find(key_of(k)); if (it == items.end() || missing(it->second)) no_key(key_of(k)); return it->second; }

    bool operator==(const Map &o) const { return Value(*this) == Value(o); }

    std::map<std::string, V> items;

private:
    template <class W> friend class Map;
    static bool missing(const V &v) { if constexpr (std::is_same_v<V, Value>) return v.is_missing(); else return false; }
    static V missing_value(const std::string &key) { if constexpr (std::is_same_v<V, Value>) return Value::missing(key); else return V(); }
    template <class W> static V convert(const W &w) { if constexpr (std::is_constructible_v<V, const W &>) return V(w); else return V(Value(w)); }
};

template <class V> Value::Value(const Map<V> &mm) : k(MAP), m(std::make_shared<Map<Value>>(mm)) {}
template <class T, std::enable_if_t<!std::is_same_v<T, Value>, int>> Value::Value(const Vec<T> &ll) : k(LIST), l(std::make_shared<List>()) {
    for (auto &x : ll) l->push_back(Value(x));
}

// ---------------------------------------------------------------------------------------------
// Numbers and text builtins (the names a strategy calls).

// Numbers come in as doubles: indicators, prices, positions and values all convert, and a value
// that is not a number fails with Studio's message.
double abs(double x);
double sqrt(double x);
double ln(double x);
double log(double x);
double log10(double x);
double exp(double x);
double floor(double x);
double ceil(double x);
double sign(double x);
bool is_nan(double x);
double round(double x);
double round(double x, double digits);
double pow(double x, double y);
double clamp(double x, double lo, double hi);
double reduce(const char *name, const List &xs);
template <class... A> List args_list(const A &...a) {
    List out;
    (out.push_back(Value(a)), ...);
    if (out.size() == 1 && out[0.0].is_list()) return out[0.0].list();
    return out;
}
template <class... A> double min(const A &...a) { return reduce("min", args_list(a...)); }
template <class... A> double max(const A &...a) { return reduce("max", args_list(a...)); }
template <class... A> double sum(const A &...a) { return reduce("sum", args_list(a...)); }
template <class... A> double mean(const A &...a) { return reduce("mean", args_list(a...)); }

long long len(const Value &v);
template <class T> long long len(const Vec<T> &v) { return v.len(); }
template <class V> long long len(const Map<V> &m) { return m.len(); }
long long len(const std::string &s);
long long len(const char *s);
std::string show_of(const Value &v);
double num_of(const Value &v);
/// `str(x)`: x as text (prices and indicators as their numbers).
template <class T> Text str(const T &v) { if constexpr (std::is_same_v<T, Value>) return Text(show_of(v)); else return Text(show_of(Value(v))); }
/// `num(x)`: text parsed as a number, anything else as its number.
template <class T> double num(const T &v) { if constexpr (std::is_same_v<T, Value>) return num_of(v); else return num_of(Value(v)); }

/// printf-style formatting with Studio's rules: %s shows a value, %d truncates, %.Nf rounds.
std::string format_values(const std::string &fmt, const List &args);
template <class... A> Text format(const Value &fmt, const A &...a) {
    if (!fmt.is_str()) fail("`format` takes a format string first, e.g. format(\"%.2f\", x)");
    List args;
    (args.push_back(Value(a)), ...);
    return Text(format_values(fmt.str(), args));
}
void print_line(const List &args);
template <class... A> void printf(const A &...a) {
    List args;
    (args.push_back(Value(a)), ...);
    print_line(args);
}

template <class T> void Vec<T>::sort() {
    if constexpr (std::is_same_v<T, Value>) {
        bool all_text = std::all_of(this->begin(), this->end(), [](const Value &v) { return v.is_str(); });
        if (all_text) std::stable_sort(this->begin(), this->end(), [](const Value &a, const Value &b) { return a.str() < b.str(); });
        else {
            for (auto &v : *this) v.num();
            std::stable_sort(this->begin(), this->end(), [](const Value &a, const Value &b) { return total_less(a.num(), b.num()); });
        }
    } else if constexpr (std::is_arithmetic_v<T>) {
        std::stable_sort(this->begin(), this->end(), [](T a, T b) { return total_less((double)a, (double)b); });
    } else {
        std::stable_sort(this->begin(), this->end(), [](const T &a, const T &b) { return Value(a).show() < Value(b).show(); });
    }
}
template <class T> double Vec<T>::sum() const { return reduce("sum", List(*this)); }
template <class T> double Vec<T>::mean() const { return reduce("mean", List(*this)); }
template <class T> double Vec<T>::min() const { return reduce("min", List(*this)); }
template <class T> double Vec<T>::max() const { return reduce("max", List(*this)); }

// ---------------------------------------------------------------------------------------------
// Indicators. Each symbol's bars are recorded as prices arrive (one bar per timestamp), and
// `Tickers[sym].sma(20)` reads them back. The values match Studio's to the last digit.

enum IndKind { SMA, EMA, RSI, STDDEV, HIGHEST, LOWEST, ATR, CHANGE, PCT_CHANGE };

class Ind {
public:
    IndKind kind;
    std::string sym;
    long long n;
    long long off;
    /// The value now (or `off` bars back); throws NoHistory when there are too few bars.
    double value() const;
    operator double() const { return value(); }
    Ind operator[](double k) const { Ind i = *this; i.off += (long long)std::llround(k); return i; }
    template <class R, class P> Ind operator[](std::chrono::duration<R, P> d) const;
};

/// The bar the strategy is on, counted from 0 (the symbol's own bar count, minus one).
long long bar_index();
double bar_seconds(const std::string &sym);

/// What `session` reads: where the newest bar lies in the market's trading day. The host gives
/// the trading calendar as a table of days (`ezt_next_calendar`, `ezt_set_calendar`).
struct Session {
    Text date;
    long long minute = 0, minutes_left = 0;
    bool is_open = false, is_last_bar = false;
};
Session session();
const std::string &symbol_of(const Signal<Ticker> &sig);
Ind indicator(const std::string &sym, const char *name, const List &args);
template <class... A> Ind indicator(const Signal<Ticker> &sig, const char *name, const A &...a) {
    List args;
    (args.push_back(Value(a)), ...);
    return indicator(symbol_of(sig), name, args);
}
template <class R, class P> Ind Ind::operator[](std::chrono::duration<R, P> d) const {
    double secs = std::chrono::duration<double>(d).count();
    Ind i = *this;
    i.off += (long long)std::llround(secs / bar_seconds(sym));
    return i;
}

/// The close one bar back, as an indicator with the same shape (for crosses_above/below).
struct Then {
    double now, then;
};
Then then_of(const Ind &i);
Then then_of(const Signal<Ticker> &t);
Then then_of(const Value &v);
bool crosses_above(Then a, Then b);
bool crosses_below(Then a, Then b);
template <class A, class B> bool crosses_above(const A &a, const B &b) { return crosses_above(then_of(a), then_of(b)); }
template <class A, class B> bool crosses_below(const A &a, const B &b) { return crosses_below(then_of(a), then_of(b)); }

/// Record a price for `sym` (called with every price the host sets).
void record_bar(const std::string &sym, int64_t timestamp, double open, double high, double low, double close, double volume);
/// Forget every recorded bar (tests and restarts).
void reset_bars();

// ---------------------------------------------------------------------------------------------
// AI calls. A strategy's `param brain: AI` names a connection; the host decides what that
// connection is (provider, model, key, limits) and answers through the inference hook. When the
// host has none, the kill switch is on or a call fails, the call returns its fallback.

class AI {
public:
    std::string conn;
    AI() = default;
    AI(const char *c) : conn(c) {}
    AI(const std::string &c) : conn(c) {}

    Text ask(const Value &prompt, const Value &fallback) const;
    Text choose(const Value &prompt, const List &options, const Value &fallback) const;
    double score(const Value &prompt, const Value &lo, const Value &hi, const Value &fallback) const;
    bool yes(const Value &prompt, const Value &fallback) const;
    Map<Value> json(const Value &prompt, const List &fields) const;
    Map<Value> json(const Value &prompt, const List &fields, const Value &fallback) const;
    /// Whether the last AI call (on this thread) was answered, and why not.
    bool ok() const;
    Text error() const;
};

/// Studio's text for a prompt argument.
std::string text_arg(const Value &v);

/// Report an error raised by a strategy (prefixed with where it happened) to the host.
void report(const std::string &where, const std::string &what);

/// Guards against runaway recursion: 32 nested calls, like Studio.
struct CallDepth {
    CallDepth();
    ~CallDepth();
};

} // namespace sml

using sml::AI;
using sml::List;
using sml::Map;
using sml::Vec;

namespace __contents {
// Text-like parameters travel as text inside the 128 bytes of an `any`, never as raw memory.
inline any text_any(const std::string &text) {
    any a;
    std::memset(a.data, 0, sizeof(a.data));
    size_t n = std::min(text.size(), sizeof(a.data));
    std::memcpy(a.data, text.data(), n);
    a.size = (int)n;
    return a;
}
inline std::string any_text(const any &a) { return std::string((const char *)a.data, (size_t)std::clamp(a.size, 0, (int)sizeof(a.data))); }
template <> inline any mk_any<std::string>(std::string s) { return text_any(s); }
template <> inline std::string from_any<std::string>(any a) { return any_text(a); }
template <> inline any mk_any<sml::Text>(sml::Text s) { return text_any(s); }
template <> inline sml::Text from_any<sml::Text>(any a) { return any_text(a); }
template <> inline any mk_any<sml::AI>(sml::AI ai) { return text_any(ai.conn); }
template <> inline sml::AI from_any<sml::AI>(any a) { return sml::AI(any_text(a)); }
template <> inline any mk_any<sml::Vec<std::string>>(sml::Vec<std::string> l) { return mk_any<std::vector<std::string>>(l); }
template <> inline sml::Vec<std::string> from_any<sml::Vec<std::string>>(any a) { return sml::Vec<std::string>(from_any<std::vector<std::string>>(a)); }
} // namespace __contents

/// Host hooks (C ABI, exported by the runtime library).
extern "C" {
/// Where strategy output goes: level 0 log line (printf), 1 warning, 2 error.
void ezt_set_log(void (*log)(void *ctx, int level, const char *line), void *ctx);
/// How AI calls are answered. `ask` returns 0 with the answer written to `sink`, 1 with the
/// reason the call failed (the fallback is used), or 2 with a reason that must stop the run.
void ezt_set_inference(int (*ask)(void *ctx, const char *conn, const char *system, const char *prompt, void *sink,
                                  void (*write)(void *sink, const char *s, size_t n)),
                       void *ctx);
/// The kill switch: while on, no AI call is made and every call returns its fallback.
void ezt_ai_set_stopped(int stopped);
/// The bar size in seconds, when the host knows it (otherwise it is read from the timestamps).
void ezt_set_bar_seconds(double seconds);
/// Settings for the next run that `launch` starts on this thread, so each bot has its own: how
/// its AI calls are answered (`ask` null: the library-wide hook), its AI kill switch, and its bar
/// size in seconds (0: the library-wide one). Taken before any of its processes starts.
void ezt_next_machine(int (*ask)(void *ctx, const char *conn, const char *system, const char *prompt, void *sink,
                                 void (*write)(void *sink, const char *s, size_t n)),
                      void *ctx, int ai_stopped, double bar_seconds);
/// The trading calendar behind `session`, for the next run that `launch` starts on this thread and
/// for every run without its own. One line per day, in order: `date midnight open close`, times in
/// Unix seconds, `0 0` for a day without a session.
void ezt_next_calendar(const char *days);
void ezt_set_calendar(const char *days);
}
