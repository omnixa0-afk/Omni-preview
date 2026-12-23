#pragma once

#include <algorithm>
#include <array>
#include <cstdint>
#include <deque>
#include <iterator>
#include <map>
#include <memory>
#include <optional>
#include <utility>
#include <vector>

#include "api/network_state_predictor.h"
#include "omni_webrtc_media_googcc_diagnostics.h"

// RFC 8888 can retract an initial loss, but LossBasedBweV2 cannot revise a
// closed observation. Learn the time between the two reports on this route.
//
// It also keeps an outage away from the estimator: a stretch in which nothing at all came through says
// that the path was gone, not that it is narrow. Congestion lets packets through at the rate the path
// has. Counted as loss, one second of silence stayed in the observation window for the next few and cut
// the rate again and again (docs/bugs/a-second-of-silence-cost-ten.md).
class OmniFeedbackLossHold {
public:
    void ProcessFeedback(webrtc::TransportPacketsFeedback& report)
    {
        const auto now = report.feedback_time;
        TakeOutagesOut(report.packet_feedbacks);
        std::erase_if(report.packet_feedbacks, [&](const webrtc::PacketResult& packet) {
            const auto sequence = packet.sent_packet.sequence_number;
            if (packet.IsReceived()) {
                if (auto gap = missing_.extract(sequence); !gap.empty()) {
                    const auto age = now - gap.mapped().first_report;
                    if (age >= webrtc::TimeDelta::Zero() && age <= kSampleAge) {
                        if (recoveries_.size() == kMaxSamples) {
                            recoveries_.pop_front();
                        }
                        recoveries_.emplace_back(now, age);
                    }
                }
                return false;
            }
            if (packet.reported_lost_for_the_first_time) {
                missing_.try_emplace(sequence, MissingPacket{now, now + kMinHold, packet});
            }
            return true;
        });
        AppendConfirmed(report);
    }

    void AppendConfirmed(webrtc::TransportPacketsFeedback& report)
    {
        const auto now = report.feedback_time;
        const auto hold = CurrentHold(now);
        const auto received_count = report.packet_feedbacks.size();
        for (auto it = missing_.begin(); it != missing_.end();) {
            auto& gap = it->second;
            if (gap.packet) {
                // A newer recovery can extend an open gap. Its deadline is
                // still measured from the first loss report.
                gap.confirm_at = std::max(gap.confirm_at, gap.first_report + hold);
                if (gap.confirm_at <= now) {
                    report.packet_feedbacks.push_back(*gap.packet);
                    gap.packet.reset();
                }
            }
            // Keep the first timestamp after release so a deeper recovery
            // can still inform the next packet's hold.
            it = now - gap.first_report > kSampleAge ? missing_.erase(it) : std::next(it);
        }
        if (received_count > 0 && report.packet_feedbacks.size() != received_count) {
            std::ranges::sort(report.packet_feedbacks, {}, [](const webrtc::PacketResult& packet) {
                return packet.sent_packet.sequence_number;
            });
        }
    }

    void Reset()
    {
        missing_.clear();
        recoveries_.clear();
    }

private:
    static constexpr auto kMinHold = webrtc::TimeDelta::Millis(50);
    static constexpr auto kMaxHold = webrtc::TimeDelta::Millis(150);
    static constexpr auto kFeedbackInterval = webrtc::TimeDelta::Millis(25);
    static constexpr auto kSampleAge = webrtc::TimeDelta::Seconds(2);
    static constexpr size_t kMaxSamples = 256;
    static constexpr auto kOutage = webrtc::TimeDelta::Millis(200);
    static constexpr std::ptrdiff_t kOutagePackets = 8;

    // The first packet through after an outage brings one report with all of the missing in a row.
    static void TakeOutagesOut(std::vector<webrtc::PacketResult>& packets)
    {
        const auto sequence = [](const webrtc::PacketResult& packet) { return packet.sent_packet.sequence_number; };
        if (!std::ranges::is_sorted(packets, {}, sequence)) {
            std::ranges::sort(packets, {}, sequence);
        }
        const auto missing = [](const webrtc::PacketResult& packet) {
            return !packet.IsReceived() && packet.reported_lost_for_the_first_time;
        };
        for (auto from = packets.begin(); (from = std::find_if(from, packets.end(), missing)) != packets.end();) {
            const auto to = std::find_if_not(from, packets.end(), missing);
            const bool outage = to - from >= kOutagePackets &&
                                std::prev(to)->sent_packet.send_time - from->sent_packet.send_time >= kOutage;
            from = outage ? packets.erase(from, to) : to;
        }
    }

    struct MissingPacket {
        webrtc::Timestamp first_report;
        webrtc::Timestamp confirm_at;
        std::optional<webrtc::PacketResult> packet;
    };

    // Deep reorder samples can keep the 150 ms cap active for up to 2 s.
    // Real loss can then reach LossBasedBweV2 up to 100 ms later than at the
    // 50 ms floor. Its observation window is at least 250 ms, and losses due
    // together are released in one batch with every loss accounted for.
    webrtc::TimeDelta CurrentHold(webrtc::Timestamp now)
    {
        while (!recoveries_.empty() && now - recoveries_.front().first > kSampleAge) {
            recoveries_.pop_front();
        }
        if (recoveries_.empty()) {
            return kMinHold;
        }
        std::array<webrtc::TimeDelta, kMaxSamples> latencies;
        std::ranges::transform(recoveries_, latencies.begin(), [](const auto& sample) {
            return sample.second;
        });
        const size_t index = (recoveries_.size() * 95 + 99) / 100 - 1;
        std::nth_element(latencies.begin(), latencies.begin() + index,
                         latencies.begin() + recoveries_.size());
        return std::clamp(latencies[index] + kFeedbackInterval, kMinHold, kMaxHold);
    }

    std::map<int64_t, MissingPacket> missing_;
    std::deque<std::pair<webrtc::Timestamp, webrtc::TimeDelta>> recoveries_;
};

// Whether the delay GoogCC's detector takes for congestion is a queue that stands, or a path that
// went silent for a moment (Wi-Fi, a mobile network) and handed over all it held. The detector looks at
// the slope of the delay, and both raise it. But a queue keeps every packet late, and after a silence
// the delay falls back to its floor at once. So an overuse passes only once the packets have kept
// coming late for a while; the silence itself does not count as such a while. Upstream's own place for
// this decision. docs/bugs/rate-collapsed-on-a-stalling-path.md has the measurements.
class OmniStandingQueue final : public webrtc::NetworkStatePredictor {
public:
    webrtc::BandwidthUsage Update(int64_t send_time_ms, int64_t arrival_time_ms,
                                  webrtc::BandwidthUsage detected) override
    {
        // The clocks of the two sides differ: only the distance from the floor means anything.
        const int64_t delay_ms = arrival_time_ms - send_time_ms;
        while (!floor_.empty() && floor_.back().second >= delay_ms) {
            floor_.pop_back();
        }
        floor_.emplace_back(arrival_time_ms, delay_ms);
        while (arrival_time_ms - floor_.front().first > kFloorWindowMs) {
            floor_.pop_front();
        }
        if (delay_ms <= floor_.front().second + kLateMs) {
            late_for_ms_ = 0;
        } else if (last_arrival_ms_) {
            late_for_ms_ += std::clamp<int64_t>(arrival_time_ms - *last_arrival_ms_, 0, kLongestGapMs);
        }
        last_arrival_ms_ = std::max(last_arrival_ms_.value_or(arrival_time_ms), arrival_time_ms);
        const bool overuse = detected == webrtc::BandwidthUsage::kBwOverusing;
        return overuse && late_for_ms_ < kStandingMs ? webrtc::BandwidthUsage::kBwNormal : detected;
    }

    bool PacketsAreOnTime() const { return late_for_ms_ == 0; }

    void Reset()
    {
        floor_.clear();
        last_arrival_ms_.reset();
        late_for_ms_ = 0;
    }

private:
    static constexpr int64_t kFloorWindowMs = 10'000;
    static constexpr int64_t kLateMs = 30;
    static constexpr int64_t kStandingMs = 200;
    static constexpr int64_t kLongestGapMs = 20;

    std::deque<std::pair<int64_t, int64_t>> floor_; // arrival, delay; the delays rise
    std::optional<int64_t> last_arrival_ms_;
    int64_t late_for_ms_ = 0;
};

// How fast the pacer lets a frame out against the target rate. Upstream's 1.1 spreads every frame over
// almost the whole gap to the next one, so on any path its last packet leaves some 30 ms after the first:
// a delay a remote-controlled computer is felt by. That spreading spares the queue of a narrow link. On a
// local path (a round trip of a few ms) the link is many times wider than the video, and the frame
// goes out in a quarter of the gap. Packets that start to come late take the old pace back at once.
class OmniFramePace {
public:
    static constexpr double kUpstream = 1.1;  // GoogCC's own, already in its pacer rate
    static constexpr double kLocal = 4.0;

    void OnRoundTrip(webrtc::TimeDelta round_trip)
    {
        const double ms = round_trip.ms<double>();
        round_trip_ms_ = round_trip_ms_ ? *round_trip_ms_ * 0.8 + ms * 0.2 : ms;
    }

    /// Every controller tick. Returns whether the pace changed.
    bool Update(webrtc::Timestamp now, bool packets_on_time)
    {
        if (!packets_on_time) {
            late_at_ = now;
        }
        const bool was_local = local_;
        const bool recently_late = late_at_ && now - *late_at_ < kAfterLate;
        // Two thresholds: Wi-Fi's round trip wanders.
        local_ = round_trip_ms_ && !recently_late && *round_trip_ms_ < (was_local ? 20.0 : 10.0);
        return local_ != was_local;
    }

    void Apply(webrtc::PacerConfig& pacer) const
    {
        if (local_ && pacer.data_window.IsFinite()) {
            pacer.data_window = pacer.data_window * (kLocal / kUpstream);
        }
    }

    void Reset() { *this = OmniFramePace(); }

private:
    static constexpr auto kAfterLate = webrtc::TimeDelta::Seconds(10);

    std::optional<double> round_trip_ms_;
    std::optional<webrtc::Timestamp> late_at_;
    bool local_ = false;
};

class OmniGoogCc : public webrtc::GoogCcNetworkController {
public:
    explicit OmniGoogCc(webrtc::NetworkControllerConfig config)
        : OmniGoogCc(std::move(config), std::make_unique<OmniStandingQueue>())
    {
    }

    webrtc::NetworkControlUpdate OnTransportPacketsFeedback(
        webrtc::TransportPacketsFeedback report) override
    {
        loss_hold_.ProcessFeedback(report);
        if (report.packet_feedbacks.empty()) {
            // GoogCC's empty-report return precedes its pushback accounting.
            webrtc::GoogCcStatePrinter::UpdateOutstandingData(*this, report.data_in_flight);
            return {};
        }
        return Paced(GoogCcNetworkController::OnTransportPacketsFeedback(std::move(report)));
    }

    webrtc::NetworkControlUpdate OnProcessInterval(webrtc::ProcessInterval msg) override
    {
        // A paused stream may not produce more feedback. Expire gaps on the
        // controller tick without making up receipt timing or in-flight data.
        webrtc::TransportPacketsFeedback expired;
        expired.feedback_time = msg.at_time;
        loss_hold_.AppendConfirmed(expired);
        if (!expired.packet_feedbacks.empty()) {
            webrtc::GoogCcStatePrinter::ApplyConfirmedLoss(*this, expired);
        }
        auto update = GoogCcNetworkController::OnProcessInterval(msg);
        ProbeForRecovery(msg.at_time, update);
        if (pace_.Update(msg.at_time, standing_queue_.PacketsAreOnTime()) && !update.pacer_config) {
            update.pacer_config = upstream_pacer_;  // the rate stays, only our share of it changed
        }
        return Paced(std::move(update));
    }

    webrtc::NetworkControlUpdate OnRoundTripTimeUpdate(webrtc::RoundTripTimeUpdate msg) override
    {
        if (!msg.smoothed) {
            pace_.OnRoundTrip(msg.round_trip_time);
        }
        return Paced(GoogCcNetworkController::OnRoundTripTimeUpdate(msg));
    }

    webrtc::NetworkControlUpdate OnSentPacket(webrtc::SentPacket msg) override
    {
        return Paced(GoogCcNetworkController::OnSentPacket(std::move(msg)));
    }

    webrtc::NetworkControlUpdate OnStreamsConfig(webrtc::StreamsConfig msg) override
    {
        return Paced(GoogCcNetworkController::OnStreamsConfig(std::move(msg)));
    }

    webrtc::NetworkControlUpdate OnTargetRateConstraints(webrtc::TargetRateConstraints msg) override
    {
        max_rate_ = msg.max_data_rate;
        return Paced(GoogCcNetworkController::OnTargetRateConstraints(std::move(msg)));
    }

    webrtc::NetworkControlUpdate OnNetworkRouteChange(webrtc::NetworkRouteChange change) override
    {
        loss_hold_.Reset();
        standing_queue_.Reset();
        max_rate_ = change.constraints.max_data_rate;
        next_probe_.reset();
        pace_.Reset();
        return Paced(GoogCcNetworkController::OnNetworkRouteChange(std::move(change)));
    }

private:
    // Upstream probes for more only when the application sends less than it may. A stream that takes
    // all it is given (a moving screen) climbs back by some 20 kbit/s a second: minutes to several
    // Mbit/s. So below the maximum it asks the path itself; while asking gains nothing, ever more rarely.
    static constexpr auto kProbeInterval = webrtc::TimeDelta::Seconds(5);
    static constexpr auto kMaxProbeInterval = webrtc::TimeDelta::Seconds(40);
    static constexpr int kProbeFactor = 2;
    // ProbeController numbers its own from 1.
    static constexpr int32_t kFirstProbeId = 1 << 20;

    OmniGoogCc(webrtc::NetworkControllerConfig config, std::unique_ptr<OmniStandingQueue> queue)
        // Braces: *queue is read before the move.
        : OmniGoogCc{config, *queue, webrtc::GoogCcConfig{.network_state_predictor = std::move(queue)}}
    {
    }

    // The base owns the queue: it goes with the controller.
    OmniGoogCc(const webrtc::NetworkControllerConfig& config, OmniStandingQueue& queue, webrtc::GoogCcConfig goog_cc)
        : GoogCcNetworkController(config, std::move(goog_cc)), standing_queue_(queue),
          max_rate_(config.constraints.max_data_rate)
    {
    }

    webrtc::NetworkControlUpdate Paced(webrtc::NetworkControlUpdate update)
    {
        if (update.pacer_config) {
            upstream_pacer_ = update.pacer_config;
            pace_.Apply(*update.pacer_config);
        }
        return update;
    }

    void ProbeForRecovery(webrtc::Timestamp now, webrtc::NetworkControlUpdate& update)
    {
        const auto sample = webrtc::GoogCcStatePrinter::Sample(*this, now);
        if (!max_rate_ || !max_rate_->IsFinite() || sample.in_alr || sample.ack_bps <= 0 ||
            sample.target_bps > max_rate_->bps() * 9 / 10) {
            next_probe_.reset();
            return;
        }
        if (!next_probe_) {
            next_probe_ = now + kProbeInterval;
            probe_interval_ = kProbeInterval;
            probed_from_bps_ = 0;
            return;
        }
        if (now < *next_probe_ || !standing_queue_.PacketsAreOnTime()) {
            return;
        }
        const bool same_rate = probed_from_bps_ > 0 && sample.target_bps < probed_from_bps_ * 115 / 100 &&
                               sample.target_bps > probed_from_bps_ * 70 / 100;
        probe_interval_ = same_rate ? std::min(probe_interval_ * 2, kMaxProbeInterval) : kProbeInterval;
        probed_from_bps_ = sample.target_bps;
        next_probe_ = now + probe_interval_;

        // The length and the spacing of kOmniFieldTrials' probes.
        webrtc::ProbeClusterConfig probe;
        probe.at_time = now;
        probe.target_data_rate =
            std::min(webrtc::DataRate::BitsPerSec(sample.target_bps * kProbeFactor), *max_rate_);
        probe.target_duration = webrtc::TimeDelta::Millis(100);
        probe.min_probe_delta = webrtc::TimeDelta::Millis(20);
        probe.target_probe_count = 5;
        probe.id = next_probe_id_++;
        update.probe_cluster_configs.push_back(probe);
    }

    OmniFeedbackLossHold loss_hold_;
    OmniStandingQueue& standing_queue_;
    OmniFramePace pace_;
    std::optional<webrtc::PacerConfig> upstream_pacer_;  // the last one, before pace_
    std::optional<webrtc::DataRate> max_rate_;
    std::optional<webrtc::Timestamp> next_probe_;
    webrtc::TimeDelta probe_interval_ = kProbeInterval;
    int64_t probed_from_bps_ = 0;
    int32_t next_probe_id_ = kFirstProbeId;
};
