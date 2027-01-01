#pragma once

// A thread for calls that may never return.
//
// A driver can keep a call inside for good (the HEVC decoder did, live:
// docs/bugs/hung-decoder-froze-the-app.md), and a thread cannot be taken out of it. What can be done
// is not to be that thread: the object with such calls lives here, and whoever needs an answer waits
// for a limited time and then leaves. A thread that was left keeps its object; if the call does come
// back, the object is destroyed there and the thread ends, otherwise both stay until the process ends.

#if defined(_WIN32)

#include <chrono>
#include <condition_variable>
#include <functional>
#include <memory>
#include <mutex>
#include <optional>
#include <thread>
#include <utility>

#include <windows.h>

namespace omni_media {

/// `State` is made, used and destroyed on the thread only.
template <typename State>
class LeavableThread {
public:
    /// `leave_after`: how long the destructor waits for the state to be destroyed.
    LeavableThread(const wchar_t* name, std::chrono::milliseconds leave_after)
        : shared_(std::make_shared<Shared>()), leave_after_(leave_after)
    {
        // As urgent as the thread that waits for it.
        const int priority = ::GetThreadPriority(::GetCurrentThread());
        thread_ = std::thread([shared = shared_, name, priority] {
            (void)::SetThreadDescription(::GetCurrentThread(), name);
            if (priority != THREAD_PRIORITY_ERROR_RETURN) {
                (void)::SetThreadPriority(::GetCurrentThread(), priority);
            }
            Main(*shared);
        });
    }

    ~LeavableThread()
    {
        {
            std::lock_guard<std::mutex> lock(shared_->mutex);
            shared_->stop = true;
        }
        shared_->wake.notify_one();
        if (!left_ && WaitFor(leave_after_, [this] { return shared_->ended; })) {
            thread_.join();
        } else {
            thread_.detach();
        }
    }

    LeavableThread(const LeavableThread&) = delete;
    LeavableThread& operator=(const LeavableThread&) = delete;

    /// Runs `job(state)` on the thread and returns its result; nullopt = it did not return within
    /// `limit`, and the thread is left. One caller at a time. The job may outlive the call: it must
    /// own everything it touches.
    template <typename Job>
    auto Run(std::chrono::milliseconds limit, Job job) -> std::optional<decltype(job(std::declval<State&>()))>
    {
        using Result = decltype(job(std::declval<State&>()));
        if (left_) {
            return std::nullopt;
        }
        auto result = std::make_shared<std::optional<Result>>();
        {
            std::lock_guard<std::mutex> lock(shared_->mutex);
            shared_->job = [result, job = std::move(job)](State& state) mutable { result->emplace(job(state)); };
            shared_->busy = true;
        }
        shared_->wake.notify_one();
        if (!WaitFor(limit, [this] { return !shared_->busy; })) {
            left_ = true;
            return std::nullopt;
        }
        return std::move(*result);
    }

    /// A job did not return in time; no other will be taken.
    bool Left() const { return left_; }

private:
    struct Shared {
        std::mutex mutex;
        std::condition_variable wake;  // the thread's
        std::condition_variable done;  // the caller's
        std::function<void(State&)> job;
        bool busy = false;
        bool stop = false;
        bool ended = false;
    };

    static void Main(Shared& shared)
    {
        {
            State state;
            std::unique_lock<std::mutex> lock(shared.mutex);
            while (true) {
                shared.wake.wait(lock, [&] { return shared.job || shared.stop; });
                if (!shared.job) {
                    break;
                }
                std::function<void(State&)> job = std::exchange(shared.job, nullptr);
                lock.unlock();
                job(state);
                job = nullptr;
                lock.lock();
                shared.busy = false;
                shared.done.notify_one();
            }
            lock.unlock();
        }
        std::lock_guard<std::mutex> lock(shared.mutex);
        shared.ended = true;
        shared.done.notify_one();
    }

    /// Waits in short steps and counts the steps, not the clock: a computer that slept in the middle
    /// of a call wakes up with the whole limit gone, and a healthy decoder would be left for it.
    template <typename Predicate>
    bool WaitFor(std::chrono::milliseconds limit, Predicate reached)
    {
        constexpr std::chrono::milliseconds kStep{100};
        std::unique_lock<std::mutex> lock(shared_->mutex);
        for (std::chrono::milliseconds waited{0}; waited < limit; waited += kStep) {
            if (shared_->done.wait_for(lock, kStep, reached)) {
                return true;
            }
        }
        return reached();
    }

    const std::shared_ptr<Shared> shared_;
    const std::chrono::milliseconds leave_after_;
    std::thread thread_;
    bool left_ = false;
};

}  // namespace omni_media

#endif  // _WIN32
