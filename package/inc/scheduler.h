#pragma once

// Runs the processes of many bots on a few threads.
//
// A process is a coroutine: it runs from one wake to the next and in between holds no thread,
// only its variables. Wakes that are due wait in one queue, served by a pool of threads, so
// more cores mean more wakes per second and thousands of processes cost no threads.
//
// The processes of one bot share its variables and take turns (they have one `Strand`).
//
// Plugins carry their own copy of scheduler.cpp, so everything the scheduler knows lives in
// the `Scheduler` object: no globals and no thread-locals.

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <coroutine>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <deque>
#include <exception>
#include <iomanip>
#include <mutex>
#include <queue>
#include <thread>
#include <unordered_set>
#include <vector>

using std::chrono::system_clock;

class Worker;
class Scheduler;

namespace sml {
    /// What a process returns: its coroutine, not yet started. `Scheduler::add` takes it.
    struct Task {
        struct promise_type {
            Task get_return_object() { return {std::coroutine_handle<promise_type>::from_promise(*this)}; }
            std::suspend_always initial_suspend() noexcept { return {}; }
            // stays until the scheduler has seen that it finished, and destroys it
            std::suspend_always final_suspend() noexcept { return {}; }
            void return_void() {}
            /// Generated code handles its own errors; anything else ends this process only.
            void unhandled_exception() {
                try { std::rethrow_exception(std::current_exception()); }
                catch (const std::exception &e) { fprintf(stderr, "a process ended on an error: %s\n", e.what()); }
                catch (const char *e) { fprintf(stderr, "a process ended on an error: %s\n", e); }
                catch (...) { fprintf(stderr, "a process ended on an unknown error\n"); }
            }
        };
        std::coroutine_handle<> handle;
    };
}

/// Wakes of the processes sharing one of these never run at the same time.
struct Strand {
    bool busy = false;              // guarded by the scheduler's lock
    std::deque<Worker*> waiting;    // due while another of them was running
};

class Scheduler {
public:
    /// How long one wake-up may run before it is told to stop (0: no limit), and how many
    /// threads run wake-ups (0: one for each core).
    explicit Scheduler(uint64_t deadline_ms = 5000, unsigned threads = 1);
    Scheduler(const Scheduler &) = delete;

    /// Takes a process whose coroutine is set, and runs it up to its first wait.
    void add(Worker *job);
    /// Wake `job` as soon as a thread is free. Asking again before it has run changes nothing.
    void submit(Worker *job);
    /// Wake `job` at `time`.
    void schedule(Worker *job, system_clock::time_point time);
    /// The process is not woken again, and its variables are released.
    void kill(Worker *job);

    void stop();
    void join();
    size_t job_count();
    /// Threads running wake-ups now, including spares standing in for blocked ones.
    size_t thread_count();
    std::chrono::milliseconds job_deadline() const { return deadline; }

    /// Wake every process once, in the order they were added, on this thread. Only the test
    /// scheduler (package/test/step_scheduler.cpp) has this.
    void run();

private:
    struct Timed {
        system_clock::time_point time;
        Worker *job;
        int version;
        bool operator<(const Timed &other) const { return time > other.time; }
    };
    /// What one pool thread is doing.
    struct Slot {
        Worker *job = nullptr;
        std::chrono::steady_clock::time_point since;
    };

    std::mutex m;
    std::condition_variable work_cv, timer_cv, exit_cv;
    std::deque<Worker*> ready;
    std::priority_queue<Timed> timed;
    std::unordered_set<Worker*> processes;
    std::vector<Worker*> jobs; // in the order added (the test scheduler wakes them in it)
    std::vector<Slot*> slots;
    std::thread timer_thread;

    std::chrono::milliseconds deadline;
    unsigned base = 0, live = 0, idle = 0;
    bool stopping = false;
    /// When a blocked thread last needed a spare to stand in for it.
    std::chrono::steady_clock::time_point last_blocked;
    /// When the timer thread will next look by itself.
    system_clock::time_point timer_wake = system_clock::time_point::max();

    void enqueue(Worker *job);                  // with `m` held
    void spawn(bool spare);                     // with `m` held
    void serve(bool spare);
    void watch();                               // the timer thread
    void retire(Worker *job, std::unique_lock<std::mutex> &lock);
};

class SignalCore;
class Account;

template <class T> class Signal;

class Worker {
protected:
    size_t id;
    Scheduler *scheduler = nullptr;
    std::atomic_bool running;
    system_clock::time_point __cycle;
    system_clock::time_point __prev_cycle;
    system_clock::time_point __next_cycle;
    system_clock::time_point __last_scheduled_cycle;
    std::unordered_set<SignalCore*> emit_list;
    bool is_preprocessing;
    int version;

    // where the process is with its scheduler, which guards these
    enum class Wait { idle, queued, running, again, done };
    Wait wait = Wait::idle;
    std::coroutine_handle<> task;
    Strand *strand = nullptr;
    bool primed = false; // it has run up to its first wait

    friend class Scheduler;
    friend class SignalCore;
    friend class Account;

public:
    uint32_t __run_id;
    /// The wake under way has run longer than allowed (see `sml::checkpoint`).
    std::atomic_bool expired{false};

    Worker(uint32_t run_id = 100): __run_id(run_id), is_preprocessing(false) {
        static std::atomic<size_t> last_id{1};
        id = last_id++;
        running = false;
        __prev_cycle = __cycle = system_clock::now();
        __next_cycle = system_clock::time_point::max();
        __last_scheduled_cycle = system_clock::time_point::max();
        version = 1;
    }

    void setup(Scheduler *scheduler) { this->scheduler = scheduler; }
    bool owned_by(const Scheduler *other) const { return scheduler == other; }

    /// Runs `process` (this worker's coroutine) from now on.
    void start(sml::Task process, Strand *strand) {
        task = process.handle;
        this->strand = strand;
        running.store(true);
        scheduler->add(this);
    }

    void emit_later(SignalCore* sig) {
        emit_list.insert(sig);
    }

    void emit_signals();

    void stop() {
        running.store(false);
    }

    void die() {
        if (scheduler) scheduler->kill(this);
    }

    inline bool is_running() {
        return running.load();
    }

    /// Runs the process to its next wait. For schedulers only.
    void resume() {
        if (primed) {
            __prev_cycle = __cycle;
            __cycle = system_clock::now();
        }
        primed = true;
        task.resume();
    }

    /// `co_await` this to wait for the next wake.
    std::suspend_always next_wake() { return {}; }

    void set_next_cycle(system_clock::time_point next) {
        __next_cycle = next;
    }

    inline void reschedule() {
        if (__next_cycle != system_clock::time_point::max() && __next_cycle != __last_scheduled_cycle) {
            if ( __next_cycle < system_clock::now() ) {
                // warning: it took too long
            }
            __last_scheduled_cycle = __next_cycle;
            scheduler->schedule(this, __next_cycle);
        }
    }

    /// End of a wake of a process that runs continuously.
    inline void resubmit() {
        emit_signals();
        scheduler->submit(this);
    }

    /// End of a wake.
    inline void notify() {
        emit_signals();
        reschedule();
    }
};
