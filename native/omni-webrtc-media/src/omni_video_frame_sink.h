#pragma once

// What every platform's video sink shares: the queue between a receive stream's decode queue and the
// tick that puts a picture on the screen, and its counts. The platform's sink adds the drawing
// (OmniVideoFrameSink in omni_native_video_frame.h and omni_android_video.h).

#include <algorithm>
#include <atomic>
#include <cmath>
#include <cstdint>
#include <memory>
#include <mutex>
#include <optional>

#include "api/video/video_frame.h"
#include "api/video/video_sink_interface.h"
#include "omni_low_latency_renderer.h"
#include "system_wrappers/include/clock.h"

namespace omni_media {

/// How old what the person sees and hears is: from its capture on the other computer to here, in ms,
/// smoothed over about a second. The sender's capture time comes in its RTCP sender reports and is
/// brought to this clock with half the round trip (webrtc::RemoteNtpTimeEstimator), so both ages of one
/// call carry the same error and their difference is how far the sound is from the picture.
class OmniPlayoutAge {
public:
    /// One writer. `ntp_capture_ms` <= 0: not known yet. `ahead_ms`: still to pass before it is heard.
    void Note(int64_t now_ntp_ms, int64_t ntp_capture_ms, int64_t ahead_ms)
    {
        if (ntp_capture_ms <= 0) {
            return;
        }
        const double age = static_cast<double>(now_ntp_ms + ahead_ms - ntp_capture_ms);
        // By time, not by count: 100 blocks of sound a second, 0 to 60 pictures.
        const double weight = noted_at_ms_ == 0 ? 1.0
            : 1.0 - std::exp(-static_cast<double>(std::max<int64_t>(now_ntp_ms - noted_at_ms_, 0)) / kSmoothMs);
        smoothed_ += (age - smoothed_) * weight;
        noted_at_ms_ = now_ntp_ms;
        age_ms_.store(static_cast<int64_t>(std::llround(smoothed_)), std::memory_order_relaxed);
        at_ms_.store(now_ntp_ms, std::memory_order_relaxed);
    }

    /// The age, unless nothing was noted within the last 2 s.
    std::optional<int64_t> Get(int64_t now_ntp_ms) const
    {
        const int64_t at = at_ms_.load(std::memory_order_relaxed);
        if (at == 0 || now_ntp_ms - at > 2'000) {
            return std::nullopt;
        }
        return age_ms_.load(std::memory_order_relaxed);
    }

private:
    static constexpr double kSmoothMs = 500.0;
    double smoothed_ = 0.0;      // writer
    int64_t noted_at_ms_ = 0;    // writer
    std::atomic<int64_t> age_ms_{0};
    std::atomic<int64_t> at_ms_{0};
};

struct OmniFrameSinkStats {
    std::atomic<uint64_t> received{0};
    /// Frames dropped unshown by the picker: a backlog it wore down.
    std::atomic<uint64_t> replaced_before_present{0};
    /// Frames that reached the sink within 8 ms of the previous one: closer than a 60 Hz tick, so
    /// one of the two is never shown. A decoder that hands pictures over in pairs shows here.
    std::atomic<uint64_t> close_arrivals{0};
    std::atomic<uint64_t> presented{0};
    std::atomic<uint64_t> native_presented{0};
    std::atomic<uint64_t> i420_presented{0};
    std::atomic<uint64_t> stale_device_frames{0};
    std::atomic<uint64_t> render_failures{0};
    /// From a frame's last packet to its arrival here, summed over the frames that carried packet
    /// times: the receiver's own delay (frame assembly, jitter buffer, lip sync, decode), with the
    /// network left out, so it reads the same between two machines whose clocks differ.
    std::atomic<uint64_t> packet_to_sink_us{0};
    std::atomic<uint64_t> packet_to_sink_frames{0};
};

class OmniVideoFrameQueue : public webrtc::VideoSinkInterface<webrtc::VideoFrame> {
public:
    /// `clock`: the Call's, the one its receive stream stamps packet arrival with. `most_waiting`:
    /// frames that may wait for a tick.
    OmniVideoFrameQueue(webrtc::Clock* clock, std::shared_ptr<OmniPlayoutAge> age, size_t most_waiting)
        : clock_(clock), age_(std::move(age)), picker_(most_waiting)
    {
    }

    /// Decode queue (VideoReceiveStream2 hands frames to Config::renderer there). Queues the frame
    /// for Chrome's low-latency picker: a shared screen is decoded as it arrives (playout delay 0/0,
    /// no pacing), and a path that hands packets over in bunches delivers two frames a few ms apart,
    /// inside one 60 Hz tick. Keeping only the newest lost one of each pair: through a TUN half the
    /// frames of a moving screen were never shown (live 2026-12-20, 215 of 453;
    /// docs/bugs/call-rate-crept-on-a-bunching-path.md). The picker shows them one per tick in order
    /// and wears a backlog down the way Chrome does.
    void OnFrame(const webrtc::VideoFrame& frame) override
    {
        stats_.received.fetch_add(1, std::memory_order_relaxed);
        if (clock_ != nullptr) {
            const int64_t now_us = clock_->TimeInMicroseconds();
            const int64_t previous_us = last_frame_us_.exchange(now_us, std::memory_order_relaxed);
            if (previous_us != 0 && now_us - previous_us < 8'000) {
                stats_.close_arrivals.fetch_add(1, std::memory_order_relaxed);
            }
            if (age_ != nullptr) {
                age_->Note(clock_->CurrentNtpInMilliseconds(), frame.ntp_time_ms(), 0);
            }
        }
        std::optional<webrtc::Timestamp> last_packet;
        for (const webrtc::RtpPacketInfo& packet : frame.packet_infos()) {
            if (packet.receive_time().IsFinite() && (!last_packet || packet.receive_time() > *last_packet)) {
                last_packet = packet.receive_time();
            }
        }
        if (last_packet && clock_ != nullptr) {
            const int64_t waited_us = (clock_->CurrentTime() - *last_packet).us();
            if (waited_us >= 0) {
                stats_.packet_to_sink_us.fetch_add(static_cast<uint64_t>(waited_us), std::memory_order_relaxed);
                stats_.packet_to_sink_frames.fetch_add(1, std::memory_order_relaxed);
            }
        }
        const std::optional<int32_t> composition_delay = frame.render_parameters().max_composition_delay_in_frames;
        size_t pushed_out = 0;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            pushed_out = picker_.Enqueue(frame, composition_delay);
        }
        if (pushed_out > 0) {
            stats_.replaced_before_present.fetch_add(pushed_out, std::memory_order_relaxed);
        }
    }

    /// Takes the newest frame without drawing it: for a session with no window (headless stands
    /// read the picture back). Any thread.
    std::optional<webrtc::VideoFrame> TakeLatest()
    {
        std::lock_guard<std::mutex> lock(mutex_);
        return picker_.TakeNewest();
    }

    const OmniFrameSinkStats& stats() const { return stats_; }

protected:
    /// The frame for this tick, if any. The presenting thread.
    std::optional<webrtc::VideoFrame> PickForTick()
    {
        std::optional<webrtc::VideoFrame> frame;
        size_t dropped = 0;
        {
            // The picker is clocked by the tick's number, not the wall clock. Chrome feeds it vsync
            // deadlines from the GPU; our tick is a Windows timer that wanders by several ms, and
            // a late tick read as "two frames due" dropped one: 7-8 % of a clean 30 fps stream in
            // the decode smoke, and 12 instead of 20 shown frames a second through a TUN (stand
            // 2026-12-20). Counted by number, every tick shows at most one frame, in order, and
            // the backlog rules still apply. A tick that does not come (no swapchain, hidden
            // window) lets frames pile up; past seven the picker keeps only the newest.
            const double tick_ms = static_cast<double>(++ticks_) * (1000.0 / 60.0);
            std::lock_guard<std::mutex> lock(mutex_);
            frame = picker_.Render(tick_ms, tick_ms + 1000.0 / 60.0, &dropped);
        }
        if (dropped > 0) {
            stats_.replaced_before_present.fetch_add(dropped, std::memory_order_relaxed);
        }
        return frame;
    }

    OmniFrameSinkStats stats_;

private:
    webrtc::Clock* const clock_;
    const std::shared_ptr<OmniPlayoutAge> age_;  // null on a stand; this sink is its writer
    std::mutex mutex_;
    OmniLowLatencyRenderer<webrtc::VideoFrame> picker_;  // mutex_
    uint64_t ticks_ = 0;                     // presenting thread: ticks that reached the picker
    std::atomic<int64_t> last_frame_us_{0};  // decode queue
};

}  // namespace omni_media
