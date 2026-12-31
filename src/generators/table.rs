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
//!
//! If the half turns of the slices are moves, tables from `Shape::DENSE_FROM`
//! on have the layout of the ATM tables (`dense`): the cubes that share an
//! entry are such moves apart, so that it says more of each.

use super::corners::{count_classes, Corners, Entry};
use super::order::{GripIndex, Side, State, START};
use super::set::GeneratorSet;
use crate::coord::{edge_key_sym, edge_masks, edge_parts_sym, ESLOT, N_MSPLIT, N_SLOTS};
use crate::cubie::Rng;
use crate::dense;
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
    /// The layout `dense`, which divides the edges' parts in its own way.
    dense: Option<dense::Shape>,
}

impl Shape {
    /// All flips (the last edge's follows from the others).
    const ALL_FLIPS: u32 = 11;

    /// The 70 places are worth about six flips: the `k` of a table with the
    /// places and no flips, which is the first one that can be `dense`.
    const DENSE_FROM: u32 = 6;

    /// `is_dense`: whether to use that layout, where there is one.
    fn new(k: u32, is_dense: bool) -> Shape {
        let flips = k.saturating_sub(Shape::DENSE_FROM);
        let is_dense = is_dense && k >= Shape::DENSE_FROM && flips <= dense::MAX_K;
        if k <= Shape::ALL_FLIPS && !is_dense {
            return Shape {
                splits: 1,
                flips: k,
                dense: None,
            };
        }
        Shape {
            splits: N_MSPLIT as u64,
            flips,
            dense: is_dense.then(|| dense::Shape::new(flips)),
        }
    }

    /// The shape of the tables of `set`.
    fn of(set: &GeneratorSet, k: u32) -> Shape {
        Shape::new(k, set.has_slice_half_turns())
    }

    /// The `u64` word of a table that has entry `index`.
    #[inline(always)]
    fn word_of<const PLAIN: bool>(&self, index: u64) -> usize {
        if !PLAIN && self.dense.is_some() {
            dense::word_of(index)
        } else {
            (index / 32) as usize
        }
    }

    /// The rows of a class of corners.
    fn rows(&self) -> u64 {
        self.splits << self.flips
    }

    /// The entry of a cube with corners of class `class`, seen through `sym`.
    /// `PLAIN`: see `Table::is_plain`.
    #[inline(always)]
    fn index<const PLAIN: bool>(&self, cube: Cube, class: u64, sym: usize) -> u64 {
        if PLAIN {
            let (e_slice, _, flips) = edge_masks(cube);
            let row = class << self.flips | u64::from(flips >> (12 - self.flips));
            return row << 9 | u64::from(ESLOT[(e_slice & 0xFFF) as usize]);
        }
        if let Some(dense) = &self.dense {
            #[expect(clippy::cast_possible_truncation, reason = "below 2^19")]
            return dense.index(cube, sym, class as usize);
        }
        let (split, flips, eslot) = edge_parts_sym(cube, sym).unwrap_or_default();
        let split = if self.splits == 1 { 0 } else { split };
        let row = (class * self.splits + split) << self.flips;
        (row | flips >> (Shape::ALL_FLIPS - self.flips)) << 9 | eslot
    }
}

/// The coordinates of cubes in the tables of a set.
struct Coordinates {
    /// The moves on both sides of a search.
    sides: [Side; 2],
    shape: Shape,
    corners: Corners,
    /// The class that the second side's classes begin at.
    second_half: u64,
}

impl Coordinates {
    fn new(set: &GeneratorSet, k: u32) -> Coordinates {
        let sides = Side::both(set);
        let [first, second] = &sides;
        let corners = Corners::new(set, [&first.moved, &second.moved]);
        let second_half = (corners.halves - 1) * corners.classes.count();
        Coordinates {
            shape: Shape::of(set, k),
            corners,
            second_half: second_half as u64,
            sides,
        }
    }

    /// The coset that a product for half `half` of the table leads to, up to
    /// symmetry: all that a table could tell of it.
    fn coset(&self, half: usize, (cube, grip): (Cube, GripIndex)) -> (u32, u64) {
        let entry = self.corners.entry(cube, half, grip);
        let syms = self.corners.others(entry).map(usize::from);
        let edges = syms.chain([entry.sym()]);
        let edges = edges.filter_map(|sym| edge_key_sym(cube, sym)).min();
        (entry.class(), edges.unwrap_or(0))
    }
}

/// See the module docs.
pub struct Table {
    set: GeneratorSet,
    coordinates: Coordinates,
    memory: Memory,
    k: u32,
    base: u8,
}

/// The size in bytes of a table of `set`.
#[must_use]
pub fn table_bytes(set: &GeneratorSet, k: u32) -> u64 {
    rows(set, k) * ROW_BYTES as u64
}

fn rows(set: &GeneratorSet, k: u32) -> u64 {
    let symmetries = set.symmetries();
    let halves = if symmetries.undoing.is_some() { 1 } else { 2 };
    halves * count_classes(&symmetries.same) as u64 * Shape::of(set, k).rows()
}

/// What is taken off the minima of a table's groups, to fit 4 bits.
const fn minimum_offset(base: u8) -> u8 {
    base.saturating_sub(14)
}

impl Table {
    /// What the moves do on both sides of a search.
    pub(super) fn sides(&self) -> &[Side; 2] {
        &self.coordinates.sides
    }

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
        self.coordinates.corners.max_depth().max(self.base + 3)
    }

    /// Whether cubes are looked up as they are, by their corners and flips.
    pub(crate) fn is_plain(&self) -> bool {
        let Shape { splits, dense, .. } = &self.coordinates.shape;
        *splits == 1 && dense.is_none() && self.coordinates.corners.are_as_they_are()
    }

    /// The entry of the cube of side `side` of a search, held in `grip`, and
    /// its bound by the corners alone. `PLAIN`: `is_plain`, or false.
    #[inline(always)]
    pub(crate) fn index<const PLAIN: bool>(
        &self,
        cube: Cube,
        side: usize,
        grip: GripIndex,
    ) -> (u64, u8) {
        let Coordinates {
            shape,
            corners,
            second_half,
            ..
        } = &self.coordinates;
        let corners = corners.entry(cube, side, grip);
        let class = u64::from(corners.class()) + side as u64 * second_half;
        (
            shape.index::<PLAIN>(cube, class, corners.sym()),
            corners.depth(),
        )
    }

    #[inline(always)]
    pub(crate) fn prefetch<const PLAIN: bool>(&self, index: u64) {
        let byte = self
            .memory
            .ptr()
            .cast_const()
            .wrapping_add(8 * self.coordinates.shape.word_of::<PLAIN>(index));
        // SAFETY: an entry of the table.
        unsafe { crate::prefetch::read_once(byte) };
    }

    /// The bound of an entry (`index`).
    #[inline(always)]
    #[expect(clippy::cast_ptr_alignment, reason = "tables are page aligned")]
    pub(crate) fn value<const PLAIN: bool>(&self, (index, corners): (u64, u8)) -> u8 {
        if !PLAIN && self.coordinates.shape.dense.is_some() {
            // SAFETY: an entry of the table, whose memory is only read once it
            // is made.
            let (code, minimum) = unsafe { dense::code(self.memory.ptr().cast_const(), index) };
            let bound = match code {
                0 => minimum,
                _ => self.base + 1 + code,
            };
            return bound.max(corners);
        }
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
        self.value::<false>(self.index::<false>(cube, side, grip))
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
        let coordinates = &table.coordinates;
        let halves = 0..coordinates.corners.halves;
        let mut walks: Vec<Walk> = halves.map(|half| Walk::new(coordinates, half)).collect();
        for depth in 0..=base + 2 {
            for walk in &mut walks {
                walk.extend(depth);
                Pass {
                    words,
                    walk,
                    depth,
                    base,
                }
                .run(threads)?;
            }
            done(depth);
        }
        Ok(table)
    }

    /// The table of `set` in `memory`.
    pub(super) fn new(set: &GeneratorSet, memory: Memory, k: u32, base: u8) -> Table {
        Table {
            coordinates: Coordinates::new(set, k),
            set: set.clone(),
            memory,
            k,
            base,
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

/// A product of moves, and the state after them.
type Product = ((Cube, GripIndex), State);

/// The products of some number of moves that the others begin with, for a half
/// of the table: one of those that lead to the same entries.
///
/// Those are the ones that a symmetry of the set takes to the same coset, and
/// the first one in the order of the paths is kept. Nothing is missed: of the
/// shortest paths to an entry, the first one begins with the first of such
/// products, which take no fewer moves, and has nothing in it that the order
/// forbids.
struct Walk<'c> {
    coordinates: &'c Coordinates,
    half: usize,
    length: u8,
    products: Vec<Product>,
    /// All cosets that products of up to `length` moves lead to.
    seen: HashSet<(u32, u64)>,
}

impl<'c> Walk<'c> {
    /// The most products that are made longer one by one.
    const MOST: usize = 200_000;
    /// The most that are made of them at a time. (A set can have thousands of
    /// moves.)
    const MOST_LONGER: usize = 5_000_000;

    fn new(coordinates: &Coordinates, half: usize) -> Walk<'_> {
        let solved = (Cube::solved(), 0);
        let mut walk = Walk {
            coordinates,
            half,
            length: 0,
            products: vec![(solved, START)],
            seen: HashSet::new(),
        };
        walk.seen.insert(coordinates.coset(half, solved));
        walk
    }

    /// What the moves do.
    #[inline(always)]
    fn side(&self) -> &'c Side {
        &self.coordinates.sides[1 - self.half]
    }

    /// Make the products longer, up to `length` moves, if there are not too
    /// many of them.
    fn extend(&mut self, length: u8) {
        let Side { moved, order, .. } = self.side();
        while self.length < length && self.products.len() < Walk::MOST {
            let numbers = self
                .products
                .iter()
                .map(|&(_, state)| order.after(state).len());
            if numbers.sum::<usize>() > Walk::MOST_LONGER {
                break;
            }
            let mut longer = Vec::new();
            for &(held, state) in &self.products {
                for &(mv, state) in order.after(state) {
                    let held = moved.turn(held, mv);
                    if self.seen.insert(self.coordinates.coset(self.half, held)) {
                        longer.push((held, state));
                    }
                }
            }
            self.products = longer;
            self.length += 1;
        }
    }
}

/// One pass of the generation: mark the entries of all products of `depth`
/// moves that are not marked yet.
struct Pass<'p> {
    words: &'p [AtomicU64],
    walk: &'p Walk<'p>,
    depth: u8,
    base: u8,
}

/// Entries of a thread that are prefetched and not marked yet.
struct Marks {
    ring: [u64; Marks::LEN],
    next: usize,
}

impl Marks {
    const LEN: usize = 64;
    const NONE: u64 = u64::MAX;
}

impl Pass<'_> {
    fn run(&self, threads: usize) -> Result<(), WorkerPanicked> {
        let products = &self.walk.products;
        let left = self.depth - self.walk.length;
        progress::start(format_args!("depth {}", self.depth), products.len() as u64);
        let next = AtomicUsize::new(0);
        on_threads(threads, |_| {
            let mut marks = Marks {
                ring: [Marks::NONE; Marks::LEN],
                next: 0,
            };
            while let Some(&(held, state)) = products.get(next.fetch_add(1, Relaxed)) {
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
        let Side { moved, order, .. } = self.walk.side();
        for &(mv, state) in order.after(state) {
            let held = moved.turn(held, mv);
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
        let Coordinates {
            corners,
            shape,
            second_half,
            ..
        } = self.walk.coordinates;
        let half = self.walk.half;
        let entry = corners.entry(cube, half, grip);
        let class = u64::from(entry.class()) + half as u64 * second_half;
        self.prefetch(shape.index::<false>(cube, class, entry.sym()), marks);
        for sym in corners.others(entry) {
            self.prefetch(shape.index::<false>(cube, class, sym.into()), marks);
        }
    }

    /// Prefetch an entry, and mark one prefetched before.
    #[inline(always)]
    fn prefetch(&self, index: u64, marks: &mut Marks) {
        if let Some(word) = self
            .words
            .get(self.walk.coordinates.shape.word_of::<false>(index))
        {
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
        if index == Marks::NONE {
            return;
        }
        let shape = &self.walk.coordinates.shape;
        if shape.dense.is_some() {
            dense::mark(self.words, index, self.depth, self.base);
            return;
        }
        let word = (index / 32) as usize;
        let shift = 2 * (index % 32);
        if self.words[word].load(Relaxed) >> shift & 3 != 3 {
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

/// Which share of the entries of a half of the table have cubes that the moves
/// solve: by how many of some random ones have the same.
#[expect(clippy::cast_precision_loss, reason = "an estimate")]
fn share_reached(set: &GeneratorSet, coordinates: &Coordinates) -> f64 {
    const SAMPLE: usize = 1 << 18;
    /// Fewer pairs with the same entry say too little.
    const LEAST_PAIRS: u64 = 50;
    let solvable = set.solvable();
    if solvable.is_whole() {
        return 1.0;
    }
    let corners = &coordinates.corners;
    let mut rng = Rng(1);
    let mut cubes = Vec::with_capacity(SAMPLE);
    for _ in 0..SAMPLE {
        let cube = Cube::from_cubie(&solvable.random(&mut rng));
        cubes.push((cube, corners.entry(cube, 0, 0)));
    }
    let (mut share, mut change) = (1.0, 1.0);
    for flips in 0..=coordinates.shape.flips {
        let edges = Shape::new(flips, false);
        let entry = |&(cube, corners): &(Cube, Entry)| {
            edges.index::<false>(cube, corners.class().into(), corners.sym())
        };
        let mut entries: Vec<u64> = cubes.iter().map(entry).collect();
        entries.sort_unstable();
        let same = entries
            .chunk_by(|a, b| a == b)
            .map(|same| same.len() as u64);
        let pairs: u64 = same.map(|n| n * (n - 1) / 2).sum();
        if pairs < LEAST_PAIRS {
            share *= change;
            continue;
        }
        let all = (corners.classes.count() as u64 * edges.rows() * 495) as f64;
        let last = share;
        share = (SAMPLE as f64).powi(2) / 2.0 / pairs as f64 / all;
        // (A flip follows from what is known already, or it does not.)
        change = if share < 0.75 * last { 0.5 } else { 1.0 };
    }
    share.min(1.0)
}

/// The base for a table of `set` with `k`.
#[must_use]
pub fn best_base(set: &GeneratorSet, k: u32) -> u8 {
    base_within(set, k, f64::INFINITY)
}

/// The base for a table of `set` with `k` that is made in seconds: a search
/// takes about a third longer than with `best_base`.
#[must_use]
pub fn quick_base(set: &GeneratorSet, k: u32) -> u8 {
    base_within(set, k, 1e9)
}

/// The largest base for a table of `set` with `k` so that its number of moves
/// leads to no more than half of the entries, whose distances are then known by
/// the minima alone, and that generation reaches with no more than
/// `MOST_PER_ENTRY` products per entry in its last pass, and `most` in all.
#[expect(clippy::cast_precision_loss, reason = "an estimate")]
fn base_within(set: &GeneratorSet, k: u32, most: f64) -> u8 {
    const MOST_PER_ENTRY: f64 = 20.0;
    let coordinates = Coordinates::new(set, k);
    // (The first two slots of each 64 have no coordinate.)
    let entries = (rows(set, k) / coordinates.corners.halves as u64 * 495) as f64;
    let entries = entries * share_reached(set, &coordinates);
    let most = (MOST_PER_ENTRY * entries).min(most / coordinates.corners.halves as f64);
    let mut walk = Walk::new(&coordinates, 0);
    let order = &walk.side().order;
    // Of the products of the last length, those in each state.
    let mut states = Vec::new();
    // The products of up to the last length, that before it and so on.
    let mut reached = [0.0; 3];
    for length in 1..=MAX_BASE + 2 {
        walk.extend(length);
        if walk.length == length {
            states = vec![0.0; order.n_states()];
            for &(_, state) in &walk.products {
                states[usize::from(state)] += 1.0;
            }
        } else {
            let mut next = vec![0.0; states.len()];
            for (state, products) in (0..).zip(&states) {
                for &(_, state) in order.after(state) {
                    next[usize::from(state)] += products;
                }
            }
            states = next;
        }
        let last: f64 = states.iter().sum();
        reached = [reached[0] + last, reached[0], reached[1]];
        if last > most || reached[2] > 0.5 * entries || last == 0.0 {
            return (length - 1).saturating_sub(2);
        }
    }
    MAX_BASE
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
            for (half, moves) in moves
                .iter()
                .enumerate()
                .take(table.coordinates.corners.halves)
            {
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
                        least
                            .entry(table.index::<false>(cube, half, 0).0)
                            .or_insert(depth);
                        assert!(table.bound(cube, half, 0) <= depth);
                    }
                }
                let halves = table.coordinates.corners.halves;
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
                        let value = table.value::<false>((index, 0));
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

    /// Every bound of dense tables against the positions up to `base + 2`
    /// moves: exact, or if below `base + 2` at most the depth.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn dense_entries_are_minima() {
        const AXES: &str = "U, D, U D, U D', U D2, U2 D, R, L, R L, R L', R L2, R2 L, F, B, \
                            F B, F B', F B2, F2 B";
        for (text, k, base) in [("U, D, R, L, F, B, M, E, S", 6, 2), (AXES, 7, 1)] {
            let set = GeneratorSet::parse(text, Metric::Htm).unwrap();
            let table = Table::generate(&set, k, base, 3, |_| {}).unwrap();
            assert!(table.coordinates.shape.dense.is_some());
            let mut least = HashMap::new();
            let mut known = HashSet::from([CubieCube::SOLVED]);
            let mut reached = vec![CubieCube::SOLVED];
            for depth in 0..=base + 2 {
                if depth > 0 {
                    let next = reached.iter().flat_map(|cube| {
                        let moves = set.moves().iter();
                        moves.map(|mv| set.effect(mv).on(cube))
                    });
                    reached = next.filter(|cube| known.insert(*cube)).collect();
                }
                for cube in &reached {
                    let (index, _) = table.index::<false>(Cube::from_cubie(cube), 0, 0);
                    least.entry(index).or_insert(depth);
                }
            }
            for (&index, &depth) in &least {
                let bound = table.value::<false>((index, 0));
                let is_right = if depth == base + 2 {
                    bound == depth
                } else {
                    bound <= depth
                };
                assert!(is_right, "{text}: {bound} for {depth}");
            }
            // (Any others are further.)
            let words: &[AtomicU64] = unsafe { table.memory.words() }.unwrap();
            let counts = dense::distribution(words, 2).unwrap();
            let is_near = |depth: &&u8| **depth <= base + 1;
            let near = least.values().filter(is_near).count();
            assert_eq!(counts[0], near as u64, "{text}");
            // (Next to a near entry, all further ones have code 1.)
            assert!(counts[1] >= (least.len() - near) as u64, "{text}");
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
            for (side, moves) in table.sides().iter().enumerate() {
                let numbers: HashSet<u16> = moves.entries.iter().copied().collect();
                let n_own = moves.entries.iter().filter(|n| **n == Side::OWN).count();
                let has_own = usize::from(n_own > 0);
                assert_eq!((n_own, numbers.len() - has_own), (own, others), "{text}");
                for _ in 0..50 {
                    let cube = Cube::from_cubie(&CubieCube::random(&mut rng));
                    let entry = |cube| table.index::<false>(cube, 1 - side, 0);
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
                let shape = Shape::new(k, false);
                let expected = if shape.splits > 1 {
                    reduce_key(key, shape.flips)
                } else {
                    let without_split = (class as u64) << 20 | key & 0xF_FFFF;
                    reduce_key(without_split, shape.flips)
                };
                assert_eq!(shape.index::<false>(cube, class as u64, sym), expected);
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn bases_fit_the_size() {
        for (text, metric, k, base) in [
            ("U L, F R B", Metric::Qtm, 0, 15),
            ("U L, F R B", Metric::Qtm, 2, 16),
            ("U L, F R B", Metric::Cw, 0, 24),
            ("U L, F R B", Metric::Htm, 0, 2),
            // (These reach a part of the entries.)
            ("R, U, M", Metric::Qtm, 4, 11),
            ("R, U M, F", Metric::Cw, 2, 14),
        ] {
            let set = GeneratorSet::parse(text, metric).unwrap();
            assert_eq!(best_base(&set, k), base, "{text} {metric:?}");
        }
        for (metric, base) in [(Metric::Cw, 26), (Metric::Qtm, 16), (Metric::Htm, 2)] {
            let set = GeneratorSet::parse("U L, F R B", metric).unwrap();
            assert_eq!(quick_base(&set, 4), base, "{metric:?}");
        }
    }

    /// Of a set with a thousand moves, a hundred thousand products are not made
    /// longer one by one: that would be a hundred million.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn walks_stop_before_too_many_products() {
        let set = GeneratorSet::parse("U, R y", Metric::Htm).unwrap();
        assert_eq!(set.moves().len(), 1262);
        let coordinates = Coordinates::new(&set, 0);
        let mut walk = Walk::new(&coordinates, 0);
        walk.extend(MAX_BASE);
        assert_eq!((walk.length, walk.products.len()), (4, 108_588));
        assert!(walk.seen.len() < Walk::MOST);
    }

    /// The estimate, against the entries of all cubes of a set.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    #[expect(clippy::cast_precision_loss, reason = "a share")]
    fn shares_that_are_reached() {
        for text in ["U2, D2, R2, L2, F2, B2", "R U R' U', F2", "U, R2"] {
            let set = GeneratorSet::parse(text, Metric::Qtm).unwrap();
            let mut seen = HashSet::from([CubieCube::SOLVED]);
            let mut cubes = vec![CubieCube::SOLVED];
            let mut next = 0;
            while let Some(&cube) = cubes.get(next) {
                next += 1;
                let moved = set.moves().iter().map(|mv| set.effect(mv).on(&cube));
                cubes.extend(moved.filter(|cube| seen.insert(*cube)));
            }
            assert_eq!(cubes.len() as u128, set.solvable().count(), "{text}");
            for k in [0, 3, 8] {
                let coordinates = Coordinates::new(&set, k);
                let Coordinates { shape, corners, .. } = &coordinates;
                let entries = cubes.iter().map(|cube| {
                    let cube = Cube::from_cubie(cube);
                    let entry = corners.entry(cube, 0, 0);
                    shape.index::<false>(cube, entry.class().into(), entry.sym())
                });
                let entries: HashSet<u64> = entries.collect();
                let all = corners.classes.count() as u64 * shape.rows() * 495;
                let share = entries.len() as f64 / all as f64;
                let estimate = share_reached(&set, &coordinates);
                assert!(
                    (0.5..1.5).contains(&(estimate / share)),
                    "{text} {k}: {estimate} {share}"
                );
            }
        }
    }
}
