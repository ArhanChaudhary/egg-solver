//! How far the search of a cube is, for another thread to show while it runs.
//! (The table generators have `gen::progress`.)

use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// What another thread has to do with a search.
#[derive(Clone, Copy, Debug)]
pub struct Watch<'a> {
    /// Ends the search once it is set.
    pub stop: &'a AtomicBool,
    /// Told how the search goes.
    pub progress: Option<&'a Progress>,
}

/// How far the search of a cube is. It tries one length after another, each
/// divided into jobs. The searches tell of a length when it starts, and of the
/// work when a thread takes new jobs: seldom, and never in their inner loops.
///
/// With one cube at a time this is about that cube, with several about the one
/// of which a length was started last.
#[derive(Debug, Default)]
// (The first four numbers in this order: the page reads them in the memory of
// the WebAssembly module.)
#[repr(C)]
pub struct Progress {
    /// `Depth::target` and `Depth::lengths` of the current length (0 before the
    /// first), its jobs taken by the threads so far, and all of them.
    target: AtomicU32,
    lengths: AtomicU32,
    taken: AtomicU32,
    jobs: AtomicU32,
    /// Its jobs done so far. (Those that were divided count several times.)
    done: AtomicU32,
    /// Nodes of all lengths, and solutions listed.
    nodes: AtomicU64,
    listed: AtomicU64,
    /// (WebAssembly) The permille of jobs taken when `gen::progress::notify`
    /// was called last.
    #[cfg(target_family = "wasm")]
    notified: AtomicU32,
    depths: Mutex<Depths>,
}

/// The lengths tried for a cube, the current one last.
#[derive(Debug, Default)]
struct Depths {
    /// The cube's index.
    cube: usize,
    depths: Vec<Depth>,
}

/// A length that a search tries, or has tried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Depth {
    /// The length of the solutions looked for.
    pub target: u8,
    /// How many lengths are tried at once, up to `target`.
    pub lengths: u32,
    pub began: Instant,
    /// The nodes of the lengths before, and the solutions listed by then.
    pub nodes_before: u64,
    pub listed_before: u64,
}

/// What `Progress::read` returns.
#[derive(Clone, Debug, Default)]
pub struct View {
    /// The index of the cube.
    pub cube: usize,
    /// The lengths tried so far, the current one last.
    pub depths: Vec<Depth>,
    /// The share of the jobs of the current length that the threads have taken,
    /// and the share that is done, 0 to 1.
    pub taken: f64,
    pub done: f64,
    /// Nodes so far, of all lengths.
    pub nodes: u64,
    /// Solutions found so far, in a search for all of them.
    pub listed: u64,
}

impl Progress {
    #[must_use]
    pub const fn new() -> Progress {
        Progress {
            target: AtomicU32::new(0),
            lengths: AtomicU32::new(0),
            taken: AtomicU32::new(0),
            jobs: AtomicU32::new(0),
            done: AtomicU32::new(0),
            nodes: AtomicU64::new(0),
            listed: AtomicU64::new(0),
            #[cfg(target_family = "wasm")]
            notified: AtomicU32::new(0),
            depths: Mutex::new(Depths {
                cube: 0,
                depths: Vec::new(),
            }),
        }
    }

    fn depths(&self) -> MutexGuard<'_, Depths> {
        self.depths.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forget the search before, when nothing searches.
    pub fn clear(&self) {
        let mut depths = self.depths();
        depths.cube = 0;
        depths.depths.clear();
        self.start(0, 0, 0);
        self.nodes.store(0, Relaxed);
        self.listed.store(0, Relaxed);
    }

    /// How far the search is.
    #[must_use]
    pub fn read(&self) -> View {
        let depths = self.depths();
        let jobs = self.jobs.load(Relaxed);
        let share =
            |part: &AtomicU32| f64::from(part.load(Relaxed).min(jobs)) / f64::from(jobs.max(1));
        View {
            cube: depths.cube,
            depths: depths.depths.clone(),
            taken: share(&self.taken),
            done: share(&self.done),
            nodes: self.nodes.load(Relaxed),
            listed: self.listed.load(Relaxed),
        }
    }

    fn start(&self, target: u8, lengths: u32, jobs: usize) {
        self.target.store(target.into(), Relaxed);
        self.lengths.store(lengths, Relaxed);
        self.taken.store(0, Relaxed);
        self.done.store(0, Relaxed);
        self.jobs
            .store(u32::try_from(jobs).unwrap_or(u32::MAX), Relaxed);
        #[cfg(target_family = "wasm")]
        self.notified.store(0, Relaxed);
    }

    /// The search of the cube of index `cube` starts on `target`, with this
    /// many `jobs`. (All work on the lengths before was told.)
    pub(crate) fn depth(&self, cube: usize, target: u8, lengths: u32, jobs: usize) {
        let mut all = self.depths();
        if all.cube != cube {
            all.cube = cube;
            all.depths.clear();
            self.nodes.store(0, Relaxed);
        }
        self.start(target, lengths, jobs);
        all.depths.push(Depth {
            target,
            lengths,
            began: Instant::now(),
            nodes_before: self.nodes.load(Relaxed),
            listed_before: self.listed.load(Relaxed),
        });
        #[cfg(target_family = "wasm")]
        crate::gen::progress::notify();
    }

    /// The jobs of the current length up to number `taken` are taken.
    pub(crate) fn taken(&self, taken: usize) {
        let taken = u32::try_from(taken).unwrap_or(u32::MAX);
        self.taken.fetch_max(taken, Relaxed);
        #[cfg(target_family = "wasm")]
        {
            let jobs = u64::from(self.jobs.load(Relaxed).max(1));
            let permille = u32::try_from(u64::from(taken) * 1000 / jobs).unwrap_or(1000);
            if self.notified.fetch_max(permille, Relaxed) < permille {
                crate::gen::progress::notify();
            }
        }
    }

    /// `jobs` more jobs of the current length are done, and `nodes` more nodes.
    pub(crate) fn work(&self, jobs: u64, nodes: u64) {
        self.done
            .fetch_add(u32::try_from(jobs).unwrap_or(u32::MAX), Relaxed);
        self.nodes.fetch_add(nodes, Relaxed);
    }

    /// The list has `solutions` now.
    pub(crate) fn listed(&self, solutions: usize) {
        self.listed.store(solutions as u64, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_is_followed() {
        let progress = Progress::new();
        assert_eq!(progress.read().depths, []);
        progress.depth(0, 7, 3, 4);
        progress.work(5, 100);
        assert_eq!(progress.read().done, 1.0);
        progress.depth(0, 8, 1, 8);
        progress.taken(4);
        progress.work(2, 50);
        let view = progress.read();
        let targets: Vec<_> = view
            .depths
            .iter()
            .map(|depth| (depth.target, depth.lengths, depth.nodes_before))
            .collect();
        assert_eq!(targets, [(7, 3, 0), (8, 1, 100)]);
        assert_eq!((view.taken, view.done, view.nodes), (0.5, 0.25, 150));
        // (Another cube.)
        progress.depth(1, 5, 1, 2);
        let view = progress.read();
        assert_eq!((view.depths.len(), view.done, view.nodes), (1, 0.0, 0));
        progress.clear();
        assert_eq!(progress.read().depths, []);
    }
}
