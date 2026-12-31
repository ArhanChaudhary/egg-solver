//! Lower bounds on the number of moves of a set of generators to solve a
//! cube, by a coordinate of the cube.
//!
//! The coordinate is that of the H48 tables (`coord`), but with the symmetries
//! that the set has (`corners`) rather than all 48: the orientations of the
//! corners and the places of a tetrad of them (`cocsep`), the places of the
//! E-slice edges, and the flips of some edges, in larger tables also the
//! places of the S-slice edges (`Shape`). An entry is the least number of moves
//! among the cubes with its coordinate.
//!
//! If the moves turn the whole cube (`GeneratorSet::grips`), a cube is looked
//! up as it is seen from the grip that it is held in: so one table serves for
//! all of them.
//!
//! A search also asks for the inverses of cubes, which are solved by the
//! inverses of the moves. If those are not moves themselves, nor a symmetry
//! takes them to the moves (as in CW with all faces), the table has a second
//! half for them.
//!
//! Entries are 2-bit codes, 512 slots a row, as in the H48 tables: 0 for at
//! most `base` moves, 1 and 2 for one and two more, 3 for all above. The first
//! two slots of each 64, which no coordinate has, hold a minimum for those of
//! code 0.

use super::corners::{count_classes, Corners};
use super::order::{GripIndex, Side, State, START};
use super::set::GeneratorSet;
use crate::coord::{edge_parts_sym, N_MSPLIT, N_SLOTS};
use crate::gen::progress;
use crate::parallel::{on_threads, WorkerPanicked};
use crate::simd::Cube;
use crate::tables::{Memory, TableError};
use hashbrown::HashSet;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

/// The largest `k`: all parts of the coordinate.
pub const MAX_K: u32 = 17;
/// The largest `base`.
pub const MAX_BASE: u8 = 200;
const ROW_BYTES: usize = N_SLOTS / 4;

/// The edges' parts of the coordinate in a table of some `k`: each `k` has
/// about twice as many rows as the one before.
#[derive(Clone, Copy)]
struct Shape {
    /// The values of the places of the S-slice edges, or 1 without them.
    splits: u64,
    /// The edges whose flips count.
    flips: u32,
}

impl Shape {
    /// All flips (the last edge's follows from the others).
    const ALL_FLIPS: u32 = 11;

    fn new(k: u32) -> Shape {
        if k <= Shape::ALL_FLIPS {
            Shape {
                splits: 1,
                flips: k,
            }
        } else {
            // (The 70 places are worth about six flips.)
            Shape {
                splits: N_MSPLIT as u64,
                flips: k - 6,
            }
        }
    }

    /// The rows of a class of corners.
    fn rows(self) -> u64 {
        self.splits << self.flips
    }

    /// The entry of a cube with corners of class `class`, seen through `sym`.
    #[inline(always)]
    fn index(self, cube: Cube, class: u64, sym: usize) -> u64 {
        let (split, flips, eslot) = edge_parts_sym(cube, sym).unwrap_or_default();
        let split = if self.splits == 1 { 0 } else { split };
        let row = (class * self.splits + split) << self.flips;
        (row | flips >> (Shape::ALL_FLIPS - self.flips)) << 9 | eslot
    }
}

/// See the module docs.
pub struct Table {
    set: GeneratorSet,
    /// The moves on both sides of a search.
    pub(super) sides: [Side; 2],
    memory: Memory,
    k: u32,
    base: u8,
    shape: Shape,
    corners: Corners,
    /// The class that the second side's classes begin at.
    second_half: u64,
}

/// The size in bytes of a table of `set`.
#[must_use]
pub fn table_bytes(set: &GeneratorSet, k: u32) -> u64 {
    rows(set, k) * ROW_BYTES as u64
}

fn rows(set: &GeneratorSet, k: u32) -> u64 {
    let symmetries = set.symmetries();
    let halves = if symmetries.undoing.is_some() { 1 } else { 2 };
    halves * count_classes(&symmetries.same) as u64 * Shape::new(k).rows()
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
        self.corners.max_depth().max(self.base + 3)
    }

    /// The entry of the cube of side `side` of a search, held in `grip`, and
    /// its bound by the corners alone.
    #[inline(always)]
    pub(crate) fn index(&self, cube: Cube, side: usize, grip: GripIndex) -> (u64, u8) {
        let corners = self.corners.entry(cube, side, grip);
        let class = u64::from(corners.class()) + side as u64 * self.second_half;
        (
            self.shape.index(cube, class, corners.sym()),
            corners.depth(),
        )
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
        self.value(self.index(cube, side, grip))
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
            for half in 0..table.corners.halves {
                let pass = Pass {
                    words,
                    table: &table,
                    half,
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
        let [first, second] = &sides;
        let corners = Corners::new(set, [&first.moved, &second.moved]);
        let second_half = (corners.halves - 1) * corners.classes.count();
        Table {
            memory,
            k,
            base,
            shape: Shape::new(k),
            corners,
            second_half: second_half as u64,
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

/// One pass of the generation: mark the entries of all products of `depth`
/// moves that are not marked yet.
struct Pass<'p> {
    words: &'p [AtomicU64],
    table: &'p Table,
    half: usize,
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
    /// What the moves do.
    #[inline(always)]
    fn side(&self) -> &Side {
        &self.table.sides[1 - self.half]
    }

    fn run(&self, threads: usize) -> Result<(), WorkerPanicked> {
        let mut tasks = vec![((Cube::solved(), 0), START)];
        let mut left = self.depth;
        while left > 1 && tasks.len() < TASKS {
            let longer = tasks.iter().flat_map(|&(held, state)| {
                let follow = self.side().order.after(state).iter();
                follow.map(move |&(mv, state)| (self.side().moved.turn(held, mv), state))
            });
            tasks = self.one_of_each(longer.collect());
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

    /// Of products of as many moves, in the order of their paths, the first
    /// one of those that a symmetry of the set takes to one another.
    ///
    /// All of them are products of the first ones with more moves, up to
    /// symmetry: of the shortest paths to a cube and to those that it is seen
    /// as, the first one of all begins with the first of such products, and has
    /// nothing in it that the order forbids.
    fn one_of_each(
        &self,
        products: Vec<((Cube, GripIndex), State)>,
    ) -> Vec<((Cube, GripIndex), State)> {
        let (set, same) = (&self.table.set, &self.table.corners.same);
        if same.len() == 1 {
            return products;
        }
        let mut seen = HashSet::new();
        let is_first = |&((cube, grip), _): &((Cube, GripIndex), State)| {
            let held = set.grips()[usize::from(grip)].inverse().symmetry();
            let cube = cube.transform(held.into());
            let images = same
                .iter()
                .map(|&sym| cube.transform(sym.into()).to_bytes());
            images.min().is_none_or(|least| seen.insert(least))
        };
        products.into_iter().filter(is_first).collect()
    }

    /// Mark the products of a cube and `left` more moves.
    fn walk(&self, held: (Cube, GripIndex), state: State, left: u8, marks: &mut Marks) {
        if left == 0 {
            self.ask(held, marks);
            return;
        }
        for &(mv, state) in self.side().order.after(state) {
            let held = self.side().moved.turn(held, mv);
            if left == 1 {
                self.ask(held, marks);
            } else {
                self.walk(held, state, left - 1, marks);
            }
        }
    }

    /// Ask for the entry of a cube, and for those that the cubes that it is
    /// seen as through a symmetry of the set have instead.
    #[inline(always)]
    fn ask(&self, (cube, grip): (Cube, GripIndex), marks: &mut Marks) {
        let Table {
            corners,
            shape,
            second_half,
            ..
        } = self.table;
        let entry = corners.entry(cube, self.half, grip);
        let class = u64::from(entry.class()) + self.half as u64 * second_half;
        self.prefetch(shape.index(cube, class, entry.sym()), marks);
        for sym in corners.others(entry) {
            self.prefetch(shape.index(cube, class, sym.into()), marks);
        }
    }

    /// Prefetch an entry, and mark one prefetched before.
    #[inline(always)]
    fn prefetch(&self, index: u64, marks: &mut Marks) {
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
        let code = u64::from(self.depth.saturating_sub(self.table.base));
        self.words[word].fetch_and(!((3 ^ code) << shift), Relaxed);
        let first = &self.words[word & !1];
        if code == 0 && first.load(Relaxed) & 15 == 15 {
            let minimum = self.depth.saturating_sub(minimum_offset(self.table.base));
            first.fetch_and(!(15 ^ u64::from(minimum)), Relaxed);
        }
    }
}

/// The base for a table of `set` with `k`: with the last pass, the moves
/// reach as many positions as the table has entries (up to symmetry), if that
/// does not take far more time than writing them all.
#[must_use]
#[expect(clippy::cast_precision_loss, reason = "an estimate")]
pub fn best_base(set: &GeneratorSet, k: u32) -> u8 {
    let symmetries = set.symmetries();
    let halves = if symmetries.undoing.is_some() { 1 } else { 2 };
    let positions = rows(set, k) / halves * 495 * symmetries.same.len() as u64;
    let entries = positions as f64;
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
    use crate::coord::{h11_key, reduce_key};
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
            ("U, D, R, L, F, B", Metric::Htm, 3, 2),
            ("U, D, R, L, F, B", Metric::Cw, 2, 4),
            ("U, R, F", Metric::Cw, 1, 6),
            ("U R', F2", Metric::Cw, 0, 9),
            ("r, U, R", Metric::Htm, 0, 2),
        ] {
            let set = GeneratorSet::parse(text, metric).unwrap();
            let table = Table::generate(&set, k, base, 3, |_| {}).unwrap();
            // (What solves the cubes of a half, undone.)
            let effects: Vec<Effect> = set.moves().iter().map(|mv| set.effect(mv)).collect();
            let moves = [effects.iter().map(Effect::inverse).collect(), effects];
            for (half, moves) in moves.iter().enumerate().take(table.corners.halves) {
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
                        least.entry(table.index(cube, half, 0).0).or_insert(depth);
                        assert!(table.bound(cube, half, 0) <= depth);
                    }
                }
                let halves = table.corners.halves;
                let slots = usize::try_from(rows(&set, k)).unwrap() / halves * N_SLOTS;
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

    /// Moves that are said to lead to the same entry on the other side do.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn entries_in_common() {
        let mut rng = Rng(9);
        for (text, metric, own, others) in [
            ("U, D, R, L, F, B", Metric::Htm, 6, 6),
            ("U, D, R, L, F, B", Metric::Qtm, 0, 6),
            ("U, D, R, L, F, B", Metric::Cw, 0, 6),
            ("U, D, U D, U D', U D2, U2 D, R2", Metric::Htm, 4, 3),
            ("U, R, F", Metric::Htm, 3, 3),
            ("U L, F R B", Metric::Qtm, 0, 4),
        ] {
            let set = GeneratorSet::parse(text, metric).unwrap();
            let table = Table::generate(&set, 1, 1, 1, |_| {}).unwrap();
            for (side, moves) in table.sides.iter().enumerate() {
                let numbers: HashSet<u16> = moves.entries.iter().copied().collect();
                let n_own = moves.entries.iter().filter(|n| **n == Side::OWN).count();
                let has_own = usize::from(n_own > 0);
                assert_eq!((n_own, numbers.len() - has_own), (own, others), "{text}");
                for _ in 0..50 {
                    let cube = Cube::from_cubie(&CubieCube::random(&mut rng));
                    let entry = |cube| table.index(cube, 1 - side, 0);
                    let mut known = HashMap::from([(Side::OWN, entry(cube))]);
                    for (number, other) in moves.entries.iter().zip(&moves.other) {
                        let entry = entry(other.compose(cube));
                        assert_eq!(*known.entry(*number).or_insert(entry), entry, "{text}");
                    }
                }
            }
        }
    }

    /// The entries of cubes are those of the H48 tables, with all edges' parts
    /// or without the places of the S-slice.
    #[test]
    fn entries_of_cubes() {
        let mut rng = Rng(21);
        for _ in 0..200 {
            let cube = Cube::from_cubie(&CubieCube::random(&mut rng));
            let (sym, class) = (rng.below_usize(48), rng.below_usize(1000));
            let key = h11_key(class, cube.transform_edges(sym));
            for k in 0..=MAX_K {
                let shape = Shape::new(k);
                let expected = if shape.splits > 1 {
                    reduce_key(key, shape.flips)
                } else {
                    let without_split = (class as u64) << 20 | key & 0xF_FFFF;
                    reduce_key(without_split, shape.flips)
                };
                assert_eq!(shape.index(cube, class as u64, sym), expected);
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
