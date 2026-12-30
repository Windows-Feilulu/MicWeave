# 构建 JNI 桥。Rust 侧（micweave-ffi）由 cargo-ndk 输出到 src/main/jniLibs/<abi>/libmicweave_ffi.so。
cmake_minimum_required(VERSION 3.22)
project(micweavejni CXX)

add_library(micweavejni SHARED micweave_jni.cpp)

set(RUST_LIB_DIR "${CMAKE_CURRENT_SOURCE_DIR}/../jniLibs/${ANDROID_ABI}")

# 必须用 -l 按文件名链接，不能把 .so 的绝对路径交给链接器：
# rustc 产出的 libmicweave_ffi.so 没有 SONAME，链接器会把构建机上的绝对路径
# （D:/Repositories/.../jniLibs/arm64-v8a/libmicweave_ffi.so）写进 DT_NEEDED，
# 真机上 dlopen 会按路径去找这个不存在的目录，抛出 UnsatisfiedLinkError 直接闪退
# （模拟器走 houdini 翻译，加载器宽松，所以之前没暴露）。
target_link_directories(micweavejni PRIVATE "${RUST_LIB_DIR}")
target_link_libraries(micweavejni -lmicweave_ffi log)
target_compile_features(micweavejni PRIVATE cxx_std_17)
