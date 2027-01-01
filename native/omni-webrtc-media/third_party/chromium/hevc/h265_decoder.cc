// Copyright 2020 The Chromium Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "h265_decoder.h"

#include <algorithm>
#include <array>

namespace media {

namespace {

struct POCAscCompare {
  bool operator()(const scoped_refptr<H265Picture>& a,
                  const scoped_refptr<H265Picture>& b) const {
    return a->pic_order_cnt_val_ < b->pic_order_cnt_val_;
  }
};

}  // namespace

H265Decoder::H265Accelerator::H265Accelerator() = default;

H265Decoder::H265Accelerator::~H265Accelerator() = default;

H265Decoder::H265Decoder(std::unique_ptr<H265Accelerator> accelerator)
    : state_(kAfterReset), accelerator_(std::move(accelerator)) {
  DCHECK(accelerator_);
  Reset();
}

H265Decoder::~H265Decoder() = default;

#define SET_ERROR_AND_RETURN()         \
  do {                                 \
    DVLOG(1) << "Error during decode"; \
    state_ = kError;                   \
    return H265Decoder::kDecodeError;  \
  } while (0)

#define CHECK_ACCELERATOR_RESULT(func)                       \
  do {                                                       \
    H265Accelerator::Status result = (func);                 \
    switch (result) {                                        \
      case H265Accelerator::Status::kOk:                     \
        break;                                               \
      case H265Accelerator::Status::kTryAgain:               \
        DVLOG(1) << #func " needs to try again";             \
        return H265Decoder::kTryAgain;                       \
      case H265Accelerator::Status::kFail: /* fallthrough */ \
      case H265Accelerator::Status::kNotSupported:           \
        SET_ERROR_AND_RETURN();                              \
    }                                                        \
  } while (0)

void H265Decoder::SetStream(std::span<const uint8_t> stream) {
  curr_nalu_.reset();
  curr_slice_hdr_.reset();
  last_slice_hdr_.reset();
  parser_.SetStream(stream);
  accelerator_->SetStream(stream.size());
}

void H265Decoder::Reset() {
  first_picture_ = true;
  first_picture_after_eos_ = false;
  no_rasl_output_flag_ = true;

  curr_pic_ = nullptr;
  curr_nalu_ = nullptr;
  curr_slice_hdr_ = nullptr;
  last_slice_hdr_ = nullptr;
  curr_sps_id_ = -1;
  curr_pps_id_ = -1;
  max_num_reorder_pics_ = 0;
  max_latency_pictures_ = 0;
  max_dec_pic_buffering_minus1_ = 0;
  max_latency_increase_plus1_ = 0;

  prev_tid0_pic_ = nullptr;
  ref_pic_list_.clear();
  ref_pic_list0_.clear();
  ref_pic_list1_.clear();
  ref_pic_set_lt_curr_.clear();
  ref_pic_set_st_curr_after_.clear();
  ref_pic_set_st_curr_before_.clear();

  dpb_.Clear();
  parser_.Reset();
  accelerator_->Reset();

  state_ = kAfterReset;
}

H265Decoder::DecodeResult H265Decoder::Decode() {
  TakeHevcFault();
  const DecodeResult result = DecodeStream();
  // An index or a check of the parser failed (hevc_shim.h): the stream lies.
  if (TakeHevcFault()) {
    SET_ERROR_AND_RETURN();
  }
  return result;
}

H265Decoder::DecodeResult H265Decoder::DecodeStream() {
  if (state_ == kError) {
    DVLOG(1) << "Decoder in error state";
    return kDecodeError;
  }

  while (true) {
    H265Parser::Result par_res;

    if (!curr_nalu_) {
      curr_nalu_ = std::make_unique<H265NALU>();
      par_res = parser_.AdvanceToNextNALU(curr_nalu_.get());
      if (par_res == H265Parser::kEOStream) {
        curr_nalu_.reset();
        // We receive one frame per buffer, so we can output the frame now.
        CHECK_ACCELERATOR_RESULT(FinishPrevFrameIfPresent());
        return kRanOutOfStreamData;
      }
      if (par_res != H265Parser::kOk) {
        curr_nalu_.reset();
        SET_ERROR_AND_RETURN();
      }

      DVLOG(4) << "New NALU: " << static_cast<int>(curr_nalu_->nal_unit_type);
    }

    // 8.1.2: only nuh_layer_id of zero is decoded.
    if (curr_nalu_->nuh_layer_id) {
      curr_nalu_.reset();
      continue;
    }

    switch (curr_nalu_->nal_unit_type) {
      case H265NALU::BLA_W_LP:  // fallthrough
      case H265NALU::BLA_W_RADL:
      case H265NALU::BLA_N_LP:
      case H265NALU::IDR_W_RADL:
      case H265NALU::IDR_N_LP:
      case H265NALU::TRAIL_N:
      case H265NALU::TRAIL_R:
      case H265NALU::TSA_N:
      case H265NALU::TSA_R:
      case H265NALU::STSA_N:
      case H265NALU::STSA_R:
      case H265NALU::RADL_N:
      case H265NALU::RADL_R:
      case H265NALU::RASL_N:
      case H265NALU::RASL_R:
      case H265NALU::CRA_NUT:
        if (!curr_slice_hdr_) {
          curr_slice_hdr_.reset(new H265SliceHeader());
          par_res = parser_.ParseSliceHeader(*curr_nalu_, curr_slice_hdr_.get(),
                                             last_slice_hdr_.get());
          if (par_res == H265Parser::kMissingParameterSet) {
            // We may still be able to recover if we skip until we find the
            // SPS/PPS.
            curr_slice_hdr_.reset();
            last_slice_hdr_.reset();
            break;
          }
          if (par_res != H265Parser::kOk) {
            SET_ERROR_AND_RETURN();
          }
          if (!curr_slice_hdr_->irap_pic && state_ == kAfterReset) {
            // We can't resume from a non-IRAP picture.
            curr_slice_hdr_.reset();
            last_slice_hdr_.reset();
            break;
          }

          state_ = kTryPreprocessCurrentSlice;
        }

        if (state_ == kTryPreprocessCurrentSlice) {
          CHECK_ACCELERATOR_RESULT(PreprocessCurrentSlice());
          state_ = kEnsurePicture;

          if (curr_slice_hdr_->first_slice_segment_in_pic_flag) {
            bool need_new_buffers = false;
            if (!ProcessPPS(curr_slice_hdr_->slice_pic_parameter_set_id,
                            &need_new_buffers)) {
              SET_ERROR_AND_RETURN();
            }

            if (need_new_buffers) {
              curr_pic_ = nullptr;
              return kConfigChange;
            }
          }
        }

        if (state_ == kEnsurePicture) {
          if (curr_pic_) {
            // |curr_pic_| already exists, so skip to ProcessCurrentSlice().
            state_ = kTryCurrentSlice;
          } else {
            // New picture, try to start a new one or tell client we need more
            // surfaces.
            curr_pic_ = accelerator_->CreateH265Picture();
            if (!curr_pic_) {
              return kRanOutOfSurfaces;
            }
            curr_pic_->first_picture_ = first_picture_;
            first_picture_ = false;
            state_ = kTryNewFrame;
          }
        }

        if (state_ == kTryNewFrame) {
          CHECK_ACCELERATOR_RESULT(StartNewFrame(curr_slice_hdr_.get()));
          state_ = kTryCurrentSlice;
        }

        DCHECK(state_ == kTryCurrentSlice);
        CHECK_ACCELERATOR_RESULT(ProcessCurrentSlice());
        state_ = kDecoding;
        last_slice_hdr_.swap(curr_slice_hdr_);
        curr_slice_hdr_.reset();
        break;
      // Nothing in a VPS or an SEI is needed to decode the base layer; a VPS
      // still ends the picture before it.
      case H265NALU::VPS_NUT:
        CHECK_ACCELERATOR_RESULT(FinishPrevFrameIfPresent());
        break;
      case H265NALU::SPS_NUT:
        CHECK_ACCELERATOR_RESULT(FinishPrevFrameIfPresent());
        int sps_id;
        par_res = parser_.ParseSPS(&sps_id);
        if (par_res != H265Parser::kOk) {
          SET_ERROR_AND_RETURN();
        }
        break;
      case H265NALU::PPS_NUT:
        CHECK_ACCELERATOR_RESULT(FinishPrevFrameIfPresent());
        int pps_id;
        par_res = parser_.ParsePPS(*curr_nalu_, &pps_id);
        if (par_res != H265Parser::kOk) {
          SET_ERROR_AND_RETURN();
        }

        // For ARC CTS tests they expect us to request the buffers after only
        // processing the SPS/PPS, we can't wait until we get the first IDR. To
        // resolve the problem that was created by originally doing that, only
        // do it if we don't have an active PPS set yet so it won't disturb an
        // active stream.
        if (curr_pps_id_ == -1) {
          bool need_new_buffers = false;
          if (!ProcessPPS(pps_id, &need_new_buffers)) {
            SET_ERROR_AND_RETURN();
          }

          if (need_new_buffers) {
            curr_nalu_.reset();
            return kConfigChange;
          }
        }

        break;
      case H265NALU::EOS_NUT:
      case H265NALU::EOB_NUT:
        CHECK_ACCELERATOR_RESULT(FinishPrevFrameIfPresent());
        first_picture_after_eos_ = true;
        state_ = kAfterReset;
        break;
      case H265NALU::AUD_NUT:
      case H265NALU::RSV_NVCL41:
      case H265NALU::RSV_NVCL42:
      case H265NALU::RSV_NVCL43:
      case H265NALU::RSV_NVCL44:
      case H265NALU::UNSPEC48:
      case H265NALU::UNSPEC49:
      case H265NALU::UNSPEC50:
      case H265NALU::UNSPEC51:
      case H265NALU::UNSPEC52:
      case H265NALU::UNSPEC53:
      case H265NALU::UNSPEC54:
      case H265NALU::UNSPEC55:
        CHECK_ACCELERATOR_RESULT(FinishPrevFrameIfPresent());
        break;
      default:
        DVLOG(4) << "Skipping NALU type: " << curr_nalu_->nal_unit_type;
        break;
    }

    DVLOG(4) << "NALU done";
    curr_nalu_.reset();
  }
}

bool H265Decoder::ProcessPPS(int pps_id, bool* need_new_buffers) {
  DVLOG(4) << "Processing PPS id:" << pps_id;

  const H265PPS* pps = parser_.GetPPS(pps_id);
  // Slice header parsing already verified this should exist.
  DCHECK(pps);

  const H265SPS* sps = parser_.GetSPS(pps->pps_seq_parameter_set_id);
  // PPS parsing already verified this should exist.
  DCHECK(sps);

  if (need_new_buffers) {
    *need_new_buffers = false;
  }

  HevcSize new_pic_size = sps->GetCodedSize();
  HevcRect new_visible_rect = sps->GetVisibleRect();
  // H265Parser::ParseSPS guarantees that the crop window (and VUI display
  // window) parameters fit within the coded picture size and are non-empty.
  CHECK(new_visible_rect.IsWithin(new_pic_size));
  if (visible_rect_ != new_visible_rect) {
    visible_rect_ = new_visible_rect;
  }

  // What a call sends: 4:2:0, 8 bits. The surfaces are NV12.
  if (sps->chroma_format_idc != 1 || sps->bit_depth_y != 8 ||
      sps->bit_depth_c != 8) {
    DVLOG(1) << "Only 4:2:0 of 8 bits is supported";
    return false;
  }

  // Equation 7-8
  max_pic_order_cnt_lsb_ =
      std::pow(2, sps->log2_max_pic_order_cnt_lsb_minus4 + 4);

  const bool is_config_change = !active_sps_ || *active_sps_ != *sps;

  if (is_config_change) {
    if (curr_slice_hdr_ && !curr_slice_hdr_->irap_pic) {
      DVLOG(1)
          << "A configuration change on a non-IRAP picture is not allowed.";
      return false;
    }
  }

  if (is_config_change) {
    if (!Flush()) {
      return false;
    }
    active_sps_ = std::make_unique<H265SPS>(*sps);
    pic_size_ = new_pic_size;
    dpb_.set_max_num_pics(sps->max_dpb_size);
    if (need_new_buffers) {
      *need_new_buffers = true;
    }
  }

  return true;
}

H265Decoder::H265Accelerator::Status H265Decoder::PreprocessCurrentSlice() {
  const H265SliceHeader* slice_hdr = curr_slice_hdr_.get();
  DCHECK(slice_hdr);

  if (slice_hdr->first_slice_segment_in_pic_flag) {
    // New picture, so first finish the previous one before processing it.
    H265Accelerator::Status result = FinishPrevFrameIfPresent();
    if (result != H265Accelerator::Status::kOk) {
      return result;
    }

    DCHECK(!curr_pic_);
  } else if (!curr_pic_) {
    DVLOG(1) << "Received slice segment with first_slice_segment_in_pic_flag "
             << "equal to 0 without an active picture";
    return H265Accelerator::Status::kFail;
  }

  return H265Accelerator::Status::kOk;
}

H265Decoder::H265Accelerator::Status H265Decoder::ProcessCurrentSlice() {
  DCHECK(curr_pic_);

  const H265SliceHeader* slice_hdr = curr_slice_hdr_.get();
  DCHECK(slice_hdr);

  const H265SPS* sps = parser_.GetSPS(curr_sps_id_);
  DCHECK(sps);

  const H265PPS* pps = parser_.GetPPS(curr_pps_id_);
  DCHECK(pps);

  // 8.3.4 is a slice-level process. Independent P/B slices can override the
  // number of active reference indices and the list modifications, so the
  // lists are rebuilt from this slice header. I slices produce empty lists.
  // Dependent slice segments copy the independent slice's header, so they
  // rebuild the same lists. Rebuilding is safe on a kTryAgain retry because
  // it only depends on |slice_hdr| and on the sets that MarkRefPicSets()
  // derived once for this picture.
  if (!BuildRefPicLists(slice_hdr)) {
    return H265Accelerator::Status::kFail;
  }

  return accelerator_->SubmitSlice(
      sps, pps, slice_hdr, ref_pic_list0_, ref_pic_list1_, ref_pic_set_lt_curr_,
      ref_pic_set_st_curr_after_, ref_pic_set_st_curr_before_, curr_pic_.get(),
      slice_hdr->nalu_data, slice_hdr->nalu_size);
}

void H265Decoder::CalcPicOutputFlags(const H265SliceHeader* slice_hdr) {
  if (slice_hdr->irap_pic) {
    // 8.1.3
    curr_pic_->no_rasl_output_flag_ =
        (curr_nalu_->nal_unit_type >= H265NALU::BLA_W_LP &&
         curr_nalu_->nal_unit_type <= H265NALU::IDR_N_LP) ||
        curr_pic_->first_picture_ || first_picture_after_eos_;
    first_picture_after_eos_ = false;
    no_rasl_output_flag_ = curr_pic_->no_rasl_output_flag_;
  } else {
    curr_pic_->no_rasl_output_flag_ = no_rasl_output_flag_;
  }

  // C.5.2.2
  if (slice_hdr->irap_pic && curr_pic_->no_rasl_output_flag_ &&
      !curr_pic_->first_picture_) {
    curr_pic_->no_output_of_prior_pics_flag_ =
        (slice_hdr->nal_unit_type == H265NALU::CRA_NUT) ||
        slice_hdr->no_output_of_prior_pics_flag;
  } else {
    curr_pic_->no_output_of_prior_pics_flag_ = false;
  }

  if ((slice_hdr->nal_unit_type == H265NALU::RASL_N ||
       slice_hdr->nal_unit_type == H265NALU::RASL_R) &&
      curr_pic_->no_rasl_output_flag_) {
    curr_pic_->pic_output_flag_ = false;
  } else {
    curr_pic_->pic_output_flag_ = slice_hdr->pic_output_flag;
  }
}

void H265Decoder::CalcPictureOrderCount(const H265PPS* pps,
                                        const H265SliceHeader* slice_hdr) {
  // 8.3.1 Decoding process for picture order count.
  // prevTid0Pic is the previous picture in decoding order that has TemporalId
  // equal to 0 and that is not a RASL, RADL or SLNR picture. Per 7.4.2.2 the
  // SLNR pictures are the ones with an even nal_unit_type in the range of
  // TRAIL_N to RSV_VCL_N14, which already covers RADL_N and RASL_N; RADL_R and
  // RASL_R are the remaining RADL and RASL pictures.
  const int nal_unit_type = slice_hdr->nal_unit_type;
  const bool is_slnr =
      nal_unit_type <= H265NALU::RSV_VCL_N14 && nal_unit_type % 2 == 0;
  const bool is_radl_or_rasl =
      nal_unit_type == H265NALU::RADL_R || nal_unit_type == H265NALU::RASL_R;
  curr_pic_->valid_for_prev_tid0_pic_ =
      !slice_hdr->temporal_id && !is_slnr && !is_radl_or_rasl;
  curr_pic_->slice_pic_order_cnt_lsb_ = slice_hdr->slice_pic_order_cnt_lsb;

  // Calculate POC for current picture.
  if ((!slice_hdr->irap_pic || !curr_pic_->no_rasl_output_flag_) &&
      prev_tid0_pic_) {
    const int prev_pic_order_cnt_lsb = prev_tid0_pic_->slice_pic_order_cnt_lsb_;
    const int prev_pic_order_cnt_msb = prev_tid0_pic_->pic_order_cnt_msb_;
    if ((slice_hdr->slice_pic_order_cnt_lsb < prev_pic_order_cnt_lsb) &&
        ((prev_pic_order_cnt_lsb - slice_hdr->slice_pic_order_cnt_lsb) >=
         (max_pic_order_cnt_lsb_ / 2))) {
      curr_pic_->pic_order_cnt_msb_ =
          prev_pic_order_cnt_msb + max_pic_order_cnt_lsb_;
    } else if ((slice_hdr->slice_pic_order_cnt_lsb > prev_pic_order_cnt_lsb) &&
               ((slice_hdr->slice_pic_order_cnt_lsb - prev_pic_order_cnt_lsb) >
                (max_pic_order_cnt_lsb_ / 2))) {
      curr_pic_->pic_order_cnt_msb_ =
          prev_pic_order_cnt_msb - max_pic_order_cnt_lsb_;
    } else {
      curr_pic_->pic_order_cnt_msb_ = prev_pic_order_cnt_msb;
    }
  } else {
    curr_pic_->pic_order_cnt_msb_ = 0;
  }
  curr_pic_->pic_order_cnt_val_ =
      curr_pic_->pic_order_cnt_msb_ + slice_hdr->slice_pic_order_cnt_lsb;
}

bool H265Decoder::CalcRefPicPocs(const H265SPS* sps,
                                 const H265PPS* pps,
                                 const H265SliceHeader* slice_hdr) {
  if (slice_hdr->nal_unit_type == H265NALU::IDR_W_RADL ||
      slice_hdr->nal_unit_type == H265NALU::IDR_N_LP) {
    num_poc_st_curr_before_ = num_poc_st_curr_after_ = num_poc_st_foll_ =
        num_poc_lt_curr_ = num_poc_lt_foll_ = 0;
    return true;
  }

  // 8.3.2 - NOTE 2
  const H265StRefPicSet& curr_st_ref_pic_set = slice_hdr->GetStRefPicSet(sps);

  // Equation 8-5.
  int i, j, k;
  for (i = 0, j = 0, k = 0; i < curr_st_ref_pic_set.num_negative_pics; ++i) {
    CheckedInt poc = curr_pic_->pic_order_cnt_val_;
    poc += curr_st_ref_pic_set.delta_poc_s0[i];
    if (!poc.IsValid()) {
      DVLOG(1) << "Invalid POC";
      return false;
    }
    if (curr_st_ref_pic_set.used_by_curr_pic_s0[i]) {
      poc_st_curr_before_[j++] = poc.ValueOrDefault(0);
    } else {
      poc_st_foll_[k++] = poc.ValueOrDefault(0);
    }
  }
  num_poc_st_curr_before_ = j;
  for (i = 0, j = 0; i < curr_st_ref_pic_set.num_positive_pics; ++i) {
    CheckedInt poc = curr_pic_->pic_order_cnt_val_;
    poc += curr_st_ref_pic_set.delta_poc_s1[i];
    if (!poc.IsValid()) {
      DVLOG(1) << "Invalid POC";
      return false;
    }
    if (curr_st_ref_pic_set.used_by_curr_pic_s1[i]) {
      poc_st_curr_after_[j++] = poc.ValueOrDefault(0);
    } else {
      poc_st_foll_[k++] = poc.ValueOrDefault(0);
    }
  }
  num_poc_st_curr_after_ = j;
  num_poc_st_foll_ = k;
  for (i = 0, j = 0, k = 0;
       i < slice_hdr->num_long_term_sps + slice_hdr->num_long_term_pics; ++i) {
    CheckedInt poc_lt = slice_hdr->poc_lsb_lt[i];
    if (slice_hdr->delta_poc_msb_present_flag[i]) {
      poc_lt += curr_pic_->pic_order_cnt_val_;
      CheckedInt poc_delta =
          slice_hdr->delta_poc_msb_cycle_lt[i];
      poc_delta *= max_pic_order_cnt_lsb_;
      if (!poc_delta.IsValid()) {
        DVLOG(1) << "Invalid POC";
        return false;
      }
      poc_lt -= poc_delta.ValueOrDefault(0);
      poc_lt -= curr_pic_->pic_order_cnt_val_ & (max_pic_order_cnt_lsb_ - 1);
    }
    if (!poc_lt.IsValid()) {
      DVLOG(1) << "Invalid POC";
      return false;
    }
    if (slice_hdr->used_by_curr_pic_lt[i]) {
      poc_lt_curr_[j] = poc_lt.ValueOrDefault(0);
      curr_delta_poc_msb_present_flag_[j++] =
          slice_hdr->delta_poc_msb_present_flag[i];
    } else {
      poc_lt_foll_[k] = poc_lt.ValueOrDefault(0);
      foll_delta_poc_msb_present_flag_[k++] =
          slice_hdr->delta_poc_msb_present_flag[i];
    }
  }
  num_poc_lt_curr_ = j;
  num_poc_lt_foll_ = k;

  // Check conformance for |num_pic_total_curr|.
  if (slice_hdr->nal_unit_type == H265NALU::CRA_NUT ||
      (slice_hdr->nal_unit_type >= H265NALU::BLA_W_LP &&
       slice_hdr->nal_unit_type <= H265NALU::BLA_N_LP)) {
    if (slice_hdr->num_pic_total_curr) {
      DVLOG(1) << "Invalid value for num_pic_total_curr";
      return false;
    }
  } else if ((slice_hdr->IsBSlice() || slice_hdr->IsPSlice()) &&
             !slice_hdr->num_pic_total_curr) {
    DVLOG(1) << "Invalid value for num_pic_total_curr";
    return false;
  }

  return true;
}

bool H265Decoder::MarkRefPicSets(const H265SPS* sps) {
  ref_pic_set_lt_curr_.clear();
  ref_pic_set_lt_curr_.resize(num_poc_lt_curr_);
  ref_pic_set_st_curr_after_.clear();
  ref_pic_set_st_curr_after_.resize(num_poc_st_curr_after_);
  ref_pic_set_st_curr_before_.clear();
  ref_pic_set_st_curr_before_.resize(num_poc_st_curr_before_);
  CheckedArray<scoped_refptr<H265Picture>, kMaxDpbSize> ref_pic_set_lt_foll;
  CheckedArray<scoped_refptr<H265Picture>, kMaxDpbSize> ref_pic_set_st_foll;

  // Mark everything in the DPB as unused for reference now. When we determine
  // the pics in the ref list, then we will mark them appropriately.
  dpb_.MarkAllUnusedForReference();

  // Equation 8-6.
  // A missing reference picture stays null in its set; the accelerator refuses
  // the picture then.
  int total_ref_pics = 0;
  for (int i = 0; i < num_poc_lt_curr_; ++i) {
    if (!curr_delta_poc_msb_present_flag_[i]) {
      ref_pic_set_lt_curr_[i] = dpb_.GetPicByPocMaskedAndMark(
          poc_lt_curr_[i], sps->max_pic_order_cnt_lsb - 1,
          H265Picture::kLongTermCurr);
    } else {
      ref_pic_set_lt_curr_[i] =
          dpb_.GetPicByPocAndMark(poc_lt_curr_[i], H265Picture::kLongTermCurr);
    }

    if (ref_pic_set_lt_curr_[i]) {
      total_ref_pics++;
    }
  }
  for (int i = 0; i < num_poc_lt_foll_; ++i) {
    if (!foll_delta_poc_msb_present_flag_[i]) {
      ref_pic_set_lt_foll[i] = dpb_.GetPicByPocMaskedAndMark(
          poc_lt_foll_[i], sps->max_pic_order_cnt_lsb - 1,
          H265Picture::kLongTermFoll);
    } else {
      ref_pic_set_lt_foll[i] =
          dpb_.GetPicByPocAndMark(poc_lt_foll_[i], H265Picture::kLongTermFoll);
    }

    if (ref_pic_set_lt_foll[i]) {
      total_ref_pics++;
    }
  }

  // Equation 8-7.
  for (int i = 0; i < num_poc_st_curr_before_; ++i) {
    ref_pic_set_st_curr_before_[i] = dpb_.GetPicByPocAndMark(
        poc_st_curr_before_[i], H265Picture::kShortTermCurrBefore);

    if (ref_pic_set_st_curr_before_[i]) {
      total_ref_pics++;
    }
  }
  for (int i = 0; i < num_poc_st_curr_after_; ++i) {
    ref_pic_set_st_curr_after_[i] = dpb_.GetPicByPocAndMark(
        poc_st_curr_after_[i], H265Picture::kShortTermCurrAfter);
    if (ref_pic_set_st_curr_after_[i]) {
      total_ref_pics++;
    }
  }
  for (int i = 0; i < num_poc_st_foll_; ++i) {
    ref_pic_set_st_foll[i] =
        dpb_.GetPicByPocAndMark(poc_st_foll_[i], H265Picture::kShortTermFoll);
    if (ref_pic_set_st_foll[i]) {
      total_ref_pics++;
    }
  }

  // Verify that the total number of reference pictures in the DPB matches the
  // total count of reference pics. This ensures that a picture is not in more
  // than one list, per the spec.
  if (dpb_.GetReferencePicCount() != total_ref_pics) {
    DVLOG(1) << "Conformance problem, reference pic is in more than one list";
    return false;
  }

  ref_pic_list_.clear();
  dpb_.AppendReferencePics(&ref_pic_list_);

  return true;
}

bool H265Decoder::BuildRefPicLists(const H265SliceHeader* slice_hdr) {
  ref_pic_list0_.clear();
  ref_pic_list1_.clear();

  if (slice_hdr->IsPSlice() || slice_hdr->IsBSlice()) {
    // 8.3.4 Decoding process for reference picture lists construction.
    // Equations 8-8 and 8-10 fill the temporary lists by cycling through
    // RefPicSetStCurrBefore, RefPicSetStCurrAfter and RefPicSetLtCurr, so the
    // combined size of those sets has to be non-zero to make progress. The
    // parser already guarantees this for a base-layer P or B slice, by
    // requiring num_pic_total_curr to be non-zero and by rejecting a non-I
    // slice on an IRAP picture. Checking it here keeps the loops below from
    // depending on those invariants.
    if (!num_poc_st_curr_before_ && !num_poc_st_curr_after_ &&
        !num_poc_lt_curr_) {
      DVLOG(1) << "No reference pictures available for a P or B slice";
      return false;
    }

    int num_rps_curr_temp_list0 =
        std::max(slice_hdr->num_ref_idx_l0_active_minus1 + 1,
                 slice_hdr->num_pic_total_curr);
    CheckedArray<scoped_refptr<H265Picture>, kMaxDpbSize> ref_pic_list_temp0;

    // Equation 8-8.
    int r_idx = 0;
    while (r_idx < num_rps_curr_temp_list0) {
      for (int i = 0;
           i < num_poc_st_curr_before_ && r_idx < num_rps_curr_temp_list0;
           ++i, ++r_idx) {
        ref_pic_list_temp0[r_idx] = ref_pic_set_st_curr_before_[i];
      }
      for (int i = 0;
           i < num_poc_st_curr_after_ && r_idx < num_rps_curr_temp_list0;
           ++i, ++r_idx) {
        ref_pic_list_temp0[r_idx] = ref_pic_set_st_curr_after_[i];
      }
      for (int i = 0; i < num_poc_lt_curr_ && r_idx < num_rps_curr_temp_list0;
           ++i, ++r_idx) {
        ref_pic_list_temp0[r_idx] = ref_pic_set_lt_curr_[i];
      }
    }

    // Equation 8-9.
    for (r_idx = 0; r_idx <= slice_hdr->num_ref_idx_l0_active_minus1; ++r_idx) {
      ref_pic_list0_.push_back(
          slice_hdr->ref_pic_lists_modification
                  .ref_pic_list_modification_flag_l0
              ? ref_pic_list_temp0[slice_hdr->ref_pic_lists_modification
                                       .list_entry_l0[r_idx]]
              : ref_pic_list_temp0[r_idx]);
    }

    if (slice_hdr->IsBSlice()) {
      int num_rps_curr_temp_list1 =
          std::max(slice_hdr->num_ref_idx_l1_active_minus1 + 1,
                   slice_hdr->num_pic_total_curr);
      CheckedArray<scoped_refptr<H265Picture>, kMaxDpbSize> ref_pic_list_temp1;

      // Equation 8-10.
      r_idx = 0;
      while (r_idx < num_rps_curr_temp_list1) {
        for (int i = 0;
             i < num_poc_st_curr_after_ && r_idx < num_rps_curr_temp_list1;
             ++i, r_idx++) {
          ref_pic_list_temp1[r_idx] = ref_pic_set_st_curr_after_[i];
        }
        for (int i = 0;
             i < num_poc_st_curr_before_ && r_idx < num_rps_curr_temp_list1;
             ++i, r_idx++) {
          ref_pic_list_temp1[r_idx] = ref_pic_set_st_curr_before_[i];
        }
        for (int i = 0; i < num_poc_lt_curr_ && r_idx < num_rps_curr_temp_list1;
             ++i, r_idx++) {
          ref_pic_list_temp1[r_idx] = ref_pic_set_lt_curr_[i];
        }
      }

      // Equation 8-11.
      for (r_idx = 0; r_idx <= slice_hdr->num_ref_idx_l1_active_minus1;
           ++r_idx) {
        ref_pic_list1_.push_back(
            slice_hdr->ref_pic_lists_modification
                    .ref_pic_list_modification_flag_l1
                ? ref_pic_list_temp1[slice_hdr->ref_pic_lists_modification
                                         .list_entry_l1[r_idx]]
                : ref_pic_list_temp1[r_idx]);
      }
    }
  }

  return true;
}

H265Decoder::H265Accelerator::Status H265Decoder::StartNewFrame(
    const H265SliceHeader* slice_hdr) {
  CHECK(curr_pic_.get());
  DCHECK(slice_hdr);

  curr_pps_id_ = slice_hdr->slice_pic_parameter_set_id;
  const H265PPS* pps = parser_.GetPPS(curr_pps_id_);
  // Slice header parsing already verified this should exist.
  DCHECK(pps);

  curr_sps_id_ = pps->pps_seq_parameter_set_id;
  const H265SPS* sps = parser_.GetSPS(curr_sps_id_);
  // Slice header parsing already verified this should exist.
  DCHECK(sps);

  // Snapshot the bumping limits of the current picture's SPS. C.5.2.2 uses
  // them immediately, C.5.2.3 in FinishPicture().
  const int highest_tid = sps->sps_max_sub_layers_minus1;
  max_num_reorder_pics_ = sps->sps_max_num_reorder_pics[highest_tid];
  max_latency_pictures_ = sps->sps_max_latency_pictures[highest_tid];
  max_dec_pic_buffering_minus1_ =
      sps->sps_max_dec_pic_buffering_minus1[highest_tid];
  max_latency_increase_plus1_ =
      sps->sps_max_latency_increase_plus1[highest_tid];

  // If this is from a retry on SubmitFrameMetadata, we should not redo all of
  // these calculations.
  if (!curr_pic_->processed_) {
    // Copy slice/pps variables we need to the picture.
    curr_pic_->nal_unit_type_ = curr_nalu_->nal_unit_type;
    curr_pic_->irap_pic_ = slice_hdr->irap_pic;

    curr_pic_->visible_rect_ = visible_rect_;

    CalcPicOutputFlags(slice_hdr);
    CalcPictureOrderCount(pps, slice_hdr);

    if (!CalcRefPicPocs(sps, pps, slice_hdr)) {
      return H265Accelerator::Status::kFail;
    }

    if (!MarkRefPicSets(sps)) {
      return H265Accelerator::Status::kFail;
    }

    if (!PerformDpbOperations()) {
      return H265Accelerator::Status::kFail;
    }

    curr_pic_->processed_ = true;
  }

  return accelerator_->SubmitFrameMetadata(
      sps, pps, slice_hdr, ref_pic_list_, ref_pic_set_lt_curr_,
      ref_pic_set_st_curr_after_, ref_pic_set_st_curr_before_, curr_pic_);
}

H265Decoder::H265Accelerator::Status H265Decoder::FinishPrevFrameIfPresent() {
  // If we don't already have a frame waiting to be decoded, do nothing.
  if (!curr_pic_) {
    return H265Accelerator::Status::kOk;
  }

  // If there is no slice header (eg. because the last one was dropped due to
  // a missing PPS), this picture can't be decoded.
  if (!last_slice_hdr_) {
    return H265Accelerator::Status::kFail;
  }

  H265Accelerator::Status result = DecodePicture();
  if (result != H265Accelerator::Status::kOk) {
    return result;
  }

  // The picture has been submitted, so its last slice header is no longer
  // needed. Drop it here so that it cannot be mistaken for the header of the
  // next picture, which FinishPrevFrameIfPresent() requires to be present.
  last_slice_hdr_.reset();

  if (!FinishPicture(std::move(curr_pic_))) {
    return H265Accelerator::Status::kFail;
  }

  return H265Accelerator::Status::kOk;
}

bool H265Decoder::NeedsBumping(bool include_buffering) {
  H265Picture::Vector not_outputted;
  dpb_.AppendPendingOutputPics(&not_outputted);

  // "The number of pictures in the DPB that are marked as "needed for output"
  // is greater than sps_max_num_reorder_pics[ HighestTid ]."
  if (static_cast<int>(not_outputted.size()) > max_num_reorder_pics_) {
    return true;
  }

  // "sps_max_latency_increase_plus1[ HighestTid ] is not equal to 0 and there
  // is at least one picture in the DPB that is marked as "needed for output"
  // for which the associated variable PicLatencyCount is greater than or equal
  // to SpsMaxLatencyPictures[ HighestTid ]."
  //
  // This is a condition, not a count of how many pictures to output: C.5.2.4
  // outputs the picture that is first for output, which is not necessarily one
  // of the pictures that exceeded the limit. So it has to be re-evaluated after
  // every bump.
  if (max_latency_increase_plus1_ != 0) {
    for (const auto& pic : not_outputted) {
      if (pic->pic_latency_count_ >= max_latency_pictures_) {
        return true;
      }
    }
  }

  // C.5.2.2 only - "The number of pictures in the DPB is greater than or equal
  // to sps_max_dec_pic_buffering_minus1[ HighestTid ] + 1 −
  // TwoVersionsOfCurrDecPicFlag." TwoVersionsOfCurrDecPicFlag is always 0 here
  // because the parser rejects the SCC extensions that can set it.
  //
  // This must not be expressed in terms of H265DPB::IsFull(), which is bounded
  // by the level limit of Equation A-2 rather than by the SPS.
  if (include_buffering &&
      static_cast<int>(dpb_.size()) > max_dec_pic_buffering_minus1_) {
    return true;
  }

  return false;
}

bool H265Decoder::BumpOne(bool* bumped) {
  H265Picture::Vector not_outputted;
  dpb_.AppendPendingOutputPics(&not_outputted);
  auto first_for_output = std::min_element(
      not_outputted.begin(), not_outputted.end(), POCAscCompare());
  if (first_for_output == not_outputted.end()) {
    *bumped = false;
    return true;
  }

  *bumped = true;
  if (!OutputPic(*first_for_output)) {
    return false;
  }

  // The picture is removed from the DPB once it is neither needed for output
  // nor used for reference.
  dpb_.DeleteUnused();
  return true;
}

bool H265Decoder::PerformDpbOperations() {
  // C.5.2.2 - Output and removal of pictures from the DPB.
  if (curr_pic_->irap_pic_ && curr_pic_->no_rasl_output_flag_ &&
      !curr_pic_->first_picture_) {
    // NoOutputOfPriorPicsFlag=0 must output remaining pictures before Clear().
    // A failed output is a Decode() error, matching Flush() and bumping.
    if (!curr_pic_->no_output_of_prior_pics_flag_ &&
        !OutputAllRemainingPics()) {
      return false;
    }
    dpb_.Clear();
  } else {
    // C.5.2.2 - All pictures that are marked as "not needed for output" and
    // "unused for reference" are removed from the DPB without output.
    dpb_.DeleteUnused();

    // C.5.2.2 - The "bumping" process is invoked repeatedly until none of the
    // conditions are true.
    while (NeedsBumping(/*include_buffering=*/true)) {
      bool bumped = false;
      if (!BumpOne(&bumped)) {
        return false;
      }
      if (!bumped) {
        // Every remaining picture has already been output but is still used for
        // reference, so no amount of bumping can satisfy the conditions. Stop
        // here and let the fullness check below reject the stream if the
        // current picture does not fit.
        DVLOG(1) << "Could not bump any picture out of the DPB";
        break;
      }
    }
  }

  if (dpb_.IsFull()) {
    DVLOG(1) << "Could not free up space in DPB for current picture";
    return false;
  }

  // Non-decodable RASL frames are not stored in the DPB because the picture
  // is not actually decoded so it doesn't make sense to store it.
  if (curr_pic_->no_rasl_output_flag_ &&
      (curr_pic_->nal_unit_type_ == H265NALU::RASL_N ||
       curr_pic_->nal_unit_type_ == H265NALU::RASL_R)) {
    DVLOG(1) << "Skipping storing non-decodable RASL frame in DPB";
    return true;
  }

  // Put the current pic in the DPB.
  dpb_.StorePicture(curr_pic_, H265Picture::kShortTermFoll);
  return true;
}

bool H265Decoder::FinishPicture(scoped_refptr<H265Picture> pic) {
  // 8.3.1
  if (pic->valid_for_prev_tid0_pic_) {
    prev_tid0_pic_ = pic;
  }

  // C.5.2.3 - Additional bumping
  if (pic->pic_output_flag_) {
    // C.5.2.3 - "When the current picture has PicOutputFlag equal to 1, for
    // each picture in the DPB that is marked as "needed for output" and follows
    // the current picture in output order, the associated variable
    // PicLatencyCount is set equal to PicLatencyCount + 1."
    H265Picture::Vector to_output;
    dpb_.AppendPendingOutputPics(&to_output);
    for (const auto& pending_output_pic : to_output) {
      if (pic->pic_order_cnt_val_ < pending_output_pic->pic_order_cnt_val_) {
        ++pending_output_pic->pic_latency_count_;
      }
    }

    // C.5.2.3 - "If the current decoded picture has PicOutputFlag equal to 1,
    // it is marked as "needed for output" and its associated variable
    // PicLatencyCount is set equal to 0."
    pic->pic_latency_count_ = 0;
  }

  // C.5.2.3 - "When one or more of the following conditions are true, the
  // "bumping" process specified in clause C.5.2.4 is invoked repeatedly until
  // none of the following conditions are true". Unlike C.5.2.2, the conditions
  // here do not include the one on the number of pictures in the DPB.
  while (NeedsBumping(/*include_buffering=*/false)) {
    bool bumped = false;
    if (!BumpOne(&bumped)) {
      return false;
    }
    if (!bumped) {
      break;
    }
  }

  ref_pic_list_.clear();
  ref_pic_list0_.clear();
  ref_pic_list1_.clear();
  ref_pic_set_lt_curr_.clear();
  ref_pic_set_st_curr_after_.clear();
  ref_pic_set_st_curr_before_.clear();

  return true;
}

H265Decoder::H265Accelerator::Status H265Decoder::DecodePicture() {
  DCHECK(curr_pic_.get());
  return accelerator_->SubmitDecode(curr_pic_);
}

bool H265Decoder::OutputPic(scoped_refptr<H265Picture> pic) {
  DCHECK(!pic->outputted_);
  pic->outputted_ = true;

  DVLOG(4) << "Posting output task for POC: " << pic->pic_order_cnt_val_;
  return accelerator_->OutputPicture(std::move(pic));
}

bool H265Decoder::OutputAllRemainingPics() {
  // Output all pictures that are waiting to be outputted.
  H265Picture::Vector to_output;
  dpb_.AppendPendingOutputPics(&to_output);
  // Sort them by ascending POC to output in order.
  std::sort(to_output.begin(), to_output.end(), POCAscCompare());

  for (auto& pic : to_output) {
    if (!OutputPic(std::move(pic))) {
      return false;
    }
  }
  return true;
}

bool H265Decoder::Flush() {
  DVLOG(2) << "Decoder flush";

  if (!OutputAllRemainingPics()) {
    return false;
  }

  dpb_.Clear();
  prev_tid0_pic_ = nullptr;
  return true;
}

}  // namespace media
