# 构建 JNI 桥。Rust 侧（micweave-ffi）由 cargo-ndk 输出到 src/main/jniLibs/<abi>/libmicweave_ffi.so。
cmake_minimum_required(VERSION 3.22)
project(micweavejni CXX)

add_library(micweavejni SHARED micweave_jni.cpp)

set(RUST_LIB_DIR "${CMAKE_CURRENT_SOURCE_DIR}/../jniLibs/${ANDROID_ABI}")

add_library(micweave_ffi SHARED IMPORTED)
set_target_properties(
    micweave_ffi
    PROPERTIES
    IMPORTED_LOCATION "${RUST_LIB_DIR}/libmicweave_ffi.so"
)

target_link_libraries(micweavejni micweave_ffi log)
target_compile_features(micweavejni PRIVATE cxx_std_17)
