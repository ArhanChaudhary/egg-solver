//! Sorting the jobs of an iteration: a radix sort by one thread, or a sample
//! sort in stages (`build_task`), which also makes the runs of a split
//! iteration.

use super::build::{ST_BUCKETS, ST_KEYS, ST_SCATTER};
use super::leads::{lead_bucket, lead_fields, lead_threshold, tight_job, LEAD_BUCKETS};
use super::{Bufs, Inner, SortBy, TaskPtr};
use crate::lanes::jobs::{job_key, key_index, moves_after, sort_by_keys, Job, KEY_SHIFT};
use crate::solver::ALL_MOVES;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

/// Sort `jobs` for iteration `target` by `sort_key`; returns the number of
/// feasible jobs.
pub(super) fn sort_serial(jobs: &mut Vec<Job>, bufs: &mut Bufs, target: u8) -> usize {
    let keys = &mut bufs.keys;
    keys.clear();
    keys.extend((0..jobs.len()).map(|i| sort_key(jobs, &[], false, target, i)));
    // SAFETY: a key per job, with its index.
    unsafe { sort_by_keys(jobs, &mut bufs.out, keys, &mut bufs.keys_tmp) };
    keys.partition_point(|&key| key >> 63 == 0)
}

/// Parallel sort: jobs per chunk, buckets (between splitters taken from a
/// sample of `SAMPLE` keys per bucket).
const SORT_CHUNK: usize = 2048;
pub(super) const NBUCKETS: usize = 64;
pub(super) const SAMPLE: usize = 16;

/// Sort key of job `i` in iteration `target` (with the statistic from `stats` if
/// `from_atomics`), in increasing order: the jobs whose bounds exceed the
/// iteration (they would be skipped) last, then by decreasing `job_key`
/// (as `sort_jobs`), then by index: `infeasible << 63 | !job_key << 31 |
/// i`. The feasible jobs are in the order of `sort_jobs`, and only they
/// are claimed.
#[inline(always)]
pub(super) fn sort_key(
    jobs: &[Job],
    stats: &[AtomicU32],
    from_atomics: bool,
    target: u8,
    i: usize,
) -> u64 {
    let job = &jobs[i];
    let stat = if from_atomics {
        f32::from_bits(stats[i].load(Relaxed))
    } else {
        job.stat
    };
    // (`cost` is the length in HTM.)
    let infeasible = u32::from(job.normal_bound.max(job.inverse_bound)) + u32::from(job.cost)
        > u32::from(target);
    u64::from(infeasible) << 63 | u64::from(!job_key(job, stat)) << KEY_SHIFT | i as u64
}

/// Set up the parallel sort of the jobs by `sort_key`: the keys are counted
/// per chunk of jobs by their bucket (`ST_KEYS`), scattered to their buckets
/// (`ST_SCATTER`), and each bucket is sorted and gathered (`ST_BUCKETS`).
/// Returns the number of `ST_KEYS` tasks.
pub(super) fn sort_setup(inner: &mut Inner) -> usize {
    let n = inner.jobs.len();
    let chunks = n.div_ceil(SORT_CHUNK);
    let sampled = |x: usize| x * n / (NBUCKETS * SAMPLE);
    let from_atomics = inner.sort_by == SortBy::LastStatistics;
    for x in 0..NBUCKETS * SAMPLE {
        // (The jobs, or statistics, were just written by other threads.)
        crate::prefetch::read(&raw const inner.jobs[sampled(x)]);
        if from_atomics {
            crate::prefetch::read(&raw const inner.stats[sampled(x)]);
        }
    }
    if inner.split {
        for x in 0..NBUCKETS * SAMPLE {
            crate::prefetch::read(&raw const inner.leads[sampled(x)]);
        }
        inner.lead_threshold = lead_threshold(inner, n);
    }
    let bufs = &mut inner.b;
    let mut sample = std::mem::take(&mut bufs.splitters);
    sample.clear();
    sample.extend((0..NBUCKETS * SAMPLE).map(|x| {
        sort_key(
            &inner.jobs,
            &inner.stats,
            from_atomics,
            inner.target,
            sampled(x),
        )
    }));
    sample.sort_unstable();
    sample.dedup();
    let len = sample.len();
    for i in 1..NBUCKETS {
        sample[i - 1] = sample[i * len / NBUCKETS];
    }
    sample.truncate(NBUCKETS - 1);
    bufs.splitters = sample;
    bufs.bucket_counts.clear();
    bufs.bucket_counts.resize(chunks * NBUCKETS, 0);
    // (Room for `n` entries in each buffer that the tasks write through its
    // pointer: the buffers are sized for them already.)
    for keys in [&mut bufs.keys, &mut bufs.keys_tmp] {
        keys.clear();
        keys.reserve(n);
    }
    bufs.key_buckets.clear();
    bufs.key_buckets.reserve(n);
    bufs.out.clear();
    bufs.out.reserve(n);
    bufs.keys_ptr = TaskPtr(bufs.keys.as_mut_ptr());
    bufs.keys_tmp_ptr = TaskPtr(bufs.keys_tmp.as_mut_ptr());
    bufs.key_buckets_ptr = TaskPtr(bufs.key_buckets.as_mut_ptr());
    bufs.bucket_counts_ptr = TaskPtr(bufs.bucket_counts.as_mut_ptr());
    bufs.out_ptr = TaskPtr(bufs.out.as_mut_ptr());
    if inner.split {
        bufs.lead_counts.clear();
        bufs.lead_counts.resize(chunks * LEAD_BUCKETS, 0);
        bufs.rest_children.clear();
        bufs.rest_children.reserve(n);
        inner.runs.clear();
        inner.runs.reserve(2 * n);
        bufs.rest_children_ptr = TaskPtr(bufs.rest_children.as_mut_ptr());
        bufs.lead_counts_ptr = TaskPtr(bufs.lead_counts.as_mut_ptr());
        bufs.runs_ptr = TaskPtr(inner.runs.as_mut_ptr());
    }
    chunks
}

/// Task `task` of sort stage `stage`.
///
/// # Safety
/// Tasks of a stage run concurrently only with each other, after
/// `sort_setup` and the previous stages.
#[expect(clippy::cast_possible_truncation, reason = "bucket indices < NBUCKETS")]
pub(super) unsafe fn sort_task(inner: &Inner, stage: usize, task: usize) {
    let jobs = &inner.jobs;
    let bufs = &inner.b;
    match stage {
        ST_KEYS => {
            let lo = task * SORT_CHUNK;
            let hi = (lo + SORT_CHUNK).min(jobs.len());
            let (keys, key_buckets) = (bufs.keys_ptr.0, bufs.key_buckets_ptr.0);
            let from_atomics = inner.sort_by == SortBy::LastStatistics;
            let mut counts = [0u32; NBUCKETS];
            let mut lead_counts = [0u32; LEAD_BUCKETS];
            for i in lo..hi {
                let mut key = sort_key(jobs, &inner.stats, from_atomics, inner.target, i);
                if inner.split {
                    // A first-part run for a lead above the threshold; the
                    // job's rest run (none if no child is left).
                    let mut rest = ALL_MOVES;
                    if let Some((code, group)) =
                        lead_fields(inner.leads[i].load(Relaxed), inner.read_tag)
                    {
                        if code > inner.lead_threshold && key >> 63 == 0 {
                            let bucket = lead_bucket(code);
                            lead_counts[bucket] += 1;
                            // (No rest run only if the root branches on the
                            // normal side, whose moves the group covers: it
                            // does if no bound is tight, `make_node`. A
                            // lead read here was recorded by a normal root
                            // one iteration earlier, which leaves no bound
                            // tight, unless its tag is another's: 1 in 64.)
                            if moves_after(&jobs[i]) & !group == 0
                                && !tight_job(&jobs[i], inner.target, inner.tight_slack)
                            {
                                key |= 1 << 63;
                            }
                            // (With the bucket, for `ST_SCATTER`.)
                            rest = ALL_MOVES & !group | (bucket as u32) << 24;
                        }
                    }
                    *bufs.rest_children_ptr.0.add(i) = rest;
                }
                let bucket = bufs.splitters.partition_point(|&s| s <= key);
                *keys.add(i) = key;
                *key_buckets.add(i) = bucket as u8;
                counts[bucket] += 1;
            }
            let bucket_counts = bufs.bucket_counts_ptr.0.add(task * NBUCKETS);
            std::ptr::copy_nonoverlapping(counts.as_ptr(), bucket_counts, NBUCKETS);
            if inner.split {
                let lead_out = bufs.lead_counts_ptr.0.add(task * LEAD_BUCKETS);
                std::ptr::copy_nonoverlapping(lead_counts.as_ptr(), lead_out, LEAD_BUCKETS);
            }
        }
        ST_SCATTER => {
            let lo = task * SORT_CHUNK;
            let hi = (lo + SORT_CHUNK).min(jobs.len());
            let (keys, keys_tmp) = (bufs.keys_ptr.0.cast_const(), bufs.keys_tmp_ptr.0);
            let key_buckets = bufs.key_buckets_ptr.0.cast_const();
            // (`ST_KEYS`'s counts, turned into positions by `sort_stage_done`.)
            let positions = std::slice::from_raw_parts_mut(
                bufs.bucket_counts_ptr.0.add(task * NBUCKETS),
                NBUCKETS,
            );
            for i in lo..hi {
                let pos = &mut positions[*key_buckets.add(i) as usize];
                *keys_tmp.add(*pos as usize) = *keys.add(i);
                *pos += 1;
            }
            if inner.split {
                // The first-part runs, at their positions (`sort_stage_done`).
                let lead_positions = std::slice::from_raw_parts_mut(
                    bufs.lead_counts_ptr.0.add(task * LEAD_BUCKETS),
                    LEAD_BUCKETS,
                );
                for i in lo..hi {
                    let rest = *bufs.rest_children_ptr.0.add(i);
                    if rest == ALL_MOVES {
                        continue;
                    }
                    let group = ALL_MOVES & !rest;
                    let pos = &mut lead_positions[(rest >> 24) as usize];
                    *bufs.runs_ptr.0.add(*pos as usize) = i as u64 | u64::from(group) << 32;
                    *pos += 1;
                }
            }
        }
        _ => {
            let lo = bufs.bucket_starts[task] as usize;
            let hi = bufs.bucket_starts[task + 1] as usize;
            let run = std::slice::from_raw_parts_mut(bufs.keys_tmp_ptr.0.add(lo), hi - lo);
            // (Keys are distinct: the index breaks ties, as in a stable
            // sort.)
            run.sort_unstable();
            if inner.split {
                // The rest runs: job indices (the jobs stay in place).
                let runs = bufs.runs_ptr.0.add(bufs.first_runs + lo);
                for (p, &key) in run.iter().enumerate() {
                    let i = key_index(key);
                    let children = *bufs.rest_children_ptr.0.add(i) & ALL_MOVES;
                    *runs.add(p) = i as u64 | u64::from(children) << 32;
                }
                return;
            }
            let out = bufs.out_ptr.0.add(lo);
            for (p, &key) in run.iter().enumerate() {
                if let Some(&ahead) = run.get(p + 16) {
                    crate::prefetch::read(&raw const jobs[key_index(ahead)]);
                }
                *out.add(p) = jobs[key_index(key)];
            }
        }
    }
}

/// All tasks of sort stage `stage` are done: the next stage and its number
/// of tasks, or None when the jobs are sorted.
pub(super) fn sort_stage_done(inner: &mut Inner, stage: usize) -> Option<(usize, usize)> {
    inner.sort_stages_ended[stage - ST_KEYS] = Instant::now();
    let bufs = &mut inner.b;
    match stage {
        ST_KEYS => {
            // Counts to the first position of each (chunk, bucket); a
            // bucket is a task of `ST_BUCKETS`.
            let chunks = bufs.bucket_counts.len() / NBUCKETS;
            bufs.bucket_starts.clear();
            let mut pos = 0u32;
            for bucket in 0..NBUCKETS {
                bufs.bucket_starts.push(pos);
                for chunk in 0..chunks {
                    let count = &mut bufs.bucket_counts[chunk * NBUCKETS + bucket];
                    (*count, pos) = (pos, pos + *count);
                }
            }
            bufs.bucket_starts.push(pos);
            if inner.split {
                // The first-part runs by bucket, then chunk (job order).
                let mut pos = 0u32;
                for bucket in 0..LEAD_BUCKETS {
                    for chunk in 0..chunks {
                        let count = &mut bufs.lead_counts[chunk * LEAD_BUCKETS + bucket];
                        (*count, pos) = (pos, pos + *count);
                    }
                }
                bufs.first_runs = pos as usize;
            }
            Some((ST_SCATTER, chunks))
        }
        ST_SCATTER => Some((ST_BUCKETS, NBUCKETS)),
        _ if inner.split => {
            let n = inner.jobs.len();
            inner.first_runs = u32::try_from(bufs.first_runs).unwrap_or(u32::MAX);
            // SAFETY: the tasks wrote the first-part runs and a rest run per
            // job (and sorted `keys_tmp`).
            unsafe {
                inner.runs.set_len(bufs.first_runs + n);
                inner.feasible = bufs.first_runs
                    + std::slice::from_raw_parts(bufs.keys_tmp_ptr.0.cast_const(), n)
                        .partition_point(|&k| k >> 63 == 0);
            }
            None
        }
        _ => {
            let n = inner.jobs.len();
            // SAFETY: the tasks wrote all of `out` (and sorted `keys_tmp`).
            unsafe {
                bufs.out.set_len(n);
                inner.feasible = std::slice::from_raw_parts(bufs.keys_tmp_ptr.0.cast_const(), n)
                    .partition_point(|&k| k >> 63 == 0);
            }
            std::mem::swap(&mut inner.jobs, &mut bufs.out);
            None
        }
    }
}
