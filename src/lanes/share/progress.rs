//! (WebAssembly) How far a search has got, for a page to show.

use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering::Relaxed;

/// (WebAssembly only) Where the search of the cube whose iteration was
/// published last has got to, for a page's progress bar: the iteration's
/// target length, the number of iterations it stands for (above 1: a first
/// pass, every length up to the target), its claim entries claimed so far,
/// and how many it has. Written when an iteration is published and when
/// jobs are claimed; another thread reads the words in the module's shared
/// memory while this one searches. With one cube at a time they describe
/// that cube.
#[cfg(target_family = "wasm")]
pub static SEARCH_PROGRESS: [AtomicU32; 4] = [
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
];

/// (WebAssembly) The permille of the current iteration's jobs claimed when
/// the progress hook was last called (`gen::progress::notify`).
#[cfg(target_family = "wasm")]
static SEARCH_NOTIFIED: AtomicU32 = AtomicU32::new(0);

/// (WebAssembly) `claimed` of the iteration's `jobs` are taken up: record
/// it, and call the progress hook when another permille is done.
#[cfg(target_family = "wasm")]
pub(crate) fn search_claimed(claimed: u32, jobs: u32) {
    SEARCH_PROGRESS[2].fetch_max(claimed, Relaxed);
    let permille =
        u32::try_from(u64::from(claimed) * 1000 / u64::from(jobs.max(1))).unwrap_or(1000);
    if SEARCH_NOTIFIED.fetch_max(permille, Relaxed) < permille {
        crate::gen::progress::notify();
    }
}

/// (WebAssembly) An iteration with target `target`, standing for
/// `iterations` of them, starts on `entries` claim entries.
#[cfg(target_family = "wasm")]
pub(crate) fn search_published(target: u32, iterations: u32, entries: usize) {
    SEARCH_PROGRESS[0].store(target, Relaxed);
    SEARCH_PROGRESS[1].store(iterations, Relaxed);
    SEARCH_PROGRESS[2].store(0, Relaxed);
    SEARCH_PROGRESS[3].store(u32::try_from(entries).unwrap_or(u32::MAX), Relaxed);
    SEARCH_NOTIFIED.store(0, Relaxed);
    crate::gen::progress::notify();
}
