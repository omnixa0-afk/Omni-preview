#pragma once

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)

#include <cstdint>

#include "api/transport/network_types.h"
#include "api/units/data_size.h"
#include "api/units/timestamp.h"
#include "modules/congestion_controller/goog_cc/goog_cc_network_control.h"

namespace webrtc {

struct OmniGoogCcSample {
    int64_t at_ms = -1;
    int64_t delay_bps = -1;
    int delay_state = -1;
    int64_t loss_v2_bps = -1;
    int loss_v2_state = -1;
    int loss_v2_ready = 0;
    double inherent_loss = -1;
    double reported_loss = -1;
    int64_t ack_bps = -1;
    int64_t pre_pushback_bps = -1;
    int64_t target_bps = -1;
    double cwnd_reduce_ratio = 0;
    int64_t cwnd_bytes = -1;
    int64_t pacer_queue_bytes = -1;
    int64_t pacer_queue_ms = -1;
    int64_t pacing_bps = -1;
    int64_t feedback_age_ms = -1;
    int64_t propagation_rtt_ms = -1;
    bool in_alr = false;
    const char* limiter = "unavailable";
};

// Uses the pinned GoogCC and SendSideBandwidthEstimation friend declarations.
class GoogCcStatePrinter {
public:
    static OmniGoogCcSample Sample(const GoogCcNetworkController& controller, Timestamp now);
    static void UpdateOutstandingData(GoogCcNetworkController& controller, DataSize in_flight);
    static void ApplyConfirmedLoss(GoogCcNetworkController& controller,
                                   const TransportPacketsFeedback& report);
};
} // namespace webrtc

#endif
