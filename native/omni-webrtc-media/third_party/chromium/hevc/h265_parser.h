// Copyright 2015 The Chromium Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
//
// This file contains an implementation of an H265 Annex-B video stream parser.

#ifndef OMNI_HEVC_H265_PARSER_H_
#define OMNI_HEVC_H265_PARSER_H_

#include "h265_nalu_parser.h"

#include <stdint.h>
#include <sys/types.h>

#include <array>
#include <variant>
#include <vector>

namespace media {

// For explanations of each struct and its members, see H.265 specification
// at http://www.itu.int/rec/T-REC-H.265.
enum {
  kMaxLongTermRefPicSets = 32,   // 7.4.3.2.1
  kMaxShortTermRefPicSets = 64,  // 7.4.3.2.1
  kMaxSubLayers = 7,  // 7.4.3.1 & 7.4.3.2.1 [v|s]ps_max_sub_layers_minus1 + 1
  kMaxDpbSize = 16,   // A.4.2
  kMaxRefIdxActive = 15,  // 7.4.7.1 num_ref_idx_l{0,1}_active_minus1 + 1
};

struct H265ProfileTierLevel {
  H265ProfileTierLevel();
  H265ProfileTierLevel(const H265ProfileTierLevel&);
  H265ProfileTierLevel& operator=(const H265ProfileTierLevel&);
  H265ProfileTierLevel(H265ProfileTierLevel&&) noexcept;
  H265ProfileTierLevel& operator=(H265ProfileTierLevel&&) noexcept;
  bool operator==(const H265ProfileTierLevel&) const = default;

  enum H265ProfileIdc {
    kProfileIdcMain = 1,
    kProfileIdcMain10 = 2,
    kProfileIdcMainStill = 3,
    kProfileIdcRangeExtensions = 4,
    kProfileIdcHighThroughput = 5,
    kProfileIdcMultiviewMain = 6,
    kProfileIdcScalableMain = 7,
    kProfileIdc3dMain = 8,
    kProfileIdcScreenContentCoding = 9,
    kProfileIdcScalableRangeExtensions = 10,
    kProfileIdcHighThroughputScreenContentCoding = 11,
  };

  // Syntax elements.
  int general_profile_idc = 0;
  int general_level_idc = 0;  // 30x the actual level.
  uint32_t general_profile_compatibility_flags = 0;
  bool general_progressive_source_flag = false;
  bool general_interlaced_source_flag = false;
  bool general_non_packed_constraint_flag = false;
  bool general_frame_only_constraint_flag = false;
  bool general_max_12bit_constraint_flag = false;
  bool general_max_10bit_constraint_flag = false;
  bool general_max_8bit_constraint_flag = false;
  bool general_max_422chroma_constraint_flag = false;
  bool general_max_420chroma_constraint_flag = false;
  bool general_max_monochrome_constraint_flag = false;
  bool general_intra_constraint_flag = false;
  bool general_one_picture_only_constraint_flag = false;
  bool general_lower_bit_rate_constraint_flag = false;
  bool general_max_14bit_constraint_flag = false;

  // From Table A.8 - General tier and level limits.
  int GetMaxLumaPs() const;
  // From A.4.2 - Profile-specific level limits for the video profiles.
  size_t GetDpbMaxPicBuf() const;
};

struct H265ScalingListData {
  H265ScalingListData();
  bool operator==(const H265ScalingListData&) const = default;

  enum {
    kDefaultScalingListSize0Values = 16,  // Table 7-5, all values are 16
    kScalingListSizeId0Count = 16,        // 7.4.5
    kScalingListSizeId1To3Count = 64,     // 7.4.5
    kNumScalingListMatrices = 6,
  };

  // TODO(jkardatzke): Optimize storage of the 32x32 since only indices 0 and 3
  // are actually used. Also change it in the accelerator delegate if that is
  // done.
  // Syntax elements.
  CheckedArray<uint8_t, kNumScalingListMatrices> scaling_list_dc_coef_16x16 = {};
  CheckedArray<uint8_t, kNumScalingListMatrices> scaling_list_dc_coef_32x32 = {};
  CheckedArray<CheckedArray<uint8_t, kScalingListSizeId0Count>,
             kNumScalingListMatrices>
      scaling_list_4x4 = {};
  CheckedArray<CheckedArray<uint8_t, kScalingListSizeId1To3Count>,
             kNumScalingListMatrices>
      scaling_list_8x8 = {};
  CheckedArray<CheckedArray<uint8_t, kScalingListSizeId1To3Count>,
             kNumScalingListMatrices>
      scaling_list_16x16 = {};
  CheckedArray<CheckedArray<uint8_t, kScalingListSizeId1To3Count>,
             kNumScalingListMatrices>
      scaling_list_32x32 = {};

};

struct H265StRefPicSet {
  bool operator==(const H265StRefPicSet&) const = default;

  // Syntax elements.
  int num_negative_pics = 0;
  int num_positive_pics = 0;
  CheckedArray<int, kMaxShortTermRefPicSets> delta_poc_s0 = {};
  CheckedArray<int, kMaxShortTermRefPicSets> used_by_curr_pic_s0 = {};
  CheckedArray<int, kMaxShortTermRefPicSets> delta_poc_s1 = {};
  CheckedArray<int, kMaxShortTermRefPicSets> used_by_curr_pic_s1 = {};

  // Calculated fields.
  int num_delta_pocs = 0;
  int rps_idx_num_delta_pocs = 0;
};

struct H265VUIParameters {
  H265VUIParameters();
  H265VUIParameters(const H265VUIParameters&);
  H265VUIParameters& operator=(const H265VUIParameters&);
  H265VUIParameters(H265VUIParameters&&) noexcept;
  H265VUIParameters& operator=(H265VUIParameters&&) noexcept;
  bool operator==(const H265VUIParameters&) const = default;

  // Syntax elements.
  int sar_width = 0;
  int sar_height = 0;
  bool video_full_range_flag = false;
  bool colour_description_present_flag = false;
  int colour_primaries = 0;
  int transfer_characteristics = 0;
  int matrix_coeffs = 0;
  int def_disp_win_left_offset = 0;
  int def_disp_win_right_offset = 0;
  int def_disp_win_top_offset = 0;
  int def_disp_win_bottom_offset = 0;
  bool bitstream_restriction_flag = false;
  int min_spatial_segmentation_idc = 0;
  int max_bytes_per_pic_denom = 0;
  int max_bits_per_min_cu_denom = 0;
  int log2_max_mv_length_horizontal = 0;
  int log2_max_mv_length_vertical = 0;
};

struct H265SPS {
  H265SPS();
  H265SPS(const H265SPS&);
  H265SPS& operator=(const H265SPS&);
  H265SPS(H265SPS&&) noexcept;
  H265SPS& operator=(H265SPS&&) noexcept;
  bool operator==(const H265SPS&) const = default;

  // Syntax elements.
  int sps_video_parameter_set_id = 0;
  int sps_max_sub_layers_minus1 = 0;
  bool sps_temporal_id_nesting_flag = false;
  H265ProfileTierLevel profile_tier_level;
  int sps_seq_parameter_set_id = 0;
  int chroma_format_idc = 0;
  bool separate_colour_plane_flag = false;
  int pic_width_in_luma_samples = 0;
  int pic_height_in_luma_samples = 0;
  int conf_win_left_offset = 0;
  int conf_win_right_offset = 0;
  int conf_win_top_offset = 0;
  int conf_win_bottom_offset = 0;
  int bit_depth_luma_minus8 = 0;
  int bit_depth_chroma_minus8 = 0;
  int log2_max_pic_order_cnt_lsb_minus4 = 0;
  CheckedArray<int, kMaxSubLayers> sps_max_dec_pic_buffering_minus1 = {};
  CheckedArray<int, kMaxSubLayers> sps_max_num_reorder_pics = {};
  CheckedArray<uint32_t, kMaxSubLayers> sps_max_latency_increase_plus1 = {};
  int log2_min_luma_coding_block_size_minus3 = 0;
  int log2_diff_max_min_luma_coding_block_size = 0;
  int log2_min_luma_transform_block_size_minus2 = 0;
  int log2_diff_max_min_luma_transform_block_size = 0;
  int max_transform_hierarchy_depth_inter = 0;
  int max_transform_hierarchy_depth_intra = 0;
  bool scaling_list_enabled_flag = false;
  bool sps_scaling_list_data_present_flag = false;
  H265ScalingListData scaling_list_data;
  bool amp_enabled_flag = false;
  bool sample_adaptive_offset_enabled_flag = false;
  bool pcm_enabled_flag = false;
  int pcm_sample_bit_depth_luma_minus1 = 0;
  int pcm_sample_bit_depth_chroma_minus1 = 0;
  int log2_min_pcm_luma_coding_block_size_minus3 = 0;
  int log2_diff_max_min_pcm_luma_coding_block_size = 0;
  bool pcm_loop_filter_disabled_flag = false;
  int num_short_term_ref_pic_sets = 0;
  CheckedArray<H265StRefPicSet, kMaxShortTermRefPicSets> st_ref_pic_set;
  bool long_term_ref_pics_present_flag = false;
  int num_long_term_ref_pics_sps = 0;
  CheckedArray<int, kMaxLongTermRefPicSets> lt_ref_pic_poc_lsb_sps = {};
  CheckedArray<bool, kMaxLongTermRefPicSets> used_by_curr_pic_lt_sps_flag = {};
  bool sps_temporal_mvp_enabled_flag = false;
  bool strong_intra_smoothing_enabled_flag = false;
  bool vui_parameters_present_flag = false;
  H265VUIParameters vui_parameters;

  // Extension extra elements.
  bool sps_extension_present_flag = false;
  bool sps_range_extension_flag = false;
  bool sps_multilayer_extension_flag = false;
  bool sps_3d_extension_flag = false;
  bool sps_scc_extension_flag = false;
  bool transform_skip_rotation_enabled_flag = false;
  bool transform_skip_context_enabled_flag = false;
  bool implicit_rdpcm_enabled_flag = false;
  bool explicit_rdpcm_enabled_flag = false;
  bool extended_precision_processing_flag = false;
  bool intra_smoothing_disabled_flag = false;
  bool high_precision_offsets_enabled_flag = false;
  bool persistent_rice_adaptation_enabled_flag = false;
  bool cabac_bypass_alignment_enabled_flag = false;

  // Calculated fields.
  int chroma_array_type = 0;
  int sub_width_c = 0;
  int sub_height_c = 0;
  size_t max_dpb_size = 0;
  int bit_depth_y = 0;
  int bit_depth_c = 0;
  int max_pic_order_cnt_lsb = 0;
  int ctb_log2_size_y = 0;
  int pic_width_in_ctbs_y = 0;
  int pic_height_in_ctbs_y = 0;
  int pic_size_in_ctbs_y = 0;
  int wp_offset_half_range_y = 0;
  int wp_offset_half_range_c = 0;
  CheckedArray<uint32_t, kMaxSubLayers> sps_max_latency_pictures = {};

  // Helpers to compute frequently-used values. They do not verify that the
  // results are in-spec for the given profile or level.
  HevcSize GetCodedSize() const;
  HevcRect GetVisibleRect() const;
};

struct H265PPS {
  H265PPS();
  H265PPS(H265PPS&&) noexcept;

  enum {
    kMaxNumTileColumnWidth = 19,  // From VAAPI.
    kMaxNumTileRowHeight = 21,    // From VAAPI.
  };

  // Syntax elements.
  int pps_pic_parameter_set_id = 0;
  int pps_seq_parameter_set_id = 0;
  bool dependent_slice_segments_enabled_flag = false;
  bool output_flag_present_flag = false;
  int num_extra_slice_header_bits = 0;
  bool sign_data_hiding_enabled_flag = false;
  bool cabac_init_present_flag = false;
  int num_ref_idx_l0_default_active_minus1 = 0;
  int num_ref_idx_l1_default_active_minus1 = 0;
  int init_qp_minus26 = 0;
  bool constrained_intra_pred_flag = false;
  bool transform_skip_enabled_flag = false;
  bool cu_qp_delta_enabled_flag = false;
  int diff_cu_qp_delta_depth = 0;
  int pps_cb_qp_offset = 0;
  int pps_cr_qp_offset = 0;
  bool pps_slice_chroma_qp_offsets_present_flag = false;
  bool weighted_pred_flag = false;
  bool weighted_bipred_flag = false;
  bool transquant_bypass_enabled_flag = false;
  bool tiles_enabled_flag = false;
  bool entropy_coding_sync_enabled_flag = false;
  int num_tile_columns_minus1 = 0;
  int num_tile_rows_minus1 = 0;
  bool uniform_spacing_flag = false;
  CheckedArray<int, kMaxNumTileColumnWidth> column_width_minus1 = {};
  CheckedArray<int, kMaxNumTileRowHeight> row_height_minus1 = {};
  bool loop_filter_across_tiles_enabled_flag = false;
  bool pps_loop_filter_across_slices_enabled_flag = false;
  bool deblocking_filter_control_present_flag = false;
  bool deblocking_filter_override_enabled_flag = false;
  bool pps_deblocking_filter_disabled_flag = false;
  int pps_beta_offset_div2 = 0;
  int pps_tc_offset_div2 = 0;
  bool pps_scaling_list_data_present_flag = false;
  H265ScalingListData scaling_list_data;
  bool lists_modification_present_flag = false;
  int log2_parallel_merge_level_minus2 = 0;
  bool slice_segment_header_extension_present_flag = false;

  // Extension extra elements.
  bool pps_extension_present_flag = false;
  bool pps_range_extension_flag = false;
  bool pps_multilayer_extension_flag = false;
  bool pps_3d_extension_flag = false;
  bool pps_scc_extension_flag = false;
  int log2_max_transform_skip_block_size_minus2 = 0;
  bool cross_component_prediction_enabled_flag = false;
  bool chroma_qp_offset_list_enabled_flag = false;
  int diff_cu_chroma_qp_offset_depth = 0;
  int chroma_qp_offset_list_len_minus1 = 0;
  CheckedArray<int, 6> cb_qp_offset_list = {};
  CheckedArray<int, 6> cr_qp_offset_list = {};
  int log2_sao_offset_scale_luma = 0;
  int log2_sao_offset_scale_chroma = 0;

  // Calculated fields.
  int qp_bd_offset_y = 0;
};

struct H265RefPicListsModifications {
  // Syntax elements.
  bool ref_pic_list_modification_flag_l0 = false;
  CheckedArray<int, kMaxRefIdxActive> list_entry_l0 = {};
  bool ref_pic_list_modification_flag_l1 = false;
  CheckedArray<int, kMaxRefIdxActive> list_entry_l1 = {};
};

struct H265PredWeightTable {
  H265PredWeightTable();

  // Syntax elements.
  int luma_log2_weight_denom = 0;
  int delta_chroma_log2_weight_denom = 0;
  int chroma_log2_weight_denom = 0;
  CheckedArray<int, kMaxRefIdxActive> delta_luma_weight_l0 = {};
  CheckedArray<int, kMaxRefIdxActive> luma_offset_l0 = {};
  CheckedArray<CheckedArray<int, 2>, kMaxRefIdxActive> delta_chroma_weight_l0 = {};
  CheckedArray<CheckedArray<int, 2>, kMaxRefIdxActive> delta_chroma_offset_l0 = {};
  CheckedArray<int, kMaxRefIdxActive> delta_luma_weight_l1 = {};
  CheckedArray<int, kMaxRefIdxActive> luma_offset_l1 = {};
  CheckedArray<CheckedArray<int, 2>, kMaxRefIdxActive> delta_chroma_weight_l1 = {};
  CheckedArray<CheckedArray<int, 2>, kMaxRefIdxActive> delta_chroma_offset_l1 = {};
};

struct H265SliceHeader {
  H265SliceHeader();

  enum {
    kSliceTypeB = 0,  // Table 7-7
    kSliceTypeP = 1,  // Table 7-7
    kSliceTypeI = 2,  // Table 7-7
  };

  int nal_unit_type = 0;                                 // from NAL header
  const uint8_t* nalu_data = nullptr;  // from NAL header
  size_t nalu_size = 0;                                  // from NAL header
  int temporal_id = 0;  // calculated from NAL header
  size_t header_size =
      0;  // calculated, not including emulation prevention bytes
  size_t header_emulation_prevention_bytes = 0;

  // Calculated, but needs to be preserved when we copy slice dependent data
  // so put it at the front.
  bool irap_pic = false;

  // Syntax elements.
  bool first_slice_segment_in_pic_flag = false;
  bool no_output_of_prior_pics_flag = false;
  int slice_pic_parameter_set_id = 0;
  bool dependent_slice_segment_flag = false;
  int slice_segment_address = 0;
  int nuh_layer_id = 0;
  // Do not move any of the above fields below or vice-versa, everything after
  // this is copied as a block.
  int slice_type = 0;
  bool pic_output_flag = false;
  int colour_plane_id = 0;
  int slice_pic_order_cnt_lsb = 0;
  bool short_term_ref_pic_set_sps_flag = false;
  H265StRefPicSet st_ref_pic_set;
  // Do not change the order of the following fields up through
  // slice_sao_luma_flag. They are compared as a block.
  int short_term_ref_pic_set_idx = 0;
  int num_long_term_sps = 0;
  int num_long_term_pics = 0;
  CheckedArray<int, kMaxLongTermRefPicSets> poc_lsb_lt = {};
  CheckedArray<bool, kMaxLongTermRefPicSets> used_by_curr_pic_lt = {};
  CheckedArray<bool, kMaxLongTermRefPicSets> delta_poc_msb_present_flag = {};
  CheckedArray<int, kMaxLongTermRefPicSets> delta_poc_msb_cycle_lt = {};
  bool slice_temporal_mvp_enabled_flag = false;
  bool slice_sao_luma_flag = false;
  bool slice_sao_chroma_flag = false;
  bool num_ref_idx_active_override_flag = false;
  int num_ref_idx_l0_active_minus1 = 0;
  int num_ref_idx_l1_active_minus1 = 0;
  H265RefPicListsModifications ref_pic_lists_modification;
  bool mvd_l1_zero_flag = false;
  bool cabac_init_flag = false;
  bool collocated_from_l0_flag = false;
  int collocated_ref_idx = 0;
  H265PredWeightTable pred_weight_table;
  int five_minus_max_num_merge_cand = 0;
  int slice_qp_delta = 0;
  int slice_cb_qp_offset = 0;
  int slice_cr_qp_offset = 0;
  bool slice_deblocking_filter_disabled_flag = false;
  int slice_beta_offset_div2 = 0;
  int slice_tc_offset_div2 = 0;
  bool slice_loop_filter_across_slices_enabled_flag = false;

  // Calculated.
  int curr_rps_idx = 0;
  int num_pic_total_curr = 0;
  // Number of bits st_ref_pic_set takes after removing emulation prevention
  // bytes.
  int st_rps_bits = 0;
  // Number of bits lt_ref_pic_set takes after removing emulation prevention
  // bytes.
  int lt_rps_bits = 0;

  bool IsISlice() const;
  bool IsPSlice() const;
  bool IsBSlice() const;

  const H265StRefPicSet& GetStRefPicSet(const H265SPS* sps) const {
    if (curr_rps_idx == sps->num_short_term_ref_pic_sets)
      return st_ref_pic_set;

    return sps->st_ref_pic_set[curr_rps_idx];
  }
};

class H265Parser : public H265NaluParser {
 public:
  H265Parser();

  H265Parser(const H265Parser&) = delete;
  H265Parser& operator=(const H265Parser&) = delete;

  ~H265Parser() override;

  // NALU-specific parsing functions.
  // These should be called after AdvanceToNextNALU().

  // VPSes, SPSes and PPSes are owned by the parser class and the memory for
  // their structures is managed here, not by the caller, as they are
  // reused across NALUs.
  //
  // Parse an VPS/SPS/PPS NALU and save their data in the parser, returning id
  // of the parsed structure in |*pps_id|/|*sps_id|/|*vps_id|. To get a pointer
  // to a given VPS/SPS/PPS structure, use GetVPS()/GetSPS()/GetPPS(), passing
  // the returned |*vps_id|/|*sps_id|/|*pps_id| as parameter.
  Result ParseSPS(int* sps_id);
  Result ParsePPS(const H265NALU& nalu, int* pps_id);

  // Return a pointer to VPS/SPS/PPS with given |*vps_id|/|sps_id|/|pps_id| or
  // null if not present.
  const H265SPS* GetSPS(int sps_id) const;
  const H265PPS* GetPPS(int pps_id) const;

  // Slice headers are not used across NALUs by the parser and can be discarded
  // after current NALU, so the parser does not store them, nor does it manage
  // their memory. The caller has to provide and manage it instead.

  // Parse a slice header, returning it in |*shdr|. |*nalu| must be set to
  // the NALU returned from AdvanceToNextNALU() and corresponding to |*shdr|.
  // |prior_shdr| should be the last parsed header in decoding order for
  // handling dependent slice segments. If |prior_shdr| is null and this is a
  // dependent slice segment, an error will be returned.
  Result ParseSliceHeader(const H265NALU& nalu,
                          H265SliceHeader* shdr,
                          H265SliceHeader* prior_shdr);

 private:
  Result ParseProfileTierLevel(bool profile_present,
                               int max_num_sub_layers_minus1,
                               H265ProfileTierLevel* profile_tier_level);
  Result ParseScalingListData(H265ScalingListData* scaling_list_data);
  Result ParseStRefPicSet(int st_rps_idx,
                          const H265SPS& sps,
                          H265StRefPicSet* st_ref_pic_set,
                          bool is_slice_hdr = false);
  Result ParseVuiParameters(const H265SPS& sps, H265VUIParameters* vui);
  Result ParseAndIgnoreHrdParameters(bool common_inf_present_flag,
                                     int max_num_sub_layers_minus1);
  Result ParseAndIgnoreSubLayerHrdParameters(
      int cpb_cnt,
      bool sub_pic_hrd_params_present_flag);
  Result ParseRefPicListsModifications(const H265SliceHeader& shdr,
                                       H265RefPicListsModifications* rpl_mod);
  Result ParsePredWeightTable(const H265SPS& sps,
                              const H265SliceHeader& shdr,
                              H265PredWeightTable* pred_weight_table);

  // VPSes, PPSes and SPSes stored for future reference.
  std::map<int, std::unique_ptr<H265SPS>> active_sps_;
  std::map<int, std::unique_ptr<H265PPS>> active_pps_;
};

}  // namespace media

#endif  // OMNI_HEVC_H265_PARSER_H_
