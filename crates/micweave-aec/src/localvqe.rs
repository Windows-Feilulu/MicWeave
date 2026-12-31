//! LocalVQE (GGML) engine adapter over a stable C ABI.
//!
//! The C++ bridge (`third_party/localvqe/shim/mw_localvqe_shim.cc`, see its README) wraps the
//! GGML inference graph behind three functions:
//!
//! ```c
//! void*   mw_lvqe_create(const char* model_path, int use_gpu, int sample_rate);
//! int     mw_lvqe_process(void* handle, const float* mic, const float* far_end,
//!                         float* out, int n);
//! void    mw_lvqe_reset(void* handle);
//! void    mw_lvqe_destroy(void* handle);
//! ```
//!
//! The library is loaded dynamically at runtime (`micweave_localvqe.dll` / `.so` / `.dylib`),
//! so MicWeave runs without it: the default engine is the built-in PFDAF, and LocalVQE is only
//! loaded when `aec.model_path` points at a model.
//! Set `MICWEAVE_LOCALVQE_LIB` to override the library path.

use crate::engine::{AecEngine, Backend};
use micweave_core::{Error, Result, AEC_HOP, AEC_SAMPLE_RATE};
use std::ffi::{c_char, c_void, CString};
use std::path::{Path, PathBuf};

type CreateFn = unsafe extern "C" fn(*const c_char, i32, i32) -> *mut c_void;
type ProcessFn = unsafe extern "C" fn(*mut c_void, *const f32, *const f32, *mut f32, i32) -> i32;
type ResetFn = unsafe extern "C" fn(*mut c_void) -> i32;
type DestroyFn = unsafe extern "C" fn(*mut c_void);

pub const BRIDGE_VERSION: i32 = 1;
pub const LIB_ENV: &str = "MICWEAVE_LOCALVQE_LIB";

fn library_file_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "micweave_localvqe.dll"
    } else if cfg!(target_os = "macos") {
        "libmicweave_localvqe.dylib"
    } else {
        "libmicweave_localvqe.so"
    }
}

/// Ordered list of candidate paths for the bridge library.
pub fn library_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(explicit) = std::env::var(LIB_ENV) {
        if !explicit.trim().is_empty() {
            candidates.push(PathBuf::from(explicit));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(library_file_name()));
            candidates.push(dir.join("lib").join(library_file_name()));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(library_file_name()));
        candidates.push(
            cwd.join("third_party/localvqe/build")
                .join(library_file_name()),
        );
    }
    candidates
}

/// Check whether the bridge library is present and return the path that would be loaded.
pub fn probe_library() -> Result<PathBuf> {
    library_candidates()
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| {
            Error::Aec(format!(
                "LocalVQE bridge library '{}' not found (set {LIB_ENV} or build third_party/localvqe)",
                library_file_name()
            ))
        })
}

pub struct LocalVqeEngine {
    _lib: libloading::Library,
    handle: *mut c_void,
    process_fn: ProcessFn,
    reset_fn: Option<ResetFn>,
    destroy_fn: DestroyFn,
    model_path: PathBuf,
    backend: Backend,
    hop: usize,
    bypassed: bool,
}

// The handle is owned exclusively by this engine; libloading symbols are function pointers.
unsafe impl Send for LocalVqeEngine {}

impl LocalVqeEngine {
    /// Load the bridge library and initialize a LocalVQE session for `model_path`.
    pub fn load(model_path: &Path, backend: Backend) -> Result<Self> {
        if !matches!(backend, Backend::LocalVqeCpu | Backend::LocalVqeCuda) {
            return Err(Error::Aec(
                "LocalVqeEngine requires a LocalVQE backend".into(),
            ));
        }
        if !model_path.exists() {
            return Err(Error::Aec(format!(
                "LocalVQE model path '{}' does not exist",
                model_path.display()
            )));
        }
        let lib_path = probe_library()?;
        let lib = unsafe {
            libloading::Library::new(&lib_path).map_err(|e| {
                Error::Aec(format!(
                    "failed to load LocalVQE bridge {}: {e}",
                    lib_path.display()
                ))
            })?
        };
        let (create_fn, process_fn, reset_fn, destroy_fn) = unsafe {
            let create: libloading::Symbol<CreateFn> = lib
                .get(b"mw_lvqe_create")
                .map_err(|e| Error::Aec(format!("missing mw_lvqe_create: {e}")))?;
            let process: libloading::Symbol<ProcessFn> = lib
                .get(b"mw_lvqe_process")
                .map_err(|e| Error::Aec(format!("missing mw_lvqe_process: {e}")))?;
            let reset: Option<libloading::Symbol<ResetFn>> = lib.get(b"mw_lvqe_reset").ok();
            let destroy: libloading::Symbol<DestroyFn> = lib
                .get(b"mw_lvqe_destroy")
                .map_err(|e| Error::Aec(format!("missing mw_lvqe_destroy: {e}")))?;
            (
                *create.into_raw(),
                *process.into_raw(),
                reset.map(|s| *s.into_raw()),
                *destroy.into_raw(),
            )
        };
        // Copy model path into a NUL-terminated C string for the create call.
        let path_str = model_path
            .to_str()
            .ok_or_else(|| Error::Aec("LocalVQE model path contains invalid UTF-8".into()))?;
        let c_path = CString::new(path_str)
            .map_err(|_| Error::Aec("LocalVQE model path contains NUL".into()))?;
        let use_gpu = if backend == Backend::LocalVqeCuda {
            1
        } else {
            0
        };
        let handle = unsafe { create_fn(c_path.as_ptr(), use_gpu, AEC_SAMPLE_RATE as i32) };
        if handle.is_null() {
            return Err(Error::Aec(
                "mw_lvqe_create returned NULL (model incompatible or CUDA unavailable)".into(),
            ));
        }
        Ok(Self {
            _lib: lib,
            handle,
            process_fn,
            reset_fn,
            destroy_fn,
            model_path: model_path.to_path_buf(),
            backend,
            hop: AEC_HOP,
            bypassed: false,
        })
    }

    pub fn model_path(&self) -> &Path {
        &self.model_path
    }
}

impl AecEngine for LocalVqeEngine {
    fn name(&self) -> &str {
        "localvqe"
    }

    fn backend(&self) -> Backend {
        self.backend
    }

    fn sample_rate(&self) -> u32 {
        AEC_SAMPLE_RATE
    }

    fn hop_size(&self) -> usize {
        self.hop
    }

    fn latency_samples(&self) -> usize {
        AEC_HOP
    }

    fn process_into(&mut self, mic: &[f32], far_end: &[f32], out: &mut [f32]) -> Result<()> {
        if mic.len() != self.hop || far_end.len() != self.hop || out.len() != self.hop {
            return Err(Error::Aec(format!(
                "localvqe expects {}-sample hops (mic {}, far {}, out {})",
                self.hop,
                mic.len(),
                far_end.len(),
                out.len()
            )));
        }
        if self.bypassed {
            out.copy_from_slice(mic);
            return Ok(());
        }
        let status = unsafe {
            (self.process_fn)(
                self.handle,
                mic.as_ptr(),
                far_end.as_ptr(),
                out.as_mut_ptr(),
                self.hop as i32,
            )
        };
        if status != 0 {
            return Err(Error::Aec(format!(
                "mw_lvqe_process failed with status {status}"
            )));
        }
        Ok(())
    }

    fn reset(&mut self) {
        if let Some(reset) = self.reset_fn {
            unsafe {
                let _ = reset(self.handle);
            }
        }
    }

    fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    fn set_bypass(&mut self, bypassed: bool) {
        self.bypassed = bypassed;
    }
}

impl Drop for LocalVqeEngine {
    fn drop(&mut self) {
        unsafe {
            (self.destroy_fn)(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_reports_missing_library_with_clear_message() {
        // Only meaningful when no bridge library happens to be installed.
        let candidates = library_candidates();
        assert!(!candidates.is_empty());
        if !candidates.iter().any(|p| p.is_file()) {
            let err = probe_library().unwrap_err().to_string();
            assert!(err.contains("LocalVQE bridge library"), "{err}");
        }
    }

    #[test]
    fn load_requires_existing_model_path() {
        let err = LocalVqeEngine::load(Path::new("does/not/exist"), Backend::LocalVqeCpu)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("does not exist"), "{err}");
    }
}
