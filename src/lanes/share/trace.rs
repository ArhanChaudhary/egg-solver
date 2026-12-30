//! The trace of a pool (env `CUBE_TRACE`): lines on its builds, iterations and
//! solutions.

use super::build::{ST_BUCKETS, ST_EXT};
use super::{claim_fields, CubeCtx, Inner, Pool, SharedLane, TRACE_COUNTERS};
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

/// (trace) Append a line to the pool's trace.
pub(super) fn tlog(pool: &Pool, args: std::fmt::Arguments) {
    use std::fmt::Write;
    let mut out = pool.trace_out.lock();
    let _ = out.write_fmt(args);
    out.push('\n');
}

/// (trace) The end of `ctx`'s current iteration (`now`): when its threads
/// finished, its run (ms from the cube's start), when its claims ran out
/// (and its nodes, jobs, donations and splits).
#[cold]
#[expect(clippy::cast_precision_loss, reason = "trace output")]
pub(super) fn trace_iteration(pool: &Pool, ctx: &CubeCtx, inner: &Inner, now: Instant) {
    let rarely_written = &ctx.rarely_written;
    let ran_out_ms = rarely_written.claims_ran_out_ns.swap(0, Relaxed) as f64 * 1e-6;
    let nodes = rarely_written.iteration_nodes.swap(0, Relaxed);
    let seconds = (now - inner.published).as_secs_f64();
    // Threads' finish times in this iteration (ms), sorted.
    let published_ns = (inner.published - ctx.started).as_nanos();
    let mut finish: Vec<f64> = ctx
        .thread_done_ns
        .iter()
        .map(|t| t.swap(0, Relaxed))
        .filter(|&t| u128::from(t) > published_ns)
        .map(|t| t as f64 * 1e-6)
        .collect();
    finish.sort_by(f64::total_cmp);
    let quantile = |percent: usize| {
        finish
            .get(finish.len().saturating_sub(1) * percent / 100)
            .copied()
            .unwrap_or(0.0)
    };
    tlog(
        pool,
        format_args!(
            "trace cube {} T {} finish threads {} q10 {:.3} q50 {:.3} q90 {:.3} max {:.3}",
            ctx.index,
            inner.target,
            finish.len(),
            quantile(10),
            quantile(50),
            quantile(90),
            quantile(100)
        ),
    );
    let counters = if pool.trace_bits & TRACE_COUNTERS == 0 {
        String::new()
    } else {
        format!(
            ", nodes {nodes} jobs {} donated {} splits {} ({:.2} Gnodes/s)",
            rarely_written.iteration_jobs.swap(0, Relaxed),
            rarely_written.iteration_donations.swap(0, Relaxed),
            rarely_written.iteration_splits.swap(0, Relaxed),
            nodes as f64 / seconds * 1e-9
        )
    };
    tlog(
        pool,
        format_args!(
            "trace cube {} T {} ran {:.3} .. {:.3} ms, claims out at {ran_out_ms:.3}{counters}",
            ctx.index,
            inner.target,
            (inner.published - ctx.started).as_secs_f64() * 1e3,
            (now - ctx.started).as_secs_f64() * 1e3,
        ),
    );
}

/// (trace) The build of `ctx`'s current iteration: its times (ms from the
/// cube's start), and per stage its tasks, threads and times.
#[cold]
pub(super) fn trace_build(pool: &Pool, ctx: &CubeCtx, inner: &Inner, sorted: Instant) {
    let ms = |t: Instant| (t - ctx.started).as_secs_f64() * 1e3;
    let stages = if inner.sort_stages_ended[2] > inner.extended {
        let [keys, scatter, buckets] = inner.sort_stages_ended.map(ms);
        format!(" (parallel: keys {keys:.3} scatter {scatter:.3} buckets {buckets:.3})")
    } else {
        String::new()
    };
    tlog(
        pool,
        format_args!(
            "trace cube {} T {} phases {} jobs {} feasible {} build {:.3} .. {:.3} ms \
         (extended {:.3} sorted {:.3}){stages}",
            ctx.index,
            inner.target,
            inner.phases,
            inner.jobs.len(),
            inner.feasible,
            ms(inner.build_started),
            ms(Instant::now()),
            ms(inner.extended),
            ms(sorted)
        ),
    );
    for stage in ST_EXT..=ST_BUCKETS {
        // (thread + 1, start, end)
        let tasks: Vec<(u32, f32, f32)> = ctx.task_log[(stage - 1) * 256..stage * 256]
            .iter()
            .filter(|entry| entry[0].load(Relaxed) != 0)
            .map(|entry| {
                (
                    entry[0].swap(0, Relaxed),
                    f32::from_bits(entry[1].load(Relaxed)),
                    f32::from_bits(entry[2].load(Relaxed)),
                )
            })
            .collect();
        if tasks.is_empty() {
            continue;
        }
        let mut threads: Vec<u32> = tasks.iter().map(|task| task.0).collect();
        threads.sort_unstable();
        threads.dedup();
        let first = tasks.iter().map(|task| task.1).fold(f32::MAX, f32::min);
        let last = tasks.iter().map(|task| task.2).fold(0f32, f32::max);
        let sum: f32 = tasks.iter().map(|task| task.2 - task.1).sum();
        let max = tasks
            .iter()
            .map(|task| task.2 - task.1)
            .fold(0f32, f32::max);
        tlog(
            pool,
            format_args!(
                "  stage {stage} tasks {} threads {} first {first:.3} last {last:.3} \
             sum {sum:.3} max {max:.3}",
                tasks.len(),
                threads.len()
            ),
        );
    }
}

/// (trace) Lane `sl` (of a thread with `active_lanes` lanes) found the
/// solution of `ctx`, `seconds` after its start: where in the iteration, the
/// job's rank and start, and its nodes before the solution. (Cold, so that it
/// stays out of line: inlined in `report`, it would change `Worker::rounds`'s
/// register allocation and slow untraced runs.)
#[cold]
pub(super) fn trace_found<const QTM: bool, const ALL: bool>(
    pool: &Pool,
    ctx: &CubeCtx,
    sl: &SharedLane<QTM, ALL>,
    active_lanes: usize,
    seconds: f64,
) {
    // SAFETY: (trace) the iteration is still on.
    let inner = unsafe { &*ctx.inner.get() };
    let (_, next) = claim_fields(ctx.claim.load(Relaxed));
    tlog(
        pool,
        format_args!(
            "trace cube {} found {:.3} ms ({:.3} ms into T {}) job {} claimed {} feasible {} \
             job started {:.3} ms into T, job nodes {} split {} active lanes {active_lanes} depth {}",
            ctx.index,
            seconds * 1e3,
            inner.published.elapsed().as_secs_f64() * 1e3,
            sl.lane.target,
            sl.entry,
            next,
            inner.feasible,
            sl.started.saturating_duration_since(inner.published).as_secs_f64() * 1e3,
            sl.lane.stats.nodes - sl.nodes_at_start,
            sl.split,
            sl.lane.depth
        ),
    );
}
