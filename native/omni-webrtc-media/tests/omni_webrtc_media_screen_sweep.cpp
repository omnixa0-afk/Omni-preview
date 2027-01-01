// Standalone smoke driver. Including the implementation gives this executable access to
// the private encoder factory and source without adding an export to the product DLL.
#include "../src/omni_webrtc_media.cpp"

#include <cmath>
#include <functional>
#include <fstream>
#include <iomanip>
#include <iostream>
#include <map>
#include <random>
#include <set>
#include <tuple>
#include <unordered_map>

#include "api/video_track_source_constraints.h"
#include "rtc_base/cpu_info.h"
#include "common_video/framerate_controller.h"
#include "libyuv/compare.h"
#include "modules/rtp_rtcp/source/ntp_time_util.h"
#include "modules/video_coding/utility/qp_parser.h"
#include "video/adaptation/quality_scaler_resource.h"

namespace {

constexpr int kWidth = 1920;
constexpr int kHeight = 1080;
constexpr int kCaptureFps = 30;
constexpr int kWarmupOutputs = 12;
constexpr int kWarmupLimitMs = 120'000;
constexpr int kSettlingMs = 1'000;
constexpr int kSteadyMs = 20'000;
constexpr int kTailMs = 2'000;

enum class Workload { Static, Typing, Scroll, FastScroll };

// Feed the real session callback with deterministic sizes. A hardware driver's
// ability to follow a mean is machine-specific.
bool SendTestFrame(LibWebRtcVideoSession& session, size_t size, NativeVideoCodec codec,
                   bool keyframe = false, uint32_t width = 0, uint32_t height = 0)
{
    const int64_t now_ms = g_simulated_time->GetClock()->TimeInMilliseconds();
    webrtc::EncodedImage image;
    auto buffer = webrtc::EncodedImageBuffer::Create(size);
    std::fill_n(buffer->data(), size, 0x42);
    webrtc::CodecSpecificInfo info;
    info.codecType = NativeVideoCodecType(codec);
    if (codec == NativeVideoCodec::H264) {
        const uint8_t annex_b[] = {0, 0, 0, 1, 0x41};
        std::copy(std::begin(annex_b), std::end(annex_b), buffer->data());
        info.codecSpecific.H264.packetization_mode = webrtc::H264PacketizationMode::NonInterleaved;
        info.codecSpecific.H264.temporal_idx = webrtc::kNoTemporalIdx;
    } else {
        buffer->data()[0] = 0x30;  // AV1 frame OBU with the remaining bytes as payload.
    }
    image.SetEncodedData(std::move(buffer));
    image.capture_time_ms_ = now_ms;
    image.SetRtpTimestamp(static_cast<uint32_t>(now_ms * 90));
    image._encodedWidth = width;
    image._encodedHeight = height;
    image.set_frame_type(keyframe ? webrtc::VideoFrameType::kVideoFrameKey
                                  : webrtc::VideoFrameType::kVideoFrameDelta);
    const auto result = session.SweepSendEncodedImage(image, &info);
    if (result.error == webrtc::EncodedImageCallback::Result::OK) return true;
    std::cerr << "Session failed to packetize test frame of " << size << " bytes\n";
    return false;
}

// Keep the real H.264 session, encoder adaptation, and ABR path. Supply output
// separately so the bitrate and timing are independent of the hardware driver.
class H264AdaptationTestEncoder final : public webrtc::VideoEncoder {
public:
    int InitEncode(const webrtc::VideoCodec*, const Settings&) override { return WEBRTC_VIDEO_CODEC_OK; }
    int32_t RegisterEncodeCompleteCallback(webrtc::EncodedImageCallback*) override { return WEBRTC_VIDEO_CODEC_OK; }
    int32_t Release() override { return WEBRTC_VIDEO_CODEC_OK; }
    int32_t Encode(const webrtc::VideoFrame&, const std::vector<webrtc::VideoFrameType>*) override
    {
        return WEBRTC_VIDEO_CODEC_OK;
    }
    void SetRates(const RateControlParameters&) override {}
    EncoderInfo GetEncoderInfo() const override
    {
        EncoderInfo info;
        info.is_qp_trusted = false;
        info.requested_resolution_alignment = 16;
        return info;
    }
};

class H264AdaptationTestFactory final : public webrtc::VideoEncoderFactory {
public:
    std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override
    {
        return {webrtc::SdpVideoFormat("H264")};
    }
    std::unique_ptr<webrtc::VideoEncoder> Create(const webrtc::Environment&, const webrtc::SdpVideoFormat&) override
    {
        return std::make_unique<H264AdaptationTestEncoder>();
    }
};

class TestAdaptationResource : public webrtc::Resource {
public:
    std::string Name() const override { return "TestAdaptationResource"; }
    void SetResourceListener(webrtc::ResourceListener* listener) override { listener_ = listener; }
    void StepDown() { Signal(webrtc::ResourceUsageState::kOveruse); }
    void StepUp() { Signal(webrtc::ResourceUsageState::kUnderuse); }

private:
    void Signal(webrtc::ResourceUsageState usage)
    {
        listener_->OnResourceUsageStateMeasured(
            webrtc::scoped_refptr<webrtc::Resource>(this), usage);
    }

    webrtc::ResourceListener* listener_ = nullptr;
};

struct H264AdaptationTest {
    explicit H264AdaptationTest(bool screen, int budget_bps = 3'200'000)
    {
        std::string error;
        const auto config = R"({"codec":"h264","width":1280,"height":720,"fps":30,"transport_ip_version":0,)"
            R"("bitrate_bps":)" + std::to_string(budget_bps) + R"(,"content_screen":)" + std::to_string(screen) + '}';
        session = LibWebRtcVideoSession::Create(config, error, std::make_unique<H264AdaptationTestFactory>());
        if (!session) {
            std::cerr << error << '\n';
            return;
        }
        // A Call sends nothing without somewhere to send to, and then its controller never runs.
        session->SetPacketSink([](void*, const uint8_t*, size_t) {}, nullptr);
        session->SweepFixLinkRate(budget_bps);
        g_simulated_time->AdvanceTime(webrtc::TimeDelta::Millis(100));
        next_frame_ms = Now();
    }

    static int64_t Now() { return g_simulated_time->GetClock()->TimeInMilliseconds(); }

    void EnableFeedback()
    {
        session->SetPacketSink([](void* context, const uint8_t* packet, size_t size) {
            auto& test = *static_cast<H264AdaptationTest*>(context);
            if (!test.first_sequence && size >= 12 && ReadBigEndian32(packet + 8) == kOmniVideoSsrc) {
                test.first_sequence = static_cast<uint16_t>((packet[2] << 8) | packet[3]);
            }
        }, this);
    }

    // Inject the encoder's output in 100 ms batches — `output_share` of the target the stream gives
    // it, as a real encoder follows its target (near it below 1, overshooting above) — and push
    // capture frames at the requested cadence so WebRTC observes and applies its real limits. A
    // fixed rate would not do under Call: its allocator caps the target per resolution, so after a
    // step down the same bytes are a fresh overshoot.
    bool Run(int duration_ms, double output_share, int abr_interval_ms = 100)
    {
        for (int ms = 0; ms < duration_ms; ms += 10) {
            if (first_sequence && !feedback_sent) {
                webrtc::rtcp::CongestionControlFeedback report(
                    {{kOmniVideoSsrc, *first_sequence, webrtc::TimeDelta::Zero()}},
                    webrtc::CompactNtp(g_simulated_time->GetClock()->CurrentNtpTime()));
                const auto feedback = report.Build();
                if (session->ApplyTransportFeedback(feedback.data(), feedback.size()) !=
                        OMNI_WEBRTC_MEDIA_STATUS_OK) return false;
                feedback_sent = true;
            }
            if (ms % abr_interval_ms == 0) {
                if (session->UpdateAbr(&target) != OMNI_WEBRTC_MEDIA_STATUS_OK || !target.target_fps) return false;
                const auto capture = std::tuple{target.target_width, target.target_height, target.target_fps};
                if (capture != previous_capture) {
                    steps.push_back({Now(), target.target_width, target.target_fps});
                    previous_capture = capture;
                }
            }
            if (Now() >= next_frame_ms) {
                if (session->PushI420Frame(y.data(), 1280, uv.data(), 640, uv.data(), 640,
                        target.target_width, target.target_height, 0) != OMNI_WEBRTC_MEDIA_STATUS_OK) return false;
                next_frame_ms += 1000 / target.target_fps;
            }
            const int output_bps = static_cast<int>(output_share * target.target_bitrate_bps);
            if (output_bps > 0 && ms % 100 == 0) {
                const auto [width, height] = encoded_size_override.value_or(
                    std::pair{target.target_width, target.target_height});
                if (!SendTestFrame(*session, output_bps / 80, NativeVideoCodec::H264,
                        false, width, height)) return false;
            }
            g_simulated_time->AdvanceTime(webrtc::TimeDelta::Millis(10));
        }
        return true;
    }

    struct Step {
        int64_t at_ms;
        uint32_t width;
        uint32_t fps;
    };
    OmniWebRtcMediaAbrTarget target{};
    std::optional<std::pair<uint32_t, uint32_t>> encoded_size_override;
    std::vector<Step> steps;
    const std::vector<uint8_t> y = std::vector<uint8_t>(1280 * 720, 128);
    const std::vector<uint8_t> uv = std::vector<uint8_t>(640 * 360, 128);
    std::tuple<uint32_t, uint32_t, uint32_t> previous_capture;
    int64_t next_frame_ms = 0;
    std::optional<uint16_t> first_sequence;
    bool feedback_sent = false;
    std::unique_ptr<LibWebRtcVideoSession> session;
};

bool H264TableFollowsCollapseDuringOvershootRecovery()
{
    constexpr int kEncodedSizeLagMs = 1'000;
    int64_t first_table_step_ms = -1;
    const auto collapse = [&](bool overshoot) -> std::optional<int64_t> {
        H264AdaptationTest test(false, 3'000'000);
        if (!test.session) return std::nullopt;
        test.EnableFeedback();
        if (!test.Run(1'000, 0.8) || !test.feedback_sent) {
            std::cerr << "collapse: no start (feedback " << test.feedback_sent << ")\n";
            return std::nullopt;
        }
        if (overshoot) {
            // Keep reporting the old encoded dimensions after capture applies the overshoot step.
            test.encoded_size_override = std::pair{test.target.target_width, test.target.target_height};
        }
        // The 3 Mbit/s link, less packet overhead and within the ceiling the allocator keeps for an
        // encoder whose QP is not trusted (EncoderInfoSettings: 2.5 Mbit/s at 720p, ~1.5 after the
        // overshoot step).
        if (!test.Run(2'500, overshoot ? 1.5 : 0.8) ||
            test.target.target_bitrate_bps < 1'000'000 || test.target.target_bitrate_bps > 3'000'000 ||
            test.steps.size() != (overshoot ? 2u : 1u)) {
            std::cerr << "collapse: before the drop target=" << test.target.target_bitrate_bps
                      << " steps=" << test.steps.size() << '\n';
            return std::nullopt;
        }
        const auto start = test.Now();
        test.session->SweepFixLinkRate(300'000);
        if (!test.Run(kEncodedSizeLagMs, 0.8)) return std::nullopt;
        test.encoded_size_override.reset();
        if (!test.Run(12'000 - kEncodedSizeLagMs, 0.8) ||
            test.target.target_bitrate_bps > 300'000) {
            std::cerr << "collapse: after the drop target=" << test.target.target_bitrate_bps << '\n';
            return std::nullopt;
        }
        if (overshoot && test.steps.size() >= 3) {
            first_table_step_ms = test.steps[2].at_ms - start;
        }
        for (const auto& step : test.steps) {
            if (step.at_ms >= start && step.width == 432 && step.fps == 15) return step.at_ms - start;
        }
        std::cerr << "collapse: steps after the drop:";
        for (const auto& step : test.steps) {
            if (step.at_ms >= start) std::cerr << ' ' << step.at_ms - start << "ms:" << step.width << '@' << step.fps;
        }
        std::cerr << '\n';
        return -1;
    };
    const auto unrestricted = collapse(false);
    const auto restricted = collapse(true);
    if (!unrestricted || !restricted) return false;
    std::cout << "H.264 table to 432px at 15 fps: unrestricted=" << *unrestricted
              << " ms, after overshoot=" << *restricted
              << " ms, encoded size updates at " << kEncodedSizeLagMs
              << " ms, first table step=" << first_table_step_ms << " ms\n";
    // At least one repeat interval of the table (no cascade of steps); under Call the adapter
    // reaches 432 px at 15 fps in two steps (2.8 s), the old pipeline took three (4.2-5.2 s).
    return *unrestricted >= 2'000 && *unrestricted <= 5'200 &&
           *restricted >= 0 && *restricted <= *unrestricted + 2'000 &&
           first_table_step_ms >= kEncodedSizeLagMs && first_table_step_ms <= kEncodedSizeLagMs + 300;
}

bool H264TableRecoversWhileAnotherResourceHolds()
{
    H264AdaptationTest test(false);
    if (!test.session) return false;
    auto other = webrtc::make_ref_counted<TestAdaptationResource>();
    test.session->SweepAddAdaptationResource(other);
    if (!test.Run(2'000, 0.75)) return false;
    other->StepDown();
    if (!test.Run(4'500, 0.75)) return false;
    const auto external_width = test.target.target_width;
    if (!test.Run(3'100, 1.5)) return false;
    const auto overshoot_width = test.target.target_width;
    if (!test.Run(11'500, 0.22)) return false;
    const auto recovered_width = test.target.target_width;
    const auto votes = [&] {
        const std::string json = test.session->DiagnosticsJson();
        const auto quality = FindJsonInt(json, "call_send_quality_adapt_changes");
        const auto cpu = FindJsonInt(json, "call_send_cpu_adapt_changes");
        return quality && cpu ? *quality + *cpu : -1;
    };
    const auto before = votes();
    if (!test.Run(6'000, 0.75)) return false;
    const auto table_votes = votes() - before;
    const auto held_width = test.target.target_width;
    other->StepUp();
    if (!test.Run(1'000, 0.75)) return false;
    std::cout << "H.264 recovery with external limit: external=" << external_width
              << ", overshoot=" << overshoot_width << ", recovered=" << recovered_width
              << ", table up votes=" << table_votes << ", held=" << held_width
              << ", after external release=" << test.target.target_width << " px\n";
    return external_width < 1280 && overshoot_width < recovered_width &&
           recovered_width < external_width && before >= 0 && table_votes == 1 &&
           held_width == recovered_width && test.target.target_width == 1280;
}

bool CameraHoldsNearBudgetAndAdaptsAtSlowAbrTicks()
{
    H264AdaptationTest test(false);
    if (!test.session || !test.Run(60'000, 0.75, 1'500)) return false;
    const auto budget = FindJsonInt(test.session->DiagnosticsJson(), "call_send_target_bps").value_or(0);
    const auto steady_changes = test.steps.size() - 1;
    if (!test.Run(6'000, 1.5, 1'500)) return false;
    std::cout << "Slow ABR ticks: steady budget=" << budget << " bit/s, steady changes=" << steady_changes
              << ", overshoot width=" << test.target.target_width << '\n';
    // 2.5 Mbit/s: the allocator's 720p ceiling for an encoder whose QP is not trusted
    // (EncoderInfoSettings), below the 3.2 Mbit/s link.
    return budget == 2'500'000 && steady_changes == 0 && test.target.target_width < 1280;
}

// B2 (lossy stand 2026-12-15): an overshoot at the start of a call steps the camera down; then the
// encoder spends its whole budget, which the allocator caps at the smaller size's ceiling, so its
// output never shows room. Once the overshoot is over and the link carries the size it left, the
// camera goes back up; it does not hold the small size to the end of the call.
bool H264ReturnsAfterEarlyOvershootOnCappedBudget()
{
    H264AdaptationTest test(false, 1'800'000);
    if (!test.session || !test.Run(4'000, 2.5)) return false;
    const auto low_width = test.target.target_width;
    if (!test.Run(30'000, 1.1)) return false;
    std::cout << "Early overshoot on a capped budget: after the overshoot=" << low_width
              << " px, 30 s later=" << test.target.target_width << " px\n";
    return low_width < 1280 && test.target.target_width > low_width;
}

// A moving screen overshoots with deltas, and a lower frame rate would only make each delta larger
// (a 36-pixel scroll step ~2.2 KB at 1080p, 108 pixels ~29 KB): the frame rate stays.
bool ScreenDeltaOvershootKeepsFrameRate()
{
    H264AdaptationTest test(true);
    if (!test.session || !test.Run(12'000, 1.5)) return false;
    std::cout << "Screen delta overshoot: fps=" << test.target.target_fps << ", steps=" << test.steps.size() << '\n';
    return test.target.target_fps == 30 && test.steps.size() <= 1;
}

bool ExternalAdaptationRestartsOvershootCooldown()
{
    H264AdaptationTest test(false);
    if (!test.session) return false;
    auto other = webrtc::make_ref_counted<TestAdaptationResource>();
    test.session->SweepAddAdaptationResource(other);
    if (!test.Run(2'000, 0.75) || !test.Run(1'500, 1.5)) return false;
    other->StepDown();
    const auto start = test.Now();
    if (!test.Run(6'000, 1.5) || test.steps.size() < 3) return false;
    const auto interval = test.steps[2].at_ms - test.steps[1].at_ms;
    std::cout << "External adaptation: first step=" << test.steps[1].at_ms - start
              << " ms, next step interval=" << interval << " ms\n";
    return test.steps[1].at_ms - start <= 200 && interval >= 3'900 && interval <= 5'000;
}

bool SessionAppliesTransportOverheadToEncoderTarget()
{
    using webrtc::TimeDelta;
    auto& time = *g_simulated_time;
    std::string error;
    auto session = LibWebRtcVideoSession::Create(
        R"({"codec":"h264","bitrate_bps":1500000,"max_datagram_bytes":1000,"transport_ip_version":4})", error);
    if (!session) {
        std::cerr << error << '\n';
        return false;
    }
    session->SetPacketSink([](void*, const uint8_t*, size_t) {}, nullptr);
    session->SweepFixLinkRate(1'500'000);
    time.AdvanceTime(TimeDelta::Millis(100));
    // Nothing is checked before the first frame: until then the Call's stream is not in the rate
    // allocation and reports the rate it was configured with, not one the controller gave.
    if (!SendTestFrame(*session, 820, NativeVideoCodec::H264)) return false;
    time.AdvanceTime(TimeDelta::Millis(1'500));
    if (!SendTestFrame(*session, 300, NativeVideoCodec::H264)) return false;
    time.AdvanceTime(TimeDelta::Millis(1'500));
    session->SweepFixLinkRate(1'400'000);
    time.AdvanceTime(TimeDelta::Millis(100));
    const auto recent = session->DiagnosticsJson();
    session->SweepFixLinkRate(1'300'000);
    time.AdvanceTime(TimeDelta::Millis(2'000));
    const auto idle = session->DiagnosticsJson();

    const auto packet_bytes = FindJsonInt(recent, "encoder_rtp_packet_bytes").value_or(0);
    const auto recent_bps = FindJsonInt(recent, "call_send_target_bps").value_or(0);
    const auto idle_bps = FindJsonInt(idle, "call_send_target_bps").value_or(0);
    std::cout << "Session transport accounting: recent=" << recent_bps << " idle=" << idle_bps
              << " recent media bytes/packet=" << packet_bytes << '\n';
    const auto matches_wire_ratio = [](int encoder, int wire, int bytes) {
        const int expected = wire * bytes / (bytes + 130);
        return std::abs(encoder - expected) <= wire / 50;
    };
    return packet_bytes >= 308 && packet_bytes <= 330 &&
           matches_wire_ratio(recent_bps, 1'400'000, packet_bytes) &&
           matches_wire_ratio(idle_bps, 1'300'000, packet_bytes);
}

bool CaptureAdaptsWhenEncoderOvershoots(bool screen)
{
    using webrtc::TimeDelta;
    auto& time = *g_simulated_time;
    std::string error;
    const std::string config =
        R"({"codec":"av1","encode_software":1,"width":1280,"height":720,"fps":30,)"
        R"("bitrate_bps":1500000,"transport_ip_version":0,"content_screen":)" +
        std::to_string(screen) + '}';
    auto session = LibWebRtcVideoSession::Create(config, error);
    if (!session) {
        std::cerr << error << '\n';
        return false;
    }
    session->SetPacketSink([](void*, const uint8_t*, size_t) {}, nullptr);
    session->SweepFixLinkRate(600'000);
    time.AdvanceTime(TimeDelta::Millis(100));
    const std::vector<uint8_t> y(1280 * 720, 128), uv(640 * 360, 128);
    OmniWebRtcMediaAbrTarget target{};
    const auto dimensions = [&] { return std::tuple{target.target_width, target.target_height, target.target_fps}; };
    enum class Output { Quiet, SingleKeyframe, PliStorm, OversizedDelta };
    std::vector<int64_t> capture_changes;
    const auto run = [&](int seconds, Output output) {
        int64_t next_frame_ms = time.GetClock()->TimeInMilliseconds();
        for (int i = 0; i < seconds * 100; ++i) {
            const auto previous = dimensions();
            if (session->UpdateAbr(&target) != OMNI_WEBRTC_MEDIA_STATUS_OK || target.target_fps == 0) return false;
            const int64_t now_ms = time.GetClock()->TimeInMilliseconds();
            if (dimensions() != previous) capture_changes.push_back(now_ms);
            if (now_ms >= next_frame_ms) {
                if (session->PushI420Frame(y.data(), 1280, uv.data(), 640, uv.data(), 640,
                        target.target_width, target.target_height, 0) != OMNI_WEBRTC_MEDIA_STATUS_OK) return false;
                if (output == Output::OversizedDelta &&
                    !SendTestFrame(*session, 9'000, NativeVideoCodec::Av1)) return false;
                next_frame_ms += 1000 / target.target_fps;
            }
            if (output == Output::SingleKeyframe && i == 100 &&
                !SendTestFrame(*session, 240'000, NativeVideoCodec::Av1, true)) return false;
            if (output == Output::PliStorm && i % 20 == 0 &&
                !SendTestFrame(*session, 35'000, NativeVideoCodec::Av1, true)) return false;
            time.AdvanceTime(TimeDelta::Millis(10));
        }
        return true;
    };
    if (!run(5, Output::SingleKeyframe)) return false;
    const auto healthy_fps = target.target_fps;
    const int64_t overshoot_start_ms = time.GetClock()->TimeInMilliseconds();
    capture_changes.clear();
    if (!run(16, screen ? Output::PliStorm : Output::OversizedDelta)) return false;
    const int64_t first_step_ms = capture_changes.empty() ? -1 : capture_changes.front() - overshoot_start_ms;
    int64_t min_step_interval_ms = 0;
    if (capture_changes.size() >= 2) {
        min_step_interval_ms = capture_changes[1] - capture_changes[0];
        for (size_t i = 2; i < capture_changes.size(); ++i) {
            min_step_interval_ms = std::min(min_step_interval_ms, capture_changes[i] - capture_changes[i - 1]);
        }
    }
    const auto adapted = target;
    const auto restricted_dimensions = dimensions();
    if (!run(7, Output::Quiet)) return false;
    const auto held_fps = target.target_fps;
    const bool held = dimensions() == restricted_dimensions;
    if (!run(43, Output::Quiet)) return false;
    std::cout << (screen ? "Screen keyframe overshoot: " : "Camera delta overshoot: ")
              << "healthy=" << healthy_fps << " fps, overshoot=" << adapted.target_fps
              << " fps at " << adapted.target_width << 'x' << adapted.target_height
              << ", held=" << held_fps << " fps, recovery=" << target.target_fps << " fps at "
              << target.target_width << 'x' << target.target_height << ", first step=" << first_step_ms
              << " ms, shortest downstep interval=" << min_step_interval_ms << " ms\n";
    if (screen) {
        // A screen gives up no frames to an overshoot, key frames included: a storm of them is
        // bounded where upstream bounds it (EncoderRtcpFeedback, one per 300 ms), not by the rate.
        return healthy_fps == 30 && capture_changes.empty() && adapted.target_fps == 30 &&
               adapted.target_width == 1280 && adapted.target_height == 720 && target.target_fps == 30;
    }
    return healthy_fps == 30 && adapted.target_fps > 0 && adapted.target_fps < 30 &&
           adapted.target_width < 1280 &&
           first_step_ms >= 0 && first_step_ms <= 10'000 && min_step_interval_ms >= 4'000 &&
           held && target.target_fps == 30 && target.target_width == 1280 && target.target_height == 720;
}

struct WorkloadSpec {
    Workload kind;
    const char* name;
};

struct EncoderSpec {
    const char* name;
    NativeVideoCodec codec;
    bool allow_hardware;
};

constexpr WorkloadSpec kWorkloads[] = {
    {Workload::Static, "static"}, {Workload::Typing, "typing"},
    {Workload::Scroll, "scroll"}, {Workload::FastScroll, "fast_scroll"},
};

constexpr EncoderSpec kEncoders[] = {
    {"av1_software", NativeVideoCodec::Av1, false},
    {"av1_auto", NativeVideoCodec::Av1, true},
    {"h264_mft", NativeVideoCodec::H264, true},
    {"hevc_mft", NativeVideoCodec::H265, true},
};

constexpr std::array<std::array<uint8_t, 7>, 16> kGlyphs{{
    {{14, 17, 17, 31, 17, 17, 17}}, {{30, 17, 17, 30, 17, 17, 30}},
    {{15, 16, 16, 16, 16, 16, 15}}, {{31, 16, 16, 30, 16, 16, 31}},
    {{17, 25, 21, 19, 17, 17, 17}}, {{30, 17, 17, 30, 20, 18, 17}},
    {{31, 4, 4, 4, 4, 4, 4}}, {{17, 17, 17, 17, 17, 17, 14}},
    {{31, 16, 16, 30, 16, 16, 16}}, {{17, 17, 17, 31, 17, 17, 17}},
    {{14, 4, 4, 4, 4, 4, 14}}, {{16, 16, 16, 16, 16, 16, 31}},
    {{14, 17, 17, 17, 17, 17, 14}}, {{15, 16, 16, 14, 1, 1, 30}},
    {{17, 17, 17, 17, 10, 10, 4}}, {{17, 17, 10, 4, 10, 17, 17}},
}};

void DrawGlyph(uint8_t* luma, int stride, size_t symbol)
{
    for (int row = 0; row < 14; ++row) {
        for (int column = 0; column < 10; ++column) {
            if ((kGlyphs[symbol][row / 2] & (16 >> (column / 2))) != 0) {
                luma[row * stride + column] = 24;
            }
        }
    }
}

class Document {
public:
    Document() : pixels_(kWidth * kDocumentHeight, 235)
    {
        uint32_t state = 1;
        for (int y = 18; y + 14 < kDocumentHeight; y += 24) {
            if ((y / 24) % 9 == 8) {
                continue;
            }
            for (int x = 48; x < kWidth - 168; x += 14) {
                state = state * 1664525u + 1013904223u;
                if ((state >> 26) < 50) {
                    DrawGlyph(pixels_.data() + y * kWidth + x, kWidth, state >> 28);
                }
            }
        }
    }

    void Render(Workload kind, int capture_index, uint8_t* y_plane, int stride) const
    {
        const int pixels_per_capture = kind == Workload::Scroll ? 3
            : kind == Workload::FastScroll ? kHeight / kCaptureFps : 0;
        const int top = capture_index * pixels_per_capture % kDocumentHeight;
        for (int y = 0; y < kHeight; ++y) {
            const int source_y = (top + y) % kDocumentHeight;
            std::memcpy(y_plane + y * stride, pixels_.data() + source_y * kWidth, kWidth);
        }
        if (kind == Workload::Typing) {
            // Three characters per 300 ms, wrapping through a two-line edit area.
            constexpr int kEditColumns = 90;
            const int elapsed_ms = capture_index * 1000 / kCaptureFps;
            const int characters = (elapsed_ms / 300 * 3) % (kEditColumns * 2 + 1);
            for (int y = 1008; y < 1062; ++y) {
                std::memset(y_plane + y * stride, 235, kWidth);
            }
            for (int i = 0; i < characters; ++i) {
                DrawGlyph(y_plane + (1012 + i / kEditColumns * 24) * stride
                              + 48 + i % kEditColumns * 14,
                          stride, (i * 13 + i / 5) % kGlyphs.size());
            }
        }
    }

private:
    static constexpr int kDocumentHeight = 8 * kHeight;
    std::vector<uint8_t> pixels_;
};

bool IsKeyframe(const webrtc::EncodedImage& image)
{
    return image.FrameType() == webrtc::VideoFrameType::kVideoFrameKey;
}

using StreamDrop = webrtc::VideoStreamEncoderObserver::DropReason;

const char* DropName(StreamDrop reason)
{
    switch (reason) {
    case StreamDrop::kMediaOptimization: return "size_dropper";
    case StreamDrop::kEncoderQueue: return "encoder_busy";
    case StreamDrop::kEncoder: return "encoder";
    case StreamDrop::kSource: return "source";
    case StreamDrop::kBadTimestamp: return "bad_timestamp";
    case StreamDrop::kCongestionWindow: return "congestion_window";
    }
    return "unknown";
}

struct DropEvent {
    int64_t time_ms;
    StreamDrop reason;
};

struct Output {
    int64_t time_ms;
    webrtc::EncodedImage image;
    std::optional<double> psnr;
};

class Trace final : public webrtc::VideoStreamEncoderObserver,
                    public webrtc::VideoStreamEncoderInterface::EncoderSink {
public:
    explicit Trace(webrtc::Clock& clock) : clock_(clock), start_ms_(clock.TimeInMilliseconds()) {}

    int64_t NowMs() const { return clock_.TimeInMilliseconds() - start_ms_; }
    // The input frame rate CPU adaptation asks for: frames that came in over the last second.
    void OnIncomingFrame(int, int) override
    {
        const int64_t now_ms = clock_.TimeInMilliseconds();
        input_times_ms_.push_back(now_ms);
        while (!input_times_ms_.empty() && now_ms - input_times_ms_.front() > 1000) input_times_ms_.pop_front();
    }
    int GetInputFrameRate() const override { return static_cast<int>(input_times_ms_.size()); }

    void OnSendEncodedImage(
        const webrtc::EncodedImage& image, const webrtc::CodecSpecificInfo*) override
    {
        if (image.size() != 0) {
            outputs.push_back({NowMs(), image, std::nullopt});
            keyframes += IsKeyframe(image);
            if (on_encoded) on_encoded(image);
        }
    }

    Result OnEncodedImage(const webrtc::EncodedImage& image, const webrtc::CodecSpecificInfo* info) override
    {
        if (wire_sender) return wire_sender->SweepSendEncodedImage(image, info);
        return Result(Result::OK);
    }

    void OnFrameDropped(StreamDrop reason) override
    {
        drops.push_back({NowMs(), reason});
        if (on_dropped) on_dropped(reason);
    }

    void OnFrameDropped(uint32_t timestamp, int, bool) override
    {
        encoder_drop_timestamps.push_back(timestamp);
    }

    void OnEncoderImplementationChanged(webrtc::EncoderImplementation implementation) override
    {
        backend = implementation.name;
    }

    void OnBitrateAllocationUpdated(
        const webrtc::VideoCodec&, const webrtc::VideoBitrateAllocation& allocation) override
    {
        allocations.emplace_back(NowMs(), allocation.get_sum_bps());
    }

    void OnEncoderConfigurationChanged(std::vector<webrtc::VideoStream>, bool,
        webrtc::VideoEncoderConfig::ContentType, int) override {}
    void OnBitrateAllocationUpdated(const webrtc::VideoBitrateAllocation&) override {}
    void OnVideoLayersAllocationUpdated(webrtc::VideoLayersAllocation) override {}
    void OnEncodedFrameTimeMeasured(int, int) override {}
    void OnEncoderReconfigured(const webrtc::VideoEncoderConfig&,
        const std::vector<webrtc::VideoStream>&) override {}
    void OnAdaptationChanged(webrtc::VideoAdaptationReason,
        const webrtc::VideoAdaptationCounters&, const webrtc::VideoAdaptationCounters&) override
    {
        ++adaptation_changes;
    }
    void ClearAdaptationStats() override {}
    void UpdateAdaptationSettings(AdaptationSettings, AdaptationSettings quality) override
    {
        // WebRTC's resource manager reports quality adaptation as enabled only while its own
        // QualityScaler or BandwidthQualityScaler runs.
        builtin_quality_scaling |= quality.framerate_scaling_enabled || quality.resolution_scaling_enabled;
    }
    void OnMinPixelLimitReached() override {}
    void OnInitialQualityResolutionAdaptDown() override {}
    void OnSuspendChange(bool) override {}

    std::vector<Output> outputs;
    std::vector<DropEvent> drops;
    std::vector<uint32_t> encoder_drop_timestamps;
    std::vector<std::pair<int64_t, uint32_t>> allocations;
    std::string backend;
    size_t keyframes = 0;
    size_t adaptation_changes = 0;
    bool builtin_quality_scaling = false;
    LibWebRtcVideoSession* wire_sender = nullptr;
    std::function<void(const webrtc::EncodedImage&)> on_encoded;
    std::function<void(StreamDrop)> on_dropped;

private:
    webrtc::Clock& clock_;
    const int64_t start_ms_;
    std::deque<int64_t> input_times_ms_;
};

webrtc::VideoEncoderConfig ScreenConfig(const EncoderSpec& encoder, int bitrate, int fps,
    bool quality_scaling_allowed = false)
{
    webrtc::VideoEncoderConfig config;
    config.codec_type = NativeVideoCodecType(encoder.codec);
    config.video_format = webrtc::SdpVideoFormat(std::string(NativeVideoCodecName(encoder.codec)));
    config.content_type = webrtc::VideoEncoderConfig::ContentType::kScreen;
    config.number_of_streams = 1;
    config.max_bitrate_bps = bitrate;
    config.frame_drop_enabled = true;
    config.is_quality_scaling_allowed = quality_scaling_allowed;
    if (encoder.codec == NativeVideoCodec::Av1) {
        webrtc::VideoCodecAV1 av1_settings{};
        av1_settings.automatic_resize_on = quality_scaling_allowed;
        config.encoder_specific_settings =
            webrtc::make_ref_counted<webrtc::VideoEncoderConfig::Av1EncoderSpecificSettings>(
                av1_settings);
    }
    webrtc::VideoStream stream;
    stream.width = kWidth;
    stream.height = kHeight;
    stream.max_framerate = fps;
    stream.min_bitrate_bps = 150'000;
    stream.target_bitrate_bps = bitrate;
    stream.max_bitrate_bps = bitrate;
    stream.max_qp = 56;
    stream.active = true;
    config.simulcast_layers.push_back(std::move(stream));
    return config;
}

struct Input {
    int64_t time_ms;
    uint32_t rtp_timestamp;
    bool admitted;
    int source_wants_fps;
    uint64_t mft_empty;
    uint64_t mft_errors;
};

using InputIndices = std::unordered_map<uint32_t, int>;

class LumaQuality final : public webrtc::DecodedImageCallback {
public:
    LumaQuality(const Document& document, Workload workload, const InputIndices& indices,
        std::unordered_map<uint32_t, Output*> outputs)
        : document_(document), workload_(workload), indices_(indices),
          reference_(kWidth * kHeight), outputs_(std::move(outputs)) {}

    int32_t Decoded(webrtc::VideoFrame& frame) override
    {
        if (NeedsScore(frame.rtp_timestamp())) {
            const auto decoded = frame.video_frame_buffer()->ToI420();
            if (decoded) {
                Score(frame.rtp_timestamp(), decoded->DataY(), decoded->StrideY(),
                    decoded->width(), decoded->height());
            }
        }
        return 0;
    }

    bool NeedsScore(uint32_t rtp) const { return outputs_.contains(rtp); }

    bool Score(uint32_t rtp, const uint8_t* luma, int stride, int width, int height)
    {
        auto* output = outputs_.at(rtp);
        if (width > kWidth || height > kHeight || width <= 0 || height <= 0 || output->psnr) {
            return false;
        }
        document_.Render(workload_, indices_.at(rtp), reference_.data(), kWidth);
        // Match the source's centered, even-aligned crop before comparing luma.
        const int left = ((kWidth - width) / 2) & ~1;
        const int top = ((kHeight - height) / 2) & ~1;
        output->psnr = libyuv::CalcFramePsnr(reference_.data() + top * kWidth + left,
            kWidth, luma, stride, width, height);
        return true;
    }

private:
    const Document& document_;
    const Workload workload_;
    const InputIndices& indices_;
    std::vector<uint8_t> reference_;
    const std::unordered_map<uint32_t, Output*> outputs_;
};

bool ScoreAv1(const webrtc::Environment& env, const std::vector<Output>& outputs,
    LumaQuality& quality)
{
    auto factory = webrtc::CreateBuiltinVideoDecoderFactory();
    auto decoder = factory->Create(env, webrtc::SdpVideoFormat("AV1"));
    webrtc::VideoDecoder::Settings settings;
    settings.set_codec_type(webrtc::kVideoCodecAV1);
    settings.set_max_render_resolution({kWidth, kHeight});
    if (!decoder || !decoder->Configure(settings) || decoder->RegisterDecodeCompleteCallback(&quality) != 0) {
        return false;
    }
    bool decoded = true;
    for (const auto& output : outputs) {
        if (decoder->Decode(output.image, 0) != WEBRTC_VIDEO_CODEC_OK) {
            decoded = false;
        }
    }
    return decoder->Release() == WEBRTC_VIDEO_CODEC_OK && decoded;
}

bool ScoreHardware(NativeVideoCodec codec, const std::vector<Output>& outputs, LumaQuality& quality)
{
    Microsoft::WRL::ComPtr<ID3D11Device> device;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> context;
    constexpr UINT flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    constexpr D3D_FEATURE_LEVEL feature = D3D_FEATURE_LEVEL_11_1;
    if (FAILED(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, flags,
            &feature, 1, D3D11_SDK_VERSION, &device, nullptr, &context))) {
        std::cerr << "PSNR: D3D11 video device cannot be created\n";
        return false;
    }
    Microsoft::WRL::ComPtr<ID3D10Multithread> multithread;
    if (SUCCEEDED(device.As(&multithread))) {
        multithread->SetMultithreadProtected(TRUE);
    }
    const auto& first = outputs.front().image;
    bool hung = false;
    auto decoder = LeavableHardwareDecoder::Create(device, first._encodedWidth, first._encodedHeight, codec, hung);
    if (!decoder) {
        std::cerr << "PSNR: no hardware decoder\n";
        return false;
    }

    Microsoft::WRL::ComPtr<ID3D11Texture2D> staging;
    D3D11_TEXTURE2D_DESC shape{};
    for (size_t i = 0; i < outputs.size(); ++i) {
        const auto& image = outputs[i].image;
        const LeavableHardwareDecoder::Picture picture = decoder->Decode(image.data(), image.size());
        if (picture.status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            std::cerr << "PSNR: the decoder failed\n";
            return false;
        }
        if (!picture.nv12) {
            continue;
        }
        const auto input_index = picture.input_index;
        if (!input_index || *input_index > i) {
            std::cerr << "PSNR: MFT did not return a valid input sample time\n";
            return false;
        }
        const auto& source_image = outputs[*input_index].image;
        if (!quality.NeedsScore(source_image.RtpTimestamp())) {
            continue;
        }
        if (!staging || shape.Width != source_image._encodedWidth || shape.Height != source_image._encodedHeight) {
            shape = {source_image._encodedWidth, source_image._encodedHeight, 1, 1,
                DXGI_FORMAT_NV12, {1, 0}, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ, 0};
            if (FAILED(device->CreateTexture2D(&shape, nullptr, staging.ReleaseAndGetAddressOf()))) {
                std::cerr << "PSNR: NV12 staging texture cannot be created\n";
                return false;
            }
        }
        const D3D11_BOX box{0, 0, 0, shape.Width, shape.Height, 1};
        context->CopySubresourceRegion(staging.Get(), 0, 0, 0, 0, picture.nv12.Get(), picture.subresource, &box);
        D3D11_MAPPED_SUBRESOURCE mapped{};
        if (FAILED(context->Map(staging.Get(), 0, D3D11_MAP_READ, 0, &mapped))) {
            std::cerr << "PSNR: NV12 staging texture cannot be mapped\n";
            return false;
        }
        const bool scored = quality.Score(source_image.RtpTimestamp(),
            static_cast<const uint8_t*>(mapped.pData), static_cast<int>(mapped.RowPitch),
            static_cast<int>(shape.Width), static_cast<int>(shape.Height));
        context->Unmap(staging.Get(), 0);
        if (!scored) {
            std::cerr << "PSNR: MFT output sample time was duplicated or dimensions were invalid\n";
            return false;
        }
    }
    return true;
}

/// A picture the decoder kept for one frame costs that one frame, not every one until the next key
/// frame (docs/bugs/a-drained-decoder-waited-for-a-key-frame.md).
bool HeldPictureCostsOneFrame()
{
    constexpr int kFrames = 60, kHeldAt = 20;
    Microsoft::WRL::ComPtr<ID3D11Device> device;
    constexpr D3D_FEATURE_LEVEL feature = D3D_FEATURE_LEVEL_11_1;
    if (FAILED(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, &feature, 1,
            D3D11_SDK_VERSION, &device, nullptr, nullptr))) return false;
    Microsoft::WRL::ComPtr<ID3D10Multithread> multithread;
    if (SUCCEEDED(device.As(&multithread))) multithread->SetMultithreadProtected(TRUE);
    const Document document;
    std::vector<uint8_t> luma(kWidth * kHeight);
    const std::vector<uint8_t> chroma(kWidth * kHeight / 2, 128);
    std::string error;
    auto encoder = MediaFoundationH264Encoder::Create(kWidth, kHeight, 30, 2'000'000, error);
    auto decoder = MediaFoundationH264Decoder::Create(device.Get(), kWidth, kHeight, error);
    if (!encoder || !decoder) {
        std::cerr << error << '\n';
        return false;
    }
    int fed = 0, pictures = 0, keyframes = 0;
    for (int i = 0; i < kFrames; ++i) {
        document.Render(Workload::Scroll, i, luma.data(), kWidth);
        EncodedFrame frame;
        if (encoder->EncodeNv12(luma.data(), kWidth, chroma.data(), kWidth, i * 33'333LL, i == 0,
                static_cast<uint32_t>(i) * 3000u, frame) != OMNI_WEBRTC_MEDIA_STATUS_OK) return false;
        if (frame.data.empty()) continue;
        if (fed > kHeldAt) keyframes += frame.frame_type == webrtc::VideoFrameType::kVideoFrameKey;
        if (fed++ == kHeldAt) decoder->SweepHoldNextPicture();
        Microsoft::WRL::ComPtr<ID3D11Texture2D> surface;
        UINT subresource = 0;
        bool produced = false;
        if (decoder->Decode(frame.data.data(), frame.data.size(), surface, subresource, produced) !=
            OMNI_WEBRTC_MEDIA_STATUS_OK) return false;
        pictures += produced;
    }
    std::cout << "h264: fed " << fed << ", pictures " << pictures
              << ", key frames after the held one " << keyframes << '\n';
    // One more late picture may come by chance: the decoder holds one now and then by itself.
    if (fed <= kHeldAt + 20 || keyframes != 0 || pictures < fed - 2) return false;
    return true;
}

/// HEVC decoded on every card that can (omni_d3d11_hevc_decoder.h): the right picture for each access unit at
/// once, through a change of size; a lost picture and a broken stream end in an error, not in a wrong picture
/// or a crash, and the next key frame brings the picture back.
class HevcOnOneCard {
public:
    explicit HevcOnOneCard(IDXGIAdapter1* adapter)
    {
        constexpr D3D_FEATURE_LEVEL feature = D3D_FEATURE_LEVEL_11_1;
        if (FAILED(D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, nullptr,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, &feature, 1,
                D3D11_SDK_VERSION, &device_, nullptr, &context_))) return;
        Microsoft::WRL::ComPtr<ID3D10Multithread> multithread;
        if (SUCCEEDED(device_.As(&multithread))) multithread->SetMultithreadProtected(TRUE);
    }

    bool Decodes() const { return omni_media::D3D11DecodesHevc(device_.Get()); }
    bool Lost() const { return FAILED(device_->GetDeviceRemovedReason()); }

    std::unique_ptr<omni_media::D3D11HevcDecoder> Open()
    {
        std::string error;
        auto decoder = omni_media::D3D11HevcDecoder::Create(device_.Get(), error);
        if (!decoder) std::cerr << error << '\n';
        return decoder;
    }

    struct Unit {
        int width = 0, height = 0;
        bool key = false;
        std::vector<uint8_t> luma, data;
    };

    /// Mean square error of the shown part against the source; negative = not that picture.
    double Error(const omni_media::D3D11HevcDecoder::Picture& picture, const Unit& unit)
    {
        if (picture.visible.width != unit.width || picture.visible.height != unit.height) {
            std::cerr << "shown " << picture.visible.width << 'x' << picture.visible.height << '\n';
            return -1;
        }
        const D3D11_TEXTURE2D_DESC shape{static_cast<UINT>(unit.width), static_cast<UINT>(unit.height), 1, 1,
            DXGI_FORMAT_NV12, {1, 0}, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ, 0};
        Microsoft::WRL::ComPtr<ID3D11Texture2D> staging;
        if (FAILED(device_->CreateTexture2D(&shape, nullptr, &staging))) return -1;
        const UINT x = static_cast<UINT>(picture.visible.x), y = static_cast<UINT>(picture.visible.y);
        const D3D11_BOX box{x, y, 0, x + shape.Width, y + shape.Height, 1};
        context_->CopySubresourceRegion(staging.Get(), 0, 0, 0, 0, picture.texture.Get(), picture.subresource, &box);
        D3D11_MAPPED_SUBRESOURCE mapped{};
        if (FAILED(context_->Map(staging.Get(), 0, D3D11_MAP_READ, 0, &mapped))) return -1;
        double sum = 0;
        for (int row = 0; row < unit.height; ++row) {
            const uint8_t* got = static_cast<const uint8_t*>(mapped.pData) + static_cast<size_t>(row) * mapped.RowPitch;
            const uint8_t* want = unit.luma.data() + static_cast<size_t>(row) * unit.width;
            for (int column = 0; column < unit.width; ++column) {
                const int difference = got[column] - want[column];
                sum += difference * difference;
            }
        }
        context_->Unmap(staging.Get(), 0);
        return sum / (static_cast<double>(unit.width) * unit.height);
    }

private:
    Microsoft::WRL::ComPtr<ID3D11Device> device_;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> context_;
};

/// Access units with their sources. From NVIDIA's encoder the picture is of any size, cut out of whole
/// blocks; Media Foundation's is given sides that are multiples of 16.
bool HevcStream(int width, int height, int frames, bool nvenc, std::vector<HevcOnOneCard::Unit>& units)
{
    std::string error;
    std::unique_ptr<omni_media::NvencSession> nvidia;
    std::unique_ptr<MediaFoundationH264Encoder> other;
    if (nvenc) {
        nvidia = omni_media::NvencSession::Create(omni_media::NvencCodec::Hevc, width, height, 30, 6'000'000, error);
    } else {
        width -= width % 16;
        height -= height % 16;
        other = MediaFoundationH264Encoder::Create(width, height, 30, 6'000'000, error, 0, NativeVideoCodec::H265);
    }
    if (!nvidia && !other) {
        std::cerr << error << '\n';
        return false;
    }
    std::map<uint32_t, std::vector<uint8_t>> sources;
    const std::vector<uint8_t> chroma(static_cast<size_t>(width) * height / 2, 128);
    for (int i = 0; i < frames; ++i) {
        std::vector<uint8_t> luma(static_cast<size_t>(width) * height);
        for (int y = 0; y < height; ++y) {
            for (int x = 0; x < width; ++x) {
                luma[static_cast<size_t>(y) * width + x] = static_cast<uint8_t>(
                    40 + (x + i * 5) % 160 + (((x / 32) + (y + i * 3) / 32) % 2) * 40);
            }
        }
        const uint32_t time = static_cast<uint32_t>(i) * 3000u;
        HevcOnOneCard::Unit unit{width, height, false, {}, {}};
        uint32_t source = time;
        if (nvidia) {
            omni_media::NvencFrame frame;
            if (!nvidia->Encode(luma.data(), width, chroma.data(), width, i == 0, time, frame, error)) return false;
            unit.data = std::move(frame.data);
            unit.key = frame.keyframe;
        } else {
            EncodedFrame frame;
            if (other->EncodeNv12(luma.data(), width, chroma.data(), width, i * 33'333LL, i == 0, time, frame) !=
                OMNI_WEBRTC_MEDIA_STATUS_OK) return false;
            unit.data = std::move(frame.data);
            unit.key = frame.frame_type == webrtc::VideoFrameType::kVideoFrameKey;
            source = frame.rtp_timestamp;
        }
        sources.emplace(time, std::move(luma));
        if (unit.data.empty()) continue;
        unit.luma = sources[source];
        units.push_back(std::move(unit));
    }
    return units.size() > 10 && units.front().key;
}

bool HevcDecodesOnTheCard()
{
    using Unit = HevcOnOneCard::Unit;
    using Shown = std::optional<omni_media::D3D11HevcDecoder::Picture>;
    std::vector<std::vector<Unit>> streams;
    for (const bool nvenc : {true, false}) {
        std::vector<Unit> stream;
        bool encoded = true;
        for (const auto& [width, height] : {std::pair{1280, 720}, {640, 360}, {1920, 1080}}) {
            encoded = encoded && HevcStream(width, height, 40, nvenc, stream);
        }
        if (encoded) streams.push_back(std::move(stream));
    }
    if (streams.empty()) {
        std::cout << "SKIP: nothing here encodes HEVC\n";
        return true;
    }

    Microsoft::WRL::ComPtr<IDXGIFactory1> factory;
    if (FAILED(CreateDXGIFactory1(IID_PPV_ARGS(&factory)))) return false;
    Microsoft::WRL::ComPtr<IDXGIAdapter1> adapter;
    int cards = 0;
    for (UINT n = 0; factory->EnumAdapters1(n, adapter.ReleaseAndGetAddressOf()) == S_OK; ++n) {
        DXGI_ADAPTER_DESC1 about{};
        HevcOnOneCard card(adapter.Get());
        if (FAILED(adapter->GetDesc1(&about)) || (about.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) != 0 || !card.Decodes()) continue;
        ++cards;
        for (const std::vector<Unit>& stream : streams) {
            auto decoder = card.Open();
            if (!decoder) return false;
            double worst = 0;
            int64_t decode_us = 0;
            for (size_t i = 0; i < stream.size(); ++i) {
                Shown shown;
                const auto started = std::chrono::steady_clock::now();
                const bool ok = decoder->Decode(stream[i].data.data(), stream[i].data.size(), shown);
                decode_us += std::chrono::duration_cast<std::chrono::microseconds>(
                    std::chrono::steady_clock::now() - started).count();
                const double error = ok && shown ? card.Error(*shown, stream[i]) : -1;
                if (error < 0 || error > 60) {
                    std::cerr << "picture " << i << " of " << stream.size() << ": error " << error << ' '
                              << decoder->LastError() << '\n';
                    return false;
                }
                worst = std::max(worst, error);
            }

            // A picture is lost: what refers to it is refused.
            Shown shown;
            size_t lost = 0;
            bool refused = false;
            for (; lost < 12 && !refused; ++lost) {
                if (lost != 5) refused = !decoder->Decode(stream[lost].data.data(), stream[lost].data.size(), shown);
            }
            if (!refused || lost != 7) {
                std::cerr << "a lost picture was not noticed: " << lost << '\n';
                return false;
            }
            if (!decoder->Decode(stream[0].data.data(), stream[0].data.size(), shown) || !shown ||
                card.Error(*shown, stream[0]) > 60) {
                std::cerr << "no picture from the key frame after the loss: " << decoder->LastError() << '\n';
                return false;
            }

            // A broken stream. Mostly the first bytes, where the headers are.
            std::mt19937 random(1);
            int errors = 0;
            constexpr int kBroken = 400;
            for (int i = 0; i < kBroken; ++i) {
                std::vector<uint8_t> unit = stream[i % 3].data;
                for (int k = 0; k < 1 + i % 4; ++k) {
                    unit[random() % (i % 5 == 0 ? unit.size() : std::min<size_t>(unit.size(), 120))] =
                        static_cast<uint8_t>(random());
                }
                if (i % 7 == 0) unit.resize(1 + random() % unit.size());
                errors += !decoder->Decode(unit.data(), unit.size(), shown);
            }
            if (card.Lost()) {
                std::cerr << "a broken stream took the device down\n";
                return false;
            }
            if (!decoder->Decode(stream[0].data.data(), stream[0].data.size(), shown) || !shown ||
                card.Error(*shown, stream[0]) > 60) {
                std::cerr << "no picture from the key frame after a broken stream: " << decoder->LastError() << '\n';
                return false;
            }
            std::cout << "card " << std::hex << about.VendorId << std::dec << ": " << stream.size()
                      << " pictures, worst error " << worst << ", " << decode_us / static_cast<int64_t>(stream.size())
                      << " us each, broken units refused " << errors << " of " << kBroken << '\n';
        }
    }
    if (cards == 0) std::cout << "SKIP: no card here decodes HEVC\n";
    return true;
}

/// A step of the rate is not a key frame
/// (docs/bugs/intel-key-frame-on-every-rate-step.md).
bool RateStepsAreNotKeyFrames()
{
    constexpr int kFrames = 150, kSettled = 90;
    const Document document;
    std::vector<uint8_t> luma(kWidth * kHeight);
    const std::vector<uint8_t> chroma(kWidth * kHeight / 2, 128);
    int measured = 0;
    for (const UINT vendor : {0x8086u, 0x10DEu}) {
        for (const auto codec : {NativeVideoCodec::H264, NativeVideoCodec::H265, NativeVideoCodec::Av1}) {
            std::string error;
            auto encoder = MediaFoundationH264Encoder::Create(kWidth, kHeight, 30, 2'000'000, error, vendor, codec);
            if (!encoder) continue;  // no such card here, or it does not encode this codec
            ++measured;
            int keyframes = 0;
            for (int i = 0; i < kFrames; ++i) {
                // Nudges of a few percent, as EncoderBitrateAdjuster gives about once a second.
                if (i % 3 == 0) (void)encoder->SetRates(i % 2 ? 1'940'000 : 2'060'000, 30);
                document.Render(Workload::Scroll, i, luma.data(), kWidth);
                EncodedFrame frame;
                if (encoder->EncodeNv12(luma.data(), kWidth, chroma.data(), kWidth, i * 33'333LL, i == 0,
                        static_cast<uint32_t>(i) * 3000u, frame) != OMNI_WEBRTC_MEDIA_STATUS_OK) return false;
                if (i >= kFrames - kSettled) {
                    keyframes += !frame.data.empty() && frame.frame_type == webrtc::VideoFrameType::kVideoFrameKey;
                }
            }
            std::cout << std::hex << vendor << std::dec << ' ' << NativeVideoCodecName(codec) << ": "
                      << keyframes << " key frames over " << kSettled / 3 << " rate steps\n";
            if (keyframes != 0) return false;
        }
    }
    if (measured == 0) std::cout << "no hardware encoder here\n";
    return true;
}

struct Point {
    int run;
    const EncoderSpec& encoder;
    const WorkloadSpec& workload;
    int bitrate;
    int fps;
};

std::string Prefix(const Point& point)
{
    std::ostringstream fields;
    fields << point.run << ',' << point.encoder.name << ',' << point.workload.name << ','
           << point.bitrate << ',' << point.fps << ',';
    return fields.str();
}

bool SweepPoint(const Point& point, const Document& document, std::ostream& summary,
    std::ostream& events)
{
    if (omni_webrtc_media_test_simulated_time_begin() != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return false;
    }
    struct SimulatedTimeScope {
        ~SimulatedTimeScope() { (void)omni_webrtc_media_test_simulated_time_end(); }
    } simulated_time;
    auto& clock = *g_simulated_time;
    const auto env = MakeOmniEnvironment();
    const auto advance = [&](int64_t ms) { clock.AdvanceTime(webrtc::TimeDelta::Millis(ms)); };
    Trace trace(env.clock());
    auto io = std::make_shared<OmniEncoderIoStats>();
    OmniVideoEncoderFactory factory(point.encoder.allow_hardware, 0, io, 0);
    auto allocator = webrtc::CreateBuiltinVideoBitrateAllocatorFactory();
    webrtc::VideoStreamEncoderSettings settings(webrtc::VideoEncoder::Capabilities(false));
    settings.encoder_factory = &factory;
    settings.bitrate_allocator_factory = allocator.get();
    auto queue = env.task_queue_factory().CreateTaskQueue(
        "screen-sweep", webrtc::TaskQueueFactory::Priority::HIGH);
    auto cadence = webrtc::FrameCadenceAdapterInterface::Create(
        &env.clock(), queue.get(), nullptr, clock.GetMainThread(), env.field_trials());
    OmniPushVideoSource source;
    webrtc::VideoStreamEncoder stream(env, static_cast<int>(webrtc::cpu_info::DetectNumberOfCores()), &trace, settings,
        std::make_unique<webrtc::OveruseFrameDetector>(env, &trace),
        std::move(cadence), std::move(queue),
        webrtc::VideoStreamEncoder::BitrateAllocationCallbackType::kVideoBitrateAllocation);
    stream.SetSink(&trace, true);
    stream.SetStartBitrate(point.bitrate);
    stream.ConfigureEncoder(ScreenConfig(point.encoder, point.bitrate, point.fps), 1'000);
    stream.SetSource(&source, webrtc::DegradationPreference::MAINTAIN_RESOLUTION);
    const auto rate = webrtc::DataRate::BitsPerSec(point.bitrate);
    stream.OnBitrateUpdated(rate, rate, 0, 0, 0);
    stream.SendKeyFrame();
    advance(0);

    std::vector<Input> inputs;
    InputIndices input_indices;
    webrtc::FramerateController source_pacer;
    int64_t warmup_end = -1;
    int64_t steady_start = -1;
    int64_t steady_end = -1;
    int fps_wants = 0;
    bool admitted_ok = true;
    bool wants_ok = true;
    for (int i = 0; ; ++i) {
        const auto now_ms = trace.NowMs();
        if (warmup_end < 0 && trace.outputs.size() >= kWarmupOutputs && trace.keyframes != 0) {
            warmup_end = now_ms;
            steady_start = warmup_end + kSettlingMs;
            steady_end = steady_start + kSteadyMs;
        }
        if ((warmup_end < 0 && now_ms >= kWarmupLimitMs) ||
            (steady_end >= 0 && now_ms >= steady_end + kTailMs) ||
            (trace.outputs.empty() && io->encode_errors.load() > 10)) {
            break;
        }
        const auto wants = source.wants();
        if (wants.max_framerate_fps != fps_wants) {
            fps_wants = wants.max_framerate_fps;
            source_pacer.Reset();
            source_pacer.SetMaxFramerate(fps_wants);
        }
        if (steady_start >= 0 && now_ms >= steady_start && now_ms < steady_end) {
            wants_ok &= fps_wants == point.fps;
        }
        const auto capture = env.clock().CurrentTime();
        const int64_t ntp_ms = env.clock().CurrentNtpInMilliseconds();
        const auto rtp = static_cast<uint32_t>(ntp_ms) * 90u;
        const auto previous_empty = io->encode_empty.load();
        const auto previous_errors = io->encode_errors.load();
        const bool admitted = !source_pacer.ShouldDropFrame(capture.us() * 1000);
        if (admitted) {
            auto buffer = webrtc::I420Buffer::Create(kWidth, kHeight);
            std::memset(buffer->MutableDataU(), 128, buffer->StrideU() * buffer->ChromaHeight());
            std::memset(buffer->MutableDataV(), 128, buffer->StrideV() * buffer->ChromaHeight());
            document.Render(point.workload.kind, i, buffer->MutableDataY(), buffer->StrideY());
            auto frame = webrtc::VideoFrame::Builder().set_video_frame_buffer(buffer)
                .set_timestamp_us(capture.us()).set_ntp_time_ms(ntp_ms).build();
            admitted_ok &= source.PushFrame(frame);
            input_indices.emplace(rtp, i);
        }
        advance(0);
        inputs.push_back({now_ms, rtp, admitted, fps_wants,
            io->encode_empty.load() - previous_empty, io->encode_errors.load() - previous_errors});
        advance((i + 1) * 1000 / kCaptureFps - i * 1000 / kCaptureFps);
    }
    stream.Stop();
    const auto prefix = Prefix(point);
    const auto steady = [&](int64_t ms) { return steady_start >= 0 && ms >= steady_start && ms < steady_end; };
    std::unordered_map<uint32_t, Output*> scored;
    for (auto& output : trace.outputs) {
        const uint32_t rtp = output.image.RtpTimestamp();
        const auto matched = input_indices.find(rtp);
        if (matched != input_indices.end() && !IsKeyframe(output.image) && steady(inputs[matched->second].time_ms)) {
            scored.emplace(rtp, &output);
        }
    }
    const size_t score_target = scored.size();
    LumaQuality quality(document, point.workload.kind, input_indices, std::move(scored));
    const bool quality_ok = score_target == 0 || (point.encoder.codec == NativeVideoCodec::Av1
        ? ScoreAv1(env, trace.outputs, quality) : ScoreHardware(point.encoder.codec, trace.outputs, quality));
    size_t submitted = 0, admitted = 0, encoded = 0, steady_keys = 0, bytes = 0;
    size_t size_drops = 0, busy_drops = 0, other_drops = 0, missing_timestamp = 0;
    size_t duplicate_drop_notifications = 0;
    uint64_t empty = 0, errors = 0;
    size_t qp_count = 0, psnr_count = 0;
    double qp_sum = 0, psnr_sum = 0;
    uint32_t width = 0, height = 0;
    for (const auto& input : inputs) {
        events << prefix << "submitted," << input.time_ms << ',' << input.time_ms << ','
               << input.rtp_timestamp << ',' << steady(input.time_ms) << ',' << input.admitted
               << ",," << input.mft_empty << ',' << input.mft_errors << ",,,,,,,"
               << input.source_wants_fps << ",\n";
        if (steady(input.time_ms)) {
            ++submitted;
            admitted += input.admitted;
            empty += input.mft_empty;
            errors += input.mft_errors;
        }
    }
    size_t encoder_drop_index = 0;
    std::set<std::pair<uint32_t, StreamDrop>> counted_drops;
    for (const auto& drop : trace.drops) {
        std::optional<uint32_t> rtp;
        std::optional<int64_t> capture;
        if (drop.reason == StreamDrop::kEncoder && encoder_drop_index < trace.encoder_drop_timestamps.size()) {
            rtp = trace.encoder_drop_timestamps[encoder_drop_index++];
        } else {
            // The pre-encode observer supplies a reason only. The simulated queues
            // process one submission at its capture tick before the next frame arrives.
            const auto input = std::lower_bound(inputs.begin(), inputs.end(), drop.time_ms,
                [](const Input& frame, int64_t ms) { return frame.time_ms < ms; });
            if (input != inputs.end() && input->time_ms == drop.time_ms && input->admitted) {
                rtp = input->rtp_timestamp;
            }
        }
        if (rtp && input_indices.contains(*rtp)) {
            capture = inputs[input_indices.at(*rtp)].time_ms;
        }
        const bool in_window = steady(capture.value_or(drop.time_ms));
        events << prefix << "webrtc_drop," << drop.time_ms << ',';
        if (capture) events << *capture;
        events << ',';
        if (rtp) events << *rtp;
        events << ',' << in_window << ",," << DropName(drop.reason) << ",,,,,,,,,,\n";
        if (in_window) {
            missing_timestamp += !capture.has_value();
            // WebRTC can report an encoder drop again when its pending-frame adapter
            // evicts the same RTP timestamp. Keep every event, but count that frame once.
            if (rtp && !counted_drops.emplace(*rtp, drop.reason).second) {
                ++duplicate_drop_notifications;
                continue;
            }
            size_drops += drop.reason == StreamDrop::kMediaOptimization;
            busy_drops += drop.reason == StreamDrop::kEncoderQueue;
            other_drops += drop.reason != StreamDrop::kMediaOptimization && drop.reason != StreamDrop::kEncoderQueue;
        }
    }
    for (const auto& output : trace.outputs) {
        const auto& image = output.image;
        const auto match = input_indices.find(image.RtpTimestamp());
        const bool key = IsKeyframe(image);
        const auto capture_ms = match == input_indices.end() ? -1 : inputs[match->second].time_ms;
        const bool in_window = steady(capture_ms);
        events << prefix << "encoded," << output.time_ms << ',' << capture_ms << ','
               << image.RtpTimestamp() << ',' << in_window << ",,,,," << image.size() << ',';
        if (image.qp_ >= 0) events << image.qp_;
        events << ',' << key << ',' << image._encodedWidth << ',' << image._encodedHeight << ',';
        if (output.psnr) events << *output.psnr;
        events << ",,\n";
        missing_timestamp += match == input_indices.end();
        if (!in_window || key) {
            steady_keys += in_window && key;
            continue;
        }
        ++encoded;
        bytes += image.size();
        width = image._encodedWidth;
        height = image._encodedHeight;
        if (image.qp_ >= 0) {
            ++qp_count;
            qp_sum += image.qp_;
        }
        if (output.psnr) {
            ++psnr_count;
            psnr_sum += *output.psnr;
        }
    }
    uint32_t allocation_min = std::numeric_limits<uint32_t>::max(), allocation_max = 0;
    for (size_t i = 0; i < trace.allocations.size(); ++i) {
        const auto [time_ms, allocation] = trace.allocations[i];
        events << prefix << "allocation," << time_ms << ",,," << steady(time_ms)
               << ",,,,,,,,,,,," << allocation << '\n';
        if (steady_start >= 0 && time_ms < steady_end &&
            (i + 1 == trace.allocations.size() || trace.allocations[i + 1].first > steady_start)) {
            allocation_min = std::min(allocation_min, allocation);
            allocation_max = std::max(allocation_max, allocation);
        }
    }
    const bool ok = warmup_end >= 0 && admitted_ok && wants_ok && missing_timestamp == 0 &&
        allocation_max > 0;
    const char* status = warmup_end < 0 ? "warmup_timeout" : ok ? "ok" : "invalid";
    summary << prefix << status << ",\"" << trace.backend << "\"," << warmup_end << ',' << steady_start
            << ',' << steady_end << ',' << submitted << ',' << admitted << ',' << size_drops << ','
            << busy_drops << ',' << other_drops << ',' << empty << ',' << errors << ',' << steady_keys
            << ',' << encoded << ',' << static_cast<double>(encoded) / (kSteadyMs / 1000.0) << ',';
    if (encoded) summary << static_cast<double>(bytes) / encoded;
    summary << ',' << qp_count << ',';
    if (qp_count) summary << qp_sum / qp_count;
    summary << ',' << psnr_count << ',';
    if (psnr_count) summary << psnr_sum / psnr_count;
    summary << ',' << width << ',' << height << ',' << missing_timestamp << ','
            << (allocation_max ? allocation_min : 0) << ',' << allocation_max << ','
            << (quality_ok && psnr_count == score_target) << ',' << duplicate_drop_notifications << '\n';
    std::cout << prefix << status << " " << trace.backend << " warmup=" << warmup_end
              << " sent=" << admitted << '/' << submitted << " encoded=" << encoded
              << " drops=" << size_drops << '/' << busy_drops << '/' << other_drops
              << " empty=" << empty << " psnr_frames=" << psnr_count
              << " alloc=" << allocation_max << " unmatched=" << missing_timestamp << std::endl;
    return ok;
}

// ---------------------------------------------------------------------------------------------
// Adaptive mode: configured 30 fps, no forced cap, WebRTC's own adaptation decides.
//
// Variants:
//   off   today's product: is_quality_scaling_allowed = false, constant 30 fps source.
//   a     is_quality_scaling_allowed = true (AV1: automatic_resize_on = true), constant source.
//         Under MAINTAIN_RESOLUTION the resource manager starts neither QualityScaler nor
//         BandwidthQualityScaler (IsResolutionScalingEnabled), so this is expected to equal `off`;
//         Trace::builtin_quality_scaling records whether either scaler started.
//   ab    a + zero-hertz: the source sets constraints {min_fps 0, max_fps 30} and delivers a frame
//         only when the picture changes (the frame cadence adapter repeats it).
//   qs    a + upstream QualityScalerResource attached as an extra adaptation resource, fed with
//         every encoded frame's QP and every drop. Under MAINTAIN_RESOLUTION its overuse lowers
//         the frame rate by 2/3 per step. This is the smallest change that makes the QP scaler
//         act on a screen share; nothing in the product does it.
//   qszh  qs + zero-hertz as in ab.
//   qst   qs with thresholds tuned from the phase-1 fixed-cap data (hardware encoders only).
// ---------------------------------------------------------------------------------------------

struct VariantSpec {
    const char* name;
    bool quality_scaling_allowed;
    bool zero_hertz;
    bool quality_scaler;
    bool tuned_thresholds;
};

constexpr VariantSpec kVariants[] = {
    {"off", false, false, false, false},
    {"a", true, false, false, false},
    {"ab", true, true, false, false},
    {"qs", true, false, true, false},
    {"qszh", true, true, true, false},
    {"qst", true, false, true, true},
};

/// QP thresholds the QualityScaler would use for this encoder. libaom and the HEVC MFT report
/// them in EncoderInfo::scaling_settings (145/205 base_q_idx, 24/37); the H.264 MFT reports
/// none because Omni does not trust its QP, so the upstream H.264 pair 24/37
/// (h264_encoder_impl.cc) stands in for "what the scaler would see".
webrtc::VideoEncoder::QpThresholds ScalerThresholds(const EncoderSpec& encoder, bool tuned)
{
    if (encoder.codec == NativeVideoCodec::Av1) {
        return {145, 205};
    }
    if (tuned) {
        // Phase-1, typing/scroll, 600 kbps: 30 fps sits at QP 38-41 (31-32 dB), 7 fps at
        // QP 26-29 (42-44 dB), 3 fps at QP 22-25. High 30 pushes the rate down until QP falls
        // under 30, low 22 lets it back up only once QP has room to spare.
        return {22, 30};
    }
    return {24, 37};
}

/// Change-driven capture: a new frame exists only when the picture changed.
int64_t ContentVersion(Workload kind, int capture_index)
{
    switch (kind) {
    case Workload::Static: return 0;
    case Workload::Typing: return capture_index * 1000 / kCaptureFps / 300;
    case Workload::Scroll:
    case Workload::FastScroll: return capture_index;
    }
    return capture_index;
}

/// Wraps the product source to remember its sink: zero-hertz needs the source to announce
/// {min_fps 0, max_fps N} through the sink, as a WebRTC capture track does.
class ConstrainedSource final : public webrtc::VideoSourceInterface<webrtc::VideoFrame> {
public:
    void AddOrUpdateSink(webrtc::VideoSinkInterface<webrtc::VideoFrame>* sink,
        const webrtc::VideoSinkWants& wants) override
    {
        sink_ = sink;
        inner_.AddOrUpdateSink(sink, wants);
    }
    void RemoveSink(webrtc::VideoSinkInterface<webrtc::VideoFrame>* sink) override
    {
        if (sink_ == sink) sink_ = nullptr;
        inner_.RemoveSink(sink);
    }
    bool PushFrame(const webrtc::VideoFrame& frame) { return inner_.PushFrame(frame); }
    webrtc::VideoSinkWants wants() const { return inner_.wants(); }
    bool Constrain(int max_fps)
    {
        if (!sink_) return false;
        webrtc::VideoTrackSourceConstraints constraints;
        constraints.min_fps = 0;
        constraints.max_fps = max_fps;
        sink_->OnConstraintsChanged(constraints);
        return true;
    }
    void Discarded()
    {
        if (sink_) sink_->OnDiscardedFrame();
    }

private:
    OmniPushVideoSource inner_;
    webrtc::VideoSinkInterface<webrtc::VideoFrame>* sink_ = nullptr;
};

struct RatePhase {
    int64_t length_ms;
    int bitrate;
    int forced_fps = 0;
};

enum class CadenceVariant { Off, Product, Retime, Fixed, Camera };

struct CadenceExperiment {
    CadenceVariant variant;
    int source_fps;
    std::ostream& phases;
    std::ostream& frames;
    std::ostream& rates;
    std::ostream& wire;
    std::string stream_path;
    bool verify;
    std::vector<std::pair<int64_t, bool>> encoder_inputs;
    std::vector<std::pair<int64_t, double>> gain_changes;
};

class CadenceProbeEncoder final : public webrtc::VideoEncoder {
public:
    CadenceProbeEncoder(std::unique_ptr<webrtc::VideoEncoder> inner, bool hardware,
        CadenceExperiment& experiment, const Trace& trace)
        : inner_(std::move(inner)),
          hardware_(hardware ? static_cast<OmniHardwareH264Encoder*>(inner_.get()) : nullptr),
          experiment_(experiment), trace_(trace)
    {
        if (hardware_ && (experiment_.variant == CadenceVariant::Off ||
                experiment_.variant == CadenceVariant::Retime)) hardware_->SweepDisableCadenceGain();
    }

    int InitEncode(const webrtc::VideoCodec* codec, const Settings& settings) override
    {
        configured_fps_ = codec->maxFramerate;
        applied_fps_ = configured_fps_;
        last_rates_.reset();
        const int status = inner_->InitEncode(codec, settings);
        WriteRate("init", RateControlParameters{}, codec->startBitrate * 1000, configured_fps_, {});
        return status;
    }

    int32_t RegisterEncodeCompleteCallback(webrtc::EncodedImageCallback* callback) override
    { return inner_->RegisterEncodeCompleteCallback(callback); }
    int32_t Release() override { return inner_->Release(); }
    EncoderInfo GetEncoderInfo() const override { return inner_->GetEncoderInfo(); }
    void OnPacketLossRateUpdate(float loss) override { inner_->OnPacketLossRateUpdate(loss); }
    void OnRttUpdate(int64_t rtt) override { inner_->OnRttUpdate(rtt); }
    void OnLossNotification(const LossNotification& loss) override { inner_->OnLossNotification(loss); }

    int32_t Encode(const webrtc::VideoFrame& frame,
        const std::vector<webrtc::VideoFrameType>* types) override
    {
        if (last_rates_ && applied_fps_ != experiment_.source_fps) {
            if (experiment_.variant == CadenceVariant::Retime) {
                ApplyRates("cadence", *last_rates_);
            } else {
                applied_fps_ = experiment_.source_fps;
                WriteRate("cadence_snapshot", *last_rates_, last_rates_->bitrate.get_sum_bps(),
                    last_rates_->framerate_fps, {});
            }
        }
        const uint64_t before = hardware_ ? hardware_->SweepAcceptedInputs() : 0;
        const int status = inner_->Encode(frame, types);
        if (hardware_ && hardware_->SweepCadenceGain() != gain_) {
            gain_ = hardware_->SweepCadenceGain();
            experiment_.gain_changes.emplace_back(trace_.NowMs(), gain_);
            if (last_rates_) WriteRate("gain", *last_rates_, last_rates_->bitrate.get_sum_bps(),
                last_rates_->framerate_fps, {});
        }
        const bool accepted = hardware_ ? hardware_->SweepAcceptedInputs() > before
                                        : status == WEBRTC_VIDEO_CODEC_OK;
        experiment_.encoder_inputs.emplace_back(trace_.NowMs(), accepted);
        return status;
    }

    void SetRates(const RateControlParameters& rates) override
    {
        last_rates_ = rates;
        ApplyRates("webrtc", rates);
    }

private:
    void ApplyRates(const char* event, const RateControlParameters& rates)
    {
        const int source_fps = experiment_.source_fps;
        RateControlParameters forwarded = rates;
        if (experiment_.variant == CadenceVariant::Retime) forwarded.framerate_fps = source_fps;
        inner_->SetRates(forwarded);
        SweepMftCadenceChange change;
        if (hardware_ && experiment_.variant == CadenceVariant::Retime && applied_fps_ != source_fps &&
            hardware_->SweepRateState()) {
            change = hardware_->SweepChangeCadence(source_fps);
        }
        applied_fps_ = source_fps;
        WriteRate(event, rates, forwarded.bitrate.get_sum_bps(), forwarded.framerate_fps, change);
    }

    void WriteRate(const char* event, const RateControlParameters& rates, uint32_t forwarded_bps,
        double forwarded_fps, const SweepMftCadenceChange& change)
    {
        auto& out = experiment_.rates;
        out << trace_.NowMs() << ',' << event << ',' << configured_fps_ << ','
            << experiment_.source_fps << ',' << rates.bitrate.get_sum_bps() << ','
            << rates.framerate_fps << ',' << rates.bandwidth_allocation.bps() << ','
            << forwarded_bps << ',' << forwarded_fps;
        const auto field = [&](const auto& value) { out << ','; if (value) out << *value; };
        const auto state = hardware_ ? hardware_->SweepRateState() : std::nullopt;
        field(state ? state->mean_bps : std::nullopt);
        field(state ? state->max_bps : std::nullopt);
        field(state ? state->buffer_bits : std::nullopt);
        field(state ? state->mode : std::nullopt);
        field(state ? state->codec_fps_ratio : std::nullopt);
        field(state ? std::make_optional(state->input_type_fps) : std::nullopt);
        field(state ? std::make_optional(state->output_type_fps) : std::nullopt);
        field(state ? std::make_optional(state->type_bps) : std::nullopt);
        field(state ? std::make_optional(state->sample_fps) : std::nullopt);
        field(state ? std::make_optional(state->mean_modifiable) : std::nullopt);
        field(state ? std::make_optional(state->rate_failures) : std::nullopt);
        out << ',' << change.method;
        field(change.codec_modifiable);
        field(change.codec_set);
        field(change.output_test);
        field(change.output_set);
        field(change.input_set);
        out << ',' << change.wall_ms << ',' << change.discarded_outputs;
        field(hardware_ ? std::make_optional(hardware_->SweepCadenceGain()) : std::nullopt);
        field(state ? std::make_optional(state->mean_ceiling_bps) : std::nullopt);
        out << '\n';
    }

    std::unique_ptr<webrtc::VideoEncoder> inner_;
    OmniHardwareH264Encoder* const hardware_;
    CadenceExperiment& experiment_;
    const Trace& trace_;
    int configured_fps_ = 0;
    int applied_fps_ = 0;
    double gain_ = 1;
    std::optional<RateControlParameters> last_rates_;
};

class CadenceProbeFactory final : public webrtc::VideoEncoderFactory {
public:
    CadenceProbeFactory(OmniVideoEncoderFactory& factory, const EncoderSpec& encoder,
        CadenceExperiment* experiment, const Trace& trace)
        : factory_(factory), encoder_(encoder), experiment_(experiment), trace_(trace) {}

    std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override
    { return factory_.GetSupportedFormats(); }

    std::unique_ptr<webrtc::VideoEncoder> Create(const webrtc::Environment& env,
        const webrtc::SdpVideoFormat& format) override
    {
        if (experiment_ && encoder_.allow_hardware && encoder_.codec == NativeVideoCodec::Av1) {
            return std::make_unique<CadenceProbeEncoder>(
                std::make_unique<OmniHardwareH264Encoder>(env.clock(), 0, nullptr, 0, encoder_.codec),
                true, *experiment_, trace_);
        }
        auto inner = factory_.Create(env, format);
        if (!inner || !experiment_) return inner;
        return std::make_unique<CadenceProbeEncoder>(std::move(inner),
            encoder_.allow_hardware, *experiment_, trace_);
    }

private:
    OmniVideoEncoderFactory& factory_;
    const EncoderSpec& encoder_;
    CadenceExperiment* const experiment_;
    const Trace& trace_;
};

struct AdaptiveRun {
    const char* schedule;
    const VariantSpec& variant;
    const EncoderSpec& encoder;
    const WorkloadSpec& workload;
    std::vector<RatePhase> phases;
    CadenceExperiment* experiment = nullptr;
};

constexpr int64_t kAdaptiveSteadyMs = 20'000;
constexpr int64_t kBinMs = 1'000;

struct AdaptiveInput {
    int64_t time_ms;
    uint32_t rtp_timestamp;
    bool pushed;
    int wants_fps;
};

struct CadenceWire {
    webrtc::Clock& clock;
    int64_t start_us;
    std::vector<std::pair<int64_t, size_t>> packets;

    static void Collect(void* context, const uint8_t*, size_t size)
    {
        auto& wire = *static_cast<CadenceWire*>(context);
        wire.packets.emplace_back(wire.clock.TimeInMicroseconds() - wire.start_us, size);
    }

    int64_t PeakWindowBits(int64_t first_end_us = 0, int64_t last_end_us = INT64_MAX) const
    {
        int64_t bytes = 0;
        int64_t peak = 0;
        size_t first = 0;
        for (const auto& [time, size] : packets) {
            bytes += size;
            while (time - packets[first].first >= 1'000'000) bytes -= packets[first++].second;
            if (time >= first_end_us && time < last_end_us) peak = std::max(peak, bytes);
        }
        return peak * 8;
    }
};

class CadenceReviewLog final : public webrtc::LogSink {
public:
    CadenceReviewLog() { webrtc::LogMessage::AddLogToStream(this, webrtc::LS_INFO); }
    ~CadenceReviewLog() override { webrtc::LogMessage::RemoveLogToStream(this); }
    void OnLogMessage(const std::string& message) override
    {
        if (message.find("media/mft-cadence gain ") != std::string::npos) ++changes;
    }
    int changes = 0;
};

class CadenceReviewOutput final : public webrtc::EncodedImageCallback {
public:
    explicit CadenceReviewOutput(LibWebRtcVideoSession& sender) : sender_(sender) {}

    Result OnEncodedImage(const webrtc::EncodedImage& image, const webrtc::CodecSpecificInfo* info) override
    {
        last = image;
        return sender_.SweepSendEncodedImage(image, info);
    }

    webrtc::EncodedImage last;

private:
    LibWebRtcVideoSession& sender_;
};

int RunCadenceReview(std::string_view name, NativeVideoCodec codec, const std::string& prefix)
{
    using FrameType = webrtc::VideoFrameType;
    constexpr int kRate = 600'000;
    constexpr int kWidthBefore = 960;
    constexpr int kHeightBefore = 544;
    if (omni_webrtc_media_test_simulated_time_begin() != OMNI_WEBRTC_MEDIA_STATUS_OK) return 1;
    struct SimulatedTimeScope {
        ~SimulatedTimeScope() { (void)omni_webrtc_media_test_simulated_time_end(); }
    } simulated_time;
    auto& clock = *g_simulated_time;
    const auto env = MakeOmniEnvironment();
    CadenceWire wire{env.clock(), env.clock().TimeInMicroseconds(), {}};
    std::string error;
    const std::string config = R"({"codec":")" + std::string(NativeVideoCodecName(codec)) +
        R"(","bitrate_bps":600000,"max_datagram_bytes":1000,"transport_ip_version":0})";
    auto sender = LibWebRtcVideoSession::Create(config, error);
    if (!sender) {
        std::cerr << error << '\n';
        return 1;
    }
    sender->SetPacketSink(&CadenceWire::Collect, &wire);
    sender->SweepFixLinkRate(kRate);
    clock.AdvanceTime(webrtc::TimeDelta::Zero());
    CadenceReviewLog log;
    CadenceReviewOutput output(*sender);
    auto io = std::make_shared<OmniEncoderIoStats>();
    OmniHardwareH264Encoder encoder(env.clock(), 0, io, 0, codec);
    webrtc::VideoCodec settings{};
    settings.codecType = NativeVideoCodecType(codec);
    settings.maxFramerate = 30;
    settings.startBitrate = kRate / 1000;
    settings.width = name == "resize" ? kWidthBefore : kWidth;
    settings.height = name == "resize" ? kHeightBefore : kHeight - 8;
    const webrtc::VideoEncoder::Settings encoder_settings(webrtc::VideoEncoder::Capabilities(false), 1, 1000);
    if (encoder.InitEncode(&settings, encoder_settings) != WEBRTC_VIDEO_CODEC_OK) return 1;
    if (encoder.RegisterEncodeCompleteCallback(&output) != WEBRTC_VIDEO_CODEC_OK) return 1;

    std::ofstream timeline(prefix + "-review.csv");
    if (!timeline) return 1;
    timeline << "stage,time_us,gain,mean_bps,type_fps,sample_fps,bytes,qp,key\n";
    Document document;
    webrtc::QpParser qp_parser;
    auto frame = webrtc::I420Buffer::Create(kWidth, kHeight);
    std::memset(frame->MutableDataU(), 128, frame->StrideU() * frame->ChromaHeight());
    std::memset(frame->MutableDataV(), 128, frame->StrideV() * frame->ChromaHeight());
    int64_t time_us = 0;
    int64_t scroll_time_us = 0;
    int texture_rows = 0;
    std::deque<std::pair<int64_t, int64_t>> delta_sizes;
    bool ok = true;
    const auto rates = [&](double fps, int bitrate = 600'000, int allocation = 600'000) {
        webrtc::VideoBitrateAllocation bitrates;
        ok &= bitrates.SetBitrate(0, 0, bitrate);
        encoder.SetRates(webrtc::VideoEncoder::RateControlParameters(
            bitrates, fps, webrtc::DataRate::BitsPerSec(allocation)));
    };
    const auto state = [&] { return *encoder.SweepRateState(); };
    const auto gain = [&] { return encoder.SweepCadenceGain(); };
    const auto push = [&](const char* stage, int64_t interval_us, Workload workload,
                          FrameType type = FrameType::kVideoFrameDelta) {
        time_us += interval_us;
        clock.AdvanceTime(webrtc::TimeDelta::Micros(interval_us));
        scroll_time_us += interval_us * (workload == Workload::FastScroll ? 2 : 1);
        document.Render(workload == Workload::FastScroll ? Workload::Scroll : workload,
            static_cast<int>(scroll_time_us * kCaptureFps / 1'000'000), frame->MutableDataY(), frame->StrideY());
        uint32_t noise = static_cast<uint32_t>(time_us);
        for (int y = 0; y < texture_rows; ++y) {
            auto* row = frame->MutableDataY() + (y + 128) * frame->StrideY() + 128;
            for (int x = 0; x < 192; ++x) {
                noise = noise * 1664525u + 1013904223u;
                row[x] = static_cast<uint8_t>(noise >> 24);
            }
        }
        const auto input = webrtc::VideoFrame::Builder().set_video_frame_buffer(frame)
            .set_timestamp_us(env.clock().TimeInMicroseconds())
            .set_rtp_timestamp(static_cast<uint32_t>(time_us * 90 / 1000)).build();
        const std::vector<FrameType> types{type};
        output.last = {};
        ok &= encoder.Encode(input, &types) == WEBRTC_VIDEO_CODEC_OK;
        clock.AdvanceTime(webrtc::TimeDelta::Zero());
        const auto snapshot = state();
        const auto qp = qp_parser.Parse(settings.codecType, 0, output.last.data(), output.last.size());
        if (output.last.size() != 0 && !IsKeyframe(output.last)) {
            delta_sizes.emplace_back(time_us, static_cast<int64_t>(output.last.size()) * 8);
        }
        while (!delta_sizes.empty() && delta_sizes.front().first <= time_us - 1'000'000) delta_sizes.pop_front();
        timeline << stage << ',' << time_us << ',' << gain() << ',' << snapshot.mean_bps.value_or(0)
            << ',' << snapshot.output_type_fps << ',' << snapshot.sample_fps << ','
            << output.last.size() << ',' << (qp ? static_cast<int>(*qp) : -1) << ',' << IsKeyframe(output.last) << '\n';
    };
    const auto feed = [&](const char* stage, int count, int fps, Workload workload = Workload::Scroll) {
        for (int i = 0; i < count; ++i) push(stage, (i + 1) * 1'000'000 / fps - i * 1'000'000 / fps, workload);
    };
    const auto check = [&](bool pass, const char* message) {
        if (!pass) std::cerr << name << " check failed: " << message << '\n';
        ok &= pass;
    };

    rates(30);
    const bool typing = name == "key" || name == "idle" || name == "jitter" || name == "rates" ||
        name == "saturate" || name == "burst_recovery" || name == "key_repeat" || name == "rate_retry" ||
        name == "resume" || name == "adapted_fps";
    feed("warmup", 120, 30, typing ? Workload::Typing : Workload::Scroll);
    const int64_t first_transition_us = time_us;
    int64_t recovery_us = 0;
    if (name == "adapted_fps") {
        io->source_fps_ceiling.store(15, std::memory_order_relaxed);
        rates(15);
        feed("limited", 90, 15, Workload::Typing);
        const auto limited_gain = gain();
        const auto limited_mean = state().mean_bps.value_or(0);
        check(limited_gain == 1 && limited_mean == kRate && state().output_type_fps == 30,
            "an adapted capture cap does not raise the mean");
        rates(3);
        feed("idle_under_limit", 24, 3, Workload::Typing);
        const auto limited_idle_gain = gain();
        check(limited_idle_gain == 5, "idle capture compensates up to the adapted cap");
        io->source_fps_ceiling.store(30, std::memory_order_relaxed);
        feed("idle_unrestricted", 24, 3, Workload::Typing);
        const auto unrestricted_idle_gain = gain();
        check(unrestricted_idle_gain == 10, "unrestricted idle capture keeps its original gain");
        recovery_us = time_us;
        rates(30);
        feed("recovery", 90, 30, Workload::Typing);
        check(gain() == 1, "recovered full cadence uses unity gain");
        std::cout << "MFT adapted FPS: limited gain=" << limited_gain << ", mean=" << limited_mean
                  << " bit/s, limited idle gain=" << limited_idle_gain
                  << ", unrestricted idle gain=" << unrestricted_idle_gain
                  << ", recovered gain=" << gain() << '\n';
    } else if (name == "key" || name == "idle") {
        const int low_fps = name == "idle" ? 2 : 3;
        rates(low_fps);
        feed("slow", low_fps * 8, low_fps, Workload::Typing);
        check(gain() == 10, "gain 10 before key request");
        recovery_us = time_us;
        push("requested_idr", 1'000'000 / low_fps, Workload::Typing, FrameType::kVideoFrameKey);
        check(IsKeyframe(output.last) && output.last.size() > 0 && state().mean_bps == kRate,
            "requested IDR at nominal MFT mean");
        if (name == "key") {
            feed("restored", 1, low_fps, Workload::Typing);
            check(gain() == 10 && state().mean_bps == kRate * 10, "gain restored on the next delta");
            feed("slow", low_fps * 3, low_fps, Workload::Typing);
            encoder.impl()->RequestKeyframe();
            push("internal_idr", 1'000'000 / low_fps, Workload::Typing);
            check(IsKeyframe(output.last) && output.last.size() > 0 && state().mean_bps == kRate,
                "internal IDR at nominal MFT mean");
            feed("restored", 1, low_fps, Workload::Typing);
            check(gain() == 10 && state().mean_bps == kRate * 10, "gain restored after internal IDR");
            recovery_us = time_us;
        }
        feed("first_fast", 1, 30, Workload::Typing);
        check(gain() == 1, "first faster input removes gain");
        feed("recovery", 120, 30, Workload::Typing);
    } else if (name == "resize") {
        rates(2);
        feed("idle", 12, 2, Workload::Typing);
        settings.width += 192;
        check(encoder.Release() == WEBRTC_VIDEO_CODEC_OK &&
            encoder.InitEncode(&settings, encoder_settings) == WEBRTC_VIDEO_CODEC_OK, "resize succeeds");
        check(state().input_type_fps == 30 && state().output_type_fps == 30 && state().sample_fps == 2,
            "resize keeps nominal media types and last rate-control fps");
        feed("resized_idle", 4, 2, Workload::Typing);
        recovery_us = time_us;
        rates(30);
        feed("recovery", 150, 30);
    } else if (name == "same_size" || name == "resume") {
        const auto resizes = encoder.impl()->ResolutionChanges();
        const bool resume = name == "resume";
        if (resume) check(encoder.Release() == WEBRTC_VIDEO_CODEC_OK, "encoder releases");
        const Workload workload = resume ? Workload::Typing : Workload::Scroll;
        settings.maxFramerate = 15;
        check(encoder.InitEncode(&settings, encoder_settings) == WEBRTC_VIDEO_CODEC_OK, "fps-only init succeeds");
        const auto resized = encoder.impl()->ResolutionChanges() - resizes;
        recovery_us = time_us;
        feed("same_size", 1, 15, workload);
        const bool idr = IsKeyframe(output.last);
        std::cout << name << " rebuilds=" << resized << " type_fps=" << state().output_type_fps
                  << " idr=" << idr << '\n';
        check(resized == 0 && state().output_type_fps == 30, "fps-only init keeps the media type");
        check(output.last.size() != 0 && idr == resume,
            resume ? "reused encoder produces an IDR without an upstream request" : "fps-only init does not force a keyframe");
        feed("recovery", 60, 15, workload);
    } else if (name == "rates") {
        rates(3);
        feed("slow", 24, 3, Workload::Typing);
        check(gain() == 10 && state().mean_bps == 6'000'000, "gain before output renegotiation");
        check(encoder.impl()->SweepRenegotiateAndLoseMean(), "MFT output type was renegotiated and mean reset");
        check(state().mean_bps == kRate, "MFT lost the previous mean");
        recovery_us = time_us;
        feed("next_input", 1, 3, Workload::Typing);
        const auto reapplied = state().mean_bps.value_or(0);
        check(reapplied == 6'000'000, "first frame reapplies the mean without SetRates");
        const auto failures = state().rate_failures;
        encoder.impl()->SweepFailNextMeanWrite();
        rates(3, 650'000);
        check(state().rate_failures == failures + 1 && state().mean_bps != 6'500'000,
            "new mean write failed once");
        time_us += 250'000;
        clock.AdvanceTime(webrtc::TimeDelta::Millis(250));
        rates(3, 650'000);
        const auto retried = state().mean_bps.value_or(0);
        check(retried == 6'500'000, "identical request retries the mean");
        std::cout << "rates reapplied_bps=" << reapplied << " retried_bps=" << retried << '\n';
        rates(30);
        feed("recovery", 120, 30, Workload::Typing);
    } else if (name == "rate_retry") {
        rates(3);
        feed("slow", 24, 3, Workload::Typing);
        check(gain() == 10, "nominal hardware budget before max rejection");
        auto failures = state().rate_failures;
        encoder.impl()->SweepRejectRateWrites(false, true);
        recovery_us = time_us;
        rates(30);
        feed("reject_max", 3, 30, Workload::Typing);
        const double gain_on_max_rejection = gain();
        const auto max_failures = state().rate_failures - failures;
        check(state().mean_bps == kRate && gain_on_max_rejection == 1 && max_failures == 0,
            "a max write rejection leaves a successful mean and its gain applied");

        encoder.impl()->SweepRejectRateWrites(true, false);
        failures = state().rate_failures;
        rates(30, 650'000);
        for (int i = 0; i < 30; ++i) {
            rates(30, 650'000);
            push("reject_mean", 33'333, Workload::Typing);
        }
        const auto mean_failures = state().rate_failures - failures;
        check(mean_failures == 4 && state().mean_bps == kRate && gain() == 1,
            "failed mean is retried at most every 250 ms and keeps the applied gain");
        encoder.impl()->SweepRejectRateWrites(false, false);
        feed("cooldown", 1, 30, Workload::Typing);
        check(state().mean_bps == kRate, "mean write stays deferred until the retry deadline");
        feed("retry", 1, 30, Workload::Typing);
        const auto restored_mean = state().mean_bps.value_or(0);
        check(restored_mean == 650'000, "next eligible frame retries without a new SetRates");
        std::cout << "rate_retry max_failures=" << max_failures << " gain_on_max_rejection="
                  << gain_on_max_rejection << " mean_failures_1s=" << mean_failures
                  << " restored_mean_bps=" << restored_mean << '\n';
        rates(30);
        feed("recovery", 120, 30, Workload::Typing);
        rates(3);
        feed("slow", 24, 3, Workload::Typing);
        push("key", 333'333, Workload::Typing, FrameType::kVideoFrameKey);
        check(IsKeyframe(output.last) && state().mean_bps == kRate, "requested key writes nominal mean");
        encoder.impl()->SweepFailNextMeanWrite();
        feed("failed_delta_restore", 1, 3, Workload::Typing);
        check(state().mean_bps == kRate && gain() == 1, "failed delta restore reports the real hardware gain");
        feed("retried_delta_restore", 1, 3, Workload::Typing);
        check(state().mean_bps == kRate * 10 && gain() == 10, "next eligible delta restores the scaled mean");
    } else if (name == "key_repeat") {
        rates(3);
        feed("slow", 24, 3, Workload::Typing);
        check(gain() == 10, "gain before an early keyframe");
        recovery_us = time_us;
        push("early_request", 33'333, Workload::Typing, FrameType::kVideoFrameKey);
        const double gain_on_key = gain();
        check(IsKeyframe(output.last) && state().mean_bps == kRate && gain_on_key == 10,
            "early keyframe encodes at nominal mean without changing cadence gain");
        push("next_regular", 300'000, Workload::Typing);
        const double gain_after_key = gain();
        check(gain_after_key == 10 && state().mean_bps == 6'000'000, "the regular delta immediately restores gain");
        push("real_jump", 33'333, Workload::Typing);
        const double gain_on_jump = gain();
        check(gain_on_jump == 1, "a genuine jump still drops gain on the first fast delta");
        std::cout << "key_repeat gain_on_key=" << gain_on_key << " gain_after_key=" << gain_after_key
                  << " gain_on_jump=" << gain_on_jump << '\n';
        feed("recovery", 120, 30, Workload::Typing);
    } else if (name == "jitter") {
        rates(3);
        feed("slow", 24, 3, Workload::Typing);
        check(gain() == 10, "gain before one jittery interval");
        push("single_short", 260'000, Workload::Typing);
        const double single = gain();
        check(single == 10, "one short interval does not remove gain");
        push("normal", 406'667, Workload::Typing);
        feed("slow", 3, 3, Workload::Typing);
        recovery_us = time_us;
        push("jump", 33'333, Workload::Typing);
        std::cout << "jitter single_interval_gain=" << single << " jump_gain=" << gain() << '\n';
        check(gain() == 1, "30 fps jump removes gain on the first fast frame");
        feed("recovery", 120, 30, Workload::Typing);
    } else if (name == "step") {
        rates(8);
        feed("slow", 64, 8);
        const double before = gain();
        check(before > 3.4 && before < 4, "gain at 8 fps");
        const int traces_before = log.changes;
        for (int i = 0; i < 12; ++i) rates(8, kRate + i + 1);
        check(log.changes == traces_before, "rate-only changes produce no gain trace");
        rates(8);
        const int jitter_before = log.changes;
        for (int i = 0; i < 20; ++i) push("jitter", i % 2 ? 131'000 : 117'000, Workload::Scroll);
        check(log.changes == jitter_before && gain() == before, "gain stays in its dead band");
        recovery_us = time_us;
        push("first_fast", 84'000, Workload::Scroll);
        check(gain() == before, "8 to 12 fps waits for the second short interval");
        push("second_fast", 83'333, Workload::Scroll);
        check(gain() >= 2.3 && gain() <= 2.7, "8 to 12 fps reduces gain on the second faster frame");
        feed("recovery", 48, 12);
        for (const int fps : {24, 23, 24, 23, 24}) {
            rates(fps == 24 ? 24.1 : 23.9);
            feed("near_24", fps * 3, fps);
            check(gain() == 1, "near-24 fps source stays at nominal gain");
        }
        rates(15);
        feed("camera_15_on_30_type", 90, 15);
        check(gain() == 2 && state().output_type_fps == 30, "15 fps on a 30 fps media type uses gain 2");
    } else if (name == "saturate") {
        rates(3);
        feed("slow", 24, 3, Workload::Typing);
        check(gain() == 10, "gain 10 before saturation with allocation equal to target");
        double previous_gain = gain();
        double lowest_gain = previous_gain;
        int changes = 0;
        recovery_us = time_us;
        // Ramp in a changing texture so the stream reaches saturation on interframes at
        // constant cadence and allocation, without a scene cut or a requested keyframe.
        for (int i = 0; i < 30; ++i) {
            texture_rows = std::min(176, 32 + i * 16);
            push("saturate", (i + 1) * 1'000'000 / 3 - i * 1'000'000 / 3, Workload::Typing);
            if (gain() != previous_gain) ++changes;
            previous_gain = gain();
            lowest_gain = std::min(lowest_gain, previous_gain);
        }
        std::cout << "saturate gain_changes_10s=" << changes << " lowest_gain=" << lowest_gain << '\n';
        check(lowest_gain > 1 && lowest_gain < 10, "saturation reduces gain proportionally");
        check(changes <= 1, "at most one gain change in ten seconds of saturating output");
        texture_rows = 0;
        rates(30);
        feed("recovery", 120, 30, Workload::Typing);
    } else if (name == "burst_recovery") {
        rates(3);
        feed("slow", 24, 3, Workload::Typing);
        check(gain() == 10, "gain 10 before the burst");
        recovery_us = time_us;
        // Exercise a sharp utilization spike while the real RTP sender stays at 600 kbps.
        // The one-shot allocation sample makes the depth of the backoff repeatable.
        texture_rows = 176;
        feed("burst", 1, 3, Workload::Typing);
        int64_t burst_bits = 0;
        for (const auto& sample : delta_sizes) burst_bits += sample.second;
        rates(3, kRate, static_cast<int>(burst_bits / 3));
        const double backed_off = gain();
        check(backed_off > 1 && backed_off < 4, "burst reduces gain to a low cap");
        rates(3);
        // The lighter steady texture settles between the old 70% and 95% thresholds.
        texture_rows = 88;
        int64_t recovered_at = 0;
        for (int i = 0; i < 15; ++i) {
            push("steady", (i + 1) * 1'000'000 / 3 - i * 1'000'000 / 3, Workload::Typing);
            if (recovered_at == 0 && gain() > backed_off * 1.2) recovered_at = time_us - recovery_us;
        }
        std::cout << "burst_recovery backed_off_gain=" << backed_off << " final_gain=" << gain()
                  << " recovery_us=" << recovered_at << '\n';
        check(recovered_at > 0 && recovered_at <= 3'000'000, "gain recovers within three seconds");
    } else if (name == "rich") {
        rates(3);
        feed("slow", 24, 3);
        check(gain() == 10, "gain before richer content");
        feed("rich", 12, 3, Workload::FastScroll);
        check(gain() == 10, "rich content still has headroom");
        for (int i = 0; i < 4; ++i) {
            int64_t bits = 0;
            for (const auto& sample : delta_sizes) bits += sample.second;
            check(!delta_sizes.empty(), "rich content provides recent delta samples");
            const int64_t samples = static_cast<int64_t>(delta_sizes.size());
            const int64_t projected_bps = std::max(bits, bits * 3 / std::max<int64_t>(1, samples));
            rates(3, kRate, static_cast<int>(projected_bps * 100 / 92));
            check(gain() == 10, "gain holds when output rises to 92% of allocation");
            rates(3);
            feed("near_headroom", 1, 3, Workload::FastScroll);
            feed("headroom_recovery", 6, 3, Workload::FastScroll);
        }
        recovery_us = time_us;
        rates(30);
        feed("recovery", 120, 30);
    } else {
        return 2;
    }
    clock.AdvanceTime(webrtc::TimeDelta::Seconds(2));
    std::ofstream packets(prefix + "-wire.csv");
    packets << "time_us,bytes\n";
    for (const auto& [at, bytes] : wire.packets) packets << at << ',' << bytes << '\n';
    const auto peak = wire.PeakWindowBits(first_transition_us);
    const auto recovery_peak = wire.PeakWindowBits(recovery_us);
    std::cout << name << " transition_peak_bps=" << peak << " recovery_peak_bps=" << recovery_peak << '\n';
    if (name != "rates") {
        check(peak > 0 && peak <= kRate * 13 / 10, "transition RTP window within 130% of target");
        check(recovery_peak > 0 && recovery_peak <= kRate * 13 / 10, "recovery RTP window within 130% of target");
    }
    return ok && timeline && packets ? 0 : 1;
}

bool RunAdaptive(const AdaptiveRun& run, const Document& document, std::ostream& summary,
    std::ostream& timeline)
{
    if (omni_webrtc_media_test_simulated_time_begin() != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return false;
    }
    struct SimulatedTimeScope {
        ~SimulatedTimeScope() { (void)omni_webrtc_media_test_simulated_time_end(); }
    } simulated_time;
    auto& clock = *g_simulated_time;
    const auto env = MakeOmniEnvironment();
    const auto advance = [&](int64_t ms) { clock.AdvanceTime(webrtc::TimeDelta::Millis(ms)); };
    Trace trace(env.clock());
    CadenceWire wire{env.clock(), env.clock().TimeInMicroseconds(), {}};
    std::unique_ptr<LibWebRtcVideoSession> wire_sender;
    const int first_rate = run.phases.front().bitrate;
    const bool camera = run.experiment && run.experiment->variant == CadenceVariant::Camera;
    if (run.experiment) {
        std::string error;
        std::ostringstream config;
        config << R"({"codec":")" << NativeVideoCodecName(run.encoder.codec)
            << R"(","bitrate_bps":)" << first_rate
            << R"(,"max_datagram_bytes":1000,"transport_ip_version":0,"encode_software":)"
            << static_cast<int>(!run.encoder.allow_hardware) << '}';
        wire_sender = LibWebRtcVideoSession::Create(config.str(), error);
        if (!wire_sender) {
            std::cerr << "Cadence RTP sender creation failed: " << error << '\n';
            return false;
        }
        wire_sender->SetPacketSink(&CadenceWire::Collect, &wire);
        wire_sender->SweepFixLinkRate(first_rate);
        trace.wire_sender = wire_sender.get();
    }
    auto io = std::make_shared<OmniEncoderIoStats>();
    OmniVideoEncoderFactory factory(run.encoder.allow_hardware, 0, io, 0);
    CadenceProbeFactory probe_factory(factory, run.encoder, run.experiment, trace);
    auto allocator = webrtc::CreateBuiltinVideoBitrateAllocatorFactory();
    webrtc::VideoStreamEncoderSettings settings(webrtc::VideoEncoder::Capabilities(false));
    settings.encoder_factory = run.experiment ? static_cast<webrtc::VideoEncoderFactory*>(&probe_factory) : &factory;
    settings.bitrate_allocator_factory = allocator.get();
    auto queue = env.task_queue_factory().CreateTaskQueue(
        "screen-sweep", webrtc::TaskQueueFactory::Priority::HIGH);
    webrtc::TaskQueueBase* const encoder_queue = queue.get();
    auto cadence = webrtc::FrameCadenceAdapterInterface::Create(
        &env.clock(), queue.get(), nullptr, clock.GetMainThread(), env.field_trials());
    ConstrainedSource source;
    webrtc::VideoStreamEncoder stream(env, static_cast<int>(webrtc::cpu_info::DetectNumberOfCores()), &trace, settings,
        std::make_unique<webrtc::OveruseFrameDetector>(env, &trace),
        std::move(cadence), std::move(queue),
        webrtc::VideoStreamEncoder::BitrateAllocationCallbackType::kVideoBitrateAllocation);
    stream.SetSink(&trace, true);
    int max_rate = 0;
    for (const auto& phase : run.phases) max_rate = std::max(max_rate, phase.bitrate);
    stream.SetStartBitrate(first_rate);
    const int configured_fps = run.experiment ? run.experiment->source_fps : kCaptureFps;
    auto config = ScreenConfig(run.encoder, max_rate, configured_fps, run.variant.quality_scaling_allowed);
    if (camera) config.content_type = webrtc::VideoEncoderConfig::ContentType::kRealtimeVideo;
    if (!run.experiment) config.simulcast_layers[0].target_bitrate_bps = first_rate;
    stream.ConfigureEncoder(std::move(config), 1'000);
    stream.SetSource(&source, webrtc::DegradationPreference::MAINTAIN_RESOLUTION);

    webrtc::scoped_refptr<webrtc::QualityScalerResource> scaler;
    if (run.variant.quality_scaler) {
        scaler = webrtc::QualityScalerResource::Create();
        scaler->RegisterEncoderTaskQueue(encoder_queue);
        stream.AddAdaptationResource(scaler);
        const auto thresholds = ScalerThresholds(run.encoder, run.variant.tuned_thresholds);
        encoder_queue->PostTask([scaler, thresholds, &env] {
            scaler->StartCheckForOveruse(thresholds, env.field_trials());
        });
        const auto now_us = [&env] { return env.clock().TimeInMicroseconds(); };
        trace.on_encoded = [scaler, encoder_queue, now_us](const webrtc::EncodedImage& image) {
            encoder_queue->PostTask([scaler, image, sent = now_us()] {
                scaler->OnEncodeCompleted(image, sent);
            });
        };
        trace.on_dropped = [scaler, encoder_queue](StreamDrop reason) {
            encoder_queue->PostTask([scaler, reason] { scaler->OnFrameDropped(reason); });
        };
    }
    const auto set_rate = [&](int bitrate) {
        const auto rate = webrtc::DataRate::BitsPerSec(bitrate);
        stream.OnBitrateUpdated(rate, rate, 0, 0, 0);
        if (wire_sender) wire_sender->SweepFixLinkRate(bitrate);
    };
    set_rate(first_rate);
    stream.SendKeyFrame();
    advance(0);
    bool constrained = true;
    if (run.variant.zero_hertz) {
        constrained = source.Constrain(kCaptureFps);
        advance(0);
    }

    std::vector<AdaptiveInput> inputs;
    InputIndices input_indices;
    std::vector<std::pair<int64_t, int>> wants_changes;
    webrtc::FramerateController source_pacer;
    int fps_wants = 0;
    int64_t warmup_end = -1;
    int64_t last_version = -1;
    size_t phase_index = 0;
    int64_t phase_end = -1;
    std::vector<int64_t> phase_starts;
    bool admitted_ok = true;
    for (int i = 0; ; ++i) {
        const auto now_ms = trace.NowMs();
        if (warmup_end < 0 && (!run.experiment || now_ms >= 7'000) &&
            trace.outputs.size() >= kWarmupOutputs && trace.keyframes != 0) {
            warmup_end = now_ms;
            phase_starts.push_back(now_ms);
            phase_end = now_ms + run.phases[0].length_ms;
        }
        if (warmup_end >= 0 && now_ms >= phase_end) {
            if (++phase_index == run.phases.size()) break;
            phase_starts.push_back(now_ms);
            phase_end = now_ms + run.phases[phase_index].length_ms;
            if (run.experiment) run.experiment->source_fps = run.phases[phase_index].forced_fps;
            set_rate(run.phases[phase_index].bitrate);
            advance(0);
        }
        if ((warmup_end < 0 && now_ms >= kWarmupLimitMs) ||
            (trace.outputs.empty() && io->encode_errors.load() > 10)) {
            break;
        }
        const auto wants = source.wants();
        if (wants.max_framerate_fps != fps_wants) {
            fps_wants = wants.max_framerate_fps;
            source_pacer.Reset();
            source_pacer.SetMaxFramerate(fps_wants);
            wants_changes.emplace_back(now_ms, fps_wants);
        }
        const auto capture = env.clock().CurrentTime();
        const int64_t ntp_ms = env.clock().CurrentNtpInMilliseconds();
        const auto rtp = static_cast<uint32_t>(ntp_ms) * 90u;
        const int64_t version = ContentVersion(run.workload.kind, i);
        const bool changed = !run.variant.zero_hertz || version != last_version;
        bool pushed = false;
        if (changed) {
            const bool capture_due = run.experiment ? i % (kCaptureFps / run.experiment->source_fps) == 0
                : !source_pacer.ShouldDropFrame(capture.us() * 1000);
            if (capture_due) {
                auto buffer = webrtc::I420Buffer::Create(kWidth, kHeight);
                std::memset(buffer->MutableDataU(), 128, buffer->StrideU() * buffer->ChromaHeight());
                std::memset(buffer->MutableDataV(), 128, buffer->StrideV() * buffer->ChromaHeight());
                document.Render(run.workload.kind, i, buffer->MutableDataY(), buffer->StrideY());
                auto frame = webrtc::VideoFrame::Builder().set_video_frame_buffer(buffer)
                    .set_timestamp_us(capture.us()).set_ntp_time_ms(ntp_ms).build();
                admitted_ok &= source.PushFrame(frame);
                input_indices.emplace(rtp, i);
                last_version = version;
                pushed = true;
            } else if (run.variant.zero_hertz) {
                source.Discarded();
            }
        }
        advance(0);
        inputs.push_back({now_ms, rtp, pushed, fps_wants});
        advance((i + 1) * 1000 / kCaptureFps - i * 1000 / kCaptureFps);
    }
    if (scaler) {
        trace.on_encoded = nullptr;
        trace.on_dropped = nullptr;
        encoder_queue->PostTask([scaler] { scaler->StopCheckForOveruse(); });
        advance(0);
    }
    stream.Stop();
    if (wire_sender) {
        advance(kTailMs);
        wire_sender.reset();
    }

    // Zero-hertz repeats carry a fresh NTP time and so an RTP timestamp no input has; their
    // picture is the last pushed one. Map every output to the last pushed capture at or before
    // its own time.
    std::vector<std::pair<int64_t, int>> pushed_inputs;
    for (size_t i = 0; i < inputs.size(); ++i) {
        if (inputs[i].pushed) pushed_inputs.emplace_back(inputs[i].time_ms, static_cast<int>(i));
    }
    const uint32_t rtp0 = inputs.empty() ? 0 : inputs.front().rtp_timestamp;
    const int64_t time0 = inputs.empty() ? 0 : inputs.front().time_ms;
    struct OutputInfo {
        int64_t capture_ms;
        int input_index;
        bool repeat;
    };
    std::vector<OutputInfo> infos;
    InputIndices output_indices;
    for (const auto& output : trace.outputs) {
        const uint32_t rtp = output.image.RtpTimestamp();
        const auto matched = input_indices.find(rtp);
        const int64_t capture_ms = matched != input_indices.end()
            ? inputs[matched->second].time_ms
            : time0 + static_cast<int64_t>(static_cast<uint32_t>(rtp - rtp0) / 90u);
        auto last = std::upper_bound(pushed_inputs.begin(), pushed_inputs.end(),
            std::make_pair(capture_ms, std::numeric_limits<int>::max()));
        const int index = last == pushed_inputs.begin() ? -1 : std::prev(last)->second;
        infos.push_back({capture_ms, index, matched == input_indices.end()});
        if (index >= 0) output_indices.emplace(rtp, index);
    }

    const auto steady_of = [&](size_t phase) {
        const int64_t end = phase + 1 < phase_starts.size() ? phase_starts[phase + 1]
            : phase_starts[phase] + run.phases[phase].length_ms;
        return std::make_pair(end - kAdaptiveSteadyMs, end);
    };
    const auto in_any_steady = [&](int64_t ms) {
        for (size_t p = 0; p < phase_starts.size(); ++p) {
            const auto [from, to] = steady_of(p);
            if (ms >= from && ms < to) return true;
        }
        return false;
    };
    std::unordered_map<uint32_t, Output*> scored;
    for (size_t k = 0; k < trace.outputs.size(); ++k) {
        auto& output = trace.outputs[k];
        if (infos[k].input_index >= 0 && !IsKeyframe(output.image) && in_any_steady(infos[k].capture_ms)) {
            scored.emplace(output.image.RtpTimestamp(), &output);
        }
    }
    const size_t score_target = scored.size();
    LumaQuality quality(document, run.workload.kind, output_indices, std::move(scored));
    const bool quality_ok = score_target == 0 || (run.encoder.codec == NativeVideoCodec::Av1
        ? ScoreAv1(env, trace.outputs, quality) : ScoreHardware(run.encoder.codec, trace.outputs, quality));

    if (run.experiment) {
        auto& experiment = *run.experiment;
        for (const auto& [time_us, bytes] : wire.packets) experiment.wire << time_us << ',' << bytes << '\n';
        const size_t scored_frames = std::count_if(trace.outputs.begin(), trace.outputs.end(),
            [](const Output& output) { return output.psnr.has_value(); });
        const bool export_hevc = run.encoder.codec == NativeVideoCodec::H265 &&
            (!quality_ok || scored_frames != score_target);
        std::ofstream hevc;
        if (export_hevc) hevc.open(experiment.stream_path, std::ios::binary);
        for (size_t i = 0; i < trace.outputs.size(); ++i) {
            const auto& output = trace.outputs[i];
            const auto& image = output.image;
            experiment.frames << "output," << output.time_ms << ',' << i << ','
                << infos[i].capture_ms << ',' << infos[i].input_index << ',' << image.size() << ','
                << image.qp_ << ',' << IsKeyframe(image) << ',' << image._encodedWidth << ','
                << image._encodedHeight << ',';
            if (output.psnr) experiment.frames << *output.psnr;
            experiment.frames << ",\n";
            if (hevc) hevc.write(reinterpret_cast<const char*>(image.data()), image.size());
        }
        for (const auto& input : inputs) {
            if (input.pushed) experiment.frames << "source," << input.time_ms << ",,,,,,,,,,\n";
        }
        for (const auto& [time, accepted] : experiment.encoder_inputs) {
            experiment.frames << "encoder," << time << ",,,,,,,,,," << accepted << '\n';
        }
        for (size_t p = 0; p < phase_starts.size(); ++p) {
            const auto& phase = run.phases[p];
            experiment.phases << run.variant.name << ',' << run.encoder.name << ','
                << run.workload.name << ",\"" << trace.backend << "\"," << p << ',' << phase_starts[p]
                << ',' << phase_starts[p] + phase.length_ms << ',' << phase.bitrate << ','
                << phase.forced_fps << ',' << score_target << ',' << scored_frames << ',' << quality_ok << '\n';
        }
        if (export_hevc) hevc.flush();
        const int64_t peak_wire_bits = wire.PeakWindowBits();
        std::cout << run.variant.name << ' ' << trace.backend << ' ' << run.workload.name
            << " warmup=" << warmup_end << " outputs=" << trace.outputs.size()
            << " psnr=" << scored_frames << '/' << score_target << " hevc_export=" << export_hevc
            << " peak_wire_bps=" << peak_wire_bits << std::endl;
        bool verified = true;
        if (experiment.verify && phase_starts.size() == run.phases.size()) {
            const auto& changes = experiment.gain_changes;
            // The cadence budget is measured against the matched off trace. Stock pacing can
            // exceed the target at startup even when cadence compensation is disabled.
            verified = peak_wire_bits > 0;
            if (camera) {
                verified &= changes.empty() && trace.outputs.size() >= 30 * 26;
            } else {
                const int64_t downshift = phase_starts[1];
                const int64_t recovery = phase_starts[2];
                const int64_t transition_peak = wire.PeakWindowBits((downshift - 1'000) * 1'000);
                verified &= transition_peak <= first_rate * 13 / 10;
                const auto first_fast = std::find_if(experiment.encoder_inputs.begin(),
                    experiment.encoder_inputs.end(), [recovery](const auto& entry) { return entry.first > recovery; });
                verified &= !changes.empty() && changes.front().first >= downshift + 1'000 &&
                    changes.front().first < downshift + 8'000 && changes.back().second == 1 &&
                    first_fast != experiment.encoder_inputs.end() && changes.back().first <= first_fast->first;
                verified &= std::any_of(changes.begin(), changes.end(), [recovery](const auto& entry) {
                    return entry.first < recovery && entry.second >= 9;
                });
                int qp_sum = 0;
                int qp_samples = 0;
                int recovered_frames = 0;
                for (const auto& output : trace.outputs) {
                    if (output.time_ms >= recovery - kAdaptiveSteadyMs && output.time_ms < recovery &&
                        !IsKeyframe(output.image) && output.image.qp_ >= 0) {
                        qp_sum += output.image.qp_;
                        ++qp_samples;
                    }
                    recovered_frames += output.time_ms >= recovery && output.time_ms < recovery + 1'000;
                }
                const int64_t steady_start_us = (recovery - kAdaptiveSteadyMs) * 1'000;
                const int64_t recovery_us = recovery * 1'000;
                int64_t low_wire_bytes = 0;
                for (const auto& [time_us, bytes] : wire.packets) {
                    if (time_us >= steady_start_us && time_us < recovery_us) low_wire_bytes += bytes;
                }
                const int64_t low_wire_bps = low_wire_bytes * 8'000 / kAdaptiveSteadyMs;
                // The fixed 3 fps controls for these documents send about 75 kbps (scroll)
                // and 7 kbps (H.264 typing). Their static areas leave most of the link idle.
                const int min_low_wire_bps = run.workload.kind == Workload::Scroll ? 60'000 : 6'000;
                verified &= qp_samples >= 54 && qp_sum <= 26 * qp_samples && recovered_frames >= 28 &&
                    low_wire_bps >= min_low_wire_bps;
                std::cout << "cadence check: low QP samples=" << qp_samples
                    << " qp=" << (qp_samples ? static_cast<double>(qp_sum) / qp_samples : -1)
                    << " low_wire_bps=" << low_wire_bps << " first_second_frames=" << recovered_frames << '\n';
            }
            if (!verified) std::cerr << "Cadence gain, quality, recovery or RTP output check failed\n";
        }
        return admitted_ok && warmup_end == 7'000 && phase_starts.size() == run.phases.size() &&
            (quality_ok || (export_hevc && hevc.good())) &&
            (!export_hevc || (hevc.is_open() && hevc.good())) &&
            experiment.phases && experiment.frames && experiment.rates && experiment.wire && verified;
    }

    // Drops: encoder drops are paired with their RTP timestamps (WebRTC may report one twice).
    struct DropInfo {
        int64_t time_ms;
        StreamDrop reason;
        bool duplicate;
    };
    std::vector<DropInfo> drops;
    {
        size_t encoder_drop_index = 0;
        std::set<uint32_t> seen;
        for (const auto& drop : trace.drops) {
            bool duplicate = false;
            if (drop.reason == StreamDrop::kEncoder && encoder_drop_index < trace.encoder_drop_timestamps.size()) {
                duplicate = !seen.insert(trace.encoder_drop_timestamps[encoder_drop_index++]).second;
            }
            drops.push_back({drop.time_ms, drop.reason, duplicate});
        }
    }

    std::ostringstream prefix_stream;
    prefix_stream << run.schedule << ',' << run.variant.name << ',' << run.encoder.name << ','
                  << run.workload.name << ',';
    const auto prefix = prefix_stream.str();

    // Timeline: one row per second from the end of warm-up.
    if (warmup_end >= 0) {
        const int64_t end = phase_starts.back() + run.phases[phase_starts.size() - 1].length_ms;
        const size_t bins = static_cast<size_t>((end - warmup_end + kBinMs - 1) / kBinMs);
        struct Bin {
            size_t frames = 0, keys = 0, repeats = 0, pushed = 0, bytes = 0, qp_n = 0, psnr_n = 0;
            size_t size_drops = 0, busy_drops = 0, other_drops = 0;
            double qp = 0, psnr = 0;
            int wants = 0;
        };
        std::vector<Bin> rows(bins);
        const auto bin_of = [&](int64_t ms) -> Bin* {
            if (ms < warmup_end) return nullptr;
            const size_t b = static_cast<size_t>((ms - warmup_end) / kBinMs);
            return b < rows.size() ? &rows[b] : nullptr;
        };
        for (const auto& input : inputs) {
            if (auto* bin = bin_of(input.time_ms)) {
                bin->pushed += input.pushed;
                bin->wants = input.wants_fps;
            }
        }
        for (size_t k = 0; k < trace.outputs.size(); ++k) {
            const auto& output = trace.outputs[k];
            if (auto* bin = bin_of(output.time_ms)) {
                ++bin->frames;
                bin->keys += IsKeyframe(output.image);
                bin->repeats += infos[k].repeat;
                bin->bytes += output.image.size();
                if (output.image.qp_ >= 0) { ++bin->qp_n; bin->qp += output.image.qp_; }
                if (output.psnr) { ++bin->psnr_n; bin->psnr += *output.psnr; }
            }
        }
        for (const auto& drop : drops) {
            if (drop.duplicate) continue;
            if (auto* bin = bin_of(drop.time_ms)) {
                bin->size_drops += drop.reason == StreamDrop::kMediaOptimization;
                bin->busy_drops += drop.reason == StreamDrop::kEncoderQueue;
                bin->other_drops += drop.reason != StreamDrop::kMediaOptimization && drop.reason != StreamDrop::kEncoderQueue;
            }
        }
        for (size_t b = 0; b < rows.size(); ++b) {
            const int64_t t = warmup_end + static_cast<int64_t>(b) * kBinMs;
            size_t phase = 0;
            while (phase + 1 < phase_starts.size() && t >= phase_starts[phase + 1]) ++phase;
            const auto& bin = rows[b];
            timeline << prefix << b << ',' << run.phases[phase].bitrate << ',' << bin.wants << ','
                     << bin.pushed << ',' << bin.frames << ',' << bin.repeats << ',' << bin.keys << ','
                     << bin.bytes * 8 << ',';
            if (bin.qp_n) timeline << bin.qp / bin.qp_n;
            timeline << ',';
            if (bin.psnr_n) timeline << bin.psnr / bin.psnr_n;
            timeline << ',' << bin.size_drops << ',' << bin.busy_drops << ',' << bin.other_drops << '\n';
        }
    }

    const bool started = warmup_end >= 0 && admitted_ok && constrained;
    bool all_ok = started && quality_ok;
    for (size_t p = 0; p < std::max<size_t>(phase_starts.size(), 1); ++p) {
        summary << prefix << p << ',' << run.phases[p].bitrate << ',';
        if (!started || p >= phase_starts.size()) {
            summary << (warmup_end < 0 ? "warmup_timeout" : "invalid") << ",\"" << trace.backend << "\"\n";
            all_ok = false;
            continue;
        }
        const int64_t phase_start = phase_starts[p];
        const auto [steady_from, steady_to] = steady_of(p);
        int64_t settle_ms = 0;
        size_t changes = 0, steady_changes = 0;
        int min_wants = std::numeric_limits<int>::max();
        for (const auto& [time_ms, fps] : wants_changes) {
            if (time_ms >= phase_start && time_ms < steady_to) {
                ++changes;
                settle_ms = time_ms - phase_start;
                steady_changes += time_ms >= steady_from;
            }
            if (time_ms < steady_to && time_ms >= steady_from) min_wants = std::min(min_wants, fps);
        }
        int final_wants = 0;
        for (const auto& input : inputs) {
            if (input.time_ms < steady_to) final_wants = input.wants_fps;
        }
        if (min_wants == std::numeric_limits<int>::max()) min_wants = final_wants;
        size_t pushed = 0, frames = 0, keys = 0, repeats = 0, bytes = 0, qp_n = 0, psnr_n = 0;
        double qp = 0, psnr = 0;
        for (const auto& input : inputs) {
            pushed += input.pushed && input.time_ms >= steady_from && input.time_ms < steady_to;
        }
        for (size_t k = 0; k < trace.outputs.size(); ++k) {
            const auto& image = trace.outputs[k].image;
            const int64_t at = trace.outputs[k].time_ms;
            if (at < steady_from || at >= steady_to) continue;
            if (IsKeyframe(image)) { ++keys; continue; }
            ++frames;
            repeats += infos[k].repeat;
            bytes += image.size();
            if (image.qp_ >= 0) { ++qp_n; qp += image.qp_; }
            if (trace.outputs[k].psnr) { ++psnr_n; psnr += *trace.outputs[k].psnr; }
        }
        size_t size_drops = 0, busy_drops = 0, other_drops = 0;
        for (const auto& drop : drops) {
            if (drop.duplicate || drop.time_ms < steady_from || drop.time_ms >= steady_to) continue;
            size_drops += drop.reason == StreamDrop::kMediaOptimization;
            busy_drops += drop.reason == StreamDrop::kEncoderQueue;
            other_drops += drop.reason != StreamDrop::kMediaOptimization && drop.reason != StreamDrop::kEncoderQueue;
        }
        const double seconds = kAdaptiveSteadyMs / 1000.0;
        summary << "ok,\"" << trace.backend << "\"," << trace.builtin_quality_scaling << ','
                << settle_ms << ',' << changes << ',' << steady_changes << ',' << final_wants << ','
                << min_wants << ',' << pushed / seconds << ',' << frames / seconds << ','
                << repeats / seconds << ',' << keys << ',';
        if (frames) summary << static_cast<double>(bytes) / frames;
        summary << ',' << (bytes * 8) / seconds << ',';
        if (qp_n) summary << qp / qp_n;
        summary << ',' << psnr_n << ',';
        if (psnr_n) summary << psnr / psnr_n;
        summary << ',' << size_drops << ',' << busy_drops << ',' << other_drops << ','
                << trace.adaptation_changes << ',' << quality_ok << '\n';
    }
    std::cout << prefix << (all_ok ? "ok" : "FAILED") << ' ' << trace.backend << " warmup=" << warmup_end
              << " outputs=" << trace.outputs.size() << " wants_changes=" << wants_changes.size()
              << " final_wants=" << fps_wants << " builtin_qs=" << trace.builtin_quality_scaling
              << " psnr_target=" << score_target << " quality_ok=" << quality_ok << std::endl;
    return all_ok;
}

int RunAdaptiveMain(int argc, char** argv)
{
    // <prefix> adaptive|ramp <variant|all> [encoder|all] [workload|all] [rate|all]
    const std::string path = argv[1];
    const std::string_view mode = argv[2];
    const auto pick = [&](int index, std::string_view name) {
        return argc <= index || std::string_view(argv[index]) == "all" || std::string_view(argv[index]) == name;
    };
    std::ofstream summary(path + "-summary.csv");
    std::ofstream timeline(path + "-timeline.csv");
    if (!summary || !timeline) {
        std::cerr << "Unable to open sweep CSV files\n";
        return 2;
    }
    summary << std::setprecision(6);
    timeline << std::setprecision(6);
    const char* dimensions = "schedule,variant,encoder,workload,";
    summary << dimensions << "phase,target_bps,status,backend,builtin_quality_scaling,settle_ms,"
        "wants_changes,wants_changes_in_steady,final_wants_fps,min_wants_fps_in_steady,pushed_fps,"
        "delivered_fps,repeat_fps,keyframes,bytes_per_frame,actual_bps,mean_qp,psnr_samples,"
        "mean_y_psnr_db,size_drops,busy_drops,other_drops,adaptation_events,psnr_ok\n";
    timeline << dimensions << "second,target_bps,wants_fps,pushed,frames,repeats,keyframes,bits,"
        "mean_qp,mean_y_psnr_db,size_drops,busy_drops,other_drops\n";
    webrtc::LogMessage::LogToDebug(webrtc::LS_ERROR);
    const Document document;
    bool ok = true;
    int runs = 0;
    for (const auto& variant : kVariants) {
        if (!pick(3, variant.name)) continue;
        for (const auto& encoder : kEncoders) {
            if (!pick(4, encoder.name)) continue;
            if (variant.tuned_thresholds && encoder.codec == NativeVideoCodec::Av1) continue;
            for (const auto& workload : kWorkloads) {
                if (!pick(5, workload.name)) continue;
                std::vector<std::vector<RatePhase>> schedules;
                if (mode == "ramp") {
                    schedules.push_back({{40'000, 2'000'000}, {60'000, 300'000}, {60'000, 2'000'000}});
                } else {
                    for (const int bitrate : {150'000, 300'000, 600'000, 1'000'000, 2'000'000}) {
                        if (!pick(6, std::to_string(bitrate))) continue;
                        schedules.push_back({{60'000, bitrate}});
                    }
                }
                for (auto& phases : schedules) {
                    ok &= RunAdaptive({mode == "ramp" ? "ramp" : "adaptive", variant, encoder, workload,
                        std::move(phases)}, document, summary, timeline);
                    ++runs;
                    summary.flush();
                    timeline.flush();
                }
            }
        }
    }
    std::cout << "screen sweep " << mode << " completed " << runs << " runs" << std::endl;
    return ok && runs != 0 && summary && timeline ? 0 : 1;
}

int RunCadenceMain(int argc, char** argv)
{
    const bool verify = argc == 8 && std::string_view(argv[7]) == "verify";
    if (argc != 7 && !verify) return 2;
    const std::string prefix = argv[1];
    const std::string_view name = argv[3];
    const std::string_view encoder_name = argv[4];
    const std::string_view workload_name = argv[5];
    const std::string_view rate = argv[6];
    if (name == "review" && verify && rate == "600000") {
        if (encoder_name == "h264_mft") return RunCadenceReview(workload_name, NativeVideoCodec::H264, prefix);
        if (encoder_name == "hevc_mft") return RunCadenceReview(workload_name, NativeVideoCodec::H265, prefix);
        return 2;
    }
    const std::array names = {"off", "product", "retime", "fixed", "camera"};
    const auto variant_it = std::find(names.begin(), names.end(), name);
    const auto known_encoder = std::find_if(std::begin(kEncoders), std::end(kEncoders),
        [&](const auto& spec) { return spec.name == encoder_name; });
    const EncoderSpec av1_mft{"av1_mft", NativeVideoCodec::Av1, true};
    const auto* encoder = encoder_name == av1_mft.name ? &av1_mft : known_encoder;
    const auto workload = std::find_if(std::begin(kWorkloads), std::end(kWorkloads),
        [&](const auto& spec) { return spec.name == workload_name; });
    if (variant_it == names.end() || encoder == std::end(kEncoders) || workload == std::end(kWorkloads) ||
        (rate != "300000" && rate != "600000") || encoder_name == "av1_auto") return 2;
    const auto variant = static_cast<CadenceVariant>(variant_it - names.begin());
    if ((encoder->codec == NativeVideoCodec::Av1 && variant == CadenceVariant::Retime) ||
        (verify && (rate != "600000" || !encoder->allow_hardware || encoder->codec == NativeVideoCodec::Av1 ||
            variant == CadenceVariant::Fixed || variant == CadenceVariant::Retime ||
            (variant != CadenceVariant::Camera && workload->kind != Workload::Scroll &&
                workload->kind != Workload::Typing)))) return 2;
    std::ofstream phases(prefix + "-phases.csv");
    std::ofstream frames(prefix + "-frames.csv");
    std::ofstream rates(prefix + "-rates.csv");
    std::ofstream wire(prefix + "-wire.csv");
    if (!phases || !frames || !rates || !wire) return 2;
    wire << "time_us,bytes\n";
    frames << std::setprecision(8);
    rates << std::setprecision(10);
    phases << "variant,encoder,workload,backend,phase,start_ms,end_ms,target_bps,forced_fps,"
        "score_target,mft_score_count,decoder_ok\n";
    frames << "event,time_ms,output_index,capture_ms,capture_index,bytes,qp,key,width,height,psnr,accepted\n";
    rates << "time_ms,event,configured_fps,forced_fps,webrtc_bps,webrtc_fps,webrtc_bandwidth_bps,"
        "forwarded_bps,forwarded_fps,mft_mean_bps,mft_max_bps,mft_buffer_bits,mft_mode,mft_codec_fps_ratio,"
        "mft_input_fps,mft_output_fps,mft_type_bps,mft_sample_fps,mft_mean_modifiable,mft_rate_failures,"
        "retype,codec_modifiable_hr,codec_set_hr,output_test_hr,output_set_hr,input_set_hr,retype_wall_ms,"
        "discarded_outputs,gain,mft_mean_ceiling_bps\n";
    const int bitrate = rate == "300000" ? 300'000 : 600'000;
    const int initial_fps = variant == CadenceVariant::Fixed ? 3 : kCaptureFps;
    std::vector<RatePhase> schedule = {{20'000, bitrate, initial_fps}, {60'000, bitrate, 3}};
    if (variant == CadenceVariant::Camera) {
        schedule.resize(1);
    } else if (variant != CadenceVariant::Fixed) {
        schedule.push_back({30'000, variant == CadenceVariant::Retime ? 2'000'000 : bitrate, kCaptureFps});
    }
    const VariantSpec settings = {*variant_it, false, false, false, false};
    CadenceExperiment experiment{variant, initial_fps, phases, frames, rates, wire, prefix + ".hevc", verify, {}, {}};
    webrtc::LogMessage::LogToDebug(webrtc::LS_ERROR);
    return RunAdaptive({"cadence", settings, *encoder, *workload, std::move(schedule), &experiment},
        Document{}, phases, frames) ? 0 : 1;
}

} // namespace

int main(int argc, char** argv)
{
    // OMNI_SWEEP_INTEL=1 measures the built-in card on a machine whose first choice is NVIDIA.
    if (std::getenv("OMNI_SWEEP_INTEL") != nullptr) {
        RememberVerifiedHardwareEncoder(NativeVideoCodec::H264, "Intel\xC2\xAE Quick Sync Video H.264 Encoder MFT");
        RememberVerifiedHardwareEncoder(NativeVideoCodec::H265, "Intel\xC2\xAE Hardware H265 Encoder MFT");
        RememberVerifiedHardwareEncoder(NativeVideoCodec::Av1, "Intel\xC2\xAE Hardware Accelerated AV1 Encoder MFT");
    }
    if (argc == 2) {
        const std::string_view test = argv[1];
        const std::pair<std::string_view, bool (*)()> adaptation_tests[] = {
            {"--test-h264-collapse", H264TableFollowsCollapseDuringOvershootRecovery},
            {"--test-h264-shared-recovery", H264TableRecoversWhileAnotherResourceHolds},
            {"--test-overshoot-slow-ticks", CameraHoldsNearBudgetAndAdaptsAtSlowAbrTicks},
            {"--test-screen-delta-overshoot", ScreenDeltaOvershootKeepsFrameRate},
            {"--test-overshoot-external-step", ExternalAdaptationRestartsOvershootCooldown},
            {"--test-h264-early-overshoot", H264ReturnsAfterEarlyOvershootOnCappedBudget},
        };
        for (const auto& [name, run] : adaptation_tests) {
            if (test != name) continue;
            if (omni_webrtc_media_test_simulated_time_begin() != OMNI_WEBRTC_MEDIA_STATUS_OK) return 1;
            const bool passed = run();
            const bool ended = omni_webrtc_media_test_simulated_time_end() == OMNI_WEBRTC_MEDIA_STATUS_OK;
            std::cout << name << ": " << (passed && ended ? "PASS" : "FAIL") << '\n';
            return passed && ended ? 0 : 1;
        }
        if (test == "--test-hevc-decoder") {
            const bool passed = HevcDecodesOnTheCard();
            std::cout << test.substr(7) << (passed ? ": PASS\n" : ": FAIL\n");
            return passed ? 0 : 1;
        }
        if (test == "--test-held-picture" || test == "--test-rate-steps") {
            const bool passed = test == "--test-held-picture" ? HeldPictureCostsOneFrame() : RateStepsAreNotKeyFrames();
            std::cout << test << ": " << (passed ? "PASS" : "FAIL") << '\n';
            return passed ? 0 : 1;
        }
        if (test == "--test-session-overhead" || test == "--test-screen-overshoot" ||
            test == "--test-camera-overshoot") {
            if (omni_webrtc_media_test_simulated_time_begin() != OMNI_WEBRTC_MEDIA_STATUS_OK) return 1;
            const bool passed = test == "--test-session-overhead"
                ? SessionAppliesTransportOverheadToEncoderTarget()
                : CaptureAdaptsWhenEncoderOvershoots(test == "--test-screen-overshoot");
            return omni_webrtc_media_test_simulated_time_end() == OMNI_WEBRTC_MEDIA_STATUS_OK && passed ? 0 : 1;
        }
    }
    if (argc >= 3 && std::string_view(argv[2]) == "cadence") return RunCadenceMain(argc, argv);
    if (argc >= 3 && (std::string_view(argv[2]) == "adaptive" || std::string_view(argv[2]) == "ramp")) {
        return argc <= 7 ? RunAdaptiveMain(argc, argv) : 2;
    }
    if (argc < 2 || argc > 5) {
        std::cerr << "Usage: omni_webrtc_media_screen_sweep <output-prefix> [encoder] [workload] [quick]\n"
                     "       omni_webrtc_media_screen_sweep <output-prefix> cadence off|product|retime|fixed|camera "
                     "<encoder|av1_mft> <workload> <300000|600000> [verify]\n"
                     "       omni_webrtc_media_screen_sweep <output-prefix> cadence review "
                     "<h264_mft|hevc_mft> <key|resize|same_size|rates|jitter|step|idle|saturate|rich|"
                     "burst_recovery|resume|rate_retry|key_repeat|adapted_fps> 600000 verify\n"
                     "       omni_webrtc_media_screen_sweep <output-prefix> adaptive|ramp <variant|all> "
                     "[encoder|all] [workload|all] [rate|all]\n";
        return 2;
    }
    const std::string path = argv[1];
    std::ofstream summary(path + "-points.csv");
    std::ofstream events(path + "-frames.csv");
    if (!summary || !events) {
        std::cerr << "Unable to open sweep CSV files\n";
        return 2;
    }
    summary << std::setprecision(8);
    events << std::setprecision(8);
    const char* dimensions = "run,encoder,workload,target_bps,configured_fps,";
    summary << dimensions << "status,backend,warmup_end_ms,steady_start_ms,steady_end_ms,"
        "submitted,admitted,size_drops,busy_drops,other_drops,mft_empty,mft_errors,keyframes,"
        "encoded,delivered_fps,bytes_per_frame,qp_samples,mean_qp,psnr_samples,mean_y_psnr_db,"
        "width,height,unmatched_timestamps,allocation_min_bps,allocation_max_bps,psnr_complete,"
        "duplicate_drop_notifications\n";
    events << dimensions << "event,event_ms,capture_ms,rtp_timestamp,in_steady_cohort,admitted,"
        "reason,mft_empty,mft_errors,bytes,qp,keyframe,width,height,y_psnr_db,source_wants_fps,allocation_bps\n";
    webrtc::LogMessage::LogToDebug(webrtc::LS_ERROR);
    const Document document;
    const bool quick = argc == 5 && std::string_view(argv[4]) == "quick";
    bool ok = true;
    int points = 0;
    for (int run = 1; run <= (quick ? 1 : 2); ++run) {
        for (const auto& encoder : kEncoders) {
            if (argc >= 3 && std::string_view(argv[2]) != "all" && std::string_view(argv[2]) != encoder.name) continue;
            for (const auto& workload : kWorkloads) {
                if (argc >= 4 && std::string_view(argv[3]) != "all" && std::string_view(argv[3]) != workload.name) continue;
                for (const int bitrate : {150'000, 300'000, 600'000, 1'000'000, 2'000'000}) {
                    for (const int fps : {30, 15, 7, 3}) {
                        if (quick && (bitrate != 150'000 || fps != 3)) continue;
                        ok &= SweepPoint({run, encoder, workload, bitrate, fps}, document, summary, events);
                        ++points;
                        summary.flush();
                        events.flush();
                    }
                }
            }
        }
    }
    std::cout << "screen sweep completed " << points << " points" << std::endl;
    return ok && points != 0 && summary && events ? 0 : 1;
}
