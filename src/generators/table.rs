//! Lower bounds on the number of moves of a set of generators to solve a
//! cube, by a coordinate of the cube.
//!
//! The coordinate is that of the H48 tables (`coord`) without the symmetries,
//! which a set of generators need not have, and without the split of the
//! middle slices: the orientations of the corners and the places of a tetrad
//! of them (`cocsep`), the places of the E-slice edges, and the flips of `k`
//! edges. An entry is the least number of moves among the cubes with its
//! coordinate.
//!
//! If the moves turn the whole cube (`GeneratorSet::grips`), a cube is looked
//! up as it is seen from the grip that it is held in: so one table serves for
//! all of them.
//!
//! A search also asks for the inverses of cubes, which are solved by the
//! inverses of the moves. If those are not moves themselves (CW), the table
//! has a second half for them.
//!
//! Entries are 2-bit codes, 512 slots a row, as in the H48 tables: 0 for at
//! most `base` moves, 1 and 2 for one and two more, 3 for all above. The first
//! two slots of each 64, which no coordinate has, hold a minimum for those of
//! code 0.

use super::order::{GripIndex, Moves, Side, State, START};
use super::set::GeneratorSet;
use crate::coord::{cocsep, edge_masks, ESLOT, N_COCSEP, N_SLOTS};
use crate::gen::progress;
use crate::parallel::{on_threads, WorkerPanicked};
use crate::simd::Cube;
use crate::tables::{Memory, TableError};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

/// The largest `k`: all flips (the last edge's follows from the others).
pub const MAX_K: u32 = 11;
/// The largest `base`.
pub const MAX_BASE: u8 = 200;
const ROW_BYTES: usize = N_SLOTS / 4;

/// See the module docs.
pub struct Table {
    set: GeneratorSet,
    /// The moves on both sides of a search.
    pub(super) sides: [Side; 2],
    memory: Memory,
    k: u32,
    base: u8,
    halves: usize,
    /// For each grip, the symmetry that shows a cube as it is seen from there.
    views: Vec<u8>,
    /// Bounds by `cocsep` alone (as seen from the first grip), for each half
    /// and grip.
    corners: Vec<u8>,
}

/// The size in bytes of a table of `set`.
#[must_use]
pub fn table_bytes(set: &GeneratorSet, k: u32) -> u64 {
    (halves(set) * N_COCSEP * ROW_BYTES) as u64 * (1 << k)
}

/// The halves of the tables of `set`.
fn halves(set: &GeneratorSet) -> usize {
    if set.is_symmetric() {
        1
    } else {
        2
    }
}

/// The table entry of `cube` in half `half`.
#[inline(always)]
fn index(cube: Cube, half: usize, k: u32) -> u64 {
    let class = cocsep(cube) + half * N_COCSEP;
    let (e_slice, _, flips) = edge_masks(cube);
    let row = (class as u64) << k | u64::from(flips >> (12 - k));
    row << 9 | u64::from(ESLOT[(e_slice & 0xFFF) as usize])
}

/// `GeneratorSet::grips` as symmetries (`Table::views`).
fn views(set: &GeneratorSet) -> Vec<u8> {
    let grips = set.grips().iter();
    grips.map(|grip| grip.inverse().symmetry()).collect()
}

/// `cube`, held in `grip`, as it is seen from there.
#[inline(always)]
fn seen(cube: Cube, grip: GripIndex, views: &[u8]) -> Cube {
    if views.len() == 1 {
        return cube;
    }
    cube.transform(views[usize::from(grip)].into())
}

/// What is taken off the minima of a table's groups, to fit 4 bits.
const fn minimum_offset(base: u8) -> u8 {
    base.saturating_sub(14)
}

impl Table {
    /// The set whose moves the bounds count.
    #[must_use]
    pub fn set(&self) -> &GeneratorSet {
        &self.set
    }

    #[must_use]
    pub fn k(&self) -> u32 {
        self.k
    }

    #[must_use]
    pub fn base(&self) -> u8 {
        self.base
    }

    #[must_use]
    pub fn memory(&self) -> &Memory {
        &self.memory
    }

    /// The largest bound.
    #[must_use]
    pub fn max_value(&self) -> u8 {
        let corners = self.corners.iter().copied().max().unwrap_or(0);
        corners.max(self.base + 3)
    }

    /// The entry of the cube of side `side` of a search, held in `grip`, and
    /// its bound by the corners alone. `TURNS`: whether there are several
    /// grips.
    #[inline(always)]
    pub(crate) fn index<const TURNS: bool>(
        &self,
        cube: Cube,
        side: usize,
        grip: GripIndex,
    ) -> (u64, u8) {
        let half = side & (self.halves - 1);
        if !TURNS {
            let corners = self.corners[cocsep(cube) + half * N_COCSEP];
            return (index(cube, half, self.k), corners);
        }
        let corners = half * self.views.len() + usize::from(grip);
        let corners = self.corners[cocsep(cube) + corners * N_COCSEP];
        (index(seen(cube, grip, &self.views), half, self.k), corners)
    }

    #[inline(always)]
    pub(crate) fn prefetch(&self, index: u64) {
        let byte = self
            .memory
            .ptr()
            .cast_const()
            .wrapping_add((index / 4) as usize);
        // SAFETY: an entry of the table.
        unsafe { crate::prefetch::read_once(byte) };
    }

    /// The bound of an entry (`index`).
    #[inline(always)]
    #[expect(clippy::cast_ptr_alignment, reason = "tables are page aligned")]
    pub(crate) fn value(&self, (index, corners): (u64, u8)) -> u8 {
        let word = (index / 32) as usize;
        debug_assert!(8 * word < self.memory.len());
        // SAFETY: an entry of the table, whose memory is only read once it is
        // made.
        let (codes, first) = unsafe {
            let words = self.memory.ptr().cast::<u64>().cast_const();
            (*words.add(word), *words.add(word & !1))
        };
        let code = (codes >> (2 * (index % 32)) & 3) as u8;
        let bound = match (code, (first & 15) as u8) {
            (0, 0) => 0,
            (0, minimum) => minimum + minimum_offset(self.base),
            _ => self.base + code,
        };
        bound.max(corners)
    }

    /// The bound of the cube of side `side`, held in `grip`.
    pub(crate) fn bound(&self, cube: Cube, side: usize, grip: GripIndex) -> u8 {
        self.value(self.index::<true>(cube, side, grip))
    }

    /// Make the table of `set` with `k` and `base` on `threads` threads.
    /// `done` is told the depth of each pass that ends (and
    /// `gen::progress::Reporter` how far each is).
    ///
    /// # Errors
    /// If `k` or `base` is too large or there is not enough memory.
    pub fn generate(
        set: &GeneratorSet,
        k: u32,
        base: u8,
        threads: usize,
        mut done: impl FnMut(u8),
    ) -> Result<Table, TableError> {
        if k > MAX_K || base > MAX_BASE {
            return Err(TableError::Generate(format!(
                "no table for k {k} and base {base}"
            )));
        }
        let bytes = usize::try_from(table_bytes(set, k)).map_err(|_| TableError::TooLarge(k))?;
        let table = Table::new(set, Memory::anonymous(bytes)?, k, base);
        // SAFETY: our own memory, written through this alone.
        let words = unsafe { table.memory.words() }?;
        fill(words, threads)?;
        // (The cubes that `n` moves solve are the inverses of what `n` moves
        // make, so products of what the moves do on the other side. Those that
        // are solved in another grip than the first look the same as these.)
        for depth in 0..=base + 2 {
            for half in 0..table.halves {
                let pass = Pass {
                    words,
                    side: &table.sides[1 - half],
                    views: &table.views,
                    half,
                    k,
                    base,
                    depth,
                };
                pass.run(threads)?;
            }
            done(depth);
        }
        Ok(table)
    }

    /// The table of `set` in `memory`.
    pub(super) fn new(set: &GeneratorSet, memory: Memory, k: u32, base: u8) -> Table {
        let sides = Side::both(set);
        let halves = halves(set);
        Table {
            memory,
            k,
            base,
            halves,
            views: views(set),
            corners: (0..halves)
                .flat_map(|half| corner_depths(&sides[1 - half].moved))
                .collect(),
            set: set.clone(),
            sides,
        }
    }
}

/// Set every code of `words` to 3, and every minimum to 15.
fn fill(words: &[AtomicU64], threads: usize) -> Result<(), WorkerPanicked> {
    let len = words.len().div_ceil(threads.max(1));
    on_threads(threads, |t| {
        for word in words.iter().skip(t * len).take(len) {
            word.store(u64::MAX, Relaxed);
        }
    })?;
    Ok(())
}

/// For each grip, the least number of moves to each `cocsep` coordinate from
/// solved in any grip. (0 for those that the moves do not reach.)
fn corner_depths(moves: &Moves) -> Vec<u8> {
    let coordinate = |(cube, grip): (Cube, GripIndex)| cocsep(cube) + usize::from(grip) * N_COCSEP;
    let mut depths = vec![u8::MAX; moves.n_grips() * N_COCSEP];
    let mut last: Vec<_> = moves
        .all_grips()
        .map(|grip| (Cube::solved(), grip))
        .collect();
    for solved in &last {
        depths[coordinate(*solved)] = 0;
    }
    // (Lengths beyond any target count as the last one.)
    let lengths = (1..u8::MAX - 1).chain(std::iter::repeat(u8::MAX - 1));
    for depth in lengths {
        let mut next = Vec::new();
        for held in &last {
            for mv in moves.all() {
                let held = moves.turn(*held, mv);
                let to = &mut depths[coordinate(held)];
                if *to == u8::MAX {
                    *to = depth;
                    next.push(held);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        last = next;
    }
    for depth in &mut depths {
        if *depth == u8::MAX {
            *depth = 0;
        }
    }
    depths
}

/// One pass of the generation: mark the entries of all products of `depth`
/// moves that are not marked yet.
struct Pass<'p> {
    words: &'p [AtomicU64],
    side: &'p Side,
    views: &'p [u8],
    half: usize,
    k: u32,
    base: u8,
    depth: u8,
}

/// Entries of a thread that are prefetched and not marked yet.
struct Marks {
    ring: [u64; Marks::LEN],
    next: usize,
}

impl Marks {
    const LEN: usize = 64;
    /// (A slot of a minimum: `mark` leaves it alone.)
    const NONE: u64 = 0;
}

/// Tasks of a pass, at least.
const TASKS: usize = 20_000;

impl Pass<'_> {
    fn run(&self, threads: usize) -> Result<(), WorkerPanicked> {
        let mut tasks = vec![((Cube::solved(), 0), START)];
        let mut left = self.depth;
        while left > 1 && tasks.len() < TASKS {
            let longer = tasks.iter().flat_map(|&(held, state)| {
                let follow = self.side.order.after(state).iter();
                follow.map(move |&(mv, state)| (self.side.moved.turn(held, mv), state))
            });
            tasks = longer.collect();
            left -= 1;
        }
        progress::start(format_args!("depth {}", self.depth), tasks.len() as u64);
        let next = AtomicUsize::new(0);
        on_threads(threads, |_| {
            let mut marks = Marks {
                ring: [Marks::NONE; Marks::LEN],
                next: 0,
            };
            while let Some(&(held, state)) = tasks.get(next.fetch_add(1, Relaxed)) {
                self.walk(held, state, left, &mut marks);
                progress::advance(1);
            }
            for index in marks.ring {
                self.mark(index);
            }
        })?;
        Ok(())
    }

    /// Mark the products of a cube and `left` more moves.
    fn walk(&self, held: (Cube, GripIndex), state: State, left: u8, marks: &mut Marks) {
        if left == 0 {
            self.ask(held, marks);
            return;
        }
        for &(mv, state) in self.side.order.after(state) {
            let held = self.side.moved.turn(held, mv);
            if left == 1 {
                self.ask(held, marks);
            } else {
                self.walk(held, state, left - 1, marks);
            }
        }
    }

    /// Prefetch the entry of a cube, and mark one prefetched before.
    #[inline(always)]
    fn ask(&self, (cube, grip): (Cube, GripIndex), marks: &mut Marks) {
        let index = index(seen(cube, grip, self.views), self.half, self.k);
        if let Some(word) = self.words.get((index / 32) as usize) {
            // SAFETY: a word of the table.
            unsafe { crate::prefetch::read_once(std::ptr::from_ref(word).cast::<u8>()) };
        }
        let slot = marks.next % Marks::LEN;
        self.mark(std::mem::replace(&mut marks.ring[slot], index));
        marks.next = slot + 1;
    }

    /// Give an entry this pass's depth if it has none yet. (Every mark of a
    /// pass writes the same.)
    #[inline(always)]
    fn mark(&self, index: u64) {
        let word = (index / 32) as usize;
        let shift = 2 * (index % 32);
        if index == Marks::NONE || self.words[word].load(Relaxed) >> shift & 3 != 3 {
            return;
        }
        let code = u64::from(self.depth.saturating_sub(self.base));
        self.words[word].fetch_and(!((3 ^ code) << shift), Relaxed);
        let first = &self.words[word & !1];
        if code == 0 && first.load(Relaxed) & 15 == 15 {
            let minimum = self.depth.saturating_sub(minimum_offset(self.base));
            first.fetch_and(!(15 ^ u64::from(minimum)), Relaxed);
        }
    }
}

/// The base for a table of `set` with `k`: with the last pass, the moves
/// reach as many positions as the table has entries, if that does not take
/// far more time than writing them all.
#[must_use]
pub fn best_base(set: &GeneratorSet, k: u32) -> u8 {
    let entries = f64::from(u32::try_from(N_COCSEP * 495).unwrap_or(u32::MAX)) * f64::from(1 << k);
    let order = &Side::both(set)[1].order;
    let mut paths = vec![0.0; order.n_states()];
    paths[usize::from(START)] = 1.0;
    let mut reached = 0.0;
    for depth in 1..100 {
        let mut next = vec![0.0; paths.len()];
        for (state, paths) in (0..).zip(&paths) {
            for &(_, state) in order.after(state) {
                next[usize::from(state)] += paths;
            }
        }
        paths = next;
        let last: f64 = paths.iter().sum();
        reached += last;
        if last > 20.0 * entries {
            return (depth - 1u8).saturating_sub(2);
        }
        if reached > 1.2 * entries {
            return depth.saturating_sub(2);
        }
    }
    98
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::{CubieCube, Rng};
    use crate::generators::effect::Effect;
    use crate::metric::Metric;
    use std::collections::{HashMap, HashSet};

    /// Every entry of small tables against the positions up to `base + 2`
    /// moves, found one by one.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn entries_are_minima() {
        for (text, metric, k, base) in [
            ("U L, F R B", Metric::Qtm, 0, 8),
            ("U L, F R B", Metric::Cw, 1, 15),
            ("U L, F R B", Metric::Htm, 0, 1),
            ("U, R, F D", Metric::Qtm, 2, 5),
            ("U, R", Metric::Cw, 0, 17),
            ("U2, F", Metric::Htm, 0, 12),
            ("U, R, M", Metric::Qtm, 1, 4),
            ("r, U", Metric::Cw, 0, 11),
            ("R, U, F, D, L, B, M, E, S", Metric::Htm, 1, 1),
        ] {
            let set = GeneratorSet::parse(text, metric).unwrap();
            let table = Table::generate(&set, k, base, 3, |_| {}).unwrap();
            // (What solves the cubes of a half, undone.)
            let effects: Vec<Effect> = set.moves().iter().map(|mv| set.effect(mv)).collect();
            let moves = [effects.iter().map(Effect::inverse).collect(), effects];
            for (half, moves) in moves.iter().enumerate().take(table.halves) {
                let mut least = HashMap::new();
                let mut known = HashSet::from([CubieCube::SOLVED]);
                let mut reached = vec![CubieCube::SOLVED];
                for depth in 0..=base + 2 {
                    if depth > 0 {
                        // (Cubes as they are held, without grips.)
                        let next = reached
                            .iter()
                            .flat_map(|cube| moves.iter().map(|mv| mv.on(cube)));
                        reached = next.filter(|cube| known.insert(*cube)).collect();
                    }
                    for cube in &reached {
                        let cube = Cube::from_cubie(cube);
                        least.entry(index(cube, half, k)).or_insert(depth);
                        assert!(table.bound(cube, half, 0) <= depth);
                    }
                }
                let slots = (N_COCSEP * N_SLOTS) << k;
                let first = half * slots;
                let words: &[AtomicU64] = unsafe { table.memory.words() }.unwrap();
                let mut minima = HashMap::new();
                for (&index, &depth) in &least {
                    let minimum = minima.entry(index / 64).or_insert(depth);
                    *minimum = depth.min(*minimum);
                }
                let mut marked = 0;
                for (i, word) in (0..).zip(&words[first / 32..(first + slots) / 32]) {
                    let word = word.load(Relaxed);
                    if word == u64::MAX {
                        continue;
                    }
                    for slot in 0..32 {
                        let index = (first as u64) + 32 * i + slot;
                        if index % 64 < 2 {
                            continue;
                        }
                        let code = word >> (2 * slot) & 3;
                        marked += usize::from(code < 3);
                        let Some(&depth) = least.get(&index) else {
                            assert_eq!(code, 3, "{text} {index}");
                            continue;
                        };
                        assert_eq!(code, u64::from(depth.saturating_sub(base)));
                        let value = table.value((index, 0));
                        if code > 0 {
                            assert_eq!(value, depth);
                        } else {
                            let minimum = minima[&(index / 64)];
                            let kept = if minimum <= minimum_offset(base) {
                                0
                            } else {
                                minimum
                            };
                            assert_eq!(value, kept, "{text}");
                        }
                    }
                }
                assert_eq!(marked, least.len(), "{text}");
            }
        }
    }

    /// The bounds by corners alone: at most the length of any solution, and
    /// one apart from neighbours at most.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn corner_bounds() {
        for (text, grips) in [("U L, F R B", 1), ("U L, r F", 4)] {
            let set = GeneratorSet::parse(text, Metric::Cw).unwrap();
            assert_eq!(set.grips().len(), grips);
            let sides = Side::both(&set);
            let mut rng = Rng(2);
            for half in 0..2 {
                let moves = &sides[1 - half].moved;
                let depths = corner_depths(moves);
                let depth = |(cube, grip): (Cube, GripIndex)| {
                    depths[cocsep(cube) + usize::from(grip) * N_COCSEP]
                };
                assert_eq!(depths.iter().filter(|depth| **depth < 1).count(), grips);
                for _ in 0..200 {
                    let mut held = (Cube::solved(), 0);
                    for length in 1..40u8 {
                        let next = moves.turn(held, rng.below_u8(2).into());
                        assert!(depth(next) <= depth(held) + 1);
                        assert!(depth(next) <= length);
                        held = next;
                    }
                }
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn bases_fit_the_size() {
        let base = |text, metric, k| best_base(&GeneratorSet::parse(text, metric).unwrap(), k);
        assert_eq!(base("U L, F R B", Metric::Qtm, 0), 15);
        assert_eq!(base("U L, F R B", Metric::Qtm, 6), 18);
        assert_eq!(base("U L, F R B", Metric::Cw, 0), 24);
        assert_eq!(base("U L, F R B", Metric::Htm, 0), 2);
    }
}
