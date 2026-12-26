#pragma once

#include <cstring>
#include <cassert>
#include <chrono>
#include <condition_variable>
#include <mutex>
#include <set>
#include <vector>
#include <utils.h>
#include <sig.h>
#include <ticker.h>
#include <scheduler.h>
#include <account.h>
#include <contents.h>
#include <sml.h>
#include <snapshot.h>
#include <sstream>
#include <type_traits>
#include <utility>

extern const char *format(const char *fmt, ...);

namespace sml {
    /// How the host answers AI calls (see `ezt_set_inference`).
    using AskFn = int (*)(void *ctx, const char *conn, const char *system, const char *prompt, void *sink,
                          void (*write)(void *sink, const char *s, size_t n));

    /// Throws if the wake under way has run longer than the scheduler allows. The compiler
    /// calls it in every loop, so a loop that never ends stops its run instead of holding a thread.
    void checkpoint();

    /// What the runtime keeps per thread for the wake under way, carried over to the
    /// process's next wake, which may run on another thread.
    class Wake {
        bool ai_failed_ = false;
        std::string ai_error_;
    public:
        void begin(Worker *process);
        void end();
    };

    /// A market's trading days, as the host wrote them (`ezt_next_calendar`).
    struct Calendar {
        struct Day {
            std::string date;
            int64_t midnight = 0, open = 0, close = 0;
            bool trades() const { return close > open; }
        };
        std::vector<Day> days;

        static std::shared_ptr<const Calendar> read(const char *text);
        /// The session values for a bar of `secs` seconds that starts at `start`, read at its end,
        /// or at `now` while it is still forming.
        Session at(int64_t start, double secs, int64_t now) const;
    };

    class machine {
        std::mutex failure_m;
        std::string failure_;
        std::atomic_bool failed_{false};
        // This run's own settings from the host (one bot each). Unset ones fall back to the
        // library-wide hooks (`ezt_set_inference`, `ezt_set_bar_seconds`).
        std::mutex ask_m;
        AskFn ask_ = nullptr;
        void *ask_ctx_ = nullptr;
        std::atomic_bool ai_stopped_{false};
        std::atomic<double> bar_secs_{0.0};
        std::atomic<unsigned> run_id_{0};
        std::shared_ptr<const Calendar> calendar_;
        Book book_;
        // What the bot's state was after each process's latest wake (see snapshot.h).
        mutable std::mutex snap_m_;
        std::map<std::string, snapshot::Entry> snap_, restore_;
        /// One commit at a time, so that what the host is handed is never older than what
        /// it has been handed before.
        std::mutex commit_m_;
        /// Wakes that have ordered something and not yet committed it, and whether the bot is
        /// being stopped, after which it orders nothing more.
        std::mutex order_m_;
        std::condition_variable order_cv_;
        int ordering_ = 0;
        bool halted_ = false;
        std::map<std::string, double> held_;
        double cash_ = 0;
        bool members_restored_ = false;
        std::atomic<unsigned long long> snap_version_{0};
    public:
        /// The processes of this bot take turns: they share its variables.
        Strand strand;
        /// Takes the settings the host prepared for the next run on this thread (`ezt_next_machine`).
        machine();
        void load_snapshot(const std::string &text);
        machine(const machine &) = delete;
        machine &operator=(const machine &) = delete;
        virtual ~machine() = default;
        virtual void die() {}
        /// Stop every process of this run (they finish the state they are in, then exit).
        virtual void stop_all() {}
        /// An error in any process stops the whole run, as in Studio. The first error is kept.
        void fail(const std::string &why) {
            {
                std::lock_guard<std::mutex> lock(failure_m);
                if (!failed_) failure_ = why;
                failed_ = true;
            }
            stop_all();
        }
        bool failed() const { return failed_.load(); }
        std::string failure() {
            std::lock_guard<std::mutex> lock(failure_m);
            return failure_;
        }
        void set_inference(AskFn ask, void *ctx) {
            std::lock_guard<std::mutex> lock(ask_m);
            ask_ = ask;
            ask_ctx_ = ctx;
        }
        /// This run's AI hook, or a null function if the host gave it none.
        std::pair<AskFn, void *> inference() {
            std::lock_guard<std::mutex> lock(ask_m);
            return {ask_, ask_ctx_};
        }
        /// This run's AI kill switch: while on, its AI calls return their fallbacks.
        void set_ai_stopped(bool stopped) { ai_stopped_.store(stopped); }
        bool ai_stopped() const { return ai_stopped_.load(); }
        /// This run's bar size in seconds (0: not set).
        void set_bar_seconds(double seconds) { bar_secs_.store(seconds > 0 ? seconds : 0.0); }
        double bar_seconds() const { return bar_secs_.load(); }
        /// This run's trading calendar (null: the library-wide one).
        const std::shared_ptr<const Calendar> &calendar() const { return calendar_; }
        /// The host's number for this run (0: none); its log lines start with `[bot N] `.
        unsigned run_id() const { return run_id_.load(); }
        /// This run's holdings and cash (what `account.buy`/`sell` change).
        Book &book() { return book_; }

        /// The machine's own variables, saved with the processes (generated per strategy).
        virtual void __save_members(snapshot::Writer &) {}
        virtual void __load_members(const snapshot::Reader &) {}
        /// What the process `key` had saved, to be loaded before its first wake. The first
        /// process to ask also restores the machine's variables.
        snapshot::Reader restored(const std::string &key);
        /// Called after a wake: keeps the process's state together with the machine's
        /// variables, cash and positions as they are now.
        void commit(const std::string &key, const snapshot::Writer &process);
        /// The state as text, and how many wakes it includes (unchanged: nothing new to save).
        std::string snapshot_text() const;
        unsigned long long snapshot_version() const { return snap_version_.load(); }
        /// Called before an order: false if the bot is being stopped, or the wake has run too
        /// long. A stop waits for a wake that has ordered to commit.
        bool begin_order();
        /// A brokered order that filled outside the wake that placed it: puts it on the account
        /// and has the host keep the state.
        void apply_fill(const std::string &sym, double shares, double price);
        /// A trade made before a restart that the saved state doesn't have.
        struct Replay {
            unsigned long long id;
            std::string sym;
            double shares, price;
        };
        /// The bot's next order like it is taken to be that trade.
        void add_replay(const Replay &r);
        bool take_replay(const std::string &sym, bool buy, double &filled, double &price);
    private:
        void settle_replays(const std::string &key);
        std::mutex replay_m_;
        std::vector<Replay> replays_;
        std::set<std::string> unwoken_, woken_;
    public:
        /// Refuses further orders and waits for those under way to be committed. False if one
        /// is still not committed after `wait`.
        bool halt(std::chrono::milliseconds wait);
        /// Not locked while a commit is under way.
        std::unique_lock<std::mutex> between_commits() { return std::unique_lock<std::mutex>(commit_m_, std::try_to_lock); }

        /// The run whose process is running on this thread (null outside a process).
        static machine *current();
        static void bind(machine *m);
    };

    /// Called at the start of every process: AI calls and durations on this thread then follow
    /// this run's settings. Does nothing for a class that is not a machine.
    template <class T> inline void bind_machine(T *self) {
        if constexpr (std::is_base_of_v<machine, T>) machine::bind(static_cast<machine *>(self));
    }
}

extern "C" {
/// A running bot's AI kill switch (the job server's stop command).
void ezt_machine_ai_set_stopped(sml::machine *m, int stopped);
/// A running bot's bar size in seconds (0: read it from the prices).
void ezt_machine_set_bar_seconds(sml::machine *m, double seconds);
/// What a bot holds right now: calls `held(ctx, symbol, shares, latest price)` for every open
/// position (the price is NaN before the first bar) and returns the cash. -1 if the bot has no
/// tracked account.
double ezt_machine_book(sml::machine *m, void (*held)(void *ctx, const char *sym, double shares, double price), void *ctx);
/// Called during a commit that must not be lost (a trade, or a process changing state), with the
/// bot's state; returns once the host has kept it.
void ezt_set_saved_hook(void (*fn)(void *ctx, unsigned run, const char *state), void *ctx);
/// Before a bot is stopped: see `sml::machine::halt`.
int ezt_machine_halt(sml::machine *m, unsigned wait_ms);
/// The saved state of the next machine built on this thread (from `ezt_machine_snapshot`).
void ezt_next_snapshot(const char *text);
/// A bot's state as text, given to `write`; returns how many wakes it includes.
unsigned long long ezt_machine_snapshot(sml::machine *m, void (*write)(void *ctx, const char *s, size_t n), void *ctx);
/// The price history indicators read, to carry over to a new build.
void ezt_history_save(void (*write)(void *ctx, const char *s, size_t n), void *ctx);
void ezt_history_load(const char *text);
/// The starting capital of the next machine built on this thread (see `ezt_next_run_id`).
void ezt_next_capital(double capital);
/// Who places brokered bots' orders: (ctx, bot number, symbol, buy, shares asked for, shares its
/// cash or holding covers, shares traded, price). Returns as `sml::place_order` does. It is
/// called on the bot's thread and may block.
void ezt_set_order_hook(int (*fn)(void *ctx, unsigned run, const char *sym, int buy, double wanted, double allowed, double *filled, double *price), void *ctx);
/// Whether the next machine built on this thread places real orders.
void ezt_next_brokered(int brokered);
/// A trade (shares bought, negative: sold) the next machine built on this thread made after its
/// saved state was written; `id` is handed to the replayed hook once it is on the account.
void ezt_next_replay(unsigned long long id, const char *sym, double shares, double price);
/// The same for a running bot: an order from before its restart that filled since.
void ezt_machine_replay(sml::machine *m, unsigned long long id, const char *sym, double shares, double price);
/// Told on the bot's thread, before the state with it is saved.
void ezt_set_replayed_hook(void (*fn)(void *ctx, unsigned run, unsigned long long id), void *ctx);
/// A trade of a running bot that filled outside the wake that ordered it.
void ezt_machine_fill(sml::machine *m, const char *sym, double shares, double price);
/// Called for every fill of a tracked bot: (ctx, bot number, symbol, shares (negative: sold), price, bar time).
void ezt_set_fill_hook(void (*fn)(void *ctx, unsigned run, const char *sym, double shares, double price, long long ts), void *ctx);
}
