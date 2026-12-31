//! Cooperative batch and latency mode: the lanes of all threads share the
//! work of a set of active cubes.
//!
//! In stream mode (`run_lanes`) every lane solves its own cube: ideal for an
//! endless stream, but a finite batch waits for its slowest cubes, each in a
//! single lane. Here:
//!
//! * A cube's search is the same sequence of iterations (target T) of sorted
//!   jobs as in stream mode, but the job list lives in a shared `CubeCtx`.
//!   Threads claim jobs in chunks (one atomic per chunk, smaller chunks as
//!   the iteration runs out) and start them in their lanes at job
//!   boundaries.
//! * A cube's first iterations, up to the first one with 3-move jobs (16
//!   with h11), run as one pass on those jobs: each job once per iteration,
//!   claimed in the order of the iterations but without barriers between
//!   them. A solution is reported once the iterations below its length have
//!   all ended.
//! * Iteration T+1 is built (jobs extended, sorted by the statistics of
//!   iteration T) by the thread that finishes the last job of iteration T. A
//!   solution found in iteration T is therefore optimal and is reported at
//!   once; lanes still running jobs of the cube drop them (lanes are checked
//!   once per round after a cube is solved). If threads are waiting for work,
//!   a long job list is extended and sorted by all of them (`build_task`).
//!   Jobs whose bounds exceed the iteration are sorted last and not claimed.
//! * With few cubes in progress (at most threads / 8, e.g. one at a time),
//!   builds are always staged and threads stay with the cubes they work on.
//! * A lane whose job ends takes, in order: a piece donated to its thread,
//!   another job of the same cube, a job its thread already claimed, a fresh
//!   cube (at most `max_active` cubes are in progress), jobs of the oldest
//!   cube with unclaimed jobs, or (while its thread has at most
//!   `TAIL_LANES` active lanes) part of the remaining moves of a busy lane
//!   of its thread: the upper half of the faces left at its shallowest node
//!   with two faces left (cube48opt's `split_ida_node`). Otherwise it goes
//!   idle.
//! * A thread without active lanes asks for work in its mailbox; busy
//!   threads check once per round whether some thread is waiting and donate
//!   it a split of one of their lanes (a copy of the path to the split
//!   node; the piece's slot is written and read in the order of the
//!   mailbox states). Waiting threads spin briefly, then yield.
//! * The job buffers of reported cubes are reused by new ones, the other
//!   build buffers by later builds: builds touch no fresh pages.
//!
//! Each job runs exactly once; its statistic is the sum over its pieces. A
//! cube's node count includes work done on it after its solution was found
//! by another lane. The search kernel is the one of stream mode: `advance`
//! of a `Lane::shared` lane only differs in returning at the end of a job,
//! and everything here runs at job boundaries or once per round.
//!
//! In QTM (`Worker<true>`, chosen by the solver's metric) the iterations
//! and a first pass's phases step by 2, and so does the step from an
//! iteration that records leads to the split one that reads them.
//!
//! In ATM, STM and CW a pool has other workers, those of `crate::pool`:
//! `Pool::run`, `solve_all` and `all_solutions` lead there.
//!
//! All solutions of each cube up to a length (`all_solutions`,
//! `crate::solutions`) are a mode of the same pool: workers `Worker<_,
//! true>`, whose lanes record a solution and go on with their job
//! (`Worker::found_all`), and whose cubes run every iteration to its end, up
//! to the limit (`Worker::iteration_done_all`). What only serves to find one
//! solution sooner is off there: the first pass, split iterations, and of
//! the symmetric-start filter `dedup` (with `keep` alone the lists stay
//! exact: each solution is recorded with its images under the cube's
//! symmetries, see `crate::solutions`). A cube's search also ends when its
//! time is up (`Options::time_limit`, looked at when a job ends), and all
//! of them when the cancel flag is set (`Options::cancel`: it is the pool's
//! `stop`, which the round loop reads once per round; the workers then end
//! their cubes as cancelled, `Worker::cancel_all`). The mode has machine
//! code of its own (the `ALL` parameter of `Worker` and `Lane`), so that it
//! does not change how the search for one solution compiles.
//!
//! This module has the pool and the data that its threads share. A thread is
//! a `Worker` (`worker`; `pieces`: splitting its lanes' work, `found`:
//! reporting solutions, `all`: what a search for all solutions does
//! otherwise). `build` makes a cube's iterations, with `sort`, `leads` (split
//! iterations) and `first_pass`.

mod all;
mod build;
mod first_pass;
mod found;
mod leads;
mod pieces;
mod pinned;
mod sort;
mod sync;
mod trace;
mod worker;

use super::jobs::Job;
use super::{Lane, Node, MAXD};
use crate::cubie::CubieCube;
use crate::metric::Metric;
use crate::progress::Progress;
use crate::simd::Cube;
use crate::solutions::{Collector, Options, Solutions, Stopped};
use crate::solver::{Solver, Stats};
use crate::symstart::SymFilter;
use crossbeam_utils::CachePadded;
use first_pass::{PassState, FIRST_PASS_SPAN, MAX_PHASES};
use std::cell::UnsafeCell;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize};
use std::sync::Arc;
use std::time::Instant;
use sync::{Mutex, SpinRw};

/// `SharedLane::slot` of an idle lane.
const NO_SLOT: usize = usize::MAX;

/// Called once per cube: (index, solution, stats, seconds from its start to
/// its solution). The solution is `None` if there is none within
/// `MAX_TARGET` moves (an unsolvable cube, or a table whose bounds are too
/// high).
pub type Done<'d> = dyn FnMut(usize, Option<Vec<u8>>, Stats, f64) + 'd;

/// Called once per cube of a search for all solutions (`all_solutions`),
/// from any thread: (index, its solutions, stats, seconds from its start to
/// the end of its search).
pub type AllDone<'d> = dyn Fn(usize, Solutions, Stats, f64) + Sync + 'd;

/// A search for all solutions (`crate::solutions`) on a pool: what to
/// list, the lists so far and where they go. (A cube's list is touched when
/// a solution is found, when an iteration ends and when the cube is
/// reported: rarely.)
struct AllMode<'a> {
    options: Options<'a>,
    done: &'a AllDone<'a>,
    /// By cube index: the solutions of each cube in progress.
    lists: Mutex<BTreeMap<usize, Collector>>,
}

/// Where a worker's results go: `One` in a search for one solution of each
/// cube, `All` (with `Worker`'s `ALL`) in one for all of them.
enum Output<'w> {
    One(&'w mut Done<'w>),
    All(&'w AllMode<'w>),
}

/// What an iteration's jobs are sorted by.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SortBy {
    /// Their bounds: the jobs are new (the cube's first build).
    Bounds,
    /// Their statistics (`Job::stat`).
    Statistics,
    /// The statistics in `Inner::stats`: the jobs are those of the last
    /// iteration.
    LastStatistics,
}

/// Iteration data, written only by the thread that builds an iteration, while
/// no job of the cube is outstanding (nobody else reads it then).
struct Inner {
    /// The jobs of the current iteration, sorted. Only the first `feasible`
    /// can hold a solution of length `target`, and only they are claimed.
    jobs: Vec<Job>,
    feasible: usize,
    /// Statistic (f32 bits) of each job of the current iteration, summed
    /// over the job's pieces.
    stats: Vec<AtomicU32>,
    target: u8,
    /// Iterations that the current one stands for: 1, or in a cube's first
    /// pass (`build`) one phase per iteration up to `target`. Claim `entry`
    /// is job `entry % phase_entries` in phase `entry / phase_entries`
    /// (`entry_job`), whose target is `phase_target`.
    phases: u32,
    phase_entries: u32,
    sort_by: SortBy,
    /// The jobs record their leads (`lead_word`): the next iteration, on
    /// the same jobs, is split. `leads_target`: the last iteration that did.
    record_leads: bool,
    leads_target: u8,
    /// Per job, its lead from the last iteration that recorded them (indexed
    /// like `jobs` and `stats`; `MAX_JOBS` long).
    leads: Vec<AtomicU32>,
    /// A split iteration (`Bufs::rest_children`): claim entry e runs
    /// `runs[e]`, job `runs[e] as u32` (an index of `jobs`, which keep the
    /// last iteration's order) with the root children `runs[e] >> 32`.
    split: bool,
    runs: Vec<u64>,
    /// Split iterations: leads with codes above it run first.
    lead_threshold: u8,
    /// A job's bound is tight (`solver::tight`) if it is at least the
    /// remaining depth less this: 0 in HTM, 1 in QTM.
    tight_slack: u8,
    /// The tags (`lead_tag`) of the leads that this iteration's build reads
    /// and that its jobs write; the cube's part of them (set per cube).
    read_tag: u32,
    write_tag: u32,
    tag_base: u32,
    /// Split iterations: the first-part runs (`runs[..first_runs]`).
    first_runs: u32,
    /// Buffers of the build in progress (from `Pool::bufs`).
    b: Bufs,
    /// (trace) When the current iteration's build started, its jobs were
    /// extended, the stages of a parallel sort ended, and it was published.
    build_started: Instant,
    extended: Instant,
    sort_stages_ended: [Instant; 3],
    published: Instant,
}

/// Most jobs of an iteration (the canonical sequences of 4 moves), and the
/// capacity of every job buffer (`Lane::extend_jobs` reserves 15 children
/// per parent). Job buffers are allocated at full size and then only
/// swapped around, and the other buffers of a build are reused through
/// `Pool::bufs`: builds never touch fresh pages (whose faults, ~1 us per
/// 4 KiB, would take most of the time of a parallel build).
const MAX_JOBS: usize = 43254;
const JOBS_CAP: usize = 3240 * 15;

/// Buffers of a build. Parallel extension (`build_task`): the first child
/// of each chunk of `EXT_CHUNK` parents; the children go to `out`. Sort (a
/// sample sort; the serial sort uses `keys` and `keys_tmp`): the keys and
/// their buckets, the splitters, the keys scattered to `keys_tmp` by
/// bucket, the counts (then positions) of the buckets per chunk, the start
/// of each bucket; the sorted jobs go to `out`, which is then swapped with
/// the cube's jobs. Tasks write through the `*_ptr` copies of the buffer
/// addresses.
#[derive(Default)]
struct Bufs {
    /// From `Pool::bufs` (those of staged builds; serial builds use the
    /// builder's own).
    pooled: bool,
    /// Moves added by the parallel extension.
    extension_moves: usize,
    child_offsets: Vec<u32>,
    out: Vec<Job>,
    keys: Vec<u64>,
    keys_tmp: Vec<u64>,
    key_buckets: Vec<u8>,
    splitters: Vec<u64>,
    bucket_counts: Vec<u32>,
    bucket_starts: Vec<u32>,
    /// Split iterations: per job the root children of its rest run (all,
    /// or those outside its lead group if it has a first-part run); per
    /// chunk and lead bucket the first-part runs (then their positions);
    /// the number of first-part runs.
    rest_children: Vec<u32>,
    lead_counts: Vec<u32>,
    first_runs: usize,
    out_ptr: TaskPtr<Job>,
    keys_ptr: TaskPtr<u64>,
    keys_tmp_ptr: TaskPtr<u64>,
    key_buckets_ptr: TaskPtr<u8>,
    bucket_counts_ptr: TaskPtr<u32>,
    rest_children_ptr: TaskPtr<u32>,
    lead_counts_ptr: TaskPtr<u32>,
    runs_ptr: TaskPtr<u64>,
}

/// The start of a build buffer that the tasks of a stage write at once, each
/// its own part (through a raw pointer: references to the whole buffer
/// would alias).
#[derive(Clone, Copy)]
struct TaskPtr<T>(*mut T);

// SAFETY: the build stages order the accesses (`build_task`).
unsafe impl<T> Send for TaskPtr<T> {}
unsafe impl<T> Sync for TaskPtr<T> {}

impl<T> Default for TaskPtr<T> {
    fn default() -> Self {
        TaskPtr(std::ptr::null_mut())
    }
}

impl Bufs {
    /// The buffers of staged builds (`Pool::bufs`), touched (`touched`).
    fn sized() -> Bufs {
        Bufs {
            out: touched(JOBS_CAP, Job::root(0, 0)),
            keys: touched(MAX_JOBS, 0),
            keys_tmp: touched(MAX_JOBS, 0),
            key_buckets: touched(MAX_JOBS, 0),
            rest_children: touched(MAX_JOBS, 0),
            ..Bufs::default()
        }
    }

    /// A worker's own buffers (serial builds). Its job buffer is touched
    /// (job buffers change hands), its sort keys grow when needed (serial
    /// sorts of long job lists only run with many cubes in progress, one
    /// thread each). Its key buckets (43 KB) are touched too, though serial
    /// sorts do not use them: then the thread's malloc arena, which also
    /// serves the big buffers, grows when the thread starts, and not page by
    /// page during the first cubes' builds. (Touching all sort buffers would
    /// gain no more, and a pool would take longer to start.)
    fn own() -> Bufs {
        Bufs {
            out: touched(JOBS_CAP, Job::root(0, 0)),
            key_buckets: touched(MAX_JOBS, 0),
            ..Bufs::default()
        }
    }
}

/// An empty vector of `capacity` elements whose pages were all written once.
/// A vector only reserved has fresh pages, and job buffers change hands
/// (cube, builder, pooled buffers): a pool's first cubes would take page
/// faults in their parallel builds, where faulting threads wait for each
/// other.
fn touched<T: Clone>(capacity: usize, value: T) -> Vec<T> {
    let mut v = Vec::with_capacity(capacity);
    // (Miri: not needed, and slow.)
    if !cfg!(miri) {
        v.resize(capacity, value);
        std::hint::black_box(&mut v);
        v.clear();
    }
    v
}

/// Touched buffers made for each of the first threads of a pool when it
/// starts (`Pool::run`), so that the first cubes find them in `Pool::spare`
/// and `Pool::bufs` (with -c 1, two cubes overlap and builds are one at a
/// time).
const WARM_BUFFERS: usize = 3;

/// A cube being solved by any number of lanes. (Its shared atomics, written
/// at different rates, and the rarely written fields are on cache lines of
/// their own: `CachePadded`, as in `Pool`.)
struct CubeCtx {
    index: usize,
    started: Instant,
    /// The scrambled cube and its inverse.
    root: Cube,
    root_inverse: Cube,
    /// Symmetric-start filter of the jobs (`symstart`).
    sym_filter: SymFilter,
    /// Solved (no more iterations; running jobs are dropped). (Written
    /// once: with the read-mostly fields.)
    done: AtomicBool,
    /// In a first pass (`Inner::phases`): per phase, the entries (and
    /// donated pieces) not yet ended, counted down by each thread when its
    /// own have all ended (`Worker::phase_ended`).
    phase_left: CachePadded<[AtomicU64; MAX_PHASES]>,
    trace: bool,
    /// Jobs of the current iteration: `count << 32 | next unclaimed`. One
    /// `fetch_add` claims a chunk; the count in the same word tells a late
    /// claimer that it got nothing (no separate, racing check).
    claim: CachePadded<AtomicU64>,
    /// Tasks of a parallel build: `stage << 56 | count << 32 | next
    /// unclaimed`, and the number of tasks of the stage not yet done.
    task: CachePadded<AtomicU64>,
    task_left: CachePadded<AtomicU32>,
    /// Jobs (and donated pieces) of the current iteration not yet finished,
    /// counted down by each thread when its claimed jobs are all done: the
    /// thread that brings it to 0 knows the whole iteration ended (the
    /// barrier), and builds the next one.
    outstanding: CachePadded<AtomicU64>,
    /// 1 until solved, plus one per thread working on the cube; the thread
    /// that drops the last one reports the cube.
    parts: CachePadded<AtomicU32>,
    /// Written now and then (not to disturb the read-mostly fields).
    rarely_written: CachePadded<RarelyWritten>,
    /// (solution, seconds): `None` until solved, or if given up.
    result: Mutex<(Option<Vec<u8>>, f64)>,
    /// A first pass's shortest solution so far.
    pass: Mutex<PassState>,
    inner: UnsafeCell<Inner>,
    /// (trace) Per build task (stage - 1) * 256 + task: thread + 1, start and
    /// end (ms, f32 bits).
    task_log: Box<[[AtomicU32; 3]]>,
    /// (trace) Per thread: ns from `started` when it last finished its
    /// claimed jobs (`settle`).
    thread_done_ns: Box<[AtomicU64]>,
}

#[derive(Default)]
struct RarelyWritten {
    /// On `Pool::open` (changed under its write lock).
    listed: AtomicBool,
    /// Summed by the threads leaving the cube.
    nodes: AtomicU64,
    lookups: AtomicU64,
    /// (trace) ns from `started` when the claims of the iteration ran out,
    /// nodes and jobs of the iteration.
    claims_ran_out_ns: AtomicU64,
    iteration_nodes: AtomicU64,
    iteration_jobs: AtomicU64,
    iteration_donations: AtomicU64,
    iteration_splits: AtomicU64,
    /// The length of a first pass's shortest solution so far (`u8::MAX`
    /// if none): entries whose target is as long are dropped.
    pass_limit: AtomicU8,
}

// `inner` is only written by the builder while nobody else accesses it.
unsafe impl Sync for CubeCtx {}

impl Inner {
    /// An iteration's buffers at full size, touched (`touched`).
    fn touched() -> Inner {
        let mut inner = Inner::new(touched(JOBS_CAP, Job::root(0, 0)), 0);
        inner.stats.reserve_exact(MAX_JOBS);
        if !cfg!(miri) {
            inner.stats.resize_with(MAX_JOBS, || AtomicU32::new(0));
            inner.stats.clear();
        }
        inner.leads.resize_with(MAX_JOBS, || AtomicU32::new(0));
        inner.runs = touched(2 * MAX_JOBS, 0);
        inner
    }

    fn new(jobs: Vec<Job>, target: u8) -> Inner {
        let now = Instant::now();
        Inner {
            jobs,
            feasible: 0,
            stats: Vec::new(),
            target,
            phases: 1,
            phase_entries: 0,
            sort_by: SortBy::Statistics,
            record_leads: false,
            leads_target: 0,
            leads: Vec::new(),
            split: false,
            runs: Vec::new(),
            lead_threshold: u8::MAX,
            tight_slack: 0,
            read_tag: 0,
            write_tag: 0,
            tag_base: 0,
            first_runs: 0,
            b: Bufs::default(),
            build_started: now,
            extended: now,
            sort_stages_ended: [now; 3],
            published: now,
        }
    }
}

impl CubeCtx {
    /// The current iteration. Only while the caller has outstanding jobs.
    #[inline(always)]
    fn inner(&self) -> &Inner {
        // SAFETY: the iteration cannot end (and be rebuilt) while one of
        // its jobs is outstanding.
        unsafe { &*self.inner.get() }
    }

    fn unclaimed(&self) -> u32 {
        let (count, next) = claim_fields(self.claim.load(Relaxed));
        count.saturating_sub(next)
    }

    fn task_unclaimed(&self) -> bool {
        let (_, count, next) = task_fields(self.task.load(Relaxed));
        next < count
    }

    /// Unclaimed jobs or build tasks.
    fn open(&self) -> bool {
        !self.done.load(Relaxed) && (self.unclaimed() > 0 || self.task_unclaimed())
    }

    /// Claim up to `chunk` jobs of the current iteration: (first, count).
    fn claim(&self, chunk: u32) -> Option<(u32, u32)> {
        let (count, next) = claim_fields(self.claim.load(Acquire));
        // (Checked first so that exhausted counters are not bumped forever.)
        if next >= count || self.done.load(Relaxed) {
            if self.trace && self.rarely_written.claims_ran_out_ns.load(Relaxed) == 0 {
                let ns = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                let _ = self
                    .rarely_written
                    .claims_ran_out_ns
                    .compare_exchange(0, ns, Relaxed, Relaxed);
            }
            return None;
        }
        let (count, next) = claim_fields(self.claim.fetch_add(u64::from(chunk), AcqRel));
        (next < count).then(|| (next, chunk.min(count - next)))
    }
}

/// The job count and the next unclaimed job of a claim word.
#[expect(clippy::cast_possible_truncation, reason = "the halves of the word")]
fn claim_fields(word: u64) -> (u32, u32) {
    ((word >> 32) as u32, word as u32)
}

/// The stage, task count and next unclaimed task of a task word.
#[expect(clippy::cast_possible_truncation, reason = "fields of the word")]
fn task_fields(word: u64) -> (usize, usize, usize) {
    (
        (word >> 56) as usize,
        (word >> 32) as usize & 0xFF_FFFF,
        word as u32 as usize,
    )
}

/// `*stat += v` for f32 bits.
fn add_f32(stat: &AtomicU32, v: f32) {
    let mut old = stat.load(Relaxed);
    while let Err(now) =
        stat.compare_exchange_weak(old, (f32::from_bits(old) + v).to_bits(), Relaxed, Relaxed)
    {
        old = now;
    }
}

/// Part of a job's tree donated to another thread: the path from the job
/// root (`nodes[..=depth]`), whose last node holds the donated moves (the
/// others have none).
struct Piece {
    ctx: Option<Arc<CubeCtx>>,
    job: u32,
    /// The phase of the donor's entry (`Inner::phases`).
    phase: u8,
    depth: usize,
    nodes: [Node; MAXD],
}

/// Mailbox states: the owner has work, waits for a piece, a donor is
/// writing one, a piece is there. Only the owner moves IDLE -> WANT and
/// FULL -> IDLE, and only the one donor whose CAS won moves WANT -> FILL ->
/// FULL: the piece slot never has two writers.
const IDLE: u8 = 0;
const WANT: u8 = 1;
const FILL: u8 = 2;
const FULL: u8 = 3;

/// A thread's mailbox: a thread without work asks for a piece (`WANT`); a
/// busy thread takes the request (`FILL`) and delivers (`FULL`). (A fixed
/// slot: no allocation or lock per donation.)
struct Mailbox {
    state: AtomicU8,
    /// Written only by the donor that moved `state` from `WANT` to `FILL`,
    /// then read by the owner once it is `FULL` (ordered by `state`).
    piece: UnsafeCell<Piece>,
}

// `piece` is accessed as described above.
unsafe impl Sync for Mailbox {}

/// Shared state of a batch: the cube source and the active cubes.
pub struct Pool<'a> {
    cubes: &'a (dyn Fn(usize) -> Option<CubieCube> + Sync),
    max_active: usize,
    nthreads: u32,
    next: CachePadded<AtomicUsize>,
    no_fresh: AtomicBool,
    /// Cubes started and not yet solved.
    active: CachePadded<AtomicUsize>,
    /// Cubes whose current iteration may have unclaimed jobs, oldest first.
    open: CachePadded<SpinRw<Vec<Arc<CubeCtx>>>>,
    open_count: CachePadded<AtomicUsize>,
    /// Per thread: a piece donated to it while it has no active lane.
    mail: Vec<CachePadded<Mailbox>>,
    next_thread_id: AtomicUsize,
    /// Threads waiting for a piece (mailboxes in state `WANT`).
    hungry: CachePadded<AtomicUsize>,
    /// Bumped whenever new work may be available.
    epoch: CachePadded<AtomicU64>,
    /// Bumped whenever a cube is solved or a first pass finds a shorter
    /// solution (lanes may have jobs to drop).
    solved: CachePadded<AtomicU64>,
    /// Buffers of reported cubes, for new ones, and of builds.
    spare: CachePadded<Mutex<Vec<Inner>>>,
    bufs: CachePadded<Mutex<Vec<Bufs>>>,
    counters: Mutex<[u64; NCOUNT]>,
    /// Trace each iteration and solution (env `CUBE_TRACE` set): times,
    /// threads' finish times and the solving job. `CUBE_TRACE` = 1 plus the
    /// bits `TRACE_*` adds more, at a cost.
    trace: bool,
    trace_bits: u32,
    /// (trace) The lines, printed when the pool is dropped (printing them at
    /// once would slow the search).
    trace_out: Mutex<String>,
    /// (trace) ns spent in `idle_wait`, summed over threads.
    idle_ns: AtomicU64,
    started: Instant,
    /// Who is told how the search goes.
    progress: Option<&'a Progress>,
    /// Iterations a cube's first pass stands for, at most (`build`).
    first_pass_span: u8,
    /// (Tests) Pause after publishing a fresh cube, so that other threads
    /// can solve and report it before its creator goes on.
    #[cfg(test)]
    pause_after_publish: bool,
    /// The state of a pool in ATM, in STM and in CW (its cubes are `cubes` and
    /// `next`).
    atm: Box<crate::pool::Shared<crate::atm::lane::Lane<false>>>,
    stm: Box<crate::pool::Shared<crate::atm::lane::Lane<true>>>,
    cw: Box<crate::pool::Shared<crate::cw::lane::Lane>>,
}

/// `CUBE_TRACE` bits: nodes, jobs, splits and donations per iteration (atomics
/// shared by all threads, which slow the search), build tasks, time in
/// `idle_wait`.
const TRACE_COUNTERS: u32 = 2;
const TRACE_TASKS: u32 = 4;
const TRACE_IDLE: u32 = 8;

/// Event counters (summed over threads; see `Pool::counters`).
const NCOUNT: usize = 14;
const COUNT_NAMES: [&str; NCOUNT] = [
    "rounds",
    "lane_visits",
    "jobs",
    "fresh",
    "open",
    "pieces",
    "splits",
    "donated",
    "builds",
    "idle_waits",
    "refills",
    "refill_fails",
    "open_scans",
    "pass_solutions",
];
const C_ROUNDS: usize = 0;
const C_VISITS: usize = 1;
const C_JOBS: usize = 2;
const C_FRESH: usize = 3;
const C_OPEN: usize = 4;
const C_PIECES: usize = 5;
const C_SPLITS: usize = 6;
const C_DONATED: usize = 7;
const C_BUILDS: usize = 8;
const C_IDLE: usize = 9;
const C_REFILL: usize = 10;
const C_REFILL_FAIL: usize = 11;
const C_SCANS: usize = 12;
const C_PASS_SOLUTIONS: usize = 13;

impl<'a> Pool<'a> {
    /// Solve `cubes(i)` for i = 0, 1, ... until it returns None, with at most
    /// `max_active` cubes in progress at once (1: one cube at a time with
    /// all threads), by `nthreads` threads calling [`Pool::run`].
    pub fn new(
        cubes: &'a (dyn Fn(usize) -> Option<CubieCube> + Sync),
        max_active: usize,
        nthreads: usize,
    ) -> Pool<'a> {
        // claim_range doubles this value in u32 arithmetic.
        let nthreads = nthreads.clamp(1, (u32::MAX / 2) as usize);
        Pool {
            cubes,
            max_active: max_active.max(1),
            nthreads: u32::try_from(nthreads).unwrap_or(u32::MAX),
            next: CachePadded::new(AtomicUsize::new(0)),
            no_fresh: AtomicBool::new(false),
            active: CachePadded::new(AtomicUsize::new(0)),
            open: CachePadded::new(SpinRw::new(Vec::new())),
            open_count: CachePadded::new(AtomicUsize::new(0)),
            mail: (0..nthreads)
                .map(|_| {
                    CachePadded::new(Mailbox {
                        state: AtomicU8::new(IDLE),
                        piece: UnsafeCell::new(Piece {
                            ctx: None,
                            job: 0,
                            phase: 0,
                            depth: 0,
                            nodes: [Lane::<false>::new().stack[0]; MAXD],
                        }),
                    })
                })
                .collect(),
            next_thread_id: AtomicUsize::new(0),
            hungry: CachePadded::new(AtomicUsize::new(0)),
            epoch: CachePadded::new(AtomicU64::new(0)),
            solved: CachePadded::new(AtomicU64::new(0)),
            spare: CachePadded::new(Mutex::new(Vec::new())),
            bufs: CachePadded::new(Mutex::new(Vec::new())),
            counters: Mutex::new([0; NCOUNT]),
            trace: std::env::var_os("CUBE_TRACE").is_some(),
            trace_out: Mutex::new(String::new()),
            trace_bits: std::env::var("CUBE_TRACE")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            idle_ns: AtomicU64::new(0),
            started: Instant::now(),
            progress: None,
            first_pass_span: FIRST_PASS_SPAN,
            #[cfg(test)]
            pause_after_publish: false,
            atm: Box::new(crate::pool::Shared::new(max_active, nthreads)),
            stm: Box::new(crate::pool::Shared::new(max_active, nthreads)),
            cw: Box::new(crate::pool::Shared::new(max_active, nthreads)),
        }
    }

    /// The same pool, which tells `progress` how its search goes.
    #[must_use]
    pub fn with_progress(mut self, progress: Option<&'a Progress>) -> Pool<'a> {
        self.progress = progress;
        self
    }

    /// `run` in ATM, STM or CW, whose state is `shared`, for one solution or for
    /// all of them.
    fn run_shared<L: for<'r> crate::pool::Lane<Rules<'r> = Solver<'r>, Move = u8>>(
        &self,
        shared: &crate::pool::Shared<L>,
        solver: &Solver,
        nlanes: usize,
        stop: &AtomicBool,
        output: crate::pool::Output<u8>,
    ) -> Stats {
        let source = crate::pool::Source {
            cubes: self.cubes,
            next: &self.next,
            progress: self.progress,
        };
        let (work, counts) = shared.run(solver, source, nlanes, stop, output);
        let mut counters = self.counters.lock();
        for (i, count) in [
            (C_ROUNDS, counts.rounds),
            (C_VISITS, counts.visits),
            (C_JOBS, counts.jobs),
            (C_FRESH, counts.fresh),
            (C_PIECES, counts.pieces),
            (C_SPLITS, counts.splits),
            (C_DONATED, counts.donated),
            (C_BUILDS, counts.builds),
            (C_IDLE, counts.idle_waits),
        ] {
            counters[i] += count;
        }
        work
    }

    /// `run` for all solutions of each cube (`mode`; all threads of a pool
    /// with the same one), in the solver's metric: the lists go to
    /// `AllMode::done`.
    fn run_all(&self, solver: &Solver, nlanes: usize, stop: &AtomicBool, mode: &AllMode) {
        match solver.metric() {
            Metric::Htm => self.run_all_metric::<false>(solver, nlanes, stop, mode),
            Metric::Qtm => self.run_all_metric::<true>(solver, nlanes, stop, mode),
            Metric::Atm => {
                let output = crate::pool::Output::All(&mode.options, mode.done);
                self.run_shared(&self.atm, solver, nlanes, stop, output);
            }
            Metric::Stm => {
                let output = crate::pool::Output::All(&mode.options, mode.done);
                self.run_shared(&self.stm, solver, nlanes, stop, output);
            }
            Metric::Cw => {
                let output = crate::pool::Output::All(&mode.options, mode.done);
                self.run_shared(&self.cw, solver, nlanes, stop, output);
            }
        }
    }

    /// `run_all` in QTM if `QTM`, else in HTM: `run_metric` with a worker
    /// for all solutions.
    fn run_all_metric<const QTM: bool>(
        &self,
        solver: &Solver,
        nlanes: usize,
        stop: &AtomicBool,
        mode: &AllMode,
    ) {
        let id = self.next_thread_id.fetch_add(1, Relaxed);
        let mut worker = Worker::<QTM, true>::new(self, solver, nlanes, id, Output::All(mode));
        worker.run(stop);
        self.add_counts(&worker.counts);
    }

    /// The next thread's id. The first `WARM_BUFFERS` threads make the
    /// buffers of a cube and of a staged build for later.
    fn next_thread(&self) -> usize {
        let id = self.next_thread_id.fetch_add(1, Relaxed);
        if id < WARM_BUFFERS {
            let inner = Inner::touched();
            let mut bufs = Bufs::sized();
            bufs.pooled = true;
            self.spare.lock().push(inner);
            self.bufs.lock().push(bufs);
        }
        id
    }

    /// Add a thread's event counters.
    fn add_counts(&self, counts: &[u64; NCOUNT]) {
        let mut counters = self.counters.lock();
        for (sum, count) in counters.iter_mut().zip(counts) {
            *sum += count;
        }
    }

    /// Work on the pool with `nlanes` interleaved lanes until all cubes are
    /// solved or `stop` is set. Calls `done(index, solution, stats,
    /// seconds)` (see `Done`) for the cubes whose last worker is this thread.
    /// The search is in the solver's metric (all threads of a pool use the
    /// same solver).
    ///
    /// Returns the search work of this thread's lanes (nodes and lookups).
    /// It also counts the jobs that `stop` cut short, whose cubes are never
    /// reported to `done`: `bench tune` measures the search speed with it.
    pub fn run(
        &self,
        solver: &Solver,
        nlanes: usize,
        stop: &AtomicBool,
        mut done: impl FnMut(usize, Option<Vec<u8>>, Stats, f64),
    ) -> Stats {
        match solver.metric() {
            Metric::Htm => self.run_metric::<false>(solver, nlanes, stop, done),
            Metric::Qtm => self.run_metric::<true>(solver, nlanes, stop, done),
            Metric::Atm => {
                let output = crate::pool::Output::One(&mut done);
                self.run_shared(&self.atm, solver, nlanes, stop, output)
            }
            Metric::Stm => {
                let output = crate::pool::Output::One(&mut done);
                self.run_shared(&self.stm, solver, nlanes, stop, output)
            }
            Metric::Cw => {
                let output = crate::pool::Output::One(&mut done);
                self.run_shared(&self.cw, solver, nlanes, stop, output)
            }
        }
    }

    /// `run` in QTM if `QTM`, else in HTM.
    fn run_metric<const QTM: bool>(
        &self,
        solver: &Solver,
        nlanes: usize,
        stop: &AtomicBool,
        mut done: impl FnMut(usize, Option<Vec<u8>>, Stats, f64),
    ) -> Stats {
        let id = self.next_thread();
        let mut worker = Worker::<QTM>::new(self, solver, nlanes, id, Output::One(&mut done));
        worker.run(stop);
        self.add_counts(&worker.counts);
        worker.work()
    }

    /// Event counters of the finished threads, e.g. for tuning: rounds, the
    /// mean number of active lanes per round, jobs started, ...
    #[expect(clippy::cast_precision_loss, reason = "a ratio of counts")]
    pub fn counters(&self) -> String {
        let counts = *self.counters.lock();
        let mut out = format!(
            "active lanes/round {:.2}",
            counts[C_VISITS] as f64 / counts[C_ROUNDS].max(1) as f64
        );
        out.extend(
            COUNT_NAMES
                .iter()
                .zip(counts)
                .map(|(name, count)| format!(" {name} {count}")),
        );
        out
    }

    /// Make sure `ctx` is on the open list (new jobs or build tasks).
    fn publish(&self, ctx: &Arc<CubeCtx>) {
        let mut open = self.open.write();
        // Drop the cubes with nothing left to claim (else nobody may: when
        // no lane is idle).
        if open.len() >= 64 && open.len().is_power_of_two() {
            open.retain(keep_open);
        }
        // (`listed` changes only under the write lock.)
        if !ctx.rarely_written.listed.load(Relaxed) {
            ctx.rarely_written.listed.store(true, Relaxed);
            open.push(ctx.clone());
        }
        self.open_count.store(open.len(), Relaxed);
        drop(open);
        self.epoch.fetch_add(1, Release);
    }

    /// The oldest cube with unclaimed jobs (`task`: build tasks).
    fn find_open(&self, task: bool) -> Option<Arc<CubeCtx>> {
        if self.open_count.load(Relaxed) == 0 {
            return None;
        }
        let open = self.open.read();
        let mut dead = 0;
        let mut found = None;
        for ctx in open.iter() {
            if !ctx.open() {
                dead += 1;
                continue;
            }
            let wanted = if task {
                ctx.task_unclaimed()
            } else {
                ctx.unclaimed() > 0
            };
            if wanted {
                found = Some(ctx.clone());
                break;
            }
        }
        drop(open);
        if dead > 0 {
            // (Not a try: under the read locks of the threads looking for
            // work it would rarely succeed, and the dead cubes would keep
            // them all taking the lock.)
            let mut open = self.open.write();
            open.retain(keep_open);
            self.open_count.store(open.len(), Relaxed);
        }
        found
    }

    /// Buffers for a staged build.
    fn take_bufs(&self) -> Bufs {
        let mut bufs = self.bufs.lock().pop().unwrap_or_else(Bufs::sized);
        bufs.pooled = true;
        bufs
    }

    /// Give back the buffers of a staged build (if any).
    fn put_bufs(&self, bufs: Bufs) {
        if bufs.pooled {
            self.bufs.lock().push(bufs);
        }
    }

    /// Few cubes in progress (each to be shared by many threads).
    fn few(&self) -> bool {
        self.active.load(Relaxed) * FEW <= self.nthreads as usize
    }

    fn finished(&self) -> bool {
        self.no_fresh.load(Acquire) && self.active.load(Acquire) == 0
    }
}

impl Drop for Pool<'_> {
    fn drop(&mut self) {
        if self.trace {
            let out = std::mem::take(&mut *self.trace_out.lock());
            eprint!("{out}");
            let wall = self.started.elapsed().as_secs_f64();
            #[expect(clippy::cast_precision_loss, reason = "trace output")]
            let idle = self.idle_ns.load(Relaxed) as f64 * 1e-9;
            eprintln!(
                "trace pool wall {wall:.6} s, idle {:.1}% of thread time",
                idle / (wall * f64::from(self.nthreads)) * 100.0
            );
        }
    }
}

/// `retain` predicate of the open list: drops (and unlists) the cubes with
/// nothing left to claim.
fn keep_open(ctx: &Arc<CubeCtx>) -> bool {
    let keep = ctx.open();
    if !keep {
        ctx.rarely_written.listed.store(false, Relaxed);
    }
    keep
}

/// Solve all cubes of `cubes` (until it returns None) with `threads` threads
/// of `nlanes` lanes, at most `max_active` cubes at a time; `done` is called
/// once per cube (from any thread; see `Done`).
///
/// # Errors
/// If a thread cannot be started (the others are stopped), or panicked.
pub fn solve_all(
    solver: &Solver,
    cubes: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
    threads: usize,
    nlanes: usize,
    max_active: usize,
    done: &(dyn Fn(usize, Option<Vec<u8>>, Stats, f64) + Sync),
) -> std::io::Result<()> {
    let pool = Pool::new(cubes, max_active, threads);
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let mut spawned = Vec::with_capacity(threads.max(1));
        let mut result = Ok(());
        for _ in 0..threads.max(1) {
            match std::thread::Builder::new()
                .spawn_scoped(scope, || pool.run(solver, nlanes, &stop, done))
            {
                Ok(thread) => spawned.push(thread),
                Err(error) => {
                    stop.store(true, Relaxed);
                    result = Err(error);
                    break;
                }
            }
        }
        for thread in spawned {
            if thread.join().is_err() {
                result = Err(std::io::Error::other("a share thread panicked"));
            }
        }
        result
    })
}

/// List every distinct solution of each cube of `cubes` (until it returns
/// None) within the limits of `options` (`crate::solutions`: all optimal
/// ones, or up to some moves more), with `threads` threads of `nlanes`
/// lanes and at most `max_active` cubes at a time (1: all threads on one
/// cube); `done` is called once per cube (from any thread; see `AllDone`).
/// In the solver's metric.
///
/// The share mode's search, with these differences: a solution is recorded
/// and its job goes on; every iteration runs to its end, up to the limit;
/// each iteration runs alone, on whole jobs (no first pass, no split
/// iterations); of the symmetric-start filter only `keep`, each solution
/// recorded with its images under the cube's symmetries.
///
/// A cube whose `Options::time_limit` is up is reported with what was
/// found (`Solutions::stopped`). Once `Options::cancel` is set, the cubes in
/// progress are reported so (every started cube is reported once), and no
/// further cube is started (those are not reported at all).
///
/// # Errors
/// If a worker thread panicked.
pub fn all_solutions(
    solver: &Solver,
    cubes: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
    threads: usize,
    nlanes: usize,
    max_active: usize,
    options: &Options,
    done: &AllDone,
) -> Result<(), crate::parallel::WorkerPanicked> {
    let mode = AllMode {
        options: *options,
        done,
        lists: Mutex::new(BTreeMap::new()),
    };
    let pool = Pool::new(cubes, max_active, threads).with_progress(options.progress);
    // (The pool's `stop` is the cancel flag: the round loop reads it once
    // per round, as in a search for one solution.)
    let never = AtomicBool::new(false);
    let stop = options.cancel.unwrap_or(&never);
    crate::parallel::on_threads(threads, |_| pool.run_all(solver, nlanes, stop, &mode))?;
    // After a cancel, a started cube may be left that no thread was working
    // on at that moment (between two iterations of a cube of a batch, which
    // threads leave and join): its list is reported here, as cancelled.
    // (Without a cancel every cube was reported, and none is left.)
    let left = std::mem::take(&mut *mode.lists.lock());
    for (index, mut list) in left {
        list.stop(Stopped::Cancelled);
        done(index, list.finish(), Stats::default(), 0.0);
    }
    Ok(())
}

/// A thread's share of a cube: jobs claimed and the stats of its lanes.
struct Local {
    ctx: Arc<CubeCtx>,
    /// Claimed jobs not yet started: `next..end`.
    next: u32,
    end: u32,
    /// Claimed jobs and received pieces not yet finished.
    pending: u32,
    /// Jobs and pieces to count down from `outstanding` once none is
    /// pending.
    claimed: u64,
    /// The same per phase of a first pass (`Inner::phases`), counted down
    /// from `CubeCtx::phase_left`.
    phase_pending: [u32; MAX_PHASES],
    phase_claimed: [u64; MAX_PHASES],
    nodes: u64,
    lookups: u64,
    /// Not told yet (`Worker::tell_work`).
    untold_nodes: u64,
    untold_jobs: u64,
}

/// A lane of a worker, and the job it runs.
struct SharedLane<const QTM: bool, const ALL: bool = false> {
    lane: Lane<QTM, ALL>,
    /// `Worker::locals` slot of the cube of the current job (`NO_SLOT` if
    /// idle).
    slot: usize,
    /// Index of the current job in the cube's job list, and (trace) its
    /// claim entry.
    job: u32,
    entry: u32,
    /// The root children of a run that records its job's lead (0: none).
    lead_children: u32,
    /// The job's tree is shared with other lanes (split, donated or a
    /// piece): its statistic is added atomically.
    split: bool,
    /// The phase of the job's entry (`Inner::phases`; 0 in other
    /// iterations).
    phase: u8,
    /// The lane's node count at the start of the job, and the rounds started
    /// by then (`C_ROUNDS`): each round after it, up to the one in which the
    /// job ends, visits the lane once and resolves one lookup.
    nodes_at_start: u64,
    start_round: u64,
    /// (trace) When the job (or piece) started.
    started: Instant,
}

impl<const QTM: bool, const ALL: bool> SharedLane<QTM, ALL> {
    fn new() -> Self {
        let mut lane = Lane::new();
        lane.shared = true;
        // (The slot of its job.)
        lane.jobs.push(Job::root(0, 0));
        SharedLane {
            lane,
            slot: NO_SLOT,
            job: 0,
            entry: 0,
            lead_children: 0,
            split: false,
            phase: 0,
            nodes_at_start: 0,
            start_round: 0,
            started: Instant::now(),
        }
    }
}

/// A thread of a pool: its lanes, and its share of the cubes it works on;
/// in QTM if `QTM`, for all solutions of each cube if `ALL`
/// (`Pool::run_all`).
struct Worker<'w, 'a, const QTM: bool, const ALL: bool = false> {
    pool: &'w Pool<'a>,
    solver: &'w Solver<'w>,
    /// Mailbox index (none if beyond `Pool::nthreads`).
    id: usize,
    output: Output<'w>,
    /// The active lanes are `lanes[..active_lanes]`.
    lanes: Vec<SharedLane<QTM, ALL>>,
    active_lanes: usize,
    /// The cubes this thread works on, by slot (`SharedLane::slot`).
    locals: Vec<Option<Local>>,
    /// The buffers of its serial builds and build tasks.
    bufs: Bufs,
    /// `Pool::epoch` when idle lanes last looked for work.
    epoch: u64,
    /// `Pool::solved` when the lanes were last checked for solved cubes.
    solved: u64,
    /// No split attempt before round `split_wait` (after failures).
    split_wait: u32,
    split_backoff: u32,
    /// No donation attempt before round `donate_wait` (after failures).
    donate_wait: u32,
    donate_backoff: u32,
    /// Event counters (`COUNT_NAMES`), summed into the pool's at the end.
    counts: [u64; NCOUNT],
}

/// Fewer cubes in progress than threads / `FEW` build in stages, and their
/// threads stay with them.
const FEW: usize = 8;
/// Most cubes a thread stays with (`Worker::keep`).
const KEEP: usize = 2;

#[cfg(test)]
mod tests {
    use super::build::ST_KEYS;
    use super::leads::{
        lead_bucket, lead_fields, lead_of, lead_word, run_children, run_job, tight_job, LEAD_SHARE,
    };
    use super::sort::{sort_key, sort_serial, sort_setup, sort_stage_done, sort_task};
    use super::*;
    use crate::cubie::Move;
    use crate::lanes::jobs::{moves_after, sort_jobs};
    use crate::lanes::stats::quantize;
    use crate::solver::ALL_MOVES;
    use crate::tables::{Cocsep, H48Table};
    use std::sync::OnceLock;

    /// A tiny search: corner depths cut at 4 moves and an empty table of
    /// base 2.
    fn tiny_solver() -> Solver<'static> {
        static TABLES: OnceLock<(Cocsep, H48Table)> = OnceLock::new();
        let (corners, table) =
            TABLES.get_or_init(|| (Cocsep::truncated(4), H48Table::zeroed(0, 2)));
        Solver::new(corners, table)
    }

    /// `count` scrambles of random moves (`length(i)` for the i-th).
    fn scrambles(seed: u64, count: usize, length: impl Fn(usize) -> usize) -> Vec<CubieCube> {
        let mut rng = crate::cubie::Rng(seed);
        let mut scramble = |i| {
            let moves: Vec<u8> = (0..length(i))
                .map(|_| u8::try_from(rng.below(18)).unwrap())
                .collect();
            CubieCube::SOLVED.apply_moves(&moves).unwrap()
        };
        (0..count).map(&mut scramble).collect()
    }

    /// Call `work` on `threads` threads. A panic sets `stop` (else the other
    /// threads could wait for its jobs forever and the test would hang).
    fn on_pool_threads(threads: usize, stop: &AtomicBool, work: impl Fn() + Sync) {
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    let work = std::panic::AssertUnwindSafe(&work);
                    if let Err(panic) = std::panic::catch_unwind(work) {
                        stop.store(true, Relaxed);
                        std::panic::resume_unwind(panic);
                    }
                });
            }
        });
    }

    /// List the solutions of `cubes` on a pool of (threads, lanes, cubes in
    /// progress): the lists reported for each cube, and the pool's event
    /// counters.
    fn lists_with_pool(
        solver: &Solver,
        cubes: &[CubieCube],
        (threads, nlanes, max_active): (usize, usize, usize),
        options: Options,
    ) -> (Vec<Vec<Solutions>>, [u64; NCOUNT]) {
        let get = |i: usize| cubes.get(i).copied();
        let reports = Mutex::new(vec![Vec::new(); cubes.len()]);
        let done = |i: usize, list: Solutions, _: Stats, _: f64| {
            reports.lock()[i].push(list);
        };
        let mode = AllMode {
            options,
            done: &done,
            lists: Mutex::new(BTreeMap::new()),
        };
        let pool = Pool::new(&get, max_active, threads);
        let stop = AtomicBool::new(false);
        on_pool_threads(threads, &stop, || {
            pool.run_all(solver, nlanes, &stop, &mode);
        });
        assert!(mode.lists.lock().is_empty(), "a list was not reported");
        let counts = *pool.counters.lock();
        (reports.into_inner(), counts)
    }

    /// Solve `cubes` with a pool of `threads` threads of `nlanes` lanes and at
    /// most `max_active` cubes in progress; checks each cube is reported once.
    fn solve_with_pool(
        solver: &Solver,
        cubes: &[CubieCube],
        threads: usize,
        nlanes: usize,
        max_active: usize,
        pause_after_publish: bool,
    ) -> Vec<Vec<u8>> {
        solve_with_pool_counted(solver, cubes, (threads, nlanes, max_active), |pool| {
            pool.pause_after_publish = pause_after_publish;
        })
        .0
    }

    /// `solve_with_pool` with (threads, lanes, cubes in progress) and a
    /// change to the pool's settings; also returns its event counters.
    fn solve_with_pool_counted(
        solver: &Solver,
        cubes: &[CubieCube],
        (threads, nlanes, max_active): (usize, usize, usize),
        settings: impl FnOnce(&mut Pool),
    ) -> (Vec<Vec<u8>>, [u64; NCOUNT]) {
        let get = |i: usize| cubes.get(i).copied();
        let mut pool = Pool::new(&get, max_active, threads);
        settings(&mut pool);
        let solutions = Mutex::new(vec![None; cubes.len()]);
        let stop = AtomicBool::new(false);
        on_pool_threads(threads, &stop, || {
            pool.run(solver, nlanes, &stop, |i, solution, _, _| {
                let mut all = solutions.lock();
                assert!(all[i].is_none(), "cube {i} reported twice");
                all[i] = Some(solution);
            });
        });
        let solutions = solutions.into_inner();
        let solutions = solutions
            .into_iter()
            .enumerate()
            .map(|(i, s)| {
                s.flatten()
                    .unwrap_or_else(|| panic!("cube {i} not reported or solved"))
            })
            .collect();
        let counts = *pool.counters.lock();
        (solutions, counts)
    }

    /// A fresh cube solved and reported by other threads as soon as it is
    /// published is still handled by its creator (which must have joined it).
    #[test]
    fn share_fresh_cube_solved_by_others_at_once() {
        let solver = tiny_solver();
        let cubes: Vec<CubieCube> = (0..6)
            .map(|m| CubieCube::SOLVED.apply_move(Move::ALL[3 * m]))
            .collect();
        for (threads, max_active) in [(4, 1), (3, 2)] {
            let solutions = solve_with_pool(&solver, &cubes, threads, 1, max_active, true);
            for (cube, solution) in cubes.iter().zip(&solutions) {
                assert_eq!(cube.apply_moves(solution), Some(CubieCube::SOLVED));
                assert_eq!(solution.len(), 1);
            }
        }
    }

    /// Tracing must finish reading the old builder state before another
    /// worker can finish its jobs and rebuild the next iteration.
    #[test]
    fn share_trace_publication_with_immediate_workers() {
        let solver = tiny_solver();
        let cubes = [
            CubieCube::SOLVED
                .apply_moves(&[0, 6, 12, 3, 9, 15])
                .unwrap(),
            CubieCube::SOLVED
                .apply_moves(&[6, 0, 12, 9, 3, 15, 1])
                .unwrap(),
        ];
        let optimal: Vec<_> = cubes
            .iter()
            .map(|c| solver.solve(c).0.unwrap().len())
            .collect();
        let (solutions, _) = solve_with_pool_counted(&solver, &cubes, (3, 2, 1), |pool| {
            pool.trace = true;
            pool.trace_bits = TRACE_TASKS | TRACE_COUNTERS;
            pool.first_pass_span = 0;
            pool.pause_after_publish = true;
        });
        for ((cube, solution), length) in cubes.iter().zip(&solutions).zip(optimal) {
            assert_eq!(cube.apply_moves(solution), Some(CubieCube::SOLVED));
            assert_eq!(solution.len(), length);
        }
    }

    /// Work sharing over a tiny search (claims, builds, splits, donations,
    /// cube hand-over): every cube reported once, as short as `Solver::solve`.
    #[test]
    fn share_protocol_with_tiny_search() {
        // Corner depths cut at 4 and base 2: lookups at remaining depth <= 6,
        // where local splits (4) and donations (5) happen; jobs from target 6.
        let solver = tiny_solver();
        let count = if cfg!(miri) { 5 } else { 64 };
        let cubes = scrambles(77, count, |i| i % 7);
        let optimal: Vec<usize> = cubes
            .iter()
            .map(|c| solver.solve(c).0.unwrap().len())
            .collect();
        // (threads, lanes per thread, cubes in progress)
        let configs: &[(usize, usize, usize)] = if cfg!(miri) {
            &[(3, 2, usize::MAX), (2, 1, 1)]
        } else {
            &[
                (2, 1, 1),
                (3, 2, usize::MAX),
                (4, 3, 2),
                (5, 1, 1),
                (8, 2, 3),
                (16, 1, 4),
            ]
        };
        for &(threads, nlanes, max_active) in configs {
            let solutions = solve_with_pool(&solver, &cubes, threads, nlanes, max_active, false);
            for (i, (cube, solution)) in cubes.iter().zip(&solutions).enumerate() {
                assert_eq!(
                    cube.apply_moves(solution),
                    Some(CubieCube::SOLVED),
                    "cube {i}"
                );
                assert_eq!(
                    solution.len(),
                    optimal[i],
                    "cube {i}: {threads} threads, {nlanes} lanes, {max_active} cubes"
                );
            }
        }
    }

    /// `Pool::run` returns the search work of its thread's lanes, which
    /// `bench tune` measures speed with: over a batch solved to the end,
    /// the threads' work adds up to exactly the nodes and lookups of the
    /// cubes' own statistics (every job's work goes to its cube when the
    /// job ends); a thread that finds `stop` set returns none.
    #[test]
    fn share_run_returns_the_work_of_its_lanes() {
        let solver = tiny_solver();
        let count = if cfg!(miri) { 5 } else { 48 };
        let cubes = scrambles(78, count, |i| i % 7);
        let get = |i: usize| cubes.get(i).copied();
        let configs: &[(usize, usize, usize)] = if cfg!(miri) {
            &[(2, 2, usize::MAX)]
        } else {
            &[(1, 1, 1), (1, 6, usize::MAX), (3, 2, usize::MAX), (4, 3, 1)]
        };
        for &(threads, nlanes, max_active) in configs {
            let pool = Pool::new(&get, max_active, threads);
            let stop = AtomicBool::new(false);
            let reported = Mutex::new(Stats::default());
            let work = Mutex::new(Stats::default());
            std::thread::scope(|scope| {
                for _ in 0..threads {
                    scope.spawn(|| {
                        let done = |_: usize, _: Option<Vec<u8>>, stats: Stats, _: f64| {
                            let mut sum = reported.lock();
                            sum.nodes += stats.nodes;
                            sum.lookups += stats.lookups;
                        };
                        let own = pool.run(&solver, nlanes, &stop, done);
                        let mut sum = work.lock();
                        sum.nodes += own.nodes;
                        sum.lookups += own.lookups;
                    });
                }
            });
            let (reported, work) = (reported.into_inner(), work.into_inner());
            let what = format!("{threads} threads, {nlanes} lanes, {max_active} cubes");
            assert!(reported.nodes > 0 && reported.lookups > 0, "{what}");
            assert_eq!(work.nodes, reported.nodes, "{what}: nodes");
            assert_eq!(work.lookups, reported.lookups, "{what}: lookups");
        }
        // Stopped before the start: no work.
        let pool = Pool::new(&get, 1, 1);
        let stop = AtomicBool::new(true);
        let own = pool.run(&solver, 2, &stop, |_, _, _, _| {});
        assert_eq!((own.nodes, own.lookups), (0, 0));
    }

    /// All solutions (`all_solutions`) with work sharing over a tiny search,
    /// as `share_protocol_with_tiny_search`: every cube is reported once,
    /// with the list of `Solver::all_solutions` (which the integration
    /// tests check against brute force), whatever the threads, lanes and
    /// cubes in progress; and jobs were split between lanes and threads
    /// while solutions were being recorded.
    #[test]
    fn share_all_solutions_with_tiny_search() {
        let solver = tiny_solver();
        let (count, longest, plus) = if cfg!(miri) { (4, 3, 1) } else { (30, 5, 2) };
        let cubes = scrambles(78, count, |i| i % longest);
        let options = Options::plus(plus);
        let want: Vec<Solutions> = cubes
            .iter()
            .map(|cube| solver.all_solutions(cube, &options).0)
            .collect();
        assert!(want.iter().all(|list| !list.solutions.is_empty()));
        // (threads, lanes per thread, cubes in progress)
        let configs: &[(usize, usize, usize)] = if cfg!(miri) {
            &[(3, 2, usize::MAX), (2, 1, 1)]
        } else {
            &[
                (1, 3, 1),
                (2, 1, 1),
                (3, 2, usize::MAX),
                (4, 3, 2),
                (8, 2, 1),
                (16, 1, 4),
            ]
        };
        let mut counts = [0u64; NCOUNT];
        for &(threads, nlanes, max_active) in configs {
            let shape = (threads, nlanes, max_active);
            let (reports, counted) = lists_with_pool(&solver, &cubes, shape, options);
            for (sum, count) in counts.iter_mut().zip(counted) {
                *sum += count;
            }
            for (i, (lists, want)) in reports.iter().zip(&want).enumerate() {
                assert_eq!(
                    lists[..],
                    *std::slice::from_ref(want),
                    "cube {i}: {threads} threads, {nlanes} lanes, {max_active} cubes"
                );
            }
        }
        if !cfg!(miri) {
            assert!(counts[C_BUILDS] > 0 && counts[C_JOBS] > 0, "{counts:?}");
            assert!(counts[C_SPLITS] > 0 && counts[C_PIECES] > 0, "{counts:?}");
        }
    }

    /// `Progress` follows a list: every length up to the limit is told with
    /// all of its jobs, and the nodes and solutions add up.
    #[test]
    fn progress_follows_a_list() {
        let solver = tiny_solver();
        let limit = if cfg!(miri) { 3 } else { 6 };
        for cube in scrambles(80, 3, |i| i + 1) {
            let progress = Progress::new();
            let options = Options {
                progress: Some(&progress),
                ..Options::max_length(limit)
            };
            let result = Mutex::new(None);
            let done = |_: usize, list: Solutions, stats: Stats, _: f64| {
                *result.lock() = Some((list, stats));
            };
            let get = |i: usize| (i == 0).then_some(cube);
            all_solutions(&solver, &get, 3, 2, 1, &options, &done).unwrap();
            let (list, stats) = result.into_inner().unwrap();
            let view = progress.read();
            let targets: Vec<u8> = view.depths.iter().map(|depth| depth.target).collect();
            assert!(
                targets.iter().copied().eq(targets[0]..=limit),
                "{targets:?}"
            );
            assert_eq!(view.nodes, stats.nodes);
            assert_eq!(view.listed, list.solutions.len() as u64);
            assert!((view.share - 1.0).abs() < 1e-9, "{}", view.share);
        }
    }

    /// The cubes of the tests of lists that end early (`share_lists_*`),
    /// what is listed and the whole lists (`Solver::all_solutions`, which
    /// the integration tests check against brute force): scrambles of 0 to
    /// 3 random moves with every solution of at most 6 moves, over a tiny
    /// search (as `share_protocol_with_tiny_search`: the iteration of 6
    /// moves runs on jobs, the ones below are split between lanes and
    /// threads). Under Miri: 4 scrambles of 0 to 2 moves, up to 3 moves.
    fn early_lists(solver: &Solver) -> (Vec<CubieCube>, Options<'static>, Vec<Solutions>) {
        let (count, longest, limit) = if cfg!(miri) { (4, 3, 3) } else { (8, 4, 6) };
        let cubes = scrambles(79, count, |i| (i + 2) % longest);
        let options = Options::max_length(limit);
        let whole: Vec<Solutions> = cubes
            .iter()
            .map(|cube| solver.all_solutions(cube, &options).0)
            .collect();
        assert!(whole.iter().all(|list| !list.solutions.is_empty()));
        (cubes, options, whole)
    }

    /// The pool shapes of the tests of lists that end early: (threads,
    /// lanes per thread, cubes in progress).
    fn early_shapes() -> &'static [(usize, usize, usize)] {
        if cfg!(miri) {
            &[(3, 2, usize::MAX), (2, 1, 1)]
        } else {
            &[
                (1, 3, 1),
                (2, 1, 1),
                (3, 2, usize::MAX),
                (4, 3, 2),
                (8, 2, 1),
                (16, 1, 4),
            ]
        }
    }

    /// Check the list of `cube` from a search that may have ended early
    /// (the clock, the cancel flag) against `whole`, its whole list for the
    /// same limits: every solution replays, is in canonical form without a
    /// detour and within the limit, each once and in order, and is one of
    /// the whole list's; all those of at most `complete_length` moves are
    /// there; and a list that did not end early is the whole one.
    fn check_early_list(what: &str, cube: &CubieCube, list: &Solutions, whole: &Solutions) {
        let htm = crate::metric::Metric::Htm;
        for solution in &list.solutions {
            assert_eq!(
                cube.apply_moves(solution),
                Some(CubieCube::SOLVED),
                "{what}: {solution:?} does not solve the cube"
            );
            assert_eq!(
                crate::solutions::canonical(htm, solution).as_ref(),
                Some(solution),
                "{what}: {solution:?} is no solution of its length"
            );
            assert!(
                solution.len() <= usize::from(list.max_length),
                "{what}: {solution:?} is too long"
            );
            assert!(
                whole.solutions.contains(solution),
                "{what}: {solution:?} is not in the whole list"
            );
        }
        let key = |solution: &Vec<u8>| (solution.len(), solution.clone());
        assert!(
            list.solutions.windows(2).all(|w| key(&w[0]) < key(&w[1])),
            "{what}: not in order, or a solution twice"
        );
        assert!(!list.truncated, "{what}: truncated");
        let complete = usize::from(list.complete_length);
        let up_to = |list: &Solutions| -> Vec<Vec<u8>> {
            let short = |solution: &&Vec<u8>| solution.len() <= complete;
            list.solutions.iter().filter(short).cloned().collect()
        };
        assert_eq!(up_to(list), up_to(whole), "{what}: complete {complete}");
        if list.stopped.is_none() {
            assert_eq!(list, whole, "{what}: not stopped");
        } else {
            assert!(list.complete_length <= whole.max_length, "{what}");
        }
    }

    /// A time limit on lists (`Options::time_limit`, `Worker::time_limit_all`)
    /// with work sharing over a tiny search, in batches and one cube at a
    /// time: every cube is reported once, with a list that says whether the
    /// clock stopped it and that holds what was found (`check_early_list`).
    /// With no time at all every cube that is searched is stopped when its
    /// first job ends (by whichever thread ends it, several at once in a
    /// batch); with a little time, some are stopped later, in iterations
    /// that several lanes and threads share (their jobs are dropped as
    /// those of a solved cube, `cancel_done`), and some may finish. (No
    /// assertion depends on how long anything takes.)
    #[test]
    fn share_lists_stop_at_the_time_limit() {
        use std::time::Duration;
        let solver = tiny_solver();
        let (cubes, options, whole) = early_lists(&solver);
        let limits: &[Duration] = if cfg!(miri) {
            &[Duration::ZERO, Duration::from_millis(30)]
        } else {
            &[
                Duration::ZERO,
                Duration::from_micros(100),
                Duration::from_millis(2),
            ]
        };
        for &limit in limits {
            let options = options.with_time_limit(limit);
            for &(threads, nlanes, max_active) in early_shapes() {
                let shape = (threads, nlanes, max_active);
                let (reports, _) = lists_with_pool(&solver, &cubes, shape, options);
                for (i, lists) in reports.iter().enumerate() {
                    let what = format!(
                        "limit {limit:?}, cube {i}: {threads} threads, {nlanes} lanes, \
                         {max_active} cubes"
                    );
                    let [list] = &lists[..] else {
                        panic!("{what}: reported {} times", lists.len());
                    };
                    check_early_list(&what, &cubes[i], list, &whole[i]);
                    assert_ne!(list.stopped, Some(Stopped::Cancelled), "{what}");
                    assert_eq!(list.max_length, whole[i].max_length, "{what}");
                    if limit.is_zero() {
                        // (Stopped at the end of its first job, before its
                        // first iteration can end; the solved cube is
                        // listed without a search.)
                        let searched = cubes[i] != CubieCube::SOLVED;
                        assert_eq!(list.stopped.is_some(), searched, "{what}");
                        assert!(!searched || list.complete_length < whole[i].max_length);
                    }
                }
            }
        }
    }

    /// The cancel flag on lists (`Options::cancel`, through `all_solutions`
    /// as the binaries call it: `Worker::cancel_all`, the pool's `stop`),
    /// with work sharing over a tiny search: set from the start (no cube is
    /// taken), set by the thread that takes a cube of the batch, and set by
    /// another thread once the first cube is taken. Every cube that was
    /// taken is reported exactly once (by the last thread that leaves it,
    /// or after the pool returns if no thread held it), the others are not;
    /// a list says whether it was cancelled and holds what was found
    /// (`check_early_list`); and the pool always returns. (No assertion
    /// depends on how long anything takes.)
    #[test]
    fn share_lists_stop_at_cancel() {
        /// When the flag is set.
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Cancel {
            /// Before the pool starts.
            AtStart,
            /// By the thread that takes this cube, as it takes it.
            Taking(usize),
            /// By another thread, once a cube was taken.
            Outside,
        }
        let solver = tiny_solver();
        let (cubes, options, whole) = early_lists(&solver);
        let mut cancelled = 0;
        for when in [
            Cancel::AtStart,
            Cancel::Taking(0),
            Cancel::Taking(cubes.len() / 2),
            Cancel::Outside,
        ] {
            for &(threads, nlanes, max_active) in early_shapes() {
                let cancel = AtomicBool::new(when == Cancel::AtStart);
                let taken: Vec<AtomicBool> = cubes.iter().map(|_| AtomicBool::new(false)).collect();
                let any_taken = AtomicBool::new(false);
                let get = |i: usize| {
                    let cube = cubes.get(i).copied();
                    if cube.is_some() {
                        taken[i].store(true, Relaxed);
                        any_taken.store(true, Relaxed);
                        if when == Cancel::Taking(i) {
                            cancel.store(true, Relaxed);
                        }
                    }
                    cube
                };
                let reports = Mutex::new(vec![Vec::new(); cubes.len()]);
                let done = |i: usize, list: Solutions, _: Stats, _: f64| {
                    reports.lock()[i].push(list);
                };
                let options = options.with_cancel(&cancel);
                std::thread::scope(|scope| {
                    if when == Cancel::Outside {
                        scope.spawn(|| {
                            while !any_taken.load(Relaxed) {
                                std::thread::yield_now();
                            }
                            cancel.store(true, Relaxed);
                        });
                    }
                    all_solutions(&solver, &get, threads, nlanes, max_active, &options, &done)
                        .unwrap();
                });
                let reports = reports.into_inner();
                for (i, lists) in reports.iter().enumerate() {
                    let what = format!(
                        "{when:?}, cube {i}: {threads} threads, {nlanes} lanes, {max_active} cubes"
                    );
                    // (Reported once if it was taken, else not at all.)
                    let was_taken = taken[i].load(Relaxed);
                    assert_eq!(lists.len(), usize::from(was_taken), "{what}: reports");
                    assert!(!(when == Cancel::AtStart && was_taken), "{what}: taken");
                    for list in lists {
                        check_early_list(&what, &cubes[i], list, &whole[i]);
                        assert_ne!(list.stopped, Some(Stopped::Time), "{what}");
                        cancelled += usize::from(list.stopped == Some(Stopped::Cancelled));
                    }
                }
                if let Cancel::Taking(at) = when {
                    assert!(taken[at].load(Relaxed), "{when:?}: cube {at} was not taken");
                }
            }
        }
        // (With searches of millions of nodes: surely some were in progress.)
        assert!(cfg!(miri) || cancelled > 0, "no list was cancelled");
    }

    /// A cube's first pass, for the iterations from its lower bound up to the
    /// first with 3-move jobs (8 here), notes the solutions shorter than its
    /// target too, and reports the shortest when it ends: as short as
    /// `Solver::solve`, also when the pass is shared by lanes and threads.
    #[test]
    fn share_first_pass_reports_the_shortest_solution() {
        let solver = tiny_solver();
        let count = if cfg!(miri) { 3 } else { 40 };
        let cubes = scrambles(91, count, |i| 4 + i % 4);
        let optimal: Vec<usize> = cubes
            .iter()
            .map(|c| solver.solve(c).0.unwrap().len())
            .collect();
        let configs: &[(usize, usize, usize)] = if cfg!(miri) {
            &[(2, 2, 1)]
        } else {
            &[(1, 1, 1), (3, 2, 1), (8, 3, 2), (4, 2, usize::MAX)]
        };
        for &config in configs {
            let (solutions, counts) = solve_with_pool_counted(&solver, &cubes, config, |_| {});
            for (i, (cube, solution)) in cubes.iter().zip(&solutions).enumerate() {
                assert_eq!(
                    cube.apply_moves(solution),
                    Some(CubieCube::SOLVED),
                    "cube {i}"
                );
                assert_eq!(solution.len(), optimal[i], "cube {i}: {config:?}");
            }
            assert!(counts[C_PASS_SOLUTIONS] > 0, "{config:?}: {counts:?}");
            // Without first passes: the same lengths.
            let (solutions, counts) = solve_with_pool_counted(&solver, &cubes, config, |pool| {
                pool.first_pass_span = 0;
            });
            assert_eq!(counts[C_PASS_SOLUTIONS], 0);
            for (i, solution) in solutions.iter().enumerate() {
                assert_eq!(solution.len(), optimal[i], "cube {i}: {config:?}");
            }
        }
    }

    /// `lead_of` as written out per child.
    #[test]
    #[expect(clippy::cast_possible_truncation, reason = "random bits")]
    fn lead_of_matches_scalar_lead() {
        let mut rng = crate::cubie::Rng(5);
        for _ in 0..2000 {
            let children = rng.next_u64() as u32 & ALL_MOVES;
            let mut stats = [0f32; 18];
            for stat in &mut stats {
                let r = rng.next_u64();
                *stat = if r.is_multiple_of(3) {
                    0.0
                } else {
                    f32::from((r >> 8) as u16) * 4.0
                };
            }
            let weighted: Vec<f32> = (0..18)
                .map(|mv| {
                    let weight = if mv / 3 % 2 == 1 { 1.189_207_1 } else { 1.0 };
                    if children >> mv & 1 != 0 {
                        stats[mv] * weight
                    } else {
                        0.0
                    }
                })
                .collect();
            let best = weighted.iter().copied().fold(0f32, f32::max);
            let code = quantize(best);
            let mut group = 0u32;
            for (mv, &stat) in weighted.iter().enumerate() {
                if children >> mv & 1 != 0 && stat >= best * LEAD_SHARE {
                    group |= 1 << mv;
                }
            }
            for face in 0..6 {
                if group >> (3 * face) & 0b101 != 0 {
                    group |= 0b101 << (3 * face);
                }
            }
            let want = if code == 0 {
                0
            } else {
                lead_word(7, code, group & children)
            };
            assert_eq!(
                lead_of(&stats, children, 7),
                want,
                "{stats:?} {children:#x}"
            );
        }
    }

    /// Keep the mutex contended long enough to exercise native park/wake FFI.
    #[test]
    fn mutex_contention_parks_and_wakes() {
        let value = Mutex::new(0);
        let entered = AtomicBool::new(false);
        let held = value.lock();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                entered.store(true, Release);
                *value.lock() += 1;
            });
            while !entered.load(Acquire) {
                std::thread::yield_now();
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            drop(held);
        });
        assert_eq!(*value.lock(), 1);
    }

    /// Run a stage's disjoint tasks concurrently, joining before its barrier.
    /// Reverse atomic claims also vary the task order from the serial builder.
    fn run_sort_stage(inner: &Inner, stage: usize, tasks: usize) {
        let remaining = AtomicUsize::new(tasks);
        std::thread::scope(|scope| {
            for _ in 0..tasks.min(3) {
                scope.spawn(|| {
                    while let Ok(task) =
                        remaining.try_update(Relaxed, Relaxed, |n| n.checked_sub(1))
                    {
                        // SAFETY: each task is claimed once, its output ranges
                        // are disjoint, and every worker joins before the barrier.
                        unsafe { sort_task(inner, stage, task - 1) };
                    }
                });
            }
        });
    }

    /// Sort the jobs of `inner` in stages.
    fn sort_in_stages(inner: &mut Inner) {
        let mut next = Some((ST_KEYS, sort_setup(inner)));
        while let Some((stage, tasks)) = next {
            run_sort_stage(inner, stage, tasks);
            next = sort_stage_done(inner, stage);
        }
    }

    /// A split iteration's staged sort: each job's root children run once,
    /// in its first-part run (a lead of the cube above the threshold: its
    /// group) or its rest run; the first-part runs by decreasing lead
    /// bucket, ties in job order; the rest runs in the order of `sort_key`
    /// (a job without children left has none, unless a bound of it is tight:
    /// its root may branch on the inverse side).
    #[test]
    #[expect(clippy::cast_possible_truncation, reason = "jobs from random bits")]
    fn split_runs_cover_each_child_once() {
        let mut rng = crate::cubie::Rng(23);
        let n = if cfg!(miri) { 9000 } else { 30000 };
        let tag = 5;
        let mut inner = Inner::touched();
        inner.jobs = (0..n)
            .map(|i| {
                let r = rng.next_u64();
                Job {
                    moves: [0, 3, 6, (r % 18) as u8],
                    len: 4,
                    cost: 4,
                    normal_bound: (i % 13) as u8,
                    inverse_bound: ((r >> 8) % 12) as u8,
                    stat: 0.0,
                }
            })
            .collect();
        inner.stats.clear();
        inner.stats.resize_with(n, || AtomicU32::new(0));
        for i in 0..n {
            let r = rng.next_u64();
            let allowed = moves_after(&inner.jobs[i]);
            let stat = f32::from((r >> 40) as u16 % 1000);
            inner.stats[i].store(stat.to_bits(), Relaxed);
            let code = 48 + (r >> 8) as u8 % 150;
            let group = (r >> 20) as u32 & allowed | 1 << allowed.trailing_zeros();
            let lead = match r % 10 {
                0 => 0,
                1 => lead_word(tag + 1, code, group),
                // (all children in the group: no rest run)
                2 => lead_word(tag, code, allowed),
                _ => lead_word(tag, code, group),
            };
            inner.leads[i].store(lead, Relaxed);
        }
        inner.target = 16;
        inner.split = true;
        inner.read_tag = tag;
        inner.b = Bufs::sized();
        inner.sort_by = SortBy::LastStatistics;
        sort_in_stages(&mut inner);
        let threshold = inner.lead_threshold;
        assert!(threshold > 48 && threshold < 200, "{threshold}");
        let first = inner.runs.len() - n;
        let mut covered = vec![0u32; n];
        let mut last = None;
        for (e, &run) in inner.runs[..inner.feasible].iter().enumerate() {
            let job = run_job(run) as usize;
            let children = run_children(run) & moves_after(&inner.jobs[job]);
            assert_eq!(covered[job] & children, 0, "job {job} child run twice");
            covered[job] |= children;
            if e < first {
                let (code, group) = lead_fields(inner.leads[job].load(Relaxed), tag).unwrap();
                assert!(code > threshold);
                assert_eq!(run_children(run), group);
                let order = Some((lead_bucket(code), job));
                assert!(order > last);
                last = order;
            }
        }
        for (job, &mask) in covered.iter().enumerate() {
            assert_eq!(mask, moves_after(&inner.jobs[job]), "job {job}");
        }
        // The rest runs: the jobs by `sort_key`, those without children
        // left last (not claimed).
        let mut want: Vec<(bool, u64, usize)> = (0..n)
            .map(|i| {
                let has_first = lead_fields(inner.leads[i].load(Relaxed), tag)
                    .is_some_and(|(code, _)| code > threshold);
                let rest = if has_first {
                    ALL_MOVES & !(inner.leads[i].load(Relaxed) & ALL_MOVES)
                } else {
                    ALL_MOVES
                };
                // (Bounds of 12 at 12 moves left: tight.)
                let empty = moves_after(&inner.jobs[i]) & rest == 0
                    && !tight_job(&inner.jobs[i], 16, inner.tight_slack);
                (empty, sort_key(&inner.jobs, &inner.stats, true, 16, i), i)
            })
            .collect();
        want.sort_unstable();
        let got: Vec<usize> = inner.runs[first..]
            .iter()
            .map(|&run| run_job(run) as usize)
            .collect();
        assert!(got.iter().eq(want.iter().map(|w| &w.2)));
        assert_eq!(inner.feasible, first + want.iter().filter(|w| !w.0).count());
    }

    /// A cube whose first build is a first pass of at least 3 phases (with
    /// the tiny search of the tests above).
    fn first_pass_cube(solver: &Solver) -> CubieCube {
        let mut rng = crate::cubie::Rng(5);
        loop {
            let moves: Vec<u8> = (0..6)
                .map(|_| u8::try_from(rng.below(18)).unwrap())
                .collect();
            let cube = CubieCube::SOLVED.apply_moves(&moves).unwrap();
            let root = Cube::from_cubie(&cube);
            let target = solver
                .lower_bound(root)
                .max(solver.lower_bound(root.inverse()));
            if (4..=6).contains(&target) {
                return cube;
            }
        }
    }

    /// Start the next entry of `slot` in lane `li`, claiming more if needed
    /// (false: none is left to claim).
    fn take_next(worker: &mut Worker<'_, '_, false>, li: usize, slot: usize) -> bool {
        loop {
            if worker.take(li, slot) {
                return true;
            }
            if !worker.claim(slot) {
                return false;
            }
        }
    }

    /// Run the entries of `slot` in lane `li` (from the one it runs), each
    /// ended at once as if its search found nothing, up to the first of
    /// phase `phase` or later, which is left running (false if none is).
    fn run_up_to_phase(
        worker: &mut Worker<'_, '_, false>,
        li: usize,
        slot: usize,
        phase: u8,
    ) -> bool {
        loop {
            if worker.lanes[li].slot != NO_SLOT {
                if worker.lanes[li].phase >= phase {
                    return true;
                }
                worker.end_job(li, false);
            }
            if !take_next(worker, li, slot) {
                return false;
            }
        }
    }

    /// Entries of a first pass dropped as useless (a solution as short was
    /// found) are counted down at once, also when they were the last
    /// pending jobs of the thread's share of a cube not solved yet. (Else a
    /// thread leaving the pool early would release the cube with jobs not
    /// counted down.) Two workers driven by hand, in one thread.
    #[test]
    fn first_pass_dropped_entries_are_counted_down() {
        let solver = tiny_solver();
        let cube = first_pass_cube(&solver);
        let get = |i: usize| (i == 0).then_some(cube);
        // (Two threads, one cube: not few, so builds are serial.)
        let pool = Pool::new(&get, 1, 2);
        let reported = Mutex::new(Vec::new());
        let mut report = |i, solution, _, _| reported.lock().push((i, solution));
        let mut report_too = |i, solution, _, _| reported.lock().push((i, solution));
        let mut first = Worker::<false>::new(&pool, &solver, 2, 0, Output::One(&mut report));
        let mut second = Worker::<false>::new(&pool, &solver, 2, 1, Output::One(&mut report_too));
        // The first worker runs an entry of phase 0, ...
        assert!(first.fresh(0));
        first.active_lanes = 1;
        let first_slot = first.lanes[0].slot;
        let ctx = first.locals[first_slot].as_ref().unwrap().ctx.clone();
        assert!(ctx.inner().phases >= 3 && first.lanes[0].phase == 0);
        // ... the second one an entry of a later phase, after all the others.
        let second_slot = second.local(&ctx).unwrap();
        assert!(run_up_to_phase(&mut second, 0, second_slot, 1));
        second.active_lanes = 1;
        while take_next(&mut second, 1, second_slot) {
            second.end_job(1, false);
        }
        assert_eq!(ctx.unclaimed(), 0);
        // A solution of that phase was found: the second worker drops its
        // entry, its last pending job of the cube.
        let phase = second.lanes[0].phase;
        {
            let mut pass = ctx.pass.lock();
            pass.candidate = vec![0];
            pass.shortest = u32::from(phase) + 1;
        }
        let pass_limit = second.lanes[0].lane.target;
        ctx.rarely_written.pass_limit.store(pass_limit, Relaxed);
        pool.solved.fetch_add(1, Release);
        second.maintain(1);
        assert_eq!(second.active_lanes, 0);
        assert!(!ctx.done.load(Relaxed));
        assert!(second.counted_down(), "dropped entries left outstanding");
        // Phase 0 ends: the solution is reported, nothing is outstanding.
        first.end_job(0, false);
        while take_next(&mut first, 0, first_slot) {
            first.end_job(0, false);
        }
        first.settle(first_slot);
        first.leave(first_slot);
        assert!(ctx.done.load(Relaxed));
        assert_eq!(ctx.outstanding.load(Relaxed), 0);
        second.release_done();
        let joined = first.locals.iter().chain(&second.locals);
        assert!(joined.flatten().next().is_none());
        assert_eq!(*reported.lock(), [(0, Some(vec![0]))]);
    }

    /// While a first pass's candidate is being reported (taken when the
    /// phases below it ended), a solution found in a later phase, longer,
    /// is of no use. (Else it could be reported first.)
    #[test]
    fn first_pass_reports_no_longer_solution_while_reporting_one() {
        let solver = tiny_solver();
        let cube = first_pass_cube(&solver);
        let get = |i: usize| (i == 0).then_some(cube);
        let pool = Pool::new(&get, 1, 2);
        let mut report = |_, _, _, _| {};
        let mut worker = Worker::<false>::new(&pool, &solver, 1, 0, Output::One(&mut report));
        assert!(worker.fresh(0));
        worker.active_lanes = 1;
        let slot = worker.lanes[0].slot;
        let ctx = worker.locals[slot].as_ref().unwrap().ctx.clone();
        assert!(ctx.inner().phases >= 3);
        // The worker ran phases 0 and 1, and runs an entry of a later one;
        // another thread took a solution of phase 1 to report it.
        assert!(run_up_to_phase(&mut worker, 0, slot, 2));
        {
            let mut pass = ctx.pass.lock();
            assert_eq!(pass.phases_ended, u32::from(worker.lanes[0].phase));
            assert_eq!(pass.candidate, []);
            pass.shortest = 2;
        }
        // The lane finds a solution (whatever its moves are here).
        worker.found(0);
        assert!(!ctx.done.load(Relaxed), "a longer solution was reported");
    }

    /// The staged sort (its tasks run in any order within a stage) gives
    /// the order of `sort_jobs`.
    #[test]
    #[expect(clippy::cast_possible_truncation, reason = "jobs from random bits")]
    fn staged_sort_matches_sort_jobs() {
        let mut rng = crate::cubie::Rng(11);
        for n in [8192usize, 20000, 43254] {
            let jobs: Vec<Job> = (0..n)
                .map(|i| {
                    let r = rng.next_u64();
                    // many ties and a wide range of keys
                    let stat = match r % 5 {
                        0 => 0.0,
                        1 => f32::from((r >> 8) as u8),
                        _ => f32::from_bits((r >> 16) as u32 % 0x4000_0000 + 0x0080_0000),
                    };
                    Job {
                        moves: [(r >> 40) as u8 % 18, 0, 0, (i % 251) as u8],
                        len: 1,
                        cost: 1,
                        normal_bound: (i / 251) as u8,
                        inverse_bound: 0,
                        stat,
                    }
                })
                .collect();
            let mut want = jobs.clone();
            sort_jobs(&mut want, &mut Vec::new());
            // all feasible
            let mut serial = jobs.clone();
            assert_eq!(sort_serial(&mut serial, &mut Bufs::sized(), 255), n);
            let id = |j: &Job| (j.moves, j.normal_bound, j.stat.to_bits());
            assert!(serial.iter().map(id).eq(want.iter().map(id)), "n = {n}");
            // the feasible ones in that order, then the others
            let target = 100;
            let feasible = |j: &&Job| j.normal_bound < target;
            let want_t: Vec<Job> = want
                .iter()
                .filter(feasible)
                .chain(want.iter().filter(|j| !feasible(j)))
                .copied()
                .collect();
            let feasible = want.iter().filter(feasible).count();
            let mut serial = jobs.clone();
            assert_eq!(
                sort_serial(&mut serial, &mut Bufs::sized(), target),
                feasible
            );
            assert!(serial.iter().map(id).eq(want_t.iter().map(id)), "n = {n}");
            let mut inner = Inner::new(jobs, target);
            inner.b = Bufs::sized();
            sort_in_stages(&mut inner);
            assert!(
                inner.jobs.iter().map(id).eq(want_t.iter().map(id)),
                "n = {n}"
            );
            assert_eq!(inner.feasible, feasible);
        }
    }
}
