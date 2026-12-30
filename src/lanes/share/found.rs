//! Reporting what a thread finds: the solution of a cube, or that it has
//! none.

use super::first_pass::Offer;
use super::trace::{tlog, trace_found};
use super::{CubeCtx, Worker, C_PASS_SOLUTIONS};
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};

impl<'w, 'a, const QTM: bool, const ALL: bool> Worker<'w, 'a, QTM, ALL> {
    /// Lane `i` found a solution (its job ends). In a first pass, it is
    /// reported if the phases below its own have all ended (it is optimal),
    /// else kept if it is the pass's shortest so far: the entries as long
    /// are then dropped (`take`, `cancel_done`).
    pub(super) fn found(&mut self, i: usize) {
        let sl = &self.lanes[i];
        // (Always joined: a lane with a job holds its cube's slot, as
        // `end_job` relies on.)
        let Some(Some(local)) = self.locals.get(sl.slot) else {
            return;
        };
        let ctx = &local.ctx;
        if ctx.inner().phases == 1 {
            self.report(i);
            return;
        }
        let ctx = ctx.clone();
        let solution = sl.lane.reconstruct();
        let mut pass = ctx.pass.lock();
        match pass.offer(u32::from(sl.phase), solution) {
            Offer::Report(solution) => {
                drop(pass);
                self.report_pass(&ctx, solution);
            }
            Offer::Candidate => {
                ctx.rarely_written.pass_limit.store(sl.lane.target, Relaxed);
                drop(pass);
                self.pool.solved.fetch_add(1, Release);
            }
            Offer::Useless => {}
        }
    }

    /// The entries of a phase of `ctx`'s first pass have all ended: report
    /// its shortest solution if the phases below it have all ended now.
    pub(super) fn phase_done(&mut self, ctx: &CubeCtx) {
        let phases = ctx.inner().phases;
        let ended = |phase: u32| ctx.phase_left[phase as usize].load(Acquire) == 0;
        let solution = ctx.pass.lock().ended(phases, ended);
        if let Some(solution) = solution {
            self.report_pass(ctx, solution);
        }
    }

    /// Report `solution` of `ctx`'s first pass (optimal: no shorter one is
    /// left), unless the cube is solved already.
    fn report_pass(&mut self, ctx: &CubeCtx, solution: Vec<u8>) {
        if ctx.done.swap(true, AcqRel) {
            return;
        }
        let seconds = ctx.started.elapsed().as_secs_f64();
        if self.pool.trace {
            tlog(
                self.pool,
                format_args!(
                    "trace cube {} found {:.3} ms (first pass) length {}",
                    ctx.index,
                    seconds * 1e3,
                    solution.len()
                ),
            );
        }
        self.counts[C_PASS_SOLUTIONS] += 1;
        self.publish_solution(ctx, Some(solution), seconds);
    }

    /// Record lane `i`'s solution if it is the first for its cube.
    fn report(&mut self, i: usize) {
        let sl = &self.lanes[i];
        // (Always joined, as in `found`.)
        let Some(Some(local)) = self.locals.get(sl.slot) else {
            return;
        };
        let ctx = &local.ctx;
        if ctx.done.swap(true, AcqRel) {
            return;
        }
        let solution = sl.lane.reconstruct();
        let seconds = ctx.started.elapsed().as_secs_f64();
        if self.pool.trace {
            trace_found(self.pool, ctx, sl, self.active_lanes, seconds);
        }
        self.publish_solution(ctx, Some(solution), seconds);
    }

    /// The search of `ctx` is over without a solution to report, unless
    /// another thread has ended it: there is none within `MAX_TARGET` moves,
    /// or (all solutions) its last iteration ended or it has more than asked
    /// for. (Its list stays in `AllMode::lists` until `release`.)
    pub(super) fn finish(&mut self, ctx: &CubeCtx) {
        if ctx.done.swap(true, AcqRel) {
            return;
        }
        self.publish_solution(ctx, None, ctx.started.elapsed().as_secs_f64());
    }

    /// `ctx` is solved or given up (`done` was set by this thread): publish
    /// the result.
    fn publish_solution(&self, ctx: &CubeCtx, solution: Option<Vec<u8>>, seconds: f64) {
        *ctx.result.lock() = (solution, seconds);
        self.pool.active.fetch_sub(1, AcqRel);
        self.pool.epoch.fetch_add(1, Release);
        self.pool.solved.fetch_add(1, Release);
        // The "unsolved" part (this thread still holds one).
        ctx.parts.fetch_sub(1, AcqRel);
    }

    /// The end of a first pass (no job outstanding): report its shortest
    /// solution, if it has one left (it is optimal: all phases ended).
    /// Returns whether the cube is solved.
    pub(super) fn pass_solution(&mut self, ctx: &CubeCtx) -> bool {
        // SAFETY: no job of the cube is outstanding (only the builder runs).
        let inner = unsafe { &*ctx.inner.get() };
        if inner.phases == 1 {
            return false;
        }
        let solution = std::mem::take(&mut ctx.pass.lock().candidate);
        if solution.is_empty() {
            return false;
        }
        self.report_pass(ctx, solution);
        true
    }
}
