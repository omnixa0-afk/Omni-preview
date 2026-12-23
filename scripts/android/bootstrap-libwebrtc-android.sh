#!/bin/bash
# The libwebrtc checkout for Android at the revision pinned in scripts/bootstrap-libwebrtc.ps1. Linux only.
set -euo pipefail
# WEBRTC_SRC and DEPOT_TOOLS as in build-libwebrtc-android.sh. The checkout and one build take about 25 GB.
WEBRTC_SRC=${WEBRTC_SRC:-/opt/omni/webrtc/src}
DEPOT_TOOLS=${DEPOT_TOOLS:-/opt/omni/depot_tools}
here=$(cd "$(dirname "$0")" && pwd)
revision=$(sed -nE 's/.*\$Revision = "([0-9a-f]{40})".*/\1/p' "$here/../bootstrap-libwebrtc.ps1")
[[ -n $revision ]] || { echo "Pinned revision not found in bootstrap-libwebrtc.ps1" >&2; exit 1; }

[[ -d $DEPOT_TOOLS ]] || git clone --depth 1 https://chromium.googlesource.com/chromium/tools/depot_tools.git "$DEPOT_TOOLS"
export PATH=$DEPOT_TOOLS:$PATH
"$DEPOT_TOOLS/ensure_bootstrap"
root=$(dirname "$WEBRTC_SRC")
mkdir -p "$root"
cd "$root"
cat > .gclient <<G
solutions = [{"name": "src", "url": "https://webrtc.googlesource.com/src.git", "deps_file": "DEPS", "managed": False, "custom_deps": {}}]
target_os = ["android", "unix"]
G
gclient sync --nohooks --no-history --revision "src@$revision"
gclient runhooks
echo "libwebrtc $revision is at $WEBRTC_SRC"
