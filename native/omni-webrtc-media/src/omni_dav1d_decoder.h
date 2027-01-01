#pragma once

// AV1 in software: dav1d behind webrtc::VideoDecoder, with a limit on the picture's size.
//
// Upstream's own wrapper lets a frame be 16384x16384. The size comes from the peer, and dav1d allocates
// a picture from its header before a pixel is decoded: a few kilobytes asked for 0.4-0.8 GB each, and
// the reference slots hold eight. dav1d checks its limit on every frame, so a frame that names a larger
// size than its sequence header is refused too.

#include <algorithm>
#include <cstdint>
#include <memory>
#include <optional>
#include <utility>

#include "api/video/encoded_image.h"
#include "api/video/video_frame.h"
#include "api/video/video_frame_buffer.h"
#include "api/video_codecs/video_decoder.h"
#include "common_video/include/video_frame_buffer.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "rtc_base/logging.h"

#include "dav1d/dav1d.h"

namespace omni_media {

/// The largest AV1 picture decoded, in pixels: above an 8K screen and two 4K ones side by side.
inline constexpr int64_t kMaxAv1PicturePixels = int64_t{8192} * 4608;

class OmniDav1dDecoder final : public webrtc::VideoDecoder {
public:
    explicit OmniDav1dDecoder(int64_t max_pixels = kMaxAv1PicturePixels) : max_pixels_(max_pixels) {}
    ~OmniDav1dDecoder() override { Release(); }
    OmniDav1dDecoder(const OmniDav1dDecoder&) = delete;
    OmniDav1dDecoder& operator=(const OmniDav1dDecoder&) = delete;

    bool Configure(const Settings& settings) override
    {
        Release();
        if (DAV1D_API_MAJOR(dav1d_version_api()) != DAV1D_API_VERSION_MAJOR) {
            RTC_LOG(LS_ERROR) << "OmniDav1dDecoder: the library is not the one of these headers";
            return false;
        }
        Dav1dSettings dav1d{};
        dav1d_default_settings(&dav1d);
        dav1d.n_threads = std::max(2, settings.number_of_cores());
        dav1d.max_frame_delay = 1;  // low latency
        dav1d.all_layers = 0;       // the highest spatial layer only
        dav1d.operating_point = 31;
        dav1d.frame_size_limit = static_cast<unsigned>(max_pixels_);
        return dav1d_open(&context_, &dav1d) == 0;
    }

    int32_t RegisterDecodeCompleteCallback(webrtc::DecodedImageCallback* callback) override
    {
        callback_ = callback;
        return WEBRTC_VIDEO_CODEC_OK;
    }

    int32_t Release() override
    {
        if (context_ != nullptr) {
            dav1d_close(&context_);
        }
        context_ = nullptr;
        return WEBRTC_VIDEO_CODEC_OK;
    }

    int32_t Decode(const webrtc::EncodedImage& image, int64_t /*render_time_ms*/) override
    {
        if (context_ == nullptr || callback_ == nullptr) {
            return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
        }
        Input input;
        // The decoder is done with the bytes when this returns (max_frame_delay = 1), or gives them back
        // in ~Input.
        if (dav1d_data_wrap(&input.data, image.data(), image.size(), [](const uint8_t*, void*) {}, nullptr) != 0) {
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        if (const int sent = dav1d_send_data(context_, &input.data); sent != 0) {
            RTC_LOG(LS_WARNING) << "OmniDav1dDecoder: the access unit was refused, " << sent;
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        auto picture = std::make_shared<Output>();
        if (const int got = dav1d_get_picture(context_, &picture->picture); got != 0) {
            RTC_LOG(LS_WARNING) << "OmniDav1dDecoder: no picture, " << got;
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        const Dav1dPicture& decoded = picture->picture;
        if (decoded.p.bpc != 8) {
            RTC_LOG(LS_ERROR) << "OmniDav1dDecoder: " << decoded.p.bpc << " bits a sample";
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        const auto plane = [&](int index) { return static_cast<const uint8_t*>(decoded.data[index]); };
        const int luma = static_cast<int>(decoded.stride[0]);
        const int chroma = static_cast<int>(decoded.stride[1]);
        const auto done = [picture] {};  // the picture goes back to dav1d with the last holder of the frame
        webrtc::scoped_refptr<webrtc::VideoFrameBuffer> buffer;
        if (decoded.p.layout == DAV1D_PIXEL_LAYOUT_I420) {
            buffer = webrtc::WrapI420Buffer(decoded.p.w, decoded.p.h, plane(0), luma, plane(1), chroma, plane(2),
                                            chroma, done);
        } else if (decoded.p.layout == DAV1D_PIXEL_LAYOUT_I444) {
            buffer = webrtc::WrapI444Buffer(decoded.p.w, decoded.p.h, plane(0), luma, plane(1), chroma, plane(2),
                                            chroma, done);
        }
        if (!buffer) {
            RTC_LOG(LS_ERROR) << "OmniDav1dDecoder: pixel layout " << static_cast<int>(decoded.p.layout);
            return WEBRTC_VIDEO_CODEC_ERROR;
        }
        webrtc::VideoFrame frame = webrtc::VideoFrame::Builder()
                                       .set_video_frame_buffer(std::move(buffer))
                                       .set_rtp_timestamp(image.RtpTimestamp())
                                       .set_ntp_time_ms(image.ntp_time_ms_)
                                       .set_color_space(image.ColorSpace())
                                       .build();
        // yac: the base index the frame was quantised with (0-255).
        const std::optional<uint8_t> qp = decoded.frame_hdr != nullptr
            ? std::optional<uint8_t>(static_cast<uint8_t>(decoded.frame_hdr->quant.yac))
            : std::nullopt;
        callback_->Decoded(frame, std::nullopt, qp);
        return WEBRTC_VIDEO_CODEC_OK;
    }

    DecoderInfo GetDecoderInfo() const override
    {
        DecoderInfo info;
        info.implementation_name = ImplementationName();
        info.is_hardware_accelerated = false;
        return info;
    }

    const char* ImplementationName() const override { return "dav1d"; }

private:
    struct Input {
        Input() = default;
        Input(const Input&) = delete;
        Input& operator=(const Input&) = delete;
        ~Input()
        {
            if (data.sz > 0 || data.ref != nullptr) {
                dav1d_data_unref(&data);
            }
        }
        Dav1dData data{};
    };
    struct Output {
        Output() = default;
        Output(const Output&) = delete;
        Output& operator=(const Output&) = delete;
        ~Output() { dav1d_picture_unref(&picture); }
        Dav1dPicture picture{};
    };

    const int64_t max_pixels_;
    Dav1dContext* context_ = nullptr;
    webrtc::DecodedImageCallback* callback_ = nullptr;
};

}  // namespace omni_media
