//! The dense layout of ATM tables (`tables::Codes::Dense`): in the bytes of
//! hk, 1.6 times as many entries, each the minimum over fewer cosets.
//!
//! ATM depths lie close together: in h7 of base 7, 94% of the entries are 9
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
//! and the corner depth give a bound, else a bound of `base + 1 + code`.
//!
//! A line of 64 bytes has 99 fields and, in its last two bytes, four minima.
//! A row, five lines, has a field for each of the 495 eslots. Rows are
//! indexed by the corner class, a group of msplits and the eo bits, whose
//! lowest two are the cell number.
//!
//! Which cosets share an entry: those whose msplits are of a group (ten
//! msplits of the 70 up to k = 7). Cosets that differ in msplit alone are at
//! more similar depths than those that differ in eo alone (of which hk merges
//! 16 at k = 7), so that fewer entries have a near coset. Below k = 7 the low
//! eo bits are dropped too, `7 - k` of them.

use crate::coord::{
    edge_masks_sym, eo_under, split_index, ESLOT_CONST, N_MSPLIT, RANK8_CONST, SLOT_EMASK, UNRANK8,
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

/// The group of each msplit, by its mask of 8 bits, for each of
/// `GROUP_COUNTS`.
///
/// The msplits are ordered by which of positions 0 to 2 are of the S-slice
/// (none like all of them), and cut into groups of equal size: ten each make
/// up the seven classes of that. (On 32 corner classes in ATM, 46.1% of the
/// entries of h7 are then at least 10, 45.5% to 46.0% with another three
/// positions, 45.5% in the order of `coord::RANK8`.)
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
    /// The eo bits used, in `edge_masks_sym`'s eo part.
    eo_mask: u32,
    /// Of `MSPLIT_GROUPS`.
    groups: &'static [u8; 256],
}

impl Shape {
    /// The layout in the bytes of hk (for k above `MAX_K`: that of `MAX_K`).
    pub(crate) fn new(k: u32) -> Shape {
        // 112 * 2^k entries per class and eslot: eo cells times groups.
        let k = k.min(MAX_K);
        let eo_bits = (k + 4).min(11);
        let i = (k + 4 - eo_bits) as usize;
        let group_mul = (ROW_LINES << LINE_SHIFT) << (eo_bits - 2);
        Shape {
            class_mul: group_mul * GROUP_COUNTS[i] as u64,
            group_mul,
            eo_mask: u32::MAX.unbounded_shr(32 - eo_bits) << (28 - eo_bits),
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
        let s_slice = UNRANK8.get(field(20, 0x7F)).copied().unwrap_or(0);
        let e_slice = SLOT_EMASK[field(0, 0x1FF)];
        // (Edge 0's flip, bit 16, is in no index.)
        let eo_bits = ((edges >> 9 & 0x7FF) as u32) << 17;
        self.index_of(
            class,
            (s_slice.into(), eo_bits, usize::from(e_slice ^ 0xFFF)),
        )
    }

    #[inline(always)]
    fn index_of(&self, class: usize, edges: (usize, u32, usize)) -> u64 {
        let (s_slice, eo_bits, non_e) = edges;
        let eo = eo_under(eo_bits, self.eo_mask);
        // SAFETY: masks of 12 and of 8 bits, in tables of all of them.
        let (slot, group) = unsafe {
            (
                u64::from(*SLOTS.get_unchecked(non_e)),
                u64::from(*self.groups.get_unchecked(s_slice)),
            )
        };
        // (The msplit is known last: one multiply and one addition follow.)
        let rest =
            class as u64 * self.class_mul + (eo >> 2) * (ROW_LINES << LINE_SHIFT) + (slot | eo & 3);
        group * self.group_mul + rest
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
    use crate::cubie::{CubieCube, Rng};
    use crate::gen::dfs::for_each_entry;
    use crate::metric::Metric;
    use crate::solver::Solver;
    use crate::tables::{h48_bytes, Cocsep};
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

    /// The index of a cube is that of its h11 entry, and of the table.
    #[test]
    fn indices_of_cubes_and_entries() {
        let corners = Cocsep::generate().unwrap();
        let mut rng = Rng(5);
        for k in 0..=MAX_K {
            let shape = Shape::new(k);
            let end = (h48_bytes(k) / 64) << LINE_SHIFT;
            for _ in 0..500 {
                let cube = Cube::from_cubie(&CubieCube::random(&mut rng));
                let mut first = None;
                for_each_entry(&corners, cube, |entry, sym, self_sym| {
                    let index = shape.index_of_key(entry);
                    assert!(index < end);
                    if self_sym == 0 {
                        let class = split_index(entry, 11).0;
                        first = Some((index, shape.index(cube, sym, class)));
                    }
                });
                let (index, of_cube) = first.unwrap();
                assert_eq!(index, of_cube);
            }
        }
    }

    /// Tables with a small base against brute force: the depth of every entry
    /// within `base + 2` moves, by all sequences of so many.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn tables_match_brute_force() {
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
                for mv in (0..moves::N_MOVES).filter(|mv| mv / moves::PER_AXIS != last) {
                    let axis = mv / moves::PER_AXIS;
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
        let corners = Cocsep::generate_metric(Metric::Atm).unwrap();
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
            let table = crate::generate_dense_table(&corners, k, base, 4, false).unwrap();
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
    /// an h48 one, and only ATM searches take it.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn searches_on_dense_tables() {
        let corners = Cocsep::generate_metric(Metric::Atm).unwrap();
        let table = crate::generate_table_metric(&corners, 1, 5, Metric::Atm, 4, false).unwrap();
        let dense = crate::generate_dense_table(&corners, 1, 5, 4, false).unwrap();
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
            assert_eq!(solver.metric(), Metric::Atm);
            let lengths: Vec<usize> = cubes
                .iter()
                .map(|cube| {
                    let moves = solver.solve(cube).0.unwrap();
                    assert_eq!(cube.apply_moves(&moves).unwrap(), CubieCube::SOLVED);
                    Metric::Atm.length(&moves)
                })
                .collect();
            let found = std::sync::Mutex::new(vec![0; cubes.len()]);
            let get = |i: usize| cubes.get(i).copied();
            crate::lanes::share::solve_all(&solver, &get, 3, 5, 2, &|i, moves, _, _| {
                found.lock().unwrap()[i] = Metric::Atm.length(&moves.unwrap());
            })
            .unwrap();
            assert_eq!(found.into_inner().unwrap(), lengths);
            lengths
        });
        assert!(lengths.iter().all(|x| *x == lengths[0]));
        for metric in Metric::ALL {
            let solver = Solver::with_metric(&corners, &dense, metric);
            assert_eq!(solver.is_ok(), metric == Metric::Atm);
        }
    }
}
