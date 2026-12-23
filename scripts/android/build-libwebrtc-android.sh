#!/bin/bash
# libwebrtc for Android, the same flags as scripts/build-libwebrtc.ps1 for Windows, one out dir per ABI.
set -e
# Run inside Linux (WSL2 on Windows): WebRTC builds for Android only on Linux.
# WEBRTC_SRC: the src checkout at the pinned revision (bootstrap-libwebrtc-android.sh); DEPOT_TOOLS: depot_tools.
# CPUS: which builds, "arm64 x64" by default (x64 is the emulator).
WEBRTC_SRC=${WEBRTC_SRC:-/opt/omni/webrtc/src}
DEPOT_TOOLS=${DEPOT_TOOLS:-/opt/omni/depot_tools}
export PATH=$DEPOT_TOOLS:$PATH
$DEPOT_TOOLS/ensure_bootstrap
cd "$WEBRTC_SRC"
for cpu in ${CPUS:-arm64 x64}; do
  out=out/omni-android-$cpu
  mkdir -p $out
  cat > $out/args.gn <<A
target_os = "android"
target_cpu = "$cpu"
is_debug = false
is_clang = true
is_component_build = false
rtc_include_tests = false
rtc_build_examples = false
rtc_build_tools = false
treat_warnings_as_errors = false
proprietary_codecs = false
rtc_use_h264 = false
rtc_use_h265 = true
symbol_level = 0
android64_ndk_api_level = 29
android_static_analysis = "off"
A
  gn gen $out
  nice ninja -C $out webrtc api/video_codecs:builtin_video_encoder_factory api/video_codecs:builtin_video_decoder_factory api:field_trials api:time_controller rtc_base:rtc_base_tests_utils test/time_controller:time_controller test/time_controller:time_controller_impl
  ls -la $out/obj/libwebrtc.a
done
echo BUILD-DONE
