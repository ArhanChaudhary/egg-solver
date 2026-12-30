//! Leads: which root children of a job looked best in one iteration, and run
//! first in the next (split) one.

use super::sort::{NBUCKETS, SAMPLE};
use super::{Inner, SharedLane};
use crate::lanes::jobs::Job;
use crate::lanes::stats::quantize;
use crate::solver::ALL_MOVES;
use std::sync::atomic::Ordering::Relaxed;

/// Split iterations: the fraction of jobs whose lead group (`lead_word`)
/// runs first, all those first-part runs by decreasing lead code across
/// jobs, before the rest of each job in the order of the job statistics.
/// (Larger fractions find the solution later, and stream mode's full order
/// hardly sooner, with 1.6 runs per job.)
const LEAD_FRACTION: f64 = 0.1;
/// A job's lead group: its root children (normal side) whose statistic is
/// at least this share of the best one's (one octave: 4 codes, as
/// `MERGE_CODES`), with the X or X' sibling of each (`lead_of`).
pub(super) const LEAD_SHARE: f32 = 0.5;
/// First-part runs are counting-sorted by their code in buckets of
/// `1 << LEAD_SHIFT` codes (as good as single codes).
const LEAD_SHIFT: u32 = 2;
pub(super) const LEAD_BUCKETS: usize = 256 >> LEAD_SHIFT;

/// A job's lead: a tag of the cube and iteration (6 bits, `lead_tag`), the
/// best code of its root children (8 bits, `lead_of`) and its lead group
/// (18 bits).
pub(super) fn lead_word(tag: u32, code: u8, group: u32) -> u32 {
    tag << 26 | u32::from(code) << 18 | group
}

/// The tag of the leads that iteration `target` of a cube (`tag_base`)
/// writes: leads in `Inner::leads` from other cubes or iterations are
/// ignored (but for 1 in 64).
fn lead_tag(tag_base: u32, target: u8) -> u32 {
    (tag_base + u32::from(target)) % 64
}

/// The code and the group of a lead of the tag `tag` (None if it is
/// another cube's or iteration's, or none).
#[expect(clippy::cast_possible_truncation, reason = "the code's 8 bits")]
pub(super) fn lead_fields(lead: u32, tag: u32) -> Option<(u8, u32)> {
    (lead >> 26 == tag && lead != 0).then_some(((lead >> 18) as u8, lead & ALL_MOVES))
}

/// The lead of a job whose run over its root children `children` (normal
/// side) gave `child_stats`: the code (`quantize`) of its best child's
/// statistic, weighted one code step up on faces 1, 3 and 5 (`ODD_FACE`, as
/// `quantize18`), and its children whose weighted statistic is at least
/// `LEAD_SHARE` of the best one's, with the X or X' sibling of each
/// (`with_twins`). 0 (none) if no child has a statistic. On the statistics,
/// not their codes: a few µops per job end.
#[cfg(avx512)]
#[expect(clippy::cast_possible_truncation, reason = "the low 16 moves")]
pub(super) fn lead_of(child_stats: &[f32; 18], children: u32, tag: u32) -> u32 {
    use std::arch::x86_64::{
        _mm512_loadu_ps, _mm512_mask_cmp_ps_mask, _mm512_maskz_mul_ps, _mm512_reduce_max_ps,
        _mm512_set1_ps, _mm512_setr_ps, _CMP_GE_OQ,
    };
    const ODD: f32 = ODD_FACE;
    let low = children as u16;
    // SAFETY: AVX-512 is a target feature (`cfg(avx512)`); the load reads
    // the first 16 statistics.
    let (weighted, low_best) = unsafe {
        let weights = _mm512_setr_ps(
            1.0, 1.0, 1.0, ODD, ODD, ODD, 1.0, 1.0, 1.0, ODD, ODD, ODD, 1.0, 1.0, 1.0, ODD,
        );
        let weighted = _mm512_maskz_mul_ps(low, _mm512_loadu_ps(child_stats.as_ptr()), weights);
        (weighted, _mm512_reduce_max_ps(weighted))
    };
    // (Moves 16 and 17 are on face 5.)
    let high = |mv: usize| {
        if children >> mv & 1 != 0 {
            child_stats[mv] * ODD
        } else {
            0.0
        }
    };
    let (stat16, stat17) = (high(16), high(17));
    let best = low_best.max(stat16).max(stat17);
    let code = quantize(best);
    if code == 0 {
        return 0;
    }
    let floor = best * LEAD_SHARE;
    // SAFETY: as above.
    let low_group =
        unsafe { _mm512_mask_cmp_ps_mask::<_CMP_GE_OQ>(low, weighted, _mm512_set1_ps(floor)) };
    let group =
        u32::from(low_group) | u32::from(stat16 >= floor) << 16 | u32::from(stat17 >= floor) << 17;
    lead_word(tag, code, with_twins(group) & children)
}

/// `lead_of` without AVX-512.
#[cfg(not(avx512))]
pub(super) fn lead_of(child_stats: &[f32; 18], children: u32, tag: u32) -> u32 {
    let weighted: [f32; 18] = std::array::from_fn(|mv| {
        let weight = if mv / 3 % 2 == 1 { ODD_FACE } else { 1.0 };
        if children >> mv & 1 != 0 {
            child_stats[mv] * weight
        } else {
            0.0
        }
    });
    let best = weighted.iter().copied().fold(0.0, f32::max);
    let code = quantize(best);
    if code == 0 {
        return 0;
    }
    let floor = best * LEAD_SHARE;
    let group = (0..18)
        .filter(|&mv| children >> mv & 1 != 0 && weighted[mv] >= floor)
        .fold(0, |group, mv| group | 1 << mv);
    lead_word(tag, code, with_twins(group) & children)
}

/// The weight of a child's statistic on faces 1, 3 and 5 in `lead_of`:
/// 2^(1/4), one step of `quantize`.
const ODD_FACE: f32 = 1.189_207_1;

/// `group` with the X and X' children of each face where it has one of
/// them (an X' child runs without its X sibling only with X's other-side
/// value, which a separate run lacks).
fn with_twins(group: u32) -> u32 {
    let x_moves = 0b001_001_001_001_001_001;
    group | (group & x_moves) << 2 | group >> 2 & x_moves
}

/// The lead code above which a split iteration's `n` jobs have a first-part
/// run: about `LEAD_FRACTION` of those with a lead, from the sample of
/// `sort_setup`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a fraction of a count"
)]
pub(super) fn lead_threshold(inner: &Inner, n: usize) -> u8 {
    let tag = inner.read_tag;
    let mut histogram = [0u32; 256];
    let mut total = 0u32;
    for x in 0..NBUCKETS * SAMPLE {
        let i = x * n / (NBUCKETS * SAMPLE);
        if let Some((code, _)) = lead_fields(inner.leads[i].load(Relaxed), tag) {
            histogram[usize::from(code)] += 1;
            total += 1;
        }
    }
    let limit = (f64::from(total) * LEAD_FRACTION) as u32;
    let mut count = 0;
    for code in (1..=u8::MAX).rev() {
        count += histogram[usize::from(code)];
        if count > limit {
            return code;
        }
    }
    u8::MAX
}

/// Set up lane `sl`'s run (claim entry `entry`) in an iteration that is
/// split or records leads: its root children `children` (all of them
/// except in a split job), and whether it records its job's lead (whole
/// runs and first-part runs do).
#[inline(never)]
pub(super) fn lead_run<const QTM: bool, const ALL: bool>(
    sl: &mut SharedLane<QTM, ALL>,
    inner: &Inner,
    entry: u32,
    children: u32,
) {
    if children != ALL_MOVES {
        // (The children are normal-side moves: a lead is recorded on the
        // normal side, and the next iteration has the root there too unless
        // a bound of the job is tight then (QTM: within one of the remaining
        // depth): the root may branch on the inverse side, and records no
        // lead there. A job's runs cover all its children in any case: their
        // sets partition the moves and keep X and X' together, on either
        // side.)
        sl.lane.stack[0].todo &= children;
        // (A job's runs may end at once: its statistic is added.)
        sl.split = true;
    }
    sl.lead_children = if children == ALL_MOVES || entry < inner.first_runs {
        children
    } else {
        0
    };
}

/// The job (an index of `Inner::jobs`) of a split iteration's run.
#[inline(always)]
#[expect(clippy::cast_possible_truncation, reason = "the low half")]
pub(super) fn run_job(run: u64) -> u32 {
    run as u32
}

/// The root children of a split iteration's run.
#[inline(always)]
pub(super) fn run_children(run: u64) -> u32 {
    (run >> 32) as u32
}

/// Whether the new iteration of `inner` (the cube's first if `first`)
/// records its jobs' leads (`record`: its jobs have their full length, and
/// it is built in stages), and whether it is split (`sorted_in_stages`: its
/// jobs are those of the last iteration, which recorded them, `step`
/// targets below). With h11: T = 17 records, T = 18 (the
/// last iteration for 95% of the random states that reach it) is split and
/// records, T = 19 is split, and so on.
pub(super) fn plan_leads(
    inner: &mut Inner,
    first: bool,
    record: bool,
    sorted_in_stages: bool,
    step: u8,
) {
    if first {
        inner.leads_target = 0;
    }
    let has_leads = !inner.leads.is_empty();
    inner.split = sorted_in_stages && has_leads && inner.leads_target + step == inner.target;
    inner.tight_slack = step - 1;
    inner.read_tag = lead_tag(inner.tag_base, inner.leads_target);
    inner.record_leads = !first && record && has_leads && inner.phases == 1;
    if inner.record_leads {
        inner.leads_target = inner.target;
        inner.write_tag = lead_tag(inner.tag_base, inner.target);
    }
}

/// Whether a bound of `job` is tight (`solver::tight`) in iteration
/// `target`, a bound being tight at `slack` below the remaining depth
/// (`Inner::tight_slack`).
#[inline(always)]
pub(super) fn tight_job(job: &Job, target: u8, slack: u8) -> bool {
    u32::from(job.normal_bound.max(job.inverse_bound)) + u32::from(slack) + u32::from(job.cost)
        >= u32::from(target)
}

/// The first-part bucket of a lead code (decreasing codes first).
#[inline(always)]
pub(super) fn lead_bucket(code: u8) -> usize {
    usize::from(u8::MAX - code) >> LEAD_SHIFT
}
