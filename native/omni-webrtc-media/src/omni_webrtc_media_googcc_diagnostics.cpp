#include "omni_webrtc_media_googcc_diagnostics.h"

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)

#include <optional>
#include <type_traits>

#include "modules/congestion_controller/goog_cc/congestion_window_pushback_controller.h"
#include "modules/congestion_controller/goog_cc/loss_based_bwe_v2.h"

namespace webrtc {

// The event log exposes the aggregate loss target, but neither of these
// internal model inputs. Explicit instantiation can name private members.
// Keep this read-only and let changes to the pinned headers fail at build time.
namespace omni_loss_diagnostics {
struct BestEstimate {
    friend double Read(const LossBasedBweV2&, BestEstimate);
};
struct AverageReportedLoss {
    friend double Read(const LossBasedBweV2&, AverageReportedLoss);
};

template <typename Tag, auto Member>
struct MemberReader {
    friend double Read(const LossBasedBweV2& estimator, Tag)
    {
        if constexpr (std::is_same_v<Tag, BestEstimate>) {
            return (estimator.*Member).inherent_loss;
        } else {
            return estimator.*Member;
        }
    }
};

template struct MemberReader<BestEstimate, &LossBasedBweV2::current_best_estimate_>;
template struct MemberReader<AverageReportedLoss, &LossBasedBweV2::average_reported_loss_ratio_>;
} // namespace omni_loss_diagnostics

OmniGoogCcSample GoogCcStatePrinter::Sample(const GoogCcNetworkController& controller, Timestamp now)
{
    const auto& bwe = controller.bandwidth_estimation_;
    const auto& loss = *bwe.loss_based_bandwidth_estimator_v2_;
    const auto delay = controller.delay_based_bwe_->last_estimate();
    const auto acked = controller.acknowledged_bitrate_estimator_->bitrate();
    const auto current = controller.GetNetworkState(now);
    OmniGoogCcSample sample;
    sample.at_ms = now.ms();
    sample.delay_bps = delay.bps_or(-1);
    sample.delay_state = static_cast<int>(controller.delay_based_bwe_->last_state());
    sample.loss_v2_ready = loss.IsReady() ? 1 : 0;
    if (loss.IsEnabled()) {
        using namespace omni_loss_diagnostics;
        sample.inherent_loss = Read(loss, BestEstimate{});
        sample.reported_loss = Read(loss, AverageReportedLoss{});
    }
    if (sample.loss_v2_ready) {
        const auto result = loss.GetLossBasedResult();
        sample.loss_v2_state = static_cast<int>(result.state);
        sample.loss_v2_bps = result.bandwidth_estimate.bps_or(-1);
    }
    sample.ack_bps = acked ? acked->bps_or(-1) : -1;
    sample.pre_pushback_bps = controller.last_loss_based_target_rate_.bps_or(-1);
    const auto pushback = current.target_rate->target_rate.bps_or(-1);
    sample.target_bps = controller.rate_control_settings_.UseCongestionWindowDropFrameOnly()
        ? sample.pre_pushback_bps : pushback;
    if (pushback >= 0 && sample.pre_pushback_bps > 0) {
        sample.cwnd_reduce_ratio = 1.0 - static_cast<double>(pushback) / sample.pre_pushback_bps;
    }
    sample.cwnd_bytes = current.congestion_window ? current.congestion_window->bytes_or(-1) : -1;
    sample.pacing_bps = current.pacer_config->data_rate().bps_or(-1);
    const auto& backoff = bwe.rtt_backoff_;
    if (backoff.last_propagation_rtt_update_.IsFinite()) {
        sample.feedback_age_ms = (now - backoff.last_propagation_rtt_update_).ms();
        sample.propagation_rtt_ms = backoff.last_propagation_rtt_.ms_or(-1);
    }
    sample.in_alr = controller.alr_detector_.GetApplicationLimitedRegionStartTime().has_value();
    if (sample.target_bps < sample.pre_pushback_bps) {
        sample.limiter = "pushback";
    } else if (bwe.IsRttAboveLimit()) {
        sample.limiter = "rtt";
    } else if (sample.target_bps <= bwe.GetMinBitrate()) {
        sample.limiter = sample.loss_v2_bps == sample.target_bps && sample.loss_v2_state == 2
            ? "loss_v2/floor" : "floor";
    } else if (sample.target_bps == bwe.max_bitrate_configured_.bps_or(-1)) {
        sample.limiter = "max";
    } else if (sample.target_bps == delay.bps_or(-1)) {
        sample.limiter = "delay";
    } else if (sample.target_bps == sample.loss_v2_bps && bwe.LossBasedBandwidthEstimatorV2ReadyForUse()) {
        sample.limiter = "loss_v2";
    } else {
        sample.limiter = "sender_estimate";
    }
    return sample;
}

void GoogCcStatePrinter::UpdateOutstandingData(GoogCcNetworkController& controller, DataSize in_flight)
{
    if (controller.congestion_window_pushback_controller_) {
        controller.congestion_window_pushback_controller_->UpdateOutstandingData(in_flight.bytes());
    }
}

void GoogCcStatePrinter::ApplyConfirmedLoss(GoogCcNetworkController& controller,
                                           const TransportPacketsFeedback& report)
{
    const bool in_alr = controller.alr_detector_.GetApplicationLimitedRegionStartTime().has_value();
    controller.bandwidth_estimation_.UpdateLossBasedEstimator(
        report, controller.delay_based_bwe_->last_state(), std::nullopt, in_alr);
}
} // namespace webrtc

#endif
