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

extern const char *format(const char *fmt, ...);

namespace sml {
    class machine {
        std::mutex failure_m;
        std::string failure_;
        std::atomic_bool failed_{false};
    public:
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
    };
}
