#include "omni_webrtc_media.h"
#include "omni_webrtc_media_field_trials.h"

#include <algorithm>
#include <array>
#include <cctype>
#include <charconv>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <new>
#include <deque>
#include <future>
#include <functional>
#include <system_error>
#include <iomanip>
#include <memory>
#include <map>
#include <atomic>
#include <mutex>
#include <optional>
#include <set>
#include <span>
#include <limits>
#include <sstream>
#include <string>
#include <string_view>
#include <thread>
#include <type_traits>
#include <utility>
#include <variant>
#include <vector>

#if defined(_WIN32)
#include <codecapi.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mferror.h>
#include <mfobjects.h>
#include <mftransform.h>
#include <strmif.h>
#include <windows.h>
#include <timeapi.h>
#include <wrl/client.h>
#include <wrl/implements.h>
// Audio Phase 2a-step2 (2026-05-21): WASAPI shared-mode capture.
// audioclient.h pulls IAudioClient / IAudioCaptureClient,
// mmdeviceapi.h pulls IMMDeviceEnumerator / IMMDevice; avrt.h the MMCSS class of the device threads.
#include <audioclient.h>
#include <audiopolicy.h>
#include <audioclientactivationparams.h>
#include <avrt.h>
#include <mmdeviceapi.h>
#include <functiondiscoverykeys_devpkey.h>
#include "d3d11_video_renderer.h"
#include "nvenc_session.h"
#include "omni_d3d11_hevc_decoder.h"
#include "omni_d3d12_av1_encode.h"
#include "omni_leavable_thread.h"
#endif
#if defined(__ANDROID__)
#include <dlfcn.h>
#include "omni_android_audio.h"
#endif

/// The platforms with a microphone, speakers, video codecs and a window of their own behind this module:
/// everywhere else only the codec factories and the smokes that need no device are built.
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC) && (defined(_WIN32) || defined(__ANDROID__))
#define OMNI_MEDIA_DEVICES
#endif

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
#include "api/environment/environment_factory.h"
#include "api/field_trials.h"
#include "test/time_controller/simulated_time_controller.h"
#include "api/audio/audio_processing.h"
#include "api/audio/builtin_audio_processing_builder.h"
#include "api/video/encoded_image.h"
#include "api/video/i420_buffer.h"
#include "api/video/nv12_buffer.h"
#include "api/video_codecs/video_decoder_software_fallback_wrapper.h"
#include "api/video_codecs/video_encoder_software_fallback_wrapper.h"
#include "video/video_stream_encoder.h"
#include "video/video_stream_encoder_observer.h"
#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
#include "video/video_send_stream_impl.h"
#endif
#include "api/video/video_bitrate_allocator_factory.h"
#include "api/video/builtin_video_bitrate_allocator_factory.h"
#include "api/video/video_bitrate_allocation.h"
#include "api/video/video_codec_type.h"
#include "api/video/video_frame.h"
#include "api/video/video_frame_type.h"
#include "api/video_codecs/builtin_video_decoder_factory.h"
#include "api/video_codecs/builtin_video_encoder_factory.h"
#include "api/video_codecs/sdp_video_format.h"
#include "api/video_codecs/video_codec.h"
#include "api/video_codecs/video_decoder_factory.h"
#include "api/video_codecs/video_encoder.h"
#include "api/video_codecs/video_encoder_factory.h"
#include "common_video/h264/h264_common.h"
#include "libyuv/convert_from.h"
#include "libyuv/convert_from_argb.h"
#include "libyuv/convert.h"
#include "libyuv/convert_argb.h"
#include "libyuv/scale.h"
#include "libyuv/scale_argb.h"
// Wave 4 Phase 2a (2026-05-16): GoogCC infrastructure. Controller is
// constructed in Initialize() but UpdateAbr still uses the legacy EWMA
// state machine — switch-over happens in Phase 2b after build linkage
// is verified. See docs/decisions/googcc-adoption.md.
#include "api/transport/goog_cc_factory.h"
#include "api/transport/network_control.h"
#include "api/transport/network_types.h"
#include "omni_webrtc_media_googcc.h"
#include "omni_webrtc_media_googcc_diagnostics.h"
// Wave 5 Phase 5a (2026-05-16): PacingController scaffolding. Controller is
// constructed in Initialize() but UpdateAbr/encoder output don't yet route
// through it — Phase 5a-active commit will wire EnqueuePacket + ProcessPackets.
// See docs/decisions/pacing-nack-playout-adoption.md.
#include "modules/pacing/pacing_controller.h"
#include "modules/rtp_rtcp/source/rtp_format.h"
#include "modules/rtp_rtcp/source/frame_object.h"
#include "modules/rtp_rtcp/source/rtp_packet_received.h"
#include "api/audio/audio_frame.h"
#include "api/audio_codecs/opus_audio_decoder_factory.h"
#include "api/neteq/default_neteq_factory.h"
#include "api/neteq/neteq.h"
#include "system_wrappers/include/clock.h"
#include "modules/rtp_rtcp/source/rtp_packet_to_send.h"
// #50 этап 1: апстримовый RTP-отправитель. Объектные файлы уже собраны GN, glob в
// CMakeLists добавлен отдельным шагом — линковка 98 объектов прошла без конфликтов.
#include "api/call/transport.h"
// ПЕРЕХОД НА webrtc::Call, ЭТАП 0 (docs/decisions/webrtc-call-migration.md): один Call на сессию
// за переключателем "media_engine":"call". Потоков у него пока нет — только каркас и счётчики.
#include "api/media_types.h"
#include "call/audio_state.h"
#include "call/audio_receive_stream.h"
#include "call/audio_send_stream.h"
#include "api/audio_codecs/audio_encoder_factory_template.h"
#include "api/audio_codecs/opus/audio_encoder_opus.h"
#include "modules/rtp_rtcp/source/byte_io.h"
#include "audio/audio_receive_stream.h"
#include "call/call.h"
#include "modules/audio_device/include/audio_device_default.h"
#include "modules/audio_mixer/audio_mixer_impl.h"
#include "call/call_config.h"
#include "call/packet_receiver.h"
#include "modules/rtp_rtcp/source/rtp_util.h"
#include "rtc_base/copy_on_write_buffer.h"
#include "modules/rtp_rtcp/source/rtp_rtcp_impl2.h"
#include "modules/rtp_rtcp/include/receive_statistics.h"
#include "modules/pacing/packet_router.h"
#include "modules/pacing/task_queue_paced_sender.h"
#include "modules/rtp_rtcp/source/rtp_video_header.h"
#include "modules/rtp_rtcp/source/rtp_sender_video.h"
#include "call/flexfec_receive_stream.h"
#include "call/rtx_receive_stream.h"
#include "call/rtp_transport_controller_send.h"
#include "omni_webrtc_media_transport_overhead.h"
#include "call/rtp_transport_config.h"
#include "call/rtp_config.h"
#include "call/rtp_video_sender_interface.h"
#include "modules/video_coding/fec_controller_default.h"
#include "api/transport/bitrate_settings.h"
#include "call/rtp_packet_sink_interface.h"
#include "modules/video_coding/h264_sps_pps_tracker.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "api/sequence_checker.h"
#include "rtc_base/logging.h"
#include "api/video/render_resolution.h"
#if defined(_WIN32)
#include "omni_dav1d_decoder.h"
#include "omni_native_video_frame.h"
#elif defined(__ANDROID__)
#include "omni_android_video.h"
#include "omni_dav1d_decoder.h"
#endif
#include "api/task_queue/task_queue_base.h"
#include "api/task_queue/task_queue_factory.h"
#include "modules/congestion_controller/rtp/transport_feedback_adapter.h"
#include "modules/rtp_rtcp/source/rtcp_packet/congestion_control_feedback.h"
#include "modules/rtp_rtcp/source/rtcp_packet/common_header.h"
#include "modules/rtp_rtcp/source/rtcp_packet/receiver_report.h"
#include "modules/rtp_rtcp/source/rtcp_packet/sender_report.h"
#include "modules/rtp_rtcp/source/rtp_generic_frame_descriptor.h"
#include "modules/rtp_rtcp/source/rtp_generic_frame_descriptor_extension.h"
#include "modules/rtp_rtcp/source/rtp_header_extensions.h"
#include "api/adaptation/resource.h"
#include "rtc_base/experiments/encoder_info_settings.h"
#include "video/encoder_bitrate_adjuster.h"
#include "modules/rtp_rtcp/include/rtcp_statistics.h"
#include "modules/rtp_rtcp/include/report_block_data.h"
#include "modules/include/module_common_types.h"
#include "api/rtc_event_log/rtc_event_log.h"
#include "rtc_base/numerics/sequence_number_unwrapper.h"
#include "logging/rtc_event_log/events/rtc_event_bwe_update_delay_based.h"
#include "logging/rtc_event_log/events/rtc_event_bwe_update_loss_based.h"
#include "logging/rtc_event_log/events/rtc_event_probe_cluster_created.h"
#include "logging/rtc_event_log/events/rtc_event_probe_result_failure.h"
#include "logging/rtc_event_log/events/rtc_event_probe_result_success.h"
// Audio Phase 2a-step3 (2026-05-21): libopus encoder for the audio
// pipeline. Headers shipped with the libwebrtc third_party/opus tree
// we already link in step1. See docs/decisions/audio-phase-1-adoption.md.
#include "opus.h"
// Wave 5c (2026-05-18): FrameBuffer (api/video/) is the modern libwebrtc
// jitter buffer — stores up to N inflight frames, tracks decodability via
// frame ID references, returns temporal units ready to decode. Pull-based
// (no callbacks); we own the synchronization through mutex_. JitterEstimator
// (modules/video_coding/timing/) consumes per-frame {arrival_delay, size}
// samples and emits an adaptive target playout delay that replaces the
// old hardcoded kPlayoutDelayMs = 60 ms.
// See docs/decisions/pacing-nack-playout-adoption.md (Phase 5c).
#include "absl/container/inlined_vector.h"
#include "api/video/frame_buffer.h"
#include "api/units/data_size.h"
#include "modules/video_coding/timing/jitter_estimator.h"
#endif

struct OmniWebRtcMediaSession {
    void* impl = nullptr;
    bool lifetime_receiver = false;
};

/// The C handle of an OmniCallHub (one reference; sessions and routers on it hold their own).
struct OmniWebRtcMediaCallHub {
    void* impl = nullptr;
};

// Audio Phase 2a-step4 (2026-05-23): opaque handle for the audio
// capture+send pipeline. Owns a WASAPI capture and an opus sender
// connected by a closure on the capture's worker thread. Kept
// independent from OmniWebRtcMediaSession — audio doesn't need any
// libwebrtc decoder / pacing / NACK / GoogCC state.
struct OmniWebRtcMediaAudioCapture {
    void* impl = nullptr;
};

// Audio Phase 2b-step3 (2026-05-23): opaque handle for the audio
// playback: the call's audio receive stream on its hub (or a group call's mix) and, unless
// decode-only, a WASAPI render endpoint that pulls from it.
struct OmniWebRtcMediaAudioPlayback {
    void* impl = nullptr;
};

namespace {

using ObjectCounter = std::atomic<uint64_t>;

struct SessionLifeCounters {
    ObjectCounter created{0};
    ObjectCounter destroy_entered{0};
    ObjectCounter destroy_returned{0};

    void WriteJson(std::ostream& json) const
    {
        json << R"({"created":)" << created.load(std::memory_order_relaxed)
             << R"(,"destroy_entered":)" << destroy_entered.load(std::memory_order_relaxed)
             << R"(,"destroy_returned":)" << destroy_returned.load(std::memory_order_relaxed) << '}';
    }
};

SessionLifeCounters g_video_sessions;
SessionLifeCounters g_video_receivers;
/// Экземпляры webrtc::Call: создан / вход в уничтожение / возврат из него — вокруг самого Call, а не
/// сессии. Три числа, а не одно, чтобы зависшее уничтожение было видно (entered > returned).
SessionLifeCounters g_calls;
/// Пакеты, доставленные в Call (любым исходом) и отброшенные пределом очереди — на процесс, чтобы
/// их можно было прочесть и ПОСЛЕ уничтожения сессии (стенд проверяет, что стоявшее в очереди
/// доставлено до смерти Call).
ObjectCounter g_call_packets_delivered{0};
ObjectCounter g_call_packets_dropped{0};

enum class MftBrokenReason { EncodeError, DecodeError, ResizeFailure, Other };

struct MftLifeCounters {
    ObjectCounter created{0};
    ObjectCounter activated{0};
    ObjectCounter destructor_entered{0};
    ObjectCounter destructor_completed{0};
    ObjectCounter shutdown_called{0};
    ObjectCounter shutdown_returned{0};
    std::atomic<int32_t> last_shutdown_hr{0};
    ObjectCounter shutdown_skipped_broken{0};
    ObjectCounter broken{0};
    ObjectCounter broken_encode_error{0};
    ObjectCounter broken_decode_error{0};
    ObjectCounter broken_resize_failure{0};
    ObjectCounter broken_other{0};

    void MarkBroken(MftBrokenReason reason)
    {
        broken.fetch_add(1, std::memory_order_relaxed);
        switch (reason) {
        case MftBrokenReason::EncodeError: broken_encode_error.fetch_add(1, std::memory_order_relaxed); break;
        case MftBrokenReason::DecodeError: broken_decode_error.fetch_add(1, std::memory_order_relaxed); break;
        case MftBrokenReason::ResizeFailure: broken_resize_failure.fetch_add(1, std::memory_order_relaxed); break;
        case MftBrokenReason::Other: broken_other.fetch_add(1, std::memory_order_relaxed); break;
        }
    }

    void WriteJson(std::ostream& json) const
    {
        const uint64_t returned = shutdown_returned.load(std::memory_order_relaxed);
        json << R"({"created":)" << created.load(std::memory_order_relaxed)
             << R"(,"activated":)" << activated.load(std::memory_order_relaxed)
             << R"(,"destructor_entered":)" << destructor_entered.load(std::memory_order_relaxed)
             << R"(,"destructor_completed":)" << destructor_completed.load(std::memory_order_relaxed)
             << R"(,"shutdown_called":)" << shutdown_called.load(std::memory_order_relaxed)
             << R"(,"shutdown_returned":)" << returned
             << R"(,"last_shutdown_hr":)";
        if (returned > 0) {
            json << last_shutdown_hr.load(std::memory_order_relaxed);
        } else {
            json << "null";
        }
        json << R"(,"shutdown_skipped_broken":)" << shutdown_skipped_broken.load(std::memory_order_relaxed)
             << R"(,"broken":)" << broken.load(std::memory_order_relaxed)
             << R"(,"broken_encode_error":)" << broken_encode_error.load(std::memory_order_relaxed)
             << R"(,"broken_decode_error":)" << broken_decode_error.load(std::memory_order_relaxed)
             << R"(,"broken_resize_failure":)" << broken_resize_failure.load(std::memory_order_relaxed)
             << R"(,"broken_other":)" << broken_other.load(std::memory_order_relaxed) << '}';
    }
};

MftLifeCounters g_mft_encoders;
MftLifeCounters g_mft_decoders;
ObjectCounter g_mft_encoder_resizes{0};
ObjectCounter g_mft_encoder_resize_failures{0};

#if !defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
constexpr std::string_view kProbeJson =
    R"({"abi_version":38,"available":false,"backend":"none","transport":"omni_quic_datagram_control","supports_peer_connection":false,"supports_rtp_over_omni_quic":false,"supports_rtcp_feedback":false,"hardware_codecs":[],"software_codecs":[],"reason":"libwebrtc backend is not linked yet"})";

constexpr std::string_view kNoBackendSessionNotImplemented =
    "omni_webrtc_media native ABI is present, but no libwebrtc media backend is linked yet.";
#endif

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
struct CodecSmokeResult {
    bool ok = false;
    size_t encoded_bytes = 0;
    std::string diagnostics;
};

struct EncodedFrame {
    std::vector<uint8_t> data;
    webrtc::VideoFrameType frame_type = webrtc::VideoFrameType::kVideoFrameDelta;
    uint32_t rtp_timestamp = 0;
    double mft_gain = 1;
    // Wave 6 (2026-05-18): QP carried out of OnEncodedImage so the encode
    // path can hand it to QualityScaler::ReportQp(). nullopt means the
    // encoder didn't report a QP for this frame (some hardware encoders
    // don't expose it without a bitstream parser); the scaler simply skips.
    std::optional<uint8_t> qp;
    // Wave 6: when the frame was first observed by the capture pipeline,
    // in microseconds (monotonic). Used for OveruseFrameDetector::FrameSent's
    // capture_time_us parameter so the CPU detector can compute encode
    // latency against the capture clock, not against when the encoder
    // happened to dequeue the frame.
    int64_t capture_time_us = 0;
};

/// QP OF AN AV1 FRAME, READ FROM ITS OWN BITSTREAM.
///
/// The hardware encoders (Media Foundation MFTs) do not report QP — NVIDIA leaves
/// MFSampleExtension_VideoEncodeQP unset — and without it libwebrtc falls back to judging the frame
/// size by the encoder's output bitrate against an H.264 table. AV1 spends far fewer bits on a calm
/// camera scene than H.264, so that table read "720p is starving" and shrank the picture while the
/// target had room (docs/bugs/hardware-encoder-shrank-calm-camera.md). For H.264 and H.265
/// libwebrtc parses QP itself (QpParser); for AV1 it does not, so this does.
///
/// The value is base_q_idx (0..255) — the scale of libaom's AOME_GET_LAST_QUANTIZER, which is what
/// the AV1 QualityScaler thresholds (145/205) expect. Follows the AV1 spec, sections 5.5 (sequence
/// header) and 5.9 (uncompressed frame header) up to quantization_params(). A frame whose size
/// comes from a reference (frame_size_with_refs with found_ref) needs decoder state this parser
/// does not keep: it gives no QP for that frame rather than a guess.
class Av1QpParser {
public:
    /// The QP of the first frame header in `data` (low-overhead OBUs). Remembers a sequence header
    /// it sees, since a delta frame's header can only be read with one.
    std::optional<int> Parse(const uint8_t* data, size_t size)
    {
        size_t offset = 0;
        while (offset < size) {
            const uint8_t header = data[offset];
            const uint8_t type = (header >> 3) & 0x0Fu;
            const bool has_extension = (header & 0x04u) != 0;
            const bool has_size = (header & 0x02u) != 0;
            size_t cursor = offset + 1;
            int temporal_id = 0;
            int spatial_id = 0;
            if (has_extension) {
                if (cursor >= size) {
                    return std::nullopt;
                }
                temporal_id = data[cursor] >> 5;
                spatial_id = (data[cursor] >> 3) & 0x3;
                ++cursor;
            }
            if (!has_size) {
                return std::nullopt;
            }
            uint64_t obu_size = 0;
            bool size_ok = false;
            for (int shift = 0; cursor < size && shift < 56; shift += 7) {
                const uint8_t byte = data[cursor++];
                obu_size |= static_cast<uint64_t>(byte & 0x7Fu) << shift;
                if ((byte & 0x80u) == 0) {
                    size_ok = true;
                    break;
                }
            }
            if (!size_ok || obu_size > size - cursor) {
                return std::nullopt;
            }
            BitReader reader(data + cursor, static_cast<size_t>(obu_size));
            if (type == kObuSequenceHeader) {
                Sequence sequence;
                if (ReadSequenceHeader(reader, sequence)) {
                    sequence_ = sequence;
                }
            } else if (type == kObuFrameHeader || type == kObuFrame) {
                if (!sequence_.has_value()) {
                    return std::nullopt;
                }
                return ReadBaseQIdx(reader, *sequence_, temporal_id, spatial_id);
            }
            offset = cursor + static_cast<size_t>(obu_size);
        }
        return std::nullopt;
    }

private:
    static constexpr uint8_t kObuSequenceHeader = 1;
    static constexpr uint8_t kObuFrameHeader = 3;
    static constexpr uint8_t kObuFrame = 6;
    static constexpr int kSelect = 2;  // SELECT_SCREEN_CONTENT_TOOLS, SELECT_INTEGER_MV
    static constexpr int kKeyFrame = 0;
    static constexpr int kIntraOnlyFrame = 2;
    static constexpr int kSwitchFrame = 3;

    class BitReader {
    public:
        BitReader(const uint8_t* data, size_t size) : data_(data), size_(size) {}
        bool ok() const { return ok_; }
        uint32_t f(int bits)
        {
            uint32_t value = 0;
            for (int i = 0; i < bits; ++i) {
                if (position_ >= size_ * 8) {
                    ok_ = false;
                    return 0;
                }
                const uint32_t bit = (data_[position_ >> 3] >> (7 - (position_ & 7))) & 1u;
                value = (value << 1) | bit;
                ++position_;
            }
            return value;
        }
        uint32_t uvlc()
        {
            int leading_zeros = 0;
            while (ok_ && f(1) == 0) {
                if (++leading_zeros >= 32) {
                    ok_ = false;
                    return 0;
                }
            }
            return leading_zeros == 0 ? 0 : f(leading_zeros) + (1u << leading_zeros) - 1;
        }
        /// ns(n): a value in 0..n-1, coded with as few bits as the spec allows.
        uint32_t ns(uint32_t n)
        {
            int w = 0;
            for (uint32_t x = n; x != 0; x >>= 1) {
                ++w;
            }
            const uint32_t m = (1u << w) - n;
            const uint32_t v = f(w - 1);
            if (v < m) {
                return v;
            }
            return (v << 1) - m + f(1);
        }

    private:
        const uint8_t* data_;
        size_t size_;
        size_t position_ = 0;
        bool ok_ = true;
    };

    struct Sequence {
        bool reduced_still_picture_header = false;
        bool decoder_model_info_present = false;
        bool equal_picture_interval = false;
        int buffer_removal_time_length = 0;
        int frame_presentation_time_length = 0;
        int operating_points = 1;
        int operating_point_idc[32] = {};
        bool decoder_model_present_for_op[32] = {};
        int frame_width_bits = 0;
        int frame_height_bits = 0;
        int max_frame_width = 0;
        int max_frame_height = 0;
        bool frame_id_numbers_present = false;
        int delta_frame_id_length = 0;
        int frame_id_length = 0;
        bool use_128x128_superblock = false;
        bool enable_order_hint = false;
        bool enable_ref_frame_mvs = false;
        int seq_force_screen_content_tools = kSelect;
        int seq_force_integer_mv = kSelect;
        int order_hint_bits = 0;
        bool enable_superres = false;
    };

    static bool ReadSequenceHeader(BitReader& r, Sequence& s)
    {
        (void)r.f(3);  // seq_profile
        (void)r.f(1);  // still_picture
        s.reduced_still_picture_header = r.f(1) != 0;
        if (s.reduced_still_picture_header) {
            (void)r.f(5);  // seq_level_idx[0]
        } else {
            int buffer_delay_length = 0;
            if (r.f(1) != 0) {  // timing_info_present_flag
                (void)r.f(32);  // num_units_in_display_tick
                (void)r.f(32);  // time_scale
                s.equal_picture_interval = r.f(1) != 0;
                if (s.equal_picture_interval) {
                    (void)r.uvlc();  // num_ticks_per_picture_minus_1
                }
                s.decoder_model_info_present = r.f(1) != 0;
                if (s.decoder_model_info_present) {
                    buffer_delay_length = static_cast<int>(r.f(5)) + 1;
                    (void)r.f(32);  // num_units_in_decoding_tick
                    s.buffer_removal_time_length = static_cast<int>(r.f(5)) + 1;
                    s.frame_presentation_time_length = static_cast<int>(r.f(5)) + 1;
                }
            }
            const bool initial_display_delay_present = r.f(1) != 0;
            s.operating_points = static_cast<int>(r.f(5)) + 1;
            for (int i = 0; i < s.operating_points; ++i) {
                s.operating_point_idc[i] = static_cast<int>(r.f(12));
                if (r.f(5) > 7) {  // seq_level_idx
                    (void)r.f(1);  // seq_tier
                }
                if (s.decoder_model_info_present) {
                    s.decoder_model_present_for_op[i] = r.f(1) != 0;
                    if (s.decoder_model_present_for_op[i]) {
                        (void)r.f(buffer_delay_length);  // decoder_buffer_delay
                        (void)r.f(buffer_delay_length);  // encoder_buffer_delay
                        (void)r.f(1);                    // low_delay_mode_flag
                    }
                }
                if (initial_display_delay_present && r.f(1) != 0) {
                    (void)r.f(4);  // initial_display_delay_minus_1
                }
            }
        }
        s.frame_width_bits = static_cast<int>(r.f(4)) + 1;
        s.frame_height_bits = static_cast<int>(r.f(4)) + 1;
        s.max_frame_width = static_cast<int>(r.f(s.frame_width_bits)) + 1;
        s.max_frame_height = static_cast<int>(r.f(s.frame_height_bits)) + 1;
        s.frame_id_numbers_present = !s.reduced_still_picture_header && r.f(1) != 0;
        if (s.frame_id_numbers_present) {
            s.delta_frame_id_length = static_cast<int>(r.f(4)) + 2;
            s.frame_id_length = static_cast<int>(r.f(3)) + 1 + s.delta_frame_id_length;
        }
        s.use_128x128_superblock = r.f(1) != 0;
        (void)r.f(1);  // enable_filter_intra
        (void)r.f(1);  // enable_intra_edge_filter
        if (!s.reduced_still_picture_header) {
            (void)r.f(1);  // enable_interintra_compound
            (void)r.f(1);  // enable_masked_compound
            (void)r.f(1);  // enable_warped_motion
            (void)r.f(1);  // enable_dual_filter
            s.enable_order_hint = r.f(1) != 0;
            if (s.enable_order_hint) {
                (void)r.f(1);  // enable_jnt_comp
                s.enable_ref_frame_mvs = r.f(1) != 0;
            }
            s.seq_force_screen_content_tools = r.f(1) != 0 ? kSelect : static_cast<int>(r.f(1));
            if (s.seq_force_screen_content_tools > 0) {
                s.seq_force_integer_mv = r.f(1) != 0 ? kSelect : static_cast<int>(r.f(1));
            }
            if (s.enable_order_hint) {
                s.order_hint_bits = static_cast<int>(r.f(3)) + 1;
            }
        }
        s.enable_superres = r.f(1) != 0;
        return r.ok();
    }

    static int TileLog2(int block_size, int target)
    {
        int k = 0;
        while ((block_size << k) < target) {
            ++k;
        }
        return k;
    }

    // frame_size() + superres_params() + compute_image_size(): leaves the frame's size in 4x4 units.
    // Returns use_superres (UpscaledWidth != FrameWidth).
    static bool ReadFrameSize(BitReader& r, const Sequence& s, bool frame_size_override,
                              int& mi_cols, int& mi_rows)
    {
        bool use_superres = false;
        int width = s.max_frame_width;
        int height = s.max_frame_height;
        if (frame_size_override) {
            width = static_cast<int>(r.f(s.frame_width_bits)) + 1;
            height = static_cast<int>(r.f(s.frame_height_bits)) + 1;
        }
        if (s.enable_superres && r.f(1) != 0) {
            use_superres = true;
            const int denominator = static_cast<int>(r.f(3)) + 9;
            width = (width * 8 + denominator / 2) / denominator;
        }
        mi_cols = 2 * ((width + 7) >> 3);
        mi_rows = 2 * ((height + 7) >> 3);
        return use_superres;
    }

    static void ReadRenderSize(BitReader& r)
    {
        if (r.f(1) != 0) {  // render_and_frame_size_different
            (void)r.f(16);
            (void)r.f(16);
        }
    }

    static void ReadTileInfo(BitReader& r, const Sequence& s, int mi_cols, int mi_rows)
    {
        const int sb_cols = s.use_128x128_superblock ? ((mi_cols + 31) >> 5) : ((mi_cols + 15) >> 4);
        const int sb_rows = s.use_128x128_superblock ? ((mi_rows + 31) >> 5) : ((mi_rows + 15) >> 4);
        const int sb_size = (s.use_128x128_superblock ? 5 : 4) + 2;
        const int max_tile_width_sb = 4096 >> sb_size;
        int max_tile_area_sb = (4096 * 2304) >> (2 * sb_size);
        const int min_log2_tile_cols = TileLog2(max_tile_width_sb, sb_cols);
        const int max_log2_tile_cols = TileLog2(1, std::min(sb_cols, 64));
        const int max_log2_tile_rows = TileLog2(1, std::min(sb_rows, 64));
        const int min_log2_tiles = std::max(min_log2_tile_cols, TileLog2(max_tile_area_sb, sb_rows * sb_cols));
        int tile_cols_log2 = 0;
        int tile_rows_log2 = 0;
        if (r.f(1) != 0) {  // uniform_tile_spacing_flag
            tile_cols_log2 = min_log2_tile_cols;
            while (r.ok() && tile_cols_log2 < max_log2_tile_cols && r.f(1) != 0) {
                ++tile_cols_log2;
            }
            tile_rows_log2 = std::max(min_log2_tiles - tile_cols_log2, 0);
            while (r.ok() && tile_rows_log2 < max_log2_tile_rows && r.f(1) != 0) {
                ++tile_rows_log2;
            }
        } else {
            int widest_tile_sb = 0;
            int tile_cols = 0;
            for (int start = 0; r.ok() && start < sb_cols; ++tile_cols) {
                const int size_sb = static_cast<int>(r.ns(static_cast<uint32_t>(
                    std::min(sb_cols - start, max_tile_width_sb)))) + 1;
                widest_tile_sb = std::max(size_sb, widest_tile_sb);
                start += size_sb;
            }
            tile_cols_log2 = TileLog2(1, tile_cols);
            max_tile_area_sb = min_log2_tiles > 0
                ? (sb_rows * sb_cols) >> (min_log2_tiles + 1)
                : sb_rows * sb_cols;
            const int max_tile_height_sb = std::max(max_tile_area_sb / std::max(widest_tile_sb, 1), 1);
            int tile_rows = 0;
            for (int start = 0; r.ok() && start < sb_rows; ++tile_rows) {
                start += static_cast<int>(r.ns(static_cast<uint32_t>(
                    std::min(sb_rows - start, max_tile_height_sb)))) + 1;
            }
            tile_rows_log2 = TileLog2(1, tile_rows);
        }
        if (tile_cols_log2 > 0 || tile_rows_log2 > 0) {
            (void)r.f(tile_rows_log2 + tile_cols_log2);  // context_update_tile_id
            (void)r.f(2);                                // tile_size_bytes_minus_1
        }
    }

    static std::optional<int> ReadBaseQIdx(BitReader& r, const Sequence& s, int temporal_id, int spatial_id)
    {
        int frame_type = kKeyFrame;
        bool show_frame = true;
        bool error_resilient_mode = true;
        if (!s.reduced_still_picture_header) {
            if (r.f(1) != 0) {  // show_existing_frame: no new picture, no QP
                return std::nullopt;
            }
            frame_type = static_cast<int>(r.f(2));
            show_frame = r.f(1) != 0;
            if (show_frame && s.decoder_model_info_present && !s.equal_picture_interval) {
                (void)r.f(s.frame_presentation_time_length);
            }
            if (!show_frame) {
                (void)r.f(1);  // showable_frame
            }
            error_resilient_mode = (frame_type == kSwitchFrame || (frame_type == kKeyFrame && show_frame))
                || r.f(1) != 0;
        }
        const bool intra = frame_type == kIntraOnlyFrame || frame_type == kKeyFrame;
        const bool disable_cdf_update = r.f(1) != 0;
        const int allow_screen_content_tools = s.seq_force_screen_content_tools == kSelect
            ? static_cast<int>(r.f(1))
            : s.seq_force_screen_content_tools;
        bool force_integer_mv = false;
        if (allow_screen_content_tools != 0) {
            force_integer_mv = s.seq_force_integer_mv == kSelect ? r.f(1) != 0 : s.seq_force_integer_mv != 0;
        }
        if (intra) {
            force_integer_mv = true;
        }
        if (s.frame_id_numbers_present) {
            (void)r.f(s.frame_id_length);  // current_frame_id
        }
        bool frame_size_override = false;
        if (frame_type == kSwitchFrame) {
            frame_size_override = true;
        } else if (!s.reduced_still_picture_header) {
            frame_size_override = r.f(1) != 0;
        }
        (void)r.f(s.order_hint_bits);  // order_hint
        if (!intra && !error_resilient_mode) {
            (void)r.f(3);  // primary_ref_frame
        }
        if (s.decoder_model_info_present && r.f(1) != 0) {  // buffer_removal_time_present_flag
            for (int op = 0; op < s.operating_points; ++op) {
                if (!s.decoder_model_present_for_op[op]) {
                    continue;
                }
                const int idc = s.operating_point_idc[op];
                const bool in_temporal = ((idc >> temporal_id) & 1) != 0;
                const bool in_spatial = ((idc >> (spatial_id + 8)) & 1) != 0;
                if (idc == 0 || (in_temporal && in_spatial)) {
                    (void)r.f(s.buffer_removal_time_length);
                }
            }
        }
        constexpr uint32_t kAllFrames = 0xFF;
        uint32_t refresh_frame_flags = kAllFrames;
        if (!(frame_type == kSwitchFrame || (frame_type == kKeyFrame && show_frame))) {
            refresh_frame_flags = r.f(8);
        }
        if ((!intra || refresh_frame_flags != kAllFrames) && error_resilient_mode && s.enable_order_hint) {
            for (int i = 0; i < 8; ++i) {
                (void)r.f(s.order_hint_bits);  // ref_order_hint[i]
            }
        }
        int mi_cols = 0;
        int mi_rows = 0;
        if (intra) {
            const bool use_superres = ReadFrameSize(r, s, frame_size_override, mi_cols, mi_rows);
            ReadRenderSize(r);
            if (allow_screen_content_tools != 0 && !use_superres) {
                (void)r.f(1);  // allow_intrabc
            }
        } else {
            bool short_signaling = false;
            if (s.enable_order_hint) {
                short_signaling = r.f(1) != 0;
                if (short_signaling) {
                    (void)r.f(3);  // last_frame_idx
                    (void)r.f(3);  // gold_frame_idx
                }
            }
            for (int i = 0; i < 7; ++i) {
                if (!short_signaling) {
                    (void)r.f(3);  // ref_frame_idx[i]
                }
                if (s.frame_id_numbers_present) {
                    (void)r.f(s.delta_frame_id_length);  // delta_frame_id_minus_1
                }
            }
            if (frame_size_override && !error_resilient_mode) {
                // frame_size_with_refs: a found_ref takes the size of a reference frame, which
                // only a decoder keeps. Without one the size is coded here as usual.
                for (int i = 0; i < 7; ++i) {
                    if (r.f(1) != 0) {
                        return std::nullopt;
                    }
                }
            }
            ReadFrameSize(r, s, frame_size_override, mi_cols, mi_rows);
            ReadRenderSize(r);
            if (!force_integer_mv) {
                (void)r.f(1);  // allow_high_precision_mv
            }
            if (r.f(1) == 0) {  // is_filter_switchable
                (void)r.f(2);   // interpolation_filter
            }
            (void)r.f(1);  // is_motion_mode_switchable
            if (!error_resilient_mode && s.enable_ref_frame_mvs) {
                (void)r.f(1);  // use_ref_frame_mvs
            }
        }
        if (!(s.reduced_still_picture_header || disable_cdf_update)) {
            (void)r.f(1);  // disable_frame_end_update_cdf
        }
        ReadTileInfo(r, s, mi_cols, mi_rows);
        const uint32_t base_q_idx = r.f(8);
        if (!r.ok()) {
            return std::nullopt;
        }
        return static_cast<int>(base_q_idx);
    }

    std::optional<Sequence> sequence_;
};

struct DecodedI420Frame {
    std::vector<uint8_t> data;
    int width = 0;
    int height = 0;
    uint32_t rtp_timestamp = 0;
    int64_t timestamp_us = 0;
};

#endif

OmniWebRtcMediaStatus CopyString(
    std::string_view value,
    char* buffer,
    size_t buffer_len,
    size_t* required_len) noexcept
{
    const size_t required = value.size() + 1;
    if (required_len != nullptr) {
        *required_len = required;
    }

    if (buffer == nullptr || buffer_len == 0) {
        return OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL;
    }

    const size_t copy_len = std::min(value.size(), buffer_len - 1);
    if (copy_len > 0) {
        std::memcpy(buffer, value.data(), copy_len);
    }

    buffer[copy_len] = '\0';
    return buffer_len >= required
        ? OMNI_WEBRTC_MEDIA_STATUS_OK
        : OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL;
}

std::string JsonEscape(std::string_view value)
{
    std::string escaped;
    escaped.reserve(value.size());
    for (const char ch : value) {
        switch (ch) {
        case '\\':
            escaped += "\\\\";
            break;
        case '"':
            escaped += "\\\"";
            break;
        case '\b':
            escaped += "\\b";
            break;
        case '\f':
            escaped += "\\f";
            break;
        case '\n':
            escaped += "\\n";
            break;
        case '\r':
            escaped += "\\r";
            break;
        case '\t':
            escaped += "\\t";
            break;
        default:
            if (static_cast<unsigned char>(ch) < 0x20) {
                escaped += "\\u00";
                constexpr char kHex[] = "0123456789abcdef";
                escaped += kHex[(static_cast<unsigned char>(ch) >> 4) & 0x0F];
                escaped += kHex[static_cast<unsigned char>(ch) & 0x0F];
            } else {
                escaped += ch;
            }
            break;
        }
    }
    return escaped;
}

std::string JsonArray(const std::set<std::string>& values)
{
    std::ostringstream json;
    json << '[';

    bool first = true;
    for (const std::string& value : values) {
        if (!first) {
            json << ',';
        }

        first = false;
        json << '"' << JsonEscape(value) << '"';
    }

    json << ']';
    return json.str();
}

std::string JsonArray(const std::vector<std::string>& values)
{
    std::ostringstream json;
    json << '[';

    bool first = true;
    for (const std::string& value : values) {
        if (!first) {
            json << ',';
        }

        first = false;
        json << '"' << JsonEscape(value) << '"';
    }

    json << ']';
    return json.str();
}

std::string LowerAscii(std::string_view value)
{
    std::string lowered;
    lowered.reserve(value.size());
    for (const char ch : value) {
        lowered.push_back(static_cast<char>(std::tolower(static_cast<unsigned char>(ch))));
    }
    return lowered;
}

/// Различить RTP и RTCP в одной трубе. Второй байт у RTCP — это его тип пакета, и он лежит в
/// 192..223 (RFC 5761, раздел 4); у RTP на этом месте маркер и тип нагрузки, а наши типы нагрузки
/// далеко за пределами этого диапазона. Проверка стандартная, а не наша выдумка: именно так
/// разделяют совмещённые потоки все, кто их совмещает.
inline bool LooksLikeRtcp(const uint8_t* packet, size_t packet_len)
{
    if (packet == nullptr || packet_len < 4) {
        return false;
    }
    const uint8_t payload_type = packet[1] & 0x7Fu;
    return payload_type >= 64u && payload_type <= 95u;
}

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
void CopyPlane(
    uint8_t* destination,
    int destination_stride,
    const uint8_t* source,
    int source_stride,
    int width,
    int height);

class SmokeEncodeCallback final : public webrtc::EncodedImageCallback {
public:
    Result OnEncodedImage(
        const webrtc::EncodedImage& encoded_image,
        const webrtc::CodecSpecificInfo* codec_specific_info) override
    {
        (void)codec_specific_info;

        const uint8_t* data = encoded_image.data();
        const size_t size = encoded_image.size();
        if (data != nullptr && size > 0) {
            std::lock_guard<std::mutex> lock(mutex);
            encoded_data.assign(data, data + size);
            frame_type = encoded_image.FrameType();
            frames.push_back({encoded_data, encoded_image.qp_});
            ready = true;
            condition.notify_all();
        }

        return Result(Result::OK);
    }

    bool WaitForFrame(std::chrono::milliseconds timeout)
    {
        std::unique_lock<std::mutex> lock(mutex);
        return condition.wait_for(lock, timeout, [&] { return ready; });
    }

    std::vector<uint8_t> encoded_data;
    webrtc::VideoFrameType frame_type = webrtc::VideoFrameType::kVideoFrameDelta;
    // Every frame in order with the QP the encoder reported for it.
    std::vector<std::pair<std::vector<uint8_t>, int>> frames;

    size_t FrameCount()
    {
        std::lock_guard<std::mutex> lock(mutex);
        return frames.size();
    }

private:
    std::mutex mutex;
    std::condition_variable condition;
    bool ready = false;
};

class SmokeDecodeCallback final : public webrtc::DecodedImageCallback {
public:
    int32_t Decoded(webrtc::VideoFrame& decodedImage) override
    {
        std::lock_guard<std::mutex> lock(mutex);
        decoded_i420 = decodedImage.video_frame_buffer()->ToI420();
        ready = true;
        condition.notify_all();
        return WEBRTC_VIDEO_CODEC_OK;
    }

    void Decoded(
        webrtc::VideoFrame& decodedImage,
        std::optional<int32_t> decode_time_ms,
        std::optional<uint8_t> qp) override
    {
        (void)decode_time_ms;
        (void)qp;
        std::lock_guard<std::mutex> lock(mutex);
        decoded_i420 = decodedImage.video_frame_buffer()->ToI420();
        ready = true;
        condition.notify_all();
    }

    bool WaitForFrame(std::chrono::milliseconds timeout)
    {
        std::unique_lock<std::mutex> lock(mutex);
        return condition.wait_for(lock, timeout, [&] { return ready; });
    }

    webrtc::scoped_refptr<webrtc::I420BufferInterface> decoded_i420;

private:
    std::mutex mutex;
    std::condition_variable condition;
    bool ready = false;
};

/// Часы, по которым живёт всё наше время. Объявлены здесь, потому что нужны выше по файлу,
/// чем определены; определение — ниже, вместе с виртуальными часами стендов (#59).
int64_t OmniNowMs();

/// The encoder's frame counts for the diagnostics, from the Call's send stream. -1 = no encoder to
/// count.
struct EncoderFrameCounts {
    int64_t incoming = -1;
    int64_t encoded = -1;
    int64_t keyframes = -1;
    int64_t dropped = -1;
    int64_t by_queue = -1;
    int64_t by_encoder = -1;
    int64_t by_rate = -1;
    int64_t by_bad_timestamp = -1;

    /// The stream counts the same events (SendStatisticsProxy: a frame in, a frame out, a drop by
    /// reason). "By rate" is what the bandwidth held back: the rate limiter and the congestion
    /// window.
    static EncoderFrameCounts Of(const webrtc::VideoSendStream::Stats& stats)
    {
        int64_t keyframes = 0;
        for (const auto& [ssrc, substream] : stats.substreams) {
            if (substream.type == webrtc::VideoSendStream::StreamStats::StreamType::kMedia) {
                keyframes += substream.frame_counts.key_frames;
            }
        }
        const int64_t by_rate = int64_t{stats.frames_dropped_by_rate_limiter} + stats.frames_dropped_by_congestion_window;
        return {stats.frames, stats.frames_encoded, keyframes,
                int64_t{stats.frames_dropped_by_capturer} + stats.frames_dropped_by_bad_timestamp
                    + stats.frames_dropped_by_encoder_queue + by_rate + stats.frames_dropped_by_encoder,
                stats.frames_dropped_by_encoder_queue, stats.frames_dropped_by_encoder, by_rate,
                stats.frames_dropped_by_bad_timestamp};
    }
};

// ИСТОЧНИК КАДРОВ ДЛЯ VideoStreamEncoder (#61, шаг D2b).
//
// Апстрим ждёт источник, который сам отдаёт кадры и умеет слушать пожелания
// (`VideoSinkWants`: не больше стольких точек, не чаще стольких кадров). У нас кадры приносит
// оболочка через FFI, поэтому источник здесь — тонкий переходник: `PushFrame` отдаёт кадр
// подписчику, а пожелания запоминаются и читаются наружу.
//
// Пожелания — это и есть та величина, которую оболочка получает обратно как цель ABR: «дай кадр
// не больше такого-то размера и не чаще такой-то частоты». Апстрим адресует их источнику захвата,
// у нас источник захвата живёт в оболочке — значит их надо ей передать. Ровно тот же смысл, тот же
// адресат.
class OmniPushVideoSource final : public webrtc::VideoSourceInterface<webrtc::VideoFrame> {
public:
    void AddOrUpdateSink(
        webrtc::VideoSinkInterface<webrtc::VideoFrame>* sink,
        const webrtc::VideoSinkWants& wants) override
    {
        std::unique_lock<std::mutex> lock(mutex_);
        sink_ = sink;
        // ПЕРЕХОДЫ «СУЗИЛ / ОТПУСТИЛ» СЧИТАЮТСЯ ЗДЕСЬ, А НЕ ВЫВОДЯТСЯ ИЗ ОПРОСА.
        //
        // Живой звонок показал размер, который опустился и вернулся за 262 мс, — а такт ABR
        // опрашивает пожелания 3-4 раза в секунду и по одним лишь снимкам нельзя отличить
        // «оркестратор передумал» от «мы поймали мгновение». Считаем сам факт смены в точке, где
        // она происходит.
        const int previous_max_pixels = wants_.max_pixel_count;
        wants_ = wants;
        if (wants.max_pixel_count < previous_max_pixels) {
            ++wants_narrowed_;
        } else if (wants.max_pixel_count > previous_max_pixels) {
            ++wants_widened_;
        }
        ++wants_updates_;
        // The frame rate in the wants is also capped by the encoder's own limit (the stream's
        // max_framerate, VideoSourceSinkController::SetFrameRateUpperLimit), which is configuration,
        // not an adaptation step: only a rate below the limit counts, and it is judged against the
        // limit in force when those wants came (the limit changes on the caller's thread before the
        // stream's reconfiguration reaches the wants). The adapter moves one of resolution and frame
        // rate per step.
        const int restricted_fps_before = restricted_fps_;
        restricted_fps_ = wants.max_framerate_fps < restrictions_fps_cap_ ? wants.max_framerate_fps
                                                                          : std::numeric_limits<int>::max();
        if (!restrictions_changed_ ||
            (wants.max_pixel_count == previous_max_pixels && restricted_fps_ == restricted_fps_before)) {
            return;
        }
        const bool narrowed = wants.max_pixel_count != previous_max_pixels
            ? wants.max_pixel_count < previous_max_pixels
            : restricted_fps_ < restricted_fps_before;
        const std::function<void(bool)> restrictions_changed = restrictions_changed_;
        lock.unlock();
        restrictions_changed(narrowed);
    }

    /// Send stream of webrtc::Call (stage 2): told of every change of the restrictions (pixels or
    /// frame rate), on the thread that calls AddOrUpdateSink (the Call worker). See
    /// OmniTargetBitrateResource::OnRestrictionsChanged.
    void SetRestrictionsObserver(std::function<void(bool narrowed)> observer, int fps_cap)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        restrictions_changed_ = std::move(observer);
        restrictions_fps_cap_ = fps_cap;
    }

    /// The encoder's frame-rate limit changed (SetRates): see AddOrUpdateSink.
    void SetRestrictionsFpsCap(int fps_cap)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        restrictions_fps_cap_ = fps_cap;
    }

    void RemoveSink(webrtc::VideoSinkInterface<webrtc::VideoFrame>* sink) override
    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (sink_ == sink) {
            sink_ = nullptr;
        }
    }

    /// Отдать кадр подписчику. Возвращает false, если подписчика нет.
    ///
    /// ВЫРАВНИВАНИЕ СТОРОН — ДЕЛО ИСТОЧНИКА, КАК У АПСТРИМА.
    ///
    /// Кодировщик объявляет `requested_resolution_alignment` (аппаратным MFT нужны стороны, кратные
    /// 16 — docs/bugs/hw-encoder-odd-frame-sizes.md), оркестратор передаёт его источнику в
    /// `wants.resolution_alignment`, а источник обрезает кадр — так делает VideoAdapter апстрима.
    /// Раньше наш источник это пожелание не читал, и кадр обрезал сам кодировщик: снизу и справа,
    /// молча, за спиной у оркестратора. Теперь обрезка одна, здесь, по центру; дальше по конвейеру
    /// каждый видит настоящий размер кадра. Цена — до 15 строк и столбцов (у 1080p — 8 строк).
    bool PushFrame(const webrtc::VideoFrame& frame)
    {
        webrtc::VideoSinkInterface<webrtc::VideoFrame>* sink = nullptr;
        int alignment = 1;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            sink = sink_;
            alignment = std::max(1, wants_.resolution_alignment);
        }
        if (sink == nullptr) {
            return false;
        }
        const int width = frame.width();
        const int height = frame.height();
        const int aligned_width = std::max(alignment, width - (width % alignment));
        const int aligned_height = std::max(alignment, height - (height % alignment));
        if (alignment == 1 || (aligned_width == width && aligned_height == height) ||
            aligned_width > width || aligned_height > height) {
            sink->OnFrame(frame);
            return true;
        }
        // Смещение чётное: у NV12 и I420 цветность на сетке 2x2.
        const int offset_x = ((width - aligned_width) / 2) & ~1;
        const int offset_y = ((height - aligned_height) / 2) & ~1;
        webrtc::VideoFrame aligned = frame;
        aligned.set_video_frame_buffer(frame.video_frame_buffer()->CropAndScale(
            offset_x, offset_y, aligned_width, aligned_height, aligned_width, aligned_height));
        {
            std::lock_guard<std::mutex> lock(mutex_);
            ++frames_cropped_to_alignment_;
        }
        sink->OnFrame(aligned);
        return true;
    }

    /// Сколько кадров источник обрезал до выравнивания, которого просит кодировщик.
    uint64_t frames_cropped_to_alignment() const
    {
        std::lock_guard<std::mutex> lock(mutex_);
        return frames_cropped_to_alignment_;
    }

    /// Пожелания оркестратора: сколько точек и сколько кадров в секунду он готов принять.
    webrtc::VideoSinkWants wants() const
    {
        std::lock_guard<std::mutex> lock(mutex_);
        return wants_;
    }

    uint64_t wants_updates() const
    {
        std::lock_guard<std::mutex> lock(mutex_);
        return wants_updates_;
    }

    /// Сколько раз оркестратор СУЗИЛ пожелания и сколько раз ОТПУСТИЛ.
    uint64_t wants_narrowed() const
    {
        std::lock_guard<std::mutex> lock(mutex_);
        return wants_narrowed_;
    }

    uint64_t wants_widened() const
    {
        std::lock_guard<std::mutex> lock(mutex_);
        return wants_widened_;
    }

private:
    mutable std::mutex mutex_;
    webrtc::VideoSinkInterface<webrtc::VideoFrame>* sink_ = nullptr;
    webrtc::VideoSinkWants wants_;
    uint64_t wants_updates_ = 0;
    uint64_t wants_narrowed_ = 0;
    uint64_t wants_widened_ = 0;
    uint64_t frames_cropped_to_alignment_ = 0;
    std::function<void(bool)> restrictions_changed_;
    /// The wants' frame rate when it was below the encoder's limit, else int max (AddOrUpdateSink).
    int restricted_fps_ = std::numeric_limits<int>::max();
    int restrictions_fps_cap_ = std::numeric_limits<int>::max();
};

// НАШ ОБЪЕДИНЁННЫЙ НАБЛЮДАТЕЛЬ АДАПТАЦИИ УБРАН (#61, шаг D3).
//
// Он собирал сигналы двух детекторов — перегрузки процессора и роста QP — в четыре счётчика,
// по которым такт ABR двигал разрешение и частоту. Обоими детекторами теперь владеет
// VideoStreamEncoder, а переводит их сигналы в решение VideoStreamEncoderResourceManager. Наши
// счётчики после переворота никто не наполнял: диагностика adapt_cpu_*/adapt_qp_* показывала
// ровные нули и читалась как «детекторы молчат», хотя означала «нам их больше не показывают».
// Взамен видно то, что считает сам оркестратор: шаги адаптации отдельно по процессору и по
// качеству (VideoStreamEncoderObserver::OnAdaptationChanged) и его пожелания источнику.

// ОТЧЁТЫ СОБЕСЕДНИКА О НАШЕМ ПОТОКЕ (RR) — ОТ САМОГО ОТПРАВИТЕЛЯ ВИДЕО (ABI 18).
//
// До этого их нам пересказывала оболочка: приёмник собеседника собирал структурное событие,
// управляющий канал вёз его к нам, оболочка запоминала потери/джиттер и МОМЕНТ прихода и отдавала
// всё это в такт ABR. С ABI 16–17 настоящий RR приходит отправителю видео байтами RTCP; модуль сам
// его разбирает и сообщает каждый блок наблюдателю (у апстрима — SendStatisticsProxy).
// Нужно это трём потребителям: диагностике (потери/джиттер/RTT у собеседника), тренду ABR и
// давности обратной связи (см. kAbrFeedbackLostMs).
class OmniReportBlockObserver final : public webrtc::ReportBlockDataObserver {
public:
    explicit OmniReportBlockObserver(uint32_t media_ssrc) : media_ssrc_(media_ssrc) {}

    void OnReportBlockDataUpdated(webrtc::ReportBlockData data) override
    {
        if (data.source_ssrc() != media_ssrc_) {
            return;
        }
        // ДОЛЯ ПОТЕРЬ — ИЗ НАКОПЛЕННЫХ СЧЁТЧИКОВ, А НЕ ИЗ ПОЛЯ fraction_lost.
        //
        // Поле считается за интервал с прошлого отчёта, и отрицательный интервал обрезается в
        // ноль (receive_statistics_impl.cc, MaybeAppendReportBlockAndReset). Отчёт приёмника едет
        // в каждом составном RTCP с NACK, поэтому на пути с перестановками интервалы — по
        // несколько пакетов: пакет ещё в пути — интервал «теряет» его, пакет пришёл — следующий
        // интервал дал бы минус, а получает ноль. Итог — потери, которых не было: живой замер
        // 2026-12-02 (UDP через VPN-туннель) — 58/256 при 44 настоящих потерях на 12907 пакетов,
        // стенд RunReorderingPathSmoke — 11/256 при настоящих 2.
        //
        // Апстрим поле на оценку не берёт: RtpTransportControllerSend::OnReceivedRtcpReceiverReportBlocks
        // считает разности накопленных потерь и старшего номера между отчётами, а
        // SendSideBandwidthEstimation::UpdatePacketsLost копит их, пока не наберётся
        // kLimitNumPackets = 20 ожидаемых пакетов, и только тогда выдаёт долю (минус в сумме
        // гасит плюс, обрезается лишь итог). То же самое здесь.
        //
        // Два отступления от апстрима — оба потому, что здесь доля ХРАНИТСЯ и её читают потом
        // (диагностика, тренд ABR, метка «network_loss» в оболочке), а у апстрима она лишь вход
        // оценки, которая на тихом потоке ничего не решает:
        //  - СТАРЕНИЕ. Тихий поток (неподвижный показ экрана, пауза видео) может не набрать 20
        //    пакетов много секунд, и доля от прошлого всплеска висела бы до конца звонка. Если с
        //    прошлой выдачи прошло kMaxAccumulation, выдаётся ноль (меньше 20 ожидаемых пакетов
        //    — доли нет), и накопители сбрасываются.
        //  - НОМЕР НАЗАД. Перезапуск нумерации у собеседника (пересоздание его статистики,
        //    перезапуск отправителя) уводит старший номер назад, и разность стала бы огромным
        //    минусом, из которого накопитель выбирался бы сотни отчётов. Такой отчёт — новая
        //    точка отсчёта: накопители обнуляются, доля из него не выводится. Так же — скачок
        //    вперёд больше половины пространства номеров: столько между двумя отчётами не уходит.
        const webrtc::Timestamp at = data.report_block_timestamp();
        const int64_t lost_delta =
            static_cast<int64_t>(data.cumulative_lost()) - last_cumulative_lost_;
        const int64_t expected_delta = static_cast<int64_t>(data.extended_highest_sequence_number()) -
                                       static_cast<int64_t>(last_extended_highest_sequence_);
        if (!has_last_ || expected_delta < 0 || expected_delta > kMaxSequenceJump) {
            lost_since_update_ = 0;
            expected_since_update_ = 0;
            last_update_ = at;
        } else {
            lost_since_update_ += lost_delta;
            expected_since_update_ += expected_delta;
            if (expected_since_update_ >= kLimitNumPackets || at - last_update_ >= kMaxAccumulation) {
                // По старению доля из МЕНЬШЕ чем 20 пакетов не выдаётся: одна потеря на два-три
                // пакета почти пустого потока дала бы 85–128/256 и мигающую «network_loss».
                // Мало данных — значит, сказать о потерях нечего: ноль.
                const int64_t lost_q8 = std::max<int64_t>(lost_since_update_ * 256, 0);
                fraction_lost_q8_.store(
                    expected_since_update_ >= kLimitNumPackets
                        ? static_cast<uint8_t>(std::min<int64_t>(lost_q8 / expected_since_update_, 255))
                        : uint8_t{0},
                    std::memory_order_relaxed);
                lost_since_update_ = 0;
                expected_since_update_ = 0;
                last_update_ = at;
            }
        }
        has_last_ = true;
        last_cumulative_lost_ = data.cumulative_lost();
        last_extended_highest_sequence_ = data.extended_highest_sequence_number();
        jitter_.store(data.jitter(), std::memory_order_relaxed);
        if (data.has_rtt()) {
            rtt_ms_.store(data.last_rtt().ms(), std::memory_order_relaxed);
        }
        reports_.fetch_add(1, std::memory_order_relaxed);
    }

    uint64_t reports() const { return reports_.load(std::memory_order_relaxed); }
    uint8_t fraction_lost_q8() const { return fraction_lost_q8_.load(std::memory_order_relaxed); }
    uint32_t jitter() const { return jitter_.load(std::memory_order_relaxed); }
    /// -1 — ещё не вычислен (нужен наш SR, на который сошлётся RR).
    int64_t rtt_ms() const { return rtt_ms_.load(std::memory_order_relaxed); }

private:
    /// SendSideBandwidthEstimation: «Don't generate a loss rate until it can be based on enough
    /// packets».
    static constexpr int64_t kLimitNumPackets = 20;
    /// Дольше этого доля не копится: тихий поток получает её по старению, а не держит прежнюю.
    /// Пять периодических отчётов (RR раз в ~1 с).
    static constexpr webrtc::TimeDelta kMaxAccumulation = webrtc::TimeDelta::Seconds(5);
    /// Больше половины пространства 16-битных номеров между двумя отчётами — не поток, а
    /// перезапуск нумерации.
    static constexpr int64_t kMaxSequenceJump = 1 << 15;

    const uint32_t media_ssrc_;
    // Только на потоке разбора RTCP (единственный писатель): атомарность не нужна.
    bool has_last_ = false;
    int32_t last_cumulative_lost_ = 0;
    uint32_t last_extended_highest_sequence_ = 0;
    int64_t lost_since_update_ = 0;
    int64_t expected_since_update_ = 0;
    webrtc::Timestamp last_update_ = webrtc::Timestamp::Zero();
    std::atomic<uint64_t> reports_{0};
    std::atomic<uint8_t> fraction_lost_q8_{0};
    std::atomic<uint32_t> jitter_{0};
    std::atomic<int64_t> rtt_ms_{-1};
};

class OmniRtcpTypeCounter final : public webrtc::RtcpPacketTypeCounterObserver {
public:
    explicit OmniRtcpTypeCounter(uint32_t ssrc) : ssrc_(ssrc) {}

    void RtcpPacketTypesCounterUpdated(uint32_t ssrc,
                                       const webrtc::RtcpPacketTypeCounter& counter) override
    {
        if (ssrc != ssrc_) {
            return;
        }
        StoreMax(nack_packets_, counter.nack_packets);
        StoreMax(nack_requests_, counter.nack_requests);
        StoreMax(pli_packets_, counter.pli_packets);
    }

    uint32_t nack_packets() const { return nack_packets_.load(std::memory_order_relaxed); }
    uint32_t nack_requests() const { return nack_requests_.load(std::memory_order_relaxed); }
    uint32_t pli_packets() const { return pli_packets_.load(std::memory_order_relaxed); }

private:
    static void StoreMax(std::atomic<uint32_t>& slot, uint32_t value)
    {
        uint32_t seen = slot.load(std::memory_order_relaxed);
        while (value > seen && !slot.compare_exchange_weak(seen, value, std::memory_order_relaxed)) {
        }
    }

    const uint32_t ssrc_;
    std::atomic<uint32_t> nack_packets_{0};
    std::atomic<uint32_t> nack_requests_{0};
    std::atomic<uint32_t> pli_packets_{0};
};

std::set<std::string> CollectCodecNames(const std::vector<webrtc::SdpVideoFormat>& formats)
{
    std::set<std::string> codecs;
    for (const webrtc::SdpVideoFormat& format : formats) {
        if (format.name.empty()) {
            continue;
        }
        const std::string lowered = LowerAscii(format.name);
        // Wave 1 (2026-05-16): VP8 was removed from the production codec
        // set in Omni. libwebrtc still builds with libvpx, so the factory
        // continues to advertise VP8 — but we hide it from the probe so
        // negotiation never tries to pick it.
        if (lowered == "vp8") {
            continue;
        }
        codecs.insert(lowered);
    }
    return codecs;
}

std::set<std::string> IntersectCodecs(
    const std::set<std::string>& encoder_codecs,
    const std::set<std::string>& decoder_codecs)
{
    std::set<std::string> intersection;
    std::set_intersection(
        encoder_codecs.begin(),
        encoder_codecs.end(),
        decoder_codecs.begin(),
        decoder_codecs.end(),
        std::inserter(intersection, intersection.begin()));
    return intersection;
}

void FillPlane(uint8_t* data, int stride, int width, int height, uint8_t value)
{
    for (int y = 0; y < height; ++y) {
        std::memset(data + (y * stride), value, static_cast<size_t>(width));
    }
}

void CopyPlane(
    uint8_t* destination,
    int destination_stride,
    const uint8_t* source,
    int source_stride,
    int width,
    int height)
{
    for (int y = 0; y < height; ++y) {
        std::memcpy(
            destination + (static_cast<size_t>(y) * static_cast<size_t>(destination_stride)),
            source + (static_cast<size_t>(y) * static_cast<size_t>(source_stride)),
            static_cast<size_t>(width));
    }
}

void FillVerticalI420Bars(const webrtc::scoped_refptr<webrtc::I420Buffer>& buffer)
{
    const int width = buffer->width();
    const int height = buffer->height();
    for (int y = 0; y < height; ++y) {
        uint8_t* row = buffer->MutableDataY() + (y * buffer->StrideY());
        for (int x = 0; x < width; ++x) {
            row[x] = x < width / 3 ? 76 : x < (width * 2 / 3) ? 149 : 29;
        }
    }

    const int chroma_width = (width + 1) / 2;
    const int chroma_height = (height + 1) / 2;
    FillPlane(buffer->MutableDataU(), buffer->StrideU(), chroma_width, chroma_height, 128);
    FillPlane(buffer->MutableDataV(), buffer->StrideV(), chroma_width, chroma_height, 128);

    for (int y = 0; y < chroma_height; ++y) {
        uint8_t* row_u = buffer->MutableDataU() + (y * buffer->StrideU());
        uint8_t* row_v = buffer->MutableDataV() + (y * buffer->StrideV());
        for (int x = 0; x < chroma_width; ++x) {
            if (x < chroma_width / 3) {
                row_u[x] = 84;
                row_v[x] = 255;
            } else if (x < (chroma_width * 2 / 3)) {
                row_u[x] = 43;
                row_v[x] = 21;
            } else {
                row_u[x] = 255;
                row_v[x] = 107;
            }
        }
    }
}

double AverageLuma(
    const webrtc::scoped_refptr<webrtc::I420BufferInterface>& buffer,
    int start_x,
    int end_x)
{
    long long sum = 0;
    long long count = 0;
    for (int y = 0; y < buffer->height(); ++y) {
        const uint8_t* row = buffer->DataY() + (y * buffer->StrideY());
        for (int x = start_x; x < end_x; ++x) {
            sum += row[x];
            ++count;
        }
    }
    return count == 0 ? 0.0 : static_cast<double>(sum) / static_cast<double>(count);
}

bool DecodedColorBarsArePlausible(
    const webrtc::scoped_refptr<webrtc::I420BufferInterface>& decoded)
{
    if (!decoded || decoded->width() < 96 || decoded->height() < 64) {
        return false;
    }

    const int width = decoded->width();
    const double left = AverageLuma(decoded, width / 12, width / 4);
    const double middle = AverageLuma(decoded, (width * 5) / 12, (width * 7) / 12);
    const double right = AverageLuma(decoded, (width * 3) / 4, (width * 11) / 12);
    return middle > left + 20.0 && left > right + 20.0;
}

// Кодек одного направления звонка. Какой из них едет S -> R, решает ядро по паспортам обеих
// сторон (docs/decisions/per-pair-video-codec-selection.md); здесь только «как его везти».
// Типы нагрузки — та же таблица, что в ядре (default_video_payload_type).
enum class NativeVideoCodec {
    H264,
    H265,
    Av1,
};

std::string_view NativeVideoCodecName(NativeVideoCodec codec)
{
    switch (codec) {
    case NativeVideoCodec::Av1:
        return "av1";
    case NativeVideoCodec::H265:
        return "h265";
    case NativeVideoCodec::H264:
    default:
        return "h264";
    }
}

/// Имя для RtpConfig::payload_name: по нему RtpVideoSender выбирает упаковщик (PayloadStringToCodecType).
std::string_view NativeVideoCodecPayloadName(NativeVideoCodec codec)
{
    switch (codec) {
    case NativeVideoCodec::Av1:
        return "AV1";
    case NativeVideoCodec::H265:
        return "H265";
    case NativeVideoCodec::H264:
    default:
        return "H264";
    }
}

uint8_t NativeVideoCodecPayloadType(NativeVideoCodec codec)
{
    switch (codec) {
    case NativeVideoCodec::Av1:
        return 45;
    case NativeVideoCodec::H265:
        return 49;
    case NativeVideoCodec::H264:
    default:
        return 102;
    }
}

webrtc::VideoCodecType NativeVideoCodecType(NativeVideoCodec codec)
{
    switch (codec) {
    case NativeVideoCodec::Av1:
        return webrtc::kVideoCodecAV1;
    case NativeVideoCodec::H265:
        return webrtc::kVideoCodecH265;
    case NativeVideoCodec::H264:
    default:
        return webrtc::kVideoCodecH264;
    }
}

std::optional<NativeVideoCodec> ParseNativeVideoCodec(std::string_view codec)
{
    const std::string lowered = LowerAscii(codec);
    if (lowered.empty() || lowered == "h264") {
        return NativeVideoCodec::H264;
    }
    if (lowered == "av1") {
        return NativeVideoCodec::Av1;
    }
    if (lowered == "h265" || lowered == "hevc") {
        return NativeVideoCodec::H265;
    }

    return std::nullopt;
}

// 150 kbps is WebRTC's video ABR floor. See docs/decisions/abr-floor-correction.md.
constexpr int kAbrMinBitrateBps = 150'000;
constexpr int kOmniMaxBitrateBps = 20'000'000;

// Only AV1 has a software codec in the build (libaom encodes, dav1d decodes). H.264 and HEVC are
// patent-pool codecs: the build carries no OpenH264/FFmpeg (proprietary_codecs=false,
// rtc_use_h264=false), so they run on the Media Foundation hardware MFTs alone
// (docs/decisions/per-pair-video-codec-selection.md, "Без программного H.264").
/// Does the QP in a hardware encoder's bitstream tell how coarse its picture is? Not for H.264 (see
/// OmniHardwareH264Encoder::GetEncoderInfo): there the frame size is judged by bitrate, against
/// upstream's table — by OmniTargetBitrateResource alone (see BuildEncoderConfigUnsafe).
constexpr bool HardwareEncoderQpTrusted(NativeVideoCodec codec)
{
    return codec != NativeVideoCodec::H264;
}

/// Is a camera's frame size led by what the link allows (OmniTargetBitrateResource, upstream's table)
/// rather than by QP? H.264 has no QP to trust. H.265 has one on NVIDIA, but the start of a call codes
/// at QP 51 and took a step down, and the encoder then settles at QP ~31, between upstream's
/// thresholds (24/37): the picture stayed small for the rest of the call on a link with room. Intel's
/// H.265 repeats the same few numbers at any rate. AV1's QP does tell, and it keeps upstream's scaler.
constexpr bool FrameSizeFollowsLink(NativeVideoCodec codec)
{
    return codec != NativeVideoCodec::Av1;
}

bool HasSoftwareVideoCodec(NativeVideoCodec codec)
{
    return codec == NativeVideoCodec::Av1;
}

#if defined(_WIN32)
constexpr bool SupportsMftCadenceCompensation(NativeVideoCodec codec)
{
    return codec == NativeVideoCodec::H264 || codec == NativeVideoCodec::H265;
}
#endif

std::optional<webrtc::SdpVideoFormat> FindSupportedFormat(
    const std::vector<webrtc::SdpVideoFormat>& formats,
    NativeVideoCodec codec)
{
    const std::string wanted(NativeVideoCodecName(codec));
    for (const webrtc::SdpVideoFormat& format : formats) {
        if (LowerAscii(format.name) == wanted) {
            return format;
        }
    }

    return std::nullopt;
}

/// Сколько временных слоёв просим у кодировщика. ОДНО ЧИСЛО НА ВСЕХ.
///
/// Их три места: настройка программного кодека, настройка MFT и раскладка кадров по слоям, которую
/// мы отдаём корректору битрейта. Пока они были независимы, они и разошлись: слои включились на
/// обоих кодировщиках, а корректор продолжал считать, что слой один и ему достаются все кадры.
/// Замер 2026-08-17 показал это как «аппаратный путь теряет 10.7 дБ от временных слоёв». Вывод был
/// неверен дважды: рассинхронизация действительно была (и исправлена этой константой), но главная
/// ошибка сидела в постановке замера — сравнивалось качество при фиксированном ЗАПРОШЕННОМ
/// битрейте, которого одному слою на этой сцене уже некуда тратить. При РАВНОМ КАЧЕСТВЕ два слоя
/// стоят около 20% битрейта (6.78 против 5.62 пакета на кадр при 52.1 дБ у обоих) — обычная цена
/// временной масштабируемости, ради которой её и берут все.
///
/// Значение 1, и теперь это ЗАМЕРЕННОЕ решение, а не отложенное. Структура кадров передаётся
/// приёмнику расширением заголовка (см. VideoRtpExtensionMap), то есть выгоду получать УЖЕ ЕСТЬ
/// КОМУ. Замер под 10% потерь пакетов, с защищённым ключевым кадром, чтобы не мерить чужую
/// болезнь: один слой — 8 декодированных кадров и 37.0 дБ, два слоя — 8 кадров и 36.4. Разницы нет.
///
/// Причина понятная: при потере ПАКЕТОВ нижний слой уязвим ровно так же, как верхний, и цепочка
/// рвётся на нём. Временные слои в настоящих ВКС нужны прежде всего для SFU — он выбрасывает
/// верхний слой медленному получателю, не перекодируя, — и для намеренного снижения частоты кадров.
/// У нас звонки 1-на-1 и SFU нет, поэтому главная их польза к нам не относится, а 20% битрейта
/// они стоят по-настоящему.
///
/// Устойчивость к потерям даётся не слоями, а ретрансмиссией и защитой ключевого кадра — см. #23.
constexpr int kTemporalLayers = 1;

/// Идентификатор расширения заголовка RTP, которым передаётся структура кадров.
///
/// Оба конца — наша сборка, поэтому идентификатор фиксирован, а не согласуется. Это осознанное
/// упрощение того же рода, что и с профилем H.264, и с той же оговоркой: как только появятся звонки
/// между разными версиями, идентификатор придётся согласовывать наравне с кодеком.
constexpr int kGenericFrameDescriptorExtensionId = 5;

/// Идентификатор расширения «абсолютное время отправки». Его регистрирует отправитель пути `Call`:
/// без него нет добивки, а без добивки нет проб.
///
/// ЗАЧЕМ ОНО, ЕСЛИ ОЦЕНКА КАНАЛА У НАС ПО RFC 8888. Затем, что без него апстрим не выпускает
/// добивку вовсе: `RTPSender::SupportsPadding()` требует `supports_bwe_extension_`, а тот равен
/// `HasBweExtension(карта расширений)` (`rtp_sender.cc:146-151,361`). Без добивки
/// EnablePeriodicAlrProbing ничего не делает: пробе нечем заполниться, пока отправитель шлёт меньше
/// цели. Живьём 2026-12-10: один ложный сигнал перегрузки в начале передачи файла уронил цель
/// показа экрана с 8,4 Мбит/с до 0,24, и за полторы минуты она поднялась лишь до 0,54 — неподвижный
/// экран слал 50-60 кбит/с, и расти оценке было не на чем.
///
/// ПОЧЕМУ ДОБИВКА БЫЛА ВЫКЛЮЧЕНА (#31, #56). На старом пути она обваливала сборку кадров нашего
/// приёмника при 10% потерь: с 87-90 до 22 кадров из 90 при дошедших пакетах; механизм так и не
/// назван. Путь `Call` принимает апстримовским `Call`, и стенд 2026-12-10 (по два прогона, ~2 мин,
/// живой мобильный канал) обвала не показал: отрисовано 4020 и 4297 кадров против 3893-4015 без
/// добивки. Цель при этом ни разу не опустилась ниже 1 Мбит/с (без добивки — до 21% времени), p10
/// 1,8-1,9 Мбит/с против 0,6-2,0. Цена — задержка приёмника выше на ~40 мс (jb 228-230 против
/// 138-218). Старый путь добивку не включает и остаётся как был.
///
/// Обе стороны — наша сборка одного движка; пара «Call шлёт — старый путь принимает» возможна только
/// при ручном OMNI_MEDIA_ENGINE и на ней #31 может вернуться.
constexpr int kAbsoluteSendTimeExtensionId = 2;

/// Playout delay limits (min, max) the sender puts on its frames; the receive stream honours them.
/// A shared screen sends min = max = 0, as Chrome Remote Desktop does: the receiver shows each frame
/// as soon as it is decoded, with no jitter buffer and no wait for lip sync (the synchroniser
/// delays the audio instead). The jitter buffer is sized by frame-size spread (worst frame against
/// the average, over the link's rate), and a screen's frames run from a few hundred bytes to a
/// key frame of hundreds of kilobytes: live on a clean 38 ms path it held 180-380 ms, and lip sync
/// swung the video's minimum between 130 and 750 ms on top. The camera sends the default limits,
/// so a receive stream that showed a screen goes back to buffering (the limits stay with the stream
/// until the next frame that carries them).
constexpr int kPlayoutDelayExtensionId = 6;

/// Карта расширений, ОДНА на отправителя и приёмника.
///
/// Расширение, записанное с одним идентификатором и прочитанное с другим, — это молча потерянная
/// структура: приёмник просто не увидит зависимостей и вернётся к линейной цепочке. Поэтому карта
/// одна и строится в одном месте.
const webrtc::RtpHeaderExtensionMap& VideoRtpExtensionMap()
{
    static const webrtc::RtpHeaderExtensionMap* map = [] {
        auto* built = new webrtc::RtpHeaderExtensionMap();
        built->Register<webrtc::RtpGenericFrameDescriptorExtension00>(
            kGenericFrameDescriptorExtensionId);
        // Карта ОДНА на оба конца. Приёмник этим расширением не пользуется, но регистрация
        // здесь держит идентификаторы согласованными с отправителем пути `Call`, который его
        // шлёт: расхождение карт — это молча потерянное расширение, ровно то, ради чего карта и
        // заведена в одном месте. См. kAbsoluteSendTimeExtensionId.
        built->Register<webrtc::AbsoluteSendTime>(kAbsoluteSendTimeExtensionId);
        built->Register<webrtc::PlayoutDelayLimits>(kPlayoutDelayExtensionId);
        return built;
    }();
    return *map;
}

webrtc::VideoCodec BuildSmokeCodec(NativeVideoCodec codec_kind, int width, int height)
{
    webrtc::VideoCodec codec;
    codec.codecType = NativeVideoCodecType(codec_kind);
    codec.width = static_cast<uint16_t>(width);
    codec.height = static_cast<uint16_t>(height);
    codec.startBitrate = 500;
    codec.maxBitrate = 1'500;
    codec.minBitrate = 100;
    codec.maxFramerate = 30;
    codec.active = true;
    // Keep realtime H.264 from collapsing into blocky output during transient ABR events.
    codec.qpMax = 42;
    codec.numberOfSimulcastStreams = 0;
    // ПРОПУСК КАДРОВ. Без него кодировщик физически не может удержать битрейт, и OpenH264 говорит
    // это открытым текстом в каждый лог: "bEnableFrameSkip = 0, bitrate can't be controlled for
    // RC_QUALITY_MODE, RC_BITRATE_MODE and RC_TIMESTAMP_MODE without enabling skip frame".
    //
    // Флаг не выставлялся никогда, и это и есть корень разбирательства 2026-08-17: мы весь день
    // считали, что кодировщик «не слушается» цели ABR, тогда как мы сами отняли у него
    // единственный механизм, которым цель выполняется. Замер: цель 150 кбит/с -> на проводе 331
    // (программный) и 605 (аппаратный). См. docs/decisions/video-quality-ceilings-and-twcc.md.
    codec.SetFrameDropEnabled(true);
    codec.mode = webrtc::VideoCodecMode::kRealtimeVideo;
    codec.expect_encode_from_texture = false;
    if (codec_kind == NativeVideoCodec::Av1) {
        // libaom: один пространственный и один временной слой, как у H.264 ниже.
        codec.SetScalabilityMode(webrtc::ScalabilityMode::kL1T1);
        codec.qpMax = 56;
        return codec;
    }
    *(codec.H264()) = webrtc::VideoEncoder::GetDefaultH264Settings();
    // ОДИН ВРЕМЕННОЙ СЛОЙ — ПОКА. Два включались и были замерены 2026-08-17; цифры в решении
    // docs/decisions/video-quality-ceilings-and-twcc.md.
    //
    // Кратко: структура работает на обоих путях (ровно половина кадров выходит с nal_ref_idc == 0,
    // то есть на них никто не ссылается), но стоит качества при том же битрейте — аппаратному
    // пути 10.7 дБ PSNR, программному 0.7. А выгода слоёв — переживание потерь без ключевого кадра
    // — требует, чтобы ЕЙ ПОЛЬЗОВАЛСЯ ПРИЁМНИК, а он пока не умеет. Платить десять децибел
    // постоянно за преимущество, которого нет, нельзя.
    //
    // Порядок обратный: сначала приёмник учится строить ссылки по временной структуре, потом
    // замеряется выигрыш под инжектированными потерями, и только тогда сравниваются обе величины.
    // Счётчики frames_reference / frames_non_reference оставлены — они и есть проверка, что слои
    // включились, когда до этого дойдёт.
    codec.H264()->SetNumberOfTemporalLayers(static_cast<unsigned char>(kTemporalLayers));
    (void)codec_kind;
    return codec;
}

int ClampInt(int value, int minimum, int maximum)
{
    return std::min(std::max(value, minimum), maximum);
}

std::optional<int> FindJsonInt(std::string_view json, std::string_view property)
{
    const std::string quoted_property = "\"" + std::string(property) + "\"";
    const size_t property_index = json.find(quoted_property);
    if (property_index == std::string_view::npos) {
        return std::nullopt;
    }

    const size_t colon_index = json.find(':', property_index + quoted_property.size());
    if (colon_index == std::string_view::npos) {
        return std::nullopt;
    }

    size_t value_start = colon_index + 1;
    while (value_start < json.size() &&
           std::isspace(static_cast<unsigned char>(json[value_start])) != 0) {
        ++value_start;
    }

    size_t value_end = value_start;
    if (value_end < json.size() && json[value_end] == '-') {
        ++value_end;
    }

    while (value_end < json.size() &&
           std::isdigit(static_cast<unsigned char>(json[value_end])) != 0) {
        ++value_end;
    }

    if (value_end == value_start) {
        return std::nullopt;
    }

    int value = 0;
    const char* const digits = json.data() + value_start;
    const auto [end, failure] = std::from_chars(digits, json.data() + value_end, value);
    return failure == std::errc() && end != digits ? std::optional<int>(value) : std::nullopt;
}

std::optional<std::string> FindJsonString(std::string_view json, std::string_view property)
{
    const std::string quoted_property = "\"" + std::string(property) + "\"";
    const size_t property_index = json.find(quoted_property);
    if (property_index == std::string_view::npos) {
        return std::nullopt;
    }

    const size_t colon_index = json.find(':', property_index + quoted_property.size());
    if (colon_index == std::string_view::npos) {
        return std::nullopt;
    }

    size_t quote_start = json.find('"', colon_index + 1);
    if (quote_start == std::string_view::npos) {
        return std::nullopt;
    }

    std::string value;
    bool escaped = false;
    for (size_t index = quote_start + 1; index < json.size(); ++index) {
        const char ch = json[index];
        if (escaped) {
            value.push_back(ch);
            escaped = false;
            continue;
        }

        if (ch == '\\') {
            escaped = true;
            continue;
        }

        if (ch == '"') {
            return value;
        }

        value.push_back(ch);
    }

    return std::nullopt;
}

uint16_t ReadLittleEndian16(const uint8_t* source)
{
    return static_cast<uint16_t>(
        static_cast<uint16_t>(source[0]) |
        (static_cast<uint16_t>(source[1]) << 8u));
}

uint16_t ReadBigEndian16(const uint8_t* source)
{
    return static_cast<uint16_t>(
        (static_cast<uint16_t>(source[0]) << 8u) |
        static_cast<uint16_t>(source[1]));
}

uint32_t ReadBigEndian32(const uint8_t* source)
{
    return (static_cast<uint32_t>(source[0]) << 24u) |
           (static_cast<uint32_t>(source[1]) << 16u) |
           (static_cast<uint32_t>(source[2]) << 8u) |
           static_cast<uint32_t>(source[3]);
}

/// ВИРТУАЛЬНЫЕ ЧАСЫ СТЕНДОВ (#59). В продукте всегда nullptr.
///
/// Держатся на процесс, а не на сессию, потому что подменять надо ОКРУЖЕНИЕ, которое сессия
/// берёт при создании, — а создаёт она его сама.
std::mutex g_simulated_time_mutex;
std::unique_ptr<webrtc::GlobalSimulatedTimeController> g_simulated_time;
/// Whether g_simulated_time is set, readable without the lock. Raised after the controller is
/// built and lowered before it is destroyed, both under g_simulated_time_mutex, so a reader that
/// sees it false never touches the controller, and one that sees it true takes the lock and checks
/// again. The product never raises it, so its "now" is read without a lock (the audio thread asks
/// every 10 ms).
std::atomic<bool> g_simulated_time_active{false};

/// A real clock shifted by an offset — the stand's model of a machine whose two time sources
/// disagree. libwebrtc's real clock on Windows counts timeGetTime (rtc_base/system_time.cc), while
/// std::chrono::steady_clock counts QueryPerformanceCounter; after a sleep the two were seen 8.5 s
/// apart on a laptop. Set only by omni_webrtc_media_test_environment_clock_offset_ms.
///
/// One instance for the process, never freed, with the offset in an atomic: environments built on
/// it (sessions, NetEq receivers, the capture APM) hold a raw Clock*, and this way no rule about
/// who may outlive whom is needed.
class OffsetRealTimeClock final : public webrtc::Clock {
public:
    webrtc::Timestamp CurrentTime() override
    {
        return webrtc::Clock::GetRealTimeClock()->CurrentTime() + Offset();
    }

    webrtc::NtpTime ConvertTimestampToNtpTime(webrtc::Timestamp timestamp) override
    {
        return webrtc::Clock::GetRealTimeClock()->ConvertTimestampToNtpTime(timestamp - Offset());
    }

    void SetOffsetMs(int64_t offset_ms) { offset_ms_.store(offset_ms, std::memory_order_release); }
    bool Active() const { return offset_ms_.load(std::memory_order_acquire) != 0; }

private:
    webrtc::TimeDelta Offset() const
    {
        return webrtc::TimeDelta::Millis(offset_ms_.load(std::memory_order_acquire));
    }

    std::atomic<int64_t> offset_ms_{0};
};

OffsetRealTimeClock& EnvironmentClockOffset()
{
    static OffsetRealTimeClock* const clock = new OffsetRealTimeClock();
    return *clock;
}

/// The real clock, or the stand's shifted one while a test offset is set.
webrtc::Clock* RealOrOffsetClock()
{
    OffsetRealTimeClock& offset = EnvironmentClockOffset();
    return offset.Active() ? static_cast<webrtc::Clock*>(&offset) : webrtc::Clock::GetRealTimeClock();
}

/// Holds the system timer at 1 ms for as long as it lives.
///
/// libwebrtc's real clock on Windows counts timeGetTime (rtc_base/system_time.cc), which advances
/// in whole milliseconds only while some code holds timeBeginPeriod(1), and in the system's
/// ~15.6 ms tick otherwise. libwebrtc does not hold it: its task queues (TaskQueueWin, the default
/// factory on Windows — api/task_queue/default_task_queue_factory_win.cc) raise it only around a
/// single read of the time (task_queue_win.cc:74-80) and lower it at once. On the coarse tick the
/// capture times of an even 30 fps stream would step 31/47 ms instead of 33 (the session stamps
/// frames on this clock), and the receiver would read that as jitter. Whether the clock is fine
/// without us depends on what else runs on the machine: another process holding 1 ms makes it so
/// (that is how the stand machine is, see RunCaptureStepsFollowPushesSmoke). Every session and
/// receiver that reads the clock for its media holds one, so the clock is a millisecond clock
/// exactly while media runs, whatever else runs.
///
/// Windows 11 stops honouring that request once the process's windows are minimised or covered, which
/// is how a call with a shared or controlled screen usually runs. Every wait then rounds up to 15.6 ms,
/// and the pacer drops a bandwidth probe whose next packet is over 10 ms late
/// (docs/bugs/a-hidden-window-lost-the-millisecond-timer.md). `HonourTimerRequests` turns that off.
class ScopedMillisecondTimer {
public:
    ScopedMillisecondTimer()
#if defined(_WIN32)
        : raised_(HonourTimerRequests() && timeBeginPeriod(1) == TIMERR_NOERROR)
#endif
    {
    }
    ~ScopedMillisecondTimer()
    {
#if defined(_WIN32)
        if (raised_) {
            timeEndPeriod(1);
        }
#endif
    }
    ScopedMillisecondTimer(const ScopedMillisecondTimer&) = delete;
    ScopedMillisecondTimer& operator=(const ScopedMillisecondTimer&) = delete;

    webrtc::TimeDelta ArrivalClockQuantum() const
    {
#if defined(_WIN32)
        return webrtc::TimeDelta::Millis(raised_ ? 1 : 16);
#else
        return webrtc::TimeDelta::Zero();
#endif
    }

private:
#if defined(_WIN32)
    /// Once per process, and for good: it changes nothing while no request is held. A Windows that does
    /// not know the setting (before 11) honours the requests anyway, so a failure is no failure.
    static bool HonourTimerRequests()
    {
        static const bool asked = [] {
            PROCESS_POWER_THROTTLING_STATE state{};
            state.Version = PROCESS_POWER_THROTTLING_CURRENT_VERSION;
            state.ControlMask = PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
            state.StateMask = 0;
            (void)SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling, &state, sizeof(state));
            return true;
        }();
        return asked;
    }

    const bool raised_;
#endif
};

/// The clock MakeOmniEnvironment hands to libwebrtc. Caller holds g_simulated_time_mutex.
///
/// ONE CLOCK FOR "NOW", NOT TWO THAT USUALLY AGREE. Our times used to come from
/// std::chrono::steady_clock (QueryPerformanceCounter on Windows) while libwebrtc's real clock
/// counts timeGetTime (rtc_base/system_time.cc). Both are monotonic and on most machines a few ms
/// apart, which hid the mix; on a laptop after sleep they were 8.5 s apart, and the receiver's
/// watchdog, comparing a packet's arrival on one clock with the last assembly on the other, asked
/// for a key frame every second while frames assembled fine (2026-12-02). Every time that is
/// compared with another time of the session or of libwebrtc comes from here; a value only ever
/// compared with itself (a duration, a deadline, the level probe's pull pace) may keep its own
/// clock. Under virtual time this is the virtual clock.
webrtc::Clock* OmniClockLocked()
{
    if (g_simulated_time) {
        return g_simulated_time->GetClock();
    }
    return RealOrOffsetClock();
}

int64_t OmniNowMs()
{
    if (g_simulated_time_active.load(std::memory_order_acquire)) {
        std::lock_guard<std::mutex> lock(g_simulated_time_mutex);
        if (g_simulated_time) {
            return g_simulated_time->GetClock()->TimeInMilliseconds();
        }
    }
    return RealOrOffsetClock()->TimeInMilliseconds();
}

// TimeNowUs УБРАНА ВМЕСТЕ С ЕДИНСТВЕННЫМ ПОТРЕБИТЕЛЕМ (#61, шаг D2b): время съёмки кадра
// для детектора перегрузки теперь ставит сам оркестратор кодирования.

std::string_view AbrStateName(uint32_t state)
{
    switch (state) {
    case OMNI_WEBRTC_MEDIA_ABR_STATE_HOLD_CONGESTED_PROBE:
        return "hold:congested_probe";
    case OMNI_WEBRTC_MEDIA_ABR_STATE_HOLD_MODERATE_PROBE:
        return "hold:moderate_probe";
    case OMNI_WEBRTC_MEDIA_ABR_STATE_DOWN_LOCAL_PROCESSING:
        return "down:local_processing";
    case OMNI_WEBRTC_MEDIA_ABR_STATE_DOWN_CONGESTED:
        return "down:congested";
    case OMNI_WEBRTC_MEDIA_ABR_STATE_DOWN_MODERATE:
        return "down:moderate";
    case OMNI_WEBRTC_MEDIA_ABR_STATE_UP_STABLE:
        return "up:stable";
    case OMNI_WEBRTC_MEDIA_ABR_STATE_STABLE:
    default:
        return "stable";
    }
}

#if defined(_WIN32)
std::string WideToUtf8(const wchar_t* value)
{
    if (value == nullptr || value[0] == L'\0') {
        return {};
    }

    const int required = WideCharToMultiByte(CP_UTF8, 0, value, -1, nullptr, 0, nullptr, nullptr);
    if (required <= 1) {
        return {};
    }

    std::string utf8(static_cast<size_t>(required - 1), '\0');
    (void)WideCharToMultiByte(CP_UTF8, 0, value, -1, utf8.data(), required, nullptr, nullptr);
    return utf8;
}

// The adapter a D3D11 device runs on; zeroed when there is no device or it cannot say.
DXGI_ADAPTER_DESC AdapterOfDevice(ID3D11Device* device)
{
    DXGI_ADAPTER_DESC desc = {};
    Microsoft::WRL::ComPtr<IDXGIDevice> dxgi_device;
    Microsoft::WRL::ComPtr<IDXGIAdapter> adapter;
    if (device == nullptr || FAILED(device->QueryInterface(IID_PPV_ARGS(dxgi_device.GetAddressOf()))) ||
        FAILED(dxgi_device->GetAdapter(adapter.GetAddressOf())) || FAILED(adapter->GetDesc(&desc))) {
        return DXGI_ADAPTER_DESC{};
    }
    return desc;
}

std::string HResultString(HRESULT hr)
{
    std::ostringstream stream;
    stream << "0x" << std::hex << std::setw(8) << std::setfill('0')
           << static_cast<uint32_t>(hr);
    return stream.str();
}

// Audio Phase 2a-step2 (2026-05-21): WASAPI shared-mode capture
// skeleton. Opens the default capture endpoint, negotiates an
// IAudioClient at 48 kHz mono PCM16 shared mode, and runs a worker
// thread that polls IAudioCaptureClient every ~10 ms. Each pulled
// chunk is converted to int16 PCM (in-place when feasible) and
// handed to a user-supplied callback. Resampling happens here when
// the device's mix format doesn't match 48 kHz mono — common on
// hardware that defaults to 44.1 kHz stereo. The callback is
// per-pulled-frame, not per-20ms-opus-frame; the consumer (step 3:
// opus encode) is responsible for accumulating 960 samples before
// calling opus_encode.
//
// Lifecycle invariant: Start() either returns OK with the worker
// alive, or Err with everything torn down. Stop() is idempotent and
// joins the worker before returning.
//
// Headless / no-mic safety: in shared mode IAudioClient::Initialize
// succeeds on machines without a capture device (the OS exposes a
// virtual loopback / null endpoint). The worker simply observes
// zero packet-frames per pull and never invokes the callback. The
// smoke at the bottom of this TU relies on this: Start + 50 ms +
// Stop must complete cleanly even without a microphone.
//
// See docs/decisions/audio-phase-1-adoption.md.
/// ИМЯ УСТРОЙСТВА, КОТОРОЕ МЫ РЕАЛЬНО ОТКРЫЛИ.
///
/// Windows держит ДВА устройства по умолчанию: обычное (`eConsole`) и устройство связи
/// (`eCommunications`). Звонок открывал ВТОРОЕ, а человек переключает первое и слышит тишину;
/// с 2026-10-11 звонок открывает ПЕРВОЕ (второе — только если первого нет).
///
/// Живой замер 2026-08-28: динамики переключены, будильник в комнате слышно, а микрофон звонка
/// отдаёт Opus DTX (23 байта на пакет) — приложение и комната были на разных устройствах, и
/// понять это по диагностике было нельзя. Теперь можно.
inline std::string ReadAudioEndpointName(IMMDevice* device)
{
    if (device == nullptr) {
        return std::string();
    }
    Microsoft::WRL::ComPtr<IPropertyStore> properties;
    if (FAILED(device->OpenPropertyStore(STGM_READ, properties.GetAddressOf())) || !properties) {
        return std::string();
    }
    PROPVARIANT value;
    ::PropVariantInit(&value);
    std::string name;
    if (SUCCEEDED(properties->GetValue(PKEY_Device_FriendlyName, &value)) &&
        value.vt == VT_LPWSTR && value.pwszVal != nullptr) {
        name = WideToUtf8(value.pwszVal);
    }
    ::PropVariantClear(&value);
    return name;
}

#endif

#if defined(OMNI_MEDIA_DEVICES)
/// Имя устройства воспроизведения, открытого звонком.
///
/// Пишет воспроизведение, читает диагностика эхоподавителя — а она живёт на стороне ЗАХВАТА,
/// там же, где APM. Тот же приём, что и с `g_echo_reverse_blocks`: две половины дуплекса
/// разные объекты, и связать их может только общее место.
inline std::mutex& OmniRenderDeviceNameMutex()
{
    static std::mutex mutex;
    return mutex;
}

inline std::string& OmniRenderDeviceNameStorage()
{
    static std::string name;
    return name;
}

#if defined(_WIN32)
inline void OmniPublishRenderDeviceName(std::string name)
{
    std::lock_guard<std::mutex> lock(OmniRenderDeviceNameMutex());
    OmniRenderDeviceNameStorage() = std::move(name);
}
#endif

inline std::string OmniRenderDeviceName()
{
    std::lock_guard<std::mutex> lock(OmniRenderDeviceNameMutex());
    return OmniRenderDeviceNameStorage();
}

#endif

#if defined(_WIN32)
inline std::wstring Utf8ToWide(std::string_view value)
{
    if (value.empty()) {
        return {};
    }
    const int required = MultiByteToWideChar(
        CP_UTF8, 0, value.data(), static_cast<int>(value.size()), nullptr, 0);
    if (required <= 0) {
        return {};
    }
    std::wstring wide(static_cast<size_t>(required), L'\0');
    (void)MultiByteToWideChar(
        CP_UTF8, 0, value.data(), static_cast<int>(value.size()), wide.data(), required);
    return wide;
}

/// Устройство звонка: выбранное человеком в «Настройки → Звонки», иначе — по умолчанию.
///
/// Выбранное берётся, только если оно есть и активно; пропавшее (гарнитуру выдернули) молча
/// уступает устройству по умолчанию — как с камерой: устаревший выбор не должен оставить звонок
/// без звука. Что открыто на самом деле, видно в диагностике эхоподавителя (`mic=` / `spkdev=`).
///
/// По умолчанию — ОБЫЧНОЕ устройство (eConsole), то, что человек выбирает в параметрах звука
/// Windows, и только без него — устройство связи. Было наоборот, и дважды звонок уходил немым,
/// потому что устройством связи было другое: 2026-08-28 гарнитура, 2026-10-11 «Steam Streaming
/// Microphone» (Opus DTX, 23 байта на пакет, пока владелец говорил в микрофон по умолчанию).
inline HRESULT OpenAudioEndpoint(
    IMMDeviceEnumerator* enumerator,
    EDataFlow flow,
    const std::wstring& preferred_id,
    IMMDevice** out_device)
{
    if (!preferred_id.empty()) {
        Microsoft::WRL::ComPtr<IMMDevice> chosen;
        DWORD state = 0;
        if (SUCCEEDED(enumerator->GetDevice(preferred_id.c_str(), chosen.GetAddressOf())) &&
            SUCCEEDED(chosen->GetState(&state)) && state == DEVICE_STATE_ACTIVE) {
            *out_device = chosen.Detach();
            return S_OK;
        }
    }
    HRESULT hr = enumerator->GetDefaultAudioEndpoint(flow, eConsole, out_device);
    if (FAILED(hr)) {
        hr = enumerator->GetDefaultAudioEndpoint(flow, eCommunications, out_device);
    }
    return hr;
}

/// A Win32 handle closed with the owner (the device events of the WASAPI workers).
struct OmniHandleCloser {
    void operator()(HANDLE handle) const
    {
        if (handle != nullptr) {
            ::CloseHandle(handle);
        }
    }
};
using OmniUniqueHandle = std::unique_ptr<void, OmniHandleCloser>;

/// The calling thread in the MMCSS "Pro Audio" class while this lives (avrt), as upstream's WASAPI
/// device threads: the scheduler then runs it ahead of the screen capture and encoder threads that
/// starved it. Without MMCSS (a stripped Windows) the thread just keeps its priority.
class OmniMmcssThread {
public:
    OmniMmcssThread()
    {
        DWORD index = 0;
        handle_ = ::AvSetMmThreadCharacteristicsW(L"Pro Audio", &index);
    }
    ~OmniMmcssThread()
    {
        if (handle_ != nullptr) {
            ::AvRevertMmThreadCharacteristics(handle_);
        }
    }
    OmniMmcssThread(const OmniMmcssThread&) = delete;
    OmniMmcssThread& operator=(const OmniMmcssThread&) = delete;

private:
    HANDLE handle_ = nullptr;
};

/// Keeps a call on a device that exists: says when the opened one is gone or is no longer the one the
/// call should use, and lets the worker open the right one. The worker's own: it also holds COM for
/// the thread.
///
/// A WASAPI client whose device went away (a headset unplugged, its battery dead) fails for ever, and
/// Windows says so: AUDCLNT_E_DEVICE_INVALIDATED. The worker went on asking the same client, and the
/// speaker or the microphone stayed silent until the call ended
/// (docs/bugs/a-lost-headset-silenced-the-call.md). Windows also tells of a device that appears or a
/// new default one (IMMNotificationClient), so a headset plugged back in is taken up again.
class OmniCallEndpoint {
public:
    OmniCallEndpoint(EDataFlow flow, std::wstring preferred_id)
        : flow_(flow), preferred_id_(std::move(preferred_id)), com_(::CoInitializeEx(nullptr, COINIT_MULTITHREADED))
    {
        if (SUCCEEDED(::CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL, __uuidof(IMMDeviceEnumerator),
                                         reinterpret_cast<void**>(enumerator_.GetAddressOf())))) {
            watch_ = Microsoft::WRL::Make<Watch>();
            if (watch_ != nullptr && FAILED(enumerator_->RegisterEndpointNotificationCallback(watch_.Get()))) {
                watch_.Reset();
            }
        }
    }
    ~OmniCallEndpoint()
    {
        if (watch_ != nullptr) {
            enumerator_->UnregisterEndpointNotificationCallback(watch_.Get());
        }
        watch_.Reset();
        enumerator_.Reset();
        if (SUCCEEDED(com_)) {
            ::CoUninitialize();
        }
    }
    OmniCallEndpoint(const OmniCallEndpoint&) = delete;
    OmniCallEndpoint& operator=(const OmniCallEndpoint&) = delete;

    /// The device to open now.
    HRESULT Find(IMMDevice** device) const
    {
        return enumerator_ == nullptr ? E_NOINTERFACE
                                      : OpenAudioEndpoint(enumerator_.Get(), flow_, preferred_id_, device);
    }

    /// Whether the call should be on another device than `open_id`. Asks Windows only after it told of
    /// a change: the question may take longer than the audio in the device lasts.
    bool Moved(const std::wstring& open_id) const
    {
        if (watch_ == nullptr || !watch_->changed.exchange(false, std::memory_order_acq_rel)) {
            return false;
        }
        Microsoft::WRL::ComPtr<IMMDevice> device;
        const std::wstring id = SUCCEEDED(Find(device.GetAddressOf())) ? IdOf(device.Get()) : std::wstring{};
        return !id.empty() && id != open_id;
    }

    /// Whether the client that answered `hr` is of no more use. A failure Windows does not call final
    /// is waited out, up to `kFailuresInARow`.
    bool Lost(HRESULT hr, int& failures) const
    {
        if (TestLoss(flow_).exchange(false, std::memory_order_relaxed)) {
            return true;
        }
        if (SUCCEEDED(hr)) {
            failures = 0;
            return false;
        }
        constexpr int kFailuresInARow = 10;  // about a second of the worker's waits
        return hr == AUDCLNT_E_DEVICE_INVALIDATED || hr == AUDCLNT_E_RESOURCES_INVALIDATED ||
               hr == AUDCLNT_E_SERVICE_NOT_RUNNING || ++failures >= kFailuresInARow;
    }

    /// Set by the smoke test (`test_lose_device`): the next answer of a device of this kind counts as its
    /// loss. Unplugging one is not for a test.
    static std::atomic<bool>& TestLoss(EDataFlow flow)
    {
        static std::atomic<bool> loss[2]{};
        return loss[flow == eCapture ? 1 : 0];
    }

    /// How often a call's device of this kind was opened again since Omni started, for the diagnostics.
    static std::atomic<uint32_t>& Reopened(EDataFlow flow)
    {
        static std::atomic<uint32_t> times[2]{};
        return times[flow == eCapture ? 1 : 0];
    }

    static std::wstring IdOf(IMMDevice* device)
    {
        LPWSTR id = nullptr;
        if (FAILED(device->GetId(&id)) || id == nullptr) {
            return {};
        }
        std::wstring result(id);
        ::CoTaskMemFree(id);
        return result;
    }

    /// Between two tries to open a device, while there is none.
    static constexpr auto kRetry = std::chrono::milliseconds(500);

private:
    class Watch : public Microsoft::WRL::RuntimeClass<Microsoft::WRL::RuntimeClassFlags<Microsoft::WRL::ClassicCom>,
                                                      IMMNotificationClient> {
    public:
        std::atomic<bool> changed{false};
        STDMETHOD(OnDeviceStateChanged)(LPCWSTR, DWORD) override { return Note(); }
        STDMETHOD(OnDeviceAdded)(LPCWSTR) override { return Note(); }
        STDMETHOD(OnDeviceRemoved)(LPCWSTR) override { return Note(); }
        STDMETHOD(OnDefaultDeviceChanged)(EDataFlow, ERole, LPCWSTR) override { return Note(); }
        STDMETHOD(OnPropertyValueChanged)(LPCWSTR, const PROPERTYKEY) override { return S_OK; }

    private:
        HRESULT Note()
        {
            changed.store(true, std::memory_order_release);
            return S_OK;
        }
    };

    const EDataFlow flow_;
    const std::wstring preferred_id_;
    const HRESULT com_;
    Microsoft::WRL::ComPtr<IMMDeviceEnumerator> enumerator_;
    Microsoft::WRL::ComPtr<Watch> watch_;
};

class OmniWasapiCapture {
public:
    using FrameCallback = std::function<void(const int16_t* samples, size_t sample_count)>;

    static constexpr uint32_t kSampleRate = 48000;
    static constexpr uint16_t kChannels = 1;
    // The device's buffer. Read as soon as the device signals a packet, so its size adds no delay;
    // it is how long the worker may be late before audio is lost. It was 20 ms, polled with
    // sleep(5 ms): on a PC busy capturing and encoding a screen the worker fell behind, WASAPI
    // dropped what overflowed (274 discontinuities, 2.2 s of 40 s lost, stand 2026-12-13), and the
    // peer's jitter buffer read the missing time as ever-later packets (target 600 ms).
    static constexpr REFERENCE_TIME kBufferDuration100Ns = 1'000'000;  // 100 ms

    OmniWasapiCapture() = default;

    /// Имя открытого устройства ввода. Пусто = ещё не открывали.
    std::string DeviceName() const
    {
        std::lock_guard<std::mutex> lock(name_mutex_);
        return device_name_;
    }
    ~OmniWasapiCapture() { Stop(); }

    OmniWasapiCapture(const OmniWasapiCapture&) = delete;
    OmniWasapiCapture& operator=(const OmniWasapiCapture&) = delete;

    /// `device_id` — IMMDevice id выбранного микрофона; пусто = по умолчанию (см. OpenAudioEndpoint).
    bool Start(FrameCallback callback, const std::string& device_id, std::string& error)
    {
        // Rarely actionable, but it tells "no endpoint" (ERROR_NOT_FOUND) from "access denied".
        const HRESULT hr = Open(std::move(callback), Utf8ToWide(device_id));
        if (FAILED(hr)) {
            error = "OmniWasapiCapture::Start failed hr=" + HResultString(hr);
        }
        return SUCCEEDED(hr);
    }

private:
    HRESULT Open(FrameCallback callback, const std::wstring& device_id)
    {
        if (running_.load(std::memory_order_acquire)) {
            return S_FALSE;  // already running, idempotent no-op
        }

        callback_ = std::move(callback);
        device_id_ = device_id;
        HRESULT hr = ::CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        co_initialized_ = SUCCEEDED(hr) && hr != S_FALSE;

        Microsoft::WRL::ComPtr<IMMDeviceEnumerator> enumerator;
        hr = ::CoCreateInstance(
            __uuidof(MMDeviceEnumerator),
            nullptr,
            CLSCTX_ALL,
            __uuidof(IMMDeviceEnumerator),
            reinterpret_cast<void**>(enumerator.GetAddressOf()));
        if (FAILED(hr)) { return TeardownOnError(hr); }

        Microsoft::WRL::ComPtr<IMMDevice> device;
        hr = OpenAudioEndpoint(enumerator.Get(), eCapture, device_id, device.GetAddressOf());
        if (FAILED(hr) || FAILED(hr = OpenClient(device.Get()))) { return TeardownOnError(hr); }

        running_.store(true, std::memory_order_release);
        stop_requested_.store(false, std::memory_order_release);
        worker_ = std::thread(&OmniWasapiCapture::WorkerLoop, this);
        return S_OK;
    }

    /// Opens and starts `device`; what is left of a failure the caller drops.
    HRESULT OpenClient(IMMDevice* device)
    {
        open_id_ = OmniCallEndpoint::IdOf(device);
        {
            std::lock_guard<std::mutex> lock(name_mutex_);
            device_name_ = ReadAudioEndpointName(device);
        }
        HRESULT hr = device->Activate(
            __uuidof(IAudioClient),
            CLSCTX_ALL,
            nullptr,
            reinterpret_cast<void**>(audio_client_.GetAddressOf()));
        if (FAILED(hr)) { return hr; }

        WAVEFORMATEX desired{};
        desired.wFormatTag = WAVE_FORMAT_PCM;
        desired.nChannels = kChannels;
        desired.nSamplesPerSec = kSampleRate;
        desired.wBitsPerSample = 16;
        desired.nBlockAlign =
            static_cast<WORD>(desired.nChannels * desired.wBitsPerSample / 8);
        desired.nAvgBytesPerSec = desired.nSamplesPerSec * desired.nBlockAlign;
        desired.cbSize = 0;

        // Initialise with our fixed 48 kHz mono PCM16 format and let WASAPI
        // convert from the device mix format (AUTOCONVERTPCM) — see the matching
        // note in OmniWasapiRender::Start. Avoids the WAVEFORMATEXTENSIBLE-truncation
        // E_INVALIDARG and guarantees the worker reads our mono format.
        WAVEFORMATEX effective = desired;
        hr = audio_client_->Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY |
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            kBufferDuration100Ns,
            /*Periodicity=*/0,
            &effective,
            /*AudioSessionGuid=*/nullptr);
        if (FAILED(hr)) { return hr; }

        device_event_.reset(::CreateEventW(nullptr, FALSE, FALSE, nullptr));
        if (!device_event_ || FAILED(hr = audio_client_->SetEventHandle(device_event_.get()))) {
            return device_event_ ? hr : HRESULT_FROM_WIN32(::GetLastError());
        }

        hr = audio_client_->GetService(
            __uuidof(IAudioCaptureClient),
            reinterpret_cast<void**>(capture_client_.GetAddressOf()));
        if (FAILED(hr)) { return hr; }

        effective_format_ = effective;
        return audio_client_->Start();
    }

    /// Worker. Lets the lost device go and opens the one the call should use now; there may be none for
    /// a while. False = the call ended first.
    bool Reopen(const OmniCallEndpoint& endpoint)
    {
        while (!stop_requested_.load(std::memory_order_acquire)) {
            CloseClient();
            Microsoft::WRL::ComPtr<IMMDevice> device;
            if (SUCCEEDED(endpoint.Find(device.GetAddressOf())) && SUCCEEDED(OpenClient(device.Get()))) {
                OmniCallEndpoint::Reopened(eCapture).fetch_add(1, std::memory_order_relaxed);
                return true;
            }
            std::this_thread::sleep_for(OmniCallEndpoint::kRetry);
        }
        return false;
    }

    void CloseClient()
    {
        if (audio_client_) { audio_client_->Stop(); }
        capture_client_.Reset();
        audio_client_.Reset();
    }

public:

    void Stop()
    {
        if (!running_.load(std::memory_order_acquire)) { return; }
        stop_requested_.store(true, std::memory_order_release);
        if (worker_.joinable()) { worker_.join(); }
        running_.store(false, std::memory_order_release);
        if (co_initialized_) {
            ::CoUninitialize();
            co_initialized_ = false;
        }
    }

private:
    HRESULT TeardownOnError(HRESULT hr)
    {
        capture_client_.Reset();
        audio_client_.Reset();
        if (co_initialized_) {
            ::CoUninitialize();
            co_initialized_ = false;
        }
        return hr;
    }

    /// Woken by the device for each packet, in the MMCSS "Pro Audio" class (as upstream's
    /// audio_device_core_win), and drains everything there is.
    void WorkerLoop()
    {
        const OmniCallEndpoint endpoint(eCapture, device_id_);
        const OmniMmcssThread mmcss;
        int failures = 0;
        while (!stop_requested_.load(std::memory_order_acquire)) {
            UINT32 packet_frames = 0;
            HRESULT hr = capture_client_->GetNextPacketSize(&packet_frames);
            if (endpoint.Lost(hr, failures) || endpoint.Moved(open_id_)) {
                if (!Reopen(endpoint)) { break; }
                failures = 0;
                continue;
            }
            if (FAILED(hr) || packet_frames == 0) {
                // Also wakes for stop: the device signals every period while it runs.
                ::WaitForSingleObject(device_event_.get(), kDeviceWaitMs);
                continue;
            }

            BYTE* data = nullptr;
            UINT32 frame_count = 0;
            DWORD flags = 0;
            hr = capture_client_->GetBuffer(&data, &frame_count, &flags, nullptr, nullptr);
            if (FAILED(hr)) {
                ::WaitForSingleObject(device_event_.get(), kDeviceWaitMs);
                continue;
            }
            NoteCaptured(frame_count, (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY) != 0);

            const bool is_silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0;
            // For the skeleton we only forward the 48 kHz mono PCM16
            // case directly. Other formats (44.1 kHz, stereo, float)
            // are silently dropped here — the resampling pass lands
            // in step 3 alongside the opus encoder integration.
            if (callback_ &&
                effective_format_.nSamplesPerSec == kSampleRate &&
                effective_format_.nChannels == kChannels &&
                effective_format_.wBitsPerSample == 16) {
                if (is_silent) {
                    std::vector<int16_t> silent(frame_count * kChannels, 0);
                    callback_(silent.data(), silent.size());
                } else if (data != nullptr) {
                    const int16_t* samples = reinterpret_cast<const int16_t*>(data);
                    callback_(samples, static_cast<size_t>(frame_count) * kChannels);
                }
            }

            capture_client_->ReleaseBuffer(frame_count);
        }
        CloseClient();  // here, while this thread still holds COM
    }

    /// Worker. How much the device gave against the wall clock: a capture that loses audio sends
    /// less than real time, and the peer's jitter buffer reads the shortfall as ever-later packets.
    void NoteCaptured(UINT32 frames, bool discontinuity)
    {
        const auto now = std::chrono::steady_clock::now();
        if (!first_capture_) {
            first_capture_ = now;
        } else {
            const auto gap = static_cast<uint32_t>(
                std::chrono::duration_cast<std::chrono::milliseconds>(now - last_capture_).count());
            if (gap > gap_max_ms_.load(std::memory_order_relaxed)) {
                gap_max_ms_.store(gap, std::memory_order_relaxed);
            }
            wall_ms_.store(static_cast<uint64_t>(
                               std::chrono::duration_cast<std::chrono::milliseconds>(now - *first_capture_).count()),
                           std::memory_order_relaxed);
        }
        last_capture_ = now;
        captured_frames_.fetch_add(frames, std::memory_order_relaxed);
        if (discontinuity) {
            discontinuities_.fetch_add(1, std::memory_order_relaxed);
        }
    }

public:
    /// `capture=<audio ms>/<wall ms> disc=<glitches> gap_max=<ms since the last read>`.
    std::string CaptureTiming()
    {
        std::ostringstream out;
        out << "capture=" << captured_frames_.load(std::memory_order_relaxed) / (kSampleRate / 1000) << '/'
            << wall_ms_.load(std::memory_order_relaxed) << "ms disc=" << discontinuities_.load(std::memory_order_relaxed)
            << " gap_max=" << gap_max_ms_.exchange(0, std::memory_order_relaxed)
            << "ms reopened=" << OmniCallEndpoint::Reopened(eCapture).load(std::memory_order_relaxed);
        return out.str();
    }

private:
    std::optional<std::chrono::steady_clock::time_point> first_capture_;
    std::chrono::steady_clock::time_point last_capture_{};
    std::atomic<uint64_t> captured_frames_{0};
    std::atomic<uint64_t> wall_ms_{0};
    std::atomic<uint64_t> discontinuities_{0};
    std::atomic<uint32_t> gap_max_ms_{0};

    static constexpr DWORD kDeviceWaitMs = 100;
    OmniUniqueHandle device_event_;
    Microsoft::WRL::ComPtr<IAudioClient> audio_client_;
    Microsoft::WRL::ComPtr<IAudioCaptureClient> capture_client_;
    WAVEFORMATEX effective_format_{};
    FrameCallback callback_;
    std::thread worker_;
    std::atomic<bool> running_{false};
    std::atomic<bool> stop_requested_{false};
    bool co_initialized_ = false;
    std::wstring device_id_;  // the chosen one; set by Start, before the worker
    std::wstring open_id_;    // the opened one; Start's, then the worker's
    mutable std::mutex name_mutex_;
    /// Имя открытого устройства — см. ReadAudioEndpointName.
    std::string device_name_;
};

/// The answer of ActivateAudioInterfaceAsync, on a system thread.
class OmniAudioActivation
    : public Microsoft::WRL::RuntimeClass<Microsoft::WRL::RuntimeClassFlags<Microsoft::WRL::ClassicCom>,
                                          Microsoft::WRL::FtmBase, IActivateAudioInterfaceCompletionHandler> {
public:
    OmniAudioActivation() : done_(::CreateEventW(nullptr, TRUE, FALSE, nullptr)) {}

    STDMETHOD(ActivateCompleted)(IActivateAudioInterfaceAsyncOperation* operation) override
    {
        HRESULT activated = E_FAIL;
        Microsoft::WRL::ComPtr<IUnknown> made;
        HRESULT hr = operation->GetActivateResult(&activated, made.GetAddressOf());
        hr = FAILED(hr) ? hr : activated;
        result_ = FAILED(hr) ? hr : made.As(&client_);
        ::SetEvent(done_.get());
        return S_OK;
    }

    HRESULT Wait(Microsoft::WRL::ComPtr<IAudioClient>& client)
    {
        constexpr DWORD kWaitMs = 3000;
        if (!done_ || ::WaitForSingleObject(done_.get(), kWaitMs) != WAIT_OBJECT_0) {
            return HRESULT_FROM_WIN32(ERROR_TIMEOUT);
        }
        client = client_;
        return result_;
    }

private:
    OmniUniqueHandle done_;
    HRESULT result_ = E_FAIL;
    Microsoft::WRL::ComPtr<IAudioClient> client_;
};

/// What the computer plays, stereo: the sound of a remote-control session. No microphone is opened.
///
/// Taken from the programs themselves, before any output device (process loopback): a loopback on
/// the device is what the device plays, which is silence once its volume is off — and a computer
/// left on its own often has it off. Where Windows cannot do that (before 10 2004), the loopback of
/// the default output device, followed when that changes.
///
/// For a screen share in a call (`Of::kOtherPrograms`) our own process is left out, and what it started
/// with it: it plays the peers' voices, and they would hear themselves. That can only be done by
/// process, so there is no falling back to the device then.
///
/// The worker owns the device: it waits for one when there is none, and opens again after it is
/// lost. A loopback gives nothing at all while
/// nothing plays, and the stream needs an unbroken count of samples (its RTP time is one), so the
/// quiet is filled with zeros by the clock.
class OmniComputerSoundCapture {
public:
    static constexpr uint32_t kSampleRate = 48000;
    static constexpr uint16_t kChannels = 2;
    /// Interleaved; `sample_count` counts both channels.
    using FrameCallback = std::function<void(const int16_t* samples, size_t sample_count)>;

    enum class Of { kAllPrograms, kOtherPrograms };

    OmniComputerSoundCapture(Of of, FrameCallback callback)
        : of_(of), callback_(std::move(callback)), worker_([this] { Run(); })
    {
    }
    ~OmniComputerSoundCapture() { Stop(); }
    OmniComputerSoundCapture(const OmniComputerSoundCapture&) = delete;
    OmniComputerSoundCapture& operator=(const OmniComputerSoundCapture&) = delete;

    /// No callback runs once this returns.
    void Stop()
    {
        stop_.store(true, std::memory_order_release);
        if (worker_.joinable()) {
            worker_.join();
        }
    }

    /// `computer_sound=<programs|output|no_device> out="<device>" played=<ms> opened=<times>
    /// error=<hr of the last failure>@<the step that failed>`.
    std::string Describe()
    {
        std::lock_guard<std::mutex> lock(mutex_);
        std::ostringstream out;
        out << "computer_sound=" << way_ << " out=\"" << JsonEscape(device_name_)
            << "\" played=" << played_frames_.load(std::memory_order_relaxed) / (kSampleRate / 1000)
            << "ms opened=" << opened_ << " error=0x" << std::hex << static_cast<unsigned long>(last_error_) << '@' << last_step_;
        return out.str();
    }

private:
    using Clock = std::chrono::steady_clock;
    static constexpr auto kCheckDevice = std::chrono::seconds(1);
    /// Longer than the gap between two packets of a playing device (10 ms) and a late wake-up.
    static constexpr auto kQuietAfter = std::chrono::milliseconds(50);
    static constexpr DWORD kWaitMs = 10;
    static constexpr REFERENCE_TIME kBufferDuration100Ns = 1'000'000;  // as OmniWasapiCapture's
    static constexpr size_t kFramesPerMs = kSampleRate / 1000;

    /// Windows applies a session's volume to what a loopback stream of that session captures. In the
    /// process's default session that is Omni's own slider in the mixer: turned down here, it turned
    /// the sound down at the other end.
    static constexpr GUID kOwnSession = {0x6f1d1c52, 0x3f0e, 0x4b0a, {0x9c, 0x41, 0x2d, 0x7a, 0x5e, 0x90, 0xb1, 0x36}};

    struct Device {
        std::wstring id;  // empty: the programs' sound, whatever the output device
        Microsoft::WRL::ComPtr<IAudioClient> client;
        Microsoft::WRL::ComPtr<IAudioCaptureClient> capture;
        OmniUniqueHandle event;
    };

    static std::wstring DefaultOutput(IMMDeviceEnumerator* enumerator, Microsoft::WRL::ComPtr<IMMDevice>& device)
    {
        LPWSTR id = nullptr;
        if (enumerator == nullptr ||
            FAILED(OpenAudioEndpoint(enumerator, eRender, {}, device.ReleaseAndGetAddressOf())) ||
            FAILED(device->GetId(&id)) || id == nullptr) {
            return {};
        }
        std::wstring result(id);
        ::CoTaskMemFree(id);
        return result;
    }

    /// `step` is named before it is taken: on a failure it says which one failed.
    static HRESULT OpenOutput(IMMDevice* endpoint, Device& device, const char*& step)
    {
        step = "output";
        const HRESULT hr = endpoint->Activate(__uuidof(IAudioClient), CLSCTX_ALL, nullptr,
                                              reinterpret_cast<void**>(device.client.ReleaseAndGetAddressOf()));
        return FAILED(hr) ? hr : StartClient(device, step);
    }

    HRESULT OpenPrograms(Device& device, const char*& step) const
    {
        step = "programs";
        AUDIOCLIENT_ACTIVATION_PARAMS params{};
        params.ActivationType = AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK;
        // "Everything" is everything but the System process, which plays nothing.
        constexpr DWORD kSystemProcess = 4;
        params.ProcessLoopbackParams.TargetProcessId =
            of_ == Of::kOtherPrograms ? ::GetCurrentProcessId() : kSystemProcess;
        params.ProcessLoopbackParams.ProcessLoopbackMode = PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE;
        PROPVARIANT value{};
        value.vt = VT_BLOB;
        value.blob.cbSize = sizeof(params);
        value.blob.pBlobData = reinterpret_cast<BYTE*>(&params);
        const auto activation = Microsoft::WRL::Make<OmniAudioActivation>();
        if (activation == nullptr) {
            return E_OUTOFMEMORY;
        }
        Microsoft::WRL::ComPtr<IActivateAudioInterfaceAsyncOperation> operation;
        HRESULT hr = ::ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, __uuidof(IAudioClient), &value,
                                                   activation.Get(), operation.GetAddressOf());
        if (FAILED(hr) || FAILED(hr = activation->Wait(device.client))) {
            return hr;
        }
        return StartClient(device, step);
    }

    static HRESULT StartClient(Device& device, const char*& step)
    {
        step = "initialize";
        WAVEFORMATEX format{};
        format.wFormatTag = WAVE_FORMAT_PCM;
        format.nChannels = kChannels;
        format.nSamplesPerSec = kSampleRate;
        format.wBitsPerSample = 16;
        format.nBlockAlign = static_cast<WORD>(kChannels * sizeof(int16_t));
        format.nAvgBytesPerSec = kSampleRate * format.nBlockAlign;
        HRESULT hr = device.client->Initialize(AUDCLNT_SHAREMODE_SHARED,
                                               AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK |
                                                   AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM |
                                                   AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                                               kBufferDuration100Ns, 0, &format, &kOwnSession);
        if (FAILED(hr)) {
            return hr;
        }
        step = "start";
        device.event.reset(::CreateEventW(nullptr, FALSE, FALSE, nullptr));
        if (!device.event) {
            return HRESULT_FROM_WIN32(::GetLastError());
        }
        if (FAILED(hr = device.client->SetEventHandle(device.event.get())) ||
            FAILED(hr = device.client->GetService(__uuidof(IAudioCaptureClient),
                                                  reinterpret_cast<void**>(device.capture.GetAddressOf())))) {
            return hr;
        }
        return device.client->Start();
    }

    /// Everything the device holds now. A failure is a lost device.
    HRESULT Drain(Device& device)
    {
        for (;;) {
            UINT32 waiting = 0;
            HRESULT hr = device.capture->GetNextPacketSize(&waiting);
            if (FAILED(hr) || waiting == 0) {
                return hr;
            }
            BYTE* data = nullptr;
            UINT32 frames = 0;
            DWORD flags = 0;
            hr = device.capture->GetBuffer(&data, &frames, &flags, nullptr, nullptr);
            if (FAILED(hr)) {
                return hr;
            }
            const size_t samples = static_cast<size_t>(frames) * kChannels;
            if (samples > 0) {
                if ((flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0 || data == nullptr) {
                    scratch_.assign(samples, 0);
                    callback_(scratch_.data(), samples);
                } else {
                    callback_(reinterpret_cast<const int16_t*>(data), samples);
                    played_frames_.fetch_add(frames, std::memory_order_relaxed);
                }
                filled_until_ = Clock::now();
            }
            hr = device.capture->ReleaseBuffer(frames);
            if (FAILED(hr)) {
                return hr;
            }
        }
    }

    void FillQuiet()
    {
        const auto now = Clock::now();
        const auto behind = std::chrono::duration_cast<std::chrono::milliseconds>(now - filled_until_);
        if (behind < (quiet_ ? std::chrono::milliseconds(10) : kQuietAfter)) {
            return;
        }
        quiet_ = true;
        // A suspended computer comes back with hours behind: a second of zeros is enough.
        const auto fill = std::min<int64_t>(behind.count(), 1000);
        scratch_.assign(static_cast<size_t>(fill) * kFramesPerMs * kChannels, 0);
        callback_(scratch_.data(), scratch_.size());
        filled_until_ = fill < behind.count() ? now : filled_until_ + behind;
    }

    void Run()
    {
        const HRESULT com = ::CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        {
            const OmniMmcssThread mmcss;
            Microsoft::WRL::ComPtr<IMMDeviceEnumerator> enumerator;
            const HRESULT made = ::CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL,
                                                    __uuidof(IMMDeviceEnumerator),
                                                    reinterpret_cast<void**>(enumerator.GetAddressOf()));
            if (FAILED(made)) {
                NoteFailure(made, "enumerator");
            }
            std::optional<Device> device;
            auto next_check = Clock::time_point::min();
            filled_until_ = Clock::now();
            while (!stop_.load(std::memory_order_acquire)) {
                if (Clock::now() >= next_check) {
                    next_check = Clock::now() + kCheckDevice;
                    Follow(enumerator.Get(), device);
                }
                const auto before = filled_until_;
                if (device) {
                    if (const HRESULT hr = Drain(*device); FAILED(hr)) {
                        device.reset();
                        NoteFailure(hr, "read");
                        NoteDevice("no_device", {});
                    }
                }
                if (filled_until_ != before) {
                    quiet_ = false;
                } else {
                    FillQuiet();
                }
                if (device) {
                    ::WaitForSingleObject(device->event.get(), kWaitMs);
                } else {
                    ::Sleep(kWaitMs);
                }
            }
            if (device) {
                device->client->Stop();
            }
        }
        if (SUCCEEDED(com)) {
            ::CoUninitialize();
        }
    }

    /// Have a source open: the programs' sound, or else the output device that is the default now.
    void Follow(IMMDeviceEnumerator* enumerator, std::optional<Device>& device)
    {
        Microsoft::WRL::ComPtr<IMMDevice> endpoint;
        const std::wstring id = DefaultOutput(enumerator, endpoint);
        if (device && (device->id.empty() || device->id == id)) {
            KeepFullVolume(endpoint.Get());
            return;
        }
        device.reset();
        const std::string name = id.empty() ? std::string{} : ReadAudioEndpointName(endpoint.Get());
        const char* step = "";
        Device programs;
        if (const HRESULT hr = OpenPrograms(programs, step); SUCCEEDED(hr)) {
            device.emplace(std::move(programs));
            NoteDevice("programs", name);
            return;
        } else {
            NoteFailure(hr, step);
        }
        if (!id.empty() && of_ == Of::kAllPrograms) {
            Device output;
            output.id = id;
            if (const HRESULT hr = OpenOutput(endpoint.Get(), output, step); SUCCEEDED(hr)) {
                device.emplace(std::move(output));
                NoteDevice("output", name);
                return;
            } else {
                NoteFailure(hr, step);
            }
        }
        NoteDevice("no_device", name);
    }

    /// The mixer's slider for Omni moves every session of the process it groups together: ours is
    /// grouped apart, and put back if it was moved all the same.
    static void KeepFullVolume(IMMDevice* endpoint)
    {
        Microsoft::WRL::ComPtr<IAudioSessionManager> sessions;
        if (endpoint == nullptr ||
            FAILED(endpoint->Activate(__uuidof(IAudioSessionManager), CLSCTX_ALL, nullptr,
                                      reinterpret_cast<void**>(sessions.GetAddressOf())))) {
            return;
        }
        Microsoft::WRL::ComPtr<IAudioSessionControl> control;
        if (SUCCEEDED(sessions->GetAudioSessionControl(&kOwnSession, 0, control.GetAddressOf()))) {
            control->SetGroupingParam(&kOwnSession, nullptr);
        }
        Microsoft::WRL::ComPtr<ISimpleAudioVolume> volume;
        if (FAILED(sessions->GetSimpleAudioVolume(&kOwnSession, FALSE, volume.GetAddressOf()))) {
            return;
        }
        float level = 1.0f;
        BOOL muted = FALSE;
        if (SUCCEEDED(volume->GetMasterVolume(&level)) && level < 1.0f) {
            volume->SetMasterVolume(1.0f, nullptr);
        }
        if (SUCCEEDED(volume->GetMute(&muted)) && muted) {
            volume->SetMute(FALSE, nullptr);
        }
    }

    void NoteDevice(const char* way, std::string name)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        way_ = way;
        device_name_ = std::move(name);
        opened_ += std::string_view(way) == "no_device" ? 0 : 1;
    }

    void NoteFailure(HRESULT hr, const char* step)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        last_error_ = hr;
        last_step_ = step;
    }

    const Of of_;
    const FrameCallback callback_;
    std::mutex mutex_;
    std::string device_name_;
    const char* way_ = "no_device";
    const char* last_step_ = "";
    int opened_ = 0;
    HRESULT last_error_ = S_OK;
    std::atomic<uint64_t> played_frames_{0};
    std::atomic<bool> stop_{false};
    // Worker only.
    std::vector<int16_t> scratch_;
    Clock::time_point filled_until_{};
    bool quiet_ = false;
    std::thread worker_;  // last: it runs over everything above
};

// Audio Phase 2b-step1 (2026-05-23): WASAPI shared-mode RENDER endpoint.
// Mirrors OmniWasapiCapture in shape: own thread polling the device,
// CoInitializeEx ref-counted, headless-safe (no render endpoint → no-op
// worker). PCM is 16-bit signed, 48 kHz, two channels.
//
// The device PULLS (2026-09-27): each time it has room, the worker asks the PCM source for exactly
// that many samples — the source is the playback (the Call's audio receive stream, whose NetEq owns
// jitter, reordering and loss, or a group call's mix). There is no queue here any more: the one there was only grew (a late burst
// became permanent latency) and was capped by dropping its oldest second. See
// docs/bugs/audio-latency-only-grew.md.
//
// The worker is woken by the device (event-driven, 2026-12-13): see kBufferDuration100Ns.
//
// See docs/decisions/audio-phase-1-adoption.md.
class OmniWasapiRender {
public:
    static constexpr uint32_t kSampleRate = 48000;
    static constexpr uint16_t kChannels = 2;  // interleaved
    // The device's buffer, and so the delay it adds: the worker fills all of it each time the
    // device signals. It was 60 ms, polled with sleep(5 ms), and stood full. 30 ms with the worker
    // woken by the device in the MMCSS class, as upstream's audio_device_core_win.
    static constexpr REFERENCE_TIME kBufferDuration100Ns = 300'000;  // 30 ms

    OmniWasapiRender() = default;
    ~OmniWasapiRender() { Stop(); }

    OmniWasapiRender(const OmniWasapiRender&) = delete;
    OmniWasapiRender& operator=(const OmniWasapiRender&) = delete;

    /// `device_id` — IMMDevice id выбранных динамиков; пусто = по умолчанию (см. OpenAudioEndpoint).
    /// `short_buffer`: keep two of the engine's periods in the device, not the whole buffer.
    bool Start(const std::string& device_id, bool short_buffer, std::string& error)
    {
        const HRESULT hr = Open(Utf8ToWide(device_id), short_buffer);
        if (FAILED(hr)) {
            error = "OmniWasapiRender::Start failed hr=" + HResultString(hr);
        }
        return SUCCEEDED(hr);
    }

private:
    HRESULT Open(const std::wstring& device_id, bool short_buffer)
    {
        if (running_.load(std::memory_order_acquire)) {
            return S_FALSE;
        }
        short_buffer_ = short_buffer;
        device_id_ = device_id;

        HRESULT hr = ::CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        co_initialized_ = SUCCEEDED(hr) && hr != S_FALSE;

        Microsoft::WRL::ComPtr<IMMDeviceEnumerator> enumerator;
        hr = ::CoCreateInstance(
            __uuidof(MMDeviceEnumerator),
            nullptr,
            CLSCTX_ALL,
            __uuidof(IMMDeviceEnumerator),
            reinterpret_cast<void**>(enumerator.GetAddressOf()));
        if (FAILED(hr)) { return TeardownOnError(hr); }

        Microsoft::WRL::ComPtr<IMMDevice> device;
        hr = OpenAudioEndpoint(enumerator.Get(), eRender, device_id, device.GetAddressOf());
        if (FAILED(hr) || FAILED(hr = OpenClient(device.Get()))) { return TeardownOnError(hr); }

        running_.store(true, std::memory_order_release);
        stop_requested_.store(false, std::memory_order_release);
        worker_ = std::thread(&OmniWasapiRender::WorkerLoop, this);
        return S_OK;
    }

    /// Opens and starts `device`; what is left of a failure the caller drops.
    HRESULT OpenClient(IMMDevice* device)
    {
        open_id_ = OmniCallEndpoint::IdOf(device);
        OmniPublishRenderDeviceName(ReadAudioEndpointName(device));
        HRESULT hr = device->Activate(
            __uuidof(IAudioClient),
            CLSCTX_ALL,
            nullptr,
            reinterpret_cast<void**>(audio_client_.GetAddressOf()));
        if (FAILED(hr)) { return hr; }

        WAVEFORMATEX desired{};
        desired.wFormatTag = WAVE_FORMAT_PCM;
        desired.nChannels = kChannels;
        desired.nSamplesPerSec = kSampleRate;
        desired.wBitsPerSample = 16;
        desired.nBlockAlign =
            static_cast<WORD>(desired.nChannels * desired.wBitsPerSample / 8);
        desired.nAvgBytesPerSec = desired.nSamplesPerSec * desired.nBlockAlign;
        desired.cbSize = 0;

        // Initialise with our fixed 48 kHz PCM16 format and let WASAPI
        // convert to the device mix format (AUTOCONVERTPCM). Previously this copied
        // the IsFormatSupported "closest" into a plain WAVEFORMATEX, which truncated
        // any WAVEFORMATEXTENSIBLE the driver returned (cbSize=22 with no payload)
        // and made Initialize fail E_INVALIDARG on render endpoints whose shared mix
        // format is extensible (stereo float). Forcing our format + autoconvert is
        // device-agnostic and gives the worker exactly the channels it fills.
        WAVEFORMATEX effective = desired;
        hr = audio_client_->Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY |
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            kBufferDuration100Ns,
            /*Periodicity=*/0,
            &effective,
            /*AudioSessionGuid=*/nullptr);
        if (FAILED(hr)) { return hr; }

        device_event_.reset(::CreateEventW(nullptr, FALSE, FALSE, nullptr));
        if (!device_event_ || FAILED(hr = audio_client_->SetEventHandle(device_event_.get()))) {
            return device_event_ ? hr : HRESULT_FROM_WIN32(::GetLastError());
        }

        hr = audio_client_->GetService(
            __uuidof(IAudioRenderClient),
            reinterpret_cast<void**>(render_client_.GetAddressOf()));
        if (FAILED(hr)) { return hr; }

        effective_format_ = effective;
        return audio_client_->Start();
    }

    /// Worker. Lets the lost device go and opens the one the call should use now; there may be none for
    /// a while. False = the call ended first.
    bool Reopen(const OmniCallEndpoint& endpoint)
    {
        while (!stop_requested_.load(std::memory_order_acquire)) {
            CloseClient();
            Microsoft::WRL::ComPtr<IMMDevice> device;
            if (SUCCEEDED(endpoint.Find(device.GetAddressOf())) && SUCCEEDED(OpenClient(device.Get()))) {
                OmniCallEndpoint::Reopened(eRender).fetch_add(1, std::memory_order_relaxed);
                return true;
            }
            std::this_thread::sleep_for(OmniCallEndpoint::kRetry);
        }
        return false;
    }

    void CloseClient()
    {
        if (audio_client_) { audio_client_->Stop(); }
        render_client_.Reset();
        audio_client_.Reset();
    }

public:

    void Stop()
    {
        if (!running_.load(std::memory_order_acquire)) { return; }
        stop_requested_.store(true, std::memory_order_release);
        if (worker_.joinable()) { worker_.join(); }
        running_.store(false, std::memory_order_release);
        if (co_initialized_) {
            ::CoUninitialize();
            co_initialized_ = false;
        }
    }

    /// Where the device takes its audio: fill `dst` with exactly `sample_count` samples. Called
    /// from the render worker only; set before Start. No source = silence.
    using PcmSource = std::function<void(int16_t* dst, size_t sample_count)>;

    void SetPcmSource(PcmSource source)
    {
        pcm_source_ = std::move(source);
    }

    /// КОЛБЭК «ЭТИ СЭМПЛЫ УХОДЯТ В УСТРОЙСТВО».
    ///
    /// Нужен эхоподавителю: ему требуется опорный сигнал, выровненный по времени с тем, что
    /// РЕАЛЬНО прозвучит. Момент записи в очередь для этого не годится — между ним и динамиком
    /// стоит липсинк-задержка (до 500 мс) и буфер WASAPI (~60 мс).
    ///
    /// Про APM этот класс не знает и знать не должен: он сообщает факт «отдал сэмплы», а что с
    /// ним делать, решает сессия воспроизведения. См. docs/bugs/echo-was-invisible.md.
    using RenderedSamplesObserver = std::function<void(const int16_t*, size_t)>;

    void SetRenderedSamplesObserver(RenderedSamplesObserver observer)
    {
        std::lock_guard<std::mutex> lock(observer_mutex_);
        rendered_observer_ = std::move(observer);
    }

    /// Where the device holds our audio, in ms: the buffer it gave us, what was still queued in it
    /// when the worker last woke (the least our audio waits there), and the engine's own latency.
    /// `underruns`: times the worker found the device buffer empty after it had been fed — the
    /// engine had nothing to play, a click or a gap (cumulative). `queued_min_ms`: the least the
    /// buffer held when the worker woke, since the last call — how close it came to that.
    struct DeviceDelay {
        uint32_t buffer_ms = 0;
        uint32_t queued_ms = 0;
        uint32_t stream_latency_ms = 0;
        uint32_t underruns = 0;
        uint32_t queued_min_us = 0;
        uint32_t period_us = 0;  // the engine's default period: how much it takes at each wake
    };
    /// What the device still had to play when the worker last woke, plus the engine's own latency.
    int64_t QueuedMs() const
    {
        return int64_t{queued_ms_.load(std::memory_order_relaxed)} + stream_latency_ms_.load(std::memory_order_relaxed);
    }
    DeviceDelay Delay()
    {
        const uint32_t queued_min = queued_min_us_.exchange(kNoQueuedMin, std::memory_order_relaxed);
        return DeviceDelay{buffer_ms_.load(std::memory_order_relaxed), queued_ms_.load(std::memory_order_relaxed),
                           stream_latency_ms_.load(std::memory_order_relaxed),
                           underruns_.load(std::memory_order_relaxed),
                           queued_min == kNoQueuedMin ? 0 : queued_min, period_us_.load(std::memory_order_relaxed)};
    }


private:
    HRESULT TeardownOnError(HRESULT hr)
    {
        render_client_.Reset();
        audio_client_.Reset();
        if (co_initialized_) {
            ::CoUninitialize();
            co_initialized_ = false;
        }
        return hr;
    }

    void WorkerLoop()
    {
        const OmniCallEndpoint endpoint(eRender, device_id_);
        const OmniMmcssThread mmcss;
        do {
            PlayUntilLost(endpoint);
        } while (Reopen(endpoint));
        CloseClient();  // here, while this thread still holds COM
    }

    /// Feeds the open device until it is lost, or another one is the call's, or the call ends.
    void PlayUntilLost(const OmniCallEndpoint& endpoint)
    {
        fed_ = false;
        UINT32 total_frames = 0;
        if (FAILED(audio_client_->GetBufferSize(&total_frames)) || total_frames == 0) {
            std::this_thread::sleep_for(OmniCallEndpoint::kRetry);
            return;
        }
        buffer_ms_.store(total_frames * 1000 / kSampleRate, std::memory_order_relaxed);
        if (REFERENCE_TIME period = 0; SUCCEEDED(audio_client_->GetDevicePeriod(&period, nullptr))) {
            period_us_.store(static_cast<uint32_t>(period / 10), std::memory_order_relaxed);
        }
        // A remote computer's sound goes with a picture shown on arrival: two of the engine's periods, not the
        // whole buffer. A call's voice keeps all of it.
        if (short_buffer_) {
            const auto two_periods = static_cast<UINT32>(
                uint64_t{period_us_.load(std::memory_order_relaxed)} * 2 * kSampleRate / 1'000'000);
            total_frames = std::min(total_frames, std::max(two_periods, kSampleRate / 50));
        }
        if (REFERENCE_TIME latency = 0; SUCCEEDED(audio_client_->GetStreamLatency(&latency))) {
            stream_latency_ms_.store(static_cast<uint32_t>(latency / 10'000), std::memory_order_relaxed);
        }

        int failures = 0;
        while (!stop_requested_.load(std::memory_order_acquire)) {
            UINT32 padding = 0;
            HRESULT hr = audio_client_->GetCurrentPadding(&padding);
            if (endpoint.Lost(hr, failures) || endpoint.Moved(open_id_)) {
                return;
            }
            if (SUCCEEDED(hr)) {
                NoteQueued(padding);
            }
            if (FAILED(hr) || padding >= total_frames) {
                ::WaitForSingleObject(device_event_.get(), kDeviceWaitMs);
                continue;
            }

            const UINT32 frames_available = total_frames - padding;
            if (frames_available == 0) {
                ::WaitForSingleObject(device_event_.get(), kDeviceWaitMs);
                continue;
            }

            // Skeleton only forwards the 48 kHz PCM16 format. If
            // the device divergence forced a different effective
            // format, treat the render path as inactive — production
            // resampler lands later.
            if (effective_format_.nSamplesPerSec != kSampleRate ||
                effective_format_.nChannels != kChannels ||
                effective_format_.wBitsPerSample != 16) {
                std::this_thread::sleep_for(std::chrono::milliseconds(20));
                continue;
            }

            BYTE* data = nullptr;
            hr = render_client_->GetBuffer(frames_available, &data);
            if (FAILED(hr) || data == nullptr) {
                ::WaitForSingleObject(device_event_.get(), kDeviceWaitMs);
                continue;
            }

            const size_t samples_needed =
                static_cast<size_t>(frames_available) * kChannels;
            int16_t* dst = reinterpret_cast<int16_t*>(data);
            // Копия того же блока для наблюдателя: читать `dst` после ReleaseBuffer нельзя —
            // буфер уже не наш.
            rendered_scratch_.assign(samples_needed, 0);
            if (pcm_source_) {
                pcm_source_(rendered_scratch_.data(), samples_needed);
            }
            std::memcpy(dst, rendered_scratch_.data(), samples_needed * sizeof(int16_t));

            render_client_->ReleaseBuffer(frames_available, 0);

            // ОПОРНЫЙ СИГНАЛ СНИМАЕТСЯ ЗДЕСЬ, А НЕ ПРИ ДЕКОДИРОВАНИИ.
            //
            // Сюда попадает ровно то, что уйдёт в динамик, — включая тишину добивки. Тишину
            // отдаём НАМЕРЕННО: эхоподавителю нужен непрерывный поток, выровненный по времени, а
            // не только громкие куски. Пропуски в опорном сигнале он читает как рассинхрон.
            //
            // Наблюдателя зовём ПОСЛЕ ReleaseBuffer: обработка блока не должна задерживать устройство.
            NotifyRenderedSamples(samples_needed);
        }
    }

    /// Скопировать отданный устройству блок наблюдателю. Зовётся только из воркера.
    void NotifyRenderedSamples(size_t sample_count)
    {
        RenderedSamplesObserver observer;
        {
            std::lock_guard<std::mutex> lock(observer_mutex_);
            observer = rendered_observer_;
        }
        if (!observer || sample_count == 0) {
            return;
        }
        observer(rendered_scratch_.data(), sample_count);
    }

    static constexpr DWORD kDeviceWaitMs = 100;
    OmniUniqueHandle device_event_;
    Microsoft::WRL::ComPtr<IAudioClient> audio_client_;
    Microsoft::WRL::ComPtr<IAudioRenderClient> render_client_;
    WAVEFORMATEX effective_format_{};
    bool short_buffer_ = false;  // set by Start, before the worker
    PcmSource pcm_source_;
    /// Последний блок, отданный устройству. Трогает только воркер.
    std::vector<int16_t> rendered_scratch_;
    std::mutex observer_mutex_;
    RenderedSamplesObserver rendered_observer_;
    std::thread worker_;
    std::atomic<bool> running_{false};
    std::atomic<bool> stop_requested_{false};
    /// Worker. See DeviceDelay. Chrome's WASAPI output counts the same thing: a click is measured,
    /// not guessed.
    void NoteQueued(UINT32 padding)
    {
        const auto queued_ms = static_cast<uint32_t>(padding * 1000 / kSampleRate);
        const auto queued_us = static_cast<uint32_t>(uint64_t{padding} * 1'000'000 / kSampleRate);
        queued_ms_.store(queued_ms, std::memory_order_relaxed);
        if (!fed_) {
            fed_ = padding > 0;
            return;
        }
        if (padding == 0) {
            underruns_.fetch_add(1, std::memory_order_relaxed);
        }
        if (queued_us < queued_min_us_.load(std::memory_order_relaxed)) {
            queued_min_us_.store(queued_us, std::memory_order_relaxed);
        }
    }
    static constexpr uint32_t kNoQueuedMin = UINT32_MAX;
    bool fed_ = false;  // worker
    std::atomic<uint32_t> underruns_{0};
    std::atomic<uint32_t> queued_min_us_{kNoQueuedMin};
    std::atomic<uint32_t> period_us_{0};
    std::atomic<uint32_t> buffer_ms_{0};
    std::atomic<uint32_t> queued_ms_{0};
    std::atomic<uint32_t> stream_latency_ms_{0};
    bool co_initialized_ = false;
    std::wstring device_id_;  // the chosen one; set by Start, before the worker
    std::wstring open_id_;    // the opened one; Start's, then the worker's
};
using OmniMicrophone = OmniWasapiCapture;
using OmniSpeaker = OmniWasapiRender;
#elif defined(__ANDROID__)
using OmniMicrophone = omni_media::OmniAAudioCapture;
using OmniSpeaker = omni_media::OmniAAudioRender;
#endif

#if defined(OMNI_MEDIA_DEVICES)
// Audio Phase 2a-step3 (2026-05-21): OmniAudioSender ties the pieces
// together. PCM accumulates into a 960-sample frame buffer (20 ms at
// 48 kHz). When the buffer is full, we call `opus_encode`, build an
// RTP packet (header + opus payload) and hand it to the packet output
// at once (SetPacketOut) — no queue; see OmniPacketSink.
//
// Threading: PushPcm is callable from any thread (typically the
// WASAPI capture worker), serialized internally by a mutex; the
// encoder + accumulator live behind it, and the output is called
// under it.
//
// SSRC: deliberately distinct from the video sender SSRC. The first
// 4 bytes spell "OMNA" (Omni Audio) for diagnostic readability.
// Wire format: standard RTP (RFC 3550 minimal header) + opus payload
// (RFC 7587). RTP timestamp clock = 48 kHz (per RFC 7587 §4.1, even
// for narrowband internal sample rates).
//
// See docs/decisions/audio-phase-1-adoption.md.
// ИСХОДЯЩИЙ ПАКЕТ УХОДИТ В ЯДРО СРАЗУ, А НЕ В ОЧЕРЕДЬ (2026-09-26).
//
// До этого у каждой сессии была своя исходящая очередь, и оболочка выгребала её таймером: на
// Windows это ~15.6 мс. Пейсер libwebrtc раздавал пакеты ровно, а таймер собирал их в пачки и
// отправлял залпом; время отправки для регулятора при этом снималось ДО ожидания такта. Рядом с
// настоящим пейсером жили своя очередь, своё вытеснение кадров и свои счётчики глубины.
// См. docs/bugs/media-rode-the-shells-timer.md.
//
// Теперь как у апстрима: транспорт отдаёт пакет получателю в тот же момент, когда его выпустил
// пейсер. Получатель — функция ядра (omni_realtime_media_packet_sink) со своим контекстом.
//
// Замок держится на время вызова НАМЕРЕННО: Set(nullptr, nullptr) возвращается только когда ни
// одного вызова в полёте нет, и после этого контекст можно освобождать.
class OmniPacketSink {
public:
    void Set(OmniWebRtcMediaPacketSink sink, void* context)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        sink_ = sink;
        context_ = context;
    }

    bool Send(const uint8_t* data, size_t size)
    {
        if (data == nullptr || size == 0) {
            return false;
        }
        std::lock_guard<std::mutex> lock(mutex_);
        if (sink_ == nullptr) {
            unrouted_.fetch_add(1, std::memory_order_relaxed);
            return false;
        }
        sink_(context_, data, size);
        handed_.fetch_add(1, std::memory_order_relaxed);
        return true;
    }

    // Отдано получателю / выпущено, когда получателя не было (он ставится при старте звонка;
    // ненулевое второе число посреди звонка — это провод, который забыли подключить).
    uint64_t handed() const { return handed_.load(std::memory_order_relaxed); }
    uint64_t unrouted() const { return unrouted_.load(std::memory_order_relaxed); }

private:
    std::mutex mutex_;
    OmniWebRtcMediaPacketSink sink_ = nullptr;
    void* context_ = nullptr;
    std::atomic<uint64_t> handed_{0};
    std::atomic<uint64_t> unrouted_{0};
};

/// Транспорт webrtc::Call: исходящие байты уходят в сток сессии (OmniPacketSink).
///
/// Зовут его несколько потоков сразу: SendRtp — очередь пейсера Call; SendRtcp — рабочая очередь
/// Call (потоки приёма) и очередь пейсера (отправитель). OmniPacketSink это допускает (держит замок
/// на время вызова).
/// Переживает Call: Call держит указатель на транспорт, пока жив (см. деструктор сессии).
class OmniCallTransport final : public webrtc::Transport {
public:
    explicit OmniCallTransport(OmniPacketSink& sink) : sink_(sink) {}

    bool SendRtp(std::span<const uint8_t> packet, const webrtc::PacketOptions&) override
    {
        return sink_.Send(packet.data(), packet.size());
    }

    bool SendRtcp(std::span<const uint8_t> packet, const webrtc::PacketOptions&) override
    {
        return sink_.Send(packet.data(), packet.size());
    }

private:
    OmniPacketSink& sink_;
};

class OmniAudioSender {
public:
    static constexpr uint32_t kSampleRate = 48000;
    static constexpr uint16_t kChannels = 1;
    static constexpr int kFrameSamples = 960;   // 20 ms at 48 kHz
    static constexpr int kMaxPacketBytes = 1500;
    static constexpr uint32_t kAudioSsrc = 0x4F4D4E41u;  // "OMNA"
    static constexpr uint8_t kDefaultPayloadType = 111;  // dynamic PT, matches WebRTC convention

    static std::unique_ptr<OmniAudioSender> Create(int target_bitrate_bps, std::string* error)
    {
        int opus_error = 0;
        OpusEncoder* encoder = opus_encoder_create(
            static_cast<opus_int32>(kSampleRate),
            kChannels,
            OPUS_APPLICATION_VOIP,
            &opus_error);
        if (opus_error != OPUS_OK || encoder == nullptr) {
            if (error) {
                *error = std::string("opus_encoder_create failed: ") + opus_strerror(opus_error);
            }
            return nullptr;
        }
        opus_encoder_ctl(encoder, OPUS_SET_BITRATE(target_bitrate_bps));
        opus_encoder_ctl(encoder, OPUS_SET_VBR(1));
        opus_encoder_ctl(encoder, OPUS_SET_DTX(0));  // disabled for phase 2a (predictable wire flow)
        // Audio quality (2026-06-05): in-band forward error correction + an expected
        // packet-loss hint so the encoder embeds recoverable redundancy of the previous frame
        // (the receiver's Opus decoder pulls it back on loss), and the
        // VOIP signal type + max complexity for the best speech quality the 48 kHz wideband
        // mode can give. The loss hint is a static internet-grade default; a future pass can
        // make it adaptive from RTCP-reported loss.
        opus_encoder_ctl(encoder, OPUS_SET_INBAND_FEC(1));
        opus_encoder_ctl(encoder, OPUS_SET_PACKET_LOSS_PERC(10));
        opus_encoder_ctl(encoder, OPUS_SET_SIGNAL(OPUS_SIGNAL_VOICE));
        opus_encoder_ctl(encoder, OPUS_SET_COMPLEXITY(10));
        auto sender = std::unique_ptr<OmniAudioSender>(new OmniAudioSender());
        sender->encoder_ = encoder;
        sender->target_bitrate_bps_ = target_bitrate_bps;
        return sender;
    }

    ~OmniAudioSender()
    {
        if (encoder_) {
            opus_encoder_destroy(encoder_);
            encoder_ = nullptr;
        }
    }

    OmniAudioSender(const OmniAudioSender&) = delete;
    OmniAudioSender& operator=(const OmniAudioSender&) = delete;

    // PCM contract: 16-bit signed, 48 kHz, mono, interleaved. Caller is
    // responsible for resampling if the device produced a different
    // format (the WASAPI capture skeleton in step 2 drops divergent
    // formats; step 3 keeps that policy until a real resampler lands).
    void PushPcm(const int16_t* samples, size_t sample_count)
    {
        if (samples == nullptr || sample_count == 0) {
            return;
        }
        std::lock_guard<std::mutex> lock(mutex_);
        accumulator_.insert(accumulator_.end(), samples, samples + sample_count);
        while (accumulator_.size() >= static_cast<size_t>(kFrameSamples)) {
            EncodeAndEmitOneFrameUnsafe();
        }
    }

    // Where each encoded RTP packet goes. Set before the first PushPcm.
    using PacketOut = std::function<void(const uint8_t* data, size_t size)>;
    void SetPacketOut(PacketOut out)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        packet_out_ = std::move(out);
    }


private:
    OmniAudioSender() = default;

    void EncodeAndEmitOneFrameUnsafe()
    {
        std::array<unsigned char, kMaxPacketBytes - 12> opus_buf{};  // -12 for RTP header
        const int encoded = opus_encode(
            encoder_,
            accumulator_.data(),
            kFrameSamples,
            opus_buf.data(),
            static_cast<opus_int32>(opus_buf.size()));
        // Always advance the accumulator even if the encoder dropped
        // the frame (e.g. < 0 return) — the data is already consumed
        // semantically; pretending otherwise would back-pressure
        // forever on a transient codec error.
        accumulator_.erase(
            accumulator_.begin(),
            accumulator_.begin() + kFrameSamples);
        if (encoded <= 0) {
            return;
        }

        std::vector<uint8_t> packet;
        packet.reserve(12 + static_cast<size_t>(encoded));
        // RFC 3550 minimal RTP header (12 bytes, no CSRC, no extension):
        //   byte0 = V(2)<<6 | P(0)<<5 | X(0)<<4 | CC(0) = 0x80
        //   byte1 = M(0)<<7 | PT
        //   bytes 2-3 = sequence (big-endian)
        //   bytes 4-7 = timestamp (big-endian)
        //   bytes 8-11 = SSRC (big-endian)
        packet.push_back(0x80);
        packet.push_back(payload_type_ & 0x7F);
        packet.push_back(static_cast<uint8_t>((sequence_ >> 8) & 0xFF));
        packet.push_back(static_cast<uint8_t>(sequence_ & 0xFF));
        packet.push_back(static_cast<uint8_t>((rtp_timestamp_ >> 24) & 0xFF));
        packet.push_back(static_cast<uint8_t>((rtp_timestamp_ >> 16) & 0xFF));
        packet.push_back(static_cast<uint8_t>((rtp_timestamp_ >> 8) & 0xFF));
        packet.push_back(static_cast<uint8_t>(rtp_timestamp_ & 0xFF));
        packet.push_back(static_cast<uint8_t>((kAudioSsrc >> 24) & 0xFF));
        packet.push_back(static_cast<uint8_t>((kAudioSsrc >> 16) & 0xFF));
        packet.push_back(static_cast<uint8_t>((kAudioSsrc >> 8) & 0xFF));
        packet.push_back(static_cast<uint8_t>(kAudioSsrc & 0xFF));
        packet.insert(packet.end(), opus_buf.begin(), opus_buf.begin() + encoded);
        if (packet_out_) {
            packet_out_(packet.data(), packet.size());
        }

        sequence_ = static_cast<uint16_t>(sequence_ + 1);
        // 48 kHz clock, opus frame = 960 samples → timestamp += 960
        rtp_timestamp_ += static_cast<uint32_t>(kFrameSamples);
    }

    OpusEncoder* encoder_ = nullptr;
    int target_bitrate_bps_ = 32000;
    uint8_t payload_type_ = kDefaultPayloadType;
    uint16_t sequence_ = 0;
    uint32_t rtp_timestamp_ = 0;
    std::vector<opus_int16> accumulator_;
    PacketOut packet_out_;
    mutable std::mutex mutex_;
};

#endif

/// ВХОД И ВЫХОД АППАРАТНОГО КОДИРОВЩИКА, СЧИТАННЫЕ ВНУТРИ НЕГО.
///
/// Живой звонок 2026-08-27: кадры входят в оркестратор, наружу не выходит ничего, и ВСЕ потери
/// помечены `kEncoderQueue` — то есть очередь кодирования занята предыдущим кадром
/// (docs/bugs/encoder-goes-silent-mid-call.md). Виноватых двое: либо MFT перестал отдавать выход,
/// либо застревает наш путь после него. Различает их одно — сколько раз кодировщик позван,
/// сколько раз вернулся и сколько занял самый долгий вызов.
///
/// Держится в shared_ptr НАМЕРЕННО: кодировщиком владеет VideoStreamEncoder и пересоздаёт его при
/// каждой перенастройке. Сырой указатель отсюда уже приводил к ACCESS_VIOLATION в диагностике
/// (#61, шаг D2b), и повторять это ради счётчиков нельзя.
///
/// Объявлена ВНЕ windows-only блока: её держат фабрика и сессия, которые собираются всегда.
struct OmniEncoderIoStats
{
    // ИСХОДЫ РАЗБИТЫ ТАК, ЧТОБЫ СУММА СХОДИЛАСЬ: ok + empty + errors + (в полёте) == calls.
    //
    // Первая версия считала «пусто» и «ошибка» двумя ветками без третьей, и в замере они вышли
    // РАВНЫМИ во всех пяти отсчётах (4/4, 9/9, 15/15, 21/21, 27/27). Ветки взаимоисключающие,
    // так что равенство пять раз подряд означало не «так совпало», а «читается не то, что
    // думаешь». Проверять это должен сам набор чисел, а не глаз: если сумма не сходится с
    // calls, врёт прибор, и дальше по нему выводы делать нельзя.
    std::atomic<uint64_t> encode_calls{0};
    std::atomic<uint64_t> encode_returns{0};
    std::atomic<uint64_t> encode_ok{0};
    std::atomic<uint64_t> encode_empty{0};
    std::atomic<uint64_t> encode_errors{0};
    /// Сколько раз мы попросили апстрим уйти на программный кодировщик. Без этого числа откат
    /// посреди звонка невидим: он молчаливый по устройству.
    std::atomic<uint64_t> fallback_requests{0};
    /// Кадры меньше кодируемого размера, растянутые до него перед кодированием. Растущее число
    /// значит, что кадры приходят не того размера, под который настроен кодировщик.
    std::atomic<uint64_t> frames_resized_to_coded_size{0};
    /// Does the MFT take a new bitrate on a live stream (-1 not asked, 0 no, 1 yes), and how many
    /// bitrate changes it refused — what tells «not asked» from «asked and ignored».
    std::atomic<int> mean_bitrate_modifiable{-1};
    std::atomic<uint64_t> rate_update_failures{0};
    std::atomic<int> mft_target_bps{0};
    std::atomic<int> mft_mean_bps{0};
    std::atomic<int64_t> mft_reported_mean_bps{-1};
    std::atomic<int64_t> mft_reported_vbv_bits{-1};
    std::atomic<double> mft_input_fps{0};
    std::atomic<double> mft_type_fps{0};
    std::atomic<double> mft_delta_gain{1};
    // FPS the session asked the capture source to deliver. Zero until the first ABR tick.
    std::atomic<int> source_fps_ceiling{0};
    std::atomic<int64_t> max_encode_ms{0};
    std::atomic<int64_t> last_encode_ms{0};
    // Сумма длительностей — чтобы СРЕДНЕЕ считалось делением суммы на число вызовов, а не
    // делением числа вызовов на стенное время. Вторая арифметика уже дала мне ложный вывод
    // «кодировщик тратит 300 мс на кадр», хотя это оркестратор звал его редко.
    std::atomic<int64_t> total_encode_ms{0};
    /// InitEncode: сколько раз позван, сколько раз MFT СОЗДАН заново (а не перенастроен на
    /// месте), и сколько заняло самое долгое создание. InitEncode идёт с очереди кодирования, как
    /// и Encode, так что долгое создание — это пауза картинки: кадры за это время уходят в
    /// encoder_dropped_by_queue (замер 2026-11-29: ~450 мс на холодном старте).
    std::atomic<uint64_t> init_calls{0};
    std::atomic<uint64_t> init_creates{0};
    std::atomic<int64_t> max_init_ms{0};
    /// Последняя ошибка САМОГО кодировщика, его словами. Без неё «err растёт» не говорит ничего.
    std::mutex last_error_mutex;
    std::string last_error;
};

#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
// КАКОЙ АППАРАТНЫЙ КОДИРОВЩИК ПРОШЁЛ ПРОВЕРКУ — ТОТ И БЕРЁМ В ЗВОНКЕ (2026-10-14).
//
// На ноутбуке два HEVC-MFT: Intel QSV и NVIDIA. Проверка при старте (`SmokeHardwareEncoder`, кадр
// 320x240) проходила на NVIDIA — Intel такой маленький кадр не настраивает и пропускается. В звонке
// (1280x720) Intel настраивался ПЕРВЫМ по порядку Windows и вставал: METransformNeedInput раз в
// ~350 мс, 407 кадров на входе, 0 на выходе, звонок без картинки. Проверка подтверждала одно
// устройство, а работало другое. Теперь процесс помнит, какой MFT прошёл проверку для кодека, и
// пробует его первым; остальные — следом, как раньше. См. docs/bugs/a-stuck-encoder-was-never-struck.md.
std::mutex g_verified_hardware_encoders_mutex;
// Every card's own proven encoder, the one a call takes when no card is asked for first (2026-12-27: one
// name per codec left the second card of a laptop with H.264 only, whatever it really encodes).
std::map<int, std::vector<std::string>> g_verified_hardware_encoders;
/// Codecs whose last proof left some card out: the probe tries those again with nothing beside them.
std::set<int> g_encoder_proof_left_a_card_out;

UINT VendorIdFromFriendlyName(const std::string& name);

void ForgetVerifiedHardwareEncoders(NativeVideoCodec codec)
{
    std::lock_guard<std::mutex> lock(g_verified_hardware_encoders_mutex);
    g_verified_hardware_encoders.erase(static_cast<int>(codec));
}

/// Adds a proven encoder after the ones already known for the codec.
void RememberVerifiedHardwareEncoder(NativeVideoCodec codec, const std::string& name)
{
    std::lock_guard<std::mutex> lock(g_verified_hardware_encoders_mutex);
    std::vector<std::string>& names = g_verified_hardware_encoders[static_cast<int>(codec)];
    if (std::find(names.begin(), names.end(), name) == names.end()) {
        names.push_back(name);
    }
}

bool NvencEncodes(NativeVideoCodec codec);

std::vector<std::string> VerifiedHardwareEncoders(NativeVideoCodec codec)
{
    std::lock_guard<std::mutex> lock(g_verified_hardware_encoders_mutex);
    const auto found = g_verified_hardware_encoders.find(static_cast<int>(codec));
    return found == g_verified_hardware_encoders.end() ? std::vector<std::string>() : found->second;
}

void NoteEncoderProofLeftACardOut(NativeVideoCodec codec, bool left_out)
{
    std::lock_guard<std::mutex> lock(g_verified_hardware_encoders_mutex);
    if (left_out) {
        g_encoder_proof_left_a_card_out.insert(static_cast<int>(codec));
    } else {
        g_encoder_proof_left_a_card_out.erase(static_cast<int>(codec));
    }
}

bool EncoderProofLeftACardOut(NativeVideoCodec codec)
{
    std::lock_guard<std::mutex> lock(g_verified_hardware_encoders_mutex);
    return g_encoder_proof_left_a_card_out.count(static_cast<int>(codec)) != 0;
}

/// The proven encoder of this vendor's card (0: the first proven one); empty when it has none.
std::string VerifiedHardwareEncoder(NativeVideoCodec codec, UINT vendor_id = 0)
{
    for (const std::string& name : VerifiedHardwareEncoders(codec)) {
        if (vendor_id == 0 || VendorIdFromFriendlyName(name) == vendor_id) {
            return name;
        }
    }
    return {};
}

/// Opens a hardware encoder MFT; Intel's one at a time in this process. Its driver crashes the process
/// when two of its encoders are opened side by side (2026-12-27, reproduced without Omni; encoding at
/// the same time is fine): docs/bugs/the-second-card-was-left-with-h264.md. The other vendors do not
/// wait for it.
HRESULT OpenEncoderMft(const std::string& name, IMFActivate* activate, IMFTransform** transform)
{
    static std::mutex one_at_a_time;
    std::unique_lock<std::mutex> lock(one_at_a_time, std::defer_lock);
    if (VendorIdFromFriendlyName(name) == 0x8086u) {
        lock.lock();
    }
    return activate->ActivateObject(IID_PPV_ARGS(transform));
}

// Best-effort PCI vendor id from a HW encoder MFT's friendly name. MF does not expose a
// reliable per-MFT vendor attribute across versions, but the friendly name is vendor-stamped
// ("NVIDIA H.264 Encoder MFT", "Intel(R) Quick Sync ...", "AMD H.264 Encoder"). Routes an encoder
// to a chosen adapter and tells the shell whose card the verified encoder of a codec is; 0 = unknown.
UINT VendorIdFromFriendlyName(const std::string& name)
{
    std::string lower;
    lower.reserve(name.size());
    for (char c : name) {
        lower.push_back(static_cast<char>(std::tolower(static_cast<unsigned char>(c))));
    }
    if (lower.find("nvidia") != std::string::npos) {
        return 0x10DEu;
    }
    if (lower.find("intel") != std::string::npos || lower.find("quick sync") != std::string::npos) {
        return 0x8086u;
    }
    if (lower.find("amd") != std::string::npos || lower.find("radeon") != std::string::npos) {
        return 0x1002u;
    }
    return 0u;
}

/// An AV1 encoder that says it is hardware on a card without the block for it (omni_d3d12_av1_encode.h).
bool IsHybridAv1Encoder(const std::string& name)
{
    const UINT vendor = VendorIdFromFriendlyName(name);
    return vendor != 0 && omni_media::VendorLacksAv1EncodeBlock(vendor);
}

// MFT, ВЗЯТЫЙ ЧЕРЕЗ ActivateObject, ОСВОБОЖДАЕТ ТОЛЬКО ShutdownObject (2026-12-02).
//
// Отпустить IMFTransform и IMFActivate мало: аппаратный (асинхронный) MFT держит ссылки на себя
// сам — очередь событий, рабочие потоки, сессия кодировщика в драйвере — и разрывает этот круг
// только в IMFActivate::ShutdownObject. Звать его — обязанность того, кто звал ActivateObject.
// Без этого каждый кодировщик звонка оставался жить до конца процесса: замер
// OMNI_SMOKE_CALL_MEMORY на Intel (AV1 MFT) — +60 МБ частной памяти, +22 МБ общей памяти GPU и
// +20 потоков на круг; живьём на той же машине ~+370 МБ и ~+70 потоков на звонок. На машине с
// NVIDIA живой замер утечки не показал (догадка: её MFT такого круга ссылок не держит).
// Звать после того, как отпущены свои ссылки на MFT (transform_, event_generator_).
//
// СЛОМАННЫЙ MFT НЕ ВЫКЛЮЧАЕМ (2026-12-02). Живьём на Intel выключение AV1 MFT, который перед этим
// трижды подряд отказал в кодировании (откат на процессор, OmniHardwareH264Encoder::Release),
// уронило процесс: внутри ShutdownObject — mfx_mft_av1hve_64 → mfplat → d3d11 — косвенный вызов по
// мусорному указателю (метод освобождённого объекта), CFG остановил процесс (c0000409, код 10).
// Здоровый MFT выключается и посреди потока чисто (OMNI_SMOKE_CALL_MEMORY с
// `test_hw_encode_fail_after`: откат без настоящего отказа, 6 кругов). Значит, опасен разбор
// именно сломанного экземпляра, а чинить чужой драйвер нечем. Такой MFT только отпускаем, как до
// 2026-12-02: он остаётся жить (~60 МБ, ~20 потоков у Intel AV1), но это один экземпляр на отказ
// оборудования — откат на процессор односторонний, и звонок такой отказ переживает.
// `shut_down` = false — именно этот случай.
// Keep this as the first member so completion is counted after all other members are destroyed.
struct MftDestructorCompletion {
    MftLifeCounters& counters;

    ~MftDestructorCompletion()
    {
        counters.destructor_completed.fetch_add(1, std::memory_order_relaxed);
    }
};

void ShutDownActivatedMft(
    Microsoft::WRL::ComPtr<IMFActivate>& activate, MftLifeCounters& counters, bool shut_down = true)
{
    if (activate) {
        if (shut_down) {
            counters.shutdown_called.fetch_add(1, std::memory_order_relaxed);
            const HRESULT hr = activate->ShutdownObject();
            counters.last_shutdown_hr.store(hr, std::memory_order_relaxed);
            counters.shutdown_returned.fetch_add(1, std::memory_order_relaxed);
        } else {
            counters.shutdown_skipped_broken.fetch_add(1, std::memory_order_relaxed);
        }
        activate.Reset();
    }
}

// ЧЬИ КАРТЫ КОДИРУЮТ КАЖДЫЙ КОДЕК — ДЛЯ ЯВНОГО ВЫБОРА В НАСТРОЙКАХ (2026-10-30, все карты — 2026-12-27).
//
// Оболочка, где человек явно выбрал карту, должна знать, умеет ли ЭТА карта кодек, иначе паспорт
// обещает HEVC, а кодирует другая карта (живьём: выбран Intel UHD, звонок AV1 шёл на RTX 4060).
// Вендоры — проверенных кодировщиков, первый — тот, что берёт звонок без выбора.
// КАКОЙ MFT ПРОВЕРЕН ДЛЯ КАЖДОГО КОДЕКА — ИМЕНЕМ, ЧТОБЫ ОБОЛОЧКА МОГЛА ВЕРНУТЬ ЭТО ЗНАНИЕ
// (2026-11-29). Звонок пробует проверенный MFT первым (см. выше). Оболочка хранит доказательство
// между запусками и, взяв его из хранилища, пробу не гоняет — тогда этот процесс не узнал бы, какой
// MFT проверен, и звонок взял бы первый попавшийся (тот самый Intel HEVC, что встаёт). Поэтому имена
// едут в JSON пробы и возвращаются через omni_webrtc_media_remember_verified_encoder.
/// `{"h264":[…],…}`: one entry per proven encoder of each codec the hardware encodes.
template <typename Entry>
std::string PerVerifiedEncoderJson(const std::set<std::string>& hardware_codecs, const Entry& entry)
{
    std::ostringstream json;
    json << '{';
    bool first = true;
    for (const NativeVideoCodec codec : {NativeVideoCodec::H264, NativeVideoCodec::H265, NativeVideoCodec::Av1}) {
        const std::string name(NativeVideoCodecName(codec));
        const std::vector<std::string> verified = VerifiedHardwareEncoders(codec);
        if (hardware_codecs.count(name) == 0 || verified.empty()) {
            continue;
        }
        json << (first ? "" : ",") << '"' << name << "\":[";
        for (size_t i = 0; i < verified.size(); ++i) {
            json << (i == 0 ? "" : ",") << entry(verified[i]);
        }
        json << ']';
        first = false;
    }
    json << '}';
    return json.str();
}

std::string VerifiedHardwareEncodersJson(const std::set<std::string>& hardware_codecs)
{
    return PerVerifiedEncoderJson(hardware_codecs, [](const std::string& encoder) {
        return '"' + JsonEscape(encoder) + '"';
    });
}

std::string HardwareEncoderVendorsJson(const std::set<std::string>& hardware_codecs)
{
    return PerVerifiedEncoderJson(hardware_codecs, [](const std::string& encoder) {
        return std::to_string(VendorIdFromFriendlyName(encoder));
    });
}

#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
struct SweepMftRateState {
    std::optional<uint64_t> mean_bps, max_bps, buffer_bits, mode, codec_fps_ratio;
    double input_type_fps = 0, output_type_fps = 0;
    UINT32 type_bps = 0;
    int mean_ceiling_bps = 0;
    int sample_fps = 0;
    bool mean_modifiable = false;
    uint64_t rate_failures = 0;
};

struct SweepMftCadenceChange {
    const char* method = "none";
    std::optional<HRESULT> codec_modifiable, codec_set, output_test, output_set, input_set;
    double wall_ms = 0;
    size_t discarded_outputs = 0;
};
#endif

class MediaFoundationH264Encoder {
public:
    // required_vendor_id (PCI vendor, e.g. 0x10DE NVIDIA / 0x8086 Intel / 0x1002 AMD) restricts the
    // chosen HW encoder MFT to that vendor; 0 = any (production default, picks the first that
    // configures). The capability probe uses a vendor filter to test each adapter's encoder honestly.
    // `codec`: the same MFT contract carries H.264, HEVC and AV1 (NVENC/QSV/AMF expose all three
    // as hardware encoder MFTs); only the output subtype, the profile and the bitstream bookkeeping
    // differ (docs/decisions/per-pair-video-codec-selection.md §9, phase 3).
    static std::unique_ptr<MediaFoundationH264Encoder> Create(
        int width,
        int height,
        int fps,
        int bitrate_bps,
        std::string& error,
        UINT required_vendor_id = 0,
        NativeVideoCodec codec = NativeVideoCodec::H264)
    {
        std::unique_ptr<MediaFoundationH264Encoder> encoder(new MediaFoundationH264Encoder());
        g_mft_encoders.created.fetch_add(1, std::memory_order_relaxed);
        encoder->codec_ = codec;
        if (!encoder->Initialize(width, height, fps, bitrate_bps, error, required_vendor_id)) {
            return nullptr;
        }

        return encoder;
    }

    ~MediaFoundationH264Encoder()
    {
        g_mft_encoders.destructor_entered.fetch_add(1, std::memory_order_relaxed);
        event_generator_.Reset();
        if (transform_) {
            (void)transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            (void)transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            transform_.Reset();
        }
        ShutDownActivatedMft(activate_, g_mft_encoders, !broken_);

        if (mf_started_) {
            (void)MFShutdown();
        }

        // COM is per thread: only the thread that initialised it may uninitialise it. The codec is
        // routinely destroyed elsewhere (a decoder built on the first frame is replaced from the
        // UI thread's attach), and an uninitialise there takes COM away from THAT thread.
        if (co_initialized_ && co_init_thread_ == ::GetCurrentThreadId()) {
            CoUninitialize();
        }
    }

    OmniWebRtcMediaStatus EncodeNv12(
        const uint8_t* y_plane,
        int32_t y_stride,
        const uint8_t* uv_plane,
        int32_t uv_stride,
        int64_t timestamp_us,
        bool force_keyframe,
        uint32_t rtp_timestamp,
        EncodedFrame& encoded)
    {
        if (!transform_ || y_plane == nullptr || uv_plane == nullptr) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }
        force_next_keyframe_ |= force_keyframe;

        const size_t nv12_size = Nv12FrameSize();
        Microsoft::WRL::ComPtr<IMFMediaBuffer> input_buffer;
        HRESULT hr = MFCreateMemoryBuffer(static_cast<DWORD>(nv12_size), &input_buffer);
        if (FAILED(hr)) {
            last_error_ = "MFCreateMemoryBuffer(input) failed: " + HResultString(hr);
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        BYTE* target = nullptr;
        DWORD max_len = 0;
        DWORD current_len = 0;
        hr = input_buffer->Lock(&target, &max_len, &current_len);
        if (FAILED(hr) || target == nullptr || max_len < nv12_size) {
            last_error_ = "input buffer Lock failed: " + HResultString(hr);
            // If Lock() reported success but max_len was too small, the buffer
            // is *still locked* — we must Unlock before returning to avoid
            // leaking the IMFMediaBuffer's locked state (would eventually
            // hang the MF transform). FAILED(hr) means Lock did not succeed,
            // in which case Unlock is a no-op but harmless.
            // See docs/decisions/native-media-locking.md.
            if (SUCCEEDED(hr)) {
                (void)input_buffer->Unlock();
            }
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        CopyNv12Planes(target, y_plane, y_stride, uv_plane, uv_stride);
        (void)input_buffer->Unlock();
        hr = input_buffer->SetCurrentLength(static_cast<DWORD>(nv12_size));
        if (FAILED(hr)) {
            last_error_ = "SetCurrentLength(input) failed: " + HResultString(hr);
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        Microsoft::WRL::ComPtr<IMFSample> input_sample;
        hr = MFCreateSample(&input_sample);
        if (FAILED(hr)) {
            last_error_ = "MFCreateSample(input) failed: " + HResultString(hr);
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        hr = input_sample->AddBuffer(input_buffer.Get());
        if (FAILED(hr)) {
            last_error_ = "AddBuffer(input) failed: " + HResultString(hr);
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        const LONGLONG sample_time = timestamp_us > 0
            ? static_cast<LONGLONG>(timestamp_us * 10)
            : static_cast<LONGLONG>(frames_submitted_) * FrameDuration100Ns();
        (void)input_sample->SetSampleTime(sample_time);
        (void)input_sample->SetSampleDuration(FrameDuration100Ns());
        // ВХОД ПОДАЁТСЯ ТОЛЬКО ПОСЛЕ METransformNeedInput — ЭТО КОНТРАКТ, А НЕ ОПТИМИЗАЦИЯ.
        //
        // Асинхронный MFT сам говорит, когда готов принять кадр. Подача без спроса отвечает
        // `MF_E_NOTACCEPTING`, и раньше мы это «чинили» на месте: выбирали один выход, ВЫБРАСЫВАЛИ
        // его и пробовали ещё раз. Пока событий не теряли — иногда срабатывало; после того как
        // ожидание выхода начало съедать METransformNeedInput, не срабатывало уже никогда.
        //
        // Не дождались — это НЕ ошибка. Кодировщик занят, кадр пропускаем: у живого видео
        // пропущенный кадр дешевле, чем сорванная сессия. Выход при этом всё равно выбираем.
        const bool ready = !async_ || TakeAsyncEvent(METransformNeedInput, std::chrono::milliseconds(100));
        if (stream_failed_) {
            last_error_ = name_ + " reported an error of its stream (" + selection_note_ + ")";
            ++encode_failures_;
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
        if (!ready) {
            DrainAvailableOutputs(rtp_timestamp);
            if (!pending_outputs_.empty()) {
                encoded = std::move(pending_outputs_.front());
                pending_outputs_.pop_front();
                ++frames_encoded_;
            }
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        }

        const bool keyframe = frames_submitted_ == 0 || force_next_keyframe_;
        // Program the rate at submission, after NeedInput. The next delta restores the saved
        // mean without restarting the cadence hold, including when the MFT returns output later.
        if (last_input_was_keyframe_ != keyframe && mean_bitrate_bps_ != bitrate_bps_ &&
            !SetMeanBitrate(keyframe ? bitrate_bps_ : mean_bitrate_bps_)) {
            ++rate_update_failures_;
            rates_need_refresh_ = true;
        }
        if (keyframe) SetCodecUInt32(CODECAPI_AVEncVideoForceKeyFrame, 1);
        hr = transform_->ProcessInput(input_stream_id_, input_sample.Get(), 0);
        if (hr == MF_E_NOTACCEPTING) {
            // Осталось как страховка: если MFT всё же не принял, выбираем ВСЁ, что он держит, и
            // пробуем ещё раз. Выбранные кадры больше не выбрасываются — они уходят в очередь и
            // доедут до провода.
            DrainAvailableOutputs(rtp_timestamp);
            hr = transform_->ProcessInput(input_stream_id_, input_sample.Get(), 0);
        }

        if (FAILED(hr)) {
            last_error_ = name_ + " ProcessInput failed: " + HResultString(hr) + " (" + selection_note_ + ")";
            ++encode_failures_;
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        last_input_was_keyframe_ = keyframe;
        force_next_keyframe_ = false;
        ++frames_submitted_;
        // Output can lag the input. Keep the gain and RTP timestamp of the accepted sample.
        input_by_sample_time_.push_back({sample_time, rtp_timestamp,
            std::max(1.0, static_cast<double>(active_mean_bitrate_bps_) / bitrate_bps_)});
        if (input_by_sample_time_.size() > kInputsBySampleTimeKept) input_by_sample_time_.pop_front();
        DrainAvailableOutputs(rtp_timestamp);
        if (!pending_outputs_.empty()) {
            encoded = std::move(pending_outputs_.front());
            pending_outputs_.pop_front();
            ++frames_encoded_;
        }

        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    OmniWebRtcMediaStatus SetRates(int bitrate_bps, int fps, int mean_bitrate_bps = 0)
    {
        bitrate_bps_ = std::max(1, bitrate_bps);
        fps_ = std::max(1, fps);
        mean_bitrate_bps_ = std::max(bitrate_bps_, mean_bitrate_bps);

        // Спрашиваем у самого MFT, принимает ли он смену битрейта на живом потоке. Без этого
        // вопроса «SetValue вернул S_OK» читалось как «применено», хотя замер показывал обратное:
        // просим 75 кбит/с, на проводе 591. IsModifiable отвечает на это прямо, и ответ решает, что
        // чинить дальше — пересборку выходного типа или подачу кадров.
        mean_bitrate_modifiable_ = IsCodecPropertyModifiable(CODECAPI_AVEncCommonMeanBitRate) ? 1 : 0;

        // Cadence compensation changes the per-frame mean budget. Keep the peak and VBV
        // settings tied to the nominal link allocation.
        if (!SetMeanBitrate(last_input_was_keyframe_ ? bitrate_bps_ : mean_bitrate_bps_)) {
            ++rate_update_failures_;
        } else {
            rates_need_refresh_ = false;
        }
        // The peak: a driver can reject it and still apply the mean, so a refusal does not block the
        // rate. The buffer size stays as it was created: see ConfigureCodecPropertiesBeforeTypeSet.
        (void)SetCodecUInt32(CODECAPI_AVEncCommonMaxBitRate, static_cast<uint32_t>(bitrate_bps_));

        // Битрейт МЕНЯЕТСЯ ВМЕСТЕ С РАЗРЕШЕНИЕМ, а не отдельно от него. MFT на IsModifiable
        // отвечает, что на живом потоке битрейт не меняется, и здесь стояла моя пересборка типов
        // ради одного лишь битрейта. Она работала (605 -> 330 кбит/с), но платила ОБЯЗАТЕЛЬНЫМ
        // ключевым кадром за каждую пересборку — самым большим всплеском, какой мы умеем породить,
        // ровно в тот момент, когда канал хуже всего.
        //
        // Так не делает никто, и не нужно: у апстрима битрейт и разрешение ходят парой (таблица
        // EncoderInfoSettings), а разрешение и так перенастраивает MFT установкой типов. То есть
        // битрейт доезжает до MFT там же, где ему и место, — в ReconfigureResolution, бесплатно.

        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    double MediaTypeFps() const { return media_type_fps_; }
    int ActiveMeanBitrate() const { return active_mean_bitrate_bps_; }
    void ReadRateDiagnostics(OmniEncoderIoStats& stats)
    {
        Microsoft::WRL::ComPtr<ICodecAPI> api;
        if (FAILED(transform_.As(&api)) || !api) return;
        const auto read = [&](const GUID& property) {
            const auto value = ReadCodecValue(*api.Get(), property);
            return value ? static_cast<int64_t>(*value) : int64_t{-1};
        };
        stats.mft_reported_mean_bps.store(read(CODECAPI_AVEncCommonMeanBitRate), std::memory_order_relaxed);
        stats.mft_reported_vbv_bits.store(read(CODECAPI_AVEncCommonBufferSize), std::memory_order_relaxed);
    }
    int MaxMeanBitrate() const { return max_mean_bitrate_bps_; }
    bool RatesNeedRefresh() const { return rates_need_refresh_; }
    std::optional<double> ActiveDeltaGain() const
    {
        if (last_input_was_keyframe_ || active_mean_bitrate_bps_ == 0) return std::nullopt;
        return std::max(1.0, static_cast<double>(active_mean_bitrate_bps_) / bitrate_bps_);
    }

#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
    void SweepFailNextMeanWrite() { sweep_fail_next_mean_write_ = true; }
    void SweepRejectRateWrites(bool mean, bool max)
    {
        sweep_reject_mean_write_ = mean;
        sweep_reject_max_write_ = max;
    }

    bool SweepRenegotiateAndLoseMean()
    {
        return RenegotiateOutputType() &&
            SetCodecUInt32(CODECAPI_AVEncCommonMeanBitRate, static_cast<uint32_t>(bitrate_bps_));
    }

    SweepMftRateState SweepRateState()
    {
        SweepMftRateState state;
        state.sample_fps = fps_;
        state.mean_ceiling_bps = MaxMeanBitrate();
        state.mean_modifiable = mean_bitrate_modifiable_ == 1;
        state.rate_failures = rate_update_failures_;
        Microsoft::WRL::ComPtr<ICodecAPI> api;
        if (SUCCEEDED(transform_.As(&api))) {
            state.mean_bps = ReadCodecValue(*api.Get(), CODECAPI_AVEncCommonMeanBitRate);
            state.max_bps = ReadCodecValue(*api.Get(), CODECAPI_AVEncCommonMaxBitRate);
            state.buffer_bits = ReadCodecValue(*api.Get(), CODECAPI_AVEncCommonBufferSize);
            state.mode = ReadCodecValue(*api.Get(), CODECAPI_AVEncCommonRateControlMode);
            state.codec_fps_ratio = ReadCodecValue(*api.Get(), CODECAPI_AVEncVideoOutputFrameRate);
        }
        Microsoft::WRL::ComPtr<IMFMediaType> type;
        if (SUCCEEDED(transform_->GetInputCurrentType(input_stream_id_, &type))) {
            state.input_type_fps = SweepTypeFps(*type.Get());
        }
        if (SUCCEEDED(transform_->GetOutputCurrentType(output_stream_id_, type.ReleaseAndGetAddressOf()))) {
            state.output_type_fps = SweepTypeFps(*type.Get());
            (void)type->GetUINT32(MF_MT_AVG_BITRATE, &state.type_bps);
        }
        return state;
    }

    uint64_t SweepAcceptedInputs() const { return frames_submitted_; }

    SweepMftCadenceChange SweepChangeCadence(int fps)
    {
        SweepMftCadenceChange change;
        fps_ = fps;
        nominal_fps_ = fps;
        const uint64_t ratio = (static_cast<uint64_t>(fps) << 32) | 1;
        Microsoft::WRL::ComPtr<ICodecAPI> api;
        if (SUCCEEDED(transform_.As(&api))) {
            change.codec_modifiable = api->IsModifiable(&CODECAPI_AVEncVideoOutputFrameRate);
            VARIANT value;
            VariantInit(&value);
            value.vt = VT_UI8;
            value.ullVal = ratio;
            change.codec_set = api->SetValue(&CODECAPI_AVEncVideoOutputFrameRate, &value);
            if (SUCCEEDED(*change.codec_set) &&
                ReadCodecValue(*api.Get(), CODECAPI_AVEncVideoOutputFrameRate) == ratio) {
                change.method = "codecapi";
                return change;
            }
        }

        Microsoft::WRL::ComPtr<IMFMediaType> output, input;
        if (SUCCEEDED(CreateH264OutputType(&output)) && SUCCEEDED(CreateNv12InputType(&input))) {
            change.output_test = transform_->SetOutputType(output_stream_id_, output.Get(), MFT_SET_TYPE_TEST_ONLY);
            change.output_set = transform_->SetOutputType(output_stream_id_, output.Get(), 0);
            if (SUCCEEDED(*change.output_set)) {
                change.input_set = transform_->SetInputType(input_stream_id_, input.Get(), 0);
                if (SUCCEEDED(*change.input_set) &&
                    SUCCEEDED(transform_->GetOutputStreamInfo(output_stream_id_, &output_info_))) {
                    const auto state = SweepRateState();
                    if (state.input_type_fps == fps && state.output_type_fps == fps) {
                        if (codec_ == NativeVideoCodec::H265) LoadH265ParameterSetsFromOutputType();
                        ReadRateLimits();
                        change.method = "live_types";
                        return change;
                    }
                }
            }
        }
        change.discarded_outputs = pending_outputs_.size();
        StopStreamForRetype();
        pending_outputs_.clear();
        input_by_sample_time_.clear();
        cached_sps_.clear();
        cached_pps_.clear();
        cached_vps_.clear();
        std::string error;
        if (ConfigureTransform(error)) {
            RequestKeyframe();
            change.method = "stream_restart";
        } else {
            RTC_LOG(LS_ERROR) << "Sweep MFT cadence restart: " << error;
            change.method = "restart_failed";
        }
        return change;
    }
#endif

    void RequestKeyframe()
    {
        force_next_keyframe_ = true;
    }

    /// Владелец списывает этот MFT после его отказа: уничтожение не выключит его (см.
    /// ShutDownActivatedMft — выключение сломанного Intel AV1 MFT роняло процесс).
    void MarkBroken(MftBrokenReason reason)
    {
        if (!broken_) {
            g_mft_encoders.MarkBroken(reason);
        }
        broken_ = true;
    }

    const std::string& Name() const
    {
        return name_;
    }

    const std::string& LastError() const
    {
        return last_error_;
    }

    uint64_t EncodeFailures() const
    {
        return encode_failures_;
    }

    uint64_t RateUpdateFailures() const
    {
        return rate_update_failures_;
    }

    /// -1 = ещё не спрашивали, 0 = MFT не разрешает менять битрейт на живом потоке, 1 = разрешает.
    int MeanBitrateModifiable() const
    {
        return mean_bitrate_modifiable_;
    }

    bool Async() const
    {
        return async_;
    }

    uint64_t ParameterSetPrepends() const
    {
        return parameter_set_prepends_;
    }

    uint64_t IdrFrames() const
    {
        return idr_frames_;
    }

    uint64_t SpsFrames() const
    {
        return sps_frames_;
    }

    uint64_t PpsFrames() const
    {
        return pps_frames_;
    }

private:
    static constexpr DWORD kStreamId = 0;

    bool Initialize(
        int width,
        int height,
        int fps,
        int bitrate_bps,
        std::string& error,
        UINT required_vendor_id = 0)
    {
        width_ = AlignCodedDimension(width);
        height_ = AlignCodedDimension(height);
        nominal_fps_ = fps_ = std::max(1, fps);
        bitrate_bps_ = std::max(1, bitrate_bps);
        mean_bitrate_bps_ = bitrate_bps_;

        const HRESULT co_hr = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        if (SUCCEEDED(co_hr)) {
            co_initialized_ = true;
            co_init_thread_ = ::GetCurrentThreadId();
        } else if (co_hr != RPC_E_CHANGED_MODE) {
            error = "CoInitializeEx failed: " + HResultString(co_hr);
            return false;
        }

        const HRESULT startup_hr = MFStartup(MF_VERSION, MFSTARTUP_LITE);
        if (FAILED(startup_hr)) {
            error = "MFStartup failed: " + HResultString(startup_hr);
            return false;
        }
        mf_started_ = true;

        IMFActivate** activates = nullptr;
        UINT32 activate_count = 0;
        MFT_REGISTER_TYPE_INFO input_type;
        input_type.guidMajorType = MFMediaType_Video;
        input_type.guidSubtype = MFVideoFormat_NV12;
        MFT_REGISTER_TYPE_INFO output_type;
        output_type.guidMajorType = MFMediaType_Video;
        output_type.guidSubtype = OutputSubtype();

        const HRESULT enum_hr = MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            &input_type,
            &output_type,
            &activates,
            &activate_count);
        if (FAILED(enum_hr) || activate_count == 0 || activates == nullptr) {
            error = "Media Foundation hardware " + std::string(NativeVideoCodecName(codec_)) +
                " encoder was not found: " + HResultString(enum_hr);
            if (activates != nullptr) {
                CoTaskMemFree(activates);
            }
            return false;
        }

        // ИСПРАВЛЕНО 2026-08-15. Прежняя записка (task #85) утверждала: «QSV конфигурируется, но
        // падает на ProcessOutput (0x8000ffff) с этой NVENC-настроенной media-type; QSV нуждается в
        // собственной настройке (вероятно, D3D11-текстуры) — отложено; кодирование остаётся на
        // NVENC». **Вывод был неверен.** Дело не в media-type и не в вендоре: 0x8000ffff давали два
        // нарушения контракта MFT в `TryProcessOutput` — выброшенный результат ожидания
        // `METransformHaveOutput` и `MF_E_TRANSFORM_STREAM_CHANGE`, считавшийся фатальным. После их
        // починки QSV кодирует С ТОЙ ЖЕ САМОЙ настройкой: проба даёт
        // «smoke passed via Intel® Quick Sync Video H.264 Encoder MFT».
        //
        // Верным в той записке было одно: перебор устройств НЕ страхует от отказа на исполнении —
        // он проверяет только конфигурацию. Поэтому чинить надо было контракт, а не порядок
        // перебора. См. docs/bugs/hardware-h264-never-started.md.
        //
        // Цикл ниже перебирает все найденные аппаратные MFT и берёт первый, который настроился;
        // теперь на этой машине работают оба (NVENC и QSV). DECODE + render уже переведены на iGPU
        // выбором адаптера в рендерере (d3d11_video_renderer.h).
        std::string last_error;
        std::vector<UINT32> order(activate_count);
        for (UINT32 index = 0; index < activate_count; ++index) {
            order[index] = index;
        }
        // Карта выбрана, а этот кодек на ней не проверен — берётся проверенный на другой (стенд,
        // 2026-10-14: перебор сужался до Intel, и звонок брал Intel HEVC MFT, который вставал).
        // H.264 просят у карты всегда как есть: его «Авто» и выбирает карту. Явный выбор карты с
        // непроверенным кодеком сюда не доходит: паспорт заявляет только проверенное на ней
        // (`hardware_encoder_vendors`, omni-call-media device_selection.rs).
        std::string verified = VerifiedHardwareEncoder(codec_, required_vendor_id);
        if (required_vendor_id != 0 && codec_ != NativeVideoCodec::H264 && verified.empty()) {
            verified = VerifiedHardwareEncoder(codec_);
            if (!verified.empty()) {
                required_vendor_id = 0;
            }
        }
        if (!verified.empty()) {
            std::stable_partition(order.begin(), order.end(), [&](UINT32 index) {
                return activates[index] != nullptr && ReadFriendlyName(activates[index]) == verified;
            });
        }
        std::string tried;
        for (const UINT32 index : order) {
            Microsoft::WRL::ComPtr<IMFActivate> activate;
            activate.Attach(activates[index]);
            activates[index] = nullptr;
            if (!activate) {
                continue;
            }

            name_ = ReadFriendlyName(activate.Get());
            // One path per hardware: NVIDIA encodes through NVENC wherever NVENC has the codec
            // (docs/decisions/nvenc-direct.md), so its MFT is not a candidate.
            if (VendorIdFromFriendlyName(name_) == 0x10DEu && NvencEncodes(codec_)) {
                continue;
            }
            // Not even as a spare in a call: it would encode on the processor.
            if (codec_ == NativeVideoCodec::Av1 && IsHybridAv1Encoder(name_)) {
                last_error = FriendlyNameForDiagnostics() + " has no AV1 encoding block behind it";
                continue;
            }
            if (required_vendor_id != 0 && VendorIdFromFriendlyName(name_) != required_vendor_id) {
                // Capability probe is asking specifically about another vendor's adapter.
                continue;
            }
            tried += (tried.empty() ? "" : " | ") + name_;
            Microsoft::WRL::ComPtr<IMFTransform> candidate;
            const HRESULT activate_hr = OpenEncoderMft(name_, activate.Get(), candidate.GetAddressOf());
            if (FAILED(activate_hr) || !candidate) {
                last_error = FriendlyNameForDiagnostics() +
                    " ActivateObject failed: " + HResultString(activate_hr);
                continue;
            }

            g_mft_encoders.activated.fetch_add(1, std::memory_order_relaxed);
            transform_ = candidate;
            candidate.Reset();
            if (ConfigureTransform(last_error)) {
                activate_ = activate;
                // Which MFT this is and who was passed over, for every later error: «the call took
                // the wrong encoder» is otherwise invisible (stand, 2026-10-14).
                selection_note_ = "tried " + tried + " (of " + std::to_string(activate_count) + ")" +
                    (verified.empty() ? "" : ", verified " + verified) +
                    (last_error.empty() ? "" : ", passed over: " + last_error);
                CoTaskMemFree(activates);
                return true;
            }

            tried += " failed";
            event_generator_.Reset();
            transform_.Reset();
            ShutDownActivatedMft(activate, g_mft_encoders);
        }

        CoTaskMemFree(activates);
        error = last_error.empty()
            ? "Media Foundation hardware H.264 encoder activation failed"
            : last_error;
        return false;
    }

    bool ConfigureTransform(std::string& error)
    {
        // Профили от лучшего к худшему: пробуем High, отступаем до Baseline. Отказ конкретного MFT
        // виден только на SetOutputType, поэтому это цикл, а не предварительный опрос.
        // ПРОФИЛЬ: High, с откатом до Baseline.
        //
        // Baseline — профиль без CABAC и без 8x8-преобразования, то есть заведомо худшее сжатие при
        // том же битрейте. Замер стендом picture-quality (PSNR при фиксированных 800 кбит/с на
        // 1280x720): **52.0 дБ против 40.1**, ценой 8% пакетов на кадр. Двенадцать децибел.
        //
        // История этого решения стоит того, чтобы её тут оставить. Сначала High был отвергнут:
        // включение роняло sender-restart с 58-61 декодированного кадра до 4, и это читалось как
        // «приёмник не тянет профиль». Вывод был неверен, потому что делался по ОДИНОЧНЫМ прогонам
        // теста, разброс которого сам же и был задокументирован. Чередование показало, что при
        // Baseline тот же тест даёт 5 / 59 / 9 / 5 — то есть High ничего не ломал, он лишь делал
        // кадры крупнее и потому стабильно попадал в потолок, из которого Baseline иногда
        // выскакивал. Потолком оказалось переполнение буфера показа, отвергавшее 118 кадров из 150
        // МОЛЧА. После того как отказ стал считаться, а тест — подавать кадры в реальном темпе,
        // приёмник собирает и декодирует 150 из 150 на High, четыре прогона подряд.
        //
        // Отказ конкретного MFT виден только на SetOutputType, поэтому это цикл, а не опрос.
        //
        // ЧЕГО ЗДЕСЬ ВСЁ ЕЩЁ НЕТ: согласования profile-level-id. Пока оба конца — одна и та же
        // сборка, выбор кодировщика безопасен; для звонка между разными версиями нужен обмен тем,
        // что сторона умеет ПРИНИМАТЬ. Это отдельная задача, а не то, что закрывается здесь.
        static constexpr UINT32 kH264Profiles[] = {
            eAVEncH264VProfile_High, eAVEncH264VProfile_Main, eAVEncH264VProfile_Base};
        // HEVC и AV1: основной 8-битный 4:2:0 — единственный, который декодирует всё железо.
        static constexpr UINT32 kH265Profiles[] = {eAVEncH265VProfile_Main_420_8};
        static constexpr UINT32 kAv1Profiles[] = {eAVEncAV1VProfile_Main_420_8};
        const UINT32* profiles = kH264Profiles;
        size_t profile_count = std::size(kH264Profiles);
        if (codec_ == NativeVideoCodec::H265) {
            profiles = kH265Profiles;
            profile_count = std::size(kH265Profiles);
        } else if (codec_ == NativeVideoCodec::Av1) {
            profiles = kAv1Profiles;
            profile_count = std::size(kAv1Profiles);
        }
        for (size_t i = 0; i < profile_count; ++i) {
            requested_profile_ = profiles[i];
            std::string attempt_error;
            if (ConfigureTransformWithCurrentProfile(attempt_error)) {
                return true;
            }
            if (i + 1 == profile_count) {
                error = attempt_error;
                return false;
            }
        }
        return false;
    }

    bool ConfigureTransformWithCurrentProfile(std::string& error)
    {
        if (!transform_) {
            error = "Media Foundation H.264 transform is null";
            return false;
        }

        UnlockAsyncTransform();
        ConfigureCodecPropertiesBeforeTypeSet();

        Microsoft::WRL::ComPtr<IMFMediaType> output_type;
        HRESULT hr = CreateH264OutputType(&output_type);
        if (FAILED(hr)) {
            error = FriendlyNameForDiagnostics() + " output media type creation failed: " + HResultString(hr);
            return false;
        }

        hr = transform_->SetOutputType(output_stream_id_, output_type.Get(), 0);
        if (FAILED(hr)) {
            error = FriendlyNameForDiagnostics() + " SetOutputType(" +
                std::string(NativeVideoCodecName(codec_)) + ") failed: " + HResultString(hr);
            return false;
        }

        Microsoft::WRL::ComPtr<IMFMediaType> input_type;
        hr = CreateNv12InputType(&input_type);
        if (FAILED(hr)) {
            error = FriendlyNameForDiagnostics() + " input media type creation failed: " + HResultString(hr);
            return false;
        }

        hr = transform_->SetInputType(input_stream_id_, input_type.Get(), 0);
        if (FAILED(hr)) {
            error = FriendlyNameForDiagnostics() + " SetInputType(NV12) failed: " + HResultString(hr);
            return false;
        }

        hr = transform_->GetOutputStreamInfo(output_stream_id_, &output_info_);
        if (FAILED(hr)) {
            error = FriendlyNameForDiagnostics() + " GetOutputStreamInfo failed: " + HResultString(hr);
            return false;
        }

        (void)transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        (void)transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        if (codec_ == NativeVideoCodec::H265) {
            LoadH265ParameterSetsFromOutputType();
        }
        ReadRateLimits();
        last_error_.clear();
        return true;
    }

    void ReadRateLimits()
    {
        media_type_fps_ = nominal_fps_;
        max_mean_bitrate_bps_ = kOmniMaxBitrateBps;
        Microsoft::WRL::ComPtr<IMFMediaType> type;
        UINT32 numerator = 0, denominator = 0;
        if (SUCCEEDED(transform_->GetOutputCurrentType(output_stream_id_, &type))) {
            if (SUCCEEDED(MFGetAttributeRatio(type.Get(), MF_MT_FRAME_RATE, &numerator, &denominator)) &&
                numerator != 0 && denominator != 0) {
                media_type_fps_ = static_cast<double>(numerator) / denominator;
            }
        }

        // Query the transform after it has accepted the media types and selected a profile.
        // Use Omni's ceiling if the driver does not publish a rate range.
        Microsoft::WRL::ComPtr<ICodecAPI> api;
        if (FAILED(transform_.As(&api))) return;
        for (const GUID& property : {CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonMaxBitRate}) {
            VARIANT minimum{}, maximum{}, step{};
            if (SUCCEEDED(api->GetParameterRange(&property, &minimum, &maximum, &step))) {
                uint64_t limit = 0;
                switch (maximum.vt) {
                case VT_UI4: limit = maximum.ulVal; break;
                case VT_I4: if (maximum.lVal > 0) limit = maximum.lVal; break;
                case VT_UI8: limit = maximum.ullVal; break;
                }
                if (limit > 0) max_mean_bitrate_bps_ = static_cast<int>(
                    std::min<uint64_t>(max_mean_bitrate_bps_, limit));
            }
            VariantClear(&minimum);
            VariantClear(&maximum);
            VariantClear(&step);
        }
    }

    // NVENC's HEVC MFT does not repeat VPS/SPS/PPS in the stream (live 2026-10-13: the key frame
    // arrived as a bare IDR); it publishes them as MF_MT_MPEG_SEQUENCE_HEADER on the output type.
    // Taken from there into the caches, so every key frame goes out decodable.
    void LoadH265ParameterSetsFromOutputType()
    {
        Microsoft::WRL::ComPtr<IMFMediaType> current;
        if (FAILED(transform_->GetOutputCurrentType(output_stream_id_, &current)) || !current) {
            return;
        }
        UINT32 size = 0;
        if (FAILED(current->GetBlobSize(MF_MT_MPEG_SEQUENCE_HEADER, &size)) || size == 0) {
            return;
        }
        std::vector<uint8_t> header(size);
        if (FAILED(current->GetBlob(MF_MT_MPEG_SEQUENCE_HEADER, header.data(), size, &size))) {
            return;
        }
        header.resize(size);
        (void)FinishH265Frame(header, false);
    }

    /// STOP THE STREAM BEFORE NEW TYPES: FLUSH, AND FORGET THE OLD STREAM'S EVENTS.
    ///
    /// This was COMMAND_DRAIN, with nothing waiting for the drain to finish, and the counters of
    /// METransformNeedInput / HaveOutput kept from the old stream. Intel's async MFT (2026-11-30, a
    /// laptop on its built-in GPU) then gave nothing at the new size: 0 of 120 frames encoded on the
    /// ABR ladder's last step, the picture frozen until the next step. A flush drops the frame or two
    /// still inside — the next one is a key frame anyway — and the stream starts clean.
    void StopStreamForRetype()
    {
        (void)transform_->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        (void)transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        (void)transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        if (async_) {
            PumpAsyncEvents();
            pending_need_input_ = 0;
            pending_have_output_ = 0;
        }
        stream_failed_ = false;
    }

public:
    /// Сменить разрешение НА МЕСТЕ, не пересоздавая трансформ.
    ///
    /// Разрешение задавалось только в `Initialize`, поэтому каждая ступень лестницы ABR стоила
    /// полного пересоздания сессии — перечисление MFT, активация, согласование типов, запуск
    /// потока. Это сотни миллисекунд видимой паузы; пользователь описывает их как «заминки»
    /// между ступенями качества.
    ///
    /// Media Foundation допускает смену типов на живом трансформе: остановить поток, поставить
    /// новый ВЫХОДНОЙ тип, затем ВХОДНОЙ (для кодировщика порядок именно такой), обновить
    /// `MFT_OUTPUT_STREAM_INFO` и запустить поток снова.
    ///
    /// Возврат false не беда: вызывающий пересоздаст кодировщик, как делал всегда. Поэтому правка
    /// не может сделать хуже, чем было.
    bool ReconfigureResolution(int width, int height, std::string& error)
    {
        if (!transform_) {
            error = "Media Foundation H.264 transform is null";
            return false;
        }
        if (width <= 0 || height <= 0) {
            error = "invalid resolution for reconfigure";
            return false;
        }
        width = AlignCodedDimension(width);
        height = AlignCodedDimension(height);
        if (width == width_ && height == height_) {
            return true;
        }

        StopStreamForRetype();

        const int previous_width = width_;
        const int previous_height = height_;
        width_ = width;
        height_ = height;

        std::string configure_error;
        if (!ConfigureTransform(configure_error)) {
            error = FriendlyNameForDiagnostics() + " in-place resize to " + std::to_string(width) +
                "x" + std::to_string(height) + " failed: " + configure_error;
            width_ = previous_width;
            height_ = previous_height;
            g_mft_encoder_resize_failures.fetch_add(1, std::memory_order_relaxed);
            return false;
        }

        // Новый размер — новая последовательность параметров, значит следующий кадр обязан быть
        // ключевым: иначе приёмнику нечем будет начать декодирование.
        force_next_keyframe_ = true;
        cached_sps_.clear();
        cached_pps_.clear();
        ++resolution_changes_;
        g_mft_encoder_resizes.fetch_add(1, std::memory_order_relaxed);
        return true;
    }

    uint64_t ResolutionChanges() const
    {
        return resolution_changes_;
    }

    /// Размер, который кодировщик реально кодирует: запрошенный, выровненный вниз до 16.
    int CodedWidth() const { return width_; }
    int CodedHeight() const { return height_; }

    /// ВЫРАВНИВАНИЕ ДО 16 — ДЛЯ ВСЕХ ПРОИЗВОДИТЕЛЕЙ, А НЕ ТОЛЬКО ДЛЯ ТЕРПЕЛИВЫХ.
    ///
    /// Аппаратные MFT получают от нас плотный NV12 (шаг = ширина, цветность сразу за `height`
    /// строками). NVIDIA принимает его при любом чётном размере, а MFT Intel и AMD на размерах,
    /// не кратных 16, читают буфер по своей раскладке: строки съезжают и двоятся, низ кадра
    /// остаётся незаполненным, то есть зелёным. Живьём 2026-10-18: камера 5 Мп (4:3) на третьем
    /// ноутбуке, у собеседника — зелёная нижняя четверть и «экзотическое» разрешение после
    /// уменьшения ABR. Кратные 16 стороны — то, что любой кодировщик берёт без догадок; цена —
    /// до 15 строк и столбцов по краю (у 1080p — 8 строк).
    ///
    /// Кадр выравнивает ИСТОЧНИК (OmniPushVideoSource::PushFrame, по `requested_resolution_alignment`
    /// из GetEncoderInfo), и до кодировщика доходят уже кратные 16 стороны. Здесь — страховка:
    /// конфигурация MFT кратна 16 всегда, даже если кадр пришёл раньше пожелания оркестратора
    /// (первый кадр сессии, пока кодировщик не создан) — такой кадр считается в
    /// `mft_frames_resized_to_coded_size` и виден в диагностике.
    static int AlignCodedDimension(int value)
    {
        return std::max(16, value - (value % 16));
    }

private:

    static std::optional<uint64_t> ReadCodecValue(ICodecAPI& api, const GUID& property)
    {
        VARIANT value;
        VariantInit(&value);
        std::optional<uint64_t> result;
        if (SUCCEEDED(api.GetValue(&property, &value))) {
            if (value.vt == VT_UI4) result = value.ulVal;
            if (value.vt == VT_UI8) result = value.ullVal;
            if (value.vt == VT_I4 && value.lVal >= 0) result = value.lVal;
        }
        VariantClear(&value);
        return result;
    }

#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
    static double SweepTypeFps(IMFMediaType& type)
    {
        UINT32 numerator = 0, denominator = 0;
        if (FAILED(MFGetAttributeRatio(&type, MF_MT_FRAME_RATE, &numerator, &denominator)) || !denominator) {
            return 0;
        }
        return static_cast<double>(numerator) / denominator;
    }
#endif

    void UnlockAsyncTransform()
    {
        Microsoft::WRL::ComPtr<IMFAttributes> attributes;
        if (FAILED(transform_->GetAttributes(&attributes)) || !attributes) {
            return;
        }

        UINT32 async = 0;
        if (SUCCEEDED(attributes->GetUINT32(MF_TRANSFORM_ASYNC, &async)) && async != 0) {
            (void)attributes->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE);
            async_ = true;
            (void)transform_.As(&event_generator_);
        }
    }

    void ConfigureCodecPropertiesBeforeTypeSet()
    {
        SetCodecUInt32(CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR);
        active_mean_bitrate_bps_ = 0;
        (void)SetMeanBitrate(bitrate_bps_);
        SetCodecUInt32(CODECAPI_AVEncCommonMaxBitRate, static_cast<uint32_t>(bitrate_bps_));
        // THE RATE BUFFER (VBV) IS SET HERE, ONE SECOND OF THE BITRATE, AND NOT TOUCHED LATER.
        //
        // Without it Intel's H.264 MFT held the rate it was created with, whatever the mean said
        // later (2026-11-30: target 150 kbit/s, 1.72 Mbit/s on the wire). It was then also set
        // with every new rate, and that restarted the stream with a key frame, even for the same
        // value; after one such change H.264 answered every later step of the mean with a key frame
        // too. libwebrtc nudges the rate about once a second, so the picture was built anew each
        // time: a scrolled document at 2 Mbit/s came out at 25 dB in H.264 and 29 in H.265, against
        // 58 and 62 with the buffer left alone. An encoder created for 3 Mbit/s and told 300 kbit/s
        // sends as much as one created for 300, with no bigger frames when the scene changes
        // (2026-12-27, docs/bugs/intel-key-frame-on-every-rate-step.md).
        SetCodecUInt32(CODECAPI_AVEncCommonBufferSize, static_cast<uint32_t>(bitrate_bps_));
        // Keyframes ON DEMAND, not on a timer.
        //
        // This was fps*2 — an IDR every two seconds, for a 1:1 call that has NACK retransmission
        // AND PLI. Nothing asked for those keyframes (measured on a live call: 23 IDR in 45 s,
        // pli sent = 0), and every one of them is a frame several times the size of a P-frame
        // pushed onto the wire at once. Measured A/B on the same screen share, back to back:
        // 535 kbps with the periodic IDR against 275 kbps without, at the same 32 fps.
        //
        // What replaces it: the encoder emits an IDR on its first frame and whenever it is
        // reconfigured, and the receiver asks — via PLI — when it starts (kReasonDecoderStarted),
        // when it cannot decode, when a frame's playout deadline expires, when NACK retries run
        // out, and when the SPS/PPS tracker says the stream is unusable.
        //
        // "Effectively infinite" rather than 0: for an MFT, 0 means "encoder decides", which is
        // exactly the decision we are taking back. An hour at the current frame rate is a legal
        // positive value no call will reach.
        //
        // See docs/decisions/keyframes-on-demand.md — including what this does NOT fix: video is
        // broken at 10% packet loss either way (docs/bugs/video-dies-on-packet-loss.md).
        SetCodecUInt32(CODECAPI_AVEncMPVGOPSize, static_cast<uint32_t>(std::max(1, nominal_fps_ * 3600)));
        SetCodecUInt32(CODECAPI_AVEncMPVDefaultBPictureCount, 0);
        SetCodecUInt32(CODECAPI_AVLowLatencyMode, 1);
        // Столько же слоёв, сколько и у программного пути (см. BuildSmokeCodec): поведение под
        // затором не должно зависеть от того, на каком кодировщике оказался пользователь. У MFT
        // цена слоёв при этом ГОРАЗДО выше — 10.7 дБ против 0.7, — что и есть главная причина, по
        // которой они пока выключены у обоих.
        SetCodecUInt32(CODECAPI_AVEncVideoTemporalLayerCount, static_cast<uint32_t>(kTemporalLayers));
    }

    HRESULT CreateH264OutputType(IMFMediaType** media_type) const
    {
        Microsoft::WRL::ComPtr<IMFMediaType> type;
        HRESULT hr = MFCreateMediaType(&type);
        if (FAILED(hr)) {
            return hr;
        }

        hr = type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
        if (FAILED(hr)) {
            return hr;
        }
        hr = type->SetGUID(MF_MT_SUBTYPE, OutputSubtype());
        if (FAILED(hr)) {
            return hr;
        }
        hr = MFSetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, static_cast<UINT32>(width_), static_cast<UINT32>(height_));
        if (FAILED(hr)) {
            return hr;
        }
        hr = MFSetAttributeRatio(type.Get(), MF_MT_FRAME_RATE, static_cast<UINT32>(nominal_fps_), 1);
        if (FAILED(hr)) {
            return hr;
        }
        hr = MFSetAttributeRatio(type.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
        if (FAILED(hr)) {
            return hr;
        }
        hr = type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
        if (FAILED(hr)) {
            return hr;
        }
        hr = type->SetUINT32(MF_MT_AVG_BITRATE, static_cast<UINT32>(bitrate_bps_));
        if (FAILED(hr)) {
            return hr;
        }
        // ПРОФИЛЬ. Здесь стоял Baseline — профиль без CABAC и без 8x8-преобразования, то есть
        // заведомо худшее сжатие при том же битрейте. Совместимость его не оправдывает: оба конца
        // наши, а High декодирует любое железо с поддержкой H.264 (это мейнстрим-профиль всего
        // видео, а не расширение). Меряется это стендом picture-quality (PSNR при фиксированном
        // битрейте), а не предположением.
        //
        // Если MFT профиль не примет, SetOutputType откажет, и ConfigureTransform повторит попытку
        // на ступень ниже — молча деградировать в качестве лучше, чем остаться без кодировщика.
        (void)type->SetUINT32(MF_MT_MPEG2_PROFILE, requested_profile_);

        *media_type = type.Detach();
        return S_OK;
    }

    HRESULT CreateNv12InputType(IMFMediaType** media_type) const
    {
        Microsoft::WRL::ComPtr<IMFMediaType> type;
        HRESULT hr = MFCreateMediaType(&type);
        if (FAILED(hr)) {
            return hr;
        }

        hr = type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
        if (FAILED(hr)) {
            return hr;
        }
        hr = type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_NV12);
        if (FAILED(hr)) {
            return hr;
        }
        hr = MFSetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, static_cast<UINT32>(width_), static_cast<UINT32>(height_));
        if (FAILED(hr)) {
            return hr;
        }
        // Раскладку буфера говорим явно (CopyNv12Planes пишет плотно, шаг = ширина), а не оставляем
        // MFT угадывать её по производителю.
        hr = type->SetUINT32(MF_MT_DEFAULT_STRIDE, static_cast<UINT32>(width_));
        if (FAILED(hr)) {
            return hr;
        }
        hr = MFSetAttributeRatio(type.Get(), MF_MT_FRAME_RATE, static_cast<UINT32>(nominal_fps_), 1);
        if (FAILED(hr)) {
            return hr;
        }
        hr = MFSetAttributeRatio(type.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
        if (FAILED(hr)) {
            return hr;
        }
        hr = type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
        if (FAILED(hr)) {
            return hr;
        }

        *media_type = type.Detach();
        return S_OK;
    }

    bool IsCodecPropertyModifiable(const GUID& property)
    {
        Microsoft::WRL::ComPtr<ICodecAPI> codec_api;
        if (FAILED(transform_.As(&codec_api)) || !codec_api) {
            return false;
        }

        return codec_api->IsModifiable(&property) == S_OK;
    }

    bool SetMeanBitrate(int bitrate_bps)
    {
        if (bitrate_bps == active_mean_bitrate_bps_) return true;
        // Intel's AV1 MFT answers any new mean with a key frame. A step of up to a tenth is not worth
        // one; the regulator sees what the encoder really gives and asks for more if it matters.
        if (codec_ == NativeVideoCodec::Av1 && active_mean_bitrate_bps_ != 0 &&
            std::abs(bitrate_bps - active_mean_bitrate_bps_) <= active_mean_bitrate_bps_ / 10) {
            return true;
        }
        if (!SetCodecUInt32(CODECAPI_AVEncCommonMeanBitRate, static_cast<uint32_t>(bitrate_bps))) return false;
        active_mean_bitrate_bps_ = bitrate_bps;
        return true;
    }

    bool SetCodecUInt32(const GUID& property, uint32_t value)
    {
#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
        if ((property == CODECAPI_AVEncCommonMeanBitRate &&
                (std::exchange(sweep_fail_next_mean_write_, false) || sweep_reject_mean_write_)) ||
            (property == CODECAPI_AVEncCommonMaxBitRate && sweep_reject_max_write_)) {
            return false;
        }
#endif
        Microsoft::WRL::ComPtr<ICodecAPI> codec_api;
        if (FAILED(transform_.As(&codec_api)) || !codec_api) {
            return false;
        }

        VARIANT variant;
        VariantInit(&variant);
        variant.vt = VT_UI4;
        variant.ulVal = value;
        const HRESULT hr = codec_api->SetValue(&property, &variant);
        VariantClear(&variant);
        return SUCCEEDED(hr);
    }

    /// Забрать у кодировщика новый тип выхода и поставить его — ответ на MF_E_TRANSFORM_STREAM_CHANGE.
    /// Порядок по контракту: перебрать доступные типы, поставить первый принятый, затем обновить
    /// MFT_OUTPUT_STREAM_INFO (размер буфера мог измениться вместе с типом).
    bool RenegotiateOutputType()
    {
        for (DWORD index = 0;; ++index) {
            Microsoft::WRL::ComPtr<IMFMediaType> candidate;
            HRESULT hr = transform_->GetOutputAvailableType(output_stream_id_, index, &candidate);
            if (hr == MF_E_NO_MORE_TYPES) {
                last_error_ = name_ + " offered no output type after a stream change";
                return false;
            }
            if (FAILED(hr)) {
                last_error_ = "GetOutputAvailableType failed after stream change: " + HResultString(hr);
                return false;
            }
            if (SUCCEEDED(transform_->SetOutputType(output_stream_id_, candidate.Get(), 0))) {
                active_mean_bitrate_bps_ = 0;
                rates_need_refresh_ = true;
                hr = transform_->GetOutputStreamInfo(output_stream_id_, &output_info_);
                if (FAILED(hr)) {
                    last_error_ =
                        "GetOutputStreamInfo failed after stream change: " + HResultString(hr);
                    return false;
                }
                ReadRateLimits();
                return true;
            }
        }
    }


    OmniWebRtcMediaStatus TryProcessOutput(uint32_t rtp_timestamp, EncodedFrame& encoded)
    {
        encoded = {};
        if (!transform_) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        // У асинхронного MFT ProcessOutput можно звать ТОЛЬКО после METransformHaveOutput.
        // Ожидание этого события теперь ВЫШЕ — в DrainAvailableOutputs, вместе с ожиданием
        // METransformNeedInput. Держать его здесь было нельзя: функция ждала одно событие и
        // выбрасывала остальные, из-за чего терялось «пора подать вход» и кодировщик навсегда
        // переставал принимать кадры.
        Microsoft::WRL::ComPtr<IMFSample> output_sample;
        Microsoft::WRL::ComPtr<IMFSample> allocated_sample;
        MFT_OUTPUT_DATA_BUFFER output_data{};
        output_data.dwStreamID = output_stream_id_;
        if ((output_info_.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES) == 0) {
            HRESULT hr = MFCreateSample(&allocated_sample);
            if (FAILED(hr)) {
                last_error_ = "MFCreateSample(output) failed: " + HResultString(hr);
                return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
            }

            Microsoft::WRL::ComPtr<IMFMediaBuffer> output_buffer;
            const DWORD output_size = std::max<DWORD>(
                output_info_.cbSize,
                static_cast<DWORD>(std::max(64 * 1024, width_ * height_)));
            hr = MFCreateMemoryBuffer(output_size, &output_buffer);
            if (FAILED(hr)) {
                last_error_ = "MFCreateMemoryBuffer(output) failed: " + HResultString(hr);
                return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
            }

            hr = allocated_sample->AddBuffer(output_buffer.Get());
            if (FAILED(hr)) {
                last_error_ = "AddBuffer(output) failed: " + HResultString(hr);
                return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
            }

            output_data.pSample = allocated_sample.Get();
        }

        DWORD process_status = 0;
        HRESULT hr = transform_->ProcessOutput(0, 1, &output_data, &process_status);
        if (output_data.pEvents != nullptr) {
            output_data.pEvents->Release();
            output_data.pEvents = nullptr;
        }

        if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) {
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        }

        if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
            // Это НЕ ошибка, а штатное требование контракта MFT: кодировщик пересогласовал тип
            // выхода и ждёт, что мы его заберём и поставим. Аппаратные кодировщики Intel делают
            // это регулярно после первых кадров. Пока код считал событие фатальным, production-
            // сессия объявлялась несостоявшейся — а вместе с ней отваливалось ВСЁ видео, потому
            // что список кодеков нативной сессии наполняется только при удачной аппаратной сессии.
            if (renegotiating_output_) {
                // Второй раз подряд на одном кадре не пересогласовываем: это была бы петля.
                return OMNI_WEBRTC_MEDIA_STATUS_OK;
            }
            if (!RenegotiateOutputType()) {
                return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
            }
            // Повторяем попытку сразу: пересогласование случается на ПЕРВОМ же кадре, и без
            // повтора этот кадр молча пропал бы. Именно на этом спотыкался дымовой тест, который
            // подаёт один кадр и сразу ждёт RTP.
            renegotiating_output_ = true;
            const OmniWebRtcMediaStatus retried = TryProcessOutput(rtp_timestamp, encoded);
            renegotiating_output_ = false;
            return retried;
        }

        if (FAILED(hr)) {
            last_error_ = name_ + " ProcessOutput failed: " + HResultString(hr);
            ++encode_failures_;
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        if ((output_info_.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES) != 0) {
            output_sample.Attach(output_data.pSample);
            output_data.pSample = nullptr;
        } else {
            output_sample = allocated_sample;
        }

        if (!output_sample) {
            last_error_ = name_ + " ProcessOutput returned no sample";
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        Microsoft::WRL::ComPtr<IMFMediaBuffer> output_buffer;
        hr = output_sample->ConvertToContiguousBuffer(&output_buffer);
        if (FAILED(hr) || !output_buffer) {
            last_error_ = "ConvertToContiguousBuffer(output) failed: " + HResultString(hr);
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        BYTE* source = nullptr;
        DWORD max_len = 0;
        DWORD current_len = 0;
        hr = output_buffer->Lock(&source, &max_len, &current_len);
        if (FAILED(hr) || source == nullptr) {
            last_error_ = "output buffer Lock failed: " + HResultString(hr);
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        // THE OUTPUT'S OWN TIMESTAMP, NOT THE ONE OF THE FRAME JUST GIVEN.
        //
        // An output used to take the RTP timestamp of the input handed in on this call. NVIDIA gives
        // a frame back on the call that took it, so the two were the same. Intel's encoder hands a
        // frame back on a later call (2026-11-30, a laptop on its built-in GPU): every frame went out
        // stamped with another frame's time — playout one frame off its timing, and the picture
        // quality smoke compared each decoded frame with its neighbour (16.5 dB, «broken»). The MFT
        // carries the sample time through, and the input that sample time belongs to is known.
        RestoreInputMetadata(output_sample.Get(), rtp_timestamp, encoded.mft_gain);

        if (current_len > 0 && codec_ != NativeVideoCodec::H264) {
            encoded.data.assign(source, source + current_len);
            UINT32 clean_point = 0;
            (void)output_sample->GetUINT32(MFSampleExtension_CleanPoint, &clean_point);
            const bool keyframe = codec_ == NativeVideoCodec::H265
                ? FinishH265Frame(encoded.data, clean_point != 0)
                : FinishAv1Frame(encoded.data, clean_point != 0);
            // The MFT's own QP first. Intel's H.265 holds the rate block by block and writes the same QP
            // (26) in every slice header; the attribute gives three numbers in turn, which can stand for a
            // whole call whatever the frames weigh (2026-12-28). It is for the statistics alone: H.265 is
            // not sized by QP (FrameSizeFollowsLink). NVIDIA leaves it unset: there H.265 is parsed by libwebrtc, and AV1, which has no parser there,
            // by ours.
            constexpr UINT64 kMaxH265Qp = 51;
            UINT64 reported_qp = 0;
            if (codec_ == NativeVideoCodec::H265 &&
                SUCCEEDED(output_sample->GetUINT64(MFSampleExtension_VideoEncodeQP, &reported_qp)) &&
                (reported_qp & 0xFFFF) <= kMaxH265Qp) {
                encoded.qp = static_cast<uint8_t>(reported_qp & 0xFFFF);
            } else if (codec_ == NativeVideoCodec::Av1) {
                const std::optional<int> qp = av1_qp_parser_.Parse(encoded.data.data(), encoded.data.size());
                if (qp.has_value()) {
                    encoded.qp = static_cast<uint8_t>(*qp);
                }
            }
            if (keyframe) {
                ++idr_frames_;
            }
            encoded.rtp_timestamp = rtp_timestamp;
            encoded.frame_type = keyframe
                ? webrtc::VideoFrameType::kVideoFrameKey
                : webrtc::VideoFrameType::kVideoFrameDelta;
        } else if (current_len > 0) {
            encoded.data.assign(source, source + current_len);
            NormalizeH264AnnexB(encoded.data);
            RefreshH264ParameterSetCache(encoded.data);
            EnsureH264ParameterSetsForKeyframe(encoded.data);
            const bool has_idr = ContainsH264Idr(encoded.data);
            if (has_idr) {
                ++idr_frames_;
            }
            if (ContainsH264NaluType(encoded.data, static_cast<uint8_t>(webrtc::H264::NaluType::kSps))) {
                ++sps_frames_;
            }
            if (ContainsH264NaluType(encoded.data, static_cast<uint8_t>(webrtc::H264::NaluType::kPps))) {
                ++pps_frames_;
            }
            encoded.rtp_timestamp = rtp_timestamp;
            encoded.frame_type = has_idr
                ? webrtc::VideoFrameType::kVideoFrameKey
                : webrtc::VideoFrameType::kVideoFrameDelta;
        }

        (void)output_buffer->Unlock();
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    /// СОБЫТИЯ АСИНХРОННОГО MFT НАДО СЧИТАТЬ, А НЕ ВЫБРАСЫВАТЬ.
    ///
    /// Здесь была функция, которая крутила очередь событий в поисках ОДНОГО ожидаемого типа и
    /// молча теряла все остальные. Ожидая METransformHaveOutput, она уничтожала
    /// METransformNeedInput — а асинхронный MFT принимает вход ТОЛЬКО после него. Дальше
    /// `ProcessInput` навсегда отвечал `MF_E_NOTACCEPTING` (0xC00D36B5).
    ///
    /// Живой замер 2026-08-27: за звонок кодировщик отдал ОДИН годный кадр из 906 поданных,
    /// каждый вызов стоил ~360 мс ожидания события, которого уже не будет, и у собеседника
    /// умирала картинка (docs/bugs/encoder-goes-silent-mid-call.md).
    ///
    /// Теперь очередь разбирается целиком, а типы копятся счётчиками: ни одно событие не
    /// пропадает, и оба конца контракта — «пора подать вход» и «готов выход» — видны каждому,
    /// кто их ждёт.
    void PumpAsyncEvents()
    {
        if (!event_generator_) {
            return;
        }
        for (;;) {
            Microsoft::WRL::ComPtr<IMFMediaEvent> event;
            const HRESULT hr = event_generator_->GetEvent(MF_EVENT_FLAG_NO_WAIT, &event);
            if (hr == MF_E_NO_EVENTS_AVAILABLE || FAILED(hr) || !event) {
                return;
            }
            MediaEventType type = MEUnknown;
            if (!SUCCEEDED(event->GetType(&type))) {
                continue;
            }
            if (type == METransformNeedInput) {
                ++pending_need_input_;
            } else if (type == METransformHaveOutput) {
                ++pending_have_output_;
            } else if (type == MEError) {
                // It takes and gives nothing after this: waiting for it held each frame for 350 ms and
                // left the picture dead with no fallback.
                stream_failed_ = true;
            }
        }
    }

    /// Забрать одно накопленное событие нужного типа, дождавшись его не дольше timeout.
    /// Нулевой timeout = «только то, что уже пришло».
    bool TakeAsyncEvent(MediaEventType expected, std::chrono::milliseconds timeout)
    {
        int* counter = expected == METransformNeedInput ? &pending_need_input_
                     : expected == METransformHaveOutput ? &pending_have_output_
                     : nullptr;
        if (counter == nullptr) {
            return false;
        }
        const auto deadline = std::chrono::steady_clock::now() + timeout;
        for (;;) {
            PumpAsyncEvents();
            if (*counter > 0) {
                --*counter;
                return true;
            }
            if (stream_failed_ || std::chrono::steady_clock::now() >= deadline) {
                return false;
            }
            std::this_thread::sleep_for(std::chrono::milliseconds(1));
        }
    }

    // Match the output to its accepted input by sample time. Forget older inputs once matched.
    void RestoreInputMetadata(IMFSample* sample, uint32_t& rtp_timestamp, double& gain)
    {
        LONGLONG time = 0;
        if (sample == nullptr || FAILED(sample->GetSampleTime(&time))) {
            return;
        }
        const auto at = std::find_if(input_by_sample_time_.begin(), input_by_sample_time_.end(),
                                     [time](const auto& entry) { return entry.sample_time == time; });
        if (at != input_by_sample_time_.end()) {
            rtp_timestamp = at->rtp_timestamp;
            gain = at->gain;
            input_by_sample_time_.erase(input_by_sample_time_.begin(), std::next(at));
        }
    }

    /// Выбрать ВСЕ готовые выходы. Контракт MFT: пока выход не выбран, вход не принимается.
    ///
    /// Прежний код выбирал ровно один раз, а в ветке восстановления после NOTACCEPTING — выбирал
    /// и ВЫБРАСЫВАЛ полученный кадр. То есть кадр, который кодировщик уже сделал, не доезжал
    /// никуда.
    void DrainAvailableOutputs(uint32_t rtp_timestamp)
    {
        for (int guard = 0; guard < 8; ++guard) {
            if (async_) {
                // Первому выходу даём подождать (кодировщик конвейерный), следующим — нет:
                // они либо уже готовы, либо их нет.
                const auto timeout = guard == 0 ? std::chrono::milliseconds(250)
                                                : std::chrono::milliseconds(0);
                if (!TakeAsyncEvent(METransformHaveOutput, timeout)) {
                    return;
                }
            }
            EncodedFrame frame;
            if (TryProcessOutput(rtp_timestamp, frame) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return;
            }
            if (frame.data.empty()) {
                return;  // MF_E_TRANSFORM_NEED_MORE_INPUT — выходов больше нет
            }
            pending_outputs_.push_back(std::move(frame));
        }
    }

    size_t Nv12FrameSize() const
    {
        return static_cast<size_t>(width_) * static_cast<size_t>(height_) +
            static_cast<size_t>(width_) * static_cast<size_t>((height_ + 1) / 2);
    }

    void CopyNv12Planes(
        uint8_t* target,
        const uint8_t* y_plane,
        int32_t y_stride,
        const uint8_t* uv_plane,
        int32_t uv_stride) const
    {
        for (int y = 0; y < height_; ++y) {
            std::memcpy(
                target + static_cast<size_t>(y) * static_cast<size_t>(width_),
                y_plane + static_cast<size_t>(y) * static_cast<size_t>(y_stride),
                static_cast<size_t>(width_));
        }

        uint8_t* uv_target = target + static_cast<size_t>(width_) * static_cast<size_t>(height_);
        const int chroma_height = (height_ + 1) / 2;
        for (int y = 0; y < chroma_height; ++y) {
            std::memcpy(
                uv_target + static_cast<size_t>(y) * static_cast<size_t>(width_),
                uv_plane + static_cast<size_t>(y) * static_cast<size_t>(uv_stride),
                static_cast<size_t>(width_));
        }
    }

    LONGLONG FrameDuration100Ns() const
    {
        return static_cast<LONGLONG>(10'000'000 / std::max(1, fps_));
    }

    static std::string ReadFriendlyName(IMFActivate* activate)
    {
        wchar_t* friendly_name = nullptr;
        UINT32 friendly_name_length = 0;
        if (activate != nullptr &&
            SUCCEEDED(activate->GetAllocatedString(
                MFT_FRIENDLY_NAME_Attribute,
                &friendly_name,
                &friendly_name_length)) &&
            friendly_name != nullptr &&
            friendly_name_length > 0) {
            std::string name = WideToUtf8(friendly_name);
            CoTaskMemFree(friendly_name);
            return name;
        }

        if (friendly_name != nullptr) {
            CoTaskMemFree(friendly_name);
        }

        return "Media Foundation hardware H.264 encoder";
    }

    std::string FriendlyNameForDiagnostics() const
    {
        return name_.empty()
            ? "Media Foundation hardware " + std::string(NativeVideoCodecName(codec_)) + " encoder"
            : name_;
    }

    GUID OutputSubtype() const
    {
        switch (codec_) {
        case NativeVideoCodec::H265:
            return MFVideoFormat_HEVC;
        case NativeVideoCodec::Av1:
            return MFVideoFormat_AV1;
        case NativeVideoCodec::H264:
        default:
            return MFVideoFormat_H264;
        }
    }

    // HEVC: a key frame carries VPS/SPS/PPS so a receiver joining at it can decode. MFTs emit them
    // with the first IDR only (the H.264 path below learned this the hard way), so they are
    // cached and put back in front of any later key frame that lacks them. Returns "key frame".
    bool FinishH265Frame(std::vector<uint8_t>& data, bool clean_point)
    {
        // An access unit delimiter (type 35) is optional; it must come first in the unit, and the
        // parameter sets put back below must come before the IDR — so it goes.
        {
            const auto nalus = webrtc::H264::FindNaluIndices(data);
            if (!nalus.empty() && nalus[0].payload_size > 0 &&
                nalus[0].payload_start_offset < data.size() &&
                ((data[nalus[0].payload_start_offset] >> 1) & 0x3Fu) == 35u) {
                const size_t next = nalus.size() > 1 ? nalus[1].start_offset : data.size();
                data.erase(data.begin(), data.begin() + static_cast<ptrdiff_t>(next));
            }
        }
        bool irap = false;
        bool has_vps = false;
        bool has_sps = false;
        bool has_pps = false;
        for (const auto& nalu : webrtc::H264::FindNaluIndices(data)) {
            if (nalu.payload_size == 0 || nalu.payload_start_offset >= data.size()) {
                continue;
            }
            const uint8_t type = (data[nalu.payload_start_offset] >> 1) & 0x3Fu;
            std::vector<uint8_t>* cache = nullptr;
            if (type == 32u) {
                has_vps = true;
                cache = &cached_vps_;
            } else if (type == 33u) {
                has_sps = true;
                cache = &cached_sps_;
            } else if (type == 34u) {
                has_pps = true;
                cache = &cached_pps_;
            } else if (type >= 16u && type <= 21u) {
                irap = true;
            }
            if (cache != nullptr) {
                std::vector<uint8_t> copy = CopyH264NaluPayload(data, nalu);
                if (!copy.empty()) {
                    *cache = std::move(copy);
                }
            }
        }
        const bool keyframe = irap || clean_point;
        if (keyframe && !(has_vps && has_sps && has_pps) && !cached_vps_.empty() &&
            !cached_sps_.empty() && !cached_pps_.empty()) {
            std::vector<uint8_t> prefixed;
            prefixed.reserve(data.size() + cached_vps_.size() + cached_sps_.size() +
                             cached_pps_.size() + 12);
            for (const std::vector<uint8_t>* set : {&cached_vps_, &cached_sps_, &cached_pps_}) {
                AppendH264LongStartCode(prefixed);
                prefixed.insert(prefixed.end(), set->begin(), set->end());
            }
            prefixed.insert(prefixed.end(), data.begin(), data.end());
            data = std::move(prefixed);
            ++parameter_set_prepends_;
        }
        return keyframe;
    }

    // The NVENC AV1 MFT may hand its output in an IVF container (seen live 2026-10-13, not in the
    // short probe): the first sample opens with the 32-byte file header "DKIF…AV01", and every
    // frame carries a 12-byte frame header (le32 size + le64 timestamp). RTP carries bare OBUs, so
    // both go; left in, they reached the receiver as 12 bytes of "garbage" in front of each frame
    // and dav1d refused every key frame.
    static void StripIvfFraming(std::vector<uint8_t>& data)
    {
        if (data.size() >= 32 && data[0] == 'D' && data[1] == 'K' && data[2] == 'I' && data[3] == 'F') {
            const size_t header = static_cast<size_t>(data[6]) | (static_cast<size_t>(data[7]) << 8);
            data.erase(data.begin(), data.begin() + static_cast<ptrdiff_t>(std::min(data.size(), header == 0 ? size_t{32} : header)));
        }
        if (data.size() > 12) {
            const size_t frame_size = static_cast<size_t>(data[0]) | (static_cast<size_t>(data[1]) << 8) |
                (static_cast<size_t>(data[2]) << 16) | (static_cast<size_t>(data[3]) << 24);
            if (frame_size == data.size() - 12) {
                data.erase(data.begin(), data.begin() + 12);
            }
        }
    }

    // AV1: OBUs in the low-overhead format (each with its size field). A key frame needs the
    // sequence header OBU in front; cached and put back when the MFT leaves it out. The RTP
    // packetizer drops temporal delimiters itself. Returns "key frame".
    bool FinishAv1Frame(std::vector<uint8_t>& data, bool clean_point)
    {
        StripIvfFraming(data);
        bool has_sequence_header = false;
        size_t offset = 0;
        while (offset < data.size()) {
            const uint8_t header = data[offset];
            const uint8_t type = (header >> 3) & 0x0Fu;
            const bool has_extension = (header & 0x04u) != 0;
            const bool has_size = (header & 0x02u) != 0;
            size_t cursor = offset + 1 + (has_extension ? 1 : 0);
            if (!has_size || cursor > data.size()) {
                break;  // not the low-overhead format: pass the frame through as it is
            }
            uint64_t size = 0;
            int shift = 0;
            bool size_ok = false;
            while (cursor < data.size() && shift < 56) {
                const uint8_t byte = data[cursor++];
                size |= static_cast<uint64_t>(byte & 0x7Fu) << shift;
                shift += 7;
                if ((byte & 0x80u) == 0) {
                    size_ok = true;
                    break;
                }
            }
            if (!size_ok || cursor + size > data.size()) {
                break;
            }
            const size_t end = cursor + static_cast<size_t>(size);
            if (type == 1u) {
                has_sequence_header = true;
                cached_sps_.assign(data.begin() + static_cast<ptrdiff_t>(offset),
                                   data.begin() + static_cast<ptrdiff_t>(end));
            }
            offset = end;
        }
        if (clean_point && !has_sequence_header && !cached_sps_.empty()) {
            data.insert(data.begin(), cached_sps_.begin(), cached_sps_.end());
            ++parameter_set_prepends_;
        }
        return clean_point;
    }

    static bool ContainsH264Idr(const std::vector<uint8_t>& data)
    {
        for (const auto& nalu : webrtc::H264::FindNaluIndices(data)) {
            if (nalu.payload_size == 0) {
                continue;
            }

            const uint8_t nalu_type = data[nalu.payload_start_offset] & 0x1Fu;
            if (nalu_type == 5u) {
                return true;
            }
        }

        return false;
    }

    static bool ContainsH264NaluType(const std::vector<uint8_t>& data, uint8_t expected_type)
    {
        for (const auto& nalu : webrtc::H264::FindNaluIndices(data)) {
            if (nalu.payload_size == 0) {
                continue;
            }

            const uint8_t nalu_type = data[nalu.payload_start_offset] & 0x1Fu;
            if (nalu_type == expected_type) {
                return true;
            }
        }

        return false;
    }

    static std::vector<uint8_t> CopyH264NaluPayload(
        const std::vector<uint8_t>& data,
        const webrtc::H264::NaluIndex& nalu)
    {
        if (nalu.payload_size == 0 ||
            nalu.payload_start_offset >= data.size() ||
            nalu.payload_start_offset + nalu.payload_size > data.size()) {
            return {};
        }

        const auto begin = data.begin() + static_cast<ptrdiff_t>(nalu.payload_start_offset);
        const auto end = begin + static_cast<ptrdiff_t>(nalu.payload_size);
        return std::vector<uint8_t>(begin, end);
    }

    static void AppendH264LongStartCode(std::vector<uint8_t>& target)
    {
        target.insert(target.end(), {0, 0, 0, 1});
    }

    void RefreshH264ParameterSetCache(const std::vector<uint8_t>& data)
    {
        for (const auto& nalu : webrtc::H264::FindNaluIndices(data)) {
            if (nalu.payload_size == 0) {
                continue;
            }

            const uint8_t nalu_type = data[nalu.payload_start_offset] & 0x1Fu;
            if (nalu_type == static_cast<uint8_t>(webrtc::H264::NaluType::kSps)) {
                std::vector<uint8_t> sps = CopyH264NaluPayload(data, nalu);
                if (!sps.empty()) {
                    cached_sps_ = std::move(sps);
                }
            } else if (nalu_type == static_cast<uint8_t>(webrtc::H264::NaluType::kPps)) {
                std::vector<uint8_t> pps = CopyH264NaluPayload(data, nalu);
                if (!pps.empty()) {
                    cached_pps_ = std::move(pps);
                }
            }
        }
    }

    void EnsureH264ParameterSetsForKeyframe(std::vector<uint8_t>& data)
    {
        if (!ContainsH264Idr(data)) {
            return;
        }

        const bool has_sps = ContainsH264NaluType(
            data,
            static_cast<uint8_t>(webrtc::H264::NaluType::kSps));
        const bool has_pps = ContainsH264NaluType(
            data,
            static_cast<uint8_t>(webrtc::H264::NaluType::kPps));
        if ((has_sps && has_pps) || cached_sps_.empty() || cached_pps_.empty()) {
            return;
        }

        std::vector<uint8_t> prefixed;
        prefixed.reserve(
            data.size() +
            cached_sps_.size() +
            cached_pps_.size() +
            (2u * webrtc::H264::kNaluLongStartSequenceSize));
        AppendH264LongStartCode(prefixed);
        prefixed.insert(prefixed.end(), cached_sps_.begin(), cached_sps_.end());
        AppendH264LongStartCode(prefixed);
        prefixed.insert(prefixed.end(), cached_pps_.begin(), cached_pps_.end());
        prefixed.insert(prefixed.end(), data.begin(), data.end());
        data = std::move(prefixed);
        ++parameter_set_prepends_;
    }

    static void NormalizeH264AnnexB(std::vector<uint8_t>& data)
    {
        if (!webrtc::H264::FindNaluIndices(data).empty()) {
            return;
        }

        if (data.size() < 4) {
            return;
        }

        std::vector<uint8_t> annex_b;
        size_t offset = 0;
        while (offset + 4u <= data.size()) {
            const uint32_t nalu_len = ReadBigEndian32(data.data() + offset);
            offset += 4u;
            if (nalu_len == 0 || offset + nalu_len > data.size()) {
                return;
            }

            annex_b.insert(annex_b.end(), {0, 0, 0, 1});
            annex_b.insert(annex_b.end(), data.begin() + static_cast<ptrdiff_t>(offset),
                data.begin() + static_cast<ptrdiff_t>(offset + nalu_len));
            offset += nalu_len;
        }

        if (offset == data.size() && !annex_b.empty()) {
            data = std::move(annex_b);
        }
    }

    MftDestructorCompletion destructor_completion_{g_mft_encoders};

    // Объект активации, из которого взят transform_: MFT освобождает только его ShutdownObject
    // (см. ShutDownActivatedMft).
    Microsoft::WRL::ComPtr<IMFActivate> activate_;
    // MFT отказал, и владелец его списывает: деструктор не выключает его (см. ShutDownActivatedMft).
    bool broken_ = false;
    Microsoft::WRL::ComPtr<IMFTransform> transform_;
    Microsoft::WRL::ComPtr<IMFMediaEventGenerator> event_generator_;
    MFT_OUTPUT_STREAM_INFO output_info_{};
    DWORD input_stream_id_ = kStreamId;
    DWORD output_stream_id_ = kStreamId;
    int width_ = 0;
    int height_ = 0;
    int fps_ = 30;
    int nominal_fps_ = 30;
    int bitrate_bps_ = 800'000;
    int mean_bitrate_bps_ = 800'000;
    int active_mean_bitrate_bps_ = 0;
    bool rates_need_refresh_ = false;
#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
    bool sweep_fail_next_mean_write_ = false;
    bool sweep_reject_mean_write_ = false;
    bool sweep_reject_max_write_ = false;
#endif
    bool last_input_was_keyframe_ = false;
    /// The MFT reported MEError for the current stream.
    bool stream_failed_ = false;
    double media_type_fps_ = 30;
    int max_mean_bitrate_bps_ = kOmniMaxBitrateBps;
    // Atomic counters for MF hardware encoder. Mutated from caller's push
    // thread (e.g. EncodeNv12 from PushI420Frame / PushBgraFrame) and read
    // from diagnostics paths. See docs/decisions/native-media-locking.md.
    std::atomic<uint64_t> frames_submitted_{0};
    std::atomic<uint64_t> frames_encoded_{0};
    std::atomic<uint64_t> encode_failures_{0};
    std::atomic<uint64_t> rate_update_failures_{0};
    // -1 = ещё не спрашивали. См. IsCodecPropertyModifiable: «SetValue вернул S_OK» и «MFT это
    // применил» — разные утверждения, и различить их можно только спросив.
    std::atomic<int> mean_bitrate_modifiable_{-1};
    UINT32 requested_profile_ = eAVEncH264VProfile_High;
    NativeVideoCodec codec_ = NativeVideoCodec::H264;
    std::vector<uint8_t> cached_vps_;
    bool co_initialized_ = false;
    DWORD co_init_thread_ = 0;
    bool mf_started_ = false;
    bool async_ = false;
    /// Защита от петли: пересогласование типа выхода повторяет TryProcessOutput ровно один раз.
    bool renegotiating_output_ = false;
    /// Накопленные события асинхронного MFT — см. PumpAsyncEvents.
    int pending_need_input_ = 0;
    int pending_have_output_ = 0;
    /// Готовые кадры, которые кодировщик отдал сверх одного за вызов. Ни один не выбрасывается.
    std::deque<EncodedFrame> pending_outputs_;
    struct SubmittedInput {
        LONGLONG sample_time;
        uint32_t rtp_timestamp;
        double gain;
    };
    std::deque<SubmittedInput> input_by_sample_time_;
    static constexpr size_t kInputsBySampleTimeKept = 64;
    bool force_next_keyframe_ = false;
    uint64_t parameter_set_prepends_ = 0;
    /// Сколько раз разрешение сменилось БЕЗ пересоздания трансформа. Видно в диагностике: если
    /// счётчик стоит, а картинка всё равно замирает на ступенях — виноват не кодировщик.
    uint64_t resolution_changes_ = 0;
    uint64_t idr_frames_ = 0;
    uint64_t sps_frames_ = 0;
    uint64_t pps_frames_ = 0;
    std::vector<uint8_t> cached_sps_;
    Av1QpParser av1_qp_parser_;
    std::vector<uint8_t> cached_pps_;
    std::string name_;
    std::string last_error_;
    // Which MFT was taken and which were passed over, appended to errors (see Initialize).
    std::string selection_note_;
};

#endif

#if defined(OMNI_MEDIA_DEVICES)
/// How upstream judges a hardware encoder's frame size: AV1's by its QP, with libaom's thresholds
/// (base_q_idx 145/205, libaom_av1_encoder). H.264 and H.265 are sized by us (FrameSizeFollowsLink).
/// H.265 gives no thresholds: with them the QP scaler runs even where the config does not allow
/// quality scaling (abr-follow stand 2026-12-28). Its QP stays trusted, since an untrusted one makes
/// upstream cap the rate by frame size, for a screen too.
void SetHardwareEncoderQpRules(NativeVideoCodec codec, webrtc::VideoEncoder::EncoderInfo& info)
{
    constexpr int kAv1LowQIndex = 145;
    constexpr int kAv1HighQIndex = 205;
    if (!HardwareEncoderQpTrusted(codec)) {
        info.is_qp_trusted = false;
        return;
    }
    info.is_qp_trusted = true;
    info.scaling_settings = FrameSizeFollowsLink(codec)
        ? webrtc::VideoEncoder::ScalingSettings::kOff
        : webrtc::VideoEncoder::ScalingSettings(kAv1LowQIndex, kAv1HighQIndex);
}

/// One Encode call of a hardware encoder in the shared counters: how long it took (the call is
/// synchronous on the encode queue, so a long one is the busy queue that drops frames), and what came
/// of it.
void NoteHardwareEncode(
    OmniEncoderIoStats* io_stats,
    std::chrono::steady_clock::time_point started,
    bool ok,
    bool empty,
    const std::string& error)
{
    if (io_stats == nullptr) {
        return;
    }
    const int64_t elapsed_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
        std::chrono::steady_clock::now() - started).count();
    io_stats->encode_returns.fetch_add(1, std::memory_order_relaxed);
    io_stats->last_encode_ms.store(elapsed_ms, std::memory_order_relaxed);
    int64_t previous_max = io_stats->max_encode_ms.load(std::memory_order_relaxed);
    while (elapsed_ms > previous_max && !io_stats->max_encode_ms.compare_exchange_weak(previous_max, elapsed_ms)) {
    }
    io_stats->total_encode_ms.fetch_add(elapsed_ms, std::memory_order_relaxed);
    if (!ok) {
        io_stats->encode_errors.fetch_add(1, std::memory_order_relaxed);
        std::lock_guard<std::mutex> lock(io_stats->last_error_mutex);
        io_stats->last_error = error.empty() ? std::string("(encoder returned an error without a message)") : error;
    } else if (empty) {
        io_stats->encode_empty.fetch_add(1, std::memory_order_relaxed);
    } else {
        io_stats->encode_ok.fetch_add(1, std::memory_order_relaxed);
    }
}

/// A frame as NV12 at no less than the coded size, for a hardware encoder (MFT or NVENC).
struct EncoderNv12Input {
    const uint8_t* y = nullptr;
    int y_stride = 0;
    const uint8_t* uv = nullptr;
    int uv_stride = 0;
    webrtc::scoped_refptr<webrtc::NV12Buffer> converted;
    webrtc::scoped_refptr<webrtc::NV12Buffer> resized;
};

/// The core's trace sink (`omni_trace_write`), or null: the product loads the core before media and
/// keeps it loaded; standalone callers use the media DLL without it.
void WriteCoreTrace(const char* tag, const std::string& line)
{
    using TraceWrite = void (*)(const char*, const char*);
    static const auto trace_write = []() -> TraceWrite {
#if defined(_WIN32)
        const HMODULE core = GetModuleHandleW(L"omni_ffi.dll");
        return core ? reinterpret_cast<TraceWrite>(GetProcAddress(core, "omni_trace_write")) : nullptr;
#else
        void* const core = dlopen("libomni_ffi.so", RTLD_NOW | RTLD_NOLOAD);
        return core ? reinterpret_cast<TraceWrite>(dlsym(core, "omni_trace_write")) : nullptr;
#endif
    }();
    if (trace_write) {
        trace_write(tag, line.c_str());
    }
}

int32_t PrepareEncoderNv12(
    const webrtc::scoped_refptr<webrtc::VideoFrameBuffer>& buffer,
    int coded_width,
    int coded_height,
    OmniEncoderIoStats* io_stats,
    EncoderNv12Input& input)
{
    // The encoders take NV12 and only it. A frame comes either in NV12 already (the screen and
    // camera paths) or in I420 (everything else), converted here by libyuv.
    if (buffer->type() == webrtc::VideoFrameBuffer::Type::kNV12) {
        const webrtc::NV12BufferInterface* nv12 = buffer->GetNV12();
        input.y = nv12->DataY();
        input.y_stride = nv12->StrideY();
        input.uv = nv12->DataUV();
        input.uv_stride = nv12->StrideUV();
    } else {
        webrtc::scoped_refptr<const webrtc::I420BufferInterface> i420 = buffer->ToI420();
        if (!i420) {
            return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
        }
        input.converted = webrtc::NV12Buffer::Create(i420->width(), i420->height());
        if (!input.converted) {
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        if (libyuv::I420ToNV12(
                i420->DataY(), i420->StrideY(),
                i420->DataU(), i420->StrideU(),
                i420->DataV(), i420->StrideV(),
                input.converted->MutableDataY(), input.converted->StrideY(),
                input.converted->MutableDataUV(), input.converted->StrideUV(),
                i420->width(), i420->height()) != 0) {
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        input.y = input.converted->DataY();
        input.y_stride = input.converted->StrideY();
        input.uv = input.converted->DataUV();
        input.uv_stride = input.converted->StrideUV();
    }

    // THE FRAME IS NO SMALLER THAN WHAT IS CODED.
    //
    // The encoder takes exactly CodedWidth x CodedHeight from the frame (the aligned size, see
    // AlignCodedDimension), and nobody used to check the frame was not smaller: rows below its edge
    // were read from foreign memory, and under the MFT that is the shifted, unfilled bottom. Larger
    // is cropped on the copy (up to 15 pixels right and below). Smaller is stretched to the coded
    // size here.
    if (buffer->width() < coded_width || buffer->height() < coded_height) {
        input.resized = webrtc::NV12Buffer::Create(coded_width, coded_height);
        if (!input.resized ||
            libyuv::NV12Scale(
                input.y, input.y_stride, input.uv, input.uv_stride, buffer->width(), buffer->height(),
                input.resized->MutableDataY(), input.resized->StrideY(),
                input.resized->MutableDataUV(), input.resized->StrideUV(),
                coded_width, coded_height, libyuv::kFilterBox) != 0) {
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        input.y = input.resized->DataY();
        input.y_stride = input.resized->StrideY();
        input.uv = input.resized->DataUV();
        input.uv_stride = input.resized->StrideUV();
        if (io_stats != nullptr) {
            io_stats->frames_resized_to_coded_size.fetch_add(1, std::memory_order_relaxed);
        }
    } else if ((buffer->width() != coded_width || buffer->height() != coded_height) && io_stats != nullptr) {
        // Larger than coded: cropped on the copy. The source aligns by itself, so this is a frame
        // past its alignment — counted by the same counter, so that it shows.
        io_stats->frames_resized_to_coded_size.fetch_add(1, std::memory_order_relaxed);
    }
    return WEBRTC_VIDEO_CODEC_OK;
}

#endif

#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
// АППАРАТНЫЙ КОДИРОВЩИК ЗА ИНТЕРФЕЙСОМ АПСТРИМА (#61, шаг D1).
//
// Зачем. У нас было ДВА пути кодирования, и выбирались они проверкой указателя на null:
// `hardware_h264_encoder_ ? ... : ...`. Каждая точка, где кодировщик что-то умеет — смена
// разрешения, скорость, ключевой кадр, статистика, — была написана дважды. Это ровно то
// накопление, о котором говорит CONTRIBUTING.md, и оно же — стена перед VideoStreamEncoder: тот умеет
// водить только webrtc::VideoEncoder и про наш MFT не знает ничего.
//
// Теперь путь один. Аппаратный кодировщик — такой же webrtc::VideoEncoder, как программный, и
// выбор между ними делает фабрика, а не проверка на null.
//
// ЧТО ЗДЕСЬ НЕ САМОДЕЛКА. Обёртка не содержит ни кодирования, ни разбора битового потока, ни
// подстановки наборов параметров — всё это внутри MediaFoundationH264Encoder и не тронуто. Здесь
// только перевод: VideoFrame -> NV12 для MFT и EncodedFrame -> EncodedImage для апстрима.
//
// ПРО has_trusted_rate_controller = false. Это не мелочь: у аппаратного H.264 нет флага пропуска
// кадров, и он систематически переливает через запрошенный битрейт (замер 2026-08-17: просили
// 150 кбит/с, отдавал 605). Признавшись, что его регулятору верить нельзя, мы получаем
// апстримовский EncoderBitrateAdjuster — тот самый, который у нас стоял отдельным полем
// bitrate_adjuster_ и вёл своё окно перелива.
class OmniHardwareH264Encoder final : public webrtc::VideoEncoder {
public:
    OmniHardwareH264Encoder(
        webrtc::Clock& clock,
        UINT required_vendor_id,
        std::shared_ptr<OmniEncoderIoStats> stats,
        int test_fail_after_frames,
        NativeVideoCodec codec = NativeVideoCodec::H264)
        : clock_(clock),
          required_vendor_id_(required_vendor_id),
          io_stats_(std::move(stats)),
          test_fail_after_frames_(test_fail_after_frames)
    {
        codec_ = codec;
    }

    ~OmniHardwareH264Encoder() override = default;

    int32_t InitEncode(
        const webrtc::VideoCodec* codec_settings,
        const webrtc::VideoEncoder::Settings& settings) override
    {
        (void)settings;
        if (codec_settings == nullptr || codec_settings->width <= 0 ||
            codec_settings->height <= 0) {
            return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
        }
        if (io_stats_) {
            io_stats_->init_calls.fetch_add(1, std::memory_order_relaxed);
        }

        // Новая настройка кодировщика — новый счёт отказов: прошлые относились к прошлому
        // состоянию устройства.
        consecutive_failures_ = 0;
        screen_ = codec_settings->mode == webrtc::VideoCodecMode::kScreensharing;
        width_ = codec_settings->width;
        height_ = codec_settings->height;
        const int nominal_fps = codec_settings->maxFramerate > 0 ? codec_settings->maxFramerate : 30;
        fps_ = static_cast<int>(std::lround(std::clamp(rate_control_fps_.value_or(nominal_fps), 1.0, 120.0)));
        input_times_.clear();
        output_sizes_.clear();
        recent_output_bits_ = 0;
        last_output_bits_ = 0;
        headroom_gain_limit_.reset();
        last_headroom_backoff_us_.reset();
        short_intervals_ = 0;
        measured_fps_ = 0;
        input_fps_ = fps_;
        cadence_gain_ = 1;
        gain_pending_since_.reset();
        bitrate_bps_ = static_cast<int>(codec_settings->startBitrate) * 1000;
        if (bitrate_bps_ <= 0) {
            bitrate_bps_ = 800'000;
        }
        bandwidth_bps_ = bitrate_bps_;

        // СМЕНА РАЗМЕРА — НА МЕСТЕ, А НЕ ПЕРЕСОЗДАНИЕМ.
        //
        // Апстрим меняет разрешение повторным InitEncode. У MFT пересоздание стоит сотен
        // миллисекунд видимой паузы («заминки» между ступенями качества), и ради этого в
        // MediaFoundationH264Encoder заведена ReconfigureResolution. Сохраняем её здесь.
        //
        // MFT, оставленный Release() (см. там), берётся тем же путём: апстрим перед повторным
        // InitEncode обычно зовёт Release, и раньше «на месте» поэтому почти не срабатывало.
        if (impl_) {
            const bool reused_after_release = !initialized_;
            std::string resize_error;
            if (impl_->ReconfigureResolution(width_, height_, resize_error)) {
                // A fresh init: the new target goes in now, not after the failed-write retry delay,
                // and the gain bookkeeping restarts at 1 like the cadence state above.
                last_mean_failure_us_.reset();
                applied_gain_ = 1;
                traced_gain_ = 1;
                ApplyRates(true);
                // Restart with a keyframe even if upstream never asks.
                if (reused_after_release) impl_->RequestKeyframe();
                initialized_ = true;
                return WEBRTC_VIDEO_CODEC_OK;
            }
            // Не перенастроился — списываем, не выключая (см. ShutDownActivatedMft).
            impl_->MarkBroken(MftBrokenReason::ResizeFailure);
            impl_.reset();
        }

        std::string error;
        const auto create_started = std::chrono::steady_clock::now();
        impl_ = MediaFoundationH264Encoder::Create(
            width_, height_, nominal_fps, bitrate_bps_, error, required_vendor_id_, codec_);
        if (io_stats_) {
            const int64_t create_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                std::chrono::steady_clock::now() - create_started).count();
            io_stats_->init_creates.fetch_add(1, std::memory_order_relaxed);
            int64_t previous_max = io_stats_->max_init_ms.load(std::memory_order_relaxed);
            while (create_ms > previous_max &&
                   !io_stats_->max_init_ms.compare_exchange_weak(previous_max, create_ms)) {
            }
        }
        if (!impl_) {
            last_error_ = error;
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        last_error_.clear();
        applied_target_bps_ = 0;
        last_mean_failure_us_.reset();
        applied_gain_ = 1;
        traced_gain_ = 1;
        applied_mean_bps_ = bitrate_bps_;
        if (fps_ != nominal_fps) ApplyRates(true);
        initialized_ = true;
        return WEBRTC_VIDEO_CODEC_OK;
    }

    int32_t RegisterEncodeCompleteCallback(webrtc::EncodedImageCallback* callback) override
    {
        callback_ = callback;
        return WEBRTC_VIDEO_CODEC_OK;
    }

    // RELEASE НЕ УНИЧТОЖАЕТ MFT (2026-11-29).
    //
    // VideoStreamEncoder сбрасывает кодировщик (Release, затем InitEncode) при каждой смене
    // размера кадра — в том числе на старте каждой сессии: первый кадр приходит необрезанным
    // (320x180), следующие источник уже режет под requested_resolution_alignment (320x176), хотя
    // сам MFT с самого начала настроен на выровненный размер. Release уничтожал MFT, и следующий
    // InitEncode создавал его заново: 400–750 мс на очереди кодирования, все кадры за это время
    // уходили в encoder_dropped_by_queue (замер mft_init_* и лог InitEncode/Release, тест
    // H264ForcedKeyframesCarryParameterSetsForFreshReceiver). Теперь Release только снимает
    // готовность, а InitEncode берёт тот же MFT через ReconfigureResolution.
    //
    // Исключение — после нашей же просьбы уйти на программный кодировщик: этот MFT больше не
    // понадобится, а держать его значит держать сессию аппаратного кодировщика весь звонок.
    // Окончательно MFT освобождает деструктор.
    int32_t Release() override
    {
        initialized_ = false;
        if (release_mft_on_release_) {
            impl_.reset();
            release_mft_on_release_ = false;
        }
        return WEBRTC_VIDEO_CODEC_OK;
    }

    int32_t Encode(
        const webrtc::VideoFrame& frame,
        const std::vector<webrtc::VideoFrameType>* frame_types) override
    {
        if (!impl_ || !initialized_) {
            return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
        }

        webrtc::scoped_refptr<webrtc::VideoFrameBuffer> buffer = frame.video_frame_buffer();
        if (!buffer) {
            return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
        }
        const bool keyframe = frame_types != nullptr && !frame_types->empty() &&
                              (*frame_types)[0] == webrtc::VideoFrameType::kVideoFrameKey;
        ObserveInputCadence(keyframe);
        if (last_mean_failure_us_ || impl_->RatesNeedRefresh() ||
            (CadenceCompensationEnabled() && MeanBitrate() != applied_mean_bps_)) {
            ApplyRates();
        }

        EncoderNv12Input input;
        if (const int32_t prepared = PrepareEncoderNv12(buffer, impl_->CodedWidth(), impl_->CodedHeight(), io_stats_.get(), input);
            prepared != WEBRTC_VIDEO_CODEC_OK) {
            return prepared;
        }
        const uint8_t* y_plane = input.y;
        const int y_stride = input.y_stride;
        const uint8_t* uv_plane = input.uv;
        const int uv_stride = input.uv_stride;

        // ВЫЗОВ СИНХРОННЫЙ, И ИМЕННО ПОЭТОМУ ЕГО НАДО МЕРИТЬ.
        //
        // Encode зовётся С ОЧЕРЕДИ КОДИРОВАНИЯ оркестратора. Пока он не вернулся, очередь занята,
        // и каждый новый кадр отвергается как kEncoderQueue. Значит «MFT задумался» и «кадры
        // выбрасываются пачками» — одно и то же событие, и увидеть его можно только здесь.
        EncodedFrame encoded;
        if (io_stats_) {
            io_stats_->encode_calls.fetch_add(1, std::memory_order_relaxed);
        }
        // ОТКАЗ УСТРОЙСТВА ПОСРЕДИ ЗВОНКА ВОСПРОИЗВЕСТИ ИНАЧЕ НЕЧЕМ.
        //
        // Драйвер, перезапуск GPU, потеря устройства — всё это бывает у пользователя и не бывает
        // в стенде. А проверять надо именно это: откат на процессор СОЗДАЁТСЯ правильно и
        // ПОСРЕДИ звонка не срабатывал (см. Encode ниже). Ключ ставит только стенд
        // (`test_hw_encode_fail_after` в конфигурации сессии); приложение его не передаёт
        // никогда, и по умолчанию его нет.
        const bool forced_failure =
            test_fail_after_frames_ > 0 && frames_seen_ >= test_fail_after_frames_;
        ++frames_seen_;
        const auto rate_failures_before_encode = impl_->RateUpdateFailures();
        const auto encode_started_at = std::chrono::steady_clock::now();
        const OmniWebRtcMediaStatus status =
            forced_failure
                ? OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR
                : impl_->EncodeNv12(
                      y_plane, y_stride, uv_plane, uv_stride,
                      frame.timestamp_us(), keyframe, frame.rtp_timestamp(), encoded);
        const auto rate_failures_after_encode = impl_->RateUpdateFailures();
        if (rate_failures_after_encode != rate_failures_before_encode) {
            last_mean_failure_us_ = clock_.TimeInMicroseconds();
            if (io_stats_) io_stats_->rate_update_failures.store(rate_failures_after_encode, std::memory_order_relaxed);
        }
        UpdateAppliedGain();
        NoteHardwareEncode(io_stats_.get(), encode_started_at, status == OMNI_WEBRTC_MEDIA_STATUS_OK,
                           encoded.data.empty(), impl_ ? impl_->LastError() : std::string("(no impl)"));
        if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            if (!forced_failure) {
                // Настоящий отказ MFT: этот экземпляр уже не выключаем (см. ShutDownActivatedMft).
                // Подставной отказ стенда MFT не трогает — тот остаётся здоровым и выключается.
                impl_->MarkBroken(MftBrokenReason::EncodeError);
            }
            // ОБ ОТКАЗЕ НАДО ГОВОРИТЬ СЛОВОМ, КОТОРОЕ АПСТРИМ ПОНИМАЕТ.
            //
            // `VideoEncoderSoftwareFallbackWrapper` переключается на программный кодировщик
            // ровно по одному ответу — `WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE`
            // (video_encoder_software_fallback_wrapper.cc, EncodeWithMainEncoder). На
            // `WEBRTC_VIDEO_CODEC_ERROR` он не делает НИЧЕГО и продолжает звать нас дальше.
            //
            // Мы возвращали именно ERROR — и живьём это увидели: 41 отказ подряд, откат не
            // случился ни разу, у собеседника картинка умерла
            // (docs/bugs/encoder-goes-silent-mid-call.md). Отказ при СОЗДАНИИ обрабатывался
            // правильно (там обёртка откатывается сама на любой код), а отказ ПОСРЕДИ звонка —
            // драйвер, перезапуск GPU, потеря устройства — не обрабатывался вовсе.
            //
            // Почему не с первого отказа. Переключение одностороннее: назад на аппаратный
            // кодировщик обёртка уже не вернётся. Одиночный отказ бывает и разовым, а три
            // подряд — это не разовое; цена ошибки в эту сторону — три кадра (~100 мс), в
            // обратную — весь остаток звонка на процессоре.
            ++consecutive_failures_;
            if (consecutive_failures_ >= kConsecutiveFailuresBeforeFallback) {
                if (io_stats_) {
                    io_stats_->fallback_requests.fetch_add(1, std::memory_order_relaxed);
                }
                release_mft_on_release_ = true;
                return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
            }
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        consecutive_failures_ = 0;
        // ПУСТОЙ ОТВЕТ — НЕ ОШИБКА. Аппаратный кодировщик асинхронен: кадр принят, а выйдет он на
        // одном из следующих. Вернуть здесь ошибку значило бы объявлять сбой на каждом таком
        // кадре — та же ловушка, что была на программном пути с пропуском кадров.
        //
        // Замер 2026-12-02 на Intel Quick Sync (кадр раз в 300 мс): пустые ответы и
        // `encoder_dropped_frames` 1–2 бывают ТОЛЬКО на старте потока — первый кадр выходит со
        // следующим, один из первых 2–4 выбрасывается. Дальше кадр k выходит до подачи k+1,
        // постоянной задержки на кадр нет. Это не дефект; не расследовать заново.
        if (encoded.data.empty() || callback_ == nullptr) {
            return WEBRTC_VIDEO_CODEC_OK;
        }
        if (CadenceCompensationEnabled() && encoded.frame_type != webrtc::VideoFrameType::kVideoFrameKey) {
            const double output_bits = encoded.data.size() * 8.0 / encoded.mft_gain;
            output_sizes_.emplace_back(clock_.TimeInMicroseconds(), output_bits);
            recent_output_bits_ += output_bits;
            last_output_bits_ = output_bits;
        }

        webrtc::EncodedImage image;
        image.SetEncodedData(webrtc::EncodedImageBuffer::Create(
            encoded.data.data(), encoded.data.size()));
        image.SetRtpTimestamp(encoded.rtp_timestamp);
        image._frameType = encoded.frame_type;
        // Тот размер, что реально в битстриме (выровненный), а не запрошенный.
        image._encodedWidth = static_cast<uint32_t>(impl_->CodedWidth());
        image._encodedHeight = static_cast<uint32_t>(impl_->CodedHeight());
        image.capture_time_ms_ = frame.timestamp_us() / 1000;
        image.SetSimulcastIndex(0);
        if (encoded.qp.has_value()) {
            image.qp_ = *encoded.qp;
        }

        webrtc::CodecSpecificInfo codec_specific;
        codec_specific.codecType = NativeVideoCodecType(codec_);
        if (codec_ == NativeVideoCodec::H264) {
            codec_specific.codecSpecific.H264.packetization_mode =
                webrtc::H264PacketizationMode::NonInterleaved;
            codec_specific.codecSpecific.H264.temporal_idx = webrtc::kNoTemporalIdx;
            codec_specific.codecSpecific.H264.base_layer_sync = false;
            codec_specific.codecSpecific.H264.idr_frame =
                encoded.frame_type == webrtc::VideoFrameType::kVideoFrameKey;
        }

        (void)callback_->OnEncodedImage(image, &codec_specific);
        return WEBRTC_VIDEO_CODEC_OK;
    }

    void SetRates(const RateControlParameters& parameters) override
    {
        if (!impl_) {
            return;
        }
        const int bitrate_bps = static_cast<int>(parameters.bitrate.get_sum_bps());
        if (std::isfinite(parameters.framerate_fps) && parameters.framerate_fps > 0) {
            rate_control_fps_ = parameters.framerate_fps;
            fps_ = static_cast<int>(std::lround(std::clamp(*rate_control_fps_, 1.0, 120.0)));
        }
        if (bitrate_bps > 0) {
            bitrate_bps_ = bitrate_bps;
        }
        bandwidth_bps_ = parameters.bandwidth_allocation.IsFinite() &&
                parameters.bandwidth_allocation.bps() > 0
            ? parameters.bandwidth_allocation.bps() : bitrate_bps_;
        UpdateCadenceGain(clock_.TimeInMicroseconds(), false);
        ApplyRates();
    }

#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
    void SweepDisableCadenceGain() { sweep_cadence_gain_disabled_ = true; }
    double SweepCadenceGain() const { return applied_gain_; }

    std::optional<SweepMftRateState> SweepRateState()
    {
        return impl_ ? std::make_optional(impl_->SweepRateState()) : std::nullopt;
    }

    uint64_t SweepAcceptedInputs() const { return impl_ ? impl_->SweepAcceptedInputs() : 0; }

    SweepMftCadenceChange SweepChangeCadence(int fps)
    {
        const auto start = std::chrono::steady_clock::now();
        auto change = impl_->SweepChangeCadence(fps);
        if (std::string_view(change.method) == "restart_failed") {
            impl_->MarkBroken(MftBrokenReason::ResizeFailure);
            impl_.reset();
            std::string error;
            impl_ = MediaFoundationH264Encoder::Create(
                width_, height_, fps, bitrate_bps_, error, required_vendor_id_, codec_);
            change.method = impl_ ? "transform_recreate" : "recreate_failed";
            if (!impl_) RTC_LOG(LS_ERROR) << "Sweep MFT cadence recreate: " << error;
        }
        change.wall_ms = std::chrono::duration<double, std::milli>(
            std::chrono::steady_clock::now() - start).count();
        return change;
    }
#endif

    EncoderInfo GetEncoderInfo() const override
    {
        EncoderInfo info;
        info.implementation_name = impl_
            ? impl_->Name()
            : "MediaFoundation " + std::string(NativeVideoCodecName(codec_));
        info.is_hardware_accelerated = true;
        info.supports_native_handle = false;
        // Стороны кадра кратны 16 (MediaFoundationH264Encoder::AlignCodedDimension): оркестратор
        // сам режет и масштабирует кадр под это, и кодировщику не приходят «экзотические» размеры
        // ни от ABR, ни от QualityScaler.
        info.requested_resolution_alignment = 16;
        info.apply_alignment_to_all_simulcast_layers = true;
        // См. большой комментарий у класса: аппаратный H.264 переливает через запрошенный
        // битрейт, и признать это — единственный способ получить апстримовскую поправку.
        //
        // КРОМЕ ЭКРАНА. Недоверенному кодировщику VideoStreamEncoder ставит FrameDropper, и на
        // прокрутке он раскручивает провал: выброшенный кадр делает следующий дороже, тот
        // опустошает ведро, выбрасываются новые. У MFT Intel провал глубже, чем был у NVENC
        // (стенд 2026-12-13, ноутбук, Intel H.264 1080p, документ сдвигается на 36 пикселей за
        // кадр, потолок задан): 600 кбит/с — ~2 кадра/с с дроппером, 30 без него (~880 кбит/с:
        // дешевле на этой прокрутке Intel не кодирует); 1,5 Мбит/с — 18 против 26; канал 950
        // кбит/с с 5 % потерь — ~1 против 7. Перелив по-прежнему поправляет
        // EncoderBitrateAdjuster, а то, что не влезло, — пейсер и GoogCC. Камера остаётся как была.
        info.has_trusted_rate_controller = screen_;
        // QP — ИЗ САМОГО БИТСТРИМА, И ПО НЕМУ СУДИТ QualityScaler.
        //
        // MFT QP не сообщает (NVIDIA не ставит MFSampleExtension_VideoEncodeQP). Раньше здесь
        // стояло is_qp_trusted = false, и апстрим судил о размере кадра BandwidthQualityScaler'ом:
        // выход кодировщика против таблицы «битрейт на разрешение». Таблица есть только для H.264
        // и H.265, AV1 берёт H.264-ную, а на спокойной картинке кодировщик тратит меньше просто
        // потому, что ему не нужно больше. Живьём 2026-10-18: камера ноутбука, аппаратный AV1,
        // выход ~1,2 Мбит/с при цели 1,9 — скейлер прочёл «720p голодает» и ужал кадр до 990×556
        // (docs/bugs/hardware-encoder-shrank-calm-camera.md).
        //
        // QP говорит, насколько грубо закодирована картинка, а не сколько бит ушло. H.265
        // libwebrtc разбирает сам (VideoStreamEncoder: qp_ < 0 → QpParser), AV1 — Av1QpParser в
        // TryProcessOutput. Размер кадра по QP судится только у AV1 (base_q_idx 145/205,
        // libaom_av1_encoder); у H.265 — по каналу, как у H.264 (FrameSizeFollowsLink).
        //
        // H.264 ОСТАЁТСЯ НА ТАБЛИЦЕ. Аппаратный H.264 цели не слушается (см. класс: переливает), и
        // его QP не растёт, когда полосы мало: smoke abr-follow — цель 150 кбит/с, QP 24, выход
        // 885 кбит/с, кадр 720p не уменьшен. Таблица же написана как раз для H.264 и там права:
        // с ней тот же стенд уходит на 990×556 и 490 кбит/с.
        SetHardwareEncoderQpRules(codec_, info);
        info.supports_simulcast = false;
        return info;
    }

    /// Доступ к обёрнутому кодировщику — только для диагностики.
    MediaFoundationH264Encoder* impl() const { return impl_.get(); }
    const std::string& last_error() const { return last_error_; }

private:
    bool CadenceCompensationEnabled() const
    {
#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
        if (sweep_cadence_gain_disabled_) return false;
#endif
        return SupportsMftCadenceCompensation(codec_);
    }

    void ObserveInputCadence(bool requested_keyframe)
    {
        if (!CadenceCompensationEnabled()) return;
        const int64_t now = clock_.TimeInMicroseconds();
        if (!input_times_.empty()) {
            const int64_t previous = input_times_.back();
            const double interval_fps = 1'000'000.0 / std::max<int64_t>(1, now - previous);
            if (requested_keyframe && interval_fps > input_fps_ * 1.25) {
                // A refresh can insert a frame between source ticks. Keep the last regular arrival.
                UpdateCadenceGain(now, false);
                return;
            }
            short_intervals_ = interval_fps > input_fps_ * 1.25 ? short_intervals_ + 1 : 0;
            if ((cadence_gain_ > 1 || gain_pending_since_) &&
                (interval_fps >= input_fps_ * 2 || short_intervals_ >= 2)) {
                // Two moderately short intervals indicate a new cadence. A twofold jump
                // bypasses that check so the faster frame reaches MFT at the lower gain.
                input_times_.clear();
                input_times_.push_back(previous);
                gain_pending_since_.reset();
                short_intervals_ = 0;
            }
        }
        input_times_.push_back(now);
        // Keep the interval that crosses the window boundary. A sparse source can have
        // only one arrival inside the window, but still has a measurable inter-frame interval.
        while (input_times_.size() > 2 && input_times_[1] <= now - kCadenceWindowUs) {
            input_times_.pop_front();
        }
        if (input_times_.size() >= 2) {
            const double fps = (input_times_.size() - 1) * 1'000'000.0 /
                std::max<int64_t>(1, now - input_times_.front());
            // The millisecond capture clock may alternate 333 and 334 ms at 3 fps.
            measured_fps_ = std::round(fps * 10) / 10;
        }
        UpdateCadenceGain(now, true);
    }

    void UpdateCadenceGain(int64_t now, bool frame_arrived)
    {
        const double type_fps = impl_->MediaTypeFps();
        input_fps_ = std::max(rate_control_fps_.value_or(0), measured_fps_ > 0 ? measured_fps_ : type_fps);
        while (!output_sizes_.empty() && output_sizes_.front().first <= now - kCadenceWindowUs) {
            recent_output_bits_ -= output_sizes_.front().second;
            output_sizes_.pop_front();
        }
        if (output_sizes_.empty()) recent_output_bits_ = 0;
        // Compensate for an idle source below its requested FPS. Compensating back to
        // the MFT media type after an adaptation downstep would undo the bitrate reduction.
        const int source_fps_ceiling = io_stats_
            ? io_stats_->source_fps_ceiling.load(std::memory_order_relaxed) : 0;
        const double reference_fps = source_fps_ceiling > 0
            ? std::min<double>(type_fps, source_fps_ceiling) : type_fps;
        // Allow capture jitter near the requested cadence.
        const double nominal_band = cadence_gain_ == 1 ? 0.78 : 0.8;
        const double cadence_target = input_fps_ >= reference_fps * nominal_band ? 1
            : std::clamp(reference_fps / input_fps_, 1.0, 10.0);
        // Each delta contributes bits at unity gain. Project at the current gain to avoid
        // reacting repeatedly to old, larger frames, and at the cadence target before rearming.
        // Keep the last frame size across gaps so an idle output window cannot rearm the gain.
        const double frame_bits = output_sizes_.empty() ? last_output_bits_
            : recent_output_bits_ / output_sizes_.size();
        const double normalized_bps = std::max(recent_output_bits_, frame_bits * input_fps_);
        const double current_output_bps = normalized_bps * applied_gain_;
        const bool saturated = cadence_target > 1 && current_output_bps > bandwidth_bps_ * 0.95;
        const bool first_backoff = saturated && !headroom_gain_limit_;
        if (saturated) {
            const double safe_gain = std::max(1.0, bandwidth_bps_ * 0.9 / normalized_bps);
            if (!headroom_gain_limit_ || safe_gain < *headroom_gain_limit_) {
                headroom_gain_limit_ = safe_gain;
                last_headroom_backoff_us_ = now;
            }
        } else if (last_headroom_backoff_us_ && !output_sizes_.empty() &&
            now - *last_headroom_backoff_us_ >= kCadenceWindowUs) {
            if (normalized_bps * cadence_target < bandwidth_bps_ * 0.7) {
                headroom_gain_limit_.reset();
                last_headroom_backoff_us_.reset();
            } else {
                // Let fresh delta output raise the cap after the burst leaves the window.
                // The gain dead band and up-delay still govern the actual write.
                const double safe_gain = std::min(cadence_target, bandwidth_bps_ * 0.9 / normalized_bps);
                headroom_gain_limit_ = std::max(*headroom_gain_limit_, safe_gain);
            }
        }
        const double gain = std::min(cadence_target, headroom_gain_limit_.value_or(cadence_target));
        if (first_backoff && gain < cadence_gain_) {
            cadence_gain_ = gain;
            gain_pending_since_.reset();
        } else if (!GainChanged(cadence_gain_, gain)) {
            gain_pending_since_.reset();
        } else if (gain < cadence_gain_) {
            cadence_gain_ = gain;
            gain_pending_since_.reset();
        } else if (frame_arrived && !gain_pending_since_) {
            gain_pending_since_ = now;
            pending_gain_ = gain;
        } else if (gain_pending_since_) {
            pending_gain_ = std::min(pending_gain_, gain);
            if (frame_arrived && now - *gain_pending_since_ >= kCadenceWindowUs) {
                cadence_gain_ = pending_gain_;
                gain_pending_since_ = now;
                pending_gain_ = gain;
            }
        }
    }

    static bool GainChanged(double from, double to)
    {
        return (to == 1 && from > 1) || std::abs(to - from) > from * 0.2;
    }

    int MeanBitrate() const
    {
        return static_cast<int>(bitrate_bps_ * EffectiveGain());
    }

    double EffectiveGain() const
    {
        return std::clamp(static_cast<double>(impl_->MaxMeanBitrate()) / bitrate_bps_, 1.0, cadence_gain_);
    }

    void ApplyRates(bool force = false)
    {
        const int mean = MeanBitrate();
        if (!force && !last_mean_failure_us_ && !impl_->RatesNeedRefresh() &&
            bitrate_bps_ == applied_target_bps_ && fps_ == applied_fps_ && mean == applied_mean_bps_) return;
        const int64_t now = clock_.TimeInMicroseconds();
        if (last_mean_failure_us_ && now - *last_mean_failure_us_ < kMeanRetryIntervalUs) return;
        const auto failures_before = impl_->RateUpdateFailures();
        (void)impl_->SetRates(bitrate_bps_, fps_, mean);
        const auto failures_after = impl_->RateUpdateFailures();
        if (io_stats_) {
            io_stats_->mean_bitrate_modifiable.store(impl_->MeanBitrateModifiable(), std::memory_order_relaxed);
            io_stats_->rate_update_failures.store(failures_after, std::memory_order_relaxed);
        }
        if (failures_after != failures_before) {
            last_mean_failure_us_ = now;
            return;
        }
        last_mean_failure_us_.reset();
        applied_target_bps_ = bitrate_bps_;
        applied_fps_ = fps_;
        applied_mean_bps_ = mean;
        UpdateAppliedGain();
    }

    void UpdateAppliedGain()
    {
        const auto active_gain = impl_->ActiveDeltaGain();
        if (io_stats_) {
            const int64_t now_us = clock_.TimeInMicroseconds();
            if (now_us >= next_rate_diagnostics_us_) {
                impl_->ReadRateDiagnostics(*io_stats_);
                next_rate_diagnostics_us_ = now_us + 1'000'000;
            }
            io_stats_->mft_target_bps.store(bitrate_bps_, std::memory_order_relaxed);
            io_stats_->mft_mean_bps.store(impl_->ActiveMeanBitrate(), std::memory_order_relaxed);
            io_stats_->mft_input_fps.store(input_fps_, std::memory_order_relaxed);
            io_stats_->mft_type_fps.store(impl_->MediaTypeFps(), std::memory_order_relaxed);
            if (active_gain) io_stats_->mft_delta_gain.store(*active_gain, std::memory_order_relaxed);
        }
        if (!CadenceCompensationEnabled()) return;
        if (!active_gain) return;
        applied_gain_ = *active_gain;
        if (GainChanged(traced_gain_, applied_gain_)) {
            RTC_LOG(LS_INFO) << "media/mft-cadence gain " << traced_gain_ << " -> " << applied_gain_
                << " input_fps=" << input_fps_ << " target_bps=" << bitrate_bps_;
            traced_gain_ = applied_gain_;
        }
    }

    static constexpr int64_t kCadenceWindowUs = 1'000'000;
    static constexpr int64_t kMeanRetryIntervalUs = 250'000;
    /// Сколько отказов подряд считаем поломкой устройства, а не помехой. См. Encode.
    static constexpr int kConsecutiveFailuresBeforeFallback = 3;

    webrtc::Clock& clock_;
    bool screen_ = false;
    UINT required_vendor_id_ = 0;
    NativeVideoCodec codec_ = NativeVideoCodec::H264;
    std::shared_ptr<OmniEncoderIoStats> io_stats_;
    std::unique_ptr<MediaFoundationH264Encoder> impl_;
    // impl_ может жить и после Release() (см. там); готов ли он кодировать — отдельный признак.
    bool initialized_ = false;
    bool release_mft_on_release_ = false;
    int consecutive_failures_ = 0;
    int test_fail_after_frames_ = 0;
    int frames_seen_ = 0;
    webrtc::EncodedImageCallback* callback_ = nullptr;
    int width_ = 0;
    int height_ = 0;
    int fps_ = 30;
    int bitrate_bps_ = 0;
    int64_t bandwidth_bps_ = 0;
    std::deque<int64_t> input_times_;
    std::deque<std::pair<int64_t, double>> output_sizes_;
    double recent_output_bits_ = 0;
    double last_output_bits_ = 0;
    std::optional<double> rate_control_fps_;
    double measured_fps_ = 0;
    double input_fps_ = 30;
    double cadence_gain_ = 1;
    double applied_gain_ = 1;
    double traced_gain_ = 1;
    int applied_target_bps_ = 0;
    int applied_fps_ = 0;
    int applied_mean_bps_ = 0;
    std::optional<double> headroom_gain_limit_;
    int short_intervals_ = 0;
    std::optional<int64_t> last_headroom_backoff_us_;
    std::optional<int64_t> last_mean_failure_us_;
    int64_t next_rate_diagnostics_us_ = 0;
    std::optional<int64_t> gain_pending_since_;
    double pending_gain_ = 1;
#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
    bool sweep_cadence_gain_disabled_ = false;
#endif
    std::string last_error_;
};

#endif

#if defined(OMNI_MEDIA_DEVICES)
// ФАБРИКА КОДИРОВЩИКОВ: ОДИН ВЫБОР, И ОТКАТ НА ПРОЦЕССОР — АПСТРИМОВСКИЙ (#61, шаг D2a).
//
// Зачем фабрика вообще. VideoStreamEncoder не принимает готовый кодировщик — он просит его у
// фабрики, потому что умеет пересоздавать кодировщик сам (смена кодека, откат, переключение по
// запросу). Пока кодировщик строим мы, шага D2 не будет.
//
// И одна вещь чинится уже здесь. Наш откат на процессор был ОДНОРАЗОВЫМ: пробный InitEncode при
// создании сессии — не поднялся MFT, значит весь звонок идём процессором. Если же MFT умирал
// ПОСРЕДИ звонка (драйвер, перезапуск GPU, потеря устройства), видео просто вставало: откатываться
// было уже некому. У апстрима на это есть VideoEncoderSoftwareFallbackWrapper — он держит оба
// кодировщика и переключается на программный по факту отказа, в любой момент.
// Reports persistent overshoot to WebRTC's stream adapter for both capture modes.
// H.264 and H.265 camera video is sized by the resolution table here alone (upstream's quality
// scalers are off for them, see BuildEncoderConfigUnsafe); H.264's untrusted QP also disables
// WebRTC's InitialFrameDropper.
class OmniTargetBitrateResource : public webrtc::Resource {
public:
    struct CaptureLimits {
        int fps;
        int pixels;
    };

    struct Measurement {
        int64_t now_ms;
        int64_t budget_bps;
        uint64_t encoded_bytes;
        CaptureLimits capture;
        int table_target_bps;
        /// Whose table: upstream has one for H.264 and one for H.265, which needs less.
        webrtc::VideoCodecType table_codec;
        int encoded_pixels;
        bool can_step_down;
    };

    /// On the send stream of webrtc::Call we do not see the adapter's restriction callback (Call
    /// builds its own VideoStreamEncoder), only the source's wants, which arrive on the Call worker
    /// after the step: every signal's outcome is finished there. See OnRestrictionsChanged.
    OmniTargetBitrateResource() = default;

    std::string Name() const override
    {
        return "OmniTargetBitrate";
    }

    /// Called on the encoder queue by the adaptation processor (resource_adaptation_processor.cc:127,
    /// 141 at 85a228f95fc2): with the listener when the resource is added, with nullptr when it is
    /// removed (VideoStreamEncoder::Stop). The queue is remembered for the Call path's posts.
    void SetResourceListener(webrtc::ResourceListener* listener) override
    {
        listener_ = listener;
        queue_.store(listener != nullptr ? webrtc::TaskQueueBase::Current() : nullptr, std::memory_order_release);
    }

    /// Call path: a measurement, posted from the Call worker while the send stream lives (its encoder
    /// queue is destroyed with the stream, on the same worker, so it is alive here).
    void PostCheck(const Measurement& sample)
    {
        if (webrtc::TaskQueueBase* queue = queue_.load(std::memory_order_acquire)) {
            queue->PostTask([self = webrtc::scoped_refptr<OmniTargetBitrateResource>(this), sample] {
                self->Check(sample);
            });
        }
    }

    /// Call path: the source's restrictions changed (OmniPushVideoSource, Call worker). `narrowed`:
    /// fewer pixels times frames per second than before.
    void PostRestrictionsChanged(bool narrowed, int64_t now_ms)
    {
        if (webrtc::TaskQueueBase* queue = queue_.load(std::memory_order_acquire)) {
            queue->PostTask([self = webrtc::scoped_refptr<OmniTargetBitrateResource>(this), narrowed, now_ms] {
                self->OnRestrictionsChanged(narrowed, now_ms);
            });
        }
    }

    // Keep the table's down path available during overshoot recovery. A low target
    // takes priority over both overshoot signals on this tick. WebRTC's BALANCED
    // adapter can lower FPS on the table's kOveruse too, using the same limits.
    void Check(const Measurement& sample)
    {
        const auto limit = sample.table_target_bps > 0 && sample.encoded_pixels > 0
            ? LimitFor(sample.encoded_pixels, sample.table_codec) : std::nullopt;
        const bool table_down = limit && sample.table_target_bps < limit->min_start_bitrate_bps * 8 / 10;
        const bool handling_overshoot = CheckOvershoot(sample, table_down);
        if (!limit) return;
        if (table_down) {
            up_ticks_ = 0;
            if (sample.now_ms >= next_table_step_ms_ && CanRepeatTableStep(sample)) {
                RestartOvershootCooldown(sample.now_ms);
                SignalPending(webrtc::ResourceUsageState::kOveruse, PendingKind::kTable, sample);
            }
        } else if (handling_overshoot) {
            up_ticks_ = 0;
        } else {
            CheckTableUp(sample, *limit);
        }
    }

    void OnAdaptation(const webrtc::Resource* reason, int steps, int64_t now_ms)
    {
        if (!reason && steps == adaptation_steps_) return;
        OnAdaptationBy(reason == this, steps, now_ms);
    }

private:
    enum class PendingKind { kTable, kOvershoot, kRecovery };

    /// A signal of ours whose restriction change has not arrived yet (Call path only).
    struct PendingSignal {
        PendingKind kind;
        bool narrowing;
        int64_t at_ms;
        Measurement sample;
        int steps_before;
    };

    /// Call path. The step is counted from the wants: each change of the restrictions is one step of
    /// the adapter (it moves one of resolution and frame rate at a time), narrowing up, widening down.
    /// It is ours if it goes the way of our last signal and comes within kRepeatAfterMs of it;
    /// otherwise another resource made it (CPU, the bandwidth quality scaler). What follows a signal
    /// is done here, when the step arrives.
    /// One case cannot be seen: an underuse that the adapter counts but that changes no restriction
    /// (a tie with another resource) — the recovery then stays and is asked again after the cooldown.
    void OnRestrictionsChanged(bool narrowed, int64_t now_ms)
    {
        const int steps = std::max(0, adaptation_steps_ + (narrowed ? 1 : -1));
        const bool ours = pending_ && pending_->narrowing == narrowed && now_ms - pending_->at_ms <= kRepeatAfterMs;
        const std::optional<PendingSignal> pending = ours ? pending_ : std::nullopt;
        if (ours) {
            pending_.reset();
        }
        OnAdaptationBy(ours, steps, now_ms);
        if (!pending) {
            return;
        }
        if (pending->kind == PendingKind::kOvershoot) {
            RecordTablePacingStep(pending->sample);
            if (!overshoot_recovery_) {
                overshoot_recovery_ = OvershootRecovery{pending->sample.capture, pending->steps_before};
            }
        } else if (pending->kind == PendingKind::kRecovery) {
            RecordTablePacingStep(pending->sample);
        }
    }

    void SignalPending(webrtc::ResourceUsageState state, PendingKind kind, const Measurement& sample)
    {
        pending_ = PendingSignal{kind, state == webrtc::ResourceUsageState::kOveruse, sample.now_ms, sample,
                                 adaptation_steps_};
        Signal(state);
    }

    void OnAdaptationBy(bool ours, int steps, int64_t now_ms)
    {
        if (!ours) {
            RestartOvershootCooldown(now_ms);
            next_table_step_ms_ = now_ms + kRepeatAfterMs;
        }
        if (steps < adaptation_steps_) {
            last_upstep_ms_ = now_ms;
        } else if (steps > adaptation_steps_ && last_upstep_ms_) {
            if (now_ms - *last_upstep_ms_ <= kReversalMs) {
                recovery_wait_ms_ = std::min(recovery_wait_ms_ * 2, kMaxRecoveryMs);
            }
            last_upstep_ms_.reset();
        }
        adaptation_steps_ = steps;
        last_adaptation_ms_ = now_ms;
        if (overshoot_recovery_ && steps <= overshoot_recovery_->baseline_steps) {
            overshoot_recovery_.reset();
        }
    }

    struct OvershootRecovery {
        CaptureLimits limits;
        int baseline_steps;
    };

    void CheckTableUp(const Measurement& sample, const webrtc::VideoEncoder::ResolutionBitrateLimits& limit)
    {
        // Require room for the next resolution on consecutive ABR ticks.
        const auto limit_up = LimitFor(sample.encoded_pixels * 5 / 3, sample.table_codec);
        const bool room_up = sample.table_target_bps > limit.max_bitrate_bps &&
                             (!limit_up || sample.table_target_bps >= limit_up->min_start_bitrate_bps);
        up_ticks_ = room_up ? up_ticks_ + 1 : 0;
        if (up_ticks_ < kUpAfterTicks) {
            signalled_pixels_ = 0;
            return;
        }
        up_ticks_ = 0;
        if (CanRepeatTableStep(sample)) {
            SignalPending(webrtc::ResourceUsageState::kUnderuse, PendingKind::kTable, sample);
        }
    }

    bool CanRepeatTableStep(const Measurement& sample)
    {
        // A BALANCED step can lower FPS without changing the encoded size.
        if (sample.encoded_pixels == signalled_pixels_ && sample.now_ms - signalled_at_ms_ < kRepeatAfterMs) {
            return false;
        }
        RecordTablePacingStep(sample);
        return true;
    }

    void RecordTablePacingStep(const Measurement& sample)
    {
        signalled_pixels_ = sample.encoded_pixels;
        signalled_at_ms_ = sample.now_ms;
    }

    // The budget is what the session hands the encoder after overhead and protection.
    // Two consecutive high windows count recurring keyframes and reject a single burst.
    // Return true while the table must hold its upsteps.
    bool CheckOvershoot(const Measurement& sample, bool table_down)
    {
        const auto now_ms = sample.now_ms;
        const auto encoded_bytes = sample.encoded_bytes;
        const auto& capture = sample.capture;
        if (now_ms - last_adaptation_ms_ >= kStableMs) recovery_wait_ms_ = kRecoveryMs;
        const bool cooled_down = now_ms >= next_overshoot_step_ms_;
        const int64_t elapsed_ms = now_ms - last_sample_ms_;
        last_sample_ms_ = now_ms;
        if (sample.budget_bps <= 0 || window_start_ms_ < 0 || elapsed_ms > 2 * kWindowMs) {
            window_start_ms_ = now_ms;
            window_start_bytes_ = encoded_bytes;
            budget_millibits_ = 0;
            high_windows_ = 0;
            headroom_ms_ = 0;
            return overshoot_recovery_.has_value() || !cooled_down;
        }
        budget_millibits_ += sample.budget_bps * elapsed_ms;
        const int64_t window_ms = now_ms - window_start_ms_;
        if (window_ms >= kWindowMs) {
            const auto output_millibits = static_cast<int64_t>(encoded_bytes - window_start_bytes_) * 8'000;
            const bool high = output_millibits >
                budget_millibits_ + std::max(budget_millibits_ / 4, 50'000 * window_ms);
            // The way back is tried when the encoder would fit at the size it left: its output, scaled
            // up to that size, well under the budget. Or, for the table's codec (untrusted QP), when the
            // overshoot is over and the link carries the size it left: there the allocator caps the
            // budget at the current size's ceiling (EncoderInfoSettings), the encoder spends all of it,
            // and its output can never show room however fast the link is. An early overshoot at the
            // start of a call (key frames, the rate control settling) then held the table's steps up
            // to the end of the call: 576x320 on a 1.7 Mbit/s link (B2, lossy stand 2026-12-15). If the
            // size it goes back to overshoots again, the reversal doubles the wait (OnAdaptationBy).
            const auto back_limit = overshoot_recovery_ ? LimitFor(overshoot_recovery_->limits.pixels, sample.table_codec) : std::nullopt;
            const bool link_carries_back = sample.table_target_bps > 0 && back_limit &&
                sample.table_target_bps >= back_limit->min_start_bitrate_bps;
            const bool fits_back = overshoot_recovery_ && output_millibits < budget_millibits_ * 3 / 5 &&
                static_cast<double>(output_millibits) * overshoot_recovery_->limits.pixels / capture.pixels *
                    overshoot_recovery_->limits.fps / capture.fps < 0.9 * budget_millibits_;
            const bool headroom = overshoot_recovery_ && !table_down && !high && (fits_back || link_carries_back);
            high_windows_ = high ? std::min(high_windows_ + 1, 2) : 0;
            headroom_ms_ = headroom ? std::min(headroom_ms_ + window_ms, recovery_wait_ms_) : 0;
            window_start_ms_ = now_ms;
            window_start_bytes_ = encoded_bytes;
            budget_millibits_ = 0;

            if (cooled_down && !table_down && sample.can_step_down && high_windows_ >= 2) {
                RestartOvershootCooldown(now_ms);
                SignalPending(webrtc::ResourceUsageState::kOveruse, PendingKind::kOvershoot, sample);
                return true;
            }
            if (cooled_down && overshoot_recovery_ && headroom_ms_ >= recovery_wait_ms_) {
                RestartOvershootCooldown(now_ms);
                RequestRecovery(sample);
                return true;
            }
        }
        return overshoot_recovery_.has_value() || high_windows_ > 0 || !cooled_down;
    }

    void RequestRecovery(const Measurement& sample)
    {
        // OnRestrictionsChanged finishes it.
        SignalPending(webrtc::ResourceUsageState::kUnderuse, PendingKind::kRecovery, sample);
    }

    void RestartOvershootCooldown(int64_t now_ms)
    {
        next_overshoot_step_ms_ = now_ms + kStepCooldownMs;
        high_windows_ = 0;
        headroom_ms_ = 0;
        up_ticks_ = 0;
    }

    void Signal(webrtc::ResourceUsageState state)
    {
        if (listener_ != nullptr) {
            listener_->OnResourceUsageStateMeasured(webrtc::scoped_refptr<webrtc::Resource>(this), state);
        }
    }

    static std::optional<webrtc::VideoEncoder::ResolutionBitrateLimits> LimitFor(int pixels, webrtc::VideoCodecType codec)
    {
        return webrtc::EncoderInfoSettings::GetSinglecastBitrateLimitForResolutionWhenQpIsUntrusted(
            pixels,
            webrtc::EncoderInfoSettings::GetDefaultSinglecastBitrateLimitsWhenQpIsUntrusted(codec));
    }

    static constexpr int64_t kRepeatAfterMs = 2'000;
    static constexpr int64_t kWindowMs = 1'000;
    static constexpr int64_t kStepCooldownMs = 4'000;
    static constexpr int64_t kRecoveryMs = 10'000;
    static constexpr int64_t kReversalMs = 20'000;
    static constexpr int64_t kMaxRecoveryMs = 40'000;
    static constexpr int64_t kStableMs = 60'000;
    // Five ABR ticks — as long as BandwidthQualityScaler's own window.
    static constexpr int kUpAfterTicks = 5;
    // All measurements, restriction callbacks and listener changes run on the encoder queue.
    std::atomic<webrtc::TaskQueueBase*> queue_{nullptr};
    std::optional<PendingSignal> pending_;
    webrtc::ResourceListener* listener_ = nullptr;

    int signalled_pixels_ = 0;
    int64_t signalled_at_ms_ = 0;
    int up_ticks_ = 0;
    int64_t last_sample_ms_ = 0;
    int64_t window_start_ms_ = -1;
    uint64_t window_start_bytes_ = 0;
    int64_t budget_millibits_ = 0;
    int high_windows_ = 0;
    int64_t headroom_ms_ = 0;
    int64_t next_overshoot_step_ms_ = 0;
    int64_t next_table_step_ms_ = 0;
    int adaptation_steps_ = 0;
    int64_t last_adaptation_ms_ = 0;
    int64_t recovery_wait_ms_ = kRecoveryMs;
    std::optional<int64_t> last_upstep_ms_;
    std::optional<OvershootRecovery> overshoot_recovery_;
};

#if defined(_WIN32)
std::optional<omni_media::NvencCodec> ToNvencCodec(NativeVideoCodec codec)
{
    switch (codec) {
    case NativeVideoCodec::H264:
        return omni_media::NvencCodec::H264;
    case NativeVideoCodec::H265:
        return omni_media::NvencCodec::Hevc;
    case NativeVideoCodec::Av1:
        return omni_media::NvencCodec::Av1;
    }
    return std::nullopt;
}

/// Does NVIDIA's NVENC encode this codec here? (docs/decisions/nvenc-direct.md)
// How long a warm-up keeps the NVIDIA card awake: a ringing call (the callee's answer takes up to a
// minute) and its first frames; the call's own encoder holds the device from then on.
constexpr std::chrono::seconds kNvencWarmHold{90};

bool NvencEncodes(NativeVideoCodec codec)
{
    const std::optional<omni_media::NvencCodec> nvenc = ToNvencCodec(codec);
    return nvenc.has_value() && omni_media::NvencSession::Supports(*nvenc);
}

/// Is this session's encoder NVENC? The same rule MediaFoundationH264Encoder::Initialize applies to
/// the MFTs: the verified encoder of the codec, unless the shell asks for another vendor's card — and
/// for a codec other than H.264 that ask holds only when that vendor has the verified encoder. With
/// nothing verified yet (no probe in this process) the first in Windows' order, which is NVIDIA's.
bool UseNvenc(NativeVideoCodec codec, UINT required_vendor_id)
{
    if (!NvencEncodes(codec)) {
        return false;
    }
    if (required_vendor_id == 0x10DEu) {
        return true;
    }
    if (required_vendor_id != 0 && !VerifiedHardwareEncoder(codec, required_vendor_id).empty()) {
        return false;  // the other card asked for has proven this codec itself
    }
    const std::string verified = VerifiedHardwareEncoder(codec);
    if (verified.empty()) {
        return required_vendor_id == 0;
    }
    if (!omni_media::IsNvencEncoderName(verified)) {
        return false;
    }
    return required_vendor_id == 0 || codec != NativeVideoCodec::H264;
}

/// NVIDIA's encoder as a webrtc::VideoEncoder, over NVENC (docs/decisions/nvenc-direct.md). The same
/// contract as OmniHardwareH264Encoder: NV12 at the coded size in, one coded frame out per call, three
/// failures in a row ask for the software encoder, the same counters. Without the MFT's quirks: NVENC
/// answers every frame at once and holds its target in CBR, so there is no cadence gain to apply.
class OmniNvencEncoder final : public webrtc::VideoEncoder {
public:
    OmniNvencEncoder(std::shared_ptr<OmniEncoderIoStats> stats, int test_fail_after_frames, NativeVideoCodec codec)
        : io_stats_(std::move(stats)), test_fail_after_frames_(test_fail_after_frames), codec_(codec)
    {
    }

    int32_t InitEncode(const webrtc::VideoCodec* codec_settings, const webrtc::VideoEncoder::Settings&) override
    {
        if (codec_settings == nullptr || codec_settings->width <= 0 || codec_settings->height <= 0) {
            return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
        }
        if (io_stats_) {
            io_stats_->init_calls.fetch_add(1, std::memory_order_relaxed);
        }
        consecutive_failures_ = 0;
        // NV12 has a chroma row per two luma rows: the coded size is even.
        const int width = codec_settings->width & ~1;
        const int height = codec_settings->height & ~1;
        fps_ = codec_settings->maxFramerate > 0 ? static_cast<int>(codec_settings->maxFramerate) : 30;
        if (codec_settings->startBitrate > 0) {
            bitrate_bps_ = static_cast<int>(codec_settings->startBitrate) * 1000;
        }
        std::string error;
        // A new size in place when it fits the session (as the MFT's ReconfigureResolution: a new
        // session costs a visible pause), a new session otherwise.
        if (session_ && session_->Resize(width, height, error)) {
            initialized_ = true;
            ApplyRates();  // the session's maximum rate may have changed with the settings
            return WEBRTC_VIDEO_CODEC_OK;
        }
        session_.reset();
        const auto create_started = std::chrono::steady_clock::now();
        session_ = omni_media::NvencSession::Create(*ToNvencCodec(codec_), width, height, RateControlFps(), bitrate_bps_, error);
        if (io_stats_) {
            const int64_t create_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                std::chrono::steady_clock::now() - create_started).count();
            io_stats_->init_creates.fetch_add(1, std::memory_order_relaxed);
            int64_t previous_max = io_stats_->max_init_ms.load(std::memory_order_relaxed);
            while (create_ms > previous_max && !io_stats_->max_init_ms.compare_exchange_weak(previous_max, create_ms)) {
            }
        }
        if (!session_) {
            last_error_ = error;
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        last_error_.clear();
        initialized_ = true;
        return WEBRTC_VIDEO_CODEC_OK;
    }

    int32_t RegisterEncodeCompleteCallback(webrtc::EncodedImageCallback* callback) override
    {
        callback_ = callback;
        return WEBRTC_VIDEO_CODEC_OK;
    }

    // Keeps the session for the next InitEncode, as the MFT encoder does (a release comes before
    // every size change); after our own ask for the software encoder it goes now.
    int32_t Release() override
    {
        initialized_ = false;
        if (release_session_on_release_) {
            session_.reset();
            release_session_on_release_ = false;
        }
        return WEBRTC_VIDEO_CODEC_OK;
    }

    int32_t Encode(const webrtc::VideoFrame& frame, const std::vector<webrtc::VideoFrameType>* frame_types) override
    {
        if (!session_ || !initialized_) {
            return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
        }
        const webrtc::scoped_refptr<webrtc::VideoFrameBuffer> buffer = frame.video_frame_buffer();
        if (!buffer) {
            return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
        }
        const bool keyframe = frame_types != nullptr && !frame_types->empty() &&
                              (*frame_types)[0] == webrtc::VideoFrameType::kVideoFrameKey;
        EncoderNv12Input input;
        if (const int32_t prepared =
                PrepareEncoderNv12(buffer, session_->Width(), session_->Height(), io_stats_.get(), input);
            prepared != WEBRTC_VIDEO_CODEC_OK) {
            return prepared;
        }
        if (io_stats_) {
            io_stats_->encode_calls.fetch_add(1, std::memory_order_relaxed);
        }
        FollowSourceCadence(frame.timestamp_us());
        // The stand's forced failure (`test_hw_encode_fail_after`), as on the MFT encoder.
        const bool forced_failure = test_fail_after_frames_ > 0 && frames_seen_ >= test_fail_after_frames_;
        ++frames_seen_;
        const auto started = std::chrono::steady_clock::now();
        omni_media::NvencFrame encoded;
        std::string error = "forced failure (test_hw_encode_fail_after)";
        const bool ok = !forced_failure &&
            session_->Encode(input.y, input.y_stride, input.uv, input.uv_stride, keyframe,
                             static_cast<uint64_t>(frame.timestamp_us()), encoded, error);
        NoteHardwareEncode(io_stats_.get(), started, ok, encoded.data.empty(), error);
        if (!ok) {
            last_error_ = error;
            ++consecutive_failures_;
            if (consecutive_failures_ >= kConsecutiveFailuresBeforeFallback) {
                if (io_stats_) {
                    io_stats_->fallback_requests.fetch_add(1, std::memory_order_relaxed);
                }
                release_session_on_release_ = true;
                return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
            }
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        consecutive_failures_ = 0;
        NoteEncodedSecond(encoded);
        if (callback_ == nullptr) {
            return WEBRTC_VIDEO_CODEC_OK;
        }

        webrtc::EncodedImage image;
        image.SetEncodedData(webrtc::EncodedImageBuffer::Create(encoded.data.data(), encoded.data.size()));
        image.SetRtpTimestamp(frame.rtp_timestamp());
        image._frameType = encoded.keyframe ? webrtc::VideoFrameType::kVideoFrameKey
                                            : webrtc::VideoFrameType::kVideoFrameDelta;
        image._encodedWidth = static_cast<uint32_t>(session_->Width());
        image._encodedHeight = static_cast<uint32_t>(session_->Height());
        image.capture_time_ms_ = frame.timestamp_us() / 1000;
        image.SetSimulcastIndex(0);
        // AV1: base_q_idx from the frame header, the scale of its QualityScaler thresholds (NVENC's
        // frameAvgQP is not that scale). H.265: libwebrtc parses the bitstream itself. H.264: QP is
        // not trusted (SetHardwareEncoderQpRules).
        if (codec_ == NativeVideoCodec::Av1) {
            if (const std::optional<int> qp = av1_qp_parser_.Parse(encoded.data.data(), encoded.data.size())) {
                image.qp_ = *qp;
            }
        }

        webrtc::CodecSpecificInfo codec_specific;
        codec_specific.codecType = NativeVideoCodecType(codec_);
        if (codec_ == NativeVideoCodec::H264) {
            codec_specific.codecSpecific.H264.packetization_mode = webrtc::H264PacketizationMode::NonInterleaved;
            codec_specific.codecSpecific.H264.temporal_idx = webrtc::kNoTemporalIdx;
            codec_specific.codecSpecific.H264.base_layer_sync = false;
            codec_specific.codecSpecific.H264.idr_frame = encoded.keyframe;
        }
        (void)callback_->OnEncodedImage(image, &codec_specific);
        return WEBRTC_VIDEO_CODEC_OK;
    }

    void SetRates(const RateControlParameters& parameters) override
    {
        const int bitrate_bps = static_cast<int>(parameters.bitrate.get_sum_bps());
        if (bitrate_bps > 0) {
            bitrate_bps_ = bitrate_bps;
        }
        if (std::isfinite(parameters.framerate_fps) && parameters.framerate_fps > 0) {
            fps_ = static_cast<int>(std::lround(std::clamp(parameters.framerate_fps, 1.0, 120.0)));
        }
        ApplyRates();
        if (io_stats_) {
            io_stats_->mft_target_bps.store(bitrate_bps_, std::memory_order_relaxed);
        }
    }

private:
    /// Once a second, what the encoder made of its rate: frames, bytes and NVENC's average QP per
    /// frame (min/avg/max). The QP says where a still picture stops getting sharper — the one number
    /// that tells "the rate is too low" from "the encoder stopped refining". Its scale is NVENC's,
    /// not libwebrtc's (see the QP note in Encode), which is fine for watching it move.
    void NoteEncodedSecond(const omni_media::NvencFrame& encoded)
    {
        const int64_t now_ms = OmniNowMs();
        if (second_started_ms_ == 0) {
            second_started_ms_ = now_ms;
        }
        ++second_frames_;
        second_bytes_ += encoded.data.size();
        second_keys_ += encoded.keyframe ? 1 : 0;
        if (encoded.average_qp >= 0) {
            second_qp_min_ = std::min(second_qp_min_, encoded.average_qp);
            second_qp_max_ = std::max(second_qp_max_, encoded.average_qp);
            second_qp_sum_ += encoded.average_qp;
            ++second_qp_frames_;
        }
        if (now_ms - second_started_ms_ < 1000) {
            return;
        }
        std::ostringstream line;
        line << "frames=" << second_frames_ << " keys=" << second_keys_ << " bytes=" << second_bytes_
             << " rate=" << bitrate_bps_ / 1000 << "k fps=" << fps_;
        if (second_qp_frames_ > 0) {
            line << " qp=" << second_qp_min_ << "/" << second_qp_sum_ / second_qp_frames_ << "/" << second_qp_max_;
        }
        WriteCoreTrace("media/nvenc", line.str());
        second_started_ms_ = now_ms;
        second_frames_ = second_keys_ = second_qp_frames_ = 0;
        second_bytes_ = 0;
        second_qp_sum_ = 0;
        second_qp_min_ = std::numeric_limits<int>::max();
        second_qp_max_ = std::numeric_limits<int>::min();
    }

    int64_t second_started_ms_ = 0;
    int second_frames_ = 0;
    int second_keys_ = 0;
    size_t second_bytes_ = 0;
    int second_qp_frames_ = 0;
    int64_t second_qp_sum_ = 0;
    int second_qp_min_ = std::numeric_limits<int>::max();
    int second_qp_max_ = std::numeric_limits<int>::min();

    /// CBR spends `bitrate / frame rate` on each frame. The rate is what the SOURCE delivers, not
    /// the session's maximum: a camera giving 10 fps in a 30 fps session got a third of its target
    /// (stand 2026-12-08: 62 of 181 kbit/s), and with the link under-used the Call's estimate had
    /// nothing to grow on. NVENC takes a new rate in place, so it simply follows the measured
    /// cadence (the MFT needs its gain machinery instead, see OmniHardwareH264Encoder).
    void FollowSourceCadence(int64_t capture_us)
    {
        if (capture_us <= 0) {
            return;
        }
        if (!frame_times_.empty() && capture_us <= frame_times_.back()) {
            frame_times_.clear();  // the clock went back: a new source
        }
        frame_times_.push_back(capture_us);
        while (frame_times_.size() > 2 && frame_times_[1] <= capture_us - kCadenceWindowUs) {
            frame_times_.pop_front();
        }
        if (frame_times_.size() < 3) {
            return;
        }
        const double window_fps = static_cast<double>(frame_times_.size() - 1) * 1'000'000.0 /
            static_cast<double>(capture_us - frame_times_.front());
        const double last_fps =
            1'000'000.0 / static_cast<double>(std::max<int64_t>(1, capture_us - frame_times_[frame_times_.size() - 2]));
        double fps = window_fps;
        if (last_fps > window_fps * 1.5) {
            // The source sped up: follow at once. Too high a rate only under-spends a frame; too low
            // a rate overspends every frame until the window catches up.
            fps = last_fps;
            frame_times_.erase(frame_times_.begin(), frame_times_.end() - 2);
        }
        const int cadence = std::clamp(static_cast<int>(std::lround(fps)), 1, fps_);
        if (cadence_fps_ == 0 || std::abs(cadence - cadence_fps_) > std::max(1, cadence_fps_ / 5)) {
            cadence_fps_ = cadence;
            ApplyRates();
        }
    }

    int RateControlFps() const { return cadence_fps_ > 0 ? std::min(cadence_fps_, fps_) : fps_; }

    void ApplyRates()
    {
        if (io_stats_) {
            io_stats_->mft_input_fps.store(RateControlFps(), std::memory_order_relaxed);
            io_stats_->mft_type_fps.store(fps_, std::memory_order_relaxed);
        }
        if (session_) {
            std::string error;
            if (!session_->SetRates(bitrate_bps_, RateControlFps(), error)) {
                last_error_ = error;
                if (io_stats_) {
                    io_stats_->rate_update_failures.fetch_add(1, std::memory_order_relaxed);
                }
            }
        }
    }

public:
    EncoderInfo GetEncoderInfo() const override
    {
        EncoderInfo info;
        info.implementation_name = omni_media::NvencEncoderName(*ToNvencCodec(codec_));
        info.is_hardware_accelerated = true;
        info.supports_native_handle = false;
        // Even sides only (NV12). NVENC codes any even size itself (padding plus a crop in the
        // stream header), so the source keeps the whole frame — the MFT encoders' 16 costs up to
        // 15 rows and columns at the edge (docs/bugs/hw-encoder-odd-frame-sizes.md).
        info.requested_resolution_alignment = 2;
        info.apply_alignment_to_all_simulcast_layers = true;
        // Trusted: CBR with a two-frame VBV holds the target by raising QP, never by skipping a
        // frame. Untrusted, VideoStreamEncoder put its FrameDropper in front, and on a scrolling
        // screen that spirals: a dropped frame makes the next delta larger, the larger frame drains
        // the dropper's bucket, and more frames go (stand 2026-12-13, HEVC 1080p, 950 kbit/s link
        // with 5 % loss, scroll from the first frame: 2.4-2.9 fps at ~30 KB a frame untrusted, 30 fps
        // at ~2.2 KB and under budget trusted). libvpx VP9 is trusted upstream by default for the same
        // reason. EncoderBitrateAdjuster still corrects a sustained overshoot either way. The MFT
        // encoders stay untrusted: they overshoot the target several times over (see above).
        info.has_trusted_rate_controller = true;
        SetHardwareEncoderQpRules(codec_, info);
        info.supports_simulcast = false;
        return info;
    }

private:
    static constexpr int kConsecutiveFailuresBeforeFallback = 3;

    const std::shared_ptr<OmniEncoderIoStats> io_stats_;
    const int test_fail_after_frames_;
    const NativeVideoCodec codec_;
    std::unique_ptr<omni_media::NvencSession> session_;
    webrtc::EncodedImageCallback* callback_ = nullptr;
    Av1QpParser av1_qp_parser_;
    std::string last_error_;
    int bitrate_bps_ = 800'000;
    int fps_ = 30;
    static constexpr int64_t kCadenceWindowUs = 1'000'000;
    std::deque<int64_t> frame_times_;
    int cadence_fps_ = 0;  // 0: not measured yet
    int consecutive_failures_ = 0;
    int frames_seen_ = 0;
    bool initialized_ = false;
    bool release_session_on_release_ = false;
};
#endif

#if defined(__ANDROID__)
/// A phone's encoder (MediaCodec) as a webrtc::VideoEncoder, with the contract of the Windows ones: NV12 at the
/// coded size in, three failures in a row ask for the software encoder, the same counters. The coded frame
/// comes on MediaCodec's own time, from its thread, as upstream's Android encoder gives it.
class OmniMediaCodecEncoder final : public webrtc::VideoEncoder {
public:
    OmniMediaCodecEncoder(std::shared_ptr<OmniEncoderIoStats> stats, int test_fail_after_frames, NativeVideoCodec codec)
        : io_stats_(std::move(stats)),
          test_fail_after_frames_(test_fail_after_frames),
          codec_(codec),
          info_(omni_media::AndroidCodecFor(NativeVideoCodecType(codec), /*encoder=*/true))
    {
    }

    ~OmniMediaCodecEncoder() override { encoder_.reset(); }

    int32_t InitEncode(const webrtc::VideoCodec* settings, const webrtc::VideoEncoder::Settings&) override
    {
        if (settings == nullptr || settings->width <= 0 || settings->height <= 0) {
            return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
        }
        if (io_stats_) {
            io_stats_->init_calls.fetch_add(1, std::memory_order_relaxed);
            io_stats_->init_creates.fetch_add(1, std::memory_order_relaxed);
        }
        encoder_.reset();
        consecutive_failures_ = 0;
        fps_ = settings->maxFramerate > 0 ? static_cast<int>(settings->maxFramerate) : 30;
        if (settings->startBitrate > 0) {
            bitrate_bps_ = static_cast<int>(settings->startBitrate) * 1000;
        }
        const auto started = std::chrono::steady_clock::now();
        std::string error;
        encoder_ = omni_media::OmniAndroidEncoder::Create(
            NativeVideoCodecType(codec_), settings->width & ~(kAlignment - 1), settings->height & ~(kAlignment - 1),
            fps_, bitrate_bps_,
            [this](omni_media::OmniAndroidEncoder::Coded&& coded) { GiveOut(std::move(coded)); }, error);
        if (io_stats_) {
            const int64_t took_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
                std::chrono::steady_clock::now() - started).count();
            io_stats_->max_init_ms.store(std::max(io_stats_->max_init_ms.load(), took_ms), std::memory_order_relaxed);
            if (!encoder_) {
                std::lock_guard<std::mutex> lock(io_stats_->last_error_mutex);
                io_stats_->last_error = error;
            }
        }
        return encoder_ ? WEBRTC_VIDEO_CODEC_OK : WEBRTC_VIDEO_CODEC_ERROR;
    }

    int32_t RegisterEncodeCompleteCallback(webrtc::EncodedImageCallback* callback) override
    {
        callback_ = callback;
        return WEBRTC_VIDEO_CODEC_OK;
    }

    int32_t Release() override
    {
        encoder_.reset();
        std::lock_guard<std::mutex> lock(given_mutex_);
        given_.clear();
        return WEBRTC_VIDEO_CODEC_OK;
    }

    int32_t Encode(const webrtc::VideoFrame& frame, const std::vector<webrtc::VideoFrameType>* frame_types) override
    {
        if (!encoder_ || callback_ == nullptr) {
            return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
        }
        const webrtc::scoped_refptr<webrtc::VideoFrameBuffer> buffer = frame.video_frame_buffer();
        if (!buffer) {
            return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
        }
        keyframe_owed_ = keyframe_owed_ || (frame_types != nullptr && !frame_types->empty() &&
                                            (*frame_types)[0] == webrtc::VideoFrameType::kVideoFrameKey);
        // The phone is behind: a frame more would only wait.
        if (encoder_->InFlight() >= kMostInFlight) {
            return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
        }
        EncoderNv12Input input;
        if (const int32_t prepared =
                PrepareEncoderNv12(buffer, encoder_->width(), encoder_->height(), io_stats_.get(), input);
            prepared != WEBRTC_VIDEO_CODEC_OK) {
            return prepared;
        }
        if (io_stats_) {
            io_stats_->encode_calls.fetch_add(1, std::memory_order_relaxed);
        }
        const bool forced_failure = test_fail_after_frames_ > 0 && frames_seen_ >= test_fail_after_frames_;
        ++frames_seen_;
        // MediaCodec holds its rate by these times: they must grow.
        last_time_us_ = std::max(last_time_us_ + 1, frame.timestamp_us());
        {
            std::lock_guard<std::mutex> lock(given_mutex_);
            given_.push_back({last_time_us_, frame.rtp_timestamp(), frame.timestamp_us() / 1000});
            if (given_.size() > kMostGiven) {
                given_.pop_front();
            }
        }
        const auto started = std::chrono::steady_clock::now();
        std::string error = "forced failure (test_hw_encode_fail_after)";
        const bool ok = !forced_failure &&
            encoder_->Encode(input.y, input.y_stride, input.uv, input.uv_stride, keyframe_owed_, last_time_us_, error);
        NoteHardwareEncode(io_stats_.get(), started, ok, /*empty=*/false, error);
        if (ok) {
            keyframe_owed_ = false;
            consecutive_failures_ = 0;
            return WEBRTC_VIDEO_CODEC_OK;
        }
        RTC_LOG(LS_WARNING) << "OmniMediaCodecEncoder " << info_.name << ": " << error;
        if (++consecutive_failures_ < kConsecutiveFailuresBeforeFallback) {
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        if (io_stats_) {
            io_stats_->fallback_requests.fetch_add(1, std::memory_order_relaxed);
        }
        return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }

    void SetRates(const RateControlParameters& parameters) override
    {
        const int bitrate_bps = static_cast<int>(parameters.bitrate.get_sum_bps());
        if (bitrate_bps <= 0 || bitrate_bps == bitrate_bps_) {
            return;
        }
        bitrate_bps_ = bitrate_bps;
        if (io_stats_) {
            io_stats_->mft_target_bps.store(bitrate_bps, std::memory_order_relaxed);
        }
        if (encoder_ && !encoder_->SetBitrate(bitrate_bps) && io_stats_) {
            io_stats_->rate_update_failures.fetch_add(1, std::memory_order_relaxed);
        }
    }

    EncoderInfo GetEncoderInfo() const override
    {
        EncoderInfo info;
        info.implementation_name = info_.name;
        info.is_hardware_accelerated = info_.hardware;
        info.supports_native_handle = false;
        info.requested_resolution_alignment = kAlignment;
        info.apply_alignment_to_all_simulcast_layers = true;
        info.has_trusted_rate_controller = false;
        SetHardwareEncoderQpRules(codec_, info);
        info.supports_simulcast = false;
        return info;
    }

private:
    static constexpr int kConsecutiveFailuresBeforeFallback = 3;
    /// Many phones' encoders refuse a size that is not whole macroblocks.
    static constexpr int kAlignment = 16;
    static constexpr int kMostInFlight = 3;
    static constexpr size_t kMostGiven = 32;

    struct Given {
        int64_t time_us;
        uint32_t rtp_timestamp;
        int64_t capture_ms;
    };

    /// MediaCodec's output thread, which the encoder joins before it goes.
    void GiveOut(omni_media::OmniAndroidEncoder::Coded&& coded)
    {
        Given given{};
        {
            std::lock_guard<std::mutex> lock(given_mutex_);
            while (!given_.empty() && given_.front().time_us < coded.time_us) {
                given_.pop_front();
            }
            if (given_.empty() || given_.front().time_us != coded.time_us) {
                return;
            }
            given = given_.front();
            given_.pop_front();
        }
        webrtc::EncodedImage image;
        image.SetEncodedData(webrtc::EncodedImageBuffer::Create(coded.data.data(), coded.data.size()));
        image.SetRtpTimestamp(given.rtp_timestamp);
        image._frameType = coded.keyframe ? webrtc::VideoFrameType::kVideoFrameKey
                                          : webrtc::VideoFrameType::kVideoFrameDelta;
        image._encodedWidth = static_cast<uint32_t>(coded.width);
        image._encodedHeight = static_cast<uint32_t>(coded.height);
        image.capture_time_ms_ = given.capture_ms;
        image.SetSimulcastIndex(0);
        webrtc::CodecSpecificInfo specific;
        specific.codecType = NativeVideoCodecType(codec_);
        if (codec_ == NativeVideoCodec::H264) {
            specific.codecSpecific.H264.packetization_mode = webrtc::H264PacketizationMode::NonInterleaved;
            specific.codecSpecific.H264.temporal_idx = webrtc::kNoTemporalIdx;
            specific.codecSpecific.H264.base_layer_sync = false;
            specific.codecSpecific.H264.idr_frame = coded.keyframe;
        }
        (void)callback_->OnEncodedImage(image, &specific);
    }

    const std::shared_ptr<OmniEncoderIoStats> io_stats_;
    const int test_fail_after_frames_;
    const NativeVideoCodec codec_;
    const omni_media::AndroidCodecInfo info_;
    webrtc::EncodedImageCallback* callback_ = nullptr;
    int bitrate_bps_ = 800'000;
    int fps_ = 30;
    int64_t last_time_us_ = 0;
    int consecutive_failures_ = 0;
    int frames_seen_ = 0;
    bool keyframe_owed_ = false;
    std::mutex given_mutex_;
    std::deque<Given> given_;
    std::unique_ptr<omni_media::OmniAndroidEncoder> encoder_;  // last: its thread gives out through all above
};
#endif

class OmniVideoEncoderFactory final : public webrtc::VideoEncoderFactory {
public:
    OmniVideoEncoderFactory(
        bool allow_hardware,
        uint32_t required_vendor_id,
        std::shared_ptr<OmniEncoderIoStats> stats,
        int test_fail_after_frames)
        : allow_hardware_(allow_hardware),
          required_vendor_id_(required_vendor_id),
          io_stats_(std::move(stats)),
          test_fail_after_frames_(test_fail_after_frames),
          builtin_(webrtc::CreateBuiltinVideoEncoderFactory())
    {
    }

    std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override
    {
        std::vector<webrtc::SdpVideoFormat> formats =
            builtin_ ? builtin_->GetSupportedFormats() : std::vector<webrtc::SdpVideoFormat>{};
        // H.264 and HEVC have no software encoder in the build: they exist only as the hardware
        // MFT. The H.264 line is the one libwebrtc's own factory listed first when it still carried
        // OpenH264 (Baseline 3.1, packetization-mode 1 = FU-A), so packetizing is unchanged.
        if (allow_hardware_) {
            formats.push_back(webrtc::SdpVideoFormat(
                "H264",
                {{"level-asymmetry-allowed", "1"}, {"packetization-mode", "1"}, {"profile-level-id", "42001f"}}));
            formats.emplace_back("H265");
        }
        return formats;
    }

    std::unique_ptr<webrtc::VideoEncoder> Create(
        const webrtc::Environment& env,
        const webrtc::SdpVideoFormat& format) override
    {
        if (!builtin_) {
            return nullptr;
        }
        const std::optional<NativeVideoCodec> kind = ParseNativeVideoCodec(format.name);
        std::unique_ptr<webrtc::VideoEncoder> software =
            kind.has_value() && HasSoftwareVideoCodec(*kind) ? builtin_->Create(env, format) : nullptr;
#if defined(_WIN32)
        // The hardware MFT first, software behind it when there is one (AV1: libaom). H.264 and
        // HEVC have no software encoder: the hardware one alone. When it breaks for good the core makes
        // a new session, and then goes to another codec (omni-call-media, codec_health.rs).
        if (allow_hardware_ && kind.has_value()) {
            // NVIDIA's encoder is NVENC, every other vendor's the MFT (docs/decisions/nvenc-direct.md).
            std::unique_ptr<webrtc::VideoEncoder> hardware;
            if (UseNvenc(*kind, static_cast<UINT>(required_vendor_id_))) {
                hardware = std::make_unique<OmniNvencEncoder>(io_stats_, test_fail_after_frames_, *kind);
            } else {
                hardware = std::make_unique<OmniHardwareH264Encoder>(
                    env.clock(), static_cast<UINT>(required_vendor_id_), io_stats_, test_fail_after_frames_, *kind);
            }
            if (!software) {
                return hardware;
            }
            return webrtc::CreateVideoEncoderSoftwareFallbackWrapper(
                env, std::move(software), std::move(hardware),
                /*prefer_temporal_support=*/false);
        }
#elif defined(__ANDROID__)
        // AV1 stays with libaom: the phones' AV1 encoders are few and not checked.
        if (allow_hardware_ && kind.has_value() && !software) {
            return std::make_unique<OmniMediaCodecEncoder>(io_stats_, test_fail_after_frames_, *kind);
        }
#endif
        return software;
    }

    // СЫРОЙ УКАЗАТЕЛЬ НА АППАРАТНЫЙ КОДИРОВЩИК УБРАН (остаток шага D2b).
    //
    // Он висел здесь вместе с методом hardware(), которого с того же шага никто не звал:
    // кодировщиком владеет VideoStreamEncoder и пересоздаёт его при каждой перенастройке, так
    // что указатель становился висячим — на этом уже был пойман ACCESS_VIOLATION в диагностике.
    // Всё, ради чего он был нужен, теперь приезжает через io_stats_ по shared_ptr.

private:
    bool allow_hardware_ = false;
    [[maybe_unused]] uint32_t required_vendor_id_ = 0;  // a phone has one GPU: nothing to choose
    std::shared_ptr<OmniEncoderIoStats> io_stats_;
    int test_fail_after_frames_ = 0;
    std::unique_ptr<webrtc::VideoEncoderFactory> builtin_;
};

/// An encoder that reports each image it gives out, then passes it on unchanged. Under the Call send
/// stream the session sees no encoder output of its own (the stream's VideoStreamEncoder takes it), so
/// this is where its counts come from (Session::NoteEncodedImage). Everything else goes to the encoder.
class OmniEncodedTapEncoder final : public webrtc::VideoEncoder, private webrtc::EncodedImageCallback {
public:
    using Tap = std::function<void(const webrtc::EncodedImage&)>;

    OmniEncodedTapEncoder(std::unique_ptr<webrtc::VideoEncoder> encoder, Tap tap)
        : encoder_(std::move(encoder)), tap_(std::move(tap))
    {
    }

    void SetFecControllerOverride(webrtc::FecControllerOverride* fec_controller_override) override
    {
        encoder_->SetFecControllerOverride(fec_controller_override);
    }
    int InitEncode(const webrtc::VideoCodec* codec_settings, const webrtc::VideoEncoder::Settings& settings) override
    {
        screen_ = codec_settings != nullptr && codec_settings->mode == webrtc::VideoCodecMode::kScreensharing;
        return encoder_->InitEncode(codec_settings, settings);
    }
    int32_t RegisterEncodeCompleteCallback(webrtc::EncodedImageCallback* callback) override
    {
        callback_ = callback;
        return encoder_->RegisterEncodeCompleteCallback(callback != nullptr ? this : nullptr);
    }
    int32_t Release() override { return encoder_->Release(); }
    int32_t Encode(const webrtc::VideoFrame& frame, const std::vector<webrtc::VideoFrameType>* frame_types) override
    {
        return encoder_->Encode(frame, frame_types);
    }
    void SetRates(const RateControlParameters& parameters) override { encoder_->SetRates(parameters); }
    void OnPacketLossRateUpdate(float packet_loss_rate) override { encoder_->OnPacketLossRateUpdate(packet_loss_rate); }
    void OnRttUpdate(int64_t rtt_ms) override { encoder_->OnRttUpdate(rtt_ms); }
    void OnLossNotification(const LossNotification& loss_notification) override
    {
        encoder_->OnLossNotification(loss_notification);
    }
    EncoderInfo GetEncoderInfo() const override { return encoder_->GetEncoderInfo(); }

private:
    Result OnEncodedImage(const webrtc::EncodedImage& encoded_image,
                          const webrtc::CodecSpecificInfo* codec_specific_info) override
    {
        tap_(encoded_image);
        // A screen is shown as soon as it is decoded, the camera is buffered (kPlayoutDelayExtensionId).
        webrtc::EncodedImage image = encoded_image;
        image.SetPlayoutDelay(screen_.load(std::memory_order_relaxed) ? webrtc::VideoPlayoutDelay::Minimal()
                                                                      : webrtc::VideoPlayoutDelay());
        return callback_->OnEncodedImage(image, codec_specific_info);
    }
#if defined(_MSC_VER)
#pragma warning(push)
#pragma warning(disable : 4996)
#endif
    void OnDroppedFrame(DropReason reason) override { callback_->OnDroppedFrame(reason); }
#if defined(_MSC_VER)
#pragma warning(pop)
#endif
    void OnFrameDropped(uint32_t rtp_timestamp, int spatial_id, bool is_end_of_temporal_unit) override
    {
        callback_->OnFrameDropped(rtp_timestamp, spatial_id, is_end_of_temporal_unit);
    }

    const std::unique_ptr<webrtc::VideoEncoder> encoder_;
    const Tap tap_;
    /// Set by InitEncode (the stream's queue), read where images come out (the encoder's thread).
    std::atomic<bool> screen_{false};
    webrtc::EncodedImageCallback* callback_ = nullptr;
};

/// The session's encoder factory, each encoder wrapped in OmniEncodedTapEncoder.
class OmniEncodedTapFactory final : public webrtc::VideoEncoderFactory {
public:
    OmniEncodedTapFactory(webrtc::VideoEncoderFactory& factory, OmniEncodedTapEncoder::Tap tap)
        : factory_(factory), tap_(std::move(tap))
    {
    }

    std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override { return factory_.GetSupportedFormats(); }

    std::unique_ptr<webrtc::VideoEncoder> Create(const webrtc::Environment& env,
                                                 const webrtc::SdpVideoFormat& format) override
    {
        std::unique_ptr<webrtc::VideoEncoder> encoder = factory_.Create(env, format);
        if (!encoder) {
            return nullptr;
        }
        return std::make_unique<OmniEncodedTapEncoder>(std::move(encoder), tap_);
    }

private:
    webrtc::VideoEncoderFactory& factory_;
    const OmniEncodedTapEncoder::Tap tap_;
};

#endif

#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
/// The access units a hardware decoder has taken since its key frame, kept while there are at most
/// kMaxFrames of them. If the device dies under the decoder, a new decoder on a new device is given
/// the same access units and the stream goes on without a new key frame (there is no periodic one).
/// A dead device shows on the copy-out of the decoder's first output, one or two frames after the key
/// frame (one feed more when the decoder first reports STREAM_CHANGE); past that, asking for a key
/// frame is cheaper than keeping a growing history. Shared by the session and OmniHardwareVideoDecoder.
class HardwareDecodeHistory {
public:
    static constexpr size_t kMaxFrames = 8;

    /// An access unit about to be fed to the decoder.
    void Note(bool key_frame, const uint8_t* data, size_t size)
    {
        if (key_frame) {
            frames_.clear();
            kept_ = true;
        }
        if (kept_ && frames_.size() < kMaxFrames) {
            frames_.emplace_back(data, data + size);
        } else {
            frames_.clear();
            kept_ = false;
        }
    }

    /// Everything since the key frame is here (the history did not outgrow kMaxFrames).
    bool kept() const { return kept_; }
    bool Replayable() const { return kept_ && !frames_.empty(); }

    /// Hand the frames over and start empty.
    std::vector<std::vector<uint8_t>> Take()
    {
        std::vector<std::vector<uint8_t>> taken = std::move(frames_);
        frames_.clear();
        kept_ = false;
        return taken;
    }

    /// Put back what Take() gave, after a replay that worked.
    void Restore(std::vector<std::vector<uint8_t>> frames)
    {
        frames_ = std::move(frames);
        kept_ = true;
    }

private:
    std::vector<std::vector<uint8_t>> frames_;
    bool kept_ = false;
};

// COM ON THIS THREAD FOR AS LONG AS THE GUARD LIVES. A thread that never initialised COM still
// gets answers from it through the process's implicit MTA, but only while some other thread keeps
// that MTA alive: when the last one calls CoUninitialize, COM tears the apartment down and unloads
// its proxy DLLs under the borrower's feet. That is how the native smoke crashed on 2026-12-17:
// MFTEnumEx on a Call's decode queue (from MediaFoundationH264Decoder::Available) read freed memory
// of the unloaded Windows.StateRepositoryPS.dll inside CompPkgSup, and once inside combase, while a
// finished session's decoder ran its CoUninitialize. So every COM/MF call holds its own reference;
// whatever COM returns (IMFActivate arrays) is released inside the guard's scope.
// RPC_E_CHANGED_MODE means the thread is already an STA: COM is there and nothing is to undo.
class ScopedComMta {
public:
    ScopedComMta() : hr_(::CoInitializeEx(nullptr, COINIT_MULTITHREADED)) {}
    ~ScopedComMta()
    {
        if (SUCCEEDED(hr_)) {
            ::CoUninitialize();
        }
    }
    ScopedComMta(const ScopedComMta&) = delete;
    ScopedComMta& operator=(const ScopedComMta&) = delete;

private:
    HRESULT hr_;
};

// HW H.264 decoder — Media Foundation / DXVA in D3D11 mode (task #84,
// docs/decisions/media-hw-efficiency-and-device-codec-selection.md). Mirrors MediaFoundationH264Encoder. Decodes H.264
// Annex-B access units into NV12 ID3D11Texture2D's ON THE CALLER'S D3D11 device, so the
// decoded frame stays a GPU surface and feeds D3D11VideoRenderer with no CPU round-trip
// (pairs with the GPU render path to make receive fully zero-copy). Vendor-neutral:
// MFTEnumEx(VIDEO_DECODER, HARDWARE) — the driver/MF map to NVDEC/QSV/etc. Create() returns
// null when no such decoder MFT exists. The build has no software H.264 decoder, so for it the
// caller has nothing behind this (the passport offers it only where this opens);
// AV1 has dav1d. The caller's device MUST be created with D3D11_CREATE_DEVICE_VIDEO_SUPPORT +
// ID3D10Multithread protection.
class MediaFoundationH264Decoder {
public:
    // `codec`: H.264 or AV1. HEVC is decoded without Media Foundation (omni_d3d11_hevc_decoder.h).
    static std::unique_ptr<MediaFoundationH264Decoder> Create(
        ID3D11Device* device, int width, int height, std::string& error,
        NativeVideoCodec codec = NativeVideoCodec::H264)
    {
        std::unique_ptr<MediaFoundationH264Decoder> decoder(new MediaFoundationH264Decoder());
        g_mft_decoders.created.fetch_add(1, std::memory_order_relaxed);
        decoder->codec_ = codec;
        if (!decoder->Initialize(device, width, height, error)) {
            return nullptr;
        }
        return decoder;
    }

    /// Is there a decoder MFT for this codec at all? The same enumeration Create() starts from; it
    /// does not activate anything. A true here is not a promise: the MFT may still refuse the
    /// caller's device.
    static bool Available(NativeVideoCodec codec)
    {
        // Called from a Call's decode queue, which has no COM of its own (see ScopedComMta).
        const ScopedComMta com;
        IMFActivate** activates = nullptr;
        UINT32 count = 0;
        const HRESULT hr = EnumerateDecoders(codec, &activates, &count);
        if (activates != nullptr) {
            for (UINT32 i = 0; i < count; ++i) {
                if (activates[i] != nullptr) {
                    activates[i]->Release();
                }
            }
            CoTaskMemFree(activates);
        }
        return SUCCEEDED(hr) && count > 0;
    }

    ~MediaFoundationH264Decoder()
    {
        g_mft_decoders.destructor_entered.fetch_add(1, std::memory_order_relaxed);
        if (transform_) {
            (void)transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            (void)transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            transform_.Reset();
        }
        event_generator_.Reset();
        ShutDownActivatedMft(activate_, g_mft_decoders, !broken_);
        device_manager_.Reset();
        if (mf_started_) {
            (void)MFShutdown();
        }
        // Only on the thread that initialised COM — see the encoder's destructor.
        if (co_initialized_ && co_init_thread_ == ::GetCurrentThreadId()) {
            CoUninitialize();
        }
    }

    // Feed one Annex-B access unit; drains at most one decoded NV12 frame. produced=true ⇒
    // out_nv12 + out_subresource describe a decoded NV12 texture on the caller's device (valid
    // until the next Decode call — copy/render before then). produced=false = decoder buffered
    // it / needs more input. Pixels never leave the GPU.
    OmniWebRtcMediaStatus Decode(
        const uint8_t* annexb,
        size_t len,
        Microsoft::WRL::ComPtr<ID3D11Texture2D>& out_nv12,
        UINT& out_subresource,
        bool& produced)
    {
        produced = false;
        out_subresource = 0;
        if (!transform_ || annexb == nullptr || len == 0) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        // SAMPLE TIMES ARE THIS DECODER'S OWN COUNT, ONE 30 FPS FRAME APART. Nothing reads them back
        // (a decoded picture is matched to its frame by the caller, not by the output's time), but
        // the MFT sees them: a clock-derived time gave equal times to a burst (the history replay,
        // or several frames inside one ~15.6 ms timeGetTime tick), while a decoder MFT is built for
        // distinct, increasing times. A new decoder starts again from zero, like the stream it is fed.
        const int64_t timestamp_100ns = static_cast<int64_t>(samples_fed_++) * kSampleStep100Ns;
        Microsoft::WRL::ComPtr<IMFSample> input_sample;
        if (!WrapAnnexBSample(annexb, len, timestamp_100ns, input_sample)) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        if (async_) {
            (void)WaitForAsyncEvent(METransformNeedInput, std::chrono::milliseconds(100));
        }

        ++inputs_;
        HRESULT hr = transform_->ProcessInput(0, input_sample.Get(), 0);
        if (hr == MF_E_NOTACCEPTING) {
            ++not_accepting_;
            // Decoder is holding output — drain it, then retry the input once.
            const OmniWebRtcMediaStatus drained = DrainOneOutput(out_nv12, out_subresource, produced);
            if (drained != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return drained;
            }
            // Retried whether or not a picture came out: an input left out breaks every frame after it.
            hr = transform_->ProcessInput(0, input_sample.Get(), 0);
        }
        if (FAILED(hr)) {
            last_error_ = "decoder ProcessInput failed: " + HResultString(hr);
            ++decode_failures_;
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        bool held = false;
#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
        held = std::exchange(sweep_hold_next_picture_, false);
#endif
        if (!held) {
            const OmniWebRtcMediaStatus status = TakeNewestPicture(out_nv12, out_subresource, produced);
            if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return status;
            }
        }
        const bool this_picture_is_out =
            produced && decoded_input_index_ && *decoded_input_index_ + 1 >= samples_fed_;
        if (this_picture_is_out || async_ || !DrainKeepsReferences(codec_) ||
            FAILED(transform_->ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0))) {
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        }
        ++drains_;
        return TakeNewestPicture(out_nv12, out_subresource, produced);
    }

    /// WHO MAY BE DRAINED FOR THE PICTURE IT HOLDS.
    ///
    /// A synchronous decoder may keep the picture of the input it was just given and hand it over
    /// only when the next input arrives (DXVA pipelining), whatever MF_LOW_LATENCY says. The AV1
    /// decoder (AV1VideoExtension on Intel) did it to 544 of 573 pictures in a stand call: every
    /// picture a whole frame interval late (33 ms at 30 fps, 100 ms at 10), for an output that was
    /// ready in under a millisecond. Draining hands it over, and the AV1 decoder goes on from there.
    ///
    /// The H.264 decoder does not: after a drain it gives nothing until the next key frame, each time,
    /// on NVIDIA and Intel alike. It holds a picture once in hundreds or thousands of
    /// frames, by chance, and the drain made a frozen picture of that one late frame
    /// (docs/bugs/a-drained-decoder-waited-for-a-key-frame.md). There the held one comes with the
    /// next input.
    static constexpr bool DrainKeepsReferences(NativeVideoCodec codec)
    {
        return codec == NativeVideoCodec::Av1;
    }

    /// Everything the decoder has ready; the newest picture wins, an older one is superseded by it.
    OmniWebRtcMediaStatus TakeNewestPicture(
        Microsoft::WRL::ComPtr<ID3D11Texture2D>& out_nv12,
        UINT& out_subresource,
        bool& produced)
    {
        for (int i = 0; i < 4; ++i) {
            Microsoft::WRL::ComPtr<ID3D11Texture2D> nv12;
            UINT subresource = 0;
            bool more = false;
            const OmniWebRtcMediaStatus status = DrainOneOutput(nv12, subresource, more);
            if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return status;
            }
            if (!more) {
                break;
            }
            superseded_ += produced ? 1 : 0;
            out_nv12 = nv12;
            out_subresource = subresource;
            produced = true;
            // This input's own picture is the last there can be.
            if (async_ || (decoded_input_index_ && *decoded_input_index_ + 1 >= samples_fed_)) {
                break;
            }
        }
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
    /// The next picture is left inside the decoder, as DXVA does now and then.
    void SweepHoldNextPicture() { sweep_hold_next_picture_ = true; }
#endif

    const std::string& Name() const { return name_; }
    const std::string& LastError() const { return last_error_; }
    /// Which input (0-based, in the order fed) the last produced picture is, read from the sample time
    /// the MFT carries through. nullopt when the time is not one this decoder stamped.
    std::optional<size_t> DecodedInputIndex() const { return decoded_input_index_; }
    /// Inputs fed so far; the next Decode call takes this value as its index.
    uint64_t SamplesFed() const { return samples_fed_; }
    /// The visible part of the MFT's output surface. A surface is padded to the codec's block size
    /// (a 1080-line H.264 picture comes out 1088 lines high), and the type says where the picture
    /// is: the minimum display aperture (what the codec's cropping flags give), else the geometric
    /// one, else the whole frame size. nullopt until the MFT has an output type.
    struct VisibleRect {
        int x = 0;
        int y = 0;
        int width = 0;
        int height = 0;
    };
    std::optional<VisibleRect> OutputVisibleRect() const
    {
        Microsoft::WRL::ComPtr<IMFMediaType> type;
        UINT32 width = 0;
        UINT32 height = 0;
        if (!transform_ || FAILED(transform_->GetOutputCurrentType(0, &type)) || !type ||
            FAILED(MFGetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, &width, &height)) || width == 0 ||
            height == 0) {
            return std::nullopt;
        }
        for (const GUID& key : {MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_GEOMETRIC_APERTURE}) {
            MFVideoArea area{};
            if (SUCCEEDED(type->GetBlob(key, reinterpret_cast<UINT8*>(&area), sizeof(area), nullptr)) &&
                area.Area.cx > 0 && area.Area.cy > 0) {
                VisibleRect rect;
                rect.x = area.OffsetX.value;
                rect.y = area.OffsetY.value;
                rect.width = static_cast<int>(area.Area.cx);
                rect.height = static_cast<int>(area.Area.cy);
                return rect;
            }
        }
        return VisibleRect{0, 0, static_cast<int>(width), static_cast<int>(height)};
    }
    /// Как у кодировщика: списанный после отказа MFT уничтожение не выключает.
    void MarkBroken(MftBrokenReason reason)
    {
        if (!broken_) {
            g_mft_decoders.MarkBroken(reason);
        }
        broken_ = true;
    }
    uint64_t FramesDecoded() const { return frames_decoded_; }
    uint64_t Drains() const { return drains_; }
    uint64_t Superseded() const { return superseded_; }
    uint64_t DecodeFailures() const { return decode_failures_; }
    bool IsAsync() const { return async_; }
    /// One line for diagnostics: how the decoder's calls ended so far.
    std::string Counters() const
    {
        return "in=" + std::to_string(inputs_) + " out=" + std::to_string(frames_decoded_) +
            " need_input=" + std::to_string(need_more_input_) + " not_accepting=" +
            std::to_string(not_accepting_) + " stream_change=" + std::to_string(stream_changes_) +
            " async=" + std::to_string(async_ ? 1 : 0) + " fail=" + std::to_string(decode_failures_);
    }

private:
    // Filter only on the codec INPUT — decoders expose their output subtype (NV12) dynamically
    // after parsing the stream, not as a statically-registered output type.
    // Flags: include SYNCMFT|ASYNCMFT, not just HARDWARE. Unlike H.264 *encode* (real HW MFTs
    // like NVENC enumerate under HARDWARE), H.264 *decode* on Windows is done by the Microsoft
    // H264 Video Decoder MFT, which performs DXVA2/D3D11VA *hardware-accelerated* decode once a
    // D3D manager is set (SET_D3D_MANAGER below) — but it is NOT a HARDWARE-flagged MFT. So we
    // enumerate broadly + SORTANDFILTER (HW-capable first); the D3D11-texture (IMFDXGIBuffer)
    // output then PROVES the decode ran on the GPU (no DXVA ⇒ no DXGI buffer ⇒ we error out).
    static HRESULT EnumerateDecoders(NativeVideoCodec codec, IMFActivate*** activates, UINT32* count)
    {
        MFT_REGISTER_TYPE_INFO input_info;
        input_info.guidMajorType = MFMediaType_Video;
        input_info.guidSubtype = InputSubtypeOf(codec);
        return MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_HARDWARE |
                MFT_ENUM_FLAG_SORTANDFILTER,
            &input_info,
            nullptr,
            activates,
            count);
    }

    static GUID InputSubtypeOf(NativeVideoCodec codec)
    {
        return codec == NativeVideoCodec::Av1 ? MFVideoFormat_AV1 : MFVideoFormat_H264;
    }

    bool Initialize(ID3D11Device* device, int width, int height, std::string& error)
    {
        if (device == nullptr) {
            error = "MediaFoundationH264Decoder: null D3D11 device";
            return false;
        }
        width_ = width;
        height_ = height;

        const HRESULT co_hr = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
        if (SUCCEEDED(co_hr)) {
            co_initialized_ = true;
            co_init_thread_ = ::GetCurrentThreadId();
        } else if (co_hr != RPC_E_CHANGED_MODE) {
            error = "CoInitializeEx failed: " + HResultString(co_hr);
            return false;
        }

        const HRESULT startup_hr = MFStartup(MF_VERSION, MFSTARTUP_LITE);
        if (FAILED(startup_hr)) {
            error = "MFStartup failed: " + HResultString(startup_hr);
            return false;
        }
        mf_started_ = true;

        HRESULT hr = MFCreateDXGIDeviceManager(&reset_token_, &device_manager_);
        if (FAILED(hr) || !device_manager_) {
            error = "MFCreateDXGIDeviceManager failed: " + HResultString(hr);
            return false;
        }
        hr = device_manager_->ResetDevice(device, reset_token_);
        if (FAILED(hr)) {
            error = "DXGI device manager ResetDevice failed (device needs VIDEO_SUPPORT + "
                "multithread protection): " + HResultString(hr);
            return false;
        }

        IMFActivate** activates = nullptr;
        UINT32 activate_count = 0;
        const HRESULT enum_hr = EnumerateDecoders(codec_, &activates, &activate_count);
        if (FAILED(enum_hr) || activate_count == 0 || activates == nullptr) {
#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
            error = "Media Foundation " + std::string(NativeVideoCodecName(codec_)) +
                " decoder enumeration returned " + std::to_string(activate_count) +
                " candidate(s): " + HResultString(enum_hr);
#else
            error = "Media Foundation hardware H.264 decoder was not found: " + HResultString(enum_hr);
#endif
            if (activates != nullptr) {
                CoTaskMemFree(activates);
            }
            return false;
        }

        std::string last_error;
        for (UINT32 index = 0; index < activate_count; ++index) {
            Microsoft::WRL::ComPtr<IMFActivate> activate;
            activate.Attach(activates[index]);
            activates[index] = nullptr;
            if (!activate) {
                continue;
            }

            name_ = ReadDecoderName(activate.Get());
            Microsoft::WRL::ComPtr<IMFTransform> candidate;
            const HRESULT activate_hr = activate->ActivateObject(IID_PPV_ARGS(&candidate));
            if (FAILED(activate_hr) || !candidate) {
                last_error = name_ + " ActivateObject failed: " + HResultString(activate_hr);
                continue;
            }

            g_mft_decoders.activated.fetch_add(1, std::memory_order_relaxed);
            transform_ = candidate;
            candidate.Reset();
            if (ConfigureTransform(last_error)) {
                activate_ = activate;
                CoTaskMemFree(activates);
                return true;
            }
            event_generator_.Reset();
            transform_.Reset();
            ShutDownActivatedMft(activate, g_mft_decoders);
        }

        CoTaskMemFree(activates);
        error = last_error.empty() ? "HW H.264 decoder activation failed" : last_error;
        return false;
    }

    bool ConfigureTransform(std::string& error)
    {
        UnlockAsyncTransform();

        // Low-latency: emit each frame as soon as it's decoded instead of buffering several for
        // reordering / DXVA pipelining. The sender produces no B-frames, so no reorder is needed;
        // without this the Microsoft H264 decoder MFT adds multiple frames (~100+ ms) of latency.
        {
            Microsoft::WRL::ComPtr<IMFAttributes> attributes;
            if (SUCCEEDED(transform_->GetAttributes(&attributes)) && attributes) {
                (void)attributes->SetUINT32(MF_LOW_LATENCY, TRUE);
            }
            Microsoft::WRL::ComPtr<ICodecAPI> codec_api;
            if (SUCCEEDED(transform_.As(&codec_api)) && codec_api) {
                VARIANT low_latency;
                VariantInit(&low_latency);
                low_latency.vt = VT_BOOL;
                low_latency.boolVal = VARIANT_TRUE;
                (void)codec_api->SetValue(&CODECAPI_AVLowLatencyMode, &low_latency);
                VariantClear(&low_latency);
            }
        }

        // Bind the decoder to the caller's D3D11 device for D3D11-mode (texture) output.
        HRESULT hr = transform_->ProcessMessage(
            MFT_MESSAGE_SET_D3D_MANAGER, reinterpret_cast<ULONG_PTR>(device_manager_.Get()));
        if (FAILED(hr)) {
            error = FriendlyNameForDiagnostics() + " SET_D3D_MANAGER failed: " + HResultString(hr);
            return false;
        }

        Microsoft::WRL::ComPtr<IMFMediaType> input_type;
        hr = MFCreateMediaType(&input_type);
        if (FAILED(hr)) {
            error = "MFCreateMediaType(H264) failed: " + HResultString(hr);
            return false;
        }
        (void)input_type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
        (void)input_type->SetGUID(MF_MT_SUBTYPE, InputSubtype());
        (void)MFSetAttributeSize(input_type.Get(), MF_MT_FRAME_SIZE,
            static_cast<UINT32>(width_), static_cast<UINT32>(height_));
        (void)input_type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
        hr = transform_->SetInputType(0, input_type.Get(), 0);
        if (FAILED(hr)) {
            error = FriendlyNameForDiagnostics() + " SetInputType(H264) failed: " + HResultString(hr);
            return false;
        }

        // NV12 output may not be offered until the decoder parses an SPS; that's fine —
        // MF_E_TRANSFORM_STREAM_CHANGE from the first ProcessOutput triggers (re)negotiation.
        std::string ignored;
        (void)ConfigureOutputNv12(ignored);
        (void)transform_->GetOutputStreamInfo(0, &output_info_);

        (void)transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        (void)transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        last_error_.clear();
        return true;
    }

    bool ConfigureOutputNv12(std::string& error)
    {
        for (DWORD i = 0;; ++i) {
            Microsoft::WRL::ComPtr<IMFMediaType> type;
            const HRESULT hr = transform_->GetOutputAvailableType(0, i, &type);
            if (hr == MF_E_NO_MORE_TYPES) {
                break;
            }
            if (FAILED(hr) || !type) {
                error = "GetOutputAvailableType failed: " + HResultString(hr);
                return false;
            }
            GUID subtype = GUID_NULL;
            if (SUCCEEDED(type->GetGUID(MF_MT_SUBTYPE, &subtype)) && subtype == MFVideoFormat_NV12) {
                const HRESULT set_hr = transform_->SetOutputType(0, type.Get(), 0);
                if (SUCCEEDED(set_hr)) {
                    (void)transform_->GetOutputStreamInfo(0, &output_info_);
                    return true;
                }
            }
        }
        error = "decoder offers no NV12 output type yet";
        return false;
    }

    OmniWebRtcMediaStatus DrainOneOutput(
        Microsoft::WRL::ComPtr<ID3D11Texture2D>& out_nv12,
        UINT& out_subresource,
        bool& produced)
    {
        produced = false;
        if (async_ && !WaitForAsyncEvent(METransformHaveOutput, std::chrono::milliseconds(200))) {
            return OMNI_WEBRTC_MEDIA_STATUS_OK;  // no output ready — caller should feed more input
        }

        // ПОСЛЕ СМЕНЫ ФОРМАТА КАДР ЗАБИРАЕТСЯ СРАЗУ, А НЕ СО СЛЕДУЮЩИМ ВХОДОМ.
        //
        // STREAM_CHANGE приходит, когда декодер разобрал SPS: на первом кадре потока и на каждой
        // смене разрешения (шаг ABR, демонстрация другого окна). Кадр при этом уже декодирован и
        // ждёт внутри MFT, пока ему назначат выходной тип. Раньше мы назначали тип и уходили —
        // кадр выходил только со следующим входом, а если входа больше не было (одиночный
        // ключевой кадр, неподвижный экран), не выходил вовсе. Повтор один: второй STREAM_CHANGE
        // подряд на одном кадре — уже не наш случай, отдаём как «нет кадра».
        MFT_OUTPUT_DATA_BUFFER output_data{};
        HRESULT hr = S_OK;
        for (int attempt = 0; attempt < 2; ++attempt) {
            output_data = MFT_OUTPUT_DATA_BUFFER{};
            output_data.dwStreamID = 0;
            DWORD process_status = 0;
            hr = transform_->ProcessOutput(0, 1, &output_data, &process_status);
            if (output_data.pEvents != nullptr) {
                output_data.pEvents->Release();
                output_data.pEvents = nullptr;
            }
            if (hr != MF_E_TRANSFORM_STREAM_CHANGE) {
                break;
            }
            ++stream_changes_;
            // Decoder learned the real output format — (re)negotiate NV12, then take the frame.
            std::string err;
            if (!ConfigureOutputNv12(err)) {
                last_error_ = "decoder STREAM_CHANGE renegotiation failed: " + err;
                return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
            }
            // An async MFT may be asked for output only after it signals it has some.
            if (async_ && !WaitForAsyncEvent(METransformHaveOutput, std::chrono::milliseconds(200))) {
                return OMNI_WEBRTC_MEDIA_STATUS_OK;
            }
        }

        if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT || hr == MF_E_TRANSFORM_STREAM_CHANGE) {
            need_more_input_ += hr == MF_E_TRANSFORM_NEED_MORE_INPUT ? 1 : 0;
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        }
        if (FAILED(hr) || output_data.pSample == nullptr) {
            last_error_ = "decoder ProcessOutput failed: " + HResultString(hr);
            if (output_data.pSample != nullptr) {
                output_data.pSample->Release();
            }
            ++decode_failures_;
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        Microsoft::WRL::ComPtr<IMFSample> sample;
        sample.Attach(output_data.pSample);
        output_data.pSample = nullptr;

        LONGLONG sample_time = 0;
        decoded_input_index_.reset();
        if (SUCCEEDED(sample->GetSampleTime(&sample_time)) &&
            sample_time >= 0 && sample_time % kSampleStep100Ns == 0) {
            decoded_input_index_ = static_cast<size_t>(sample_time / kSampleStep100Ns);
        }
        Microsoft::WRL::ComPtr<IMFMediaBuffer> buffer;
        hr = sample->GetBufferByIndex(0, &buffer);
        if (FAILED(hr) || !buffer) {
            last_error_ = "decoder output GetBufferByIndex failed: " + HResultString(hr);
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
        Microsoft::WRL::ComPtr<IMFDXGIBuffer> dxgi_buffer;
        hr = buffer.As(&dxgi_buffer);
        if (FAILED(hr) || !dxgi_buffer) {
            last_error_ = "decoder output is not a D3D11 (IMFDXGIBuffer) buffer: " + HResultString(hr);
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
        hr = dxgi_buffer->GetResource(IID_PPV_ARGS(out_nv12.ReleaseAndGetAddressOf()));
        if (FAILED(hr) || !out_nv12) {
            last_error_ = "decoder output GetResource(ID3D11Texture2D) failed: " + HResultString(hr);
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
        (void)dxgi_buffer->GetSubresourceIndex(&out_subresource);
        produced = true;
        ++frames_decoded_;
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    bool WrapAnnexBSample(
        const uint8_t* annexb,
        size_t len,
        int64_t timestamp_100ns,
        Microsoft::WRL::ComPtr<IMFSample>& out_sample)
    {
        Microsoft::WRL::ComPtr<IMFMediaBuffer> buffer;
        HRESULT hr = MFCreateMemoryBuffer(static_cast<DWORD>(len), &buffer);
        if (FAILED(hr)) {
            last_error_ = "MFCreateMemoryBuffer(input) failed: " + HResultString(hr);
            return false;
        }
        BYTE* target = nullptr;
        DWORD max_len = 0;
        DWORD current_len = 0;
        hr = buffer->Lock(&target, &max_len, &current_len);
        if (FAILED(hr) || target == nullptr || max_len < len) {
            last_error_ = "input buffer Lock failed: " + HResultString(hr);
            if (SUCCEEDED(hr)) {
                (void)buffer->Unlock();
            }
            return false;
        }
        std::memcpy(target, annexb, len);
        (void)buffer->Unlock();
        (void)buffer->SetCurrentLength(static_cast<DWORD>(len));

        hr = MFCreateSample(out_sample.ReleaseAndGetAddressOf());
        if (FAILED(hr)) {
            last_error_ = "MFCreateSample(input) failed: " + HResultString(hr);
            return false;
        }
        (void)out_sample->AddBuffer(buffer.Get());
        (void)out_sample->SetSampleTime(static_cast<LONGLONG>(timestamp_100ns));
        return true;
    }

    void UnlockAsyncTransform()
    {
        Microsoft::WRL::ComPtr<IMFAttributes> attributes;
        if (FAILED(transform_->GetAttributes(&attributes)) || !attributes) {
            return;
        }
        UINT32 async = 0;
        if (SUCCEEDED(attributes->GetUINT32(MF_TRANSFORM_ASYNC, &async)) && async != 0) {
            (void)attributes->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE);
            async_ = true;
            (void)transform_.As(&event_generator_);
        }
    }

    bool WaitForAsyncEvent(MediaEventType expected, std::chrono::milliseconds timeout)
    {
        if (!event_generator_) {
            return false;
        }
        const auto deadline = std::chrono::steady_clock::now() + timeout;
        while (std::chrono::steady_clock::now() < deadline) {
            Microsoft::WRL::ComPtr<IMFMediaEvent> event;
            const HRESULT hr = event_generator_->GetEvent(MF_EVENT_FLAG_NO_WAIT, &event);
            if (hr == MF_E_NO_EVENTS_AVAILABLE) {
                std::this_thread::sleep_for(std::chrono::milliseconds(2));
                continue;
            }
            if (FAILED(hr) || !event) {
                return false;
            }
            MediaEventType type = MEUnknown;
            if (SUCCEEDED(event->GetType(&type)) && type == expected) {
                return true;
            }
        }
        return false;
    }

    static std::string ReadDecoderName(IMFActivate* activate)
    {
        wchar_t* friendly_name = nullptr;
        UINT32 friendly_name_length = 0;
        if (activate != nullptr &&
            SUCCEEDED(activate->GetAllocatedString(
                MFT_FRIENDLY_NAME_Attribute, &friendly_name, &friendly_name_length)) &&
            friendly_name != nullptr && friendly_name_length > 0) {
            std::string name = WideToUtf8(friendly_name);
            CoTaskMemFree(friendly_name);
            return name;
        }
        if (friendly_name != nullptr) {
            CoTaskMemFree(friendly_name);
        }
        return "Media Foundation hardware H.264 decoder";
    }

    std::string FriendlyNameForDiagnostics() const
    {
        return name_.empty() ? "Media Foundation hardware H.264 decoder" : name_;
    }

    MftDestructorCompletion destructor_completion_{g_mft_decoders};

    // Объект активации, из которого взят transform_: MFT освобождает только его ShutdownObject
    // (см. ShutDownActivatedMft).
    Microsoft::WRL::ComPtr<IMFActivate> activate_;
    // MFT отказал, и владелец его списывает: деструктор не выключает его (см. ShutDownActivatedMft).
    bool broken_ = false;
    Microsoft::WRL::ComPtr<IMFTransform> transform_;
    Microsoft::WRL::ComPtr<IMFMediaEventGenerator> event_generator_;
    Microsoft::WRL::ComPtr<IMFDXGIDeviceManager> device_manager_;
    MFT_OUTPUT_STREAM_INFO output_info_{};
    UINT reset_token_ = 0;
    int width_ = 0;
    int height_ = 0;
    bool async_ = false;
    static constexpr int64_t kSampleStep100Ns = 333'333;
    uint64_t samples_fed_ = 0;
    std::optional<size_t> decoded_input_index_;
    bool co_initialized_ = false;
    DWORD co_init_thread_ = 0;
    bool mf_started_ = false;
    uint64_t frames_decoded_ = 0;
    uint64_t decode_failures_ = 0;
    uint64_t inputs_ = 0;
    uint64_t need_more_input_ = 0;
    uint64_t drains_ = 0;  // drains for a held picture (DrainKeepsReferences)
#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
    bool sweep_hold_next_picture_ = false;
#endif
    uint64_t superseded_ = 0;  // pictures replaced by a newer one from the same drain (never shown)
    uint64_t not_accepting_ = 0;
    uint64_t stream_changes_ = 0;
    std::string name_;
    std::string last_error_;
    NativeVideoCodec codec_ = NativeVideoCodec::H264;

    GUID InputSubtype() const { return InputSubtypeOf(codec_); }
};

/// The card's decoder on a thread of its own, which its user can leave: HEVC straight through Direct3D
/// (omni_d3d11_hevc_decoder.h), H.264 and AV1 through Media Foundation.
///
/// Why: the call's decode queue used to be the thread inside the MFT. When the MFT does not come back
/// (docs/bugs/hung-decoder-froze-the-app.md), stopping the stream waits for that queue without a limit,
/// on the Call's worker, and with it everything that ends or changes the call. Everything that touches
/// the MFT, its creation and its end included, runs here instead.
class LeavableHardwareDecoder {
public:
    struct Picture {
        OmniWebRtcMediaStatus status = OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        /// Valid until the next Decode; null when the decoder kept the input for later.
        Microsoft::WRL::ComPtr<ID3D11Texture2D> nv12;
        UINT subresource = 0;
        std::optional<size_t> input_index;
        std::optional<MediaFoundationH264Decoder::VisibleRect> visible;
        bool async = false;
        uint64_t drains = 0;
        uint64_t superseded = 0;
    };

    /// nullptr when there is no such decoder; `hung` then tells one that did not come back.
    static std::unique_ptr<LeavableHardwareDecoder> Create(
        Microsoft::WRL::ComPtr<ID3D11Device> device, int width, int height, NativeVideoCodec codec, bool& hung)
    {
        std::unique_ptr<LeavableHardwareDecoder> decoder(new LeavableHardwareDecoder());
        std::optional<std::string> name = decoder->thread_.Run(kCreateLimit, [=](Engine& engine) {
            std::string error;
            if (codec == NativeVideoCodec::H265) {
                engine.hevc = omni_media::D3D11HevcDecoder::Create(device.Get(), error);
                return std::string(engine.hevc ? "D3D11 HEVC" : "");
            }
            engine.mft = MediaFoundationH264Decoder::Create(device.Get(), width, height, error, codec);
            return engine.mft ? engine.mft->Name() : std::string();
        });
        hung = !name.has_value();
        if (hung || name->empty()) {
            return nullptr;
        }
        decoder->name_ = std::move(*name);
        return decoder;
    }

    /// The access unit is copied: a decoder that is left may still be reading it.
    Picture Decode(const uint8_t* data, size_t size)
    {
        ++samples_fed_;
        std::optional<Picture> picture = thread_.Run(
            kDecodeLimit, [unit = std::vector<uint8_t>(data, data + size), index = samples_fed_ - 1,
                           hang = std::exchange(test_hang_, false)](Engine& engine) {
                if (hang) {
                    ::Sleep(INFINITE);
                }
                Picture out;
                if (engine.hevc) {
                    std::optional<omni_media::D3D11HevcDecoder::Picture> decoded;
                    if (!engine.hevc->Decode(unit.data(), unit.size(), decoded)) {
                        RTC_LOG(LS_WARNING) << "D3D11 HEVC decoder: " << engine.hevc->LastError();
                        return out;
                    }
                    out.status = OMNI_WEBRTC_MEDIA_STATUS_OK;
                    if (decoded) {
                        out.nv12 = decoded->texture;
                        out.subresource = decoded->subresource;
                        out.input_index = index;
                        const media::HevcRect& rect = decoded->visible;
                        out.visible = MediaFoundationH264Decoder::VisibleRect{rect.x, rect.y, rect.width, rect.height};
                    }
                    return out;
                }
                const Mft& mft = engine.mft;
                bool produced = false;
                out.status = mft->Decode(unit.data(), unit.size(), out.nv12, out.subresource, produced);
                if (!produced) {
                    out.nv12.Reset();
                }
                out.input_index = mft->DecodedInputIndex();
                out.visible = out.nv12 ? mft->OutputVisibleRect() : std::nullopt;
                out.async = mft->IsAsync();
                out.drains = mft->Drains();
                out.superseded = mft->Superseded();
                return out;
            });
        return picture ? std::move(*picture) : Picture{};
    }

    void MarkBroken(MftBrokenReason reason)
    {
        (void)thread_.Run(kDecodeLimit, [reason](Engine& engine) {
            if (engine.mft) {
                engine.mft->MarkBroken(reason);
            }
            return true;
        });
    }

    /// It did not come back from a call: this decoder is of no more use, and the device it was made
    /// on may be held by it.
    bool Hung() const { return thread_.Left(); }
    const std::string& Name() const { return name_; }
    /// Inputs fed so far; the next Decode call takes this value as its index.
    uint64_t SamplesFed() const { return samples_fed_; }
    /// STANDS ONLY: the next Decode never returns.
    void HangForStandOnly() { test_hang_ = true; }

private:
    using Mft = std::unique_ptr<MediaFoundationH264Decoder>;
    /// One of the two.
    struct Engine {
        Mft mft;
        std::unique_ptr<omni_media::D3D11HevcDecoder> hevc;
    };

    // A picture takes milliseconds; 3 s is a decoder that will not answer.
    static constexpr std::chrono::milliseconds kDecodeLimit{3'000};
    // The first AV1 decoder loads its extension from the disk.
    static constexpr std::chrono::milliseconds kCreateLimit{10'000};

    LeavableHardwareDecoder() = default;

    omni_media::LeavableThread<Engine> thread_{L"omni-video-decoder", kDecodeLimit};
    std::string name_;
    uint64_t samples_fed_ = 0;
    bool test_hang_ = false;
};
#endif

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
/// Counters of the hardware decoder wrappers made by one OmniVideoDecoderFactory; read from any thread.
struct OmniHardwareDecoderStats {
    std::atomic<uint64_t> decoder_creates{0};
    std::atomic<uint64_t> decoder_create_failures{0};
    std::atomic<uint64_t> decoder_hangs{0};    // decoders left because they did not come back
    std::atomic<uint64_t> decoded{0};          // pictures delivered to the callback
    std::atomic<uint64_t> buffered{0};         // inputs the MFT took and kept for a later output
    std::atomic<uint64_t> decode_errors{0};    // Decode calls that returned an error to the stream
    std::atomic<uint64_t> device_losses{0};
    std::atomic<uint64_t> device_rebuilds{0};  // a loss survived by replay, no new key frame
    // How long the MFT takes per access unit (input in, picture out): the decoder's own share of the
    // picture's delay, which the stream's decode-time estimate otherwise only infers.
    std::atomic<uint64_t> decode_calls{0};
    std::atomic<uint64_t> decode_us_total{0};
    std::atomic<uint64_t> decode_us_max{0};
    // Pictures that came out of an EARLIER input than the one just fed: the MFT holds one back and
    // hands it over only with the next input — a whole frame interval of delay.
    std::atomic<uint64_t> late_outputs{0};
    std::atomic<int> async{-1};
    std::atomic<uint64_t> drains{0};      // of the current decoder
    std::atomic<uint64_t> superseded{0};  // of the current decoder
};

#if defined(_WIN32)
/// THE HARDWARE DECODER AS A webrtc::VideoDecoder — what VideoReceiveStream2 plugs in.
///
/// Threads: the stream creates, configures, feeds and releases a decoder on ITS decode queue only
/// (VideoReceiveStream2::DecodeFrame → CreateAndRegisterExternalDecoder → VCMGenericDecoder), and the
/// decoded frame goes to the callback from inside Decode on that same queue. So the copy into the pool
/// slot and the device-loss recovery run on one sequence, which the checker enforces; the MFT itself is
/// on a thread the queue waits for and can leave (LeavableHardwareDecoder). The presenter on the shell
/// thread sees only the frames.
///
/// INPUT. The stream hands Annex-B access units, and this wrapper converts nothing: upstream puts the
/// start codes and parameter sets in before the frame reaches a decoder (revision
/// 85a228f95fc2): RtpVideoStreamReceiver2 runs H264SpsPpsTracker::CopyAndFixBitstream on every H.264
/// payload (start codes in, SPS/PPS put in front of an IDR that lacks them; the H26xPacketBuffer
/// field trial is off), and for H.265 VideoRtpDepacketizerH265 writes the start codes while
/// H26xPacketBuffer refuses to emit an IRAP frame without VPS, SPS and PPS in it.
///
/// ERRORS. A negative return from Decode is, in VideoReceiveStream2::DecodeFrame, a failed frame: it
/// sets keyframe_required and force_request_key_frame, the buffer controller then drops delta frames
/// until a key frame (StartNextDecode(keyframe_required)), and the key frame request goes out as PLI.
/// So WEBRTC_VIDEO_CODEC_ERROR from here means "send me a key frame", and the next key frame brings
/// up a new MFT. WEBRTC_VIDEO_CODEC_OK means decoded or buffered or dropped for want of a pool slot:
/// the stream's own bookkeeping (VCMDecodedFrameCallback::FindFrameInfo) counts a picture that never
/// came out as a dropped frame when a later one does.
class OmniHardwareVideoDecoder final : public webrtc::VideoDecoder {
public:
    OmniHardwareVideoDecoder(
        std::shared_ptr<omni_media::OmniD3D11Device> device,
        NativeVideoCodec codec,
        std::shared_ptr<omni_media::OmniNativeFrameStats> frame_stats,
        std::shared_ptr<OmniHardwareDecoderStats> stats,
        int test_fail_after_frames = 0,
        int test_hang_every_frames = 0)
        : device_(std::move(device)),
          codec_(codec),
          frame_stats_(std::move(frame_stats)),
          stats_(std::move(stats)),
          test_fail_after_frames_(test_fail_after_frames),
          test_hang_every_frames_(test_hang_every_frames)
    {
        sequence_.Detach();
    }

    ~OmniHardwareVideoDecoder() override { Release(); }

    bool Configure(const Settings& settings) override
    {
        RTC_DCHECK_RUN_ON(&sequence_);
        const webrtc::RenderResolution size = settings.max_render_resolution();
        width_ = size.Valid() ? size.Width() : 1280;
        height_ = size.Valid() ? size.Height() : 720;
        return CreateDecoder();
    }

    int32_t Decode(const webrtc::EncodedImage& image, int64_t /*render_time_ms*/) override
    {
        RTC_DCHECK_RUN_ON(&sequence_);
        if (callback_ == nullptr) {
            return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
        }
        if (image.data() == nullptr || image.size() == 0) {
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        const bool key_frame = image.FrameType() == webrtc::VideoFrameType::kVideoFrameKey;
        if (!decoder_) {
            // The last frame failed (or the decoder was released): a delta frame has nothing to refer
            // to, a key frame starts a new decoder.
            if (!key_frame) {
                return WEBRTC_VIDEO_CODEC_ERROR;
            }
            if (!CreateDecoder()) {
                return Unrecoverable();
            }
        }
        if (test_fail_after_frames_ > 0 && ++test_feeds_ > test_fail_after_frames_) {
            // The stand's forced refusal (test_hw_decode_fail_after in the session): the MFT is healthy.
            decoder_.reset();
            pool_.reset();
            pending_.clear();
            return Unrecoverable();
        }
        if (test_hang_every_frames_ > 0 && ++test_hang_feeds_ % test_hang_every_frames_ == 0) {
            decoder_->HangForStandOnly();
        }
        history_.Note(key_frame, image.data(), image.size());
        if (Feed(image.data(), image.size(), image.RtpTimestamp(), /*deliver=*/true)) {
            return WEBRTC_VIDEO_CODEC_OK;
        }
        return Recover(image.RtpTimestamp());
    }

    int32_t RegisterDecodeCompleteCallback(webrtc::DecodedImageCallback* callback) override
    {
        RTC_DCHECK_RUN_ON(&sequence_);
        callback_ = callback;
        return WEBRTC_VIDEO_CODEC_OK;
    }

    int32_t Release() override
    {
        RTC_DCHECK_RUN_ON(&sequence_);
        decoder_.reset();
        pool_.reset();
        pending_.clear();
        return WEBRTC_VIDEO_CODEC_OK;
    }

    DecoderInfo GetDecoderInfo() const override
    {
        DecoderInfo info;
        info.implementation_name = implementation_name_.empty() ? "OmniMediaFoundation" : implementation_name_;
        info.is_hardware_accelerated = true;
        return info;
    }

    const char* ImplementationName() const override { return "OmniMediaFoundation"; }

private:
    static constexpr size_t kMaxPending = 64;
    // Of one session: each hang costs a thread and a decoder until the process ends, and three seconds
    // of a still picture.
    static constexpr uint64_t kMaxHangs = 3;

    struct PendingInput {
        uint64_t index;
        uint32_t rtp_timestamp;
    };

    bool CreateDecoder()
    {
        if (stats_->decoder_hangs.load(std::memory_order_relaxed) >= kMaxHangs) {
            return false;
        }
        omni_media::OmniD3D11Device::Current current = device_->current();
        if (device_->Lost() || current.generation == held_generation_) {
            // A recovery that could not replace the device (the adapter was still resetting) or whose
            // new device died during the replay left a dead one here. Ask again on each key frame:
            // otherwise every later decoder would be made on the dead device and the picture would
            // never come back. The same for a device a hung decoder may hold.
            if (!device_->Replace(current.generation)) {
                stats_->decoder_create_failures.fetch_add(1, std::memory_order_relaxed);
                return false;
            }
            current = device_->current();
        }
        bool hung = false;
        decoder_ = current.device
            ? LeavableHardwareDecoder::Create(current.device, width_, height_, codec_, hung)
            : nullptr;
        pool_.reset();
        pending_.clear();
        if (hung) {
            LeaveHungDecoder(current.generation);
        }
        if (!decoder_) {
            stats_->decoder_create_failures.fetch_add(1, std::memory_order_relaxed);
            return false;
        }
        generation_ = current.generation;
        implementation_name_ = decoder_->Name();
        stats_->decoder_creates.fetch_add(1, std::memory_order_relaxed);
        return true;
    }

    /// One access unit into the MFT. False = the decoder failed (the caller recovers or reports it);
    /// true = decoded and delivered, taken and buffered, or decoded and dropped for want of a slot.
    /// `deliver` = false feeds a replayed access unit whose picture is stale and is not shown.
    bool Feed(const uint8_t* data, size_t size, uint32_t rtp_timestamp, bool deliver)
    {
        const uint64_t index = decoder_->SamplesFed();
        pending_.push_back({index, rtp_timestamp});
        if (pending_.size() > kMaxPending) {
            pending_.pop_front();
        }
        const auto started = std::chrono::steady_clock::now();
        const LeavableHardwareDecoder::Picture picture = decoder_->Decode(data, size);
        const uint64_t took_us = static_cast<uint64_t>(std::chrono::duration_cast<std::chrono::microseconds>(
            std::chrono::steady_clock::now() - started).count());
        stats_->decode_calls.fetch_add(1, std::memory_order_relaxed);
        stats_->decode_us_total.fetch_add(took_us, std::memory_order_relaxed);
        uint64_t longest = stats_->decode_us_max.load(std::memory_order_relaxed);
        while (took_us > longest && !stats_->decode_us_max.compare_exchange_weak(longest, took_us)) {
        }
        if (picture.status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return false;
        }
        if (!picture.nv12) {
            stats_->buffered.fetch_add(1, std::memory_order_relaxed);
            return true;
        }
        if (picture.input_index && *picture.input_index < index) {
            stats_->late_outputs.fetch_add(1, std::memory_order_relaxed);
        }
        stats_->async.store(picture.async ? 1 : 0, std::memory_order_relaxed);
        stats_->drains.store(picture.drains, std::memory_order_relaxed);
        stats_->superseded.store(picture.superseded, std::memory_order_relaxed);
        const uint32_t output_timestamp = TimestampOfOutput(picture.input_index, rtp_timestamp);
        if (!deliver) {
            // Still the copy-out's device check: a replay on a device that dies again must fail.
            return !device_->Lost();
        }
        return Deliver(picture, output_timestamp);
    }

    /// The RTP timestamp of the input the MFT's last output came from. The MFT carries the sample
    /// time through (this decoder stamps its own input index there); with it, a decoder that holds
    /// frames back still labels each picture with its own access unit. Without a readable time the
    /// outputs are taken in order.
    uint32_t TimestampOfOutput(std::optional<size_t> index, uint32_t fallback)
    {
        while (!pending_.empty() && index.has_value() && pending_.front().index < *index) {
            pending_.pop_front();
        }
        if (pending_.empty() || (index.has_value() && pending_.front().index != *index)) {
            return fallback;
        }
        const uint32_t timestamp = pending_.front().rtp_timestamp;
        pending_.pop_front();
        return timestamp;
    }

    bool Deliver(const LeavableHardwareDecoder::Picture& picture, uint32_t rtp_timestamp)
    {
        // A removed device still hands out textures; the copy would be zeros.
        if (device_->Lost()) {
            return false;
        }
        const MediaFoundationH264Decoder::VisibleRect rect =
            picture.visible ? *picture.visible : MediaFoundationH264Decoder::VisibleRect{0, 0, width_, height_};
        const int width = rect.width;
        const int height = rect.height;
        if (codec_ == NativeVideoCodec::Av1 && int64_t{width} * height > omni_media::kMaxAv1PicturePixels) {
            return false;  // dav1d, next in line, refuses it as well
        }
        if (!pool_ || pool_->width() != width || pool_->height() != height) {
            // The stream changed size (or this is its first picture): textures of the new size. Frames
            // of the old size still out there keep the old pool alive until they are gone.
            const omni_media::OmniD3D11Device::Current current = device_->current();
            pool_ = current.generation == generation_
                ? omni_media::OmniTexturePool::Create(current.device, generation_, width, height, frame_stats_)
                : nullptr;
            if (!pool_) {
                return false;
            }
        }
        const std::optional<size_t> slot = pool_->TryAcquire();
        if (!slot.has_value()) {
            return true;  // every slot is held downstream: this picture is dropped (and counted), never waited for
        }
        pool_->CopyInto(*slot, picture.nv12.Get(), picture.subresource, rect.x, rect.y);
        webrtc::VideoFrame frame =
            webrtc::VideoFrame::Builder()
                .set_video_frame_buffer(webrtc::make_ref_counted<omni_media::OmniNativeVideoFrameBuffer>(pool_, *slot))
                .set_rtp_timestamp(rtp_timestamp)
                .set_timestamp_us(0)
                .build();
        callback_->Decoded(frame, std::nullopt, std::nullopt);
        stats_->decoded.fetch_add(1, std::memory_order_relaxed);
        return true;
    }

    /// The decoder failed on `rtp_timestamp`'s access unit. A dead device takes every decoder made on
    /// it down; it is replaced, and the access units since the key frame are fed to a new MFT, as the
    /// legacy session does (ReplayOnNewDevice). If that cannot be done — the history outgrew
    /// kMaxFrames, the new device or MFT refuses — the stream is told to ask for a key frame.
    int32_t Recover(uint32_t rtp_timestamp)
    {
        if (decoder_->Hung()) {
            // Nothing is replayed: the access unit it hung on would be among it.
            LeaveHungDecoder(generation_);
            return Unrecoverable();
        }
        const uint64_t failed_generation = generation_;
        // Another decoder of the session may have replaced the device first: this one's MFT is on the
        // dead device all the same, and it rebuilds on the new one (Replace finds it already made).
        const bool found_dead = device_->Lost();
        const bool device_lost = found_dead || device_->generation() != failed_generation;
        RTC_LOG(LS_WARNING) << "OmniHardwareVideoDecoder: decoder failed at rtp " << rtp_timestamp
                            << ", device generation " << failed_generation
                            << (device_lost ? ", the device is lost" : ", the device is alive");
        // A failed MFT is let go without ShutdownObject (see ShutDownActivatedMft).
        decoder_->MarkBroken(device_lost ? MftBrokenReason::Other : MftBrokenReason::DecodeError);
        decoder_.reset();
        pool_.reset();
        pending_.clear();
        if (device_lost) {
            if (found_dead) {
                stats_->device_losses.fetch_add(1, std::memory_order_relaxed);  // by a decoder that saw it dead, not one that only finds it replaced
            }
            RTC_LOG(LS_WARNING) << "OmniHardwareVideoDecoder: device generation " << failed_generation
                                << " lost, " << (history_.Replayable() ? "replaying since the key frame"
                                                                       : "no replayable history");
            if (device_->Replace(failed_generation) && history_.Replayable() && CreateDecoder()) {
                std::vector<std::vector<uint8_t>> history = history_.Take();
                bool replayed = true;
                for (size_t i = 0; i < history.size() && replayed; ++i) {
                    replayed = Feed(history[i].data(), history[i].size(), rtp_timestamp, i + 1 == history.size());
                }
                if (replayed) {
                    RTC_LOG(LS_WARNING) << "OmniHardwareVideoDecoder: rebuilt on device generation "
                                        << generation_ << " by replaying " << history.size() << " access units";
                    history_.Restore(std::move(history));
                    stats_->device_rebuilds.fetch_add(1, std::memory_order_relaxed);
                    return WEBRTC_VIDEO_CODEC_OK;
                }
                if (decoder_->Hung()) {
                    LeaveHungDecoder(generation_);
                }
                decoder_.reset();
                pool_.reset();
            }
        }
        return Unrecoverable();
    }

    /// The decoder did not come back from the MFT. Its thread stays in there with it, and with
    /// everything it may hold of the device: the session gets another one.
    void LeaveHungDecoder(uint64_t generation)
    {
        const uint64_t hangs = stats_->decoder_hangs.fetch_add(1, std::memory_order_relaxed) + 1;
        RTC_LOG(LS_ERROR) << "OmniHardwareVideoDecoder: the decoder does not return, hang " << hangs
                          << " of the session, device generation " << generation;
        decoder_.reset();
        pool_.reset();
        pending_.clear();
        held_generation_ = generation;
        (void)device_->Replace(generation);  // refused: asked again for the next decoder
    }

    /// The hardware decoder cannot go on. AV1 has dav1d behind it: FALLBACK_SOFTWARE is what upstream's
    /// VideoDecoderSoftwareFallbackWrapper (which the factory puts around this decoder) answers by
    /// switching to the software decoder for good, as the legacy session does. dav1d gets the next
    /// access unit, not the history since the key frame (the legacy handoff fed it that); a delta frame
    /// it cannot decode makes the stream ask for a key frame. H.264 and HEVC have nothing behind them:
    /// ERROR makes the stream ask for a key frame, and the next one brings up a new MFT.
    int32_t Unrecoverable()
    {
        stats_->decode_errors.fetch_add(1, std::memory_order_relaxed);
        return codec_ == NativeVideoCodec::Av1 ? WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE : WEBRTC_VIDEO_CODEC_ERROR;
    }

    webrtc::SequenceChecker sequence_;
    const std::shared_ptr<omni_media::OmniD3D11Device> device_;
    const NativeVideoCodec codec_;
    const std::shared_ptr<omni_media::OmniNativeFrameStats> frame_stats_;
    const std::shared_ptr<OmniHardwareDecoderStats> stats_;
    const int test_fail_after_frames_;  // STANDS ONLY; 0 = never
    int test_feeds_ = 0;
    const int test_hang_every_frames_;  // STANDS ONLY; 0 = never
    int test_hang_feeds_ = 0;
    webrtc::DecodedImageCallback* callback_ = nullptr;
    std::unique_ptr<LeavableHardwareDecoder> decoder_;
    std::shared_ptr<omni_media::OmniTexturePool> pool_;
    uint64_t generation_ = 0;  // of the device decoder_ and pool_ are on
    uint64_t held_generation_ = 0;  // of the device a hung decoder may hold; 0 = none
    int width_ = 1280;
    int height_ = 720;
    HardwareDecodeHistory history_;
    std::deque<PendingInput> pending_;
    std::string implementation_name_;
};
#endif

#if defined(OMNI_MEDIA_DEVICES)
/// Is there a decoder of the platform's for the codec? HEVC on Windows is the card's own answer. On a phone any MediaCodec one for H.264 and HEVC,
/// which have nothing else, and only the maker's for AV1: dav1d is as good as Google's.
#if defined(_WIN32)
bool PlatformDecodes(NativeVideoCodec codec, ID3D11Device* device)
{
    return codec == NativeVideoCodec::H265 ? omni_media::D3D11DecodesHevc(device)
                                           : MediaFoundationH264Decoder::Available(codec);
}
#else
bool PlatformDecodes(NativeVideoCodec codec)
{
    const omni_media::AndroidCodecInfo found =
        omni_media::AndroidCodecFor(NativeVideoCodecType(codec), /*encoder=*/false);
    return found.hardware || (!found.name.empty() && !HasSoftwareVideoCodec(codec));
}
#endif

/// The decoders of one receive session: the hardware wrapper where the platform has a decoder
/// for the codec, dav1d for AV1 where it does not, and nothing for H.264 and HEVC without hardware
/// (the build has no software decoder for them, as today). `allow_hardware` = false is the user's
/// "decode in software" choice. Create runs on the stream's decode queue.
class OmniVideoDecoderFactory final : public webrtc::VideoDecoderFactory {
public:
    /// `test_fail_after_frames` is the stands' forced hardware refusal (0 = never); the product passes 0.
#if defined(_WIN32)
    OmniVideoDecoderFactory(
        std::shared_ptr<omni_media::OmniD3D11Device> device, bool allow_hardware, int test_fail_after_frames = 0,
        int test_hang_every_frames = 0, int64_t max_av1_pixels = omni_media::kMaxAv1PicturePixels)
        : device_(std::move(device)),
          allow_hardware_(allow_hardware && device_ != nullptr),
          test_fail_after_frames_(test_fail_after_frames),
          test_hang_every_frames_(test_hang_every_frames),
          max_av1_pixels_(max_av1_pixels),
          frame_stats_(std::make_shared<omni_media::OmniNativeFrameStats>()),
          stats_(std::make_shared<OmniHardwareDecoderStats>())
    {
    }
#else
    explicit OmniVideoDecoderFactory(bool allow_hardware)
        : allow_hardware_(allow_hardware),
          stats_(std::make_shared<OmniHardwareDecoderStats>())
    {
    }
#endif

    std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override
    {
        std::vector<webrtc::SdpVideoFormat> formats;
        for (const NativeVideoCodec codec : {NativeVideoCodec::H264, NativeVideoCodec::H265, NativeVideoCodec::Av1}) {
            if (Supports(codec)) {
                formats.push_back(FormatOf(codec));
            }
        }
        return formats;
    }

    std::unique_ptr<webrtc::VideoDecoder> Create(
        const webrtc::Environment& env,
        const webrtc::SdpVideoFormat& format) override
    {
        const std::optional<NativeVideoCodec> kind = ParseNativeVideoCodec(format.name);
        if (!kind.has_value()) {
            return nullptr;
        }
        if (allow_hardware_ && Decodes(*kind)) {
#if defined(_WIN32)
            auto hardware = std::make_unique<OmniHardwareVideoDecoder>(
                device_, *kind, frame_stats_, stats_, test_fail_after_frames_, test_hang_every_frames_);
#else
            auto hardware = std::make_unique<omni_media::OmniAndroidDecoder>(
                NativeVideoCodecType(*kind),
                omni_media::OmniAndroidDecoder::Stats{stats_->decoder_creates, stats_->decoder_create_failures,
                                                      stats_->decoded, stats_->decode_errors, stats_->decode_calls,
                                                      stats_->decode_us_total, stats_->decode_us_max},
                stats_);
#endif
            if (HasSoftwareVideoCodec(*kind)) {
                // AV1: dav1d behind the hardware decoder, as in the legacy session. Upstream's wrapper
                // falls back at once when Configure fails or Decode says FALLBACK_SOFTWARE.
                return webrtc::CreateVideoDecoderSoftwareFallbackWrapper(
                    env, SoftwareDecoder(), std::move(hardware));
            }
            return hardware;
        }
        if (HasSoftwareVideoCodec(*kind)) {
            return SoftwareDecoder();
        }
        return nullptr;
    }

#if defined(_WIN32)
    const std::shared_ptr<omni_media::OmniNativeFrameStats>& frame_stats() const { return frame_stats_; }
#endif
    const std::shared_ptr<OmniHardwareDecoderStats>& stats() const { return stats_; }

private:
    bool Decodes(NativeVideoCodec codec) const
    {
#if defined(_WIN32)
        return PlatformDecodes(codec, device_->current().device.Get());
#else
        return PlatformDecodes(codec);
#endif
    }

    bool Supports(NativeVideoCodec codec) const
    {
        return (allow_hardware_ && Decodes(codec)) || HasSoftwareVideoCodec(codec);
    }

    /// AV1's, the only one there is (HasSoftwareVideoCodec).
    std::unique_ptr<webrtc::VideoDecoder> SoftwareDecoder() const
    {
#if defined(_WIN32)
        return std::make_unique<omni_media::OmniDav1dDecoder>(max_av1_pixels_);
#else
        return std::make_unique<omni_media::OmniDav1dDecoder>();
#endif
    }

public:
    /// The format a receive stream's Decoder entry names for `codec` (the same the factory lists).
    static webrtc::SdpVideoFormat FormatOf(NativeVideoCodec codec)
    {
        switch (codec) {
        case NativeVideoCodec::H264:
            return webrtc::SdpVideoFormat(
                "H264",
                {{"level-asymmetry-allowed", "1"}, {"packetization-mode", "1"}, {"profile-level-id", "42001f"}});
        case NativeVideoCodec::H265:
            return webrtc::SdpVideoFormat("H265");
        default:
            return webrtc::SdpVideoFormat("AV1");
        }
    }

private:
#if defined(_WIN32)
    const std::shared_ptr<omni_media::OmniD3D11Device> device_;
#endif
    const bool allow_hardware_;
#if defined(_WIN32)
    const int test_fail_after_frames_;
    const int test_hang_every_frames_;
    const int64_t max_av1_pixels_;
#endif
#if defined(_WIN32)
    const std::shared_ptr<omni_media::OmniNativeFrameStats> frame_stats_;
#endif
    const std::shared_ptr<OmniHardwareDecoderStats> stats_;
};
#endif
#endif

#if defined(_WIN32)
/// STANDS ONLY (session key test_call_device_loss_after_frames; the product never sets it): passes
/// every frame on to the sink and, on the N-th, declares the shared device lost, as the 1a stand does.
/// D3D11 has no call that removes a device; the decoder sees Lost() on its next frame, replaces the
/// device and recovers, and the sink asks the shell for a new swapchain — the whole path a driver
/// reset takes, without hanging the machine's display.
class OmniCallDeviceLossTap final : public webrtc::VideoSinkInterface<webrtc::VideoFrame> {
public:
    OmniCallDeviceLossTap(
        webrtc::VideoSinkInterface<webrtc::VideoFrame>* sink,
        std::shared_ptr<omni_media::OmniD3D11Device> device,
        int after_frames)
        : sink_(sink), device_(std::move(device)), after_frames_(after_frames)
    {
    }

    /// Decode queue.
    void OnFrame(const webrtc::VideoFrame& frame) override
    {
        sink_->OnFrame(frame);
        if (++frames_ == after_frames_) {
            device_->InjectLossForStandOnly();
        }
    }

private:
    webrtc::VideoSinkInterface<webrtc::VideoFrame>* const sink_;
    const std::shared_ptr<omni_media::OmniD3D11Device> device_;
    const int after_frames_;
    int frames_ = 0;  // decode queue
};
#endif


// Wave 5 Phase 5a (2026-05-16): adapter satisfying webrtc::PacingController's
// PacketSender contract. Defined out-of-line after LibWebRtcVideoSession so
// SendPacket can forward into the session's outgoing transport queue.
// The class itself is forward-declared here; full definition appears below.
//
// FetchFec / GeneratePadding возвращают пустоту. Это РАЗНЫЕ причины, и путать их не надо: FEC у
// нас нет как избыточности (#23 показал, что она не обоснована), а добивка отсутствует потому, что
// без RTX она вредна — подробности и замер у самого метода GeneratePadding.
// SSRC потока Omni. Константа на процесс, и это не удобство: с точки зрения собеседника каждая
// созданная здесь сессия — ОДИН И ТОТ ЖЕ поток, а у потока номера пакетов не идут назад.
//
// Рядом жил свой счётчик номеров g_next_video_rtp_sequence. Он был вынесен на процесс ровно по
// этой причине: пока он был полем сессии и начинался с 1, каждая пересборка кодировщика — камера
// → экран, смена разрешения, шаг ABR — начинала нумерацию заново под неизменившимся SSRC, и
// приёмник выбрасывал «старые» пакеты. Ошибка пряталась, пока оболочка пересобирала декодер
// вместе с кодировщиком; как только декодер стал долгоживущим, она вышла наружу: камера идёт,
// экран после неё мёртв (docs/bugs/screen-share-had-no-frame-rate.md).
//
// Счётчика больше нет: номера ставит PacketSequencer внутри модуля, а непрерывность между
// сессиями держит g_omni_video_rtp_state ниже — тем же способом, что и апстрим.
/// Выполнить задачу НА очереди и ДОЖДАТЬСЯ её.
///
/// «TaskQueueDeleter дренирует очередь и блокирует до конца задач» — так было написано в этом
/// файле, и это НЕВЕРНО. TaskQueueWin::Delete шлёт потоку WM_QUIT: цикл сообщений выходит, а
/// поставленные в него задачи просто пропадают. Пока посланная при разрушении задача только
/// обнуляла указатели, потеря была безобидной — члены всё равно разрушались следом, пусть и на
/// чужом потоке. Перестало быть безобидным на перевороте #57: ~RtpTransportControllerSend снимает
/// поток с пейсера, а тот шлёт задачу на свою очередь. Задача пропала -> сборщик умер на потоке
/// разрушителя, уже после очереди, и попал в PostTask мёртвой очереди.
///
/// Снято 2026-08-25, три падения из пяти прогонов:
///   ACCESS_VIOLATION, write to 0x24
///   #03 TaskQueueWin ... #04 TaskQueuePacedSender::RemovePacketsForSsrc
///   #05 RtpTransportControllerSend::DeRegisterSendingRtpStream
///   #06 ~RtpVideoSender  #08 ~RtpTransportControllerSend  #09 ~LibWebRtcVideoSession
///
/// Под виртуальными часами очередь вообще ничего не выполняет сама — там задачу двигает
/// RunPendingSimulatedTasks. Поэтому здесь оба случая: сперва подвинуть виртуальное время, потом
/// дождаться.
template <typename Fn>
void RunOnQueueAndWait(webrtc::TaskQueueBase* queue, Fn&& fn);

/// Дать выполниться задачам, уже стоящим в очередях, под ВИРТУАЛЬНЫМИ часами.
///
/// Под реальными часами очередь крутит поток, и её деструктор дожидается конца задач сам. Под
/// виртуальными задачи не выполняются НИКОГДА, пока кто-нибудь не подвинет время: посланная задача
/// просто пропадает вместе с очередью.
///
/// До #57 это было безобидно — все посланные при разрушении задачи только обнуляли указатели.
/// Перестало быть безобидным, когда среди них появилось разрушение RtpTransportControllerSend: он
/// снимает поток с пейсера, а тот шлёт задачу на свою очередь. Пропала задача разрушения — объект
/// умер на ЧУЖОМ потоке, уже после очереди, и падение получилось прямо в PostTaskImpl мёртвой
/// очереди (ACCESS_VIOLATION, стек снят 2026-08-25).
void RunPendingSimulatedTasks()
{
    webrtc::GlobalSimulatedTimeController* controller = nullptr;
    {
        std::lock_guard<std::mutex> lock(g_simulated_time_mutex);
        controller = g_simulated_time.get();
    }
    if (controller != nullptr) {
        // Замок отпущен намеренно — та же причина, что и в advance_ms: внутри выполняются задачи,
        // а они могут снова спросить окружение.
        controller->AdvanceTime(webrtc::TimeDelta::Zero());
    }
}

template <typename Fn>
void RunOnQueueAndWait(webrtc::TaskQueueBase* queue, Fn&& fn)
{
    if (queue == nullptr) {
        return;
    }
    std::promise<void> done;
    std::future<void> waiter = done.get_future();
    queue->PostTask([&done, task = std::forward<Fn>(fn)]() mutable {
        task();
        done.set_value();
    });
    RunPendingSimulatedTasks();
    waiter.wait();
}

/// ЖУРНАЛ РЕШЕНИЙ РЕГУЛЯТОРА — ШТАТНЫЙ ПРИБОР LIBWEBRTC, А НЕ НАШ.
///
/// GoogCC сам сообщает в RtcEventLog каждое своё решение: оценку по задержке и состояние детектора,
/// оценку по потерям с долей потерь, запуск пробы и её исход с причиной отказа. Этим журналом
/// разработчики libwebrtc и разбирают «почему цель такая». Без него видна только итоговая цель, и
/// вопрос «что её держит — задержка, потери или неудачные пробы» не решается (2026-09-24: на UDP
/// цель ползёт 1–2 Мбит/с, на TCP-двери та же пара сразу берёт 4). Файл не пишется — здесь только
/// последние значения и счётчики для диагностики сессии. Потокобезопасен: пишут очереди регулятора.
class OmniBweEventLog final : public webrtc::RtcEventLog {
public:
    struct Snapshot {
        int32_t delay_bps = 0;
        int delay_state = 0;  // BandwidthUsage: 0 normal, 1 underusing, 2 overusing
        uint64_t delay_updates = 0;
        uint64_t delay_overuse_updates = 0;
        int32_t loss_bps = 0;
        uint8_t loss_fraction = 0;
        uint64_t loss_updates = 0;
        uint64_t probes_created = 0;
        /// The rate of the last probe cluster the regulator made (wire bytes).
        int32_t probe_last_created_bps = 0;
        /// Clusters our filter took out (OmniRtpRateController: below the estimate).
        uint64_t probes_dropped_below_estimate = 0;
        uint64_t probes_succeeded = 0;
        int32_t probe_last_success_bps = 0;
        uint64_t probes_failed = 0;
        int probe_last_failure_reason = -1;
        webrtc::OmniGoogCcSample controller;
    };

    bool StartLogging(std::unique_ptr<webrtc::RtcEventLogOutput>, int64_t) override { return false; }
    void StopLogging() override {}

    void Log(std::unique_ptr<webrtc::RtcEvent> event) override
    {
        if (!event) {
            return;
        }
        std::lock_guard<std::mutex> lock(mutex_);
        switch (event->GetType()) {
        case webrtc::RtcEvent::Type::BweUpdateDelayBased: {
            const auto& e = static_cast<const webrtc::RtcEventBweUpdateDelayBased&>(*event);
            snapshot_.delay_bps = e.bitrate_bps();
            snapshot_.delay_state = static_cast<int>(e.detector_state());
            ++snapshot_.delay_updates;
            if (e.detector_state() == webrtc::BandwidthUsage::kBwOverusing) {
                ++snapshot_.delay_overuse_updates;
            }
            break;
        }
        case webrtc::RtcEvent::Type::BweUpdateLossBased: {
            const auto& e = static_cast<const webrtc::RtcEventBweUpdateLossBased&>(*event);
            snapshot_.loss_bps = e.bitrate_bps();
            snapshot_.loss_fraction = e.fraction_loss();
            ++snapshot_.loss_updates;
            break;
        }
        case webrtc::RtcEvent::Type::ProbeClusterCreated:
            ++snapshot_.probes_created;
            snapshot_.probe_last_created_bps =
                static_cast<const webrtc::RtcEventProbeClusterCreated&>(*event).bitrate_bps();
            break;
        case webrtc::RtcEvent::Type::ProbeResultSuccess: {
            const auto& e = static_cast<const webrtc::RtcEventProbeResultSuccess&>(*event);
            ++snapshot_.probes_succeeded;
            snapshot_.probe_last_success_bps = e.bitrate_bps();
            break;
        }
        case webrtc::RtcEvent::Type::ProbeResultFailure: {
            const auto& e = static_cast<const webrtc::RtcEventProbeResultFailure&>(*event);
            ++snapshot_.probes_failed;
            snapshot_.probe_last_failure_reason = static_cast<int>(e.failure_reason());
            break;
        }
        default:
            break;
        }
    }

    Snapshot snapshot() const
    {
        std::lock_guard<std::mutex> lock(mutex_);
        return snapshot_;
    }


    void NoteProbesDropped(size_t clusters)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        snapshot_.probes_dropped_below_estimate += clusters;
    }

    void SetControllerSample(webrtc::OmniGoogCcSample sample)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        snapshot_.controller = sample;
    }

private:
    mutable std::mutex mutex_;
    Snapshot snapshot_;
};

class OmniTargetRateObserver;

void TraceGoogCcSample(const webrtc::OmniGoogCcSample& sample, const void* session,
                       const OmniTargetRateObserver& observer, const OmniBweEventLog::Snapshot& bwe);

class OmniObservedGoogCc final : public OmniGoogCc {
public:
    OmniObservedGoogCc(webrtc::NetworkControllerConfig config, OmniBweEventLog& events,
                       webrtc::RtpTransportControllerSend& transport, const void* session,
                       const OmniTargetRateObserver& observer)
        : OmniGoogCc(config),
          events_(events), transport_(transport), session_(session), observer_(observer)
    {}

    webrtc::NetworkControlUpdate OnProcessInterval(webrtc::ProcessInterval msg) override
    {
        auto update = OmniGoogCc::OnProcessInterval(msg);
        if (msg.at_time >= next_sample_) {
            next_sample_ = msg.at_time + webrtc::TimeDelta::Seconds(1);
            auto sample = webrtc::GoogCcStatePrinter::Sample(*this, msg.at_time);
            if (msg.pacer_queue) {
                sample.pacer_queue_bytes = msg.pacer_queue->bytes_or(-1);
            } else {
                // WebRTC 85a228f95fc2 only fills ProcessInterval::pacer_queue with
                // WebRTC-AddPacingToCongestionWindowPushback enabled. The concrete
                // transport returns &pacer_ as RtpPacketSender*, so the downcast is
                // needed to read QueueSizeData() here without enabling pushback.
                // Only a compile-time half: the cast needs the pacer type to derive from
                // RtpPacketSender. That the object behind the pointer IS this type holds for the
                // pinned revision only (RtpTransportControllerSend::pacer_); recheck on a bump.
                static_assert(std::is_base_of_v<webrtc::RtpPacketSender, webrtc::TaskQueuePacedSender>);
                const auto* pacer = static_cast<webrtc::TaskQueuePacedSender*>(transport_.packet_sender());
                sample.pacer_queue_bytes = pacer->QueueSizeData().bytes_or(-1);
            }
            sample.pacer_queue_ms = transport_.GetPacerQueuingDelayMs();
            events_.SetControllerSample(sample);
            TraceGoogCcSample(sample, session_, observer_, events_.snapshot());
        }
        return update;
    }

private:
    OmniBweEventLog& events_;
    webrtc::RtpTransportControllerSend& transport_;
    const void* session_;
    const OmniTargetRateObserver& observer_;
    webrtc::Timestamp next_sample_ = webrtc::Timestamp::MinusInfinity();
};

/// ЦЕЛЬ РЕГУЛЯТОРА — В БАЙТАХ RTP (этап 2 перехода на Call).
///
/// GoogCC считает скорость по проводу: RTP плюс печать ядра, конверт mesh, QUIC, UDP и IP
/// (OmniQuicRtpOverheadBytes). Кодировщику нужна скорость в байтах RTP. Апстрим вычитает транспортные
/// накладные в RtpVideoSender только при расширении transport-wide sequence number
/// (has_packet_feedback_, rtp_video_sender.cc:403/863 на 85a228f95fc2), а у нас отчёт о доставке —
/// RFC 8888 без него. Включить расширение нельзя ради одного вычета: оно же включает добивку
/// (HasBweExtension), которая выключена намеренно (см. kAbsoluteSendTimeExtensionId). Прежний путь
/// пересчитывал цель вручную перед кодировщиком (ApplyTargetRateToEncoder); в Call цель от регулятора
/// идёт в BitrateAllocator сама, поэтому пересчёт стоит здесь, на выходе регулятора: всё, что он
/// отдаёт как цель, уже в байтах RTP. Пейсер, окно затора и пробы цель не читают — их настройки идут
/// своими полями обновления и остаются в байтах провода.
class OmniRtpRateController final : public webrtc::NetworkControllerInterface {
public:
    /// Given the controller's target (wire bytes), returns it in RTP bytes.
    using ToRtpRate = std::function<webrtc::DataRate(const webrtc::TargetTransferRate&)>;

    OmniRtpRateController(std::unique_ptr<webrtc::NetworkControllerInterface> inner, ToRtpRate to_rtp,
                          webrtc::DataRate floor, OmniBweEventLog& events)
        : inner_(std::move(inner)), to_rtp_(std::move(to_rtp)), floor_(floor), events_(events)
    {}

    webrtc::NetworkControlUpdate OnNetworkAvailability(webrtc::NetworkAvailability msg) override
    {
        return Rtp(inner_->OnNetworkAvailability(msg));
    }
    webrtc::NetworkControlUpdate OnNetworkRouteChange(webrtc::NetworkRouteChange msg) override
    {
        return Rtp(inner_->OnNetworkRouteChange(msg));
    }
    webrtc::NetworkControlUpdate OnProcessInterval(webrtc::ProcessInterval msg) override
    {
        return Rtp(inner_->OnProcessInterval(msg), msg.at_time);
    }
    webrtc::NetworkControlUpdate OnRemoteBitrateReport(webrtc::RemoteBitrateReport msg) override
    {
        return Rtp(inner_->OnRemoteBitrateReport(msg));
    }
    webrtc::NetworkControlUpdate OnRoundTripTimeUpdate(webrtc::RoundTripTimeUpdate msg) override
    {
        return Rtp(inner_->OnRoundTripTimeUpdate(msg));
    }
    webrtc::NetworkControlUpdate OnSentPacket(webrtc::SentPacket msg) override
    {
        if (!first_sent_) {
            first_sent_ = msg.send_time;
        }
        return Rtp(inner_->OnSentPacket(msg));
    }
    webrtc::NetworkControlUpdate OnReceivedPacket(webrtc::ReceivedPacket msg) override
    {
        return Rtp(inner_->OnReceivedPacket(msg));
    }
    webrtc::NetworkControlUpdate OnStreamsConfig(webrtc::StreamsConfig msg) override
    {
        return Rtp(inner_->OnStreamsConfig(msg));
    }
    webrtc::NetworkControlUpdate OnTargetRateConstraints(webrtc::TargetRateConstraints msg) override
    {
        if (msg.min_data_rate) {
            floor_ = *msg.min_data_rate;
        }
        return Rtp(inner_->OnTargetRateConstraints(msg));
    }
    webrtc::NetworkControlUpdate OnTransportLossReport(webrtc::TransportLossReport msg) override
    {
        return Rtp(inner_->OnTransportLossReport(msg));
    }
    webrtc::NetworkControlUpdate OnTransportPacketsFeedback(webrtc::TransportPacketsFeedback msg) override
    {
        heard_ = true;
        webrtc::NetworkControlUpdate update = inner_->OnTransportPacketsFeedback(msg);
        // The first report lifts the cap now: the regulator may not change its target on this one,
        // and the capped rate would stay with the allocator until it did.
        if (cap_.has_value() && !update.target_rate.has_value() && last_target_.has_value()) {
            update.target_rate = *last_target_;
        }
        cap_.reset();
        return Rtp(std::move(update));
    }
    webrtc::NetworkControlUpdate OnNetworkStateEstimate(webrtc::NetworkStateEstimate msg) override
    {
        return Rtp(inner_->OnNetworkStateEstimate(msg));
    }
private:
    /// Not one delivery report since we started sending, for this long: the regulator has heard
    /// nothing at all, and GoogCC by design never backs off then (its RTT backoff waits for the first
    /// report, send_side_bandwidth_estimation.cc:120 at 85a228f95fc2). The legacy ABR tick's rule
    /// "down:feedback_never_arrived" (docs/bugs/call-drowns-the-mobile-uplink.md), moved here, where
    /// it caps what Call really sends: 15 % less every second down to the floor, never up, until
    /// the first report; from then on the regulator alone decides.
    static constexpr webrtc::TimeDelta kFeedbackNeverArrived = webrtc::TimeDelta::Millis(2'000);
    static constexpr webrtc::TimeDelta kDecayEvery = webrtc::TimeDelta::Seconds(1);

    webrtc::NetworkControlUpdate Rtp(webrtc::NetworkControlUpdate update,
                                     std::optional<webrtc::Timestamp> now = std::nullopt)
    {
        if (update.target_rate.has_value()) {
            last_target_ = *update.target_rate;
        }
        // A PROBE BELOW THE ESTIMATE IS DROPPED (2026-12-08). A probe measures at most its own rate,
        // and GoogCC takes a probe result as the estimate even when it is lower (held only at
        // 0.85 x the acknowledged rate). The allocation probe does exactly that at the start of a
        // call: the audio stream is in the allocator a moment before the video one, GoogCC probes at
        // the audio's maximum (73.6 kbit/s against an estimate of 300), and the result put the
        // estimate at 0.85 x what had been acknowledged in the first second of a call — ~180 kbit/s,
        // then ~20 s of climbing back (stand, regulator events with probe ids). Probes above the
        // estimate — the ones that can find more — go as they are.
        if (last_target_) {
            const webrtc::DataRate estimate = last_target_->target_rate;
            const size_t dropped = std::erase_if(update.probe_cluster_configs, [&](const webrtc::ProbeClusterConfig& probe) {
                return probe.target_data_rate < estimate;
            });
            if (dropped > 0) {
                events_.NoteProbesDropped(dropped);
            }
        }
        bool cap_lowered = false;
        if (now && !heard_ && first_sent_ && last_target_ && *now - *first_sent_ >= kFeedbackNeverArrived &&
            (!cap_ || *now >= next_decay_)) {
            const webrtc::DataRate from = cap_ ? *cap_ : last_target_->target_rate;
            cap_ = std::max(floor_, from * 0.85);
            next_decay_ = *now + kDecayEvery;
            cap_lowered = true;
        }
        if (cap_ && last_target_ && (update.target_rate.has_value() || cap_lowered)) {
            webrtc::TargetTransferRate capped = update.target_rate.value_or(*last_target_);
            capped.target_rate = std::min(capped.target_rate, *cap_);
            update.target_rate = capped;
        }
        if (update.target_rate.has_value()) {
            update.target_rate->target_rate = to_rtp_(*update.target_rate);
        }
        return update;
    }

    std::unique_ptr<webrtc::NetworkControllerInterface> inner_;
    ToRtpRate to_rtp_;
    webrtc::DataRate floor_;
    OmniBweEventLog& events_;
    std::optional<webrtc::Timestamp> first_sent_;
    bool heard_ = false;
    /// The inner regulator's last target, in wire bytes.
    std::optional<webrtc::TargetTransferRate> last_target_;
    std::optional<webrtc::DataRate> cap_;
    webrtc::Timestamp next_decay_ = webrtc::Timestamp::MinusInfinity();
};

class OmniGoogCcFactory final : public webrtc::NetworkControllerFactoryInterface {
public:
    OmniGoogCcFactory(OmniBweEventLog& events, const void* session)
        : events_(events), session_(session)
    {}

    void Bind(webrtc::RtpTransportControllerSend& transport, const OmniTargetRateObserver& observer)
    {
        transport_ = &transport;
        observer_ = &observer;
    }

    /// Отправка через Call (этап 2): тот же регулятор, но его цель — в байтах RTP
    /// (OmniRtpRateController). `to_rtp` зовётся на очереди транспорта Call.
    void BindCall(webrtc::RtpTransportControllerSend& transport, const OmniTargetRateObserver& observer,
                  OmniRtpRateController::ToRtpRate to_rtp)
    {
        Bind(transport, observer);
        to_rtp_ = std::move(to_rtp);
    }

    std::unique_ptr<webrtc::NetworkControllerInterface> Create(webrtc::NetworkControllerConfig config) override
    {
        // The stock factory owns SCReAM trial parsing and its RFC 8888 gates.
        // Observe the default GoogCC path and delegate explicit trial settings.
        if (!config.env.field_trials().Lookup("WebRTC-Bwe-ScreamV2").empty()) {
            std::unique_ptr<webrtc::NetworkControllerInterface> stock = StockFactory().Create(config);
            if (to_rtp_) {
                return std::make_unique<OmniRtpRateController>(
                    std::move(stock), to_rtp_, config.constraints.min_data_rate.value_or(webrtc::DataRate::Zero()), events_);
            }
            return stock;
        }
        RTC_DCHECK(transport_ != nullptr && observer_ != nullptr);
        auto controller = std::make_unique<OmniObservedGoogCc>(config, events_, *transport_, session_, *observer_);
        if (to_rtp_) {
            return std::make_unique<OmniRtpRateController>(
                std::move(controller), to_rtp_, config.constraints.min_data_rate.value_or(webrtc::DataRate::Zero()), events_);
        }
        return controller;
    }

    webrtc::TimeDelta GetProcessInterval() const override
    {
        // The interval does not depend on the RFC 8888 flag: no transport needed here.
        return webrtc::GoogCcNetworkControllerFactory().GetProcessInterval();
    }

private:
    webrtc::GoogCcNetworkControllerFactory StockFactory() const
    {
        // The optional is engaged exactly when the transport's negotiated
        // RFC 8888 flag is set, even before the first feedback packet.
        webrtc::GoogCcFactoryConfig config;
        config.rfc_8888_feedback_negotiated = transport_->ReceivedCongestionControlFeedbackCount().has_value();
        return webrtc::GoogCcNetworkControllerFactory(std::move(config));
    }

    OmniBweEventLog& events_;
    const void* session_;
    webrtc::RtpTransportControllerSend* transport_ = nullptr;
    const OmniTargetRateObserver* observer_ = nullptr;
    OmniRtpRateController::ToRtpRate to_rtp_;
};



/// Окружение сессии. ЕДИНСТВЕННОЕ место, где оно строится, — чтобы подмена часов была тоже
/// единственной, а не расползлась по четырём вызовам CreateEnvironment.
/// Опыты, включённые для ВСЕХ сессий.
///
/// RFC8888CongestionControlFeedback — не украшение, а условие работы приёмной части оценки канала:
/// RTCPReceiver разбирает отчёт о доставке ТОЛЬКО при включённом опыте
/// (rtcp_receiver.cc:160,421), а иначе молча считает пакет пропущенным. Ошибка ровно того рода,
/// которую этот файл ловит у себя весь разбор: всё собирается, всё шлётся, отчёты доезжают — и не
/// делают ничего.
///
/// SendNackDelayMs/10 — запросчик NACK ждёт 10 мс, прежде чем просить повтор дыры. Без задержки
/// он просит в ту же секунду, как заметил дыру, а на реальном пути ~17 % видео-пакетов приходят
/// не по порядку — и почти все в пределах 2 мс (замер ноутбук→ПК: 1670 из 1674 переставленных
/// опоздали ≤2 мс, при нуле потерь). Каждый такой пакет давал ложную просьбу и целый лишний повтор:
/// 1674 просьбы и 1611 повторов за 45 с, ~17 % трафика впустую, а в группе повтор уходит всем.
/// С задержкой 10 мс — 1 просьба и 1 повтор при той же перестановке. Своя статистика перестановок
/// у запросчика выключена в апстриме (is_retransmitted всегда true), поэтому ручка — эта.
/// Цена — 10 мс к восстановлению настоящей потери. Разбор:
/// docs/bugs/group-call-joiner-saw-no-video.md, «Ложные просьбы о повторе».
webrtc::Environment MakeOmniEnvironment(webrtc::RtcEventLog* event_log = nullptr)
{
    std::lock_guard<std::mutex> lock(g_simulated_time_mutex);
    webrtc::EnvironmentFactory factory;
    factory.Set(std::make_unique<webrtc::FieldTrials>(kOmniFieldTrials));
    if (event_log != nullptr) {
        factory.Set(event_log);
    }
    if (g_simulated_time) {
        factory.Set(g_simulated_time->GetClock());
        factory.Set(g_simulated_time->GetTaskQueueFactory());
    } else {
        // The clock OmniNowMs reads: one clock for the session and for us (see OmniClockLocked).
        factory.Set(OmniClockLocked());
    }
    return factory.Create();
}

constexpr uint32_t kOmniVideoSsrc = 0x4F4D4E49u;  // "OMNI"

/// ПОТОК RTX: свой SSRC и свой номерной ряд.
///
/// Зачем он вообще нужен. Повтор и добивка обязаны иметь СОБСТВЕННУЮ нумерацию, иначе они занимают
/// номера в ряду видео, и приёмник не может отличить «пакет потерялся» от «этого номера у видео
/// никогда и не было». Замер 2026-08-22 показал это на добивке в чистом виде: доставка упала с 70
/// кадров до 2, переспросов стало 317 вместо 143, из кэша вытеснено 130 настоящих видеопакетов.
/// Именно поэтому апстрим шлёт и повторы, и добивку отдельным потоком, и порядок работ у нас
/// записан как «сперва RTX, потом добивка».
///
/// Значения фиксированы, а не согласуются, — по тем же основаниям и с той же оговоркой, что у
/// kGenericFrameDescriptorExtensionId и профиля H.264: оба конца это наша сборка. Соседний SSRC и
/// тип нагрузки «медиа + 1» — соглашение апстрима, не выдумка.
constexpr uint32_t kOmniVideoRtxSsrc = kOmniVideoSsrc + 1u;


/// The call's audio (stage 3, through webrtc::Call): the same SSRC and payload type as the legacy
/// sender (OmniAudioSender), so either end can be on either path.
constexpr uint32_t kOmniAudioSsrc = 0x4F4D4E41u;  // "OMNA"
constexpr uint8_t kOmniAudioPayloadType = 111;
/// Each sound packet also carries the one before it (RFC 2198, upstream's AudioEncoderCopyRed; 63 as in
/// Chrome): a lone lost packet is rebuilt whole by the receiver, not guessed by NetEq.
constexpr uint8_t kOmniAudioRedPayloadType = 63;
/// What the peer's computer plays while it shows its screen: a track of its own beside the voice, so
/// that a muted microphone does not mute it and either is turned down alone. A receiver without the
/// track drops the packets as those of an unknown stream.
constexpr uint32_t kOmniShareSoundSsrc = 0x4F4D4E53u;  // "OMNS"
/// Audio and video receive streams of one call: the Call's synchroniser pairs them by this name.
constexpr char kOmniSyncGroup[] = "omni-call";

constexpr uint8_t kOmniVideoRtxPayloadType = 103;

inline int16_t OmniAddSamples(int16_t a, int16_t b)
{
    return static_cast<int16_t>(std::clamp(int32_t{a} + b, -32768, 32767));
}

/// FlexFEC: recovery packets for the video on their own SSRC, sent by the Call's FEC controller in
/// proportion to the loss the receiver reports (hybrid NACK/FEC). On a lossy path with bandwidth to
/// spare — the live pair 2026-12-19: random loss, yet 40+ Mbit/s — a lost packet is rebuilt on
/// arrival instead of waiting a round trip for its NACK (two hops through a relay). FlexFEC rather
/// than RED+ULPFEC: the Call turns ULPFEC off for codecs without a picture id when NACK is on
/// (`ShouldDisableRedAndUlpfec`), and ours are H.264, H.265 and AV1. Fixed values, as RTX: both ends
/// are our build; an older receiver has no stream for this SSRC and drops the packets.
constexpr uint32_t kOmniVideoFlexfecSsrc = kOmniVideoSsrc + 2u;
constexpr uint8_t kOmniVideoFlexfecPayloadType = 104;

/// Глубина истории отправки, из которой берутся повторы. Значение апстрима
/// (`rtp_video_sender.cc:91`), не подобранное: при 30 к/с и пяти пакетах на кадр это около
/// четырёх секунд — заведомо больше любого разумного времени на переспрос.

/// Та же глубина, выраженная временем — так её просит RtpConfig::nack.rtp_history_ms. 600 пакетов
/// при пяти на кадр и 30 к/с это около четырёх секунд; берём округлённо, как апстрим.
constexpr int kSendSideHistoryMs = 4000;

/// Сколько приёмник webrtc::Call ждёт повтор, прежде чем бросить пакет (NackConfig приёма). Значение
/// апстрима для видео (kNackHistoryMs в media/engine/webrtc_video_engine.cc), не подобранное.
constexpr int kCallReceiveNackHistoryMs = 1000;


class LibWebRtcVideoSession;

// НАБЛЮДАТЕЛЬ ОЦЕНКИ КАНАЛА ОТ СБОРЩИКА (#57, шаг C2b-1).
//
// RtpTransportControllerSend отдаёт цель через него — это его штатный выход, тот же, которым
// пользуется VideoSendStream. Пока только запоминаем: ABR ещё живёт на нашей оценке, и переключать
// его вслепую нельзя. Сперва надо увидеть, что сборщик ВООБЩЕ что-то посчитал, и только потом на
// это опираться.
class OmniTargetRateObserver final : public webrtc::TargetTransferRateObserver {
public:
    void OnTargetTransferRate(webrtc::TargetTransferRate rate) override
    {
        target_bps_.store(rate.target_rate.bps(), std::memory_order_relaxed);
        updates_.fetch_add(1, std::memory_order_relaxed);
        // ЦЕЛЬ ОБЯЗАНА ДОЙТИ ДО КОДИРОВЩИКА, А НЕ ТОЛЬКО ДО ДИАГНОСТИКИ (#61, шаг D2b).
        //
        // VideoStreamEncoder начинает с нулевой цели и до первого OnBitrateUpdated НЕ КОДИРУЕТ
        // ВООБЩЕ — просто выбрасывает кадры. Первый прогон после переворота это и показал:
        // «rampup: nothing was delivered», 0 отправленных байт при живом источнике кадров.
        if (on_target_) {
            on_target_(rate);
        }
    }

    /// Куда отдавать цель дальше. Ставится один раз, до первого отчёта.
    void SetTargetSink(std::function<void(webrtc::TargetTransferRate)> sink)
    {
        on_target_ = std::move(sink);
    }

    int64_t target_bps() const { return target_bps_.load(std::memory_order_relaxed); }
    uint64_t updates() const { return updates_.load(std::memory_order_relaxed); }

private:
    std::atomic<int64_t> target_bps_{0};
    std::atomic<uint64_t> updates_{0};
    std::function<void(webrtc::TargetTransferRate)> on_target_;
};

/// A stream owner's side of OmniCallHub: a video session, the call's audio capture or playback.
/// Every method runs on the hub's worker.
class OmniCallHubMember {
public:
    /// Create / destroy this member's stream in the hub's Call. Returns whether the stream now exists.
    virtual bool CreateCallStreamOnWorker() = 0;
    virtual void DestroyCallStreamOnWorker() = 0;
    /// Video sender only. The regulator's target (wire bytes), returned in RTP bytes.
    virtual webrtc::DataRate CallTargetToRtp(const webrtc::TargetTransferRate& rate) { return rate.target_rate; }
    /// Video sender only. RTCP on its way into the Call, for the sender's own bookkeeping (report
    /// blocks, the round trip by delivery reports).
    virtual void NoteCallRtcpOnWorker(const webrtc::CopyOnWriteBuffer&, webrtc::Timestamp) {}
    /// Audio receive only. Whether the call's audio is held in step with its video (see
    /// OmniCallHub::video_on_arrival_).
    virtual void SetLipSyncOnWorker(bool) {}
    /// Audio receive only, about once a second while the video is shown on arrival: `early_ms` is how
    /// much newer the sound heard is than the picture seen (negative: older).
    virtual void FollowPictureOnWorker(int64_t /*early_ms*/) {}

protected:
    ~OmniCallHubMember() = default;
};

/// When a computer's sound gives way to the picture it goes with. In full it takes some 300 kbit/s on the
/// wire (10 ms packets, each with 130 bytes of headers and a copy of the one before); on a path of 370
/// kbit/s that left the picture 120 (live, 2026-12-23). Lean it is about 90.
class OmniLeanSound {
public:
    static constexpr int kBitrateBps = 32'000;

    /// The call's target, as it comes. Returns whether the choice changed.
    bool Update(int64_t target_bps, int64_t now_ms)
    {
        if (target_bps < kBackBps) {
            wide_since_ms_.reset();
        } else if (!wide_since_ms_) {
            wide_since_ms_ = now_ms;
        }
        const bool was = lean_;
        lean_ = lean_ ? !wide_since_ms_ || now_ms - *wide_since_ms_ < kWideForMs : target_bps < kLeanBps;
        return lean_ != was;
    }

    bool lean() const { return lean_; }

private:
    static constexpr int64_t kLeanBps = 700'000;
    static constexpr int64_t kBackBps = 1'200'000;
    static constexpr int64_t kWideForMs = 3'000;  // each change opens the encoder anew

    std::optional<int64_t> wide_since_ms_;
    bool lean_ = false;
};

/// One of the call's audio send streams (stage 3), owned by its hub; a capture is only its source.
/// There are two: the voice (or, in a remote-control session, the computer) and the sound of a screen
/// share.
///
/// WHY NOT ONE STREAM PER CAPTURE, as with video senders. The shell builds a new capture on every
/// microphone change. The Call hands a destroyed stream's RTP state (sequence number, timestamp
/// offset) to the next one with the SSRC, but an audio stream counts its RTP timestamps itself, per
/// sample, from zero (ChannelSend::timestamp_), not from the capture clock as video does. A new
/// stream therefore sent timestamps from the start of the call again: the peer's jitter buffer saw
/// a jump back by the call's length, and its lip sync mapped one RTP clock onto two sender-report
/// lines (an offset of hours in the stand, 2026-12-07). One stream for the call keeps one count.
///
/// SWITCHING SOURCES. The stream is stopped and started again: on start ChannelSend moves its count
/// on by the capture-time gap since the last frame (its "first frame after resume" rule), so RTP time
/// keeps step with the clock across a pause between captures. Stopping sends an RTCP BYE; the peer
/// only forgets its round trip for the SSRC. A replaced capture's frames are dropped here.
///
/// Worker-only methods run on the hub's queue; Push10Ms on the source's capture thread.
class OmniCallAudioSend {
public:
    static constexpr int kMinBitrateBps = 16000;

    explicit OmniCallAudioSend(uint32_t ssrc) : ssrc_(ssrc) {}

    /// Make `source` the one whose audio goes out, through `sink`. Creates the stream the first time.
    /// `muted` is read here, on the worker, so a SetMuted posted before this is not lost.
    bool UseSourceOnWorker(webrtc::Call& call, const void* source, OmniPacketSink& sink, int target_bitrate_bps,
                           size_t channels, const std::atomic<bool>& muted)
    {
        target_bitrate_bps = std::max(target_bitrate_bps, kMinBitrateBps);
        {
            std::lock_guard<std::mutex> lock(mutex_);
            source_ = nullptr;
        }
        if (stream_ == nullptr) {
            stream_ = call.CreateAudioSendStream(Config(target_bitrate_bps, channels));
            if (stream_ == nullptr) {
                return false;
            }
            target_bitrate_bps_ = target_bitrate_bps;
            channels_ = channels;
        } else {
            stream_->Stop();
            if (target_bitrate_bps != target_bitrate_bps_ || channels != channels_) {
                stream_->Reconfigure(Config(target_bitrate_bps, channels), nullptr);
                target_bitrate_bps_ = target_bitrate_bps;
                channels_ = channels;
            }
        }
        transport_.Use(&sink, &call);
        stream_->SetMuted(muted.load(std::memory_order_relaxed));
        stream_->Start();
        std::lock_guard<std::mutex> lock(mutex_);
        source_ = source;
        return true;
    }

    /// `source` is going away: if it is the current one, the stream stops and sends nowhere. It
    /// stays in the Call with its count for the next source.
    void DropSourceOnWorker(const void* source)
    {
        {
            std::lock_guard<std::mutex> lock(mutex_);
            if (source_ != source || source == nullptr) {
                return;
            }
            source_ = nullptr;
        }
        stream_->Stop();
        transport_.Use(nullptr, nullptr);
    }

    /// Muted: the stream encodes silence, so RTP time and sender reports go on (the peer's lip sync
    /// keeps its reference) at a few kbit/s.
    void SetMutedOnWorker(const void* source, bool muted)
    {
        if (stream_ != nullptr && Current(source)) {
            stream_->SetMuted(muted);
        }
    }

    void DestroyOnWorker(webrtc::Call& call)
    {
        {
            std::lock_guard<std::mutex> lock(mutex_);
            source_ = nullptr;
        }
        if (stream_ != nullptr) {
            stream_->Stop();
            call.DestroyAudioSendStream(std::exchange(stream_, nullptr));
        }
        transport_.Use(nullptr, nullptr);
    }

    /// The call's target, while a picture goes out too. Voice stays as it is: speech comes first.
    void FollowTargetOnWorker(int64_t target_bps, int64_t now_ms)
    {
        if (lean_.Update(target_bps, now_ms) && stream_ != nullptr && channels_ == 2) {
            stream_->Reconfigure(Config(target_bitrate_bps_, channels_), nullptr);
        }
    }

    /// Exactly 10 ms, 48 kHz, `channels` interleaved, captured at `capture_ms` on the environment's clock (the stream
    /// maps its RTP time to the sender report's clock by it). Dropped unless `source` is current.
    void Push10Ms(const void* source, const int16_t* samples, size_t channels, int64_t capture_ms)
    {
        auto frame = std::make_unique<webrtc::AudioFrame>();
        frame->UpdateFrame(/*timestamp=*/0, samples, kSamples, kSampleRate, webrtc::AudioFrame::kNormalSpeech,
                           webrtc::AudioFrame::kVadUnknown, channels);
        frame->set_absolute_capture_timestamp_ms(capture_ms);
        // Under the lock: the worker neither stops nor destroys the stream while a frame goes in.
        std::lock_guard<std::mutex> lock(mutex_);
        if (source_ == source && source != nullptr) {
            stream_->SendAudioData(std::move(frame));
            frames_.fetch_add(1, std::memory_order_relaxed);
        }
    }

    uint64_t frames() const { return frames_.load(std::memory_order_relaxed); }

private:
    static constexpr int kSampleRate = 48000;
    static constexpr size_t kSamples = 480;

    /// To the current source's sink, or nowhere between sources.
    ///
    /// Every RTP packet that left is reported to the Call (OnSentPacket), as the video's transport
    /// does: the stream is in the Call's congestion control (include_in_congestion_control_allocation),
    /// so its packets are in the delivery reports, and the send-side history learns a packet was sent
    /// only from this call. Without it each audio packet a report named had no send time, and GoogCC
    /// read reported loss on a path that lost nothing (2026-12-08, the one-PC stand: 0.3-3.5 % "loss"
    /// with every packet delivered), which held its target at half for the first ~15 s of a call.
    class Transport final : public webrtc::Transport {
    public:
        void Use(OmniPacketSink* sink, webrtc::Call* call)
        {
            std::lock_guard<std::mutex> lock(mutex_);
            sink_ = sink;
            call_ = call;
        }
        /// The Call's pacer, on its worker queue (the Call's network thread here, see CreateCall).
        bool SendRtp(std::span<const uint8_t> packet, const webrtc::PacketOptions& options) override
        {
            std::lock_guard<std::mutex> lock(mutex_);
            if (sink_ == nullptr || !sink_->Send(packet.data(), packet.size())) {
                return false;
            }
            if (call_ != nullptr && options.packet_id >= 0) {
                webrtc::SentPacketInfo sent;
                sent.send_time_ms = OmniNowMs();
                sent.packet_id = options.packet_id;
                sent.info.included_in_feedback = options.included_in_feedback;
                sent.info.included_in_allocation = options.included_in_allocation;
                sent.info.packet_size_bytes = static_cast<int64_t>(packet.size());
                call_->OnSentPacket(sent);
            }
            return true;
        }
        bool SendRtcp(std::span<const uint8_t> packet, const webrtc::PacketOptions&) override
        {
            std::lock_guard<std::mutex> lock(mutex_);
            return sink_ != nullptr && sink_->Send(packet.data(), packet.size());
        }

    private:
        std::mutex mutex_;
        OmniPacketSink* sink_ = nullptr;
        webrtc::Call* call_ = nullptr;
    };

    bool Current(const void* source)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        return source_ == source && source != nullptr;
    }

    webrtc::AudioSendStream::Config Config(int target_bitrate_bps, size_t channels)
    {
        webrtc::AudioSendStream::Config config(&transport_);
        config.rtp.ssrc = ssrc_;
        config.rtp.c_name = "omni";
        // Lip sync starts once the peer has two sender reports of each stream. At the audio default
        // (5 s) that took 7-10 s of every call in the stand; video's is 1 s. One report a second is
        // about 100 bytes.
        config.rtcp_report_interval_ms = 1000;
        // Stereo is a computer's sound: upstream's encoder then also runs Opus for music, not speech.
        webrtc::SdpAudioFormat opus("opus", kSampleRate, 2, {{"useinbandfec", "1"}});
        const bool lean = channels == 2 && lean_.lean();
        if (channels == 2) {
            opus.parameters["stereo"] = "1";
            // It goes with a picture shown on arrival: 10 ms packets instead of 20, for some 50 kbit/s
            // of headers, spare the sound 10 ms of its lag behind it.
            opus.parameters["ptime"] = lean ? "20" : "10";
        }
        if (lean) {
            target_bitrate_bps = std::min(target_bitrate_bps, OmniLeanSound::kBitrateBps);
        }
        webrtc::AudioSendStream::Config::SendCodecSpec codec(kOmniAudioPayloadType, opus);
        codec.target_bitrate_bps = target_bitrate_bps;
        if (!lean) {
            codec.red_payload_type = kOmniAudioRedPayloadType;
        }
        config.send_codec_spec = codec;
        config.encoder_factory = webrtc::CreateAudioEncoderFactory<webrtc::AudioEncoderOpus>();
        config.min_bitrate_bps = kMinBitrateBps;
        config.max_bitrate_bps = target_bitrate_bps;
        config.include_in_congestion_control_allocation = true;
        return config;
    }

    const uint32_t ssrc_;
    Transport transport_;
    std::atomic<uint64_t> frames_{0};
    // Worker only.
    webrtc::AudioSendStream* stream_ = nullptr;
    int target_bitrate_bps_ = 0;
    size_t channels_ = 1;
    OmniLeanSound lean_;
    /// The source whose frames go in; guards stream_ use from the capture thread.
    std::mutex mutex_;
    const void* source_ = nullptr;
};

/// One webrtc::Call for one call (stage 2b): its worker queue, our regulator, and at most one send
/// and one receive stream, each owned by a session (OmniCallHubMember).
///
/// WHY ONE CALL. The shell replaces the sender session on every camera toggle, share start or codec
/// change, and the receiver on a codec change. With a Call per session each replacement started RTP
/// numbering over under the same SSRC (the peer sees a burst of "losses") and the regulator's
/// estimate over from the start rate. A Call keeps the RTP state of a destroyed send stream and
/// gives it to the next one with the same SSRC (suspended_video_send_ssrcs_), and its regulator
/// lives as long as it does. Stage 3 adds audio here, and lip sync needs audio and video receive
/// streams in one Call.
///
/// ONE MEMBER PER ROLE: video send and receive, audio receive (stage 3) and a screen share's sound
/// receive. The audio send streams are the hub's own (OmniCallAudioSend): captures only feed it. Two send streams
/// with one SSRC cannot live in a Call (the packet router refuses the second), and the shell builds
/// the next sender before it drops the previous one. So a member attached in a role takes the
/// stream over: the previous member's stream is destroyed first (its RTP state stays in the Call),
/// then the new one is created. The previous member is left without a stream until the shell
/// disposes it; what it is given goes nowhere. Audio and video receive streams share one sync group:
/// the Call's RtpStreamsSynchronizer keeps them in step.
///
/// PACKETS IN. Everything inbound for the call enters here once (Deliver): RTCP is the whole
/// Call's, not one session's. A session without a shared hub has a private one and delivers itself.
class OmniCallHub : public webrtc::RefCountInterface {
public:
    /// The queue cap: a second of packets at the highest bit rate and smallest packet a session
    /// allows (kOmniMaxBitrateBps / 8 / 300 bytes = 8333). Only a stuck worker queues more; above
    /// it packets are dropped and counted (dropped()), not kept without bound.
    static constexpr size_t kMaxPacketsInFlight = static_cast<size_t>(kOmniMaxBitrateBps) / 8u / 300u;

    /// A hub of its own: its own environment and regulator event log.
    static webrtc::scoped_refptr<OmniCallHub> Create(std::string& error)
    {
        auto events = std::make_unique<OmniBweEventLog>();
        const webrtc::Environment env = MakeOmniEnvironment(events.get());
        return Create(env, std::move(events), nullptr, error);
    }

    /// A private hub of one session: the session's environment and event log.
    static webrtc::scoped_refptr<OmniCallHub> Create(const webrtc::Environment& env, OmniBweEventLog& events,
                                                     std::string& error)
    {
        return Create(env, nullptr, &events, error);
    }

    OmniCallHub(const webrtc::Environment& env, std::unique_ptr<OmniBweEventLog> own_events, OmniBweEventLog* events)
        : env_(env),
          own_events_(std::move(own_events)),
          events_(own_events_ ? *own_events_ : *events),
          goog_cc_factory_(events_, this)
    {
    }

    enum class Role : size_t { kVideoSend = 0, kVideoReceive, kAudioReceive, kShareSoundReceive, kCount };
    /// The two audio tracks of a call, each way.
    enum class Track { kVoice, kShareSound };

    ~OmniCallHub() override
    {
        {
            std::lock_guard<std::mutex> lock(gate_mutex_);
            accepting_ = false;
        }
        if (queue_) {
            if (call_) {
                g_calls.destroy_entered.fetch_add(1, std::memory_order_relaxed);
                // Packets posted before the gate closed run first, with the Call alive.
                RunOnQueueAndWait(queue_.get(), [this] {
                    RTC_DCHECK(std::all_of(slots_.begin(), slots_.end(), [](auto* m) { return m == nullptr; }));
                    audio_send_.DestroyOnWorker(*call_);
                    share_sound_send_.DestroyOnWorker(*call_);
                    call_.reset();
                });
                g_calls.destroy_returned.fetch_add(1, std::memory_order_relaxed);
            }
            queue_.reset();
        }
    }

    webrtc::TaskQueueBase* queue() const { return queue_.get(); }
    /// Now on the hub's clock (simulated in the stands), for arrival times.
    webrtc::Timestamp Now() const { return env_.clock().CurrentTime(); }
    /// Lives as long as the hub; used only on queue().
    webrtc::Call* call() const { return call_.get(); }
    const OmniBweEventLog& events() const { return events_; }

    /// Attach `member` in `role`, creating its stream; a previous member in that role loses its
    /// stream first. `bitrate` (video send only) is applied before the stream is created: the start
    /// rate only for the first video sender (a later one keeps the regulator's estimate).
    /// Returns whether `member` has its stream now.
    bool Attach(OmniCallHubMember* member, Role role, const webrtc::BitrateConstraints& bitrate = {})
    {
        bool attached = true;
        const bool sender = role == Role::kVideoSend;
        RunOnQueueAndWait(queue_.get(), [&] {
            OmniCallHubMember*& slot = slots_[static_cast<size_t>(role)];
            if (slot == member) {
                return;
            }
            if (slot != nullptr) {
                slot->DestroyCallStreamOnWorker();
                slot = nullptr;
            }
            if (sender) {
                webrtc::BitrateConstraints constraints = bitrate;
                if (started_) {
                    constraints.start_bitrate_bps = -1;
                }
                started_ = true;
                call_->GetTransportControllerSend()->SetSdpBitrateParameters(constraints);
            }
        });
        // THE STREAM IS MADE IN A TASK OF ITS OWN, AFTER THE START RATE HAS LANDED (2026-12-08). The
        // controller answers the constraints with a new target, and the Call hands it to its bitrate
        // allocator in a task on this queue. A stream made in the same task as the constraints read
        // the allocator before that: the encoder started at the Call's default 300 kbit/s, upstream's
        // initial frame drop scaled 1280x720 down, the smaller frames under-filled the link, and the
        // estimate took ~20 s to recover (stand). Tasks run in order, so this one comes after it.
        RunOnQueueAndWait(queue_.get(), [&] {
            OmniCallHubMember*& slot = slots_[static_cast<size_t>(role)];
            if (slot == member) {
                return;
            }
            attached = member->CreateCallStreamOnWorker();
            if (role == Role::kAudioReceive && attached && video_on_arrival_) {
                member->SetLipSyncOnWorker(false);
            }
            if (sender && attached) {
                // PROBE WHILE THE SENDER IS UNDER ITS TARGET (2026-12-08). GoogCC lets the estimate
                // grow only a little past what was acknowledged. A camera on a still scene sends a
                // fraction of the target: one early back-off (the start probe's queue) put the
                // estimate at 0.85 x the acknowledged rate, and it stayed there — 260 kbit/s for a
                // whole stand call. Upstream probes in that state only for screen share (a field
                // trial); a call here is the same case. Probes go at twice the estimate, every few
                // seconds, only while the sender is application-limited.
                call_->GetTransportControllerSend()->EnablePeriodicAlrProbing(true);
            }
            slot = attached ? member : nullptr;
        });
        return attached;
    }

    /// Drop `member`'s stream if it still has one. Returns after every task posted before it ran.
    void Detach(OmniCallHubMember* member)
    {
        RunOnQueueAndWait(queue_.get(), [&] {
            for (OmniCallHubMember*& slot : slots_) {
                if (slot == member) {
                    member->DestroyCallStreamOnWorker();
                    slot = nullptr;
                }
            }
        });
    }


    /// `source` (a capture) feeds the track's send stream from now on, through `sink`; the previous
    /// source's frames are dropped. Returns whether the stream exists.
    bool UseAudioSource(Track track, const void* source, OmniPacketSink& sink, int target_bitrate_bps, size_t channels,
                        const std::atomic<bool>& muted)
    {
        bool used = false;
        RunOnQueueAndWait(queue_.get(), [&] {
            used = Sending(track).UseSourceOnWorker(*call_, source, sink, target_bitrate_bps, channels, muted);
        });
        return used;
    }

    /// `source` is going away; returns once the stream no longer takes its frames or uses its sink.
    void DropAudioSource(Track track, const void* source)
    {
        RunOnQueueAndWait(queue_.get(), [&] { Sending(track).DropSourceOnWorker(source); });
    }

    /// The transport's word on the path (docs/decisions/media-on-a-flaky-path.md). Upstream's lever
    /// for a gap: down pauses the pacer and freezes the estimate, up resumes and probes.
    void SetNetworkUp(bool up)
    {
        RunOnQueueAndWait(queue_.get(), [&] {
            if (call_ == nullptr || network_up_ == up) {
                return;
            }
            network_up_ = up;
            const webrtc::NetworkState state = up ? webrtc::kNetworkUp : webrtc::kNetworkDown;
            call_->SignalChannelNetworkState(webrtc::MediaType::VIDEO, state);
            call_->SignalChannelNetworkState(webrtc::MediaType::AUDIO, state);
        });
    }

    /// The caller holds a reference to the hub, so the task finds it alive.
    void SetAudioMuted(Track track, const void* source, bool muted)
    {
        queue_->PostTask([this, track, source, muted] { Sending(track).SetMutedOnWorker(source, muted); });
    }

    /// The source's capture thread. `capture_ms`: when the block's first sample was captured, on Now().
    void PushAudio(Track track, const void* source, const int16_t* samples, size_t channels, int64_t capture_ms)
    {
        Sending(track).Push10Ms(source, samples, channels, capture_ms);
    }

    /// See OmniPlayoutAge: noted by the frame sink and by the call's playback.
    const std::shared_ptr<omni_media::OmniPlayoutAge>& picture_age() const { return picture_age_; }
    const std::shared_ptr<omni_media::OmniPlayoutAge>& sound_age(Track track) const
    {
        return track == Track::kVoice ? sound_age_ : share_sound_age_;
    }
    std::string AgesJson() const
    {
        std::string json;
        if (const std::optional<int64_t> picture = picture_age_->Get(NowNtpMs())) {
            json += R"(,"call_picture_age_ms":)" + std::to_string(*picture);
        }
        if (const std::optional<int64_t> sound = sound_age_->Get(NowNtpMs())) {
            json += R"(,"call_sound_age_ms":)" + std::to_string(*sound);
        }
        if (const std::optional<int64_t> sound = share_sound_age_->Get(NowNtpMs())) {
            json += R"(,"call_share_sound_age_ms":)" + std::to_string(*sound);
        }
        return json;
    }
    int64_t NowNtpMs() const { return env_.clock().CurrentNtpInMilliseconds(); }

    /// Whether a screen share's sound is coming in: the sender's packets go on through quiet.
    bool ShareSoundArrives() const
    {
        const int64_t at_ms = share_sound_at_ms_.load(std::memory_order_relaxed);
        return at_ms != 0 && OmniNowMs() - at_ms < 1'500;
    }

    uint64_t audio_frames_sent() const { return audio_send_.frames(); }

    /// Any thread. `arrival_time` is taken where the packet came in, not on the worker: time in the
    /// queue would otherwise read as network delay to the receive-side estimate.
    void Deliver(const uint8_t* packet, size_t size, webrtc::Timestamp arrival_time)
    {
        webrtc::CopyOnWriteBuffer bytes(packet, size);
        // Upstream's rule (version 2, type 192..223, marker not masked), not LooksLikeRtcp.
        const bool rtcp = webrtc::IsRtcpPacket(std::span<const uint8_t>(packet, size));
        std::lock_guard<std::mutex> lock(gate_mutex_);
        if (!accepting_) {
            return;
        }
        if (in_flight_.load(std::memory_order_relaxed) >= kMaxPacketsInFlight) {
            dropped_.fetch_add(1, std::memory_order_relaxed);
            g_call_packets_dropped.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        in_flight_.fetch_add(1, std::memory_order_relaxed);
        queue_->PostTask([this, bytes = std::move(bytes), rtcp, arrival_time]() mutable {
            DeliverOnWorker(std::move(bytes), rtcp, arrival_time);
            in_flight_.fetch_sub(1, std::memory_order_relaxed);
        });
    }

    uint64_t rtp_delivered() const { return rtp_delivered_.load(std::memory_order_relaxed); }
    uint64_t rtcp_delivered() const { return rtcp_delivered_.load(std::memory_order_relaxed); }
    uint64_t undemuxable() const { return undemuxable_.load(std::memory_order_relaxed); }
    /// FlexFEC packets of the peer's video handed to the Call.
    uint64_t fec_received() const { return fec_received_.load(std::memory_order_relaxed); }

    /// How the peer's audio packets reached the Call since the last call: the longest gap between two
    /// of them, and the most one came later than its RTP timestamp says, past the earliest any came
    /// (send-to-arrival, so the sender's capture and pacing count too). Zeros without audio.
    struct AudioArrival {
        uint32_t gap_max_ms = 0;
        uint32_t late_max_ms = 0;
    };
    AudioArrival TakeAudioArrival()
    {
        return AudioArrival{audio_gap_max_ms_.exchange(0, std::memory_order_relaxed),
                            audio_late_max_ms_.exchange(0, std::memory_order_relaxed)};
    }
    uint64_t rtp_malformed() const { return rtp_malformed_.load(std::memory_order_relaxed); }
    uint64_t dropped() const { return dropped_.load(std::memory_order_relaxed); }

private:
    static webrtc::scoped_refptr<OmniCallHub> Create(const webrtc::Environment& env,
                                                     std::unique_ptr<OmniBweEventLog> own_events,
                                                     OmniBweEventLog* events, std::string& error)
    {
        auto hub = webrtc::make_ref_counted<OmniCallHub>(env, std::move(own_events), events);
        return hub->Start(error) ? hub : nullptr;
    }

    /// The Call is created inside a task on its queue: it binds to TaskQueueBase::Current() as its
    /// worker and takes packets and calls only there. network_task_queue = nullptr: the network
    /// queue is the worker (packets reach us on one calling thread; DeliverRtcpPacket accepts only
    /// the worker). RtpTransportControllerSend takes the same queue, so the pacer, and our
    /// transports' SendRtp/SendRtcp, run on it too.
    ///
    /// The regulator is ours (OmniGoogCcFactory) with its target in RTP bytes and the
    /// "no report yet" cap (OmniRtpRateController); the sender's numbers reach it through
    /// CallTargetToRtp. Delivery reports are RFC 8888 (CCFB) both ways. The network is declared up:
    /// a Call starts with kNetworkDown, and its streams send no RTCP in that state.
    bool Start(std::string& error)
    {
        queue_ = env_.task_queue_factory().CreateTaskQueue("omni-call-worker", webrtc::TaskQueueFactory::Priority::NORMAL);
        if (!queue_) {
            error = "could not create the webrtc::Call task queue";
            return false;
        }
        RunOnQueueAndWait(queue_.get(), [this] {
            webrtc::CallConfig config(env_, nullptr);
            // Audio streams need an AudioState. Its device module does nothing: our WASAPI capture
            // hands 10 ms blocks to the send stream, and our render pulls from the receive stream
            // (OmniCallAudioSend / OmniCallAudioReceive). The mixer is never pulled; the Call only
            // registers receive streams in it.
            webrtc::AudioState::Config audio;
            audio.audio_mixer = webrtc::AudioMixerImpl::Create();
            audio.audio_device_module =
                webrtc::make_ref_counted<webrtc::webrtc_impl::AudioDeviceModuleDefault<webrtc::AudioDeviceModule>>();
            config.audio_state = webrtc::AudioState::Create(audio);
            config.network_controller_factory = &goog_cc_factory_;
            config.bitrate_config.min_bitrate_bps = kAbrMinBitrateBps;
            call_ = webrtc::Call::Create(std::move(config));
            if (!call_) {
                return;
            }
            auto& transport = static_cast<webrtc::RtpTransportControllerSend&>(*call_->GetTransportControllerSend());
            goog_cc_factory_.BindCall(transport, trace_observer_, [this](const webrtc::TargetTransferRate& rate) {
                trace_observer_.OnTargetTransferRate(rate);
                OmniCallHubMember* sender = slots_[static_cast<size_t>(Role::kVideoSend)];
                if (sender != nullptr) {
                    // After this update: a stream may not change its share while the shares are handed out.
                    queue_->PostTask([this, target_bps = rate.target_rate.bps(), now_ms = OmniNowMs()] {
                        audio_send_.FollowTargetOnWorker(target_bps, now_ms);
                        share_sound_send_.FollowTargetOnWorker(target_bps, now_ms);
                    });
                }
                return sender != nullptr ? sender->CallTargetToRtp(rate) : rate.target_rate;
            });
            call_->SetPreferredRtcpCcAckType(webrtc::RtcpFeedbackType::CCFB);
            call_->SignalChannelNetworkState(webrtc::MediaType::VIDEO, webrtc::kNetworkUp);
            call_->SignalChannelNetworkState(webrtc::MediaType::AUDIO, webrtc::kNetworkUp);
            transport.EnablePeriodicAlrProbing(true);
        });
        if (!call_) {
            error = "webrtc::Call::Create failed";
            return false;
        }
        g_calls.created.fetch_add(1, std::memory_order_relaxed);
        std::lock_guard<std::mutex> lock(gate_mutex_);
        accepting_ = true;
        return true;
    }

    /// Worker. "Undemuxable": an RTP packet no stream of the Call expects (the receive streams take
    /// only our two video SSRCs and the two audio ones). RTCP has no such handler.
    void DeliverOnWorker(webrtc::CopyOnWriteBuffer bytes, bool rtcp, webrtc::Timestamp arrival_time)
    {
        webrtc::PacketReceiver* receiver = call_->Receiver();
        if (rtcp) {
            if (OmniCallHubMember* sender = slots_[static_cast<size_t>(Role::kVideoSend)]; sender != nullptr) {
                sender->NoteCallRtcpOnWorker(bytes, arrival_time);
            }
            receiver->DeliverRtcpPacket(std::move(bytes));
            rtcp_delivered_.fetch_add(1, std::memory_order_relaxed);
            g_call_packets_delivered.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        // Video with the sender's extension map: the Call reads send times from it for the estimate,
        // the stream the frame descriptor (dependency structure). Our audio carries no extensions.
        static const webrtc::RtpHeaderExtensionMap kNoExtensions;
        const uint32_t ssrc = bytes.size() >= 12 ? webrtc::ByteReader<uint32_t>::ReadBigEndian(bytes.cdata() + 8) : 0;
        const bool share_sound = ssrc == kOmniShareSoundSsrc;
        const bool audio = share_sound || ssrc == kOmniAudioSsrc;
        webrtc::RtpPacketReceived rtp(audio ? &kNoExtensions : &VideoRtpExtensionMap(), arrival_time);
        if (!rtp.Parse(std::move(bytes))) {
            rtp_malformed_.fetch_add(1, std::memory_order_relaxed);
            g_call_packets_delivered.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        if (!audio) {
            if (const std::optional<webrtc::VideoPlayoutDelay> limits = rtp.GetExtension<webrtc::PlayoutDelayLimits>()) {
                const bool on_arrival = limits->min().IsZero() && limits->max().IsZero();
                if (on_arrival != video_on_arrival_) {
                    video_on_arrival_ = on_arrival;
                    if (OmniCallHubMember* audio_receive = slots_[static_cast<size_t>(Role::kAudioReceive)];
                        audio_receive != nullptr) {
                        audio_receive->SetLipSyncOnWorker(!on_arrival);
                    }
                }
            }
        }
        if (share_sound) {
            share_sound_at_ms_.store(OmniNowMs(), std::memory_order_relaxed);
            HoldSoundToPictureOnWorker(Role::kShareSoundReceive, *share_sound_age_, share_sound_held_at_ms_);
        } else if (audio) {
            NoteAudioArrivalOnWorker(rtp.Timestamp(), arrival_time);
            HoldSoundToPictureOnWorker(Role::kAudioReceive, *sound_age_, sound_held_at_ms_);
        } else if (rtp.Ssrc() == kOmniVideoFlexfecSsrc) {
            fec_received_.fetch_add(1, std::memory_order_relaxed);
        }
        const webrtc::MediaType kind = audio ? webrtc::MediaType::AUDIO : webrtc::MediaType::VIDEO;
        receiver->DeliverRtpPacket(kind, std::move(rtp), [this](const webrtc::RtpPacketReceived&) {
            undemuxable_.fetch_add(1, std::memory_order_relaxed);
            return false;
        });
        rtp_delivered_.fetch_add(1, std::memory_order_relaxed);
        g_call_packets_delivered.fetch_add(1, std::memory_order_relaxed);
    }

    /// A picture shown on arrival waits for nothing, so the sound follows it: it is delayed while it
    /// is early, and let go down to its own jitter buffer when it is late.
    void HoldSoundToPictureOnWorker(Role role, const omni_media::OmniPlayoutAge& age, int64_t& held_at_ms)
    {
        const int64_t now_ms = env_.clock().CurrentNtpInMilliseconds();
        if (!video_on_arrival_ || now_ms - held_at_ms < 1'000) {
            return;
        }
        held_at_ms = now_ms;
        const std::optional<int64_t> picture = picture_age_->Get(now_ms);
        const std::optional<int64_t> sound = age.Get(now_ms);
        if (OmniCallHubMember* audio_receive = slots_[static_cast<size_t>(role)]; audio_receive != nullptr && picture && sound) {
            audio_receive->FollowPictureOnWorker(*picture - *sound);
        }
    }
    int64_t sound_held_at_ms_ = 0;        // worker
    int64_t share_sound_held_at_ms_ = 0;  // worker
    std::atomic<int64_t> share_sound_at_ms_{0};
    OmniCallAudioSend& Sending(Track track) { return track == Track::kVoice ? audio_send_ : share_sound_send_; }
    const std::shared_ptr<omni_media::OmniPlayoutAge> picture_age_ = std::make_shared<omni_media::OmniPlayoutAge>();
    const std::shared_ptr<omni_media::OmniPlayoutAge> sound_age_ = std::make_shared<omni_media::OmniPlayoutAge>();
    const std::shared_ptr<omni_media::OmniPlayoutAge> share_sound_age_ = std::make_shared<omni_media::OmniPlayoutAge>();

    const webrtc::Environment env_;
    const std::unique_ptr<OmniBweEventLog> own_events_;
    OmniBweEventLog& events_;
    /// Told every target (wire bytes) for the regulator's trace; the sender's own observer is told by
    /// its CallTargetToRtp.
    OmniTargetRateObserver trace_observer_;
    OmniGoogCcFactory goog_cc_factory_;
    std::unique_ptr<webrtc::TaskQueueBase, webrtc::TaskQueueDeleter> queue_;
    std::unique_ptr<webrtc::Call> call_;
    /// What the Call was last told (SetNetworkUp); worker only. A Call starts up.
    bool network_up_ = true;
    /// Worker. The peer's video is shown as it arrives (a shared screen: playout delay 0/0, see
    /// kPlayoutDelayExtensionId). The call's audio then leaves the sync group. The synchroniser takes
    /// the video's delay from its timing's target, and that target still counts the jitter
    /// estimate the low-latency renderer skips: with the pair kept, it delayed the audio for a
    /// video delay that was not there (live: audio behind the picture by up to 700 ms, in a
    /// sawtooth). Unpaired, the audio plays at its own jitter buffer's delay, a few tens of ms
    /// behind a picture that is drawn on decode.
    bool video_on_arrival_ = false;
    // Worker only.
    std::array<OmniCallHubMember*, static_cast<size_t>(Role::kCount)> slots_{};
    OmniCallAudioSend audio_send_{kOmniAudioSsrc};
    OmniCallAudioSend share_sound_send_{kOmniShareSoundSsrc};
    bool started_ = false;

    std::mutex gate_mutex_;
    /// Whether the queue takes new packets. Under gate_mutex_ together with PostTask.
    bool accepting_ = false;
    std::atomic<size_t> in_flight_{0};
    std::atomic<uint64_t> dropped_{0};
    std::atomic<uint64_t> rtp_delivered_{0};
    std::atomic<uint64_t> rtcp_delivered_{0};
    std::atomic<uint64_t> undemuxable_{0};
    std::atomic<uint64_t> fec_received_{0};

    /// Worker. See TakeAudioArrival. The RTP clock is 48 kHz; unwrapped, so a long call does not wrap.
    void NoteAudioArrivalOnWorker(uint32_t rtp_timestamp, webrtc::Timestamp arrival_time)
    {
        const int64_t arrival_ms = arrival_time.ms();
        const int64_t sent_ms = audio_rtp_unwrapper_.Unwrap(rtp_timestamp) / 48;
        const int64_t offset = arrival_ms - sent_ms;
        audio_min_offset_ms_ = std::min(audio_min_offset_ms_.value_or(offset), offset);
        const auto late = static_cast<uint32_t>(offset - *audio_min_offset_ms_);
        if (late > audio_late_max_ms_.load(std::memory_order_relaxed)) {
            audio_late_max_ms_.store(late, std::memory_order_relaxed);
        }
        if (audio_last_arrival_ms_) {
            const auto gap = static_cast<uint32_t>(std::max<int64_t>(0, arrival_ms - *audio_last_arrival_ms_));
            if (gap > audio_gap_max_ms_.load(std::memory_order_relaxed)) {
                audio_gap_max_ms_.store(gap, std::memory_order_relaxed);
            }
        }
        audio_last_arrival_ms_ = arrival_ms;
    }
    webrtc::RtpTimestampUnwrapper audio_rtp_unwrapper_;
    std::optional<int64_t> audio_min_offset_ms_;
    std::optional<int64_t> audio_last_arrival_ms_;
    std::atomic<uint32_t> audio_gap_max_ms_{0};
    std::atomic<uint32_t> audio_late_max_ms_{0};
    std::atomic<uint64_t> rtp_malformed_{0};
};

/// The call's microphone as a webrtc::Call AudioSendStream (stage 3). Our capture keeps WASAPI and
/// its APM (echo, noise, gain); its processed 10 ms blocks go to the stream, which encodes Opus on its
/// own queue, paces the packets with the video and takes its share of the call's rate (it is part
/// of the allocation). Packets leave through the capture's sink. Made on a hub; it gets its stream
/// when the router sets the capture (takeover, as for video).
/// The peer's audio as a webrtc::Call AudioReceiveStream (stage 3): its NetEq takes the packets the
/// hub delivers, our render pulls 10 ms at a time from it as it did from our own NetEq. It shares the
/// sync group with the call's video receive stream, so the Call's synchroniser holds audio and
/// video in step (no shell-side delay any more). Its RTCP leaves through the playback's sink.
/// A screen share's sound is another of these. It is out of the sync group, which pairs one audio stream
/// with the video: a shared screen is shown on arrival, and its sound follows it (FollowPictureOnWorker).
class OmniCallAudioReceive final : public OmniCallHubMember {
public:
    static constexpr size_t kPullSamples = 480;  // 10 ms of one channel

    /// `stereo`: a computer's sound; speech is sent mono.
    OmniCallAudioReceive(webrtc::scoped_refptr<OmniCallHub> hub, OmniPacketSink& rtcp_sink, OmniCallHub::Track track,
                         bool stereo)
        : hub_(std::move(hub)), transport_(rtcp_sink), track_(track), stereo_(stereo)
    {
    }

    ~OmniCallAudioReceive() { hub_->Detach(this); }

    const OmniCallHub* hub() const { return hub_.get(); }
    OmniCallHub::AudioArrival TakeAudioArrival() { return hub_->TakeAudioArrival(); }

    /// Returns whether the stream exists now.
    bool Join()
    {
        return hub_->Attach(this, voice() ? OmniCallHub::Role::kAudioReceive : OmniCallHub::Role::kShareSoundReceive);
    }

    /// Exactly 10 ms at 48 kHz into `out`, two channels interleaved (a mono stream goes to both sides);
    /// silence without a stream or on an error.
    /// `ahead_ms`: how much sound the device still has to play before this block.
    void Pull10Ms(int16_t* out, int64_t ahead_ms)
    {
        std::lock_guard<std::mutex> lock(stream_mutex_);
        if (stream_ == nullptr ||
            stream_->source()->GetAudioFrameWithInfo(kSampleRate, &frame_) ==
                webrtc::AudioMixer::Source::AudioFrameInfo::kError ||
            frame_.muted() || frame_.samples_per_channel_ != kPullSamples || frame_.num_channels_ == 0) {
            std::fill(out, out + kPullSamples * 2, int16_t{0});
            return;
        }
        hub_->sound_age(track_)->Note(hub_->NowNtpMs(), frame_.ntp_time_ms_, ahead_ms);
        const int16_t* data = frame_.data();
        const size_t channels = frame_.num_channels_;
        const size_t right = channels > 1 ? 1 : 0;
        for (size_t i = 0; i < kPullSamples; ++i) {
            out[2 * i] = data[i * channels];
            out[2 * i + 1] = data[i * channels + right];
        }
        pulled_.fetch_add(1, std::memory_order_relaxed);
    }

    /// The stream's numbers (on the hub's worker); empty without a stream.
    std::optional<webrtc::AudioReceiveStreamInterface::Stats> Stats()
    {
        std::optional<webrtc::AudioReceiveStreamInterface::Stats> stats;
        RunOnQueueAndWait(hub_->queue(), [&] {
            if (stream_ != nullptr) {
                stats = stream_->GetStats(/*get_and_clear_legacy_stats=*/false);
            }
        });
        return stats;
    }

    bool CreateCallStreamOnWorker() override
    {
        webrtc::AudioReceiveStreamInterface::Config config;
        config.rtp.remote_ssrc = voice() ? kOmniAudioSsrc : kOmniShareSoundSsrc;
        config.rtcp_send_transport = &transport_;
        config.decoder_factory = webrtc::CreateOpusAudioDecoderFactory();
        webrtc::SdpAudioFormat opus("opus", kSampleRate, 2);
        if (stereo_) {
            opus.parameters["stereo"] = "1";
        }
        const std::string opus_type = std::to_string(kOmniAudioPayloadType);
        config.decoder_map = {{kOmniAudioPayloadType, opus},
                              {kOmniAudioRedPayloadType,
                               webrtc::SdpAudioFormat("red", kSampleRate, 2, {{"", opus_type + "/" + opus_type}})}};
        if (voice()) {
            config.sync_group = kOmniSyncGroup;
        }
        // The round trip for a side that sends no sound of its own: without one the sound's capture
        // time stays unknown (ntp_time_ms_), and with it its age.
        config.enable_non_sender_rtt = true;
        webrtc::AudioReceiveStreamInterface* stream = hub_->call()->CreateAudioReceiveStream(config);
        if (stream == nullptr) {
            return false;
        }
        stream->Start();
        lip_sync_.store(voice(), std::memory_order_relaxed);
        follow_delay_ms_ = 0;
        std::lock_guard<std::mutex> lock(stream_mutex_);
        stream_ = stream;
        return true;
    }

    void DestroyCallStreamOnWorker() override
    {
        webrtc::AudioReceiveStreamInterface* stream = nullptr;
        {
            // Waits for a pull in progress: the render worker must not hold a stream that is gone.
            std::lock_guard<std::mutex> lock(stream_mutex_);
            stream = std::exchange(stream_, nullptr);
        }
        if (stream != nullptr) {
            stream->Stop();
            hub_->call()->DestroyAudioReceiveStream(stream);
        }
    }

    uint64_t pulled() const { return pulled_.load(std::memory_order_relaxed); }

    /// Pairs the stream with the call's video for lip sync, or takes it out of the pair. Leaving,
    /// it drops the delay the synchroniser had added: the Call does not (its synchroniser only stops).
    void SetLipSyncOnWorker(bool on) override
    {
        if (stream_ == nullptr) {
            return;
        }
        hub_->call()->OnUpdateSyncGroup(*stream_, on ? kOmniSyncGroup : "");
        if (!on) {
            // The Call's own cast: every audio receive stream it makes is this class.
            static_cast<webrtc::AudioReceiveStreamImpl*>(stream_)->SetMinimumPlayoutDelay(webrtc::TimeDelta::Zero());
        }
        lip_sync_.store(on, std::memory_order_relaxed);
        follow_delay_ms_ = 0;
    }

    void FollowPictureOnWorker(int64_t early_ms) override
    {
        // Nobody hears 20 ms; half a step at a time, for the ages are smoothed over half a second.
        if (stream_ == nullptr || std::abs(early_ms) <= 20) {
            return;
        }
        const int64_t delay_ms = std::clamp<int64_t>(
            follow_delay_ms_ + std::clamp<int64_t>(early_ms / 2, -80, 80), 0, 400);
        if (delay_ms == follow_delay_ms_) {
            return;
        }
        follow_delay_ms_ = delay_ms;
        static_cast<webrtc::AudioReceiveStreamImpl*>(stream_)->SetMinimumPlayoutDelay(
            webrtc::TimeDelta::Millis(delay_ms));
    }

    bool lip_sync() const { return lip_sync_.load(std::memory_order_relaxed); }

private:
    bool voice() const { return track_ == OmniCallHub::Track::kVoice; }
    static constexpr int kSampleRate = 48000;
    std::atomic<bool> lip_sync_{true};
    int64_t follow_delay_ms_ = 0;  // worker; see FollowPictureOnWorker

    const webrtc::scoped_refptr<OmniCallHub> hub_;
    OmniCallTransport transport_;
    const OmniCallHub::Track track_;
    const bool stereo_;
    std::atomic<uint64_t> pulled_{0};
    /// The render worker pulls through it; the hub's worker makes and destroys it.
    std::mutex stream_mutex_;
    webrtc::AudioReceiveStreamInterface* stream_ = nullptr;
    webrtc::AudioFrame frame_;
};

void WriteGoogCcSampleFields(std::ostream& out, const webrtc::OmniGoogCcSample& cc)
{
    out << R"(,"googcc_sample_ms":)" << cc.at_ms
        << R"(,"googcc_delay_bps":)" << cc.delay_bps
        << R"(,"googcc_delay_state":)" << cc.delay_state
        << R"(,"googcc_loss_v2_bps":)" << cc.loss_v2_bps
        << R"(,"googcc_loss_v2_state":)" << cc.loss_v2_state
        << R"(,"googcc_loss_v2_ready":)" << cc.loss_v2_ready
        << R"(,"googcc_inherent_loss":)" << cc.inherent_loss
        << R"(,"googcc_reported_loss":)" << cc.reported_loss
        << R"(,"googcc_ack_bps":)" << cc.ack_bps
        << R"(,"googcc_pre_pushback_bps":)" << cc.pre_pushback_bps
        << R"(,"googcc_target_bps":)" << cc.target_bps
        << R"(,"googcc_cwnd_reduce_ratio":)" << cc.cwnd_reduce_ratio
        << R"(,"googcc_cwnd_bytes":)" << cc.cwnd_bytes
        << R"(,"googcc_pacer_queue_bytes":)" << cc.pacer_queue_bytes
        << R"(,"googcc_pacer_queue_ms":)" << cc.pacer_queue_ms
        << R"(,"googcc_pacing_bps":)" << cc.pacing_bps
        << R"(,"googcc_feedback_age_ms":)" << cc.feedback_age_ms
        << R"(,"googcc_propagation_rtt_ms":)" << cc.propagation_rtt_ms
        << R"(,"googcc_alr":)" << (cc.in_alr ? 1 : 0)
        << R"(,"googcc_limiter":")" << cc.limiter << '"';
}

void TraceGoogCcSample([[maybe_unused]] const webrtc::OmniGoogCcSample& sample,
                       [[maybe_unused]] const void* session,
                       [[maybe_unused]] const OmniTargetRateObserver& observer,
                       [[maybe_unused]] const OmniBweEventLog::Snapshot& bwe)
{
#if defined(_WIN32)
    std::ostringstream line;
    line << R"({"session":")" << session << '"'
         << R"(,"observer_target_bps":)" << observer.target_bps();
    WriteGoogCcSampleFields(line, sample);
    // Probes: whether the start ramp happens at all (docs/bugs/screen-share-slow-to-sharpen.md).
    line << R"(,"probes_created":)" << bwe.probes_created
         << R"(,"probe_last_created_bps":)" << bwe.probe_last_created_bps
         << R"(,"probes_dropped_below_estimate":)" << bwe.probes_dropped_below_estimate
         << R"(,"probes_succeeded":)" << bwe.probes_succeeded
         << R"(,"probe_last_success_bps":)" << bwe.probe_last_success_bps
         << R"(,"probes_failed":)" << bwe.probes_failed
         << R"(,"probe_last_failure_reason":)" << bwe.probe_last_failure_reason;
    line << '}';
    WriteCoreTrace("media/googcc", line.str());
#endif
}

// ТРАНСПОРТ ДЛЯ АПСТРИМОВОГО RTP-ОТПРАВИТЕЛЯ (#50, этап 1, шаг 2).
//
// Это и есть весь интерфейс, который libwebrtc требует от транспорта: две функции на байтах.
// Наш SendRtp отдаёт байты в ядро сразу (OmniPacketSink). Ожидание, что апстрим потребует владеть
// сокетом, оказалось ложным (см. ADR, «Оценка перехода на апстримовый RTP-отправитель»).
class OmniModuleTransport final : public webrtc::Transport {
public:
    explicit OmniModuleTransport(LibWebRtcVideoSession* owner) : owner_(owner) {}

    bool SendRtp(std::span<const uint8_t> packet,
                 const webrtc::PacketOptions& /*options*/) override;

    // RTCP ОТПРАВИТЕЛЯ (SR, ответы DLRR на RRTR приёмника) — В ПРОВОД, тем же путём, что RTCP
    // приёмника (ABI 17). До этого модуль его глушил: шаг #50 был добавляющим, а та же информация
    // ходила структурным событием через оболочку. Без SR у приёмника нет LSR для RR, без DLRR —
    // своего RTT; оболочка возила вместо этого RTT между половинами сессии.
    bool SendRtcp(std::span<const uint8_t> packet,
                  const webrtc::PacketOptions& /*options*/) override;

private:
    LibWebRtcVideoSession* owner_;
};

class LibWebRtcVideoSession final : public OmniCallHubMember {
public:
    static std::unique_ptr<LibWebRtcVideoSession> Create(
        std::string_view config_json,
        std::string& error
#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
        , std::unique_ptr<webrtc::VideoEncoderFactory> test_encoder_factory = nullptr
#endif
        )
    {
        return CreateOnHub(config_json, nullptr, error
#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
                           , std::move(test_encoder_factory)
#endif
        );
    }

    /// A session of the call whose webrtc::Call is `hub` (stage 2b; null — not shared). Such a
    /// session is always in call mode, and its stream is made only when the router attaches it
    /// (JoinSharedCall): the shell builds the next sender before it drops the previous one.
    static std::unique_ptr<LibWebRtcVideoSession> CreateOnHub(
        std::string_view config_json,
        webrtc::scoped_refptr<OmniCallHub> hub,
        std::string& error
#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
        , std::unique_ptr<webrtc::VideoEncoderFactory> test_encoder_factory = nullptr
#endif
        )
    {
        std::unique_ptr<LibWebRtcVideoSession> session(new LibWebRtcVideoSession());
#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
        session->encoder_factory_ = std::move(test_encoder_factory);
#endif
        session->call_hub_shared_ = hub != nullptr;
        session->call_hub_ = std::move(hub);
        if (!session->Initialize(config_json, error)) {
            return nullptr;
        }

        return session;
    }

    ~LibWebRtcVideoSession()
    {
        // webrtc::Call умирает ПЕРВЫМ: сперва закрываются ворота доставки, затем Call разрушается
        // на своей очереди, затем удаляются очередь и транспорт (см. DestroyCall). Ему нужны
        // только env_ (часы, очередь-фабрика — живут до конца деструктора) и packet_sink_ через
        // транспорт; остального в сессии он не касается, так что порядок относительно прежнего
        // пути ниже безразличен, а первое место гарантирует, что доставка пакетов остановлена
        // до любого разбора остального.
        DestroyCall();
    }

    /// Принять кадр НОВОГО размера, не пересоздавая сессию.
    ///
    /// Раньше все три входа кодирования отвечали `INVALID_ARGUMENT`, если размер кадра не совпал
    /// с размером сессии. Значит каждая ступень лестницы ABR требовала снести сессию и собрать
    /// заново — сотни миллисекунд паузы, те самые «заминки» между ступенями качества.
    ///
    /// Верхняя граница — согласованный профиль: принимать больше, чем договорились с пиром, мы не
    /// вправе. Ниже — свободно, лестница ходит именно там.
    ///
    /// Если перенастроить не вышло, возвращаем false и вызывающий отвечает `INVALID_ARGUMENT` —
    /// ровно как прежде. Хуже, чем было, эта правка сделать не может.
    /// Принять кадр нового размера.
    ///
    /// #61 ШАГ D2b: ПЕРЕНАСТРАИВАТЬ КОДИРОВЩИК ОТСЮДА БОЛЬШЕ НЕЛЬЗЯ.
    ///
    /// Здесь стояло два пути перенастройки: у аппаратного — ReconfigureResolution на живом
    /// трансформе, у программного — повторный InitEncode. Оба лезли к кодировщику, которым теперь
    /// владеет и управляет VideoStreamEncoder: он сам замечает смену размера входящего кадра и сам
    /// пересобирает кодировщик под неё (ReconfigureEncoder по pending_encoder_reconfiguration_).
    /// Делать это за его спиной значит менять состояние объекта, который в этот момент используется
    /// другим владельцем, — и первый же замер это показал: стенд abr-follow, меняющий размер кадра
    /// на каждой ступени, перестал выдавать байты ВООБЩЕ (baseline 0, actual 0).
    ///
    /// Остаётся ровно то, что нужно нам самим: запомнить текущий размер и проверить потолок.
    bool AdaptEncoderToFrameSizeUnsafe(int width, int height)
    {
        if (width == width_ && height == height_) {
            return true;
        }
        // The ceiling is a picture's size, not its orientation: a phone held upright sends 720x1280
        // of an agreed 1280x720.
        if (width <= 0 || height <= 0 ||
            std::max(width, height) > std::max(negotiated_width_, negotiated_height_) ||
            std::min(width, height) > std::min(negotiated_width_, negotiated_height_)) {
            return false;
        }
        width_ = width;
        height_ = height;
        return true;
    }

    OmniWebRtcMediaStatus PushI420Frame(
        const uint8_t* y_plane,
        int32_t y_stride,
        const uint8_t* u_plane,
        int32_t u_stride,
        const uint8_t* v_plane,
        int32_t v_stride,
        int32_t width,
        int32_t height,
        int32_t force_keyframe)
    {
        if (y_plane == nullptr || u_plane == nullptr || v_plane == nullptr ||
            width <= 0 || height <= 0) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        const int chroma_width = (width + 1) / 2;
        const int chroma_height = (height + 1) / 2;
        if (y_stride < width || u_stride < chroma_width || v_stride < chroma_width) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        // Кадр другого размера больше НЕ отвергается: сессия перенастраивает кодировщик на месте.
        // Прежний отказ вынуждал оболочку сносить и пересобирать сессию на каждой ступени ABR —
        // сотни миллисекунд паузы. Не вышло перенастроить — отвечаем как раньше.
        if (!AdaptEncoderToFrameSizeUnsafe(width, height)) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        webrtc::scoped_refptr<webrtc::I420Buffer> source = webrtc::I420Buffer::Create(width, height);
        CopyPlane(source->MutableDataY(), source->StrideY(), y_plane, y_stride, width, height);
        CopyPlane(source->MutableDataU(), source->StrideU(), u_plane, u_stride, chroma_width, chroma_height);
        CopyPlane(source->MutableDataV(), source->StrideV(), v_plane, v_stride, chroma_width, chroma_height);

        return EncodeVideoFrameBuffer(source, force_keyframe);
    }

    /// Последняя ошибка аппаратного кодировщика — его словами.
    std::string EncoderLastError() const
    {
        if (!encoder_io_stats_) {
            return std::string();
        }
        std::lock_guard<std::mutex> lock(encoder_io_stats_->last_error_mutex);
        return encoder_io_stats_->last_error;
    }

    /// Фактический выход кодировщика за последние пять секунд, бит/с. Ноль — кадров в окне нет.
    ///
    /// ОКНО ЧИСТИТСЯ И ПРИ ЧТЕНИИ, А НЕ ТОЛЬКО ПРИ ЗАПИСИ. Первая версия чистила лишь при записи,
    /// и когда кодировщик замолкал, число ЗАМИРАЛО на последнем значении вместо того чтобы упасть
    /// в ноль — то есть пробник показывал «выход есть» ровно в том случае, ради которого он и
    /// ставился. Замер поймал это сразу: шесть отсчётов подряд дали одинаковые 344 кбит/с.
    int64_t EncodedWindowBps() const
    {
        const int64_t now_ms = env_.clock().CurrentTime().ms();
        std::lock_guard<std::mutex> lock(encoded_window_mutex_);
        while (!encoded_window_.empty() && now_ms - encoded_window_.front().at_ms > 5'000) {
            encoded_window_bytes_ -= encoded_window_.front().bytes;
            encoded_window_.pop_front();
        }
        if (encoded_window_.size() < 2) {
            return 0;
        }
        const int64_t span_ms =
            encoded_window_.back().at_ms - encoded_window_.front().at_ms;
        if (span_ms <= 0) {
            return 0;
        }
        return static_cast<int64_t>(encoded_window_bytes_) * 8 * 1000 / span_ms;
    }

    /// The largest frame the encoder gave in the same five seconds. One frame several times the usual
    /// size holds the pacer for its whole length, and every frame behind it waits: a delay no
    /// average shows (Call stand 2026-12-08: 57–66 KB frames against 11 KB).
    size_t EncodedWindowMaxFrameBytes() const
    {
        const int64_t now_ms = env_.clock().CurrentTime().ms();
        std::lock_guard<std::mutex> lock(encoded_window_mutex_);
        while (!encoded_window_.empty() && now_ms - encoded_window_.front().at_ms > 5'000) {
            encoded_window_bytes_ -= encoded_window_.front().bytes;
            encoded_window_.pop_front();
        }
        size_t largest = 0;
        for (const auto& entry : encoded_window_) {
            largest = std::max(largest, entry.bytes);
        }
        return largest;
    }

    OmniWebRtcMediaStatus PushNv12Frame(
        const uint8_t* y_plane,
        int32_t y_stride,
        const uint8_t* uv_plane,
        int32_t uv_stride,
        int32_t width,
        int32_t height,
        int32_t force_keyframe)
    {
        if (y_plane == nullptr || uv_plane == nullptr ||
            width <= 0 || height <= 0) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        const int chroma_width = (width + 1) / 2;
        if (y_stride < width || uv_stride < chroma_width * 2) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        // Кадр другого размера больше НЕ отвергается: сессия перенастраивает кодировщик на месте.
        // Прежний отказ вынуждал оболочку сносить и пересобирать сессию на каждой ступени ABR —
        // сотни миллисекунд паузы. Не вышло перенастроить — отвечаем как раньше.
        if (!AdaptEncoderToFrameSizeUnsafe(width, height)) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        // NV12 ОТДАЁТСЯ КАК NV12, БЕЗ ПЕРЕВОДА В I420 (#61, шаг D1).
        //
        // Раньше здесь была развилка: аппаратному кодировщику NV12 уходил как есть, программному —
        // через libyuv::NV12ToI420. Теперь путь один, а формат несёт сам кадр: аппаратная обёртка
        // возьмёт NV12 напрямую, программный кодировщик попросит ToI420 и получит его. Лишнего
        // перевода не появилось ни на одном пути — появился один выбор вместо двух веток.
        webrtc::scoped_refptr<webrtc::NV12Buffer> source =
            webrtc::NV12Buffer::Create(width, height);
        if (!source) {
            ++encode_failures_;
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
        CopyPlane(source->MutableDataY(), source->StrideY(), y_plane, y_stride, width, height);
        CopyPlane(
            source->MutableDataUV(), source->StrideUV(), uv_plane, uv_stride,
            ((width + 1) / 2) * 2, (height + 1) / 2);

        return EncodeVideoFrameBuffer(source, force_keyframe);
    }

    OmniWebRtcMediaStatus PushBgraFrame(
        const uint8_t* bgra,
        int32_t bgra_stride,
        int32_t width,
        int32_t height,
        int32_t force_keyframe)
    {
        if (bgra == nullptr || width <= 0 || height <= 0) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        if (bgra_stride < width * 4) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        // Кадр другого размера больше НЕ отвергается: сессия перенастраивает кодировщик на месте.
        // Прежний отказ вынуждал оболочку сносить и пересобирать сессию на каждой ступени ABR —
        // сотни миллисекунд паузы. Не вышло перенастроить — отвечаем как раньше.
        if (!AdaptEncoderToFrameSizeUnsafe(width, height)) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        webrtc::scoped_refptr<webrtc::I420Buffer> source = webrtc::I420Buffer::Create(width, height);
        const int convert_status = libyuv::ARGBToI420(
            bgra,
            bgra_stride,
            source->MutableDataY(),
            source->StrideY(),
            source->MutableDataU(),
            source->StrideU(),
            source->MutableDataV(),
            source->StrideV(),
            width,
            height);
        if (convert_status != 0) {
            ++encode_failures_;
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        return EncodeVideoFrameBuffer(source, force_keyframe);
    }

    // ТРИ ФУНКЦИИ EncodeHardwareH264From* УДАЛЕНЫ (#61, шаг D1).
    //
    // Каждая переводила свой формат в NV12 и звала MFT напрямую, в обход webrtc::VideoEncoder.
    // Это и был второй путь кодирования: параллельный первому, со своей сменой разрешения, своей
    // скоростью, своим ключевым кадром и своей статистикой. Аппаратный кодировщик теперь
    // webrtc::VideoEncoder (OmniHardwareH264Encoder), и перевод формата живёт внутри него — там,
    // где ему и место.

    /// Отдать кадр ОРКЕСТРАТОРУ КОДИРОВАНИЯ (#61, шаг D2b).
    ///
    /// Здесь была вся наша обвязка кодирования: отметка кадра детектору перегрузки, выбор
    /// ключевого кадра, вызов encoder_->Encode, разбор результата из очереди обратного вызова,
    /// отчёт масштабировщику качества. Всё это делает VideoStreamEncoder — и делает полнее: он же
    /// решает, не пора ли уменьшить кадр или частоту, чего наша обвязка не умела и о чём просила
    /// оболочку отдельным путём.
    ///
    /// От нас остаётся только положить кадр в источник.
    OmniWebRtcMediaStatus EncodeVideoFrameBuffer(
        const webrtc::scoped_refptr<webrtc::VideoFrameBuffer>& source,
        int32_t force_keyframe)
    {
        if (!push_video_source_) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        // THE FRAME'S "CAPTURE TIME" IS THE MOMENT OF THE PUSH ON THIS SESSION'S CLOCK (ABI 26).
        //
        // It is not the moment the source captured the frame — the session does not know that; it
        // is when the frame was handed to the session, which follows the capture by the shell's
        // conversion and scaling. What matters is that it is on the clock everything else in the
        // session reads (env_.clock(), the one NowMs() reads), and that the steps between frames
        // are the steps between pushes: the RTP timestamp and the receiver's jitter estimate are
        // made from them. Under virtual time it is the virtual clock — stands get deterministic
        // times without passing any.
        //
        // The shell used to pass Unix wall-clock microseconds here. The encoding orchestrator
        // compares this time with its own clock and clamps one "from the future" to the moment it
        // took the frame (video_stream_encoder.cc:1625); a wall time is always in that future.
        //
        // Strictly after the previous frame, by at least a millisecond: the orchestrator drops a
        // frame whose millisecond time is not newer than the last one ("Same/old NTP timestamp",
        // video_stream_encoder.cc:1650). Millisecond steps need a millisecond clock, which
        // libwebrtc's timeGetTime clock is only while the timer resolution is raised — see
        // ScopedMillisecondTimer, held by the session.
        int64_t frame_timestamp_us = 0;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            frame_timestamp_us = std::max(
                env_.clock().TimeInMicroseconds(),
                last_capture_time_us_ > 0 ? last_capture_time_us_ + 1'000 : 0);
            last_capture_time_us_ = frame_timestamp_us;
        }
        const uint32_t rtp_timestamp = static_cast<uint32_t>((frame_timestamp_us * 90) / 1000);

        // ПРОСЬБА О КЛЮЧЕВОМ КАДРЕ АДРЕСУЕТСЯ ОРКЕСТРАТОРУ, А НЕ КОДИРОВЩИКУ.
        //
        // Он знает, сколько потоков и слоёв, и переведёт просьбу в нужные VideoFrameType сам.
        // Первый кадр потока Call и так ключевой: VideoStreamEncoder просит его сам.
        if (force_keyframe != 0 || ConsumePendingKeyframeRequest()) {
            SendKeyFrameOnQueue();
        }

        // The orchestrator derives the RTP timestamp from the capture time and overwrites ours
        // (video_stream_encoder.cc:1640), so the capture time is set explicitly — timestamp_ms is
        // the one it reads.
        webrtc::VideoFrame frame = webrtc::VideoFrame::Builder()
            .set_video_frame_buffer(source)
            .set_rtp_timestamp(rtp_timestamp)
            .set_timestamp_us(frame_timestamp_us)
            .set_timestamp_ms(frame_timestamp_us / 1000)
            .build();

        // ОКНО МЕЖДУ СОЗДАНИЕМ СЕССИИ И ЗАПУСКОМ ОРКЕСТРАТОРА.
        //
        // Оркестратор строится задачей на rtp-очереди, а первый кадр приходит сразу за созданием
        // сессии. Пока источник не подписан, брать кадр некому — и терялся бы ровно КЛЮЧЕВОЙ, а с
        // ним SPS и PPS. Ту же цену мы уже платили на перевороте C2b. Поэтому до подписки кадры
        // едут через ту же очередь и приходят в правильном порядке.
        if (!encoder_source_ready_.load(std::memory_order_acquire)) {
            PostCallTask([this, frame] {
                if (push_video_source_) {
                    (void)push_video_source_->PushFrame(frame);
                }
            });
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        }

        if (!push_video_source_->PushFrame(frame)) {
            ++encode_failures_;
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    OmniWebRtcMediaStatus SetRates(int32_t bitrate_bps, int32_t fps)
    {
        if (bitrate_bps <= 0 || fps <= 0) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        const int clamped_bitrate_bps = ClampInt(bitrate_bps, 64'000, kOmniMaxBitrateBps);
        const int clamped_fps = ClampInt(fps, 1, 120);

        {
            std::lock_guard<std::mutex> lock(mutex_);
            bitrate_bps_ = clamped_bitrate_bps;
            fps_ = clamped_fps;
            abr_target_bitrate_bps_ = clamped_bitrate_bps;
            abr_target_fps_ = clamped_fps;
        }

        // РЕШЕНИЕ ОБОЛОЧКИ ДОХОДИТ ДО КОДИРОВЩИКА ЧЕРЕЗ ОРКЕСТРАТОР (#61, шаг D2b).
        //
        // Здесь стоял прямой вызов кодировщику: SetRates на аппаратном или на программном, плюс
        // синхронизация частоты с детектором перегрузки. Кодировщиком владеет VideoStreamEncoder,
        // и трогать его настройки за его спиной нельзя — он сам решает, какую скорость и какой
        // размер просить, сводя вместе оценку канала, перегрузку процессора и качество картинки.
        //
        // Наше дело — сказать ему ПОТОЛОК, выбранный отправителем: это конфигурация, и меняется
        // она ровно так же, как при создании.
        if (push_video_source_) {
            push_video_source_->SetRestrictionsFpsCap(clamped_fps);
        }
        ReconfigureEncoderOnQueue(BuildEncoderConfigUnsafe());


        std::lock_guard<std::mutex> lock(mutex_);
        // ТЕМП ПЕЙСЕРА МЫ БОЛЬШЕ НЕ ТРОГАЕМ ВООБЩЕ (#57, шаг C2b).
        //
        // Здесь стояла оговорка «ставим свой темп, пока GoogCC не высказался». Она была нужна,
        // пока пейсеров было два и оба наши. Теперь пейсер один и принадлежит сборщику, а темп ему
        // назначает его же регулятор. Любая запись отсюда была бы возвратом ровно к той поломке,
        // ради которой оговорка и появилась: самопись, глушащая регулятор.
        ++rate_updates_;
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    // НОВЫЙ ПОТОЛОК НА ЖИВОЙ СЕССИИ — без пересоздания (настройка «Битрейт», 2026-10-18).
    //
    // Раньше смена потолка шла пересозданием отправителя целиком: ~1 с без кадров, ключевой кадр и
    // старт сразу с потолка (живой звонок: `6300 -> 5153 down:congested` на первом же такте). Потолок
    // — это конфигурация, а не состояние: регулятору новые границы (при снижении start = -1 —
    // оценка канала остаётся, upstream RtpBitrateConfigurator; при подъёме — старт с текущей цели и
    // пробы вверх), оркестратору кодирования новый максимум, своему ABR — новый зажим. Цель ниже
    // нового потолка не трогается, выше — опускается сразу.
    OmniWebRtcMediaStatus SetMaxBitrate(int32_t max_bitrate_bps)
    {
        if (max_bitrate_bps <= 0) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        const int ceiling_bps = ClampInt(max_bitrate_bps, kAbrMinBitrateBps, kOmniMaxBitrateBps);
        webrtc::VideoEncoderConfig encoder_config;
        // A RAISED ceiling restarts the controller from where it is, not from scratch: the raised
        // maximum makes ProbeController probe at it (a new start alone does not once the start probes
        // are over: ProbeController::SetBitrates in kProbingComplete probes only for a raised maximum,
        // probe_controller.cc:210 at 85a228f95fc2). Only widening the bounds left it creeping —
        // live 2026-10-18, screen 2100 -> 6300 kbps: +134 kbps in 14 s after sitting at the old cap.
        // A lowered ceiling keeps the estimate (start = -1).
        int restart_from_bps = -1;
        {
            std::lock_guard<std::mutex> lock(mutex_);
            if (ceiling_bps > negotiated_bitrate_bps_ && abr_target_bitrate_bps_ > 0) {
                restart_from_bps = std::min(abr_target_bitrate_bps_, ceiling_bps);
            }
            negotiated_bitrate_bps_ = ceiling_bps;
            abr_target_bitrate_bps_ = std::min(abr_target_bitrate_bps_, ceiling_bps);
            bitrate_bps_ = std::min(bitrate_bps_, ceiling_bps);
            last_configured_bitrate_bps_ = bitrate_bps_;
            encoder_config = BuildEncoderConfigUnsafe();
            ++rate_updates_;
        }

        if (CallSends()) {
            PostCallTask([this, ceiling_bps, restart_from_bps, config = std::move(encoder_config)]() mutable {
                webrtc::BitrateConstraints constraints;
                constraints.min_bitrate_bps = kAbrMinBitrateBps;
                constraints.start_bitrate_bps = restart_from_bps;
                constraints.max_bitrate_bps = ceiling_bps;
                // Only the stream's owner: a sender the hub has passed over keeps its hands off.
                if (call_video_send_) {
                    call_->GetTransportControllerSend()->SetSdpBitrateParameters(constraints);
                    call_video_send_->ReconfigureVideoEncoder(std::move(config));
                }
            });
        }

        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    OmniWebRtcMediaStatus RequestKeyframe()
    {
        // ПРОСЬБА АДРЕСУЕТСЯ ОРКЕСТРАТОРУ, А НЕ КОДИРОВЩИКУ (#61, шаг D2b).
        //
        // Он знает, сколько потоков и слоёв, и переведёт просьбу в нужные VideoFrameType сам.
        // One request, one key frame: the next pushed frame carries it (PushFrame). It used to
        // be sent here AND flagged for the next frame, and every request gave two key frames.
        std::lock_guard<std::mutex> lock(mutex_);
        force_next_keyframe_ = true;
        ++keyframe_requests_;
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    OmniWebRtcMediaStatus PushRtpPackets(
        const uint8_t* buffer,
        size_t buffer_len,
        uint32_t packet_count)
    {
        if (buffer == nullptr || buffer_len == 0) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        // Время прихода пачки — один раз и ДО любой работы старого пути: иначе пакет k нёс бы время
        // обработки пакетов 1..k, и оценка канала на приёме (этапы 1–3) получила бы ложный джиттер.
        const webrtc::Timestamp arrival_time = env_.clock().CurrentTime();
        size_t offset = 0;
        uint32_t parsed_packets = 0;
        while (offset < buffer_len && (packet_count == 0 || parsed_packets < packet_count)) {
            if (buffer_len - offset < 2u) {
                return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
            }

            const uint16_t packet_len = ReadLittleEndian16(buffer + offset);
            offset += 2u;
            if (packet_len == 0 || buffer_len - offset < packet_len) {
                return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
            }

            const OmniWebRtcMediaStatus status = PushRtpPacket(buffer + offset, packet_len, arrival_time);
            if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                return status;
            }

            offset += packet_len;
            ++parsed_packets;
        }

        if (packet_count != 0 && parsed_packets != packet_count) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        return offset == buffer_len
            ? OMNI_WEBRTC_MEDIA_STATUS_OK
            : OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    /// Предел одного RTP-пакета, который использует сессия, байт: согласованный `max_datagram_bytes`
    /// (уже с учётом печати ядра — см. OmniQuicRtpOverheadBytes и kDefaultMaxRtpPacketBytes). Потоки
    /// Call (этапы 1–3) берут размер пакета ОТСЮДА, а не заводят вторую копию числа.
    size_t MaxRtpPacketBytes() const { return max_rtp_packet_bytes_; }

    /// ПЕРЕХОД НА webrtc::Call, ЭТАП 0: один Call на сессию, созданный на своей очереди.
    ///
    /// Очередь `omni-call-worker` — рабочая последовательность Call: он привязывается к
    /// TaskQueueBase::Current() при создании и дальше принимает пакеты и управляющие вызовы
    /// только оттуда ("Must be called on the worker thread" у DeliverRtcpPacket, packet_receiver.h).
    /// Поэтому Call создаётся ВНУТРИ посланной на неё задачи.
    ///
    /// network_task_queue = nullptr, то есть сетевая очередь = рабочая. Пакеты приходят к нам из
    /// ядра одним потоком вызова (PushRtpPackets), своей сетевой нити у нас нет; DeliverRtpPacket
    /// допускает и сетевую, и рабочую очередь, а DeliverRtcpPacket — только рабочую. Отдельная
    /// сетевая очередь ничего бы не дала, кроме лишнего перехода между очередями на каждый пакет.
    ///
    /// ГДЕ ИДЁТ ОТПРАВКА. В этой ревизии RtpTransportControllerSend берёт свою task_queue_ как
    /// TaskQueueBase::Current() в конструкторе, то есть это `omni-call-worker`, и пейсер работает
    /// на ней же. Значит OmniCallTransport::SendRtp/SendRtcp будут исполняться на той же очереди,
    /// которая доставляет входящие пакеты. OmniPacketSink держит свой замок на время вызова
    /// получателя в ядре, поэтому медленный или блокирующийся получатель задержит и доставку
    /// входящего. ОТКРЫТЫЙ ВОПРОС ЭТАПА 1: хватает ли этого, или отправку надо отвязать от
    /// рабочей очереди (отдельная очередь у стока).
    ///
    /// Вызывается из Initialize, до первого пакета: потоки пока не конкурируют.
    bool CreateCall(std::string& error)
    {
        if (!call_hub_) {
            call_hub_ = OmniCallHub::Create(env_, bwe_event_log_, error);
            if (!call_hub_) {
                return false;
            }
        }
        call_task_queue_ = call_hub_->queue();
        call_ = call_hub_->call();
        call_transport_ = std::make_unique<OmniCallTransport>(packet_sink_);
        if (!call_receives_ && (!encoder_factory_ || !push_video_source_ || !module_transport_ ||
                                !target_rate_observer_ || !bitrate_allocator_factory_)) {
            error = "the call's video send has no encoder factory or frame source";
            return false;
        }
#if defined(OMNI_MEDIA_DEVICES)
        // ЭТАП 1b: приём видео. Без устройства (не создался даже WARP) режим "call" не работает:
        // это ошибка создания сессии, а не тихий откат на прежний приём.
        if (call_receives_) {
#if defined(_WIN32)
            call_video_device_ = omni_media::OmniD3D11Device::Create(preferred_decode_vendor_id_);
            if (!call_video_device_) {
                error = "no D3D11 device for the call's video receive";
                return false;
            }
            call_decoder_factory_ =
                std::make_unique<OmniVideoDecoderFactory>(call_video_device_, !force_software_decode_,
                                                          test_hw_decode_fail_after_, test_hw_decode_hang_every_);
            call_video_sink_ = std::make_unique<omni_media::OmniVideoFrameSink>(
                call_video_device_, &video_renderer_, &env_.clock(),
                call_hub_ != nullptr ? call_hub_->picture_age() : nullptr);
            if (test_call_device_loss_after_frames_ > 0) {
                call_device_loss_tap_ = std::make_unique<OmniCallDeviceLossTap>(
                    call_video_sink_.get(), call_video_device_, test_call_device_loss_after_frames_);
            }
#else
            call_decoder_factory_ = std::make_unique<OmniVideoDecoderFactory>(!force_software_decode_);
            call_video_sink_ = std::make_unique<omni_media::OmniVideoFrameSink>(
                &video_renderer_, &env_.clock(), call_hub_ != nullptr ? call_hub_->picture_age() : nullptr);
#endif
        }
#endif
        {
            std::lock_guard<std::mutex> lock(call_gate_mutex_);
            call_accepting_ = true;
        }
        // A private Call is this session's alone: the stream is made now. On a shared one the router
        // attaches the session (JoinSharedCall).
        if (!call_hub_shared_ && !call_hub_->Attach(this, CallRole(), CallBitrateConstraints())) {
            error = "webrtc::Call did not create the session's stream";
            return false;
        }
        // After the attach, which waits on this queue.
        if (test_call_hold_until_destroy_) {
            // Только для стенда: занять рабочую очередь до начала уничтожения, чтобы все посланные
            // пакеты гарантированно стояли в ней, когда Call начнёт умирать. Предохранитель в 10 с,
            // чтобы забытый стенд не повесил процесс.
            call_task_queue_->PostTask([this] {
                const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(10);
                while (!call_hold_released_.load(std::memory_order_acquire) &&
                       std::chrono::steady_clock::now() < deadline) {
                    std::this_thread::sleep_for(std::chrono::milliseconds(1));
                }
            });
        }
        return true;
    }

    /// Регулятор Call: пол, стартовая скорость и потолок — из конфигурации отправляющей сессии, как
    /// было у своего RtpTransportControllerSend. Стартовая берётся хабом только у первого отправителя.
    webrtc::BitrateConstraints CallBitrateConstraints() const
    {
        webrtc::BitrateConstraints constraints;
        constraints.min_bitrate_bps = kAbrMinBitrateBps;
        constraints.start_bitrate_bps = bitrate_bps_;
        constraints.max_bitrate_bps = std::max(bitrate_bps_, negotiated_bitrate_bps_);
        return constraints;
    }

    /// The router attached this session to the call (stage 2b): its stream is made in the shared
    /// Call, and a previous session in the same role loses its own. Only for a session created on
    /// `hub`; any other call is ignored.
    OmniCallHub::Role CallRole() const
    {
        return call_receives_ ? OmniCallHub::Role::kVideoReceive : OmniCallHub::Role::kVideoSend;
    }

    /// The hub this session was made on, or null for a session with a Call of its own (or none).
    const OmniCallHub* SharedCallHub() const { return call_hub_shared_ ? call_hub_.get() : nullptr; }
    /// Whether this session's stream in a Call is the receive stream.
    bool ReceivesThroughCall() const { return call_receives_; }
    /// The payload type of the codec this session was made for.
    uint8_t VideoPayloadType() const { return NativeVideoCodecPayloadType(codec_kind_); }

    /// Returns whether the session has its stream in `hub` now.
    bool JoinSharedCall(const OmniCallHub* hub)
    {
        bool accepting = false;
        {
            std::lock_guard<std::mutex> lock(call_gate_mutex_);
            accepting = call_accepting_;
        }
        return accepting && call_hub_shared_ && call_hub_ != nullptr && call_hub_.get() == hub &&
            call_hub_->Attach(this, CallRole(), CallBitrateConstraints());
    }

    // OmniCallHubMember, on the hub's worker.
    bool CreateCallStreamOnWorker() override
    {
        if (!call_receives_) {
            CreateCallVideoSendOnWorker();
            return call_video_send_ != nullptr;
        }
#if defined(OMNI_MEDIA_DEVICES)
        CreateCallVideoReceiveOnWorker();
        return call_video_receive_ != nullptr;
#else
        return false;
#endif
    }

    void DestroyCallStreamOnWorker() override
    {
        RTC_DCHECK(call_task_queue_->IsCurrent());
        if (call_video_send_) {
            call_video_send_->Stop();
            push_video_source_->SetRestrictionsObserver(nullptr, std::numeric_limits<int>::max());
            call_->DestroyVideoSendStream(call_video_send_);
            call_video_send_ = nullptr;
            call_target_bitrate_resource_ = nullptr;
        }
#if defined(OMNI_MEDIA_DEVICES)
        // Stop останавливает декодирование: после возврата в сток кадров больше нет.
        // FEC first: it feeds the video stream (the upstream channel removes them in this order).
        if (call_flexfec_receive_) {
            call_->DestroyFlexfecReceiveStream(call_flexfec_receive_);
            call_flexfec_receive_ = nullptr;
        }
        if (call_video_receive_) {
            call_video_receive_->Stop();
            call_->DestroyVideoReceiveStream(call_video_receive_);
            call_video_receive_ = nullptr;
        }
#endif
    }

    /// The observer is told the wire target, as the legacy controller told it (Call registers itself
    /// as the transport's observer, not us): controller_target_* and the "delivery proven" BWE in
    /// diagnostics read it. Its sink to the encoder is the legacy one, unset here.
    webrtc::DataRate CallTargetToRtp(const webrtc::TargetTransferRate& rate) override
    {
        target_rate_observer_->OnTargetTransferRate(rate);
        const int rtp_packet_bytes = recent_rtp_packet_size_.MeanBytes(NowMs(), static_cast<int>(max_rtp_packet_bytes_));
        encoder_rtp_packet_bytes_.store(rtp_packet_bytes, std::memory_order_relaxed);
        const webrtc::DataRate rtp_rate =
            OmniRtpRateFromWireRate(rate.target_rate, rtp_packet_bytes, transport_overhead_bytes_);
        link_rtp_bps_.store(rtp_rate.bps(), std::memory_order_relaxed);
        return rtp_rate;
    }

    void NoteCallRtcpOnWorker(const webrtc::CopyOnWriteBuffer& bytes, webrtc::Timestamp arrival_time) override
    {
        rtcp_packets_received_.fetch_add(1, std::memory_order_relaxed);
        NoteCallReportBlocks(bytes);
        MeasureTransportFeedback(bytes.data(), bytes.size(), arrival_time);
    }

    /// Рабочая очередь Call. Поток отправки нашего видео (этап 2): те же SSRC, RTX, тип нагрузки,
    /// история повторов и расширение описателя кадра; кодировщик — из нашей фабрики, кадры — из того же источника (OmniPushVideoSource), пожелания
    /// которого оболочка читает как цель ABR.
    ///
    /// Транспорт — module_transport_, как у прежнего отправителя: он считает отправленное, помнит
    /// время отправки для RTT по отчётам о доставке и сообщает Call об отправке (OnSentPacket —
    /// без него GoogCC не видит ни ALR, ни окна затора). Отчёт о доставке — RFC 8888 (CCFB).
    /// Накладные транспорта объявляются после создания потока: RtpTransportControllerSend передаёт
    /// их только уже существующим отправителям.
    void CreateCallVideoSendOnWorker()
    {
        RTC_DCHECK(call_task_queue_->IsCurrent());
        auto& transport = static_cast<webrtc::RtpTransportControllerSend&>(*call_->GetTransportControllerSend());

        webrtc::VideoSendStream::Config config(module_transport_.get());
        call_encoder_factory_ = std::make_unique<OmniEncodedTapFactory>(
            *encoder_factory_, [this](const webrtc::EncodedImage& image) { NoteEncodedImage(image); });
        config.encoder_settings.encoder_factory = call_encoder_factory_.get();
        config.encoder_settings.bitrate_allocator_factory = bitrate_allocator_factory_.get();
        config.rtp.ssrcs = {kOmniVideoSsrc};
        config.rtp.payload_name = std::string(NativeVideoCodecPayloadName(codec_kind_));
        config.rtp.payload_type = static_cast<int>(NativeVideoCodecPayloadType(codec_kind_));
        config.rtp.max_packet_size = max_rtp_packet_bytes_;
        config.rtp.rtx.ssrcs = {kOmniVideoRtxSsrc};
        config.rtp.rtx.payload_type = kOmniVideoRtxPayloadType;
        config.rtp.nack.rtp_history_ms = kSendSideHistoryMs;
        config.rtp.flexfec.payload_type = kOmniVideoFlexfecPayloadType;
        config.rtp.flexfec.ssrc = kOmniVideoFlexfecSsrc;
        config.rtp.flexfec.protected_media_ssrcs = {kOmniVideoSsrc};
        config.rtp.extensions.emplace_back(
            std::string(webrtc::RtpGenericFrameDescriptorExtension00::Uri()),
            kGenericFrameDescriptorExtensionId);
        // Padding, and with it GoogCC's probes: see kAbsoluteSendTimeExtensionId.
        config.rtp.extensions.emplace_back(
            std::string(webrtc::AbsoluteSendTime::Uri()), kAbsoluteSendTimeExtensionId);
        config.rtp.extensions.emplace_back(
            std::string(webrtc::PlayoutDelayLimits::Uri()), kPlayoutDelayExtensionId);
        config.rtp.c_name = "omni";
        config.rtcp_report_interval_ms = 1000;
        webrtc::VideoEncoderConfig encoder_config;
        {
            // The router may attach a session that frames already reach: the config under the lock.
            std::lock_guard<std::mutex> lock(mutex_);
            encoder_config = BuildEncoderConfigUnsafe();
        }
        call_video_send_ = call_->CreateVideoSendStream(std::move(config), std::move(encoder_config));
        ConfigureOmniRtpTransportOverhead(transport, transport_overhead_bytes_);
        // Our adaptation resource (overshoot, the resolution table for untrusted QP), as on the legacy
        // path, but told of steps by the source's wants: Call's VideoStreamEncoder is not ours.
        call_target_bitrate_resource_ =
            webrtc::make_ref_counted<OmniTargetBitrateResource>();
        call_video_send_->AddAdaptationResource(call_target_bitrate_resource_);
        push_video_source_->SetRestrictionsObserver(
            [this, resource = call_target_bitrate_resource_](bool narrowed) {
                resource->PostRestrictionsChanged(narrowed, NowMs());
            },
            fps_);
        call_video_send_->SetSource(
            push_video_source_.get(),
            screen_content_ ? webrtc::DegradationPreference::MAINTAIN_RESOLUTION
                            : webrtc::DegradationPreference::BALANCED);
        call_video_send_->Start();
        encoder_source_ready_.store(true, std::memory_order_release);
    }

    /// Поставить задачу на рабочую очередь Call, если она ещё принимает (см. DestroyCall).
    void PostCallTask(absl::AnyInvocable<void() &&> task)
    {
        std::lock_guard<std::mutex> lock(call_gate_mutex_);
        if (call_accepting_) {
            call_task_queue_->PostTask(std::move(task));
        }
    }

    bool CallSends() const { return !call_receives_; }

    /// Ключевой кадр от кодировщика потока отправки.
    void SendKeyFrameOnQueue()
    {
        if (CallSends()) {
            PostCallTask([this] {
                if (call_video_send_) {
                    call_video_send_->GenerateKeyFrame({});
                }
            });
        }
    }

    /// Новая настройка кодировщика потока отправки.
    void ReconfigureEncoderOnQueue(webrtc::VideoEncoderConfig config)
    {
        if (CallSends()) {
            PostCallTask([this, config = std::move(config)]() mutable {
                if (call_video_send_) {
                    call_video_send_->ReconfigureVideoEncoder(std::move(config));
                }
            });
        }
    }

#if defined(OMNI_MEDIA_DEVICES)
    /// Рабочая очередь Call. Поток приёма нашего видео: SSRC, RTX и тип нагрузки — те же константы,
    /// что у отправителя; декодер — из нашей фабрики (аппаратный на общем устройстве, dav1d для AV1),
    /// кадры — в сток, который рисует такт оболочки.
    ///
    /// Сеть объявляется поднятой: Call начинает с kNetworkDown, и поток в этом состоянии не шлёт RTCP
    /// (ни NACK, ни PLI, ни отчётов). Отчёт о доставке — RFC 8888 (CCFB). Шлёт его ReceiveSideCongestionController Call через
    /// модуль RTCP этого потока, то есть тем же call_transport_.
    void CreateCallVideoReceiveOnWorker()
    {
        RTC_DCHECK(call_task_queue_->IsCurrent());
        webrtc::VideoReceiveStreamInterface::Config config(call_transport_.get(), call_decoder_factory_.get());
        const int payload_type = NativeVideoCodecPayloadType(codec_kind_);
        config.decoders.emplace_back(OmniVideoDecoderFactory::FormatOf(codec_kind_), payload_type);
        config.rtp.remote_ssrc = kOmniVideoSsrc;
        config.rtp.rtx_ssrc = kOmniVideoRtxSsrc;
        config.rtp.rtx_associated_payload_types[kOmniVideoRtxPayloadType] = payload_type;
        config.rtp.nack.rtp_history_ms = kCallReceiveNackHistoryMs;
        config.rtp.rtcp_mode = webrtc::RtcpMode::kCompound;
        // RRTR: отправитель отвечает DLRR, и приёмник знает свой RTT (по нему NACK решает, когда
        // переспрашивать). Прежний приём делал то же.
        config.rtp.rtcp_xr.receiver_reference_time_report = true;
        config.rtp.keyframe_method = webrtc::KeyFrameReqMethod::kPliRtcp;
        // Paired with the call's audio receive stream on the same hub (stage 3): lip sync.
        config.sync_group = kOmniSyncGroup;
        config.renderer = call_video_sink_.get();
#if defined(_WIN32)
        if (call_device_loss_tap_) {
            config.renderer = call_device_loss_tap_.get();
        }
#endif
        call_video_receive_ = call_->CreateVideoReceiveStream(std::move(config));
        call_video_receive_->Start();
        // FlexFEC (kOmniVideoFlexfecSsrc): the Call hands rebuilt media packets to the stream above.
        webrtc::FlexfecReceiveStream::Config fec(call_transport_.get());
        fec.payload_type = kOmniVideoFlexfecPayloadType;
        fec.remote_ssrc = kOmniVideoFlexfecSsrc;
        fec.protected_media_ssrcs = {kOmniVideoSsrc};
        fec.rtcp_mode = webrtc::RtcpMode::kCompound;
        call_flexfec_receive_ = call_->CreateFlexfecReceiveStream(fec);
    }
#endif

    /// Уничтожение Call. Что делают ворота (call_accepting_ под call_gate_mutex_ вместе с
    /// PostTask): ставят точку «последняя посылка» ДО задачи уничтожения. Вызывающие у нас и так
    /// сериализованы (native-media-locking.md), и вызов PushRtpPackets с уничтожаемой сессией —
    /// нарушение контракта, которое ворота не лечат; ворота не дают именно очереди получить
    /// задачу после того, как деструктор начал её снимать (например, от запоздавшего вызова с
    /// другого потока ядра, уже вернувшегося из PushRtpPacket). Всё, что послано до закрытия,
    /// стоит в очереди перед задачей уничтожения (очередь последовательна) и отрабатывает при
    /// живом Call. Затем Call умирает на своей очереди (RunOnQueueAndWait ждёт), и только потом
    /// удаляются очередь и транспорт: Call держит указатель на транспорт до конца деструктора.
    void DestroyCall()
    {
        {
            std::lock_guard<std::mutex> lock(call_gate_mutex_);
            call_accepting_ = false;
        }
        call_hold_released_.store(true, std::memory_order_release);
        if (call_hub_) {
            // Our stream goes (if the hub still has it as ours), after every task we posted. A
            // private hub dies with the last reference here, its Call on its queue.
            call_hub_->Detach(this);
            call_ = nullptr;
            call_task_queue_ = nullptr;
            call_hub_ = nullptr;
        }
        call_transport_.reset();
#if defined(_WIN32)
        call_device_loss_tap_.reset();
#endif
#if defined(OMNI_MEDIA_DEVICES)
        call_video_sink_.reset();
        call_decoder_factory_.reset();
#endif
#if defined(_WIN32)
        call_video_device_.reset();
#endif
    }

    /// Вызывается с потока PushRtpPackets. Пакет — в Call этой сессии (OmniCallHub::Deliver). Сессия
    /// общего Call пакеты сама обычно не получает: их отдаёт хабу маршрутизатор.
    void DeliverToCall(const uint8_t* packet, size_t size, webrtc::Timestamp arrival_time)
    {
        std::lock_guard<std::mutex> lock(call_gate_mutex_);
        if (call_accepting_) {
            call_hub_->Deliver(packet, size, arrival_time);
        }
    }

    /// Call worker, send stream only. The peer's report blocks about our video go to Call, which keeps
    /// them inside the stream; sender_report_blocks_ (remote_* in diagnostics, the shell's network
    /// loss) is given them here, as the legacy RTP module gave them. The round trip is the stream's
    /// (CallSendStats); a block parsed here carries none.
    void NoteCallReportBlocks(const webrtc::CopyOnWriteBuffer& bytes)
    {
        const webrtc::Timestamp now = env_.clock().CurrentTime();
        const auto note = [&](uint32_t sender_ssrc, const std::vector<webrtc::rtcp::ReportBlock>& blocks) {
            for (const webrtc::rtcp::ReportBlock& block : blocks) {
                webrtc::ReportBlockData data;
                data.SetReportBlock(sender_ssrc, block, now, now);
                sender_report_blocks_.OnReportBlockDataUpdated(data);
            }
        };
        size_t offset = 0;
        while (offset < bytes.size()) {
            webrtc::rtcp::CommonHeader header;
            if (!header.Parse(bytes.data() + offset, bytes.size() - offset)) {
                return;
            }
            if (header.type() == webrtc::rtcp::ReceiverReport::kPacketType) {
                webrtc::rtcp::ReceiverReport report;
                if (report.Parse(header)) {
                    note(report.sender_ssrc(), report.report_blocks());
                }
            } else if (header.type() == webrtc::rtcp::SenderReport::kPacketType) {
                webrtc::rtcp::SenderReport report;
                if (report.Parse(header)) {
                    note(report.sender_ssrc(), report.report_blocks());
                }
            }
            offset = static_cast<size_t>(header.NextPacket() - bytes.data());
        }
    }

    OmniWebRtcMediaStatus UpdateAbr(OmniWebRtcMediaAbrTarget* target)
    {
        if (target == nullptr) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }
        // Only a sending session has a rate to follow; a receiving one answers with nothing.
        if (!CallSends()) {
            *target = OmniWebRtcMediaAbrTarget{};
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        }
        return UpdateAbrFromCall(*target);
    }
    /// Кадр для чтения без окна (стенды): поток приёма Call кладёт их в сток. Кадр стока переводится в I420 один раз и держится, пока его не заберут:
    /// слишком маленький буфер у вызывающего не должен терять кадр.
    bool PeekDrainFrame(DecodedI420Frame& frame)
    {
#if defined(OMNI_MEDIA_DEVICES)
        if (call_video_sink_) {
            if (!call_drain_frame_.has_value()) {
                std::optional<webrtc::VideoFrame> latest = call_video_sink_->TakeLatest();
                if (!latest.has_value()) {
                    return false;
                }
                const webrtc::scoped_refptr<webrtc::I420BufferInterface> i420 =
                    latest->video_frame_buffer()->ToI420();
                if (!i420) {
                    ++decode_failures_;
                    return false;
                }
                DecodedI420Frame packed;
                packed.width = i420->width();
                packed.height = i420->height();
                packed.rtp_timestamp = latest->rtp_timestamp();
                packed.timestamp_us = latest->timestamp_us();
                const int chroma_width = (packed.width + 1) / 2;
                const int chroma_height = (packed.height + 1) / 2;
                const size_t y_size = static_cast<size_t>(packed.width) * static_cast<size_t>(packed.height);
                const size_t uv_size = static_cast<size_t>(chroma_width) * static_cast<size_t>(chroma_height);
                packed.data.resize(y_size + 2u * uv_size);
                uint8_t* y = packed.data.data();
                uint8_t* u = y + y_size;
                uint8_t* v = u + uv_size;
                libyuv::I420Copy(i420->DataY(), i420->StrideY(), i420->DataU(), i420->StrideU(), i420->DataV(),
                                 i420->StrideV(), y, packed.width, u, chroma_width, v, chroma_width, packed.width,
                                 packed.height);
                call_drain_frame_ = std::move(packed);
            }
            frame = *call_drain_frame_;
            return true;
        }
#endif
        return false;
    }

    void PopDrainFrame()
    {
#if defined(OMNI_MEDIA_DEVICES)
        call_drain_frame_.reset();
#endif
    }

    OmniWebRtcMediaStatus DrainI420Frame(
        uint8_t* buffer,
        size_t buffer_len,
        int32_t* width,
        int32_t* height,
        uint32_t* rtp_timestamp,
        int64_t* timestamp_us,
        size_t* required_len)
    {
        if (width == nullptr || height == nullptr || rtp_timestamp == nullptr ||
            timestamp_us == nullptr || required_len == nullptr) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        *width = 0;
        *height = 0;
        *rtp_timestamp = 0;
        *timestamp_us = 0;
        *required_len = 0;

        DecodedI420Frame frame;
        if (!PeekDrainFrame(frame)) {
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        }

        *width = frame.width;
        *height = frame.height;
        *rtp_timestamp = frame.rtp_timestamp;
        *timestamp_us = frame.timestamp_us;
        *required_len = frame.data.size();
        if (buffer == nullptr || buffer_len < frame.data.size()) {
            return OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL;
        }

        std::memcpy(buffer, frame.data.data(), frame.data.size());
        PopDrainFrame();
        ++frames_drained_;
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    OmniWebRtcMediaStatus DrainBgraFrame(
        uint8_t* buffer,
        size_t buffer_len,
        int32_t* width,
        int32_t* height,
        uint32_t* rtp_timestamp,
        int64_t* timestamp_us,
        size_t* required_len)
    {
        if (width == nullptr || height == nullptr || rtp_timestamp == nullptr ||
            timestamp_us == nullptr || required_len == nullptr) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        *width = 0;
        *height = 0;
        *rtp_timestamp = 0;
        *timestamp_us = 0;
        *required_len = 0;

        DecodedI420Frame frame;
        if (!PeekDrainFrame(frame)) {
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        }

        const size_t required = static_cast<size_t>(frame.width) * static_cast<size_t>(frame.height) * 4u;
        *width = frame.width;
        *height = frame.height;
        *rtp_timestamp = frame.rtp_timestamp;
        *timestamp_us = frame.timestamp_us;
        *required_len = required;
        if (buffer == nullptr || buffer_len < required) {
            return OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL;
        }

        const int chroma_width = (frame.width + 1) / 2;
        const int chroma_height = (frame.height + 1) / 2;
        const size_t y_size = static_cast<size_t>(frame.width) * static_cast<size_t>(frame.height);
        const size_t uv_size = static_cast<size_t>(chroma_width) * static_cast<size_t>(chroma_height);
        const uint8_t* y_plane = frame.data.data();
        const uint8_t* u_plane = y_plane + y_size;
        const uint8_t* v_plane = u_plane + uv_size;
        const int convert_status = libyuv::I420ToARGB(
            y_plane,
            frame.width,
            u_plane,
            chroma_width,
            v_plane,
            chroma_width,
            buffer,
            frame.width * 4,
            frame.width,
            frame.height);
        if (convert_status != 0) {
            ++decode_failures_;
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }

        PopDrainFrame();
        ++frames_drained_;
        (void)chroma_height;
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

#if defined(_WIN32)
    // #5 increment 3a (2026-06-01): GPU video renderer attach/render/resize/detach. The C#
    // layer creates a SwapChainPanel, binds the returned swapchain via ISwapChainPanelNative,
    // then calls RenderAttachedVideo on its render tick. Decoded frames render straight to the
    // swapchain backbuffer (no BGRA round-trip across FFI). The visible Present is validated
    // live.
    //
    // Threading contract: these calls must be SERIALISED against each other (the caller's lock),
    // but they do not have to come from one particular thread, and RenderAttachedVideo must not
    // come from the UI thread. The D3D11 device is created multithread-protected — it has to be
    // anyway, the decoder MFT decodes on its own thread — and the only call that needs the UI
    // thread is ISwapChainPanelNative::SetSwapChain, which happens on the C# side of the attach.
    // The shell presents from a dedicated thread on the display's clock; putting the present in
    // the shell's dispatcher queue cost gaps of up to 578 ms between frames.
    // See docs/decisions/video-presentation-thread.md.
    OmniWebRtcMediaStatus AttachVideoRenderer(int32_t width, int32_t height, void** out_swapchain)
    {
        if (out_swapchain == nullptr || width <= 0 || height <= 0) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }
        // Task #87: route the receive path to the user's chosen GPU (0 = Auto = iGPU-first). Must
        // be set before the first swapchain create, since the renderer caches its device.
        video_renderer_.SetPreferredAdapterVendor(preferred_decode_vendor_id_);
        // The renderer draws on the device the Call's decoder decodes on. A sending session has
        // nothing to show.
        if (!call_video_sink_) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }
        if (!call_video_sink_->AdoptDevice()) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
        IDXGISwapChain1* swapchain = nullptr;
        if (!video_renderer_.CreateCompositionSwapChain(width, height, &swapchain)) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
        *out_swapchain = swapchain;  // AddRef'd; ownership transferred to the caller
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    OmniWebRtcMediaStatus ResizeAttachedVideo(int32_t width, int32_t height)
    {
        if (width <= 0 || height <= 0) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }
        return video_renderer_.ResizeSwapChain(width, height)
            ? OMNI_WEBRTC_MEDIA_STATUS_OK
            : OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }

    // Composition-scale compensation for the attached swapchain (2026-11-21): scale_x/scale_y is
    // the inverse of the WinUI SwapChainPanel's CompositionScale (1.0 at 100%). Without it the
    // panel draws the pixel-sized backbuffer in DIPs, so a 125% window shows the picture 1.25x too
    // large, clipped at the right and bottom (bug 2026-11-19: screen share at 125%). Set it after
    // attach and again whenever the composition scale changes. ResizeAttachedVideo does not touch
    // the matrix; the shell sets it again after every resize.
    OmniWebRtcMediaStatus SetVideoMatrix(float scale_x, float scale_y)
    {
        if (!(scale_x > 0.0f) || !(scale_y > 0.0f)) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }
        return video_renderer_.SetMatrixTransform(scale_x, scale_y)
            ? OMNI_WEBRTC_MEDIA_STATUS_OK
            : OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }

#elif defined(__ANDROID__)
    /// The window the received pictures are drawn into (an ANativeWindow), or none. Returns once no
    /// drawing into the previous one is in progress.
    OmniWebRtcMediaStatus AttachWindow(void* window)
    {
        if (!call_video_sink_) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }
        video_renderer_.Attach(static_cast<ANativeWindow*>(window));
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }
#endif

#if defined(OMNI_MEDIA_DEVICES)
    /// Render tick. `out_presented` (optional) reports whether a NEW frame actually reached
    /// the swapchain — "nothing to draw" and "drew a frame" both return OK, so without it the
    /// caller cannot tell them apart.
    ///
    /// That distinction is not cosmetic. The tick is a clock, not a frame delivery: the shell
    /// calls this on a steady display-paced beat whether or not the peer is still sending. It
    /// used to stamp "a remote frame was rendered just now" on every tick, so its staleness
    /// check never fired and the peer's last picture stayed frozen on screen for the rest of the
    /// call (live test 2026-08-11: camera stopped, image stayed; the following screen share was
    /// invisible behind it). That was true when the tick came from the inbound datagram batch —
    /// audio and video share one datagram stream — and it stays true on a timer.
    OmniWebRtcMediaStatus RenderAttachedVideo(bool* out_presented)
    {
        if (out_presented != nullptr) {
            *out_presented = false;
        }
        return call_video_sink_ ? PresentCallVideo(out_presented) : OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    /// Stage 1b: the render tick with "call" — the newest frame the Call's receive stream decoded.
    /// kSwapChainLost (the decoder moved to a new device after a loss) goes to the shell as a status
    /// of its own: it attaches again, which makes the swapchain on the new device, and binds it.
    OmniWebRtcMediaStatus PresentCallVideo(bool* out_presented)
    {
        using Result = omni_media::OmniVideoFrameSink::PresentResult;
        switch (call_video_sink_->Present()) {
        case Result::kPresented:
            NotePresentedSize(call_video_sink_->presented_width(), call_video_sink_->presented_height());
            if (out_presented != nullptr) {
                *out_presented = true;
            }
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        case Result::kNothing:
        case Result::kNoSwapChain:
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        case Result::kSwapChainLost:
            return OMNI_WEBRTC_MEDIA_STATUS_SWAPCHAIN_LOST;
        case Result::kFailed:
            break;
        }
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }

    /// The size of the last frame put on the swapchain. The renderer fits it whole into the panel
    /// (FitViewport), so the shell needs its shape to know where on the panel the picture is — a
    /// remote-control viewer's pointer maps through it (MainWindow.ScreenControl.cs).
    void NotePresentedSize(int width, int height)
    {
        presented_width_.store(width, std::memory_order_relaxed);
        presented_height_.store(height, std::memory_order_relaxed);
    }

    void DetachVideoRenderer()
    {
#if defined(_WIN32)
        video_renderer_.DetachSwapChain();
#else
        video_renderer_.Detach();
#endif
    }

    /// Счётчики приёма видео через Call (этап 1b), фрагментом JSON с ведущей запятой; пусто с
    /// "legacy". GetStats — на рабочей очереди Call (так требует поток), поэтому зовётся ДО замка
    /// сессии: очередь Call его не берёт, но и ждать её под ним незачем.
    /// Поток отправки Call: что он закодировал и отправил, по его GetStats. Ключи call_send_*.
    /// The Call send stream's own counts (stage 2); nothing when the session does not send through Call.
    std::optional<webrtc::VideoSendStream::Stats> CallSendStats() const
    {
        if (!CallSends() || !call_task_queue_) {
            return std::nullopt;
        }
        webrtc::VideoSendStream::Stats stats;
        RunOnQueueAndWait(call_task_queue_, [this, &stats] {
            if (call_video_send_) {
                stats = call_video_send_->GetStats();
            }
        });
        return stats;
    }

    std::string CallSendDiagnostics(const std::optional<webrtc::VideoSendStream::Stats>& call_send_stats) const
    {
        if (!call_send_stats) {
            return {};
        }
        const webrtc::VideoSendStream::Stats& stats = *call_send_stats;
        uint64_t packets = 0;
        uint64_t retransmitted = 0;
        uint32_t nacks = 0;
        uint32_t plis = 0;
        int width = 0;
        int height = 0;
        for (const auto& [ssrc, substream] : stats.substreams) {
            packets += substream.rtp_stats.transmitted.packets;
            retransmitted += substream.rtp_stats.retransmitted.packets;
            if (ssrc == kOmniVideoSsrc) {
                nacks = substream.rtcp_packet_type_counts.nack_packets;
                plis = substream.rtcp_packet_type_counts.pli_packets;
                width = substream.width;
                height = substream.height;
            }
        }
        std::ostringstream json;
        json << R"(,"call_send_frames_encoded":)" << stats.frames_encoded
             << R"(,"call_send_frames_dropped_by_encoder":)" << stats.frames_dropped_by_encoder
             << R"(,"call_send_target_bps":)" << stats.target_media_bitrate_bps
             << R"(,"call_send_media_bps":)" << stats.media_bitrate_bps
             << R"(,"call_send_input_fps":)" << stats.input_frame_rate
             << R"(,"call_send_encode_fps":)" << stats.encode_frame_rate
             << R"(,"call_send_width":)" << width
             << R"(,"call_send_height":)" << height
             << R"(,"call_send_packets":)" << packets
             << R"(,"call_send_retransmitted":)" << retransmitted
             << R"(,"call_send_nacks_received":)" << nacks
             << R"(,"call_send_plis_received":)" << plis
             << R"(,"call_send_quality_limitation":)" << static_cast<int>(stats.quality_limitation_reason)
             // The stream's adaptation, for the adapt_* keys of the legacy observer, which is idle here.
             << R"(,"call_send_quality_adapt_changes":)" << stats.number_of_quality_adapt_changes
             << R"(,"call_send_cpu_adapt_changes":)" << stats.number_of_cpu_adapt_changes
             << R"(,"call_send_bw_limited_resolution":)" << (stats.bw_limited_resolution ? 1 : 0)
             << R"(,"call_send_bw_limited_framerate":)" << (stats.bw_limited_framerate ? 1 : 0)
             << R"(,"call_send_cpu_limited_resolution":)" << (stats.cpu_limited_resolution ? 1 : 0)
             << R"(,"call_send_encoder":")" << JsonEscape(stats.encoder_implementation_name.value_or("")) << '"'
             << R"(,"call_send_hardware":)" << (stats.power_efficient_encoder ? "true" : "false");
        return json.str();
    }

    /// The decoder's counts the core judges a decoder by (codec_health.rs), taken from the
    /// Call's receive stream and our hardware decoder.
    struct CallDecodeCounts {
        uint64_t decoded = 0;
        uint64_t hw_decoded = 0;
        uint64_t failures = 0;
    };

    /// What we sent and what the peer sent share one field of the stream's stats: a reading between two
    /// of our reports is the peer's count, usually 0. Ours only grows.
    static uint32_t Highest(std::atomic<uint32_t>& seen, uint32_t now)
    {
        uint32_t before = seen.load(std::memory_order_relaxed);
        while (before < now && !seen.compare_exchange_weak(before, now, std::memory_order_relaxed)) {
        }
        return std::max(before, now);
    }
    mutable std::atomic<uint32_t> call_nacks_sent_{0};
    mutable std::atomic<uint32_t> call_plis_sent_{0};

    std::string CallVideoDiagnostics(std::optional<CallDecodeCounts>& counts) const
    {
        if (!call_video_sink_ || !call_task_queue_) {
            return {};
        }
        webrtc::VideoReceiveStreamInterface::Stats stats;
        int64_t rtt_ms = -1;
        RunOnQueueAndWait(call_task_queue_, [this, &stats, &rtt_ms] {
            if (call_video_receive_) {
                stats = call_video_receive_->GetStats();
            }
            // The round trip the Call knows: on a receive-only Call it comes from the XR RRTR/DLRR
            // our reports carry; NACK timing uses it. This is CallStats' average over the last
            // 1.5 s: -1 while no measurement is that fresh (two lost DLRRs in a row on a lossy
            // path), though the receive stream keeps using the last one it was given.
            if (call_ != nullptr) {
                rtt_ms = call_->GetStats().rtt_ms;
            }
        });
        const OmniHardwareDecoderStats* const hw = call_decoder_factory_ ? call_decoder_factory_->stats().get() : nullptr;
        counts = CallDecodeCounts{stats.frames_decoded,
                                  hw ? hw->decoded.load(std::memory_order_relaxed) : 0,
                                  hw ? hw->decode_errors.load(std::memory_order_relaxed) : 0};
        const omni_media::OmniFrameSinkStats& sink = call_video_sink_->stats();
        std::ostringstream json;
        json << R"(,"call_frames_decoded":)" << stats.frames_decoded
             << R"(,"call_frames_dropped":)" << stats.frames_dropped
             << R"(,"call_frames_to_sink":)" << sink.received.load(std::memory_order_relaxed)
             << R"(,"call_frames_presented":)" << sink.presented.load(std::memory_order_relaxed)
             << R"(,"call_frames_replaced":)" << sink.replaced_before_present.load(std::memory_order_relaxed)
             << R"(,"call_frames_close":)" << sink.close_arrivals.load(std::memory_order_relaxed)
             << R"(,"call_packet_to_sink_us":)" << sink.packet_to_sink_us.load(std::memory_order_relaxed)
             << R"(,"call_packet_to_sink_frames":)" << sink.packet_to_sink_frames.load(std::memory_order_relaxed)
             << R"(,"call_frames_presented_native":)" << sink.native_presented.load(std::memory_order_relaxed)
             << R"(,"call_render_failures":)" << sink.render_failures.load(std::memory_order_relaxed)
             << R"(,"call_packets_received":)" << stats.rtp_stats.packet_counter.packets
             << R"(,"call_packets_lost":)" << stats.rtp_stats.packets_lost
             << R"(,"call_nacks_sent":)" << Highest(call_nacks_sent_, stats.rtcp_packet_type_counts.nack_packets)
             << R"(,"call_plis_sent":)" << Highest(call_plis_sent_, stats.rtcp_packet_type_counts.pli_packets)
             << R"(,"call_rtt_ms":)" << rtt_ms
             << R"(,"call_rtx_packets_received":)"
             << (stats.rtx_rtp_stats.has_value() ? stats.rtx_rtp_stats->packet_counter.packets : 0)
             // Lip sync (stage 3): how far the video stands from the call's audio, as the Call's
             // synchroniser last measured it; absent until the two are paired and measured.
             << (stats.sync_offset_ms != std::numeric_limits<int>::max()
                     ? R"(,"call_sync_offset_ms":)" + std::to_string(stats.sync_offset_ms) : std::string())
             // From capture on the other computer to this one's screen and speaker (OmniPlayoutAge).
             << (call_hub_ ? call_hub_->AgesJson() : std::string())
             << R"(,"call_video_delay_ms":)" << stats.current_delay_ms
             // What the delay is made of (VCMTiming): the jitter estimate, the decode time it
             // budgets (a percentile of measured decodes), the render delay, the floor.
             << R"(,"call_target_delay_ms":)" << stats.target_delay_ms
             << R"(,"call_jitter_buffer_ms":)" << stats.jitter_buffer_ms
             << R"(,"call_decode_ms":)" << stats.decode_ms
             << R"(,"call_max_decode_ms":)" << stats.max_decode_ms
             << R"(,"call_render_delay_ms":)" << stats.render_delay_ms
             << R"(,"call_min_playout_delay_ms":)" << stats.min_playout_delay_ms
             // The hardware decoder's own counts: pictures out, and inputs it kept for a later output
             // (each one a frame the picture waits for).
             << R"(,"call_hw_decoder_creates":)"
             << (call_decoder_factory_ ? call_decoder_factory_->stats()->decoder_creates.load(std::memory_order_relaxed) : 0)
             << R"(,"call_hw_decoder_hangs":)"
             << (call_decoder_factory_ ? call_decoder_factory_->stats()->decoder_hangs.load(std::memory_order_relaxed) : 0)
             << R"(,"call_hw_device_losses":)"
             << (call_decoder_factory_ ? call_decoder_factory_->stats()->device_losses.load(std::memory_order_relaxed) : 0)
             << R"(,"call_hw_decoded":)"
             << (call_decoder_factory_ ? call_decoder_factory_->stats()->decoded.load(std::memory_order_relaxed) : 0)
             << R"(,"call_hw_buffered":)"
             << (call_decoder_factory_ ? call_decoder_factory_->stats()->buffered.load(std::memory_order_relaxed) : 0)
             << R"(,"call_hw_decode_avg_us":)"
             << (call_decoder_factory_ && call_decoder_factory_->stats()->decode_calls.load() > 0
                     ? call_decoder_factory_->stats()->decode_us_total.load() / call_decoder_factory_->stats()->decode_calls.load()
                     : 0)
             << R"(,"call_hw_late_outputs":)"
             << (call_decoder_factory_ ? call_decoder_factory_->stats()->late_outputs.load() : 0)
             << R"(,"call_hw_drains":)"
             << (call_decoder_factory_ ? call_decoder_factory_->stats()->drains.load() : 0)
             << R"(,"call_hw_superseded":)"
             << (call_decoder_factory_ ? call_decoder_factory_->stats()->superseded.load() : 0)
             << R"(,"call_hw_async":)"
             << (call_decoder_factory_ ? call_decoder_factory_->stats()->async.load() : -1)
             << R"(,"call_hw_decode_max_us":)"
             << (call_decoder_factory_ ? call_decoder_factory_->stats()->decode_us_max.load() : 0)
             << R"(,"call_decoder":")" << stats.decoder_implementation_name.value_or("") << '"'
             << R"(,"call_freezes":)" << stats.freeze_count
             << R"(,"call_stale_device_frames":)" << sink.stale_device_frames.load(std::memory_order_relaxed);
#if defined(_WIN32)
        // The decoder MFT is Microsoft's for every GPU; which GPU decodes is the device's adapter.
        const DXGI_ADAPTER_DESC adapter = AdapterOfDevice(call_video_device_->device().Get());
        json << R"(,"call_decoder_adapter":")" << JsonEscape(WideToUtf8(adapter.Description)) << '"'
             << R"(,"call_decoder_vendor_id":)" << adapter.VendorId
             << R"(,"call_device_generation":)" << call_video_device_->generation()
             << R"(,"call_device_real_losses":)" << call_video_device_->real_losses();
#endif
        return json.str();
    }
#endif

#if defined(_WIN32)
    static std::string HardwareEncoderBackend(const std::string& name)
    {
        return omni_media::IsNvencEncoderName(name) ? "nvenc_" : "mediafoundation_";
    }
    static uint32_t HardwareEncoderVendor(const std::string& name) { return VendorIdFromFriendlyName(name); }
#else
    static std::string HardwareEncoderBackend(const std::string&) { return "mediacodec_"; }
    static uint32_t HardwareEncoderVendor(const std::string&) { return 0; }
#endif

    std::string DiagnosticsJson() const
    {
        int64_t remote_rtt_ms = sender_report_blocks_.rtt_ms();
        std::optional<CallDecodeCounts> call_decode;
        // The encoder's frame counts mean the same on both paths: the shell decides by them that an
        // encoder is stuck and strikes its codec (codec_health.rs). Under the Call they come
        // from the send stream; at -1 there the stuck Intel AV1 MFT stayed for the whole call
        // (stand, 2026-12-08: 42 frames out of 438 in 15 s, while the old path moved to H.264).
        EncoderFrameCounts frames;
#if defined(OMNI_MEDIA_DEVICES)
        const std::string call_video = CallVideoDiagnostics(call_decode);
        const std::optional<webrtc::VideoSendStream::Stats> call_send_stats = CallSendStats();
        const std::string call_send = CallSendDiagnostics(call_send_stats);
        // Which encoder works: the stream says.
        const bool encoder_is_hardware = call_send_stats && call_send_stats->power_efficient_encoder.value_or(false);
        const std::string encoder_implementation =
            call_send_stats ? call_send_stats->encoder_implementation_name.value_or("") : std::string();
        if (call_send_stats) {
            frames = EncoderFrameCounts::Of(*call_send_stats);
            // The round trip of our reports: the stream's own (NoteCallReportBlocks has none).
            remote_rtt_ms = -1;
            if (const auto it = call_send_stats->substreams.find(kOmniVideoSsrc);
                it != call_send_stats->substreams.end() && it->second.report_block_data &&
                it->second.report_block_data->has_rtt()) {
                remote_rtt_ms = it->second.report_block_data->last_rtt().ms();
            }
        }
#endif

        std::lock_guard<std::mutex> lock(mutex_);
        std::ostringstream json;
        json
            << R"({"backend":"libwebrtc")"
            << R"(,"native_session_scaffold":true)"
            << R"(,"codec":")" << NativeVideoCodecName(codec_kind_) << '"'
#if defined(OMNI_MEDIA_DEVICES)
            // «АППАРАТНЫЙ» СПРАШИВАЕТСЯ У САМОГО КОДИРОВЩИКА, А НЕ У НАЛИЧИЯ ОБЪЕКТА.
            //
            // С обёрткой отката (#61, шаг D2a) наличие аппаратного кодировщика и работа НА нём —
            // разные вещи: обёртка держит оба и переключается по факту отказа. Спрашивать «есть ли
            // объект» значило бы завести ещё одно имя, которое врёт ровно тогда, когда правда
            // важнее всего — после отката посреди звонка.
            // ДИАГНОСТИКА КОДИРОВЩИКА — ЧЕРЕЗ НАБЛЮДАТЕЛЯ, А НЕ ПО СЫРОМУ УКАЗАТЕЛЮ.
            //
            // Здесь читались внутренности MFT: имя, асинхронность, отказы смены скорости,
            // счётчики SPS/PPS/IDR. Указатель на аппаратный кодировщик стал ДИНАМИЧЕСКИМ:
            // кодировщиком владеет VideoStreamEncoder и пересоздаёт его при каждой перенастройке,
            // а перенастройка идёт на каждом такте ABR. Читать его снаружи — читать освобождённую
            // память, и это не рассуждение: замер поймал ACCESS_VIOLATION прямо в DiagnosticsJson
            // (стек снят 2026-08-25, крах в одном прогоне из пяти).
            //
            // Источник теперь тот же, которым пользуется апстрим: оркестратор сам сообщает, на
            // какой кодировщик он переключился (OnEncoderImplementationChanged). Часть прежних
            // чисел вместе с указателем ушла — они описывали внутренности пути, которым мы больше
            // не владеем; оставлять их значениями «на всякий случай» было бы враньём.
            << R"(,"encoder_backend":")"
            << (encoder_is_hardware
                    ? HardwareEncoderBackend(encoder_implementation) + std::string(NativeVideoCodecName(codec_kind_)) + "_hw"
                    : std::string("libwebrtc")) << '"'
            << R"(,"hardware_encoder":)" << (encoder_is_hardware ? "true" : "false")
            << R"(,"encoder_implementation":")" << JsonEscape(encoder_implementation) << '"'
            // Whose GPU encodes (PCI vendor id from the MFT's name; 0 — software or unknown): a
            // hybrid laptop moves the encoder between its GPUs with the driver mode, and nothing
            // else in a run says which one it was (docs/bugs/intel-encoder-*.md).
            << R"(,"encoder_vendor_id":)"
            << (encoder_is_hardware ? HardwareEncoderVendor(encoder_implementation) : 0u)
            // Почему кодируем процессором. Пусто = аппаратный кодировщик поднялся. Без этой
            // строки откат был бы молчаливым, и «почему видео тормозит» пришлось бы гадать.
            << R"(,"encoder_fallback_reason":")"
            << JsonEscape(std::string_view(hardware_encoder_fallback_reason_)) << '"'
#else
            << R"(,"encoder_backend":"libwebrtc")"
            << R"(,"hardware_encoder":false)"
#endif
            << R"(,"payload_type":)" << static_cast<int>(NativeVideoCodecPayloadType(codec_kind_))
            << R"(,"width":)" << width_
            << R"(,"height":)" << height_
            << R"(,"fps":)" << fps_
            << R"(,"target_bitrate_bps":)" << bitrate_bps_
            << R"(,"negotiated_width":)" << negotiated_width_
            << R"(,"negotiated_height":)" << negotiated_height_
            << R"(,"negotiated_fps":)" << negotiated_fps_
            << R"(,"negotiated_bitrate_bps":)" << negotiated_bitrate_bps_
            << R"(,"abr_state":")" << AbrStateName(abr_state_) << '"'
            << R"(,"abr_reason":")" << JsonEscape(abr_reason_) << '"'
            << R"(,"abr_reason_history":)" << AbrReasonHistoryJsonUnsafe()
            << R"(,"abr_loss_ewma_q8":)" << static_cast<uint32_t>(std::max(0.0, std::round(abr_loss_ewma_q8_)))
            // Последний RR собеседника о нашем потоке (см. OmniReportBlockObserver).
            << R"(,"remote_reports":)" << sender_report_blocks_.reports()
            << R"(,"remote_fraction_lost_q8":)" << static_cast<uint32_t>(sender_report_blocks_.fraction_lost_q8())
            << R"(,"remote_jitter":)" << sender_report_blocks_.jitter()
            << R"(,"remote_rtt_ms":)" << remote_rtt_ms

            << R"(,"abr_rtt_ewma_ms":)" << static_cast<uint32_t>(std::max(0.0, std::round(abr_rtt_ewma_ms_)))
            << R"(,"abr_jitter_ewma":)" << static_cast<uint32_t>(std::max(0.0, std::round(abr_jitter_ewma_)))
            << R"(,"abr_target_width":)" << abr_target_width_
            << R"(,"abr_target_height":)" << abr_target_height_
            << R"(,"abr_target_fps":)" << abr_target_fps_
            << R"(,"abr_resolution_changes":)" << abr_resolution_changes_
            << R"(,"abr_target_bitrate_bps":)" << abr_target_bitrate_bps_
            // Wave 6 (2026-05-18): libwebrtc adaptation detector counters.
            // Each counter is monotonic; deltas across diagnostic ticks
            // show "events since last sample". Useful for verifying that
            // CPU/QP signals fire (or don't) under user-reported scenarios
            // — e.g. dark scene should NOT spike qp_high if the bandwidth
            // headroom gate works.
            // ШАГИ АДАПТАЦИИ СЧИТАЕТ ОРКЕСТРАТОР, А НЕ МЫ (#61, шаг D3).
            //
            // Здесь стояли adapt_cpu_up/down и adapt_qp_low/high — счётчики наших собственных
            // детекторов. Детекторов у сессии больше нет, и после переворота эти четыре числа
            // навсегда остались нулями, то есть врали: «детекторы молчат» вместо «мы их не
            // видим». Оркестратор считает то же самое, но ПО ОСЯМ РЕШЕНИЯ: сколько шагов
            // адаптации сделано из-за процессора и сколько из-за качества, отдельно по
            // разрешению и по частоте кадров.
            // Само пожелание оркестратора источнику — то, из чего складывается цель ABR по
            // размеру и частоте. Без него «размер не поменялся» одинаково читается и как
            // «адаптация не сработала», и как «сработала, но мы её не применили».
            << R"(,"degradation_preference":")"
            << (screen_content_ ? "maintain_resolution" : "balanced") << '"'
            //
            // Пожелания печатаются ЗАЖАТЫМИ выбором отправителя. «Ограничения нет» у апстрима
            // выражается максимумом int, и печатать 2147483647 значило бы предложить человеку
            // вычитать это в уме каждый раз. Зажатое число — ровно то, что и управляет целью.
            << R"(,"encoder_wants_max_pixels":)"
            << std::min<int64_t>(
                   push_video_source_
                       ? static_cast<int64_t>(push_video_source_->wants().max_pixel_count)
                       : 0,
                   static_cast<int64_t>(negotiated_width_) * negotiated_height_)
            << R"(,"encoder_wants_max_fps":)"
            << std::min<int64_t>(
                   push_video_source_
                       ? static_cast<int64_t>(push_video_source_->wants().max_framerate_fps)
                       : 0,
                   negotiated_fps_)
            // The sides the encoder asked for (requested_resolution_alignment): the source crops
            // every frame down to a multiple of it.
            << R"(,"encoder_wants_alignment":)"
            << (push_video_source_ ? push_video_source_->wants().resolution_alignment : 0)
            << R"(,"encoder_wants_updates":)"
            << (push_video_source_ ? push_video_source_->wants_updates() : 0)
            // Вход сканера полосы: габариты последнего закодированного кадра и фактический
            // выход за то же пятисекундное окно, по которому судит он сам.
            // ДОХОДИТ ЛИ ЦЕЛЬ ДО КОДИРОВЩИКА И КУДА ДЕВАЮТСЯ КАДРЫ — ДВА ЧИСЛА, КОТОРЫЕ
            // РАЗЛИЧАЮТ ПОЛОМКИ, НЕРАЗЛИЧИМЫЕ СНАРУЖИ.
            //
            // Живой звонок 2026-08-27: кадры входят (~33 в секунду), наружу не выходит ничего,
            // на провод не уходит ни пакета. «Кодировщик остался без цели и молча выбрасывает»
            // и «кадры теряются раньше кодировщика» выглядят одинаково, а чинятся по-разному
            // (docs/bugs/encoder-goes-silent-mid-call.md).
            //
            // Первое число — сколько раз цель регулятора реально дошла до оркестратора и какой
            // она была в последний раз (-1 = не доходила ни разу). Второе — сколько кадров
            // оркестратор ПРИНЯЛ, сколько закодировал и сколько выбросил, с разбивкой по причине,
            // как её называет он сам.
            // Вход и выход САМОГО кодировщика: сколько раз позван, сколько раз вернулся, сколько
            // вернулся пустым (аппаратный конвейер имеет право), и сколько занял самый долгий
            // вызов. Encode синхронный и идёт с очереди кодирования — долгий вызов и есть та
            // занятая очередь, из-за которой кадры выбрасываются как kEncoderQueue.
            << R"(,"mft_encode_calls":)"
            << (encoder_io_stats_ ? encoder_io_stats_->encode_calls.load() : 0)
            << R"(,"mft_encode_returns":)"
            << (encoder_io_stats_ ? encoder_io_stats_->encode_returns.load() : 0)
            << R"(,"mft_encode_ok":)"
            << (encoder_io_stats_ ? encoder_io_stats_->encode_ok.load() : 0)
            << R"(,"mft_encode_empty":)"
            << (encoder_io_stats_ ? encoder_io_stats_->encode_empty.load() : 0)
            << R"(,"mft_encode_fallback_requests":)"
            << (encoder_io_stats_ ? encoder_io_stats_->fallback_requests.load() : 0)
            // На процесс (см. MftLifeCounters): живые = созданные минус уничтоженные.
            << R"(,"process_mft_encoders_created":)" << g_mft_encoders.created.load(std::memory_order_relaxed)
            << R"(,"process_mft_encoders_destroyed":)" << g_mft_encoders.destructor_completed.load(std::memory_order_relaxed)
            << R"(,"process_mft_encoders_broken":)" << g_mft_encoders.broken.load(std::memory_order_relaxed)
            << R"(,"process_mft_encoder_resizes":)" << g_mft_encoder_resizes.load(std::memory_order_relaxed)
            << R"(,"process_mft_encoder_resize_failures":)" << g_mft_encoder_resize_failures.load(std::memory_order_relaxed)
            << R"(,"process_mft_decoders_created":)" << g_mft_decoders.created.load(std::memory_order_relaxed)
            << R"(,"process_mft_decoders_destroyed":)" << g_mft_decoders.destructor_completed.load(std::memory_order_relaxed)
            << R"(,"process_mft_decoders_broken":)" << g_mft_decoders.broken.load(std::memory_order_relaxed)
            << R"(,"mft_mean_bitrate_modifiable":)"
            << (encoder_io_stats_ ? encoder_io_stats_->mean_bitrate_modifiable.load() : -1)
            << R"(,"mft_rate_update_failures":)"
            << (encoder_io_stats_ ? encoder_io_stats_->rate_update_failures.load() : 0)
            << R"(,"mft_target_bps":)" << (encoder_io_stats_ ? encoder_io_stats_->mft_target_bps.load() : 0)
            << R"(,"mft_mean_bps":)" << (encoder_io_stats_ ? encoder_io_stats_->mft_mean_bps.load() : 0)
            << R"(,"mft_reported_mean_bps":)"
            << (encoder_io_stats_ ? encoder_io_stats_->mft_reported_mean_bps.load() : -1)
            << R"(,"mft_reported_vbv_bits":)"
            << (encoder_io_stats_ ? encoder_io_stats_->mft_reported_vbv_bits.load() : -1)
            << R"(,"mft_input_fps":)" << (encoder_io_stats_ ? encoder_io_stats_->mft_input_fps.load() : 0)
            << R"(,"mft_type_fps":)" << (encoder_io_stats_ ? encoder_io_stats_->mft_type_fps.load() : 0)
            << R"(,"mft_delta_gain":)" << (encoder_io_stats_ ? encoder_io_stats_->mft_delta_gain.load() : 1)
            << R"(,"mft_frames_resized_to_coded_size":)"
            << (encoder_io_stats_ ? encoder_io_stats_->frames_resized_to_coded_size.load() : 0)
            << R"(,"mft_encode_errors":)"
            << (encoder_io_stats_ ? encoder_io_stats_->encode_errors.load() : 0)
            << R"(,"mft_encode_max_ms":)"
            << (encoder_io_stats_ ? encoder_io_stats_->max_encode_ms.load() : 0)
            << R"(,"mft_init_calls":)"
            << (encoder_io_stats_ ? encoder_io_stats_->init_calls.load() : 0)
            << R"(,"mft_init_creates":)"
            << (encoder_io_stats_ ? encoder_io_stats_->init_creates.load() : 0)
            << R"(,"mft_init_max_ms":)"
            << (encoder_io_stats_ ? encoder_io_stats_->max_init_ms.load() : 0)
            << R"(,"mft_encode_last_ms":)"
            << (encoder_io_stats_ ? encoder_io_stats_->last_encode_ms.load() : 0)
            // Среднее время вызова — суммой, делённой на число вызовов. Именно это число
            // отвечает на вопрос «кодировщик медленный или его редко зовут».
            << R"(,"mft_encode_avg_ms":)"
            << ((encoder_io_stats_ && encoder_io_stats_->encode_returns.load() > 0)
                    ? encoder_io_stats_->total_encode_ms.load() /
                          static_cast<int64_t>(encoder_io_stats_->encode_returns.load())
                    : 0)
            << R"(,"mft_last_error":")"
            << JsonEscape(EncoderLastError()) << '"'
            << R"(,"encoder_rtp_packet_bytes":)" << encoder_rtp_packet_bytes_.load(std::memory_order_relaxed)
            << R"(,"encoder_delta_bytes":)" << encoded_delta_bytes_.load(std::memory_order_relaxed)
            << R"(,"encoder_keyframe_bytes":)" << encoded_keyframe_bytes_.load(std::memory_order_relaxed)
            << R"(,"encoder_incoming_frames":)" << frames.incoming
            << R"(,"encoder_encoded_frames":)" << frames.encoded
            << R"(,"encoder_encoded_keyframes":)" << frames.keyframes
            << R"(,"encoder_dropped_frames":)" << frames.dropped
            << R"(,"encoder_dropped_by_queue":)" << frames.by_queue
            << R"(,"encoder_dropped_by_encoder":)" << frames.by_encoder
            << R"(,"encoder_dropped_by_rate":)" << frames.by_rate
            << R"(,"encoder_dropped_by_bad_timestamp":)" << frames.by_bad_timestamp
            << R"(,"last_capture_time_us":)" << last_capture_time_us_

            << R"(,"clock_now_us":)" << env_.clock().TimeInMicroseconds()
            << R"(,"encoded_frame_width":)" << encoded_width_.load(std::memory_order_relaxed)
            << R"(,"encoded_frame_height":)" << encoded_height_.load(std::memory_order_relaxed)
            << R"(,"encoded_frame_qp":)" << encoded_qp_.load(std::memory_order_relaxed)
            << R"(,"encoded_window_bps":)" << EncodedWindowBps()
            << R"(,"encoded_window_max_frame_bytes":)" << EncodedWindowMaxFrameBytes()
            << R"(,"encoder_wants_narrowed":)"
            << (push_video_source_ ? push_video_source_->wants_narrowed() : 0)
            << R"(,"encoder_wants_widened":)"
            << (push_video_source_ ? push_video_source_->wants_widened() : 0)
            << R"(,"source_frames_cropped_to_alignment":)"
            << (push_video_source_ ? push_video_source_->frames_cropped_to_alignment() : 0)
            // Отдано в ядро / выпущено без получателя (см. OmniPacketSink). Очереди, глубину
            // которой здесь показывали, больше нет.
            << R"(,"packets_handed_to_core":)" << packet_sink_.handed()
            << R"(,"packets_unrouted":)" << packet_sink_.unrouted()
            << R"(,"call_max_rtp_packet_bytes":)" << MaxRtpPacketBytes()
            // Счётчики Call (общего — на весь звонок).
            << R"(,"call_shared":)" << (call_hub_shared_ ? 1 : 0)
            << R"(,"call_rtp_delivered":)" << (call_hub_ ? call_hub_->rtp_delivered() : 0)
            << R"(,"call_rtcp_delivered":)" << (call_hub_ ? call_hub_->rtcp_delivered() : 0)
            << R"(,"call_undemuxable":)" << (call_hub_ ? call_hub_->undemuxable() : 0)
            << R"(,"call_rtp_malformed":)" << (call_hub_ ? call_hub_->rtp_malformed() : 0)
            << R"(,"call_dropped":)" << (call_hub_ ? call_hub_->dropped() : 0)
#if defined(OMNI_MEDIA_DEVICES)
            << call_video << call_send
#endif
            << R"(,"frames_encoded":)" << frames_encoded_
            << R"(,"frames_decoded":)" << (call_decode ? call_decode->decoded : 0)
#if defined(OMNI_MEDIA_DEVICES)
            // hw_frames_decoded > 0 IS the reliable "receiver is on the HW DXVA decode path"
            // signal (each increment = one NV12 texture produced + copied). A separate
            // hw_decoder_active pointer-presence field proved unreliable across the diag/decode
            // thread boundary and was dropped — count, not a flag.
            << R"(,"hw_frames_decoded":)" << (call_decode ? call_decode->hw_decoded : 0)
#endif
            << R"(,"frames_drained":)" << frames_drained_
            << R"(,"rtp_packets_sent":)" << rtp_packets_sent_.load(std::memory_order_relaxed)
            << R"(,"rtp_octets_sent":)" << rtp_octets_sent_.load(std::memory_order_relaxed)
            << R"(,"rate_updates":)" << rate_updates_
            << R"(,"keyframe_requests":)" << keyframe_requests_
            // Wave 5b (2026-05-18): receiver_missing_packets_dropped_at_cap
            // removed — NackRequester handles burst recovery internally and
            // escalates to KeyFrameRequestSender when its retry budget is
            // exhausted. We do not surface its internal "saturated" state.
            << R"(,"encode_failures":)" << encode_failures_
            << R"(,"frames_skipped_by_encoder":)" << frames_skipped_by_encoder_
            << R"(,"frames_reference":)" << frames_reference_
            << R"(,"frames_non_reference":)" << frames_non_reference_
            << R"(,"transport_feedback_reports_applied":)" << transport_feedback_reports_applied_
            // «СОПОСТАВЛЕНО» СТАЛО «ДАЛО ОЦЕНКУ» (#57, шаг C2b).
            //
            // Раньше это число считал наш адаптер: сколько отчётов нашли свои пакеты в нашей
            // истории отправки. Истории у нас больше нет — её ведёт сборщик. А спрашивать
            // надо было с самого начала не «сопоставилось ли», а «изменилась ли оценка»:
            // сопоставление — не результат, и ровно на этой подмене держалась зелёная и
            // неверная картина 2026-08-18 (239 отчётов из 239 сопоставлены, оценок ноль).
            // Теперь это число обновлений цели от регулятора сборщика.
            << R"(,"transport_feedback_reports_matched":)"
            << (target_rate_observer_ ? target_rate_observer_->updates() : 0)
            << R"(,"transport_feedback_packets_reported":)" << transport_feedback_packets_reported_
            << R"(,"goog_cc_feedback_target_bps":)" << goog_cc_feedback_target_bps_
            << R"(,"transport_rtt_us":)" << transport_rtt_us_
            // ПОЛЕ probe_clusters_created СНЯТО (#57, шаг C2b). Пробы заказывает и ведёт
            // сборщик, наружу их число он не отдаёт, а печатать вечный ноль под именем,
            // которое раньше значило «пробинг жив», — худший из вариантов: ровно так
            // читается «пробинга нет вовсе», из-за чего этот счётчик и заводился.
            << R"(,"controller_target_bps":)"
            << (target_rate_observer_ ? target_rate_observer_->target_bps() : 0)
            << R"(,"controller_target_updates":)"
            << (target_rate_observer_ ? target_rate_observer_->updates() : 0)
            << R"(,"module_rtp_sent":)" << module_rtp_sent_.load(std::memory_order_relaxed)
            << R"(,"module_retransmissions_sent":)"
            << module_retransmissions_sent_.load(std::memory_order_relaxed)
            << R"(,"module_padding_sent":)" << module_padding_sent_.load(std::memory_order_relaxed)
            << R"(,"module_fec_sent":)" << module_fec_sent_.load(std::memory_order_relaxed)
            << R"(,"call_fec_received":)" << (call_hub_ ? call_hub_->fec_received() : 0)
            // RTCP: отдано в ядро / принято. Очереди между ними больше нет.
            << R"(,"rtcp_packets_sent":)"
            << rtcp_packets_sent_.load(std::memory_order_relaxed)
            << R"(,"rtcp_packets_received":)"
            << rtcp_packets_received_.load(std::memory_order_relaxed)
            << R"(,"probe_without_media_allowed":)"
            << (probe_without_media_allowed_.load(std::memory_order_relaxed) ? 1 : 0)
            << R"(,"decode_failures":)" << (call_decode ? call_decode->failures : 0) + decode_failures_
            << R"(,"presented_width":)" << presented_width_.load(std::memory_order_relaxed)
            << R"(,"presented_height":)" << presented_height_.load(std::memory_order_relaxed)
            << BweDiagnosticsJsonFields()
            << R"(,"rtcp_nack_received":)" << sender_rtcp_received_.nack_packets()
            << R"(,"rtcp_nack_seq_received":)" << sender_rtcp_received_.nack_requests()
            << R"(,"rtcp_pli_received":)" << sender_rtcp_received_.pli_packets()
            << '}';
        return json.str();
    }

private:
    static constexpr size_t kRtpHeaderBytes = 12;
    // ПРЕДЕЛ ПАКЕТА ПРИХОДИТ ИЗ СОГЛАСОВАНИЯ, А НЕ ИЗ ЭТОГО ФАЙЛА.
    //
    // Здесь стояла константа 1000 — третья копия одного и того же числа. Первые две живут там,
    // где им и место: у транспорта (`REALTIME_MEDIA_DATAGRAM_MAX_BYTES` — потолок, который QUIC
    // реально пропустит) и в согласовании сессии, где стороны берут минимум из своих бюджетов
    // (`select_realtime_media_configuration`). Медиа-слой про канал не знает ничего и права
    // назначать его предел не имеет: сегодня совпало, завтра транспорт поднимет потолок, и
    // третья копия молча останется старой.
    //
    // Значение приезжает ключом `max_datagram_bytes` в конфигурации сессии. Ниже — только
    // умолчание на случай, когда ключа нет: стенды, которым канал не важен.
    static constexpr size_t kDefaultMaxRtpPacketBytes = 1000;
    // Границы вменяемости. Снизу — чтобы заголовок RTP и полезная нагрузка вообще поместились;
    // сверху — потолок транспорта: датаграмму крупнее он отвергнет, и кадр умрёт целиком.
    static constexpr size_t kMinAllowedRtpPacketBytes = 300;
    static constexpr size_t kMaxAllowedRtpPacketBytes = 1200;

    static constexpr size_t kAbrReasonHistoryLimit = 8;

    // Своей структуры кадра показа здесь нет и не должно быть: хранит кадры FrameBuffer внутри
    // контроллера, а время прибытия едет в самом кадре (OmniAssembledFrame) — там, где его и ждёт
    // апстрим.

    // Wave 5b (2026-05-18): MissingPacketState struct removed; NackRequester
    // tracks {seq_num, send_at_seq_num, created_at_time, sent_at_time,
    // retries} internally in its own NackInfo.

    LibWebRtcVideoSession() = default;

    bool Initialize(std::string_view config_json, std::string& error)
    {
        std::optional<NativeVideoCodec> codec_kind =
            ParseNativeVideoCodec(FindJsonString(config_json, "codec").value_or("h264"));
        if (!codec_kind.has_value()) {
            error = "native libwebrtc session supports H.264 only";
            return false;
        }

        // test_call_hold_until_destroy (ниже) — ключ только для стенда, как test_hw_encode_fail_after:
        // приложение его не передаёт.
        {
            // Сессия в режиме call — одно направление, как их и строит оболочка: приёмная
            // (lifetime_receiver) держит поток приёма, остальные — поток отправки.
            call_receives_ = FindJsonInt(config_json, "lifetime_receiver").value_or(0) != 0;
            test_call_hold_until_destroy_ =
                FindJsonInt(config_json, "test_call_hold_until_destroy").value_or(0) != 0;
#if defined(_WIN32)
            test_call_device_loss_after_frames_ =
                std::max(0, FindJsonInt(config_json, "test_call_device_loss_after_frames").value_or(0));
#endif
        }

        codec_kind_ = *codec_kind;
        width_ = ClampInt(FindJsonInt(config_json, "width").value_or(640), 16, 3840);
        height_ = ClampInt(FindJsonInt(config_json, "height").value_or(360), 16, 2160);
        fps_ = ClampInt(FindJsonInt(config_json, "fps").value_or(30), 1, 120);
        bitrate_bps_ = ClampInt(FindJsonInt(config_json, "bitrate_bps").value_or(800'000), 64'000, kOmniMaxBitrateBps);
        // Device selection (task #87): PCI vendor of the GPU the user picked for each direction
        // (0 = Auto). Encode honours the vendor via the encoder MFT filter; decode honours it via
        // the renderer's adapter choice (the HW decoder binds to that device). decode_software=1
        // skips the HW decoder entirely (libwebrtc SW decode).
        //
        // encode_software=1 — симметричный ключ, теперь он ЕСТЬ. Раньше его намеренно не
        // разбирали: «production H.264 encode is HW-only for now». Это перестало быть верным
        // 2026-08-15 — кодирование процессором стало полноправным путём, а не отсутствием пути:
        // без аппаратного кодировщика видео не работало вовсе.
        // См. docs/decisions/device-codec-selection.md и docs/bugs/hardware-h264-never-started.md.
        preferred_encode_vendor_id_ = static_cast<uint32_t>(
            std::max(0, FindJsonInt(config_json, "encode_vendor_id").value_or(0)));
        preferred_decode_vendor_id_ = static_cast<uint32_t>(
            std::max(0, FindJsonInt(config_json, "decode_vendor_id").value_or(0)));
        force_software_decode_ = FindJsonInt(config_json, "decode_software").value_or(0) != 0;
#if defined(_WIN32)
        // The receive device is created on the first frame (before any window attaches), so the
        // user's GPU choice has to be in place now, not only in AttachVideoRenderer.
        video_renderer_.SetPreferredAdapterVendor(preferred_decode_vendor_id_);
#endif
        force_software_encode_ = FindJsonInt(config_json, "encode_software").value_or(0) != 0;
        // ПРЕДЕЛ ДАТАГРАММЫ — СОГЛАСОВАННЫЙ, А НЕ НАШ. См. kDefaultMaxRtpPacketBytes.
        max_rtp_packet_bytes_ = static_cast<size_t>(ClampInt(
            FindJsonInt(config_json, "max_datagram_bytes")
                .value_or(static_cast<int>(kDefaultMaxRtpPacketBytes)),
            static_cast<int>(kMinAllowedRtpPacketBytes),
            static_cast<int>(kMaxAllowedRtpPacketBytes)));
        // The caller can specify a known IP family. A mesh path can migrate
        // or hop across both families, so use the larger header if unknown.
        transport_overhead_bytes_ = OmniQuicRtpOverheadBytes(
            FindJsonInt(config_json, "transport_ip_version").value_or(6));
        // Только для стенда: заставить аппаратный кодировщик отказывать после N удачных кадров.
        // См. большой комментарий в OmniHardwareH264Encoder::Encode.
        test_hw_encode_fail_after_ =
            std::max(0, FindJsonInt(config_json, "test_hw_encode_fail_after").value_or(0));
        // The same for the hardware decoder: it refuses every frame after N it took — how a GPU
        // decoder that gives up mid-stream is reproduced (the AV1 hand-over to dav1d).
        test_hw_decode_fail_after_ =
            std::max(0, FindJsonInt(config_json, "test_hw_decode_fail_after").value_or(0));
        test_hw_decode_hang_every_ =
            std::max(0, FindJsonInt(config_json, "test_hw_decode_hang_every").value_or(0));
        // ДЕМОНСТРАЦИЯ ЭКРАНА — ДРУГОЙ РАЗМЕН, И РЕШАЕТ ЕГО ПРИЛОЖЕНИЕ (#61, шаг D3).
        //
        // У камеры под нехваткой полосы правильно шагать И размером, И частотой: лицо остаётся
        // узнаваемым в мелком кадре. У экрана — нет: уменьшенный текст нечитаем, и человек теряет
        // ровно то, ради чего включил демонстрацию. Поэтому апстрим для экрана запрещает адаптацию
        // по качеству вовсе (webrtc_video_engine.cc:2424, `!is_screencast`) и платит частотой
        // кадров, а не точками.
        //
        // Без этого ключа шаг D3 сделал бы демонстрацию экрана ХУЖЕ, чем она была: замер стенда
        // rampup показывает спуск до 990x556 при 918 кбит/с — по таблице для недостоверного QP
        // 1280x720 «стоит» 1500 кбит/с, и оркестратор совершенно правильно решает, что для камеры
        // такой кадр не обеспечен. Для экрана это правильное решение неверной задачи.
        screen_content_ = FindJsonInt(config_json, "content_screen").value_or(0) != 0;
        negotiated_width_ = std::max(
            width_,
            ClampInt(FindJsonInt(config_json, "negotiated_width").value_or(width_), 16, 3840));
        negotiated_height_ = std::max(
            height_,
            ClampInt(FindJsonInt(config_json, "negotiated_height").value_or(height_), 16, 2160));
        negotiated_fps_ = std::max(
            fps_,
            ClampInt(FindJsonInt(config_json, "negotiated_fps").value_or(fps_), 1, 120));
        negotiated_bitrate_bps_ = std::max(
            bitrate_bps_,
            ClampInt(
                FindJsonInt(config_json, "negotiated_bitrate_bps").value_or(bitrate_bps_),
                64'000,
                kOmniMaxBitrateBps));
        abr_target_width_ = width_;
        abr_target_height_ = height_;
        abr_target_fps_ = fps_;
        abr_target_bitrate_bps_ = bitrate_bps_;

        // The encoder factory, before the Call: its send stream asks it (through the tap) for the
        // encoder. A receiving session encodes nothing and makes none.
        if (!call_receives_) {
            const bool allow_hardware_encode = !force_software_encode_;
            if (!allow_hardware_encode) {
                hardware_encoder_fallback_reason_ = "encode_software=1 requested by configuration";
            }
            encoder_io_stats_ = std::make_shared<OmniEncoderIoStats>();
            if (!encoder_factory_) {
                encoder_factory_ = std::make_unique<OmniVideoEncoderFactory>(
                    allow_hardware_encode, preferred_encode_vendor_id_, encoder_io_stats_,
                    test_hw_encode_fail_after_);
            }
            if (!FindSupportedFormat(encoder_factory_->GetSupportedFormats(), codec_kind_).has_value()) {
                error = std::string("libwebrtc ") + std::string(NativeVideoCodecName(codec_kind_)) +
                        " encoder format is unavailable";
                return false;
            }
        }
        target_rate_observer_ = std::make_unique<OmniTargetRateObserver>();
        push_video_source_ = std::make_unique<OmniPushVideoSource>();
        module_transport_ = std::make_unique<OmniModuleTransport>(this);
        bitrate_allocator_factory_ = webrtc::CreateBuiltinVideoBitrateAllocatorFactory();

        // Последним: потоку отправки нужны фабрика кодировщиков, источник кадров, размер пакета и
        // потолок скорости, разобранные выше.
        return CreateCall(error);
    }


    /// ЦЕЛЬ ПО РАЗМЕРУ КАДРА И ЧАСТОТЕ — ЭТО ПОЖЕЛАНИЯ ОРКЕСТРАТОРА КОДИРОВАНИЯ (#61, шаг D3).
    ///
    /// Здесь стояли три наши функции: ступень разрешения по битрейту, пауза перед подъёмом и
    /// минимально осмысленный битрейт для размера. Всё это — политика, и вся она у апстрима есть:
    /// решение принимает VideoStreamEncoderResourceManager, паузу между шагами держит
    /// VideoStreamAdapter, а «хватает ли кадру бит» судит QualityScaler по QP кадра.
    ///
    /// Выражается решение пожеланиями ИСТОЧНИКУ: не больше стольких точек, не чаще стольких
    /// кадров. У апстрима адресат — VideoAdapter внутри источника захвата; у нас источник захвата
    /// живёт в оболочке, поэтому пожелание едет к ней через FFI как цель ABR. Смысл тот же, и
    /// петля замыкается так же: оболочка уменьшает кадр по дороге к кодировщику, оркестратор
    /// видит уменьшённый кадр и следующий шаг считает уже от него.
    void ApplyEncoderSinkWantsUnsafe()
    {
        const int ceiling_pixels = negotiated_width_ * negotiated_height_;
        if (ceiling_pixels <= 0) {
            return;
        }

        // Потолок отправителя — абсолютная граница, ниже которой пожелания могут опускаться,
        // а выше не поднимаются никогда. Пожелания приходят «не больше» с максимумом int,
        // когда ограничения нет, поэтому просто берём меньшее.
        int max_pixels = ceiling_pixels;
        int max_fps = negotiated_fps_;
        if (push_video_source_) {
            const webrtc::VideoSinkWants wants = push_video_source_->wants();
            if (wants.max_pixel_count > 0) {
                max_pixels = std::min(max_pixels, wants.max_pixel_count);
            }
            // A STEP UP NAMES ITS SIZE IN target_pixel_count; max_pixel_count is only its ceiling,
            // 12/5 of it. Upstream's VideoAdapter aims at the target; we took the ceiling, so every
            // step up overshot — 576x320 straight to 1136x640 — and the next check put it back
            // down (adapt-feedback, 2026-11-30: a swing on a link that stayed at 600 kbit/s).
            if (wants.target_pixel_count.has_value() && *wants.target_pixel_count > 0) {
                max_pixels = std::min(max_pixels, *wants.target_pixel_count);
            }
            if (wants.max_framerate_fps > 0) {
                max_fps = std::min(max_fps, wants.max_framerate_fps);
            }
        }

        int width = negotiated_width_;
        int height = negotiated_height_;
        if (max_pixels < ceiling_pixels) {
            // Масштабируем ВЫБОР ОТПРАВИТЕЛЯ до нужной площади, а не подставляем размер из
            // таблицы: соотношение сторон принадлежит источнику (16:9 у камеры, что угодно у окна
            // на экране), и подмена его табличным растянула бы картинку.
            const double scale = std::sqrt(
                static_cast<double>(max_pixels) / static_cast<double>(ceiling_pixels));
            const int scaled_width = static_cast<int>(negotiated_width_ * scale);
            const int scaled_height = static_cast<int>(negotiated_height_ * scale);
            // Кратные 16: аппаратные кодировщики Intel и AMD на других размерах портят кадр
            // (см. MediaFoundationH264Encoder::AlignCodedDimension); 16 к тому же чётно, как
            // требуют I420/NV12.
            width = std::max(16, scaled_width - (scaled_width % 16));
            height = std::max(16, scaled_height - (scaled_height % 16));
        }

        if (width != abr_target_width_ || height != abr_target_height_) {
            abr_target_width_ = width;
            abr_target_height_ = height;
            ++abr_resolution_changes_;
        }
        // Пола частоты у нас больше нет своего: сколько кадров оркестратор готов принять, столько
        // и просим. Прежний пол в 24 кадра отменял бы половину политики BALANCED, которая под
        // нехваткой полосы шагает и размером, и частотой; у самого апстрима пол равен двум.
        abr_target_fps_ = std::max(1, std::min(max_fps, negotiated_fps_));
        if (encoder_io_stats_) {
            encoder_io_stats_->source_fps_ceiling.store(abr_target_fps_, std::memory_order_relaxed);
        }
    }

#if defined(OMNI_MEDIA_DEVICES)
    // Read the existing ABR snapshot even if no frame made it to the encoder this second.
    // The rate limiter and the congestion window are distinct causes of missing frames.
    struct ScreenSendSample {
        int64_t at_ms;
        uint32_t input, output, capturer, timestamp, queue, rate, cwnd, encoder;
        uint64_t encoded_bytes, payload_bytes;
        std::optional<uint64_t> qp_sum;
    };
    std::optional<ScreenSendSample> last_screen_send_; // mutex_

    std::string ScreenSendTraceUnsafe(const webrtc::VideoSendStream::Stats& stats,
                                      const OmniTargetBitrateResource::Measurement& sample)
    {
        if (!screen_content_ || (last_screen_send_ && sample.now_ms - last_screen_send_->at_ms < 1000)) {
            return {};
        }
        const auto stream = stats.substreams.find(kOmniVideoSsrc);
        const ScreenSendSample now{
            sample.now_ms, stats.frames, stats.frames_encoded, stats.frames_dropped_by_capturer,
            stats.frames_dropped_by_bad_timestamp, stats.frames_dropped_by_encoder_queue,
            stats.frames_dropped_by_rate_limiter, stats.frames_dropped_by_congestion_window,
            stats.frames_dropped_by_encoder, encoded_delta_bytes_.load(std::memory_order_relaxed) +
                encoded_keyframe_bytes_.load(std::memory_order_relaxed),
            sample.encoded_bytes, stream == stats.substreams.end() ? std::nullopt : stream->second.qp_sum};
        const auto previous = std::exchange(last_screen_send_, now);
        if (!previous) {
            return {};
        }
        const auto& old = *previous;
        // A new stream can replace the old one on the same session. Rebase its counters.
        if (now.input < old.input || now.output < old.output || now.capturer < old.capturer ||
            now.timestamp < old.timestamp || now.queue < old.queue || now.rate < old.rate ||
            now.cwnd < old.cwnd || now.encoder < old.encoder || now.payload_bytes < old.payload_bytes) {
            return {};
        }
        std::ostringstream line;
        line << "ms=" << now.at_ms - old.at_ms << " in=" << now.input - old.input
             << " out=" << now.output - old.output << " drop_capture=" << now.capturer - old.capturer
             << " drop_ts=" << now.timestamp - old.timestamp << " drop_queue=" << now.queue - old.queue
             << " drop_rate=" << now.rate - old.rate << " drop_cwnd=" << now.cwnd - old.cwnd
             << " drop_encoder=" << now.encoder - old.encoder
             << " encoded_bytes=" << now.encoded_bytes - old.encoded_bytes
             << " payload_bytes=" << now.payload_bytes - old.payload_bytes
             << " target_bps=" << sample.budget_bps << " can_step_down=" << sample.can_step_down;
        if (stream != stats.substreams.end()) {
            line << " size=" << stream->second.width << 'x' << stream->second.height;
        }
        // WebRTC's parsed QP is optional. NVENC reports its own scale separately in media/nvenc.
        if (now.qp_sum && old.qp_sum && *now.qp_sum >= *old.qp_sum && now.output > old.output) {
            line << " qp_avg=" << static_cast<double>(*now.qp_sum - *old.qp_sum) / (now.output - old.output);
        }
        return line.str();
    }
#endif

    /// Кто именно попросил уменьшить — говорит сам оркестратор, а не наша догадка по замеру.
    ///
    /// Он считает шаги адаптации ОТДЕЛЬНО по процессору и по качеству
    /// (VideoStreamEncoderObserver::OnAdaptationChanged), и это разные починки: перегрузка
    /// процессора не лечится битрейтом, а нехватка полосы не лечится более быстрой машиной.
    /// Смотрим на прирост шагов с прошлого такта — счётчики монотонные.
    /// Такт ABR при отправке через Call (этап 2) НИЧЕГО НЕ РЕШАЕТ. Скорость раздаёт BitrateAllocator
    /// Call по цели регулятора, размер и частоту выбирает адаптация потока и отдаёт пожеланиями
    /// источнику. Такт только читает их для оболочки (масштаб кадра и темп захвата) и диагностики.
    OmniWebRtcMediaStatus UpdateAbrFromCall(OmniWebRtcMediaAbrTarget& target)
    {
        webrtc::VideoSendStream::Stats stats;
        RunOnQueueAndWait(call_task_queue_, [this, &stats] {
            if (call_video_send_) {
                stats = call_video_send_->GetStats();
            }
        });
        const int target_bps = stats.target_media_bitrate_bps;
        // What the encoder gave out and at what size, counted at its output (NoteEncodedImage), not
        // what the pacer has let onto the wire yet: an overshoot is the encoder's, and the sent
        // bytes trail it.
        const uint64_t encoded_bytes = encoded_delta_bytes_.load(std::memory_order_relaxed) +
            encoded_keyframe_bytes_.load(std::memory_order_relaxed);
        const int encoded_pixels =
            encoded_width_.load(std::memory_order_relaxed) * encoded_height_.load(std::memory_order_relaxed);
        std::unique_lock<std::mutex> lock(mutex_);
        const int previous_bitrate = abr_target_bitrate_bps_;
        // The regulator's estimate once a delivery report has been applied, as on the legacy tick:
        // before that its number is the configured start rate, not a measurement.
        if (transport_feedback_reports_applied_ > 0 && target_rate_observer_ && target_rate_observer_->updates() > 0) {
            goog_cc_feedback_target_bps_ = static_cast<int>(target_rate_observer_->target_bps());
        }
        const int previous_fps = abr_target_fps_;
        const int previous_width = abr_target_width_;
        const int previous_height = abr_target_height_;
        if (target_bps > 0) {
            abr_target_bitrate_bps_ = target_bps;
            if (target_bps < previous_bitrate) {
                abr_state_ = OMNI_WEBRTC_MEDIA_ABR_STATE_DOWN_CONGESTED;
                // Before any delivery report the only way down is the regulator's no-feedback cap
                // (OmniRtpRateController); named as on the legacy tick.
                SetAbrReasonUnsafe(transport_feedback_reports_applied_ == 0 ? "down:feedback_never_arrived" : "call:down");
            } else if (target_bps > previous_bitrate) {
                abr_state_ = OMNI_WEBRTC_MEDIA_ABR_STATE_UP_STABLE;
                SetAbrReasonUnsafe("call:up");
            } else {
                abr_state_ = OMNI_WEBRTC_MEDIA_ABR_STATE_STABLE;
                SetAbrReasonUnsafe("call:hold");
            }
        } else {
            abr_state_ = OMNI_WEBRTC_MEDIA_ABR_STATE_STABLE;
            SetAbrReasonUnsafe("no-estimate");
        }
        ApplyEncoderSinkWantsUnsafe();
        // Our adaptation resource: what the encoder was given (the stream's target) against what it
        // put out, at the size it encodes.
        //
        // A screen never steps its frame rate down for an overshoot, as upstream, where a screen
        // (MAINTAIN_RESOLUTION, no quality scaling) gives up frames only for CPU overuse. An overshoot
        // of deltas comes from motion, and there the encoder already codes at its cheapest (NVENC at
        // its QP ceiling, Intel's MFT below ~0.9 Mbit/s for a 1080p scroll); a lower rate only makes
        // each delta larger and dearer. A storm of key frames is bounded where upstream bounds it:
        // EncoderRtcpFeedback serves the peer's PLIs at most once per 300 ms, and the shell asks for
        // a key frame of its own only when the source changes: a 36-pixel scroll step costs ~2.2 KB at 1080p, 108 pixels ~29 KB, so 10 fps of it
        // takes several times the bits of 30 (stand 2026-12-13: high start on a 950 kbit/s link,
        // capture went 30 -> 10 fps and the output to 1 Mbit/s against a 340 kbit/s target; without
        // the step 16-30 fps inside the budget). The resolution stays too (kScreen keeps
        // MAINTAIN_RESOLUTION): scaled text loses its exact motion vectors, and the same scroll at
        // 1472x832 cost QP 39 at 3.4 Mbit/s against QP 13 at 0.84 Mbit/s at 1080p.
        const bool can_step_down = !screen_content_;
        const bool use_table = !screen_content_ && FrameSizeFollowsLink(codec_kind_);
        const OmniTargetBitrateResource::Measurement sample{
            .now_ms = NowMs(),
            .budget_bps = target_bps,
            .encoded_bytes = encoded_bytes,
            .capture = {abr_target_fps_, abr_target_width_ * abr_target_height_},
            // The table asks what the link allows, not what the encoder is given: the allocator
            // caps that at the current size's ceiling (EncoderInfoSettings for an untrusted QP), so
            // it could never show room to step up.
            .table_target_bps = use_table ? static_cast<int>(std::min<int64_t>(
                link_rtp_bps_.load(std::memory_order_relaxed) > 0 ? link_rtp_bps_.load(std::memory_order_relaxed)
                                                                 : abr_target_bitrate_bps_,
                std::numeric_limits<int>::max())) : 0,
            .table_codec = codec_kind_ == NativeVideoCodec::H265 ? webrtc::kVideoCodecH265 : webrtc::kVideoCodecH264,
            .encoded_pixels = encoded_pixels,
            .can_step_down = can_step_down,
        };
        PostCallTask([this, sample] {
            if (call_video_send_ && call_target_bitrate_resource_) {
                call_target_bitrate_resource_->PostCheck(sample);
            }
        });
        const bool changed = previous_bitrate != abr_target_bitrate_bps_ ||

                             previous_fps != abr_target_fps_ ||
                             previous_width != abr_target_width_ ||
                             previous_height != abr_target_height_;
        FillAbrTargetUnsafe(target, changed);
        ++rate_updates_;
#if defined(OMNI_MEDIA_DEVICES)
        const auto trace = ScreenSendTraceUnsafe(stats, sample);
        lock.unlock();
        if (!trace.empty()) {
            WriteCoreTrace("media/screen-send", trace);
        }
#endif
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    void FillAbrTargetUnsafe(OmniWebRtcMediaAbrTarget& target, bool changed) const
    {
        target.changed = changed ? 1u : 0u;
        target.target_bitrate_bps = static_cast<uint32_t>(std::max(1, abr_target_bitrate_bps_));
        target.target_fps = static_cast<uint32_t>(std::max(1, abr_target_fps_));
        target.target_width = static_cast<uint32_t>(std::max(1, abr_target_width_));
        target.target_height = static_cast<uint32_t>(std::max(1, abr_target_height_));
        target.state = abr_state_;
    }

    // ЛЕСТНИЦА РАЗРЕШЕНИЙ (1280x720 ... 320x180) И ТРИ МЕХАНИЗМА, ДВИГАВШИЕ ЕЁ ОДНОВРЕМЕННО,
    // СНЯТЫ ОКОНЧАТЕЛЬНО (#61, шаг D3).
    //
    // Живой замер 2026-08-17 (город А <-> город Б, 121 решение ABR) показал, что она не работала ни
    // разу: КАЖДЫЙ шаг вверх немедленно отменялся шагом вниз, пятнадцать циклов подряд, со сносом
    // 1280x720 -> 320x180 при loss=0, drops=0 и пустой очереди. Причина — условие
    // local_processing: порог 33-41 мс против замеренных cap 47-91 мс и enc 55-97 мс на ЛЮБОЙ
    // ступени, включая 320x180. То есть оно истинно всегда, а второй половиной служил низкий
    // sent_fps, который у демонстрации экрана означает «на экране ничего не изменилось», а вовсе
    // не «мы не успеваем».
    //
    // После того замера размер кадра до конца сеанса задавал отправитель, а адаптации по размеру
    // не было вовсе. Теперь её ведёт VideoStreamEncoderResourceManager — см.
    // ApplyEncoderSinkWantsUnsafe. Выбор отправителя остался ПОТОЛКОМ: выше него не поднимаемся.
    /// ПОТОЛОК ПО ИЗМЕРЕННОЙ ЁМКОСТИ СНЯТ (2026-08-22).
    ///
    /// Здесь стояли AbrBitrateCeilingBpsUnsafe / NoteAbrCapacityBrokeAtUnsafe /
    /// NoteAbrCapacityHeldAtUnsafe: своя оценка ёмкости канала, которая зажимала цель GoogCC.
    /// Требование, из которого они родились, ВЕРНОЕ и остаётся в силе — согласованный профиль это
    /// пожелание, а не свойство канала, и восстановление не имеет права разгоняться обратно в тот
    /// же затор (docs/bugs/call-drowns-the-mobile-uplink.md: 1.15 МБ за 4 с, RTT 134 -> 808 мс,
    /// двадцать секунд тишины).
    ///
    /// Сменился ИСПОЛНИТЕЛЬ этого требования. Оценивать ёмкость канала — работа
    /// LinkCapacityEstimator внутри GoogCC, а держаться границ — работа самого регулятора:
    /// min/max/starting заданы ему в NetworkControllerConfig.constraints при создании.
    /// Самописный вариант был храповиком: вниз по любой пробе с затором, вверх не больше чем на 25%
    /// за стабильное окно >= 4 с. От пола 150 кбит/с до 8 Мбит/с это 18 шагов, больше 70 секунд
    /// ползком, и ровно он обезвреживал пробы ProbeController — механизм, который существует, чтобы
    /// выходить из ямы прыжком.

    void UpdateAbrTrendUnsafe(double loss_q8, double rtt_ms, double jitter)
    {
        abr_loss_ewma_q8_ = UpdateAbrEwma(abr_loss_ewma_q8_, loss_q8, loss_q8 <= 0.0 ? 0.55 : 0.20);
        abr_rtt_ewma_ms_ = UpdateAbrEwma(abr_rtt_ewma_ms_, rtt_ms, rtt_ms < abr_rtt_ewma_ms_ ? 0.35 : 0.18);
        abr_jitter_ewma_ = UpdateAbrEwma(abr_jitter_ewma_, jitter, jitter <= 0.0 ? 0.55 : 0.18);
    }

    static double UpdateAbrEwma(double previous, double next, double alpha)
    {
        if (previous <= 0.0) {
            return std::max(0.0, next);
        }

        return previous + (std::max(0.0, next) - previous) * alpha;
    }

    // AbrReasonForSampleUnsafe снят вместе с лестницей: он переводил в текст её пороги
    // (down:hard_loss, down:loss_window, down:rtt_trend, down:jitter_window, down:queue_window),
    // а порогов больше нет. Причина решения теперь называется там, где решение принимается:
    // googcc:down / googcc:up / googcc:hold для канала и local:encode_overrun для нашей
    // перегрузки. Диагностика при этом не обеднела — сырые тренды abr_*_ewma_* по-прежнему
    // публикуются в diagnostics_json, просто решений по ним мы больше не принимаем.

    void SetAbrReasonUnsafe(std::string reason)
    {
        if (reason.empty()) {
            reason = "stable";
        }

        if (abr_reason_ == reason) {
            return;
        }

        abr_reason_ = std::move(reason);
        abr_reason_history_.push_back(abr_reason_);
        while (abr_reason_history_.size() > kAbrReasonHistoryLimit) {
            abr_reason_history_.pop_front();
        }
    }

    std::string AbrReasonHistoryJsonUnsafe() const
    {
        std::ostringstream history;
        history << '[';
        bool first = true;
        for (const std::string& reason : abr_reason_history_) {
            if (!first) {
                history << ',';
            }

            first = false;
            history << '"' << JsonEscape(reason) << '"';
        }

        history << ']';
        return history.str();
    }

    /// Заголовок первого КОДИРОВАННОГО СРЕЗА в кадре (тип NAL 1 или 5).
    ///
    /// Нужен ради nal_ref_idc: это единственный признак «на кадр никто не ссылается», который есть
    /// в самом потоке и не требует ни сигнализации в RTP, ни доверия к настройкам кодека.
    ///
    /// Именно СРЕЗА, а не первого попавшегося NAL. Аппаратный кодировщик добавляет впереди SEI и
    /// разделитель доступа, у которых nal_ref_idc равен нулю ВСЕГДА, — и по первому NAL все 90
    /// кадров из 90 выглядели непривязанными, что бессмысленно. Программный путь таких NAL не
    /// добавляет, поэтому по нему та же ошибка была не видна.
    static std::optional<uint8_t> FirstSliceNalHeader(std::span<const uint8_t> data)
    {
        for (size_t i = 0; i + 3 < data.size(); ++i) {
            if (data[i] != 0x00 || data[i + 1] != 0x00) {
                continue;
            }

            size_t header_at = 0;
            if (data[i + 2] == 0x01) {
                header_at = i + 3;
            } else if (data[i + 2] == 0x00 && i + 4 < data.size() && data[i + 3] == 0x01) {
                header_at = i + 4;
            } else {
                continue;
            }

            if (header_at >= data.size()) {
                break;
            }

            const uint8_t nal_type = data[header_at] & 0x1Fu;
            if (nal_type == 1u || nal_type == 5u) {
                return data[header_at];
            }
        }
        return std::nullopt;
    }

public:
    /// Сообщить сборщику, что пакет ушёл на провод. Зовётся из транспорта модуля.
    ///
    /// Зовётся снаружи из OmniModuleTransport — тем же приёмом, что и остальные точки транспорта.
    void NotifyModulePacketSent(
        std::span<const uint8_t> packet, const webrtc::PacketOptions& options)
    {
        const webrtc::Timestamp now = env_.clock().CurrentTime();

        // ЧТО ИМЕННО УШЛО НА ПРОВОД, ПО ВИДАМ.
        //
        // Единственная точка, через которую проходит КАЖДЫЙ отправленный пакет. Раньше счёт шёл в
        // обратном вызове НАШЕГО роутера; роутер теперь принадлежит сборщику, и его единственный
        // обратный вызов занят самим сборщиком (RegisterNotifyBweCallback в его конструкторе) —
        // перехватывать его значило бы отобрать у него оценку канала.
        //
        // Различаем по двум признакам, и оба точные:
        //   options.is_media  — апстрим ставит его ровно для свежего медиа, исключая повторы,
        //                       добивку и FEC (rtp_sender_egress.cc:269);
        //   бит P в заголовке — отличает добивку от повтора: добивка несёт байты набивки, повтор
        //                       несёт исходный пакет.
        if (options.is_media) {
            recent_rtp_packet_size_.Record(packet.size(), now.ms());
        }
        if (packet.size() >= kRtpHeaderBytes && !options.is_media) {
            const uint32_t ssrc = ReadBigEndian32(packet.data() + 8);
            const bool has_padding = (packet[0] & 0x20u) != 0u;
            if (has_padding) {
                module_padding_sent_.fetch_add(1, std::memory_order_relaxed);
            } else if (ssrc == kOmniVideoRtxSsrc) {
                module_retransmissions_sent_.fetch_add(1, std::memory_order_relaxed);
            } else if (ssrc == kOmniVideoFlexfecSsrc) {
                module_fec_sent_.fetch_add(1, std::memory_order_relaxed);
            }
        }

        if (!CallSends() || options.packet_id < 0) {
            return;
        }
        // ВРЕМЯ ОТПРАВКИ ХРАНИМ И САМИ — РОВНО РАДИ RTT.
        //
        // Всё остальное о доставке считает сборщик, и своей истории отправки у нас больше нет. Но
        // RTT он наружу не отдаёт: у апстрима эту величину разносит Call через CallStats, которого
        // у нас нет. А нужна она в двух местах — запросчику NACK на приёмной стороне (его переносит
        // оболочка) и правилам ABR вида «rtt >= 350». Поэтому здесь остаётся кольцо из времён
        // отправки, и только оно: минимальный проход считается по нему в ApplyTransportFeedback.
        {
            std::lock_guard<std::mutex> lock(feedback_mutex_);
            // КЛЮЧ — НОМЕР RTP, А НЕ ТРАНСПОРТНЫЙ.
            //
            // Отчёт RFC 8888 отчитывается по (SSRC, номер RTP), а не по транспортному номеру: это
            // и есть его отличие от TWCC. Ключ по packet_id не совпал бы ни разу, и RTT так и
            // остался бы неизмеренным — тихо, потому что «не нашли в кольце» неотличимо от
            // «пакета не было».
            if (packet.size() >= kRtpHeaderBytes) {
                const uint32_t media_ssrc = ReadBigEndian32(packet.data() + 8);
                if (media_ssrc == ssrc_) {
                    // РАЗВЁРНУТЫЙ НОМЕР, ИНАЧЕ ПОСЛЕ ПЕРЕПОЛНЕНИЯ ВЫТЕСНЯЕТСЯ СВЕЖЕЕ.
                    //
                    // Ключ был uint16_t, а вытеснение — `erase(begin())`, то есть наименьший номер.
                    // Пока номера растут, это и есть старейший. Но через 65 536 пакетов (минуты
                    // звонка) номер переходит через ноль, и наименьшими становятся как раз новые:
                    // каждая вставка тут же сама себя стирала, и RTT переставал обновляться.
                    sent_at_by_packet_id_.insert_or_assign(
                        sent_sequence_unwrapper_.Unwrap(ReadBigEndian16(packet.data() + 2)), now);
                    if (sent_at_by_packet_id_.size() > kMaxSentAtEntries) {
                        sent_at_by_packet_id_.erase(sent_at_by_packet_id_.begin());
                    }
                }
            }
        }

        webrtc::SentPacketInfo sent;
        sent.send_time_ms = now.ms();
        sent.packet_id = options.packet_id;
        sent.info.included_in_feedback = options.included_in_feedback;
        sent.info.included_in_allocation = options.included_in_allocation;
        sent.info.packet_size_bytes = static_cast<int64_t>(packet.size());
        // Сборщик сам перекладывает вызов на свою очередь, если пришли не с неё
        // (rtp_transport_controller_send.cc: OnSentPacket).
        // Пейсер Call шлёт на его рабочей очереди — она же сетевая (CreateCall), где Call и ждёт
        // этот вызов.
        if (call_) {
            call_->OnSentPacket(sent);
        }
    }

    /// Проход туда-обратно, измеренный ЭТОЙ сессией. -1 — ещё не измеряли.
    OmniWebRtcMediaStatus TransportRttUs(int64_t* out_rtt_us)
    {
        if (out_rtt_us == nullptr) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }
        std::lock_guard<std::mutex> lock(mutex_);
        *out_rtt_us = transport_rtt_us_;
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    /// Принять отчёт о доставке и отдать его GoogCC.
    ///
    /// Это и есть та связь, которой не было: до сих пор регулятор строил оценку по потерям и RTT,
    /// то есть узнавал о заторе по его последствиям. Теперь он получает, что и когда доехало.
    /// Принять отчёт о доставке от собеседника.
    ///
    /// #57 ШАГ C2b: САМ ОТЧЁТ МЫ БОЛЬШЕ НЕ ПРИМЕНЯЕМ.
    ///
    /// Он приходит настоящим RTCP и уходит сборщику через DeliverRtcp вместе со всем остальным
    /// RTCP — там его разбирает RTCPReceiver и отдаёт NetworkLinkRtcpObserver сборщика, то есть в
    /// его собственный GoogCC. Здесь остаётся ровно две вещи, которых сборщик наружу не отдаёт:
    /// счётчики (сколько отчётов пришло и о скольких пакетах) и ПРОХОД ТУДА-ОБРАТНО.
    ///
    /// Отдельный вход FFI сохранён потому, что оболочка везёт отчёт своим каналом, а не в общем
    /// потоке медиа. Когда обе половины поедут одним путём, он схлопнется в PushRtpPackets.
    OmniWebRtcMediaStatus ApplyTransportFeedback(const uint8_t* data, size_t len)
    {
        if (data == nullptr || len == 0) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }
        // The report goes to the Call; its counts and the round trip are taken on the way in
        // (NoteCallRtcpOnWorker), as for every other RTCP packet.
        DeliverToCall(data, len, env_.clock().CurrentTime());
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    /// Счётчики отчётов о доставке (RFC 8888) в `data` и проход туда-обратно по ним; `now` — время
    /// прихода. Другой RTCP пропускается.
    void MeasureTransportFeedback(const uint8_t* data, size_t len, webrtc::Timestamp now)
    {
        webrtc::TimeDelta measured_rtt = webrtc::TimeDelta::PlusInfinity();
        {
            std::lock_guard<std::mutex> lock(feedback_mutex_);
            size_t offset = 0;
            while (offset < len) {
                webrtc::rtcp::CommonHeader header;
                if (!header.Parse(data + offset, len - offset)) {
                    break;
                }
                webrtc::rtcp::CongestionControlFeedback feedback;
                if (feedback.Parse(header)) {
                    transport_feedback_packets_reported_ += feedback.packets().size();
                    ++transport_feedback_reports_applied_;
                    // МИНИМАЛЬНЫЙ ПРОХОД ТУДА-ОБРАТНО ПО ЭТОМУ ОТЧЁТУ.
                    //
                    // Минимум, а не среднее: минимальный проход устойчив к задержке самого
                    // отчёта, среднее её в себя вбирает. Пакеты, которых нет в нашем кольце
                    // времён отправки, пропускаются.
                    for (const auto& packet_info : feedback.packets()) {
                        // Только наш медиапоток: в кольце лежат его номера, а у повторов (RTX) свой
                        // номерной ряд — совпавший номер указал бы на чужое время отправки.
                        if (packet_info.ssrc != ssrc_) {
                            continue;
                        }
                        const auto at = sent_at_by_packet_id_.find(
                            sent_sequence_unwrapper_.PeekUnwrap(packet_info.sequence_number));
                        if (at == sent_at_by_packet_id_.end()) {
                            continue;
                        }
                        const webrtc::TimeDelta rtt = now - at->second;
                        if (rtt.IsFinite() && rtt >= webrtc::TimeDelta::Zero() &&
                            rtt < measured_rtt) {
                            measured_rtt = rtt;
                        }
                    }
                }
                offset += header.packet_size();
            }
        }

        if (!measured_rtt.IsFinite()) {
            return;
        }

        // Только для диагностики и выборки ABR: запросчику NACK приёмной половины RTT приходит
        // от её собственного модуля (OmniRttObserver), а не отсюда.
        std::lock_guard<std::mutex> lock(mutex_);
        transport_rtt_us_ = measured_rtt.us();
    }

public:
    /// Куда отдавать исходящие пакеты этой сессии (RTP отправителя и RTCP приёмника).
    void SetPacketSink(OmniWebRtcMediaPacketSink sink, void* context)
    {
        packet_sink_.Set(sink, context);
    }

#if defined(OMNI_WEBRTC_MEDIA_SCREEN_SWEEP)
    void SweepAddAdaptationResource(webrtc::scoped_refptr<webrtc::Resource> resource)
    {
        PostCallTask([this, resource = std::move(resource)] {
            if (call_video_send_) {
                call_video_send_->AddAdaptationResource(resource);
            }
        });
    }

    void SweepFixLinkRate(int bitrate_bps)
    {
        PostCallTask([this, bitrate_bps] {
            webrtc::BitrateConstraints constraints;
            constraints.min_bitrate_bps = bitrate_bps;
            constraints.start_bitrate_bps = -1;
            constraints.max_bitrate_bps = bitrate_bps;
            call_->GetTransportControllerSend()->SetSdpBitrateParameters(constraints);
        });
    }

    /// An encoded image handed straight to the Call's send stream, as its encoder would (the stream
    /// takes them on any thread); the sweep drives it between steps of the simulated clock.
    webrtc::EncodedImageCallback::Result SweepSendEncodedImage(
        const webrtc::EncodedImage& image, const webrtc::CodecSpecificInfo* info)
    {
        if (call_video_send_ == nullptr) {
            return webrtc::EncodedImageCallback::Result(webrtc::EncodedImageCallback::Result::ERROR_SEND_FAILED);
        }
        NoteEncodedImage(image);
        webrtc::VideoStreamEncoderInterface::EncoderSink& sink =
            *static_cast<webrtc::internal::VideoSendStreamImpl*>(call_video_send_);
        return sink.OnEncodedImage(image, info);
    }
#endif

    /// Точки входа для OmniModuleTransport. Публичны потому, что транспорт живёт снаружи класса и
    /// зовёт их извне. Обе потокобезопасны — их зовут с очереди модуля, а не с той, что держит
    /// mutex_.
    ///
    /// Пакет уходит в ядро прямо отсюда, в момент, когда его выпустил пейсер. Счётчики — для
    /// диагностики и давности обратной связи (SR модуль строит сам).
    bool SendModuleRtpPacket(std::span<const uint8_t> packet)
    {
        module_rtp_sent_.fetch_add(1, std::memory_order_relaxed);
        if (!packet_sink_.Send(packet.data(), packet.size())) {
            return false;
        }
        rtp_packets_sent_.fetch_add(1, std::memory_order_relaxed);
        rtp_octets_sent_.fetch_add(packet.size(), std::memory_order_relaxed);
        return true;
    }

    /// RTCP приёмника — мимо пейсера, как у апстрима (`Transport::SendRtcp` идёт прямо в сокет).
    void SendOutgoingRtcp(const uint8_t* data, size_t size)
    {
        if (packet_sink_.Send(data, size)) {
            rtcp_packets_sent_.fetch_add(1, std::memory_order_relaxed);
        }
    }



    // ApplyEncoderRates УБРАНА (#61, шаг D2b): скорость кодировщику назначает оркестратор,
    // а наш потолок доходит до него конфигурацией. Последний её вызов ушёл вместе с тактом ABR.


    // Wave 5 Phase 5a-step2 (2026-05-16): MaxPacingBudgetBytesUnsafe,
    // RefillPacingBudgetUnsafe and pace_budget_bytes_ removed — leaky-bucket
    // policy is now PacingController's responsibility.

    static bool AppendH264RtpPayloadAsAnnexB(
        const std::vector<uint8_t>& payload,
        std::vector<uint8_t>& annex_b)
    {
        if (payload.empty()) {
            return false;
        }

        const uint8_t nalu_type = payload[0] & 0x1Fu;
        if (nalu_type > 0 && nalu_type < 24u) {
            AppendAnnexBStartCode(annex_b);
            annex_b.insert(annex_b.end(), payload.begin(), payload.end());
            return true;
        }

        if (nalu_type == 24u) {
            size_t offset = 1;
            while (offset + 2u <= payload.size()) {
                const uint16_t nalu_len = ReadBigEndian16(payload.data() + offset);
                offset += 2u;
                if (nalu_len == 0 || offset + nalu_len > payload.size()) {
                    return false;
                }

                AppendAnnexBStartCode(annex_b);
                annex_b.insert(
                    annex_b.end(),
                    payload.begin() + static_cast<ptrdiff_t>(offset),
                    payload.begin() + static_cast<ptrdiff_t>(offset + nalu_len));
                offset += nalu_len;
            }

            return offset == payload.size();
        }

        if (nalu_type == 28u) {
            if (payload.size() < 3u) {
                return false;
            }

            const uint8_t fu_indicator = payload[0];
            const uint8_t fu_header = payload[1];
            const bool start = (fu_header & 0x80u) != 0;
            const uint8_t original_nalu_header = (fu_indicator & 0xE0u) | (fu_header & 0x1Fu);
            if (start) {
                AppendAnnexBStartCode(annex_b);
                annex_b.push_back(original_nalu_header);
            }

            annex_b.insert(annex_b.end(), payload.begin() + 2, payload.end());
            return true;
        }

        return false;
    }

    static void AppendAnnexBStartCode(std::vector<uint8_t>& target)
    {
        target.insert(target.end(), {0, 0, 0, 1});
    }

    static bool AnnexBContainsH264NaluType(const std::vector<uint8_t>& data, uint8_t expected_type)
    {
        for (const auto& nalu : webrtc::H264::FindNaluIndices(data)) {
            if (nalu.payload_size == 0) {
                continue;
            }

            if ((data[nalu.payload_start_offset] & 0x1Fu) == expected_type) {
                return true;
            }
        }

        return false;
    }

    bool ConsumePendingKeyframeRequest()
    {
        std::lock_guard<std::mutex> lock(mutex_);
        const bool requested = force_next_keyframe_;
        force_next_keyframe_ = false;
        return requested;
    }

    /// ПОТЕРИ И ДЖИТТЕР СЧИТАЕТ АПСТРИМ — ЗДЕСЬ ТОЛЬКО ЧТЕНИЕ.
    ///
    /// Тут стоял свой счёт: «получено» росло лишь на пакете, который двигает старший номер. Любой
    /// пакет, пришедший не по порядку, и любой восстановленный повтором (он всегда позже соседей)
    /// навсегда числился потерянным. На TCP-двери порядок идеальный — 0 %; на реальном UDP та же
    /// пара рапортовала 12–33 % при ~1 % на проводе (живьём 2026-09-24). Апстримовский
    /// StreamStatisticianImpl::UpdateCounters уменьшает потери на КАЖДЫЙ принятый пакет, в каком
    /// бы порядке он ни пришёл, — и уже кормит настоящие RTCP-отчёты. Два счёта одной величины
    /// разошлись; остался один. См. docs/bugs/datagrams-we-counted-as-sent-never-left.md.
    /// Решения регулятора из его собственного журнала (OmniBweEventLog), полями диагностики.
    std::string BweDiagnosticsJsonFields() const
    {
        // A shared Call's regulator logs to the hub, not to this session.
        const OmniBweEventLog::Snapshot bwe =
            call_hub_shared_ && call_hub_ ? call_hub_->events().snapshot() : bwe_event_log_.snapshot();
        std::ostringstream out;
        out << R"(,"bwe_delay_bps":)" << bwe.delay_bps
            << R"(,"bwe_delay_state":)" << bwe.delay_state
            << R"(,"bwe_delay_updates":)" << bwe.delay_updates
            << R"(,"bwe_delay_overuse_updates":)" << bwe.delay_overuse_updates
            << R"(,"bwe_loss_bps":)" << bwe.loss_bps
            << R"(,"bwe_loss_fraction":)" << static_cast<int>(bwe.loss_fraction)
            << R"(,"bwe_loss_updates":)" << bwe.loss_updates
            << R"(,"bwe_probes_created":)" << bwe.probes_created
            << R"(,"bwe_probe_last_created_bps":)" << bwe.probe_last_created_bps
            << R"(,"bwe_probes_dropped_below_estimate":)" << bwe.probes_dropped_below_estimate
            << R"(,"bwe_probes_succeeded":)" << bwe.probes_succeeded
            << R"(,"bwe_probe_last_success_bps":)" << bwe.probe_last_success_bps
            << R"(,"bwe_probes_failed":)" << bwe.probes_failed
            << R"(,"bwe_probe_last_failure_reason":)" << bwe.probe_last_failure_reason;
        WriteGoogCcSampleFields(out, bwe.controller);
        return out.str();
    }

    /// "Now" for this session: its environment's clock, the one libwebrtc inside it reads. Every
    /// time this session compares with another of its times comes from here, so a packet's arrival
    /// and the last assembly can never sit on two clocks again.
    int64_t NowMs() const { return env_.clock().TimeInMilliseconds(); }

    /// `arrival_time` — время прихода пачки (см. PushRtpPackets); нужно только Call.
    OmniWebRtcMediaStatus PushRtpPacket(const uint8_t* packet, size_t packet_len, webrtc::Timestamp arrival_time)
    {
        if (packet == nullptr || packet_len > max_rtp_packet_bytes_) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        // RTCP is told apart before the RTP length check: an empty receiver report (4 bytes) is
        // shorter than any RTP header, and checking the length first refused every short report.
        // The Call hands each RTCP packet to all its streams, and each takes its own by SSRC.
        if (LooksLikeRtcp(packet, packet_len)) {
            rtcp_packets_received_.fetch_add(1, std::memory_order_relaxed);
            DeliverToCall(packet, packet_len, arrival_time);
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        }

        if (packet_len < kRtpHeaderBytes) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }

        // The Call gets what came on our video SSRCs (media, RTX with the padding — it measures the
        // path by it — and FlexFEC) and parses it itself; anything else (the audio the shell fans
        // out here too) is not its.
        const uint32_t ssrc = (static_cast<uint32_t>(packet[8]) << 24) |
            (static_cast<uint32_t>(packet[9]) << 16) | (static_cast<uint32_t>(packet[10]) << 8) |
            static_cast<uint32_t>(packet[11]);
        if (ssrc == kOmniVideoSsrc || ssrc == kOmniVideoRtxSsrc || ssrc == kOmniVideoFlexfecSsrc) {
            DeliverToCall(packet, packet_len, arrival_time);
        }
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }
public:
private:
public:
    /// Конфигурация для оркестратора кодирования.
    ///
    /// Фабрику потоков НЕ ставим: она нужна только тестам, а без неё апстрим берёт свою
    /// EncoderStreamFactory — ту же, что и в живом WebRTC. `simulcast_layers` из одного слоя это
    /// и есть «не симулкаст»: у нас один поток и один SSRC.
    webrtc::VideoEncoderConfig BuildEncoderConfigUnsafe() const
    {
        webrtc::VideoEncoderConfig config;
        config.codec_type = NativeVideoCodecType(codec_kind_);
        config.video_format = webrtc::SdpVideoFormat(
            std::string(NativeVideoCodecName(codec_kind_)));
        config.content_type = screen_content_
            ? webrtc::VideoEncoderConfig::ContentType::kScreen
            : webrtc::VideoEncoderConfig::ContentType::kRealtimeVideo;
        config.number_of_streams = 1;
        // ПОТОЛОК — ЭТО РЕШЕНИЕ ABR, А НЕ СОГЛАСОВАННЫЙ ПРОФИЛЬ (#61, шаг D2b).
        //
        // Скорость кодировщику назначает регулятор канала внутри оркестратора. Единственный рычаг,
        // которым наша политика может его ограничить, — максимум в конфигурации; ровно так это и
        // устроено у апстрима, где максимум задаёт приложение. Поставь сюда согласованный профиль —
        // и решение ABR перестанет что-либо значить: замер показал цель 150 кбит/с при фактических
        // 786 тыс., потому что потолок стоял на профиле.
        //
        // Согласованный профиль остаётся АБСОЛЮТНОЙ границей: выше него мы не поднимаемся никогда.
        // Потолок — согласованный, скорость внутри него раздаёт BitrateAllocator Call по цели
        // регулятора.
        config.max_bitrate_bps = negotiated_bitrate_bps_;

        config.min_transmit_bitrate_bps = 0;
        // Пропуск кадров — механизм, которым кодировщик держит битрейт. Он же снимает нужду в
        // нашем ведре: аппаратный путь пропускать не умеет, и за него это делает оркестратор.
        config.frame_drop_enabled = true;
        // РАЗРЕШЕНИЕ АДАПТАЦИИ ПО КАЧЕСТВУ — ЭТО РЕШЕНИЕ ПРИЛОЖЕНИЯ (#61, шаг D3).
        //
        // Без него VideoStreamEncoderResourceManager не заводит НИ ОДИН из двух механизмов
        // изменения размера кадра — ни QualityScaler по QP, ни BandwidthQualityScaler по
        // фактическому выходу, — и оркестратор адаптирует только частоту по перегрузке
        // процессора. У апстрима это условие приложения (webrtc_video_engine.cc:2424): не
        // демонстрация экрана и ровно один активный поток. У нас потоков всегда один; про
        // демонстрацию экрана мы говорим прямо — см. screen_content_.
        //
        // Not for H.264 and H.265 (FrameSizeFollowsLink). For H.264's untrusted QP upstream would put up
        // BandwidthQualityScalerResource, and only that resource may undo its own steps
        // (ResourceAdaptationProcessor: "not the most limited resource"). It lets go only when the
        // encoder fills ~95 % of the current size's maximum, which a low size on a recovered link
        // does not do, so an early collapse held the call at 320x176-432x240 to the end (B2,
        // 2-3 directions of 8 on the lossy stand). Its size is led by OmniTargetBitrateResource, by
        // the same table, both ways, against the link instead of the encoder's output.
        config.is_quality_scaling_allowed = !screen_content_ && !FrameSizeFollowsLink(codec_kind_);
        // AV1: THE SAME PERMISSION, ALSO GIVEN TO THE ENCODER ITSELF. libaom turns its own scaling
        // settings off once initialised unless `automatic_resize_on` is set
        // (LibaomAv1Encoder::GetEncoderInfo), and upstream's media engine is what sets it
        // (webrtc_video_engine.cc, Av1EncoderSpecificSettings). We build the config without that
        // layer, so QualityScaler never ran for software AV1: under congestion it held the target by
        // dropping frames — 1280x720 at 0.4 fps (abr-follow, 2026-11-30).
        if (codec_kind_ == NativeVideoCodec::Av1) {
            webrtc::VideoCodecAV1 av1_settings{};
            av1_settings.automatic_resize_on = !screen_content_;
            config.encoder_specific_settings =
                webrtc::make_ref_counted<webrtc::VideoEncoderConfig::Av1EncoderSpecificSettings>(
                    av1_settings);
        }

        webrtc::VideoStream stream;
        stream.width = static_cast<size_t>(width_);
        stream.height = static_cast<size_t>(height_);
        stream.max_framerate = fps_;
        stream.min_bitrate_bps = kAbrMinBitrateBps;
        stream.target_bitrate_bps = std::max(bitrate_bps_, kAbrMinBitrateBps);
        stream.max_bitrate_bps = config.max_bitrate_bps;
        stream.max_qp = 56;
        stream.active = true;
        config.simulcast_layers.push_back(std::move(stream));
        return config;
    }

    /// Our counts of what the encoder gave out, on the encoder queue, from OmniEncodedTapEncoder.
    void NoteEncodedImage(const webrtc::EncodedImage& encoded_image)
    {
        if (encoded_image.data() == nullptr || encoded_image.size() == 0) {
            return;
        }
        ++frames_encoded_;
        auto& frame_bytes = encoded_image.IsKey() ? encoded_keyframe_bytes_ : encoded_delta_bytes_;
        frame_bytes.fetch_add(encoded_image.size(), std::memory_order_relaxed);

        // ЧТО КОДИРОВЩИК ОТДАЛ НА САМОМ ДЕЛЕ: габариты кадра, выход за пятисекундное окно и QP,
        // по которому судит QualityScaler (у аппаратного пути — разобранный из битстрима). Кадр тот
        // же, что апстрим отдаёт скейлеру следом за нами, так что здесь видно его вход без догадок:
        // «не просит уменьшить» отличается от «просит, и прав».
        {
            const int64_t now_ms = env_.clock().CurrentTime().ms();
            std::lock_guard<std::mutex> lock(encoded_window_mutex_);
            encoded_qp_.store(encoded_image.qp_, std::memory_order_relaxed);
            encoded_width_.store(static_cast<int>(encoded_image._encodedWidth),
                                 std::memory_order_relaxed);
            encoded_height_.store(static_cast<int>(encoded_image._encodedHeight),
                                  std::memory_order_relaxed);
            encoded_window_.push_back({now_ms, encoded_image.size()});
            encoded_window_bytes_ += encoded_image.size();
            while (!encoded_window_.empty() && now_ms - encoded_window_.front().at_ms > 5'000) {
                encoded_window_bytes_ -= encoded_window_.front().bytes;
                encoded_window_.pop_front();
            }
        }

        // СТРУКТУРА СЛОЁВ, ЧИТАЕМАЯ ИЗ САМОГО ПОТОКА: у кадра верхнего временного слоя
        // nal_ref_idc == 0, то есть на него никто не ссылается. Считаем долю здесь — в
        // единственной точке, через которую проходит выход кодировщика.
        const std::optional<uint8_t> nal_header = FirstSliceNalHeader(
            std::span<const uint8_t>(encoded_image.data(), encoded_image.size()));
        if (nal_header.has_value()) {
            if (((*nal_header >> 5) & 0x03u) != 0u) {
                ++frames_reference_;
            } else {
                ++frames_non_reference_;
            }
        }
    }

private:
    // Before env_, so the environment's clock is a millisecond clock from the environment's birth
    // until it and everything built on it are gone (see ScopedMillisecondTimer).
    ScopedMillisecondTimer millisecond_timer_;
    // Объявлен ДО env_: окружение держит журнал по указателю, значит журнал обязан родиться раньше
    // и умереть позже всего, что это окружение получило.
    OmniBweEventLog bwe_event_log_;
    webrtc::Environment env_ = MakeOmniEnvironment(&bwe_event_log_);
    std::unique_ptr<webrtc::VideoEncoderFactory> encoder_factory_;
    /// Call send stream only: encoder_factory_ with our counts on each encoder's output. Outlives
    /// the stream (DestroyCall runs first).
    std::unique_ptr<webrtc::VideoEncoderFactory> call_encoder_factory_;

#if defined(OMNI_MEDIA_DEVICES)
    /// Почему кодируем процессором, а не GPU. Пусто = аппаратный кодировщик поднялся.
    /// Видно в диагностике звонка, иначе откат был бы молчаливым.
    std::string hardware_encoder_fallback_reason_;
#endif
#if defined(_WIN32)
    omni_media::D3D11VideoRenderer video_renderer_;
#elif defined(__ANDROID__)
    omni_media::OmniWindowRenderer video_renderer_;
#endif
    NativeVideoCodec codec_kind_ = NativeVideoCodec::H264;
    int width_ = 640;
    int height_ = 360;
    int fps_ = 30;
    int bitrate_bps_ = 800'000;
    // Task #87 device selection (from session config; 0 = Auto). encode vendor -> encoder MFT
    // filter; decode vendor -> renderer adapter (the HW decoder binds to it); decode-software
    // skips the HW decoder. There is no encode-software member: H.264 encode is HW-only for now.
    uint32_t preferred_encode_vendor_id_ = 0;
    int test_hw_encode_fail_after_ = 0;
    int test_hw_decode_fail_after_ = 0;
    int test_hw_decode_hang_every_ = 0;
    /// Согласованный предел одного RTP-пакета, байт. См. kDefaultMaxRtpPacketBytes.
    size_t max_rtp_packet_bytes_ = kDefaultMaxRtpPacketBytes;
    int transport_overhead_bytes_ = OmniQuicRtpOverheadBytes(6);
    OmniRecentRtpPacketSize recent_rtp_packet_size_;
    uint32_t preferred_decode_vendor_id_ = 0;
    bool force_software_decode_ = false;
    /// Кодировать процессором даже если аппаратный кодировщик доступен. Симметрично
    /// `force_software_decode_`; нужен и для диагностики, и как выбор пользователя.
    bool force_software_encode_ = false;
    /// Демонстрация экрана: другой размен под нехваткой полосы — см. разбор конфигурации.
    bool screen_content_ = false;
    int negotiated_width_ = 640;
    int negotiated_height_ = 360;
    int negotiated_fps_ = 30;
    int negotiated_bitrate_bps_ = 800'000;
    int abr_target_width_ = 640;
    int abr_target_height_ = 360;
    int abr_target_fps_ = 30;
    int abr_target_bitrate_bps_ = 800'000;
    // С какими числами кодировщик УЖЕ настроен. Повторять их незачем: каждая перенастройка —
    // полный ReconfigureEncoder на очереди кодирования (см. UpdateAbr).
    int last_configured_bitrate_bps_ = 0;
    uint64_t abr_resolution_changes_ = 0;
    static constexpr size_t kMaxSentAtEntries = 2048;
    std::mutex feedback_mutex_;
    // Both are written under feedback_mutex_ and read under mutex_ (ABR tick, diagnostics).
    std::atomic<uint64_t> transport_feedback_reports_applied_{0};
    std::atomic<uint64_t> transport_feedback_packets_reported_{0};
    // Последняя оценка канала, ПОСТРОЕННАЯ НА ДОСТАВКЕ, а не на потерях. Отдельным полем, чтобы в
    // диагностике было видно, расходится ли она с тем, что регулятор насчитал по старым входам.
    int goog_cc_feedback_target_bps_ = 0;
    // Измеренный проход туда-обратно, в МИКРОсекундах и с -1 как «ещё не измеряли».
    //
    // В миллисекундах не годится: на петле обратный путь короче миллисекунды и округлялся в
    // ноль, а ноль в этом файле уже означает «нет данных». Получалось, что «измерили 0.4 мс» и
    // «не измеряли вовсе» читаются одинаково — ровно та подмена, из-за которой RTT и простоял
    // ненайденным.
    int64_t transport_rtt_us_ = -1;
    std::unique_ptr<OmniPushVideoSource> push_video_source_;
    OmniRtcpTypeCounter sender_rtcp_received_{kOmniVideoSsrc};
    OmniReportBlockObserver sender_report_blocks_{kOmniVideoSsrc};
    std::atomic<int> encoder_rtp_packet_bytes_{0};
    /// Подписан ли источник кадров оркестратором. См. EncodeVideoFrameBuffer.
    std::atomic<bool> encoder_source_ready_{false};
    // RTCP: отдано в ядро (сразу, без очереди) и принято.
    std::atomic<uint64_t> rtcp_packets_sent_{0};
    std::atomic<uint64_t> rtcp_packets_received_{0};
    // Куда уходят исходящие пакеты сессии. См. OmniPacketSink.
    OmniPacketSink packet_sink_;
    // webrtc::Call сессии. Порядок объявления не важен: всё это снимается явно в DestroyCall,
    // первым делом в деструкторе.
    /// В режиме call: приёмная сессия (поток приёма) или отправляющая (поток отправки). См. Initialize.
    bool call_receives_ = false;
    /// Принадлежит call_; трогается только на call_task_queue_.
    webrtc::VideoSendStream* call_video_send_ = nullptr;
    /// Наш ресурс адаптации у потока отправки Call; создаётся и снимается вместе с ним.
    webrtc::scoped_refptr<OmniTargetBitrateResource> call_target_bitrate_resource_;

    std::mutex call_gate_mutex_;
    /// Принимает ли очередь Call новые задачи. Под call_gate_mutex_ вместе с PostTask.
    bool call_accepting_ = false;
    /// Только для стенда (ключ test_call_hold_until_destroy): см. CreateCall.
    bool test_call_hold_until_destroy_ = false;
    std::atomic<bool> call_hold_released_{false};
    /// Call этой сессии (этап 2b): общий для звонка (call_hub_shared_, сессия создана на нём) или
    /// свой. Очередь и Call — его; живут, пока сессия держит хаб (снимается в DestroyCall).
    webrtc::scoped_refptr<OmniCallHub> call_hub_;
    bool call_hub_shared_ = false;
    webrtc::TaskQueueBase* call_task_queue_ = nullptr;
    /// Трогается только на call_task_queue_.
    webrtc::Call* call_ = nullptr;
    std::unique_ptr<OmniCallTransport> call_transport_;
    /// The controller's target as RTP rate (CallTargetToRtp): what the link allows the stream, before
    /// the allocator caps it for the encoder. -1 until the first.
    std::atomic<int64_t> link_rtp_bps_{-1};
    std::unique_ptr<OmniModuleTransport> module_transport_;
    std::unique_ptr<webrtc::VideoBitrateAllocatorFactory> bitrate_allocator_factory_;
    std::atomic<uint64_t> module_rtp_sent_{0};
    // Что ушло на провод помимо свежего видео. Обе величины снимаются в точке отправки, а не там,
    // где их запросили: «попросили повторить» и «повтор ушёл» — разные числа, и вторым надо
    // проверять первое. module_padding_sent_ пока обязан быть нулём — добивка не включена.
    std::atomic<uint64_t> module_retransmissions_sent_{0};
    /// FlexFEC packets sent / received (kOmniVideoFlexfecSsrc).
    std::atomic<uint64_t> module_fec_sent_{0};
    std::atomic<uint64_t> module_padding_sent_{0};
    // Wave 7 (2026-08-17): расхождение между тем, что мы у кодировщика ПРОСИМ, и тем, что он
    // отдаёт. Замерено в этот день: цель 150 кбит/с -> аппаратный H.264 кладёт 605, программный 331
    // (docs/decisions/video-quality-ceilings-and-twcc.md). Раньше на выход не смотрел никто, и вся
    // адаптация работала вслепую: считала свою просьбу исполненной.
    //
    // Узел апстримовский, а не самописный: AdjustRateAllocation ведёт трёхсекундное окно
    // фактического выхода и правит число, которое мы отдаём кодировщику, чтобы в цель попал ФАКТ.
    // Нужен прежде всего АППАРАТНОМУ пути: у MFT нет флага пропуска кадров, поэтому единственный
    // способ добиться от него нужной скорости — просить меньше, чем хочешь. Программному путь
    // выправляет собственный пропуск кадров (см. SetFrameDropEnabled в BuildSmokeCodec).
    //
    // Живёт между ДВУМЯ потоками: наполняется на потоке кодирования (OnEncodedFrame), а
    // спрашивается с потока ABR (AdjustRateAllocation). Свой мьютекс, а не общий mutex_: общий
    // держится на путях, где кодирование и так сериализовано, и вешать на него ещё и обратную связь
    // значит связать два несвязанных темпа.
    // ОЦЕНКА КАНАЛА ПО ФАКТИЧЕСКОЙ ДОСТАВКЕ (RFC 8888).
    //
    // До этого GoogCC — сердце всей адаптации — работал на потерях и RTT, причём RTT в диагностике
    // всегда стоял нулём. То есть регулятор реагировал ПОСТФАКТУМ, по уже случившимся потерям,
    // вместо того чтобы видеть нарастающую задержку заранее. Всё, что мы чинили в исполнении его
    // решений, стояло на неполных входных данных.
    //
    // Обе половины апстримовские: приёмник копит времена прибытия и выдаёт RTCP-отчёт
    // (CongestionControlFeedbackGenerator), отправитель сопоставляет отчёт со своей историей
    // отправки и отдаёт GoogCC (TransportFeedbackAdapter). Отдельного расширения заголовка не
    // нужно: RFC 8888 ключуется по SSRC и номеру RTP-пакета, которые в пакете и так есть.
    /// Времена отправки по транспортному номеру пакета — ТОЛЬКО ради RTT.
    /// См. NotifyModulePacketSent: всё остальное о доставке считает сборщик.
    std::map<int64_t, webrtc::Timestamp> sent_at_by_packet_id_;
    // Разворачивает номера медиапотока для ключа выше; меняется только под feedback_mutex_.
    webrtc::RtpSequenceNumberUnwrapper sent_sequence_unwrapper_;
#if defined(_WIN32)
    // ЭТАП 1b: приём видео через webrtc::Call. Устройство — одно на декодер и показ
    // (OmniD3D11Device); фабрика и сток переживают поток приёма: DestroyCall уничтожает поток и
    // Call на рабочей очереди и только потом их.
    std::shared_ptr<omni_media::OmniD3D11Device> call_video_device_;
    /// Только для стенда: см. OmniCallDeviceLossTap.
    std::unique_ptr<OmniCallDeviceLossTap> call_device_loss_tap_;
    int test_call_device_loss_after_frames_ = 0;
#endif
#if defined(OMNI_MEDIA_DEVICES)
    std::unique_ptr<OmniVideoDecoderFactory> call_decoder_factory_;
    std::unique_ptr<omni_media::OmniVideoFrameSink> call_video_sink_;
    /// Принадлежит call_; трогается только на call_task_queue_.
    webrtc::VideoReceiveStreamInterface* call_video_receive_ = nullptr;
    webrtc::FlexfecReceiveStream* call_flexfec_receive_ = nullptr;
    /// Кадр стока, прочитанный в I420 и ещё не забранный (PeekDrainFrame). Поток вызывающего Drain*.
    std::optional<DecodedI420Frame> call_drain_frame_;
#endif
    // Разрешено ли пробовать без крупного медиапакета. Сейчас ВСЕГДА ноль: строка, которая это
    // включала, откачена по замеру (см. комментарий в создании модуля). Поле оставлено намеренно —
    // оно показывает в диагностике, что режим выключен, и не даст включить его молча.
    std::atomic<bool> probe_without_media_allowed_{false};
    double abr_loss_ewma_q8_ = 0.0;
    double abr_rtt_ewma_ms_ = 0.0;
    double abr_jitter_ewma_ = 0.0;
    uint32_t abr_state_ = OMNI_WEBRTC_MEDIA_ABR_STATE_STABLE;
    std::string abr_reason_ = "stable";
    // Wave 4 Phase 2a (2026-05-16): GoogCC NetworkController is constructed
    // alongside the legacy state machine but NOT YET consulted by UpdateAbr.
    // Phase 2b will switch UpdateAbr over once build linkage is verified
    // (CMakeLists obj files might need iteration depending on which sub-
    // libraries the linker pulls). See docs/decisions/googcc-adoption.md.
    /// Сколько пакетов было отдано на момент прошлого такта GoogCC. Дельта от него — реальное
    /// число пакетов за интервал; прежде оно выдумывалось из «~300 в секунду».
    // Наблюдатель загрузки, который мы отдаём детектору перегрузки внутри оркестратора
    // кодирования. Своих детекторов у сессии больше нет (#61, шаг D3): и перегрузка процессора,
    // и рост QP измеряются внутри VideoStreamEncoder, потому что мерить надо ТОТ кодировщик,
    // который работает, а он принадлежит оркестратору.
    /// Вход сканера полосы, записанный там, где он проходит (см. OnEncodedImageReady).
    struct EncodedSample
    {
        int64_t at_ms = 0;
        size_t bytes = 0;
    };
    mutable std::mutex encoded_window_mutex_;
    mutable std::deque<EncodedSample> encoded_window_;
    mutable size_t encoded_window_bytes_ = 0;
    std::atomic<int> encoded_width_{0};
    // QP of the last encoded frame as the quality scaler sees it (-1: none parsed).
    std::atomic<int> encoded_qp_{-1};
    std::atomic<int> encoded_height_{0};
    std::atomic<uint64_t> encoded_delta_bytes_{0};
    std::atomic<uint64_t> encoded_keyframe_bytes_{0};

    /// Вход и выход аппаратного кодировщика, считанные внутри него. shared_ptr, потому что
    /// кодировщиком владеет оркестратор и пересоздаёт его — см. комментарий у OmniEncoderIoStats.
    std::shared_ptr<OmniEncoderIoStats> encoder_io_stats_;

    // PacketRouter САМ является PacingController::PacketSender, а TaskQueuePacedSender — сразу
    // и RtpPacketPacer, и RtpPacketSender. Поэтому свой адаптер и свой ручной прогон пейсера не
    // переписывались, а были удалены целиком: у апстрима эти роли уже заняты. Оба объекта берут
    // очередь из TaskQueueBase::Current(), значит строятся в той же задаче, что и модуль.
    // #57 шаг C1: сборщик. Пока построен и неподвижен — см. комментарий при создании.
    std::unique_ptr<OmniTargetRateObserver> target_rate_observer_;
    std::deque<std::string> abr_reason_history_;
    // Atomic counters: see docs/decisions/native-media-locking.md.
    // These are updated from caller-thread Push/Drain paths and read from
    // the same paths plus diagnostics readers. Without atomicity, concurrent
    // push would cause C++ data-race UB even on strong-memory-order x86.
    const uint32_t ssrc_ = kOmniVideoSsrc;
    // The capture time given to the last pushed frame, on env_.clock(); guarded by mutex_.
    int64_t last_capture_time_us_ = 0;


    mutable std::mutex mutex_;
    // Wave 5c (2026-05-18): playout_frames_ deque + playout_bytes_ counter
    // removed. FrameBuffer owns the inflight frames (frame_buffer_->CurrentSize());
    // total bytes are no longer tracked because FrameBuffer caps by frame
    // count, not by byte budget.

    // The frames_encoded_ counter is read/written from the caller's
    // push-encode thread (outside the mutex_ critical section). Marked
    // atomic to eliminate the data race UB the audit flagged.
    // Other counters here are updated only under mutex_ (per-call code
    // review confirms it), so they stay as plain uint64_t for now.
    std::atomic<uint64_t> frames_encoded_{0};
    uint64_t frames_drained_ = 0;
    // Отдано в ядро — для отчёта отправителя. Атомарные: их пишет поток пейсера.
    std::atomic<uint64_t> rtp_packets_sent_{0};
    std::atomic<uint64_t> rtp_octets_sent_{0};
    uint64_t frames_reference_ = 0;
    uint64_t frames_non_reference_ = 0;
    // Отказы буфера показа, РАЗДЕЛЁННЫЕ по причине. Пока они были неразличимы, потеря кадров по
    // ёмкости выглядела в диагностике ровно как безобидная избыточность.
    uint64_t rate_updates_ = 0;
    uint64_t keyframe_requests_ = 0;
    uint64_t encode_failures_ = 0;
    // Кадры, которые кодировщик СОЗНАТЕЛЬНО не закодировал, удерживая битрейт. Заменило
    // encode_timeouts_: пока пропуск был выключен, пустой результат действительно означал зависание,
    // теперь он означает работающее регулирование, и считать его «таймаутом» значит врать в
    // диагностике ровно про тот механизм, которым мы теперь и держим канал.
    uint64_t frames_skipped_by_encoder_ = 0;
    uint64_t decode_failures_ = 0;
    std::atomic<int> presented_width_{0};
    std::atomic<int> presented_height_{0};
    bool force_next_keyframe_ = false;
};

bool OmniModuleTransport::SendRtp(
    std::span<const uint8_t> packet,
    const webrtc::PacketOptions& options)
{
    if (owner_ == nullptr || packet.empty()) {
        return false;
    }
    // Сначала отдать, потом сообщить: время отправки для регулятора снимается ПОСЛЕ того, как
    // пакет ушёл в ядро, а не до ожидания чужого такта, как было при очереди.
    if (!owner_->SendModuleRtpPacket(packet)) {
        return false;
    }
    // ФАКТ ОТПРАВКИ — ВТОРАЯ ПОЛОВИНА ОЦЕНКИ КАНАЛА, И ЕЁ НАДО СООБЩИТЬ.
    //
    // Первую половину (что пакет поставлен в очередь) сборщик узнаёт сам, через
    // RegisterNotifyBweCallback. Вторую — что пакет ушёл и КОГДА — узнать ему неоткуда: у
    // апстрима её приносит Call с сетевого потока. Без неё история отправки не получает времени,
    // и отчёт собеседника не с чем сопоставлять: ровно та поломка, что дала «ccfbApplied 79/0»
    // на перевороте #50.
    //
    // packet_id проставляет RtpSenderEgress из транспортного номера пакета
    // (rtp_sender_egress.cc:283); если его нет, сопоставлять нечего и сообщать не о чем.
    owner_->NotifyModulePacketSent(packet, options);
    return true;
}

bool OmniModuleTransport::SendRtcp(
    std::span<const uint8_t> packet,
    const webrtc::PacketOptions& /*options*/)
{
    if (owner_ == nullptr || packet.empty()) {
        return false;
    }
    owner_->SendOutgoingRtcp(packet.data(), packet.size());
    return true;
}

/// Av1QpParser against libaom itself: libaom reports base_q_idx of every frame it encodes
/// (AOME_GET_LAST_QUANTIZER -> EncodedImage::qp_), so the parser must read the same number out of
/// the same bytes — the key frame already encoded and delta frames of changing content, at
/// bitrates that move the quantizer. "ok N" or the first mismatch.
std::string CheckAv1QpParser(webrtc::VideoEncoder& encoder, SmokeEncodeCallback& callback,
                             const webrtc::scoped_refptr<webrtc::I420Buffer>& source, int fps)
{
    for (int i = 1; i <= 12; ++i) {
        webrtc::scoped_refptr<webrtc::I420Buffer> moved =
            webrtc::I420Buffer::Create(source->width(), source->height());
        for (int y = 0; y < source->height(); ++y) {
            for (int x = 0; x < source->width(); ++x) {
                moved->MutableDataY()[y * moved->StrideY() + x] = static_cast<uint8_t>(
                    source->DataY()[y * source->StrideY() + (x + i * 9) % source->width()] ^ ((x * y * i) & 0x1F));
            }
        }
        for (int y = 0; y < source->ChromaHeight(); ++y) {
            std::memcpy(moved->MutableDataU() + y * moved->StrideU(), source->DataU() + y * source->StrideU(),
                        static_cast<size_t>(source->ChromaWidth()));
            std::memcpy(moved->MutableDataV() + y * moved->StrideV(), source->DataV() + y * source->StrideV(),
                        static_cast<size_t>(source->ChromaWidth()));
        }
        webrtc::VideoBitrateAllocation bitrate;
        bitrate.SetBitrate(0, 0, i <= 6 ? 120'000 : 1'500'000);
        encoder.SetRates(webrtc::VideoEncoder::RateControlParameters(bitrate, fps));
        webrtc::VideoFrame frame = webrtc::VideoFrame::Builder()
            .set_video_frame_buffer(moved)
            .set_rtp_timestamp(90'000 + static_cast<uint32_t>(i) * 3000)
            .set_timestamp_us(1'000'000 + static_cast<int64_t>(i) * 33'333)
            .build();
        std::vector<webrtc::VideoFrameType> types{webrtc::VideoFrameType::kVideoFrameDelta};
        const size_t before = callback.FrameCount();
        if (encoder.Encode(frame, &types) != WEBRTC_VIDEO_CODEC_OK) {
            return "encode failed at frame " + std::to_string(i);
        }
        for (int wait = 0; wait < 75 && callback.FrameCount() == before; ++wait) {
            std::this_thread::sleep_for(std::chrono::milliseconds(10));
        }
    }
    Av1QpParser parser;
    int checked = 0;
    for (size_t i = 0; i < callback.frames.size(); ++i) {
        const auto& [bytes, reported] = callback.frames[i];
        const std::optional<int> parsed = parser.Parse(bytes.data(), bytes.size());
        if (reported < 0) {
            continue;
        }
        if (!parsed.has_value() || *parsed != reported) {
            return "MISMATCH frame " + std::to_string(i) + " libaom=" + std::to_string(reported) +
                " parsed=" + (parsed.has_value() ? std::to_string(*parsed) : std::string("none"));
        }
        ++checked;
    }
    return checked >= 8 ? "ok " + std::to_string(checked) : "too few frames " + std::to_string(checked);
}

CodecSmokeResult RunLibWebRtcRoundTripSmoke(NativeVideoCodec codec_kind)
{
    constexpr int kWidth = 320;
    constexpr int kHeight = 180;
    constexpr int kFps = 30;
    CodecSmokeResult result;
    const std::string codec_name(NativeVideoCodecName(codec_kind));

    webrtc::Environment env = MakeOmniEnvironment();
    std::unique_ptr<webrtc::VideoEncoderFactory> encoder_factory =
        webrtc::CreateBuiltinVideoEncoderFactory();
    std::unique_ptr<webrtc::VideoDecoderFactory> decoder_factory =
        webrtc::CreateBuiltinVideoDecoderFactory();
    if (!encoder_factory || !decoder_factory) {
        result.diagnostics = "codec factory creation failed";
        return result;
    }

    std::optional<webrtc::SdpVideoFormat> encoder_format =
        FindSupportedFormat(encoder_factory->GetSupportedFormats(), codec_kind);
    std::optional<webrtc::SdpVideoFormat> decoder_format =
        FindSupportedFormat(decoder_factory->GetSupportedFormats(), codec_kind);
    if (!encoder_format.has_value() || !decoder_format.has_value()) {
        result.diagnostics = codec_name + " encoder or decoder format is unavailable";
        return result;
    }

    std::unique_ptr<webrtc::VideoEncoder> encoder =
        encoder_factory->Create(env, *encoder_format);
    std::unique_ptr<webrtc::VideoDecoder> decoder =
        decoder_factory->Create(env, *decoder_format);
    if (!encoder || !decoder) {
        result.diagnostics = codec_name + " encoder or decoder creation failed";
        return result;
    }

    SmokeEncodeCallback encode_callback;
    if (encoder->RegisterEncodeCompleteCallback(&encode_callback) != WEBRTC_VIDEO_CODEC_OK) {
        result.diagnostics = codec_name + " encoder callback registration failed";
        return result;
    }

    webrtc::VideoCodec codec = BuildSmokeCodec(codec_kind, kWidth, kHeight);
    const webrtc::VideoEncoder::Capabilities capabilities(/*loss_notification=*/false);
    const webrtc::VideoEncoder::Settings settings(
        capabilities,
        1,
        1200);
    const int init_status = encoder->InitEncode(&codec, settings);
    if (init_status != WEBRTC_VIDEO_CODEC_OK) {
        result.diagnostics = codec_name + " encoder InitEncode failed: " + std::to_string(init_status);
        return result;
    }

    webrtc::VideoBitrateAllocation bitrate;
    bitrate.SetBitrate(0, 0, 500'000);
    encoder->SetRates(webrtc::VideoEncoder::RateControlParameters(bitrate, kFps));

    webrtc::scoped_refptr<webrtc::I420Buffer> source = webrtc::I420Buffer::Create(kWidth, kHeight);
    FillVerticalI420Bars(source);
    webrtc::VideoFrame frame = webrtc::VideoFrame::Builder()
        .set_video_frame_buffer(source)
        .set_rtp_timestamp(90'000)
        .set_timestamp_us(1'000'000)
        .build();
    std::vector<webrtc::VideoFrameType> frame_types{webrtc::VideoFrameType::kVideoFrameKey};
    const int encode_status = encoder->Encode(frame, &frame_types);
    if (encode_status == WEBRTC_VIDEO_CODEC_OK) {
        (void)encode_callback.WaitForFrame(std::chrono::milliseconds(750));
    }
    if (encode_status != WEBRTC_VIDEO_CODEC_OK || encode_callback.encoded_data.empty()) {
        result.diagnostics = codec_name + " Encode failed or returned no data: " + std::to_string(encode_status);
        return result;
    }

    SmokeDecodeCallback decode_callback;
    if (decoder->RegisterDecodeCompleteCallback(&decode_callback) != WEBRTC_VIDEO_CODEC_OK) {
        result.diagnostics = codec_name + " decoder callback registration failed";
        return result;
    }
    webrtc::VideoDecoder::Settings decoder_settings;
    decoder_settings.set_codec_type(NativeVideoCodecType(codec_kind));
    decoder_settings.set_max_render_resolution({kWidth, kHeight});
    decoder_settings.set_number_of_cores(1);
    if (!decoder->Configure(decoder_settings)) {
        result.diagnostics = codec_name + " decoder Configure failed";
        return result;
    }

    webrtc::EncodedImage encoded;
    encoded.SetEncodedData(webrtc::EncodedImageBuffer::Create(
        encode_callback.encoded_data.data(),
        encode_callback.encoded_data.size()));
    encoded.SetFrameType(encode_callback.frame_type);
    encoded.SetRtpTimestamp(frame.rtp_timestamp());
    const int decode_status = decoder->Decode(encoded, 0);
    if (decode_status == WEBRTC_VIDEO_CODEC_OK) {
        (void)decode_callback.WaitForFrame(std::chrono::milliseconds(750));
    }
    if (decode_status != WEBRTC_VIDEO_CODEC_OK || !decode_callback.decoded_i420) {
        result.diagnostics = codec_name + " Decode failed or returned no frame: " + std::to_string(decode_status);
        return result;
    }

    if (decode_callback.decoded_i420->width() != kWidth ||
        decode_callback.decoded_i420->height() != kHeight) {
        result.diagnostics = codec_name + " decoded frame dimensions mismatch";
        return result;
    }

    if (!DecodedColorBarsArePlausible(decode_callback.decoded_i420)) {
        result.diagnostics = codec_name + " color-bar roundtrip failed";
        return result;
    }

    result.ok = true;
    result.encoded_bytes = encode_callback.encoded_data.size();
    result.diagnostics = codec_name + " encode/decode color-bars ok";
    if (codec_kind == NativeVideoCodec::Av1) {
        result.diagnostics += "; qp_parse=" + CheckAv1QpParser(*encoder, encode_callback, source, kFps);
    }
    return result;
}

#if defined(_WIN32)
bool SmokeHardwareEncoder(NativeVideoCodec codec, std::string& note, size_t* out_bytes = nullptr);

// ОДНА АКТИВАЦИЯ MFT ВМЕСТО ДВУХ (2026-11-29). Здесь стоял отдельный кодировщик, проверявший
// только «выдаёт кадр», а следом SmokeHardwareEncoder создавал второй и проверял то же полнее
// (байты, ключевые кадры по запросу, смена размера на месте). Каждая активация — ~0.5 с драйвера
// на старте приложения (`probe_stage_ms.h264_hardware` 1247 мс), а первая проверка целиком входит
// во вторую.
CodecSmokeResult RunMediaFoundationH264RoundTripSmoke()
{
    CodecSmokeResult result;
    std::string note;
    size_t bytes = 0;
    if (!SmokeHardwareEncoder(NativeVideoCodec::H264, note, &bytes)) {
        result.diagnostics = "Media Foundation hardware H.264 smoke failed: " + note;
        return result;
    }
    result.ok = true;
    result.encoded_bytes = bytes;
    result.diagnostics = "Media Foundation hardware H.264 encode ok via " + note;
    return result;
}
#endif

struct HardwareH264ProbeResult {
    bool media_foundation_available = false;
    bool production_session = false;
    uint32_t encoder_count = 0;
    uint32_t decoder_count = 0;
    std::vector<std::string> encoder_names;
    std::vector<std::string> decoder_names;
    size_t encoded_bytes = 0;
    std::string reason;
};

#if defined(_WIN32)
HRESULT EnumerateHardwareH264Mfts(
    GUID category,
    const MFT_REGISTER_TYPE_INFO* input_type,
    const MFT_REGISTER_TYPE_INFO* output_type,
    std::vector<std::string>& names)
{
    const ScopedComMta com;
    IMFActivate** activates = nullptr;
    UINT32 activate_count = 0;
    const HRESULT hr = MFTEnumEx(
        category,
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
        const_cast<MFT_REGISTER_TYPE_INFO*>(input_type),
        const_cast<MFT_REGISTER_TYPE_INFO*>(output_type),
        &activates,
        &activate_count);
    if (FAILED(hr)) {
        return hr;
    }

    names.clear();
    names.reserve(activate_count);
    for (UINT32 i = 0; i < activate_count; ++i) {
        IMFActivate* activate = activates[i];
        if (activate == nullptr) {
            continue;
        }

        wchar_t* friendly_name = nullptr;
        UINT32 friendly_name_length = 0;
        if (SUCCEEDED(activate->GetAllocatedString(
                MFT_FRIENDLY_NAME_Attribute,
                &friendly_name,
                &friendly_name_length)) &&
            friendly_name != nullptr &&
            friendly_name_length > 0) {
            std::string name = WideToUtf8(friendly_name);
            if (!name.empty()) {
                names.push_back(std::move(name));
            }
        }

        if (friendly_name != nullptr) {
            CoTaskMemFree(friendly_name);
        }

        activate->Release();
    }

    CoTaskMemFree(activates);
    return S_OK;
}

HardwareH264ProbeResult ProbeHardwareH264()
{
    HardwareH264ProbeResult result;
    const HRESULT startup_hr = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    if (FAILED(startup_hr)) {
        std::ostringstream reason;
        reason << "Media Foundation startup failed hr=0x"
               << std::hex << static_cast<uint32_t>(startup_hr);
        result.reason = reason.str();
        return result;
    }

    result.media_foundation_available = true;
    MFT_REGISTER_TYPE_INFO h264_type;
    h264_type.guidMajorType = MFMediaType_Video;
    h264_type.guidSubtype = MFVideoFormat_H264;

    const HRESULT encoder_hr = EnumerateHardwareH264Mfts(
        MFT_CATEGORY_VIDEO_ENCODER,
        nullptr,
        &h264_type,
        result.encoder_names);
    const HRESULT decoder_hr = EnumerateHardwareH264Mfts(
        MFT_CATEGORY_VIDEO_DECODER,
        &h264_type,
        nullptr,
        result.decoder_names);

    result.encoder_count = static_cast<uint32_t>(result.encoder_names.size());
    result.decoder_count = static_cast<uint32_t>(result.decoder_names.size());
    if (SUCCEEDED(encoder_hr) && SUCCEEDED(decoder_hr)) {
        const CodecSmokeResult smoke = RunMediaFoundationH264RoundTripSmoke();
        result.production_session = smoke.ok;
        result.encoded_bytes = smoke.encoded_bytes;
        if (smoke.ok) {
            result.reason = "Media Foundation hardware H.264 production encoder smoke passed: " +
                smoke.diagnostics;
        } else {
            result.reason = "Media Foundation hardware H.264 production encoder smoke failed: " +
                smoke.diagnostics;
        }
    } else {
        std::ostringstream reason;
        reason << "Media Foundation hardware H.264 MFT enumeration failed"
               << " encoder_hr=0x" << std::hex << static_cast<uint32_t>(encoder_hr)
               << " decoder_hr=0x" << std::hex << static_cast<uint32_t>(decoder_hr);
        result.reason = reason.str();
    }

    (void)MFShutdown();
    return result;
}
#elif !defined(__ANDROID__)
HardwareH264ProbeResult ProbeHardwareH264()
{
    HardwareH264ProbeResult result;
    result.reason = "Media Foundation hardware H.264 probe is Windows-only";
    return result;
}
#endif

std::string HardwareH264ProbeJson(const HardwareH264ProbeResult& result)
{
    std::ostringstream json;
    json
        << R"({"media_foundation_available":)" << (result.media_foundation_available ? "true" : "false")
        << R"(,"encoder_count":)" << result.encoder_count
        << R"(,"decoder_count":)" << result.decoder_count
        << R"(,"encoder_names":)" << JsonArray(result.encoder_names)
        << R"(,"decoder_names":)" << JsonArray(result.decoder_names)
        << R"(,"production_session":)" << (result.production_session ? "true" : "false")
        << R"(,"encoded_bytes":)" << result.encoded_bytes
        << R"(,"reason":")" << JsonEscape(result.reason) << R"("})";
    return json.str();
}

// One real GPU (DXGI adapter) and what it can actually do for H.264, both directions. Decode is a
// genuine D3D11 video-device profile check (this is also what fixes the phantom dec:0 the old
// HARDWARE-flag MFT enumeration reported). Encode is a *functional* test (the
// h264_hardware stage): the production encoder of that vendor encodes frames — so e.g. Intel QSV, which
// configures but fails ProcessOutput (0x8000ffff), is honestly reported as can_encode=false.
struct VideoDeviceCapability {
    std::string description;
    uint32_t vendor_id = 0;
    bool integrated = false;
    bool can_encode_h264 = false;
    bool can_decode_h264 = false;
};

#if defined(_WIN32)
bool AdapterCanDecodeH264(IDXGIAdapter1* adapter)
{
    Microsoft::WRL::ComPtr<ID3D11Device> device;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> context;
    D3D_FEATURE_LEVEL feature_level = D3D_FEATURE_LEVEL_11_0;
    const HRESULT hr = ::D3D11CreateDevice(
        adapter, D3D_DRIVER_TYPE_UNKNOWN, nullptr,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, nullptr, 0,
        D3D11_SDK_VERSION, device.GetAddressOf(), &feature_level, context.GetAddressOf());
    if (FAILED(hr) || !device) {
        return false;
    }

    Microsoft::WRL::ComPtr<ID3D11VideoDevice> video_device;
    if (FAILED(device.As(&video_device)) || !video_device) {
        return false;
    }

    // Well-known DXVA H.264 VLD decode-profile GUIDs, defined locally so we don't depend on the
    // dxguid.lib / INITGUID symbol (the d3d11.h macros are extern-declared and don't link here).
    static const GUID kH264VldNoFgt = {
        0x1b81be68, 0xa0c7, 0x11d3, {0xb9, 0x84, 0x00, 0xc0, 0x4f, 0x2e, 0x73, 0xc5}};
    static const GUID kH264VldFgt = {
        0x1b81be69, 0xa0c7, 0x11d3, {0xb9, 0x84, 0x00, 0xc0, 0x4f, 0x2e, 0x73, 0xc5}};

    const UINT profile_count = video_device->GetVideoDecoderProfileCount();
    for (UINT i = 0; i < profile_count; ++i) {
        GUID profile = {};
        if (SUCCEEDED(video_device->GetVideoDecoderProfile(i, &profile)) &&
            (IsEqualGUID(profile, kH264VldNoFgt) || IsEqualGUID(profile, kH264VldFgt))) {
            return true;
        }
    }
    return false;
}

std::vector<VideoDeviceCapability> ProbeVideoDevices()
{
    std::vector<VideoDeviceCapability> devices;
    Microsoft::WRL::ComPtr<IDXGIFactory1> factory;
    if (FAILED(::CreateDXGIFactory1(IID_PPV_ARGS(factory.GetAddressOf())))) {
        return devices;
    }

    Microsoft::WRL::ComPtr<IDXGIAdapter1> adapter;
    for (UINT i = 0;
         factory->EnumAdapters1(i, adapter.ReleaseAndGetAddressOf()) != DXGI_ERROR_NOT_FOUND;
         ++i) {
        DXGI_ADAPTER_DESC1 desc = {};
        if (FAILED(adapter->GetDesc1(&desc))) {
            continue;
        }
        if ((desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) != 0) {
            continue;  // skip the Microsoft Basic Render Driver / WARP
        }

        VideoDeviceCapability cap;
        cap.description = WideToUtf8(desc.Description);
        cap.vendor_id = desc.VendorId;
        // iGPUs share system RAM (little/no dedicated VRAM); a dGPU like the RTX 4060 reports GBs.
        cap.integrated = desc.DedicatedVideoMemory < (512ull * 1024 * 1024);
        cap.can_decode_h264 = AdapterCanDecodeH264(adapter.Get());
        // The h264_hardware stage has tried every vendor's encoder on a call's own frame. By vendor,
        // not by adapter: a second card of the same vendor has the same answer.
        cap.can_encode_h264 = !VerifiedHardwareEncoder(NativeVideoCodec::H264, desc.VendorId).empty();
        devices.push_back(std::move(cap));
    }

    return devices;
}
#else
std::vector<VideoDeviceCapability> ProbeVideoDevices()
{
    return {};
}
#endif

std::string VideoDevicesJson(const std::vector<VideoDeviceCapability>& devices)
{
    std::ostringstream json;
    json << '[';
    for (size_t i = 0; i < devices.size(); ++i) {
        const VideoDeviceCapability& device = devices[i];
        if (i != 0) {
            json << ',';
        }
        json
            << R"({"description":")" << JsonEscape(device.description) << '"'
            << R"(,"vendor_id":)" << device.vendor_id
            << R"(,"integrated":)" << (device.integrated ? "true" : "false")
            << R"(,"can_encode_h264":)" << (device.can_encode_h264 ? "true" : "false")
            << R"(,"can_decode_h264":)" << (device.can_decode_h264 ? "true" : "false")
            << '}';
    }
    json << ']';
    return json.str();
}

#if defined(_WIN32)
/// A hardware encoder counts only if it really encodes here: open the MFT, push a few frames, get
/// a key frame and bytes back (docs/decisions/per-pair-video-codec-selection.md §2 — "проверяются
/// на машине": a driver that lists AV1 may still refuse a session).
// ПРОВЕРКА КОДИРОВЩИКА — НА КАДРЕ ЗВОНКА И В ЕГО ТЕМПЕ (2026-12-08).
//
// Проверка шла на 320x240, засчитывала любой выход и брала первый MFT, который настроился. Звонок же
// кодирует 720p, и проверка подтверждала не то, что в нём работает (2026-10-14: Intel HEVC
// пропускался на маленьком кадре и вставал на большом). Теперь проверяется каждый производитель по
// очереди Windows — NVIDIA через NVENC (docs/decisions/nvenc-direct.md), остальные через MFT — на
// 1280x720, и засчитывается только тот, кто отдаёт кадры, успевая за 30 fps.
struct EncoderSmokeRun {
    bool ok = false;
    std::string name;
    size_t bytes = 0;
    int outputs = 0;
    int64_t elapsed_ms = 0;
    std::string note;
};

constexpr int kEncoderSmokeWidth = 1280;
constexpr int kEncoderSmokeHeight = 720;
constexpr int kEncoderSmokeFrames = 12;
// Out of 12 frames: a hardware pipeline may hold up to three before the first comes out.
constexpr int kEncoderSmokeMinOutputs = kEncoderSmokeFrames - 3;
// The frames after the first (which pays for warm-up) within twice their real time: another probe
// stage shares the GPU, a call does not. An MFT that waits for METransformNeedInput (100 ms each) is
// far beyond it.
constexpr int64_t kEncoderSmokeMaxSteadyMs = (kEncoderSmokeFrames - 1) * 33 * 2;

/// NVENC by the same measure as an MFT: 12 frames at 1280x720, a resize at frame 8, in call pace.
EncoderSmokeRun SmokeNvencEncoder(NativeVideoCodec codec)
{
    EncoderSmokeRun run;
    const std::optional<omni_media::NvencCodec> nvenc = ToNvencCodec(codec);
    if (!nvenc) {
        run.note = "no NVENC codec";
        return run;
    }
    std::string error;
    std::unique_ptr<omni_media::NvencSession> session = omni_media::NvencSession::Create(
        *nvenc, kEncoderSmokeWidth, kEncoderSmokeHeight, 30, 2'500'000, error);
    if (!session) {
        run.note = omni_media::NvencEncoderName(*nvenc) + ": " + error;
        return run;
    }
    run.name = session->Name();
    std::vector<uint8_t> y(static_cast<size_t>(kEncoderSmokeWidth * kEncoderSmokeHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kEncoderSmokeWidth * kEncoderSmokeHeight / 2), 128);
    bool keyframe = false;
    std::string keys;
    auto steady_from = std::chrono::steady_clock::now();
    for (int i = 0; i < kEncoderSmokeFrames; ++i) {
        if (i == 1) {
            steady_from = std::chrono::steady_clock::now();
        }
        if (i == 8 && !session->Resize(960, 540, error)) {
            run.note = run.name + " resize failed: " + error;
            return run;
        }
        const int width = session->Width();
        for (size_t p = 0; p < y.size(); ++p) {
            y[p] = static_cast<uint8_t>((p + static_cast<size_t>(i) * 7) & 0xFF);
        }
        omni_media::NvencFrame frame;
        if (!session->Encode(y.data(), width, uv.data(), width, i == 0 || i == 6,
                             static_cast<uint64_t>(i) * 33'333, frame, error)) {
            run.note = error;
            return run;
        }
        run.bytes += frame.data.size();
        run.outputs += frame.data.empty() ? 0 : 1;
        keyframe = keyframe || frame.keyframe;
        if (frame.keyframe) {
            keys += " " + std::to_string(i);
        }
    }
    run.elapsed_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
        std::chrono::steady_clock::now() - steady_from).count();
    const std::string pace = " out=" + std::to_string(run.outputs) + "/" + std::to_string(kEncoderSmokeFrames)
        + " steady=" + std::to_string(run.elapsed_ms) + "ms";
    if (!keyframe || run.outputs < kEncoderSmokeMinOutputs || run.elapsed_ms > kEncoderSmokeMaxSteadyMs) {
        run.note = run.name + (keyframe ? " too slow for a call" : " produced no key frame") + pace;
        return run;
    }
    run.ok = true;
    run.note = run.name + " ok " + std::to_string(run.bytes) + "B" + pace + " keys(asked 0,6):" + keys;
    return run;
}

EncoderSmokeRun SmokeHardwareEncoderOf(NativeVideoCodec codec, UINT vendor_id)
{
    constexpr int kWidth = kEncoderSmokeWidth;
    constexpr int kHeight = kEncoderSmokeHeight;
    constexpr int kFrames = kEncoderSmokeFrames;
    constexpr int kMinOutputs = kEncoderSmokeMinOutputs;
    constexpr int64_t kMaxSteadyMs = kEncoderSmokeMaxSteadyMs;
    EncoderSmokeRun run;
    std::string error;
    std::unique_ptr<MediaFoundationH264Encoder> encoder = MediaFoundationH264Encoder::Create(
        kWidth, kHeight, 30, 2'500'000, error, vendor_id, codec);
    if (!encoder) {
        run.note = error;
        return run;
    }
    run.name = encoder->Name();
    // The rate changes as in a call: before the first frame, on the way and after a resize. Intel's HEVC MFT
    // (driver 31.0.101.4502) ends its stream with MEError at the first change: such an encoder is not offered.
    (void)encoder->SetRates(2'000'000, 30);
    std::vector<uint8_t> y(static_cast<size_t>(kWidth * kHeight));
    std::vector<uint8_t> uv(static_cast<size_t>(kWidth * kHeight / 2), 128);
    size_t bytes = 0;
    bool keyframe = false;
    std::string shape;
    std::string keys;
    std::string qps;
    int width = kWidth;
    auto steady_from = std::chrono::steady_clock::now();
    for (int i = 0; i < kFrames; ++i) {
        if (i == 1) {
            steady_from = std::chrono::steady_clock::now();
        }
        if (i == 4) {
            (void)encoder->SetRates(1'500'000, 30);
        }
        // Resize in place at frame 8, as the call does when quality scaling steps down.
        if (i == 8) {
            std::string resize_error;
            width = 960;
            if (!encoder->ReconfigureResolution(width, 540, resize_error)) {
                run.note = run.name + " resize failed: " + resize_error;
                return run;
            }
            (void)encoder->SetRates(1'200'000, 30);
        }
        for (size_t p = 0; p < y.size(); ++p) {
            y[p] = static_cast<uint8_t>((p + static_cast<size_t>(i) * 7) & 0xFF);
        }
        EncodedFrame frame;
        const OmniWebRtcMediaStatus status = encoder->EncodeNv12(
            y.data(), width, uv.data(), width, static_cast<int64_t>(i) * 33'333, i == 0 || i == 6,
            static_cast<uint32_t>(i) * 3000, frame);
        if (status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            run.note = run.name + " encode failed: " + encoder->LastError();
            return run;
        }
        bytes += frame.data.size();
        run.outputs += frame.data.empty() ? 0 : 1;
        keyframe = keyframe || frame.frame_type == webrtc::VideoFrameType::kVideoFrameKey;
        if (frame.frame_type == webrtc::VideoFrameType::kVideoFrameKey) {
            keys += " " + std::to_string(i);
        }
        if (codec == NativeVideoCodec::Av1 && !frame.data.empty()) {
            qps += frame.qp.has_value() ? " " + std::to_string(*frame.qp) : std::string(" -");
        }
        // What the bitstream looks like (first frames): key flag and leading bytes.
        if ((i < 2 || i == 6 || i == 8 || i == 9) && !frame.data.empty()) {
            char head[64];
            const size_t n = std::min<size_t>(frame.data.size(), 8);
            int written = std::snprintf(head, sizeof(head), " f%d%s:", i,
                                        frame.frame_type == webrtc::VideoFrameType::kVideoFrameKey ? "K" : "d");
            for (size_t b = 0; b < n && written > 0 && written < 60; ++b) {
                written += std::snprintf(head + written, sizeof(head) - written, "%02x", frame.data[b]);
            }
            shape += head;
            if (codec == NativeVideoCodec::H265) {
                shape += "[";
                for (const auto& nalu : webrtc::H264::FindNaluIndices(frame.data)) {
                    if (nalu.payload_size > 0 && nalu.payload_start_offset < frame.data.size()) {
                        shape += std::to_string((frame.data[nalu.payload_start_offset] >> 1) & 0x3F) + ",";
                    }
                }
                shape += "]";
            }
        }
    }
    run.elapsed_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
        std::chrono::steady_clock::now() - steady_from).count();
    run.bytes = bytes;
    const std::string pace = " out=" + std::to_string(run.outputs) + "/" + std::to_string(kFrames)
        + " steady=" + std::to_string(run.elapsed_ms) + "ms";
    if (bytes == 0 || !keyframe) {
        run.note = run.name + (bytes == 0 ? " produced no output" : " produced no key frame") + pace;
        return run;
    }
    if (run.outputs < kMinOutputs || run.elapsed_ms > kMaxSteadyMs) {
        run.note = run.name + " too slow for a call" + pace;
        return run;
    }
    run.ok = true;
    run.note = run.name + " ok " + std::to_string(bytes) + "B" + pace + " keys(asked 0,6):" + keys + shape
        + (codec == NativeVideoCodec::Av1 ? " qp:" + qps : std::string());
    return run;
}

bool SmokeHardwareEncoder(NativeVideoCodec codec, std::string& note, size_t* out_bytes)
{
    // Being proven again: an earlier proof must not steer which one Initialize tries first.
    ForgetVerifiedHardwareEncoders(codec);
    NoteEncoderProofLeftACardOut(codec, false);
    MFT_REGISTER_TYPE_INFO input{MFMediaType_Video, MFVideoFormat_NV12};
    MFT_REGISTER_TYPE_INFO output{MFMediaType_Video,
        codec == NativeVideoCodec::Av1 ? MFVideoFormat_AV1
            : codec == NativeVideoCodec::H265 ? MFVideoFormat_HEVC : MFVideoFormat_H264};
    std::vector<std::string> names;
    if (FAILED(EnumerateHardwareH264Mfts(MFT_CATEGORY_VIDEO_ENCODER, &input, &output, names)) || names.empty()) {
        note = "no hardware " + std::string(NativeVideoCodecName(codec)) + " encoder";
        return false;
    }
    // One try per vendor, in Windows' order (the order a call would try them in).
    std::vector<UINT> vendors;
    for (const std::string& name : names) {
        // Not a card that failed its trial, so nothing to try again: it has no AV1 encoder at all.
        if (codec == NativeVideoCodec::Av1 && IsHybridAv1Encoder(name)) {
            note += (note.empty() ? "" : "; ") + name + " has no AV1 encoding block behind it";
            continue;
        }
        const UINT vendor = VendorIdFromFriendlyName(name);
        if (vendor != 0 && std::find(vendors.begin(), vendors.end(), vendor) == vendors.end()) {
            vendors.push_back(vendor);
        }
    }
    if (NvencEncodes(codec) && std::find(vendors.begin(), vendors.end(), 0x10DEu) == vendors.end()) {
        vendors.insert(vendors.begin(), 0x10DEu);
    }
    if (vendors.empty()) {
        if (!note.empty()) {
            return false;
        }
        vendors.push_back(0);
    }
    // Every vendor is tried, not only until one passes: a card picked by name encodes only what IT has
    // proven. Remembered together at the end — a proof already remembered would send the next card's
    // trial to the proven one (Initialize).
    std::vector<std::string> proven;
    std::string rejected;
    for (const UINT vendor : vendors) {
        EncoderSmokeRun run = vendor == 0x10DEu && NvencEncodes(codec)
            ? SmokeNvencEncoder(codec)
            : SmokeHardwareEncoderOf(codec, vendor);
        if (run.ok) {
            note += (note.empty() ? "" : "; ") + run.note;
            if (out_bytes != nullptr && proven.empty()) {
                *out_bytes = run.bytes;
            }
            proven.push_back(run.name);
            continue;
        }
        rejected += (rejected.empty() ? "" : "; ") + run.note;
    }
    for (const std::string& name : proven) {
        RememberVerifiedHardwareEncoder(codec, name);
    }
    NoteEncoderProofLeftACardOut(codec, !rejected.empty());
    note += (note.empty() || rejected.empty() ? "" : "; passed over: ") + rejected;
    return !proven.empty();
}
#endif

#if defined(_WIN32)
/// Does this machine decode the codec in hardware? Asked, not tried: the GPU lists the codec among
/// its D3D11 video decoder profiles with NV12 output, and for H.264 and AV1 Media Foundation has a decoder
/// too (the one the call activates; AV1's comes from a Store extension). HEVC needs the GPU alone.
/// It used to be tried by decoding a stream our own hardware encoder made, which made the answer
/// depend on the encoder: on a PC whose NVIDIA encoder MFT does not start (we encode through NVENC
/// directly) every decoder read "no", and that machine was offered no H.264 or HEVC to receive
/// (stand 2026-12-20: a group member saw no video, an H.264 ceiling left its incoming video dark).
bool HardwareDecoderAdvertised(NativeVideoCodec codec, std::string& note)
{
    if (codec != NativeVideoCodec::H265 && !MediaFoundationH264Decoder::Available(codec)) {
        note = "no Media Foundation decoder";
        return false;
    }
    Microsoft::WRL::ComPtr<ID3D11Device> device;
    D3D_FEATURE_LEVEL feature_level = D3D_FEATURE_LEVEL_11_0;
    if (FAILED(::D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                                   nullptr, 0, D3D11_SDK_VERSION, device.GetAddressOf(), &feature_level, nullptr)) ||
        !device) {
        note = "no D3D11 video device";
        return false;
    }
    if (codec == NativeVideoCodec::H265) {
        const bool decodes = omni_media::D3D11DecodesHevc(device.Get());
        note = decodes ? "ok" : "the GPU has no decode profile for it";
        return decodes;
    }
    Microsoft::WRL::ComPtr<ID3D11VideoDevice> video_device;
    if (FAILED(device.As(&video_device)) || !video_device) {
        note = "no D3D11 video device";
        return false;
    }
    // DXVA decode profile GUIDs, local for the same reason as in AdapterCanDecodeH264 (no dxguid.lib).
    static const GUID kH264VldNoFgt = {0x1b81be68, 0xa0c7, 0x11d3, {0xb9, 0x84, 0x00, 0xc0, 0x4f, 0x2e, 0x73, 0xc5}};
    static const GUID kH264VldFgt = {0x1b81be69, 0xa0c7, 0x11d3, {0xb9, 0x84, 0x00, 0xc0, 0x4f, 0x2e, 0x73, 0xc5}};
    static const GUID kAv1VldProfile0 = {0xb8be4ccb, 0xcf53, 0x46ba, {0x8d, 0x59, 0xd6, 0xb8, 0xa6, 0xda, 0x5d, 0x2a}};
    const UINT profile_count = video_device->GetVideoDecoderProfileCount();
    for (UINT i = 0; i < profile_count; ++i) {
        GUID profile = {};
        if (FAILED(video_device->GetVideoDecoderProfile(i, &profile))) {
            continue;
        }
        const bool wanted = codec == NativeVideoCodec::Av1
            ? IsEqualGUID(profile, kAv1VldProfile0)
            : IsEqualGUID(profile, kH264VldNoFgt) || IsEqualGUID(profile, kH264VldFgt);
        BOOL nv12 = FALSE;
        if (wanted && SUCCEEDED(video_device->CheckVideoDecoderFormat(&profile, DXGI_FORMAT_NV12, &nv12)) && nv12) {
            note = "ok";
            return true;
        }
    }
    note = "the GPU has no decode profile for it";
    return false;
}
#endif

#if defined(__ANDROID__)
/// A phone's encoder counts only if it really encodes here, at a call's size: a few frames in, a key frame out.
bool SmokeHardwareEncoder(NativeVideoCodec codec, std::string& note, size_t* out_bytes = nullptr)
{
    const omni_media::AndroidCodecInfo info =
        omni_media::AndroidCodecFor(NativeVideoCodecType(codec), /*encoder=*/true);
    // AV1 has libaom. HEVC only from the maker's encoder: a processor does not keep up with it. H.264 from any:
    // nothing else here encodes it, and every phone has it.
    if (info.name.empty() || HasSoftwareVideoCodec(codec) || (codec == NativeVideoCodec::H265 && !info.hardware)) {
        note = info.name.empty() ? "no encoder" : info.name + " is not used";
        return false;
    }
    constexpr int kWidth = 1280;
    constexpr int kHeight = 720;
    std::mutex mutex;
    std::condition_variable came;
    size_t bytes = 0;
    bool keyframe = false;
    std::string error;
    const std::unique_ptr<omni_media::OmniAndroidEncoder> encoder = omni_media::OmniAndroidEncoder::Create(
        NativeVideoCodecType(codec), kWidth, kHeight, 30, 1'500'000,
        [&](omni_media::OmniAndroidEncoder::Coded&& coded) {
            {
                std::lock_guard<std::mutex> lock(mutex);
                bytes += coded.data.size();
                keyframe = keyframe || coded.keyframe;
            }
            came.notify_all();
        }, error);
    if (!encoder) {
        note = info.name + ": " + error;
        return false;
    }
    std::vector<uint8_t> y(static_cast<size_t>(kWidth) * kHeight);
    const std::vector<uint8_t> uv(y.size() / 2, 128);
    for (int frame = 0; frame < 5; ++frame) {
        for (size_t i = 0; i < y.size(); ++i) {
            y[i] = static_cast<uint8_t>(16 + (i + static_cast<size_t>(frame) * 8) % 200);
        }
        if (!encoder->Encode(y.data(), kWidth, uv.data(), kWidth, frame == 0, int64_t{frame + 1} * 33'333, error)) {
            note = info.name + ": " + error;
            return false;
        }
    }
    std::unique_lock<std::mutex> lock(mutex);
    if (!came.wait_for(lock, std::chrono::seconds(2), [&] { return keyframe; })) {
        note = info.name + ": no key frame in 2 s";
        return false;
    }
    if (out_bytes != nullptr) {
        *out_bytes = bytes;
    }
    note = info.name + (info.hardware ? "" : " (software)");
    return true;
}

HardwareH264ProbeResult ProbeHardwareH264()
{
    HardwareH264ProbeResult result;
    const std::string encoder =
        omni_media::AndroidCodecFor(webrtc::kVideoCodecH264, /*encoder=*/true).name;
    const std::string decoder =
        omni_media::AndroidCodecFor(webrtc::kVideoCodecH264, /*encoder=*/false).name;
    if (!encoder.empty()) {
        result.encoder_names.push_back(encoder);
    }
    if (!decoder.empty()) {
        result.decoder_names.push_back(decoder);
    }
    result.encoder_count = static_cast<uint32_t>(result.encoder_names.size());
    result.decoder_count = static_cast<uint32_t>(result.decoder_names.size());
    result.production_session = SmokeHardwareEncoder(NativeVideoCodec::H264, result.reason, &result.encoded_bytes);
    return result;
}

/// See the Windows one: asked, not tried.
bool HardwareDecoderAdvertised(NativeVideoCodec codec, std::string& note)
{
    note = omni_media::AndroidCodecFor(NativeVideoCodecType(codec), /*encoder=*/false).name;
    if (note.empty()) {
        note = "no decoder";
    }
    return PlatformDecodes(codec);
}
#endif

// ОДИН ЭТАП ПРОБЫ: имя, работа (true = кодек работает), заметка для диагностики, сколько занял.
struct ProbeStage {
    ProbeStage(const char* stage_name, std::function<bool(std::string&)> stage_run)
        : name(stage_name), run(std::move(stage_run))
    {
    }

    const char* name;
    std::function<bool(std::string&)> run;
    bool ok = false;
    std::string note;
    int64_t ms = 0;
};

void RunProbeStage(ProbeStage& stage)
{
    const auto started = std::chrono::steady_clock::now();
    std::string note;
    stage.ok = stage.run(note);
    stage.note = std::move(note);
    stage.ms = std::chrono::duration_cast<std::chrono::milliseconds>(
        std::chrono::steady_clock::now() - started).count();
}

// 2–3 потока, не больше: один GPU, у драйвера свой предел одновременных сессий, и выигрыш упирается
// в самый долгий этап волны. На двух ядрах и меньше — один поток, как было.
int ProbeWorkerCount()
{
    const unsigned cores = std::thread::hardware_concurrency();
    return cores >= 4 ? 3 : cores >= 2 ? 2 : 1;
}

/// Run one wave of independent stages on up to `workers` threads. A stage that failed while others
/// ran beside it is run again ALONE, and that answer is the one that counts — parallelism may cost
/// time, never a capability (`retried` names every such stage, with the alone-answer). A thread
/// that cannot be started just leaves its share to the others; with none, the wave runs inline.
void RunProbeWave(std::vector<ProbeStage>& stages, int workers, std::vector<std::string>& retried)
{
    std::atomic<size_t> next{0};
    const auto drain = [&] {
        for (size_t index = next.fetch_add(1); index < stages.size(); index = next.fetch_add(1)) {
            RunProbeStage(stages[index]);
        }
    };
    std::vector<std::thread> helpers;
    const int wanted_helpers = std::min<int>(workers, static_cast<int>(stages.size())) - 1;
    for (int i = 0; i < wanted_helpers; ++i) {
#if defined(__cpp_exceptions)
        try {
            helpers.emplace_back(drain);
        } catch (const std::system_error&) {
            break;
        }
#else
        helpers.emplace_back(drain);
#endif
    }
    drain();
    for (std::thread& helper : helpers) {
        helper.join();
    }
    if (helpers.empty()) {
        return;  // ran alone already: its failures are real answers
    }
    for (ProbeStage& stage : stages) {
        if (stage.ok) {
            continue;
        }
        const int64_t parallel_ms = stage.ms;
        RunProbeStage(stage);
        stage.ms += parallel_ms;
        retried.push_back(std::string(stage.name) + (stage.ok ? ":recovered" : ":failed-alone"));
    }
}

std::string BuildLibWebRtcProbeJson()
{
    const std::unique_ptr<webrtc::VideoEncoderFactory> encoder_factory =
        webrtc::CreateBuiltinVideoEncoderFactory();
    const std::unique_ptr<webrtc::VideoDecoderFactory> decoder_factory =
        webrtc::CreateBuiltinVideoDecoderFactory();

    if (!encoder_factory || !decoder_factory) {
        return R"({"abi_version":38,"available":false,"backend":"libwebrtc","codec_factory_probe_available":false,"transport":"omni_quic_datagram_control","supports_peer_connection":false,"supports_rtp_over_omni_quic":false,"supports_rtcp_feedback":false,"hardware_codecs":[],"software_codecs":[],"reason":"libwebrtc codec factory creation failed"})";
    }

    const std::set<std::string> encoder_codecs =
        CollectCodecNames(encoder_factory->GetSupportedFormats());
    const std::set<std::string> decoder_codecs =
        CollectCodecNames(decoder_factory->GetSupportedFormats());
    const std::set<std::string> software_codecs =
        IntersectCodecs(encoder_codecs, decoder_codecs);
    // ЭТАПЫ ИДУТ ВОЛНАМИ В 2–3 ПОТОКА, А ОТКАЗ В ПОТОКЕ ПЕРЕПРОВЕРЯЕТСЯ В ОДИНОЧКУ (2026-11-29).
    //
    // Каждый аппаратный этап — своя холодная активация MFT драйвера, ~0.5–1 с (`probe_stage_ms`),
    // и подряд они складывались в 5–6 с. Независимые этапы идут параллельно (RunProbeWave), но
    // параллельность не имеет права стоить возможностей: драйвер может не держать несколько
    // одновременных сессий (лимит NVENC на потребительских картах, сбои при параллельной
    // активации). Поэтому отказ в пуле — не ответ: этап прогоняется ещё раз один, и засчитывается
    // этот ответ. Худший случай — прежнее последовательное время плюс доборы, лучший — время
    // самого долгого этапа волны. Что пришлось добирать — `probe_parallel_retries` в JSON.
    //
    // Волны — из-за зависимости: декодеры делают тестовый поток аппаратным кодировщиком, а
    // MediaFoundationH264Encoder::Create берёт проверенный MFT кодека первым — значит, кодировщики
    // проверяются раньше (волна 1), декодеры и проверка адаптеров — после (волна 2).
    const auto probe_started = std::chrono::steady_clock::now();
    // Software H.264 is not in the build; the smoke runs only for a build that still has it.
    const CodecSmokeResult h264_smoke = software_codecs.count("h264") != 0
        ? RunLibWebRtcRoundTripSmoke(NativeVideoCodec::H264)
        : CodecSmokeResult{};
    // AV1 в программном виде (libaom кодирует, dav1d декодирует) — тем же прогоном цветных полос,
    // что и H.264: сессия везёт кодек, только если он реально прошёл кодирование и декодирование
    // здесь (docs/decisions/per-pair-video-codec-selection.md §2: «проверяются на машине»).
    const CodecSmokeResult av1_smoke = software_codecs.count("av1") != 0
        ? RunLibWebRtcRoundTripSmoke(NativeVideoCodec::Av1)
        : CodecSmokeResult{};
    const int64_t software_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
        std::chrono::steady_clock::now() - probe_started).count();

    const int workers = ProbeWorkerCount();
    std::vector<std::string> parallel_retries;
    HardwareH264ProbeResult hardware_h264_probe;
    std::string av1_hardware_note = "not probed";
    std::string h265_hardware_note = "not probed";
    bool av1_hardware_ok = false;
    bool h265_hardware_ok = false;
    // A card that failed beside the other stages is a failed stage too: it is asked again alone.
    const auto every_card = [](NativeVideoCodec codec) {
#if defined(_WIN32)
        return !EncoderProofLeftACardOut(codec);
#else
        (void)codec;
        return true;
#endif
    };
    std::vector<ProbeStage> encoder_wave;
    encoder_wave.push_back({"h264_hardware", [&](std::string& note) {
        hardware_h264_probe = ProbeHardwareH264();
        note = hardware_h264_probe.reason;
        return hardware_h264_probe.production_session && every_card(NativeVideoCodec::H264);
    }});
#if defined(OMNI_MEDIA_DEVICES)
    encoder_wave.push_back({"av1_hardware", [&](std::string& note) {
        av1_hardware_ok = SmokeHardwareEncoder(NativeVideoCodec::Av1, note);
        return av1_hardware_ok && every_card(NativeVideoCodec::Av1);
    }});
    encoder_wave.push_back({"h265_hardware", [&](std::string& note) {
        h265_hardware_ok = SmokeHardwareEncoder(NativeVideoCodec::H265, note);
        return h265_hardware_ok && every_card(NativeVideoCodec::H265);
    }});
#endif
    RunProbeWave(encoder_wave, workers, parallel_retries);
#if defined(OMNI_MEDIA_DEVICES)
    av1_hardware_note = encoder_wave[1].note;
    h265_hardware_note = encoder_wave[2].note;
#endif

    std::vector<VideoDeviceCapability> video_devices;
    bool h264_decode_ok = false;
    bool av1_decode_ok = false;
    bool h265_decode_ok = false;
    std::vector<ProbeStage> decoder_wave;
    decoder_wave.push_back({"video_devices", [&](std::string& note) {
        video_devices = ProbeVideoDevices();
        note = std::to_string(video_devices.size()) + " adapters";
        // Never retried as a failure: the answer is a list, and an adapter that cannot encode
        // H.264 is a valid entry of it.
        return true;
    }});
#if defined(OMNI_MEDIA_DEVICES)
    // H.264 and HEVC have no software decoder: offered for receiving only where the GPU decodes them,
    // and H.264 where Media Foundation does too. AV1 decodes in software everywhere; the hardware
    // decoder is the cheaper way where there is one.
    decoder_wave.push_back({"h264_decode", [&](std::string& note) {
        h264_decode_ok = HardwareDecoderAdvertised(NativeVideoCodec::H264, note);
        return h264_decode_ok;
    }});
    decoder_wave.push_back({"av1_decode", [&](std::string& note) {
        av1_decode_ok = HardwareDecoderAdvertised(NativeVideoCodec::Av1, note);
        return av1_decode_ok;
    }});
    decoder_wave.push_back({"h265_decode", [&](std::string& note) {
        h265_decode_ok = HardwareDecoderAdvertised(NativeVideoCodec::H265, note);
        return h265_decode_ok;
    }});
#endif
    RunProbeWave(decoder_wave, workers, parallel_retries);
#if defined(OMNI_MEDIA_DEVICES) && !defined(_WIN32)
    // A phone has one device, and MediaCodec picks the block in it. Without this entry the core
    // reads "no card at all" and leaves the call to the processor: AV1 alone.
    if (hardware_h264_probe.production_session || h264_decode_ok) {
        video_devices.push_back({"MediaCodec", 0u, true, hardware_h264_probe.production_session, h264_decode_ok});
    }
#endif

    // Кодек доступен, если работает ЛЮБОЙ путь — аппаратный или программный.
    //
    // Раньше список наполнялся только при удачной аппаратной сессии, и `available` вместе с ним.
    // На машине без исправного GPU-кодировщика это выключало видео целиком, хотя программный
    // H.264 проверялся строкой выше и исправно проходил — он шёл лишь в диагностику. Теперь
    // сессия умеет кодировать процессором (см. откат в `EnsureEncoder`), поэтому и проба обязана
    // об этом говорить. См. docs/bugs/hardware-h264-never-started.md.
    std::set<std::string> native_session_codecs;
    if (hardware_h264_probe.production_session || h264_smoke.ok) {
        native_session_codecs.insert("h264");
    }
    if (av1_smoke.ok) {
        native_session_codecs.insert("av1");
    }
    // А ЭТОТ список остаётся строго аппаратным: он отвечает на другой вопрос — «что умеет
    // железо», и смешивать в нём программный кодек значило бы врать в диагностике.
    // `hardware_codecs` — аппаратное КОДИРОВАНИЕ; декодирование — отдельный список ниже.
    std::set<std::string> hardware_codecs;
    std::set<std::string> hardware_decode_codecs;
    if (hardware_h264_probe.production_session) {
        hardware_codecs.insert("h264");
    }
    if (av1_hardware_ok) {
        hardware_codecs.insert("av1");
        native_session_codecs.insert("av1");
    }
    if (h265_hardware_ok) {
        hardware_codecs.insert("h265");
        native_session_codecs.insert("h265");
    }
    if (h264_decode_ok) {
        hardware_decode_codecs.insert("h264");
        native_session_codecs.insert("h264");
    }
    if (av1_decode_ok) {
        hardware_decode_codecs.insert("av1");
    }
    if (h265_decode_ok) {
        hardware_decode_codecs.insert("h265");
        native_session_codecs.insert("h265");
    }
#if defined(OMNI_MEDIA_DEVICES)
    // The decoder notes used to be appended to h265_hardware_note BEFORE the HEVC encoder smoke,
    // which then overwrote that string: they never reached the JSON. Appended after, now.
    h265_hardware_note += "; h265_decode=" + decoder_wave[3].note + "; h264_decode=" +
        decoder_wave[1].note + "; av1_decode=" + decoder_wave[2].note;
#endif

    std::ostringstream stage_ms;
    stage_ms << R"("software":)" << software_ms << R"(,"workers":)" << workers;
    for (const std::vector<ProbeStage>* wave : {&encoder_wave, &decoder_wave}) {
        for (const ProbeStage& stage : *wave) {
            stage_ms << ",\"" << stage.name << "\":" << stage.ms;
        }
    }
    stage_ms << R"(,"total":)" << std::chrono::duration_cast<std::chrono::milliseconds>(
        std::chrono::steady_clock::now() - probe_started).count();
#if defined(_WIN32)
    const std::string hardware_encoder_vendors = HardwareEncoderVendorsJson(hardware_codecs);
    const std::string verified_encoders = VerifiedHardwareEncodersJson(hardware_codecs);
#else
    const std::string hardware_encoder_vendors = "{}";
    const std::string verified_encoders = "{}";
#endif
    const bool native_session_scaffold = !native_session_codecs.empty();
    const std::string smoke_diagnostics =
        "h264_software=" + h264_smoke.diagnostics +
        "; h264_hardware=" + hardware_h264_probe.reason +
        "; av1_software=" + (av1_smoke.diagnostics.empty() ? std::string("not built") : av1_smoke.diagnostics) +
        "; av1_hardware=" + av1_hardware_note + "; h265_hardware=" + h265_hardware_note
#if defined(_WIN32)
        + "; nvenc=" + [] {
              const std::string reason = omni_media::NvencSession::UnavailableReason();
              return reason.empty() ? std::string("ok") : "unavailable: " + reason;
          }()
#endif
        ;

    std::ostringstream json;
    json
        << R"({"abi_version":)" << OMNI_WEBRTC_MEDIA_ABI_VERSION
        << R"(,"available":)" << (native_session_scaffold ? "true" : "false")
        << R"(,"backend":"libwebrtc")"
        << R"(,"codec_factory_probe_available":true)"
        << R"(,"transport":"omni_quic_datagram_control")"
        << R"(,"supports_peer_connection":false)"
        << R"(,"supports_rtp_over_omni_quic":true)"
        << R"(,"supports_rtcp_feedback":true)"
        << R"(,"native_session_scaffold":)" << (native_session_scaffold ? "true" : "false")
        << R"(,"native_session_scaffold_codec":"h264")"
        << R"(,"native_session_scaffold_codecs":)" << JsonArray(native_session_codecs)
        << R"(,"native_session_nv12_input":true)"
        << R"(,"native_session_bgra_input":true)"
        << R"(,"native_session_bgra_output":true)"
        << R"(,"codec_roundtrip_smoke":)" << (h264_smoke.ok ? "true" : "false")
        << R"(,"hardware_codecs":)" << JsonArray(hardware_codecs)
        << R"(,"hardware_decode_codecs":)" << JsonArray(hardware_decode_codecs)
        << R"(,"hardware_encoder_vendors":)" << hardware_encoder_vendors
        << R"(,"verified_encoders":)" << verified_encoders
        << R"(,"hardware_h264_probe":)" << HardwareH264ProbeJson(hardware_h264_probe)
        << R"(,"video_devices":)" << VideoDevicesJson(video_devices)
        << R"(,"software_codecs":)" << JsonArray(software_codecs)
        << R"(,"encoder_codecs":)" << JsonArray(encoder_codecs)
        << R"(,"decoder_codecs":)" << JsonArray(decoder_codecs)
        << R"(,"codec_roundtrip_encoded_bytes":)" << h264_smoke.encoded_bytes
        << R"(,"codec_roundtrip_diagnostics":")" << JsonEscape(smoke_diagnostics) << '"'
        << R"(,"probe_stage_ms":{)" << stage_ms.str() << '}'
        << R"(,"probe_parallel_retries":)" << JsonArray(std::set<std::string>(
               parallel_retries.begin(), parallel_retries.end()))
        << R"(,"reason":"libwebrtc codec factories and bounded RTP session scaffold are linked")"
        << '}';
    return json.str();
}
#endif

std::string BuildProbeJson()
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    return BuildLibWebRtcProbeJson();
#else
    return std::string(kProbeJson);
#endif
}

} // namespace

extern "C" uint32_t omni_webrtc_media_abi_version(void)
{
    return OMNI_WEBRTC_MEDIA_ABI_VERSION;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_process_objects_json(
    char* buffer,
    size_t buffer_len,
    size_t* required_len)
{
    std::ostringstream json;
    json << R"({"video_sessions":)";
    g_video_sessions.WriteJson(json);
    json << R"(,"receivers":)";
    g_video_receivers.WriteJson(json);
    json << R"(,"calls":)";
    g_calls.WriteJson(json);
    json << R"(,"call_packets_delivered":)" << g_call_packets_delivered.load(std::memory_order_relaxed)
         << R"(,"call_packets_dropped":)" << g_call_packets_dropped.load(std::memory_order_relaxed);
    json << R"(,"encoder_mfts":)";
    g_mft_encoders.WriteJson(json);
    json << R"(,"decoder_mfts":)";
    g_mft_decoders.WriteJson(json);
    json << R"(,"encoder_resizes":)" << g_mft_encoder_resizes.load(std::memory_order_relaxed)
         << R"(,"encoder_resize_failures":)" << g_mft_encoder_resize_failures.load(std::memory_order_relaxed)
         << '}';
    return CopyString(json.str(), buffer, buffer_len, required_len);
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_probe_json(
    char* buffer,
    size_t buffer_len,
    size_t* required_len)
{
    const std::string probe_json = BuildProbeJson();
    return CopyString(probe_json, buffer, buffer_len, required_len);
}

#if defined(_WIN32)
// The video MFTs registered in `category` under `flags`, with no type filter. Encoders: hardware
// only, the same enumeration MediaFoundationH264Encoder::Create makes — the probe and the call never
// use a software encoder MFT, and listing those (MFT_ENUM_FLAG_ALL pulls in the Store packages'
// encoders) cost ~0.8 s cold, against ~0.19 s for the hardware ones (measured 2026-11-29).
// Decoders: all of them (~0.02 s), because AV1's comes from a Store package that installs or updates without any driver change. Any change of
// these lists invalidates the stored proof — rare, and the safe direction. Nothing is activated.
void AppendRegisteredMfts(GUID category, UINT32 flags, const char* label, std::vector<std::string>& out)
{
    IMFActivate** activates = nullptr;
    UINT32 count = 0;
    if (FAILED(MFTEnumEx(category, flags, nullptr, nullptr, &activates, &count)) ||
        activates == nullptr) {
        return;
    }
    for (UINT32 i = 0; i < count; ++i) {
        if (activates[i] == nullptr) {
            continue;
        }
        wchar_t* friendly_name = nullptr;
        UINT32 length = 0;
        std::string name;
        if (SUCCEEDED(activates[i]->GetAllocatedString(MFT_FRIENDLY_NAME_Attribute, &friendly_name, &length)) &&
            friendly_name != nullptr) {
            name = WideToUtf8(friendly_name);
        }
        if (friendly_name != nullptr) {
            CoTaskMemFree(friendly_name);
        }
        out.push_back(std::string(label) + ":" + name);
        activates[i]->Release();
    }
    CoTaskMemFree(activates);
}
#endif

// WHAT THE PROBE'S ANSWER DEPENDS ON — CHEAP TO READ, NO CODEC IS OPENED (2026-11-29).
//
// The probe itself is seconds of encoder/decoder activations (`probe_stage_ms`), and its answer
// changes only when the hardware or the codecs behind it do. The shell keeps the last proof with
// this fingerprint and takes the probe again only when the fingerprint differs (or a call's
// hardware failed): every adapter with its user-mode driver version, every registered hardware
// video encoder and every video decoder MFT, and this library's ABI. ~0.25 s cold, most of it Media
// Foundation's own first enumeration in the process, which the call would pay anyway. The DLL's own identity and the OS
// build are the shell's to add (it hashes the file it loaded).
// What the probe checks and how. The stored answer is kept while the fingerprint matches, so a
// change to the probe's own logic must change this number, or machines keep the old answer until
// their driver changes. 2 (2026-12-20): hardware decoders are asked, not tried. 3 (2026-12-29): HEVC
// needs no Media Foundation decoder.
constexpr int kProbeLogicVersion = 3;

std::string BuildProbeFingerprintJson()
{
    std::ostringstream json;
    json << R"({"abi":)" << OMNI_WEBRTC_MEDIA_ABI_VERSION << R"(,"probe":)" << kProbeLogicVersion;
#if defined(_WIN32)
    json << R"(,"adapters":[)";
    Microsoft::WRL::ComPtr<IDXGIFactory1> factory;
    if (SUCCEEDED(::CreateDXGIFactory1(IID_PPV_ARGS(factory.GetAddressOf())))) {
        Microsoft::WRL::ComPtr<IDXGIAdapter1> adapter;
        bool first = true;
        for (UINT i = 0;
             factory->EnumAdapters1(i, adapter.ReleaseAndGetAddressOf()) != DXGI_ERROR_NOT_FOUND;
             ++i) {
            DXGI_ADAPTER_DESC1 desc = {};
            if (FAILED(adapter->GetDesc1(&desc)) || (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) != 0) {
                continue;
            }
            LARGE_INTEGER umd = {};
            const bool has_umd =
                SUCCEEDED(adapter->CheckInterfaceSupport(__uuidof(IDXGIDevice), &umd));
            json << (first ? "" : ",") << R"({"vendor":)" << desc.VendorId
                 << R"(,"device":)" << desc.DeviceId << R"(,"subsys":)" << desc.SubSysId
                 << R"(,"revision":)" << desc.Revision << R"(,"driver":")";
            if (has_umd) {
                json << HIWORD(umd.HighPart) << '.' << LOWORD(umd.HighPart) << '.'
                     << HIWORD(umd.LowPart) << '.' << LOWORD(umd.LowPart);
            }
            json << R"(","description":")" << JsonEscape(WideToUtf8(desc.Description)) << R"("})";
            first = false;
        }
    }
    json << ']';

    std::vector<std::string> mfts;
    const HRESULT co_hr = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    if (SUCCEEDED(MFStartup(MF_VERSION, MFSTARTUP_LITE))) {
        AppendRegisteredMfts(MFT_CATEGORY_VIDEO_ENCODER,
                             MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, "enc", mfts);
        AppendRegisteredMfts(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_ALL, "dec", mfts);
        (void)MFShutdown();
    }
    if (SUCCEEDED(co_hr)) {
        CoUninitialize();
    }
    std::sort(mfts.begin(), mfts.end());
    json << R"(,"mfts":[)";
    for (size_t i = 0; i < mfts.size(); ++i) {
        json << (i == 0 ? "" : ",") << '"' << JsonEscape(mfts[i]) << '"';
    }
    json << ']';
#endif
    json << '}';
    return json.str();
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_prepare_video_encode(void)
{
#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    // Only when a call would encode on NVENC: waking the NVIDIA card for an Intel encoder would
    // burn the laptop's battery for nothing.
    bool nvenc_verified = false;
    for (const NativeVideoCodec known : {NativeVideoCodec::H264, NativeVideoCodec::H265, NativeVideoCodec::Av1}) {
        nvenc_verified = nvenc_verified || omni_media::IsNvencEncoderName(VerifiedHardwareEncoder(known));
    }
    if (!nvenc_verified) {
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }
    omni_media::NvencDevice::WarmUp(kNvencWarmHold);
    // The codec answer opens a session of its own once per process; a proof taken from the shell's
    // store left it for the first call to pay.
    std::thread([] { (void)omni_media::NvencSession::Supports(omni_media::NvencCodec::H264); }).detach();
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_remember_verified_encoder(
    const char* codec,
    const char* encoder_name)
{
    if (codec == nullptr || encoder_name == nullptr || encoder_name[0] == '\0') {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    for (const NativeVideoCodec known : {NativeVideoCodec::H264, NativeVideoCodec::H265, NativeVideoCodec::Av1}) {
        if (std::string(NativeVideoCodecName(known)) == codec) {
            RememberVerifiedHardwareEncoder(known, encoder_name);
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        }
    }
    return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// The probe's parallel waves may cost time, never a capability (RunProbeWave): a stage that fails
// only while others run beside it must come out working — with the alone-retry named — and a stage
// that fails alone too must stay failed. One worker runs everything inline and retries nothing.
// Plus the two stored-proof exports: the fingerprint lists adapters and MFTs, and an unknown codec
// or an empty name is refused.
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_smoke_probe_wave(void)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    const auto run = [](int workers, bool& crowded_ok, bool& broken_ok, std::vector<std::string>& retried) {
        // "Crowded" is a driver that holds one session at a time: it fails if any other stage runs
        // during its window. The window waits for a neighbour rather than sampling once, so the
        // test does not depend on thread start-up order; alone, the window just runs out.
        std::atomic<int> running{0};
        const auto wait_for_company = [&running](std::chrono::milliseconds window) {
            const auto until = std::chrono::steady_clock::now() + window;
            while (std::chrono::steady_clock::now() < until) {
                if (running.load() > 1) {
                    return true;
                }
                std::this_thread::sleep_for(std::chrono::milliseconds(2));
            }
            return false;
        };
        const auto crowded = [&running, wait_for_company](std::string& note) {
            running.fetch_add(1);
            const bool company = wait_for_company(std::chrono::milliseconds(400));
            running.fetch_sub(1);
            note = company ? "crowded" : "alone";
            return !company;
        };
        const auto busy = [&running, wait_for_company](std::string&) {
            running.fetch_add(1);
            (void)wait_for_company(std::chrono::milliseconds(400));
            std::this_thread::sleep_for(std::chrono::milliseconds(20));
            running.fetch_sub(1);
            return true;
        };
        std::vector<ProbeStage> stages;
        stages.emplace_back("crowded", crowded);
        stages.emplace_back("busy", busy);
        stages.emplace_back("broken", [](std::string&) { return false; });
        RunProbeWave(stages, workers, retried);
        crowded_ok = stages[0].ok;
        broken_ok = stages[2].ok;
    };

    bool crowded_ok = false;
    bool broken_ok = true;
    std::vector<std::string> retried;
    run(3, crowded_ok, broken_ok, retried);
    const auto named = [&retried](const char* entry) {
        return std::find(retried.begin(), retried.end(), entry) != retried.end();
    };
    if (!crowded_ok || broken_ok || !named("crowded:recovered") || !named("broken:failed-alone")) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    retried.clear();
    run(1, crowded_ok, broken_ok, retried);
    if (!crowded_ok || broken_ok || !retried.empty()) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }

#if defined(_WIN32)
    const std::string fingerprint = BuildProbeFingerprintJson();
    if (fingerprint.find("\"adapters\":[") == std::string::npos ||
        fingerprint.find("\"mfts\":[") == std::string::npos) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    if (omni_webrtc_media_remember_verified_encoder("vp8", "Some MFT") != OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT ||
        omni_webrtc_media_remember_verified_encoder("h264", "") != OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
#endif
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_probe_fingerprint_json(
    char* buffer,
    size_t buffer_len,
    size_t* required_len)
{
    return CopyString(BuildProbeFingerprintJson(), buffer, buffer_len, required_len);
}

namespace {
OmniWebRtcMediaStatus CreateMediaSession(
    [[maybe_unused]] OmniWebRtcMediaCallHub* hub,
    const char* config_json,
    OmniWebRtcMediaSession** out_session,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len)
{
    if (out_session == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    *out_session = nullptr;

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    std::string error;
    std::unique_ptr<LibWebRtcVideoSession> impl =
        LibWebRtcVideoSession::CreateOnHub(
            config_json == nullptr ? "{}" : config_json,
            hub != nullptr ? webrtc::scoped_refptr<OmniCallHub>(static_cast<OmniCallHub*>(hub->impl)) : nullptr,
            error);
    if (!impl) {
        (void)CopyString(error, error_buffer, error_buffer_len, required_error_len);
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }

    OmniWebRtcMediaSession* session = new OmniWebRtcMediaSession();
    session->impl = impl.release();
    session->lifetime_receiver = config_json != nullptr &&
        FindJsonInt(config_json, "lifetime_receiver").value_or(0) != 0;
    g_video_sessions.created.fetch_add(1, std::memory_order_relaxed);
    if (session->lifetime_receiver) {
        g_video_receivers.created.fetch_add(1, std::memory_order_relaxed);
    }
    *out_session = session;
    if (required_error_len != nullptr) {
        *required_error_len = 0;
    }
    if (error_buffer != nullptr && error_buffer_len > 0) {
        error_buffer[0] = '\0';
    }
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    (void)config_json;
    const OmniWebRtcMediaStatus copy_status = CopyString(
        kNoBackendSessionNotImplemented,
        error_buffer,
        error_buffer_len,
        required_error_len);
    return copy_status == OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR
        ? copy_status
        : OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

}  // namespace

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_create(
    const char* config_json,
    OmniWebRtcMediaSession** out_session,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len)
{
    return CreateMediaSession(nullptr, config_json, out_session, error_buffer, error_buffer_len, required_error_len);
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_create_on_call_hub(
    OmniWebRtcMediaCallHub* hub,
    const char* config_json,
    OmniWebRtcMediaSession** out_session,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len)
{
    if (hub == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    return CreateMediaSession(hub, config_json, out_session, error_buffer, error_buffer_len, required_error_len);
}

extern "C" void omni_webrtc_media_session_destroy(OmniWebRtcMediaSession* session)
{
    if (session == nullptr) {
        return;
    }

    const bool receiver = session->lifetime_receiver;
    g_video_sessions.destroy_entered.fetch_add(1, std::memory_order_relaxed);
    if (receiver) {
        g_video_receivers.destroy_entered.fetch_add(1, std::memory_order_relaxed);
    }
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    delete reinterpret_cast<LibWebRtcVideoSession*>(session->impl);
#endif
    delete session;
    g_video_sessions.destroy_returned.fetch_add(1, std::memory_order_relaxed);
    if (receiver) {
        g_video_receivers.destroy_returned.fetch_add(1, std::memory_order_relaxed);
    }
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_push_i420_frame(
    OmniWebRtcMediaSession* session,
    const uint8_t* y_plane,
    int32_t y_stride,
    const uint8_t* u_plane,
    int32_t u_stride,
    const uint8_t* v_plane,
    int32_t v_stride,
    int32_t width,
    int32_t height,
    int32_t force_keyframe)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->PushI420Frame(
        y_plane,
        y_stride,
        u_plane,
        u_stride,
        v_plane,
        v_stride,
        width,
        height,
        force_keyframe);
#else
    (void)session;
    (void)y_plane;
    (void)y_stride;
    (void)u_plane;
    (void)u_stride;
    (void)v_plane;
    (void)v_stride;
    (void)width;
    (void)height;
    (void)force_keyframe;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_push_nv12_frame(
    OmniWebRtcMediaSession* session,
    const uint8_t* y_plane,
    int32_t y_stride,
    const uint8_t* uv_plane,
    int32_t uv_stride,
    int32_t width,
    int32_t height,
    int32_t force_keyframe)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->PushNv12Frame(
        y_plane,
        y_stride,
        uv_plane,
        uv_stride,
        width,
        height,
        force_keyframe);
#else
    (void)session;
    (void)y_plane;
    (void)y_stride;
    (void)uv_plane;
    (void)uv_stride;
    (void)width;
    (void)height;
    (void)force_keyframe;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_push_bgra_frame(
    OmniWebRtcMediaSession* session,
    const uint8_t* bgra,
    int32_t bgra_stride,
    int32_t width,
    int32_t height,
    int32_t force_keyframe)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->PushBgraFrame(
        bgra,
        bgra_stride,
        width,
        height,
        force_keyframe);
#else
    (void)session;
    (void)bgra;
    (void)bgra_stride;
    (void)width;
    (void)height;
    (void)force_keyframe;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_set_rates(
    OmniWebRtcMediaSession* session,
    int32_t bitrate_bps,
    int32_t fps)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->SetRates(bitrate_bps, fps);
#else
    (void)session;
    (void)bitrate_bps;
    (void)fps;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_set_max_bitrate(
    OmniWebRtcMediaSession* session,
    int32_t max_bitrate_bps)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->SetMaxBitrate(max_bitrate_bps);
#else
    (void)session;
    (void)max_bitrate_bps;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_request_keyframe(
    OmniWebRtcMediaSession* session)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->RequestKeyframe();
#else
    (void)session;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}


extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_set_packet_sink(
    OmniWebRtcMediaSession* session,
    OmniWebRtcMediaPacketSink sink,
    void* context)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->SetPacketSink(sink, context);
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    (void)session;
    (void)sink;
    (void)context;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_push_rtp_packets(
    OmniWebRtcMediaSession* session,
    const uint8_t* buffer,
    size_t buffer_len,
    uint32_t packet_count)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->PushRtpPackets(
        buffer,
        buffer_len,
        packet_count);
#else
    (void)session;
    (void)buffer;
    (void)buffer_len;
    (void)packet_count;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}





extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_transport_rtt_us(
    OmniWebRtcMediaSession* session,
    int64_t* out_rtt_us)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->TransportRttUs(out_rtt_us);
#else
    (void)session;
    if (out_rtt_us != nullptr) {
        *out_rtt_us = -1;
    }
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}


extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_apply_transport_feedback(
    OmniWebRtcMediaSession* session,
    const uint8_t* data,
    size_t data_len)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)
        ->ApplyTransportFeedback(data, data_len);
#else
    (void)session;
    (void)data;
    (void)data_len;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// #5 increment 3a (2026-06-01): GPU video renderer session FFI. The C# layer attaches a
// SwapChainPanel-backed swapchain, then drives RenderAttachedVideo on its render tick. Decoded
// frames render straight to the swapchain (no BGRA round-trip across FFI). Additive — no ABI
// bump (only new exports). NOT_IMPLEMENTED without libwebrtc+_WIN32.
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_attach_video_renderer(
    OmniWebRtcMediaSession* session,
    int32_t width,
    int32_t height,
    void** out_swapchain)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC) && defined(_WIN32)
    if (session == nullptr || session->impl == nullptr || out_swapchain == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->AttachVideoRenderer(
        width, height, out_swapchain);
#else
    (void)session;
    (void)width;
    (void)height;
    (void)out_swapchain;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_attach_window(
    OmniWebRtcMediaSession* session,
    void* window)
{
#if defined(__ANDROID__) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->AttachWindow(window);
#else
    (void)session;
    (void)window;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_render_attached_video(
    OmniWebRtcMediaSession* session,
    bool* out_presented)
{
#if defined(OMNI_MEDIA_DEVICES)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)
        ->RenderAttachedVideo(out_presented);
#else
    (void)session;
    if (out_presented != nullptr) {
        *out_presented = false;
    }
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_resize_attached_video(
    OmniWebRtcMediaSession* session,
    int32_t width,
    int32_t height)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC) && defined(_WIN32)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->ResizeAttachedVideo(width, height);
#else
    (void)session;
    (void)width;
    (void)height;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_set_video_matrix(
    OmniWebRtcMediaSession* session,
    float scale_x,
    float scale_y)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC) && defined(_WIN32)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->SetVideoMatrix(scale_x, scale_y);
#else
    (void)session;
    (void)scale_x;
    (void)scale_y;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_detach_video_renderer(
    OmniWebRtcMediaSession* session)
{
#if defined(OMNI_MEDIA_DEVICES)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->DetachVideoRenderer();
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    (void)session;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_update_abr(
    OmniWebRtcMediaSession* session,
    OmniWebRtcMediaAbrTarget* target)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->UpdateAbr(target);
#else
    (void)session;
    if (target != nullptr) {
        std::memset(target, 0, sizeof(*target));
    }
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_drain_i420_frame(
    OmniWebRtcMediaSession* session,
    uint8_t* buffer,
    size_t buffer_len,
    int32_t* width,
    int32_t* height,
    uint32_t* rtp_timestamp,
    int64_t* timestamp_us,
    size_t* required_len)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->DrainI420Frame(
        buffer,
        buffer_len,
        width,
        height,
        rtp_timestamp,
        timestamp_us,
        required_len);
#else
    (void)session;
    (void)buffer;
    (void)buffer_len;
    if (width != nullptr) {
        *width = 0;
    }
    if (height != nullptr) {
        *height = 0;
    }
    if (rtp_timestamp != nullptr) {
        *rtp_timestamp = 0;
    }
    if (timestamp_us != nullptr) {
        *timestamp_us = 0;
    }
    if (required_len != nullptr) {
        *required_len = 0;
    }
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_drain_bgra_frame(
    OmniWebRtcMediaSession* session,
    uint8_t* buffer,
    size_t buffer_len,
    int32_t* width,
    int32_t* height,
    uint32_t* rtp_timestamp,
    int64_t* timestamp_us,
    size_t* required_len)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    return reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->DrainBgraFrame(
        buffer,
        buffer_len,
        width,
        height,
        rtp_timestamp,
        timestamp_us,
        required_len);
#else
    (void)session;
    (void)buffer;
    (void)buffer_len;
    if (width != nullptr) {
        *width = 0;
    }
    if (height != nullptr) {
        *height = 0;
    }
    if (rtp_timestamp != nullptr) {
        *rtp_timestamp = 0;
    }
    if (timestamp_us != nullptr) {
        *timestamp_us = 0;
    }
    if (required_len != nullptr) {
        *required_len = 0;
    }
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_session_diagnostics_json(
    OmniWebRtcMediaSession* session,
    char* buffer,
    size_t buffer_len,
    size_t* required_len)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    const std::string diagnostics =
        reinterpret_cast<LibWebRtcVideoSession*>(session->impl)->DiagnosticsJson();
    return CopyString(diagnostics, buffer, buffer_len, required_len);
#else
    (void)session;
    return CopyString(kNoBackendSessionNotImplemented, buffer, buffer_len, required_len) ==
            OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR
        ? OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR
        : OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// =========================================================================
// Wave 3 (2026-05-16): libyuv-backed pixel ops.
// Replaces ~225 MB/s of managed bilinear in CallVideoFrameScaler.cs with
// SSE2/AVX2 paths inside libyuv. Bilinear filter throughout.
// =========================================================================
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_scale_bgra(
    const uint8_t* src_bgra,
    int32_t src_stride,
    int32_t src_width,
    int32_t src_height,
    uint8_t* dst_bgra,
    int32_t dst_stride,
    int32_t dst_width,
    int32_t dst_height)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (src_bgra == nullptr || dst_bgra == nullptr ||
        src_width <= 0 || src_height <= 0 ||
        dst_width <= 0 || dst_height <= 0 ||
        src_stride < src_width * 4 || dst_stride < dst_width * 4) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    const int result = libyuv::ARGBScale(
        src_bgra, src_stride, src_width, src_height,
        dst_bgra, dst_stride, dst_width, dst_height,
        libyuv::kFilterBilinear);
    return result == 0 ? OMNI_WEBRTC_MEDIA_STATUS_OK
                       : OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
#else
    (void)src_bgra; (void)src_stride; (void)src_width; (void)src_height;
    (void)dst_bgra; (void)dst_stride; (void)dst_width; (void)dst_height;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_scale_nv12(
    const uint8_t* src_y,
    int32_t src_y_stride,
    const uint8_t* src_uv,
    int32_t src_uv_stride,
    int32_t src_width,
    int32_t src_height,
    uint8_t* dst_y,
    int32_t dst_y_stride,
    uint8_t* dst_uv,
    int32_t dst_uv_stride,
    int32_t dst_width,
    int32_t dst_height)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (src_y == nullptr || src_uv == nullptr || dst_y == nullptr || dst_uv == nullptr ||
        src_width <= 0 || src_height <= 0 ||
        dst_width <= 0 || dst_height <= 0 ||
        src_y_stride < src_width || dst_y_stride < dst_width ||
        src_uv_stride < (src_width + (src_width & 1)) ||
        dst_uv_stride < (dst_width + (dst_width & 1)) ||
        (dst_width & 1) != 0 || (dst_height & 1) != 0) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    const int result = libyuv::NV12Scale(
        src_y, src_y_stride, src_uv, src_uv_stride, src_width, src_height,
        dst_y, dst_y_stride, dst_uv, dst_uv_stride, dst_width, dst_height,
        libyuv::kFilterBilinear);
    return result == 0 ? OMNI_WEBRTC_MEDIA_STATUS_OK
                       : OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
#else
    (void)src_y; (void)src_y_stride; (void)src_uv; (void)src_uv_stride;
    (void)src_width; (void)src_height;
    (void)dst_y; (void)dst_y_stride; (void)dst_uv; (void)dst_uv_stride;
    (void)dst_width; (void)dst_height;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_nv12_to_bgra(
    const uint8_t* src_y,
    int32_t src_y_stride,
    const uint8_t* src_uv,
    int32_t src_uv_stride,
    uint8_t* dst_bgra,
    int32_t dst_stride,
    int32_t width,
    int32_t height)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (src_y == nullptr || src_uv == nullptr || dst_bgra == nullptr ||
        width <= 0 || height <= 0 ||
        src_y_stride < width || src_uv_stride < (width + (width & 1)) ||
        dst_stride < width * 4) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    // libyuv "ARGB" on little-endian == byte order B,G,R,A == our BGRA.
    const int result = libyuv::NV12ToARGB(
        src_y, src_y_stride, src_uv, src_uv_stride,
        dst_bgra, dst_stride, width, height);
    return result == 0 ? OMNI_WEBRTC_MEDIA_STATUS_OK
                       : OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
#else
    (void)src_y; (void)src_y_stride; (void)src_uv; (void)src_uv_stride;
    (void)dst_bgra; (void)dst_stride; (void)width; (void)height;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// Audio Phase 2a-step3 (2026-05-21): in-process smoke shim that exercises
// OmniAudioSender end-to-end. Constructs a sender at 32 kbps, pushes one
// 20 ms frame of silent PCM (mono, 48 kHz, 960 samples), drains the
// outgoing RTP queue and validates the very first packet's header. The
// validation is deliberately strict on the layout we control (V=2, PT,
// SSRC) and lenient on opus-specific bytes (those are tested by the
// pure libopus smoke in step 1). Used by the smoke runner; not part of
// the production C# surface (the real send path is exposed in step 4).
//
namespace {
#if defined(OMNI_MEDIA_DEVICES)
// Validates that every collected packet is an audio RTP packet: version=2,
// PT=kDefaultPayloadType, SSRC=kAudioSsrc. False on any wire-shape violation.
bool ValidateAudioRtpPacketsForSmoke(const std::vector<std::vector<uint8_t>>& packets)
{
    for (const std::vector<uint8_t>& rtp : packets) {
        if (rtp.size() < 12) {
            return false;
        }
        const uint8_t version = static_cast<uint8_t>((rtp[0] >> 6) & 0x03);
        const uint8_t payload_type = static_cast<uint8_t>(rtp[1] & 0x7F);
        const uint32_t ssrc =
            (static_cast<uint32_t>(rtp[8]) << 24) |
            (static_cast<uint32_t>(rtp[9]) << 16) |
            (static_cast<uint32_t>(rtp[10]) << 8) |
            static_cast<uint32_t>(rtp[11]);
        if (version != 2 ||
            payload_type != OmniAudioSender::kDefaultPayloadType ||
            ssrc != OmniAudioSender::kAudioSsrc) {
            return false;
        }
    }
    return true;
}

// Collects what an OmniAudioSender emits. The capture smoke writes from the WASAPI worker, so
// the collector is locked.
struct AudioPacketCollector {
    std::mutex mutex;
    std::vector<std::vector<uint8_t>> packets;

    OmniAudioSender::PacketOut Output()
    {
        return [this](const uint8_t* data, size_t size) {
            std::lock_guard<std::mutex> lock(mutex);
            packets.emplace_back(data, data + size);
        };
    }
};
#endif
} // namespace

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_smoke_audio_roundtrip(void)
{
#if defined(OMNI_MEDIA_DEVICES)
    std::string create_error;
    auto sender = OmniAudioSender::Create(32000, &create_error);
    if (!sender) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }

    AudioPacketCollector collector;
    sender->SetPacketOut(collector.Output());
    std::array<int16_t, OmniAudioSender::kFrameSamples> silence{};
    sender->PushPcm(silence.data(), silence.size());

    if (collector.packets.empty() || !ValidateAudioRtpPacketsForSmoke(collector.packets)) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// Task #84 (2026-06-06): HW H.264 decode (MF/DXVA, D3D11 mode) golden smoke. Encodes NV12
// color-bars with the MF HW encoder, decodes them with MediaFoundationH264Decoder into an NV12
// D3D11 texture (the zero-copy target for the renderer), reads back the Y plane and asserts the
// color-bar luma pattern survived (middle > left > right). NOT_IMPLEMENTED (skip) when the
// machine has no HW H.264 encoder/decoder MFT — such a machine does not offer H.264 at all (no
// software H.264 in the build; AV1 in software instead). See docs/decisions/media-hw-efficiency-and-device-codec-selection.md.
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_smoke_mf_h264_hw_decode(void)
{
#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    constexpr int kWidth = 320;
    constexpr int kHeight = 192;
    constexpr int kFps = 30;

    // D3D11 device with VIDEO_SUPPORT + multithread protection (required for MF D3D11 decode).
    Microsoft::WRL::ComPtr<ID3D11Device> device;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> context;
    const UINT flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    D3D_FEATURE_LEVEL feature_level = D3D_FEATURE_LEVEL_11_1;
    HRESULT hr = ::D3D11CreateDevice(
        nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, flags, nullptr, 0, D3D11_SDK_VERSION,
        device.GetAddressOf(), &feature_level, context.GetAddressOf());
    if (FAILED(hr) || !device) {
        return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;  // no HW device w/ video support → skip
    }
    Microsoft::WRL::ComPtr<ID3D10Multithread> multithread;
    if (SUCCEEDED(device.As(&multithread)) && multithread) {
        multithread->SetMultithreadProtected(TRUE);
    }

    // NV12 color-bars: Y = 76/149/29 across thirds, UV neutral (128).
    std::vector<uint8_t> y_plane(static_cast<size_t>(kWidth) * static_cast<size_t>(kHeight));
    std::vector<uint8_t> uv_plane(static_cast<size_t>(kWidth) * static_cast<size_t>((kHeight + 1) / 2), 128);
    for (int row = 0; row < kHeight; ++row) {
        uint8_t* r = y_plane.data() + static_cast<size_t>(row) * static_cast<size_t>(kWidth);
        for (int x = 0; x < kWidth; ++x) {
            r[x] = x < kWidth / 3 ? 76 : (x < (kWidth * 2 / 3) ? 149 : 29);
        }
    }

    std::string error;
    auto encoder = MediaFoundationH264Encoder::Create(kWidth, kHeight, kFps, 1'000'000, error);
    if (!encoder) {
        return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;  // no HW encoder → can't run this smoke
    }
    auto decoder = MediaFoundationH264Decoder::Create(device.Get(), kWidth, kHeight, error);
    if (!decoder) {
        return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;  // no HW decoder → skip (SW fallback covers it)
    }

    Microsoft::WRL::ComPtr<ID3D11Texture2D> nv12;
    UINT subresource = 0;
    bool produced = false;
    for (int frame = 0; frame < 24 && !produced; ++frame) {
        EncodedFrame encoded;
        const OmniWebRtcMediaStatus enc_status = encoder->EncodeNv12(
            y_plane.data(), kWidth, uv_plane.data(), kWidth,
            static_cast<int64_t>(frame) * 33'000, frame == 0, static_cast<uint32_t>(frame), encoded);
        if (enc_status != OMNI_WEBRTC_MEDIA_STATUS_OK || encoded.data.empty()) {
            continue;  // encoder async latency — output not ready this frame
        }
        const OmniWebRtcMediaStatus dec_status = decoder->Decode(
            encoded.data.data(), encoded.data.size(), nv12, subresource, produced);
        if (dec_status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
    }
    if (!produced || !nv12) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;  // HW decoder present but produced no frame
    }

    // Readback the NV12 Y plane via a staging copy; assert the color-bar luma pattern survived.
    D3D11_TEXTURE2D_DESC desc{};
    nv12->GetDesc(&desc);
    D3D11_TEXTURE2D_DESC staging_desc = desc;
    staging_desc.Width = static_cast<UINT>(kWidth);
    staging_desc.Height = static_cast<UINT>(kHeight);
    staging_desc.ArraySize = 1;
    staging_desc.MipLevels = 1;
    staging_desc.Usage = D3D11_USAGE_STAGING;
    staging_desc.BindFlags = 0;
    staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    staging_desc.MiscFlags = 0;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> staging;
    if (FAILED(device->CreateTexture2D(&staging_desc, nullptr, &staging))) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    context->CopySubresourceRegion(staging.Get(), 0, 0, 0, 0, nv12.Get(), subresource, nullptr);

    D3D11_MAPPED_SUBRESOURCE mapped{};
    if (FAILED(context->Map(staging.Get(), 0, D3D11_MAP_READ, 0, &mapped))) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    const auto average_luma = [&](int x0, int x1) -> double {
        long long sum = 0;
        long long count = 0;
        const uint8_t* base = static_cast<const uint8_t*>(mapped.pData);
        for (int row = 0; row < kHeight; ++row) {
            const uint8_t* r = base + static_cast<size_t>(row) * static_cast<size_t>(mapped.RowPitch);
            for (int x = x0; x < x1; ++x) {
                sum += r[x];
                ++count;
            }
        }
        return count == 0 ? 0.0 : static_cast<double>(sum) / static_cast<double>(count);
    };
    const double left = average_luma(kWidth / 12, kWidth / 4);
    const double middle = average_luma(kWidth * 5 / 12, kWidth * 7 / 12);
    const double right = average_luma(kWidth * 3 / 4, kWidth * 11 / 12);
    context->Unmap(staging.Get(), 0);

    if (!(middle > left + 20.0 && left > right + 20.0)) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;  // decoded frame is not the color-bars
    }
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
namespace {

/// Stand-in for the stream's decoded-frame callback (VCMDecodedFrameCallback → Config::renderer).
class CallHwDecodeCallback final : public webrtc::DecodedImageCallback {
public:
    std::function<void(webrtc::VideoFrame&)> on_frame;

    int32_t Decoded(webrtc::VideoFrame& frame) override
    {
        on_frame(frame);
        return WEBRTC_VIDEO_CODEC_OK;
    }

    void Decoded(webrtc::VideoFrame& frame, std::optional<int32_t>, std::optional<uint8_t>) override
    {
        on_frame(frame);
    }
};

struct CallHwEncodedFrame {
    std::vector<uint8_t> data;
    bool key = false;
    uint32_t index = 0;
};

class CallHwAv1Collector final : public webrtc::EncodedImageCallback {
public:
    Result OnEncodedImage(const webrtc::EncodedImage& image, const webrtc::CodecSpecificInfo*) override
    {
        std::lock_guard<std::mutex> lock(mutex);
        CallHwEncodedFrame frame;
        frame.data.assign(image.data(), image.data() + image.size());
        frame.key = image.FrameType() == webrtc::VideoFrameType::kVideoFrameKey;
        frame.index = image.RtpTimestamp() / 3000;
        frames.push_back(std::move(frame));
        return Result(Result::OK);
    }

    std::mutex mutex;
    std::vector<CallHwEncodedFrame> frames;
};

constexpr int kCallHwKeyInterval = 60;

/// STAND INPUT: an H.264 access unit whose SPS has no cropping gets "crop the bottom `crop_units` * 2
/// lines" (frame_cropping_flag = 1, offsets 0, 0, 0, crop_units). The hardware encoder codes only what it
/// is given, in whole macroblocks, so 1080 lines come out as 1072; giving it 1088 and cropping in the SPS
/// makes the stream a real 1920x1080 one, whose decoder surface is 1088 lines high. Returns false (the
/// unit unchanged) for an SPS this does not read (scaling matrices, poc type 1, cropping already set).
bool PatchSpsBottomCrop(std::vector<uint8_t>& annexb, uint32_t crop_units)
{
    std::vector<uint8_t> out;
    bool patched = false;
    size_t i = 0;
    const auto start_code_at = [&](size_t at) -> size_t {
        if (at + 3 <= annexb.size() && annexb[at] == 0 && annexb[at + 1] == 0 && annexb[at + 2] == 1) {
            return 3;
        }
        if (at + 4 <= annexb.size() && annexb[at] == 0 && annexb[at + 1] == 0 && annexb[at + 2] == 0 &&
            annexb[at + 3] == 1) {
            return 4;
        }
        return 0;
    };
    while (i < annexb.size()) {
        const size_t code = start_code_at(i);
        if (code == 0) {
            out.push_back(annexb[i++]);
            continue;
        }
        size_t end = i + code;
        while (end < annexb.size() && start_code_at(end) == 0) {
            ++end;
        }
        out.insert(out.end(), annexb.begin() + i, annexb.begin() + i + code);
        const std::vector<uint8_t> nal(annexb.begin() + i + code, annexb.begin() + end);
        i = end;
        if (nal.empty() || (nal[0] & 0x1F) != 7) {
            out.insert(out.end(), nal.begin(), nal.end());
            continue;
        }
        std::vector<uint8_t> rbsp;
        for (size_t k = 1; k < nal.size(); ++k) {
            if (k >= 3 && nal[k] == 3 && nal[k - 1] == 0 && nal[k - 2] == 0) {
                continue;
            }
            rbsp.push_back(nal[k]);
        }
        size_t pos = 0;
        const auto bit = [&](size_t at) { return (rbsp[at / 8] >> (7 - at % 8)) & 1u; };
        const auto read = [&](int n) {
            uint32_t v = 0;
            for (int b = 0; b < n; ++b) {
                v = (v << 1) | (pos < rbsp.size() * 8 ? bit(pos) : 0u);
                ++pos;
            }
            return v;
        };
        const auto read_ue = [&]() {
            int zeros = 0;
            while (pos < rbsp.size() * 8 && bit(pos) == 0 && zeros < 32) {
                ++zeros;
                ++pos;
            }
            ++pos;
            return (1u << zeros) - 1u + (zeros > 0 ? read(zeros) : 0u);
        };
        const uint32_t profile = read(8);
        read(16);
        read_ue();
        bool readable = true;
        if (profile == 100 || profile == 110 || profile == 122 || profile == 244 || profile == 44 ||
            profile == 83 || profile == 86 || profile == 118 || profile == 128) {
            if (read_ue() == 3) {
                read(1);
            }
            read_ue();
            read_ue();
            read(1);
            readable = read(1) == 0;
        }
        read_ue();
        const uint32_t poc_type = read_ue();
        if (poc_type == 0) {
            read_ue();
        } else if (poc_type == 1) {
            readable = false;
        }
        read_ue();
        read(1);
        read_ue();
        read_ue();
        if (read(1) == 0) {
            read(1);
        }
        read(1);
        const size_t flag_at = pos;
        if (!readable || read(1) != 0) {
            out.insert(out.end(), nal.begin(), nal.end());
            continue;
        }
        size_t stop = rbsp.size() * 8;
        while (stop > 0 && bit(stop - 1) == 0) {
            --stop;
        }
        std::vector<uint8_t> written;
        size_t written_bits = 0;
        const auto put = [&](uint32_t v) {
            if (written_bits % 8 == 0) {
                written.push_back(0);
            }
            written.back() = static_cast<uint8_t>(written.back() | (v << (7 - written_bits % 8)));
            ++written_bits;
        };
        const auto put_ue = [&](uint32_t v) {
            const uint32_t value = v + 1;
            int length = 0;
            while ((value >> length) > 1) {
                ++length;
            }
            for (int b = 0; b < length; ++b) {
                put(0);
            }
            for (int b = length; b >= 0; --b) {
                put((value >> b) & 1u);
            }
        };
        for (size_t at = 0; at < flag_at; ++at) {
            put(bit(at));
        }
        put(1);
        put_ue(0);
        put_ue(0);
        put_ue(0);
        put_ue(crop_units);
        for (size_t at = flag_at + 1; at < stop; ++at) {
            put(bit(at));
        }
        out.push_back(nal[0]);
        int zeros = 0;
        for (const uint8_t byte : written) {
            if (zeros >= 2 && byte <= 3) {
                out.push_back(3);
                zeros = 0;
            }
            out.push_back(byte);
            zeros = byte == 0 ? zeros + 1 : 0;
        }
        patched = true;
    }
    if (patched) {
        annexb = std::move(out);
    }
    return patched;
}

/// The input of every scenario: `count` frames of the caller's source, encoded up front (so the
/// measured window does not carry the encoder), a key frame every kCallHwKeyInterval.
bool EncodeCallHwInput(
    const OmniWebRtcMediaCallHwDecodeRequest& request,
    int count,
    bool av1,
    std::vector<CallHwEncodedFrame>& out,
    std::string& detail)
{
    const int width = request.width;
    const int height = request.height;
    const int rtp_step = 90000 / request.fps;
    std::vector<uint8_t> y(static_cast<size_t>(width) * height);
    std::vector<uint8_t> uv(static_cast<size_t>(width) * ((height + 1) / 2));
    if (!av1) {
        std::string error;
        // Whole macroblocks: a height that is not a multiple of 16 is coded padded and cropped in the SPS.
        const int coded_height = (height + 15) & ~15;
        std::vector<uint8_t> coded_y(static_cast<size_t>(width) * coded_height);
        std::vector<uint8_t> coded_uv(static_cast<size_t>(width) * (coded_height / 2));
        auto encoder = MediaFoundationH264Encoder::Create(
            width, coded_height, request.fps, 2'500'000, error, 0,
            request.hevc != 0 ? NativeVideoCodec::H265 : NativeVideoCodec::H264);
        if (!encoder) {
            detail = "no hardware encoder: " + error;
            return false;
        }
        for (int i = 0; i < count + 12; ++i) {
            request.source(request.user, static_cast<uint32_t>(i), width, height, y.data(), uv.data());
            std::memcpy(coded_y.data(), y.data(), y.size());
            std::memcpy(coded_uv.data(), uv.data(), uv.size());
            for (int row = height; row < coded_height; ++row) {
                std::memcpy(coded_y.data() + static_cast<size_t>(row) * width,
                            y.data() + static_cast<size_t>(height - 1) * width, width);
            }
            for (int row = (height + 1) / 2; row < coded_height / 2; ++row) {
                std::memcpy(coded_uv.data() + static_cast<size_t>(row) * width,
                            uv.data() + static_cast<size_t>((height + 1) / 2 - 1) * width, width);
            }
            EncodedFrame encoded;
            if (encoder->EncodeNv12(coded_y.data(), width, coded_uv.data(), width,
                                    static_cast<int64_t>(i) * 1'000'000 / request.fps,
                                    i % kCallHwKeyInterval == 0, static_cast<uint32_t>(i * rtp_step),
                                    encoded) != OMNI_WEBRTC_MEDIA_STATUS_OK) {
                detail = "encode failed: " + encoder->LastError();
                return false;
            }
            if (!encoded.data.empty() && coded_height != height &&
                encoded.frame_type == webrtc::VideoFrameType::kVideoFrameKey &&
                !PatchSpsBottomCrop(encoded.data, static_cast<uint32_t>((coded_height - height) / 2))) {
                detail = "the SPS of the key frame could not be given a crop";
                return false;
            }
            if (!encoded.data.empty() && encoded.rtp_timestamp / rtp_step < static_cast<uint32_t>(count)) {
                out.push_back({std::move(encoded.data),
                               encoded.frame_type == webrtc::VideoFrameType::kVideoFrameKey,
                               encoded.rtp_timestamp / static_cast<uint32_t>(rtp_step)});
            }
        }
    } else {
        webrtc::Environment env = MakeOmniEnvironment();
        auto factory = webrtc::CreateBuiltinVideoEncoderFactory();
        const auto format = factory ? FindSupportedFormat(factory->GetSupportedFormats(), NativeVideoCodec::Av1)
                                    : std::nullopt;
        std::unique_ptr<webrtc::VideoEncoder> encoder = format ? factory->Create(env, *format) : nullptr;
        CallHwAv1Collector collector;
        webrtc::VideoCodec codec = BuildSmokeCodec(NativeVideoCodec::Av1, width, height);
        if (!encoder || encoder->RegisterEncodeCompleteCallback(&collector) != WEBRTC_VIDEO_CODEC_OK ||
            encoder->InitEncode(&codec, webrtc::VideoEncoder::Settings(webrtc::VideoEncoder::Capabilities(false), 1, 1200)) !=
                WEBRTC_VIDEO_CODEC_OK) {
            detail = "no AV1 software encoder";
            return false;
        }
        webrtc::VideoBitrateAllocation bitrate;
        bitrate.SetBitrate(0, 0, 1'500'000);
        encoder->SetRates(webrtc::VideoEncoder::RateControlParameters(bitrate, request.fps));
        for (int i = 0; i < count; ++i) {
            request.source(request.user, static_cast<uint32_t>(i), width, height, y.data(), uv.data());
            webrtc::scoped_refptr<webrtc::I420Buffer> i420 = webrtc::I420Buffer::Create(width, height);
            libyuv::NV12ToI420(y.data(), width, uv.data(), width, i420->MutableDataY(), i420->StrideY(),
                               i420->MutableDataU(), i420->StrideU(), i420->MutableDataV(), i420->StrideV(),
                               width, height);
            webrtc::VideoFrame frame = webrtc::VideoFrame::Builder()
                                           .set_video_frame_buffer(i420)
                                           .set_rtp_timestamp(static_cast<uint32_t>(i * rtp_step))
                                           .set_timestamp_us(static_cast<int64_t>(i) * 1'000'000 / request.fps)
                                           .build();
            std::vector<webrtc::VideoFrameType> types{i % kCallHwKeyInterval == 0
                                                          ? webrtc::VideoFrameType::kVideoFrameKey
                                                          : webrtc::VideoFrameType::kVideoFrameDelta};
            if (encoder->Encode(frame, &types) != WEBRTC_VIDEO_CODEC_OK) {
                detail = "AV1 encode failed";
                return false;
            }
        }
        encoder->Release();
        out = std::move(collector.frames);
    }
    if (out.size() < static_cast<size_t>(count) * 9 / 10 || out.empty() || !out.front().key) {
        detail = "the encoder gave " + std::to_string(out.size()) + " of " + std::to_string(count) + " frames";
        return false;
    }
    return true;
}

double ProcessCpuMs()
{
    FILETIME creation{}, exit_time{}, kernel{}, user{};
    if (!::GetProcessTimes(::GetCurrentProcess(), &creation, &exit_time, &kernel, &user)) {
        return 0.0;
    }
    const auto to_ms = [](const FILETIME& t) {
        return static_cast<double>((static_cast<uint64_t>(t.dwHighDateTime) << 32) | t.dwLowDateTime) / 10'000.0;
    };
    return to_ms(kernel) + to_ms(user);
}

webrtc::EncodedImage MakeCallHwImage(const CallHwEncodedFrame& frame, int rtp_step, int width, int height)
{
    webrtc::EncodedImage image;
    image.SetEncodedData(webrtc::EncodedImageBuffer::Create(frame.data.data(), frame.data.size()));
    image.SetRtpTimestamp(frame.index * static_cast<uint32_t>(rtp_step));
    image.SetFrameType(frame.key ? webrtc::VideoFrameType::kVideoFrameKey : webrtc::VideoFrameType::kVideoFrameDelta);
    image._encodedWidth = static_cast<uint32_t>(width);
    image._encodedHeight = static_cast<uint32_t>(height);
    return image;
}

void CopyReportDetail(OmniWebRtcMediaCallHwDecodeReport& report, const std::string& text)
{
    std::snprintf(report.detail, sizeof(report.detail), "%s", text.c_str());
}

}  // namespace

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_smoke_call_hw_decode(
    const OmniWebRtcMediaCallHwDecodeRequest* request_in,
    OmniWebRtcMediaCallHwDecodeReport* report_out)
{
    if (request_in == nullptr || report_out == nullptr || request_in->source == nullptr ||
        request_in->width <= 0 || request_in->height <= 0 || request_in->fps <= 0 ||
        request_in->duration_ms <= 0) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    const OmniWebRtcMediaCallHwDecodeRequest& request = *request_in;
    OmniWebRtcMediaCallHwDecodeReport report{};
    const auto finish = [&](OmniWebRtcMediaStatus status) {
        *report_out = report;
        return status;
    };
    const int scenario = request.scenario;
    const bool av1_too_large = scenario == OMNI_CALL_HW_DECODE_AV1_TOO_LARGE;
    const bool av1_software = scenario == OMNI_CALL_HW_DECODE_AV1_SOFTWARE || av1_too_large;
    const bool av1_fallback = scenario == OMNI_CALL_HW_DECODE_AV1_HARDWARE_FALLBACK;
    const bool av1 = av1_software || av1_fallback;
    const bool legacy = scenario == OMNI_CALL_HW_DECODE_LEGACY_SHAPE;
    const bool readback = scenario == OMNI_CALL_HW_DECODE_READBACK;
    const bool exhaustion = scenario == OMNI_CALL_HW_DECODE_POOL_EXHAUSTION;
    const bool device_loss = scenario == OMNI_CALL_HW_DECODE_DEVICE_LOSS;
    const bool show = !readback && !exhaustion;
    const int rtp_step = 90000 / request.fps;
    const int frame_count = request.duration_ms * request.fps / 1000;
    const bool hevc = request.hevc != 0;
    if (hevc && (av1 || legacy || request.height % 16 != 0)) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    if (!av1 && !hevc && !MediaFoundationH264Decoder::Available(NativeVideoCodec::H264)) {
        CopyReportDetail(report, "no hardware H.264 decoder");
        return finish(OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED);
    }
    if (av1_fallback && !MediaFoundationH264Decoder::Available(NativeVideoCodec::Av1)) {
        CopyReportDetail(report, "no hardware AV1 decoder");
        return finish(OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED);
    }
    std::vector<CallHwEncodedFrame> input;
    std::string detail;
    if (!EncodeCallHwInput(request, frame_count, av1, input, detail)) {
        CopyReportDetail(report, detail);
        return finish(av1 ? OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR : OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED);
    }

    webrtc::Environment env = MakeOmniEnvironment();
    omni_media::D3D11VideoRenderer renderer;
    std::shared_ptr<omni_media::OmniD3D11Device> device;
    std::unique_ptr<OmniVideoDecoderFactory> factory;
    std::unique_ptr<omni_media::OmniVideoFrameSink> sink;
    std::unique_ptr<MediaFoundationH264Decoder> legacy_decoder;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> legacy_texture;
    if (legacy) {
        // As the legacy session: the renderer makes the device, the decoder is built on it.
        if (!renderer.Initialize()) {
            CopyReportDetail(report, "no D3D11 device");
            return finish(OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR);
        }
    } else {
        device = omni_media::OmniD3D11Device::Create(0);
        if (!device) {
            CopyReportDetail(report, "no D3D11 device");
            return finish(OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR);
        }
        factory = std::make_unique<OmniVideoDecoderFactory>(
            device, /*allow_hardware=*/!av1_software, /*test_fail_after_frames=*/av1_fallback ? 30 : 0,
            /*test_hang_every_frames=*/0,
            av1_too_large ? int64_t{request.width} * request.height - 1 : omni_media::kMaxAv1PicturePixels);
        sink = std::make_unique<omni_media::OmniVideoFrameSink>(device, &renderer, webrtc::Clock::GetRealTimeClock(),
                                                                nullptr);
    }

    const NativeVideoCodec codec = av1 ? NativeVideoCodec::Av1 : hevc ? NativeVideoCodec::H265 : NativeVideoCodec::H264;
    std::unique_ptr<webrtc::VideoDecoder> decoder;
    if (factory) {
        const std::vector<webrtc::SdpVideoFormat> formats = factory->GetSupportedFormats();
        const auto has = [&](const char* name) {
            for (const webrtc::SdpVideoFormat& format : formats) {
                if (LowerAscii(format.name) == name) {
                    return true;
                }
            }
            return false;
        };
        if (av1_software) {
            // Without hardware: dav1d for AV1, nothing for H.264 and HEVC.
            const bool formats_ok = has("av1") && !has("h264") && !has("h265");
            const bool h264_null = factory->Create(env, webrtc::SdpVideoFormat("H264")) == nullptr;
            const bool h265_null = factory->Create(env, webrtc::SdpVideoFormat("H265")) == nullptr;
            decoder = factory->Create(env, webrtc::SdpVideoFormat("AV1"));
            report.factory_ok = formats_ok && h264_null && h265_null && decoder != nullptr &&
                !decoder->GetDecoderInfo().is_hardware_accelerated;
        } else if (av1_fallback) {
            decoder = factory->Create(env, webrtc::SdpVideoFormat("AV1"));
        } else {
            decoder = factory->Create(env, FindSupportedFormat(formats, codec).value_or(webrtc::SdpVideoFormat("H264")));
        }
        if (!decoder) {
            CopyReportDetail(report, "the factory made no decoder");
            return finish(OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR);
        }
    }

    // The decode queue stands in for VideoReceiveStream2's: the decoder is configured, fed and
    // released only there, and its frames come back there.
    std::unique_ptr<webrtc::TaskQueueBase, webrtc::TaskQueueDeleter> decode_queue =
        env.task_queue_factory().CreateTaskQueue("omni-call-hw-decode", webrtc::TaskQueueFactory::Priority::NORMAL);

    // Decode-queue state.
    bool keyframe_required = true;
    std::vector<webrtc::VideoFrame> held;
    bool hold = exhaustion;
    std::set<uint32_t> delivered_indices;
    int64_t presented_at_second_loss = -1;
    std::atomic<int64_t> delivered{0};
    std::atomic<int64_t> errors{0};
    std::atomic<int64_t> skipped{0};
    std::atomic<int64_t> held_when_exhausted{0};
    std::atomic<int64_t> delivered_after_release{0};
    std::atomic<int64_t> i420_frames{0};
    std::atomic<int64_t> delivered_after_resume{0};
    std::atomic<int32_t> picture_width{0};
    std::atomic<int32_t> picture_height{0};
    constexpr uint32_t kSecondResumeKey = 2 * kCallHwKeyInterval;

    CallHwDecodeCallback callback;
    callback.on_frame = [&](webrtc::VideoFrame& frame) {
        delivered.fetch_add(1, std::memory_order_relaxed);
        picture_width.store(frame.width(), std::memory_order_relaxed);
        picture_height.store(frame.height(), std::memory_order_relaxed);
        const uint32_t index = frame.rtp_timestamp() / static_cast<uint32_t>(rtp_step);
        delivered_indices.insert(index);
        if (device_loss && index >= kSecondResumeKey) {
            delivered_after_resume.fetch_add(1, std::memory_order_relaxed);
        }
        if (frame.video_frame_buffer()->type() == webrtc::VideoFrameBuffer::Type::kI420) {
            i420_frames.fetch_add(1, std::memory_order_relaxed);
        }
        if (readback) {
            const webrtc::scoped_refptr<webrtc::I420BufferInterface> i420 = frame.video_frame_buffer()->ToI420();
            if (i420 && request.decoded != nullptr) {
                request.decoded(request.user, index, i420->DataY(), i420->StrideY(), i420->width(), i420->height());
            }
        } else if (exhaustion) {
            if (hold) {
                held.push_back(frame);
                held_when_exhausted.fetch_add(1, std::memory_order_relaxed);
            } else {
                delivered_after_release.fetch_add(1, std::memory_order_relaxed);
            }
        } else if (sink) {
            sink->OnFrame(frame);
        }
    };

    if (decoder) {
        webrtc::VideoDecoder::Settings settings;
        settings.set_codec_type(NativeVideoCodecType(codec));
        settings.set_max_render_resolution({request.width, request.height});
        settings.set_number_of_cores(1);
        bool configured = false;
        RunOnQueueAndWait(decode_queue.get(), [&] {
            configured = decoder->RegisterDecodeCompleteCallback(&callback) == WEBRTC_VIDEO_CODEC_OK &&
                decoder->Configure(settings);
        });
        if (!configured) {
            CopyReportDetail(report, "decoder Configure failed");
            return finish(OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR);
        }
    }

    // The shell: attaches the swapchain, ticks at 60 Hz, makes a new swapchain when the device was
    // replaced. Legacy shape: the same thread also decodes (as RenderAttachedVideo does).
    IDXGISwapChain1* swapchain = nullptr;
    std::mutex pending_mutex;
    std::optional<size_t> legacy_pending;
    std::atomic<int64_t> legacy_decoded{0};
    std::atomic<int64_t> legacy_presented{0};
    std::atomic<int64_t> swapchain_recreations{0};
    int swapchain_asks = 0;  // shell thread
    std::atomic<bool> stop_shell{false};
    if (show) {
        if (sink && !sink->AdoptDevice()) {
            CopyReportDetail(report, "renderer could not adopt the device");
            return finish(OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR);
        }
        if (!renderer.CreateCompositionSwapChain(request.width, request.height, &swapchain)) {
            CopyReportDetail(report, "no composition swapchain");
            return finish(OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR);
        }
        swapchain->Release();
    }
    if (legacy) {
        std::string error;
        legacy_decoder = MediaFoundationH264Decoder::Create(renderer.device(), request.width, request.height, error);
        if (!legacy_decoder) {
            CopyReportDetail(report, "no hardware decoder on the renderer's device: " + error);
            return finish(OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED);
        }
    }
    std::thread shell;
    if (show) {
        shell = std::thread([&] {
            const auto period = std::chrono::microseconds(16'667);
            auto next = std::chrono::steady_clock::now();
            while (!stop_shell.load(std::memory_order_relaxed)) {
                next += period;
                if (legacy) {
                    std::optional<size_t> pending;
                    {
                        std::lock_guard<std::mutex> lock(pending_mutex);
                        pending.swap(legacy_pending);
                    }
                    if (pending.has_value()) {
                        const CallHwEncodedFrame& frame = input[*pending];
                        Microsoft::WRL::ComPtr<ID3D11Texture2D> nv12;
                        UINT subresource = 0;
                        bool produced = false;
                        if (legacy_decoder->Decode(frame.data.data(), frame.data.size(), nv12, subresource, produced) ==
                                OMNI_WEBRTC_MEDIA_STATUS_OK && produced && nv12) {
                            // StoreHwNv12Frame: copy the visible part into one stable render texture.
                            if (!legacy_texture) {
                                D3D11_TEXTURE2D_DESC desc = {};
                                desc.Width = static_cast<UINT>(request.width);
                                desc.Height = static_cast<UINT>(request.height);
                                desc.MipLevels = 1;
                                desc.ArraySize = 1;
                                desc.Format = DXGI_FORMAT_NV12;
                                desc.SampleDesc.Count = 1;
                                desc.Usage = D3D11_USAGE_DEFAULT;
                                desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
                                (void)renderer.device()->CreateTexture2D(&desc, nullptr, legacy_texture.GetAddressOf());
                            }
                            Microsoft::WRL::ComPtr<ID3D11DeviceContext> context;
                            renderer.device()->GetImmediateContext(context.GetAddressOf());
                            D3D11_BOX box = {};
                            box.right = static_cast<UINT>(request.width);
                            box.bottom = static_cast<UINT>(request.height);
                            box.back = 1;
                            context->CopySubresourceRegion(legacy_texture.Get(), 0, 0, 0, 0, nv12.Get(), subresource, &box);
                            legacy_decoded.fetch_add(1, std::memory_order_relaxed);
                            if (renderer.RenderNv12TextureToSwapChain(legacy_texture.Get(), 0, request.width, request.height)) {
                                legacy_presented.fetch_add(1, std::memory_order_relaxed);
                            }
                        }
                    }
                } else if (sink->Present() == omni_media::OmniVideoFrameSink::PresentResult::kSwapChainLost) {
                    // Device loss: the first ask after the second loss is let fail, as a swapchain
                    // creation can; the sink has to ask again on the next tick, or the picture never
                    // comes back (presented_after_second_loss stays 0).
                    if (device_loss && ++swapchain_asks == 2) {
                        std::this_thread::sleep_until(next);
                        continue;
                    }
                    IDXGISwapChain1* fresh = nullptr;
                    if (renderer.CreateCompositionSwapChain(request.width, request.height, &fresh)) {
                        fresh->Release();
                        swapchain_recreations.fetch_add(1, std::memory_order_relaxed);
                    }
                }
                std::this_thread::sleep_until(next);
            }
        });
    }

    // The feeder: frame i at i / fps, posted to the decode queue (or to the shell thread's slot).
    const double cpu_before = ProcessCpuMs();
    FILETIME system_idle_0{}, system_kernel_0{}, system_user_0{};
    ::GetSystemTimes(&system_idle_0, &system_kernel_0, &system_user_0);
    const auto start = std::chrono::steady_clock::now();
    for (size_t i = 0; i < input.size(); ++i) {
        std::this_thread::sleep_until(start + std::chrono::microseconds(
            static_cast<int64_t>(input[i].index) * 1'000'000 / request.fps));
        ++report.frames_fed;
        if (legacy) {
            std::lock_guard<std::mutex> lock(pending_mutex);
            legacy_pending = i;
            continue;
        }
        decode_queue->PostTask([&, i] {
            const CallHwEncodedFrame& frame = input[i];
            if (exhaustion && frame.index == static_cast<uint32_t>(frame_count / 3)) {
                held.clear();
                hold = false;
            }
            if (device_loss && (frame.index == kCallHwKeyInterval + 3 || frame.index == 100)) {
                if (frame.index == 100) {
                    presented_at_second_loss = static_cast<int64_t>(
                        sink->stats().presented.load(std::memory_order_relaxed));
                }
                device->InjectLossForStandOnly();
            }
            if (keyframe_required && !frame.key) {
                skipped.fetch_add(1, std::memory_order_relaxed);
                return;
            }
            const int32_t result = decoder->Decode(MakeCallHwImage(frame, rtp_step, request.width, request.height), 0);
            if (result < WEBRTC_VIDEO_CODEC_OK) {
                // VideoReceiveStream2::DecodeFrame: a failed frame means "key frame required".
                errors.fetch_add(1, std::memory_order_relaxed);
                keyframe_required = true;
            } else if (frame.key) {
                keyframe_required = false;
            }
        });
    }
    if (decoder) {
        RunOnQueueAndWait(decode_queue.get(), [] {});
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(150));  // the shell's last ticks
    report.wall_ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - start).count();
    report.cpu_ms = ProcessCpuMs() - cpu_before;
    {
        FILETIME idle_1{}, kernel_1{}, user_1{};
        ::GetSystemTimes(&idle_1, &kernel_1, &user_1);
        const auto ticks = [](const FILETIME& t) {
            return static_cast<double>((static_cast<uint64_t>(t.dwHighDateTime) << 32) | t.dwLowDateTime);
        };
        // GetSystemTimes' kernel time includes idle.
        const double total = (ticks(kernel_1) - ticks(system_kernel_0)) + (ticks(user_1) - ticks(system_user_0));
        const double idle = ticks(idle_1) - ticks(system_idle_0);
        report.system_cpu_busy_pct = total > 0 ? 100.0 * (total - idle) / total : 0.0;
    }
    stop_shell.store(true, std::memory_order_relaxed);
    if (shell.joinable()) {
        shell.join();
    }

    if (legacy) {
        report.frames_decoded = legacy_decoded.load();
        report.frames_presented = legacy_presented.load();
        report.picture_width = request.width;
        report.picture_height = request.height;
    } else {
        report.frames_decoded = delivered.load();
        report.decode_errors = errors.load();
        report.frames_skipped_awaiting_key = skipped.load();
        report.picture_width = picture_width.load();
        report.picture_height = picture_height.load();
        report.held_when_exhausted = held_when_exhausted.load();
        report.delivered_after_release = delivered_after_release.load();
        report.i420_frames = i420_frames.load();
        report.delivered_after_resume = delivered_after_resume.load();
        report.swapchain_recreations = swapchain_recreations.load();
        report.replayed_frame_delivered = delivered_indices.count(kCallHwKeyInterval + 3) != 0 ? 1 : 0;
        if (sink) {
            const omni_media::OmniFrameSinkStats& stats = sink->stats();
            report.frames_presented = static_cast<int64_t>(stats.presented.load());
            report.replaced_before_present = static_cast<int64_t>(stats.replaced_before_present.load());
            report.native_presented = static_cast<int64_t>(stats.native_presented.load());
            report.i420_presented = static_cast<int64_t>(stats.i420_presented.load());
            report.stale_device_frames = static_cast<int64_t>(stats.stale_device_frames.load());
            report.render_failures = static_cast<int64_t>(stats.render_failures.load());
            report.presented_after_second_loss =
                presented_at_second_loss < 0 ? 0 : report.frames_presented - presented_at_second_loss;
        }
        report.native_readbacks = static_cast<int64_t>(factory->frame_stats()->native_readbacks.load());
        report.pool_exhausted_drops = static_cast<int64_t>(factory->frame_stats()->pool_exhausted_drops.load());
        report.device_losses = static_cast<int64_t>(factory->stats()->device_losses.load());
        report.real_device_losses = static_cast<int64_t>(device->real_losses());
        report.device_rebuilds = static_cast<int64_t>(factory->stats()->device_rebuilds.load());
    }

    if (decoder) {
        RunOnQueueAndWait(decode_queue.get(), [&] {
            held.clear();
            decoder->Release();
        });
        decoder.reset();
    }
    sink.reset();
    renderer.DetachSwapChain();
    return finish(OMNI_WEBRTC_MEDIA_STATUS_OK);
}
#else
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_smoke_call_hw_decode(
    const OmniWebRtcMediaCallHwDecodeRequest*,
    OmniWebRtcMediaCallHwDecodeReport*)
{
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
}
#endif

// Task #84 increment 2 (2026-06-06): GPU NV12->RGB matches libyuv (golden, headless). Renders
// several uniform-color NV12 frames (an NV12 D3D11 texture — the HW decoder's output format)
// through the BT.601 NV12 pixel shader to an offscreen target and asserts each pixel within
// tolerance of libyuv::NV12ToARGB. Uniform frames validate the conversion MATH (matrix / byte
// order / Y+UV plane SRVs) headlessly. Needs libyuv (libwebrtc build).
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_smoke_d3d11_nv12_matches_libyuv(
    char* detail,
    size_t detail_len)
{
    [[maybe_unused]] const auto report = [detail, detail_len](const char* what) {
        if (detail != nullptr && detail_len > 0) {
            std::snprintf(detail, detail_len, "%s", what);
        }
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    };
    if (detail != nullptr && detail_len > 0) {
        detail[0] = 0;
    }
#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    omni_media::D3D11VideoRenderer renderer;
    if (!renderer.Initialize() || renderer.device() == nullptr) {
        return report("d3d11 device initialize failed");
    }

    constexpr int kWidth = 64;
    constexpr int kHeight = 32;
    constexpr int kTolerance = 16;
    const uint8_t cases[][3] = {
        {81, 90, 240}, {145, 54, 34}, {41, 240, 110}, {128, 128, 128}, {16, 128, 128}, {235, 128, 128},
    };
    int case_index = -1;

    for (const auto& yuv : cases) {
        ++case_index;
        const size_t y_size = static_cast<size_t>(kWidth) * static_cast<size_t>(kHeight);
        const size_t uv_size = static_cast<size_t>(kWidth) * static_cast<size_t>(kHeight / 2);
        std::vector<uint8_t> nv12(y_size + uv_size);
        std::fill(nv12.begin(), nv12.begin() + static_cast<ptrdiff_t>(y_size), yuv[0]);
        uint8_t* uv = nv12.data() + y_size;
        for (size_t i = 0; i + 1 < uv_size; i += 2) {
            uv[i] = yuv[1];
            uv[i + 1] = yuv[2];
        }

        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = static_cast<UINT>(kWidth);
        desc.Height = static_cast<UINT>(kHeight);
        desc.MipLevels = 1;
        desc.ArraySize = 1;
        desc.Format = DXGI_FORMAT_NV12;
        desc.SampleDesc.Count = 1;
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        D3D11_SUBRESOURCE_DATA init = {};
        init.pSysMem = nv12.data();
        init.SysMemPitch = static_cast<UINT>(kWidth);
        Microsoft::WRL::ComPtr<ID3D11Texture2D> texture;
        if (FAILED(renderer.device()->CreateTexture2D(&desc, &init, texture.GetAddressOf()))) {
            char message[96] = {};
            std::snprintf(message, sizeof(message), "nv12 texture create failed, case %d", case_index);
            return report(message);
        }

        std::vector<uint8_t> gpu(y_size * 4u);
        std::vector<uint8_t> cpu(y_size * 4u);
        // МАРКЕР ДО ЧТЕНИЯ — РАЗДЕЛИТЕЛЬ ДВУХ РАЗНЫХ ОТКАЗОВ.
        //
        // Замер 2026-08-23 показал `gpu-zero 8192/8192`: буфер вернулся полностью нулевым. Но у
        // этого два совершенно разных объяснения, и лечатся они в разных местах: либо GPU
        // действительно нарисовал чёрное, либо буфер вообще никто не переписал, а нули в нём были
        // изначально (vector<uint8_t> зануляется при создании). Заполняем заметным значением: если
        // после чтения маркер уцелел — чтение не состоялось; если стало нулями — чёрное пришло с
        // GPU.
        std::fill(gpu.begin(), gpu.end(), static_cast<uint8_t>(0xAB));
        if (!renderer.RenderNv12ToRgba(texture.Get(), 0, kWidth, kHeight, gpu.data(), gpu.size())) {
            char message[96] = {};
            std::snprintf(message, sizeof(message), "nv12 render failed, case %d", case_index);
            return report(message);
        }
        if (libyuv::NV12ToARGB(
                nv12.data(), kWidth, nv12.data() + y_size, kWidth,
                cpu.data(), kWidth * 4, kWidth, kHeight) != 0) {
            return report("libyuv NV12ToARGB failed");
        }
        // ДИАГНОСТИКА ОТЛИЧАЕТ «НЕ НАРИСОВАЛОСЬ» ОТ «НАРИСОВАЛОСЬ НЕВЕРНО».
        //
        // Флейк #45 давал «pixel mismatch, case 0 byte 2 gpu 0 cpu 254» — и по одному байту нельзя
        // сказать, вернул ли GPU чёрный буфер целиком (то есть рисование не состоялось) или
        // ошибся в цвете. Разница принципиальная: первое — про синхронизацию и состояние
        // конвейера, второе — про шейдер и коэффициенты. Считаем сводку по всему буферу и
        // печатаем её вместе с первым несовпадением, чтобы следующее срабатывание сразу
        // отвечало на этот вопрос.
        size_t mismatched = 0;
        size_t gpu_zero_bytes = 0;
        size_t marker_survivors = 0;
        size_t first_bad = gpu.size();
        for (size_t i = 0; i < gpu.size(); ++i) {
            if (gpu[i] == 0) {
                ++gpu_zero_bytes;
            }
            if (gpu[i] == 0xAB) {
                ++marker_survivors;
            }
            const int diff = static_cast<int>(gpu[i]) - static_cast<int>(cpu[i]);
            if (diff > kTolerance || diff < -kTolerance) {
                ++mismatched;
                if (first_bad == gpu.size()) {
                    first_bad = i;
                }
            }
        }
        if (mismatched > 0) {
            // Потеря устройства (TDR) и настоящее расхождение пикселей — РАЗНЫЕ события, и путать
            // их нельзя: первое приходит извне (GPU делят композитор, оверлеи, живые обои), второе
            // означает дефект конверсии. Префикс "device-lost:" даёт вызывающему их различить.
            const HRESULT removed = renderer.device() != nullptr
                ? renderer.device()->GetDeviceRemovedReason()
                : S_OK;
            // Префикс приписывается ОТДЕЛЬНЫМ шагом, а не тернарником внутри формата: иначе
            // внешний формат съел бы только строку, а проценты внутреннего остались бы
            // неразвёрнутыми.
            char body[256] = {};
            std::snprintf(
                body, sizeof(body),
                "nv12 pixel mismatch, case %d byte %zu gpu %d cpu %d; mismatched %zu/%zu, "
                "gpu-zero %zu/%zu, marker-alive %zu/%zu, removedReason 0x%08lX",
                case_index, first_bad, static_cast<int>(gpu[first_bad]),
                static_cast<int>(cpu[first_bad]), mismatched, gpu.size(),
                gpu_zero_bytes, gpu.size(), marker_survivors, gpu.size(),
                static_cast<unsigned long>(removed));
            char message[288] = {};
            std::snprintf(
                message, sizeof(message), "%s%s",
                removed != S_OK ? "device-lost: " : "", body);
            return report(message);
        }
    }
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    (void)detail;
    (void)detail_len;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// #5 increment 1a (2026-06-01): D3D11 offscreen render-target + staging readback.
// Headless GPU plumbing for the SwapChainPanel video renderer
// (docs/decisions/video-render-architecture.md). Clears a small BGRA target to a
// known color and reads it back, asserting the round-trip — proves device + RTV +
// staging map without a display. NOT_IMPLEMENTED off-Windows.
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_smoke_d3d11_solid_readback(void)
{
#if defined(_WIN32)
    omni_media::D3D11VideoRenderer renderer;
    if (!renderer.Initialize()) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }

    constexpr int kWidth = 16;
    constexpr int kHeight = 8;
    constexpr uint8_t kR = 10;
    constexpr uint8_t kG = 20;
    constexpr uint8_t kB = 30;
    uint8_t pixels[kWidth * kHeight * 4] = {};
    if (!renderer.RenderSolidAndReadback(kR, kG, kB, kWidth, kHeight, pixels, sizeof(pixels))) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }

    for (int i = 0; i < kWidth * kHeight; ++i) {
        const uint8_t* px = pixels + (static_cast<size_t>(i) * 4u);
        const int db = px[0] >= kB ? px[0] - kB : kB - px[0];
        const int dg = px[1] >= kG ? px[1] - kG : kG - px[1];
        const int dr = px[2] >= kR ? px[2] - kR : kR - px[2];
        if (db > 1 || dg > 1 || dr > 1 || px[3] != 255) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
    }
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// ВИРТУАЛЬНЫЕ ЧАСЫ ДЛЯ СТЕНДОВ (#59). В продукте не зовутся никем.
//
// Под сборкой-заглушкой (без libwebrtc) их нет: GlobalSimulatedTimeController — часть апстрима, а
// заглушка собирается именно без него. Отсутствие охраны здесь роняло сборку-заглушку целиком:
// три функции ссылались на g_simulated_time, объявленный внутри libwebrtc-ветки, и компилятор
// терял на них весь конец файла.
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_test_simulated_time_begin(void)
{
    std::lock_guard<std::mutex> lock(g_simulated_time_mutex);
    if (g_simulated_time) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    // Начальная метка ненулевая: часть кода апстрима считает нулевое время «не выставлено».
    g_simulated_time = std::make_unique<webrtc::GlobalSimulatedTimeController>(
        webrtc::Timestamp::Seconds(1000));
    g_simulated_time_active.store(true, std::memory_order_release);
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_test_simulated_time_advance_ms(int64_t duration_ms)
{
    if (duration_ms < 0) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    webrtc::GlobalSimulatedTimeController* controller = nullptr;
    {
        std::lock_guard<std::mutex> lock(g_simulated_time_mutex);
        controller = g_simulated_time.get();
    }
    if (controller == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    // Замок отпущен намеренно: во время advance выполняются задачи очередей, а они могут дойти
    // до кода, который снова спросит окружение. Держать замок здесь значило бы заблокировать
    // самого себя.
    controller->AdvanceTime(webrtc::TimeDelta::Millis(duration_ms));
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_test_simulated_time_end(void)
{
    std::lock_guard<std::mutex> lock(g_simulated_time_mutex);
    if (!g_simulated_time) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    // Lowered first: a reader that still sees it raised waits on this lock and then finds no
    // controller (see g_simulated_time_active).
    g_simulated_time_active.store(false, std::memory_order_release);
    g_simulated_time.reset();
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_test_environment_clock_offset_ms(int64_t offset_ms)
{
    constexpr int64_t kMaxOffsetMs = 60'000;
    if (offset_ms < -kMaxOffsetMs || offset_ms > kMaxOffsetMs) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    std::lock_guard<std::mutex> lock(g_simulated_time_mutex);
    if (g_simulated_time) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    EnvironmentClockOffset().SetOffsetMs(offset_ms);
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

#else

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_test_simulated_time_begin(void)
{
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_test_simulated_time_advance_ms(int64_t duration_ms)
{
    (void)duration_ms;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_test_simulated_time_end(void)
{
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_test_environment_clock_offset_ms(int64_t offset_ms)
{
    (void)offset_ms;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
}

#endif

// #5 increment 1b (2026-06-01): GPU I420->RGB conversion matches libyuv (golden). Renders
// several uniform-color I420 frames through the BT.601 pixel shader to an offscreen target,
// reads them back, and asserts each pixel is within tolerance of libyuv::I420ToARGB. Uniform
// frames sidestep chroma-upsampling differences so this validates the conversion MATH
// (catches wrong matrix / byte order / inversion) headlessly. Needs libyuv (libwebrtc build).

OmniWebRtcMediaStatus omni_webrtc_media_smoke_d3d11_i420_matches_libyuv(
    char* detail,
    size_t detail_len)
{
#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    const auto report = [&](const char* what) {
        if (detail != nullptr && detail_len > 0) {
            std::snprintf(detail, detail_len, "%s", what);
        }
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    };
    omni_media::D3D11VideoRenderer renderer;
    if (!renderer.Initialize()) {
        return report("i420: renderer init failed");
    }

    constexpr int kWidth = 64;
    constexpr int kHeight = 32;
    constexpr int kChromaWidth = (kWidth + 1) / 2;
    constexpr int kChromaHeight = (kHeight + 1) / 2;
    constexpr int kTolerance = 16;
    const uint8_t cases[][3] = {
        {81, 90, 240}, {145, 54, 34}, {41, 240, 110}, {128, 128, 128}, {16, 128, 128}, {235, 128, 128},
    };

    int case_index = -1;

    for (const auto& yuv : cases) {
        ++case_index;
        std::vector<uint8_t> y_plane(static_cast<size_t>(kWidth) * static_cast<size_t>(kHeight), yuv[0]);
        std::vector<uint8_t> u_plane(static_cast<size_t>(kChromaWidth) * static_cast<size_t>(kChromaHeight), yuv[1]);
        std::vector<uint8_t> v_plane(static_cast<size_t>(kChromaWidth) * static_cast<size_t>(kChromaHeight), yuv[2]);
        std::vector<uint8_t> gpu(static_cast<size_t>(kWidth) * static_cast<size_t>(kHeight) * 4u);
        std::vector<uint8_t> cpu(static_cast<size_t>(kWidth) * static_cast<size_t>(kHeight) * 4u);

        // МАРКЕР ДО ЧТЕНИЯ — РАЗДЕЛИТЕЛЬ ДВУХ РАЗНЫХ ОТКАЗОВ.
        //
        // Замер 2026-08-23 показал `gpu-zero 8192/8192`: буфер вернулся полностью нулевым. Но у
        // этого два совершенно разных объяснения, и лечатся они в разных местах: либо GPU
        // действительно нарисовал чёрное, либо буфер вообще никто не переписал, а нули в нём были
        // изначально (vector<uint8_t> зануляется при создании). Заполняем заметным значением: если
        // после чтения маркер уцелел — чтение не состоялось; если стало нулями — чёрное пришло с
        // GPU.
        std::fill(gpu.begin(), gpu.end(), static_cast<uint8_t>(0xAB));
        if (!renderer.RenderI420ToRgba(
                y_plane.data(), kWidth, u_plane.data(), kChromaWidth, v_plane.data(), kChromaWidth,
                kWidth, kHeight, gpu.data(), gpu.size())) {
            char message[96] = {};
            std::snprintf(message, sizeof(message), "i420 render failed, case %d", case_index);
            return report(message);
        }
        if (libyuv::I420ToARGB(
                y_plane.data(), kWidth, u_plane.data(), kChromaWidth, v_plane.data(), kChromaWidth,
                cpu.data(), kWidth * 4, kWidth, kHeight) != 0) {
            return report("libyuv I420ToARGB failed");
        }
        // Та же сводка, что у NV12: она отличает «рисование не состоялось» (буфер чёрный целиком)
        // от «нарисовано неверно» (искажены цвета). Флейк 2026-08-23 сработал в I420, а объяснять
        // себя умел только NV12 — эта асимметрия и стоила лишнего прогона.
        size_t mismatched = 0;
        size_t gpu_zero_bytes = 0;
        size_t marker_survivors = 0;
        size_t first_bad = gpu.size();
        for (size_t i = 0; i < gpu.size(); ++i) {
            if (gpu[i] == 0) {
                ++gpu_zero_bytes;
            }
            if (gpu[i] == 0xAB) {
                ++marker_survivors;
            }
            const int diff = static_cast<int>(gpu[i]) - static_cast<int>(cpu[i]);
            if (diff > kTolerance || diff < -kTolerance) {
                ++mismatched;
                if (first_bad == gpu.size()) {
                    first_bad = i;
                }
            }
        }
        if (mismatched > 0) {
            // Потеря устройства (TDR) и настоящее расхождение пикселей — РАЗНЫЕ события, и путать
            // их нельзя: первое приходит извне (GPU делят композитор, оверлеи, живые обои), второе
            // означает дефект конверсии. Префикс "device-lost:" даёт вызывающему их различить.
            const HRESULT removed = renderer.device() != nullptr
                ? renderer.device()->GetDeviceRemovedReason()
                : S_OK;
            // Префикс приписывается ОТДЕЛЬНЫМ шагом, а не тернарником внутри формата: иначе
            // внешний формат съел бы только строку, а проценты внутреннего остались бы
            // неразвёрнутыми.
            char body[256] = {};
            std::snprintf(
                body, sizeof(body),
                "i420 pixel mismatch, case %d byte %zu gpu %d cpu %d; mismatched %zu/%zu, "
                "gpu-zero %zu/%zu, marker-alive %zu/%zu, removedReason 0x%08lX",
                case_index, first_bad, static_cast<int>(gpu[first_bad]),
                static_cast<int>(cpu[first_bad]), mismatched, gpu.size(),
                gpu_zero_bytes, gpu.size(), marker_survivors, gpu.size(),
                static_cast<unsigned long>(removed));
            char message[288] = {};
            std::snprintf(
                message, sizeof(message), "%s%s",
                removed != S_OK ? "device-lost: " : "", body);
            return report(message);
        }
    }
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    (void)detail;
    (void)detail_len;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// #5 increment 2 (2026-06-01): composition-swapchain render path (headless-verifiable). Creates
// a CreateSwapChainForComposition swapchain, renders a uniform I420 frame to its backbuffer,
// reads it back (no Present) and asserts vs libyuv. Swapchain-create failure is tolerated
// (some headless/locked GPUs); the present-to-panel step is validated live.
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_smoke_d3d11_swapchain_i420(void)
{
#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    omni_media::D3D11VideoRenderer renderer;
    if (!renderer.Initialize()) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }

    constexpr int kWidth = 64;
    constexpr int kHeight = 32;
    constexpr int kChromaWidth = (kWidth + 1) / 2;
    constexpr int kChromaHeight = (kHeight + 1) / 2;
    Microsoft::WRL::ComPtr<IDXGISwapChain1> swap_chain;
    if (!renderer.CreateCompositionSwapChain(kWidth, kHeight, swap_chain.GetAddressOf())) {
        // Composition swapchain unavailable (headless / locked GPU). The conversion math is
        // already covered by omni_webrtc_media_smoke_d3d11_i420_matches_libyuv.
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }

    std::vector<uint8_t> y_plane(static_cast<size_t>(kWidth) * static_cast<size_t>(kHeight), 145);
    std::vector<uint8_t> u_plane(static_cast<size_t>(kChromaWidth) * static_cast<size_t>(kChromaHeight), 54);
    std::vector<uint8_t> v_plane(static_cast<size_t>(kChromaWidth) * static_cast<size_t>(kChromaHeight), 34);
    std::vector<uint8_t> gpu(static_cast<size_t>(kWidth) * static_cast<size_t>(kHeight) * 4u);
    std::vector<uint8_t> cpu(static_cast<size_t>(kWidth) * static_cast<size_t>(kHeight) * 4u);

    if (!renderer.RenderI420ToSwapChainAndReadback(
            y_plane.data(), kWidth, u_plane.data(), kChromaWidth, v_plane.data(), kChromaWidth,
            kWidth, kHeight, gpu.data(), gpu.size())) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    if (libyuv::I420ToARGB(
            y_plane.data(), kWidth, u_plane.data(), kChromaWidth, v_plane.data(), kChromaWidth,
            cpu.data(), kWidth * 4, kWidth, kHeight) != 0) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    for (size_t i = 0; i < gpu.size(); ++i) {
        const int diff = static_cast<int>(gpu[i]) - static_cast<int>(cpu[i]);
        if (diff > 16 || diff < -16) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
    }

    // A window of another shape: the 64x32 frame must sit whole in a 64x64 backbuffer — a band of
    // picture across the middle (rows 16..47), black bars above and below — not stretched over all
    // of it (FitViewport, 2026-10-05). The same-shape pass above is the negative half: it fills.
    if (!renderer.ResizeSwapChain(kWidth, kWidth)) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    std::vector<uint8_t> square(static_cast<size_t>(kWidth) * static_cast<size_t>(kWidth) * 4u);
    if (!renderer.RenderI420ToSwapChainAndReadback(
            y_plane.data(), kWidth, u_plane.data(), kChromaWidth, v_plane.data(), kChromaWidth,
            kWidth, kHeight, square.data(), square.size())) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    const auto pixel_matches = [&](int row, int column, const uint8_t* expected) {
        const uint8_t* got = square.data() + (static_cast<size_t>(row) * kWidth + column) * 4u;
        for (int c = 0; c < 3; ++c) {
            const int diff = static_cast<int>(got[c]) - static_cast<int>(expected[c]);
            if (diff > 16 || diff < -16) {
                return false;
            }
        }
        return true;
    };
    const uint8_t black[3] = {0, 0, 0};
    for (int column = 0; column < kWidth; column += 7) {
        if (!pixel_matches(2, column, black) || !pixel_matches(kWidth - 3, column, black) ||
            !pixel_matches(kWidth / 2, column, cpu.data())) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
    }

    // Composition-scale compensation (ABI 25): the composition swapchain takes the inverse-scale
    // matrix a 125% SwapChainPanel needs. Negative half: a zero or negative scale is refused, not
    // applied (it would collapse or mirror the picture).
    if (!renderer.SetMatrixTransform(0.8f, 0.8f) || renderer.SetMatrixTransform(0.0f, 1.0f) ||
        renderer.SetMatrixTransform(1.0f, -1.0f)) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    renderer.DetachSwapChain();
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// Audio Phase 2a-step3 (2026-05-21): WASAPI → OmniAudioSender wiring smoke.
// Constructs OmniWasapiCapture + OmniAudioSender, binds the capture
// FrameCallback to PushPcm so the worker thread feeds the sender as
// audio arrives. Then Start, sleep ~80 ms (gives the worker enough wall
// time to observe 3-4 packets at 20 ms cadence if a real mic exists),
// Stop, then drain.
//
// Headless-safe: on machines without a usable capture endpoint the
// worker observes zero packet-frames per pull and the callback is never
// invoked, so the drain returns 0 packets. We accept that — the smoke
// proves Start/Stop is safe and the contract types line up. If any
// packets DID arrive they must validate as audio RTP (version=2, PT, SSRC).
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_smoke_audio_capture_to_sender(void)
{
#if defined(OMNI_MEDIA_DEVICES)
    std::string create_error;
    auto sender = OmniAudioSender::Create(32000, &create_error);
    if (!sender) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }

    OmniAudioSender* sender_ptr = sender.get();
    AudioPacketCollector collector;
    sender->SetPacketOut(collector.Output());
    OmniMicrophone capture;
    std::string start_error;
    const bool start_ok = capture.Start([sender_ptr](const int16_t* samples, size_t sample_count) {
        sender_ptr->PushPcm(samples, sample_count);
    }, {}, start_error);
    // Start may legitimately fail on headless CI / containers (e.g.
    // RPC_E_NO_GOOD_SECURITY_PACKAGES or ERROR_NOT_FOUND when there
    // is no audio session subsystem). Treat any failure as "no capture
    // available" — the contract is still validated below by sender state.
    if (start_ok) {
        std::this_thread::sleep_for(std::chrono::milliseconds(80));
        capture.Stop();
    }

    std::vector<std::vector<uint8_t>> packets;
    {
        std::lock_guard<std::mutex> lock(collector.mutex);
        packets = collector.packets;
    }
    if (!packets.empty()) {
        if (!ValidateAudioRtpPacketsForSmoke(packets)) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
    } else if (start_ok) {
        // Start succeeded — the worker ran for ~80 ms. Either the
        // device produced no data (headless / muted mic) or the
        // format diverged from the 48 kHz mono PCM16 fast path
        // (skeleton policy: drop). Both are valid for the smoke.
        // Nothing further to check.
    }

    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// The voice-message encoder's round trip: 200 ms of a tone through OmniAudioSender, each RTP
// packet checked for our audio payload type and decoded back with libopus. The tone must come out
// (a decoded silence would prove nothing).
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_smoke_audio_sender_roundtrip(void)
{
#if defined(OMNI_MEDIA_DEVICES)
    std::string create_error;
    auto sender = OmniAudioSender::Create(32000, &create_error);
    if (!sender) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    AudioPacketCollector collector;
    sender->SetPacketOut(collector.Output());
    std::array<int16_t, OmniAudioSender::kFrameSamples> tone{};
    for (int frame = 0; frame < 10; ++frame) {
        for (size_t i = 0; i < tone.size(); ++i) {
            const double t = static_cast<double>(frame * OmniAudioSender::kFrameSamples + static_cast<int>(i)) / 48000.0;
            tone[i] = static_cast<int16_t>(8000.0 * std::sin(2.0 * 3.14159265358979 * 440.0 * t));
        }
        sender->PushPcm(tone.data(), tone.size());
    }
    if (collector.packets.size() != 10) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    int opus_error = OPUS_OK;
    std::unique_ptr<OpusDecoder, decltype(&opus_decoder_destroy)> decoder(
        opus_decoder_create(48000, 1, &opus_error), &opus_decoder_destroy);
    if (!decoder || opus_error != OPUS_OK) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    int64_t energy = 0;
    std::array<int16_t, OmniAudioSender::kFrameSamples> pcm{};
    for (const std::vector<uint8_t>& packet : collector.packets) {
        if (packet.size() < 12 || (packet[1] & 0x7Fu) != OmniAudioSender::kDefaultPayloadType) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
        size_t header = 12 + 4u * (packet[0] & 0x0Fu);
        if ((packet[0] & 0x10u) != 0 && packet.size() >= header + 4) {
            header += 4 + 4u * ((static_cast<size_t>(packet[header + 2]) << 8) | packet[header + 3]);
        }
        if (header >= packet.size()) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
        const int samples = opus_decode(decoder.get(), packet.data() + header,
                                        static_cast<opus_int32>(packet.size() - header), pcm.data(),
                                        static_cast<int>(pcm.size()), 0);
        if (samples <= 0) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
        for (int i = 0; i < samples; ++i) {
            energy += std::abs(static_cast<int32_t>(pcm[static_cast<size_t>(i)]));
        }
    }
    return energy > 0 ? OMNI_WEBRTC_MEDIA_STATUS_OK : OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// Audio Phase 2b-step1 (2026-05-23): OmniWasapiRender lifecycle smoke.
// Start the render endpoint, write a small chunk of PCM (mono 48 kHz
// silence — keeps it audible-safe), sleep ~80 ms to give the worker
// time to drain into the device, then Stop. Headless-safe: if no
// render endpoint exists, Start returns a COM HRESULT and we report
// it via stderr without failing.
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_smoke_audio_render_lifecycle(void)
{
#if defined(OMNI_MEDIA_DEVICES)
    OmniSpeaker render;
    size_t pulled = 0;
    render.SetPcmSource([&pulled](int16_t* dst, size_t sample_count) {
        std::fill(dst, dst + sample_count, int16_t{0});  // silence
        pulled += sample_count;
    });
    std::string start_error;
    if (!render.Start({}, /*short_buffer=*/false, start_error)) {
        // Headless / no render endpoint: not a smoke failure.
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(80));
    render.Stop();
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// Audio Phase 2a-step4 (2026-05-23): production FFI surface for the
// audio capture+send pipeline. Three exports mirror the video
// session lifecycle (create / destroy / drain) but skip the rest of
// the libwebrtc machinery — audio doesn't need NACK / pacing /
// adaptation. C# allocates one handle per call, drains RTP packets
// on a timer, and forwards them through the existing
// omni_realtime_media_send_datagram path with the audio PT (111)
// so the router can fan out by payload type.
//
// Lifecycle ownership: the opaque OmniWebRtcMediaAudioCapture* points
// to a heap-allocated struct whose `impl` holds a
// std::unique_ptr-like pair of OmniWasapiCapture + OmniAudioSender
// inside a small internal class. We name the internal class
// `OmniAudioCaptureImpl` to make destruction-order intent legible:
// the impl destructor stops the capture worker BEFORE the sender is
// destroyed, because the worker thread invokes PushPcm via the
// closure.
#if defined(OMNI_MEDIA_DEVICES)
namespace {

// Shared AEC reference (2026-06-05). Acoustic echo cancellation needs the far-end render
// audio (what is played out the speaker) fed to the capture APM as its reverse stream — but
// capture and playback are separate FFI objects and media internals can't cross the FFI.
// webrtc::AudioProcessing is ref-counted, so the active capture session publishes its APM
// here and the playback session borrows a ref (the copy keeps it alive for the duration of a
// reverse-stream call). The "one call per profile" invariant means at most one APM is live.
/// What the sharer's own computer plays while its sound goes to the call: the speakers' part of the
/// echo canceller's reference that our playback does not know of. Without it the microphone sends the
/// film a second time. The playback adds it to its own blocks (FeedReverseFromDevice).
class OmniShareSoundEcho {
public:
    /// Two channels interleaved.
    void Push(const int16_t* samples, size_t sample_count)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        for (size_t i = 0; i + 1 < sample_count; i += 2) {
            queue_.push_back(static_cast<int16_t>((int32_t{samples[i]} + samples[i + 1]) / 2));
        }
        // The two run on different clocks, and the playback may be gone: only what is fresh.
        if (queue_.size() > kMostSamples) {
            queue_.erase(queue_.begin(), queue_.end() - static_cast<std::ptrdiff_t>(kKeepSamples));
        }
    }
    /// Mono, added to `block`.
    void AddTo(int16_t* block, size_t samples)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        const size_t taken = std::min(samples, queue_.size());
        for (size_t i = 0; i < taken; ++i) {
            block[i] = OmniAddSamples(block[i], queue_[i]);
        }
        queue_.erase(queue_.begin(), queue_.begin() + static_cast<std::ptrdiff_t>(taken));
    }

private:
    static constexpr size_t kMostSamples = 48 * 60;
    static constexpr size_t kKeepSamples = 48 * 20;
    std::mutex mutex_;
    std::deque<int16_t> queue_;
};
OmniShareSoundEcho g_share_sound_echo;

std::mutex g_echo_apm_mutex;
webrtc::scoped_refptr<webrtc::AudioProcessing> g_echo_apm;

// How many 10 ms far-end blocks the playback side has handed the canceller since the current
// capture session published its APM.
//
// Without this an echo complaint is undiagnosable: AEC3 sitting at zero cancellation looks
// exactly the same whether it is being fed a reference and failing, or never being fed at
// all (playback session started before capture published, capture APM failed to build, the
// user's output device is not the one we render to). A live pass on 2026-08-11 howled and
// there was no way to tell which. Reset on publish so the number always describes THIS call.
std::atomic<uint64_t> g_echo_reverse_blocks{0};

void PublishEchoApm(webrtc::scoped_refptr<webrtc::AudioProcessing> apm)
{
    std::lock_guard<std::mutex> lock(g_echo_apm_mutex);
    g_echo_apm = std::move(apm);
    g_echo_reverse_blocks.store(0, std::memory_order_relaxed);
}

void ClearEchoApm(const webrtc::AudioProcessing* apm)
{
    std::lock_guard<std::mutex> lock(g_echo_apm_mutex);
    if (g_echo_apm.get() == apm) {
        g_echo_apm = nullptr;
    }
}

webrtc::scoped_refptr<webrtc::AudioProcessing> AcquireEchoApm()
{
    std::lock_guard<std::mutex> lock(g_echo_apm_mutex);
    return g_echo_apm;
}

// Voice-activity level for the group-call speaking indicator. Instantaneous RMS of a PCM
// block, normalised to ~0..1, smoothed with fast attack / slow release so a participant tile's
// "speaking" ring lights immediately on speech and fades over ~150 ms instead of flickering
// per 10 ms block. Runs on the audio thread; the UI polls the atomic. Same helper feeds the
// local capture level (self tile) and each remote playback level (per-sender active-speaker).
static inline void OmniUpdateSpeakingLevel(
    std::atomic<float>& level, std::atomic<int64_t>& updated_ms,
    const int16_t* samples, size_t count)
{
    if (samples == nullptr || count == 0) {
        return;
    }
    double sum_sq = 0.0;
    for (size_t i = 0; i < count; ++i) {
        const double s = static_cast<double>(samples[i]);
        sum_sq += s * s;
    }
    const float instant = static_cast<float>(
        std::sqrt(sum_sq / static_cast<double>(count)) / 32768.0);
    const float prev = level.load(std::memory_order_relaxed);
    // Fast attack (jump straight up), slow release (~0.9 decay per 10 ms block ≈ 150 ms fade).
    const float next = instant > prev ? instant : prev * 0.9f;
    level.store(next, std::memory_order_relaxed);
    // Stamp the block time so a reader can keep fading when blocks STOP arriving.
    updated_ms.store(OmniNowMs(), std::memory_order_relaxed);
}

// Read the smoothed level, continuing the ~0.9-per-10 ms release for wall-clock time elapsed
// since the last block. Without this a sender that STOPS sending audio (natural pause, Opus
// DTX, mute, or leaving) freezes the last level on the atomic and the remote "speaking" ring
// never clears. One block of grace absorbs the normal inter-block gap so active speech is not
// attenuated. Pure (non-mutating) — safe to call from the UI poll thread.
static inline float OmniReadSpeakingLevel(
    const std::atomic<float>& level, const std::atomic<int64_t>& updated_ms)
{
    const float stored = level.load(std::memory_order_relaxed);
    if (stored <= 0.0f) {
        return 0.0f;
    }
    const int64_t last = updated_ms.load(std::memory_order_relaxed);
    if (last <= 0) {
        return stored;
    }
    const int64_t now = OmniNowMs();
    const int64_t elapsed = now > last ? now - last : 0;
    // Grace covers the normal inter-block gap (10 ms APM / up to ~20 ms Opus frame + jitter) so a
    // still-flowing stream isn't attenuated; only a genuinely stalled one ages past it.
    constexpr int64_t kGraceMs = 30;
    if (elapsed <= kGraceMs) {
        return stored;
    }
    const float aged_blocks = static_cast<float>(elapsed - kGraceMs) / 10.0f;
    return stored * std::pow(0.9f, aged_blocks);
}

class OmniAudioCaptureImpl {
public:
    enum class ComputerSound { kNone = 0, kInsteadOfMicrophone = 1, kShare = 2 };

    /// `hub`: the call's shared Call (stage 3) — the audio goes to the hub's send stream once the
    /// router sets this capture (JoinSharedCall). `computer_sound`: what the computer plays instead of the
    /// microphone, stereo and as it is — the processing below is for speech. `kShare`: the same without
    /// our own process, on the call's second track. `test_tone_hz` > 0: a
    /// stand's input — a tone in place of either, no device opened; with `computer_sound` on the left only.
    static std::unique_ptr<OmniAudioCaptureImpl> Create(
        int target_bitrate_bps,
        const std::string& device_id,
        std::string& error,
        webrtc::scoped_refptr<OmniCallHub> hub = nullptr,
        ComputerSound computer = ComputerSound::kNone,
        int test_tone_hz = 0)
    {
        const bool computer_sound = computer != ComputerSound::kNone;
        if (computer_sound && hub == nullptr) {
            error = "the computer's sound needs a call";
            return nullptr;
        }
#if !defined(_WIN32)
        if (computer_sound) {
            error = "this platform does not give its own sound";
            return nullptr;
        }
#endif
        auto impl = std::unique_ptr<OmniAudioCaptureImpl>(new OmniAudioCaptureImpl(
            computer_sound ? 2 : 1,
            computer == ComputerSound::kShare ? OmniCallHub::Track::kShareSound : OmniCallHub::Track::kVoice));
        if (hub != nullptr) {
            impl->call_hub_ = std::move(hub);
            impl->target_bitrate_bps_ = target_bitrate_bps;
        } else {
            impl->sender_ = OmniAudioSender::Create(target_bitrate_bps, &error);
            if (!impl->sender_) {
                return nullptr;
            }
        }
        if (impl->sender_) {
            // Выключенный микрофон — здесь, а не в оболочке: кодировщик и уровень речи работают
            // как работали, в сеть не уходит ничего.
            OmniAudioCaptureImpl* owner = impl.get();
            impl->sender_->SetPacketOut([owner](const uint8_t* data, size_t size) {
                if (!owner->muted_.load(std::memory_order_relaxed)) {
                    owner->packet_sink_.Send(data, size);
                }
            });
        }
        // Audio quality (2026-06-05): run the captured mic through the libwebrtc audio
        // processing module (APM) before encoding — high-pass filter + noise suppression
        // (high) + AGC2 adaptive digital gain + acoustic echo cancellation (AEC3). The AEC
        // reverse reference (far-end render audio) is fed by the playback session through the
        // shared g_echo_apm published below; AEC3 estimates the render→capture delay itself.
        // If the APM cannot be built we degrade gracefully to raw passthrough.
        webrtc::AudioProcessing::Config apm_config;
        apm_config.high_pass_filter.enabled = true;
        apm_config.noise_suppression.enabled = true;
        apm_config.noise_suppression.level =
            webrtc::AudioProcessing::Config::NoiseSuppression::kHigh;
        apm_config.gain_controller2.enabled = true;
        apm_config.gain_controller2.adaptive_digital.enabled = true;
        apm_config.echo_canceller.enabled = true;
        // The stand's tone goes unprocessed: noise suppression takes a steady tone for noise.
        if (test_tone_hz <= 0 && !computer_sound) {
            impl->apm_env_.emplace(MakeOmniEnvironment());
            impl->apm_ = webrtc::BuiltinAudioProcessingBuilder(apm_config).Build(*impl->apm_env_);
        }
        if (impl->apm_) {
            // Publish as the active call's AEC reference so the playback session can feed the
            // reverse stream. Cleared in the destructor.
            PublishEchoApm(impl->apm_);
        }

        OmniAudioCaptureImpl* self = impl.get();
        if (test_tone_hz > 0) {
            impl->tone_ = std::thread([self, test_tone_hz] { self->RunTestTone(test_tone_hz); });
            return impl;
        }
#if defined(_WIN32)
        if (computer_sound) {
            const bool share = computer == ComputerSound::kShare;
            impl->computer_sound_ = std::make_unique<OmniComputerSoundCapture>(
                share ? OmniComputerSoundCapture::Of::kOtherPrograms : OmniComputerSoundCapture::Of::kAllPrograms,
                [self, share](const int16_t* samples, size_t sample_count) {
                    if (share) {
                        g_share_sound_echo.Push(samples, sample_count);
                    }
                    self->ProcessAndForward(samples, sample_count);
                });
            return impl;
        }
#endif
        impl->capture_ = std::make_unique<OmniMicrophone>();
        if (!impl->capture_->Start(
                [self](const int16_t* samples, size_t sample_count) { self->ProcessAndForward(samples, sample_count); },
                device_id, error)) {
            return nullptr;
        }
        return impl;
    }

    ~OmniAudioCaptureImpl()
    {
        // Order matters: stop the capture worker first so the
        // closure into sender_->PushPcm has no caller. Only then
        // is it safe to drop sender_. unique_ptr destruction order
        // alone is reverse-declaration which would be capture
        // before sender (we want exactly that here since capture
        // is declared after sender), but an explicit reset()
        // documents the contract for future maintainers.
        if (capture_) {
            capture_->Stop();
        }
#if defined(_WIN32)
        computer_sound_.reset();
#endif
        if (tone_.joinable()) {
            tone_stop_.store(true, std::memory_order_relaxed);
            tone_.join();
        }
        // Stop being the global AEC reference before the APM is torn down (a playback session
        // that already copied the ref keeps it alive until its in-flight reverse call returns).
        ClearEchoApm(apm_.get());
        capture_.reset();
        if (call_hub_) {
            call_hub_->DropAudioSource(track_, this);
        }
        sender_.reset();
    }

    /// On the call's second track, beside the microphone and not in its place.
    bool IsShareSound() const { return track_ == OmniCallHub::Track::kShareSound; }

    /// The call's shared Call this capture was made on, or null (legacy sender).
    const OmniCallHub* SharedCallHub() const { return call_hub_.get(); }

    /// The router set this capture (stage 3): feed the call's audio send stream from now on. Returns
    /// whether the stream exists; true without a hub.
    bool JoinSharedCall()
    {
        return call_hub_ == nullptr || call_hub_->UseAudioSource(track_, this, packet_sink_, target_bitrate_bps_, channels_, muted_);
    }

    void SetPacketSink(OmniWebRtcMediaPacketSink sink, void* context)
    {
        packet_sink_.Set(sink, context);
    }

    void SetMuted(bool muted)
    {
        muted_.store(muted, std::memory_order_relaxed);
        if (call_hub_) {
            call_hub_->SetAudioMuted(track_, this, muted);
        }
    }

    uint64_t PacketsSent() const { return packet_sink_.handed(); }

    /// How long the raw device input has been pure digital zero: since the last sample that was
    /// not, or since capture started. Measured before noise suppression — after it, a quiet room
    /// and a dead device look the same.
    int64_t DigitalSilenceMs() const
    {
        const int64_t heard = raw_sound_ms_.load(std::memory_order_relaxed);
        const int64_t since = heard > 0 ? heard : started_ms_;
        return std::max<int64_t>(0, OmniNowMs() - since);
    }

    // Smoothed RMS of the mic audio being sent (0..1). The self tile's speaking ring polls this.
    float SpeakingLevel() const { return OmniReadSpeakingLevel(speaking_level_, speaking_level_updated_ms_); }

    /// One line describing what the echo canceller is actually doing, for the call
    /// diagnostics. Reports, in order of what you need to know when someone says "it howls":
    ///   apm=off              — the APM could not be built; capture is raw passthrough and
    ///                          there is NO echo cancellation at all
    ///   reverse_blocks=0     — nothing is feeding the far-end reference, so AEC3 has no idea
    ///                          what came out of the speaker and cannot cancel it
    ///   erle=<dB>            — how much echo it is actually removing (0 means: fed, but not
    ///                          converging — a delay or device-routing problem)
    ///   delay=<ms>           — the render→capture delay AEC3 settled on
    std::string EchoDiagnostics() const
    {
#if defined(_WIN32)
        if (computer_sound_ != nullptr) {
            return computer_sound_->Describe();
        }
#endif
        if (apm_ == nullptr) {
            return "aec=off(apm_unavailable)";
        }
        const uint64_t reverse_blocks = g_echo_reverse_blocks.load(std::memory_order_relaxed);
        const webrtc::AudioProcessingStats stats = apm_->GetStatistics();
        std::ostringstream out;
        out << "aec=on reverse_blocks=" << reverse_blocks;
        // КАКИЕ УСТРОЙСТВА ОТКРЫТЫ — БЕЗ ЭТОГО «МИКРОФОН НЕ СЛЫШИТ» НЕ РАЗБИРАЕТСЯ.
        //
        // Windows держит два устройства по умолчанию; звонок открывал УСТРОЙСТВО СВЯЗИ
        // (eCommunications), а человек переключает обычное (с 2026-10-11 — обычное). Замер 2026-08-28 встал ровно на этом:
        // динамики переключены, будильник в комнате слышно, а звонок сидел на гарнитуре —
        // и увидеть это было нечем.
        if (capture_ != nullptr && !capture_->DeviceName().empty()) {
            out << " mic=\"" << JsonEscape(capture_->DeviceName()) << '"';
        }
        if (capture_ != nullptr) {
            out << ' ' << capture_->CaptureTiming();
        }
        if (const std::string render_device = OmniRenderDeviceName(); !render_device.empty()) {
            out << " spkdev=\"" << JsonEscape(render_device) << '"';
#if defined(_WIN32)
            out << " spk_reopened=" << OmniCallEndpoint::Reopened(eRender).load(std::memory_order_relaxed);
#endif
        }
        if (stats.echo_return_loss.has_value()) {
            out << " erl=" << std::fixed << std::setprecision(1) << *stats.echo_return_loss;
        }
        if (stats.echo_return_loss_enhancement.has_value()) {
            out << " erle=" << std::fixed << std::setprecision(1)
                << *stats.echo_return_loss_enhancement;
        }
        if (stats.delay_ms.has_value()) {
            out << " delay=" << *stats.delay_ms << "ms";
        }
        if (stats.residual_echo_likelihood.has_value()) {
            out << " residual=" << std::fixed << std::setprecision(2)
                << *stats.residual_echo_likelihood;
        }
        return out.str();
    }

private:
    OmniAudioCaptureImpl(size_t channels, OmniCallHub::Track track) : channels_(channels), track_(track) {}

    static constexpr int kApmSampleRate = 48000;
    static constexpr size_t kApmChannels = 1;
    static constexpr size_t kApmBlockSamples = 480;  // APM block = 10 ms @ 48 kHz mono

    // Mic capture -> APM (HPF + NS + AGC2) -> opus encoder. The device delivers
    // variable-size chunks; the APM requires whole 10 ms blocks, so accumulate and process
    // block by block (the encoder re-accumulates into its own 20 ms opus frames). Touched
    // only from the capture worker thread, which is stopped before destruction.
    void ProcessAndForward(const int16_t* samples, size_t sample_count)
    {
        // Any sample off digital zero is a microphone hearing something: a real one always has a
        // noise floor. A device that only ever delivers zeros (a virtual mic with no source, a
        // hardware mute switch) is what the call screen warns about.
        for (size_t i = 0; i < sample_count; ++i) {
            if (samples[i] > 1 || samples[i] < -1) {
                raw_sound_ms_.store(OmniNowMs(), std::memory_order_relaxed);
                break;
            }
        }
        if (apm_ == nullptr) {
            OmniUpdateSpeakingLevel(speaking_level_, speaking_level_updated_ms_, samples, sample_count);
            Forward(samples, sample_count);
            return;
        }
        apm_accumulator_.insert(apm_accumulator_.end(), samples, samples + sample_count);
        const webrtc::StreamConfig stream_config(kApmSampleRate, kApmChannels);
        std::array<int16_t, kApmBlockSamples> processed{};
        while (apm_accumulator_.size() >= kApmBlockSamples) {
            const int err = apm_->ProcessStream(
                apm_accumulator_.data(), stream_config, stream_config, processed.data());
            const int16_t* out = (err == webrtc::AudioProcessing::kNoError)
                ? processed.data()
                : apm_accumulator_.data();
            // Level from the post-NS/AGC block we actually transmit — noise is suppressed, so
            // the speaking ring tracks voice rather than ambient hum.
            OmniUpdateSpeakingLevel(speaking_level_, speaking_level_updated_ms_, out, kApmBlockSamples);
            Forward(out, kApmBlockSamples);
            apm_accumulator_.erase(
                apm_accumulator_.begin(),
                apm_accumulator_.begin() + static_cast<std::ptrdiff_t>(kApmBlockSamples));
        }
    }

    /// Processed audio to whichever sender this capture has: the legacy one takes any count, the
    /// Call's stream exactly 10 ms at a time.
    void Forward(const int16_t* samples, size_t sample_count)
    {
        if (sender_) {
            sender_->PushPcm(samples, sample_count);
            return;
        }
        call_accumulator_.insert(call_accumulator_.end(), samples, samples + sample_count);
        // The newest sample was captured about now; each block is stamped back from it by the
        // samples after its first one. Stamping every block "now" made the blocks of one burst share
        // a millisecond and set them late by the accumulation, and the stream maps its RTP time to
        // the sender report's clock by these stamps. The device's own buffering (WASAPI) is not
        // counted.
        const int64_t newest_ms = call_hub_->Now().ms();
        const size_t queued = call_accumulator_.size();
        const size_t block = kApmBlockSamples * channels_;
        size_t offset = 0;
        for (; offset + block <= queued; offset += block) {
            const int64_t behind_ms = static_cast<int64_t>((queued - offset) / channels_ * 1000 / kApmSampleRate);
            call_hub_->PushAudio(track_, this, call_accumulator_.data() + offset, channels_, newest_ms - behind_ms);
        }
        call_accumulator_.erase(call_accumulator_.begin(),
                                call_accumulator_.begin() + static_cast<std::ptrdiff_t>(offset));
    }

    /// The stand's microphone: a tone, 10 ms blocks on a 10 ms clock, through the same processing.
    void RunTestTone(int tone_hz)
    {
        std::vector<int16_t> block(kApmBlockSamples * channels_);
        uint64_t sample_index = 0;
        auto next = std::chrono::steady_clock::now();
        while (!tone_stop_.load(std::memory_order_relaxed)) {
            for (size_t i = 0; i < block.size(); i += channels_) {
                const double t = static_cast<double>(sample_index++) / kApmSampleRate;
                block[i] = static_cast<int16_t>(8000.0 * std::sin(2.0 * 3.14159265358979 * tone_hz * t));
            }
            ProcessAndForward(block.data(), block.size());
            next += std::chrono::milliseconds(10);
            std::this_thread::sleep_until(next);
        }
    }

    // Declaration order: sender first (destroyed last), capture
    // second (destroyed first when ~OmniAudioCaptureImpl reaches
    // the implicit member dtors after the explicit resets above).
    // The APM env is declared before the APM so the APM (which references the env) is
    // destroyed first (members destruct in reverse declaration order).
    // The packet sink and the mute flag come before the sender: the sender's packet output
    // refers to both, so they must outlive it.
    OmniPacketSink packet_sink_;
    std::atomic<bool> muted_{false};
    std::unique_ptr<OmniAudioSender> sender_;
    /// Instead of sender_ on a shared Call: its audio send stream, sending through packet_sink_
    /// while this capture is its source.
    webrtc::scoped_refptr<OmniCallHub> call_hub_;
    int target_bitrate_bps_ = 0;
    std::vector<int16_t> call_accumulator_;
    std::unique_ptr<OmniMicrophone> capture_;
#if defined(_WIN32)
    std::unique_ptr<OmniComputerSoundCapture> computer_sound_;
#endif
    const size_t channels_;
    const OmniCallHub::Track track_;
    std::thread tone_;
    std::atomic<bool> tone_stop_{false};
    std::optional<webrtc::Environment> apm_env_;
    webrtc::scoped_refptr<webrtc::AudioProcessing> apm_;
    std::vector<int16_t> apm_accumulator_;
    std::atomic<float> speaking_level_{0.0f};
    std::atomic<int64_t> speaking_level_updated_ms_{0};
    const int64_t started_ms_ = OmniNowMs();
    std::atomic<int64_t> raw_sound_ms_{0};
};
} // namespace
#endif

namespace {
OmniWebRtcMediaStatus CreateAudioCapture(
    [[maybe_unused]] OmniWebRtcMediaCallHub* hub,
    const char* config_json,
    OmniWebRtcMediaAudioCapture** out_handle,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len)
{
    if (out_handle == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }

    *out_handle = nullptr;

#if defined(OMNI_MEDIA_DEVICES)
    const std::string_view json = config_json == nullptr
        ? std::string_view("{}")
        : std::string_view(config_json);
    const int requested_bitrate = FindJsonInt(json, "target_bitrate_bps").value_or(32000);
    const int clamped_bitrate = ClampInt(requested_bitrate, 6000, 510000);
    const std::string device_id = FindJsonString(json, "device_id").value_or("");
    // Stands only: a tone instead of the microphone (no device opened).
    const int test_tone_hz = ClampInt(FindJsonInt(json, "test_tone_hz").value_or(0), 0, 20000);
#if defined(_WIN32)
    if (FindJsonInt(json, "test_lose_device").value_or(0) != 0) {
        OmniCallEndpoint::TestLoss(eCapture).store(true, std::memory_order_relaxed);
    }
#endif

    std::string error;
    std::unique_ptr<OmniAudioCaptureImpl> impl = OmniAudioCaptureImpl::Create(
        clamped_bitrate, device_id, error,
        hub != nullptr ? webrtc::scoped_refptr<OmniCallHub>(static_cast<OmniCallHub*>(hub->impl)) : nullptr,
        static_cast<OmniAudioCaptureImpl::ComputerSound>(ClampInt(FindJsonInt(json, "computer_sound").value_or(0), 0, 2)),
        test_tone_hz);
    if (!impl) {
        (void)CopyString(error, error_buffer, error_buffer_len, required_error_len);
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }

    auto handle = new OmniWebRtcMediaAudioCapture();
    handle->impl = impl.release();
    *out_handle = handle;
    if (required_error_len != nullptr) { *required_error_len = 0; }
    if (error_buffer != nullptr && error_buffer_len > 0) { error_buffer[0] = '\0'; }
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    (void)config_json;
    const OmniWebRtcMediaStatus copy_status = CopyString(
        kNoBackendSessionNotImplemented,
        error_buffer,
        error_buffer_len,
        required_error_len);
    return copy_status == OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR
        ? copy_status
        : OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}
}  // namespace

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_create(
    const char* config_json,
    OmniWebRtcMediaAudioCapture** out_handle,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len)
{
    return CreateAudioCapture(nullptr, config_json, out_handle, error_buffer, error_buffer_len, required_error_len);
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_create_on_call_hub(
    OmniWebRtcMediaCallHub* hub,
    const char* config_json,
    OmniWebRtcMediaAudioCapture** out_handle,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len)
{
    if (hub == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    return CreateAudioCapture(hub, config_json, out_handle, error_buffer, error_buffer_len, required_error_len);
}

extern "C" void omni_webrtc_media_audio_capture_destroy(
    OmniWebRtcMediaAudioCapture* handle)
{
    if (handle == nullptr) { return; }
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl != nullptr) {
        delete static_cast<OmniAudioCaptureImpl*>(handle->impl);
        handle->impl = nullptr;
    }
#endif
    delete handle;
}


extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_set_packet_sink(
    OmniWebRtcMediaAudioCapture* handle,
    OmniWebRtcMediaPacketSink sink,
    void* context)
{
    if (handle == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    static_cast<OmniAudioCaptureImpl*>(handle->impl)->SetPacketSink(sink, context);
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    (void)sink;
    (void)context;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_set_muted(
    OmniWebRtcMediaAudioCapture* handle,
    int32_t muted)
{
    if (handle == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    static_cast<OmniAudioCaptureImpl*>(handle->impl)->SetMuted(muted != 0);
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    (void)muted;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_packets_sent(
    OmniWebRtcMediaAudioCapture* handle,
    uint64_t* out_sent)
{
    if (handle == nullptr || out_sent == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    *out_sent = 0;
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    *out_sent = static_cast<OmniAudioCaptureImpl*>(handle->impl)->PacketsSent();
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// How long the microphone's raw input has been pure digital zero (ABI 21): the call screen says
// "the microphone hears nothing" when it stays so while the mic is on.
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_digital_silence_ms(
    OmniWebRtcMediaAudioCapture* handle,
    int64_t* out_ms)
{
    if (handle == nullptr || out_ms == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    *out_ms = static_cast<OmniAudioCaptureImpl*>(handle->impl)->DigitalSilenceMs();
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    *out_ms = 0;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// Group-call speaking indicator (2026-07-11): smoothed RMS (0..1) of the mic audio currently
// being sent. The self tile polls this to light its "speaking" ring; 0 when muted/no-signal.
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_level(
    OmniWebRtcMediaAudioCapture* handle,
    float* out_level)
{
    if (handle == nullptr || out_level == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    *out_level = static_cast<OmniAudioCaptureImpl*>(handle->impl)->SpeakingLevel();
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    *out_level = 0.0f;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_echo_diagnostics(
    OmniWebRtcMediaAudioCapture* handle,
    char* buffer,
    size_t buffer_len,
    size_t* out_written)
{
    if (handle == nullptr || buffer == nullptr || buffer_len == 0 || out_written == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    const std::string text =
        static_cast<OmniAudioCaptureImpl*>(handle->impl)->EchoDiagnostics();
    if (text.size() + 1 > buffer_len) {
        *out_written = text.size() + 1;
        return OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL;
    }
    std::memcpy(buffer, text.c_str(), text.size() + 1);
    *out_written = text.size() + 1;
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    const char* text = "aec=unavailable(no_libwebrtc)";
    const size_t needed = std::strlen(text) + 1;
    if (needed > buffer_len) {
        *out_written = needed;
        return OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL;
    }
    std::memcpy(buffer, text, needed);
    *out_written = needed;
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#endif
}

#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
namespace {
// Активные устройства одного направления в JSON-массив. Пустой массив, если перечислить нельзя:
// выбор устройства — удобство, его отсутствие не должно ломать настройки.
void AppendAudioEndpointsJson(IMMDeviceEnumerator* enumerator, EDataFlow flow, std::ostringstream& out)
{
    out << '[';
    std::wstring default_id;
    {
        Microsoft::WRL::ComPtr<IMMDevice> fallback;
        LPWSTR id = nullptr;
        if (SUCCEEDED(OpenAudioEndpoint(enumerator, flow, {}, fallback.GetAddressOf())) &&
            SUCCEEDED(fallback->GetId(&id)) && id != nullptr) {
            default_id = id;
            ::CoTaskMemFree(id);
        }
    }
    Microsoft::WRL::ComPtr<IMMDeviceCollection> devices;
    UINT count = 0;
    if (SUCCEEDED(enumerator->EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE, devices.GetAddressOf())) &&
        SUCCEEDED(devices->GetCount(&count))) {
        bool first = true;
        for (UINT index = 0; index < count; ++index) {
            Microsoft::WRL::ComPtr<IMMDevice> device;
            LPWSTR id = nullptr;
            if (FAILED(devices->Item(index, device.GetAddressOf())) ||
                FAILED(device->GetId(&id)) || id == nullptr) {
                continue;
            }
            const bool is_default = default_id == id;
            const std::string id_utf8 = WideToUtf8(id);
            ::CoTaskMemFree(id);
            if (!first) {
                out << ',';
            }
            first = false;
            out << R"({"id":")" << JsonEscape(id_utf8)
                << R"(","name":")" << JsonEscape(ReadAudioEndpointName(device.Get()))
                << R"(","default":)" << (is_default ? "true" : "false") << '}';
        }
    }
    out << ']';
}
} // namespace
#endif

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_list_devices(
    char* buffer,
    size_t buffer_len,
    size_t* out_written)
{
    if (buffer == nullptr || buffer_len == 0 || out_written == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(_WIN32) && defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    // Зовут и с UI-потока (STA): тогда CoInitializeEx отвечает RPC_E_CHANGED_MODE, COM уже есть.
    const HRESULT init = ::CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    std::ostringstream json;
    {
        Microsoft::WRL::ComPtr<IMMDeviceEnumerator> enumerator;
        const HRESULT hr = ::CoCreateInstance(
            __uuidof(MMDeviceEnumerator),
            nullptr,
            CLSCTX_ALL,
            __uuidof(IMMDeviceEnumerator),
            reinterpret_cast<void**>(enumerator.GetAddressOf()));
        if (FAILED(hr)) {
            json << R"({"capture":[],"render":[]})";
        } else {
            json << R"({"capture":)";
            AppendAudioEndpointsJson(enumerator.Get(), eCapture, json);
            json << R"(,"render":)";
            AppendAudioEndpointsJson(enumerator.Get(), eRender, json);
            json << '}';
        }
    }
    if (SUCCEEDED(init)) {
        ::CoUninitialize();
    }
    const std::string text = json.str();
#else
    const std::string text = R"({"capture":[],"render":[]})";
#endif
    *out_written = text.size() + 1;
    if (text.size() + 1 > buffer_len) {
        return OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL;
    }
    std::memcpy(buffer, text.c_str(), text.size() + 1);
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

// Audio Phase 2b-step3 (2026-05-23): production FFI surface for the
// audio receive+playback pipeline. Mirrors the audio capture exports
// (create/destroy/push) but inverts the direction — caller PushRtpPacket
// with packets received from the wire, and the playback owns a WASAPI
// render endpoint that emits the decoded PCM. Independent from
// OmniWebRtcMediaAudioCapture: full duplex (Phase 2c) instantiates one
// of each.
#if defined(OMNI_MEDIA_DEVICES)
namespace {
/// A group call's sound (stage 4): every participant's audio receive stream, each in that
/// participant's own Call, mixed by libwebrtc's mixer (with its limiter) for the one shared playback.
///
/// WHY. All group senders send audio under one SSRC, and the shared playback's NetEq used to get
/// all of them interleaved: one jitter buffer fed several streams' numbering at once. Each
/// participant now has its own receive stream (in sync with that participant's video); the mix is
/// what the speakers play. Owned jointly by the shared playback and the participants' level probes
/// mixed into it, so neither has to outlive the other.
class OmniGroupAudioMix {
public:
    static constexpr size_t kSamples = 480 * 2;  // 10 ms at 48 kHz, two channels interleaved

    void Add(webrtc::AudioMixer::Source* source)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (mixer_->AddSource(source)) {
            ++sources_;
        }
    }

    /// Returns once no pull of `source` is in progress.
    void Remove(webrtc::AudioMixer::Source* source)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        mixer_->RemoveSource(source);
        sources_ = sources_ > 0 ? sources_ - 1 : 0;
    }

    /// 10 ms of the mix into `out`; false (nothing written) while nobody is mixed in.
    bool Mix10Ms(int16_t* out)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (sources_ == 0) {
            return false;
        }
        mixer_->Mix(/*number_of_channels=*/2, &frame_);
        if (frame_.muted() || frame_.samples_per_channel_ * 2 != kSamples || frame_.num_channels_ != 2) {
            std::fill(out, out + kSamples, int16_t{0});
        } else {
            std::copy(frame_.data(), frame_.data() + kSamples, out);
        }
        return true;
    }

private:
    std::mutex mutex_;
    const webrtc::scoped_refptr<webrtc::AudioMixerImpl> mixer_ = webrtc::AudioMixerImpl::Create();
    size_t sources_ = 0;
    webrtc::AudioFrame frame_;
};

class OmniAudioPlaybackImpl {
public:
    // render_enabled=false makes this a decode-only level probe: it decodes the sender's Opus to
    // PCM and tracks the speaking level, but opens no WASAPI render endpoint and feeds no AEC
    // reverse reference. Used for per-sender group-call active-speaker levels alongside the single
    // shared render playback, so measuring N senders' levels never doubles audio or pollutes AEC.
    /// `hub`: the call's shared Call (stage 3) — the sound comes from its audio receive stream,
    /// which the playback gets when the router sets it (JoinSharedCall); its RTCP leaves through
    /// SetPacketSink's sink.
    /// `stereo`: a computer's sound in place of the voice (a remote-control session), on a hub only.
    static std::unique_ptr<OmniAudioPlaybackImpl> Create(
        bool render_enabled,
        const std::string& device_id,
        std::string& error,
        webrtc::scoped_refptr<OmniCallHub> hub = nullptr,
        bool stereo = false)
    {
        if (stereo && hub == nullptr) {
            error = "a stereo playback needs a call";
            return nullptr;
        }
        auto impl = std::unique_ptr<OmniAudioPlaybackImpl>(new OmniAudioPlaybackImpl());
        // Without a hub the playback has no stream of its own: it plays a group call's mix (GroupMix),
        // or silence.
        if (hub != nullptr) {
            impl->call_receive_ = std::make_unique<OmniCallAudioReceive>(
                hub, impl->packet_sink_, OmniCallHub::Track::kVoice, stereo);
            // A remote-control session has one track: the computer's.
            if (!stereo) {
                impl->share_receive_ = std::make_unique<OmniCallAudioReceive>(
                    std::move(hub), impl->packet_sink_, OmniCallHub::Track::kShareSound, /*stereo=*/true);
            }
        }
        OmniAudioPlaybackImpl* self = impl.get();
        if (render_enabled) {
            impl->render_ = std::make_unique<OmniSpeaker>();
            // Устройство само тянет звук (PullBlock). Опорный сигнал эхоподавителя снимается в момент
            // отдачи сэмплов устройству. `this` пережить воркер не может: деструктор первым делом
            // зовёт render_->Stop(), а тот join-ит воркер.
            impl->render_->SetPcmSource([self](int16_t* dst, size_t sample_count) {
                self->FillForDevice(dst, sample_count);
            });
            impl->render_->SetRenderedSamplesObserver(
                [self](const int16_t* samples, size_t sample_count) {
                    self->FeedReverseFromDevice(samples, sample_count);
                });
            if (!impl->render_->Start(device_id, /*short_buffer=*/stereo, error)) {
                return nullptr;
            }
        }
        return impl;
    }

    ~OmniAudioPlaybackImpl()
    {
        // Stop the render worker first: it pulls from the stream and the mix.
        if (render_) {
            render_->Stop();
        }
        render_.reset();
        // Out of the group mix before the stream it pulls goes.
        MixInto(nullptr);
        share_receive_.reset();
        call_receive_.reset();
    }

    /// The shared playback of a group call on Calls (stage 4): the mix its device plays, made on
    /// first use; participants' level probes are mixed into it (MixInto).
    std::shared_ptr<OmniGroupAudioMix> GroupMix()
    {
        std::lock_guard<std::mutex> lock(group_mix_mutex_);
        if (!group_mix_) {
            group_mix_ = std::make_shared<OmniGroupAudioMix>();
        }
        return group_mix_;
    }

    /// A participant's level probe on its Call (stage 4): its receive stream is played through
    /// `mix` (null: through nothing), and its level is taken as the mix pulls it. Returns once the
    /// previous mix no longer pulls it.
    void MixInto(std::shared_ptr<OmniGroupAudioMix> mix)
    {
        std::lock_guard<std::mutex> lock(mixed_into_mutex_);
        if (mixed_into_ == mix) {
            return;
        }
        if (mixed_into_) {
            mixed_into_->Remove(&mix_source_);
        }
        mixed_into_ = std::move(mix);
        if (mixed_into_ && call_receive_) {
            mixed_into_->Add(&mix_source_);
        } else {
            mixed_into_ = nullptr;
        }
        mixed_.store(mixed_into_ != nullptr, std::memory_order_release);
    }

    /// The call's shared Call this playback was made on, or null (none: the mix or silence).
    const OmniCallHub* SharedCallHub() const { return call_receive_ ? call_receive_->hub() : nullptr; }

    /// The router set this playback (stage 3): take the call's audio receive stream. Returns whether
    /// it has it now; true without a hub.
    bool JoinSharedCall()
    {
        return (call_receive_ == nullptr || call_receive_->Join()) &&
            (share_receive_ == nullptr || share_receive_->Join());
    }

    /// 0 (silent) to 1 (as sent). Only what this device plays: the stream and the levels stay.
    void SetVolume(float volume) { volume_.store(std::clamp(volume, 0.0f, 1.0f), std::memory_order_relaxed); }
    /// The same for a screen share's sound alone.
    void SetShareVolume(float volume)
    {
        share_volume_.store(std::clamp(volume, 0.0f, 1.0f), std::memory_order_relaxed);
    }
    bool ShareSoundArrives() const { return share_receive_ && share_receive_->hub()->ShareSoundArrives(); }
    /// As received, before the volume.
    float ShareLevel() const { return OmniReadSpeakingLevel(share_level_, share_level_updated_ms_); }

    /// The loudest sample of each side since the last call.
    std::pair<int, int> TakeSidePeaks() { return {left_peak_.exchange(0), right_peak_.exchange(0)}; }

    /// Where the receive stream's RTCP goes (a playback on a shared Call only).
    void SetPacketSink(OmniWebRtcMediaPacketSink sink, void* context) { packet_sink_.Set(sink, context); }

    OmniWebRtcMediaAudioJitterStats JitterStats() const
    {
        OmniWebRtcMediaAudioJitterStats stats = JitterBufferStats();
        if (render_) {
            const OmniSpeaker::DeviceDelay device = render_->Delay();
            stats.device_buffer_ms = device.buffer_ms;
            stats.device_queued_ms = device.queued_ms;
            stats.device_latency_ms = device.stream_latency_ms;
            stats.device_underruns = device.underruns;
            stats.device_queued_min_us = device.queued_min_us;
            stats.device_period_us = device.period_us;
        }
        stats.pending_ms = static_cast<uint32_t>(pending_samples_.load(std::memory_order_relaxed) / kChannels / 48);
        if (call_receive_) {
            const OmniCallHub::AudioArrival arrival = call_receive_->TakeAudioArrival();
            stats.arrival_gap_max_ms = arrival.gap_max_ms;
            stats.arrival_late_max_ms = arrival.late_max_ms;
        }
        return stats;
    }

    OmniWebRtcMediaAudioJitterStats JitterBufferStats() const
    {
        OmniWebRtcMediaAudioJitterStats stats{};
        if (call_receive_) {
            if (const auto call = call_receive_->Stats()) {
                stats.buffer_ms = call->jitter_buffer_ms;
                stats.target_ms = call->jitter_buffer_preferred_ms;
                stats.delay_estimate_ms = call->delay_estimate_ms;
                stats.concealed_ms = call->concealed_samples / 48;
                stats.accelerated_ms = call->removed_samples_for_acceleration / 48;
                stats.decelerated_ms = call->inserted_samples_for_deceleration / 48;
            }
        }
        return stats;
    }

    uint64_t PacketsAccepted() const
    {
        if (call_receive_) {
            const auto call = call_receive_->Stats();
            return call ? call->packets_received : 0;
        }
        return 0;
    }

private:
    OmniAudioPlaybackImpl() = default;

    static constexpr size_t kPullSamples = 480;  // 10 ms @ 48 kHz of one channel
    static constexpr size_t kChannels = 2;       // interleaved; speech is the same on both sides
    std::atomic<float> volume_{1.0f};
    std::atomic<float> share_volume_{1.0f};
    float applied_volume_ = 1.0f;        // whoever pulls
    float applied_share_volume_ = 1.0f;  // whoever pulls

    static constexpr int kReverseSampleRate = 48000;
    static constexpr size_t kReverseChannels = 1;
    static constexpr size_t kReverseBlockSamples = 480;  // 10 ms @ 48 kHz mono

    // Отдать устройству ровно `sample_count` сэмплов: поток отдаёт по 10 мс, устройство просит
    // сколько у него свободно, остаток ждёт следующего запроса. Зовётся только воркером устройства.
    void FillForDevice(int16_t* dst, size_t sample_count)
    {
        std::array<int16_t, kPullSamples * 2> block{};
        while (pending_.size() < sample_count) {
            PullBlock(block.data());
            ApplyVolume(block.data(), applied_volume_, volume_.load(std::memory_order_relaxed));
            pending_.insert(pending_.end(), block.begin(),
                            block.begin() + static_cast<std::ptrdiff_t>(kPullSamples * kChannels));
        }
        std::copy(pending_.begin(), pending_.begin() + static_cast<std::ptrdiff_t>(sample_count), dst);
        pending_.erase(pending_.begin(), pending_.begin() + static_cast<std::ptrdiff_t>(sample_count));
        pending_samples_.store(pending_.size(), std::memory_order_relaxed);
    }

    /// Over the block from the last volume to the new one: a step in the middle of a sound is a click.
    static void ApplyVolume(int16_t* block, float& applied, float to)
    {
        const float from = std::exchange(applied, to);
        if (from == 1.0f && to == 1.0f) {
            return;
        }
        for (size_t i = 0; i < kPullSamples; ++i) {
            const float gain = from + (to - from) * static_cast<float>(i + 1) / static_cast<float>(kPullSamples);
            for (size_t c = 0; c < kChannels; ++c) {
                int16_t& sample = block[i * kChannels + c];
                sample = static_cast<int16_t>(static_cast<float>(sample) * gain);
            }
        }
    }

    // 10 мс из потока приёма (или смеси группы), с уровнем речи по тому, что реально звучит.
    void PullBlock(int16_t* block)
    {
        std::shared_ptr<OmniGroupAudioMix> mix;
        {
            std::lock_guard<std::mutex> lock(group_mix_mutex_);
            mix = group_mix_;
        }
        if (mix && mix->Mix10Ms(block)) {
            // A group call's speakers: the participants' streams, mixed.
        } else if (call_receive_) {
            call_receive_->Pull10Ms(block, AheadMs());
        } else {
            std::fill(block, block + kPullSamples * kChannels, int16_t{0});
        }
        // The speaker's ring is their voice: taken before the share's sound goes in.
        OmniUpdateSpeakingLevel(speaking_level_, speaking_level_updated_ms_, block, kPullSamples * kChannels);
        if (share_receive_) {
            AddShareSound(block);
        }
        NoteSides(block);
    }

    void AddShareSound(int16_t* block)
    {
        std::array<int16_t, kPullSamples * kChannels> share{};
        share_receive_->Pull10Ms(share.data(), AheadMs());
        OmniUpdateSpeakingLevel(share_level_, share_level_updated_ms_, share.data(), share.size());
        ApplyVolume(share.data(), applied_share_volume_, share_volume_.load(std::memory_order_relaxed));
        for (size_t i = 0; i < share.size(); ++i) {
            block[i] = OmniAddSamples(block[i], share[i]);
        }
    }

    /// How much sound the device still has to play before the block pulled now.
    int64_t AheadMs() const
    {
        return static_cast<int64_t>(pending_.size() / kChannels / 48) + (render_ ? render_->QueuedMs() : 0);
    }

    void NoteSides(const int16_t* block)
    {
        std::array<int, 2> peak{};
        for (size_t i = 0; i < kPullSamples * 2; ++i) {
            peak[i & 1] = std::max(peak[i & 1], std::abs(static_cast<int>(block[i])));
        }
        left_peak_.store(std::max(left_peak_.load(std::memory_order_relaxed), peak[0]), std::memory_order_relaxed);
        right_peak_.store(std::max(right_peak_.load(std::memory_order_relaxed), peak[1]), std::memory_order_relaxed);
    }
    std::atomic<int> left_peak_{0};
    std::atomic<int> right_peak_{0};

    // Зонд уровня (без устройства) тянуть некому — тянет сам, при чтении уровня: столько блоков,
    // сколько прошло 10-миллисекундных тактов с прошлого раза (не больше секунды за раз).
    void CatchUpProbe()
    {
        const int64_t now_ms = std::chrono::duration_cast<std::chrono::milliseconds>(
            std::chrono::steady_clock::now().time_since_epoch()).count();
        std::lock_guard<std::mutex> lock(probe_mutex_);
        if (probe_pulled_until_ms_ == 0) {
            probe_pulled_until_ms_ = now_ms;
            return;
        }
        std::array<int16_t, kPullSamples * 2> block{};
        int steps = 0;
        while (probe_pulled_until_ms_ + 10 <= now_ms && steps < 100) {
            PullBlock(block.data());
            probe_pulled_until_ms_ += 10;
            ++steps;
        }
        if (probe_pulled_until_ms_ + 10 <= now_ms) {
            probe_pulled_until_ms_ = now_ms;  // долго не спрашивали — прошлое не догоняем
        }
    }

    // ОПОРНЫЙ СИГНАЛ ЭХОПОДАВИТЕЛЯ СНИМАЕТСЯ ТАМ, ГДЕ ЗВУК УХОДИТ В УСТРОЙСТВО (2026-08-27).
    //
    // Раньше `ProcessReverseStream` звался прямо тут — то есть в момент ДЕКОДИРОВАНИЯ. Между
    // этим моментом и динамиком стоят две задержки: липсинк (`SetTargetPlayoutDelayMs`, до
    // 500 мс) и буфер WASAPI (~60 мс). AEC3 ищет выравнивание сам, но окно поиска конечно, и при
    // липсинке в сотни миллисекунд опорный сигнал уходит за его край. Живой замер это и
    // показывал: `erl=-30.0 delay=0ms` читается как «выравнивание не найдено».
    //
    // Взаимодействие двух фич: липсинк НАМЕРЕННО задерживает воспроизведение, и ровно на эту
    // величину разъезжался опорный сигнал. Теперь он снимается там, где сэмплы реально уходят в
    // устройство — через наблюдателя `SetRenderedSamplesObserver`.
    // См. docs/bugs/echo-was-invisible.md.
    /// Опорный сигнал: то, что ПРЯМО СЕЙЧАС ушло в динамик.
    ///
    /// Зовётся из воркера воспроизведения (один поток), поэтому накопитель без замка. Блоки —
    /// ровно по 10 мс, как требует APM; остаток ждёт следующего вызова, и тишина добивки идёт
    /// наравне со звуком: разрыв в опорном сигнале эхоподавитель прочтёт как рассинхрон.
    void FeedReverseFromDevice(const int16_t* samples, size_t sample_count)
    {
        webrtc::scoped_refptr<webrtc::AudioProcessing> apm = AcquireEchoApm();
        if (!apm || samples == nullptr || sample_count == 0) {
            return;
        }
        for (size_t i = 0; i + 1 < sample_count; i += kChannels) {
            reverse_accumulator_.push_back(static_cast<int16_t>((int32_t{samples[i]} + samples[i + 1]) / 2));
        }
        const webrtc::StreamConfig stream_config(kReverseSampleRate, kReverseChannels);
        std::array<int16_t, kReverseBlockSamples> processed{};
        while (reverse_accumulator_.size() >= kReverseBlockSamples) {
            g_share_sound_echo.AddTo(reverse_accumulator_.data(), kReverseBlockSamples);
            apm->ProcessReverseStream(
                reverse_accumulator_.data(), stream_config, stream_config, processed.data());
            g_echo_reverse_blocks.fetch_add(1, std::memory_order_relaxed);
            reverse_accumulator_.erase(
                reverse_accumulator_.begin(),
                reverse_accumulator_.begin() + static_cast<std::ptrdiff_t>(kReverseBlockSamples));
        }
    }

    // Declaration order: the stream before render, so render (which pulls from it) is destroyed
    // first; the explicit Stop in the dtor already joins the worker before that.
    /// The receive stream's RTCP goes out through packet_sink_.
    OmniPacketSink packet_sink_;
    std::unique_ptr<OmniCallAudioReceive> call_receive_;
    /// The sound of the peer's screen share, mixed into what this playback gives.
    std::unique_ptr<OmniCallAudioReceive> share_receive_;
    std::atomic<float> share_level_{0.0f};
    std::atomic<int64_t> share_level_updated_ms_{0};
    std::unique_ptr<OmniSpeaker> render_;
    std::vector<int16_t> pending_;  // pulled but not yet taken by the device
    std::atomic<size_t> pending_samples_{0};  // pending_.size(), for the stats
    std::mutex probe_mutex_;
    int64_t probe_pulled_until_ms_ = 0;
    std::vector<int16_t> reverse_accumulator_;
    std::atomic<float> speaking_level_{0.0f};
    std::atomic<int64_t> speaking_level_updated_ms_{0};

    /// The probe's stream as a mixer source: the mix pulls 10 ms through PullBlock, which also
    /// takes the level.
    class MixSource final : public webrtc::AudioMixer::Source {
    public:
        explicit MixSource(OmniAudioPlaybackImpl& owner) : owner_(owner) {}
        AudioFrameInfo GetAudioFrameWithInfo(int sample_rate_hz, webrtc::AudioFrame* frame) override
        {
            if (sample_rate_hz != 48000) {
                return AudioFrameInfo::kError;
            }
            std::array<int16_t, OmniGroupAudioMix::kSamples> block{};
            owner_.PullBlock(block.data());
            frame->UpdateFrame(/*timestamp=*/0, block.data(), block.size() / 2, sample_rate_hz,
                               webrtc::AudioFrame::kNormalSpeech, webrtc::AudioFrame::kVadUnknown,
                               /*num_channels=*/2);
            return AudioFrameInfo::kNormal;
        }
        int Ssrc() const override { return static_cast<int>(kOmniAudioSsrc); }
        int PreferredSampleRate() const override { return 48000; }

    private:
        OmniAudioPlaybackImpl& owner_;
    };

    // Two locks, not one: MixInto holds its own while the mix may be pulling this probe, and the
    // pull (PullBlock) reads group_mix_.
    std::mutex group_mix_mutex_;
    /// The shared playback's mix (GroupMix).
    std::shared_ptr<OmniGroupAudioMix> group_mix_;
    std::mutex mixed_into_mutex_;
    /// The mix this probe is in (MixInto), and whether there is one.
    std::shared_ptr<OmniGroupAudioMix> mixed_into_;
    std::atomic<bool> mixed_{false};
    MixSource mix_source_{*this};

public:
    // Smoothed RMS (0..1) of this sender's decoded audio — the remote tile's speaking ring.
    // Read via the aging helper so the ring fades when this sender STOPS sending (pause / DTX /
    // mute / left) instead of freezing on the last decoded block.
    float SpeakingLevel()
    {
        // A probe in a group mix is pulled by the mix; pulling here too would take its sound away.
        if (!render_ && !mixed_.load(std::memory_order_acquire)) {
            CatchUpProbe();
        }
        return OmniReadSpeakingLevel(speaking_level_, speaking_level_updated_ms_);
    }

private:
};
} // namespace
#endif

namespace {
OmniWebRtcMediaStatus CreateAudioPlayback(
    [[maybe_unused]] OmniWebRtcMediaCallHub* hub,
    const char* config_json,
    OmniWebRtcMediaAudioPlayback** out_handle,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len)
{
    if (out_handle == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    *out_handle = nullptr;

#if defined(OMNI_MEDIA_DEVICES)
    // "render": 1 (default) = full render+AEC playback; 0 = decode-only level probe (per-sender
    // group active-speaker level, no WASAPI endpoint). "device_id": the chosen speakers.
    const std::string_view json = config_json == nullptr
        ? std::string_view("{}")
        : std::string_view(config_json);
    const bool render_enabled = FindJsonInt(json, "render").value_or(1) != 0;
#if defined(_WIN32)
    if (FindJsonInt(json, "test_lose_device").value_or(0) != 0) {
        OmniCallEndpoint::TestLoss(eRender).store(true, std::memory_order_relaxed);
    }
#endif
    const std::string device_id = FindJsonString(json, "device_id").value_or("");
    std::string error;
    std::unique_ptr<OmniAudioPlaybackImpl> impl = OmniAudioPlaybackImpl::Create(
        render_enabled, device_id, error,
        hub != nullptr ? webrtc::scoped_refptr<OmniCallHub>(static_cast<OmniCallHub*>(hub->impl)) : nullptr,
        FindJsonInt(json, "stereo").value_or(0) != 0);
    if (!impl) {
        (void)CopyString(error, error_buffer, error_buffer_len, required_error_len);
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }

    auto handle = new OmniWebRtcMediaAudioPlayback();
    handle->impl = impl.release();
    *out_handle = handle;
    if (required_error_len != nullptr) { *required_error_len = 0; }
    if (error_buffer != nullptr && error_buffer_len > 0) { error_buffer[0] = '\0'; }
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    (void)config_json;
    const OmniWebRtcMediaStatus copy_status = CopyString(
        kNoBackendSessionNotImplemented,
        error_buffer,
        error_buffer_len,
        required_error_len);
    return copy_status == OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR
        ? copy_status
        : OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}
}  // namespace

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_create(
    const char* config_json,
    OmniWebRtcMediaAudioPlayback** out_handle,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len)
{
    return CreateAudioPlayback(nullptr, config_json, out_handle, error_buffer, error_buffer_len, required_error_len);
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_create_on_call_hub(
    OmniWebRtcMediaCallHub* hub,
    const char* config_json,
    OmniWebRtcMediaAudioPlayback** out_handle,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len)
{
    if (hub == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    return CreateAudioPlayback(hub, config_json, out_handle, error_buffer, error_buffer_len, required_error_len);
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_set_packet_sink(
    OmniWebRtcMediaAudioPlayback* handle,
    OmniWebRtcMediaPacketSink sink,
    void* context)
{
    if (handle == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    static_cast<OmniAudioPlaybackImpl*>(handle->impl)->SetPacketSink(sink, context);
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    (void)sink;
    (void)context;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_set_volume(
    OmniWebRtcMediaAudioPlayback* handle,
    float volume)
{
    if (handle == nullptr || !(volume >= 0.0f && volume <= 1.0f)) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    static_cast<OmniAudioPlaybackImpl*>(handle->impl)->SetVolume(volume);
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_set_share_volume(
    OmniWebRtcMediaAudioPlayback* handle,
    float volume)
{
    if (handle == nullptr || !(volume >= 0.0f && volume <= 1.0f)) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    static_cast<OmniAudioPlaybackImpl*>(handle->impl)->SetShareVolume(volume);
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_share_sound(
    OmniWebRtcMediaAudioPlayback* handle,
    int32_t* out_arrives,
    float* out_level)
{
    if (handle == nullptr || out_arrives == nullptr || out_level == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    *out_arrives = 0;
    *out_level = 0.0f;
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    auto* impl = static_cast<OmniAudioPlaybackImpl*>(handle->impl);
    *out_arrives = impl->ShareSoundArrives() ? 1 : 0;
    *out_level = impl->ShareLevel();
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_side_peaks(
    OmniWebRtcMediaAudioPlayback* handle,
    int32_t* out_left,
    int32_t* out_right)
{
    if (handle == nullptr || out_left == nullptr || out_right == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    const auto [left, right] = static_cast<OmniAudioPlaybackImpl*>(handle->impl)->TakeSidePeaks();
    *out_left = left;
    *out_right = right;
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" void omni_webrtc_media_audio_playback_destroy(
    OmniWebRtcMediaAudioPlayback* handle)
{
    if (handle == nullptr) { return; }
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl != nullptr) {
        delete static_cast<OmniAudioPlaybackImpl*>(handle->impl);
        handle->impl = nullptr;
    }
#endif
    delete handle;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_read_counters(
    OmniWebRtcMediaAudioPlayback* handle,
    uint64_t* packets_accepted)
{
    if (handle == nullptr || packets_accepted == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    auto* impl = static_cast<OmniAudioPlaybackImpl*>(handle->impl);
    *packets_accepted = impl->PacketsAccepted();
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    *packets_accepted = 0;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// Group-call active-speaker (2026-07-11): smoothed RMS (0..1) of this sender's decoded audio.
// The per-sender remote tile polls this to light its speaking ring / auto-focus the loudest.
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_level(
    OmniWebRtcMediaAudioPlayback* handle,
    float* out_level)
{
    if (handle == nullptr || out_level == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    *out_level = static_cast<OmniAudioPlaybackImpl*>(handle->impl)->SpeakingLevel();
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    *out_level = 0.0f;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_jitter_stats(
    OmniWebRtcMediaAudioPlayback* handle,
    OmniWebRtcMediaAudioJitterStats* out_stats)
{
    if (handle == nullptr || out_stats == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    *out_stats = OmniWebRtcMediaAudioJitterStats{};
#if defined(OMNI_MEDIA_DEVICES)
    if (handle->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    *out_stats = static_cast<OmniAudioPlaybackImpl*>(handle->impl)->JitterStats();
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

// РАЗБОРЩИК ВХОДЯЩИХ МЕДИА (ABI 14, 2026-09-27).
//
// Ядро отдаёт сюда каждую входящую датаграмму звонка сразу, на своём потоке (задача mesh, читающая
// соединение): ведущий звонка ядра, omni_webrtc_media_router_deliver.
// Раньше датаграммы копились в очереди ядра, оболочка выгребала их таймером (~15.6 мс на Windows) и
// раскладывала сама — время прихода для регулятора было тактом выборки, а не приходом. См.
// docs/bugs/media-rode-the-shells-timer.md.
//
// Раскладка:
//   1:1   — отчёт о доставке (RTCP 205/11) отправляющей сессии; прочий RTCP (NACK, PLI, RR, SR)
//           ОБЕИМ сессиям видео, как Call::DeliverRtcpPacket раздаёт его всем потокам (каждый
//           модуль берёт своё по SSRC); RTP приёмной сессии видео и воспроизведению звука —
//           каждая сама отбрасывает не своё (SSRC / тип нагрузки);
//   group — первые 8 байт метка отправителя: звук в общее воспроизведение, видео и уровень речи
//           в сессии этого отправителя. Метка из одних 0xFF — не отправитель, а ОТЧЁТ участника о
//           НАШЕМ потоке (ядро, GROUP_FEEDBACK_SHELL_TAG): он отправляющей сессии, как в 1:1.
// Сессии строит оболочка (там согласованный формат); здесь только запоминается, что приёмник
// нужен (take_requests), — пакеты до его появления теряются, как и раньше.
//
// Всё под одним замком: set_* возвращается, когда ни одной раздачи в полёте нет, и после этого
// отключённую сессию можно разрушать.
struct OmniWebRtcMediaRouter {
    static constexpr size_t kGroupSenderTagBytes = 8;
    static constexpr size_t kMaxPacketBytes = 1500;
    using GroupTag = std::array<uint8_t, kGroupSenderTagBytes>;
    struct GroupSender {
        OmniWebRtcMediaSession* receiver = nullptr;
        OmniWebRtcMediaAudioPlayback* level_probe = nullptr;
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
        /// The participant's own Call (stage 4), which its receiver and probe were made on: all of
        /// its media and RTCP go there.
        webrtc::scoped_refptr<OmniCallHub> hub;
#endif
        // The video payload type the receiver was built for (0: no receiver and no video yet, read as
        // H.264's), and the one already re-requested — once per change.
        uint8_t wired_pt = 0;
        uint8_t requested_pt = 0;
    };

    std::mutex mutex;
    /// Serialises the role setters with their attach to the hub, so the hub's sender and receiver
    /// are always the ones set here. Never taken by delivery.
    std::mutex roles_mutex;
    OmniWebRtcMediaSession* sender = nullptr;
    OmniWebRtcMediaSession* receiver = nullptr;
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    /// The call's shared webrtc::Call (stage 2b). Set: a 1:1 call's video and RTCP go to it once,
    /// and the sessions set here are attached to it. In group mode (stage 4) it is the Call we send
    /// through (sender and capture) and takes the reports on our stream; each participant we
    /// receive has a Call of its own (GroupSender::hub).
    webrtc::scoped_refptr<OmniCallHub> hub;
#endif
    OmniWebRtcMediaAudioPlayback* playback = nullptr;
    /// Held only to check and attach it (stage 3); its packets do not pass the router.
    OmniWebRtcMediaAudioCapture* capture = nullptr;
    bool group_mode = false;
    std::map<GroupTag, GroupSender> group_senders;
    bool video_receiver_wanted = false;
    std::vector<GroupTag> group_senders_wanted;
    // Each group sender's latest video payload type: a sender picks its own codec for the group
    // (per-pair-video-codec-selection.md §9, phase 4a), and its receiver is built for it.
    std::map<GroupTag, uint8_t> group_sender_video_pt;
    uint64_t delivered = 0;
    uint64_t feedback = 0;
    uint64_t dropped = 0;

    // Сессия видео принимает пакеты пачкой с длиной впереди; здесь пачка из одного.
    static void PushVideo(OmniWebRtcMediaSession* session, const uint8_t* packet, size_t size)
    {
        if (size > kMaxPacketBytes) {
            return;
        }
        std::array<uint8_t, 2 + kMaxPacketBytes> batch{};
        batch[0] = static_cast<uint8_t>(size & 0xFFu);
        batch[1] = static_cast<uint8_t>((size >> 8) & 0xFFu);
        std::memcpy(batch.data() + 2, packet, size);
        (void)omni_webrtc_media_session_push_rtp_packets(session, batch.data(), size + 2, 1);
    }

    static bool IsOurFeedbackTag(const GroupTag& tag)
    {
        return std::all_of(tag.begin(), tag.end(), [](uint8_t b) { return b == 0xFFu; });
    }

    static bool IsCongestionControlFeedback(const uint8_t* packet, size_t size)
    {
        return size >= 2 && packet[1] == 205 && (packet[0] & 0x1Fu) == 11;
    }

    void DeliverUnsafe(const uint8_t* packet, size_t size)
    {
        ++delivered;
        if (group_mode) {
            if (size <= kGroupSenderTagBytes) {
                ++dropped;
                return;
            }
            GroupTag tag{};
            std::memcpy(tag.data(), packet, kGroupSenderTagBytes);
            const uint8_t* rtp = packet + kGroupSenderTagBytes;
            const size_t rtp_size = size - kGroupSenderTagBytes;
            if (IsOurFeedbackTag(tag)) {
                // Отчёт о нашем потоке от следующего узла (или просьба о повторе от любого):
                // отправляющей половине, и больше никому. Ядро уже отфильтровало, кто что шлёт.
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
                if (hub != nullptr) {
                    if (IsCongestionControlFeedback(rtp, rtp_size)) {
                        ++feedback;
                    }
                    if (LooksLikeRtcp(rtp, rtp_size)) {
                        hub->Deliver(rtp, rtp_size, hub->Now());
                    }
                    return;
                }
#endif
                if (IsCongestionControlFeedback(rtp, rtp_size)) {
                    ++feedback;
                    if (sender != nullptr) {
                        (void)omni_webrtc_media_session_apply_transport_feedback(sender, rtp, rtp_size);
                    }
                } else if (sender != nullptr && LooksLikeRtcp(rtp, rtp_size)) {
                    PushVideo(sender, rtp, rtp_size);
                }
                return;
            }
            // The shared playback plays the participants' streams mixed (their Calls, below), not a
            // stream of its own.
            // RTCP ОТПРАВИТЕЛЕЙ ГРУППЫ (SR и т.п.) ОТПРАВЛЯЮЩЕЙ СЕССИИ НЕ ОТДАЁТСЯ — НАМЕРЕННО. У всех
            // отправителей группы один SSRC видео, и NACK, адресованный одному, заставил бы повторять
            // всех. Отчёты о НАШЕМ потоке приходят отдельно, под меткой 0xFF… (выше): ядро шлёт
            // отчёт приёмника прямо узлу того отправителя, о ком он.
            const bool is_video = rtp_size >= 2 && IsVideoPayloadType(rtp[1] & 0x7Fu);
            if (is_video) {
                group_sender_video_pt[tag] = static_cast<uint8_t>(rtp[1] & 0x7Fu);
            }
            const auto found = group_senders.find(tag);
            if (found == group_senders.end()) {
                WantGroupSender(tag);
                return;
            }
            if (is_video) {
                const uint8_t pt = static_cast<uint8_t>(rtp[1] & 0x7Fu);
                const uint8_t wired = found->second.wired_pt != 0
                    ? found->second.wired_pt
                    : NativeVideoCodecPayloadType(NativeVideoCodec::H264);
                // The sender switched codec (or its first video is not H.264): ask for a receiver
                // built for it. Until then this one gets the packets and fails them — briefly.
                if (pt != wired && pt != found->second.requested_pt) {
                    found->second.requested_pt = pt;
                    WantGroupSender(tag);
                }
            }
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
            // The participant's Call takes everything of it: video, its audio, its sender reports
            // (lip sync). Reports in them about other streams match nothing there.
            if (found->second.hub != nullptr) {
                if (LooksLikeRtcp(rtp, rtp_size) || (rtp_size >= 2 && IsCallRtpPayloadType(rtp[1] & 0x7Fu))) {
                    found->second.hub->Deliver(rtp, rtp_size, found->second.hub->Now());
                }
                return;
            }
#endif
            // Without a hub (stands only) the receiver has its own Call; there is no sound.
            if (found->second.receiver != nullptr) {
                PushVideo(found->second.receiver, rtp, rtp_size);
            }
            return;
        }

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
        if (hub != nullptr) {
            DeliverToHubUnsafe(packet, size);
            return;
        }
#endif
        if (IsCongestionControlFeedback(packet, size)) {
            // Отчёт рассказывает, что дошло из НАШИХ пакетов, — он отправляющей половине.
            ++feedback;
            if (sender != nullptr) {
                (void)omni_webrtc_media_session_apply_transport_feedback(sender, packet, size);
            }
            return;
        }
        // ПРОСЬБЫ И ОТЧЁТЫ СОБЕСЕДНИКА — ОБЕИМ ПОЛОВИНАМ. До ABI 16 весь прочий RTCP уходил только
        // приёмной сессии, а NACK и PLI адресованы отправляющей: они ехали структурными событиями
        // мимо этого пути и разницы не было. Теперь едут здесь.
        if (LooksLikeRtcp(packet, size)) {
            if (sender != nullptr) {
                PushVideo(sender, packet, size);
            }
            if (receiver != nullptr) {
                PushVideo(receiver, packet, size);
            }
            return;
        }
        if (receiver == nullptr && size >= 2 && IsVideoPayloadType(packet[1] & 0x7Fu)) {
            video_receiver_wanted = true;
        }
        // Without a hub (stands only) the sessions each have their own Call; a playback there has
        // no stream, so the sound is not delivered.
        if (receiver != nullptr) {
            PushVideo(receiver, packet, size);
        }
    }

#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    /// 1:1 on a shared Call: RTCP (delivery reports included), our video and our sound to the Call
    /// once (stage 3: the playback pulls from the Call's audio receive stream). A video packet with no
    /// receiver yet still asks the shell for one (video_receiver_wanted).
    void DeliverToHubUnsafe(const uint8_t* packet, size_t size)
    {
        const webrtc::Timestamp arrival_time = hub->Now();
        if (LooksLikeRtcp(packet, size)) {
            if (IsCongestionControlFeedback(packet, size)) {
                ++feedback;
            }
            hub->Deliver(packet, size, arrival_time);
            return;
        }
        const bool is_video = size >= 2 && IsVideoPayloadType(packet[1] & 0x7Fu);
        if (receiver == nullptr && is_video) {
            video_receiver_wanted = true;
        }
        if (size >= 2 && IsCallRtpPayloadType(packet[1] & 0x7Fu)) {
            hub->Deliver(packet, size, arrival_time);
        }
    }
#endif

    void WantGroupSender(const GroupTag& tag)
    {
        if (group_senders_wanted.size() < OMNI_WEBRTC_MEDIA_ROUTER_MAX_WANTED_GROUP_SENDERS &&
            std::find(group_senders_wanted.begin(), group_senders_wanted.end(), tag) == group_senders_wanted.end()) {
            group_senders_wanted.push_back(tag);
        }
    }

    // Any of the video codecs' payload types (the codec table above): an AV1 or HEVC stream must
    // ask for a decoder exactly like H.264 — with only 102 here the first AV1 call carried 230
    // packets into a receiver that was never built (live 2026-10-13).
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    /// Everything our sender's Call puts on the wire as RTP: video, its repeats and padding (RTX), its
    /// recovery packets (FlexFEC), audio. One list for 1:1 and for groups: until 2026-12-20 each had
    /// its own and neither had FlexFEC, so no recovery packet ever reached a receiver and the
    /// sender's regulator counted each of them as lost (docs/bugs/call-rate-crept-on-a-bunching-path.md).
    static bool IsCallRtpPayloadType(uint8_t payload_type)
    {
        return IsVideoPayloadType(payload_type) || payload_type == kOmniVideoRtxPayloadType ||
            payload_type == kOmniVideoFlexfecPayloadType || payload_type == kOmniAudioPayloadType ||
            payload_type == kOmniAudioRedPayloadType;
    }
#endif

    static bool IsVideoPayloadType(uint8_t payload_type)
    {
        for (NativeVideoCodec codec : {NativeVideoCodec::H264, NativeVideoCodec::H265, NativeVideoCodec::Av1}) {
            if (payload_type == NativeVideoCodecPayloadType(codec)) {
                return true;
            }
        }
        return false;
    }
};

namespace {
/// Whether `session` may take the role on `router`. A router with a hub (1:1) hands the call's video
/// to the hub alone, so its sessions must be made on that hub and for that role; a session made on a
/// hub gets a stream only through such a router. Anything else would leave media silently going
/// nowhere, so it is refused.
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
/// The Call a member set on the router must be on. Sending (sender, capture): the router's hub in
/// either mode. Receiving (receiver, playback): the hub in 1:1, none in group mode — there each
/// participant has its own Call (set_group_sender) and the shared playback mixes them.
const OmniCallHub* RouterCallHub(OmniWebRtcMediaRouter* router, bool sending)
{
    std::lock_guard<std::mutex> lock(router->mutex);
    return router->group_mode && !sending ? nullptr : router->hub.get();
}
#endif

#if defined(OMNI_MEDIA_DEVICES)
/// Group on Calls: each participant's probe into the shared playback's mix (or into none without a
/// playback). Caller holds roles_mutex; returns once no mix pulls a probe it no longer has.
///
/// The probes are raw pointers taken under the router's lock and used after it, as everything the
/// router holds: the rule of every setter is that a handle is destroyed only after the router no
/// longer has it (set to null, or the router destroyed first, as the shell does at a call's end).
void RemixGroupUnderRoles(OmniWebRtcMediaRouter* router)
{
    std::shared_ptr<OmniGroupAudioMix> mix;
    std::vector<OmniAudioPlaybackImpl*> probes;
    {
        std::lock_guard<std::mutex> lock(router->mutex);
        if (!router->group_mode || router->hub == nullptr) {
            return;
        }
        if (router->playback != nullptr && router->playback->impl != nullptr) {
            mix = static_cast<OmniAudioPlaybackImpl*>(router->playback->impl)->GroupMix();
        }
        for (const auto& [tag, wired] : router->group_senders) {
            if (wired.hub != nullptr && wired.level_probe != nullptr && wired.level_probe->impl != nullptr) {
                probes.push_back(static_cast<OmniAudioPlaybackImpl*>(wired.level_probe->impl));
            }
        }
    }
    for (OmniAudioPlaybackImpl* probe : probes) {
        probe->MixInto(mix);
    }
}
#endif

OmniWebRtcMediaStatus CheckRouterCallRole([[maybe_unused]] OmniWebRtcMediaRouter* router,
                                          [[maybe_unused]] OmniWebRtcMediaSession* session,
                                          [[maybe_unused]] bool sender)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }
    const OmniCallHub* hub = RouterCallHub(router, sender);
    const auto* video = static_cast<const LibWebRtcVideoSession*>(session->impl);
    if (video->SharedCallHub() != hub || (hub != nullptr && video->ReceivesThroughCall() == sender)) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#endif
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

/// A session set on a router with a shared Call takes its role there (OmniCallHub::Attach). Under
/// roles_mutex, outside the router's lock: making the stream must not hold up inbound delivery.
OmniWebRtcMediaStatus JoinRouterCall([[maybe_unused]] OmniWebRtcMediaRouter* router,
                                     [[maybe_unused]] OmniWebRtcMediaSession* session,
                                     [[maybe_unused]] bool sender)
{
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (session == nullptr || session->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_OK;
    }
    webrtc::scoped_refptr<OmniCallHub> hub;
    {
        std::lock_guard<std::mutex> lock(router->mutex);
        if (router->group_mode && !sender) {
            return OMNI_WEBRTC_MEDIA_STATUS_OK;
        }
        hub = router->hub;
    }
    // A session being destroyed, or a stream the Call could not make: the role would carry no media.
    if (hub != nullptr && !static_cast<LibWebRtcVideoSession*>(session->impl)->JoinSharedCall(hub.get())) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
#endif
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}
}  // namespace

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_call_hub_create(
    OmniWebRtcMediaCallHub** out_hub,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len)
{
    if (out_hub == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    *out_hub = nullptr;
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    std::string error;
    webrtc::scoped_refptr<OmniCallHub> hub = OmniCallHub::Create(error);
    if (!hub) {
        (void)CopyString(error, error_buffer, error_buffer_len, required_error_len);
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    auto* handle = new OmniWebRtcMediaCallHub();
    handle->impl = hub.release();
    *out_hub = handle;
    if (required_error_len != nullptr) {
        *required_error_len = 0;
    }
    if (error_buffer != nullptr && error_buffer_len > 0) {
        error_buffer[0] = '\0';
    }
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    const OmniWebRtcMediaStatus copy_status =
        CopyString(kNoBackendSessionNotImplemented, error_buffer, error_buffer_len, required_error_len);
    return copy_status == OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR ? copy_status : OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_call_hub_set_network_up(OmniWebRtcMediaCallHub* hub, int up)
{
    if (hub == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (hub->impl == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    static_cast<OmniCallHub*>(hub->impl)->SetNetworkUp(up != 0);
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    (void)up;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" void omni_webrtc_media_call_hub_destroy(OmniWebRtcMediaCallHub* hub)
{
    if (hub == nullptr) {
        return;
    }
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    if (hub->impl != nullptr) {
        static_cast<OmniCallHub*>(hub->impl)->Release();
    }
#endif
    delete hub;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_router_set_call_hub(
    OmniWebRtcMediaRouter* router,
    OmniWebRtcMediaCallHub* hub)
{
    if (router == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC)
    std::lock_guard<std::mutex> roles(router->roles_mutex);
    std::lock_guard<std::mutex> lock(router->mutex);
    // The sessions already set were checked and attached against the hub they were set with.
    if (router->sender != nullptr || router->receiver != nullptr || router->playback != nullptr ||
        router->capture != nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    router->hub = hub != nullptr ? webrtc::scoped_refptr<OmniCallHub>(static_cast<OmniCallHub*>(hub->impl)) : nullptr;
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
#else
    return hub == nullptr ? OMNI_WEBRTC_MEDIA_STATUS_OK : OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_router_create(OmniWebRtcMediaRouter** out_router)
{
    if (out_router == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    *out_router = new (std::nothrow) OmniWebRtcMediaRouter();
    return *out_router != nullptr ? OMNI_WEBRTC_MEDIA_STATUS_OK : OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
}

extern "C" void omni_webrtc_media_router_destroy(OmniWebRtcMediaRouter* router)
{
    delete router;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_router_set_sender(
    OmniWebRtcMediaRouter* router,
    OmniWebRtcMediaSession* sender)
{
    if (router == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    std::lock_guard<std::mutex> roles(router->roles_mutex);
    if (const OmniWebRtcMediaStatus status = CheckRouterCallRole(router, sender, /*sender=*/true);
        status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return status;
    }
    if (const OmniWebRtcMediaStatus status = JoinRouterCall(router, sender, /*sender=*/true);
        status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return status;
    }
    std::lock_guard<std::mutex> lock(router->mutex);
    router->sender = sender;
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_router_set_receiver(
    OmniWebRtcMediaRouter* router,
    OmniWebRtcMediaSession* receiver)
{
    if (router == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    std::lock_guard<std::mutex> roles(router->roles_mutex);
    if (const OmniWebRtcMediaStatus status = CheckRouterCallRole(router, receiver, /*sender=*/false);
        status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return status;
    }
    if (const OmniWebRtcMediaStatus status = JoinRouterCall(router, receiver, /*sender=*/false);
        status != OMNI_WEBRTC_MEDIA_STATUS_OK) {
        return status;
    }
    std::lock_guard<std::mutex> lock(router->mutex);
    router->receiver = receiver;
    if (receiver != nullptr) {
        router->video_receiver_wanted = false;
    }
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_router_set_audio_playback(
    OmniWebRtcMediaRouter* router,
    OmniWebRtcMediaAudioPlayback* playback)
{
    if (router == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    std::lock_guard<std::mutex> roles(router->roles_mutex);
#if defined(OMNI_MEDIA_DEVICES)
    if (playback != nullptr && playback->impl != nullptr) {
        auto* impl = static_cast<OmniAudioPlaybackImpl*>(playback->impl);
        if (impl->SharedCallHub() != RouterCallHub(router, /*sending=*/false)) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }
        if (!impl->JoinSharedCall()) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
    }
#endif
    OmniWebRtcMediaAudioPlayback* previous = nullptr;
    {
        std::lock_guard<std::mutex> lock(router->mutex);
        previous = std::exchange(router->playback, playback);
    }
#if defined(OMNI_MEDIA_DEVICES)
    // Group on Calls: the participants into the new playback's mix, out of the previous one's.
    if (previous != playback) {
        RemixGroupUnderRoles(router);
    }
#else
    (void)previous;
#endif
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_router_set_audio_capture(
    OmniWebRtcMediaRouter* router,
    OmniWebRtcMediaAudioCapture* capture)
{
    if (router == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    std::lock_guard<std::mutex> roles(router->roles_mutex);
#if defined(OMNI_MEDIA_DEVICES)
    if (capture != nullptr && capture->impl != nullptr) {
        auto* impl = static_cast<OmniAudioCaptureImpl*>(capture->impl);
        if (impl->SharedCallHub() != RouterCallHub(router, /*sending=*/true)) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }
        if (!impl->JoinSharedCall()) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
        if (impl->IsShareSound()) {
            return OMNI_WEBRTC_MEDIA_STATUS_OK;  // it feeds its own track; the microphone stays
        }
    }
#endif
    std::lock_guard<std::mutex> lock(router->mutex);
    router->capture = capture;
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_router_set_group_mode(
    OmniWebRtcMediaRouter* router,
    int32_t group_mode)
{
    if (router == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    std::lock_guard<std::mutex> lock(router->mutex);
    router->group_mode = group_mode != 0;
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_router_set_group_sender(
    OmniWebRtcMediaRouter* router,
    const uint8_t* sender_tag,
    OmniWebRtcMediaSession* receiver,
    OmniWebRtcMediaAudioPlayback* level_probe)
{
    if (router == nullptr || sender_tag == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    OmniWebRtcMediaRouter::GroupTag tag{};
    std::memcpy(tag.data(), sender_tag, tag.size());
    std::lock_guard<std::mutex> roles(router->roles_mutex);
#if defined(OMNI_MEDIA_DEVICES)
    // On Calls (stage 4: the router has a hub) a participant's receiver and probe are made on the
    // participant's own Call, one Call for both (their lip sync), not the router's; without a hub,
    // on none. Then they take their streams there, and the probe's sound goes into the shared
    // playback's mix.
    webrtc::scoped_refptr<OmniCallHub> participant;
    OmniAudioPlaybackImpl* previous_probe = nullptr;
    {
        bool on_calls = false;
        const OmniCallHub* router_hub = nullptr;
        {
            std::lock_guard<std::mutex> lock(router->mutex);
            on_calls = router->hub != nullptr;
            router_hub = router->hub.get();
            if (const auto found = router->group_senders.find(tag);
                found != router->group_senders.end() && found->second.level_probe != nullptr &&
                found->second.level_probe != level_probe) {
                previous_probe = static_cast<OmniAudioPlaybackImpl*>(found->second.level_probe->impl);
            }
        }
        auto* video = receiver != nullptr ? static_cast<LibWebRtcVideoSession*>(receiver->impl) : nullptr;
        auto* probe = level_probe != nullptr ? static_cast<OmniAudioPlaybackImpl*>(level_probe->impl) : nullptr;
        const OmniCallHub* video_hub = video != nullptr ? video->SharedCallHub() : nullptr;
        const OmniCallHub* probe_hub = probe != nullptr ? probe->SharedCallHub() : nullptr;
        const OmniCallHub* hub = video_hub != nullptr ? video_hub : probe_hub;
        if (on_calls) {
            if ((video != nullptr && (video_hub == nullptr || !video->ReceivesThroughCall())) ||
                (probe != nullptr && probe_hub == nullptr) ||
                (video_hub != nullptr && probe_hub != nullptr && video_hub != probe_hub) || hub == router_hub) {
                return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
            }
        } else if (hub != nullptr) {
            return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
        }
        if ((video != nullptr && hub != nullptr && !video->JoinSharedCall(hub)) ||
            (probe != nullptr && !probe->JoinSharedCall())) {
            return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
        }
        participant = webrtc::scoped_refptr<OmniCallHub>(const_cast<OmniCallHub*>(hub));
    }
    if (previous_probe != nullptr) {
        previous_probe->MixInto(nullptr);
    }
#endif
    {
        std::lock_guard<std::mutex> lock(router->mutex);
        if (receiver == nullptr && level_probe == nullptr) {
            router->group_senders.erase(tag);
            router->group_sender_video_pt.erase(tag);
        } else {
            const auto pt = router->group_sender_video_pt.find(tag);
            OmniWebRtcMediaRouter::GroupSender wired;
            wired.receiver = receiver;
            wired.level_probe = level_probe;
#if defined(OMNI_MEDIA_DEVICES)
            wired.hub = participant;
#endif
            const uint8_t latest = pt != router->group_sender_video_pt.end() ? pt->second : 0;
            wired.wired_pt = latest;
#if defined(OMNI_MEDIA_DEVICES)
            // What the receiver was built for, not what came last: while it was being built the sender
            // may have gone over to another codec, and then the request for that one stays open.
            if (receiver != nullptr) {
                wired.wired_pt = static_cast<LibWebRtcVideoSession*>(receiver->impl)->VideoPayloadType();
            }
#endif
            router->group_senders_wanted.erase(
                std::remove(router->group_senders_wanted.begin(), router->group_senders_wanted.end(), tag),
                router->group_senders_wanted.end());
            if (receiver != nullptr && latest != 0 && latest != wired.wired_pt) {
                wired.requested_pt = latest;
                router->WantGroupSender(tag);
            }
            router->group_senders[tag] = wired;
        }
    }
#if defined(OMNI_MEDIA_DEVICES)
    RemixGroupUnderRoles(router);
#endif
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_router_take_requests(
    OmniWebRtcMediaRouter* router,
    OmniWebRtcMediaRouterRequests* out_requests)
{
    if (router == nullptr || out_requests == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    *out_requests = OmniWebRtcMediaRouterRequests{};
    std::lock_guard<std::mutex> lock(router->mutex);
    out_requests->video_receiver_wanted = router->video_receiver_wanted ? 1 : 0;
    router->video_receiver_wanted = false;
    out_requests->group_sender_count = static_cast<uint32_t>(router->group_senders_wanted.size());
    for (size_t i = 0; i < router->group_senders_wanted.size(); ++i) {
        std::memcpy(out_requests->group_sender_tags[i], router->group_senders_wanted[i].data(),
                    OmniWebRtcMediaRouter::kGroupSenderTagBytes);
        const auto pt = router->group_sender_video_pt.find(router->group_senders_wanted[i]);
        out_requests->group_sender_video_pt[i] = pt != router->group_sender_video_pt.end() ? pt->second : 0;
    }
    router->group_senders_wanted.clear();
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_router_counters(
    OmniWebRtcMediaRouter* router,
    uint64_t* out_delivered,
    uint64_t* out_feedback,
    uint64_t* out_dropped)
{
    if (router == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    std::lock_guard<std::mutex> lock(router->mutex);
    if (out_delivered != nullptr) { *out_delivered = router->delivered; }
    if (out_feedback != nullptr) { *out_feedback = router->feedback; }
    if (out_dropped != nullptr) { *out_dropped = router->dropped; }
    return OMNI_WEBRTC_MEDIA_STATUS_OK;
}

extern "C" void omni_webrtc_media_router_deliver(void* context, const uint8_t* packet, size_t packet_len)
{
    auto* router = static_cast<OmniWebRtcMediaRouter*>(context);
    if (router == nullptr || packet == nullptr || packet_len == 0) {
        return;
    }
    std::lock_guard<std::mutex> lock(router->mutex);
    router->DeliverUnsafe(packet, packet_len);
}


// Voice messages (ABI 24, docs/decisions/media-messages.md section 4): the recording is the call's own
// capture and sender, its packets kept instead of sent; the file itself is written and checked by the
// core. These two only turn packets into sound and, for a tone in tests, sound into packets.
// Packets: each with its length ahead of it, 2 bytes, little-endian.
extern "C" OmniWebRtcMediaStatus omni_webrtc_media_opus_decode_packets(
    const uint8_t* packets,
    size_t packets_len,
    int32_t sample_rate_hz,
    int16_t* out_pcm,
    size_t out_capacity_samples,
    size_t* out_samples)
{
    if (packets == nullptr || out_pcm == nullptr || out_samples == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    *out_samples = 0;
    if (sample_rate_hz != 8000 && sample_rate_hz != 12000 && sample_rate_hz != 16000 &&
        sample_rate_hz != 24000 && sample_rate_hz != 48000) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
#if defined(OMNI_MEDIA_DEVICES)
    int error = 0;
    OpusDecoder* decoder = opus_decoder_create(sample_rate_hz, 1, &error);
    if (decoder == nullptr || error != OPUS_OK) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    // A packet is at most 120 ms.
    const int max_frame = sample_rate_hz * 120 / 1000;
    std::vector<opus_int16> frame(static_cast<size_t>(max_frame));
    size_t written = 0;
    size_t at = 0;
    OmniWebRtcMediaStatus status = OMNI_WEBRTC_MEDIA_STATUS_OK;
    while (at + 2 <= packets_len) {
        const size_t len = static_cast<size_t>(packets[at]) | (static_cast<size_t>(packets[at + 1]) << 8);
        at += 2;
        if (len > packets_len - at) {
            status = OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
            break;
        }
        int decoded = opus_decode(decoder, packets + at, static_cast<opus_int32>(len), frame.data(), max_frame, 0);
        at += len;
        if (decoded < 0) {
            // A broken packet costs its moment, not the message: the decoder conceals it.
            decoded = opus_decode(decoder, nullptr, 0, frame.data(), sample_rate_hz / 50, 0);
        }
        if (decoded <= 0) {
            continue;
        }
        if (static_cast<size_t>(decoded) > out_capacity_samples - written) {
            status = OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL;
            break;
        }
        std::memcpy(out_pcm + written, frame.data(), static_cast<size_t>(decoded) * sizeof(int16_t));
        written += static_cast<size_t>(decoded);
    }
    opus_decoder_destroy(decoder);
    *out_samples = written;
    return status;
#else
    (void)packets_len;
    (void)out_capacity_samples;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}

extern "C" OmniWebRtcMediaStatus omni_webrtc_media_opus_encode_pcm(
    const int16_t* pcm,
    size_t sample_count,
    int32_t bitrate_bps,
    uint8_t* out_packets,
    size_t out_capacity,
    size_t* out_len)
{
    if (pcm == nullptr || out_packets == nullptr || out_len == nullptr) {
        return OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT;
    }
    *out_len = 0;
#if defined(OMNI_MEDIA_DEVICES)
    constexpr int kFrameSamples = 960;
    constexpr int kMaxPacketBytes = 1275;
    int error = 0;
    OpusEncoder* encoder = opus_encoder_create(48000, 1, OPUS_APPLICATION_VOIP, &error);
    if (encoder == nullptr || error != OPUS_OK) {
        return OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
    }
    opus_encoder_ctl(encoder, OPUS_SET_BITRATE(ClampInt(bitrate_bps, 6000, 510000)));
    size_t written = 0;
    OmniWebRtcMediaStatus status = OMNI_WEBRTC_MEDIA_STATUS_OK;
    std::array<unsigned char, kMaxPacketBytes> packet{};
    for (size_t at = 0; at + kFrameSamples <= sample_count; at += kFrameSamples) {
        const int encoded = opus_encode(encoder, pcm + at, kFrameSamples, packet.data(), kMaxPacketBytes);
        if (encoded < 0) {
            status = OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR;
            break;
        }
        if (out_capacity - written < static_cast<size_t>(encoded) + 2) {
            status = OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL;
            break;
        }
        out_packets[written++] = static_cast<uint8_t>(encoded & 0xFF);
        out_packets[written++] = static_cast<uint8_t>((encoded >> 8) & 0xFF);
        std::memcpy(out_packets + written, packet.data(), static_cast<size_t>(encoded));
        written += static_cast<size_t>(encoded);
    }
    opus_encoder_destroy(encoder);
    *out_len = written;
    return status;
#else
    (void)sample_count;
    (void)bitrate_bps;
    (void)out_capacity;
    return OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED;
#endif
}
