#pragma once

// Video on a phone: MediaCodec behind webrtc::VideoDecoder and webrtc::VideoEncoder, and the sink that
// draws a receive stream's pictures into the shell's window (a SurfaceView's ANativeWindow).
//
// Pictures cross in memory as NV12, both ways. The window's buffer has the picture's own size: the
// display hardware scales it to the view.

#if defined(__ANDROID__)

#include <android/native_window.h>
#include <media/NdkMediaCodec.h>
#include <media/NdkMediaFormat.h>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstring>
#include <deque>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <string_view>
#include <thread>
#include <utility>
#include <vector>

#include "api/make_ref_counted.h"
#include "api/video/encoded_image.h"
#include "api/video/i420_buffer.h"
#include "api/video/nv12_buffer.h"
#include "api/video/video_frame.h"
#include "api/video_codecs/video_codec.h"
#include "api/video_codecs/video_decoder.h"
#include "api/video_codecs/video_encoder.h"
#include "common_video/include/video_frame_buffer_pool.h"
#include "libyuv/convert.h"
#include "libyuv/convert_argb.h"
#include "libyuv/planar_functions.h"
#include "modules/video_coding/include/video_codec_interface.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "omni_video_frame_sink.h"
#include "rtc_base/logging.h"

namespace omni_media {

struct AndroidCodecDelete {
    void operator()(AMediaCodec* codec) const
    {
        if (codec != nullptr) {
            AMediaCodec_stop(codec);
            AMediaCodec_delete(codec);
        }
    }
    void operator()(AMediaFormat* format) const { AMediaFormat_delete(format); }
};
using AndroidCodec = std::unique_ptr<AMediaCodec, AndroidCodecDelete>;
using AndroidFormat = std::unique_ptr<AMediaFormat, AndroidCodecDelete>;

inline const char* AndroidMime(webrtc::VideoCodecType codec)
{
    switch (codec) {
    case webrtc::kVideoCodecH264:
        return "video/avc";
    case webrtc::kVideoCodecH265:
        return "video/hevc";
    case webrtc::kVideoCodecAV1:
        return "video/av01";
    default:
        return nullptr;
    }
}

/// The phone's first codec for the format, as MediaCodec itself picks it: the maker's hardware one where
/// there is one, Google's software one otherwise. `name` is empty where there is none.
struct AndroidCodecInfo {
    std::string name;
    bool hardware = false;
};

inline bool AndroidCodecIsSoftware(std::string_view name)
{
    return name.starts_with("c2.android.") || name.starts_with("OMX.google.") || name.starts_with("c2.google.");
}

/// Asked once per process and format: what a phone has does not change while it runs.
inline AndroidCodecInfo AndroidCodecFor(webrtc::VideoCodecType codec, bool encoder)
{
    static std::mutex mutex;
    static std::map<std::pair<int, bool>, AndroidCodecInfo> known;
    std::lock_guard<std::mutex> lock(mutex);
    const auto key = std::make_pair(static_cast<int>(codec), encoder);
    if (const auto found = known.find(key); found != known.end()) {
        return found->second;
    }
    AndroidCodecInfo info;
    if (const char* mime = AndroidMime(codec); mime != nullptr) {
        AMediaCodec* made = encoder ? AMediaCodec_createEncoderByType(mime) : AMediaCodec_createDecoderByType(mime);
        if (made != nullptr) {
            char* name = nullptr;
            if (AMediaCodec_getName(made, &name) == AMEDIA_OK && name != nullptr) {
                info.name = name;
                info.hardware = !AndroidCodecIsSoftware(info.name);
                AMediaCodec_releaseName(made, name);
            }
            AMediaCodec_delete(made);
        }
    }
    known.emplace(key, info);
    return info;
}

/// How a codec lays a picture out in its buffer.
struct AndroidPicture {
    static constexpr int32_t kPlanar = 19;                  // COLOR_FormatYUV420Planar
    static constexpr int32_t kSemiPlanar = 21;              // COLOR_FormatYUV420SemiPlanar
    static constexpr int32_t kFlexible = 0x7F420888;        // COLOR_FormatYUV420Flexible

    int width = 0;
    int height = 0;
    int stride = 0;
    int slice_height = 0;
    int left = 0;
    int top = 0;
    bool planar = false;

    static AndroidPicture Of(AMediaFormat* format)
    {
        AndroidPicture picture;
        int32_t value = 0;
        if (AMediaFormat_getInt32(format, AMEDIAFORMAT_KEY_WIDTH, &value)) {
            picture.width = value;
        }
        if (AMediaFormat_getInt32(format, AMEDIAFORMAT_KEY_HEIGHT, &value)) {
            picture.height = value;
        }
        picture.stride = AMediaFormat_getInt32(format, AMEDIAFORMAT_KEY_STRIDE, &value) ? value : 0;
        picture.slice_height = AMediaFormat_getInt32(format, AMEDIAFORMAT_KEY_SLICE_HEIGHT, &value) ? value : 0;
        picture.stride = std::max(picture.stride, picture.width);
        picture.slice_height = std::max(picture.slice_height, picture.height);
        int32_t left = 0, top = 0, right = 0, bottom = 0;
        if (AMediaFormat_getRect(format, AMEDIAFORMAT_KEY_DISPLAY_CROP, &left, &top, &right, &bottom) &&
            left >= 0 && top >= 0 && right >= left && bottom >= top) {
            // The crop names its last column and row.
            picture.left = left & ~1;
            picture.top = top & ~1;
            picture.width = right - left + 1;
            picture.height = bottom - top + 1;
        }
        picture.planar = AMediaFormat_getInt32(format, AMEDIAFORMAT_KEY_COLOR_FORMAT, &value) && value == kPlanar;
        return picture;
    }

    size_t ChromaStride() const { return planar ? static_cast<size_t>((stride + 1) / 2) : static_cast<size_t>(stride); }
    size_t ChromaRows() const { return static_cast<size_t>((slice_height + 1) / 2); }
    size_t LumaBytes() const { return static_cast<size_t>(stride) * static_cast<size_t>(slice_height); }
    /// What the picture's last row reaches to.
    size_t BytesUsed() const
    {
        const size_t rows = static_cast<size_t>((top + height + 1) / 2);
        return planar ? LumaBytes() + ChromaStride() * (ChromaRows() + rows) : LumaBytes() + ChromaStride() * rows;
    }
};

/// Where a decoded picture's planes stand. A decoder may name its colour format only as "flexible 4:2:0": the
/// planes may then be separate or interleaved, in either order, and the format's "image-data" says which.
struct AndroidPlanes {
    size_t u = 0;
    size_t v = 0;
    int y_stride = 0;
    int chroma_stride = 0;
    int chroma_step = 0;  // 1: planes of their own; 2: U and V interleaved

    /// What stands under "image-data": the platform's MediaImage2 (media/hardware/VideoAPI.h).
    struct Image {
        struct Plane {
            uint32_t offset;
            int32_t column_step;
            int32_t row_step;
            uint32_t horizontal_subsampling;
            uint32_t vertical_subsampling;
        };
        uint32_t type;  // 1: YUV
        uint32_t planes;
        uint32_t width;
        uint32_t height;
        uint32_t bit_depth;
        uint32_t bits_allocated;
        Plane plane[4];
    };
    static_assert(sizeof(Image) == 104);

    static AndroidPlanes Of(AMediaFormat* format, const AndroidPicture& picture)
    {
        void* data = nullptr;
        size_t size = 0;
        if (AMediaFormat_getBuffer(format, "image-data", &data, &size) && data != nullptr && size >= sizeof(Image)) {
            Image image;
            std::memcpy(&image, data, sizeof(image));
            const Image::Plane& y = image.plane[0];
            const Image::Plane& u = image.plane[1];
            const Image::Plane& v = image.plane[2];
            if (image.type == 1 && image.planes == 3 && image.bits_allocated == 8 && y.offset == 0 &&
                y.column_step == 1 && y.row_step >= picture.width && u.row_step > 0 && u.row_step == v.row_step &&
                u.column_step == v.column_step && u.horizontal_subsampling == 2 && u.vertical_subsampling == 2 &&
                (u.column_step == 1 || (u.column_step == 2 && (v.offset == u.offset + 1 || u.offset == v.offset + 1)))) {
                return {u.offset, v.offset, y.row_step, u.row_step, u.column_step};
            }
        }
        const size_t u = picture.LumaBytes();
        const size_t v = picture.planar ? u + picture.ChromaStride() * picture.ChromaRows() : u + 1;
        return {u, v, picture.stride, static_cast<int>(picture.ChromaStride()), picture.planar ? 1 : 2};
    }

    /// What the picture's last row reaches to.
    size_t BytesUsed(const AndroidPicture& picture) const
    {
        const size_t rows = static_cast<size_t>((picture.top + picture.height + 1) / 2);
        const size_t row = static_cast<size_t>((picture.left + picture.width + 1) / 2 * chroma_step);
        const size_t luma = static_cast<size_t>(y_stride) * static_cast<size_t>(picture.top + picture.height);
        const size_t first = chroma_step == 2 ? std::min(u, v) : std::max(u, v);
        return std::max(luma, first + static_cast<size_t>(chroma_stride) * (rows - 1) + row);
    }
};

/// MediaCodec as a webrtc::VideoDecoder. The stream feeds it on its decode queue; the pictures come out on a
/// thread of this class and go to the callback from there, as upstream's own Android decoder does.
///
/// An error from Decode makes the stream ask for a key frame, and that one brings up a new codec.
class OmniAndroidDecoder final : public webrtc::VideoDecoder {
public:
    struct Stats {
        std::atomic<uint64_t>& creates;
        std::atomic<uint64_t>& create_failures;
        std::atomic<uint64_t>& decoded;
        std::atomic<uint64_t>& errors;
        std::atomic<uint64_t>& calls;
        std::atomic<uint64_t>& us_total;
        std::atomic<uint64_t>& us_max;
    };

    /// `keep` keeps what `stats` refers to alive.
    OmniAndroidDecoder(webrtc::VideoCodecType codec, Stats stats, std::shared_ptr<void> keep)
        : codec_type_(codec), stats_(stats), keep_(std::move(keep)), info_(AndroidCodecFor(codec, /*encoder=*/false))
    {
    }

    ~OmniAndroidDecoder() override { Release(); }

    bool Configure(const Settings& settings) override
    {
        const webrtc::RenderResolution size = settings.max_render_resolution();
        width_ = size.Valid() ? size.Width() : 1280;
        height_ = size.Valid() ? size.Height() : 720;
        return Create();
    }

    int32_t Decode(const webrtc::EncodedImage& image, int64_t /*render_time_ms*/) override
    {
        if (callback_ == nullptr) {
            return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
        }
        if (image.data() == nullptr || image.size() == 0) {
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        if (failed_.load(std::memory_order_acquire)) {
            Release();
        }
        if (!codec_ && (image.FrameType() != webrtc::VideoFrameType::kVideoFrameKey || !Create())) {
            return Failed("no codec");
        }
        stats_.calls.fetch_add(1, std::memory_order_relaxed);
        const ssize_t index = AMediaCodec_dequeueInputBuffer(codec_.get(), kInputWaitUs);
        if (index < 0) {
            return Failed("no input buffer");
        }
        size_t capacity = 0;
        uint8_t* input = AMediaCodec_getInputBuffer(codec_.get(), static_cast<size_t>(index), &capacity);
        if (input == nullptr || capacity < image.size()) {
            return Failed("the access unit does not fit");
        }
        std::memcpy(input, image.data(), image.size());
        // The codec carries the time through: it finds the picture's own access unit again.
        const int64_t time_us = ++fed_ * 1'000;
        {
            std::lock_guard<std::mutex> lock(pending_mutex_);
            pending_.push_back({time_us, image.RtpTimestamp(), std::chrono::steady_clock::now()});
            if (pending_.size() > kMaxPending) {
                pending_.pop_front();
            }
        }
        if (AMediaCodec_queueInputBuffer(codec_.get(), static_cast<size_t>(index), 0, image.size(),
                                         static_cast<uint64_t>(time_us), 0) != AMEDIA_OK) {
            return Failed("the codec refused the input");
        }
        return WEBRTC_VIDEO_CODEC_OK;
    }

    int32_t RegisterDecodeCompleteCallback(webrtc::DecodedImageCallback* callback) override
    {
        callback_ = callback;
        return WEBRTC_VIDEO_CODEC_OK;
    }

    int32_t Release() override
    {
        stop_.store(true, std::memory_order_release);
        if (output_.joinable()) {
            output_.join();
        }
        codec_.reset();
        std::lock_guard<std::mutex> lock(pending_mutex_);
        pending_.clear();
        return WEBRTC_VIDEO_CODEC_OK;
    }

    DecoderInfo GetDecoderInfo() const override
    {
        DecoderInfo info;
        info.implementation_name = info_.name;
        info.is_hardware_accelerated = info_.hardware;
        return info;
    }

    const char* ImplementationName() const override { return info_.name.c_str(); }

private:
    static constexpr int64_t kInputWaitUs = 100'000;
    static constexpr int64_t kOutputWaitUs = 20'000;
    static constexpr size_t kMaxPending = 64;

    struct Pending {
        int64_t time_us;
        uint32_t rtp_timestamp;
        std::chrono::steady_clock::time_point fed_at;
    };

    bool Create()
    {
        const char* mime = AndroidMime(codec_type_);
        failed_.store(false, std::memory_order_release);
        stop_.store(false, std::memory_order_release);
        AndroidCodec codec(mime != nullptr ? AMediaCodec_createDecoderByType(mime) : nullptr);
        AndroidFormat format(AMediaFormat_new());
        if (codec) {
            AMediaFormat_setString(format.get(), AMEDIAFORMAT_KEY_MIME, mime);
            AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_WIDTH, width_);
            AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_HEIGHT, height_);
            AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_COLOR_FORMAT, AndroidPicture::kFlexible);
            // The largest a shared screen's key frame gets: a 4K one at our highest rate is under this.
            AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_MAX_INPUT_SIZE, 4 * 1024 * 1024);
            AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_PRIORITY, 0);  // real time
            AMediaFormat_setInt32(format.get(), "low-latency", 1);              // Android 11; ignored before
        }
        if (!codec ||
            AMediaCodec_configure(codec.get(), format.get(), nullptr, nullptr, 0) != AMEDIA_OK ||
            AMediaCodec_start(codec.get()) != AMEDIA_OK) {
            stats_.create_failures.fetch_add(1, std::memory_order_relaxed);
            return false;
        }
        codec_ = std::move(codec);
        stats_.creates.fetch_add(1, std::memory_order_relaxed);
        output_ = std::thread([this] { TakeOutput(); });
        return true;
    }

    int32_t Failed(const char* what)
    {
        RTC_LOG(LS_WARNING) << "OmniAndroidDecoder " << info_.name << ": " << what;
        stats_.errors.fetch_add(1, std::memory_order_relaxed);
        Release();
        // AV1 has dav1d behind it (VideoDecoderSoftwareFallbackWrapper).
        return codec_type_ == webrtc::kVideoCodecAV1 ? WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE : WEBRTC_VIDEO_CODEC_ERROR;
    }

    /// The output thread.
    void TakeOutput()
    {
        AndroidPicture picture;
        AndroidPlanes planes;
        bool planes_known = false;
        while (!stop_.load(std::memory_order_acquire)) {
            AMediaCodecBufferInfo info{};
            const ssize_t index = AMediaCodec_dequeueOutputBuffer(codec_.get(), &info, kOutputWaitUs);
            if (index == AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED) {
                const AndroidFormat format(AMediaCodec_getOutputFormat(codec_.get()));
                picture = AndroidPicture::Of(format.get());
                planes_known = false;
                continue;
            }
            if (index == AMEDIACODEC_INFO_TRY_AGAIN_LATER || index == AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED) {
                continue;
            }
            if (index < 0) {
                failed_.store(true, std::memory_order_release);
                return;
            }
            size_t size = 0;
            const uint8_t* data = AMediaCodec_getOutputBuffer(codec_.get(), static_cast<size_t>(index), &size);
            webrtc::scoped_refptr<webrtc::VideoFrameBuffer> buffer;
            if (data != nullptr && info.size > 0) {
                if (!planes_known) {
                    const AndroidFormat format(AMediaCodec_getBufferFormat(codec_.get(), static_cast<size_t>(index)));
                    planes = AndroidPlanes::Of(format.get(), picture);
                    planes_known = true;
                }
                buffer = Copy(data, size, picture, planes);
            }
            AMediaCodec_releaseOutputBuffer(codec_.get(), static_cast<size_t>(index), false);
            if (buffer) {
                Deliver(std::move(buffer), info.presentationTimeUs);
            }
        }
    }

    webrtc::scoped_refptr<webrtc::VideoFrameBuffer> Copy(const uint8_t* data, size_t size, const AndroidPicture& picture,
                                                         const AndroidPlanes& planes)
    {
        if (picture.width <= 0 || picture.height <= 0 || size < planes.BytesUsed(picture)) {
            return nullptr;
        }
        webrtc::scoped_refptr<webrtc::NV12Buffer> nv12 = pool_.CreateNV12Buffer(picture.width, picture.height);
        if (!nv12) {
            return nullptr;  // every buffer is held downstream: this picture is dropped, never waited for
        }
        const uint8_t* y = data + static_cast<size_t>(picture.top) * static_cast<size_t>(planes.y_stride) +
                           static_cast<size_t>(picture.left);
        const size_t chroma = static_cast<size_t>(picture.top / 2) * static_cast<size_t>(planes.chroma_stride) +
                              static_cast<size_t>(picture.left / 2 * planes.chroma_step);
        const uint8_t* u = data + planes.u + chroma;
        const uint8_t* v = data + planes.v + chroma;
        if (planes.chroma_step == 1) {
            libyuv::I420ToNV12(y, planes.y_stride, u, planes.chroma_stride, v, planes.chroma_stride, nv12->MutableDataY(),
                               nv12->StrideY(), nv12->MutableDataUV(), nv12->StrideUV(), picture.width, picture.height);
        } else if (u < v) {
            libyuv::NV12Copy(y, planes.y_stride, u, planes.chroma_stride, nv12->MutableDataY(), nv12->StrideY(),
                             nv12->MutableDataUV(), nv12->StrideUV(), picture.width, picture.height);
        } else {
            libyuv::NV21ToNV12(y, planes.y_stride, v, planes.chroma_stride, nv12->MutableDataY(), nv12->StrideY(),
                               nv12->MutableDataUV(), nv12->StrideUV(), picture.width, picture.height);
        }
        return nv12;
    }

    void Deliver(webrtc::scoped_refptr<webrtc::VideoFrameBuffer> buffer, int64_t time_us)
    {
        uint32_t rtp_timestamp = 0;
        {
            std::lock_guard<std::mutex> lock(pending_mutex_);
            while (!pending_.empty() && pending_.front().time_us < time_us) {
                pending_.pop_front();
            }
            if (pending_.empty() || pending_.front().time_us != time_us) {
                return;
            }
            rtp_timestamp = pending_.front().rtp_timestamp;
            const auto took_us = static_cast<uint64_t>(std::chrono::duration_cast<std::chrono::microseconds>(
                std::chrono::steady_clock::now() - pending_.front().fed_at).count());
            pending_.pop_front();
            stats_.us_total.fetch_add(took_us, std::memory_order_relaxed);
            uint64_t longest = stats_.us_max.load(std::memory_order_relaxed);
            while (took_us > longest && !stats_.us_max.compare_exchange_weak(longest, took_us)) {
            }
        }
        webrtc::VideoFrame frame = webrtc::VideoFrame::Builder()
                                       .set_video_frame_buffer(std::move(buffer))
                                       .set_rtp_timestamp(rtp_timestamp)
                                       .set_timestamp_us(0)
                                       .build();
        callback_->Decoded(frame, std::nullopt, std::nullopt);
        stats_.decoded.fetch_add(1, std::memory_order_relaxed);
    }

    const webrtc::VideoCodecType codec_type_;
    const Stats stats_;
    const std::shared_ptr<void> keep_;
    const AndroidCodecInfo info_;
    int width_ = 1280;
    int height_ = 720;
    int64_t fed_ = 0;
    webrtc::DecodedImageCallback* callback_ = nullptr;  // set before the first Decode
    AndroidCodec codec_;                                // made and let go with no output thread running
    std::atomic<bool> stop_{false};
    std::atomic<bool> failed_{false};
    std::mutex pending_mutex_;
    std::deque<Pending> pending_;
    webrtc::VideoFrameBufferPool pool_{/*zero_initialize=*/false, /*max_number_of_buffers=*/8};  // output thread
    std::thread output_;
};

/// MediaCodec as an encoder of NV12 frames, for a webrtc::VideoEncoder in front of it: frames in on the
/// encoder queue, coded ones out on a thread of this class.
class OmniAndroidEncoder {
public:
    struct Coded {
        std::vector<uint8_t> data;  // Annex B; a key frame has its parameter sets in front
        bool keyframe = false;
        int64_t time_us = 0;
        int width = 0;
        int height = 0;
    };
    using Output = std::function<void(Coded&&)>;

    static std::unique_ptr<OmniAndroidEncoder> Create(webrtc::VideoCodecType codec, int width, int height, int fps,
                                                      int bitrate_bps, Output output, std::string& error)
    {
        std::unique_ptr<OmniAndroidEncoder> encoder(new OmniAndroidEncoder(width, height, std::move(output)));
        // Semi-planar is what phones' encoders take; Google's software one takes planar as well.
        for (const int32_t color : {AndroidPicture::kSemiPlanar, AndroidPicture::kPlanar}) {
            if (encoder->Open(codec, color, fps, bitrate_bps, error)) {
                encoder->output_thread_ = std::thread([self = encoder.get()] { self->TakeOutput(); });
                return encoder;
            }
        }
        return nullptr;
    }

    ~OmniAndroidEncoder()
    {
        stop_.store(true, std::memory_order_release);
        if (output_thread_.joinable()) {
            output_thread_.join();
        }
    }

    int width() const { return width_; }
    int height() const { return height_; }
    /// Frames given and not coded yet.
    int InFlight() const { return in_flight_.load(std::memory_order_relaxed); }

    bool Encode(const uint8_t* y, int y_stride, const uint8_t* uv, int uv_stride, bool keyframe, int64_t time_us,
                std::string& error)
    {
        if (failed_.load(std::memory_order_acquire)) {
            error = "MediaCodec stopped giving output";
            return false;
        }
        if (keyframe) {
            const AndroidFormat ask(AMediaFormat_new());
            AMediaFormat_setInt32(ask.get(), "request-sync", 0);
            (void)AMediaCodec_setParameters(codec_.get(), ask.get());
        }
        const ssize_t index = AMediaCodec_dequeueInputBuffer(codec_.get(), kInputWaitUs);
        if (index < 0) {
            error = "MediaCodec gives no input buffer";
            return false;
        }
        size_t capacity = 0;
        uint8_t* input = AMediaCodec_getInputBuffer(codec_.get(), static_cast<size_t>(index), &capacity);
        if (input == nullptr || capacity < layout_.BytesUsed()) {
            error = "MediaCodec's input buffer is too small";
            return false;
        }
        uint8_t* chroma = input + layout_.LumaBytes();
        const int chroma_stride = static_cast<int>(layout_.ChromaStride());
        if (layout_.planar) {
            uint8_t* v = chroma + layout_.ChromaStride() * layout_.ChromaRows();
            libyuv::NV12ToI420(y, y_stride, uv, uv_stride, input, layout_.stride, chroma, chroma_stride, v,
                               chroma_stride, width_, height_);
        } else {
            libyuv::NV12Copy(y, y_stride, uv, uv_stride, input, layout_.stride, chroma, chroma_stride, width_, height_);
        }
        in_flight_.fetch_add(1, std::memory_order_relaxed);
        if (AMediaCodec_queueInputBuffer(codec_.get(), static_cast<size_t>(index), 0, layout_.BytesUsed(),
                                         static_cast<uint64_t>(time_us), 0) != AMEDIA_OK) {
            in_flight_.fetch_sub(1, std::memory_order_relaxed);
            error = "MediaCodec refused the frame";
            return false;
        }
        return true;
    }

    bool SetBitrate(int bitrate_bps)
    {
        const AndroidFormat ask(AMediaFormat_new());
        AMediaFormat_setInt32(ask.get(), "video-bitrate", bitrate_bps);
        return AMediaCodec_setParameters(codec_.get(), ask.get()) == AMEDIA_OK;
    }

private:
    static constexpr int64_t kInputWaitUs = 50'000;
    static constexpr int64_t kOutputWaitUs = 20'000;
    static constexpr int32_t kBitrateModeCbr = 2;
    static constexpr int32_t kAvcProfileBaseline = 1;

    OmniAndroidEncoder(int width, int height, Output output)
        : width_(width), height_(height), output_(std::move(output))
    {
    }

    bool Open(webrtc::VideoCodecType codec, int32_t color, int fps, int bitrate_bps, std::string& error)
    {
        const char* mime = AndroidMime(codec);
        codec_.reset(mime != nullptr ? AMediaCodec_createEncoderByType(mime) : nullptr);
        if (!codec_) {
            error = "the phone has no such encoder";
            return false;
        }
        const AndroidFormat format(AMediaFormat_new());
        AMediaFormat_setString(format.get(), AMEDIAFORMAT_KEY_MIME, mime);
        AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_WIDTH, width_);
        AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_HEIGHT, height_);
        AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_COLOR_FORMAT, color);
        AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_BIT_RATE, bitrate_bps);
        AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_BITRATE_MODE, kBitrateModeCbr);
        AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_FRAME_RATE, fps);
        // Key frames are asked for (the peer's PLI); a day between the ones it makes by itself.
        AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_I_FRAME_INTERVAL, 24 * 60 * 60);
        AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_PRIORITY, 0);  // real time
        AMediaFormat_setInt32(format.get(), "max-bframes", 0);
        // What our renderers read the picture as.
        AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_COLOR_STANDARD, 4);  // BT.601
        AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_COLOR_RANGE, 2);     // limited
        AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_COLOR_TRANSFER, 3);  // SDR
        if (codec == webrtc::kVideoCodecH264) {
            AMediaFormat_setInt32(format.get(), AMEDIAFORMAT_KEY_PROFILE, kAvcProfileBaseline);
        }
        const media_status_t configured =
            AMediaCodec_configure(codec_.get(), format.get(), nullptr, nullptr, AMEDIACODEC_CONFIGURE_FLAG_ENCODE);
        if (configured != AMEDIA_OK) {
            error = "MediaCodec configure: " + std::to_string(static_cast<int>(configured));
            codec_.reset();
            return false;
        }
        const AndroidFormat input(AMediaCodec_getInputFormat(codec_.get()));
        layout_ = AndroidPicture::Of(input.get());
        layout_.width = width_;
        layout_.height = height_;
        layout_.left = 0;
        layout_.top = 0;
        layout_.stride = std::max(layout_.stride, width_);
        layout_.slice_height = std::max(layout_.slice_height, height_);
        layout_.planar = color == AndroidPicture::kPlanar;
        if (const media_status_t started = AMediaCodec_start(codec_.get()); started != AMEDIA_OK) {
            error = "MediaCodec start: " + std::to_string(static_cast<int>(started));
            codec_.reset();
            return false;
        }
        return true;
    }

    /// The output thread.
    void TakeOutput()
    {
        std::vector<uint8_t> parameter_sets;
        while (!stop_.load(std::memory_order_acquire)) {
            AMediaCodecBufferInfo info{};
            const ssize_t index = AMediaCodec_dequeueOutputBuffer(codec_.get(), &info, kOutputWaitUs);
            if (index == AMEDIACODEC_INFO_TRY_AGAIN_LATER || index == AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED ||
                index == AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED) {
                continue;
            }
            if (index < 0) {
                failed_.store(true, std::memory_order_release);
                return;
            }
            size_t size = 0;
            const uint8_t* data = AMediaCodec_getOutputBuffer(codec_.get(), static_cast<size_t>(index), &size);
            Coded coded;
            if (data != nullptr && info.size > 0) {
                const uint8_t* from = data + info.offset;
                const uint8_t* to = from + info.size;
                if ((info.flags & AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG) != 0) {
                    parameter_sets.assign(from, to);
                } else {
                    coded.keyframe = (info.flags & kKeyFrame) != 0;
                    coded.time_us = info.presentationTimeUs;
                    coded.width = width_;
                    coded.height = height_;
                    if (coded.keyframe) {
                        coded.data = parameter_sets;
                    }
                    coded.data.insert(coded.data.end(), from, to);
                }
            }
            AMediaCodec_releaseOutputBuffer(codec_.get(), static_cast<size_t>(index), false);
            if (!coded.data.empty()) {
                in_flight_.fetch_sub(1, std::memory_order_relaxed);
                output_(std::move(coded));
            }
        }
    }

    static constexpr uint32_t kKeyFrame = 1;  // BUFFER_FLAG_KEY_FRAME; the NDK names it from API 34

    const int width_;
    const int height_;
    const Output output_;
    AndroidCodec codec_;
    AndroidPicture layout_;
    std::atomic<int> in_flight_{0};
    std::atomic<bool> stop_{false};
    std::atomic<bool> failed_{false};
    std::thread output_thread_;
};

/// The shell's window: a SurfaceView's surface. The shell attaches it, asks for pictures from a thread of
/// its own and detaches it before the surface goes.
class OmniWindowRenderer {
public:
    ~OmniWindowRenderer() { Detach(); }

    void Attach(ANativeWindow* window)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        if (window != nullptr) {
            ANativeWindow_acquire(window);
        }
        LetGo();
        window_ = window;
    }

    void Detach() { Attach(nullptr); }

    bool HasWindow() const
    {
        std::lock_guard<std::mutex> lock(mutex_);
        return window_ != nullptr;
    }

    bool Draw(const webrtc::VideoFrameBuffer& picture)
    {
        std::lock_guard<std::mutex> lock(mutex_);
        const int width = picture.width();
        const int height = picture.height();
        if (window_ == nullptr || width <= 0 || height <= 0) {
            return false;
        }
        if (width != width_ || height != height_) {
            if (ANativeWindow_setBuffersGeometry(window_, width, height, WINDOW_FORMAT_RGBX_8888) != 0) {
                return false;
            }
            width_ = width;
            height_ = height;
        }
        ANativeWindow_Buffer to{};
        if (ANativeWindow_lock(window_, &to, nullptr) != 0) {
            return false;
        }
        const int stride = to.stride * 4;
        auto* pixels = static_cast<uint8_t*>(to.bits);
        // libyuv names pixels by their word, Android by their bytes: its ABGR is our RGBX.
        const bool fits = to.width >= width && to.height >= height;
        if (fits && picture.type() == webrtc::VideoFrameBuffer::Type::kNV12) {
            const webrtc::NV12BufferInterface* nv12 = picture.GetNV12();
            libyuv::NV12ToABGR(nv12->DataY(), nv12->StrideY(), nv12->DataUV(), nv12->StrideUV(), pixels, stride, width,
                               height);
        } else if (fits && picture.type() == webrtc::VideoFrameBuffer::Type::kI420) {
            const webrtc::I420BufferInterface* i420 = picture.GetI420();
            libyuv::I420ToABGR(i420->DataY(), i420->StrideY(), i420->DataU(), i420->StrideU(), i420->DataV(),
                               i420->StrideV(), pixels, stride, width, height);
        }
        return ANativeWindow_unlockAndPost(window_) == 0 && fits;
    }

private:
    void LetGo()
    {
        if (window_ != nullptr) {
            ANativeWindow_release(window_);
        }
        window_ = nullptr;
        width_ = 0;
        height_ = 0;
    }

    mutable std::mutex mutex_;
    ANativeWindow* window_ = nullptr;
    int width_ = 0;
    int height_ = 0;
};

class OmniVideoFrameSink final : public OmniVideoFrameQueue {
public:
    enum class PresentResult { kNothing, kPresented, kFailed, kNoSwapChain, kSwapChainLost };

    OmniVideoFrameSink(OmniWindowRenderer* renderer, webrtc::Clock* clock, std::shared_ptr<OmniPlayoutAge> age)
        : OmniVideoFrameQueue(clock, std::move(age), kMostWaiting), renderer_(renderer)
    {
    }

    /// The shell's tick. Draws the frame the picker selects for it, if any.
    PresentResult Present()
    {
        if (!renderer_->HasWindow()) {
            return PresentResult::kNoSwapChain;
        }
        const std::optional<webrtc::VideoFrame> frame = PickForTick();
        if (!frame.has_value()) {
            return PresentResult::kNothing;
        }
        const webrtc::scoped_refptr<webrtc::VideoFrameBuffer> buffer = frame->video_frame_buffer();
        if (!renderer_->Draw(*buffer)) {
            stats_.render_failures.fetch_add(1, std::memory_order_relaxed);
            return PresentResult::kFailed;
        }
        stats_.i420_presented.fetch_add(1, std::memory_order_relaxed);
        stats_.presented.fetch_add(1, std::memory_order_relaxed);
        presented_width_ = buffer->width();
        presented_height_ = buffer->height();
        return PresentResult::kPresented;
    }

    int presented_width() const { return presented_width_; }
    int presented_height() const { return presented_height_; }

private:
    static constexpr size_t kMostWaiting = 3;
    OmniWindowRenderer* const renderer_;
    int presented_width_ = 0;   // the presenting thread
    int presented_height_ = 0;  // the presenting thread
};

}  // namespace omni_media

#endif  // __ANDROID__
