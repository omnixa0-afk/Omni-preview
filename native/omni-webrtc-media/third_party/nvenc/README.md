# NVENC API header

`nvEncodeAPI.h` — NVIDIA Video Codec SDK encode API, version 12.0, copied unchanged from FFmpeg's
[nv-codec-headers](https://github.com/FFmpeg/nv-codec-headers) (`include/ffnvcodec/nvEncodeAPI.h`,
tag `n12.0.16.1`). License: MIT, NVIDIA Corporation — the notice is at the top of the file.

The API version of the header sets the oldest driver NVENC works with. 12.0 is the oldest version that covers
H.264, HEVC and AV1 as Omni uses them; it needs driver 522 or later, and newer drivers still support it. Raise the
version only for a feature that needs it.

The header contains declarations only. The encoder is `nvEncodeAPI64.dll`, which is installed with the NVIDIA
driver and loaded at run time (`src/nvenc_session.h`).
