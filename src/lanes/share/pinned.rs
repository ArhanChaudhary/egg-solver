//! `Pool::run_pinned`: a pool's thread with its state and stack frames at fixed
//! offsets within a page.

use super::{Output, Pool, Worker};
use crate::metric::Metric;
use crate::solver::{Solver, Stats};
use std::sync::atomic::AtomicBool;

// Fixed placement of a share worker's state and stack frames within a 4 KiB
// page, for `solve`. Zen 5 holds a load behind an older in-flight store that
// matches it in address bits 11..0 in another page ("4K aliasing"). A
// thread's stack starts at a fixed page offset, so without this the offsets
// would be sums of the callers' frame sizes, and an edit of a caller could
// slow the search by several percent.

/// Page offset of the pinned `Worker`.
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
const WORKER_OFFSET: usize = 0x40;

/// Stack bytes added between the worker's page boundary and the frame that
/// calls the round loop. (Tuned, as the page offset of `Worker::rounds`'s
/// frame depends on it.)
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
const WORKER_DEPTH: usize = 384;

/// The `Worker` at byte `WORKER_OFFSET` of a page-aligned stack slot.
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
#[repr(C, align(4096))]
struct PinnedWorker<'w, 'a, const QTM: bool> {
    _pad: [std::mem::MaybeUninit<u8>; WORKER_OFFSET],
    worker: Worker<'w, 'a, QTM>,
}

/// Calls `f` from a frame about `WORKER_DEPTH` bytes deeper.
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
#[inline(never)]
fn deeper<R>(f: impl FnOnce() -> R) -> R {
    let pad = [std::mem::MaybeUninit::<u8>::uninit(); WORKER_DEPTH];
    std::hint::black_box(&pad);
    f()
}

impl Pool<'_> {
    /// `run` with the worker's state and stack frames at fixed offsets
    /// within a page (`PinnedWorker`, `WORKER_DEPTH`), as `solve` runs it.
    /// (Not in `run` itself, which `bench` uses: its stream loop ran slower
    /// with every pinned layout tried.)
    pub fn run_pinned(
        &self,
        solver: &Solver,
        nlanes: usize,
        stop: &AtomicBool,
        done: impl FnMut(usize, Option<Vec<u8>>, Stats, f64),
    ) {
        match solver.metric() {
            Metric::Htm => self.run_pinned_metric::<false>(solver, nlanes, stop, done),
            Metric::Qtm => self.run_pinned_metric::<true>(solver, nlanes, stop, done),
            // (Not pinned: that is for the other metrics' round loop.)
            Metric::Atm | Metric::Stm | Metric::Cw => {
                self.run(solver, nlanes, stop, done);
            }
        }
    }

    /// `run_pinned` in QTM if `QTM`, else in HTM.
    fn run_pinned_metric<const QTM: bool>(
        &self,
        solver: &Solver,
        nlanes: usize,
        stop: &AtomicBool,
        mut done: impl FnMut(usize, Option<Vec<u8>>, Stats, f64),
    ) {
        let id = self.next_thread();
        let worker = Worker::<QTM>::new(self, solver, nlanes, id, Output::One(&mut done));
        // The worker in a page-aligned slot of this frame (realigned to a
        // page), its loops' frames `WORKER_DEPTH` deeper.
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        let counts = {
            let mut slot = PinnedWorker {
                _pad: [std::mem::MaybeUninit::uninit(); WORKER_OFFSET],
                worker,
            };
            let worker = &mut std::hint::black_box(&mut slot).worker;
            deeper(|| {
                worker.run(stop);
                worker.counts
            })
        };
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        let counts = {
            let mut worker = worker;
            worker.run(stop);
            worker.counts
        };
        self.add_counts(&counts);
    }
}
