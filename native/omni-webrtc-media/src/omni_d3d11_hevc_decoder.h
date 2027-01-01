#pragma once

// HEVC decoded on the video card directly, through Direct3D 11 (DXVA): one path for every maker, and no
// Media Foundation, whose HEVC decoder is a Microsoft Store extension most computers do not have
// (docs/decisions/hevc-decode-on-the-card.md). What a stream means (parameter sets, references, order)
// is Chromium's code in third_party/chromium/hevc and knows no Windows; here is only what the card is told.

#include <windows.h>

#include <d3d10.h>
#include <d3d11.h>
#include <dxva.h>
#include <wrl/client.h>

#include <algorithm>
#include <array>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <memory>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include "../third_party/chromium/hevc/h265_decoder.h"

namespace omni_media {

// Named here: the library that has it (dxguid.lib) is not linked.
inline constexpr GUID kHevcMainProfile = {
    0x5b11d51b, 0x2f4c, 0x4452, {0xbc, 0xc3, 0x09, 0xf2, 0xa1, 0x16, 0x0c, 0xc0}};

/// Does the card of this device decode HEVC (Main, 8 bits) into NV12?
inline bool D3D11DecodesHevc(ID3D11Device* device)
{
    Microsoft::WRL::ComPtr<ID3D11VideoDevice> video;
    if (device == nullptr || FAILED(device->QueryInterface(IID_PPV_ARGS(&video)))) {
        return false;
    }
    for (UINT i = 0, count = video->GetVideoDecoderProfileCount(); i < count; ++i) {
        GUID profile = {};
        BOOL nv12 = FALSE;
        if (SUCCEEDED(video->GetVideoDecoderProfile(i, &profile)) && IsEqualGUID(profile, kHevcMainProfile) &&
            SUCCEEDED(video->CheckVideoDecoderFormat(&profile, DXGI_FORMAT_NV12, &nv12)) && nv12) {
            return true;
        }
    }
    return false;
}

/// The card's side of media::H265Decoder: the surfaces, and one picture at a time described to the driver.
class D3D11HevcAccelerator final : public media::H265Decoder::H265Accelerator {
public:
    /// The surfaces the decoder writes to: one texture array. Pictures hold it, so a change of size does
    /// not take away what is still in use.
    struct Surfaces {
        Microsoft::WRL::ComPtr<ID3D11Texture2D> texture;
        std::vector<Microsoft::WRL::ComPtr<ID3D11VideoDecoderOutputView>> views;
        std::vector<bool> used;
    };

    class Picture final : public media::H265Picture {
    public:
        Picture(std::shared_ptr<Surfaces> surfaces, UINT index) : surfaces_(std::move(surfaces)), index_(index)
        {
            surfaces_->used[index_] = true;
        }
        ID3D11Texture2D* texture() const { return surfaces_->texture.Get(); }
        ID3D11VideoDecoderOutputView* view() const { return surfaces_->views[index_].Get(); }
        UINT index() const { return index_; }

    private:
        ~Picture() override { surfaces_->used[index_] = false; }

        std::shared_ptr<Surfaces> surfaces_;
        UINT index_;
    };

    bool Open(ID3D11Device* device, std::string& error)
    {
        device_ = device;
        device_->GetImmediateContext(&context_);
        if (FAILED(device_.As(&video_device_)) || FAILED(context_.As(&video_context_)) ||
            FAILED(context_.As(&multithread_)) || !D3D11DecodesHevc(device)) {
            error = "this card does not decode HEVC";
            return false;
        }
        return true;
    }

    /// The decoder and its surfaces for a stream. `references`: the most pictures it may
    /// keep.
    bool Configure(const media::HevcSize& size, size_t references, std::string& error)
    {
        decoder_.Reset();
        surfaces_.reset();

        D3D11_VIDEO_DECODER_DESC desc = {};
        desc.Guid = kHevcMainProfile;
        desc.SampleWidth = static_cast<UINT>(size.width);
        desc.SampleHeight = static_cast<UINT>(size.height);
        desc.OutputFormat = DXGI_FORMAT_NV12;
        UINT configs = 0;
        HRESULT hr = video_device_->GetVideoDecoderConfigCount(&desc, &configs);
        D3D11_VIDEO_DECODER_CONFIG config = {};
        bool found = false;
        for (UINT i = 0; SUCCEEDED(hr) && i < configs && !found; ++i) {
            // 1: the driver parses the slices itself, from the short slice entries.
            found = SUCCEEDED(video_device_->GetVideoDecoderConfig(&desc, i, &config)) && config.ConfigBitstreamRaw == 1;
        }
        if (found) {
            hr = video_device_->CreateVideoDecoder(&desc, &config, &decoder_);
        }
        if (!found || FAILED(hr)) {
            error = "the card refused " + SizeText(size) + ": " + Hex(hr);
            return false;
        }

        auto surfaces = std::make_shared<Surfaces>();
        D3D11_TEXTURE2D_DESC texture = {};
        // The largest coding block is 64 pixels, and drivers want room for two of them.
        texture.Width = (desc.SampleWidth + 127) & ~127u;
        texture.Height = (desc.SampleHeight + 127) & ~127u;
        texture.MipLevels = 1;
        // Beside the references: the picture being decoded, the one handed out (its user copies it until the
        // next Decode), and the one the decoder counts the order from, which may have left the references.
        texture.ArraySize = static_cast<UINT>(references) + 3;
        texture.Format = DXGI_FORMAT_NV12;
        texture.SampleDesc.Count = 1;
        texture.Usage = D3D11_USAGE_DEFAULT;
        texture.BindFlags = D3D11_BIND_DECODER;
        hr = device_->CreateTexture2D(&texture, nullptr, &surfaces->texture);
        for (UINT i = 0; SUCCEEDED(hr) && i < texture.ArraySize; ++i) {
            D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC view = {};
            view.DecodeProfile = desc.Guid;
            view.ViewDimension = D3D11_VDOV_DIMENSION_TEXTURE2D;
            view.Texture2D.ArraySlice = i;
            hr = video_device_->CreateVideoDecoderOutputView(
                surfaces->texture.Get(), &view, &surfaces->views.emplace_back());
        }
        if (FAILED(hr)) {
            error = "no surfaces of " + SizeText(size) + ": " + Hex(hr);
            return false;
        }
        surfaces->used.assign(texture.ArraySize, false);
        surfaces_ = std::move(surfaces);
        return true;
    }

    /// The picture decoded since the last call, if the stream shows it.
    media::scoped_refptr<media::H265Picture> TakeDecoded() { return std::exchange(decoded_, nullptr); }
    const std::string& LastError() const { return last_error_; }

    media::scoped_refptr<media::H265Picture> CreateH265Picture() override
    {
        if (surfaces_) {
            const auto free = std::find(surfaces_->used.begin(), surfaces_->used.end(), false);
            if (free != surfaces_->used.end()) {
                return new Picture(surfaces_, static_cast<UINT>(free - surfaces_->used.begin()));
            }
        }
        last_error_ = "every surface is in use";
        return nullptr;
    }

    void SetStream(size_t size) override
    {
        Drop();
        bitstream_.reserve(size + 256);
    }

    void Reset() override
    {
        Drop();
        decoded_ = nullptr;
    }

    Status SubmitFrameMetadata(
        const media::H265SPS* sps, const media::H265PPS* pps, const media::H265SliceHeader* slice,
        const media::H265Picture::Vector& references, const media::H265Picture::Vector& long_term,
        const media::H265Picture::Vector& short_after, const media::H265Picture::Vector& short_before,
        media::scoped_refptr<media::H265Picture> picture) override
    {
        Drop();
        params_ = {};
        FillSequence(*sps);
        FillPicture(*pps, *slice);
        params_.CurrPicOrderCntVal = picture->pic_order_cnt_val_;
        params_.CurrPic.Index7Bits = static_cast<Picture&>(*picture).index();

        for (DXVA_PicEntry_HEVC& entry : params_.RefPicList) {
            entry.bPicEntry = 0xFF;
        }
        size_t count = 0;
        for (const auto& reference : references) {
            if (!reference) {
                continue;  // not needed by this picture, or refused by FillSet below
            }
            if (count == std::size(params_.RefPicList)) {
                return Fail("too many reference pictures");
            }
            params_.RefPicList[count].Index7Bits = static_cast<Picture&>(*reference).index();
            params_.RefPicList[count].AssociatedFlag = reference->IsLongTermRef();
            params_.PicOrderCntValList[count] = reference->pic_order_cnt_val_;
            ++count;
        }
        if (!FillSet(params_.RefPicSetStCurrBefore, short_before) ||
            !FillSet(params_.RefPicSetStCurrAfter, short_after) || !FillSet(params_.RefPicSetLtCurr, long_term)) {
            // Decoded without it, the picture would come out broken and break the ones after it.
            return Fail("a reference picture is missing");
        }
        params_.StatusReportFeedbackNumber = ++feedback_;

        scaling_ = sps->scaling_list_enabled_flag;
        if (scaling_) {
            FillScaling(pps->pps_scaling_list_data_present_flag ? pps->scaling_list_data : sps->scaling_list_data);
        }
        return Status::kOk;
    }

    Status SubmitSlice(
        const media::H265SPS*, const media::H265PPS*, const media::H265SliceHeader*,
        const media::H265Picture::Vector&, const media::H265Picture::Vector&, const media::H265Picture::Vector&,
        const media::H265Picture::Vector&, const media::H265Picture::Vector&, media::scoped_refptr<media::H265Picture>,
        const uint8_t* data, size_t size) override
    {
        static constexpr uint8_t kStartCode[] = {0, 0, 1};
        DXVA_Slice_HEVC_Short slice = {};
        slice.BSNALunitDataLocation = static_cast<UINT>(bitstream_.size());
        slice.SliceBytesInBuffer = static_cast<UINT>(size + std::size(kStartCode));
        slices_.push_back(slice);
        bitstream_.insert(bitstream_.end(), std::begin(kStartCode), std::end(kStartCode));
        bitstream_.insert(bitstream_.end(), data, data + size);
        return Status::kOk;
    }

    Status SubmitDecode(media::scoped_refptr<media::H265Picture> picture) override
    {
        if (slices_.empty() || !decoder_) {
            return Fail("a picture without slices");
        }
        // The buffer's length is a multiple of 128; the zeros belong to the last slice.
        const size_t padding = (128 - bitstream_.size() % 128) % 128;
        bitstream_.insert(bitstream_.end(), padding, 0);
        slices_.back().SliceBytesInBuffer += static_cast<UINT>(padding);

        HRESULT hr = S_OK;
        for (int attempt = 0; attempt < kBeginAttempts; ++attempt) {
            hr = DecodeOnce(static_cast<Picture&>(*picture).view());
            if (hr != E_PENDING && hr != kWasStillDrawing) {
                break;
            }
            ::Sleep(1);  // the card is behind
        }
        Drop();
        if (FAILED(hr)) {
            return Fail("the card did not take the picture: " + Hex(hr));
        }
        if (picture->pic_output_flag_) {
            decoded_ = std::move(picture);
        }
        return Status::kOk;
    }

    /// Nothing: a picture is handed out as soon as it is decoded (TakeDecoded). A call's pictures are shown
    /// in the order they are coded, and waiting for the stream's own order would only add delay.
    bool OutputPicture(media::scoped_refptr<media::H265Picture>) override { return true; }

private:
    static constexpr int kBeginAttempts = 200;
    static constexpr HRESULT kWasStillDrawing = static_cast<HRESULT>(0x8876021C);  // D3DERR_WASSTILLDRAWING

    static std::string Hex(HRESULT hr)
    {
        char text[16];
        (void)::snprintf(text, sizeof(text), "0x%08lx", static_cast<unsigned long>(hr));
        return text;
    }
    static std::string SizeText(const media::HevcSize& size)
    {
        return std::to_string(size.width) + "x" + std::to_string(size.height);
    }

    Status Fail(std::string why)
    {
        last_error_ = std::move(why);
        return Status::kFail;
    }

    void Drop()
    {
        slices_.clear();
        bitstream_.clear();
    }

    /// One picture, from BeginFrame to EndFrame, with nobody else's calls in between.
    HRESULT DecodeOnce(ID3D11VideoDecoderOutputView* view)
    {
        multithread_->Enter();
        HRESULT hr = video_context_->DecoderBeginFrame(decoder_.Get(), view, 0, nullptr);
        if (SUCCEEDED(hr)) {
            std::array<D3D11_VIDEO_DECODER_BUFFER_DESC, 4> buffers = {};
            UINT count = 0;
            const auto put = [&](D3D11_VIDEO_DECODER_BUFFER_TYPE type, const void* data, size_t size) {
                if (SUCCEEDED(hr)) {
                    hr = Put(type, data, size);
                    buffers[count].BufferType = type;
                    buffers[count++].DataSize = static_cast<UINT>(size);
                }
            };
            put(D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS, &params_, sizeof(params_));
            if (scaling_) {
                put(D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX, &matrix_, sizeof(matrix_));
            }
            put(D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL, slices_.data(), slices_.size() * sizeof(slices_[0]));
            put(D3D11_VIDEO_DECODER_BUFFER_BITSTREAM, bitstream_.data(), bitstream_.size());
            if (SUCCEEDED(hr)) {
                hr = video_context_->SubmitDecoderBuffers(decoder_.Get(), count, buffers.data());
            }
            const HRESULT ended = video_context_->DecoderEndFrame(decoder_.Get());
            hr = SUCCEEDED(hr) ? ended : hr;
        }
        multithread_->Leave();
        return hr;
    }

    HRESULT Put(D3D11_VIDEO_DECODER_BUFFER_TYPE type, const void* data, size_t size)
    {
        UINT room = 0;
        void* buffer = nullptr;
        const HRESULT hr = video_context_->GetDecoderBuffer(decoder_.Get(), type, &room, &buffer);
        if (FAILED(hr)) {
            return hr;
        }
        const bool fits = buffer != nullptr && room >= size;
        if (fits) {
            std::memcpy(buffer, data, size);
        }
        const HRESULT released = video_context_->ReleaseDecoderBuffer(decoder_.Get(), type);
        return fits ? released : HRESULT_FROM_WIN32(ERROR_INSUFFICIENT_BUFFER);
    }

    // What follows fills the structures as Chromium's d3d_h265_accelerator.cc does.

    void FillSequence(const media::H265SPS& sps)
    {
        const int block = sps.log2_min_luma_coding_block_size_minus3 + 3;
        params_.PicWidthInMinCbsY = static_cast<USHORT>(sps.pic_width_in_luma_samples >> block);
        params_.PicHeightInMinCbsY = static_cast<USHORT>(sps.pic_height_in_luma_samples >> block);
#define COPY(field) params_.field = static_cast<decltype(+params_.field)>(sps.field)
        COPY(chroma_format_idc);
        COPY(separate_colour_plane_flag);
        COPY(bit_depth_luma_minus8);
        COPY(bit_depth_chroma_minus8);
        COPY(log2_max_pic_order_cnt_lsb_minus4);
        params_.sps_max_dec_pic_buffering_minus1 =
            static_cast<UCHAR>(sps.sps_max_dec_pic_buffering_minus1[sps.sps_max_sub_layers_minus1]);
        COPY(log2_min_luma_coding_block_size_minus3);
        COPY(log2_diff_max_min_luma_coding_block_size);
        params_.log2_min_transform_block_size_minus2 = static_cast<UCHAR>(sps.log2_min_luma_transform_block_size_minus2);
        params_.log2_diff_max_min_transform_block_size =
            static_cast<UCHAR>(sps.log2_diff_max_min_luma_transform_block_size);
        COPY(max_transform_hierarchy_depth_inter);
        COPY(max_transform_hierarchy_depth_intra);
        COPY(num_short_term_ref_pic_sets);
        COPY(num_long_term_ref_pics_sps);
        COPY(scaling_list_enabled_flag);
        COPY(amp_enabled_flag);
        COPY(sample_adaptive_offset_enabled_flag);
        COPY(pcm_enabled_flag);
        if (sps.pcm_enabled_flag) {
            COPY(pcm_sample_bit_depth_luma_minus1);
            COPY(pcm_sample_bit_depth_chroma_minus1);
            COPY(log2_min_pcm_luma_coding_block_size_minus3);
            COPY(log2_diff_max_min_pcm_luma_coding_block_size);
            COPY(pcm_loop_filter_disabled_flag);
        }
        COPY(long_term_ref_pics_present_flag);
        COPY(sps_temporal_mvp_enabled_flag);
        COPY(strong_intra_smoothing_enabled_flag);
#undef COPY
    }

    void FillPicture(const media::H265PPS& pps, const media::H265SliceHeader& slice)
    {
#define COPY(field) params_.field = static_cast<decltype(+params_.field)>(pps.field)
        COPY(num_ref_idx_l0_default_active_minus1);
        COPY(num_ref_idx_l1_default_active_minus1);
        COPY(init_qp_minus26);
        COPY(dependent_slice_segments_enabled_flag);
        COPY(output_flag_present_flag);
        COPY(num_extra_slice_header_bits);
        COPY(sign_data_hiding_enabled_flag);
        COPY(cabac_init_present_flag);
        COPY(constrained_intra_pred_flag);
        COPY(transform_skip_enabled_flag);
        COPY(cu_qp_delta_enabled_flag);
        COPY(pps_slice_chroma_qp_offsets_present_flag);
        COPY(weighted_pred_flag);
        COPY(weighted_bipred_flag);
        COPY(transquant_bypass_enabled_flag);
        COPY(tiles_enabled_flag);
        COPY(entropy_coding_sync_enabled_flag);
        COPY(uniform_spacing_flag);
        COPY(pps_loop_filter_across_slices_enabled_flag);
        COPY(deblocking_filter_override_enabled_flag);
        COPY(pps_deblocking_filter_disabled_flag);
        COPY(lists_modification_present_flag);
        COPY(slice_segment_header_extension_present_flag);
        COPY(pps_cb_qp_offset);
        COPY(pps_cr_qp_offset);
        if (pps.tiles_enabled_flag) {
            COPY(loop_filter_across_tiles_enabled_flag);
            COPY(num_tile_columns_minus1);
            COPY(num_tile_rows_minus1);
            if (!pps.uniform_spacing_flag) {
                CopyTiles(params_.column_width_minus1, pps.column_width_minus1);
                CopyTiles(params_.row_height_minus1, pps.row_height_minus1);
            }
        }
        COPY(diff_cu_qp_delta_depth);
        COPY(pps_beta_offset_div2);
        COPY(pps_tc_offset_div2);
        COPY(log2_parallel_merge_level_minus2);
#undef COPY
        if (!slice.short_term_ref_pic_set_sps_flag) {
            params_.ucNumDeltaPocsOfRefRpsIdx = static_cast<UCHAR>(slice.st_ref_pic_set.rps_idx_num_delta_pocs);
            params_.wNumBitsForShortTermRPSInSlice = static_cast<USHORT>(slice.st_rps_bits);
        }
        params_.IrapPicFlag = slice.irap_pic;
        params_.IdrPicFlag = slice.nal_unit_type == media::H265NALU::IDR_W_RADL ||
            slice.nal_unit_type == media::H265NALU::IDR_N_LP;
        params_.IntraPicFlag = slice.irap_pic;
    }

    template <size_t N, typename From>
    static void CopyTiles(USHORT (&to)[N], const From& from)
    {
        for (size_t i = 0; i < std::min(N, from.size()); ++i) {
            to[i] = static_cast<USHORT>(from[i]);
        }
    }

    /// The places in RefPicList of the pictures of one set; false when one of them is not there.
    bool FillSet(UCHAR (&to)[8], const media::H265Picture::Vector& set) const
    {
        std::fill(std::begin(to), std::end(to), static_cast<UCHAR>(0xFF));
        if (set.size() > std::size(to)) {
            return false;
        }
        for (size_t i = 0; i < set.size(); ++i) {
            if (!set[i]) {
                return false;
            }
            const UINT index = static_cast<const Picture&>(*set[i]).index();
            const auto entry = std::find_if(
                std::begin(params_.RefPicList), std::end(params_.RefPicList),
                [index](const DXVA_PicEntry_HEVC& e) { return e.bPicEntry != 0xFF && e.Index7Bits == index; });
            if (entry == std::end(params_.RefPicList)) {
                return false;
            }
            to[i] = static_cast<UCHAR>(entry - std::begin(params_.RefPicList));
        }
        return true;
    }

    void FillScaling(const media::H265ScalingListData& lists)
    {
        for (size_t i = 0; i < 6; ++i) {
            std::copy_n(lists.scaling_list_4x4[i].begin(), 16, matrix_.ucScalingLists0[i]);
            std::copy_n(lists.scaling_list_8x8[i].begin(), 64, matrix_.ucScalingLists1[i]);
            std::copy_n(lists.scaling_list_16x16[i].begin(), 64, matrix_.ucScalingLists2[i]);
            matrix_.ucScalingListDCCoefSizeID2[i] = lists.scaling_list_dc_coef_16x16[i];
        }
        for (size_t i = 0; i < 2; ++i) {
            std::copy_n(lists.scaling_list_32x32[i * 3].begin(), 64, matrix_.ucScalingLists3[i]);
            matrix_.ucScalingListDCCoefSizeID3[i] = lists.scaling_list_dc_coef_32x32[i * 3];
        }
    }

    Microsoft::WRL::ComPtr<ID3D11Device> device_;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> context_;
    Microsoft::WRL::ComPtr<ID3D11VideoDevice> video_device_;
    Microsoft::WRL::ComPtr<ID3D11VideoContext> video_context_;
    Microsoft::WRL::ComPtr<ID3D10Multithread> multithread_;
    Microsoft::WRL::ComPtr<ID3D11VideoDecoder> decoder_;
    std::shared_ptr<Surfaces> surfaces_;
    media::scoped_refptr<media::H265Picture> decoded_;

    DXVA_PicParams_HEVC params_ = {};
    DXVA_Qmatrix_HEVC matrix_ = {};
    bool scaling_ = false;
    std::vector<DXVA_Slice_HEVC_Short> slices_;
    std::vector<uint8_t> bitstream_;
    UINT feedback_ = 0;
    std::string last_error_;
};

/// Access units in, pictures on the card out. One thread at a time.
class D3D11HevcDecoder {
public:
    static std::unique_ptr<D3D11HevcDecoder> Create(ID3D11Device* device, std::string& error)
    {
        auto accelerator = std::make_unique<D3D11HevcAccelerator>();
        if (device == nullptr || !accelerator->Open(device, error)) {
            return nullptr;
        }
        return std::unique_ptr<D3D11HevcDecoder>(new D3D11HevcDecoder(std::move(accelerator)));
    }

    struct Picture {
        Microsoft::WRL::ComPtr<ID3D11Texture2D> texture;
        UINT subresource = 0;
        media::HevcRect visible;
    };

    /// One access unit (Annex B). False: the stream or the card failed, and a key frame is needed.
    /// `out` is empty when the unit shows nothing; what it has is valid until the next Decode.
    bool Decode(const uint8_t* data, size_t size, std::optional<Picture>& out)
    {
        out.reset();
        shown_ = nullptr;
        if (data == nullptr || size == 0) {
            last_error_ = "an empty access unit";
            return false;
        }
        decoder_.SetStream({data, size});
        for (;;) {
            using Result = media::H265Decoder::DecodeResult;
            const Result result = decoder_.Decode();
            if (result == Result::kConfigChange) {
                if (accelerator_.Configure(decoder_.GetPicSize(), decoder_.GetNumReferenceFrames(), last_error_)) {
                    continue;
                }
            } else if (result == Result::kRanOutOfStreamData) {
                break;
            } else {
                last_error_ = accelerator_.LastError().empty() ? "the stream is broken" : accelerator_.LastError();
            }
            decoder_.Reset();
            return false;
        }
        shown_ = accelerator_.TakeDecoded();
        if (shown_) {
            const auto& picture = static_cast<D3D11HevcAccelerator::Picture&>(*shown_);
            out = Picture{picture.texture(), D3D11CalcSubresource(0, picture.index(), 1), picture.visible_rect_};
        }
        return true;
    }

    const std::string& LastError() const { return last_error_; }

private:
    explicit D3D11HevcDecoder(std::unique_ptr<D3D11HevcAccelerator> accelerator)
        : accelerator_(*accelerator), decoder_(std::move(accelerator))
    {
    }

    D3D11HevcAccelerator& accelerator_;  // decoder_ owns it
    media::H265Decoder decoder_;
    media::scoped_refptr<media::H265Picture> shown_;
    std::string last_error_;
};

}  // namespace omni_media
