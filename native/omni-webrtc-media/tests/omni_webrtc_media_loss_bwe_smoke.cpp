#include "../src/omni_webrtc_media_field_trials.h"
#include "../src/omni_webrtc_media_googcc.h"
#include "../src/omni_webrtc_media_googcc_diagnostics.h"
#include "../src/omni_webrtc_media_transport_overhead.h"

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <deque>
#include <iomanip>
#include <iostream>
#include <map>
#include <utility>
#include <vector>

#include "api/call/transport.h"
#include "api/environment/environment_factory.h"
#include "api/field_trials.h"
#include "api/video/encoded_image.h"
#include "call/rtp_transport_controller_send.h"
#include "call/rtp_video_sender_interface.h"
#include "modules/congestion_controller/rtp/transport_feedback_adapter.h"
#include "modules/pacing/task_queue_paced_sender.h"
#include "modules/remote_bitrate_estimator/congestion_control_feedback_generator.h"
#include "modules/rtp_rtcp/source/rtcp_packet/common_header.h"
#include "modules/rtp_rtcp/source/rtcp_packet/congestion_control_feedback.h"
#include "modules/rtp_rtcp/source/rtp_packet.h"
#include "modules/video_coding/fec_controller_default.h"
#include "rtc_base/buffer.h"
#include "rtc_base/logging.h"
#include "rtc_base/time_utils.h"
#include "system_wrappers/include/clock.h"
#include "test/time_controller/simulated_time_controller.h"

namespace {
using namespace webrtc;
constexpr auto kTarget = DataRate::KilobitsPerSec(1500);
constexpr auto kFloor = DataRate::KilobitsPerSec(150);

bool TransportOverheadChargesPacerAndFeedback()
{
    constexpr int kOverhead = OmniQuicRtpOverheadBytes(4);
    constexpr int kRateBps = 1'500'000;
    static_assert(kOverhead == 130 && OmniQuicRtpOverheadBytes(6) == 150);

    struct RecordingGoogCc final : GoogCcNetworkController {
        RecordingGoogCc(NetworkControllerConfig config, int64_t& sent_bytes)
            : GoogCcNetworkController(std::move(config), GoogCcConfig{}), sent_bytes(sent_bytes) {}
        NetworkControlUpdate OnSentPacket(SentPacket packet) override
        {
            sent_bytes += packet.size.bytes();
            return GoogCcNetworkController::OnSentPacket(packet);
        }
        int64_t& sent_bytes;
    };
    struct RecordingFactory final : NetworkControllerFactoryInterface {
        std::unique_ptr<NetworkControllerInterface> Create(NetworkControllerConfig config) override
        {
            return std::make_unique<RecordingGoogCc>(std::move(config), sent_bytes);
        }
        TimeDelta GetProcessInterval() const override { return TimeDelta::Millis(25); }
        int64_t sent_bytes = 0;
    } factory;
    struct TargetObserver final : TargetTransferRateObserver {
        void OnTargetTransferRate(TargetTransferRate) override {}
    } observer;

    GlobalSimulatedTimeController time(Timestamp::Seconds(1000));
    FieldTrials trials(kOmniFieldTrials);
    const auto env = CreateEnvironment(&trials, time.GetClock(), time.CreateTaskQueueFactory());
    RtpTransportControllerSend controller(RtpTransportConfig{
        .env = env,
        .bitrate_config = {.min_bitrate_bps = kRateBps,
                           .start_bitrate_bps = kRateBps,
                           .max_bitrate_bps = kRateBps},
        .network_controller_factory = &factory,
    });
    struct RecordingTransport final : Transport {
        bool SendRtp(std::span<const uint8_t> bytes, const PacketOptions& options) override
        {
            RtpPacket packet;
            if (!packet.Parse(bytes)) {
                return false;
            }
            if (options.is_media) {
                ++packets;
                rtp_bytes += packet.size();
                payload_bytes += packet.payload_size();
            }
            controller->OnSentPacket(SentPacketInfo(options.packet_id, clock->TimeInMilliseconds()));
            return true;
        }
        bool SendRtcp(std::span<const uint8_t>, const PacketOptions&) override { return true; }
        RtpTransportControllerSend* controller = nullptr;
        Clock* clock = nullptr;
        int64_t packets = 0;
        int64_t rtp_bytes = 0;
        int64_t payload_bytes = 0;
    } transport;
    transport.controller = &controller;
    transport.clock = time.GetClock();

    RtpConfig rtp;
    rtp.ssrcs = {1};
    rtp.payload_name = "generic";
    rtp.payload_type = 96;
    rtp.max_packet_size = 1000;
    auto* sender = controller.CreateRtpVideoSender({}, {}, rtp, 1000, &transport, {},
        std::make_unique<FecControllerDefault>(env), {}, nullptr);
    controller.SetPreferredRtcpCcAckType(RtcpFeedbackType::CCFB);
    ConfigureOmniRtpTransportOverhead(controller, kOverhead);
    controller.RegisterTargetTransferRateObserver(&observer);
    controller.OnNetworkAvailability(true);
    controller.EnsureStarted();

    // Hold a packetized frame at the pacer, then let it reach the send feedback adapter.
    sender->SetSending(true);
    auto* pacer = static_cast<TaskQueuePacedSender*>(controller.packet_sender());
    time.GetMainThread()->PostTask([pacer] { pacer->Pause(); });
    time.AdvanceTime(TimeDelta::Zero());
    EncodedImage image;
    image.SetRtpTimestamp(1);
    image.capture_time_ms_ = env.clock().TimeInMilliseconds();
    image.set_frame_type(VideoFrameType::kVideoFrameKey);
    const std::vector<uint8_t> payload(3000, 0x42);
    image.SetEncodedData(EncodedImageBuffer::Create(payload.data(), payload.size()));
    const bool encoded = sender->OnEncodedImage(image, nullptr).error == EncodedImageCallback::Result::OK;
    time.AdvanceTime(TimeDelta::Millis(10));
    int64_t queue_bytes = -1;
    time.GetMainThread()->PostTask([&] {
        queue_bytes = pacer->QueueSizeData().bytes();
        pacer->Resume();
    });
    time.AdvanceTime(TimeDelta::Millis(250));

    std::cout << "Transport overhead: pacer=" << queue_bytes << " B, BWE sent="
              << factory.sent_bytes << " B\n";
    const bool passed = encoded && transport.packets > 1 &&
        queue_bytes == transport.payload_bytes + transport.packets * kOverhead &&
        factory.sent_bytes == transport.rtp_bytes + transport.packets * kOverhead;
    sender->SetSending(false);
    controller.DestroyRtpVideoSender(sender);
    return passed;
}

webrtc::LossBasedBweV2::Result EstimateWithLoss(int drop_every, webrtc::DataRate acked)
{
    webrtc::FieldTrials trials(kOmniFieldTrials);
    webrtc::LossBasedBweV2 estimator(&trials);
    estimator.SetMinMaxBitrate(kFloor, webrtc::DataRate::KilobitsPerSec(8000));
    estimator.SetAcknowledgedBitrate(acked);

    constexpr int kPacketsPerObservation = 80;
    for (int observation = 0; observation < 20; ++observation) {
        std::vector<webrtc::PacketResult> feedback;
        feedback.reserve(kPacketsPerObservation);
        for (int i = 0; i < kPacketsPerObservation; ++i) {
            const int sequence = observation * kPacketsPerObservation + i;
            auto& packet = feedback.emplace_back();
            packet.sent_packet.sequence_number = sequence;
            packet.sent_packet.send_time = webrtc::Timestamp::Millis(1000 + sequence * 4);
            packet.sent_packet.size = webrtc::DataSize::Bytes(1000);
            if ((sequence + 1) % drop_every != 0) {
                packet.receive_time = packet.sent_packet.send_time + webrtc::TimeDelta::Millis(30);
            }
        }
        estimator.UpdateBandwidthEstimate(feedback, kTarget, false);
    }
    return estimator.GetLossBasedResult();
}

enum class Path { kClean, kReordered, kLightLoss, kPolicer, kDeepReorder, kDeepReorderWithLoss };

bool FeedbackKeepsLossBasedTargetWhenPacketsArriveLate()
{
    constexpr auto kFeedbackTarget = DataRate::KilobitsPerSec(4500);
    bool passed = true;
    for (const auto& [path, label] : {
             std::pair{Path::kClean, "clean"}, std::pair{Path::kReordered, "reordered"},
             std::pair{Path::kLightLoss, "light loss"}, std::pair{Path::kPolicer, "policer"},
             std::pair{Path::kDeepReorder, "deep reorder"},
             std::pair{Path::kDeepReorderWithLoss, "deep reorder + loss"}}) {
        SimulatedClock clock(Timestamp::Millis(1000));
        FieldTrials trials(kOmniFieldTrials);
        const auto env = CreateEnvironment(&clock, &trials);
        NetworkControllerConfig config(env);
        config.constraints.at_time = clock.CurrentTime();
        config.constraints.starting_rate = kFeedbackTarget;
        config.constraints.min_data_rate = kFloor;
        config.constraints.max_data_rate = kFeedbackTarget;
        OmniGoogCc controller(config);
        TransportFeedbackAdapter adapter;
        constexpr uint32_t kSsrc = 1;
        constexpr int kPackets = 3100;
        int raw_missing = 0;
        int raw_recoveries = 0;
        const bool deep = path == Path::kDeepReorder || path == Path::kDeepReorderWithLoss;
        const auto one_way = TimeDelta::Millis(deep ? 125 : 75);
        double peak_modeled_loss = 0;
        int64_t min_target_bps = kFeedbackTarget.bps();
        bool parsed = true;
        OmniFeedbackLossHold loss_audit;
        std::map<int64_t, int> confirmed_losses;
        const auto audit_losses = [&](const TransportPacketsFeedback& report) {
            for (const auto& packet : report.packet_feedbacks) {
                if (!packet.IsReceived()) {
                    ++confirmed_losses[packet.sent_packet.sequence_number];
                }
            }
        };
        std::multimap<Timestamp, Buffer> reverse_path;
        CongestionControlFeedbackGenerator generator(env, [&](auto packets) {
            for (const auto& packet : packets) {
                reverse_path.emplace(clock.CurrentTime() + one_way, packet->Build());
            }
        });

        std::multimap<int, int> arrivals;
        for (int ms = 0; ms <= kPackets * 2 + 400; ++ms) {
            if (ms % 2 == 0 && ms / 2 < kPackets) {
                const int sequence = ms / 2;
                RtpPacketToSend packet(nullptr);
                packet.SetSsrc(kSsrc);
                packet.SetSequenceNumber(static_cast<uint16_t>(sequence));
                packet.SetPayloadSize(1125 - packet.headers_size());
                packet.set_transport_sequence_number(sequence);
                packet.set_packet_type(RtpPacketMediaType::kVideo);
                adapter.AddPacket(packet, PacedPacketInfo{}, 0, clock.CurrentTime());
                const auto sent = adapter.ProcessSentPacket(
                    SentPacketInfo(sequence, clock.TimeInMilliseconds()));
                if (!sent) {
                    return false;
                }
                (void)controller.OnSentPacket(*sent);
                const bool dropped = ((path == Path::kLightLoss || path == Path::kDeepReorderWithLoss)
                                      && sequence % 40 == 1) ||
                                     (path == Path::kPolicer && sequence % 4 == 1);
                if (!dropped) {
                    // Repeat a burst near the 250 ms loss-observation boundary.
                    const int position = (sequence + (deep ? 45 : 10)) % 125;
                    const bool late = (deep || path == Path::kReordered) &&
                                      position < (deep ? 31 : 19) && position % (deep ? 13 : 9) != 0;
                    arrivals.emplace(ms + one_way.ms<int>() + (late ? (deep ? 100 : 38) : 0),
                                     sequence);
                }
            }
            while (!arrivals.empty() && arrivals.begin()->first == ms) {
                RtpPacketReceived packet;
                packet.SetSsrc(kSsrc);
                packet.SetSequenceNumber(static_cast<uint16_t>(arrivals.begin()->second));
                packet.SetMarker(true);
                packet.set_arrival_time(clock.CurrentTime());
                generator.OnReceivedPacket(packet);
                (void)generator.Process(clock.CurrentTime());
                arrivals.erase(arrivals.begin());
            }
            while (!reverse_path.empty() && reverse_path.begin()->first == clock.CurrentTime()) {
                auto datagram = reverse_path.extract(reverse_path.begin());
                const auto& bytes = datagram.mapped();
                rtcp::CommonHeader header;
                rtcp::CongestionControlFeedback feedback;
                if (!header.Parse(bytes.data(), bytes.size()) || !feedback.Parse(header)) {
                    parsed = false;
                    continue;
                }
                auto report = adapter.ProcessCongestionControlFeedback(feedback, clock.CurrentTime());
                if (!report) {
                    continue;
                }
                for (const auto& result : report->packet_feedbacks) {
                    raw_missing += result.reported_lost_for_the_first_time;
                    raw_recoveries += result.reported_recovered_for_the_first_time;
                }
                if (path == Path::kDeepReorderWithLoss) {
                    auto audited = *report;
                    loss_audit.ProcessFeedback(audited);
                    audit_losses(audited);
                }
                (void)controller.OnTransportPacketsFeedback(*report);
                const auto sample = GoogCcStatePrinter::Sample(controller, clock.CurrentTime());
                if (sample.loss_v2_ready) {
                    peak_modeled_loss = std::max(peak_modeled_loss, sample.reported_loss);
                    min_target_bps = std::min(min_target_bps, sample.target_bps);
                }
            }
            if (ms % 25 == 0) {
                ProcessInterval interval;
                interval.at_time = clock.CurrentTime();
                if (path == Path::kDeepReorderWithLoss) {
                    TransportPacketsFeedback expired;
                    expired.feedback_time = interval.at_time;
                    loss_audit.AppendConfirmed(expired);
                    audit_losses(expired);
                }
                (void)controller.OnProcessInterval(interval);
            }
            clock.AdvanceTime(TimeDelta::Millis(1));
        }
        const auto sample = GoogCcStatePrinter::Sample(controller, clock.CurrentTime());
        std::cout << std::fixed << std::setprecision(2)
                  << label << ": raw missing=" << raw_missing << " recovered=" << raw_recoveries
                  << ", LossBasedBweV2 state=" << sample.loss_v2_state
                  << " reported=" << sample.reported_loss * 100 << "% (peak "
                  << peak_modeled_loss * 100 << "%) inherent=" << sample.inherent_loss * 100
                  << "%, acked=" << sample.ack_bps / 1000 << " kbit/s, target="
                  << sample.target_bps / 1000 << " kbit/s (min " << min_target_bps / 1000 << ")\n";
        passed &= parsed && sample.loss_v2_ready;
        if (path == Path::kReordered) {
            passed &= raw_missing > 0 && raw_recoveries == raw_missing &&
                      peak_modeled_loss < 0.005 && min_target_bps >= kFeedbackTarget.bps() * 0.97;
        } else if (deep) {
            const int dropped = path == Path::kDeepReorder ? 0 : 78;
            passed &= raw_recoveries > 0 && raw_missing - raw_recoveries == dropped &&
                      std::abs(sample.reported_loss - static_cast<double>(dropped) / kPackets) < 0.005;
            if (dropped > 0) {
                int counted = 0;
                int duplicates = 0;
                for (const auto& [sequence, count] : confirmed_losses) {
                    counted += sequence % 40 == 1 && count == 1;
                    duplicates += count > 1;
                }
                std::cout << "Mixed loss accounting: " << counted << '/' << dropped
                          << " real gaps counted once, " << duplicates << " duplicate losses\n";
                passed &= counted == dropped && duplicates == 0;
            }
        } else if (path == Path::kPolicer) {
            passed &= sample.reported_loss > 0.20 && sample.target_bps < kFeedbackTarget.bps() * 0.9 &&
                      sample.loss_v2_state == static_cast<int>(LossBasedState::kDecreasing);
        } else {
            passed &= sample.reported_loss < 0.035 && sample.target_bps >= kFeedbackTarget.bps() * 0.95;
        }
    }
    return passed;
}

bool LossHoldReleasesOnceAndResetsOnRouteChange()
{
    OmniFeedbackLossHold hold;
    const auto start = Timestamp::Millis(1000);
    const auto make_report = [&](int ms) {
        TransportPacketsFeedback report;
        report.feedback_time = start + TimeDelta::Millis(ms);
        return report;
    };
    const auto report_packet = [&](int ms, int sequence, bool received, bool first_loss = true) {
        auto report = make_report(ms);
        auto& packet = report.packet_feedbacks.emplace_back();
        packet.sent_packet.sequence_number = sequence;
        packet.sent_packet.send_time = start;
        if (received) {
            packet.receive_time = report.feedback_time;
        } else {
            packet.reported_lost_for_the_first_time = first_loss;
        }
        hold.ProcessFeedback(report);
        return report.packet_feedbacks;
    };
    const auto expire = [&](int ms) {
        auto report = make_report(ms);
        hold.AppendConfirmed(report);
        return report.packet_feedbacks;
    };
    const auto confirms = [](const std::vector<PacketResult>& packets, int sequence) {
        return packets.size() == 1 && !packets.front().IsReceived() &&
               packets.front().sent_packet.sequence_number == sequence;
    };
    bool passed = report_packet(0, 1, false).empty();
    passed &= expire(49).empty();
    passed &= confirms(expire(50), 1);
    passed &= report_packet(51, 1, false, false).empty();
    passed &= expire(52).empty();

    // A 100 ms correction arrives after the initial hold and still teaches
    // the next gap a 125 ms deadline. Mix one correction with a real loss.
    const auto late_receipt = report_packet(100, 1, true);
    passed &= late_receipt.size() == 1 && late_receipt.front().IsReceived();
    passed &= report_packet(110, 2, false).empty();
    passed &= report_packet(111, 3, false).empty();
    const auto correction = report_packet(211, 3, true);
    passed &= correction.size() == 1 && correction.front().IsReceived();
    passed &= expire(234).empty();
    passed &= confirms(expire(235), 2);
    passed &= report_packet(236, 2, false, false).empty();

    passed &= report_packet(250, 4, false).empty();
    passed &= confirms(expire(375), 4);
    const auto deep_receipt = report_packet(450, 4, true);
    passed &= deep_receipt.size() == 1 && deep_receipt.front().IsReceived();
    passed &= report_packet(460, 5, false).empty();
    passed &= expire(609).empty();
    passed &= confirms(expire(610), 5);

    passed &= report_packet(620, 6, false).empty();
    hold.Reset(); // Called by OmniGoogCc::OnNetworkRouteChange.
    passed &= report_packet(630, 7, false).empty();
    passed &= expire(679).empty();
    passed &= confirms(expire(680), 7);
    passed &= expire(800).empty();
    std::cout << "Loss hold floor, late learning, single release, cap and route reset: "
              << (passed ? "pass" : "FAIL") << '\n';
    return passed;
}

bool LossHoldReleasesPolicerBurstAtCapAfterDeepReordering()
{
    OmniFeedbackLossHold hold;
    const auto start = Timestamp::Millis(1000);
    TransportPacketsFeedback initial;
    initial.feedback_time = start;
    auto& missing = initial.packet_feedbacks.emplace_back();
    missing.sent_packet.sequence_number = 0;
    missing.reported_lost_for_the_first_time = true;
    hold.ProcessFeedback(initial);

    TransportPacketsFeedback correction;
    correction.feedback_time = start + TimeDelta::Millis(130);
    auto& reordered = correction.packet_feedbacks.emplace_back();
    reordered.sent_packet.sequence_number = 0;
    reordered.receive_time = correction.feedback_time;
    hold.ProcessFeedback(correction);

    // Reordering ends and the policer drops every fourth packet in the burst.
    TransportPacketsFeedback burst;
    burst.feedback_time = start + TimeDelta::Millis(140);
    for (int sequence = 1; sequence <= 16; ++sequence) {
        auto& packet = burst.packet_feedbacks.emplace_back();
        packet.sent_packet.sequence_number = sequence;
        if (sequence % 4 == 0) {
            packet.reported_lost_for_the_first_time = true;
        } else {
            packet.receive_time = burst.feedback_time;
        }
    }
    hold.ProcessFeedback(burst);
    bool passed = burst.packet_feedbacks.size() == 12 &&
                  std::ranges::all_of(burst.packet_feedbacks, &PacketResult::IsReceived);

    TransportPacketsFeedback expired;
    expired.feedback_time = burst.feedback_time + TimeDelta::Millis(149);
    hold.AppendConfirmed(expired);
    passed &= expired.packet_feedbacks.empty();
    expired.packet_feedbacks.clear();
    expired.feedback_time += TimeDelta::Millis(1);
    hold.AppendConfirmed(expired);
    std::vector<int64_t> confirmed;
    for (const auto& packet : expired.packet_feedbacks) {
        passed &= !packet.IsReceived();
        confirmed.push_back(packet.sent_packet.sequence_number);
    }
    passed &= confirmed == std::vector<int64_t>{4, 8, 12, 16};
    expired.packet_feedbacks.clear();
    expired.feedback_time += TimeDelta::Millis(1);
    hold.AppendConfirmed(expired);
    passed &= expired.packet_feedbacks.empty();
    std::cout << "Policer burst after deep reorder: " << confirmed.size()
              << "/4 real losses released at 150 ms: " << (passed ? "pass" : "FAIL") << '\n';
    return passed;
}

bool HeldOnlyFeedbackUpdatesOutstandingData()
{
    const auto start = Timestamp::Millis(1000);
    SimulatedClock clock(start);
    FieldTrials trials("WebRTC-CongestionWindow/QueueSize:350,MinBitrate:30000,InitWin:1000,DropFrame:false/");
    const auto env = CreateEnvironment(&clock, &trials);
    NetworkControllerConfig config(env);
    config.constraints.at_time = start;
    config.constraints.starting_rate = kTarget;
    config.constraints.min_data_rate = kFloor;
    OmniGoogCc controller(config);
    ProcessInterval interval;
    interval.at_time = start;
    (void)controller.OnProcessInterval(interval);
    SentPacket sent;
    sent.send_time = start + TimeDelta::Millis(1);
    sent.sequence_number = 1;
    sent.size = DataSize::Bytes(1000);
    sent.data_in_flight = DataSize::Bytes(4000);
    (void)controller.OnSentPacket(sent);
    const auto before = controller.GetNetworkState(sent.send_time).target_rate->target_rate;

    TransportPacketsFeedback report;
    report.feedback_time = start + TimeDelta::Millis(2);
    report.data_in_flight = DataSize::Zero();
    auto& gap = report.packet_feedbacks.emplace_back();
    gap.sent_packet = sent;
    gap.reported_lost_for_the_first_time = true;
    (void)controller.OnTransportPacketsFeedback(report);
    interval.at_time = start + TimeDelta::Millis(25);
    (void)controller.OnProcessInterval(interval);
    const auto after = controller.GetNetworkState(interval.at_time).target_rate->target_rate;
    std::cout << "Held-only feedback pushback target: " << before.kbps() << " -> " << after.kbps()
              << " kbit/s\n";
    return before < kTarget && after == kTarget;
}

/// The path a call has over Wi-Fi or a mobile network, against the regulator alone, in simulated time:
/// a sender that takes all it is given, a bottleneck with a queue, and moments of silence after which the
/// path hands over all it held. Measured live (docs/bugs/rate-collapsed-on-a-stalling-path.md): the
/// silences are there at 0.1 Mbit/s too, so they say nothing about congestion.
struct PathCase {
    const char* name;
    bool stalls;
    int capacity_kbps;
    int later_kbps;               // the bottleneck from kDropAtMs on
    double least_late_mbps;       // what the target must hold at the end
    double most_queue_ms;         // the bottleneck's queue after the drop, mean
    int one_way_ms = 25;
    double least_frame_ms = 0;    // how long the pacer spreads a frame over, mean over the last 20 s
    double most_frame_ms = 100;
    int outage_ms = 0;            // from kOutageAtMs on nothing arrives for this long
};

struct PathOutcome {
    double late_mbps = 0;         // the target, mean over the last 20 s
    double queue_ms = 0;          // from 3 s after the drop
    double frame_ms = 0;          // from a frame to its last packet's departure, mean over the last 20 s
    double down_s = -1;           // from the drop until the target fits the new bottleneck
    double before_mbps = 0;       // the target as the outage began
    double low_mbps = 1e9;        // the lowest target after it
    double back_s = -1;           // from its end until the target last came back to 0.8 of that
};

PathOutcome RunPath(const PathCase& path)
{
    constexpr int kRunMs = 80'000;
    constexpr int kDropAtMs = 40'000;
    constexpr int kLateFromMs = kRunMs - 20'000;
    constexpr int kOutageAtMs = kLateFromMs;
    const int outage_end_ms = kOutageAtMs + path.outage_ms;
    const int kOneWayMs = path.one_way_ms;
    constexpr int kPacketBytes = 1100;
    constexpr double kLongestQueueMs = 600;
    constexpr auto kMaxRate = DataRate::KilobitsPerSec(12'600);

    SimulatedClock clock(Timestamp::Millis(1000));
    FieldTrials trials(kOmniFieldTrials);
    const auto env = CreateEnvironment(&clock, &trials);
    NetworkControllerConfig config(env);
    config.constraints.at_time = clock.CurrentTime();
    config.constraints.starting_rate = kTarget;
    config.constraints.min_data_rate = kFloor;
    config.constraints.max_data_rate = kMaxRate;
    OmniGoogCc controller(config);

    struct InFlight {
        SentPacket sent;
        Timestamp receive = Timestamp::PlusInfinity();
    };
    std::multimap<int, InFlight> arriving;
    std::multimap<int, TransportPacketsFeedback> reverse_path;
    std::vector<PacketResult> collected;
    std::deque<ProbeClusterConfig> probes;
    int probe_packets = 0;
    double target_bps = kTarget.bps<double>();
    double pacer_bps = target_bps * 1.1;
    int frame_at_ms = -1;
    int frames = 0;
    double frame_sum = 0;
    double backlog = 0;
    double budget = 0;
    double link_free_at_ms = 0;
    double held_until_ms = -1;
    int64_t sequence = 0;
    int64_t in_flight = 0;
    uint32_t noise = 20261222u;
    const auto random = [&noise] {
        noise = noise * 1103515245u + 12345u;
        return ((noise >> 16) & 0x7FFF) / 32768.0;
    };
    const auto apply = [&](const NetworkControlUpdate& update) {
        if (update.target_rate) {
            target_bps = update.target_rate->target_rate.bps<double>();
        }
        if (update.pacer_config) {
            pacer_bps = update.pacer_config->data_rate().bps<double>();
        }
        probes.insert(probes.end(), update.probe_cluster_configs.begin(), update.probe_cluster_configs.end());
    };
    const auto send = [&](int ms, const PacedPacketInfo& info) {
        const int capacity_kbps = ms >= kDropAtMs ? path.later_kbps : path.capacity_kbps;
        InFlight packet;
        packet.sent.send_time = clock.CurrentTime();
        packet.sent.size = DataSize::Bytes(kPacketBytes);
        packet.sent.sequence_number = ++sequence;
        packet.sent.pacing_info = info;
        in_flight += kPacketBytes;
        packet.sent.data_in_flight = DataSize::Bytes(in_flight);
        apply(controller.OnSentPacket(packet.sent));
        double arrival_ms = ms + kLongestQueueMs + kOneWayMs; // dropped: when its loss is known
        if (ms >= kOutageAtMs && ms < outage_end_ms) {
            arrival_ms = outage_end_ms + kOneWayMs; // the first packet through tells of all of them
        } else if (link_free_at_ms - ms <= kLongestQueueMs) {
            link_free_at_ms = std::max(link_free_at_ms, static_cast<double>(ms)) + kPacketBytes * 8.0 / capacity_kbps;
            arrival_ms = std::max(link_free_at_ms + kOneWayMs, held_until_ms);
            packet.receive = Timestamp::Millis(1000) + TimeDelta::Micros(static_cast<int64_t>(arrival_ms * 1000));
        }
        arriving.emplace(static_cast<int>(std::ceil(arrival_ms)), packet);
    };
    PathOutcome out;
    double target_sum = 0;
    double queue_sum = 0;
    for (int ms = 0; ms < kRunMs; ++ms) {
        if (path.stalls && ms > held_until_ms && random() < 0.0025) {
            held_until_ms = ms + kOneWayMs + 50 + 240 * random() * random(); // about two a second
        }
        if (ms % 33 == 0) {
            backlog += target_bps * 0.95 / 8 * 0.033 * (0.6 + 0.8 * random());
            frame_at_ms = frame_at_ms < 0 ? ms : frame_at_ms;
        }
        if (ms % 500 == 0) {
            RoundTripTimeUpdate round_trip;
            round_trip.receive_time = clock.CurrentTime();
            round_trip.round_trip_time = TimeDelta::Millis(
                2 * kOneWayMs + static_cast<int64_t>(std::max(0.0, link_free_at_ms - ms)));
            apply(controller.OnRoundTripTimeUpdate(round_trip));
        }
        if (!probes.empty()) {
            const auto& probe = probes.front();
            const int64_t probe_bytes = (probe.target_data_rate * probe.target_duration).bytes();
            const PacedPacketInfo info(probe.id, probe.target_probe_count, static_cast<int>(probe_bytes));
            for (budget += probe.target_data_rate.bps<double>() / 8000; budget >= kPacketBytes; budget -= kPacketBytes) {
                send(ms, info);
                ++probe_packets;
                backlog = std::max(0.0, backlog - kPacketBytes);
            }
            if (probe_packets >= info.probe_cluster_min_probes && probe_packets * kPacketBytes >= probe_bytes) {
                probes.pop_front();
                probe_packets = 0;
                budget = 0;
            }
        } else {
            budget = std::min(budget + pacer_bps / 8000, std::max(3000.0, pacer_bps / 8000));
            for (; budget >= kPacketBytes && backlog >= kPacketBytes; budget -= kPacketBytes, backlog -= kPacketBytes) {
                send(ms, PacedPacketInfo());
            }
        }
        if (frame_at_ms >= 0 && backlog < kPacketBytes) {
            if (ms >= kLateFromMs) {
                frame_sum += ms - frame_at_ms;
                ++frames;
            }
            frame_at_ms = -1;
        }
        while (!arriving.empty() && arriving.begin()->first <= ms) {
            const InFlight packet = arriving.extract(arriving.begin()).mapped();
            PacketResult& result = collected.emplace_back();
            result.sent_packet = packet.sent;
            result.receive_time = packet.receive;
            result.reported_lost_for_the_first_time = !result.IsReceived();
            in_flight -= packet.sent.size.bytes();
        }
        if (ms % 25 == 0) {
            if (!collected.empty()) {
                TransportPacketsFeedback report;
                std::ranges::sort(collected, {}, [](const PacketResult& packet) {
                    return packet.sent_packet.sequence_number;
                });
                report.packet_feedbacks = std::exchange(collected, {});
                reverse_path.emplace(ms + kOneWayMs, std::move(report));
            }
            ProcessInterval interval;
            interval.at_time = clock.CurrentTime();
            interval.pacer_queue = DataSize::Bytes(static_cast<int64_t>(backlog));
            apply(controller.OnProcessInterval(interval));
        }
        while (!reverse_path.empty() && reverse_path.begin()->first <= ms) {
            auto report = reverse_path.extract(reverse_path.begin()).mapped();
            report.feedback_time = clock.CurrentTime();
            report.data_in_flight = DataSize::Bytes(in_flight);
            apply(controller.OnTransportPacketsFeedback(std::move(report)));
        }
        if (ms >= kLateFromMs) {
            target_sum += target_bps / 1e6;
        }
        if (ms >= kDropAtMs + 3000) {
            queue_sum += std::max(0.0, link_free_at_ms - ms);
        }
        if (ms >= kDropAtMs && out.down_s < 0 && target_bps <= path.later_kbps * 1000.0) {
            out.down_s = (ms - kDropAtMs) / 1000.0;
        }
        if (ms == kOutageAtMs) {
            out.before_mbps = target_bps / 1e6;
        } else if (path.outage_ms > 0 && ms > kOutageAtMs) {
            out.low_mbps = std::min(out.low_mbps, target_bps / 1e6);
            if (target_bps / 1e6 < out.before_mbps * 0.8) {
                out.back_s = -1;
            } else if (out.back_s < 0) {
                out.back_s = std::max(0, ms - outage_end_ms) / 1000.0;
            }
        }
        clock.AdvanceTime(TimeDelta::Millis(1));
    }
    out.late_mbps = target_sum / (kRunMs - kLateFromMs);
    out.frame_ms = frames > 0 ? frame_sum / frames : 0;
    out.queue_ms = queue_sum / (kRunMs - kDropAtMs - 3000);
    return out;
}

bool SilencesOfThePathAreNotCongestionButAQueueIs()
{
    bool passed = true;
    // Without OmniStandingQueue and the recovery probes the stalling paths end at 1.2 Mbit/s whatever
    // their capacity (0.55 on the recorded live path). After a real drop the target must come down in
    // seconds and the queue stay short, silences or not.
    for (const PathCase& path : {PathCase{"stalling, 12 Mbit/s", true, 12'000, 12'000, 7.0, 40},
                                 PathCase{"stalling, 6 Mbit/s", true, 6'000, 6'000, 3.5, 40},
                                 PathCase{"stalling, 8 to 1.5 Mbit/s", true, 8'000, 1'500, 0.9, 60},
                                 PathCase{"steady, 12 Mbit/s", false, 12'000, 12'000, 9.0, 40},
                                 PathCase{"steady, 8 to 1.5 Mbit/s", false, 8'000, 1'500, 0.9, 60},
                                 PathCase{"steady, 3 Mbit/s", false, 3'000, 3'000, 2.0, 40},
                                 // Far away the frames stay spread however wide the path is; on a
                                 // local one they go out at once, unless its bottleneck is narrow.
                                 PathCase{"far, 100 Mbit/s", false, 100'000, 100'000, 9.0, 5, 25, 15, 60},
                                 PathCase{"local, 100 Mbit/s", false, 100'000, 100'000, 9.0, 5, 2, 0, 10},
                                 PathCase{"local, 100 to 1.5 Mbit/s", false, 100'000, 1'500, 0.9, 60, 2},
                                 // Nothing gets through for a moment, then all of it does again.
                                 PathCase{"outage of 0.4 s, 6 Mbit/s", false, 6'000, 6'000, 3.5, 40, 25, 0, 100, 400},
                                 PathCase{"outage of 0.9 s, 6 Mbit/s", false, 6'000, 6'000, 3.5, 40, 25, 0, 100, 900},
                                 PathCase{"outage of 0.9 s, 1.5 Mbit/s", false, 1'500, 1'500, 0.9, 60, 25, 0, 100, 900},
                                 PathCase{"outage of 3 s, 6 Mbit/s", false, 6'000, 6'000, 3.0, 40, 25, 0, 100, 3'000}}) {
        const PathOutcome out = RunPath(path);
        const bool dropped = path.later_kbps < path.capacity_kbps;
        const bool good = out.late_mbps >= path.least_late_mbps && out.queue_ms <= path.most_queue_ms &&
                          out.frame_ms >= path.least_frame_ms && out.frame_ms <= path.most_frame_ms &&
                          (!dropped || (out.down_s >= 0 && out.down_s < 4)) &&
                          (path.outage_ms == 0 || (out.back_s >= 0 && out.back_s < 2));
        std::cout << "Path " << path.name << ": target " << out.late_mbps << " Mbit/s, queue " << out.queue_ms
                  << " ms, a frame out in " << out.frame_ms << " ms";
        if (dropped) {
            std::cout << ", down in " << out.down_s << " s";
        }
        if (path.outage_ms > 0) {
            std::cout << ", outage: " << out.before_mbps << " -> " << out.low_mbps << " Mbit/s, back in "
                      << out.back_s << " s";
        }
        std::cout << (good ? "" : " FAIL") << '\n';
        passed &= good;
    }
    return passed;
}

} // namespace

int main()
{
    LogMessage::LogToDebug(LS_ERROR);
    LogMessage::SetLogToStderr(false);
    // Fixed arrival delay models a policer without queuing. The fixed ACK rate
    // includes all received traffic and can exceed the useful video rate.
    const auto random_loss = EstimateWithLoss(40, webrtc::DataRate::KilobitsPerSec(1950));
    const auto policer_loss = EstimateWithLoss(4, webrtc::DataRate::KilobitsPerSec(1500));
    std::cout << "2.5% loss target: " << random_loss.bandwidth_estimate.kbps_or(-1)
              << " kbit/s, 25% loss target: " << policer_loss.bandwidth_estimate.kbps_or(-1)
              << " kbit/s\n";
    if (random_loss.bandwidth_estimate < kTarget * 0.9 ||
        !random_loss.bandwidth_estimate.IsFinite()) {
        std::cerr << "Light loss unexpectedly reduced the target\n";
        return 1;
    }
    if (policer_loss.state != webrtc::LossBasedState::kDecreasing ||
        policer_loss.bandwidth_estimate >= kTarget * 0.9 ||
        policer_loss.bandwidth_estimate <= kFloor) {
        std::cerr << "Sustained loss did not back off below the acknowledged traffic rate\n";
        return 1;
    }
    const bool feedback_passed = FeedbackKeepsLossBasedTargetWhenPacketsArriveLate();
    const bool hold_passed = LossHoldReleasesOnceAndResetsOnRouteChange();
    const bool burst_passed = LossHoldReleasesPolicerBurstAtCapAfterDeepReordering();
    const bool pushback_passed = HeldOnlyFeedbackUpdatesOutstandingData();
    const bool overhead_passed = TransportOverheadChargesPacerAndFeedback();
    const bool path_passed = SilencesOfThePathAreNotCongestionButAQueueIs();
    if (!path_passed) {
        std::cerr << "The regulator took the path's silences for congestion, or missed a real queue\n";
    }
    if (!overhead_passed) {
        std::cerr << "Transport overhead regression failed\n";
    }
    if (!feedback_passed) {
        std::cerr << "RFC 8888 feedback regression failed\n";
    }
    return feedback_passed && hold_passed && burst_passed && pushback_passed && overhead_passed && path_passed ? 0 : 1;
}
