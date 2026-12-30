//! A cube's first pass: its first iterations as the phases of one pass over
//! the same jobs.

use super::Inner;
use crate::lanes::{max_target, target_step};
use crate::solver::Solver;

/// The solutions of a cube's first pass (`Inner::phases`): the shortest
/// found so far (empty if none) until it is reported, its phase + 1 (0 if
/// none), and the number of leading phases whose entries have all ended. A
/// solution is optimal once the phases below its own ended.
#[derive(Default)]
pub(super) struct PassState {
    pub(super) candidate: Vec<u8>,
    /// (Kept once the candidate is taken to be reported: a later solution
    /// of a phase as high is no shorter.)
    pub(super) shortest: u32,
    pub(super) phases_ended: u32,
}

/// What a first pass does with a solution (`PassState::offer`).
pub(super) enum Offer {
    /// It is optimal (the phases below its own ended): report it.
    Report(Vec<u8>),
    /// The shortest so far: kept until the phases below it end.
    Candidate,
    /// One as short was found before: of no use.
    Useless,
}

impl PassState {
    /// A solution of phase `phase` was found (its entry has not ended).
    pub(super) fn offer(&mut self, phase: u32, solution: Vec<u8>) -> Offer {
        // (Compared with the shortest one found, not with the candidate:
        // between `ended` taking it and its report, a solution of a later
        // phase, longer, could be reported first.)
        if self.shortest != 0 && phase + 1 >= self.shortest {
            return Offer::Useless;
        }
        self.shortest = phase + 1;
        if phase <= self.phases_ended {
            return Offer::Report(solution);
        }
        self.candidate = solution;
        Offer::Candidate
    }

    /// Count the leading phases (of `phases`) that ended (`ended(phase)`);
    /// returns the candidate, taken, if it is optimal now.
    pub(super) fn ended(&mut self, phases: u32, ended: impl Fn(u32) -> bool) -> Option<Vec<u8>> {
        while self.phases_ended < phases && ended(self.phases_ended) {
            self.phases_ended += 1;
        }
        (!self.candidate.is_empty() && self.shortest <= self.phases_ended + 1)
            .then(|| std::mem::take(&mut self.candidate))
    }
}

/// Make the iteration of `inner` (target `inner.target`) a cube's first
/// pass if it is one (`Inner::phases`, else 1 phase): the iterations up to
/// the first one with jobs of `FIRST_PASS_JOB_LEN` moves (from a target at
/// most `span` iterations below) run as one pass on its jobs, without
/// barriers. The ones below it are cheap and nearly never the last (17 of
/// 1000 random states end in them), but their barriers, tails and builds
/// would each take time. (A job prefix cannot solve the cube: the target
/// is a lower bound above the prefix length. In QTM the pass's targets step
/// by 2 from the first, of the cube's parity, and a job of half turns must
/// not solve the cube: its cost is at most twice its length.)
pub(super) fn plan_first_pass<const QTM: bool>(inner: &mut Inner, solver: &Solver, span: u8) {
    let mut pass_target = solver.base + 3 + FIRST_PASS_JOB_LEN;
    if QTM {
        pass_target += (pass_target ^ inner.target) & 1;
    }
    let step = target_step(QTM);
    inner.phases = 1;
    if inner.target < pass_target
        && pass_target <= max_target(QTM)
        && inner.target + step * span >= pass_target
        && usize::from(inner.target) > usize::from(step) * solver.job_len(pass_target)
    {
        inner.phases = u32::from((pass_target - inner.target) / step) + 1;
        inner.target = pass_target;
    }
}

/// Job length of a cube's first pass (`build`), and the most iterations
/// below its target it stands for: from the targets 12 and 13 of random
/// states (h11), the pass is for the iterations up to 16.
const FIRST_PASS_JOB_LEN: u8 = 3;
pub(super) const FIRST_PASS_SPAN: u8 = 4;
/// Most phases of a first pass (`first_pass_span` + 1 at most).
pub(super) const MAX_PHASES: usize = 8;
const _: () = assert!((FIRST_PASS_SPAN as usize) < MAX_PHASES);

/// The job of claim `entry` of an iteration, its target and its phase (in a
/// first pass, `Inner::phases`; else 0).
#[inline(always)]
#[expect(clippy::cast_possible_truncation, reason = "phases <= MAX_PHASES")]
pub(super) fn entry_job<const QTM: bool>(inner: &Inner, entry: u32) -> (u32, u8, u8) {
    if inner.phases == 1 {
        return (entry, inner.target, 0);
    }
    // SAFETY: a first pass has at least one entry per phase
    // (`finish_build`). (A value-range hint: no division-by-zero check.)
    unsafe { std::hint::assert_unchecked(inner.phase_entries != 0) };
    let phase = entry / inner.phase_entries;
    let job = entry - phase * inner.phase_entries;
    (job, phase_target::<QTM>(inner, phase as u8), phase as u8)
}

/// (First pass.) How many of the `count` jobs from `first` on have, up to
/// the first one that has not, a bound above the moves left for `target`.
#[inline(always)]
pub(super) fn infeasible_run<const QTM: bool>(
    inner: &Inner,
    first: u32,
    count: u32,
    target: u8,
) -> u32 {
    let (from, to) = (first as usize, (first + count) as usize);
    debug_assert!(from <= to && to <= inner.jobs.len());
    // SAFETY: a phase has an entry per job (`first_pass_order`), so its
    // entries are indices of `jobs`.
    let jobs = unsafe { inner.jobs.get_unchecked(from..to) };
    let mut skipped = 0;
    for job in jobs {
        let cost = if QTM { job.cost } else { job.len };
        if job.normal_bound.max(job.inverse_bound) + cost <= target {
            break;
        }
        skipped += 1;
    }
    skipped
}

/// The target of phase `phase` of the current iteration (`Inner::phases`;
/// in QTM the phases' targets step by 2).
#[inline(always)]
#[expect(clippy::cast_possible_truncation, reason = "phases <= MAX_PHASES")]
pub(super) fn phase_target<const QTM: bool>(inner: &Inner, phase: u8) -> u8 {
    if QTM {
        inner.target - 2 * (inner.phases as u8 - 1 - phase)
    } else {
        inner.target - (inner.phases as u8 - 1) + phase
    }
}
