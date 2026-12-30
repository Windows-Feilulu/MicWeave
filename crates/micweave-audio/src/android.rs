//! Android 音频后端（AAudio/oboe）的运行时接线。
//!
//! CPAL 的 Android 宿主基于 oboe：创建采集/播放流时它要通过 Java `AudioManager`
//! 查询参数，因此需要拿到 `JavaVM` 和 `android.content.Context`。这两个指针只能由
//! Kotlin 壳提供（`MainActivity` 传 `applicationContext`），我们把它交给
//! `ndk-context` 保存，CPAL 侧随后通过 `ndk_context::android_context()` 读取。
//!
//! 未调用 [`initialize`] 就创建流的话，oboe 会在 `android_context()` 上 panic，
//! 所以移动端壳必须在启动会话之前先初始化一次（见 `MainActivity.onCreate`）。

use micweave_core::{Error, Result};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

/// 上下文是否已经注入（进程内只需一次）。
static INITIALIZED: AtomicBool = AtomicBool::new(false);

/// 把指针交给 `ndk-context`。非 Android 平台（跑单元测试时）不做任何事。
#[cfg(target_os = "android")]
fn install(java_vm: *mut c_void, context_jobject: *mut c_void) {
    // 安全性：调用方保证两个指针来自有效的 JNI 调用，且 context 是全局引用。
    unsafe { ndk_context::initialize_android_context(java_vm, context_jobject) };
}

#[cfg(not(target_os = "android"))]
fn install(_java_vm: *mut c_void, _context_jobject: *mut c_void) {}

/// 注入 `JavaVM` 与 `Context`。
///
/// 传入的 `context_jobject` 必须是全局引用（JNI 的 `NewGlobalRef` 结果），并且生命周期
/// 覆盖整个进程——`ndk-context` 会一直持有它。重复调用是无害的空操作。
pub fn initialize(java_vm: *mut c_void, context_jobject: *mut c_void) -> Result<()> {
    if java_vm.is_null() || context_jobject.is_null() {
        return Err(Error::Device(
            "Android 音频上下文指针为空（JavaVM/Context 未正确传入）".into(),
        ));
    }
    if INITIALIZED.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    install(java_vm, context_jobject);
    tracing::debug!("android audio context initialized");
    Ok(())
}

/// 上下文是否已注入。壳层可以据此在 UI 上给出更明确的提示。
pub fn is_initialized() -> bool {
    INITIALIZED.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_pointers_are_rejected() {
        let err = initialize(std::ptr::null_mut(), std::ptr::null_mut()).unwrap_err();
        assert!(err.to_string().contains("Android"), "{err}");
        assert!(!is_initialized());
    }
}
