//! Breadth-first generation of H48 tables.
//!
//! The BFS (breadth-first search: all positions at depth 1, then depth 2,
//! ...) runs on a true coset coordinate (h0 or h11) with 2 bits per entry:
//! `3` = unvisited, `2` = reached in the current level, `1` = frontier,
//! `0` = older. After each level a sequential pass relabels `1 -> 0` and
//! `2 -> 1`, records per-group minima, and updates derived tables (hk for
//! k < 11 are obtained by taking, for each hk entry, the minimum over the
//! h11 entries it covers). The BFS stops after level `base + 2`, at which
//! point the codes are exactly the final ones: `0` = `<= base`,
//! `1` = `base + 1`, `2` = `base + 2`, `3` = `>= base + 3`.
//!
//! Each level runs forward (expand the frontier's neighbors) while the
//! frontier is small, and backward (search each unvisited entry's
//! neighbors for a frontier entry) once most entries are reached (not
//! measured separately).
//!
//! A QTM table (`Generator::metric`) is the same BFS over the 12 quarter
//! turns only: a half turn is two quarter turns, so the levels are the QTM
//! distances of the cosets. An ATM table is the BFS over the 45 turns of an
//! axis (`atm::moves`). (The move set is closed under inverses in these
//! metrics, as the backward steps need.)
//!
//! A CW table cannot be made this way: an entry stands for a coset and its
//! mirror images, but the way to a coset by clockwise turns goes to its
//! mirror image by counterclockwise ones. `dfs` makes those tables, for
//! every k.

pub mod collapse;
pub mod dfs;
pub mod progress;

use crate::atm::moves as axis;
use crate::coord::{
    cocsep, cube_from_edge_key_internal, h11_key, index_sym, reduce_key, split_index, IndexShape,
};
use crate::cubie::Move;
use crate::metric::Metric;
use crate::parallel::{on_threads, WorkerPanicked};
use crate::simd::Cube;
use crate::tables::{
    entry_class, entry_low_bits, entry_position, entry_sym_to_rep, h48_bytes, h48_rows, Cocsep,
    H48Meta, Memory, TableError, WORDS_PER_ROW,
};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

/// A table generation: the table (`k`, `base`) and the derived tables to
/// fill along.
pub struct Generator<'a> {
    pub corners: &'a Cocsep,
    /// 0 or 11 (a true coordinate: every neighbor of an entry is known).
    pub k: u32,
    pub base: u8,
    pub threads: usize,
    /// Derived tables (`k` < the main table's) and their memory (as words:
    /// `Memory::words`).
    pub derived: Vec<(H48Meta, &'a [AtomicU64])>,
    /// The metric of the distances (the derived tables' too).
    pub metric: Metric,
}

/// Entries whose neighbors a backward step looks up together.
const BACKWARD_BATCH: usize = 32;

/// Neighbors of an entry that a backward step looks up at once: one by each
/// face, in ATM three by each axis.
const FACES: usize = 6;
const AXIS_BATCH: usize = 9;

/// Words of a table that a thread takes at once (whole rows).
const WORD_CHUNK: usize = WORDS_PER_ROW << 12;

/// Hands out `0..len` to the threads that ask, `chunk` at a time.
struct Chunks {
    next: AtomicUsize,
    len: usize,
    chunk: usize,
}

impl Chunks {
    fn new(len: usize, chunk: usize) -> Chunks {
        Chunks {
            next: AtomicUsize::new(0),
            len,
            chunk,
        }
    }

    /// The next chunk (the last one can be shorter).
    fn take(&self) -> Option<Range<usize>> {
        let start = self.next.fetch_add(self.chunk, Relaxed);
        (start < self.len).then(|| start..(start + self.chunk).min(self.len))
    }
}

/// Run `f` on `0..len`, `chunk` at a time, on `threads` threads.
fn for_chunks(
    len: usize,
    chunk: usize,
    threads: usize,
    f: impl Fn(Range<usize>) + Sync,
) -> Result<(), WorkerPanicked> {
    let chunks = Chunks::new(len, chunk);
    on_threads(threads, |_| {
        while let Some(range) = chunks.take() {
            f(range);
        }
    })?;
    Ok(())
}

/// Set all codes of a table to 3 (unvisited), and all group minima to 15.
fn clear(words: &[AtomicU64], threads: usize) -> Result<(), WorkerPanicked> {
    for_chunks(words.len(), WORD_CHUNK, threads, |range| {
        for word in &words[range] {
            word.store(u64::MAX, Relaxed);
        }
    })
}

/// A move of a BFS step.
pub trait Step: Copy + Send + Sync + 'static {
    /// `cube` followed by this move.
    fn apply(self, cube: Cube) -> Cube;
}

impl Step for Move {
    #[inline(always)]
    fn apply(self, cube: Cube) -> Cube {
        cube.apply_move(self)
    }
}

/// A turn of an axis (`atm::moves`), a step in ATM.
#[derive(Clone, Copy, Debug)]
pub struct AxisTurn(u8);

impl Step for AxisTurn {
    #[inline(always)]
    fn apply(self, cube: Cube) -> Cube {
        axis::apply(cube, usize::from(self.0))
    }
}

/// The 45 turns of an axis, in the order of `atm::moves`.
pub static AXIS_MOVES: [AxisTurn; axis::N_MOVES] = {
    let mut moves = [AxisTurn(0); axis::N_MOVES];
    let mut mv = 0u8;
    while (mv as usize) < axis::N_MOVES {
        moves[mv as usize] = AxisTurn(mv);
        mv += 1;
    }
    moves
};

/// The 12 quarter turns.
pub const QUARTER_MOVES: [Move; 12] = [
    Move::U,
    Move::U3,
    Move::D,
    Move::D3,
    Move::R,
    Move::R3,
    Move::L,
    Move::L3,
    Move::F,
    Move::F3,
    Move::B,
    Move::B3,
];

/// Whether the BFS makes tables hk of `metric` (else `dfs` does): on the
/// true coordinates h0 and h11, and not in CW (see the module docs).
#[must_use]
pub const fn has_bfs(k: u32, metric: Metric) -> bool {
    matches!(k, 0 | 11) && !matches!(metric, Metric::Cw)
}

/// The 6 counterclockwise quarter turns. A cube that clockwise turns solve is
/// reached from the solved one by their inverses, last one first: the steps
/// of a CW table.
pub const COUNTERCLOCKWISE_MOVES: [Move; 6] =
    [Move::U3, Move::D3, Move::R3, Move::L3, Move::F3, Move::B3];

/// A cube of table entry `index`.
#[inline(always)]
fn decode_index(corners: &Cocsep, k: u32, index: u64) -> Cube {
    decode_entry(corners, k, index).1
}

/// The corner class of table entry `index` and a cube of the entry, with the
/// corners of the class's representative.
#[inline(always)]
fn decode_entry(corners: &Cocsep, k: u32, index: u64) -> (usize, Cube) {
    let (class, edge_key) = split_index(index, k);
    let cube = cube_from_edge_key_internal(corners.representatives[class], edge_key);
    (class, cube)
}

/// The corner entries (`Cocsep::entries`) of a class's representative after
/// each of `steps`: those of the neighbors of all the class's table entries,
/// which follow each other in the table.
struct NeighborCorners<'s, S> {
    steps: &'s [S],
    class: usize,
    entries: [u32; axis::N_MOVES],
}

impl<'s, S: Step> NeighborCorners<'s, S> {
    #[inline(never)]
    fn new(corners: &Cocsep, steps: &'s [S], class: usize) -> Self {
        let representative = corners.representatives[class];
        let mut entries = [0; axis::N_MOVES];
        for (entry, step) in entries.iter_mut().zip(steps) {
            *entry = corners.entries[cocsep(step.apply(representative))];
        }
        NeighborCorners {
            steps,
            class,
            entries,
        }
    }

    /// The steps, each with its corner entry for `class` (kept from the last
    /// call if it is the same).
    #[inline(always)]
    fn of(&mut self, corners: &Cocsep, class: usize) -> impl Iterator<Item = (S, u32)> + '_ {
        if class != self.class {
            *self = NeighborCorners::new(corners, self.steps, class);
        }
        self.steps.iter().copied().zip(self.entries)
    }
}

/// The 2-bit code of an entry.
#[inline(always)]
fn code_at(words: &[AtomicU64], index: u64) -> u64 {
    let (w, shift) = entry_position(index);
    (unsafe { words.get_unchecked(w) }.load(Relaxed) >> shift) & 3
}

/// Transition an entry from 3 (unvisited) to `2` if it is unvisited.
#[inline(always)]
fn mark_new(words: &[AtomicU64], index: u64) {
    let (w, shift) = entry_position(index);
    let word = unsafe { words.get_unchecked(w) };
    // (Load first: most neighbors are visited, and a plain load does not
    // take the cache line exclusive.)
    if (word.load(Relaxed) >> shift) & 3 == 3 {
        word.fetch_and(!(1u64 << shift), Relaxed);
    }
}

/// Marks (`mark_new`) of one thread, in a ring: each entry is prefetched
/// when it is pushed and marked `RING` pushes later, so that about `RING`
/// table misses are in flight.
struct Marks<'a> {
    words: &'a [AtomicU64],
    ring: [u64; RING],
    head: usize,
}

const RING: usize = 32;

/// An empty ring slot.
const EMPTY: u64 = u64::MAX;

impl<'a> Marks<'a> {
    fn new(words: &'a [AtomicU64]) -> Self {
        Marks {
            words,
            ring: [EMPTY; RING],
            head: 0,
        }
    }

    #[inline(always)]
    fn push(&mut self, index: u64) {
        let (w, _) = entry_position(index);
        crate::prefetch::read(self.words.as_ptr().wrapping_add(w));
        let older = std::mem::replace(&mut self.ring[self.head % RING], index);
        self.head = (self.head + 1) % RING;
        if older != EMPTY {
            mark_new(self.words, older);
        }
    }

    /// Mark the entries still in the ring.
    fn finish(self) {
        for index in self.ring {
            if index != EMPTY {
                mark_new(self.words, index);
            }
        }
    }
}

/// Atomically lower the 4-bit group minimum of the group containing word `w`.
fn lower_group_min(words: &[AtomicU64], w: usize, depth: u64) {
    let _ = words[w & !1].try_update(Relaxed, Relaxed, |bits| {
        (bits & 15 > depth).then_some((bits & !15) | depth)
    });
}

/// Atomically lower the code of a derived-table entry and its group minimum.
fn lower_derived(words: &[AtomicU64], index: u64, code: u64, depth: u64) {
    let (w, shift) = entry_position(index);
    let _ = words[w].try_update(Relaxed, Relaxed, |bits| {
        ((bits >> shift) & 3 > code).then_some((bits & !(3u64 << shift)) | (code << shift))
    });
    lower_group_min(words, w, depth);
}

impl Generator<'_> {
    /// Call `f` with the index of `cube`, whose corner entry is `entry`, and
    /// all indices equivalent to it by the self-symmetries of its corner
    /// class (the same coset, stored once per symmetric variant).
    #[inline(always)]
    fn for_each_index(&self, cube: Cube, entry: u32, mut f: impl FnMut(u64)) {
        f(self.index(cube, entry));
        let class = entry_class(entry);
        let mut syms = unsafe { *self.corners.self_symmetries.get_unchecked(class) } & !1;
        if syms == 0 {
            return;
        }
        let edges = cube.transform_edges(entry_sym_to_rep(entry));
        while syms != 0 {
            let sym = syms.trailing_zeros() as usize;
            syms ^= syms.isolate_lowest_one();
            f(reduce_key(
                h11_key(class, edges.transform_edges(sym)),
                self.k,
            ));
        }
    }

    /// `for_each_index` of the solved cube.
    fn for_each_solved_index(&self, f: impl FnMut(u64)) {
        let solved = Cube::solved();
        self.for_each_index(solved, self.corners.entries[cocsep(solved)], f);
    }

    /// The index of `cube`, whose corner entry is `entry`.
    #[inline(always)]
    fn index(&self, cube: Cube, entry: u32) -> u64 {
        let shape = IndexShape::new(self.k);
        index_sym(cube, entry_sym_to_rep(entry), entry_class(entry), shape)
    }

    /// Run the BFS, filling `memory` and the derived tables. Returns the
    /// number of entries per depth.
    ///
    /// # Safety
    /// `memory` must be writable, with no other access or immutable byte
    /// reference to its contents until generation finishes.
    ///
    /// # Errors
    /// If `k` is not 0 or 11 (the BFS needs a true coordinate), a memory is
    /// smaller than its table, or a thread panicked.
    pub unsafe fn run(&self, memory: &Memory) -> Result<Vec<u64>, TableError> {
        // SAFETY: the caller's contract.
        unsafe {
            match self.metric {
                Metric::Htm => self.run_steps::<_, FACES>(memory, &Move::ALL),
                Metric::Qtm => self.run_steps::<_, FACES>(memory, &QUARTER_MOVES),
                Metric::Atm => self.run_steps::<_, AXIS_BATCH>(memory, &AXIS_MOVES),
                Metric::Cw => Err(TableError::Generate(
                    "CW tables are made by depth-first passes, not by BFS".into(),
                )),
            }
        }
    }

    /// Whether there is a BFS for these settings, with bases that the
    /// searches can use.
    fn check(&self) -> Result<(), TableError> {
        if !has_bfs(self.k, self.metric) {
            return Err(TableError::Generate(format!(
                "BFS only on true coordinates (h0, h11), not h{}",
                self.k
            )));
        }
        let max_base = self.metric.max_base();
        if self.base > max_base || self.derived.iter().any(|(meta, _)| meta.base > max_base) {
            return Err(TableError::Generate(format!("base above {max_base}")));
        }
        Ok(())
    }

    /// `run` over the moves `steps`, `WIDTH` of them at once in a backward
    /// step.
    ///
    /// # Safety
    /// As `run`.
    unsafe fn run_steps<S: Step, const WIDTH: usize>(
        &self,
        memory: &Memory,
        steps: &[S],
    ) -> Result<Vec<u64>, TableError> {
        self.check()?;
        let n_words = table_words(self.k)?;
        // SAFETY: the caller grants writable memory without byte aliases.
        let words = unsafe { memory.words()? };
        // (Every word index below is below the table's words.)
        let too_small = |k| TableError::Generate(format!("memory smaller than h{k}"));
        if words.len() < n_words {
            return Err(too_small(self.k));
        }
        for (meta, derived_words) in &self.derived {
            if meta.k > self.k || derived_words.len() < table_words(meta.k)? {
                return Err(too_small(meta.k));
            }
        }
        let t0 = Instant::now();
        clear(&words[..n_words], self.threads)?;
        for (meta, derived_words) in &self.derived {
            clear(&derived_words[..table_words(meta.k)?], self.threads)?;
        }
        // depth 0
        let mut start = Vec::new();
        self.for_each_solved_index(|i| start.push(i));
        start.sort_unstable();
        start.dedup();
        for &i in &start {
            let (w, shift) = entry_position(i);
            if code_at(words, i) == 3 {
                words[w].fetch_and(!(2u64 << shift), Relaxed); // 3 -> 1
            }
            lower_group_min(words, w, 0);
            for (meta, derived_words) in &self.derived {
                lower_derived(derived_words, reduce_index(i, self.k, meta.k), 0, 0);
            }
        }
        let entries: u64 = h48_rows(self.k) * 495;
        let mut counts = vec![start.len() as u64];
        let mut total = start.len() as u64;
        let mut frontier = total;
        progress::line(format_args!("[gen h{}] depth 0: {} entries", self.k, total));
        let last = u64::from(self.base) + 2;
        // (Progress: each level's expansion and finishing pass, by chunks.)
        let chunks = n_words.div_ceil(WORD_CHUNK) as u64;
        for depth in 1..=last {
            progress::start(
                format_args!("h{} depth {depth} of {last}", self.k),
                2 * chunks,
            );
            let unvisited = entries - total;
            // Forward costs ~18 neighbors per frontier entry, backward up
            // to 18 lookups per unvisited one, but stops at the first hit.
            // (12 of each in QTM, 45 in ATM.)
            let forward = frontier.saturating_mul(18) < unvisited.saturating_mul(4);
            let level_start = Instant::now();
            if forward {
                for_chunks(n_words, WORD_CHUNK, self.threads, |range| {
                    self.expand_forward(words, range, steps);
                    progress::advance(1);
                })?;
            } else {
                for_chunks(n_words, WORD_CHUNK, self.threads, |range| {
                    self.expand_backward::<S, WIDTH>(words, range, steps);
                    progress::advance(1);
                })?;
            }
            let step_seconds = level_start.elapsed().as_secs_f64();
            let relabel = depth != last;
            let new_entries = AtomicU64::new(0);
            for_chunks(n_words, WORD_CHUNK, self.threads, |range| {
                // SAFETY: the chunks are disjoint and of whole rows, the
                // level's expansion has ended, and nobody else uses the
                // memory (the caller's contract).
                let count = unsafe { self.finish_level(words, range, depth, relabel) };
                new_entries.fetch_add(count, Relaxed);
                progress::advance(1);
            })?;
            let count = new_entries.load(Relaxed);
            counts.push(count);
            total += count;
            frontier = count;
            progress::line(format_args!(
                "[gen h{}] depth {depth}: {count} entries ({}, {step_seconds:.1}s step, {:.1}s total)",
                self.k,
                if forward { "forward" } else { "backward" },
                t0.elapsed().as_secs_f64()
            ));
        }
        progress::line(format_args!(
            "[gen h{}] >= {}: {} entries",
            self.k,
            last + 1,
            entries - total
        ));
        counts.push(entries - total);
        Ok(counts)
    }

    /// Mark the unvisited neighbors of the frontier (code 1) entries in
    /// words `range` as new (code 2).
    fn expand_forward<S: Step>(&self, words: &[AtomicU64], range: Range<usize>, steps: &[S]) {
        let mut marks = Marks::new(words);
        let mut neighbor_corners = NeighborCorners::new(self.corners, steps, 0);
        for (w, word) in (range.start as u64..).zip(&words[range]) {
            let bits = word.load(Relaxed);
            let mask = entry_low_bits(w);
            let lo = bits & mask;
            let hi = (bits >> 1) & mask;
            let mut frontier = lo & !hi; // code 1
            while frontier != 0 {
                let bit = u64::from(frontier.trailing_zeros());
                frontier ^= frontier.isolate_lowest_one();
                let (class, cube) = decode_entry(self.corners, self.k, w * 32 + bit / 2);
                for (step, entry) in neighbor_corners.of(self.corners, class) {
                    self.for_each_index(step.apply(cube), entry, |i| marks.push(i));
                }
            }
        }
        marks.finish();
    }

    /// Mark the unvisited (code 3) entries in words `range` that have a
    /// frontier neighbor as new (code 2).
    fn expand_backward<S: Step, const WIDTH: usize>(
        &self,
        words: &[AtomicU64],
        range: Range<usize>,
        steps: &[S],
    ) {
        let mut pending = [0u64; BACKWARD_BATCH];
        let mut n_pending = 0;
        let mut neighbor_corners = NeighborCorners::new(self.corners, steps, 0);
        for (w, word) in (range.start as u64..).zip(&words[range]) {
            let bits = word.load(Relaxed);
            let mut unvisited = bits & (bits >> 1) & entry_low_bits(w); // code 3
            while unvisited != 0 {
                let bit = u64::from(unvisited.trailing_zeros());
                unvisited ^= unvisited.isolate_lowest_one();
                pending[n_pending] = w * 32 + bit / 2;
                n_pending += 1;
                if n_pending == BACKWARD_BATCH {
                    self.mark_next_to_frontier::<S, WIDTH>(words, &pending, &mut neighbor_corners);
                    n_pending = 0;
                }
            }
        }
        self.mark_next_to_frontier::<S, WIDTH>(words, &pending[..n_pending], &mut neighbor_corners);
    }

    /// Mark those of the unvisited `entries` (at most `BACKWARD_BATCH`) that
    /// have a frontier neighbor. `WIDTH` neighbors, by one turn of each face
    /// (in ATM three of each axis), are looked up first (prefetched for all
    /// entries), then those by the next turns for the entries without a hit:
    /// on the levels that run backward most entries have one among the first.
    fn mark_next_to_frontier<S: Step, const WIDTH: usize>(
        &self,
        words: &[AtomicU64],
        entries: &[u64],
        neighbor_corners: &mut NeighborCorners<S>,
    ) {
        // (The moves of a face, or an axis, follow each other.)
        let turns = neighbor_corners.steps.len() / WIDTH;
        let mut open = [(0u64, (0, Cube::solved())); BACKWARD_BATCH];
        for (slot, &index) in open.iter_mut().zip(entries) {
            *slot = (index, decode_entry(self.corners, self.k, index));
        }
        let mut n_open = entries.len().min(BACKWARD_BATCH);
        let mut neighbors = [[0u64; WIDTH]; BACKWARD_BATCH];
        for turn in 0..turns {
            for ((_, (class, cube)), row) in open[..n_open].iter().zip(&mut neighbors) {
                let steps = neighbor_corners.of(self.corners, *class);
                for ((step, entry), slot) in steps.skip(turn).step_by(turns).zip(row) {
                    let i = self.index(step.apply(*cube), entry);
                    *slot = i;
                    let (w, _) = entry_position(i);
                    crate::prefetch::read(words.as_ptr().wrapping_add(w));
                }
            }
            let mut left = 0;
            for (entry, row) in neighbors[..n_open].iter().enumerate() {
                // (All of them: where the first hit is cannot be predicted.)
                let hit = row
                    .iter()
                    .fold(false, |hit, &i| hit | (code_at(words, i) == 1));
                if hit {
                    let (w, shift) = entry_position(open[entry].0);
                    words[w].fetch_and(!(1u64 << shift), Relaxed); // 3 -> 2
                } else {
                    open[left] = open[entry];
                    left += 1;
                }
            }
            n_open = left;
        }
    }

    /// Count the new (code 2) entries in words `range` (whole rows),
    /// update group minima and derived tables, and optionally relabel (1 ->
    /// 0, 2 -> 1). A row at a time, with plain loops over its words for the
    /// compiler to vectorize; rows that stay as they are are not written.
    ///
    /// # Safety
    /// Nothing else may access words `range` during the call.
    unsafe fn finish_level(
        &self,
        words: &[AtomicU64],
        range: Range<usize>,
        depth: u64,
        relabel: bool,
    ) -> u64 {
        let low: [u64; WORDS_PER_ROW] = std::array::from_fn(|w| entry_low_bits(w as u64));
        let mut count = 0;
        // Last derived index updated per derived table: neighboring h11
        // entries often share one.
        let mut last = [u64::MAX; 8];
        let first_words = (range.start as u64..).step_by(WORDS_PER_ROW);
        let rows = words[range].as_chunks::<WORDS_PER_ROW>().0;
        for (first_word, row) in first_words.zip(rows) {
            let row = row.as_ptr().cast_mut().cast::<[u64; WORDS_PER_ROW]>();
            // SAFETY: the caller's contract; `AtomicU64` has the layout of
            // `u64` and allows writes through a shared reference.
            let old = unsafe { row.read() };
            let mut new = [0; WORDS_PER_ROW];
            let mut row_now = old;
            let mut found = 0;
            let outputs = new.iter_mut().zip(&mut row_now);
            for ((new, now), (&old, &low)) in outputs.zip(old.iter().zip(&low)) {
                let (lo, hi) = (old & low, (old >> 1) & low);
                *new = hi & !lo; // code 2
                found |= *new;
                if relabel {
                    let keep = old & !(low | (low << 1));
                    *now = keep | hi | ((hi & lo) << 1);
                }
            }
            if found != 0 {
                count += new.iter().map(|n| u64::from(n.count_ones())).sum::<u64>();
                for (now, new) in row_now
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(new.as_chunks::<2>().0)
                {
                    // (The group minimum: the low 4 bits of the first word.)
                    let lowered = (now[0] & !15) | (now[0] & 15).min(depth);
                    if new[0] | new[1] != 0 {
                        now[0] = lowered;
                    }
                }
                if !self.derived.is_empty() {
                    self.lower_derived_tables(first_word, &new, depth, &mut last);
                }
            }
            let changed = old
                .iter()
                .zip(&row_now)
                .fold(0, |bits, (old, now)| bits | (old ^ now));
            if changed != 0 {
                // SAFETY: as above.
                unsafe { row.write(row_now) };
            }
        }
        count
    }

    /// Lower the derived tables' entries that cover the entries `new` (the
    /// low bits of their slots) of the row from word `first_word` on to
    /// `depth`. `last`: the entry last lowered in each.
    fn lower_derived_tables(
        &self,
        first_word: u64,
        new: &[u64; WORDS_PER_ROW],
        depth: u64,
        last: &mut [u64; 8],
    ) {
        for (w, &new) in (first_word..).zip(new) {
            let mut new = new;
            while new != 0 {
                let bit = u64::from(new.trailing_zeros());
                new ^= new.isolate_lowest_one();
                let index = w * 32 + bit / 2;
                for (last, (meta, derived_words)) in last.iter_mut().zip(&self.derived) {
                    let j = reduce_index(index, self.k, meta.k);
                    if j == *last {
                        continue;
                    }
                    *last = j;
                    let code = depth.saturating_sub(u64::from(meta.base)).min(3);
                    lower_derived(derived_words, j, code, depth);
                }
            }
        }
    }
}

/// Number of `u64` words of an hk table.
fn table_words(k: u32) -> Result<usize, TableError> {
    usize::try_from(h48_bytes(k) / 8).map_err(|_| TableError::TooLarge(k))
}

/// Map an index of the hk table to the index of the h`dk` table (dk <= k).
#[inline(always)]
fn reduce_index(index: u64, k: u32, dk: u32) -> u64 {
    ((index >> (k - dk)) & !0x1FF) | (index & 0x1FF)
}
