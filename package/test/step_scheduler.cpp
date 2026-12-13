// A scheduler for tests: instead of waking processes on a timer and on price changes, it wakes
// every process exactly once per call to `ezt_step_bar`, in launch order, the way Studio runs a
// backtest. Linked in place of package/common/scheduler.cpp (which is not changed) by the parity
// tests in core/transpiler/tests/parity.rs.
#include <scheduler.h>
#include <sig.h>

Scheduler::Scheduler(uint64_t deadline_ms, unsigned): deadline(deadline_ms) {}
void Scheduler::add(Worker *job) { jobs.push_back(job); }
void Scheduler::submit(Worker *) {}
void Scheduler::schedule(Worker *, system_clock::time_point) {}
void Scheduler::kill(Worker *job) { job->stop(); }

void Worker::emit_signals() { emit_list.clear(); }

/// Wake each running process once: each runs one state, on this thread.
void Scheduler::run() {
    const std::vector<Worker *> snapshot = jobs;
    for (Worker *job : snapshot) {
        if (!job->is_running() || job->task.done()) continue;
        if (!job->primed) job->resume(); // up to its first wait
        job->resume();
    }
}

extern "C" Scheduler *ezt_step_new() { return new Scheduler(); }

extern "C" void ezt_step_bar(Scheduler *sch) { sch->run(); }
