// Measures how late the scheduler wakes jobs, and checks it against limits.
//
//   timed:  a job that asks to run every `period` ms (like `every 10 ms` in SML) is woken at
//           its due time, not on a polling interval.
//   event:  a job woken by a signal (like `listen` on a ticker) starts as soon as it is submitted.
//   deadline: a job that runs past the deadline is stopped.
//
// Build and run with scripts/test-scheduler.sh. Limits can be loosened on slow machines with
// EZT_MAX_TIMED_LATE_MS and EZT_MAX_EVENT_LATE_MS.
#include <scheduler.h>
#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <vector>
#include <atomic>

using namespace std::chrono;

static double env_ms(const char *name, double fallback) {
    const char *v = getenv(name);
    return v ? atof(v) : fallback;
}

struct Stats {
    std::vector<double> us;
    double pct(double p) const {
        if (us.empty()) return 0;
        std::vector<double> v = us;
        std::sort(v.begin(), v.end());
        size_t i = std::min(v.size() - 1, (size_t)(p / 100.0 * (v.size() - 1) + 0.5));
        return v[i];
    }
    double max() const { return us.empty() ? 0 : *std::max_element(us.begin(), us.end()); }
};

/// A job that runs on its own thread, like the jobs the SML compiler generates.
class TestJob : public Worker {
public:
    std::atomic<int> runs{0};
    std::atomic<bool> done{false};

    void start(Scheduler *s, void (*body)(TestJob *)) {
        setup(s);
        running.store(true);
        thread = new std::thread(body, this);
    }
    system_clock::time_point cycle() const { return __cycle; }
};

static Stats timed(Scheduler &sch, milliseconds period, int count) {
    static Stats stats;
    static milliseconds p;
    static int n;
    stats = Stats{};
    p = period;
    n = count;
    TestJob job;
    job.start(&sch, [](TestJob *j) {
        auto due = system_clock::now();
        j->set_next_cycle(due);
        j->reschedule();
        while (j->is_running()) {
            j->acquire();
            auto late = duration<double, std::micro>(j->cycle() - due).count();
            if (j->runs++ > 0) stats.us.push_back(late); // the first wake is the launch
            if (j->runs > n) {
                j->done.store(true);
                j->stop();
                j->notify();
                break;
            }
            due += p;
            j->set_next_cycle(due);
            j->notify();
        }
    });
    while (!job.done.load()) std::this_thread::sleep_for(milliseconds(5));
    job.join();
    return stats;
}

static Stats events(Scheduler &sch, int count) {
    static Stats stats;
    static std::atomic<int64_t> sent_ns{0};
    stats = Stats{};
    TestJob job;
    job.start(&sch, [](TestJob *j) {
        while (j->is_running()) {
            j->acquire();
            auto now = duration_cast<nanoseconds>(system_clock::now().time_since_epoch()).count();
            auto sent = sent_ns.exchange(0);
            if (sent) stats.us.push_back((now - sent) / 1000.0);
            j->runs++;
            j->notify();
        }
    });
    for (int i = 0; i < count; i++) {
        std::this_thread::sleep_for(milliseconds(2));
        sent_ns.store(duration_cast<nanoseconds>(system_clock::now().time_since_epoch()).count());
        sch.submit(&job);
        while (sent_ns.load() != 0) std::this_thread::sleep_for(microseconds(50));
    }
    job.stop();
    sch.submit(&job);
    job.release();
    job.join();
    return stats;
}

int main() {
    int failures = 0;
    double max_timed_ms = env_ms("EZT_MAX_TIMED_LATE_MS", 20);
    double max_event_ms = env_ms("EZT_MAX_EVENT_LATE_MS", 20);
    {
        Scheduler sch(5000);
        for (int period : {1, 10, 100}) {
            int count = period == 100 ? 10 : 50;
            Stats s = timed(sch, milliseconds(period), count);
            printf("timed every %3d ms: %zu wakes, late p50 %.0f us, p99 %.0f us, max %.0f us\n",
                   period, s.us.size(), s.pct(50), s.pct(99), s.max());
            if (s.pct(99) > max_timed_ms * 1000) {
                printf("FAIL: timed wake-ups are more than %.0f ms late (the old timer polled every 250 ms)\n", max_timed_ms);
                failures++;
            }
        }
        Stats e = events(sch, 200);
        printf("event wake-ups:     %zu wakes, late p50 %.0f us, p99 %.0f us, max %.0f us\n",
               e.us.size(), e.pct(50), e.pct(99), e.max());
        if (e.us.size() != 200 || e.pct(99) > max_event_ms * 1000) {
            printf("FAIL: event wake-ups were lost or later than %.0f ms\n", max_event_ms);
            failures++;
        }
        sch.stop();
        sch.join();
    }
    {
        // A job that never yields is stopped after the deadline, not after a polling interval.
        Scheduler sch(50);
        static std::atomic<bool> started{false};
        TestJob job;
        job.start(&sch, [](TestJob *j) {
            j->set_next_cycle(system_clock::now());
            j->reschedule();
            j->acquire();
            started.store(true);
            for (;;) { std::this_thread::sleep_for(milliseconds(1)); pthread_testcancel(); }
        });
        auto t0 = steady_clock::now();
        while (!started.load()) std::this_thread::sleep_for(milliseconds(1));
        while (job.is_running() && steady_clock::now() - t0 < seconds(2)) std::this_thread::sleep_for(milliseconds(1));
        double took = duration<double, std::milli>(steady_clock::now() - t0).count();
        printf("deadline 50 ms:     the stuck job was stopped after %.0f ms\n", took);
        if (job.is_running() || took > 50 + max_timed_ms + 50) {
            printf("FAIL: the stuck job was not stopped on time\n");
            failures++;
        }
        job.join();
        sch.stop();
        sch.join();
    }
    printf(failures ? "FAILED\n" : "ok\n");
    return failures ? 1 : 0;
}
