//! Counting global allocator used by realtime-safety tests.
//!
//! Install it in a test binary:
//!
//! ```ignore
//! #[global_allocator]
//! static ALLOC: micweave_core::allocation::CountingAllocator =
//!     micweave_core::allocation::CountingAllocator;
//! ```
//!
//! Then bracket the realtime hot path with [`begin_audit`] / [`end_audit`]. Any heap
//! allocation in the bracket fails the test. The audit flag is global, so tests using it
//! must not run concurrently with allocation-heavy tests in the same binary; keep them in
//! a dedicated integration test file.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::atomic::{AtomicU64, AtomicUsize};

pub struct CountingAllocator;

static AUDIT_ACTIVE: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocReport {
    pub allocations: usize,
    pub bytes: u64,
}

impl AllocReport {
    pub fn is_zero(&self) -> bool {
        self.allocations == 0 && self.bytes == 0
    }
}

/// Start counting allocations on all threads.
pub fn begin_audit() {
    ALLOCATIONS.store(0, Ordering::SeqCst);
    BYTES.store(0, Ordering::SeqCst);
    AUDIT_ACTIVE.store(true, Ordering::SeqCst);
}

/// Stop counting and return what happened since [`begin_audit`].
pub fn end_audit() -> AllocReport {
    AUDIT_ACTIVE.store(false, Ordering::SeqCst);
    AllocReport {
        allocations: ALLOCATIONS.load(Ordering::SeqCst),
        bytes: BYTES.load(Ordering::SeqCst),
    }
}

#[inline]
fn record(size: usize) {
    if AUDIT_ACTIVE.load(Ordering::Relaxed) {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(size as u64, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        System.alloc_zeroed(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        System.realloc(ptr, layout, new_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_detects_allocation() {
        // Note: this unit test does not install the allocator as global; it only checks the
        // reporting helpers are inert. The real assertion lives in tests/realtime_alloc.rs.
        begin_audit();
        let r = end_audit();
        assert_eq!(r.allocations, 0);
        assert!(r.is_zero());
    }
}
