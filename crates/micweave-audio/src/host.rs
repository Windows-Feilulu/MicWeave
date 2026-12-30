//! Dedicated CPAL host thread.
//!
//! CPAL's WASAPI backend caches a process-global `IMMDeviceEnumerator` that is created by the
//! first thread touching the host. COM objects are apartment-bound: once that thread exits
//! (a test harness thread, a short-lived worker) the cached pointer is no longer valid and any
//! later enumeration crashes the process with an access violation.
//!
//! Every CPAL call is therefore funnelled through a single long-lived thread that owns the COM
//! apartment and the enumerator for the whole process lifetime.

use micweave_core::{Error, Result};
use std::sync::mpsc::{channel, Sender};
use std::sync::OnceLock;

type Job = Box<dyn FnOnce() + Send + 'static>;

struct HostThread {
    jobs: Sender<Job>,
}

static HOST: OnceLock<HostThread> = OnceLock::new();

fn host() -> &'static HostThread {
    HOST.get_or_init(|| {
        let (jobs, queue) = channel::<Job>();
        std::thread::Builder::new()
            .name("micweave-cpal-host".into())
            .spawn(move || {
                for job in queue {
                    job();
                }
            })
            .expect("spawn CPAL host thread");
        HostThread { jobs }
    })
}

/// Run `f` on the CPAL host thread and wait for its result.
///
/// `f` must not call [`run`] again (that would deadlock) — nested CPAL work has to happen
/// inside the same closure.
pub fn run<T, F>(f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = channel();
    host()
        .jobs
        .send(Box::new(move || {
            let _ = tx.send(f());
        }))
        .map_err(|_| Error::Device("CPAL host thread is not available".into()))?;
    rx.recv()
        .map_err(|_| Error::Device("CPAL host thread terminated unexpectedly".into()))
}
