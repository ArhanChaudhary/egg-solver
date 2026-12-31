//! What a search for all solutions of each cube does otherwise (the methods
//! that only a `Worker<_, true>` calls).

use super::{AllMode, CubeCtx, Output, Worker};
use crate::lanes::{target_step, Step};
use crate::simd::Cube;
use crate::solutions::{Collector, Stopped};
use crate::solver::{Solver, Stats};
use crate::symstart::SymFilter;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed};
use std::time::Instant;

/// (All solutions.) How a lane that found a solution goes on
/// (`Worker::found_all`).
pub(super) enum AllStep {
    /// Its job goes on: a lookup is pending.
    Pending,
    /// Its job ended.
    JobDone,
    /// Its cube has more solutions than asked for: the job is dropped.
    CubeDone,
}

impl<'w, const QTM: bool, const ALL: bool> Worker<'w, '_, QTM, ALL> {
    /// (All solutions.) The worker's mode; `None` for one solution.
    pub(super) fn mode(&self) -> Option<&'w AllMode<'w>> {
        match self.output {
            Output::All(mode) => Some(mode),
            Output::One(_) => None,
        }
    }

    /// (All solutions.) Lane `i` found a solution: record it, and go on
    /// with the lane's job, past further solutions, to its next lookup
    /// (`AllStep::Pending`) or its end. A lane that returned `Step::Found`
    /// has taken the solving move off its node: `advance` resumes behind
    /// it. If there are now more solutions than asked for, the cube is done
    /// (`AllStep::CubeDone`: the job is dropped, as the other lanes' jobs
    /// of the cube are by `cancel_done`).
    pub(super) fn found_all(&mut self, i: usize) -> AllStep {
        let metric = self.solver.metric();
        loop {
            let sl = &self.lanes[i];
            // (Always joined: a lane with a job holds its cube's slot. A
            // pool of workers for all solutions has its mode.)
            let (Some(Some(local)), Some(mode)) = (self.locals.get(sl.slot), self.mode()) else {
                return AllStep::CubeDone;
            };
            let ctx = local.ctx.clone();
            // (Checked outside the lock. In QTM `reconstruct` has simplified
            // the sequence: `X X` is `X2` already, and a string whose moves
            // cancel is the shorter solution it spells, which `canonical`
            // keeps and the list has from that length's iteration.)
            let solution = crate::solutions::canonical(metric, &sl.lane.reconstruct());
            let go_on = match mode.lists.lock().get_mut(&ctx.index) {
                Some(list) => {
                    let go_on = list.add(solution);
                    if let Some(progress) = self.pool.progress {
                        progress.listed(list.count());
                    }
                    go_on
                }
                None => false,
            };
            if !go_on {
                self.finish(&ctx);
            }
            if ctx.done.load(Relaxed) {
                return AllStep::CubeDone;
            }
            // SAFETY: `i < lanes.len()` (see `restart`).
            let lane = unsafe { &mut self.lanes.get_unchecked_mut(i).lane };
            match lane.advance_after(self.solver, 0) {
                Step::Pending => return AllStep::Pending,
                Step::Found => {}
                Step::JobDone | Step::Unsolved => return AllStep::JobDone,
            }
        }
    }

    /// (All solutions.) Stop the search of `ctx` for `reason` (the clock or
    /// the cancel flag), unless it has ended: its list is marked so and is
    /// reported as it is.
    fn stop_all(&mut self, ctx: &CubeCtx, reason: Stopped) {
        if ctx.done.load(Acquire) {
            return;
        }
        if let Some(mode) = self.mode() {
            if let Some(list) = mode.lists.lock().get_mut(&ctx.index) {
                list.stop(reason);
            }
        }
        self.finish(ctx);
    }

    /// (All solutions.) A job of the cube in `slot` ended: stop the cube's
    /// search if it has run for `Options::time_limit` (the other lanes drop
    /// its jobs, as those of a solved cube).
    pub(super) fn time_limit_all(&mut self, slot: usize) {
        let Some(limit) = self.mode().and_then(|mode| mode.options.time_limit) else {
            return;
        };
        let Some(Some(local)) = self.locals.get(slot) else {
            return;
        };
        if local.ctx.done.load(Relaxed) || local.ctx.started.elapsed() < limit {
            return;
        }
        let ctx = local.ctx.clone();
        self.stop_all(&ctx, Stopped::Time);
    }

    /// (All solutions.) This thread leaves the pool. If the pool was
    /// stopped (`Options::cancel`), the cubes it works on end as cancelled,
    /// with what was found, and its lanes drop their jobs: each such cube
    /// is then reported by the last thread that leaves it (`release`).
    /// (At the pool's regular end every cube is done: nothing to do.)
    pub(super) fn cancel_all(&mut self) {
        while self.active_lanes > 0 {
            let i = self.active_lanes - 1;
            self.end_job(i, false);
            self.deactivate(i);
        }
        for slot in 0..self.locals.len() {
            let Some(local) = &self.locals[slot] else {
                continue;
            };
            let ctx = local.ctx.clone();
            self.stop_all(&ctx, Stopped::Cancelled);
            self.settle(slot);
        }
    }

    /// (All solutions.) The current iteration of `ctx` ended (no job
    /// outstanding): returns whether that was the last one, the cube then
    /// being finished (`finish`).
    pub(super) fn iteration_done_all(&mut self, ctx: &CubeCtx) -> bool {
        let Some(mode) = self.mode() else {
            return false;
        };
        // SAFETY: no job of the cube is outstanding (only the builder runs).
        let target = unsafe { &*ctx.inner.get() }.target;
        let go_on = match mode.lists.lock().get_mut(&ctx.index) {
            Some(list) => list.iteration_done(target, target_step(QTM)),
            None => false,
        };
        if go_on {
            return false;
        }
        self.finish(ctx);
        true
    }

    /// (All solutions.) Report `ctx`'s list (nobody works on the cube any
    /// more).
    pub(super) fn report_all(&mut self, ctx: &CubeCtx, stats: Stats, seconds: f64) {
        let Some(mode) = self.mode() else {
            return;
        };
        let list = mode.lists.lock().remove(&ctx.index);
        if let Some(list) = list {
            (mode.done)(ctx.index, list.finish(), stats, seconds);
        }
    }

    /// (All solutions.) Start the list of the fresh cube `index` (`root`,
    /// with the bounds of it and its inverse). Returns false if the cube is
    /// finished already, and reported: its bounds are above the limit, so
    /// it has no solution within it.
    pub(super) fn fresh_all(
        &mut self,
        index: usize,
        root: Cube,
        bounds: (u8, u8),
        started: Instant,
    ) -> bool {
        let (pool, solver) = (self.pool, self.solver);
        let Some(mode) = self.mode() else {
            pool.active.fetch_sub(1, AcqRel);
            return false;
        };
        let filter = Self::filter_all(solver, root);
        let mut list = Collector::new(solver.metric(), &mode.options, filter);
        let first_target = solver.first_target(root, bounds.0, bounds.1);
        list.start(first_target);
        if first_target > list.limit() {
            pool.active.fetch_sub(1, AcqRel);
            let seconds = started.elapsed().as_secs_f64();
            (mode.done)(index, list.finish(), Stats::default(), seconds);
            return false;
        }
        mode.lists.lock().insert(index, list);
        true
    }

    /// (All solutions.) The job filter of the cube `root`: of the
    /// symmetric-start filter only `keep`. (`dedup` also drops jobs that
    /// reach an equivalent position by accident, whose solutions no
    /// symmetry of the cube gives back; with `keep`, each solution's images
    /// under the cube's symmetries are the solutions of the dropped jobs:
    /// `crate::solutions`.)
    pub(super) fn filter_all(solver: &Solver, root: Cube) -> SymFilter {
        solver.sym_filter(root, root.inverse()).without_dedup()
    }
}
