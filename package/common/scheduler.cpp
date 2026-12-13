#include <scheduler.h>
#include <sig.h>

#include <algorithm>

using std::chrono::steady_clock;
using std::chrono::system_clock;

// A wake that holds its thread this long (an AI call, `sleep`) no longer counts as one of the
// pool's threads: a spare takes its place while other work waits.
static constexpr auto BLOCKED_AFTER = std::chrono::milliseconds(20);
static constexpr auto SPARE_IDLE = std::chrono::seconds(2);

Scheduler::Scheduler(uint64_t deadline_ms, unsigned threads): deadline(deadline_ms) {
    base = threads ? threads : std::max(1u, std::thread::hardware_concurrency());
    std::lock_guard<std::mutex> lock(m);
    for (unsigned i = 0; i < base; i++) spawn(false);
    timer_thread = std::thread([this] { watch(); });
}

void Scheduler::spawn(bool spare) {
    live++;
    std::thread([this, spare] { serve(spare); }).detach();
}

void Scheduler::add(Worker *job) {
    std::lock_guard<std::mutex> lock(m);
    processes.insert(job);
    job->wait = Worker::Wait::queued;
    enqueue(job);
}

void Scheduler::enqueue(Worker *job) {
    ready.push_back(job);
    work_cv.notify_one();
}

void Scheduler::submit(Worker *job) {
    std::lock_guard<std::mutex> lock(m);
    if (!job->is_running()) return;
    if (job->wait == Worker::Wait::idle) {
        job->wait = Worker::Wait::queued;
        enqueue(job);
    } else if (job->wait == Worker::Wait::running) {
        job->wait = Worker::Wait::again;
    }
}

void Scheduler::schedule(Worker *job, system_clock::time_point time) {
    std::lock_guard<std::mutex> lock(m);
    if (!job->is_running()) return;
    const bool earliest = timed.empty() || time < timed.top().time;
    timed.push(Timed{time, job, job->version});
    if (earliest) timer_cv.notify_one();
}

void Scheduler::kill(Worker *job) {
    std::lock_guard<std::mutex> lock(m);
    job->running.store(false);
    job->version++;
    // one that is waiting is queued so that a thread releases it
    if (job->wait == Worker::Wait::idle && processes.contains(job)) {
        job->wait = Worker::Wait::queued;
        enqueue(job);
    }
}

void Scheduler::retire(Worker *job, std::unique_lock<std::mutex> &lock) {
    job->wait = Worker::Wait::done;
    job->running.store(false);
    processes.erase(job);
    lock.unlock();
    job->task.destroy();
    lock.lock();
}

void Scheduler::serve(bool spare) {
    Slot slot;
    std::unique_lock<std::mutex> lock(m);
    slots.push_back(&slot);
    while (!stopping) {
        // nothing has been blocked for a while: a spare is no longer needed
        if (spare && steady_clock::now() - last_blocked > SPARE_IDLE) break;
        if (ready.empty()) {
            idle++;
            const auto due = [this] { return stopping || !ready.empty(); };
            if (spare) work_cv.wait_for(lock, SPARE_IDLE, due);
            else work_cv.wait(lock, due);
            idle--;
            continue;
        }
        Worker *job = ready.front();
        ready.pop_front();
        Strand *strand = job->strand;
        if (strand && strand->busy) {
            strand->waiting.push_back(job); // still queued
            continue;
        }
        if (strand) strand->busy = true;
        if (job->is_running()) {
            job->wait = Worker::Wait::running;
            job->expired.store(false);
            slot = Slot{job, steady_clock::now()};
            // the timer thread has to be looking again in time to see how long this takes
            const auto look = system_clock::now() + BLOCKED_AFTER;
            if (timer_wake > look) {
                timer_wake = look;
                timer_cv.notify_one();
            }
            lock.unlock();
            job->resume();
            lock.lock();
            if (steady_clock::now() - slot.since >= BLOCKED_AFTER) last_blocked = steady_clock::now();
            slot.job = nullptr;
        }
        if (strand) {
            strand->busy = false;
            if (!strand->waiting.empty()) {
                Worker *next = strand->waiting.front();
                strand->waiting.pop_front();
                ready.push_front(next);
                work_cv.notify_one();
            }
        }
        if (!job->is_running() || job->task.done()) {
            retire(job, lock);
        } else if (job->wait == Worker::Wait::again) {
            job->wait = Worker::Wait::queued;
            enqueue(job);
        } else {
            job->wait = Worker::Wait::idle;
        }
    }
    slots.erase(std::find(slots.begin(), slots.end(), &slot));
    live--;
    exit_cv.notify_all();
}

/// Queues timed processes when they are due, marks wakes that run too long, and stands spares
/// in for blocked threads. It sleeps until the next of these can happen.
void Scheduler::watch() {
    std::unique_lock<std::mutex> lock(m);
    while (!stopping) {
        const auto now = system_clock::now();
        while (!timed.empty() && timed.top().time <= now) {
            const Timed t = timed.top();
            timed.pop();
            if (t.job->version != t.version || !t.job->is_running()) continue;
            if (t.job->wait == Worker::Wait::idle) {
                t.job->wait = Worker::Wait::queued;
                enqueue(t.job);
            } else if (t.job->wait == Worker::Wait::running) {
                t.job->wait = Worker::Wait::again;
            }
        }
        const auto started = steady_clock::now();
        auto check = steady_clock::duration::max();
        unsigned blocked = 0;
        for (Slot *slot : slots) {
            if (!slot->job) continue;
            const auto took = started - slot->since;
            if (deadline.count() > 0 && !slot->job->expired.load()) {
                if (took >= deadline) slot->job->expired.store(true);
                else check = std::min<steady_clock::duration>(check, deadline - took);
            }
            if (took >= BLOCKED_AFTER) blocked++;
            else check = std::min<steady_clock::duration>(check, BLOCKED_AFTER - took);
        }
        if (blocked) last_blocked = started;
        if (!ready.empty() && idle == 0 && live < base + blocked && live < base * 4 + 16) spawn(true);
        if (!ready.empty()) check = std::min<steady_clock::duration>(check, BLOCKED_AFTER);

        auto wake = system_clock::time_point::max();
        if (!timed.empty()) wake = timed.top().time;
        if (check != steady_clock::duration::max())
            wake = std::min(wake, system_clock::now() + std::chrono::duration_cast<system_clock::duration>(check));
        timer_wake = wake;
        if (wake == system_clock::time_point::max()) timer_cv.wait(lock);
        else timer_cv.wait_until(lock, wake);
    }
}

void Scheduler::stop() {
    std::lock_guard<std::mutex> lock(m);
    stopping = true;
    work_cv.notify_all();
    timer_cv.notify_all();
}

void Scheduler::join() {
    {
        std::unique_lock<std::mutex> lock(m);
        exit_cv.wait(lock, [this] { return live == 0; });
    }
    if (timer_thread.joinable()) timer_thread.join();
}

size_t Scheduler::job_count() {
    std::lock_guard<std::mutex> lock(m);
    return processes.size();
}

size_t Scheduler::thread_count() {
    std::lock_guard<std::mutex> lock(m);
    return live;
}

void Worker::emit_signals() {
    for (auto sig: emit_list) {
        sig->emit(scheduler);
    }
    emit_list.clear();
}

/// Which form of `Worker` and `Scheduler` this code was built with. A plugin carries its own
/// copy, which must match the job server's: change the number when their layout changes.
extern "C" unsigned ezt_runtime_abi() { return 2; }

/*********** Scheduler Interface ************/

#ifdef SCHEDULER_INTERFACE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <dlfcn.h>
#include <vector>
#include <unistd.h>
#include <eztrading.h>

struct Plugin {
    void *handle;
    __contents::list contents;
    std::vector<sml::machine*> machines;

    sml::machine *(*launch)(uint32_t user_id, Scheduler *scheduler,
        const char *model_name, char *machine_json);

    void unload() {
        for (auto m: machines) {
            m->die();
        }
        dlclose(handle);
    }
};

extern "C" void *new_scheduler() {
    // strategies print with printf; show their output line by line even when stdout is a file
    setvbuf(stdout, nullptr, _IOLBF, 0);
    return new Scheduler;
}

/// Like `new_scheduler`, with how long one wake-up of a job may run before it is stopped
/// (`job_deadline_ms`; 0 means no limit).
extern "C" void *new_scheduler_with(uint64_t job_deadline_ms) {
    setvbuf(stdout, nullptr, _IOLBF, 0);
    return new Scheduler(job_deadline_ms);
}

/// A scheduler with a pool of `threads` threads (0: one for each core).
extern "C" void *new_scheduler_pool(uint64_t job_deadline_ms, unsigned threads) {
    setvbuf(stdout, nullptr, _IOLBF, 0);
    return new Scheduler(job_deadline_ms, threads);
}

extern "C" bool load(void *handle, Plugin **pluginp) {
    char *error;
    if (!*pluginp) *pluginp = new Plugin;
    Plugin *plugin = *pluginp;
    plugin->handle = handle;

    if (!handle) {
        /* fail to load the library */
        fprintf(stderr, "%s\n", dlerror());
        return false;
    }

    unsigned (*abi)() = nullptr;
    *(void**)(&abi) = dlsym(handle, "ezt_runtime_abi");
    if (!abi || abi() != ezt_runtime_abi()) {
        fprintf(stderr, "This plugin was built for another version of the runtime: build the strategy again\n");
        dlclose(handle);
        return false;
    }

    void (*contents)(__contents::list *);

    *(void**)(&contents) = dlsym(handle, "contents");
    if (!contents) {
        /* no such symbol */
        fprintf(stderr, "%s\n", dlerror());
        dlclose(handle);
        return false;
    }
    dlerror();

    *(void**)(&plugin->launch) = dlsym(handle, "launch");
    if (!plugin->launch) {
        /* no such symbol */
        fprintf(stderr, "%s\n", dlerror());
        dlclose(handle);
        return false;
    }
    dlerror();

    contents(&plugin->contents);
    return true;
}

extern "C" void delete_plugin(Plugin *plugin) {
    if (plugin) delete plugin;
}

extern "C" void unload(Plugin *plugin) {
    plugin->unload();
}

extern "C" void join(Scheduler *sch) {
    sch->join();
}

extern "C" void stop(Scheduler *sch) {
    sch->stop();
}

extern "C" void plugin_contents(const Plugin *plugin, char **json, size_t *size) {
    auto res = plugin->contents.to_json();
    *size = res.size();
    *json = new char[*size];
    strcpy(*json, res.data());
}

extern "C" sml::machine *launch_machine(const Plugin *plugin, uint32_t user_id,
        Scheduler *scheduler, const char *model_name, char *machine_json) {
    printf("plugin: %p, user: %u, sch: %p, model: %s\n", plugin, user_id, scheduler, model_name);
    return plugin->launch(user_id, scheduler, model_name, machine_json);
}

extern "C" bool update_ticker(const Plugin *plugin, const char *symbol, int64_t timestamp, float open,
                              float high, float low, float close, int volume,
                              Scheduler **schedulers, size_t count) {
    void (*set)(const char*, int64_t, float, float, float, float, int);
    void (*emit)(const char*, Scheduler*);
    *(void**)(&set) = dlsym(plugin->handle, "ezt_set_ticker");
    *(void**)(&emit) = dlsym(plugin->handle, "ezt_emit_ticker");
    if (!set || !emit) return false;
    set(symbol, timestamp, open, high, low, close, volume);
    for (size_t i = 0; i < count; i++) emit(symbol, schedulers[i]);
    return true;
}

extern "C" void stop_machine(sml::machine *machine) {
    if (machine) machine->die();
}

extern "C" size_t job_count(Scheduler *scheduler) {
    return scheduler->job_count();
}

#endif