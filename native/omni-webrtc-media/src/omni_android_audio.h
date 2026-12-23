#pragma once

// The phone's microphone and speaker for a call, over AAudio: the same two classes the Windows part of
// the module has over WASAPI (OmniWasapiCapture, OmniWasapiRender), 48 kHz PCM16, one channel in and two
// out. Where the sound goes (earpiece, speaker, headset) is the shell's: Android routes the stream's
// voice-communication usage by AudioManager.

#if defined(__ANDROID__)

#include <aaudio/AAudio.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <functional>
#include <mutex>
#include <optional>
#include <sstream>
#include <string>
#include <thread>
#include <utility>
#include <vector>

namespace omni_media {

/// One AAudio stream that is opened again when Android takes its device away: a headset plugged in or
/// out, the speaker chosen in place of the earpiece. AAudio reports that as an error on a thread of its
/// own and the stream never works again; it must not be closed from that callback, so a thread here does.
class OmniAAudioStream {
public:
    /// Sets the direction, the format and the callbacks on a builder.
    using Configure = std::function<void(AAudioStreamBuilder*)>;

    ~OmniAAudioStream() { Stop(); }

    bool Start(Configure configure, std::string& error)
    {
        if (keeper_.joinable()) {
            return true;
        }
        configure_ = std::move(configure);
        stop_ = false;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            if (!OpenLocked(error)) {
                return false;
            }
        }
        keeper_ = std::thread([this] { Keep(); });
        return true;
    }

    /// Returns once no callback runs.
    void Stop()
    {
        {
            std::lock_guard<std::mutex> lock(mutex_);
            stop_ = true;
        }
        wake_.notify_all();
        if (keeper_.joinable()) {
            keeper_.join();
        }
        std::lock_guard<std::mutex> lock(mutex_);
        CloseLocked();
    }

    /// The error callback of the stream. Any thread.
    void NoteLost()
    {
        lost_.store(true, std::memory_order_release);
        wake_.notify_all();
    }

    /// How often the stream was opened again.
    uint32_t reopened() const { return reopened_.load(std::memory_order_relaxed); }

private:
    bool OpenLocked(std::string& error)
    {
        AAudioStreamBuilder* builder = nullptr;
        aaudio_result_t result = AAudio_createStreamBuilder(&builder);
        if (result != AAUDIO_OK) {
            error = std::string("AAudio builder: ") + AAudio_convertResultToText(result);
            return false;
        }
        configure_(builder);
        result = AAudioStreamBuilder_openStream(builder, &stream_);
        AAudioStreamBuilder_delete(builder);
        if (result != AAUDIO_OK) {
            stream_ = nullptr;
            error = std::string("AAudio open: ") + AAudio_convertResultToText(result);
            return false;
        }
        result = AAudioStream_requestStart(stream_);
        if (result != AAUDIO_OK) {
            CloseLocked();
            error = std::string("AAudio start: ") + AAudio_convertResultToText(result);
            return false;
        }
        return true;
    }

    void CloseLocked()
    {
        if (stream_ != nullptr) {
            AAudioStream_requestStop(stream_);
            AAudioStream_close(stream_);
            stream_ = nullptr;
        }
    }

    void Keep()
    {
        std::unique_lock<std::mutex> lock(mutex_);
        while (!stop_) {
            // A wake that slipped between the check and the wait is caught by the timeout.
            wake_.wait_for(lock, std::chrono::milliseconds(200));
            if (stop_ || (stream_ != nullptr && !lost_.load(std::memory_order_acquire))) {
                continue;
            }
            lost_.store(false, std::memory_order_release);
            CloseLocked();
            std::string error;
            // Failed: the device is still changing. Tried again on the next turn.
            if (OpenLocked(error)) {
                reopened_.fetch_add(1, std::memory_order_relaxed);
            }
        }
    }

    Configure configure_;
    std::mutex mutex_;
    std::condition_variable wake_;
    AAudioStream* stream_ = nullptr;  // mutex_
    bool stop_ = false;               // mutex_
    std::atomic<bool> lost_{false};
    std::atomic<uint32_t> reopened_{0};
    std::thread keeper_;
};

class OmniAAudioCapture {
public:
    using FrameCallback = std::function<void(const int16_t* samples, size_t sample_count)>;
    static constexpr int32_t kSampleRate = 48000;

    ~OmniAAudioCapture() { Stop(); }

    /// `device_id` is Windows': on a phone the shell chooses the device through AudioManager.
    bool Start(FrameCallback callback, const std::string& /*device_id*/, std::string& error)
    {
        callback_ = std::move(callback);
        return stream_.Start([this](AAudioStreamBuilder* builder) {
            AAudioStreamBuilder_setDirection(builder, AAUDIO_DIRECTION_INPUT);
            AAudioStreamBuilder_setSampleRate(builder, kSampleRate);
            AAudioStreamBuilder_setChannelCount(builder, 1);
            AAudioStreamBuilder_setFormat(builder, AAUDIO_FORMAT_PCM_I16);
            AAudioStreamBuilder_setPerformanceMode(builder, AAUDIO_PERFORMANCE_MODE_LOW_LATENCY);
            // The phone's own echo canceller, tuned for its speaker and case, works on this input; ours
            // (AEC3) takes what is left.
            AAudioStreamBuilder_setInputPreset(builder, AAUDIO_INPUT_PRESET_VOICE_COMMUNICATION);
            AAudioStreamBuilder_setDataCallback(builder, &OmniAAudioCapture::OnData, this);
            AAudioStreamBuilder_setErrorCallback(builder, &OmniAAudioCapture::OnError, this);
        }, error);
    }

    void Stop() { stream_.Stop(); }

    /// The name of the open device: Android's own names are known to the shell only.
    const std::string& DeviceName() const { return device_name_; }

    /// `capture=<audio ms>/<wall ms> xruns=<glitches> gap_max=<ms since the last block>`.
    std::string CaptureTiming()
    {
        std::ostringstream out;
        out << "capture=" << captured_frames_.load(std::memory_order_relaxed) / (kSampleRate / 1000) << '/'
            << wall_ms_.load(std::memory_order_relaxed) << "ms xruns=" << xruns_.load(std::memory_order_relaxed)
            << " gap_max=" << gap_max_ms_.exchange(0, std::memory_order_relaxed)
            << "ms reopened=" << stream_.reopened();
        return out.str();
    }

private:
    static aaudio_data_callback_result_t OnData(AAudioStream* stream, void* user, void* audio, int32_t frames)
    {
        auto* self = static_cast<OmniAAudioCapture*>(user);
        self->NoteCaptured(stream, frames);
        if (self->callback_ && frames > 0) {
            self->callback_(static_cast<const int16_t*>(audio), static_cast<size_t>(frames));
        }
        return AAUDIO_CALLBACK_RESULT_CONTINUE;
    }

    static void OnError(AAudioStream*, void* user, aaudio_result_t)
    {
        static_cast<OmniAAudioCapture*>(user)->stream_.NoteLost();
    }

    void NoteCaptured(AAudioStream* stream, int32_t frames)
    {
        const auto now = std::chrono::steady_clock::now();
        if (!first_capture_) {
            first_capture_ = now;
        } else {
            const auto gap = static_cast<uint32_t>(
                std::chrono::duration_cast<std::chrono::milliseconds>(now - last_capture_).count());
            if (gap > gap_max_ms_.load(std::memory_order_relaxed)) {
                gap_max_ms_.store(gap, std::memory_order_relaxed);
            }
            wall_ms_.store(static_cast<uint64_t>(
                               std::chrono::duration_cast<std::chrono::milliseconds>(now - *first_capture_).count()),
                           std::memory_order_relaxed);
        }
        last_capture_ = now;
        captured_frames_.fetch_add(static_cast<uint64_t>(std::max(frames, 0)), std::memory_order_relaxed);
        xruns_.store(static_cast<uint32_t>(std::max(AAudioStream_getXRunCount(stream), 0)), std::memory_order_relaxed);
    }

    FrameCallback callback_;
    std::string device_name_;
    std::optional<std::chrono::steady_clock::time_point> first_capture_;  // the stream's callback
    std::chrono::steady_clock::time_point last_capture_{};                // the stream's callback
    std::atomic<uint64_t> captured_frames_{0};
    std::atomic<uint64_t> wall_ms_{0};
    std::atomic<uint32_t> xruns_{0};
    std::atomic<uint32_t> gap_max_ms_{0};
    OmniAAudioStream stream_;  // last: its callbacks run over everything above
};

class OmniAAudioRender {
public:
    static constexpr int32_t kSampleRate = 48000;
    static constexpr int32_t kChannels = 2;  // interleaved

    /// Fills `dst` with exactly `sample_count` samples. Called by the device; set before Start.
    using PcmSource = std::function<void(int16_t* dst, size_t sample_count)>;
    /// What went to the device: the echo canceller's reference. Set before Start.
    using RenderedSamplesObserver = std::function<void(const int16_t*, size_t)>;

    /// See OmniWasapiRender::DeviceDelay.
    struct DeviceDelay {
        uint32_t buffer_ms = 0;
        uint32_t queued_ms = 0;
        uint32_t stream_latency_ms = 0;
        uint32_t underruns = 0;
        uint32_t queued_min_us = 0;
        uint32_t period_us = 0;
    };

    ~OmniAAudioRender() { Stop(); }

    void SetPcmSource(PcmSource source) { source_ = std::move(source); }
    void SetRenderedSamplesObserver(RenderedSamplesObserver observer) { observer_ = std::move(observer); }

    /// `device_id`: see OmniAAudioCapture::Start. `short_buffer`: a remote computer's sound, shown with a
    /// picture that is not buffered: one burst more in the device, not three.
    bool Start(const std::string& /*device_id*/, bool short_buffer, std::string& error)
    {
        bursts_ = short_buffer ? 2 : 4;
        return stream_.Start([this, short_buffer](AAudioStreamBuilder* builder) {
            sized_ = false;
            AAudioStreamBuilder_setDirection(builder, AAUDIO_DIRECTION_OUTPUT);
            AAudioStreamBuilder_setSampleRate(builder, kSampleRate);
            AAudioStreamBuilder_setChannelCount(builder, kChannels);
            AAudioStreamBuilder_setFormat(builder, AAUDIO_FORMAT_PCM_I16);
            AAudioStreamBuilder_setPerformanceMode(builder, AAUDIO_PERFORMANCE_MODE_LOW_LATENCY);
            // A computer's sound is heard like a video's: from the loudspeaker, by the media volume.
            AAudioStreamBuilder_setUsage(builder, short_buffer ? AAUDIO_USAGE_MEDIA : AAUDIO_USAGE_VOICE_COMMUNICATION);
            AAudioStreamBuilder_setContentType(builder, short_buffer ? AAUDIO_CONTENT_TYPE_MOVIE : AAUDIO_CONTENT_TYPE_SPEECH);
            AAudioStreamBuilder_setDataCallback(builder, &OmniAAudioRender::OnData, this);
            AAudioStreamBuilder_setErrorCallback(builder, &OmniAAudioRender::OnError, this);
        }, error);
    }

    void Stop() { stream_.Stop(); }

    int64_t QueuedMs() const { return queued_us_.load(std::memory_order_relaxed) / 1000; }

    DeviceDelay Delay()
    {
        const uint32_t queued_min = queued_min_us_.exchange(kNoQueuedMin, std::memory_order_relaxed);
        DeviceDelay delay;
        delay.buffer_ms = buffer_ms_.load(std::memory_order_relaxed);
        // Written and not yet heard, the device's own latency with it: AAudio tells the two as one.
        delay.queued_ms = queued_us_.load(std::memory_order_relaxed) / 1000;
        delay.underruns = underruns_.load(std::memory_order_relaxed);
        delay.queued_min_us = queued_min == kNoQueuedMin ? 0 : queued_min;
        delay.period_us = period_us_.load(std::memory_order_relaxed);
        return delay;
    }

private:
    static aaudio_data_callback_result_t OnData(AAudioStream* stream, void* user, void* audio, int32_t frames)
    {
        auto* self = static_cast<OmniAAudioRender*>(user);
        self->NoteQueued(stream);
        auto* samples = static_cast<int16_t*>(audio);
        const size_t count = static_cast<size_t>(std::max(frames, 0)) * static_cast<size_t>(kChannels);
        if (self->source_) {
            self->source_(samples, count);
        } else {
            std::fill(samples, samples + count, int16_t{0});
        }
        if (self->observer_ && count > 0) {
            self->observer_(samples, count);
        }
        return AAUDIO_CALLBACK_RESULT_CONTINUE;
    }

    static void OnError(AAudioStream*, void* user, aaudio_result_t)
    {
        static_cast<OmniAAudioRender*>(user)->stream_.NoteLost();
    }

    /// The device's callback. One more burst after each underrun, as AAudio's guide does: the buffer
    /// grows to what this phone needs and no further.
    void NoteQueued(AAudioStream* stream)
    {
        const int32_t burst = std::max(AAudioStream_getFramesPerBurst(stream), 1);
        const int32_t xruns = std::max(AAudioStream_getXRunCount(stream), 0);
        if (!sized_) {
            sized_ = true;
            seen_xruns_ = xruns;
            AAudioStream_setBufferSizeInFrames(stream, burst * bursts_);
        } else if (xruns > seen_xruns_) {
            underruns_.fetch_add(static_cast<uint32_t>(xruns - seen_xruns_), std::memory_order_relaxed);
            seen_xruns_ = xruns;
            AAudioStream_setBufferSizeInFrames(stream, AAudioStream_getBufferSizeInFrames(stream) + burst);
        }
        period_us_.store(static_cast<uint32_t>(int64_t{burst} * 1'000'000 / kSampleRate), std::memory_order_relaxed);
        buffer_ms_.store(static_cast<uint32_t>(AAudioStream_getBufferSizeInFrames(stream) * 1000 / kSampleRate),
                         std::memory_order_relaxed);
        // Frame `heard` left the speaker at `heard_ns`; what was written since is still to be heard.
        int64_t heard = 0;
        int64_t heard_ns = 0;
        const int64_t written = AAudioStream_getFramesWritten(stream);
        int64_t queued_us = 0;
        if (AAudioStream_getTimestamp(stream, CLOCK_MONOTONIC, &heard, &heard_ns) == AAUDIO_OK) {
            timespec now{};
            clock_gettime(CLOCK_MONOTONIC, &now);
            const int64_t since_ns = int64_t{now.tv_sec} * 1'000'000'000 + now.tv_nsec - heard_ns;
            queued_us = (written - heard) * 1'000'000 / kSampleRate - since_ns / 1000;
        } else {
            queued_us = (written - AAudioStream_getFramesRead(stream)) * 1'000'000 / kSampleRate;
        }
        const auto queued = static_cast<uint32_t>(std::clamp<int64_t>(queued_us, 0, 1'000'000));
        queued_us_.store(queued, std::memory_order_relaxed);
        if (queued < queued_min_us_.load(std::memory_order_relaxed)) {
            queued_min_us_.store(queued, std::memory_order_relaxed);
        }
    }

    static constexpr uint32_t kNoQueuedMin = UINT32_MAX;
    PcmSource source_;
    RenderedSamplesObserver observer_;
    int32_t bursts_ = 4;
    bool sized_ = false;      // set before a stream starts, then the callback's
    int32_t seen_xruns_ = 0;  // the callback's
    std::atomic<uint32_t> underruns_{0};
    std::atomic<uint32_t> queued_us_{0};
    std::atomic<uint32_t> queued_min_us_{kNoQueuedMin};
    std::atomic<uint32_t> period_us_{0};
    std::atomic<uint32_t> buffer_ms_{0};
    OmniAAudioStream stream_;  // last: its callbacks run over everything above
};

}  // namespace omni_media

#endif  // __ANDROID__
