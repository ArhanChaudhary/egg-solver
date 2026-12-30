//! The locks of the share mode.

use std::cell::UnsafeCell;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};

// (No poisoning to check per lock, so less code around the locks than with
// std's Mutex. On wasm: `Mutex` below.)
#[cfg(not(target_family = "wasm"))]
pub(super) use parking_lot::Mutex;

/// On wasm, std's Mutex with `parking_lot`'s `lock` (the guard; a poisoned
/// lock is used as it is, as `parking_lot` has no poisoning). `parking_lot_core`
/// parks wasm threads only with its `nightly` feature: on stable Rust its
/// parker panics as soon as a lock is contended.
#[cfg(target_family = "wasm")]
pub(super) struct Mutex<T>(std::sync::Mutex<T>);

#[cfg(target_family = "wasm")]
impl<T> Mutex<T> {
    pub(super) fn new(value: T) -> Mutex<T> {
        Mutex(std::sync::Mutex::new(value))
    }

    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, T> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(super) fn into_inner(self) -> T {
        self.0
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A reader-writer spin lock. The threads of a pool have cores of their
/// own and hold it briefly: waiting must not sleep (with `std`'s lock,
/// readers queued behind a writer sleep in the kernel, for tens of us).
pub(super) struct SpinRw<T> {
    /// Readers, plus `SPIN_W` while a writer holds or waits for the lock.
    state: AtomicU32,
    data: UnsafeCell<T>,
}

const SPIN_W: u32 = 1 << 31;

// (A lock.)
unsafe impl<T: Send + Sync> Sync for SpinRw<T> {}

pub(super) struct SpinRead<'l, T>(&'l SpinRw<T>);
pub(super) struct SpinWrite<'l, T>(&'l SpinRw<T>);

impl<T> SpinRw<T> {
    pub(super) fn new(v: T) -> SpinRw<T> {
        SpinRw {
            state: AtomicU32::new(0),
            data: UnsafeCell::new(v),
        }
    }

    pub(super) fn read(&self) -> SpinRead<'_, T> {
        let mut i = 0;
        loop {
            let state = self.state.load(Relaxed);
            if state & SPIN_W == 0
                && self
                    .state
                    .compare_exchange_weak(state, state + 1, Acquire, Relaxed)
                    .is_ok()
            {
                return SpinRead(self);
            }
            spin_wait(&mut i);
        }
    }

    /// (New readers wait while a writer waits for the others to leave.)
    pub(super) fn write(&self) -> SpinWrite<'_, T> {
        let mut i = 0;
        while self.state.fetch_or(SPIN_W, Acquire) & SPIN_W != 0 {
            while self.state.load(Relaxed) & SPIN_W != 0 {
                spin_wait(&mut i);
            }
        }
        while self.state.load(Acquire) != SPIN_W {
            spin_wait(&mut i);
        }
        SpinWrite(self)
    }
}

/// One wait of a spin lock: spins, then yields (if threads outnumber the
/// cores, the holder may be waiting for one: with pure spinning the pool
/// stalls).
#[inline(always)]
fn spin_wait(i: &mut u32) {
    *i += 1;
    if *i < 256 {
        std::hint::spin_loop();
    } else {
        std::thread::yield_now();
    }
}

impl<T> std::ops::Deref for SpinRead<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: no writer while a reader holds the lock.
        unsafe { &*self.0.data.get() }
    }
}

impl<T> Drop for SpinRead<'_, T> {
    fn drop(&mut self) {
        self.0.state.fetch_sub(1, Release);
    }
}

impl<T> std::ops::Deref for SpinWrite<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the writer holds the lock alone.
        unsafe { &*self.0.data.get() }
    }
}

impl<T> std::ops::DerefMut for SpinWrite<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the writer holds the lock alone.
        unsafe { &mut *self.0.data.get() }
    }
}

impl<T> Drop for SpinWrite<'_, T> {
    fn drop(&mut self) {
        self.0.state.store(0, Release);
    }
}
