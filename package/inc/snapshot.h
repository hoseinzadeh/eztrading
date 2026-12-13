#pragma once
// A bot's state as text, so that a new build of the same strategy can carry on where the old one
// was: each process's state and variables, the machine's variables, the cash and positions.
// Everything is saved by name, so a new version may add, remove or reorder them.
#include <cstdio>
#include <cstdlib>
#include <map>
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

/// `v` as text that starts with its kind; false if values of this type are not saved
/// (maps, indicators, signals, objects).
template <class T> bool encode(std::string &out, const T &v) {
    if constexpr (std::is_same_v<T, bool>) {
        out = v ? "b1" : "b0";
    } else if constexpr (std::is_arithmetic_v<T>) {
        out = "n" + num_text((double)v);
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
    } else if constexpr (std::is_arithmetic_v<T>) {
        if (kind != 'n') return false;
        v = static_cast<T>(std::strtod(rest.c_str(), nullptr));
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
        else {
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
        std::string text;
        if (encode(text, v)) entry.vars[name] = std::move(text);
    }
};

/// Gives an entry back to the running code. A name it doesn't have keeps its initial value.
struct Reader {
    const Entry *entry;
    explicit operator bool() const { return entry != nullptr; }
    std::string state() const { return entry ? entry->state : std::string(); }
    template <class T> void var(const char *name, T &v) const {
        if (!entry) return;
        auto found = entry->vars.find(name);
        if (found != entry->vars.end()) decode(found->second, v);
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
