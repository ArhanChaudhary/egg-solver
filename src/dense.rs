//! The dense layout of ATM and STM tables (`tables::Codes::Dense`): in the bytes of
//! hk, 1.6 times as many entries, each the minimum over fewer cosets.
//!
//! ATM depths lie close together: in h7 of base 7, 98% of the entries are 9
//! or at least 10, and those two are what a search has to tell apart. So four
//! entries, a cell each, share a field of five bits: four cell bits and a
//! mode bit.
//!
//! * Mode 1: a cell bit says "at least `base + 3`" (1) or "`base + 2`" (0).
//! * Mode 0 (some entry of the four is at most `base + 1`): "at least
//!   `base + 2`" (1) or "at most `base + 1`" (0).
//!
//! So the sum of the two bits is the entry's code: 0 for "at most `base + 1`",
//! where the minimum of the entries of the line with that cell number (4 bits)
//! and the corner depth give a bound, else a bound of `base + 1 + code`. (The
//! minimum is no bound for the other codes: it is of the entries of code 0
//! alone, and 15 if there are none.)
//!
//! A line of 64 bytes has 99 fields and, in its last two bytes, four minima.
//! A row, five lines, has a field for each of the 495 eslots. Rows are
//! indexed by the corner class, a group of msplits and the eo bits, whose
//! lowest two are the cell number.
//!
//! Which cosets share an entry: those that a half turn of a slice leads to
//! from one another, as far as possible. (`U2 D2` is a half turn of the
//! E-slice and one of the whole cube, which changes no coset's depth: it
//! swaps the edges `FR` and `BL`, and `FL` and `BR`, and leaves the corner
//! class as it is.) They are one move apart in both metrics, so that cosets near the solved
//! one share an entry with others that are near. In h7, 65% of the entries
//! are at least 10, against 45% if they merge msplits alike in three
//! positions.
//!
//! * Of the two halves of a slice, the first is the one whose flips have a 0
//!   where they differ first. If their flips are the same, it is the one with
//!   the greater positions of the slices' pieces, or the other one: that
//!   gives a bit of the flips, which the index does not have. Only if the
//!   positions are the same too, the entry is shared with a coset of other
//!   flips instead (never with that of all four changed: the superflip would
//!   share the solved cube's).
//! * So of a slice's four flips, three bits are left, and those of all
//!   three slices are 8 bits, since the number of flips is even. The rest,
//!   up to the size of h7, is msplits in groups. Larger tables have more
//!   bits (fewer slices are treated so), smaller ones fewer groups, then
//!   fewer bits.

use crate::coord::{
    among, edge_masks_sym, split_index, ESLOT_CONST, N_MSPLIT, RANK8_CONST, SLOT_EMASK, UNRANK8,
};
use crate::parallel::WorkerPanicked;
use crate::simd::Cube;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// The largest k that has a dense layout: h11 has an entry per coset.
pub const MAX_K: u32 = 10;

/// Fields per line, and lines per row.
const LINE_FIELDS: u16 = 99;
const ROW_LINES: u64 = 5;
/// `u64` words per line.
pub(crate) const LINE_WORDS: usize = 8;

/// An index is `line << LINE_SHIFT | bit << 2 | cell`, `bit` being the first
/// one of the field in its line.
pub(crate) const LINE_SHIFT: u32 = 11;
/// Indices of a table's row of 128 bytes (`tables::ROW_BYTES`).
pub(crate) const INDICES_PER_128_BYTES: u64 = 2 << LINE_SHIFT;

/// The mode bit of a field, after its cell bits.
const MODE: usize = 4;
/// The bit of the first minimum in a line, and those of a minimum.
const MINIMA: usize = 496;
const MINIMUM_BITS: usize = 4;

/// The line in its row and the field of each eslot, as in an index, by the
/// mask of the positions that are not of the E-slice.
static SLOTS: [u16; 4096] = {
    let mut table = [0; 4096];
    let mut mask = 0;
    while mask < 4096 {
        let slot = ESLOT_CONST[mask];
        if slot != u16::MAX {
            // (Without the slots of the group minima, two in 64.)
            let rank = slot - 2 * (slot / 64 + 1);
            let (line, field) = (rank / LINE_FIELDS, rank % LINE_FIELDS);
            table[mask ^ 0xFFF] = line << LINE_SHIFT | (5 * field) << 2;
        }
        mask += 1;
    }
    table
};

/// The numbers of msplit groups that the layouts of all k use.
const GROUP_COUNTS: [usize; 4] = [7, 14, 28, 56];

/// The slices, in the order of the edges.
const SLICES: usize = 3;
/// In `FLIPS`: the first bits of the slices to turn, and of those whose halves
/// have the same flips.
const TURNS: u32 = 13;
const SAME: u32 = 10;

/// By the number of slices (the last ones) that have their halves put in
/// order: for the flips of all edges (12 bits), the eo bits of the index, the
/// slices to turn (`halves`) and those whose halves have the same flips. (The
/// edges of a slice are four bits, those of its second half after those of the
/// first. If no slice is ordered, bit `SAME` is one of the eo bits.)
///
/// The bits of all slices take turns, the ones that tell most first, since
/// small tables have only the lowest ones. The parity of all flips gives one
/// bit of the first slice.
static FLIPS: [[u16; 4096]; SLICES + 1] = {
    let mut tables = [[0; 4096]; SLICES + 1];
    let mut i = 0;
    while i < tables.len() * 4096 {
        let (ordered, flips) = (i / 4096, i % 4096);
        let (mut index, mut bits) = (0, 0);
        let mut place = 0;
        while place < 4 * SLICES {
            let (bit, slice) = (place / SLICES, place % SLICES);
            let edges = flips >> (4 * slice) & 15;
            let (turn, value, size, known) = if slice + ordered < SLICES {
                (0, edges, 4, 0)
            } else {
                let (turn, value) = halves(edges);
                (turn, value, 3, PARITY)
            };
            if bit == 0 && slice + ordered >= SLICES {
                index |= turn << (TURNS as usize + slice);
                index |= ((edges & 3 == edges >> 2) as usize) << (SAME as usize + slice);
            }
            if bit < size && (slice > 0 || bit != known) {
                index |= (value >> bit & 1) << bits;
                bits += 1;
            }
            place += 1;
        }
        #[expect(clippy::cast_possible_truncation, reason = "16 bits")]
        let entry = index as u16;
        tables[ordered][flips] = entry;
        i += 1;
    }
    tables
};

/// The bit of the parity in the value of `halves`.
const PARITY: usize = 1;

/// Whether to turn a slice with these flips (two bits of each half), and what
/// its flips are then, in three bits: the flip that the order leaves open,
/// the parity, and whether the second edges of the halves differ. Four flips
/// more change the open one (or turn the slice: a single move), so that a
/// slice with all edges flipped is not taken for a solved one.
///
/// If the halves have the same flips, their positions decide too: the slice
/// is to be turned if either this or `GREATER` says so, but not both.
const fn halves(flips: usize) -> (usize, usize) {
    let (first, second) = (flips & 3, flips >> 2);
    let differ = first ^ second;
    let (turn, open) = match differ {
        0 | 2 => (first >> 1, first & 1),
        _ if first & 1 == 1 => (1, second >> 1),
        _ => (0, first >> 1),
    };
    let parity = (differ ^ differ >> 1) & 1;
    (turn, open | parity << PARITY | (differ >> 1) << 2)
}

/// For a mask of positions: the slices whose first half is the greater one,
/// the one with the first bit that only one half has, and from bit `UNLIKE`
/// on the slices whose halves are not alike.
static GREATER: [u8; 4096] = {
    let mut table = [0; 4096];
    let mut i = 0;
    while i < 4096 * SLICES {
        let (mask, slice) = (i / SLICES, i % SLICES);
        let half = mask >> (4 * slice);
        let differ = (half ^ half >> 2) & 3;
        let first = differ.isolate_lowest_one();
        table[mask] |= ((half & first != 0) as u8 | ((differ != 0) as u8) << UNLIKE) << slice;
        i += 1;
    }
    table
};
const UNLIKE: u32 = 4;

/// The first halves of the slices of a set, in each of the two masks of
/// `Shape::index_of`.
static FIRST_HALVES: [u32; 1 << SLICES] = {
    let mut masks = [0; 1 << SLICES];
    let mut slices = 0;
    while slices < masks.len() {
        let mut slice = 0;
        while slice < SLICES {
            if slices >> slice & 1 == 1 {
                masks[slices] |= 0x0003_0003 << (4 * slice);
            }
            slice += 1;
        }
        slices += 1;
    }
    masks
};

/// The group of each msplit, by its mask of 8 bits, for each of
/// `GROUP_COUNTS`.
///
/// The msplits are ordered by which of positions 0 to 2 are of the S-slice
/// (none like all of them), and cut into groups of equal size: ten each make
/// up the seven classes of that.
static MSPLIT_GROUPS: [[u8; 256]; 4] = {
    let mut tables = [[0; 256]; 4];
    let mut place = 0;
    let mut class = 0;
    while class < 7 {
        let mut mask = 0;
        while mask < 256 {
            if RANK8_CONST[mask] != 0xFF && (mask & 7) % 7 == class {
                let mut i = 0;
                while i < GROUP_COUNTS.len() {
                    #[expect(clippy::cast_possible_truncation, reason = "below 56")]
                    let group = (place * GROUP_COUNTS[i] / N_MSPLIT) as u8;
                    tables[i][mask] = group;
                    i += 1;
                }
                place += 1;
            }
            mask += 1;
        }
        class += 1;
    }
    assert!(place == N_MSPLIT);
    tables
};

/// The layout of one k.
#[derive(Clone, Copy)]
pub(crate) struct Shape {
    /// Indices per corner class and per msplit group.
    class_mul: u64,
    group_mul: u64,
    /// Of `FLIPS`, and its bits that are used.
    flips: &'static [u16; 4096],
    eo_mask: u32,
    /// The slices that have their halves put in order.
    ordered: u32,
    /// Of `MSPLIT_GROUPS`.
    groups: &'static [u8; 256],
}

impl Shape {
    /// The layout in the bytes of hk (for k above `MAX_K`: that of `MAX_K`).
    pub(crate) fn new(k: u32) -> Shape {
        // 112 * 2^k entries per class and eslot: eo cells times groups.
        let k = k.min(MAX_K);
        let eo_bits = (k + 4).min(8).max(k + 1);
        let i = (k + 4 - eo_bits) as usize;
        let ordered = SLICES.min((MAX_K - k) as usize);
        let all_slices = (1 << SLICES) - 1;
        let group_mul = (ROW_LINES << LINE_SHIFT) << (eo_bits - 2);
        Shape {
            class_mul: group_mul * GROUP_COUNTS[i] as u64,
            group_mul,
            flips: &FLIPS[ordered],
            eo_mask: (1 << eo_bits) - 1,
            ordered: all_slices & !(all_slices >> ordered),
            groups: &MSPLIT_GROUPS[i],
        }
    }

    /// The index of the entry of `cube`, whose corners are of `class` and
    /// taken to its representative by `sym`.
    #[inline(always)]
    pub(crate) fn index(&self, cube: Cube, sym: usize, class: usize) -> u64 {
        self.index_of(class, edge_masks_sym(cube, sym))
    }

    /// The index of the entry of h11 entry `key`.
    pub(crate) fn index_of_key(&self, key: u64) -> u64 {
        let (class, edges) = split_index(key, 11);
        let field = |low: u32, mask: u64| usize::try_from(edges >> low & mask).unwrap_or(0);
        let non_e = u32::from(SLOT_EMASK[field(0, 0x1FF)] ^ 0xFFF);
        let among_non_e = UNRANK8.get(field(20, 0x7F)).copied().unwrap_or(0);
        let positions = (0..12).filter(|i| non_e >> i & 1 == 1).enumerate();
        let s_slice = positions
            .filter(|&(i, _)| among_non_e >> i & 1 == 1)
            .fold(0, |mask, (_, position)| mask | 1 << position);
        // (The number of flips is even.)
        let eo_bits = ((edges >> 9 & 0x7FF) as u32) << 1;
        let eo_bits = eo_bits | eo_bits.count_ones() & 1;
        self.index_of(class, (s_slice, eo_bits << 16, non_e))
    }

    /// The index from the masks of `edge_masks_sym`.
    #[inline(always)]
    fn index_of(&self, class: usize, (s_slice, eo_bits, non_e): (u32, u32, u32)) -> u64 {
        // SAFETY: flips and masks of 12 bits, a set of slices (`FLIPS` has no
        // more above `TURNS`, `ordered` is one), and a mask of 8 bits (8 edges
        // are not of the E-slice), in tables of all of them.
        unsafe {
            let s_slice = s_slice & 0xFFF;
            let flips = u32::from(*self.flips.get_unchecked((eo_bits >> 16 & 0xFFF) as usize));
            // (The positions of the E-slice go before those of the S-slice.)
            let e_greater = u32::from(*GREATER.get_unchecked(non_e as usize));
            let s_greater = u32::from(*GREATER.get_unchecked(s_slice as usize));
            let greater = e_greater | s_greater & !(e_greater >> UNLIKE);
            let turns = flips >> TURNS ^ greater & flips >> SAME & self.ordered;
            let turned = *FIRST_HALVES.get_unchecked(turns as usize);
            let masks = s_slice | non_e << 16;
            let differ = (masks ^ masks >> 2) & turned;
            let masks = masks ^ (differ | differ << 2);
            let non_e = masks >> 16;
            let slot = u64::from(*SLOTS.get_unchecked(non_e as usize));
            let group = u64::from(*self.groups.get_unchecked(among(masks, non_e)));
            let eo = u64::from(flips & self.eo_mask);
            // (The msplit is known last: one multiply and one addition
            // follow.)
            let rest = class as u64 * self.class_mul
                + (eo >> 2) * (ROW_LINES << LINE_SHIFT)
                + (slot | eo & 3);
            group * self.group_mul + rest
        }
    }
}

/// The code of entry `index` (0, 1 or 2) and the minimum of its cell number
/// in its line, of the table at `table`.
///
/// # Safety
/// `index` is one of the table's (`Shape::index`).
#[inline(always)]
pub(crate) unsafe fn code(table: *const u8, index: u64) -> (u8, u8) {
    let byte = (index >> 5) as usize;
    let cell = index & 3;
    // SAFETY: a field starts at byte 61 of its line or before.
    let (field, minima) = unsafe {
        let at = |byte: usize| u16::from_le(table.add(byte).cast::<u16>().read_unaligned());
        (at(byte) >> (index >> 2 & 7), at((byte | 63) - 1))
    };
    let code = (field >> MODE & 1) + (field >> cell & 1);
    let minimum = minima >> (MINIMUM_BITS as u64 * cell) & 15;
    #[expect(clippy::cast_possible_truncation, reason = "of 2 and 4 bits")]
    let result = (code as u8, minimum as u8);
    result
}

/// Note in the table `words` that a coset of entry `index` is `depth` moves
/// from solved, `depth` being at most `base + 2`. (Every bit is 1 at first.
/// Depths come in ascending order: all those of one before any of the next.)
#[inline(always)]
pub(crate) fn mark(words: &[AtomicU64], index: u64, depth: u8, base: u8) {
    let (line, bit, cell) = parts(index);
    let at = |bit: usize| (words.get(line * LINE_WORDS + bit / 64), bit % 64);
    let is_set =
        |bit| matches!(at(bit), (Some(word), shift) if word.load(Relaxed) >> shift & 1 == 1);
    let clear = |bit, bits: u64| {
        if let (Some(word), shift) = at(bit) {
            word.fetch_and(!(bits << shift), Relaxed);
        }
    };
    let (mode, cell_bit) = (is_set(bit + MODE), is_set(bit + cell));
    if depth > base + 1 {
        if mode && cell_bit {
            clear(bit + cell, 1);
        }
    } else if mode || cell_bit {
        clear(bit + MODE, 1);
        clear(bit + cell, 1);
        // (Unset: 15. The first depth is the minimum.)
        let minimum = MINIMA + MINIMUM_BITS * cell;
        if (0..MINIMUM_BITS).all(|i| is_set(minimum + i)) {
            clear(minimum, 15 ^ u64::from(depth & 15));
        }
    }
}

/// The word of `index`'s field in the table (its first one).
#[inline(always)]
pub(crate) fn word_of(index: u64) -> usize {
    let (line, bit, _) = parts(index);
    line * LINE_WORDS + bit / 64
}

/// Line, first bit of the field and cell of an index.
#[inline(always)]
fn parts(index: u64) -> (usize, usize, usize) {
    let line = (index >> LINE_SHIFT) as usize;
    (line, (index >> 2 & 511) as usize, (index & 3) as usize)
}

/// Number of entries of each code (the fourth: 0) in whole lines of a table.
///
/// # Errors
/// If a thread panicked.
pub fn distribution(words: &[AtomicU64], threads: usize) -> Result<[u64; 4], WorkerPanicked> {
    let lines = words.as_chunks::<LINE_WORDS>().0;
    let per_thread = lines.len().div_ceil(threads.max(1)).max(1);
    let chunks: Vec<_> = lines.chunks(per_thread).collect();
    let counts = crate::parallel::on_threads(chunks.len(), |t| {
        let mut counts = [0u64; 4];
        for line in chunks.get(t).copied().unwrap_or(&[]) {
            let bit = |i: usize| usize::from(line[i / 64].load(Relaxed) >> (i % 64) & 1 == 1);
            for field in (0..MINIMA - 1).step_by(5) {
                for cell in 0..4 {
                    counts[bit(field + MODE) + bit(field + cell)] += 1;
                }
            }
        }
        counts
    })?;
    Ok(counts.iter().fold([0; 4], |sum, counts| {
        std::array::from_fn(|i| sum[i] + counts[i])
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atm::moves;
    use crate::coord::cocsep;
    use crate::cubie::{CubieCube, Rng};
    use crate::gen::dfs::for_each_entry;
    use crate::metric::Metric;
    use crate::solver::Solver;
    use crate::tables::{h48_bytes, packed_class, packed_sym_to_rep, Cocsep};
    use std::collections::{HashMap, HashSet};

    /// Every eslot has a field of its own, and every msplit a group; the
    /// groups of a k are of (nearly) equal size.
    #[test]
    fn slots_and_groups() {
        let mut fields: Vec<u16> = (0..4096)
            .filter(|mask| (mask ^ 0xFFFusize).count_ones() == 4)
            .map(|mask| SLOTS[mask])
            .collect();
        fields.sort_unstable();
        fields.dedup();
        assert_eq!(fields.len(), 495);
        for slot in fields {
            let (line, bit, cell) = parts(slot.into());
            assert!(line < 5 && bit < MINIMA - 1 && bit.is_multiple_of(5) && cell == 0);
        }
        for (count, groups) in GROUP_COUNTS.into_iter().zip(&MSPLIT_GROUPS) {
            let mut sizes = vec![0; count];
            for mask in UNRANK8 {
                sizes[usize::from(groups[usize::from(mask)])] += 1;
            }
            let (least, most) = (N_MSPLIT / count, N_MSPLIT.div_ceil(count));
            assert!(sizes.iter().all(|size| (least..=most).contains(size)));
        }
    }

    /// The indices of a cube, one for each self-symmetry of its corners, are
    /// those of its h11 entries, and of the table.
    #[test]
    fn indices_of_cubes_and_entries() {
        // (Under Miri without symmetries, and few cubes.)
        let corners = if cfg!(miri) {
            Cocsep::truncated(1)
        } else {
            Cocsep::generate().unwrap()
        };
        let mut rng = Rng(5);
        for k in 0..=MAX_K {
            let shape = Shape::new(k);
            let end = (h48_bytes(k) / 64) << LINE_SHIFT;
            let mut variants = 0;
            for i in 0..if cfg!(miri) { 4 } else { 1000 } {
                let mut cube = Cube::from_cubie(&CubieCube::random(&mut rng));
                if i % 2 == 1 {
                    // (Near solved, more corners have symmetries.)
                    cube = (0..i % 8).fold(Cube::solved(), |cube, _| {
                        moves::apply(cube, rng.below_usize(moves::N_MOVES))
                    });
                }
                for_each_entry(&corners, cube, |entry, sym, self_sym| {
                    let index = shape.index_of_key(entry);
                    assert!(index < end);
                    let class = split_index(entry, 11).0;
                    let edges = cube.transform_edges(sym);
                    assert_eq!(index, shape.index(edges, self_sym, class));
                    if self_sym == 0 {
                        assert_eq!(index, shape.index(cube, sym, class));
                    } else {
                        variants += 1;
                    }
                });
            }
            assert!(cfg!(miri) || variants > 100, "{variants}");
        }
    }

    /// With the edges of any slices flipped, the solved cube has another entry
    /// than without: the superflip and its like are far from solved, but would
    /// have no bound.
    #[test]
    #[cfg_attr(miri, ignore = "Cocsep::generate is too slow under Miri")]
    fn flipped_slices_are_not_solved() {
        let corners = Cocsep::generate_metric(Metric::Atm).unwrap();
        for k in 0..=MAX_K {
            let shape = Shape::new(k);
            let index_of = |slices: usize| {
                let mut cube = CubieCube::SOLVED;
                for (i, flip) in cube.edge_orient.iter_mut().enumerate() {
                    *flip = u8::from(slices >> (i / 4) & 1 == 1);
                }
                let cube = Cube::from_cubie(&cube);
                let packed = corners.packed(cocsep(cube));
                shape.index(cube, packed_sym_to_rep(packed), packed_class(packed))
            };
            for slices in 1..1 << SLICES {
                assert_ne!(index_of(slices), index_of(0), "h{k}, slices {slices:03b}");
            }
        }
    }

    /// Up to k = 7, a half turn of a slice leads to the same entry. (If the
    /// corner class has symmetries, perhaps to that of another variant.)
    #[test]
    #[cfg_attr(miri, ignore = "Cocsep::generate is too slow under Miri")]
    fn slice_turns_share_entries() {
        let corners = Cocsep::generate_metric(Metric::Atm).unwrap();
        let mut rng = Rng(6);
        let mut turns = 0;
        for k in 0..=7 {
            let shape = Shape::new(k);
            let index_of = |cube| {
                let packed = corners.packed(cocsep(cube));
                shape.index(cube, packed_sym_to_rep(packed), packed_class(packed))
            };
            for _ in 0..500 {
                let cube = Cube::from_cubie(&CubieCube::random(&mut rng));
                let class = packed_class(corners.packed(cocsep(cube)));
                if corners.self_symmetries()[class] != 1 {
                    continue;
                }
                for axis in 0..moves::AXES {
                    // (The third move without a quarter turn: both faces.)
                    let turn = moves::PER_AXIS * axis + 2 + 4 * 2 - 1;
                    assert_eq!(index_of(moves::apply(cube, turn)), index_of(cube));
                    turns += 1;
                }
            }
        }
        assert!(turns > 10_000, "{turns}");
    }

    /// Tables with a small base against brute force.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn tables_match_brute_force() {
        check_tables(Metric::Atm);
        check_tables(Metric::Stm);
    }

    /// Check the depth of every entry within `base + 2` moves, by all
    /// sequences of so many.
    fn check_tables(metric: Metric) {
        /// (`last`: the axis last turned, `AXES` if it can be turned again.)
        fn walk(
            corners: &Cocsep,
            cube: Cube,
            last: usize,
            depth: u8,
            most: u8,
            depths: &mut HashMap<u64, u8>,
        ) {
            for_each_entry(corners, cube, |entry, _, _| {
                let known = depths.entry(entry).or_insert(depth);
                *known = depth.min(*known);
            });
            if depth < most {
                let stm = corners.metric() == Metric::Stm;
                let is_move = |&mv: &usize| {
                    mv / moves::PER_AXIS != last && moves::slice_cost(mv) <= 1 + u8::from(!stm)
                };
                for mv in (0..moves::N_MOVES).filter(is_move) {
                    let axis = if stm {
                        moves::AXES
                    } else {
                        mv / moves::PER_AXIS
                    };
                    walk(
                        corners,
                        moves::apply(cube, mv),
                        axis,
                        depth + 1,
                        most,
                        depths,
                    );
                }
            }
        }
        let corners = Cocsep::generate_metric(metric).unwrap();
        let base = 2;
        let mut entries = HashMap::new();
        walk(&corners, Cube::solved(), 3, 0, base + 2, &mut entries);
        for k in [0, 1, 3] {
            let shape = Shape::new(k);
            let mut depths: HashMap<u64, u8> = HashMap::new();
            for (&entry, &depth) in &entries {
                let least = depths.entry(shape.index_of_key(entry)).or_insert(depth);
                *least = depth.min(*least);
            }
            let depth_of = |index: u64| depths.get(&index).copied().unwrap_or(base + 3);
            let table = crate::generate_best_table(&corners, k, base, metric, 4, false).unwrap();
            let mut counts = [0u64; 4];
            let near_lines: HashSet<u64> = depths.keys().map(|x| x >> LINE_SHIFT).collect();
            // SAFETY: the table is no longer written.
            let words = unsafe { table.memory.words().unwrap() };
            for (line, words) in words.as_chunks::<LINE_WORDS>().0.iter().enumerate() {
                let line = line as u64;
                if !near_lines.contains(&line) {
                    assert!(words.iter().all(|word| word.load(Relaxed) == u64::MAX));
                    counts[2] += 4 * 99;
                    continue;
                }
                let entry = |field: u64, cell: u64| line << LINE_SHIFT | (5 * field) << 2 | cell;
                for cell in 0..4 {
                    let least = (0..99).map(|field| depth_of(entry(field, cell))).min();
                    for field in 0..99 {
                        let depth = depth_of(entry(field, cell));
                        let near = (0..4).any(|cell| depth_of(entry(field, cell)) <= base + 1);
                        let want = if depth <= base + 1 {
                            0
                        } else if near {
                            1
                        } else {
                            depth - base - 1
                        };
                        // SAFETY: an entry of the table.
                        let (code, minimum) = unsafe { code(table.ptr(), entry(field, cell)) };
                        assert_eq!(code, want, "h{k} line {line} field {field} cell {cell}");
                        assert!(code > 0 || Some(minimum) == least);
                        counts[usize::from(code)] += 1;
                    }
                }
            }
            assert_eq!(table.distribution().unwrap(), counts);
        }
    }

    /// The searches find solutions of the same lengths on a dense table as on
    /// an h48 one, and only ATM and STM searches take it.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn searches_on_dense_tables() {
        check_searches(Metric::Atm, 5);
        check_searches(Metric::Stm, 6);
    }

    fn check_searches(metric: Metric, base: u8) {
        let corners = Cocsep::generate_metric(metric).unwrap();
        let table = crate::generate_table_metric(&corners, 1, base, metric, 4, false).unwrap();
        let dense = crate::generate_best_table(&corners, 1, base, metric, 4, false).unwrap();
        let htm_corners = Cocsep::generate().unwrap();
        let solvers = [
            Solver::new(&corners, &table),
            Solver::new(&corners, &dense),
            Solver::new(&htm_corners, &dense),
        ];
        let mut rng = Rng(8);
        let cubes: Vec<CubieCube> = (0..30)
            .map(|i| {
                let moves: Vec<u8> = (0..i / 2).map(|_| rng.below_u8(18)).collect();
                CubieCube::SOLVED.apply_moves(&moves).unwrap()
            })
            .collect();
        let lengths = solvers.map(|solver| {
            assert_eq!(solver.metric(), metric);
            let lengths: Vec<usize> = cubes
                .iter()
                .map(|cube| {
                    let moves = solver.solve(cube).0.unwrap();
                    assert_eq!(cube.apply_moves(&moves).unwrap(), CubieCube::SOLVED);
                    metric.length(&moves)
                })
                .collect();
            let found = std::sync::Mutex::new(vec![0; cubes.len()]);
            let get = |i: usize| cubes.get(i).copied();
            crate::lanes::share::solve_all(&solver, &get, 3, 5, 2, &|i, moves, _, _| {
                found.lock().unwrap()[i] = metric.length(&moves.unwrap());
            })
            .unwrap();
            assert_eq!(found.into_inner().unwrap(), lengths);
            lengths
        });
        assert!(lengths.iter().all(|x| *x == lengths[0]));
        for search in Metric::ALL {
            let solver = Solver::with_metric(&corners, &dense, search);
            assert_eq!(solver.is_ok(), search == metric || search == Metric::Stm);
        }
    }
}
