// The scheduler's limits, checked:
//
//   timed:    a process that asks to run every `period` ms (like `every 10 ms` in SML) is woken
//             at its due time, not on a polling interval.
//   event:    a process woken by a signal (like `listen` on a ticker) starts as soon as it is
//             submitted.
//   turns:    the processes of one bot never run at the same time.
//   blocked:  a wake stuck in a blocking call does not hold up the others.
//   stuck:    a wake that runs past the limit is told to stop, however busy the others are.
//   many:     thousands of processes run on a few threads.
//   scaling:  (printed, not checked) wakes per second with one thread and with every core.
//
// Build and run with scripts/test-scheduler.sh. Limits can be loosened on slow machines with
// EZT_MAX_TIMED_LATE_MS and EZT_MAX_EVENT_LATE_MS.
#include <scheduler.h>
#include <algorithm>
#include <atomic>
#include <functional>
#include <memory>
#include <string>

using namespace std::chrono;

static double env_ms(const char *name, double fallback) {
    const char *v = getenv(name);
    return v ? atof(v) : fallback;
}

struct Stats {
    std::mutex m;
    std::vector<double> us;
    void add(double v) { std::lock_guard<std::mutex> l(m); us.push_back(v); }
    size_t size() { std::lock_guard<std::mutex> l(m); return us.size(); }
    double pct(double p) {
        std::lock_guard<std::mutex> l(m);
        if (us.empty()) return 0;
        std::vector<double> v = us;
        std::sort(v.begin(), v.end());
        return v[(size_t)(p / 100.0 * (v.size() - 1) + 0.5)];
    }
};

/// A process written the way the SML compiler writes them.
struct TestJob : Worker {
    std::atomic<int> runs{0};
    milliseconds period{0};
    system_clock::time_point due;
    Stats *late = nullptr;
    std::function<void(TestJob *)> body;
    Strand own;

    system_clock::time_point cycle() const { return __cycle; }

    sml::Task work() {
        if (period.count()) {
            set_next_cycle(due);
            reschedule();
        }
        while (is_running()) {
            co_await next_wake();
            if (!is_running()) break;
            if (late && period.count()) late->add(duration<double, std::micro>(cycle() - due).count());
            if (body) body(this);
            runs++;
            if (period.count()) {
                due += period;
                set_next_cycle(due);
            }
            notify();
        }
    }
    void launch(Scheduler &s, Strand *strand = nullptr) {
        setup(&s);
        start(work(), strand ? strand : &own);
    }
};

using Jobs = std::vector<std::unique_ptr<TestJob>>;

static void sleep_ms(int ms) { std::this_thread::sleep_for(milliseconds(ms)); }

/// Processes waking every `period` ms, spread evenly over it.
static Jobs periodic(Scheduler &sch, int count, int period, Stats *late, system_clock::time_point from) {
    Jobs jobs;
    for (int i = 0; i < count; i++) {
        auto job = std::make_unique<TestJob>();
        job->period = milliseconds(period);
        job->due = from + microseconds((long long)period * 1000 * i / count);
        job->late = late;
        job->launch(sch);
        jobs.push_back(std::move(job));
    }
    return jobs;
}

static void stop(Scheduler &sch) {
    sch.stop();
    sch.join();
}

int main() {
    int failures = 0;
    auto check = [&](bool ok, const char *what) {
        if (!ok) {
            printf("FAIL: %s\n", what);
            failures++;
        }
    };
    const double max_timed_ms = env_ms("EZT_MAX_TIMED_LATE_MS", 20);
    const double max_event_ms = env_ms("EZT_MAX_EVENT_LATE_MS", 20);
    const unsigned cores = std::max(1u, std::thread::hardware_concurrency());

    for (int period : {1, 10, 100}) {
        Scheduler sch(5000);
        Stats late;
        Jobs jobs = periodic(sch, 1, period, &late, system_clock::now() + milliseconds(5));
        sleep_ms(period == 100 ? 1100 : period * 50 + 100);
        stop(sch);
        printf("timed every %3d ms: %zu wakes, late p50 %.0f us, p99 %.0f us\n", period, late.size(), late.pct(50), late.pct(99));
        check(late.size() >= 10 && late.pct(99) <= max_timed_ms * 1000, "timed wake-ups were missed or late");
    }
    {
        Scheduler sch(5000);
        Stats late;
        std::atomic<int64_t> sent{0};
        TestJob job;
        job.body = [&](TestJob *) {
            const int64_t at = sent.exchange(0);
            if (at) late.add((duration_cast<nanoseconds>(steady_clock::now().time_since_epoch()).count() - at) / 1000.0);
        };
        job.launch(sch);
        sleep_ms(20);
        for (int i = 0; i < 200; i++) {
            sent = duration_cast<nanoseconds>(steady_clock::now().time_since_epoch()).count();
            sch.submit(&job);
            sleep_ms(2);
        }
        stop(sch);
        printf("event wake-ups:     %zu wakes, late p50 %.0f us, p99 %.0f us\n", late.size(), late.pct(50), late.pct(99));
        check(late.size() == 200 && late.pct(99) <= max_event_ms * 1000, "event wake-ups were lost or late");
    }
    {
        Scheduler sch(5000, 4);
        Strand strand;
        std::atomic<int> inside{0}, most{0};
        Jobs jobs;
        for (int i = 0; i < 4; i++) {
            auto job = std::make_unique<TestJob>();
            job->body = [&](TestJob *) {
                const int now = ++inside;
                if (now > most) most = now;
                sleep_ms(1);
                --inside;
            };
            job->launch(sch, &strand);
            jobs.push_back(std::move(job));
        }
        sleep_ms(20);
        for (int i = 0; i < 100; i++) {
            for (auto &job : jobs) sch.submit(job.get());
            sleep_ms(1);
        }
        sleep_ms(50);
        stop(sch);
        printf("one bot's processes: at most %d ran at a time, %d %d %d %d wakes\n", most.load(), jobs[0]->runs.load(), jobs[1]->runs.load(), jobs[2]->runs.load(), jobs[3]->runs.load());
        check(most == 1, "two processes of one bot ran at the same time");
        for (auto &job : jobs) check(job->runs > 0, "a process of the bot never ran");
    }
    {
        // a call that blocks (an AI question, `sleep`) with every thread of the pool
        Scheduler sch(5000, 2);
        Jobs blocked;
        for (int i = 0; i < 2; i++) {
            auto job = std::make_unique<TestJob>();
            job->body = [](TestJob *) { sleep_ms(1000); };
            job->launch(sch);
            blocked.push_back(std::move(job));
        }
        sleep_ms(20);
        for (auto &job : blocked) sch.submit(job.get());
        Stats late;
        Jobs quick = periodic(sch, 20, 100, &late, system_clock::now() + milliseconds(50));
        sleep_ms(900);
        const size_t wakes = late.size(), threads = sch.thread_count();
        printf("2 of 2 threads blocked: %zu quick wakes, late p99 %.0f us, %zu threads\n", wakes, late.pct(99), threads);
        check(wakes > 100 && late.pct(99) <= 100 * 1000, "blocked calls held up the other processes");
        sleep_ms(2500);
        check(sch.thread_count() == 2, "spare threads were not released");
        stop(sch);
    }
    {
        // a loop that never ends, beside processes that keep waking
        Scheduler sch(100, 1);
        std::atomic<bool> told{false};
        TestJob stuck;
        stuck.body = [&](TestJob *j) {
            const auto t0 = steady_clock::now();
            while (!j->expired && steady_clock::now() - t0 < seconds(3)) {}
            told = j->expired.load();
            j->stop();
        };
        stuck.launch(sch);
        Stats late;
        Jobs quick = periodic(sch, 20, 10, &late, system_clock::now() + milliseconds(20));
        sleep_ms(30);
        const auto t0 = steady_clock::now();
        sch.submit(&stuck);
        while (!told && steady_clock::now() - t0 < seconds(4)) sleep_ms(1);
        const double took = duration<double, std::milli>(steady_clock::now() - t0).count();
        printf("limit 100 ms:       the stuck process was told after %.0f ms; others late p99 %.0f us\n", took, late.pct(99));
        check(told && took < 100 + max_timed_ms + 100, "the stuck process was not told to stop in time");
        stop(sch);
    }
    for (int count : {1000, 5000}) {
        Scheduler sch(5000, 0);
        Stats late;
        const auto from = system_clock::now() + milliseconds(500);
        Jobs jobs = periodic(sch, count, 1000, &late, from);
        sleep_ms(3000);
        stop(sch);
        printf("%d every second:   %zu wakes, late p99 %.1f ms\n", count, late.size(), late.pct(99) / 1000);
        check(late.size() >= (size_t)count * 2 && late.pct(99) <= 100 * 1000, "thousands of processes fell behind");
    }
    for (int work_us : {0, 100}) {
        for (unsigned threads : {1u, cores}) {
            Scheduler sch(5000, threads);
            std::atomic<long> wakes{0};
            Jobs jobs;
            for (int i = 0; i < 5000; i++) {
                auto job = std::make_unique<TestJob>();
                job->body = [&wakes, work_us, &sch](TestJob *j) {
                    const auto t0 = steady_clock::now();
                    while (steady_clock::now() - t0 < microseconds(work_us)) {}
                    wakes++;
                    sch.submit(j); // due again at once
                };
                job->launch(sch);
                jobs.push_back(std::move(job));
            }
            sleep_ms(100);
            for (auto &job : jobs) sch.submit(job.get());
            sleep_ms(200);
            const long before = wakes;
            sleep_ms(1000);
            const long rate = wakes - before;
            stop(sch);
            printf("5000 busy, %3d us of work each, %2u thread(s): %ld wakes/s\n", work_us, threads, rate);
        }
    }
    printf(failures ? "FAILED\n" : "ok\n");
    return failures ? 1 : 0;
}
