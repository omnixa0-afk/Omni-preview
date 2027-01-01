// Screen capture for a shared monitor through libwebrtc's desktop capturer: DXGI Desktop Duplication,
// GDI behind it, the cursor drawn in (docs/decisions/remote-access-for-contacts.md, "Захват экрана") —
// or, while the peer controls this screen, sent apart from the picture (docs/decisions/remote-cursor.md).
//
// WHY NOT WINDOWS GRAPHICS CAPTURE FOR A MONITOR. On a PC whose monitor reads as off ("Off Line" in
// Win32_DesktopMonitor), with the desktop still composed, WGC delivered 3 frames in 90 s of a window
// redrawing at 30 fps, while Desktop Duplication on the same machine at the same time gave 113 frames
// in 3 s (stand 2026-12-13). Unattended remote control is used exactly when nobody sits at the
// computer, and the monitor is often off then. This is also upstream's default for a screen
// (DesktopCapturer::CreateRawScreenCapturer: DirectX, GDI as the fallback; WGC only behind
// allow_wgc_screen_capturer) and what RustDesk uses. A window share stays on WGC in the shell.

#include "omni_webrtc_media.h"
#include "omni_shared_monitor.h"

#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)

#include <chrono>
#include <windows.h>

#include <algorithm>
#include <atomic>
#include <cstdint>
#include <cstring>
#include <cwchar>
#include <future>
#include <memory>
#include <mutex>
#include <optional>
#include <sstream>
#include <string>
#include <thread>

#include "modules/desktop_capture/desktop_and_cursor_composer.h"
#include "modules/desktop_capture/desktop_capture_options.h"
#include "modules/desktop_capture/desktop_capturer.h"
#include "modules/desktop_capture/desktop_frame.h"
#include "modules/desktop_capture/mouse_cursor.h"
#include "modules/desktop_capture/mouse_cursor_monitor.h"
#include "modules/desktop_capture/win/screen_capture_utils.h"

namespace {

bool CopyText(const std::string& text, char* buffer, size_t buffer_len, size_t* required_len)
{
    if (required_len != nullptr) {
        *required_len = text.size() + 1;
    }
    if (buffer == nullptr || buffer_len == 0) {
        return false;
    }
    const size_t n = std::min(text.size(), buffer_len - 1);
    std::memcpy(buffer, text.data(), n);
    buffer[n] = '\0';
    return n == text.size();
}

/// One shared monitor, captured on a thread of its own: the desktop capturer is single-threaded
/// (made, started and asked for frames on one thread). The cursor is watched by our own monitor on the
/// same thread, before each frame: drawn into the frame by the composer, or — with a cursor sink —
/// handed to the sink and kept out of the frame.
class OmniScreenCapture final : private webrtc::DesktopCapturer::Callback,
                                private webrtc::MouseCursorMonitor::Callback {
public:
    /// A still screen is delivered again at this interval, as the WGC source does: the receiver
    /// gets a picture promptly after loss, and the encoder keeps its rate. A still cursor's position
    /// goes to the sink again at the same interval: one lost position is made up for.
    static constexpr int64_t kRepeatIntervalMs = 500;
    /// How long the shared monitor may be missing before the share ends: a change of mode or a dock
    /// takes it away for a moment.
    static constexpr int64_t kMonitorGoneMs = 3'000;
    /// The full question "where is the monitor" takes over half a millisecond. It is asked again when what
    /// Windows answers at once has changed, and at this interval in any case.
    static constexpr int64_t kMonitorAskedAgainMs = 1'000;

    struct CursorSink {
        OmniWebRtcMediaScreenCursorShapeFn on_shape = nullptr;
        OmniWebRtcMediaScreenCursorPositionFn on_position = nullptr;
        void* context = nullptr;
    };

    OmniScreenCapture(webrtc::DesktopRect monitor, int fps, OmniWebRtcMediaScreenFrameFn on_frame,
                      OmniWebRtcMediaScreenErrorFn on_error, void* context)
        : monitor_(monitor), fps_(std::clamp(fps, 1, 60)), on_frame_(on_frame), on_error_(on_error), context_(context)
    {
    }

    ~OmniScreenCapture() { Stop(); }

    /// Returns once the capturer is up (or could not be): an empty string, or why not.
    std::string Start()
    {
        std::promise<std::string> started;
        std::future<std::string> result = started.get_future();
        thread_ = std::thread([this, &started] { Run(started); });
        std::string error = result.get();
        if (!error.empty()) {
            thread_.join();
        }
        return error;
    }

    /// No callback runs after this returns.
    void Stop()
    {
        stopping_.store(true, std::memory_order_relaxed);
        if (thread_.joinable()) {
            thread_.join();
        }
    }

    /// Any thread. Takes effect before the next frame; no callback of the old sink runs after this
    /// returns (the capture thread calls the sink under the same lock — so a sink must not call this).
    void SetCursorSink(CursorSink sink)
    {
        std::lock_guard<std::mutex> lock(cursor_sink_lock_);
        cursor_sink_ = sink;
        cursor_sink_changed_ = true;
    }

    std::string StatsJson() const
    {
        std::ostringstream json;
        json << R"({"capturer":")" << capturer_name_.load(std::memory_order_relaxed) << '"'
             << R"(,"captures":)" << captures_.load(std::memory_order_relaxed)
             << R"(,"changed":)" << changed_.load(std::memory_order_relaxed)
             << R"(,"repeats":)" << repeats_.load(std::memory_order_relaxed)
             << R"(,"temporary_errors":)" << temporary_errors_.load(std::memory_order_relaxed)
             << R"(,"other_monitor":)" << other_monitor_.load(std::memory_order_relaxed)
             << R"(,"capture_us_max":)" << capture_us_max_.load(std::memory_order_relaxed)
             << R"(,"capture_us_total":)" << capture_us_total_.load(std::memory_order_relaxed)
             << R"(,"deliver_us_max":)" << deliver_us_max_.load(std::memory_order_relaxed)
             << R"(,"deliver_us_total":)" << deliver_us_total_.load(std::memory_order_relaxed)
             << R"(,"cursor_apart":)" << (cursor_apart_.load(std::memory_order_relaxed) ? 1 : 0)
             << R"(,"cursor_shapes":)" << cursor_shapes_.load(std::memory_order_relaxed)
             << R"(,"cursor_positions":)" << cursor_positions_.load(std::memory_order_relaxed) << '}';
        return json.str();
    }

private:
    void Run(std::promise<std::string>& started)
    {
        webrtc::DesktopCaptureOptions options = webrtc::DesktopCaptureOptions::CreateDefault();
        options.set_allow_directx_capturer(true);
        std::unique_ptr<webrtc::DesktopCapturer> screen = webrtc::DesktopCapturer::CreateScreenCapturer(options);
        if (!screen) {
            started.set_value("no screen capturer");
            return;
        }
        // The screen whose rectangle is the shared monitor's (both in virtual-desktop coordinates).
        webrtc::DesktopCapturer::SourceList screens;
        std::optional<webrtc::DesktopCapturer::SourceId> chosen;
        if (webrtc::GetScreenList(&screens)) {
            for (const webrtc::DesktopCapturer::Source& source : screens) {
                if (webrtc::GetScreenRect(source.id, std::nullopt).equals(monitor_)) {
                    chosen = source.id;
                    break;
                }
            }
        }
        if (!chosen.has_value() || !webrtc::IsScreenValid(*chosen, &device_key_) || !screen->SelectSource(*chosen)) {
            std::ostringstream error;
            error << "no screen at " << monitor_.left() << ',' << monitor_.top() << ' ' << monitor_.width() << 'x'
                  << monitor_.height();
            started.set_value(error.str());
            return;
        }
        chosen_ = *chosen;
        // The composer draws only what we hand it: with a cursor sink it gets no cursor at all.
        composer_ = webrtc::DesktopAndCursorComposer::CreateWithoutMouseCursorMonitor(std::move(screen));
        composer_->Start(this);
        cursor_monitor_ = webrtc::MouseCursorMonitor::Create(options);
        if (cursor_monitor_) {
            cursor_monitor_->Init(this, webrtc::MouseCursorMonitor::SHAPE_AND_POSITION);
        }

        // A high-resolution waitable timer: the system timer steps by ~15.6 ms, and a sleep to the
        // next 33 ms tick would land on 31 or 47.
        HANDLE timer = CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
        if (timer == nullptr) {
            timer = CreateWaitableTimerW(nullptr, FALSE, nullptr);
        }
        started.set_value(std::string());

        const int64_t period_us = 1'000'000 / fps_;
        LARGE_INTEGER frequency{};
        QueryPerformanceFrequency(&frequency);
        const auto now_us = [&] {
            LARGE_INTEGER counter{};
            QueryPerformanceCounter(&counter);
            // Split, so the product does not overflow after days of uptime.
            const int64_t ticks = counter.QuadPart;
            const int64_t per_second = frequency.QuadPart;
            return ticks / per_second * 1'000'000 + ticks % per_second * 1'000'000 / per_second;
        };
        int64_t next_us = now_us();
        int64_t gone_since_us = -1;
        while (!stopping_.load(std::memory_order_relaxed)) {
            const int64_t began_us = now_us();
            result_ = webrtc::DesktopCapturer::Result::ERROR_TEMPORARY;
            round_deliver_us_ = 0;
            CaptureCursor();
            composer_->CaptureFrame();
            // The capture alone: handing the frame on (the callback converts and encodes) is timed apart.
            const int64_t took_us = now_us() - began_us - round_deliver_us_;
            captures_.fetch_add(1, std::memory_order_relaxed);
            capture_us_total_.fetch_add(took_us, std::memory_order_relaxed);
            if (took_us > capture_us_max_.load(std::memory_order_relaxed)) {
                capture_us_max_.store(took_us, std::memory_order_relaxed);
            }
            if (result_ == webrtc::DesktopCapturer::Result::ERROR_PERMANENT) {
                if (on_error_ != nullptr) {
                    on_error_(context_, "screen capture failed");
                }
                break;
            }
            // Temporary errors come while the secure desktop is up (lock screen, UAC) or the mode
            // changes; the capturer re-creates its duplication itself. They are counted, not reported:
            // the share goes on and resumes with the desktop. A monitor that is not there any more reads
            // as one too, and is told apart by asking for it.
            const bool gone = result_ == webrtc::DesktopCapturer::Result::SUCCESS
                ? judged_ == OmniSharedFrame::kMonitorGone
                : MonitorNow().is_empty();
            if (!gone) {
                gone_since_us = -1;
            } else if (gone_since_us < 0) {
                gone_since_us = now_us();
            } else if (now_us() - gone_since_us > kMonitorGoneMs * 1000) {
                if (on_error_ != nullptr) {
                    on_error_(context_, "the shared monitor is gone");
                }
                break;
            }

            next_us += period_us;
            const int64_t after_us = now_us();
            if (next_us < after_us) {
                next_us = after_us;  // late: no catching up with a burst
            }
            if (timer != nullptr) {
                LARGE_INTEGER due{};
                due.QuadPart = -(next_us - after_us) * 10;  // relative, 100 ns units
                if (due.QuadPart < 0 && SetWaitableTimer(timer, &due, 0, nullptr, nullptr, FALSE)) {
                    WaitForSingleObject(timer, INFINITE);
                }
            } else {
                Sleep(static_cast<DWORD>((next_us - after_us) / 1000));
            }
        }
        if (timer != nullptr) {
            CloseHandle(timer);
        }
        cursor_monitor_.reset();
        composer_.reset();
    }

    /// What tells at once whether the monitors are still as they were at the last full question.
    struct Displays {
        HMONITOR monitor = nullptr;
        MONITORINFOEXW info{};
        webrtc::DesktopRect desktop;
        int count = 0;
        int64_t asked_ms = 0;
    };

    static bool ReadDisplays(Displays& displays)
    {
        displays.info = {};
        displays.info.cbSize = sizeof(displays.info);
        displays.desktop = webrtc::GetFullscreenRect();
        displays.count = GetSystemMetrics(SM_CMONITORS);
        return displays.monitor != nullptr && GetMonitorInfoW(displays.monitor, &displays.info);
    }

    /// Capture thread. Where the shared monitor is now, empty when it is not there.
    webrtc::DesktopRect MonitorNow()
    {
        const int64_t now_ms = static_cast<int64_t>(GetTickCount64());
        Displays displays;
        displays.monitor = asked_.monitor;
        if (!asked_rect_.is_empty() && now_ms - asked_.asked_ms < kMonitorAskedAgainMs && ReadDisplays(displays) &&
            displays.count == asked_.count && displays.desktop.equals(asked_.desktop) &&
            std::wcscmp(displays.info.szDevice, asked_.info.szDevice) == 0 &&
            EqualRect(&displays.info.rcMonitor, &asked_.info.rcMonitor)) {
            return asked_rect_;
        }
        // Read before the question: a change in between shows on the next frame.
        if (!webrtc::GetHmonitorFromDeviceIndex(chosen_, &displays.monitor)) {
            displays.monitor = nullptr;
        }
        const bool known = ReadDisplays(displays);
        displays.asked_ms = now_ms;
        const webrtc::DesktopRect rect = AskMonitor();
        asked_ = displays;
        asked_rect_ = known ? rect : webrtc::DesktopRect();
        return rect;
    }

    webrtc::DesktopRect AskMonitor()
    {
        other_monitors_seen_ = other_monitors_seen_ || GetSystemMetrics(SM_CMONITORS) > 1;
        webrtc::DesktopRect now = webrtc::GetScreenRect(chosen_, device_key_);
        // The only monitor there was, and Windows put another in its place (one switched off leaves a
        // stand-in): the whole desktop is on it, and the whole desktop is what is shared.
        webrtc::DesktopCapturer::SourceList screens;
        if (now.is_empty() && !other_monitors_seen_ && webrtc::GetScreenList(&screens) && screens.size() == 1 &&
            webrtc::IsScreenValid(screens[0].id, &device_key_)) {
            chosen_ = screens[0].id;
            (void)composer_->SelectSource(chosen_);
            now = webrtc::GetScreenRect(chosen_, device_key_);
        }
        return now;
    }

    /// Capture thread. Applies a new sink, then asks the monitor for shape and position: they come
    /// back through OnMouseCursor / OnMouseCursorPosition below, still on this thread.
    void CaptureCursor()
    {
        if (!cursor_monitor_) {
            return;
        }
        std::lock_guard<std::mutex> lock(cursor_sink_lock_);
        if (cursor_sink_changed_) {
            cursor_sink_changed_ = false;
            const bool apart = cursor_sink_.on_shape != nullptr || cursor_sink_.on_position != nullptr;
            cursor_apart_.store(apart, std::memory_order_relaxed);
            // The composer owns what it is given; null stops it drawing (and repaints where it drew).
            composer_->OnMouseCursor(!apart && shape_ ? webrtc::MouseCursor::CopyOf(*shape_) : nullptr);
            if (apart && shape_) {
                DeliverShape();  // a new sink gets the current shape at once
            }
            last_position_ms_ = 0;  // and the position on this round
        }
        // The cursor monitor reports positions from the top-left corner of the whole desktop; the
        // monitor's rectangle is in system coordinates (the primary monitor at 0,0). Read every round:
        // a monitor added on the left moves the desktop's corner.
        desktop_origin_ = webrtc::GetFullscreenRect().top_left();
        cursor_monitor_->Capture();
    }

    // MouseCursorMonitor::Callback, capture thread, cursor_sink_lock_ held (inside Capture()).
    void OnMouseCursor(webrtc::MouseCursor* cursor) override
    {
        shape_.reset(cursor);
        if (cursor_apart_.load(std::memory_order_relaxed)) {
            DeliverShape();
        } else {
            composer_->OnMouseCursor(webrtc::MouseCursor::CopyOf(*shape_));
        }
    }

    void OnMouseCursorPosition(const webrtc::DesktopVector& position) override
    {
        if (!cursor_apart_.load(std::memory_order_relaxed)) {
            composer_->OnMouseCursorPosition(position);
            return;
        }
        if (cursor_sink_.on_position == nullptr) {
            return;
        }
        const webrtc::DesktopVector in_system = position.add(desktop_origin_);
        const webrtc::DesktopVector on_monitor = in_system.subtract(monitor_.top_left());
        const bool inside = monitor_.Contains(in_system);
        const int64_t now_ms = static_cast<int64_t>(GetTickCount64());
        const bool moved = !on_monitor.equals(last_position_) || inside != last_inside_;
        if (!moved && last_position_ms_ != 0 && now_ms - last_position_ms_ < kRepeatIntervalMs) {
            return;
        }
        last_position_ = on_monitor;
        last_inside_ = inside;
        last_position_ms_ = now_ms;
        cursor_positions_.fetch_add(1, std::memory_order_relaxed);
        cursor_sink_.on_position(cursor_sink_.context, on_monitor.x(), on_monitor.y(), inside ? 1 : 0);
    }

    void DeliverShape()
    {
        const webrtc::DesktopFrame* image = shape_ ? shape_->image() : nullptr;
        if (cursor_sink_.on_shape == nullptr || image == nullptr || image->size().is_empty()) {
            return;
        }
        cursor_shapes_.fetch_add(1, std::memory_order_relaxed);
        cursor_sink_.on_shape(cursor_sink_.context, image->data(), image->size().width(), image->size().height(),
                              image->stride(), shape_->hotspot().x(), shape_->hotspot().y());
    }

    void OnCaptureResult(webrtc::DesktopCapturer::Result result, std::unique_ptr<webrtc::DesktopFrame> frame) override
    {
        result_ = result;
        if (result != webrtc::DesktopCapturer::Result::SUCCESS || !frame) {
            if (result == webrtc::DesktopCapturer::Result::ERROR_TEMPORARY) {
                temporary_errors_.fetch_add(1, std::memory_order_relaxed);
            }
            return;
        }
        // A frame's corner is counted from the corner of the whole desktop.
        const webrtc::DesktopRect now = MonitorNow();
        const webrtc::DesktopVector corner = frame->top_left().add(webrtc::GetFullscreenRect().top_left());
        judged_ = JudgeSharedFrame({now.left(), now.top(), now.width(), now.height()},
                                   {corner.x(), corner.y(), frame->size().width(), frame->size().height()});
        if (judged_ != OmniSharedFrame::kShow) {
            other_monitor_.fetch_add(1, std::memory_order_relaxed);
            if (judged_ == OmniSharedFrame::kChooseAgain) {
                (void)composer_->SelectSource(chosen_);
            }
            return;
        }
        monitor_ = now;
        capturer_name_.store(frame->capturer_id() == webrtc::DesktopCapturerId::kScreenCapturerWinDirectx ? "dxgi"
                                 : frame->capturer_id() == webrtc::DesktopCapturerId::kScreenCapturerWinGdi ? "gdi"
                                                                                                             : "other",
                             std::memory_order_relaxed);
        const int64_t now_ms = static_cast<int64_t>(GetTickCount64());
        // The composer marks the cursor's area as updated when the cursor moves.
        const bool changed = !frame->updated_region().is_empty() || !delivered_once_;
        if (!changed && now_ms - last_delivery_ms_ < kRepeatIntervalMs) {
            return;
        }
        (changed ? changed_ : repeats_).fetch_add(1, std::memory_order_relaxed);
        delivered_once_ = true;
        last_delivery_ms_ = now_ms;
        if (on_frame_ != nullptr) {
            const auto began = std::chrono::steady_clock::now();
            on_frame_(context_, frame->data(), monitor_.left(), monitor_.top(), frame->size().width(),
                      frame->size().height(), frame->stride(), changed ? 1 : 0);
            round_deliver_us_ =
                std::chrono::duration_cast<std::chrono::microseconds>(std::chrono::steady_clock::now() - began).count();
            deliver_us_total_.fetch_add(round_deliver_us_, std::memory_order_relaxed);
            if (round_deliver_us_ > deliver_us_max_.load(std::memory_order_relaxed)) {
                deliver_us_max_.store(round_deliver_us_, std::memory_order_relaxed);
            }
        }
    }

    webrtc::DesktopRect monitor_;  // the capture thread's, once it runs
    const int fps_;
    const OmniWebRtcMediaScreenFrameFn on_frame_;
    const OmniWebRtcMediaScreenErrorFn on_error_;
    void* const context_;
    std::thread thread_;
    std::atomic<bool> stopping_{false};
    // Capture thread only.
    webrtc::DesktopCapturer::SourceId chosen_ = 0;
    std::wstring device_key_;  // tells the chosen monitor from another at the same place in the list
    bool other_monitors_seen_ = false;
    Displays asked_;
    webrtc::DesktopRect asked_rect_;  // empty: ask in full
    OmniSharedFrame judged_ = OmniSharedFrame::kShow;
    std::unique_ptr<webrtc::DesktopAndCursorComposer> composer_;
    std::unique_ptr<webrtc::MouseCursorMonitor> cursor_monitor_;
    std::unique_ptr<webrtc::MouseCursor> shape_;
    webrtc::DesktopVector desktop_origin_;
    webrtc::DesktopVector last_position_;
    bool last_inside_ = false;
    int64_t last_position_ms_ = 0;
    webrtc::DesktopCapturer::Result result_ = webrtc::DesktopCapturer::Result::ERROR_TEMPORARY;
    bool delivered_once_ = false;
    int64_t last_delivery_ms_ = 0;
    // Any thread.
    std::atomic<const char*> capturer_name_{"none"};
    std::atomic<uint64_t> captures_{0};
    std::atomic<uint64_t> changed_{0};
    std::atomic<uint64_t> repeats_{0};
    std::atomic<uint64_t> temporary_errors_{0};
    std::atomic<uint64_t> other_monitor_{0};  // frames not shown: not the shared monitor's
    std::atomic<int64_t> capture_us_max_{0};
    std::atomic<int64_t> capture_us_total_{0};
    std::atomic<int64_t> deliver_us_max_{0};
    std::atomic<int64_t> deliver_us_total_{0};
    int64_t round_deliver_us_ = 0;  // capture thread only
    std::atomic<bool> cursor_apart_{false};
    std::atomic<uint64_t> cursor_shapes_{0};
    std::atomic<uint64_t> cursor_positions_{0};
    // Set from any thread, read by the capture thread; the sink is called under it.
    std::mutex cursor_sink_lock_;
    CursorSink cursor_sink_;
    bool cursor_sink_changed_ = false;
};

}  // namespace

struct OmniWebRtcMediaScreenCapture {
    std::unique_ptr<OmniScreenCapture> impl;
};

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_screen_capture_start(
    int32_t left, int32_t top, int32_t width, int32_t height, int32_t fps, OmniWebRtcMediaScreenFrameFn on_frame,
    OmniWebRtcMediaScreenErrorFn on_error, void* context, OmniWebRtcMediaScreenCapture** out_capture,
    char* error_buffer, size_t error_buffer_len, size_t* required_error_len)
{
    if (out_capture == nullptr || on_frame == nullptr || width <= 0 || height <= 0) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    *out_capture = nullptr;
    auto capture = std::make_unique<OmniScreenCapture>(webrtc::DesktopRect::MakeXYWH(left, top, width, height), fps,
                                                       on_frame, on_error, context);
    const std::string error = capture->Start();
    if (!error.empty()) {
        (void)CopyText(error, error_buffer, error_buffer_len, required_error_len);
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    (void)CopyText(std::string(), error_buffer, error_buffer_len, required_error_len);
    *out_capture = new OmniWebRtcMediaScreenCapture{std::move(capture)};
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

extern "C" void omni_webrtc_media_screen_capture_stop(OmniWebRtcMediaScreenCapture* capture)
{
    delete capture;  // joins the capture thread
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_screen_capture_set_cursor_sink(
    OmniWebRtcMediaScreenCapture* capture, OmniWebRtcMediaScreenCursorShapeFn on_shape,
    OmniWebRtcMediaScreenCursorPositionFn on_position, void* context)
{
    if (capture == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    capture->impl->SetCursorSink({on_shape, on_position, context});
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_screen_capture_stats(
    OmniWebRtcMediaScreenCapture* capture, char* json_buffer, size_t json_buffer_len, size_t* required_len)
{
    if (capture == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    return CopyText(capture->impl->StatsJson(), json_buffer, json_buffer_len, required_len)
        ? OMNI_WEBRTC_MEDIA_STATUS_OK
        : OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL;
}

#else

struct OmniWebRtcMediaScreenCapture {};

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_screen_capture_start(
    int32_t, int32_t, int32_t, int32_t, int32_t, OmniWebRtcMediaScreenFrameFn, OmniWebRtcMediaScreenErrorFn, void*,
    OmniWebRtcMediaScreenCapture** out_capture, char*, size_t, size_t* required_error_len)
{
    if (out_capture != nullptr) {
        *out_capture = nullptr;
    }
    if (required_error_len != nullptr) {
        *required_error_len = 0;
    }
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
}

extern "C" void omni_webrtc_media_screen_capture_stop(OmniWebRtcMediaScreenCapture*) {}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_screen_capture_set_cursor_sink(
    OmniWebRtcMediaScreenCapture*, OmniWebRtcMediaScreenCursorShapeFn, OmniWebRtcMediaScreenCursorPositionFn, void*)
{
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_screen_capture_stats(
    OmniWebRtcMediaScreenCapture*, char*, size_t, size_t*)
{
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
}

#endif
