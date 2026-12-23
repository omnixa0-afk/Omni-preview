// Port of Chromium's LowLatencyVideoRendererAlgorithm
// (third_party/blink/renderer/modules/mediastream/low_latency_video_renderer_algorithm.cc), the
// frame picker Chrome uses for WebRTC video that is shown as it arrives (playout delay min 0). Logic
// kept as upstream; Chrome's histograms are left out, its counters kept. Templated on the frame
// type so the smoke tests can drive it without a decoder. One change: the hard queue cap (Chrome's
// kMaxPostDecodeQueueSize, 7) is the owner's, and Enqueue keeps to it too. Chrome warns that a long
// queue runs the hardware decoder out of buffers; ours has four, and a sink whose ticks stop (no
// window) would otherwise hold them all.
//
// Copyright 2020 The Chromium Authors
//
// Redistribution and use in source and binary forms, with or without
// modification, are permitted provided that the following conditions are
// met:
//
//    * Redistributions of source code must retain the above copyright
// notice, this list of conditions and the following disclaimer.
//    * Redistributions in binary form must reproduce the above
// copyright notice, this list of conditions and the following disclaimer
// in the documentation and/or other materials provided with the
// distribution.
//    * Neither the name of Google LLC nor the names of its
// contributors may be used to endorse or promote products derived from
// this software without specific prior written permission.
//
// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
// "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
// LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
// A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
// OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
// SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
// LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
// DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
// THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
// (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
// OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
#pragma once

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <deque>
#include <optional>
#include <utility>

namespace omni_media {

/// Picks the frame for each display tick. Frames are shown in the order they arrive, one per tick of
/// a 60 Hz display; a backlog is worn down by dropping one extra frame after ten ticks that each had
/// a newer frame waiting, and a backlog over the stream's allowed composition delay switches to
/// drain mode (two frames per tick, every second one dropped) until at most one waits. More than
/// `max_queue` waiting at a tick: all but the newest are dropped at once; a frame that would make
/// more than `max_queue` wait pushes the oldest out.
///
/// Not thread-safe: the owner serialises Enqueue and Render.
template <typename Frame>
class OmniLowLatencyRenderer {
public:
    struct Stats {
        uint64_t total_frames = 0;
        uint64_t dropped_frames = 0;
        uint64_t enter_drain_mode = 0;
        uint64_t reduce_steady_state = 0;
        uint64_t max_size_drop_queue = 0;
    };

    explicit OmniLowLatencyRenderer(size_t max_queue = 7) : max_queue_(std::max<size_t>(max_queue, 1)) {}

    /// `max_composition_delay_in_frames`: what the stream allows for this frame (libwebrtc sends it
    /// with frames whose playout delay is min 0 and max > 0); none → Chrome's default of 6.
    /// Returns how many waiting frames it pushed out (0 or 1).
    size_t Enqueue(Frame frame, std::optional<int> max_composition_delay_in_frames)
    {
        queue_.push_back(Entry{std::move(frame), max_composition_delay_in_frames});
        ++stats_.total_frames;
        if (queue_.size() > max_queue_) {
            queue_.pop_front();
            ++stats_.dropped_frames;
            return 1;
        }
        return 0;
    }

    /// The tick [deadline_min_ms, deadline_max_ms]. Returns the frame to show if a new one was
    /// selected this tick (the previous one is kept on screen otherwise); `dropped` gets how many
    /// frames were dropped unshown in this call.
    std::optional<Frame> Render(double deadline_min_ms, double deadline_max_ms, size_t* dropped)
    {
        if (dropped != nullptr) {
            *dropped = 0;
        }
        double fractional_frames_to_render = 1.0;
        double vsync_error_allowed = 0.0;
        if (last_render_deadline_min_ms_) {
            const double elapsed_ms = deadline_min_ms - *last_render_deadline_min_ms_;
            fractional_frames_to_render = elapsed_ms / kFrameDurationMs + unrendered_fractional_frames_;
            const double render_time_length_ms = deadline_max_ms - deadline_min_ms;
            vsync_error_allowed = kVsyncBoundaryErrorRate * (render_time_length_ms / kFrameDurationMs);
        }
        double adjusted_fractional_frames_to_render = fractional_frames_to_render + vsync_error_allowed;
        size_t number_of_frames_to_render =
            DetermineModeAndNumberOfFramesToRender(adjusted_fractional_frames_to_render);
        if (mode_ == Mode::kDrain) {
            fractional_frames_to_render *= 2.0;
            adjusted_fractional_frames_to_render *= 2.0;
            number_of_frames_to_render = static_cast<size_t>(adjusted_fractional_frames_to_render);
        } else if (ReduceSteadyStateQueue(number_of_frames_to_render)) {
            ++fractional_frames_to_render;
            ++number_of_frames_to_render;
            ++stats_.reduce_steady_state;
        }
        number_of_frames_to_render = std::min<size_t>(number_of_frames_to_render, queue_.size() + 1);
        for (size_t i = 1; i < number_of_frames_to_render; ++i) {
            queue_.pop_front();
            if (dropped != nullptr) {
                ++(*dropped);
            }
        }
        std::optional<Frame> selected;
        if (number_of_frames_to_render > 0) {
            if (queue_.empty()) {
                // Nothing new: the next frame that comes is shown on the next tick.
                last_render_deadline_min_ms_.reset();
            } else {
                selected = std::move(queue_.front().frame);
                queue_.pop_front();
                last_render_deadline_min_ms_ = deadline_min_ms;
            }
            unrendered_fractional_frames_ =
                fractional_frames_to_render >= static_cast<double>(number_of_frames_to_render)
                    ? fractional_frames_to_render - static_cast<double>(number_of_frames_to_render)
                    : 0.0;
            stats_.dropped_frames += number_of_frames_to_render - 1;
        }
        return selected;
    }

    /// Takes the newest frame and forgets the rest (a session with no window reads pictures back).
    std::optional<Frame> TakeNewest()
    {
        std::optional<Frame> frame;
        if (!queue_.empty()) {
            frame = std::move(queue_.back().frame);
        }
        Reset();
        return frame;
    }

    void Reset()
    {
        queue_.clear();
        last_render_deadline_min_ms_.reset();
        mode_ = Mode::kNormal;
        unrendered_fractional_frames_ = 0.0;
        consecutive_frames_with_back_up_ = 0;
    }

    size_t frames_queued() const { return queue_.size(); }
    const Stats& stats() const { return stats_; }

private:
    // Chrome's constants: the display is taken as 60 Hz (upstream TODO crbug.com/1138888), ten
    // ticks of back-up before the steady-state drop, 5 % vsync jitter.
    static constexpr double kFrameDurationMs = 1000.0 / 60.0;
    static constexpr uint16_t kReduceSteadyThreshold = 10;
    static constexpr double kVsyncBoundaryErrorRate = 0.05;
    static constexpr int kDefaultMaxCompositionDelayInFrames = 6;

    enum class Mode { kNormal, kDrain };

    struct Entry {
        Frame frame;
        std::optional<int> max_composition_delay_in_frames;
    };

    size_t DetermineModeAndNumberOfFramesToRender(double fractional_frames_to_render)
    {
        size_t number_of_frames_to_render = static_cast<size_t>(fractional_frames_to_render);
        if (number_of_frames_to_render < queue_.size()) {
            if (queue_.size() > max_queue_) {
                number_of_frames_to_render = queue_.size();
                mode_ = Mode::kNormal;
                ++stats_.max_size_drop_queue;
            } else {
                const int max_remaining_queue_length =
                    queue_.back().max_composition_delay_in_frames.value_or(kDefaultMaxCompositionDelayInFrames);
                if (max_remaining_queue_length <
                    static_cast<int>(queue_.size() - number_of_frames_to_render + 1)) {
                    mode_ = Mode::kDrain;
                    ++stats_.enter_drain_mode;
                }
            }
        } else if (mode_ == Mode::kDrain) {
            mode_ = Mode::kNormal;
        }
        return number_of_frames_to_render;
    }

    bool ReduceSteadyStateQueue(size_t number_of_frames_to_render)
    {
        bool reduce = false;
        if (number_of_frames_to_render > 0) {
            if (queue_.size() >= number_of_frames_to_render + 1) {
                if (++consecutive_frames_with_back_up_ > kReduceSteadyThreshold) {
                    reduce = true;
                    consecutive_frames_with_back_up_ = 0;
                }
            } else {
                consecutive_frames_with_back_up_ = 0;
            }
        }
        return reduce;
    }

    const size_t max_queue_;
    std::deque<Entry> queue_;
    std::optional<double> last_render_deadline_min_ms_;
    double unrendered_fractional_frames_ = 0.0;
    Mode mode_ = Mode::kNormal;
    uint16_t consecutive_frames_with_back_up_ = 0;
    Stats stats_;
};

}  // namespace omni_media
