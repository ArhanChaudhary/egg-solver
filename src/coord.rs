//! Coordinates: the numbers that index the pruning tables.
//!
//! A pruning table stores, for each value of a coordinate (a function of
//! the cube state), a lower bound on the number of moves to solve any cube
//! with that value. The H48 coordinates (from nissy and cube48opt):
//!
//! * cocsep: corner orientation (3^7) x corner tetrad separation: which 4
//!   of the 8 positions hold the corners `UFL UBR DFR DBL` (C(8,4) = 70;
//!   half turns keep these 4 among themselves). Reduced by the 48
//!   symmetries to 3393 classes.
//! * msplit: which 4 of the 8 non-E-slice positions hold S-slice edges (70).
//! * eo: edge orientation (2^11; the 12th flip follows from the others).
//! * eslot: which 4 positions hold E-slice edges (C(12,4) = 495 values),
//!   packed into 512 slots so that slots 64k and 64k+1 are free for a 4-bit
//!   group minimum.
//!
//! The full h11 key (computed after conjugating the cube by the symmetry
//! that maps its corners to the class representative) is
//! `X = ((class * 70 + msplit) << 20) | (eo11 << 9) | eslot`. The table
//! `hk` (k = 0..=11) keeps only the top `k` eo bits: its index is
//! `((X >> (11 - k)) & !0x1FF) | (X & 0x1FF)` (cube48opt's layout).
//!
//! The hot path (`cocsep_x3`, `index_sym`) reads the cube's bytes with
//! `pext` (gather the bits under a mask) and `movemask` (gather the top bit
//! of each byte), then looks the parts up in small tables.

use crate::simd::Cube;
#[cfg(backend = "x86")]
use std::arch::x86_64::{
    _mm256_movemask_epi8, _mm256_permute4x64_epi64, _mm256_shuffle_epi8, _mm256_slli_epi16,
    _mm256_xor_si256, _pext_u32,
};
// The portable backend's versions of the parts that use BMI2 and movemasks
// here (same results; see `portable/coord.rs`).
#[cfg(not(backend = "x86"))]
pub use crate::simd::coord::edge_masks;
#[cfg(not(backend = "x86"))]
pub(crate) use crate::simd::coord::edge_masks_sym;
#[cfg(not(backend = "x86"))]
use crate::simd::coord::{corner_fields, edge_parts_sym_raw, pext12, pext_contiguous};

/// Corner orientations (the 8th follows from the others).
pub const N_CO: usize = 2187;
/// Corner tetrad separations.
pub const N_CSEP: usize = 70;
/// cocsep coordinates: 153090.
pub const N_COCSEP: usize = N_CO * N_CSEP;
/// Symmetry classes of cocsep coordinates.
pub const N_CLASSES: usize = 3393;
/// msplit values.
pub const N_MSPLIT: usize = 70;
/// Edge orientations (11 bits).
pub const N_EO: usize = 2048;
/// eslot slots (495 used).
pub const N_SLOTS: usize = 512;

/// Binomial coefficient `n` choose `k` (for small `n`: no overflow checks).
const fn binomial(n: u32, k: u32) -> u32 {
    if k > n {
        return 0;
    }
    let mut result = 1;
    let mut i = 0;
    while i < k {
        // (Exact: a product of i + 1 consecutive numbers is divisible by (i + 1)!.)
        result = result * (n - i) / (i + 1);
        i += 1;
    }
    result
}

/// Colexicographic rank of a bit mask among the masks with as many set
/// bits: the sum of `binomial(p, j)` over its `j`-th set bit `p`.
const fn colex_rank(mask: u32) -> u32 {
    let mut rank = 0;
    let mut ones = 0;
    let mut bit = 0;
    while bit < 32 {
        if mask >> bit & 1 == 1 {
            ones += 1;
            rank += binomial(bit, ones);
        }
        bit += 1;
    }
    rank
}

/// E-slice mask -> slot, and slot -> mask: masks in descending order fill
/// slots 2..510, skipping slots 64k and 64k+1 (reserved for the group
/// minimum).
const fn eslot_tables() -> ([u16; 4096], [u16; 512]) {
    let mut slot_of = [0xFFFFu16; 4096];
    let mut mask_of = [0u16; 512];
    let mut slot: u16 = 2;
    let mut mask: u16 = 4096;
    while mask > 0 {
        mask -= 1;
        if mask.count_ones() == 4 {
            slot_of[mask as usize] = slot;
            mask_of[slot as usize] = mask;
            if (slot + 1).is_multiple_of(64) {
                slot += 3;
            } else {
                slot += 1;
            }
        }
    }
    (slot_of, mask_of)
}
const ESLOT_TABLES: ([u16; 4096], [u16; 512]) = eslot_tables();

/// Rank (0..70) of each 8-bit mask with 4 set bits; 0xFF for other masks.
#[expect(
    clippy::cast_possible_truncation,
    reason = "ranks of 8-bit masks are below 70 (no `try_from` in const fns)"
)]
const fn rank8_table() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut mask: u8 = 0;
    loop {
        table[mask as usize] = if mask.count_ones() == 4 {
            colex_rank(mask as u32) as u8
        } else {
            0xFF
        };
        if mask == u8::MAX {
            return table;
        }
        mask += 1;
    }
}

/// The mask of each rank of `rank8_table`.
const fn unrank8_table() -> [u8; 70] {
    let mut table = [0u8; 70];
    let mut mask: u8 = 0;
    loop {
        if mask.count_ones() == 4 {
            table[colex_rank(mask as u32) as usize] = mask;
        }
        if mask == u8::MAX {
            return table;
        }
        mask += 1;
    }
}

/// Compile-time copy of `ESLOT` (consts cannot read statics).
pub(crate) const ESLOT_CONST: [u16; 4096] = ESLOT_TABLES.0;
/// Compile-time copy of `RANK8`.
pub(crate) const RANK8_CONST: [u8; 256] = rank8_table();
/// eslot of each E-slice position mask (12 bits).
pub static ESLOT: [u16; 4096] = ESLOT_CONST;
/// E-slice position mask of each eslot.
pub static SLOT_EMASK: [u16; 512] = ESLOT_TABLES.1;
/// Rank of each 8-bit mask with 4 set bits (tetrads, msplit).
pub static RANK8: [u8; 256] = RANK8_CONST;
/// Inverse of `RANK8`.
pub static UNRANK8: [u8; 70] = unrank8_table();

// ---------------------------------------------------------------------------
// What the `HOT_TABLES` of both backends (`simd.rs`, `portable`) hold
// ---------------------------------------------------------------------------

/// Base-3 value of corner orientations given as 2-bit fields (as gathered by
/// `pext`), the lowest one worth `unit`.
const fn co_rank_table<const N: usize>(unit: u32) -> [u32; N] {
    let mut table = [0; N];
    let mut i = 0;
    while i < N {
        let mut fields = i;
        let mut value = unit;
        while fields > 0 {
            table[i] += (fields & 3) as u32 * value;
            fields >>= 2;
            value *= 3;
        }
        i += 1;
    }
    table
}

const fn times3<const N: usize>(mut table: [u32; N]) -> [u32; N] {
    let mut i = 0;
    while i < N {
        table[i] *= 3;
        i += 1;
    }
    table
}

/// cocsep part of the orientations of corners 0..4 (each step is worth
/// `N_CSEP` tetrad ranks).
pub(crate) const CO_LOW: [u32; 256] = co_rank_table(N_CSEP as u32);
/// cocsep part of the orientations of corners 4..7 (3^4 times higher).
pub(crate) const CO_HIGH: [u32; 64] = co_rank_table(81 * N_CSEP as u32);
/// `CO_LOW`, `CO_HIGH` and `RANK8` times 3: the byte offset of a packed
/// cocsep entry (`cocsep_x3`).
pub(crate) const CO_LOW_X3: [u32; 256] = times3(CO_LOW);
pub(crate) const CO_HIGH_X3: [u32; 64] = times3(CO_HIGH);
pub(crate) const TETRADS_X3: [u8; 256] = {
    let mut table = RANK8_CONST;
    let mut i = 0;
    while i < 256 {
        // (Only masks of 4 corners occur; the others keep the 0xFF marker.)
        if table[i] != 0xFF {
            table[i] *= 3;
        }
        i += 1;
    }
    table
};
/// `ESLOT` indexed by the complement (in 12 bits) of the mask.
pub(crate) const ESLOT_COMPLEMENT: [u16; 4096] = {
    let mut table = [0; 4096];
    let mut mask = 0;
    while mask < 4096 {
        table[mask] = ESLOT_CONST[mask ^ 0xFFF];
        mask += 1;
    }
    table
};

/// Properties of each move that the searches look up.
pub(crate) struct ByMove {
    /// `mv % 3`.
    pub(crate) kind: [u8; 18],
    /// All moves but those of the move's face.
    pub(crate) keep: [u32; 18],
    /// All ones for the clockwise quarter turns, else 0.
    pub(crate) x_mask: [u32; 18],
    /// `metric::move_cost` in QTM.
    pub(crate) qtm_cost: [u8; 18],
    /// `solver::ALLOWED_AFTER` of the move's face.
    pub(crate) allowed_after: [u32; 18],
}

pub(crate) const BY_MOVE: ByMove = {
    let mut table = ByMove {
        kind: [0; 18],
        keep: [0; 18],
        x_mask: [0; 18],
        qtm_cost: [0; 18],
        allowed_after: [0; 18],
    };
    let mut mv = 0u8;
    while mv < 18 {
        let (i, face) = (mv as usize, mv / 3);
        table.kind[i] = mv % 3;
        table.keep[i] = !(7 << (3 * face));
        table.x_mask[i] = if mv.is_multiple_of(3) { !0 } else { 0 };
        table.qtm_cost[i] = crate::metric::move_cost(true, mv);
        table.allowed_after[i] = crate::solver::ALLOWED_AFTER_CONST[face as usize];
        mv += 1;
    }
    table
};

/// The corner bits of a cube: the orientations of corners 0..7 (2 bits
/// each, 14 bits) and the tetrad mask (8 bits), by two `pext`s.
#[cfg(backend = "x86")]
#[inline(always)]
fn corner_fields(cube: Cube) -> (u64, u64) {
    let corners = cube.corners_u64();
    let (co_fields, tetrads): (u64, u64);
    unsafe {
        let tabs = &crate::simd::HOT_TABLES;
        // (Miri cannot run inline asm: the same pexts as intrinsics.)
        #[cfg(miri)]
        {
            co_fields = std::arch::x86_64::_pext_u64(corners, tabs.co_pext_mask);
            tetrads = std::arch::x86_64::_pext_u64(corners, tabs.tetrad_pext_mask);
        }
        // (The masks are memory operands: no 64-bit immediates to load;
        // +1.7% when added, part of m4-micro's +7.7% at 48T.)
        #[cfg(not(miri))]
        std::arch::asm!(
            "pext {co2}, {x}, qword ptr [{t} + {oc}]",
            "pext {sep}, {x}, qword ptr [{t} + {os}]",
            co2 = out(reg) co_fields,
            sep = lateout(reg) tetrads,
            x = in(reg) corners,
            t = in(reg) tabs,
            oc = const std::mem::offset_of!(crate::simd::HotTables, co_pext_mask),
            os = const std::mem::offset_of!(crate::simd::HotTables, tetrad_pext_mask),
            options(pure, readonly, nostack, preserves_flags)
        );
        // (A range hint, not an index here: the lookups of `cocsep` and
        // `cocsep_x3` are unchecked already.)
        std::hint::assert_unchecked(co_fields < 1 << 14 && tetrads < 1 << 8);
    }
    (co_fields, tetrads)
}

/// cocsep coordinate in 0..153090.
#[must_use]
#[inline(always)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "hot path: `usize` is 64 bits and the pext results are below 2^14"
)]
pub fn cocsep(cube: Cube) -> usize {
    let (co_fields, tetrads) = corner_fields(cube);
    unsafe {
        let tabs = &crate::simd::HOT_TABLES;
        (*tabs.co_low.get_unchecked((co_fields & 0xFF) as usize)
            + *tabs.co_high.get_unchecked((co_fields >> 8) as usize)
            + u32::from(*tabs.rank8.get_unchecked(tetrads as usize))) as usize
    }
}

/// Two parts of `3 * cocsep(cube)` (the byte offset of its packed entry),
/// that of the orientations and that of the tetrads, from tables scaled by 3
/// (no multiply on the index path; part of m6-micro's index patch: +0.7% at
/// 1T, -0.4% at 48T). (Not summed: one can join the table's address
/// meanwhile, and the load adds the other.)
#[must_use]
#[inline(always)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "hot path: `usize` is 64 bits and the pext results are below 2^14"
)]
pub fn cocsep_x3(cube: Cube) -> (usize, usize) {
    let (co_fields, tetrads) = corner_fields(cube);
    // SAFETY: the fields index tables of all their values (8, 6 and 8 bits).
    unsafe {
        let tabs = &crate::simd::HOT_TABLES;
        let orientations = *tabs.co_low_x3.get_unchecked((co_fields & 0xFF) as usize)
            + *tabs.co_high_x3.get_unchecked((co_fields >> 8) as usize);
        let tetrads = *tabs.tetrads_x3.get_unchecked(tetrads as usize);
        (orientations as usize, usize::from(tetrads))
    }
}

/// Edge masks: (E-slice positions, S-slice positions, flipped edges), 12
/// bits each.
#[cfg(backend = "x86")]
#[must_use]
#[inline(always)]
pub fn edge_masks(cube: Cube) -> (u32, u32, u32) {
    // (Shifting a bit of each byte into the top bit lets `movemask` gather
    // it; edges are bytes 16..28.)
    let mask = |bits: i32| (bits.cast_unsigned() >> 16) & 0xFFF;
    unsafe {
        (
            mask(_mm256_movemask_epi8(_mm256_slli_epi16(cube.0, 4))),
            mask(_mm256_movemask_epi8(_mm256_slli_epi16(cube.0, 5))),
            mask(_mm256_movemask_epi8(_mm256_slli_epi16(cube.0, 3))),
        )
    }
}

/// Edge part of the h11 key of an (already transformed) cube:
/// `(msplit << 20) | (eo11 << 9) | eslot`.
#[must_use]
#[inline(always)]
#[cfg_attr(not(backend = "x86"), allow(unused_unsafe))]
pub fn edge_key(cube: Cube) -> u64 {
    let (e_slice, s_slice, flips) = edge_masks(cube);
    unsafe {
        // (msplit ranks the S-slice positions among the non-E positions.)
        #[cfg(backend = "x86")]
        let s_among_non_e = _pext_u32(s_slice, !e_slice & 0xFFF);
        #[cfg(not(backend = "x86"))]
        let s_among_non_e = pext12(s_slice, !e_slice & 0xFFF);
        let msplit = u64::from(RANK8[s_among_non_e as usize]);
        let eslot = u64::from(ESLOT[e_slice as usize]);
        (msplit << 20) | (u64::from(flips >> 1) << 9) | eslot
    }
}

/// Edge part of the h11 key of `cube` conjugated by symmetry `sym`; equals
/// `edge_key(cube.transform_edges(sym))`. Only the edge classes and
/// orientations of the conjugate are built: one shuffle classifies each
/// piece `p` as `T[p]` (E/S flags, eo of T), xor adds the cube's eo and
/// Tinv's (by source position: one three-way xor), and a second shuffle
/// applies the position permutation `Tinv`. (Instead of a full
/// conjugation: +5.5% at 48T when added, edge-conj.)
#[must_use]
#[inline(always)]
pub fn edge_key_sym(cube: Cube, sym: usize) -> Option<u64> {
    let (msplit, eo11, eslot) = edge_parts_sym(cube, sym)?;
    Some((msplit << 20) | (eo11 << 9) | eslot)
}

/// (msplit, eo11, eslot) of `cube` conjugated by `sym` (see `edge_key_sym`).
#[must_use]
#[inline(always)]
pub fn edge_parts_sym(cube: Cube, sym: usize) -> Option<(u64, u64, u64)> {
    if sym >= 48 {
        return None;
    }
    let (msplit, eo_bits, eslot) = edge_parts_sym_raw(cube, sym);
    Some((msplit, u64::from(eo_bits >> 17), eslot))
}

/// `edge_parts_sym` with the eo part unshifted: the eo of edges 0..11 in
/// bits 16..28 (the other bits are unspecified).
#[cfg(backend = "x86")]
#[inline(always)]
fn edge_parts_sym_raw(cube: Cube, sym: usize) -> (u64, u32, u64) {
    let (s_slice, eo_bits, non_e) = edge_masks_sym(cube, sym);
    let tabs = &crate::simd::HOT_TABLES;
    // SAFETY: a mask of 12 bits, and one of as many as that has set (8), in
    // tables of all of them.
    let (msplit, eslot) = unsafe {
        (
            u64::from(*tabs.rank8.get_unchecked(among(s_slice, non_e))),
            u64::from(*tabs.eslot_complement.get_unchecked(non_e as usize)),
        )
    };
    (msplit, eo_bits, eslot)
}

/// The bits of `mask` at the set bits of `positions` (12 bits), together.
#[inline(always)]
pub(crate) fn among(mask: u32, positions: u32) -> usize {
    // SAFETY: BMI2 is enabled (the x86 backend requires it).
    #[cfg(backend = "x86")]
    let bits = unsafe { _pext_u32(mask, positions) };
    #[cfg(not(backend = "x86"))]
    let bits = pext12(mask, positions);
    bits as usize
}

/// Of `cube` conjugated by symmetry `sym`: the positions of the S-slice
/// pieces (the low 12 bits; the others are unspecified), the eo as in
/// `edge_parts_sym_raw` and the positions of the pieces that are not of the
/// E-slice (12 bits). The edges go through both lanes, the lower one with the
/// S-slice flag of each piece in bit 7, the upper one with that of not being
/// of the E-slice: one movemask gives both masks.
#[cfg(backend = "x86")]
#[inline(always)]
pub(crate) fn edge_masks_sym(cube: Cube, sym: usize) -> (u32, u32, u32) {
    unsafe {
        let tabs = &crate::simd::HOT_TABLES;
        let entry = tabs.sym_edges.get_unchecked(sym);
        let classify = crate::simd::load(&entry.classes);
        let positions = crate::simd::load(&entry.perm);
        // Tinv's eo (by source position) is folded into the xor that adds
        // the cube's eo: one vpternlog, and no xor after the position
        // shuffle (part of m7's µop stack: +1.5% at 1T averaged over code
        // offsets, even at 48T).
        let position_eo = crate::simd::load(&entry.perm_eo);
        // (Ready long before `entry`, whose symmetry comes from the corners.)
        let edges = _mm256_permute4x64_epi64::<0xEE>(cube.0);
        let classes = _mm256_xor_si256(
            _mm256_xor_si256(_mm256_shuffle_epi8(classify, edges), edges),
            position_eo,
        );
        let conj = _mm256_shuffle_epi8(classes, positions);
        // S-slice positions in bits 0..12, the non-E ones in bits 16..28.
        let masks = _mm256_movemask_epi8(conj).cast_unsigned();
        let eo_bits = _mm256_movemask_epi8(_mm256_slli_epi16(conj, 3)).cast_unsigned();
        (masks, eo_bits, masks >> 16)
    }
}

/// What `index_sym` needs of a table's `k`: the weights of a class and of
/// an msplit value in the index, `70 << (k + 9)` and `1 << (k + 9)`, and the
/// top `k` eo bits, `((1 << k) - 1) << (28 - k)`. (Memory operands of
/// multiplies and a pext: no variable shift counts to keep in registers;
/// part of m6-micro's index patch.)
#[derive(Clone, Copy)]
pub(crate) struct IndexShape {
    class_mul: u64,
    msplit_mul: u64,
    eo_mask: u32,
}

impl IndexShape {
    /// The shape of `hk` indices (`k` at most 11).
    pub(crate) const fn new(k: u32) -> IndexShape {
        IndexShape {
            class_mul: (N_MSPLIT as u64) << (k + 9),
            msplit_mul: 1 << (k + 9),
            eo_mask: u32::MAX.unbounded_shr(32 - k) << (28 - k),
        }
    }
}

/// `index_from_parts(class, edge_parts_sym(cube, sym), k)` for `shape` =
/// `IndexShape::new(k)`. (The index straight from the parts: part of
/// packed-cocsep's +2.8% at 48T.) The msplit is known last: one multiply and
/// one addition follow it, the rest is summed before.
#[must_use]
#[inline(always)]
pub(crate) fn index_sym(cube: Cube, sym: usize, class: usize, shape: IndexShape) -> u64 {
    let (msplit, eo_bits, eslot) = edge_parts_sym_raw(cube, sym);
    // SAFETY: BMI2 is enabled (the x86 backend requires it).
    #[cfg(backend = "x86")]
    let eo = u64::from(unsafe { _pext_u32(eo_bits, shape.eo_mask) });
    #[cfg(not(backend = "x86"))]
    let eo = u64::from(pext_contiguous(eo_bits, shape.eo_mask));
    // (`|`, not `+`: LLVM reorders a sum of three, and the msplit's product
    // would not be added last.)
    let rest = (class as u64 * shape.class_mul) | (eo << 9) | eslot;
    msplit * shape.msplit_mul + rest
}

/// hk index of class `class` and edge parts `(msplit, eo11, eslot)`; equals
/// `reduce_key((class * 70 + msplit) << 20 | eo11 << 9 | eslot, k)` but with
/// a shorter dependency chain from msplit.
#[must_use]
#[inline(always)]
pub fn index_from_parts(class: usize, parts: (u64, u64, u64), k: u32) -> u64 {
    let (msplit, eo11, eslot) = parts;
    let row = class as u64 * N_MSPLIT as u64 + msplit;
    (row << (k + 9)) | ((eo11 >> (11 - k)) << 9) | eslot
}

/// Full h11 key from a corner class and transformed edges.
#[must_use]
#[inline(always)]
pub fn h11_key(class: usize, edges: Cube) -> u64 {
    ((class as u64 * N_MSPLIT as u64) << 20) + edge_key(edges)
}

/// Reduce an h11 key to an hk index (drop the low `11 - k` eo bits).
#[must_use]
#[inline(always)]
pub fn reduce_key(key: u64, k: u32) -> u64 {
    ((key >> (11 - k)) & !0x1FF) | (key & 0x1FF)
}

/// Inverse of `reduce_key` for k in {0, 11}: (class, h11 edge key).
#[must_use]
#[inline(always)]
pub fn split_index(index: u64, k: u32) -> (usize, u64) {
    let eslot = index & 0x1FF;
    let rest = index >> 9;
    let eo = (rest & u64::MAX.unbounded_shr(64 - k)) << (11 - k);
    let row = rest >> k;
    let class = (row / N_MSPLIT as u64) as usize;
    let msplit = row % N_MSPLIT as u64;
    (class, (msplit << 20) | (eo << 9) | eslot)
}

/// A cube with the corners of `corners` and the edges of an h11 edge key:
/// some cube of that coordinate.
#[must_use]
pub fn cube_from_edge_key(corners: Cube, edge_key: u64) -> Option<Cube> {
    let eslot = (edge_key & 0x1FF) as usize;
    if edge_key >> 20 >= N_MSPLIT as u64 || SLOT_EMASK[eslot] == 0 {
        return None;
    }
    Some(cube_from_edge_key_internal(corners, edge_key))
}

/// Internal inverse for an existing coordinate (a real slot, msplit < 70).
#[inline]
pub(crate) fn cube_from_edge_key_internal(corners: Cube, edge_key: u64) -> Cube {
    let eslot = (edge_key & 0x1FF) as usize;
    let eo11 = (edge_key >> 9) & 0x7FF;
    let msplit = (edge_key >> 20) as usize;
    // (The 12th flip makes the number of flips even.)
    let eo12 = (eo11 << 1) | u64::from(eo11.count_ones() & 1);
    let flips = u128::from(flip_bytes(eo12 & 0xFF)) | u128::from(flip_bytes(eo12 >> 8)) << 64;
    corners.with_edges(
        &SLICE_EDGES[msplit],
        &SLICE_POSITIONS[eslot],
        flips.to_le_bytes(),
    )
}

/// The flip bit of an edge byte (0x10) in byte i for each bit i of `bits`
/// (8 bits).
#[inline(always)]
const fn flip_bytes(bits: u64) -> u64 {
    // Bit j of the low seven lands at j + 7i for each i, at most once
    // anywhere: byte i keeps bit j = i.
    let low = (bits & 0x7F).wrapping_mul(0x0002_0408_1020_4081) & 0x0001_0101_0101_0101;
    (low | (bits >> 7) << 56) << 4
}

/// By msplit: the edges at the non-E-slice positions in order (S-slice
/// edges 4..8 and M-slice edges 0..4, each in order), then the E-slice's.
static SLICE_EDGES: [[u8; 16]; N_MSPLIT] = {
    let masks = unrank8_table();
    let mut table = [[0, 0, 0, 0, 0, 0, 0, 0, 8, 9, 10, 11, 0, 0, 0, 0]; N_MSPLIT];
    let mut msplit = 0;
    while msplit < N_MSPLIT {
        let (mut next_s, mut next_m) = (4, 0);
        let mut i = 0;
        while i < 8 {
            if (masks[msplit] >> i) & 1 == 1 {
                table[msplit][i] = next_s;
                next_s += 1;
            } else {
                table[msplit][i] = next_m;
                next_m += 1;
            }
            i += 1;
        }
        msplit += 1;
    }
    table
};

/// By eslot: which byte of `SLICE_EDGES` each edge position takes (12, a 0,
/// for the bytes after the edges).
static SLICE_POSITIONS: [[u8; 16]; 512] = {
    let masks = ESLOT_TABLES.1;
    let mut table = [[12; 16]; 512];
    let mut eslot = 0;
    while eslot < 512 {
        let (mut next_e, mut next_other) = (8, 0);
        let mut position = 0;
        while position < 12 {
            if (masks[eslot] >> position) & 1 == 1 {
                table[eslot][position] = next_e;
                next_e += 1;
            } else {
                table[eslot][position] = next_other;
                next_other += 1;
            }
            position += 1;
        }
        eslot += 1;
    }
    table
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::*;

    #[test]
    fn rank_tables() {
        assert_eq!(binomial(12, 4), 495);
        let mut seen = vec![false; 512];
        for m in 0..4096u32 {
            if m.count_ones() == 4 {
                let r = usize::from(ESLOT[m as usize]);
                assert!(r < 511 && r % 64 >= 2 && !seen[r]);
                seen[r] = true;
                assert_eq!(u32::from(SLOT_EMASK[r]), m);
            }
        }
        assert_eq!(seen.iter().filter(|&&x| x).count(), 495);
        for m in 0..256u32 {
            if m.count_ones() == 4 {
                assert_eq!(u32::from(UNRANK8[usize::from(RANK8[m as usize])]), m);
            }
        }
    }

    #[test]
    fn edge_key_sym_matches() {
        let mut rng = Rng(13);
        // (Fewer under Miri, which is slow.)
        for _ in 0..if cfg!(miri) { 20 } else { 500 } {
            let c = Cube::from_cubie(&CubieCube::random(&mut rng));
            for t in 0..48 {
                let ek = edge_key(c.transform_edges(t));
                assert_eq!(edge_key_sym(c, t), Some(ek));
                for k in 0..=11 {
                    let x = ((1234 * N_MSPLIT as u64) << 20) + ek;
                    assert_eq!(
                        index_from_parts(1234, edge_parts_sym(c, t).unwrap(), k),
                        reduce_key(x, k)
                    );
                }
            }
        }
    }

    #[test]
    fn cocsep_x3_is_3_cocsep() {
        let mut rng = Rng(17);
        for _ in 0..2000 {
            let c = Cube::from_cubie(&CubieCube::random(&mut rng));
            let (orientations, tetrads) = cocsep_x3(c);
            assert_eq!(orientations + tetrads, 3 * cocsep(c));
        }
    }

    /// The edges of a decoded key: each slice's in order, by position.
    #[test]
    fn decoded_edges_are_in_order() {
        let mut rng = Rng(31);
        let corners = Cube::from_cubie(&CubieCube::random(&mut rng));
        let step = if cfg!(miri) { 37 } else { 1 };
        for (msplit, &split) in (0u64..).zip(&UNRANK8) {
            for (eslot, &e_slice) in (0u64..).zip(&SLOT_EMASK).step_by(step) {
                if e_slice == 0 {
                    continue;
                }
                let eo11 = rng.next_u64() & 0x7FF;
                let flips = (eo11 << 1) | u64::from(eo11.count_ones() & 1);
                let mut want = corners.to_bytes();
                let (mut next_e, mut next_s, mut next_m) = (8, 4, 0);
                let mut others = 0;
                for position in 0..12 {
                    let next = if (e_slice >> position) & 1 == 1 {
                        &mut next_e
                    } else {
                        others += 1;
                        if (split >> (others - 1)) & 1 == 1 {
                            &mut next_s
                        } else {
                            &mut next_m
                        }
                    };
                    want[16 + position] = *next | u8::from((flips >> position) & 1 == 1) << 4;
                    *next += 1;
                }
                let key = (msplit << 20) | (eo11 << 9) | eslot;
                let got = cube_from_edge_key_internal(corners, key).to_bytes();
                assert_eq!(got, want, "{key:#x}");
            }
        }
    }

    #[test]
    fn edge_key_roundtrip() {
        let mut rng = Rng(11);
        for _ in 0..1000 {
            let c = Cube::from_cubie(&CubieCube::random(&mut rng));
            let ek = edge_key(c);
            let d = cube_from_edge_key(c, ek).unwrap();
            assert_eq!(edge_key(d), ek);
            assert!(ek < (N_MSPLIT << 20) as u64);
            for k in [0, 11] {
                let x = h11_key(17, c);
                let (cl, ek2) = split_index(reduce_key(x, k), k);
                assert_eq!(cl, 17);
                if k == 11 {
                    assert_eq!(ek2, ek);
                } else {
                    assert_eq!(ek2, ek & !(0x7FF << 9));
                }
            }
        }
    }
}
