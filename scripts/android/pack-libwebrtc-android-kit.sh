#!/bin/bash
# The Android libwebrtc kit: the headers the native module includes (generated ones too) and both GN
# outputs' obj trees (static lib, single objects, the custom libc++ objects).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# The kit key names one exact build: a hash of the pinned revision and of the scripts that decide the build
# and the kit. `--key` prints it.
kit_key() {
  {
    sed -nE 's/.*\$Revision = "([0-9a-f]{40})".*/\1/p' "$here/../bootstrap-libwebrtc.ps1"
    # Line endings depend on the checkout, not on the build.
    for name in bootstrap-libwebrtc-android.sh build-libwebrtc-android.sh pack-libwebrtc-android-kit.sh; do
      tr -d '\r' < "$here/$name"
    done
  } | sha256sum | cut -c1-16
}
if [ "${1:-}" = --key ]; then kit_key; exit; fi
# WEBRTC_SRC and CPUS as in build-libwebrtc-android.sh; KIT_DIR: where the archive goes.
WEBRTC_SRC=${WEBRTC_SRC:-/opt/omni/webrtc/src}
KIT_DIR=${KIT_DIR:-$PWD/kit}
KEY=$(kit_key)
cd "$WEBRTC_SRC"
list=$(mktemp)
{
  for d in api audio call common_audio common_video logging media modules p2p pc rtc_base sdk/android/native_api system_wrappers test/time_controller video experiments; do
    [ -d "$d" ] && find "$d" \( -name '*.h' -o -name '*.inc' \) -print
  done
  for d in buildtools/third_party/libc++ third_party/libc++/src/include third_party/abseil-cpp third_party/perfetto/include third_party/libyuv/include third_party/protobuf/src third_party/opus/src/include; do
    find "$d" \( -name '*.h' -o -name '*.inc' -o -name '__*' -o ! -name '*.*' \) -type f -print
  done
  echo BUILD.gn
  echo third_party/perfetto/BUILD.gn
  # The license texts scripts/generate-third-party-notices.ps1 puts into the app.
  python3 - "$here/../notices/native-components.json" <<'P'
import json, sys
for entry in json.load(open(sys.argv[1], encoding='utf-8-sig'))['components']:
    if entry.get('platform', 'android') == 'android':
        print(*entry['licenseFiles'], sep='\n')
P
  for cpu in ${CPUS:-arm64 x64}; do
    echo out/omni-android-$cpu/args.gn
    find out/omni-android-$cpu/gen -name '*.h' -print
    find out/omni-android-$cpu/obj \( -name '*.a' -o -name '*.o' \) -print
  done
} | sort -u > $list
wc -l < $list
mkdir -p "$KIT_DIR"
echo "$KEY" > "$KIT_DIR/kit-key.txt"
tar -czf "$KIT_DIR/libwebrtc-android-kit.tar.gz" -C "$KIT_DIR" kit-key.txt -C "$WEBRTC_SRC" -T $list
rm "$KIT_DIR/kit-key.txt"
ls -la "$KIT_DIR"/
sha256sum "$KIT_DIR/libwebrtc-android-kit.tar.gz"
echo PACK-DONE
