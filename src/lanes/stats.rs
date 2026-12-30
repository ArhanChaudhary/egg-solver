//! Statistics of the lookups below a job's root children, and their 8-bit codes:
//! the order of jobs and children in the next iteration.

/// `ChildOrder::codes` of a run's root child whose statistic is 0, i.e.
/// without a lookup in its subtree: X pruned by its other side (and its X'
/// with it), or a half turn left out by a tight root. Per node, such
/// children lead to a solution about as often as those with codes near this
/// one (bounds 12 and 12, or 13 and 12, and no lookup below); with code 0
/// they would run last.
pub(super) const UNSEEN_CODE: u8 = 48;

/// Monotone 8-bit code of a non-negative statistic: 4 steps per octave
/// (exponent and top two mantissa bits of the f32), 0 below 1.
#[inline(always)]
pub(super) fn quantize(stat: f32) -> u8 {
    // (Saturating at both ends: exponents below 127 and codes above 255.)
    u8::try_from((stat.to_bits() >> 21).saturating_sub(127 * 4)).unwrap_or(u8::MAX)
}

/// The `ChildOrder::codes` of the statistics of a root's children:
/// `quantize`, or `UNSEEN_CODE` for the children in `children` with code 0,
/// plus one step (saturating) for moves on faces 1, 3 and 5: those children
/// have 12 children instead of 15 (see `job_weight`). (Code 0 means
/// statistic 0: every lookup adds at least 2 * 8.)
#[cfg(avx512)]
#[inline(always)]
#[expect(clippy::cast_ptr_alignment, reason = "unaligned store")]
pub(super) fn quantize18(stats: &[f32; 18], children: u32) -> [u8; 18] {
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
pub(super) fn quantize18(stats: &[f32; 18], children: u32) -> [u8; 18] {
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

/// The sum of 18 statistics (a tree of additions: a sequential sum would
/// wait for each one).
#[cfg(avx512)]
#[inline(always)]
pub(super) fn sum18(stats: &[f32; 18]) -> f32 {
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
pub(super) fn sum18(stats: &[f32; 18]) -> f32 {
    let eighths: [f32; 8] = std::array::from_fn(|i| stats[i] + stats[i + 8]);
    let quarters: [f32; 4] = std::array::from_fn(|i| eighths[i] + eighths[i + 4]);
    (quarters[0] + quarters[2]) + (quarters[1] + quarters[3]) + (stats[16] + stats[17])
}

/// Bit mask of the moves m with `codes[m] > threshold` (moves 0..16 in one
/// SSE compare, 16 and 17 apart).
#[cfg(avx512)]
#[inline(always)]
#[expect(clippy::cast_ptr_alignment, reason = "unaligned load")]
pub(super) fn codes_above(codes: &[u8; 18], threshold: u8) -> u32 {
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
pub(super) fn codes_above(codes: &[u8; 18], threshold: u8) -> u32 {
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
pub(super) fn max_code(codes: &[u8; 18], moves: u32) -> u8 {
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
pub(super) fn max_code(codes: &[u8; 18], moves: u32) -> u8 {
    (0..18)
        .filter(|mv| moves >> mv & 1 != 0)
        .map(|mv| codes[mv])
        .max()
        .unwrap_or(0)
}

/// Job statistic contribution of each lookup value h: 8^(16-h). (Steeper
/// than cube48opt's 2^(12-h): fewer nodes.)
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
pub(super) static STAT_TERMS: [f32; 64] = stat_terms();

/// `STAT_TERMS[other] + STAT_TERMS[moved]` at index `other << 4 | moved`
/// (the two bounds of a child, below 16; the same f32 sums as computed at
/// run time): one lookup per child. Used as `HOT_TABLES.stat_pairs`.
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

/// The statistics of a QTM root's `children`. Those without one of their own
/// (half turns that a tight root left out; all of them after a run on the
/// inverse side, whose statistics are of other moves) take the mean of the
/// run's, `stat` being the sum: they rank with their job, whose best child
/// they often are.
#[expect(clippy::cast_precision_loss, reason = "at most 18")]
#[inline(always)]
pub(super) fn with_job_mean(
    stats: &[f32; 18],
    stat: f32,
    children: u32,
    inverse_root: bool,
) -> [f32; 18] {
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
