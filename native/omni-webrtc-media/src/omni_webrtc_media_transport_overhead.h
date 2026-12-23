#pragma once

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <optional>

#include "api/sequence_checker.h"
#include "api/units/data_rate.h"
#include "call/rtp_transport_controller_send.h"
#include "rtc_base/network_route.h"

// Charge one short-header QUIC packet per RTP packet. Quinn can share the header
// across DATAGRAM frames. A packet number can take up to four bytes.
inline constexpr int OmniQuicRtpOverheadBytes(int ip_version)
{
    constexpr int kCallSeal = 12 + 16;
    constexpr int kMeshEnvelope = 42;
    constexpr int kQuicShortHeader = 1 + 8 + 4;
    constexpr int kQuicTag = 16;
    constexpr int kDatagramFrame = 1 + 2;
    constexpr int kUdpHeader = 8;
    if (ip_version == 0) {
        return 0;  // In-process RTP transport.
    }
    const int ip_header = ip_version == 4 ? 20 : 40;
    return kCallSeal + kMeshEnvelope + kQuicShortHeader + kQuicTag +
           kDatagramFrame + kUdpHeader + ip_header;
}

inline void ConfigureOmniRtpTransportOverhead(webrtc::RtpTransportControllerSend& controller,
                                              int overhead_bytes)
{
    // The overhead callback feeds the pacer and RTP sender. At 85a228f95fc2 the
    // feedback adapter's byte accounting takes its overhead from the route.
    webrtc::NetworkRoute route;
    route.connected = true;
    route.packet_overhead = overhead_bytes;
    controller.OnNetworkRouteChanged("omni-media", route);
    controller.OnTransportOverheadChanged(static_cast<size_t>(overhead_bytes));
}

inline webrtc::DataRate OmniRtpRateFromWireRate(webrtc::DataRate wire_rate,
                                               int rtp_packet_bytes, int overhead_bytes)
{
    // With RFC 8888 and no TWCC header extension, RtpVideoSender never takes
    // its transport-overhead deduction. Pass it a rate already expressed in RTP bytes.
    // RTP headers (~12–20 B, about 1.5%) remain in that budget.
    return webrtc::DataRate::BitsPerSec(
        wire_rate.bps() * rtp_packet_bytes / (rtp_packet_bytes + overhead_bytes));
}

// Used on the RTP queue. Call Record only for successfully sent original media.
class OmniRecentRtpPacketSize {
public:
    OmniRecentRtpPacketSize() { sequence_.Detach(); }

    void Record(size_t bytes, int64_t now_ms)
    {
        RTC_DCHECK_RUN_ON(&sequence_);
        RollWindow(now_ms);
        bytes_ += bytes;
        ++packets_;
    }

    int MeanBytes(int64_t now_ms, int max_packet_bytes)
    {
        RTC_DCHECK_RUN_ON(&sequence_);
        RollWindow(now_ms);
        return std::clamp(previous_mean_.value_or(max_packet_bytes), 12, max_packet_bytes);
    }

private:
    void RollWindow(int64_t now_ms) RTC_RUN_ON(sequence_)
    {
        if (now_ms < window_end_ms_) return;
        if (packets_ != 0) previous_mean_ = static_cast<int>(bytes_ / packets_);
        window_end_ms_ = now_ms + 1'000;
        bytes_ = 0;
        packets_ = 0;
    }

    webrtc::SequenceChecker sequence_;
    int64_t window_end_ms_ RTC_GUARDED_BY(sequence_) = 0;
    uint64_t bytes_ RTC_GUARDED_BY(sequence_) = 0;
    uint64_t packets_ RTC_GUARDED_BY(sequence_) = 0;
    std::optional<int> previous_mean_ RTC_GUARDED_BY(sequence_);
};
