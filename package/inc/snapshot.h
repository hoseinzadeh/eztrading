#pragma once
// A bot's state as text, so that a new build of the same strategy can carry on where the old one
// was: each process's state and variables, the machine's variables, the cash and positions.
// Everything is saved by name, so a new version may add, remove or reorder them.
#include <cstdio>
#include <cstdlib>
#include <functional>
#include <map>
#include <memory>
#include <string>
#include <type_traits>
#include <sml.h>

namespace sml::snapshot {

/// Keeps a value on one line, and a list's items apart.
inline std::string escape(const std::string &s) {
    std::string out;
    for (char c : s) {
        if (c == '\\') out += "\\\\";
        else if (c == '\n') out += "\\n";
        else if (c == '\t') out += "\\t";
        else if (c == ',') out += "\\c";
        else out += c;
    }
    return out;
}

inline std::string unescape(const std::string &s) {
    std::string out;
    for (size_t i = 0; i < s.size(); i++) {
        if (s[i] != '\\' || i + 1 == s.size()) { out += s[i]; continue; }
        char c = s[++i];
        out += c == 'n' ? '\n' : c == 't' ? '\t' : c == 'c' ? ',' : c;
    }
    return out;
}

inline std::string num_text(double v) {
    char buf[32];
    std::snprintf(buf, sizeof(buf), "%.17g", v);
    return buf;
}

template <class T> struct is_vec : std::false_type {};
template <class U> struct is_vec<Vec<U>> : std::true_type {};

template <class T> struct is_map : std::false_type {};
template <class V> struct is_map<Map<V>> : std::true_type { using mapped = V; };

/// Types whose values are kept over a restart.
template <class T> constexpr bool saveable() {
    if constexpr (std::is_arithmetic_v<T> || std::is_enum_v<T> || std::is_base_of_v<std::string, T> || std::is_same_v<T, Position> || std::is_same_v<T, Value> || std::is_same_v<T, Ticker>)
        return true;
    else if constexpr (is_vec<T>::value)
        return saveable<typename T::value_type>();
    else if constexpr (is_map<T>::value)
        return saveable<typename is_map<T>::mapped>();
    else
        return false;
}

/// Types that need no saving: they are worked out again from the price history or the launch
/// (signals, indicators, AI connections, accounts).
template <class T> struct is_derived : std::false_type {};
template <class T> struct is_derived<Signal<T>> : std::true_type {};
template <> struct is_derived<Ind> : std::true_type {};
template <> struct is_derived<Then> : std::true_type {};
template <> struct is_derived<AI> : std::true_type {};
template <> struct is_derived<Account> : std::true_type {};
template <> struct is_derived<TickerAt> : std::true_type {};

/// `v` as text that starts with its kind; false if it can't be saved.
template <class T> bool encode(std::string &out, const T &v) {
    if constexpr (std::is_same_v<T, bool>) {
        out = v ? "b1" : "b0";
    } else if constexpr (std::is_arithmetic_v<T> || std::is_enum_v<T>) {
        out = "n" + num_text((double)v);
    } else if constexpr (std::is_same_v<T, Ticker>) {
        out = "t" + std::to_string(v.timestamp);
        for (double x : {(double)v.open, (double)v.high, (double)v.low, (double)v.close, (double)v.volume}) out += "," + num_text(x);
    } else if constexpr (is_map<T>::value) {
        out = "m";
        bool first = true;
        for (auto &[k, item] : v.items) {
            std::string text;
            if (!encode(text, item)) continue;
            out += (first ? "" : ",") + escape(k) + "," + escape(text);
            first = false;
        }
    } else if constexpr (std::is_base_of_v<std::string, T>) {
        out = "s" + std::string(v);
    } else if constexpr (std::is_same_v<T, Position>) {
        out = "p" + num_text(v.shares);
    } else if constexpr (is_vec<T>::value) {
        out = "l";
        for (size_t i = 0; i < v.size(); i++) {
            std::string item;
            if (!encode(item, static_cast<typename T::value_type>(v[(double)i]))) return false;
            out += (i ? "," : "") + escape(item);
        }
    } else if constexpr (std::is_same_v<T, Value>) {
        if (v.is_missing()) return false;
        switch (v.kind_of()) {
        case Value::NUM: out = "n" + num_text(v.num()); break;
        case Value::BOOL: out = v.truthy() ? "b1" : "b0"; break;
        case Value::STR: out = "s" + v.str(); break;
        case Value::LIST: return encode(out, v.list());
        case Value::MAP: return encode(out, v.map());
        default: return false;
        }
    } else {
        return false;
    }
    return true;
}

/// Reads `text` into `v`; false (and `v` unchanged) if it holds another kind of value.
template <class T> bool decode(const std::string &text, T &v) {
    if (text.empty()) return false;
    const char kind = text[0];
    const std::string rest = text.substr(1);
    if constexpr (std::is_same_v<T, bool>) {
        if (kind != 'b') return false;
        v = rest == "1";
    } else if constexpr (std::is_arithmetic_v<T> || std::is_enum_v<T>) {
        if (kind != 'n') return false;
        v = static_cast<T>(std::strtod(rest.c_str(), nullptr));
    } else if constexpr (std::is_same_v<T, Ticker>) {
        if (kind != 't') return false;
        double f[6] = {0};
        size_t from = 0;
        for (int i = 0; i < 6; i++) {
            const size_t comma = rest.find(',', from);
            f[i] = std::strtod(rest.substr(from, comma - from).c_str(), nullptr);
            if (comma == std::string::npos) break;
            from = comma + 1;
        }
        v.timestamp = (int64_t)f[0];
        v.open = (float)f[1], v.high = (float)f[2], v.low = (float)f[3], v.close = (float)f[4];
        v.volume = (int)f[5];
    } else if constexpr (is_map<T>::value) {
        if (kind != 'm') return false;
        T out;
        size_t from = 0;
        auto next = [&](std::string &part) {
            if (from >= rest.size()) return false;
            const size_t comma = rest.find(',', from);
            part = unescape(rest.substr(from, comma - from));
            from = comma == std::string::npos ? rest.size() : comma + 1;
            return true;
        };
        std::string key, text;
        while (next(key) && next(text)) {
            typename is_map<T>::mapped item{};
            if (!decode(text, item)) return false;
            out.items.emplace(key, item);
        }
        v = out;
    } else if constexpr (std::is_base_of_v<std::string, T>) {
        if (kind != 's') return false;
        v = T(rest.c_str());
    } else if constexpr (std::is_same_v<T, Position>) {
        if (kind != 'p') return false;
        v.shares = (float)std::strtod(rest.c_str(), nullptr);
    } else if constexpr (is_vec<T>::value) {
        if (kind != 'l') return false;
        T out;
        size_t from = 0;
        while (!rest.empty()) {
            size_t comma = rest.find(',', from);
            typename T::value_type item{};
            if (!decode(unescape(rest.substr(from, comma - from)), item)) return false;
            out.push_back(item);
            if (comma == std::string::npos) break;
            from = comma + 1;
        }
        v = out;
    } else if constexpr (std::is_same_v<T, Value>) {
        if (kind == 'n') v = Value(std::strtod(rest.c_str(), nullptr));
        else if (kind == 'b') v = Value(rest == "1");
        else if (kind == 's') v = Value(rest);
        else if (kind == 'm') {
            Map<Value> items;
            if (!decode(text, items)) return false;
            v = Value(items);
        } else {
            List items;
            if (!decode(text, items)) return false;
            v = Value(items);
        }
    } else {
        return false;
    }
    return true;
}

/// One process, or the machine itself.
struct Entry {
    std::string state;
    std::map<std::string, std::string> vars;
};

/// Fills an entry from the running code.
struct Writer {
    Entry entry;
    void state(const char *name) { entry.state = name; }
    template <class T> void var(const char *name, const T &v) {
        if constexpr (saveable<T>()) {
            std::string text;
            if (encode(text, v)) entry.vars[name] = std::move(text);
        } else {
            static_assert(is_derived<T>::value, "a variable of this type can't be saved for a restart: declare it `transient`");
        }
    }
};

/// Gives an entry back to the running code. A name it doesn't have keeps its initial value.
struct Reader {
    const Entry *entry;
    explicit operator bool() const { return entry != nullptr; }
    std::string state() const { return entry ? entry->state : std::string(); }
    template <class T> void var(const char *name, T &v) const {
        if constexpr (saveable<T>()) {
            if (!entry) return;
            auto found = entry->vars.find(name);
            if (found != entry->vars.end()) decode(found->second, v);
        }
    }
};

/// A process's `static` variables: one set for each process, kept from wake to wake. (A C++
/// `static` would be one for the whole program, shared by every symbol and bot.)
class Locals {
    /// A string literal is kept as SML's `string`.
    template <class T> using kept_t = std::conditional_t<std::is_same_v<std::decay_t<T>, const char *>, Text, std::decay_t<T>>;
    struct Slot {
        std::shared_ptr<void> value;
        std::function<void(Writer &)> save;
        std::function<void(const Reader &)> load;
    };
    std::map<std::string, Slot> slots_;
    Entry saved_;

  public:
    /// The variable called `name`, made with `init` the first time.
    template <class F> auto &temp(const char *name, F &&init) {
        using T = kept_t<std::invoke_result_t<F>>;
        Slot &slot = slots_[name];
        if (!slot.value) slot.value = std::make_shared<T>(init());
        return *static_cast<T *>(slot.value.get());
    }
    /// The same, for a variable a restarted bot gets back.
    template <class F> auto &keep(const char *name, F &&init) {
        auto &value = temp(name, init);
        Slot &slot = slots_[name];
        if (!slot.save) {
            const std::string key = std::string("static ") + name;
            slot.save = [key, &value](Writer &out) { out.var(key.c_str(), value); };
            slot.load = [key, &value](const Reader &in) { in.var(key.c_str(), value); };
            slot.load(Reader{&saved_});
        }
        return value;
    }
    /// What was saved: given to the variables declared so far, and to the others as they are.
    void load(const Reader &in) {
        if (!in.entry) return;
        saved_ = *in.entry;
        for (auto &[name, slot] : slots_)
            if (slot.load) slot.load(Reader{&saved_});
    }
    /// Adds the variables to a snapshot, with those saved before and not declared again yet.
    void save(Writer &out) const {
        for (auto &[key, text] : saved_.vars)
            if (key.rfind("static ", 0) == 0 && !slots_.count(key.substr(7))) out.entry.vars[key] = text;
        for (auto &[name, slot] : slots_)
            if (slot.save) slot.save(out);
    }
};

/// The name a process instance is saved under: its function and arguments.
template <class... A> std::string key(const char *process, const A &...args) {
    std::string out = process;
    auto add = [&out](const auto &a) {
        std::string text;
        out += "|" + (encode(text, a) ? escape(text) : std::string("?"));
    };
    (add(args), ...);
    return out;
}

} // namespace sml::snapshot
