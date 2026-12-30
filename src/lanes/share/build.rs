//! Building the iterations of a cube: the jobs are extended and sorted, by one
//! thread or in stages by all that wait for work, and published.

use super::first_pass::{plan_first_pass, PassState};
use super::leads::plan_leads;
#[cfg(target_family = "wasm")]
use super::search_published;
use super::sort::{sort_serial, sort_setup, sort_stage_done, sort_task};
use super::trace::{trace_build, trace_iteration};
use super::{task_fields, Bufs, CubeCtx, Inner, Pool, SortBy, TaskPtr, TRACE_TASKS};
use crate::lanes::jobs::{extend_jobs, Job, MAX_JOB_LEN};
use crate::lanes::{max_target, target_step};
use crate::solver::{Solver, ALLOWED_AFTER, ALL_MOVES};
use crate::symstart::SymFilter;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::Arc;
use std::time::Instant;

/// Parents per task of a parallel job extension, and the smallest job lists
/// extended or sorted in parallel (when threads are waiting for work).
const EXT_CHUNK: usize = 16;
const EXT_MIN: usize = 128;
/// (Extensions by two moves: one parent per task.)
const EXT_MIN2: usize = 16;
const SORT_MIN: usize = 8192;

/// Build the next iteration of `ctx` (the first one if `first`), with the
/// buffers `own` of this thread, and publish it. If threads are waiting for
/// work, a long job list is extended and sorted by all of them instead
/// (`build_task`): returns true if that was started (the caller then helps).
///
/// With `ALL` (all solutions) every iteration runs alone on whole jobs: no
/// first pass (an iteration's end decides whether the next one runs) and no
/// leads or split iterations (their order is of no use).
pub(super) fn build<const QTM: bool, const ALL: bool>(
    own: &mut Bufs,
    solver: &Solver,
    pool: &Pool,
    ctx: &Arc<CubeCtx>,
    first: bool,
) -> bool {
    let now = Instant::now();
    // SAFETY: no job of the cube is outstanding: nobody else accesses
    // `inner` until the iteration (or a build task) is published.
    let inner = unsafe { &mut *ctx.inner.get() };
    if pool.trace && !first {
        trace_iteration(pool, ctx, inner, now);
    }
    inner.build_started = now;
    // (The next target, after the first.)
    inner.target += if first { 0 } else { target_step(QTM) };
    if ALL {
        inner.phases = 1;
    } else {
        plan_first_pass::<QTM>(inner, solver, pool.first_pass_span);
    }
    // The stack depth stays below the target, at most `MAX_TARGET` (< `MAXD`; only
    // a first bound above it is lowered: nothing is found, `settle` gives up).
    inner.target = inner.target.min(max_target(QTM));
    let target = inner.target;
    // (Stream mode's prefixes: longer ones in earlier iterations are slower.)
    let job_len = solver.job_len(target);
    // (With few cubes, threads are about to wait for this one.)
    let parallel = pool.few() || pool.hungry.load(Relaxed) != 0;
    let len = usize::from(inner.jobs[0].len);
    // (A sort in stages reads the statistics where they are: copying them to
    // the jobs first is serial, ~90 us per build.)
    inner.sort_by = if first {
        SortBy::Bounds
    } else if len >= job_len && job_len > 0 && parallel && inner.jobs.len() >= SORT_MIN {
        SortBy::LastStatistics
    } else {
        SortBy::Statistics
    };
    plan_leads(
        inner,
        first,
        !ALL && job_len == MAX_JOB_LEN && parallel,
        !ALL && inner.sort_by == SortBy::LastStatistics,
        target_step(QTM),
    );
    if inner.sort_by == SortBy::Statistics {
        copy_stats(inner);
    }
    if len < job_len {
        // Moves left to add, in parallel. (Also for a first pass, and with a
        // symmetric-start filter that only `keep`s: `start_extension` counts
        // the kept children. Not with a filter that dedups, whose classes
        // span the tasks; such cubes, like the superflip, keep few jobs.)
        let parallel_extension = parallel && !ctx.sym_filter.dedups();
        let moves = loop {
            let (n, moves) = (inner.jobs.len(), job_len - inner.jobs[0].len as usize);
            if moves == 0
                || parallel_extension && (moves == 1 && n >= EXT_MIN || moves == 2 && n >= EXT_MIN2)
            {
                break moves;
            }
            let cubes = (ctx.root, ctx.root_inverse);
            extend_jobs::<QTM>(solver, cubes, &ctx.sym_filter, &inner.jobs, &mut own.out);
            std::mem::swap(&mut inner.jobs, &mut own.out);
        };
        if moves > 0 {
            start_extension(pool, ctx, moves);
            return true;
        }
    }
    sort_and_publish(pool, ctx, own, parallel)
}

/// Start the parallel extension of the jobs of `ctx` by `moves` moves: task
/// c (a chunk of the parents) writes their children to
/// `out[child_offsets[c]..child_offsets[c + 1]]`, in the order of serial
/// `extend_jobs`.
fn start_extension(pool: &Pool, ctx: &Arc<CubeCtx>, moves: usize) {
    // SAFETY: as in `build`.
    let inner = unsafe { &mut *ctx.inner.get() };
    inner.b = pool.take_bufs();
    let bufs = &mut inner.b;
    bufs.extension_moves = moves;
    bufs.child_offsets.clear();
    let mut offset = 0u32;
    for parents in inner.jobs.chunks(extension_chunk(moves)) {
        bufs.child_offsets.push(offset);
        for parent in parents {
            offset += kept_children(parent, moves, &ctx.sym_filter);
        }
    }
    bufs.child_offsets.push(offset);
    bufs.out.clear();
    bufs.out.reserve(offset as usize); // (the tasks write via `out_ptr`)
    bufs.out_ptr = TaskPtr(bufs.out.as_mut_ptr());
    let tasks = bufs.child_offsets.len() - 1;
    open_stage(pool, ctx, ST_EXT, tasks);
}

/// Parents per task of a parallel extension by `moves` moves.
fn extension_chunk(moves: usize) -> usize {
    if moves == 1 {
        EXT_CHUNK
    } else {
        1
    }
}

/// The jobs of the new iteration of `ctx` have their length: sort them and
/// publish the iteration. If `staged`, a long list is sorted by all waiting
/// threads instead: returns true if that was started.
fn sort_and_publish(pool: &Pool, ctx: &Arc<CubeCtx>, own: &mut Bufs, staged: bool) -> bool {
    // SAFETY: as in `build`. (Not a parameter: a reference parameter would
    // still be borrowed when another thread claims a task of the stage.)
    let inner = unsafe { &mut *ctx.inner.get() };
    inner.extended = Instant::now();
    if inner.phases > 1 {
        // A first pass claims its jobs as the extension left them, all of
        // them: the ones infeasible in a phase are skipped when taken
        // (`Worker::take`). (Sorting them would hold up every cube's start.)
        inner.feasible = inner.jobs.len();
        finish_build(pool, ctx);
        return false;
    }
    if inner.sort_by == SortBy::Bounds {
        stats_from_bounds(&mut inner.jobs);
    }
    if staged && inner.jobs.len() >= SORT_MIN {
        if !inner.b.pooled {
            inner.b = pool.take_bufs();
        }
        let chunks = sort_setup(inner);
        open_stage(pool, ctx, ST_KEYS, chunks);
        return true;
    }
    // (This thread's buffers, if the build has none: those of the pool were
    // last written by other threads.)
    let bufs = if inner.b.pooled { &mut inner.b } else { own };
    inner.feasible = sort_serial(&mut inner.jobs, bufs, inner.target);
    finish_build(pool, ctx);
    false
}

/// The statistics of the last iteration to its jobs.
fn copy_stats(inner: &mut Inner) {
    let n = inner.jobs.len();
    for i in 0..n {
        // (Written by other threads: fetched well ahead.)
        if i % 16 == 0 {
            crate::prefetch::read(&raw const inner.stats[(i + 512).min(n - 1)]);
        }
        inner.jobs[i].stat = f32::from_bits(inner.stats[i].load(Relaxed));
    }
}

/// Statistics of new jobs (no iteration ran them yet) for the sort of a
/// first build that is not a first pass, from their bounds: the largest
/// bound lowest first (the largest trees), then the smallest.
fn stats_from_bounds(jobs: &mut [Job]) {
    for job in jobs {
        // (Bounds are below 16.)
        let (largest, smallest) = (
            job.normal_bound.max(job.inverse_bound).min(15),
            job.normal_bound.min(job.inverse_bound),
        );
        job.stat = f32::from(256 - (u16::from(largest) << 4 | u16::from(smallest)));
    }
}

/// The number of jobs `moves` (at most 2) moves longer than `job`
/// (`extend_jobs`).
fn nchildren(job: &Job, moves: usize) -> u32 {
    /// By the face of the last move (6: none), and moves added.
    static COUNTS: [[u32; 3]; 7] = {
        let mut counts = [[1u32; 3]; 7];
        let mut face = 0;
        while face < 7 {
            let allowed = if face == 6 {
                ALL_MOVES
            } else {
                ALLOWED_AFTER[face]
            };
            counts[face][1] = allowed.count_ones();
            counts[face][2] = 0;
            let mut m = 0;
            while m < 18 {
                if allowed & (1 << m) != 0 {
                    counts[face][2] += ALLOWED_AFTER[m / 3].count_ones();
                }
                m += 1;
            }
            face += 1;
        }
        counts
    };
    let face = if job.len == 0 {
        6
    } else {
        (job.moves[job.len as usize - 1] / 3) as usize
    };
    COUNTS[face][moves]
}

/// The number of jobs `moves` (at most 2) moves longer than `job` that
/// `filter` keeps (`extend_jobs`), for a filter that does not dedup.
fn kept_children(job: &Job, moves: usize, filter: &SymFilter) -> u32 {
    if filter.is_active() {
        let mut prefix = job.moves;
        count_kept(&mut prefix, usize::from(job.len), moves, filter)
    } else {
        nchildren(job, moves)
    }
}

/// The number of extensions of `prefix[..len]` by `moves` moves that
/// `filter` keeps at every level (cold: cubes with a symmetry).
#[cold]
#[expect(clippy::cast_possible_truncation, reason = "moves are below 18")]
fn count_kept(prefix: &mut [u8; 4], len: usize, moves: usize, filter: &SymFilter) -> u32 {
    if moves == 0 {
        return 1;
    }
    let mut todo = if len == 0 {
        ALL_MOVES
    } else {
        ALLOWED_AFTER[usize::from(prefix[len - 1] / 3)]
    };
    let mut count = 0;
    while todo != 0 {
        prefix[len] = todo.trailing_zeros() as u8;
        todo ^= todo.isolate_lowest_one();
        if filter.keep(&prefix[..=len]) {
            count += count_kept(prefix, len + 1, moves - 1, filter);
        }
    }
    count
}

/// Build stages done in parallel (`build_task`).
pub(super) const ST_EXT: usize = 1;
pub(super) const ST_KEYS: usize = 2;
pub(super) const ST_SCATTER: usize = 3;
pub(super) const ST_BUCKETS: usize = 4;

/// Open build stage `stage` with `tasks` tasks (and list the cube: it may have
/// been dropped from the open list while the last stage's tasks ran), so that
/// all threads can run them.
#[expect(clippy::cast_possible_truncation, reason = "fewer than 2^24 tasks")]
fn open_stage(pool: &Pool, ctx: &Arc<CubeCtx>, stage: usize, tasks: usize) {
    ctx.task_left.store(tasks as u32, Relaxed);
    ctx.task
        .store((stage as u64) << 56 | (tasks as u64) << 32, Release);
    pool.publish(ctx);
}

/// Do a task of `ctx`'s parallel build, if one is left (false otherwise);
/// the last task of a stage opens the next one or publishes the iteration.
pub(super) fn build_task<const QTM: bool>(
    own: &mut Bufs,
    solver: &Solver,
    pool: &Pool,
    ctx: &Arc<CubeCtx>,
    thread_id: usize,
) -> bool {
    let (_, count, next) = task_fields(ctx.task.load(Acquire));
    if next >= count {
        return false;
    }
    let (stage, count, task) = task_fields(ctx.task.fetch_add(1, AcqRel));
    if task >= count {
        return false;
    }
    // The stage cannot end while this task is not done; tasks write
    // disjoint parts of the buffers (through the `*_ptr` copies), which are
    // read only in later stages.
    let inner = ctx.inner();
    let start_ms = if pool.trace_bits & TRACE_TASKS != 0 {
        ctx.started.elapsed().as_secs_f32() * 1e3
    } else {
        0.0
    };
    // SAFETY: see above.
    unsafe {
        match stage {
            ST_EXT => {
                let bufs = &inner.b;
                let chunk = extension_chunk(bufs.extension_moves);
                let lo = task * chunk;
                let hi = (lo + chunk).min(inner.jobs.len());
                let extend = |jobs: &[Job], extended: &mut Vec<Job>| {
                    let cubes = (ctx.root, ctx.root_inverse);
                    extend_jobs::<QTM>(solver, cubes, &ctx.sym_filter, jobs, extended);
                };
                if bufs.extension_moves == 1 {
                    extend(&inner.jobs[lo..hi], &mut own.out);
                } else {
                    let mut between = Vec::new();
                    extend(&inner.jobs[lo..hi], &mut between);
                    extend(&between, &mut own.out);
                }
                let first = bufs.child_offsets[task] as usize;
                let children = bufs.child_offsets[task + 1] as usize - first;
                // (`kept_children` counted the children that `extend_jobs`
                // keeps: a filter that dedups never extends in parallel.
                // Should they differ, the copy still reads no more jobs than
                // there are.)
                debug_assert_eq!(own.out.len(), children);
                let out = bufs.out_ptr.0.add(first);
                let copied = own.out.len().min(children);
                std::ptr::copy_nonoverlapping(own.out.as_ptr(), out, copied);
            }
            _ => sort_task(inner, stage, task),
        }
    }
    if pool.trace_bits & TRACE_TASKS != 0 && task < 256 {
        let end_ms = ctx.started.elapsed().as_secs_f32() * 1e3;
        if let Some(entry) = ctx.task_log.get((stage - 1) * 256 + task) {
            entry[0].store(u32::try_from(thread_id + 1).unwrap_or(u32::MAX), Relaxed);
            entry[1].store(start_ms.to_bits(), Relaxed);
            entry[2].store(end_ms.to_bits(), Relaxed);
        }
    }
    if ctx.task_left.fetch_sub(1, AcqRel) == 1 {
        // SAFETY: all tasks of the stage are done, the next one is not open.
        let inner = unsafe { &mut *ctx.inner.get() };
        match stage {
            ST_EXT => {
                let bufs = &mut inner.b;
                // (The last offset is the total: `build` pushes it.)
                let children = bufs.child_offsets.last().map_or(0, |&end| end as usize);
                // SAFETY: the tasks wrote all of `out`.
                unsafe { bufs.out.set_len(children) };
                std::mem::swap(&mut inner.jobs, &mut bufs.out);
                sort_and_publish(pool, ctx, own, true);
            }
            _ => match sort_stage_done(inner, stage) {
                Some((next_stage, tasks)) => open_stage(pool, ctx, next_stage, tasks),
                None => finish_build(pool, ctx),
            },
        }
    }
    true
}

/// Publish the (extended and sorted) jobs of the new iteration of `ctx`.
fn finish_build(pool: &Pool, ctx: &Arc<CubeCtx>) {
    // SAFETY: as in `build`.
    let inner = unsafe { &mut *ctx.inner.get() };
    pool.put_bufs(std::mem::take(&mut inner.b));
    let sorted = Instant::now();
    let n = inner.jobs.len();
    inner.stats.clear();
    inner.stats.resize_with(n, || AtomicU32::new(0));
    // (The infeasible jobs, at the end, keep the statistic 0.)
    // At least one job is claimed (an infeasible one is skipped): the
    // iteration ends when the claimed jobs end.
    let mut claimed = inner.feasible.max(1) as u64;
    if inner.phases > 1 {
        // (Each job once per phase.)
        inner.phase_entries = u32::try_from(claimed).unwrap_or(u32::MAX);
        for left in &ctx.phase_left[..inner.phases as usize] {
            left.store(claimed, Relaxed);
        }
        *ctx.pass.lock() = PassState::default();
        ctx.rarely_written.pass_limit.store(u8::MAX, Relaxed);
        claimed *= u64::from(inner.phases);
    }
    ctx.outstanding.store(claimed, Relaxed);
    ctx.rarely_written.claims_ran_out_ns.store(0, Relaxed);
    inner.published = Instant::now();
    // All reads of Inner, including tracing, must finish before publication:
    // another worker can finish these jobs and immediately rebuild it.
    if pool.trace {
        trace_build(pool, ctx, inner, sorted);
    }
    #[cfg(target_family = "wasm")]
    search_published(
        inner.target.into(),
        inner.phases,
        usize::try_from(claimed).unwrap_or(usize::MAX),
    );
    ctx.claim.store(claimed << 32, Release);
    pool.publish(ctx);
    #[cfg(test)]
    if pool.pause_after_publish {
        // Exercise a worker taking over immediately after publication.
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}
