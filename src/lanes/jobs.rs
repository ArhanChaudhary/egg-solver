//! Jobs: the move prefixes that an iteration's search is cut into, their
//! extension by a move and their order.

use crate::cubie::Move;
use crate::metric::move_cost;
use crate::simd::{Cube, HOT_TABLES};
use crate::solver::{Solver, ALL_MOVES};
use crate::symstart::SymFilter;

/// Job length at which jobs stop being extended (`Solver::job_len`).
pub(super) const MAX_JOB_LEN: usize = 4;

/// A move prefix searched as a unit (see `solver::Job`); the cubes are
/// recomputed from the lane's root when the job runs (`job_cubes`), which
/// keeps a job at 12 bytes.
#[derive(Clone, Copy)]
pub(super) struct Job {
    pub(super) moves: [u8; 4],
    pub(super) len: u8,
    /// The moves' length in the search's metric (`len` in HTM).
    pub(super) cost: u8,
    pub(super) normal_bound: u8,
    pub(super) inverse_bound: u8,
    pub(super) stat: f32,
}

impl Job {
    /// The job of no moves: a cube's whole search, with the bounds of the
    /// cube and its inverse.
    pub(super) const fn root(normal_bound: u8, inverse_bound: u8) -> Job {
        Job {
            moves: [0; 4],
            len: 0,
            cost: 0,
            normal_bound,
            inverse_bound,
            stat: 0.0,
        }
    }
}

/// A lookup of `extend_jobs`: the table entry, and which bytes of the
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
    // (Branchless: the face parity is unpredictable. The last move's index
    // is masked to the array, which leaves the 1 to 4 moves of a weighed job
    // as they are: no bounds check per job of a sort.)
    [47525.0, 58206.0][((job.moves[(job.len as usize).wrapping_sub(1) & 3] / 3) % 2) as usize]
}

/// The order of a job of statistic `stat` (instead of `job.stat`) in an
/// iteration: jobs run by decreasing `stat * job_weight`, so by increasing
/// `!job_key`. The bits of a non-negative float order like its value. The low
/// `KEY_DROPPED` ones are all set, which leaves two digits to a radix sort:
/// values within 1/4096 of each other can tie (the order is a heuristic).
#[inline(always)]
pub(super) fn job_key(job: &Job, stat: f32) -> u32 {
    (stat * job_weight(job)).to_bits() | ((1 << KEY_DROPPED) - 1)
}

const KEY_DROPPED: u32 = 11;

/// A sort key holds the index of its job in the low `KEY_SHIFT` bits, and
/// `!job_key` above them.
pub(super) const KEY_SHIFT: u32 = 31;

/// The job of a sort key.
#[inline(always)]
pub(super) fn key_index(key: u64) -> usize {
    (key & ((1 << KEY_SHIFT) - 1)) as usize
}

/// Sort jobs by decreasing `job_key`, stably. (`out`: scratch.)
pub(super) fn sort_jobs(jobs: &mut Vec<Job>, out: &mut Vec<Job>) {
    let mut keys: Vec<u64> = jobs
        .iter()
        .enumerate()
        .map(|(i, job)| u64::from(!job_key(job, job.stat)) << KEY_SHIFT | i as u64)
        .collect();
    let mut scratch = vec![0; keys.len()];
    // SAFETY: a key per job, with its index.
    unsafe { sort_by_keys(jobs, out, &mut keys, &mut scratch) };
}

/// Sort `jobs` by `keys`, which are in the order of their job indices: a
/// radix sort of the keys by the two digits above the bits that `job_key`
/// drops, then a gather into `out`, which is swapped with `jobs`. (Much
/// cheaper than a comparison sort of the ~43K jobs.)
///
/// # Safety
/// The keys' job indices are below `jobs.len()`.
pub(super) unsafe fn sort_by_keys(
    jobs: &mut Vec<Job>,
    out: &mut Vec<Job>,
    keys: &mut Vec<u64>,
    scratch: &mut Vec<u64>,
) {
    const DIGIT: u32 = 11;
    let n = keys.len();
    scratch.resize(n, 0);
    for shift in [KEY_SHIFT + KEY_DROPPED, KEY_SHIFT + KEY_DROPPED + DIGIT] {
        let digit = |key: u64| (key >> shift & ((1 << DIGIT) - 1)) as usize;
        let mut counts = [0u32; 1 << DIGIT];
        for &key in &*keys {
            counts[digit(key)] += 1;
        }
        if counts.iter().any(|&count| count as usize == n) {
            continue; // all keys share this digit
        }
        let mut sum = 0;
        for count in &mut counts {
            (*count, sum) = (sum, sum + *count);
        }
        for &key in &*keys {
            let position = &mut counts[digit(key)];
            // SAFETY: the counts are of the keys' digits: each position is
            // below `n = scratch.len()`.
            unsafe { *scratch.get_unchecked_mut(*position as usize) = key };
            *position += 1;
        }
        std::mem::swap(keys, scratch);
    }
    out.clear();
    out.extend(keys.iter().map(|&key| {
        // SAFETY: the caller's contract.
        *unsafe { jobs.get_unchecked(key_index(key)) }
    }));
    std::mem::swap(jobs, out);
}

/// The children of `jobs` (each job extended by one move, in move order),
/// with their bounds, in place of what `extended` holds. `cubes`: the cube of
/// the jobs and its inverse. Children that `filter` drops are left out.
pub(super) fn extend_jobs<const QTM: bool>(
    solver: &Solver,
    cubes: (Cube, Cube),
    filter: &SymFilter,
    jobs: &[Job],
    extended: &mut Vec<Job>,
) {
    // Bounds of the new jobs: lookups are prefetched and resolved LAG
    // lookups later (`pending` is a ring). Only X children need an
    // inverse lookup: X2 keeps the parent's inverse coset
    // (`inverse_bound` is inherited by the copy) and X' shares the X
    // sibling's (see `Node::other_bounds`).
    const LAG: usize = 48;
    const NORMAL: usize = std::mem::offset_of!(Job, normal_bound);
    const INVERSE: usize = std::mem::offset_of!(Job, inverse_bound);
    // Symmetric start (`symstart`): children equivalent to earlier ones
    // are left out. (Then an X' child's X sibling may be left out: every
    // child looks up its own inverse bound.)
    let filtered = filter.is_active();
    // From an X child to its X' sibling (faces are whole).
    let to_twin = if filtered { 0 } else { 2 * size_of::<Job>() };
    extended.clear();
    extended.reserve(jobs.len() * 15);
    let mut pending = [PendingBound::default(); 64];
    let (mut head, mut tail) = (0, 0);
    for job in jobs {
        let (cube, inverse) = job_cubes(cubes, job);
        let mut todo = moves_after(job);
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
            extended,
            |job| &job.moves[..usize::from(job.len)],
            |job| job_cubes(cubes, job).0,
        );
    }
}

/// The cube and inverse `cubes` after a job's moves.
#[inline(always)]
pub(super) fn job_cubes((mut cube, mut inverse): (Cube, Cube), job: &Job) -> (Cube, Cube) {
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

/// The moves allowed at a job's root by its last move.
#[inline(always)]
pub(super) fn moves_after(job: &Job) -> u32 {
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
