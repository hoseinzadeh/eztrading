#include <eztrading.h>


const char *format(const char *fmt, ...) {
    static thread_local char buf[1024];
    va_list args;
    va_start(args, fmt);
    vsnprintf(buf, 1024, fmt, args);
    va_end(args);
    return buf;
}

/// Called by the job server (through scheduler.so) when a new price arrives. Setting the value and
/// waking the listeners are separate calls because each scheduler wakes only its own jobs.
extern "C" void ezt_set_ticker(const char *symbol, int64_t timestamp, float open, float high,
                              float low, float close, int volume) {
    static std::mutex m;
    std::lock_guard<std::mutex> lock(m);
    Signal<Ticker> &sig = Tickers[symbol];
    Ticker &t = sig.mut();
    t.timestamp = timestamp; t.open = open; t.high = high; t.low = low; t.close = close; t.volume = volume;
    // indicators read the bars recorded here (one bar per timestamp)
    sml::record_bar(symbol, timestamp, sml::from_float(open), sml::from_float(high), sml::from_float(low),
                    sml::from_float(close), volume);
}

extern "C" void ezt_emit_ticker(const char *symbol, Scheduler *scheduler) {
    static std::mutex m;
    std::lock_guard<std::mutex> lock(m);
    auto it = Tickers.find(symbol);
    if (it != Tickers.end()) it->second.emit_to(scheduler);
}

/// For the job server: whether a run has stopped on an error, and why. Returns the number of
/// bytes of the message (0 while the run is fine) and copies at most `size` - 1 of them to `buf`.
extern "C" size_t ezt_run_failure(sml::machine *m, char *buf, size_t size) {
    if (!m || !m->failed()) return 0;
    std::string why = m->failure();
    if (buf && size) {
        size_t n = std::min(size - 1, why.size());
        memcpy(buf, why.data(), n);
        buf[n] = 0;
    }
    return why.size();
}
