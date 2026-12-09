// A scheduler for tests: instead of waking processes on a timer and on price changes, it wakes
// every process exactly once per call to `ezt_step_bar`, in launch order, the way Studio runs a
// backtest. Linked in place of package/common/scheduler.cpp (which is not changed) by the parity
// tests in core/transpiler/tests/parity.rs.
#include <scheduler.h>
#include <sig.h>

void Scheduler::worker(Scheduler *) {}
void Scheduler::timer(Scheduler *) {}
void Scheduler::start_timer() {}
void Scheduler::submit(Worker *) {}
void Scheduler::schedule(Worker *, system_clock::time_point) {}
void Scheduler::kill(Worker *) {}

void Worker::emit_signals() { emit_list.clear(); }

/// Wake each running process once and wait until it has finished its state.
void Scheduler::run() {
    std::vector<Worker *> snapshot;
    pool_m.lock();
    snapshot = jobs;
    pool_m.unlock();
    // `sig` is a binary semaphore that starts closed (live-ticks): each process signals it when
    // it hands back with notify(), so wait for exactly one signal per process woken.
    for (Worker *job : snapshot) {
        if (!job->is_running()) continue;
        job->release(); // the process runs one state ...
        acquire();      // ... and hands back with notify()
    }
}

extern "C" Scheduler *ezt_step_new() { return new Scheduler(); }

extern "C" void ezt_step_bar(Scheduler *sch) { sch->run(); }
