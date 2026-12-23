cmake_minimum_required(VERSION 3.22)
project(omni_jni LANGUAGES C)

add_library(omni_jni SHARED omni_jni.c)
target_compile_options(omni_jni PRIVATE -Wall -Wextra -Werror)

# jniLibs owns packaging. Link by name so even a Rust cdylib without SONAME
# gets a portable DT_NEEDED and isn't packaged a second time by Gradle.
if(NOT OMNI_NATIVE_SOURCE MATCHES "^(main|release)$")
    message(FATAL_ERROR "Choose the Rust library source set in the Android build type")
endif()
set(ffi_dir "${CMAKE_CURRENT_SOURCE_DIR}/../../${OMNI_NATIVE_SOURCE}/jniLibs/${ANDROID_ABI}")
target_link_directories(omni_jni PRIVATE "${ffi_dir}")
target_link_libraries(omni_jni PRIVATE omni_ffi android dl)
set_property(TARGET omni_jni APPEND PROPERTY LINK_DEPENDS "${ffi_dir}/libomni_ffi.so")
