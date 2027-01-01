#pragma once

#include <cstdint>

/// A rectangle in system coordinates: the primary monitor's corner is 0,0.
struct OmniScreenRect {
    int32_t left = 0;
    int32_t top = 0;
    int32_t width = 0;
    int32_t height = 0;
};

enum class OmniSharedFrame {
    kShow,
    kChooseAgain,  // the capturer took another monitor, or the frame is from before the monitor changed
    kMonitorGone,
};

/// Whether a captured frame is the shared monitor's. The capturer keeps a position in its list of
/// monitors, and the list is made anew when one is unplugged or a lid is closed: the same position is
/// then another monitor, which the person did not choose to show. `monitor` is where the chosen one is
/// NOW (empty: it is not there any more), so a change of its resolution does not end the share.
inline OmniSharedFrame JudgeSharedFrame(const OmniScreenRect& monitor, const OmniScreenRect& frame)
{
    if (monitor.width <= 0 || monitor.height <= 0) {
        return OmniSharedFrame::kMonitorGone;
    }
    const bool same = monitor.left == frame.left && monitor.top == frame.top && monitor.width == frame.width &&
        monitor.height == frame.height;
    return same ? OmniSharedFrame::kShow : OmniSharedFrame::kChooseAgain;
}
