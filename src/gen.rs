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
//! distances of the cosets. (The move set is closed under inverses in both
//! metrics, as the backward steps need.)

pub mod collapse;
pub mod dfs;
pub mod progress;

use crate::coord::{cocsep, cube_from_edge_key_internal, h11_key, reduce_key, split_index};
use crate::cubie::Move;
use crate::metric::Metric;
use crate::simd::Cube;
use crate::tables::{
    entry_class, entry_low_bits, entry_position, entry_sym_to_rep, h48_bytes, h48_rows, Cocsep,
    H48Meta, Memory, TableError, WORDS_PER_ROW,
};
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

/// The moves of a step of a BFS in `metric`: all 18, or the 12 quarter
/// turns in QTM.
#[must_use]
pub fn bfs_moves(metric: Metric) -> &'static [Move] {
    if metric.is_qtm() {
        &QUARTER_MOVES
    } else {
        &Move::ALL
    }
}

/// A cube of table entry `index`.
#[inline(always)]
fn decode_index(corners: &Cocsep, k: u32, index: u64) -> Cube {
    let (class, edge_key) = split_index(index, k);
    cube_from_edge_key_internal(corners.representatives[class], edge_key)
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

/// `entry_low_bits` of the words of a row (word 0 has a group minimum in its
/// lowest 4 bits, as every second word; slot 511 is not an entry).
const EVEN_WORD: u64 = 0x5555_5555_5555_5550;
const ODD_WORD: u64 = 0x5555_5555_5555_5555;
const LAST_WORD: u64 = 0x1555_5555_5555_5555;

/// Whether a row has an entry of code `CODE`: 1 (frontier) or 3 (unvisited).
/// (The loads are in `asm!`: other threads may lower codes meanwhile, which
/// is a race for a vector load of the compiler's. Each byte, and so each
/// code, is loaded whole.)
#[cfg(all(backend = "neon", not(miri)))]
#[inline(always)]
fn row_has<const CODE: u64>(row: &[AtomicU64; WORDS_PER_ROW]) -> bool {
    use std::arch::aarch64::{
        uint64x2_t, vandq_u64, vbicq_u64, vld1q_u64, vmaxvq_u32, vorrq_u64, vreinterpretq_u32_u64,
        vshrq_n_u64,
    };
    let (x0, x1, x2, x3, x4, x5, x6, x7): (
        uint64x2_t,
        uint64x2_t,
        uint64x2_t,
        uint64x2_t,
        uint64x2_t,
        uint64x2_t,
        uint64x2_t,
        uint64x2_t,
    );
    // SAFETY: reads the 128 bytes of `row`; NEON is a target feature of this
    // backend.
    unsafe {
        std::arch::asm!(
            "ldp {x0:q}, {x1:q}, [{row}]",
            "ldp {x2:q}, {x3:q}, [{row}, #32]",
            "ldp {x4:q}, {x5:q}, [{row}, #64]",
            "ldp {x6:q}, {x7:q}, [{row}, #96]",
            row = in(reg) row.as_ptr(),
            x0 = out(vreg) x0,
            x1 = out(vreg) x1,
            x2 = out(vreg) x2,
            x3 = out(vreg) x3,
            x4 = out(vreg) x4,
            x5 = out(vreg) x5,
            x6 = out(vreg) x6,
            x7 = out(vreg) x7,
            options(nostack, preserves_flags, readonly),
        );
        let found = |x: uint64x2_t| {
            let high = vshrq_n_u64::<1>(x);
            if CODE == 1 {
                vbicq_u64(x, high)
            } else {
                vandq_u64(x, high)
            }
        };
        let either = |a, b| vorrq_u64(found(a), found(b));
        let low = vorrq_u64(either(x0, x1), either(x2, x3));
        let high = vorrq_u64(either(x4, x5), found(x6));
        let most = vandq_u64(
            vorrq_u64(low, high),
            vld1q_u64([EVEN_WORD, ODD_WORD].as_ptr()),
        );
        let last = vandq_u64(found(x7), vld1q_u64([EVEN_WORD, LAST_WORD].as_ptr()));
        vmaxvq_u32(vreinterpretq_u32_u64(vorrq_u64(most, last))) != 0
    }
}

/// `row_has` with AVX-512.
#[cfg(all(avx512, not(miri)))]
#[inline(always)]
fn row_has<const CODE: u64>(row: &[AtomicU64; WORDS_PER_ROW]) -> bool {
    use std::arch::x86_64::{
        __m512i, _mm512_and_si512, _mm512_andnot_si512, _mm512_or_si512, _mm512_setr_epi64,
        _mm512_srli_epi64, _mm512_test_epi64_mask,
    };
    const EVEN: i64 = EVEN_WORD.cast_signed();
    const ODD: i64 = ODD_WORD.cast_signed();
    const LAST: i64 = LAST_WORD.cast_signed();
    let (low, high): (__m512i, __m512i);
    // SAFETY: reads the 128 bytes of `row`; AVX-512 is a target feature
    // (`cfg(avx512)`).
    unsafe {
        std::arch::asm!(
            "vmovdqu64 {low}, zmmword ptr [{row}]",
            "vmovdqu64 {high}, zmmword ptr [{row} + 64]",
            row = in(reg) row.as_ptr(),
            low = out(zmm_reg) low,
            high = out(zmm_reg) high,
            options(nostack, preserves_flags, readonly),
        );
        let found = |x: __m512i| {
            let upper = _mm512_srli_epi64::<1>(x);
            if CODE == 1 {
                _mm512_andnot_si512(upper, x)
            } else {
                _mm512_and_si512(upper, x)
            }
        };
        let entries = _mm512_setr_epi64(EVEN, ODD, EVEN, ODD, EVEN, ODD, EVEN, ODD);
        let last_entries = _mm512_setr_epi64(EVEN, ODD, EVEN, ODD, EVEN, ODD, EVEN, LAST);
        let all = _mm512_or_si512(
            _mm512_and_si512(found(low), entries),
            _mm512_and_si512(found(high), last_entries),
        );
        _mm512_test_epi64_mask(all, all) != 0
    }
}

/// `row_has` with AVX2.
#[cfg(all(backend = "x86", not(avx512), not(miri)))]
#[inline(always)]
fn row_has<const CODE: u64>(row: &[AtomicU64; WORDS_PER_ROW]) -> bool {
    use std::arch::x86_64::{
        __m256i, _mm256_and_si256, _mm256_andnot_si256, _mm256_or_si256, _mm256_setr_epi64x,
        _mm256_srli_epi64, _mm256_testz_si256,
    };
    const EVEN: i64 = EVEN_WORD.cast_signed();
    const ODD: i64 = ODD_WORD.cast_signed();
    const LAST: i64 = LAST_WORD.cast_signed();
    let (x0, x1, x2, x3): (__m256i, __m256i, __m256i, __m256i);
    // SAFETY: reads the 128 bytes of `row`; AVX2 is a target feature of this
    // backend.
    unsafe {
        std::arch::asm!(
            "vmovdqu {x0}, ymmword ptr [{row}]",
            "vmovdqu {x1}, ymmword ptr [{row} + 32]",
            "vmovdqu {x2}, ymmword ptr [{row} + 64]",
            "vmovdqu {x3}, ymmword ptr [{row} + 96]",
            row = in(reg) row.as_ptr(),
            x0 = out(ymm_reg) x0,
            x1 = out(ymm_reg) x1,
            x2 = out(ymm_reg) x2,
            x3 = out(ymm_reg) x3,
            options(nostack, preserves_flags, readonly),
        );
        let found = |x: __m256i| {
            let upper = _mm256_srli_epi64::<1>(x);
            if CODE == 1 {
                _mm256_andnot_si256(upper, x)
            } else {
                _mm256_and_si256(upper, x)
            }
        };
        let most = _mm256_or_si256(_mm256_or_si256(found(x0), found(x1)), found(x2));
        let all = _mm256_or_si256(
            _mm256_and_si256(most, _mm256_setr_epi64x(EVEN, ODD, EVEN, ODD)),
            _mm256_and_si256(found(x3), _mm256_setr_epi64x(EVEN, ODD, EVEN, LAST)),
        );
        _mm256_testz_si256(all, all) == 0
    }
}

/// `row_has` without vectors.
#[cfg(any(miri, not(any(backend = "x86", backend = "neon"))))]
#[inline(always)]
fn row_has<const CODE: u64>(row: &[AtomicU64; WORDS_PER_ROW]) -> bool {
    let entries = |w: usize| match w {
        15 => LAST_WORD,
        _ if w % 2 == 0 => EVEN_WORD,
        _ => ODD_WORD,
    };
    let found = row.iter().enumerate().fold(0, |found, (w, word)| {
        let bits = word.load(Relaxed);
        let high = if CODE == 1 { !(bits >> 1) } else { bits >> 1 };
        found | (bits & high & entries(w))
    });
    found != 0
}

/// The words `first..end` (whole rows) and their indices, without the rows
/// that have no entry of code `CODE` (`row_has`).
#[inline(always)]
fn words_with<const CODE: u64>(
    words: &[AtomicU64],
    first: usize,
    end: usize,
) -> impl Iterator<Item = (u64, &AtomicU64)> {
    let rows = words[first..end].as_chunks::<WORDS_PER_ROW>().0;
    (first as u64..)
        .step_by(WORDS_PER_ROW)
        .zip(rows)
        .filter(|(_, row)| row_has::<CODE>(row))
        .flat_map(|(w, row)| (w..).zip(row))
}

impl Generator<'_> {
    /// Call `f` with the index of `cube` and all indices equivalent to it by
    /// the self-symmetries of its corner class (the same coset, stored once
    /// per symmetric variant).
    #[inline(always)]
    fn for_each_index(&self, cube: Cube, mut f: impl FnMut(u64)) {
        let entry = unsafe { *self.corners.entries.get_unchecked(cocsep(cube)) };
        let class = entry_class(entry);
        let edges = cube.transform_edges(entry_sym_to_rep(entry));
        f(reduce_key(h11_key(class, edges), self.k));
        let mut syms = unsafe { *self.corners.self_symmetries.get_unchecked(class) } & !1;
        while syms != 0 {
            let sym = syms.trailing_zeros() as usize;
            syms ^= syms.isolate_lowest_one();
            f(reduce_key(
                h11_key(class, edges.transform_edges(sym)),
                self.k,
            ));
        }
    }

    #[inline(always)]
    fn index(&self, cube: Cube) -> u64 {
        self.corners.index(cube, self.k)
    }

    /// Run `f(first_word, end_word)` over chunks of whole rows in parallel.
    fn for_word_chunks(
        &self,
        words: usize,
        f: impl Fn(usize, usize) + Sync,
    ) -> Result<(), crate::parallel::WorkerPanicked> {
        let chunk = WORDS_PER_ROW << 12;
        let next = AtomicUsize::new(0);
        crate::parallel::on_threads(self.threads, |_| loop {
            let start = next.fetch_add(chunk, Relaxed);
            if start >= words {
                break;
            }
            f(start, (start + chunk).min(words));
        })?;
        Ok(())
    }

    /// Run the BFS, filling `memory` and the derived tables. Returns the
    /// number of entries per depth.
    ///
    /// # Safety
    /// `memory` must be writable, with no non-atomic access or immutable byte
    /// reference to its contents until generation finishes.
    ///
    /// # Errors
    /// If `k` is not 0 or 11 (the BFS needs a true coordinate), a memory is
    /// smaller than its table, or a thread panicked.
    pub unsafe fn run(&self, memory: &Memory) -> Result<Vec<u64>, TableError> {
        if self.k != 0 && self.k != 11 {
            return Err(TableError::Generate(format!(
                "BFS only on true coordinates (h0, h11), not h{}",
                self.k
            )));
        }
        if self.base > 12 || self.derived.iter().any(|(meta, _)| meta.base > 12) {
            return Err(TableError::Generate("table base is above 12".into()));
        }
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
        // init: all entries 3, all group minima 15
        self.for_word_chunks(n_words, |first, end| {
            for word in &words[first..end] {
                word.store(u64::MAX, Relaxed);
            }
        })?;
        for (meta, derived_words) in &self.derived {
            self.for_word_chunks(table_words(meta.k)?, |first, end| {
                for word in &derived_words[first..end] {
                    word.store(u64::MAX, Relaxed);
                }
            })?;
        }
        // depth 0
        let mut start = Vec::new();
        self.for_each_index(Cube::solved(), |i| start.push(i));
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
        let chunks = n_words.div_ceil(WORDS_PER_ROW << 12) as u64;
        for depth in 1..=last {
            progress::start(
                format_args!("h{} depth {depth} of {last}", self.k),
                2 * chunks,
            );
            let unvisited = entries - total;
            // Forward costs ~18 neighbors per frontier entry, backward up
            // to 18 lookups per unvisited one, but stops at the first hit.
            // (12 of each in QTM.)
            let forward = frontier.saturating_mul(18) < unvisited.saturating_mul(4);
            let level_start = Instant::now();
            if forward {
                self.for_word_chunks(n_words, |first, end| {
                    self.expand_forward(words, first, end);
                    progress::advance(1);
                })?;
            } else {
                self.for_word_chunks(n_words, |first, end| {
                    self.expand_backward(words, first, end);
                    progress::advance(1);
                })?;
            }
            let step_seconds = level_start.elapsed().as_secs_f64();
            let relabel = depth != last;
            let new_entries = AtomicU64::new(0);
            self.for_word_chunks(n_words, |first, end| {
                let count = self.finish_level(words, first, end, depth, relabel);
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
    /// words `first..end` as new (code 2).
    fn expand_forward(&self, words: &[AtomicU64], first: usize, end: usize) {
        for (w, word) in words_with::<1>(words, first, end) {
            let bits = word.load(Relaxed);
            let mask = entry_low_bits(w);
            let lo = bits & mask;
            let hi = (bits >> 1) & mask;
            let mut frontier = lo & !hi; // code 1
            while frontier != 0 {
                let bit = u64::from(frontier.trailing_zeros());
                frontier ^= frontier.isolate_lowest_one();
                let cube = decode_index(self.corners, self.k, w * 32 + bit / 2);
                for &mv in bfs_moves(self.metric) {
                    let neighbor = cube.apply_move(mv);
                    self.for_each_index(neighbor, |i| mark_new(words, i));
                }
            }
        }
    }

    /// Mark the unvisited (code 3) entries in words `first..end` that have a
    /// frontier neighbor as new (code 2). Entries go in batches of 8: their
    /// 144 neighbor lookups are prefetched first.
    fn expand_backward(&self, words: &[AtomicU64], first: usize, end: usize) {
        const BATCH: usize = 8;
        let mut pending: [u64; BATCH] = [0; BATCH];
        let mut n_pending = 0;
        let mut neighbors = [[0u64; 18]; BATCH];
        let moves = bfs_moves(self.metric);
        let flush = |pending: &[u64], neighbors: &mut [[u64; 18]; BATCH]| {
            for (p, &index) in pending.iter().enumerate() {
                let cube = decode_index(self.corners, self.k, index);
                for (&mv, slot) in moves.iter().zip(neighbors[p].iter_mut()) {
                    let i = self.index(cube.apply_move(mv));
                    *slot = i;
                    let (w, _) = entry_position(i);
                    crate::prefetch::read(words.as_ptr().wrapping_add(w));
                }
            }
            for (p, &index) in pending.iter().enumerate() {
                if neighbors[p][..moves.len()]
                    .iter()
                    .any(|&i| code_at(words, i) == 1)
                {
                    let (w, shift) = entry_position(index);
                    words[w].fetch_and(!(1u64 << shift), Relaxed); // 3 -> 2
                }
            }
        };
        for (w, word) in words_with::<3>(words, first, end) {
            let bits = word.load(Relaxed);
            let mut unvisited = bits & (bits >> 1) & entry_low_bits(w); // code 3
            while unvisited != 0 {
                let bit = u64::from(unvisited.trailing_zeros());
                unvisited ^= unvisited.isolate_lowest_one();
                pending[n_pending] = w * 32 + bit / 2;
                n_pending += 1;
                if n_pending == BATCH {
                    flush(&pending, &mut neighbors);
                    n_pending = 0;
                }
            }
        }
        flush(&pending[..n_pending], &mut neighbors);
    }

    /// Count the new (code 2) entries in words `first..end`, update group
    /// minima and derived tables, and optionally relabel (1 -> 0, 2 -> 1).
    fn finish_level(
        &self,
        words: &[AtomicU64],
        first: usize,
        end: usize,
        depth: u64,
        relabel: bool,
    ) -> u64 {
        let mut count = 0;
        // Last derived index updated per derived table: neighboring h11
        // entries often share one.
        let mut last = [u64::MAX; 8];
        for wi in first..end {
            let w = wi as u64;
            let bits = words[wi].load(Relaxed);
            let mask = entry_low_bits(w);
            let lo = bits & mask;
            let hi = (bits >> 1) & mask;
            let mut new = hi & !lo; // code 2
            if new != 0 {
                count += u64::from(new.count_ones());
                lower_group_min(words, wi, depth);
                while new != 0 && !self.derived.is_empty() {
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
            if relabel {
                // reload: lower_group_min may have changed this word
                let bits = words[wi].load(Relaxed);
                let keep = !(mask | (mask << 1));
                words[wi].store((bits & keep) | hi | ((hi & lo) << 1), Relaxed);
            }
        }
        count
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

#[cfg(test)]
mod tests {
    use super::*;

    /// `row_has` finds a code in every entry's slot, and nowhere else.
    #[test]
    fn row_has_finds_entries_only() {
        for background in [0, 2 * ODD_WORD] {
            for slot in 0..512u64 {
                for code in 0..4 {
                    let row: [AtomicU64; WORDS_PER_ROW] =
                        std::array::from_fn(|_| AtomicU64::new(background));
                    let (w, shift) = entry_position(slot);
                    let bits = background & !(3 << shift) | code << shift;
                    row[w].store(bits, Relaxed);
                    let is_entry = entry_low_bits(w as u64) >> shift & 1 != 0;
                    assert_eq!(row_has::<1>(&row), is_entry && code == 1, "{slot} {code}");
                    assert_eq!(row_has::<3>(&row), is_entry && code == 3, "{slot} {code}");
                }
            }
        }
    }
}
