#pragma once

#include <cstring>
#include <cassert>
#include <mutex>
#include <utils.h>
#include <sig.h>
#include <ticker.h>
#include <scheduler.h>
#include <account.h>
#include <contents.h>
#include <sml.h>
#include <sstream>
#include <type_traits>
#include <utility>

extern const char *format(const char *fmt, ...);

namespace sml {
    /// How the host answers AI calls (see `ezt_set_inference`).
    using AskFn = int (*)(void *ctx, const char *conn, const char *system, const char *prompt, void *sink,
                          void (*write)(void *sink, const char *s, size_t n));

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
    public:
        /// Takes the settings the host prepared for the next run on this thread (`ezt_next_machine`).
        machine();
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
        /// The host's number for this run (0: none); its log lines start with `[bot N] `.
        unsigned run_id() const { return run_id_.load(); }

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
}
