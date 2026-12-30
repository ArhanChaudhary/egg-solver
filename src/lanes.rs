//! Lane-interleaved IDA* for throughput: the fast search.
//!
//! A table lookup misses the cache (the table is 58 GiB) and costs hundreds
//! of cycles. Instead of waiting, each thread runs several independent
//! "lanes"; each lane solves its own cube with an explicit-stack DFS that
//! generates one child at a time and stops whenever it needs a table
//! lookup: it computes the index, issues a prefetch and yields. Lanes are
//! visited round-robin; a visit first resolves the lookup issued on the
//! previous visit, then advances the lane to its next lookup. With
//! `DEFAULT_LANES` lanes each miss gets a whole round of slack while only
//! ~one miss per lane is in flight. (Lanes: +57% at 48T over the recursive
//! solver when added, opt/lanes.)
//!
//! As in `solver`, a node moves one side (the normal cube or its inverse):
//! a child's "moved side" got the move, its "other side" the matching
//! premove; a child needs both sides' bounds (the other side's first, then
//! the moved side's).
//!
//! Since children are generated one at a time, sibling-face pruning skips
//! the lookups of pruned siblings entirely.
//!
//! Branches on per-child decisions that the search makes as data are
//! avoided (a mispredicted branch costs ~20 cycles, a quarter of a node):
//! a face whose bound exceeds the remaining depth is dropped from `todo` as
//! soon as the bound is noted (instead of testing every child), and so is an
//! X' child pruned by its X sibling's other-side value, and the remaining
//! children (X: other side first; X2, X': moved side) are set up without
//! branching on the move kind. (The three together: +13.6% at 48T when
//! added, skip-sibling.)
//!
//! The search logic (masks, tight-bound tricks, side choice, sibling
//! pruning, back-jumps, job ordering) mirrors `solver.rs` (read that first:
//! it is the same search, recursive), except that in stream mode the
//! iterations on unchanged full-length jobs (the likely last ones) order
//! (job, root child) pairs across jobs by per-child statistics
//! (`Lane::start_iteration`), and full-length job roots branch on the
//! normal side.
//!
//! The quarter-turn metric is the lanes' `QTM` parameter (`Lane<true>`):
//! a half turn takes two moves of the target, targets step by 2, and the
//! sibling pruning and node bounds use the moves between siblings
//! (`qtm_keep`), as in `solver`. Split iterations run in QTM too: a
//! split run's root takes the tight masks and feasibility test of
//! `setup_job` (in QTM a job bound can be within one of the remaining
//! depth, or above it, and a root child can be pruned), and a full-length
//! root branches on the normal side only where `make_node` would choose it
//! (`normal_root`). The HTM code is the same as without the parameter
//! (`QTM` is a constant: its branches fold away).

use crate::cubie::{inverse_move, CubieCube, Move};
use crate::metric::{move_cost, Metric};
use crate::simd::{Cube, HOT_TABLES};
use crate::solver::{
    Solver, Stats, ALLOWED_AFTER, ALL_MOVES, MAX_TARGET, MAX_TARGET_QTM, QUARTER_TURNS,
};
use crate::symstart::SymFilter;

pub mod share;

/// Stack depth limit (nodes per lane): searches go below 21 moves. (Not 27
/// for QTM's 26: that made `Lane` 128 bytes longer and moved the stream
/// loop, -5% HTM stream throughput at 48T in one A/B. A QTM job with
/// `MAXD` or more moves left is skipped instead, see `setup_job`; with any
/// valid table none is: a target of 26 has jobs of 4 moves.)
const MAXD: usize = 26;
// (Targets are at most `MAX_TARGET`, and the stack depth stays below the
// target: the stack's unchecked indices are in range, whatever the table.
// In QTM the depth stays below the moves left at the job root, below MAXD
// by `setup_job`.)
const _: () = assert!((MAX_TARGET as usize) < MAXD);

/// The last target of a search (God's number of the metric).
#[inline(always)]
const fn max_target(qtm: bool) -> u8 {
    if qtm {
        MAX_TARGET_QTM
    } else {
        MAX_TARGET
    }
}

/// The step between targets: 2 in QTM (they keep the parity of the cube's
/// corner permutation), else 1.
#[inline(always)]
const fn target_step(qtm: bool) -> u8 {
    1 + qtm as u8
}

/// Whether half turns on one side are left out, the other side's bound
/// being `bound` with `remaining` moves left after the move: HTM when the
/// bound is tight (`bound == remaining`; it is at most `remaining`), QTM
/// when it is within one (a half turn costs two moves and keeps the other
/// side's bound).
#[inline(always)]
fn tight<const QTM: bool>(bound: u8, remaining: u8) -> bool {
    if QTM {
        bound + 1 >= remaining
    } else {
        bound == remaining
    }
}

/// QTM sibling pruning: the later same-face siblings of the child of move
/// `mv` (X, X2, X' in move order) that a lower bound `value` on that child
/// prunes, at a node with `remaining` moves left. X and X2, and X2 and X',
/// are one quarter turn apart, X and X' two; X and X' leave `remaining - 1`
/// moves, X2 `remaining - 2`. So a value `v` of X prunes X2 if `v - 1 >
/// remaining - 2` and X' if `v - 2 > remaining - 1`; one of X2 prunes X' if
/// `v - 1 > remaining - 1`. (HTM drops the whole face when `v > remaining`.)
///
/// Returns the moves that stay: `todo` is to be masked with them.
///
/// # Safety
/// `mv < 18`.
#[inline(always)]
#[expect(clippy::cast_sign_loss, reason = "clamped to 0..=3")]
unsafe fn qtm_keep(mv: usize, value: u8, remaining: u8) -> u32 {
    let excess = (i32::from(value) - i32::from(remaining) + 1).clamp(0, 3) as usize;
    // SAFETY: `mv < 18` (the caller's contract) and `excess < 4`.
    unsafe { *HOT_TABLES.qtm_keep.get_unchecked(mv).get_unchecked(excess) }
}

/// `qtm_keep`'s masks by move, then by `value - remaining + 1` clamped to
/// 0..=3.
pub(crate) const QTM_KEEP: [[u32; 4]; 18] = {
    /// By kind of the move (X, X2, X'): the siblings pruned, as bits above
    /// `mv`.
    const PRUNED: [[u32; 4]; 3] = [[0, 2, 2, 6], [0, 0, 2, 2], [0; 4]];
    let mut table = [[0; 4]; 18];
    let mut mv = 0;
    while mv < 18 {
        let mut excess = 0;
        while excess < 4 {
            table[mv][excess] = !(PRUNED[mv % 3][excess] << mv);
            excess += 1;
        }
        mv += 1;
    }
    table
};

/// `move_cost` of move `mv` by table (no division).
///
/// # Safety
/// `mv < 18`.
#[inline(always)]
unsafe fn cost_of<const QTM: bool>(mv: usize) -> u8 {
    if QTM {
        // SAFETY: the caller's contract.
        unsafe { *HOT_TABLES.qtm_cost.get_unchecked(mv) }
    } else {
        1
    }
}

/// Job length at which jobs stop being extended (`Solver::job_len`).
const MAX_JOB_LEN: usize = 4;

/// The first part of a split iteration runs about this fraction of the
/// root children: the ones with the best statistics.
const FIRST_FRACTION: f64 = 0.2;

/// A first-part run takes the job's candidates whose code is at most this
/// much below its child's (fewer runs).
const MERGE_CODES: u8 = 4;

/// Lanes per thread unless asked otherwise. Each lane keeps one table miss
/// in flight; 24 is about the fewest that hide the miss latency, at 1 and at
/// 48 threads. ~1.4 MB per lane. (24 vs 20 lanes: +3.3% at 48T, +9.7% at 1T
/// when set, af1b296.)
pub const DEFAULT_LANES: usize = 24;
/// `DEFAULT_LANES` in CW (`tables::file::untuned_lanes`).
pub const DEFAULT_LANES_CW: usize = 16;

/// A search node on a lane's explicit stack (128 bytes: two cache lines).
/// Its cubes and bounds are stored by role, moved and other side, not as
/// normal and inverse (+0.5% when added, part of m4-micro's +7.7% at 48T).
#[derive(Clone, Copy)]
#[repr(align(64))]
struct Node {
    /// The cube whose moves generate the children (the normal cube if
    /// `normal`, else the inverse), and the other one.
    moved: Cube,
    other: Cube,
    /// Lower bound of the other side of each child, by its move. X2 keeps the
    /// node's (a half turn keeps the other side's coset). X' has its X
    /// sibling's, written when X passes: H X = H X' because X2 is in H (the
    /// subgroup whose cosets the table indexes), and the other side's
    /// coordinate only depends on the coset H X^-1 b. (An X' whose X did not
    /// pass is in `skip` and never generated. Sharing the X and X' lookup:
    /// -29% lookups, +10% at 48T when added, twin-lookup.) Unused for X moves
    /// and above 17 (32 bytes: one vector store). At a job's root an X' value
    /// not yet known is 0xFF, which `finish_run` records.
    other_bounds: [u8; 32],
    /// Allowed moves on the other side.
    other_moves: u32,
    /// Moves still to try on the chosen side. Faces whose bound exceeds
    /// the remaining depth are removed eagerly (sibling-face pruning), and
    /// X' moves pruned by their X sibling's other-side value (`twin_values`).
    /// (The latter are never generated, but count as nodes.)
    todo: u32,
    /// Moves left to the iteration's target.
    remaining_depth: u8,
    /// Whether children are generated by moving the normal cube.
    normal: bool,
    /// Move that led here, and whether it was applied to the normal cube.
    mv: u8,
    mv_normal: bool,
}

impl Node {
    /// `other_bounds` of a job's root: the node's other-side bound, and the
    /// X' values `twins` by face (0xFF: not known).
    #[inline(always)]
    fn root_bounds(other_side_bound: u8, twins: [u8; 6]) -> [u8; 32] {
        let mut bounds = [other_side_bound; 32];
        for (face, twin) in twins.into_iter().enumerate() {
            bounds[3 * face + 2] = twin;
        }
        bounds
    }

    /// The X' values of `other_bounds`, by face.
    #[inline(always)]
    fn twins(&self) -> [u8; 6] {
        std::array::from_fn(|face| self.other_bounds[3 * face + 2])
    }
}

/// A move prefix searched as a unit (see `solver::Job`); the cubes are
/// recomputed from the lane's root when the job runs (`job_cubes`), which
/// keeps a job at 12 bytes (not measured separately).
#[derive(Clone, Copy)]
struct Job {
    moves: [u8; 4],
    len: u8,
    /// The moves' length in the search's metric (`len` in HTM).
    cost: u8,
    normal_bound: u8,
    inverse_bound: u8,
    stat: f32,
}

/// A lookup of `Lane::extend_jobs`: the table entry, and which bytes of the
/// new jobs get its value (the bound of a job, twice the same if it is not
/// shared with a sibling).
#[derive(Clone, Copy, Default)]
struct PendingBound {
    slots: [usize; 2],
    index: u64,
    corner_bound: u8,
}

impl PendingBound {
    /// # Safety
    /// The slots are bounds of initialized jobs from `jobs` on, which nothing
    /// else refers to.
    #[inline(always)]
    unsafe fn resolve(self, solver: &Solver, jobs: *mut Job) {
        let value = solver.value(self.index, self.corner_bound);
        for slot in self.slots {
            // SAFETY: the caller's contract.
            unsafe { jobs.cast::<u8>().add(slot).write(value) };
        }
    }
}

/// Face weight compensating for D/L/B prefixes having fewer continuations.
#[inline(always)]
fn job_weight(job: &Job) -> f32 {
    // (branchless: the face parity is unpredictable, part of m2-jobs' +4.3%
    // at 48T; the last move's index masked to the array, which leaves the 1
    // to 4 moves of a weighed job as they are: no bounds check per job of a
    // sort, part of m8's unsafe pass)
    [47525.0, 58206.0][((job.moves[(job.len as usize).wrapping_sub(1) & 3] / 3) % 2) as usize]
}

/// The order of a job of statistic `stat` (instead of `job.stat`) in an
/// iteration: jobs run by decreasing `stat * job_weight`, so by increasing
/// `!job_key`. The bits of a non-negative float order like its value. The low
/// `KEY_DROPPED` ones are all set, which leaves two digits to a radix sort:
/// values within 1/4096 of each other can tie (the order is a heuristic).
#[inline(always)]
fn job_key(job: &Job, stat: f32) -> u32 {
    (stat * job_weight(job)).to_bits() | ((1 << KEY_DROPPED) - 1)
}

const KEY_DROPPED: u32 = 11;

/// Sort jobs by decreasing `job_key`, stably. LSD radix sort of (inverted
/// key, index) pairs, then a gather into `out` (scratch, swapped with
/// `jobs`). ~43K jobs; much cheaper than a comparison sort (part of
/// m2-jobs' +4.3% at 48T when added).
#[expect(
    clippy::cast_possible_truncation,
    reason = "`usize` is 64 bits; the low half of a key is the job's index"
)]
fn sort_jobs(jobs: &mut Vec<Job>, out: &mut Vec<Job>) {
    let n = jobs.len();
    let mut keys: Vec<u64> = jobs
        .iter()
        .enumerate()
        .map(|(i, j)| (u64::from(!job_key(j, j.stat)) << 32) | i as u64)
        .collect();
    let mut scratch = vec![0u64; n];
    for (shift, bits) in [(32 + KEY_DROPPED, 11u32), (54, 10)] {
        let mask = u64::MAX.unbounded_shr(64 - bits);
        let mut counts = [0u32; 2048];
        for &key in &keys {
            // SAFETY: `mask` has at most 11 bits.
            unsafe { *counts.get_unchecked_mut(((key >> shift) & mask) as usize) += 1 };
        }
        if counts.iter().any(|&count| count as usize == n) {
            continue; // all keys share this digit
        }
        let mut sum = 0;
        for count in &mut counts {
            (*count, sum) = (sum, sum + *count);
        }
        for &key in &keys {
            let digit = ((key >> shift) & mask) as usize;
            // SAFETY: the counts are of the keys' digits: each position
            // is below `n = scratch.len()` (and the digit below 2048).
            unsafe {
                let position = counts.get_unchecked_mut(digit);
                *scratch.get_unchecked_mut(*position as usize) = key;
                *position += 1;
            }
        }
        std::mem::swap(&mut keys, &mut scratch);
    }
    out.clear();
    // SAFETY: the low half of a key is the index of its job.
    out.extend(
        keys.iter()
            .map(|&key| *unsafe { jobs.get_unchecked(key as u32 as usize) }),
    );
    std::mem::swap(jobs, out);
}

/// Per-job state of the stream mode's child ordering (parallel to
/// `Lane::jobs` once the jobs have their full length).
#[derive(Clone, Copy)]
#[repr(C, align(32))]
struct ChildOrder {
    /// Quantized statistic (`quantize`) of each root child's subtree in the
    /// job's last run of that child; 0 if unknown. The children are the
    /// normal-side moves (full-length job roots branch on the normal side;
    /// in QTM see `with_job_mean`).
    codes: [u8; 18],
    /// `Node::twins` of the root after its last run (0xFF: unknown,
    /// e.g. X was pruned by it). Position-only, so valid in any iteration: a
    /// run of an X' child without its X sibling takes the value from here.
    twin_values: [u8; 6],
    /// Bits 0..18: children run in iteration `done >> 24`.
    done: u32,
    _pad: u32,
}

// The sizes that the comments on `Node`, `Job` and `ChildOrder` rely on
// (two cache lines, 12 bytes, 32 bytes), checked at compile time so that a
// new field cannot grow them unnoticed (perf-book "Type Sizes"). On x86-64,
// where they were measured; no code is generated.
#[cfg(target_arch = "x86_64")]
const _: () = assert!(
    size_of::<Node>() == 128 && size_of::<Job>() == 12 && size_of::<ChildOrder>() == 32,
    "a hot type changed size"
);

/// Nothing known yet.
const NO_CHILD_ORDER: ChildOrder = ChildOrder {
    codes: [0; 18],
    twin_values: [0xFF; 6],
    done: 0,
    _pad: 0,
};

/// `ChildOrder::codes` of a run's root child whose statistic is 0, i.e.
/// without a lookup in its subtree: X pruned by its other side (and its X'
/// with it), or a half turn left out by a tight root. Per node, such
/// children lead to a solution about as often as those with codes near this
/// one (bounds 12 and 12, or 13 and 12, and no lookup below); with code 0
/// they ran last.
const UNSEEN_CODE: u8 = 48;

/// A run entry (`Lane::runs`): key (bits 24..32), job (bits 5..24) and a
/// child move (bits 0..5), or `RUN_ALL` for the job's children not run yet.
const RUN_ALL: u32 = 31;

/// Monotone 8-bit code of a non-negative statistic: 4 steps per octave
/// (exponent and top two mantissa bits of the f32), 0 below 1.
#[inline(always)]
fn quantize(stat: f32) -> u8 {
    // (Saturating at both ends: exponents below 127 and codes above 255.)
    u8::try_from((stat.to_bits() >> 21).saturating_sub(127 * 4)).unwrap_or(u8::MAX)
}

/// The `ChildOrder::codes` of the statistics of a root's children:
/// `quantize`, or `UNSEEN_CODE` for the children in `children` with code 0,
/// plus one step (saturating) for moves on faces 1, 3 and 5. Those children
/// have 12 children instead of 15 (as the face weight of `job_weight`;
/// -0.6% nodes when added, part of c7). (Code 0 means statistic 0: every
/// lookup adds at least 2 * 8.)
#[cfg(avx512)]
#[inline(always)]
#[expect(clippy::cast_ptr_alignment, reason = "unaligned store")]
fn quantize18(stats: &[f32; 18], children: u32) -> [u8; 18] {
    let mut codes = [0u8; 18];
    unsafe {
        use std::arch::x86_64::{
            __m128i, _mm512_castps_si512, _mm512_cvtusepi32_epi8, _mm512_loadu_ps,
            _mm512_max_epi32, _mm512_set1_epi32, _mm512_setzero_si512, _mm512_srli_epi32,
            _mm512_sub_epi32, _mm_add_epi8, _mm_mask_adds_epu8, _mm_mask_mov_epi8, _mm_set1_epi8,
            _mm_setr_epi8, _mm_storeu_si128, _mm_test_epi8_mask,
        };
        let values = _mm512_loadu_ps(stats.as_ptr());
        let code = _mm512_sub_epi32(
            _mm512_srli_epi32(_mm512_castps_si512(values), 21),
            _mm512_set1_epi32(127 * 4),
        );
        let code = _mm512_cvtusepi32_epi8(_mm512_max_epi32(code, _mm512_setzero_si512()));
        let odd_faces = _mm_setr_epi8(0, 0, 0, 1, 1, 1, 0, 0, 0, 1, 1, 1, 0, 0, 0, 1);
        let seen = _mm_test_epi8_mask(code, code);
        let code = _mm_mask_adds_epu8(code, seen, code, odd_faces);
        let unseen = _mm_add_epi8(_mm_set1_epi8(UNSEEN_CODE.cast_signed()), odd_faces);
        #[expect(clippy::cast_possible_truncation, reason = "moves 0..16")]
        let children_low = children as u16;
        let code = _mm_mask_mov_epi8(code, !seen & children_low, unseen);
        _mm_storeu_si128(codes.as_mut_ptr().cast::<__m128i>(), code);
    }
    // (moves 16 and 17 are on face 5)
    for mv in 16..18 {
        let code = quantize(stats[mv]);
        let code = if code == 0 && children >> mv & 1 != 0 {
            UNSEEN_CODE
        } else {
            code
        };
        codes[mv] = code.saturating_add(u8::from(code != 0));
    }
    codes
}

/// `quantize18` without AVX-512 (the same codes).
#[cfg(not(avx512))]
#[inline(always)]
fn quantize18(stats: &[f32; 18], children: u32) -> [u8; 18] {
    std::array::from_fn(|mv| {
        let code = quantize(stats[mv]);
        let code = if code == 0 && children >> mv & 1 != 0 {
            UNSEEN_CODE
        } else {
            code
        };
        // One step more for moves on faces 1, 3 and 5.
        if (mv / 3) % 2 == 1 {
            code.saturating_add(u8::from(code != 0))
        } else {
            code
        }
    })
}

/// The sum of 18 statistics (a tree of additions: off the latency of a
/// sequential sum, which took 2% of the samples when added, c7).
#[cfg(avx512)]
#[inline(always)]
fn sum18(stats: &[f32; 18]) -> f32 {
    unsafe {
        use std::arch::x86_64::{_mm512_loadu_ps, _mm512_reduce_add_ps};
        _mm512_reduce_add_ps(_mm512_loadu_ps(stats.as_ptr())) + (stats[16] + stats[17])
    }
}

/// `sum18` without AVX-512: the additions of `_mm512_reduce_add_ps`
/// (halves, then quarters, ...) in its order, so the same sum to the bit
/// (job statistics order the search: node counts stay identical).
#[cfg(not(avx512))]
#[inline(always)]
fn sum18(stats: &[f32; 18]) -> f32 {
    let eighths: [f32; 8] = std::array::from_fn(|i| stats[i] + stats[i + 8]);
    let quarters: [f32; 4] = std::array::from_fn(|i| eighths[i] + eighths[i + 4]);
    (quarters[0] + quarters[2]) + (quarters[1] + quarters[3]) + (stats[16] + stats[17])
}

/// Bit mask of the moves m with `codes[m] > threshold` (moves 0..16 in one
/// SSE compare, 16 and 17 apart).
#[cfg(avx512)]
#[inline(always)]
#[expect(clippy::cast_ptr_alignment, reason = "unaligned load")]
fn codes_above(codes: &[u8; 18], threshold: u8) -> u32 {
    unsafe {
        use std::arch::x86_64::{__m128i, _mm_cmpgt_epu8_mask, _mm_loadu_si128, _mm_set1_epi8};
        let low = _mm_loadu_si128(codes.as_ptr().cast::<__m128i>());
        let mask = u32::from(_mm_cmpgt_epu8_mask(
            low,
            _mm_set1_epi8(threshold.cast_signed()),
        ));
        mask | u32::from(codes[16] > threshold) << 16 | u32::from(codes[17] > threshold) << 17
    }
}

/// `codes_above` without AVX-512.
#[cfg(not(avx512))]
#[inline(always)]
fn codes_above(codes: &[u8; 18], threshold: u8) -> u32 {
    (0..18).fold(0, |mask, mv| mask | u32::from(codes[mv] > threshold) << mv)
}

/// The largest `codes[m]` over the moves m in `moves` (0 if none).
#[cfg(avx512)]
#[inline(always)]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_ptr_alignment,
    reason = "the low 16 moves; the low byte; unaligned load"
)]
fn max_code(codes: &[u8; 18], moves: u32) -> u8 {
    let low_max = unsafe {
        use std::arch::x86_64::{
            __m128i, _mm_cvtsi128_si32, _mm_loadu_si128, _mm_maskz_mov_epi8, _mm_max_epu8,
            _mm_srli_si128,
        };
        let low = _mm_maskz_mov_epi8(
            moves as u16,
            _mm_loadu_si128(codes.as_ptr().cast::<__m128i>()),
        );
        let low = _mm_max_epu8(low, _mm_srli_si128(low, 8));
        let low = _mm_max_epu8(low, _mm_srli_si128(low, 4));
        let low = _mm_max_epu8(low, _mm_srli_si128(low, 2));
        let low = _mm_max_epu8(low, _mm_srli_si128(low, 1));
        _mm_cvtsi128_si32(low) as u8
    };
    let code16 = if moves >> 16 & 1 != 0 { codes[16] } else { 0 };
    let code17 = if moves >> 17 & 1 != 0 { codes[17] } else { 0 };
    low_max.max(code16).max(code17)
}

/// `max_code` without AVX-512.
#[cfg(not(avx512))]
#[inline(always)]
fn max_code(codes: &[u8; 18], moves: u32) -> u8 {
    (0..18)
        .filter(|mv| moves >> mv & 1 != 0)
        .map(|mv| codes[mv])
        .max()
        .unwrap_or(0)
}

/// Job statistic contribution of each lookup value h: 8^(16-h). Steeper
/// than cube48opt's 2^(12-h) (-2.1% nodes, +2.8% at 48T when added,
/// stat-weight).
const fn stat_terms() -> [f32; 64] {
    let mut terms = [0f32; 64];
    let mut value = 0;
    while value < 64 {
        let mut term = 1f32;
        let mut i = value;
        while i < 16 {
            term *= 8.0;
            i += 1;
        }
        let mut i = 16;
        while i < value {
            term /= 8.0;
            i += 1;
        }
        terms[value] = term;
        value += 1;
    }
    terms
}
#[cfg(test)]
static STAT_TERMS: [f32; 64] = stat_terms();

/// `STAT_TERMS[other] + STAT_TERMS[moved]` at index `other << 4 | moved`
/// (the two bounds of a child, below 16; the same f32 sums as computed at
/// run time): one lookup per child. Used as `HOT_TABLES.stat_pairs`.
/// (Neutral when added, m4-micro.)
pub(crate) const STAT_PAIRS: [f32; 256] = {
    let terms = stat_terms();
    let mut pairs = [0f32; 256];
    let mut i = 0;
    while i < 256 {
        pairs[i] = terms[i >> 4] + terms[i & 15];
        i += 1;
    }
    pairs
};

/// Which lookup of the pending child a lane waits for. (Encoded so that the
/// phase of a new lookup is the `other_first` flag: +1.7% when added, part
/// of m4-micro's +7.7% at 48T.)
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Phase {
    /// Waiting for the lookup of the moved side.
    WaitMoved = 0,
    /// Waiting for the lookup of the non-moved side.
    WaitOther = 1,
}

/// Stream mode's run state of a lane (see `Lane::start_iteration`).
struct RunState {
    /// Child ordering state of the jobs (stream mode, full-length jobs).
    child_orders: Vec<ChildOrder>,
    /// Whether runs record `child_orders` (the jobs have their full length).
    full: bool,
    /// Part of the iteration: 0 whole jobs (`job_pos`), 1 the first part of
    /// a split iteration (`runs`), 2 its rest (`runs`).
    part: u8,
    /// Run entries of the current part, in order, and scratch.
    runs: Vec<u32>,
    runs_tmp: Vec<u32>,
    run_pos: usize,
    /// First part: candidate children have codes above `theta`.
    theta: u8,
    /// The current run: job index and children.
    current_job: usize,
    current_children: u32,
    /// Symmetric-start filter of the lane's cube (`extend_jobs`; set by
    /// `start`, or by share mode's builds).
    sym_filter: SymFilter,
}

/// One lane: the search of one cube, as an explicit stack that can stop at
/// any table lookup and resume later; in QTM if `QTM`.
///
/// `ALL` marks the lanes of a search for all solutions (`share`'s
/// `Worker<_, true>`, see `crate::solutions`). Their code is this code:
/// the parameter only gives them machine code of their own, so that the
/// lanes of a search for one solution (`ALL` false, the default) compile
/// as without that mode, whatever calls the others add.
pub struct Lane<const QTM: bool = false, const ALL: bool = false> {
    /// The cube's index in the input.
    pub cube_index: usize,
    /// When the current cube was started.
    started: std::time::Instant,
    /// The cube and its inverse.
    root: Cube,
    root_inverse: Cube,
    /// The jobs of the current iteration, sorted.
    jobs: Vec<Job>,
    /// Scratch buffer for job extension and sorting.
    jobs_tmp: Vec<Job>,
    /// The next job to run (whole-job iterations).
    job_pos: usize,
    /// Stream mode's run state (cold: kept out of the lane's hot lines; part
    /// of c7, not measured separately).
    run_state: Box<RunState>,
    /// The iteration's solution length.
    target: u8,
    /// The path: `stack[0]` is the job root, `stack[depth]` the top node.
    stack: [Node; MAXD],
    depth: usize,
    phase: Phase,
    /// The pending child of the top node (its lookup is in flight): its
    /// cube on the side looked up first (the other side for an X move, else
    /// the moved side; the other cube is computed only if needed) and move.
    /// (The cube is read only while the moved side's lookup is pending:
    /// `resolve_other` replaces it, and `push_advance` does not write it.)
    pending_cube: Cube,
    pending_move: u8,
    /// Table index and corner bound of the pending lookup.
    pending_index: u64,
    pending_corner_bound: u8,
    /// The pending child's other-side bound, once known.
    pending_other_bound: u8,
    /// Statistic of the last finished job (`Lane::shared` lanes).
    job_stat: f32,
    /// Statistic per root child of the current run (sums of the lookup
    /// terms in the child's subtree), by `stack[1].mv`: at the root, the
    /// pending child's move (see `advance`).
    child_stats: [f32; 18],
    /// The lane's work. Its `lookups` are counted by the round loops, not by
    /// the visits: each visit resolves one lookup, and each round visits
    /// every active lane once.
    pub stats: Stats,
    /// (Stream mode) The number of the round in which the cube was started
    /// (`run_lanes_metric`).
    start_round: u64,
    pub solution: Vec<u8>,
    /// Lane of `share`: `advance` returns `Step::JobDone` at the end of a
    /// job instead of starting the lane's next one.
    shared: bool,
}

/// Where `advance` stopped.
#[derive(Clone, Copy)]
enum Step {
    /// A lookup was issued (prefetched); resolve it on the next visit.
    Pending,
    /// The pending move solves the cube.
    Found,
    /// The job is finished (only for `Lane::shared` lanes).
    JobDone,
    /// No solution within `MAX_TARGET` moves: the lane gave the cube up
    /// (only for stream lanes; an unsolvable cube, or a wrong table).
    Unsolved,
}

/// How `Lane::start` left a lane.
enum Start {
    /// Searching: its first run is set up.
    Searching,
    /// The cube is solved already.
    Solved,
    /// Given up at once (see `Step::Unsolved`).
    Unsolved,
}

impl<const QTM: bool, const ALL: bool> Lane<QTM, ALL> {
    fn new() -> Self {
        let node = Node {
            moved: Cube::solved(),
            other: Cube::solved(),
            other_bounds: [0xFF; 32],
            other_moves: 0,
            todo: 0,
            remaining_depth: 0,
            normal: true,
            mv: 0,
            mv_normal: true,
        };
        Lane {
            cube_index: 0,
            started: std::time::Instant::now(),
            root: Cube::solved(),
            root_inverse: Cube::solved(),
            jobs: Vec::new(),
            jobs_tmp: Vec::new(),
            job_pos: 0,
            run_state: Box::new(RunState {
                child_orders: Vec::new(),
                full: false,
                part: 0,
                runs: Vec::new(),
                runs_tmp: Vec::new(),
                run_pos: 0,
                theta: 0,
                current_job: 0,
                current_children: 0,
                sym_filter: SymFilter::NONE,
            }),
            target: 0,
            stack: [node; MAXD],
            depth: 0,
            phase: Phase::WaitMoved,
            pending_cube: Cube::solved(),
            pending_move: 0,
            pending_index: 0,
            pending_corner_bound: 0,
            pending_other_bound: 0,
            job_stat: 0.0,
            child_stats: [0.0; 18],
            stats: Stats::default(),
            start_round: 0,
            solution: Vec::new(),
            shared: false,
        }
    }

    /// The cube and inverse after a job's moves.
    #[inline(always)]
    fn job_cubes(&self, job: &Job) -> (Cube, Cube) {
        Self::job_cubes_from(self.root, self.root_inverse, job)
    }

    /// `job_cubes` of the cube `cube` with the inverse `inverse`.
    #[inline(always)]
    fn job_cubes_from(mut cube: Cube, mut inverse: Cube, job: &Job) -> (Cube, Cube) {
        for i in 0..job.len as usize {
            let mv = job.moves[i & 3] as usize;
            // SAFETY: job moves are moves (below 18).
            unsafe {
                cube = cube.apply_move_unchecked(mv);
                inverse = inverse.premove_inverse_unchecked(mv);
            }
        }
        (cube, inverse)
    }

    /// Report a completed stream cube outside the lookup loop.
    /// With the bench page placement: +0.83% 1T h8 throughput when added;
    /// 48T was neutral (+0.19% median over five paired runs).
    #[cold]
    #[inline(never)]
    fn report_stream(
        &self,
        outcome: Step,
        done: &mut impl FnMut(usize, Option<Vec<u8>>, Stats, f64),
    ) {
        let solution = matches!(outcome, Step::Found).then(|| self.reconstruct());
        let seconds = self.started.elapsed().as_secs_f64();
        done(self.cube_index, solution, self.stats, seconds);
    }

    /// Start solving a cube.
    fn start(&mut self, solver: &Solver, cube: &CubieCube, index: usize) -> Start {
        self.cube_index = index;
        self.stats = Stats::default();
        self.solution.clear();
        let root = Cube::from_cubie(cube);
        if root.is_solved() {
            return Start::Solved;
        }
        self.root = root;
        self.root_inverse = root.inverse();
        self.run_state.sym_filter = solver.sym_filter(root, self.root_inverse);
        let normal_bound = solver.lower_bound(root);
        let inverse_bound = solver.lower_bound(self.root_inverse);
        self.jobs.clear();
        self.jobs.push(Job {
            moves: [0; 4],
            len: 0,
            cost: 0,
            normal_bound,
            inverse_bound,
            stat: 0.0,
        });
        self.target = if QTM {
            solver.first_target(root, normal_bound, inverse_bound)
        } else {
            normal_bound.max(inverse_bound).max(1)
        };
        self.run_state.full = false;
        if self.start_iteration(solver) {
            Start::Searching
        } else {
            Start::Unsolved
        }
    }

    /// Extend every job by one move (children in move order), with their
    /// bounds.
    fn extend_jobs(&mut self, solver: &Solver) {
        // Bounds of the new jobs: lookups are prefetched and resolved LAG
        // lookups later (`pending` is a ring). Only X children need an
        // inverse lookup: X2 keeps the parent's inverse coset
        // (`inverse_bound` is inherited by the copy) and X' shares the X
        // sibling's (see `Node::other_bounds`). (Part of m2-jobs' +4.3% at
        // 48T when added.)
        const LAG: usize = 48;
        const NORMAL: usize = std::mem::offset_of!(Job, normal_bound);
        const INVERSE: usize = std::mem::offset_of!(Job, inverse_bound);
        // Symmetric start (`symstart`): children equivalent to earlier ones
        // are left out (x-h48's symmetric test positions in stream mode, 8
        // threads: -96.6% nodes, 28.9x solves/s). (With a filter, an X'
        // child's X sibling may be left out: every child then looks up its
        // own inverse bound.)
        let filter = self.run_state.sym_filter;
        let filtered = filter.is_active();
        // From an X child to its X' sibling (faces are whole).
        let to_twin = if filtered { 0 } else { 2 * size_of::<Job>() };
        let mut extended = std::mem::take(&mut self.jobs_tmp);
        extended.clear();
        extended.reserve(self.jobs.len() * 15);
        let mut pending = [PendingBound::default(); 64];
        let (mut head, mut tail) = (0, 0);
        for job in &self.jobs {
            let (cube, inverse) = self.job_cubes(job);
            let mut todo = if job.len == 0 {
                ALL_MOVES
            } else {
                ALLOWED_AFTER[(job.moves[job.len as usize - 1] / 3) as usize]
            };
            // (A job to extend has at most 3 moves.)
            let len = usize::from(job.len) & 3;
            let mut position = extended.len();
            extended.reserve(todo.count_ones() as usize);
            let base = extended.as_mut_ptr();
            while let Some(mv) = Move::lowest(todo) {
                todo ^= todo.isolate_lowest_one();
                // (Made in its place: a copy on the stack, written by the
                // byte, would have to be read back whole.)
                // SAFETY: there is room for a child per move of this parent.
                let child = unsafe {
                    base.add(position).write(*job);
                    &mut *base.add(position)
                };
                child.moves[len] = mv as u8;
                child.len = job.len + 1;
                child.cost = job.cost + move_cost(QTM, mv as u8);
                if filtered && !filter.keep(&child.moves[..=len]) {
                    continue;
                }
                let at = position * size_of::<Job>();
                position += 1;
                let (index, corner_bound) = solver.index(cube.apply_move(mv));
                solver.prefetch(index);
                pending[head % 64] = PendingBound {
                    slots: [at + NORMAL; 2],
                    index,
                    corner_bound,
                };
                head += 1;
                if mv.index().is_multiple_of(3) || filtered {
                    let (index, corner_bound) = solver.index(inverse.premove_inverse(mv));
                    solver.prefetch(index);
                    pending[head % 64] = PendingBound {
                        slots: [at + INVERSE, at + INVERSE + to_twin],
                        index,
                        corner_bound,
                    };
                    head += 1;
                }
                while head - tail > LAG {
                    // SAFETY: the slots are of jobs written above: an X'
                    // child comes two lookups after its X sibling's.
                    unsafe { pending[tail % 64].resolve(solver, base) };
                    tail += 1;
                }
            }
            // SAFETY: the jobs up to `position` are written.
            unsafe { extended.set_len(position) };
        }
        let base = extended.as_mut_ptr();
        while tail < head {
            // SAFETY: the slots are of jobs of `extended`.
            unsafe { pending[tail % 64].resolve(solver, base) };
            tail += 1;
        }
        if filtered {
            filter.dedup(
                &mut extended,
                |job| &job.moves[..usize::from(job.len)],
                |job| self.job_cubes(job).0,
            );
        }
        self.jobs_tmp = std::mem::replace(&mut self.jobs, extended);
    }

    /// Start the iteration with target `self.target` (or a later one, if
    /// it has no runs). Returns false if that would be above `MAX_TARGET`:
    /// the lane gives the cube up.
    ///
    /// An iteration on the jobs of the previous one (they have their full
    /// length; with h11, T >= 18: the likely last iterations, and every one
    /// but the last is exhaustive, where the order does not matter) is
    /// split: first the root children with the best statistics from the
    /// previous iteration, about `FIRST_FRACTION` of all, by decreasing
    /// statistic across jobs (`build_first`), then each job's remaining
    /// children, by decreasing best statistic (`build_rest`). Other
    /// iterations run whole jobs by decreasing statistic, as `solver` does.
    /// (This split ordering: -6..-8% nodes, +4.4% at 1T, +0.5% at 48T when
    /// merged, c7-childsplit.)
    fn start_iteration(&mut self, solver: &Solver) -> bool {
        loop {
            // The stack depth stays below the target (relied on by the
            // unchecked indexing in `advance`): at most `MAX_TARGET`
            // (`MAX_TARGET_QTM`), below `MAXD`.
            if self.target > max_target(QTM) {
                return false;
            }
            let job_len = solver.job_len(self.target);
            let mut extended = false;
            // SAFETY: a lane always has jobs (the root job, or at least one
            // child of each kept job).
            debug_assert!(!self.jobs.is_empty());
            while (unsafe { self.jobs.get_unchecked(0) }.len as usize) < job_len {
                self.extend_jobs(solver);
                extended = true;
            }
            let was_full = self.run_state.full;
            self.run_state.full = job_len == MAX_JOB_LEN && !self.shared;
            if self.run_state.full && was_full && !extended {
                self.build_first();
                self.run_state.part = 1;
            } else {
                if job_len > 0 {
                    sort_jobs(&mut self.jobs, &mut self.jobs_tmp);
                }
                if self.run_state.full {
                    // (Every job's entry is written in this iteration: by
                    // its run, or as `NO_CHILD_ORDER` if it is skipped.)
                    self.run_state
                        .child_orders
                        .resize(self.jobs.len(), NO_CHILD_ORDER);
                }
                self.run_state.part = 0;
                self.job_pos = 0;
            }
            if self.setup_run() {
                return true;
            }
            debug_assert!(self.iteration_covered());
            self.target += target_step(QTM);
        }
    }

    /// The threshold on the children's codes that selects about
    /// `FIRST_FRACTION` of all root children (estimated from a sample of the
    /// jobs).
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a fraction of a count"
    )]
    fn choose_theta(&self) -> u8 {
        let n_jobs = self.run_state.child_orders.len();
        let step = if n_jobs >= 4096 { 8 } else { 1 };
        let mut histogram = [0u32; 256];
        let mut total = 0u32;
        for order in self.run_state.child_orders.iter().step_by(step) {
            for &code in &order.codes {
                histogram[code as usize] += 1;
            }
            total += 18;
        }
        total -= histogram[0];
        let limit = (f64::from(total) * FIRST_FRACTION) as u32;
        let mut count = 0;
        for code in (1..=u8::MAX).rev() {
            count += histogram[usize::from(code)];
            if count > limit {
                return code;
            }
        }
        0
    }

    /// The first part of a split iteration: one run entry per root child
    /// whose code is above `theta`, by decreasing code (ties in job and move
    /// order). The entries of a job's moves 0..16 are written by one AVX-512
    /// compress-store of the candidates.
    #[cfg_attr(
        avx512,
        expect(
            clippy::cast_possible_truncation,
            clippy::cast_possible_wrap,
            clippy::cast_ptr_alignment,
            reason = "job indices are below 2^19 (19 bits of a run entry); the low 16 \
                      moves; unaligned load"
        )
    )]
    #[cfg_attr(
        not(avx512),
        expect(
            clippy::cast_possible_truncation,
            reason = "job indices are below 2^19 (19 bits of a run entry)"
        )
    )]
    fn build_first(&mut self) {
        self.run_state.theta = self.choose_theta();
        let theta = self.run_state.theta;
        let n_jobs = self.run_state.child_orders.len();
        self.run_state.runs_tmp.clear();
        self.run_state.runs_tmp.reserve(n_jobs + 64);
        let mut counts = [0u32; 256];
        let mut n_runs = 0;
        for job in 0..n_jobs {
            // SAFETY: job < n_jobs.
            let order = unsafe { self.run_state.child_orders.get_unchecked(job) };
            let candidates = codes_above(&order.codes, theta);
            if self.run_state.runs_tmp.capacity() < n_runs + 32 {
                // SAFETY: the first `n_runs` entries were written.
                unsafe { self.run_state.runs_tmp.set_len(n_runs) };
                self.run_state.runs_tmp.reserve(n_jobs + 64);
            }
            // SAFETY: n_runs + 18 <= capacity; entries are written before
            // `set_len` covers them.
            #[cfg(avx512)]
            unsafe {
                use std::arch::x86_64::{
                    __m128i, _mm512_add_epi32, _mm512_cvtepu8_epi32,
                    _mm512_mask_compressstoreu_epi32, _mm512_or_si512, _mm512_set1_epi32,
                    _mm512_setr_epi32, _mm512_slli_epi32, _mm_loadu_si128,
                };
                let dst = self.run_state.runs_tmp.as_mut_ptr().add(n_runs);
                let codes = _mm_loadu_si128(order.codes.as_ptr().cast::<__m128i>());
                let entry = _mm512_or_si512(
                    _mm512_slli_epi32(_mm512_cvtepu8_epi32(codes), 24),
                    _mm512_add_epi32(
                        _mm512_set1_epi32((job as i32) << 5),
                        _mm512_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15),
                    ),
                );
                let low_candidates = candidates as u16;
                _mm512_mask_compressstoreu_epi32(dst.cast::<i32>(), low_candidates, entry);
                let mut end = n_runs + low_candidates.count_ones() as usize;
                for mv in 16..18 {
                    let entry = u32::from(order.codes[mv]) << 24 | (job as u32) << 5 | mv as u32;
                    dst.add(end - n_runs).write(entry);
                    end += (candidates >> mv & 1) as usize;
                }
                n_runs = end;
            }
            // (The same entries, in the same order, without AVX-512.)
            #[cfg(not(avx512))]
            {
                let mut moves = candidates;
                while moves != 0 {
                    let mv = moves.trailing_zeros();
                    moves ^= moves.isolate_lowest_one();
                    let entry = u32::from(order.codes[mv as usize]) << 24 | (job as u32) << 5 | mv;
                    // SAFETY: as above.
                    unsafe {
                        self.run_state
                            .runs_tmp
                            .as_mut_ptr()
                            .add(n_runs)
                            .write(entry);
                    }
                    n_runs += 1;
                }
            }
        }
        // SAFETY: the first `n_runs` entries were written.
        unsafe { self.run_state.runs_tmp.set_len(n_runs) };
        for &entry in &self.run_state.runs_tmp {
            counts[(entry >> 24) as usize] += 1;
        }
        // SAFETY: `counts` are of the entries' keys.
        unsafe {
            sort_runs(
                &mut self.run_state.runs,
                &self.run_state.runs_tmp,
                &mut counts,
            );
        }
        self.run_state.run_pos = 0;
    }

    /// The rest of a split iteration: one entry per job with children not
    /// run yet, by decreasing best code of all its children (those run in
    /// this iteration's first part included: a job whose best child ran
    /// without a solution is still more promising than one whose best child
    /// is weaker; -0.5% nodes against the best of those left, c8).
    #[expect(
        clippy::cast_possible_truncation,
        reason = "job indices are below 2^19 (19 bits of a run entry)"
    )]
    fn build_rest(&mut self) {
        let n_jobs = self.run_state.child_orders.len();
        debug_assert_eq!(n_jobs, self.jobs.len());
        let tag = u32::from(self.target) << 24;
        self.run_state.runs_tmp.clear();
        self.run_state.runs_tmp.reserve(n_jobs);
        let mut counts = [0u32; 256];
        let mut n_runs = 0;
        for job in 0..n_jobs {
            // SAFETY: `job < n_jobs`, and `child_orders` has an entry per
            // job. (The writes below go through a raw pointer, after which
            // the length would be reloaded and checked.)
            let order = unsafe { self.run_state.child_orders.get_unchecked(job) };
            let remaining = unsafe { self.side_moves_unchecked(job) } & !done_now(order, tag);
            if remaining != 0 {
                // The job's best code of all its children, not only of those
                // left (-0.5% nodes on 20K random and 33K depth-18 cubes, c8).
                let key = max_code(&order.codes, ALL_MOVES);
                counts[key as usize] += 1;
                // SAFETY: at most one entry per job: `n_runs < n_jobs <=
                // capacity` (no capacity check per entry).
                unsafe {
                    self.run_state
                        .runs_tmp
                        .as_mut_ptr()
                        .add(n_runs)
                        .write(u32::from(key) << 24 | (job as u32) << 5 | RUN_ALL);
                }
                n_runs += 1;
            }
        }
        // SAFETY: the first `n_runs` entries were written.
        unsafe { self.run_state.runs_tmp.set_len(n_runs) };
        // SAFETY: `counts` are of the entries' keys.
        unsafe {
            sort_runs(
                &mut self.run_state.runs,
                &self.run_state.runs_tmp,
                &mut counts,
            );
        }
        self.run_state.run_pos = 0;
    }

    /// The root children of job `job` in a split iteration (normal side).
    #[inline(always)]
    fn side_moves(&self, job: usize) -> u32 {
        moves_after(&self.jobs[job])
    }

    /// `side_moves` without the bounds check.
    ///
    /// # Safety
    /// `job < self.jobs.len()`.
    #[inline(always)]
    unsafe fn side_moves_unchecked(&self, job: usize) -> u32 {
        // SAFETY: the caller's contract.
        moves_after(unsafe { self.jobs.get_unchecked(job) })
    }

    /// Whether every child of every feasible job root was run in this
    /// iteration (split iterations; for debug assertions at their end).
    fn iteration_covered(&self) -> bool {
        if self.run_state.part == 0 {
            return true;
        }
        let tag = u32::from(self.target) << 24;
        (0..self.run_state.child_orders.len()).all(|job| {
            self.side_moves(job) & !done_now(&self.run_state.child_orders[job], tag) == 0
        })
    }

    /// Record the run just finished: the job's statistic, and when the jobs
    /// have their full length its children's codes, twin values and `done`.
    #[inline(always)]
    fn finish_run(&mut self) {
        let job = self.run_state.current_job;
        // SAFETY (every `get_unchecked(job)` below): the run's job is one of
        // `jobs` (`setup_job`, `setup_run`), and with `full` `child_orders`
        // has an entry per job.
        debug_assert!(job < self.jobs.len());
        debug_assert!(!self.run_state.full || job < self.run_state.child_orders.len());
        let stat: f32 = sum18(&self.child_stats);
        unsafe { self.jobs.get_unchecked_mut(job) }.stat = stat;
        if self.run_state.full {
            let root = &self.stack[0];
            let children = self.run_state.current_children;
            let tag = u32::from(self.target) << 24;
            // Children without statistics get `UNSEEN_CODE`: they run with
            // the mid-ranked children instead of last (with the rest key of
            // `build_rest`: -1.0% nodes on 20K random and 33K depth-18
            // cubes, +0.6% at 48T, 1T within noise when added, c8).
            let allowed = unsafe { self.side_moves_unchecked(job) };
            // (A QTM root on the inverse side, `normal_root`: its statistics
            // and twin values are of inverse-side moves.)
            let inverse_root = QTM && !root.normal;
            let codes = if QTM {
                quantize18(
                    &with_job_mean(&self.child_stats, stat, allowed & children, inverse_root),
                    allowed & children,
                )
            } else {
                quantize18(&self.child_stats, allowed & children)
            };
            let twin_values = if inverse_root {
                [0xFF; 6]
            } else {
                root.twins()
            };
            debug_assert!(QTM || root.normal);
            let order = if self.run_state.part == 0 {
                // A whole run: the entry is all new (not read: it is not
                // in the cache; reading it took 2-3% of the samples, c7).
                ChildOrder {
                    codes,
                    twin_values,
                    done: tag | ALL_MOVES,
                    _pad: 0,
                }
            } else {
                let order = unsafe { self.run_state.child_orders.get_unchecked(job) };
                let mut merged = order.codes;
                for mv in 0..18 {
                    if children >> mv & 1 != 0 {
                        merged[mv] = codes[mv];
                    }
                }
                ChildOrder {
                    codes: merged,
                    twin_values,
                    done: tag | done_now(order, tag) | children,
                    _pad: 0,
                }
            };
            *unsafe { self.run_state.child_orders.get_unchecked_mut(job) } = order;
        }
    }

    /// The run finished: record it and set up the next one (of the next
    /// iteration if this one is exhausted). Returns false if the lane gave
    /// the cube up (`start_iteration`). Out of line and cold, to keep the
    /// search loop's registers (part of c7; not measured separately).
    #[cold]
    #[inline(never)]
    fn next_run(&mut self, solver: &Solver) -> bool {
        self.finish_run();
        if self.run_state.part == 0 {
            self.job_pos += 1;
        }
        if self.setup_run() {
            return true;
        }
        debug_assert!(self.iteration_covered());
        self.target += target_step(QTM);
        self.start_iteration(solver)
    }

    /// Set up the root node of the next run of this iteration. Returns
    /// false if the iteration is exhausted.
    fn setup_run(&mut self) -> bool {
        if self.run_state.part == 0 {
            return self.setup_job();
        }
        let tag = u32::from(self.target) << 24;
        loop {
            // (`>=`, not `==`: then the index below needs no check.)
            if self.run_state.run_pos >= self.run_state.runs.len() {
                if self.run_state.part == 2 {
                    return false;
                }
                self.build_rest();
                self.run_state.part = 2;
                continue;
            }
            let entry = self.run_state.runs[self.run_state.run_pos];
            self.run_state.run_pos += 1;
            // The job vectors are too big for L2 and the lanes interleave
            // their streams: fetch the next entry's job early (part of c7).
            // SAFETY: `runs` is not empty here and the position is clamped
            // below its length; entries index `child_orders` and `jobs`.
            unsafe {
                let next = *self
                    .run_state
                    .runs
                    .get_unchecked(self.run_state.run_pos.min(self.run_state.runs.len() - 1));
                let next_job = (next >> 5 & 0x7_FFFF) as usize;
                crate::prefetch::read(self.run_state.child_orders.as_ptr().add(next_job));
                crate::prefetch::read(self.jobs.as_ptr().add(next_job));
            }
            let job_index = (entry >> 5 & 0x7_FFFF) as usize;
            let mv = entry & 31;
            // SAFETY (`job_index` here and below): run entries are built from
            // the indices of `child_orders`, which has an entry per job (the
            // jobs do not change between the builds of the runs and their
            // use: split iterations run on the previous iteration's jobs).
            debug_assert!(job_index < self.jobs.len());
            debug_assert!(job_index < self.run_state.child_orders.len());
            let order = *unsafe { self.run_state.child_orders.get_unchecked(job_index) };
            let done = done_now(&order, tag);
            let allowed = unsafe { self.side_moves_unchecked(job_index) };
            let mut children;
            if mv == RUN_ALL {
                children = allowed & !done;
            } else {
                if done >> mv & 1 != 0 {
                    continue; // run with an earlier entry's group
                }
                // the child, with the job's candidates at most `MERGE_CODES`
                // below it (those above were run before)
                // SAFETY: a run entry's move is below 18 (or `RUN_ALL`).
                let threshold = unsafe { *order.codes.get_unchecked(mv as usize) }
                    .saturating_sub(MERGE_CODES + 1)
                    .max(self.run_state.theta);
                children = (codes_above(&order.codes, threshold) & !done) | 1 << mv;
            }
            let job = *unsafe { self.jobs.get_unchecked(job_index) };
            // (In QTM at least 1: `Solver::job_len`.)
            let remaining_depth = self.target - if QTM { job.cost } else { job.len };
            // A job infeasible here (only in QTM, where it was infeasible
            // in the previous iteration too, as in `setup_job`): its
            // children are counted as run.
            if job.normal_bound > remaining_depth
                || job.inverse_bound > remaining_depth
                || (QTM && usize::from(remaining_depth) >= MAXD)
            {
                // SAFETY: as above.
                unsafe { self.run_state.child_orders.get_unchecked_mut(job_index) }.done =
                    tag | done | children;
                continue;
            }
            // Tight bounds leave out half turns, as in `setup_job`.
            let (normal_moves, inverse_moves) = root_moves::<QTM>(&job, allowed, remaining_depth);
            let (cube, inverse) = self.job_cubes(&job);
            self.child_stats = [0.0; 18];
            self.run_state.current_job = job_index;
            self.depth = 0;
            if !normal_root::<QTM>(normal_moves, inverse_moves, remaining_depth) {
                // A QTM root on the inverse side (as in `setup_job`, the same
                // for all of the job's runs in an iteration): one run of all
                // its children, at its first entry.
                debug_assert_eq!(done, 0);
                self.run_state.current_children = allowed;
                self.stack[0] = make_node(
                    cube,
                    inverse,
                    job.normal_bound,
                    job.inverse_bound,
                    normal_moves,
                    inverse_moves,
                    remaining_depth,
                    0,
                    true,
                );
                return true;
            }
            // An X' child needs its X sibling's other-side value (its twin
            // value): from this run or recorded by an earlier one (every
            // full-length job ran whole before its first split iteration;
            // the value is not recorded if it pruned X there). Else the X
            // sibling runs too. An X run earlier in this iteration that left
            // the value unknown was pruned by it (in HTM no value prunes a
            // root child here, `remaining_depth - 1` being at least the
            // largest; in QTM one can), and X' with it: counted as run, not
            // generated.
            let unknown = unknown_twins(&order.twin_values);
            children |= (children & unknown) >> 2 & !done;
            let pruned = children & unknown & done << 2;
            self.run_state.current_children = children;
            self.stack[0] = Node {
                moved: cube,
                other: inverse,
                other_bounds: Node::root_bounds(job.inverse_bound, order.twin_values),
                other_moves: inverse_moves,
                todo: normal_moves & children & !pruned,
                remaining_depth,
                normal: true,
                mv: 0,
                mv_normal: true,
            };
            return true;
        }
    }

    /// Set up the root node of the next feasible job starting at `job_pos`.
    /// Returns false if the iteration is exhausted. (Out of line: it runs once
    /// per job.)
    #[inline(never)]
    fn setup_job(&mut self) -> bool {
        while self.job_pos < self.jobs.len() {
            // SAFETY: `job_pos < jobs.len()`.
            let job = *unsafe { self.jobs.get_unchecked(self.job_pos) };
            // The job vector is too big for L2 and the lanes interleave
            // their streams: fetch the next jobs' line early (part of
            // m2-jobs' +4.3% at 48T when added).
            let ahead = (self.job_pos + 8).min(self.jobs.len() - 1);
            // SAFETY: `ahead < jobs.len()`, and with `full` `child_orders` has
            // an entry per job.
            unsafe {
                crate::prefetch::read(self.jobs.as_ptr().add(ahead));
                if self.run_state.full {
                    // (written at the end of the run)
                    crate::prefetch::write(self.run_state.child_orders.as_ptr().add(ahead));
                }
            }
            // (In QTM at least 1: `Solver::job_len`.)
            let remaining_depth = self.target - if QTM { job.cost } else { job.len };
            self.child_stats = [0.0; 18];
            let (cube, inverse) = self.job_cubes(&job);
            // (QTM: a node of the stack has a move left and each move costs
            // at least one, so the stack stays below `remaining_depth`: at
            // most `MAXD` (see there). HTM targets are at most 20.)
            if job.normal_bound > remaining_depth
                || job.inverse_bound > remaining_depth
                || (job.len > 0 && cube.is_solved())
                || (QTM && usize::from(remaining_depth) >= MAXD)
            {
                // SAFETY: `job_pos < jobs.len()` (the loop condition), and
                // with `full` `child_orders` has an entry per job.
                unsafe {
                    self.jobs.get_unchecked_mut(self.job_pos).stat = 0.0;
                    if self.run_state.full {
                        *self.run_state.child_orders.get_unchecked_mut(self.job_pos) =
                            NO_CHILD_ORDER;
                    }
                }
                self.job_pos += 1;
                continue;
            }
            self.run_state.current_job = self.job_pos;
            self.run_state.current_children = ALL_MOVES;
            let (normal_moves, inverse_moves) =
                root_moves::<QTM>(&job, moves_after(&job), remaining_depth);
            self.depth = 0;
            self.stack[0] = if self.run_state.full
                && normal_root::<QTM>(normal_moves, inverse_moves, remaining_depth)
            {
                // Full-length jobs branch on the normal side, which their
                // statistics per child (`ChildOrder::codes`) refer to (part
                // of c7); in QTM only where `make_node` would, as tight
                // roots are common there (see `normal_root`).
                Node {
                    moved: cube,
                    other: inverse,
                    other_bounds: Node::root_bounds(job.inverse_bound, [0xFF; 6]),
                    other_moves: inverse_moves,
                    todo: if remaining_depth == 1 {
                        normal_moves & inverse_moves
                    } else {
                        normal_moves
                    },
                    remaining_depth,
                    normal: true,
                    mv: 0,
                    mv_normal: true,
                }
            } else {
                make_node(
                    cube,
                    inverse,
                    job.normal_bound,
                    job.inverse_bound,
                    normal_moves,
                    inverse_moves,
                    remaining_depth,
                    0,
                    true,
                )
            };
            return true;
        }
        false
    }

    /// `setup_job` for a `shared` lane, whose one job is given: set up the
    /// root node of `job` of the cube `root` for solution length `target`.
    /// Returns false, with the lane as it was, if the job is infeasible.
    /// (`job` is read where it is and copied to the lane's slot whole:
    /// reading it back from the slot would wait for the stores.)
    ///
    /// # Safety
    /// `jobs` is not empty.
    #[inline(always)]
    unsafe fn setup_shared(
        &mut self,
        job: &Job,
        root: Cube,
        root_inverse: Cube,
        target: u8,
    ) -> bool {
        debug_assert!(self.shared && self.run_state.current_job == 0 && !self.run_state.full);
        // (At least 0: a job is no longer than its iteration's target.)
        let remaining_depth = target - if QTM { job.cost } else { job.len };
        if job.normal_bound.max(job.inverse_bound) > remaining_depth
            || (QTM && usize::from(remaining_depth) >= MAXD)
        {
            return false;
        }
        let (cube, inverse) = Self::job_cubes_from(root, root_inverse, job);
        if job.len > 0 && cube.is_solved() {
            return false;
        }
        let mut normal_moves = moves_after(job);
        let mut inverse_moves = ALL_MOVES;
        if tight::<QTM>(job.inverse_bound, remaining_depth) {
            normal_moves &= QUARTER_TURNS;
        }
        if tight::<QTM>(job.normal_bound, remaining_depth) {
            inverse_moves &= QUARTER_TURNS;
        }
        // SAFETY: the caller's contract; the slot is not one of the cube's
        // jobs (`job` is a shared reference, `self` an exclusive one).
        unsafe { std::ptr::copy_nonoverlapping(job, self.jobs.as_mut_ptr(), 1) };
        self.target = target;
        self.child_stats = [0.0; 18];
        self.depth = 0;
        self.stack[0] = make_node(
            cube,
            inverse,
            job.normal_bound,
            job.inverse_bound,
            normal_moves,
            inverse_moves,
            remaining_depth,
            0,
            true,
        );
        true
    }

    /// Advance until a lookup is pending or a solution is found.
    ///
    /// Each step takes the top node's next move: it pops exhausted nodes
    /// (passing their bound to the parent), finishes the job at the root,
    /// and otherwise generates the child and issues the lookup that decides
    /// it (or pushes it directly when no lookup is needed).
    ///
    /// The depth and the top node's `todo` and `remaining_depth` are kept in
    /// registers across the loop (and written through to the stack): the
    /// exhaustion and pop branches, mispredicted often, then do not also wait
    /// for store forwarding (+2.7% at 48T, +1.8% at 1T when added, p5-sched).
    ///
    /// `learned`: 1 more than the bound that the last child of the top node
    /// gives it (`learned_from`), 0 if none. Above `remaining_depth + 1` it
    /// ends the node (back-jump) and is the node's bound. A lower one has no
    /// effect, on this node or on those above it (each is a move or more
    /// further from its bound), so nodes keep no bound.
    #[inline(always)]
    #[expect(
        clippy::too_many_lines,
        reason = "the search loop keeps its state in registers"
    )]
    #[expect(clippy::cast_possible_truncation, reason = "moves are below 18")]
    fn advance(&mut self, solver: &Solver, mut learned: u8) -> Step {
        let max_value = if QTM {
            solver.max_value
        } else {
            solver.base + 3
        };
        let mut depth = self.depth;
        // SAFETY (every `get_unchecked(depth)` of `stack` below): the depth
        // stays below the target, and `start_iteration` asserts that the
        // target is below MAXD. (No bounds checks in the lane loop: +1.1% at
        // 48T when added, m2-nobc. None left on the search loops' paths at
        // all, with the unchecked move tables and the job and run paths:
        // m8's unsafe pass, stream +1.5% at 1T and +0.4% at 48T alone on
        // f07b109; with m8's share-loop commit on f2cf828, -3.3% instructions
        // per node, stream +3.2% at 1T and +1.3% at 48T.)
        let (mut todo, mut remaining_depth) = {
            let top = unsafe { self.stack.get_unchecked(depth) };
            (top.todo, top.remaining_depth)
        };
        loop {
            // (Back-jump: a bound above the moves left ends the node. Not
            // measured separately here; see `Solver::search`.)
            if learned > remaining_depth + 1 || todo == 0 {
                let mv = unsafe { self.stack.get_unchecked(depth) }.mv;
                if depth == 0 {
                    // job finished
                    if self.shared {
                        // (`child_stats` stays for `share`, which reads it at
                        // the job's end and clears it at the next job's start.)
                        self.job_stat = sum18(&self.child_stats);
                        return Step::JobDone;
                    }
                    if !self.next_run(solver) {
                        return Step::Unsolved;
                    }
                    depth = self.depth;
                    let top = unsafe { self.stack.get_unchecked(depth) };
                    (todo, remaining_depth) = (top.todo, top.remaining_depth);
                    learned = 0;
                    continue;
                }
                depth -= 1;
                self.depth = depth;
                let parent = unsafe { self.stack.get_unchecked_mut(depth) };
                // (Above the moves that the node had left only if a child's
                // value ended it; else it changes nothing below.)
                let bound = learned.saturating_sub(1);
                // SAFETY: moves are below 18.
                learned = unsafe { learned_from::<QTM>(mv, bound) };
                let keep = if QTM {
                    // (See `note_value_qtm`.)
                    // SAFETY: moves are below 18.
                    unsafe { qtm_keep(usize::from(mv), bound, parent.remaining_depth) }
                } else {
                    // Sibling-face pruning on the child's bound (see
                    // `note_value`), with the face's mask by move (no
                    // division; part of m7's µop stack: +1.5% at 1T averaged
                    // over code offsets, even at 48T).
                    // SAFETY: moves are below 18.
                    let face_keep = unsafe { *HOT_TABLES.move_keep.get_unchecked(usize::from(mv)) };
                    std::hint::select_unpredictable(bound > parent.remaining_depth, face_keep, !0)
                };
                remaining_depth = parent.remaining_depth;
                todo = parent.todo & keep;
                parent.todo = todo;
                continue;
            }
            // Below 18: move masks are subsets of ALL_MOVES (relied on by
            // every unchecked use of `mv` below).
            let mv = todo.trailing_zeros() as usize;
            todo &= todo.wrapping_sub(1);
            self.stats.nodes += 1;
            let node = unsafe { self.stack.get_unchecked_mut(depth) };
            node.todo = todo;
            // Kind by table, not a division (part of m7's µop stack: +1.5% at
            // 1T averaged over code offsets, even at 48T).
            // SAFETY: `mv < 18`; the table holds kinds below 3 (a value-range
            // hint).
            let kind = unsafe {
                let kind = usize::from(*HOT_TABLES.move_kind.get_unchecked(mv));
                std::hint::assert_unchecked(kind < 3);
                kind
            };
            // (QTM: a half turn takes two moves; one is masked out with one
            // move left, `tight`.)
            let child_remaining = remaining_depth - 1 - u8::from(QTM && kind == 1);
            // (No sibling-face check: such faces were removed from `todo`.)
            // One test for the rare kinds: `child_remaining == 0` (wraps)
            // or `child_remaining > max_value`, where no lookup can prune.
            // (`!(1..=max_value).contains(&child_remaining)` is the same
            // test, but LLVM then allocates the loop's registers
            // differently. The one test: +1.1% when added, part of
            // m4-micro's +7.7% at 48T.)
            if child_remaining.wrapping_sub(1) >= max_value {
                if self.rare_child(mv, child_remaining) {
                    return Step::Found;
                }
                depth = self.depth;
                let top = unsafe { self.stack.get_unchecked(depth) };
                (todo, remaining_depth) = (top.todo, top.remaining_depth);
                learned = 0;
                continue;
            }
            // (The pending child's move: the root child whose statistic
            // (`child_stats`) a lookup counts for is `stack[1].mv`, at the
            // root as well. A pushed child overwrites it with the same move.)
            // SAFETY: this node has a child, so depth + 1 is at most the
            // target, which is below MAXD.
            unsafe { self.stack.get_unchecked_mut(depth + 1) }.mv = mv as u8;
            // Only the cube looked up first: most X children are pruned by
            // it (part of m7's µop stack: +1.5% at 1T averaged over code
            // offsets, even at 48T).
            // SAFETY: `mv < 18`, and `kind` is `mv % 3`.
            let looked_up = unsafe {
                let top = self.stack.get_unchecked(depth);
                Cube::child_lookup_at(&top.moved, &top.other, mv, kind == 0)
            };
            self.pending_cube = looked_up;
            self.pending_move = mv as u8;
            // X looks up the other side first. X2 and X' know the other
            // side's value (`Node::other_bounds`), which is at most
            // `child_remaining` (half turns are masked out when the node's
            // is tight, X' moves with a value above it are off `todo`), so they
            // look up the moved side. One load for all kinds: no branch or
            // select on the kind.
            let other_first = kind == 0;
            // SAFETY: `mv < 18`.
            let other_bound = unsafe {
                *self
                    .stack
                    .get_unchecked(depth)
                    .other_bounds
                    .get_unchecked(mv)
            };
            debug_assert!(other_first || other_bound <= child_remaining);
            // The pending child's fields are written before the index, so
            // that they are not live across it (the hot loop is short of
            // registers); a child pruned by its corner bound reads them back
            // (part of m7's µop stack: +1.5% at 1T averaged over code
            // offsets, even at 48T).
            self.pending_other_bound = other_bound;
            self.phase = if other_first {
                Phase::WaitOther
            } else {
                Phase::WaitMoved
            };
            let (index, corner_bound) = solver.index(looked_up);
            if corner_bound > child_remaining {
                // (Volatile: LLVM would keep the written values live.)
                // SAFETY: plain reads of fields of `self`.
                let (other_bound, mv) = unsafe {
                    use std::ptr::read_volatile;
                    (
                        read_volatile(&raw const self.pending_other_bound),
                        usize::from(read_volatile(&raw const self.pending_move)),
                    )
                };
                // SAFETY: as written above.
                unsafe { std::hint::assert_unchecked(mv < 18) };
                if mv.is_multiple_of(3) {
                    learned = self.note_pruned_x(mv, corner_bound);
                } else {
                    learned = self.note(mv, corner_bound.max(other_bound));
                }
                todo = unsafe { self.stack.get_unchecked(depth) }.todo;
                continue;
            }
            self.pending_index = index;
            self.pending_corner_bound = corner_bound;
            solver.prefetch(index);
            return Step::Pending;
        }
    }

    /// The child of move `mv` of the top node when no lookup can prune it: it
    /// is the last move of the target (`child_remaining` 0) or has more moves
    /// left than any table value. Returns whether it is the solution (then
    /// `pending_move` is its move); else pushes it if it has moves left and
    /// may lead to one. Out of line: such children are few (the search's
    /// first levels, and nodes next to a solution).
    #[cold]
    #[inline(never)]
    #[expect(clippy::cast_possible_truncation, reason = "moves are below 18")]
    fn rare_child(&mut self, mv: usize, child_remaining: u8) -> bool {
        debug_assert!(mv < 18);
        // SAFETY: the depth is below MAXD (see `advance`).
        let node = unsafe { self.stack.get_unchecked(self.depth) };
        // SAFETY: `mv < 18`.
        let other_side_bound = unsafe { *node.other_bounds.get_unchecked(mv) };
        let (moved, other) = (node.moved, node.other);
        // SAFETY: `mv < 18` (and in the call below).
        let moved_child = unsafe { moved.apply_move_unchecked(mv) };
        if child_remaining == 0 {
            // (Nodes with one move left always move the normal cube. In QTM
            // a half turn can also end a node with two left, on either side:
            // a half turn is its own inverse, so `reconstruct` puts it where
            // the two sides meet.)
            let found = moved_child.is_solved();
            if found {
                self.pending_move = mv as u8;
            }
            return found;
        }
        let other_bound = if mv % 3 == 1 { other_side_bound } else { 0 };
        if other_bound <= child_remaining && !moved_child.is_solved() {
            let other_child = unsafe { other.premove_inverse_unchecked(mv) };
            self.pending_move = mv as u8;
            self.push_child(moved_child, other_child, 0, other_bound);
        }
        false
    }

    /// Record a value learned for the child of move `mv` of the top node.
    ///
    /// Sibling-face pruning: if `value > remaining_depth`, the face's other
    /// children are at least `value - 1 > remaining_depth - 1` away and are
    /// dropped from `todo`. (Only `value` matters, not the face's earlier
    /// values: they were all at most `remaining_depth`, else the face would
    /// have been dropped before this child was generated; and nothing is
    /// learned on a face after it is dropped.) (Dropping the per-face
    /// maxima for this: +2.6% at 48T, +1.0% at 1T when added; the face cut as
    /// a select of a table's mask: part of m6's small-tables patch, +1.4% at 1T and
    /// -0.1% at 48T; both m6-micro.)
    #[inline(always)]
    fn note_value(&mut self, mv: usize, value: u8) {
        // SAFETY: the depth is below MAXD (see `advance`); moves are below
        // 18.
        let (node, face_keep) = unsafe {
            (
                self.stack.get_unchecked_mut(self.depth),
                *HOT_TABLES.move_keep.get_unchecked(mv),
            )
        };
        node.todo &= std::hint::select_unpredictable(value > node.remaining_depth, face_keep, !0);
    }

    /// `note_value` in QTM, for the child of move `mv`: the later same-face
    /// siblings that `value` prunes are dropped (`qtm_keep`).
    #[inline(always)]
    fn note_value_qtm(&mut self, mv: usize, value: u8) {
        // SAFETY: the depth is below MAXD (see `advance`).
        let node = unsafe { self.stack.get_unchecked_mut(self.depth) };
        // SAFETY: `mv` is a move, below 18.
        node.todo &= unsafe { qtm_keep(mv, value, node.remaining_depth) };
    }

    /// `note_value`, or `note_value_qtm` in QTM, for the child of move `mv`.
    /// Returns what it says about the node (`learned_from`).
    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, reason = "moves are below 18")]
    fn note(&mut self, mv: usize, value: u8) -> u8 {
        if QTM {
            self.note_value_qtm(mv, value);
        } else {
            self.note_value(mv, value);
        }
        // SAFETY: `mv` is a move, below 18.
        unsafe { learned_from::<QTM>(mv as u8, value) }
    }

    /// `note` for an X child `mv` that its other-side `value` pruned (`value`
    /// is at least the node's `remaining_depth`). The X' sibling shares the
    /// value (its twin value) and is pruned too. X2 is pruned in HTM as in
    /// `note_value`; in QTM always, by its distance from X (`qtm_siblings`).
    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, reason = "moves are below 18")]
    fn note_pruned_x(&mut self, mv: usize, value: u8) -> u8 {
        // SAFETY: the depth is below MAXD (see `advance`).
        let node = unsafe { self.stack.get_unchecked_mut(self.depth) };
        debug_assert!(mv.is_multiple_of(3) && value >= node.remaining_depth);
        // (The X' child counts as a node, unless its face's bound drops it.)
        let counted = value <= node.remaining_depth + u8::from(QTM);
        self.stats.nodes += u64::from(node.todo >> (mv + 2) & u32::from(counted));
        let half_too = QTM || value > node.remaining_depth;
        node.todo &= !(std::hint::select_unpredictable(half_too, 6u32, 4) << mv);
        // SAFETY: `mv` is a move, below 18.
        unsafe { learned_from::<QTM>(mv as u8, value) }
    }

    /// The pending lookup's value. Loaded before the phase dispatch, whose
    /// mispredicts then do not delay it (part of m3-hht's +3.5% at 48T).
    #[inline(always)]
    fn pending_value(&self, solver: &Solver) -> u8 {
        solver.value(self.pending_index, self.pending_corner_bound)
    }

    /// Resolve the other side's lookup of an X child. Returns `None` if the
    /// moved side's lookup is now pending, else what was learned (`note`):
    /// the lane is to `advance` with it, which sets the phase.
    #[inline(always)]
    fn resolve_other(&mut self, other_bound: u8, solver: &Solver) -> Option<u8> {
        // SAFETY: see `advance`. (A hint, not `get_unchecked` at the two
        // indexes below: the facts also reach the inlined `note_value` and
        // `note_pruned_x`; with `get_unchecked` here the share loop had 39 more
        // instructions and 9 more stack operands, the stream loop 11 and 5.)
        unsafe {
            std::hint::assert_unchecked(self.depth < MAXD && self.pending_move < 18);
        }
        // (An X move: one move in either metric.)
        let child_remaining = self.stack[self.depth].remaining_depth - 1;
        let mv = usize::from(self.pending_move);
        if other_bound > child_remaining {
            return Some(self.note_pruned_x(mv, other_bound));
        }
        // (The X' sibling's value is stored only once X passed: part of m6-micro's
        // resolve patch, +4.6% at 48T, +0.9% at 1T.)
        self.stack[self.depth].other_bounds[mv + 2] = other_bound;
        // (The moved cube only now that X passed: see `advance`.)
        // SAFETY: the pending move is a move (and hinted above).
        let moved_child = unsafe { self.stack[self.depth].moved.apply_move_unchecked(mv) };
        self.pending_cube = moved_child;
        let (index, corner_bound) = solver.index(moved_child);
        if corner_bound > child_remaining {
            return Some(self.note(mv, corner_bound.max(other_bound)));
        }
        self.pending_other_bound = other_bound;
        self.pending_index = index;
        self.pending_corner_bound = corner_bound;
        solver.prefetch(index);
        self.phase = Phase::WaitMoved;
        None
    }

    /// Resolve the moved side's lookup and advance the lane.
    #[inline(always)]
    fn resolve_moved(&mut self, moved_bound: u8, solver: &Solver) -> Step {
        let other_bound = self.pending_other_bound;
        // SAFETY: bounds are below 16 (4-bit table entries and corner
        // depths, or base + 3; the other side's is known for every X' move
        // reached: `setup_run`), so the pair index is below 256; moves are
        // below 18.
        unsafe {
            let root_child = self.stack[1].mv as usize;
            let pair = (other_bound as usize) << 4 | moved_bound as usize;
            *self.child_stats.get_unchecked_mut(root_child) +=
                *HOT_TABLES.stat_pairs.get_unchecked(pair);
        }
        // SAFETY: the depth is below MAXD (see `advance`), the move below 18.
        let child_remaining = unsafe {
            self.stack.get_unchecked(self.depth).remaining_depth
                - cost_of::<QTM>(usize::from(self.pending_move))
        };
        // (Only a cube with bound 0 can be solved: part of m6-micro's resolve
        // patch.)
        if moved_bound > child_remaining || (moved_bound == 0 && self.pending_cube.is_solved()) {
            let learned = self.note(usize::from(self.pending_move), moved_bound.max(other_bound));
            return self.advance(solver, learned);
        }
        // (A child that is not pruned teaches its parent nothing: its value
        // is at most `child_remaining`.)
        debug_assert!(other_bound <= child_remaining);
        self.push_advance(moved_bound, other_bound, solver)
    }

    /// `advance_after` with nothing learned.
    #[inline(always)]
    fn advance_cold(&mut self, solver: &Solver) -> Step {
        self.advance_after(solver, 0)
    }

    /// `advance` out of line, for rare paths (and a lane's first lookup; no
    /// idle phase: part of p5-sched's +3.2% at 48T, +1.6% at 1T).
    #[inline(never)]
    fn advance_after(&mut self, solver: &Solver, learned: u8) -> Step {
        self.advance(solver, learned)
    }

    /// Push the pending child and advance into it. Its first child is
    /// generated from the node in registers (rather than reloaded by the
    /// general loop of `advance`): a fresh node has learned nothing, and its
    /// first move is an X move (move masks are whole faces, less half turns),
    /// which looks up the other side first.
    /// (Within noise alone; against the p5-sched stack without it: +0.9% at
    /// 1T, +0.6% at 48T.)
    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, reason = "moves are below 18")]
    fn push_advance(&mut self, moved_bound: u8, other_bound: u8, solver: &Solver) -> Step {
        // (The pending lookup was the moved side's, so `pending_cube` is the
        // moved cube; the other one is computed only now.)
        // SAFETY: the depth is below MAXD (see `advance`); the pending move
        // is a move (below 18; with the bounds check, one compare and branch
        // more per pushed node).
        let other_child = unsafe {
            self.stack
                .get_unchecked(self.depth)
                .other
                .premove_inverse_unchecked(usize::from(self.pending_move))
        };
        let mut node = self.child_node(self.pending_cube, other_child, moved_bound, other_bound);
        self.depth += 1;
        let todo = node.todo;
        let child_remaining = node.remaining_depth.wrapping_sub(1);
        // (Rare kinds as in `advance`: `child_remaining` 0 or above the
        // largest table value.)
        let max_value = if QTM {
            solver.max_value
        } else {
            solver.base + 3
        };
        if todo == 0 || child_remaining.wrapping_sub(1) >= max_value {
            // SAFETY: the child's depth is at most the target, below MAXD.
            unsafe { *self.stack.get_unchecked_mut(self.depth) = node };
            return self.advance_cold(solver);
        }
        // (Below 18: move masks are subsets of ALL_MOVES.)
        let mv = todo.trailing_zeros() as usize;
        debug_assert!(mv.is_multiple_of(3));
        node.todo = todo ^ todo.isolate_lowest_one();
        self.stats.nodes += 1;
        // (An X move: only the other side's cube, looked up first.)
        // SAFETY: `mv < 18`.
        // (Not kept in `pending_cube`: see there.)
        let other_child = unsafe { node.other.premove_inverse_unchecked(mv) };
        self.pending_move = mv as u8;
        let (index, corner_bound) = solver.index(other_child);
        // SAFETY: as above.
        unsafe { *self.stack.get_unchecked_mut(self.depth) = node };
        if corner_bound > child_remaining {
            let learned = self.note_pruned_x(mv, corner_bound);
            return self.advance_after(solver, learned);
        }
        self.pending_index = index;
        self.pending_corner_bound = corner_bound;
        solver.prefetch(index);
        self.phase = Phase::WaitOther;
        Step::Pending
    }

    /// Push the pending child (`pending_move`, with cubes `moved_child` on
    /// the moved side and `other_child` on the other) with bounds for the
    /// moved side and the other side.
    #[inline(always)]
    fn push_child(
        &mut self,
        moved_child: Cube,
        other_child: Cube,
        moved_bound: u8,
        other_bound: u8,
    ) {
        let child = self.child_node(moved_child, other_child, moved_bound, other_bound);
        self.depth += 1;
        // SAFETY: the child's depth is at most the target, below MAXD.
        unsafe { *self.stack.get_unchecked_mut(self.depth) = child };
    }

    /// The pending child as a node (see `push_child`): `make_node` of the
    /// child's normal and inverse cubes, worked out in terms of the moved
    /// and the other side (no branch or select on the node's side: +0.3% at
    /// 1T, "neutral" per its merge, m6-micro).
    #[inline(always)]
    fn child_node(&self, moved: Cube, other: Cube, moved_bound: u8, other_bound: u8) -> Node {
        // SAFETY: the depth is below MAXD (see `advance`).
        let parent = unsafe { self.stack.get_unchecked(self.depth) };
        // SAFETY: the pending move is below 18.
        let cost = unsafe { cost_of::<QTM>(usize::from(self.pending_move)) };
        let child_remaining = parent.remaining_depth - cost;
        let parent_normal = parent.normal;
        // Allowed moves on the moved side and on the other side.
        // SAFETY: the pending move is below 18.
        let mut moved_moves = unsafe {
            *HOT_TABLES
                .allowed_after
                .get_unchecked(usize::from(self.pending_move))
        };
        let mut other_side_moves = parent.other_moves;
        if tight::<QTM>(other_bound, child_remaining) {
            moved_moves &= QUARTER_TURNS;
        }
        if tight::<QTM>(moved_bound, child_remaining) {
            other_side_moves &= QUARTER_TURNS;
        }
        // Whether the child generates its children on the moved side, as
        // `make_node` chooses (fewer moves; ties go to the normal cube; with
        // one move left the normal cube, with the moves allowed on both
        // sides). (`+ parent_normal` turns `<` into `<=` when the moved side
        // is the normal one: the tie rule.)
        let (moved_side, todo) = if child_remaining == 1 {
            (parent_normal, moved_moves & other_side_moves)
        } else {
            let moved_has_fewer =
                moved_moves.count_ones() < other_side_moves.count_ones() + u32::from(parent_normal);
            (
                moved_has_fewer,
                std::hint::select_unpredictable(moved_has_fewer, moved_moves, other_side_moves),
            )
        };
        let child = Node {
            moved: Cube::select(moved_side, moved, other),
            other: Cube::select(moved_side, other, moved),
            // (X' values are read only once written: no 0xFF needed here.)
            other_bounds: [std::hint::select_unpredictable(moved_side, other_bound, moved_bound);
                32],
            other_moves: std::hint::select_unpredictable(moved_side, other_side_moves, moved_moves),
            todo,
            remaining_depth: child_remaining,
            normal: parent_normal == moved_side,
            mv: self.pending_move,
            mv_normal: parent_normal,
        };
        #[cfg(debug_assertions)]
        {
            let allowed = HOT_TABLES.allowed_after[usize::from(self.pending_move)];
            let (cube, inverse, normal_bound, inverse_bound, mut normal_moves, mut inverse_moves) =
                if parent_normal {
                    (
                        moved,
                        other,
                        moved_bound,
                        other_bound,
                        allowed,
                        parent.other_moves,
                    )
                } else {
                    (
                        other,
                        moved,
                        other_bound,
                        moved_bound,
                        parent.other_moves,
                        allowed,
                    )
                };
            if tight::<QTM>(inverse_bound, child_remaining) {
                normal_moves &= QUARTER_TURNS;
            }
            if tight::<QTM>(normal_bound, child_remaining) {
                inverse_moves &= QUARTER_TURNS;
            }
            let reference = make_node(
                cube,
                inverse,
                normal_bound,
                inverse_bound,
                normal_moves,
                inverse_moves,
                child_remaining,
                self.pending_move,
                parent_normal,
            );
            debug_assert!(
                reference.moved == child.moved
                    && reference.other == child.other
                    && reference.normal == child.normal
            );
            debug_assert_eq!(
                (
                    reference.other_bounds[1],
                    reference.other_moves,
                    reference.todo
                ),
                (child.other_bounds[1], child.other_moves, child.todo)
            );
        }
        child
    }

    /// The solution, after `Step::Found`: the job's moves, the normal-side
    /// moves of the path and the pending move, then the inverse-side
    /// moves (premoves), inverted and in reverse order.
    fn reconstruct(&self) -> Vec<u8> {
        let job = &self.jobs[self.run_state.current_job];
        let path = &self.stack[1..=self.depth];
        // (One allocation of the final length, no premove Vec: 3.0 fewer
        // reallocations and 0.4 fewer allocations per cube in 1T share mode.)
        let mut moves = Vec::with_capacity(usize::from(job.len) + path.len() + 1);
        moves.extend_from_slice(&job.moves[..usize::from(job.len)]);
        let normal_moves = path.iter().filter(|node| node.mv_normal);
        moves.extend(normal_moves.map(|node| node.mv));
        moves.push(self.pending_move);
        let premoves = path.iter().rev().filter(|node| !node.mv_normal);
        moves.extend(premoves.map(|node| inverse_move(node.mv)));
        if QTM {
            // (`X X` where the sides meet: `X2`.)
            return crate::metric::simplify(&moves);
        }
        moves
    }
}

/// What a child's `value` says about its parent, `mv` being the move between
/// them: 1 more than the bound it gives (`value` less the move's cost).
///
/// # Safety
/// `mv < 18`.
#[inline(always)]
unsafe fn learned_from<const QTM: bool>(mv: u8, value: u8) -> u8 {
    // SAFETY: the caller's contract.
    value.saturating_sub(unsafe { cost_of::<QTM>(usize::from(mv)) } - 1)
}

/// The moves of a job root on the normal side (from `allowed`) and on the
/// inverse side, less half turns where the other side's bound is tight.
#[inline(always)]
fn root_moves<const QTM: bool>(job: &Job, allowed: u32, remaining_depth: u8) -> (u32, u32) {
    let mut normal_moves = allowed;
    let mut inverse_moves = ALL_MOVES;
    if tight::<QTM>(job.inverse_bound, remaining_depth) {
        normal_moves &= QUARTER_TURNS;
    }
    if tight::<QTM>(job.normal_bound, remaining_depth) {
        inverse_moves &= QUARTER_TURNS;
    }
    (normal_moves, inverse_moves)
}

/// The statistics of a QTM root's `children`. Those without one of their own
/// (half turns that a tight root left out; all of them after a run on the
/// inverse side, whose statistics are of other moves) take the mean of the
/// run's, `stat` being the sum: they rank with their job, whose best child
/// they often are.
#[expect(clippy::cast_precision_loss, reason = "at most 18")]
#[inline(always)]
fn with_job_mean(stats: &[f32; 18], stat: f32, children: u32, inverse_root: bool) -> [f32; 18] {
    let seen = stats.iter().filter(|&&child| child > 0.0).count();
    let mean = stat / seen.max(1) as f32;
    std::array::from_fn(|mv| {
        if children >> mv & 1 == 0 {
            0.0
        } else if inverse_root || stats[mv] == 0.0 {
            mean
        } else {
            stats[mv]
        }
    })
}

/// Whether a full-length job root branches on the normal side: always in
/// HTM (c7, where a split iteration's roots are not tight with values up
/// to base + 3), in QTM where `make_node` would choose it (a tight normal
/// bound leaves the inverse side 12 moves to the normal side's 15, and
/// tight roots are common in QTM's last iterations).
#[inline(always)]
fn normal_root<const QTM: bool>(
    normal_moves: u32,
    inverse_moves: u32,
    remaining_depth: u8,
) -> bool {
    !QTM || remaining_depth == 1 || normal_moves.count_ones() <= inverse_moves.count_ones()
}

/// A node of the given cubes, bounds and allowed moves on each side,
/// branching on the side with fewer moves (as `Solver::search`).
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn make_node(
    cube: Cube,
    inverse: Cube,
    normal_bound: u8,
    inverse_bound: u8,
    normal_moves: u32,
    inverse_moves: u32,
    remaining_depth: u8,
    mv: u8,
    mv_normal: bool,
) -> Node {
    let (normal, todo) = if remaining_depth == 1 {
        (true, normal_moves & inverse_moves)
    } else if normal_moves.count_ones() <= inverse_moves.count_ones() {
        (true, normal_moves)
    } else {
        (false, inverse_moves)
    };
    // (Selected without branching: the side choice is data.)
    Node {
        moved: Cube::select(normal, cube, inverse),
        other: Cube::select(normal, inverse, cube),
        other_bounds: Node::root_bounds(
            std::hint::select_unpredictable(normal, inverse_bound, normal_bound),
            [0xFF; 6],
        ),
        other_moves: std::hint::select_unpredictable(normal, inverse_moves, normal_moves),
        todo,
        remaining_depth,
        normal,
        mv,
        mv_normal,
    }
}

/// The moves allowed at a job's root by its last move.
#[inline(always)]
fn moves_after(job: &Job) -> u32 {
    if job.len == 0 {
        ALL_MOVES
    } else {
        debug_assert!(job.len <= 4 && job.moves[job.len as usize - 1] < 18);
        // SAFETY: a job has at most 4 moves, each below 18.
        unsafe {
            let last = *job.moves.get_unchecked(job.len as usize - 1);
            *HOT_TABLES.allowed_after.get_unchecked(usize::from(last))
        }
    }
}

/// The children marked done in `order` in the iteration of `tag` (`target <<
/// 24`): none if the mark is from an earlier iteration.
#[inline(always)]
fn done_now(order: &ChildOrder, tag: u32) -> u32 {
    if order.done & 0xFF00_0000 == tag {
        order.done & ALL_MOVES
    } else {
        0
    }
}

/// The X' moves of the faces whose twin value is unknown.
#[inline(always)]
fn unknown_twins(twin_values: &[u8; 6]) -> u32 {
    let mut moves = 0;
    for (face, &value) in twin_values.iter().enumerate() {
        moves |= u32::from(value == 0xFF) << (3 * face + 2);
    }
    moves
}

/// Counting sort of run entries by decreasing key (stable).
///
/// # Safety
/// `counts` holds the number of entries of `unsorted` per key.
unsafe fn sort_runs(runs: &mut Vec<u32>, unsorted: &[u32], counts: &mut [u32; 256]) {
    let mut sum = 0;
    for count in counts.iter_mut().rev() {
        (*count, sum) = (sum, sum + *count);
    }
    runs.clear();
    runs.reserve(unsorted.len());
    for &entry in unsorted {
        let key = (entry >> 24) as usize;
        // SAFETY: counts[key] < unsorted.len() <= capacity by construction
        // (the counts are of `unsorted`'s keys).
        unsafe { runs.as_mut_ptr().add(counts[key] as usize).write(entry) };
        counts[key] += 1;
    }
    // SAFETY: the entries are a permutation of `unsorted`: every one of
    // the first `unsorted.len()` was written (no zero fill first).
    unsafe { runs.set_len(unsorted.len()) };
}

/// Solve cubes `cubes(i)` for i taken from the shared counter `next`, with
/// `n_lanes` interleaved lanes on this thread, in the solver's metric
/// (`run_lanes_metric`). Calls `done(index, solution, stats, seconds)` for
/// every cube: its solution, or `None` if it has none within `MAX_TARGET`
/// moves (`MAX_TARGET_QTM` in QTM; an unsolvable cube, or a table whose
/// bounds are too high). Stops when `cubes` returns None for all lanes or
/// when `stop` is set.
pub fn run_lanes(
    solver: &Solver,
    cubes: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
    next: &std::sync::atomic::AtomicUsize,
    stop: &std::sync::atomic::AtomicBool,
    n_lanes: usize,
    done: impl FnMut(usize, Option<Vec<u8>>, Stats, f64),
) {
    match solver.metric() {
        Metric::Htm => run_lanes_metric::<false>(solver, cubes, next, stop, n_lanes, done),
        Metric::Qtm => run_lanes_metric::<true>(solver, cubes, next, stop, n_lanes, done),
        Metric::Atm => run_lanes_atm(solver, cubes, next, stop, n_lanes, done),
        Metric::Cw => run_lanes_cw(solver, cubes, next, stop, n_lanes, done),
    }
}

/// `run_lanes` for a solver of ATM (`crate::atm`): `run_pool`.
pub fn run_lanes_atm(
    solver: &Solver,
    cubes: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
    next: &std::sync::atomic::AtomicUsize,
    stop: &std::sync::atomic::AtomicBool,
    n_lanes: usize,
    done: impl FnMut(usize, Option<Vec<u8>>, Stats, f64),
) {
    run_pool::<crate::atm::lane::Lane>(solver, cubes, next, stop, n_lanes, done);
}

/// `run_lanes` for a solver of CW (`crate::cw`): `run_pool`.
pub fn run_lanes_cw(
    solver: &Solver,
    cubes: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
    next: &std::sync::atomic::AtomicUsize,
    stop: &std::sync::atomic::AtomicBool,
    n_lanes: usize,
    done: impl FnMut(usize, Option<Vec<u8>>, Stats, f64),
) {
    run_pool::<crate::cw::lane::Lane>(solver, cubes, next, stop, n_lanes, done);
}

/// `run_lanes` with the lanes `L`. There a thread's lanes share the jobs of
/// a few cubes, as those of all threads do in `lanes::share`: it is a pool
/// of this thread alone.
fn run_pool<L: crate::pool::Lane>(
    solver: &Solver,
    cubes: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
    next: &std::sync::atomic::AtomicUsize,
    stop: &std::sync::atomic::AtomicBool,
    n_lanes: usize,
    mut done: impl FnMut(usize, Option<Vec<u8>>, Stats, f64),
) {
    let source = crate::pool::Source { cubes, next };
    let output = crate::pool::Output::One(&mut done);
    crate::pool::Shared::<L>::new(n_lanes, 1).run(solver, source, n_lanes, stop, output);
}

/// `run_lanes` in QTM if `QTM`, else in HTM: for a solver of that metric
/// (`Solver::metric`; else the solutions are optimal in `QTM`'s metric only
/// if its tables bound it, and no other). (`bench` calls the HTM one from
/// its fixed code section: see `crate::hot`.)
pub fn run_lanes_metric<const QTM: bool>(
    solver: &Solver,
    cubes: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
    next: &std::sync::atomic::AtomicUsize,
    stop: &std::sync::atomic::AtomicBool,
    n_lanes: usize,
    mut done: impl FnMut(usize, Option<Vec<u8>>, Stats, f64),
) {
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Instant;
    let mut lanes: Vec<Lane<QTM>> = (0..n_lanes).map(|_| Lane::new()).collect();
    // Give `lane` a new cube; returns false if there are none left.
    let fetch =
        |lane: &mut Lane<QTM>, done: &mut dyn FnMut(usize, Option<Vec<u8>>, Stats, f64)| -> bool {
            loop {
                let i = next.fetch_add(1, Relaxed);
                let Some(cube) = cubes(i) else {
                    return false;
                };
                lane.started = Instant::now();
                match lane.start(solver, &cube, i) {
                    Start::Searching => return true,
                    Start::Solved => done(i, Some(vec![]), Stats::default(), 0.0),
                    Start::Unsolved => {
                        let seconds = lane.started.elapsed().as_secs_f64();
                        done(i, None, lane.stats, seconds);
                    }
                }
            }
        };
    // Give `lane` a new cube and advance it to its first lookup (past
    // solutions found on the way); returns false if there are no cubes left.
    let refill = |lane: &mut Lane<QTM>,
                  round: u64,
                  done: &mut dyn FnMut(usize, Option<Vec<u8>>, Stats, f64)|
     -> bool {
        lane.start_round = round;
        loop {
            if !fetch(lane, done) {
                return false;
            }
            let solution = match lane.advance_cold(solver) {
                Step::Pending => return true,
                Step::Unsolved => None,
                Step::Found | Step::JobDone => Some(lane.reconstruct()),
            };
            let seconds = lane.started.elapsed().as_secs_f64();
            done(lane.cube_index, solution, lane.stats, seconds);
        }
    };
    // The active lanes are `lanes[..n_active]` (no per-visit activity test:
    // +1.9% when added, part of m4-micro's +7.7% at 48T).
    let mut n_active = 0;
    for index in 0..lanes.len() {
        if refill(&mut lanes[index], 0, &mut done) {
            // SAFETY: `n_active <= index < lanes.len()` (`ptr::swap` allows
            // the two to be the same lane).
            unsafe {
                let base = lanes.as_mut_ptr();
                std::ptr::swap(base.add(index), base.add(n_active));
            }
            n_active += 1;
        }
    }
    // Single-pass round-robin: each visit resolves the lookup the lane
    // issued one round earlier, then advances it to its next lookup. Every
    // lane has one miss in flight with a whole round of slack. (+15.9% at
    // 48T over the 3-phase lockstep when added, single-pass.)
    // (Rounds are numbered from 1.)
    let mut round = 0u64;
    while n_active > 0 && !stop.load(Relaxed) {
        round += 1;
        let mut gone: Option<*const Lane<QTM>> = None;
        // SAFETY: `n_active <= lanes.len()`.
        for lane in unsafe { lanes.get_unchecked_mut(..n_active) } {
            let value = lane.pending_value(solver);
            let outcome = match lane.phase {
                Phase::WaitOther => {
                    let Some(learned) = lane.resolve_other(value, solver) else {
                        continue;
                    };
                    lane.advance(solver, learned)
                }
                Phase::WaitMoved => lane.resolve_moved(value, solver),
            };
            if let Step::Found | Step::Unsolved = outcome {
                lane.stats.lookups = round - lane.start_round;
                lane.report_stream(outcome, &mut done);
                if !refill(lane, round, &mut done) {
                    // (The rest of the round waits for the next one.)
                    gone = Some(lane);
                    break;
                }
            }
        }
        if let Some(lane) = gone {
            n_active -= 1;
            // SAFETY: `lane` points into `lanes[..=n_active]` (one of the
            // active lanes before the decrement).
            unsafe {
                let base = lanes.as_mut_ptr();
                let index = lane.offset_from(base.cast_const()).cast_unsigned();
                // (The lanes after it were not visited in this round.)
                for unvisited in index + 1..=n_active {
                    (*base.add(unvisited)).start_round += 1;
                }
                std::ptr::swap(base.add(index), base.add(n_active));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `qtm_keep` drops the siblings that the distances between moves allow
    /// to drop, and `cost_of` is `move_cost`.
    #[test]
    #[expect(clippy::cast_possible_truncation, reason = "moves are below 18")]
    fn qtm_tables() {
        for mv in 0..18usize {
            // SAFETY: `mv < 18`.
            let cost = unsafe { cost_of::<true>(mv) };
            assert_eq!(cost, move_cost(true, mv as u8));
            for (value, remaining) in (0..16u8).flat_map(|v| (1..=26u8).map(move |r| (v, r))) {
                // A later sibling is pruned if the value, less the distance
                // between the two, is above the moves it leaves.
                let mut keep = ALL_MOVES;
                for sibling in mv + 1..mv - mv % 3 + 3 {
                    let distance = if sibling - mv == 2 { 2 } else { 1 };
                    let left = i32::from(remaining) - i32::from(move_cost(true, sibling as u8));
                    if i32::from(value) - distance > left {
                        keep &= !(1 << sibling);
                    }
                }
                // SAFETY: `mv < 18`.
                let table = unsafe { qtm_keep(mv, value, remaining) };
                assert_eq!(table & ALL_MOVES, keep, "{mv} {value} {remaining}");
            }
        }
    }

    /// `with_job_mean`: own statistics stay, missing ones become the mean of
    /// those seen, all do after a run on the inverse side, and moves outside
    /// `children` have none.
    #[test]
    fn job_mean_fills_the_missing_statistics() {
        let mut stats = [0.0; 18];
        (stats[0], stats[3], stats[5]) = (100.0, 300.0, 200.0);
        let children = 0b11_1111;
        let filled = with_job_mean(&stats, 600.0, children, false);
        assert_eq!(filled[..6], [100.0, 200.0, 200.0, 300.0, 200.0, 200.0]);
        assert_eq!(filled[6..], [0.0; 12]);
        let filled = with_job_mean(&stats, 600.0, children, true);
        assert_eq!(filled[..6], [200.0; 6]);
        assert_eq!(filled[6..], [0.0; 12]);
        // Nothing seen: no statistic (`quantize18` gives `UNSEEN_CODE`).
        assert_eq!(with_job_mean(&[0.0; 18], 0.0, children, true), [0.0; 18]);
    }

    /// Drive the stream mode's runs (`start_iteration`'s parts, `setup_run`,
    /// `finish_run`) over random full-length jobs with simulated outcomes
    /// for a whole iteration and then split ones, and check the coverage:
    /// every child of every feasible job root runs exactly once per
    /// iteration (or is left out: a half turn by a tight root, an X' child
    /// with its X sibling's value pruning it), roots branch on the normal
    /// side (in QTM where `make_node` would; else all of a job's children
    /// run at once), and an X' child runs with its X sibling or with X's
    /// other-side value known.
    #[test]
    fn split_runs_cover_each_child_once() {
        // HTM: bounds and values at most 13 (base 10), targets 17, 18, 19.
        drive_split_runs::<false>(11, 17, 13);
        // QTM: bounds and values at most 14 (base 11), targets 19, 21, 23,
        // jobs of costs 4 to 8: some infeasible or tight, and root children
        // pruned in the first split iteration.
        drive_split_runs::<true>(12, 19, 14);
    }

    #[expect(clippy::cast_possible_truncation, reason = "random numbers")]
    #[expect(clippy::too_many_lines, reason = "one simulated search")]
    fn drive_split_runs<const QTM: bool>(seed: u64, first_target: u8, max_value: u8) {
        let mut rng = crate::cubie::Rng(seed);
        for trial in 0..40 {
            let mut lane = Lane::<QTM>::new();
            let n_jobs = [1usize, 7, 300, 2000][trial % 4];
            lane.jobs = (0..n_jobs)
                .map(|_| {
                    let mut moves = [0u8; 4];
                    let mut allowed = ALL_MOVES;
                    for mv in &mut moves {
                        let candidates: Vec<u32> =
                            (0..18).filter(|&m| allowed >> m & 1 != 0).collect();
                        let m = candidates[rng.next_u64() as usize % candidates.len()];
                        *mv = m as u8;
                        allowed = ALLOWED_AFTER[(m / 3) as usize];
                    }
                    let cost = moves.iter().map(|&m| move_cost(QTM, m)).sum();
                    // some bounds the largest value (tight or infeasible
                    // in a first iteration)
                    let bound = |bits: u64| {
                        if bits.is_multiple_of(3) {
                            max_value
                        } else {
                            (bits % u64::from(max_value)) as u8
                        }
                    };
                    Job {
                        moves,
                        len: 4,
                        cost,
                        normal_bound: bound(rng.next_u64()),
                        inverse_bound: bound(rng.next_u64()),
                        stat: 0.0,
                    }
                })
                .collect();
            lane.target = first_target;
            lane.run_state.full = true;
            for iter in 0..3 {
                if iter == 0 {
                    lane.run_state.child_orders.clear();
                    lane.run_state.child_orders.resize(n_jobs, NO_CHILD_ORDER);
                    lane.run_state.part = 0;
                    lane.job_pos = 0;
                } else {
                    lane.build_first();
                    lane.run_state.part = 1;
                }
                let remaining = |job: &Job| lane.target - if QTM { job.cost } else { job.len };
                let remaining_of: Vec<u8> = lane.jobs.iter().map(remaining).collect();
                let mut ran = vec![0u32; n_jobs];
                let mut covered = vec![0u32; n_jobs];
                let mut runs = vec![0usize; n_jobs];
                while lane.setup_run() {
                    let job = lane.run_state.current_job;
                    let root = lane.stack[0];
                    let job_entry = lane.jobs[job];
                    let remaining_depth = remaining_of[job];
                    assert_eq!(root.remaining_depth, remaining_depth);
                    let feasible =
                        job_entry.normal_bound.max(job_entry.inverse_bound) <= remaining_depth;
                    assert!(feasible, "infeasible job run");
                    assert_eq!(root.todo & ran[job], 0, "child run twice");
                    let (normal_moves, inverse_moves) =
                        root_moves::<QTM>(&job_entry, moves_after(&job_entry), remaining_depth);
                    let normal = normal_root::<QTM>(normal_moves, inverse_moves, remaining_depth);
                    assert_eq!(root.normal, normal, "side");
                    let other_bound = if normal {
                        job_entry.inverse_bound
                    } else {
                        job_entry.normal_bound
                    };
                    if tight::<QTM>(other_bound, remaining_depth) {
                        assert_eq!(root.todo & !QUARTER_TURNS, 0, "half turn of a tight root");
                    }
                    if iter > 0 && !normal {
                        // (QTM, inverse side: all of the job's children at once)
                        assert!(QTM);
                        let children = lane.run_state.current_children & lane.side_moves(job);
                        assert_eq!(children, lane.side_moves(job), "inverse root's children");
                        assert_eq!(covered[job], 0, "inverse root run twice");
                        covered[job] = children;
                    } else if iter > 0 {
                        let children = lane.run_state.current_children & lane.side_moves(job);
                        assert_eq!(root.todo & !children, 0, "child not of the run");
                        assert_eq!(children & covered[job], 0, "child counted twice");
                        for face in 0..6 {
                            let (x, x_prime) = (1 << (3 * face), 4 << (3 * face));
                            if root.todo & x_prime != 0 && root.todo & x == 0 {
                                assert_ne!(root.twins()[face], 0xFF, "X' without X or its value");
                            }
                            if children & x_prime & !root.todo != 0 {
                                // (left out: X ran before without a value)
                                assert_ne!(covered[job] & x, 0, "X' left out");
                                assert_eq!(root.twins()[face], 0xFF, "X' left out");
                            }
                        }
                        covered[job] |= children;
                    }
                    ran[job] |= root.todo;
                    runs[job] += 1;
                    // simulated outcome: statistics and X values
                    for m in 0..18 {
                        if root.todo >> m & 1 != 0 {
                            let random = rng.next_u64();
                            lane.child_stats[m] = if random.is_multiple_of(4) {
                                0.0
                            } else {
                                STAT_TERMS[(random % 40) as usize] * f32::from((random >> 8) as u8)
                            };
                            // (An X value is only recorded if X passed: a
                            // value can prune X with at most `max_value`
                            // moves left at the root.)
                            let pruned =
                                remaining_depth <= max_value && (random >> 24).is_multiple_of(4);
                            if m.is_multiple_of(3) && !pruned {
                                lane.stack[0].other_bounds[m + 2] =
                                    (random >> 16) as u8 % remaining_depth;
                            }
                        }
                    }
                    lane.finish_run();
                    if lane.run_state.part == 0 {
                        lane.job_pos += 1;
                    }
                }
                assert!(lane.iteration_covered());
                for job in 0..n_jobs {
                    let feasible = lane.jobs[job].normal_bound <= remaining_of[job]
                        && lane.jobs[job].inverse_bound <= remaining_of[job];
                    if iter == 0 {
                        assert_eq!(runs[job], usize::from(feasible));
                    } else if feasible {
                        assert_eq!(covered[job], lane.side_moves(job), "children not run");
                    } else {
                        assert_eq!(runs[job], 0, "infeasible job run");
                    }
                }
                lane.target += target_step(QTM);
            }
        }
    }

    /// `quantize18`: the children in the mask without a statistic get
    /// `UNSEEN_CODE`, the others keep `quantize` (0 stays 0), and every nonzero
    /// code of a move on faces 1, 3 and 5 gets one step more.
    #[test]
    fn quantize18_codes_unseen_children() {
        let mut stats = [0f32; 18];
        stats[0] = STAT_TERMS[12] * 2.0;
        stats[4] = STAT_TERMS[13] + STAT_TERMS[11];
        stats[9] = STAT_TERMS[10];
        stats[17] = STAT_TERMS[12];
        // (all faces but face 2: moves 16 and 17 included)
        let children = ALLOWED_AFTER[2];
        let codes = quantize18(&stats, children);
        for mv in 0..18 {
            let face_step = u8::from((mv / 3) % 2 == 1);
            let want = if stats[mv] > 0.0 {
                quantize(stats[mv]) + face_step
            } else if children >> mv & 1 != 0 {
                UNSEEN_CODE + face_step
            } else {
                0
            };
            assert_eq!(codes[mv], want, "move {mv}");
        }
        assert!(codes[0] > 0 && codes[16] == UNSEEN_CODE + 1 && codes[7] == 0);
    }

    /// The jobs that `extend_jobs` makes have the bounds of their cubes, also
    /// where a lookup is shared, with and without a symmetric start.
    #[test]
    fn extended_jobs_have_their_bounds() {
        let corners = crate::tables::Cocsep::truncated(4);
        let table = crate::tables::H48Table::zeroed(0, 2);
        let solver = Solver::new(&corners, &table);
        let bound = |cube| {
            let (index, corner_bound) = solver.index(cube);
            solver.value(index, corner_bound)
        };
        let random = CubieCube::random(&mut crate::cubie::Rng(41));
        let turned = CubieCube::SOLVED.apply_moves(&[Move::U as u8]).unwrap();
        for (state, symmetric) in [(random, false), (turned, true)] {
            let mut lane = Lane::<false>::new();
            lane.root = Cube::from_cubie(&state);
            lane.root_inverse = lane.root.inverse();
            lane.run_state.sym_filter = SymFilter::new(lane.root, lane.root_inverse);
            assert_eq!(lane.run_state.sym_filter.is_active(), symmetric);
            lane.jobs = vec![Job {
                moves: [0; 4],
                len: 0,
                cost: 0,
                normal_bound: 0,
                inverse_bound: bound(lane.root_inverse),
                stat: 0.0,
            }];
            for len in 1..=2 {
                lane.extend_jobs(&solver);
                assert!(symmetric || lane.jobs.len() == [18, 243][len - 1]);
                for job in &lane.jobs {
                    assert_eq!(usize::from(job.len), len);
                    let (cube, inverse) = lane.job_cubes(job);
                    assert_eq!(job.normal_bound, bound(cube), "{:?}", job.moves);
                    assert_eq!(job.inverse_bound, bound(inverse), "{:?}", job.moves);
                }
            }
        }
    }

    #[test]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "random numbers"
    )]
    fn sort_jobs_matches_stable_sort() {
        let mut rng = crate::cubie::Rng(7);
        for n in [1usize, 2, 17, 1000, 5000] {
            let jobs: Vec<Job> = (0..n)
                .map(|i| {
                    let r = rng.next_u64();
                    // many ties (few distinct stats) and a wide exponent range
                    let stat = match r % 4 {
                        0 => 0.0,
                        1 => STAT_TERMS[(r >> 8) as usize % 64],
                        _ => STAT_TERMS[(r >> 8) as usize % 64] * ((r >> 20) % 3) as f32,
                    };
                    Job {
                        moves: [(r >> 32) as u8 % 18, 0, 0, (i % 251) as u8],
                        len: 1,
                        cost: 1,
                        normal_bound: (i / 251) as u8,
                        inverse_bound: 0,
                        stat,
                    }
                })
                .collect();
            let mut want = jobs.clone();
            want.sort_by_key(|job| std::cmp::Reverse(job_key(job, job.stat)));
            let mut got = jobs.clone();
            sort_jobs(&mut got, &mut Vec::new());
            let id = |j: &Job| (j.moves, j.normal_bound, j.stat.to_bits());
            assert!(got.iter().map(id).eq(want.iter().map(id)), "n = {n}");
        }
    }
}
