//! The threads of a pool: the round loop over a thread's lanes, and what they
//! run next.

use super::all::AllStep;
use super::build::{build, build_task};
use super::first_pass::{entry_job, infeasible_run, PassState, MAX_PHASES};
use super::leads::{lead_of, lead_run, run_children, run_job};
use super::sync::Mutex;
use super::{
    add_f32, Bufs, CubeCtx, Inner, Local, Output, Pool, RarelyWritten, SharedLane, Worker,
    C_BUILDS, C_FRESH, C_IDLE, C_JOBS, C_OPEN, C_REFILL, C_REFILL_FAIL, C_ROUNDS, C_SCANS,
    C_VISITS, FULL, KEEP, NCOUNT, NO_SLOT, TRACE_COUNTERS, TRACE_IDLE,
};
use crate::lanes::jobs::{moves_after, Job};
use crate::lanes::{max_target, target_step, Phase, Step};
use crate::simd::Cube;
use crate::solutions::Collector;
use crate::solver::{Solver, Stats, ALL_MOVES};
use crossbeam_utils::CachePadded;
use std::cell::UnsafeCell;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8};
use std::sync::Arc;
use std::time::Instant;

/// Most jobs a thread claims at once.
const CHUNK_MAX: u32 = 64;

/// The `Local` of slot `slot`, unchecked (the claim and refill paths run
/// once per job: no bounds check or `unwrap` there).
///
/// # Safety
/// `slot` is joined: `locals[slot]` is `Some` (a slot of a job this worker
/// claimed, started or ended, until it is released; slots are never
/// removed, only emptied by `release`).
#[inline(always)]
pub(super) unsafe fn joined(locals: &mut [Option<Local>], slot: usize) -> &mut Local {
    debug_assert!(matches!(locals.get(slot), Some(Some(_))));
    // SAFETY: the caller's contract.
    unsafe { locals.get_unchecked_mut(slot).as_mut().unwrap_unchecked() }
}

/// `joined`, shared.
///
/// # Safety
/// As for `joined`.
#[inline(always)]
pub(super) unsafe fn joined_ref(locals: &[Option<Local>], slot: usize) -> &Local {
    debug_assert!(matches!(locals.get(slot), Some(Some(_))));
    // SAFETY: the caller's contract.
    unsafe { locals.get_unchecked(slot).as_ref().unwrap_unchecked() }
}

/// Round `round` is at or after round `other` (wrapping).
pub(super) fn after(round: u32, other: u32) -> bool {
    round.wrapping_sub(other) < u32::MAX / 2
}

// `Worker::rounds`'s section (see `crate::hot`).
crate::hot_section!(".text.hot_share", crate::hot::SHARE_PAD);

impl Worker<'_, '_, false> {
    /// `round_loop` in HTM, alone in its section (see `crate::hot`).
    #[inline(never)]
    #[cfg_attr(
        all(target_arch = "x86_64", target_os = "linux"),
        unsafe(link_section = ".text.hot_share")
    )]
    fn rounds(&mut self, solver: &Solver, stop: &AtomicBool, round: &mut u32) -> bool {
        self.round_loop(solver, stop, round)
    }
}

impl Worker<'_, '_, true> {
    /// `round_loop` in QTM (outside the HTM loop's section).
    #[inline(never)]
    fn rounds(&mut self, solver: &Solver, stop: &AtomicBool, round: &mut u32) -> bool {
        self.round_loop(solver, stop, round)
    }
}

impl<'w, 'a, const QTM: bool, const ALL: bool> Worker<'w, 'a, QTM, ALL> {
    /// A worker of `pool` with `nlanes` lanes (at least one).
    // (Inlined: the frame of the function that runs it is the worker's.)
    #[inline(always)]
    pub(super) fn new(
        pool: &'w Pool<'a>,
        solver: &'w Solver<'w>,
        nlanes: usize,
        id: usize,
        output: Output<'w>,
    ) -> Self {
        Worker {
            pool,
            solver,
            id,
            output,
            lanes: (0..nlanes.max(1)).map(|_| SharedLane::new()).collect(),
            active_lanes: 0,
            locals: Vec::new(),
            bufs: Bufs::own(),
            epoch: 0,
            solved: 0,
            split_wait: 0,
            split_backoff: 0,
            donate_wait: 0,
            donate_backoff: 0,
            counts: [0; NCOUNT],
        }
    }

    /// The round loop of this worker's metric: `rounds` of
    /// `Worker<false>` or `Worker<true>`, which differ only in placement
    /// (for all solutions: `rounds_all`).
    #[inline(always)]
    fn rounds_of_metric(&mut self, stop: &AtomicBool, round: &mut u32) -> bool {
        let solver = self.solver;
        if ALL {
            return self.rounds_all(solver, stop, round);
        }
        let this = std::ptr::from_mut(self);
        if QTM {
            // SAFETY: with `QTM` true and `ALL` false, `Self` is
            // `Worker<'w, 'a, true>`: the cast is the identity.
            unsafe { &mut *this.cast::<Worker<'w, 'a, true>>() }.rounds(solver, stop, round)
        } else {
            // SAFETY: as above, with `QTM` false.
            unsafe { &mut *this.cast::<Worker<'w, 'a, false>>() }.rounds(solver, stop, round)
        }
    }

    /// `round_loop` of a search for all solutions (outside the HTM loop's
    /// section).
    #[inline(never)]
    fn rounds_all(&mut self, solver: &Solver, stop: &AtomicBool, round: &mut u32) -> bool {
        self.round_loop(solver, stop, round)
    }

    pub(super) fn run(&mut self, stop: &AtomicBool) {
        let mut round = 0u32;
        loop {
            if self.active_lanes == 0 && !self.idle_wait(stop) {
                break;
            }
            if !self.rounds_of_metric(stop, &mut round) {
                break;
            }
        }
        if ALL {
            self.cancel_all();
        }
        // (Only with `stop` can jobs be left; their cubes are not reported.)
        for slot in 0..self.locals.len() {
            if matches!(&self.locals[slot], Some(l) if l.pending == 0) {
                self.release(slot);
            }
        }
        self.unwant();
    }

    /// Visit the active lanes round-robin (as `run_lanes` does) until none
    /// is left (true) or `stop` is set (false). Job ends are handled by
    /// `on_end` (which may swap another lane into position i), the rest
    /// once per round by `maintain`. (Kept apart from the cold code, and
    /// placed at a fixed offset of a 64-byte line: see `crate::hot`.)
    // The solver is a parameter (noalias: the table pointer stays in a
    // register). (Inlined into `rounds`, which has the HTM one's section.)
    #[inline(always)]
    fn round_loop(&mut self, solver: &Solver, stop: &AtomicBool, round: &mut u32) -> bool {
        while self.active_lanes > 0 {
            self.counts[C_ROUNDS] += 1;
            let mut active = self.active_lanes;
            // The lanes by pointer (`next` to `end`), as in `run_lanes`: an
            // index would cost a multiply (by the lane's size) at the start
            // of every visit's value chain. The pointers are made again after
            // `on_end`, which may swap lanes.
            let mut lanes = self.lanes.as_mut_ptr();
            // SAFETY: `active <= lanes.len()`.
            let (mut next, mut end) = (lanes, unsafe { lanes.add(active) });
            while next < end {
                // SAFETY: `next` is one of the active lanes, and nothing
                // else accesses it during the visit.
                let lane = unsafe { &mut (*next).lane };
                let value = lane.pending_value(solver);
                let outcome = match lane.phase {
                    Phase::WaitOther => {
                        let Some(learned) = lane.resolve_other(value, solver) else {
                            // SAFETY: at most one past the active lanes.
                            next = unsafe { next.add(1) };
                            continue;
                        };
                        lane.advance(solver, learned)
                    }
                    Phase::WaitMoved => lane.resolve_moved(value, solver),
                };
                match outcome {
                    // SAFETY: as above.
                    Step::Pending => next = unsafe { next.add(1) },
                    outcome => {
                        // SAFETY: `next` points into `lanes`.
                        let mut i = unsafe { next.offset_from(lanes) }.cast_unsigned();
                        if self.on_end(i, matches!(outcome, Step::Found)) {
                            i += 1;
                        }
                        active = self.active_lanes;
                        lanes = self.lanes.as_mut_ptr();
                        // SAFETY: `i <= active <= lanes.len()`.
                        (next, end) = unsafe { (lanes.add(i), lanes.add(active)) };
                    }
                }
            }
            *round = round.wrapping_add(1);
            self.counts[C_VISITS] += active as u64;
            if active < self.lanes.len()
                || self.pool.solved.load(Relaxed) != self.solved
                || self.pool.hungry.load(Relaxed) != 0
            {
                self.maintain(*round);
            }
            if stop.load(Relaxed) {
                return false;
            }
        }
        true
    }

    /// The search work of this thread so far: its lanes' nodes and
    /// lookups, whose counters run on from job to job (`end_job` takes
    /// differences), so the jobs in progress count too. (Out of line and
    /// cold: called once, after `run`.)
    #[cold]
    #[inline(never)]
    pub(super) fn work(&self) -> Stats {
        let mut work = Stats::default();
        for sl in &self.lanes {
            work.nodes += sl.lane.stats.nodes;
            work.lookups += sl.lane.stats.lookups;
            if sl.slot != NO_SLOT {
                work.lookups += self.counts[C_ROUNDS] - sl.start_round;
            }
        }
        work
    }

    /// Lane `i`'s job ended (`found`: with a solution): account for it and
    /// `restart` the lane. Returns false if there was no work: the lane was
    /// deactivated (another lane took its place).
    ///
    /// With `ALL` a solution does not end the job: it is recorded and the
    /// lane goes on (`found_all`); the job ends later, as one without.
    #[inline(never)]
    fn on_end(&mut self, i: usize, found: bool) -> bool {
        let Some(slot) = self.job_ended(i, found) else {
            return true;
        };
        if self.restart(i, Some(slot)) {
            return true;
        }
        self.deactivate(i);
        false
    }

    /// Account for the end of lane `i`'s job (`found`: with a solution);
    /// returns its slot, or `None` if the job goes on after all (`ALL`).
    #[inline(always)]
    fn job_ended(&mut self, i: usize, mut found: bool) -> Option<usize> {
        if found {
            if ALL {
                match self.found_all(i) {
                    AllStep::Pending => return None,
                    AllStep::JobDone => found = false,
                    AllStep::CubeDone => {}
                }
            } else {
                self.found(i);
            }
        }
        let slot = self.end_job(i, !found);
        if ALL {
            self.time_limit_all(slot);
        }
        Some(slot)
    }

    /// Give lane `i` (not running a job) new work and advance it to its
    /// first lookup, past jobs that end before (as stream mode does within
    /// `advance`). Returns false if there is no work. `prefer`: the slot of
    /// its last job.
    fn restart(&mut self, i: usize, mut prefer: Option<usize>) -> bool {
        loop {
            if !self.refill(i, prefer) {
                return false;
            }
            // SAFETY: `i < lanes.len()` (an active lane, or the first idle
            // one in `fill_idle`).
            let lane = unsafe { &mut self.lanes.get_unchecked_mut(i).lane };
            let found = match lane.advance_after(self.solver, 0) {
                Step::Pending => return true,
                step => matches!(step, Step::Found),
            };
            prefer = self.job_ended(i, found);
            if prefer.is_none() {
                return true;
            }
        }
    }

    /// Account for the end of lane `i`'s job; returns its slot.
    pub(super) fn end_job(&mut self, i: usize, stat: bool) -> usize {
        // SAFETY: `i < lanes.len()` (see `restart`); a lane with a job has
        // its cube's slot, which is joined.
        let sl = unsafe { self.lanes.get_unchecked_mut(i) };
        let slot = sl.slot;
        sl.slot = NO_SLOT;
        let loc = unsafe { joined(&mut self.locals, slot) };
        loc.nodes += sl.lane.stats.nodes - sl.nodes_at_start;
        let lookups = self.counts[C_ROUNDS] - sl.start_round;
        sl.lane.stats.lookups += lookups;
        loc.lookups += lookups;
        loc.untold_nodes += sl.lane.stats.nodes - sl.nodes_at_start;
        loc.untold_jobs += 1;
        let inner = loc.ctx.inner();
        let phases = inner.phases;
        if stat && inner.record_leads && sl.lead_children != 0 && sl.lane.stack[0].normal {
            // SAFETY: the job is one of the iteration's, and with
            // `record_leads` there is a lead per possible job (`MAX_JOBS`).
            debug_assert!((sl.job as usize) < inner.jobs.len().min(inner.leads.len()));
            let (job, lead_slot) = unsafe {
                (
                    inner.jobs.get_unchecked(sl.job as usize),
                    inner.leads.get_unchecked(sl.job as usize),
                )
            };
            let children = moves_after(job) & sl.lead_children;
            let lead = lead_of(&sl.lane.child_stats, children, inner.write_tag);
            lead_slot.store(lead, Relaxed);
        }
        // (In a first pass, only the last phase's entries give statistics:
        // its target is the next iteration's.)
        if stat && u32::from(sl.phase) + 1 == phases {
            // SAFETY: the job is one of the iteration's, which has a
            // statistic per job (`finish_build`); it cannot be rebuilt while
            // the job is outstanding.
            debug_assert!((sl.job as usize) < inner.stats.len());
            let job_stat = unsafe { inner.stats.get_unchecked(sl.job as usize) };
            if sl.split {
                add_f32(job_stat, sl.lane.job_stat);
            } else {
                // (Nobody else writes it; it was 0.)
                job_stat.store(sl.lane.job_stat.to_bits(), Relaxed);
            }
        }
        loc.pending -= 1;
        if phases > 1 {
            let phase = usize::from(sl.phase);
            // SAFETY: phases are below `phases <= MAX_PHASES`.
            unsafe { *loc.phase_pending.get_unchecked_mut(phase) -= 1 };
            self.phase_ended(slot, phase);
        }
        slot
    }

    pub(super) fn deactivate(&mut self, i: usize) {
        self.active_lanes -= 1;
        debug_assert!(i <= self.active_lanes);
        // SAFETY: `i` and the last active lane are below `lanes.len()`
        // (`ptr::swap` allows them to be the same lane).
        unsafe {
            let base = self.lanes.as_mut_ptr();
            std::ptr::swap(base.add(i), base.add(self.active_lanes));
        }
    }

    /// Give lane `li` (not running a job) new work; `prefer`: the slot of
    /// its last job.
    fn refill(&mut self, li: usize, prefer: Option<usize>) -> bool {
        // (A piece first: its job holds up the iteration.)
        if matches!(self.mailbox(), Some(m) if m.state.load(Relaxed) == FULL) && self.piece(li) {
            // (The cube of the lane's last job may have nothing pending
            // any more: its jobs are to be counted down.)
            if let Some(slot) = prefer {
                self.settle(slot);
                self.leave(slot);
            }
            return true;
        }
        if let Some(slot) = prefer {
            if self.continue_local(li, slot) {
                return true;
            }
        }
        // (Slots are never removed: `slot` stays below `locals.len()`.)
        for slot in 0..self.locals.len() {
            // SAFETY: see above.
            if matches!(unsafe { self.locals.get_unchecked(slot) }, Some(l) if l.next < l.end)
                && self.continue_local(li, slot)
            {
                return true;
            }
        }
        // (Kept cubes: no need to look for them.)
        if self.pool.few() {
            for slot in 0..self.locals.len() {
                // SAFETY: as above.
                if matches!(unsafe { self.locals.get_unchecked(slot) }, Some(l) if l.ctx.unclaimed() > 0)
                    && self.continue_local(li, slot)
                {
                    return true;
                }
            }
        }
        self.counts[C_REFILL] += 1;
        let ok = self.fresh(li) || self.open_cube(li) || self.split(li);
        self.counts[C_REFILL_FAIL] += u64::from(!ok);
        ok
    }

    /// Start a job of the cube in `slot` in lane `li`, claiming more jobs if
    /// needed. Releases the slot if nothing is left to do there (unless the
    /// cube is kept).
    fn continue_local(&mut self, li: usize, slot: usize) -> bool {
        loop {
            if self.take(li, slot) {
                return true;
            }
            self.settle(slot);
            if !self.claim(slot) {
                break;
            }
        }
        self.leave(slot);
        false
    }

    /// Leave the cube in `slot` if nothing is pending there, unless it is
    /// kept.
    #[inline(always)]
    pub(super) fn leave(&mut self, slot: usize) {
        // SAFETY: `slot` is joined (the callers'; only `release` empties it).
        let loc = unsafe { joined_ref(&self.locals, slot) };
        if loc.pending == 0 && !self.keep(&loc.ctx) {
            self.release(slot);
        }
    }

    /// With few cubes in progress, a thread stays with (at most `KEEP`)
    /// unsolved cubes it has nothing to do on: its next jobs there need no
    /// search of the open list, nor joining again (atomics on lines shared
    /// by all threads, at every iteration).
    fn keep(&self, ctx: &CubeCtx) -> bool {
        !ctx.done.load(Relaxed)
            && self.pool.few()
            && self.locals.iter().filter(|l| l.is_some()).count() <= KEEP
    }

    /// Leave the kept cubes that were solved (nothing pending).
    pub(super) fn release_done(&mut self) {
        // (Slots are never removed: `slot` stays below `locals.len()`.)
        for slot in 0..self.locals.len() {
            // SAFETY: see above.
            let local = unsafe { self.locals.get_unchecked(slot) };
            if matches!(local, Some(l) if l.pending == 0 && l.ctx.done.load(Relaxed)) {
                // (Clears the claimed count.)
                self.settle(slot);
                self.release(slot);
            }
        }
    }

    /// Start the next claimed job of `slot` in lane `li`.
    pub(super) fn take(&mut self, li: usize, slot: usize) -> bool {
        // SAFETY (`joined` here and below): `slot` is joined (callers pass
        // the slot of a claimed or ended job, or one that is `Some`).
        let loc = unsafe { joined(&mut self.locals, slot) };
        if loc.next < loc.end && loc.ctx.done.load(Relaxed) {
            // (dropped)
            loc.pending -= loc.end - loc.next;
            loc.next = loc.end;
        }
        loop {
            let loc = unsafe { joined(&mut self.locals, slot) };
            if loc.next >= loc.end {
                return false;
            }
            let ctx = &*loc.ctx;
            let inner = ctx.inner();
            let (mut job, target, phase) = entry_job::<QTM>(inner, loc.next);
            if inner.phases > 1 {
                // (A first pass's entries that are infeasible in their phase
                // are skipped before the job's cubes are made, and those as
                // long as a solution found are of no use. Up to the end of
                // the phase or of the claimed entries.)
                let count = (loc.end - loc.next).min(inner.phase_entries - job);
                let skipped = if target >= ctx.rarely_written.pass_limit.load(Relaxed) {
                    count
                } else {
                    infeasible_run::<QTM>(inner, job, count, target)
                };
                loc.next += skipped;
                loc.pending -= skipped;
                // SAFETY: phases are below `phases <= MAX_PHASES`.
                unsafe { *loc.phase_pending.get_unchecked_mut(usize::from(phase)) -= skipped };
                if skipped == count {
                    self.phase_ended(slot, usize::from(phase));
                    continue;
                }
                job += skipped;
            }
            let entry = loc.next;
            loc.next += 1;
            // (A split iteration's run: a job and its root children.)
            let (job, children) = if inner.split {
                // SAFETY: a split iteration's claim entries are its runs.
                debug_assert!((job as usize) < inner.runs.len());
                let run = *unsafe { inner.runs.get_unchecked(job as usize) };
                (run_job(run), run_children(run))
            } else {
                (job, ALL_MOVES)
            };
            let phases = inner.phases;
            // SAFETY: claimed entries (and runs) are of jobs of the iteration
            // (at most `feasible.max(1)` per phase, and there is at least one
            // job).
            debug_assert!((job as usize) < inner.jobs.len());
            let job_entry = unsafe { inner.jobs.get_unchecked(job as usize) };
            // SAFETY: `li < lanes.len()` (see `restart`).
            let sl = unsafe { self.lanes.get_unchecked_mut(li) };
            let lane = &mut sl.lane;
            // SAFETY: a shared lane has its one job slot (`SharedLane::new`).
            if unsafe { lane.setup_shared(job_entry, ctx.root, ctx.root_inverse, target) } {
                // (The jobs and statistics were fetched when claimed.)
                self.counts[C_JOBS] += 1;
                sl.slot = slot;
                sl.job = job;
                sl.split = false;
                sl.phase = phase;
                sl.nodes_at_start = lane.stats.nodes;
                sl.start_round = self.counts[C_ROUNDS];
                if inner.split || inner.record_leads {
                    lead_run(sl, inner, entry, children);
                }
                if self.pool.trace {
                    sl.started = Instant::now();
                    sl.entry = entry;
                }
                return true;
            }
            // infeasible (statistic 0, as in stream mode)
            loc.pending -= 1;
            if phases > 1 {
                // SAFETY: phases are below `phases <= MAX_PHASES`.
                unsafe { *loc.phase_pending.get_unchecked_mut(usize::from(phase)) -= 1 };
                self.phase_ended(slot, usize::from(phase));
            }
        }
    }

    /// An entry (or piece) of phase `phase` of `slot`'s first pass ended: if
    /// none of this thread's is left, count them down from the cube's, and
    /// if they were the last, the phase ended (`phase_done`).
    fn phase_ended(&mut self, slot: usize, phase: usize) {
        // SAFETY: `slot` is joined (that of the entry that ended) and
        // phases are below `phases <= MAX_PHASES`.
        debug_assert!(phase < MAX_PHASES);
        let loc = unsafe { joined(&mut self.locals, slot) };
        let (pending, claimed, left) = unsafe {
            (
                *loc.phase_pending.get_unchecked(phase),
                loc.phase_claimed.get_unchecked_mut(phase),
                loc.ctx.phase_left.get_unchecked(phase),
            )
        };
        if pending != 0 || *claimed == 0 {
            return;
        }
        let ended = std::mem::take(claimed);
        if left.fetch_sub(ended, AcqRel) == ended {
            let ctx = loc.ctx.clone();
            self.phase_done(&ctx);
        }
    }

    /// Claim more jobs of the cube in `slot` (none must be unstarted).
    pub(super) fn claim(&mut self, slot: usize) -> bool {
        // SAFETY: `slot` is joined (see `take`).
        let loc = unsafe { joined(&mut self.locals, slot) };
        debug_assert!(loc.next >= loc.end);
        let divisor = 2 * self.pool.nthreads;
        // SAFETY: `Pool::new` makes `nthreads` at least 1, and below 2^31
        // (it allocates a mailbox of over 3 KB per thread). (A value-range
        // hint: no division-by-zero check.)
        unsafe { std::hint::assert_unchecked(divisor != 0) };
        // (Chunks shrink as the iteration runs out.)
        let chunk = (loc.ctx.unclaimed() / divisor).clamp(1, CHUNK_MAX);
        let claimed = loc.ctx.claim(chunk);
        if let Some(progress) = self.pool.progress {
            self.tell_work(slot);
            if let Some((first, count)) = claimed {
                progress.taken((first + count) as usize);
            }
        }
        let Some((first, count)) = claimed else {
            return false;
        };
        // SAFETY: as above.
        let loc = unsafe { joined(&mut self.locals, slot) };
        loc.next = first;
        loc.end = first + count;
        loc.pending += count;
        loc.claimed += u64::from(count);
        let inner = loc.ctx.inner();
        let mut jobs = (first, loc.end);
        if inner.phases > 1 {
            // (A first pass's entries: per phase, all the jobs again.)
            let per_phase = inner.phase_entries;
            // SAFETY: a first pass has at least one entry per phase
            // (`finish_build`; a value-range hint).
            unsafe { std::hint::assert_unchecked(per_phase != 0) };
            let mut entry = first;
            while entry < loc.end {
                let phase = entry / per_phase;
                let phase_end = ((phase + 1) * per_phase).min(loc.end);
                // SAFETY: claimed entries are below `phases * per_phase`,
                // and `phases <= MAX_PHASES`.
                debug_assert!((phase as usize) < MAX_PHASES);
                unsafe {
                    *loc.phase_pending.get_unchecked_mut(phase as usize) += phase_end - entry;
                    *loc.phase_claimed.get_unchecked_mut(phase as usize) +=
                        u64::from(phase_end - entry);
                }
                entry = phase_end;
            }
            let base = first / per_phase * per_phase;
            jobs = (first - base, (loc.end - base).min(per_phase));
        }
        // The claimed jobs and their statistics (written at their ends):
        // the lines were written by other threads (the jobs by the build,
        // the statistics by the publication), and lanes take the jobs one
        // after another.
        // (By address, which a prefetch needs not be valid at: no bounds
        // checks. The claimed jobs are in range anyway.)
        let (first, end) = (jobs.0 as usize, jobs.1 as usize);
        let (job_lines, stat_lines) = (inner.jobs.as_ptr(), inner.stats.as_ptr());
        if inner.split {
            // (The runs' jobs are scattered.)
            // SAFETY: claimed entries are below the run count (`first..end`
            // is within `runs`).
            debug_assert!(end <= inner.runs.len());
            for &run in unsafe { inner.runs.get_unchecked(first..end) } {
                let job = run_job(run) as usize;
                crate::prefetch::read(job_lines.wrapping_add(job));
                crate::prefetch::write(stat_lines.wrapping_add(job));
            }
            return true;
        }
        for i in (first..end).step_by(4) {
            crate::prefetch::read(job_lines.wrapping_add(i));
        }
        crate::prefetch::read(job_lines.wrapping_add(end - 1));
        for i in (first..end).step_by(16) {
            crate::prefetch::write(stat_lines.wrapping_add(i));
        }
        crate::prefetch::write(stat_lines.wrapping_add(end - 1));
        if inner.record_leads {
            let lead_lines = inner.leads.as_ptr();
            for i in (first..end).step_by(16) {
                crate::prefetch::write(lead_lines.wrapping_add(i));
            }
        }
        true
    }

    /// If no job of `slot` is pending, count its finished jobs down from
    /// the cube's outstanding jobs, and build the next iteration if they
    /// were the last.
    pub(super) fn settle(&mut self, slot: usize) {
        // SAFETY: `slot` is joined (see `take`).
        let loc = unsafe { joined(&mut self.locals, slot) };
        if loc.ctx.done.load(Relaxed) {
            // drop the unstarted jobs
            loc.pending -= loc.end - loc.next;
            loc.next = loc.end;
        }
        if loc.pending != 0 || loc.claimed == 0 {
            return;
        }
        let claimed = loc.claimed;
        loc.claimed = 0;
        if self.pool.trace {
            if let Some(t) = loc.ctx.thread_done_ns.get(self.id) {
                t.store(
                    u64::try_from(loc.ctx.started.elapsed().as_nanos()).unwrap_or(0),
                    Relaxed,
                );
            }
        }
        if self.pool.trace_bits & TRACE_COUNTERS != 0 || self.pool.progress.is_some() {
            self.tell_work(slot);
        }
        // SAFETY: as above.
        let loc = unsafe { joined(&mut self.locals, slot) };
        // (Release: the statistics of the jobs; Acquire: everybody else's.)
        if loc.ctx.outstanding.fetch_sub(claimed, AcqRel) == claimed && !loc.ctx.done.load(Acquire)
        {
            let ctx = loc.ctx.clone();
            if self.pass_solution(&ctx) {
                return;
            }
            // (All solutions: up to the limit, at most `MAX_TARGET`.)
            if ALL && self.iteration_done_all(&ctx) {
                return;
            }
            // No iteration past `MAX_TARGET` (`MAX_TARGET_QTM`; see
            // `build`): no solution.
            if ctx.inner().target + target_step(QTM) > max_target(QTM) {
                self.finish(&ctx);
                return;
            }
            self.counts[C_BUILDS] += 1;
            self.build(&ctx, false);
        }
    }

    /// Tell the trace and `Pool::progress` of the jobs of the cube in `slot`
    /// that ended here since the last time.
    #[cold]
    #[inline(never)]
    fn tell_work(&mut self, slot: usize) {
        let Some(Some(loc)) = self.locals.get_mut(slot) else {
            return;
        };
        let nodes = std::mem::take(&mut loc.untold_nodes);
        let jobs = std::mem::take(&mut loc.untold_jobs);
        if self.pool.trace_bits & TRACE_COUNTERS != 0 {
            let counters = &loc.ctx.rarely_written;
            counters.iteration_nodes.fetch_add(nodes, Relaxed);
            counters.iteration_jobs.fetch_add(jobs, Relaxed);
        }
        if let Some(progress) = self.pool.progress {
            progress.work(jobs, nodes);
        }
    }

    /// Build the next iteration of `ctx` (the first one if `first`).
    fn build(&mut self, ctx: &Arc<CubeCtx>, first: bool) {
        let (own, solver, pool) = (&mut self.bufs, self.solver, self.pool);
        if build::<QTM, ALL>(own, solver, pool, ctx, first) {
            while build_task::<QTM>(own, solver, pool, ctx, self.id) {}
        }
    }

    /// Leave the cube in `slot` (nothing pending).
    fn release(&mut self, slot: usize) {
        // (Always joined: see `settle`.)
        let Some(loc) = self.locals.get_mut(slot).and_then(Option::take) else {
            return;
        };
        // (`counted_down`: every path that ends the last pending job of a
        // cube settles it, also at the exit of `run`.)
        debug_assert!(loc.pending == 0 && loc.claimed == 0);
        let ctx = loc.ctx;
        ctx.rarely_written.nodes.fetch_add(loc.nodes, Relaxed);
        ctx.rarely_written.lookups.fetch_add(loc.lookups, Relaxed);
        if ctx.parts.fetch_sub(1, AcqRel) == 1 {
            // Nobody works on the cube any more (the open list only reads
            // its atomics): recycle its buffers.
            // SAFETY: see above.
            let inner = std::mem::replace(unsafe { &mut *ctx.inner.get() }, Inner::new(vec![], 0));
            let mut spare = self.pool.spare.lock();
            if spare.len() < self.pool.nthreads as usize {
                spare.push(inner);
            }
            drop(spare);
            let (solution, seconds) = std::mem::take(&mut *ctx.result.lock());
            let stats = Stats {
                nodes: ctx.rarely_written.nodes.load(Relaxed),
                lookups: ctx.rarely_written.lookups.load(Relaxed),
            };
            if ALL {
                self.report_all(&ctx, stats, seconds);
                return;
            }
            self.done(ctx.index, solution, stats, seconds);
        }
    }

    /// (One solution.) Report a cube's result (see `Done`).
    fn done(&mut self, index: usize, solution: Option<Vec<u8>>, stats: Stats, seconds: f64) {
        if let Output::One(done) = &mut self.output {
            done(index, solution, stats, seconds);
        }
    }

    /// The slot of `ctx`, joining it if needed (None if it is finished).
    pub(super) fn local(&mut self, ctx: &Arc<CubeCtx>) -> Option<usize> {
        let joined = |local: &Option<Local>| matches!(local, Some(l) if Arc::ptr_eq(&l.ctx, ctx));
        if let Some(slot) = self.locals.iter().position(joined) {
            return Some(slot);
        }
        // (Like upgrading a weak reference: never revive a reported cube.)
        let mut parts = ctx.parts.load(Acquire);
        loop {
            if parts == 0 {
                return None;
            }
            match ctx
                .parts
                .compare_exchange_weak(parts, parts + 1, AcqRel, Acquire)
            {
                Ok(_) => break,
                Err(now) => parts = now,
            }
        }
        Some(self.add_local(ctx))
    }

    /// Join `ctx`, for which this thread has taken a part: its new slot.
    fn add_local(&mut self, ctx: &Arc<CubeCtx>) -> usize {
        let loc = Local {
            ctx: ctx.clone(),
            next: 0,
            end: 0,
            pending: 0,
            claimed: 0,
            phase_pending: [0; MAX_PHASES],
            phase_claimed: [0; MAX_PHASES],
            nodes: 0,
            lookups: 0,
            untold_nodes: 0,
            untold_jobs: 0,
        };
        let free = self
            .locals
            .iter_mut()
            .enumerate()
            .find(|(_, l)| l.is_none());
        if let Some((slot, free)) = free {
            *free = Some(loc);
            slot
        } else {
            self.locals.push(Some(loc));
            self.locals.len() - 1
        }
    }

    /// Start a fresh cube in lane `li`.
    pub(super) fn fresh(&mut self, li: usize) -> bool {
        let pool = self.pool;
        let solver = self.solver;
        while !pool.no_fresh.load(Relaxed) {
            // (All solutions: no new cube once the lists are cancelled.)
            if ALL && self.mode().is_some_and(|mode| mode.options.cancelled()) {
                return false;
            }
            // (A load first: idle threads call this often.)
            if pool.active.load(Relaxed) >= pool.max_active {
                return false;
            }
            if pool.active.fetch_add(1, AcqRel) >= pool.max_active {
                pool.active.fetch_sub(1, AcqRel);
                return false;
            }
            let index = pool.next.fetch_add(1, Relaxed);
            let Some(cubie) = (pool.cubes)(index) else {
                pool.no_fresh.store(true, Release);
                pool.active.fetch_sub(1, AcqRel);
                pool.epoch.fetch_add(1, Release);
                return false;
            };
            let started = Instant::now();
            let root = Cube::from_cubie(&cubie);
            if root.is_solved() {
                pool.active.fetch_sub(1, AcqRel);
                if ALL {
                    if let Some(mode) = self.mode() {
                        let list = Collector::solved(solver.metric(), &mode.options);
                        (mode.done)(index, list, Stats::default(), 0.0);
                    }
                    continue;
                }
                self.done(index, Some(vec![]), Stats::default(), 0.0);
                continue;
            }
            let root_inverse = root.inverse();
            let bound = solver.lower_bound(root);
            let bound_inverse = solver.lower_bound(root_inverse);
            if ALL && !self.fresh_all(index, root, (bound, bound_inverse), started) {
                continue;
            }
            let spare = pool.spare.lock().pop();
            let mut inner = spare.unwrap_or_else(Inner::touched);
            inner.target = solver.first_target(root, bound, bound_inverse);
            inner.tag_base = u32::try_from(index % 64).unwrap_or(0) * 4;
            let ctx = Arc::new(CubeCtx {
                index,
                started,
                root,
                root_inverse,
                sym_filter: if ALL {
                    Self::filter_all(solver, root)
                } else {
                    solver.sym_filter(root, root_inverse)
                },
                claim: CachePadded::new(AtomicU64::new(0)),
                task: CachePadded::new(AtomicU64::new(0)),
                task_left: CachePadded::new(AtomicU32::new(0)),
                outstanding: CachePadded::new(AtomicU64::new(0)),
                done: AtomicBool::new(false),
                phase_left: CachePadded::new(std::array::from_fn(|_| AtomicU64::new(0))),
                trace: pool.trace,
                parts: CachePadded::new(AtomicU32::new(1)),
                rarely_written: CachePadded::new(RarelyWritten {
                    pass_limit: AtomicU8::new(u8::MAX),
                    ..RarelyWritten::default()
                }),
                result: Mutex::new((None, 0.0)),
                pass: Mutex::new(PassState::default()),
                task_log: (0..1024).map(|_| Default::default()).collect(),
                thread_done_ns: (0..pool.nthreads).map(|_| AtomicU64::new(0)).collect(),
                inner: UnsafeCell::new(inner),
            });
            {
                // SAFETY: nobody else knows the cube yet.
                let inner = unsafe { &mut *ctx.inner.get() };
                inner.jobs.clear();
                inner.jobs.push(Job::root(bound, bound_inverse));
                inner.stats.clear();
                inner.build_started = started;
                inner.extended = started;
            }
            // Join before `build` publishes the cube: from then on another
            // thread may solve and report it, and joining would fail. (Not
            // yet: the "unsolved" part, which this thread holds, keeps it.)
            ctx.parts.fetch_add(1, AcqRel);
            let slot = self.add_local(&ctx);
            self.build(&ctx, true);
            #[cfg(test)]
            if pool.pause_after_publish {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            self.counts[C_FRESH] += 1;
            if self.continue_local(li, slot) {
                return true;
            }
        }
        false
    }

    /// Start a job of the oldest cube with unclaimed jobs in lane `li`.
    fn open_cube(&mut self, li: usize) -> bool {
        for _ in 0..4 {
            self.counts[C_SCANS] += 1;
            let Some(ctx) = self.pool.find_open(false) else {
                return false;
            };
            if let Some(slot) = self.local(&ctx) {
                if self.continue_local(li, slot) {
                    self.counts[C_OPEN] += 1;
                    return true;
                }
            }
        }
        false
    }

    /// Once per round if lanes are idle, a cube was solved or other threads
    /// are hungry.
    #[inline(never)]
    pub(super) fn maintain(&mut self, round: u32) {
        let solved = self.pool.solved.load(Acquire);
        if solved != self.solved {
            self.solved = solved;
            self.cancel_done(round);
            self.release_done();
        }
        if self.active_lanes < self.lanes.len() {
            let epoch = self.pool.epoch.load(Acquire);
            if epoch != self.epoch || after(round, self.split_wait) {
                self.epoch = epoch;
                self.fill_idle(round);
            }
        }
        if self.pool.hungry.load(Relaxed) != 0 {
            self.donate(round);
        }
        debug_assert!(self.counted_down());
    }

    /// Give idle lanes work.
    fn fill_idle(&mut self, round: u32) {
        while self.active_lanes < self.lanes.len() {
            if !self.restart(self.active_lanes, None) {
                // back off from splitting (busy lanes may have nothing to
                // split for a while)
                self.split_backoff = (self.split_backoff * 2).clamp(4, 256);
                self.split_wait = round.wrapping_add(self.split_backoff);
                return;
            }
            self.active_lanes += 1;
        }
        self.split_backoff = 0;
    }

    /// Drop the jobs of solved cubes (and a first pass's entries as long as
    /// its shortest solution so far), then give the lanes new work.
    fn cancel_done(&mut self, round: u32) {
        let mut i = self.active_lanes;
        let mut dropped = false;
        while i > 0 {
            i -= 1;
            // SAFETY: `i < active_lanes <= lanes.len()`, and an active lane's
            // slot is joined.
            let sl = unsafe { self.lanes.get_unchecked(i) };
            let ctx = &unsafe { joined_ref(&self.locals, sl.slot) }.ctx;
            // (A first pass's entries as long as its shortest solution so
            // far are of no use.)
            if !ctx.done.load(Relaxed)
                && sl.lane.target < ctx.rarely_written.pass_limit.load(Relaxed)
            {
                continue;
            }
            self.end_job(i, false);
            self.deactivate(i);
            dropped = true;
        }
        if !dropped {
            return;
        }
        // Count down the jobs of the cubes left with nothing pending: else a
        // first pass's dropped entries would stay outstanding until the cube
        // is reported, and a thread leaving the pool before then would release
        // its cube with jobs not counted down. (Slots are never removed:
        // `slot` stays below `locals.len()`.)
        for slot in 0..self.locals.len() {
            // SAFETY: see above.
            if unsafe { self.locals.get_unchecked(slot) }.is_some() {
                self.settle(slot);
            }
        }
        // Refilled together, up to the first lane without work: if each
        // dropped lane looked for work on its own, all threads would take the
        // open list's lock once per lane at once, after each solved cube, and
        // the next cube's first build would wait for them.
        self.release_done();
        self.fill_idle(round);
    }

    /// (Checked in debug builds) This thread's jobs of every cube where
    /// none is pending were counted down from its outstanding ones (by
    /// `settle`): a count left behind would hold up the iteration.
    pub(super) fn counted_down(&self) -> bool {
        self.locals
            .iter()
            .flatten()
            .all(|loc| loc.pending != 0 || loc.claimed == 0)
    }

    /// No lane is active: find work or wait for some. Returns false when
    /// the pool is finished (or `stop` is set).
    #[inline(never)]
    fn idle_wait(&mut self, stop: &AtomicBool) -> bool {
        debug_assert!(self.counted_down());
        let pool = self.pool;
        let entered = (pool.trace_bits & TRACE_IDLE != 0).then(Instant::now);
        let result = self.idle_wait_loop(stop);
        if let Some(entered) = entered {
            pool.idle_ns.fetch_add(
                u64::try_from(entered.elapsed().as_nanos()).unwrap_or(0),
                Relaxed,
            );
        }
        result
    }

    fn idle_wait_loop(&mut self, stop: &AtomicBool) -> bool {
        let pool = self.pool;
        loop {
            if stop.load(Relaxed) || pool.finished() {
                return false;
            }
            let epoch = pool.epoch.load(Acquire);
            self.release_done();
            // help extending job lists (of kept cubes first)
            for slot in 0..self.locals.len() {
                if let Some(loc) = &self.locals[slot] {
                    while build_task::<QTM>(&mut self.bufs, self.solver, pool, &loc.ctx, self.id) {}
                }
            }
            while let Some(ctx) = pool.find_open(true) {
                while build_task::<QTM>(&mut self.bufs, self.solver, pool, &ctx, self.id) {}
            }
            self.fill_idle(0);
            if self.active_lanes > 0 {
                self.unwant();
                return true;
            }
            self.want();
            self.counts[C_IDLE] += 1;
            let full = || matches!(self.mailbox(), Some(m) if m.state.load(Relaxed) == FULL);
            // Spin a little, then yield: a thread of ours with work may
            // share the core (until the scheduler moves one of us), and long
            // spinning slows the busy cores.
            for i in 0..1 << 12 {
                if pool.epoch.load(Relaxed) != epoch || full() {
                    break;
                }
                if i < 1 << 10 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            }
        }
    }
}
