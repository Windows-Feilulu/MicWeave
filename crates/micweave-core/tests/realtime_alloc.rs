//! Realtime-safety audit for the audio hot path.
//!
//! This binary installs [`CountingAllocator`] as the global allocator and brackets the
//! steady-state processing primitives with `begin_audit()` / `end_audit()`. Any heap
//! allocation inside the bracket fails the test, which is exactly the constraint described in
//! `docs/realtime-audio.md` (rules R2 and R5).
//!
//! The audit flag is process-global, so this file intentionally contains a single `#[test]`:
//! the test harness runs tests in parallel, and a second test allocating concurrently would
//! pollute the counters.

#[global_allocator]
static ALLOC: micweave_core::allocation::CountingAllocator =
    micweave_core::allocation::CountingAllocator;

use micweave_core::allocation::{begin_audit, end_audit};
use micweave_core::drift::DriftCompensator;
use micweave_core::resample::SincResampler;
use micweave_core::ringbuf::ring_buffer;

#[test]
fn steady_state_hot_path_does_not_allocate() {
    // Everything that needs heap memory is allocated *before* the audit starts.
    let (mut tx, mut rx) = ring_buffer::<f32>(4096);
    let mut pop_buf = vec![0.0f32; 480];

    let mut down = SincResampler::new(48_000, 16_000, 1);
    down.reserve_frames(2048);
    let mut up = SincResampler::new(16_000, 48_000, 1);
    up.reserve_frames(2048);

    let mut tone_48k = vec![0.0f32; 480];
    let mut mid_16k = vec![0.0f32; 2048];
    let mut out_48k = vec![0.0f32; 4096];

    let mut drift = DriftCompensator::new(48_000, 1, 960);
    let mut drift_out = vec![0.0f32; 2048];

    for (i, s) in tone_48k.iter_mut().enumerate() {
        *s = (i as f32 * 0.01).sin() * 0.2;
    }

    // Warm-up outside the audit: first pushes establish ring-buffer state and the resampler
    // history, both of which are sized at construction time.
    let _ = tx.push_slice(&tone_48k);
    let _ = rx.pop_slice(&mut pop_buf);
    let warm = down.process_into(&tone_48k, &mut mid_16k).unwrap();
    let _ = up.process_into(&mid_16k[..warm], &mut out_48k).unwrap();

    begin_audit();

    // 1. Lock-free SPSC transfer: 8 × 20 ms of mono audio at 48 kHz.
    let mut transferred = 0usize;
    for _ in 0..8 {
        transferred += tx.push_slice(&tone_48k);
        let _ = rx.pop_slice(&mut pop_buf);
    }

    // 2. Sample-rate conversion both ways, steady state with preallocated history.
    let mut produced = 0usize;
    for _ in 0..8 {
        let n16 = down.process_into(&tone_48k, &mut mid_16k).unwrap();
        produced += n16;
        let _ = up.process_into(&mid_16k[..n16], &mut out_48k).unwrap();
    }

    // 3. Clock-drift compensation driven by a synthetic fill level.
    for i in 0..8 {
        let fill = 960 + i * 4;
        let _ = drift.process_into(&tone_48k, fill, &mut drift_out).unwrap();
    }

    let report = end_audit();

    assert_eq!(
        report.allocations, 0,
        "audio hot path allocated {} times ({} bytes); see docs/realtime-audio.md",
        report.allocations, report.bytes
    );
    assert!(report.is_zero());
    assert!(transferred > 0, "ring buffer accepted no samples");
    assert!(produced > 0, "resampler produced no samples");
}
