#!/usr/bin/env bash
# Linux or macOS. Requires the two rustup targets, NDK r29, make, Perl and a host C compiler.
# Usage: build-android-core.sh [--abi x86_64|arm64-v8a|all] [--release] [--jobs 4] [--api 29]
set -euo pipefail
abi=all
profile=debug
jobs=4
api=29
while (($#)); do
    case "$1" in
        --abi) abi=$2; shift 2 ;;
        --jobs) jobs=$2; shift 2 ;;
        --api) api=$2; shift 2 ;;
        --release) profile=release; shift ;;
        *) echo "Unknown argument: $1" >&2; exit 2 ;;
    esac
done
case "$abi" in
    all) abis=(x86_64 arm64-v8a) ;;
    x86_64|arm64-v8a) abis=("$abi") ;;
    *) echo "Unknown ABI: $abi" >&2; exit 2 ;;
esac
case "$(uname -s)" in
    Linux) host=linux-x86_64 ;;
    Darwin) host=darwin-x86_64 ;;
    *) echo "Use build-android-core.ps1 on Windows." >&2; exit 2 ;;
esac
[[ $jobs =~ ^[1-9][0-9]*$ && $api =~ ^[1-9][0-9]$ ]] && ((api >= 29 && jobs <= 64)) || {
    echo "Expected --api >= 29 and --jobs between 1 and 64." >&2
    exit 2
}
repo=$(cd "$(dirname "$0")/.." && pwd)
ndk=${ANDROID_NDK_HOME:-${ANDROID_HOME:?Set ANDROID_NDK_HOME or ANDROID_HOME}/ndk/29.0.14206865}
bin=$ndk/toolchains/llvm/prebuilt/$host/bin
[[ -x $bin/clang ]] || { echo "NDK clang not found in $bin" >&2; exit 1; }
cd "$repo/core-rust"
for name in "${abis[@]}"; do
    if [[ $name == arm64-v8a ]]; then triple=aarch64-linux-android; else triple=x86_64-linux-android; fi
    suffix=${triple//-/_}
    prefix=CARGO_TARGET_$(echo "$suffix" | tr '[:lower:]' '[:upper:]')
    target=--target=$triple$api
    args=(build --locked -p omni-ffi --target "$triple" -j "$jobs")
    if [[ $profile == release ]]; then
        args+=(--profile android)
        source_set=release
        cargo_dir=android
    else
        export CARGO_PROFILE_DEV_DEBUG=0
        source_set=main
        cargo_dir=debug
    fi
    env "CC_$suffix=$bin/clang" "CFLAGS_$suffix=$target" \
        "AR_$suffix=$bin/llvm-ar" "RANLIB_$suffix=$bin/llvm-ranlib" \
        "${prefix}_LINKER=$bin/clang" \
        "${prefix}_RUSTFLAGS=-C link-arg=$target -C link-arg=-Wl,-soname,libomni_ffi.so -C link-arg=-Wl,-z,max-page-size=16384" \
        cargo "${args[@]}"
    output=$repo/android-app/app/src/$source_set/jniLibs/$name
    mkdir -p "$output"
    "$bin/llvm-strip" --strip-unneeded -o "$output/libomni_ffi.so" \
        "${CARGO_TARGET_DIR:-target}/$triple/$cargo_dir/libomni_ffi.so"
    echo "Built $output/libomni_ffi.so ($profile)"
done
