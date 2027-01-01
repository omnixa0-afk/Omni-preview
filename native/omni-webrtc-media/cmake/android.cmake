# The module for a phone: libomni_webrtc_media.so against the Android kit of libwebrtc.
#
# The kit is built by Chromium's clang with its own libc++, no exceptions and no RTTI; this target takes the
# same flags and the same libc++, both inside the .so, and exports the C ABI only. The NDK gives the compiler,
# the system libraries and the compiler's runtime.

if(NOT OMNI_WEBRTC_MEDIA_WEBRTC_SRC OR NOT EXISTS "${OMNI_WEBRTC_MEDIA_WEBRTC_OUT}/obj/libwebrtc.a")
    message(FATAL_ERROR "OMNI_WEBRTC_MEDIA_WEBRTC_SRC and OMNI_WEBRTC_MEDIA_WEBRTC_OUT must point to the Android kit of libwebrtc")
endif()
if(NOT ANDROID_STL STREQUAL "none")
    message(FATAL_ERROR "Configure with -DANDROID_STL=none: the C++ library comes with libwebrtc")
endif()

set(_src "${OMNI_WEBRTC_MEDIA_WEBRTC_SRC}")
set(_out "${OMNI_WEBRTC_MEDIA_WEBRTC_OUT}")

add_library(omni_webrtc_media SHARED
    src/omni_webrtc_media.cpp
    src/omni_webrtc_media_googcc_diagnostics.cpp
)
target_include_directories(omni_webrtc_media PUBLIC include)
# dav1d's API: the library is in libwebrtc.a (third_party/dav1d/README.md).
target_include_directories(omni_webrtc_media SYSTEM PRIVATE third_party/dav1d/include)

add_library(omni_webrtc_media_flags INTERFACE)
target_compile_definitions(omni_webrtc_media_flags INTERFACE
    OMNI_WEBRTC_MEDIA_WITH_LIBWEBRTC
    _LIBCPP_HARDENING_MODE=_LIBCPP_HARDENING_MODE_EXTENSIVE
    _LIBCPP_DISABLE_VISIBILITY_ANNOTATIONS
    _LIBCXXABI_DISABLE_VISIBILITY_ANNOTATIONS
    _LIBCPP_INSTRUMENTED_WITH_ASAN=0
    NDEBUG
    NVALGRIND
    DYNAMIC_ANNOTATIONS_ENABLED=0
    WEBRTC_ENABLE_PROTOBUF=1
    WEBRTC_STRICT_FIELD_TRIALS=0
    WEBRTC_INCLUDE_INTERNAL_AUDIO_DEVICE
    RTC_ENABLE_VP9
    RTC_ENABLE_H265
    RTC_DAV1D_IN_INTERNAL_DECODER_FACTORY
    WEBRTC_HAVE_SCTP
    WEBRTC_ENCODER_PSNR_STATS
    WEBRTC_DEPRECATE_PLAN_B
    WEBRTC_NON_STATIC_TRACE_EVENT_HANDLERS=0
    WEBRTC_POSIX
    WEBRTC_LINUX
    WEBRTC_ANDROID
    ABSL_ALLOCATOR_NOTHROW=1
    CHROMIUM
    HAVE_SYS_UIO_H
    LIBYUV_DISABLE_LSX
    LIBYUV_DISABLE_LASX
)
target_compile_options(omni_webrtc_media_flags INTERFACE
    -fno-exceptions -fno-rtti -fvisibility=hidden -fvisibility-inlines-hidden -nostdinc++
    -ffunction-sections -fdata-sections
)
if(ANDROID_ABI STREQUAL "arm64-v8a")
    target_compile_definitions(omni_webrtc_media_flags INTERFACE
        WEBRTC_ARCH_ARM64 WEBRTC_HAS_NEON __ARM_NEON__=1)
    # The shape of a vtable: must be libwebrtc's.
    target_compile_options(omni_webrtc_media_flags INTERFACE -fexperimental-relative-c++-abi-vtables)
elseif(ANDROID_ABI STREQUAL "x86_64")
    target_compile_definitions(omni_webrtc_media_flags INTERFACE
        WEBRTC_ENABLE_AVX2 LIBYUV_DISABLE_NEON LIBYUV_DISABLE_SVE LIBYUV_DISABLE_SME)
else()
    message(FATAL_ERROR "No libwebrtc kit for ${ANDROID_ABI}")
endif()
target_include_directories(omni_webrtc_media_flags SYSTEM INTERFACE
    "${_src}/buildtools/third_party/libc++"
    "${_src}/third_party/libc++/src/include"
    "${_src}/third_party/libc++abi/src/include"
    "${_src}"
    "${_out}/gen"
    "${_src}/third_party/abseil-cpp"
    "${_src}/third_party/perfetto/include"
    "${_out}/gen/third_party/perfetto/build_config"
    "${_out}/gen/third_party/perfetto"
    "${_src}/third_party/libyuv/include"
    "${_src}/third_party/protobuf/src"
    "${_src}/third_party/opus/src/include"
)

target_compile_definitions(omni_webrtc_media PRIVATE OMNI_WEBRTC_MEDIA_BUILDING_DLL)
target_compile_options(omni_webrtc_media PRIVATE
    -Wall -Wextra -Werror -Wno-unused-parameter -Wno-nullability-completeness -Wno-deprecated-declarations
    # libc++ asks for Clang 21; the NDK's is a snapshot of it.
    "-Wno-error=#warnings"
    "-ffile-prefix-map=${CMAKE_CURRENT_SOURCE_DIR}=omni-webrtc-media"
    "-ffile-prefix-map=${_src}=webrtc"
)

# What libwebrtc.a leaves out: the virtual clock the smokes run on, and the C++ library.
file(GLOB _kit_objects
    "${_out}/obj/buildtools/third_party/libc++/libc++/*.o"
    "${_out}/obj/buildtools/third_party/libc++abi/libc++abi/*.o"
    "${_out}/obj/test/time_controller/time_controller/simulated_time_controller.o"
    "${_out}/obj/test/time_controller/time_controller_impl/*.o"
    "${_out}/obj/api/time_controller/time_controller.o"
    "${_out}/obj/test/fake_video_codecs/*.o"
    "${_out}/obj/rtc_base/rtc_base_tests_utils/fake_clock.o"
)
target_link_libraries(omni_webrtc_media PRIVATE
    omni_webrtc_media_flags ${_kit_objects} "${_out}/obj/libwebrtc.a" aaudio mediandk android log dl)
target_link_options(omni_webrtc_media PRIVATE
    -nostdlib++ -Wl,--gc-sections -Wl,--no-undefined -Wl,-z,max-page-size=16384 -Wl,--exclude-libs,ALL
    "-Wl,--version-script=${CMAKE_CURRENT_SOURCE_DIR}/cmake/exports.map")
set_target_properties(omni_webrtc_media PROPERTIES LINK_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/cmake/exports.map")

# The smoke suite as a program for `adb shell`: scripts/android/run-media-smoke.sh.
add_executable(omni_webrtc_media_smoke EXCLUDE_FROM_ALL tests/omni_webrtc_media_smoke.cpp)
file(GLOB _cxx_objects
    "${_out}/obj/buildtools/third_party/libc++/libc++/*.o"
    "${_out}/obj/buildtools/third_party/libc++abi/libc++abi/*.o"
)
target_link_libraries(omni_webrtc_media_smoke PRIVATE
    omni_webrtc_media omni_webrtc_media_flags ${_cxx_objects} "${_out}/obj/libwebrtc.a" log dl)
target_link_options(omni_webrtc_media_smoke PRIVATE -nostdlib++ -Wl,--gc-sections)
