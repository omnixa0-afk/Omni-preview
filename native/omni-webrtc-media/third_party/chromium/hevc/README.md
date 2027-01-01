# HEVC parser and frame decoder from Chromium

From Chromium `77b0a247545479423854cb23d112a8fc26866f80`, BSD (`../LICENSE`): `media/parsers/h265_parser`,
`h265_nalu_parser`, `h264_bit_reader`, `bit_reader_macros.h`; `media/gpu/h265_decoder`, `h265_dpb`.
Used by `src/omni_d3d11_hevc_decoder.h`; no operating system in here.

Changes:

- `hevc_shim.h` (ours) stands in for what the files used of `base/`, `ui/gfx/` and `media/base/`.
- `std::array` is `CheckedArray`: an index past the end, or a failed `CHECK`, does not end the process but fails the
  stream (`H265Decoder::Decode`). Chromium relies on its hardened standard library here.
- Left out: encryption, the alpha layer, SEI and HDR, VPS contents, colour space, everything but 4:2:0 of 8 bits.
- The reference picture sets are as long as the stream says, so a missing picture is a null in them.
- The start code search of `H264Parser` is in `h265_nalu_parser.cc`.
