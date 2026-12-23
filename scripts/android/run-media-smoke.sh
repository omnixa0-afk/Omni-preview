#!/bin/bash
# The media module's smoke suite on a phone or an emulator: the program built by build-android-media.ps1's
# CMake folder, run through adb. Groups as in OMNI_SMOKE_ONLY, one run each.
# Example: scripts/android/run-media-smoke.sh x86_64 clock codecs call_skeleton
set -e
ABI=${1:?abi}; shift
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
BUILD=$ROOT/native/omni-webrtc-media/build/android-$ABI
ADB=${ADB:-adb}
export MSYS_NO_PATHCONV=1
cmake --build "$(cygpath -m "$BUILD" 2>/dev/null || echo "$BUILD")" --target omni_webrtc_media omni_webrtc_media_smoke | tail -1
for file in libomni_webrtc_media.so omni_webrtc_media_smoke; do
  "$ADB" push "$(cygpath -w "$BUILD/$file" 2>/dev/null || echo "$BUILD/$file")" /data/local/tmp/ > /dev/null 2>&1
done
failed=0
for group in "${@:-clock}"; do
  "$ADB" shell "cd /data/local/tmp; chmod 755 omni_webrtc_media_smoke; LD_LIBRARY_PATH=. OMNI_SMOKE_ONLY=$group \
    timeout ${LIMIT:-300} ./omni_webrtc_media_smoke > smoke-$group.log 2>&1; code=\$?; \
    echo \"== \$code $group\"; [ \$code = 0 ] || tail -n ${LINES_OUT:-12} smoke-$group.log; exit \$code" || failed=1
done
exit $failed
