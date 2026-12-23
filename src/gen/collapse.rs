//! hk tables from tables of a larger k with the same base, and table
//! comparison.
//!
//! An hk entry is the minimum over the hK entries (K > k) that differ only in
//! the eo bits hk drops, i.e. over the 2^(K - k) rows `r << (K - k) ..` of
//! hK at the same slot; a group minimum is the minimum of those groups'
//! minima. With the same base the 2-bit codes collapse the same way
//! (`min(code)` is the code of the minimum), so for example h7..h10 of base
//! 10 follow from h11, and this checks directly generated tables.

use crate::parallel::WorkerPanicked;
use crate::tables::{
    entry_low_bits, h48_bytes, h48_rows, H48Meta, H48Table, Memory, TableError, WORDS_PER_ROW,
};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Per 2-bit field minimum of two words of codes.
#[inline(always)]
fn min_codes(x: u64, y: u64) -> u64 {
    const LO: u64 = 0x5555_5555_5555_5555;
    // The AND is the minimum of every pair but 1 and 2: both bits differ (as
    // in 0 and 3), and so do the two bits of x.
    let differ = x ^ y;
    let one_and_two = differ & (differ >> 1) & (x ^ (x >> 1)) & LO;
    (x & y) | one_and_two
}

/// The words of a row.
type Row = [u64; WORDS_PER_ROW];

/// The row `row`. (By a plain read, which the compiler can vectorize.)
///
/// # Safety
/// Nothing writes to the row during the call.
#[inline(always)]
unsafe fn read_row(row: &[AtomicU64; WORDS_PER_ROW]) -> Row {
    // SAFETY: the caller's contract; `AtomicU64` has the layout of `u64`.
    unsafe { row.as_ptr().cast::<Row>().read() }
}

/// The collapse of `rows` (`16 * n` words, n rows of the larger table) to
/// one row.
///
/// # Safety
/// Nothing writes to `rows` during the call.
#[inline(always)]
unsafe fn collapsed_row(rows: &[AtomicU64]) -> Row {
    let mut codes = [u64::MAX; WORDS_PER_ROW];
    let mut minima = [15; WORDS_PER_ROW];
    for row in rows.as_chunks::<WORDS_PER_ROW>().0 {
        // SAFETY: the caller's contract.
        let row = unsafe { read_row(row) };
        for ((codes, min), x) in codes.iter_mut().zip(&mut minima).zip(row) {
            *codes = min_codes(*codes, x);
            *min = (*min).min(x & 15);
        }
    }
    // (Every second word starts with a group minimum.)
    for (codes, minima) in codes
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(minima.as_chunks::<2>().0)
    {
        codes[0] = (codes[0] & !15) | minima[0];
    }
    codes
}

/// The rows of hk and the number of rows of h`larger_k` (`k <= larger_k`)
/// that collapse into each, if `larger_words` holds them all.
fn collapse_shape(
    k: u32,
    larger_k: u32,
    larger_words: usize,
) -> Result<(usize, usize), TableError> {
    let shift = larger_k
        .checked_sub(k)
        .ok_or_else(|| TableError::Generate(format!("h{k} is not a collapse of h{larger_k}")))?;
    let rows = usize::try_from(h48_rows(k)).map_err(|_| TableError::TooLarge(k))?;
    let factor = 1usize.checked_shl(shift).unwrap_or(0);
    // (Then every slice of rows below is within the larger table.)
    match factor
        .checked_mul(WORDS_PER_ROW)
        .and_then(|x| x.checked_mul(rows))
    {
        Some(words) if factor > 0 && words <= larger_words => Ok((rows, factor)),
        _ => Err(TableError::TooLarge(larger_k)),
    }
}

/// hk of the same base from `src` (k <= src's k), in anonymous memory.
///
/// # Errors
/// If `k` is above `src`'s, the memory cannot be allocated, a table is larger
/// than its memory or a slice can be, or a thread panicked.
pub fn derive(source: &H48Table, k: u32, threads: usize) -> Result<H48Table, TableError> {
    // SAFETY: source words are only loaded, never mutated.
    let source_words = unsafe { source.memory.words()? };
    let (rows, factor) = collapse_shape(k, source.meta.k, source_words.len())?;
    let memory =
        Memory::anonymous(usize::try_from(h48_bytes(k)).map_err(|_| TableError::TooLarge(k))?)?;
    // SAFETY: fresh writable memory, read only after all workers finish.
    let words = unsafe { memory.words()? };
    par_rows(rows, threads, |row| {
        let covered = &source_words[row * factor * 16..(row + 1) * factor * 16];
        // SAFETY: a table's words do not change.
        let collapsed = unsafe { collapsed_row(covered) };
        for (word, x) in words[row * 16..(row + 1) * 16].iter().zip(collapsed) {
            word.store(x, Relaxed);
        }
    })?;
    Ok(H48Table {
        memory,
        meta: H48Meta {
            k,
            base: source.meta.base,
            metric: source.meta.metric,
        },
    })
}

/// Differences found by `compare`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Diff {
    /// Real entries compared, and those whose codes differ.
    pub entries: u64,
    pub codes: u64,
    /// Group minima that differ, among those that matter (at most the base
    /// on either side; larger ones are never read: a group minimum is used
    /// only for a code-0 entry, whose depth is at most the base).
    pub group_minima: u64,
    /// Group minima above the base that differ (harmless).
    pub unread_group_minima: u64,
}

/// Real entries of a row: 512 slots without 8 group minima of 2 slots each
/// and the last slot.
const ENTRIES_PER_ROW: u64 = 495;

/// Compare `table` with the collapse of `larger` to `table`'s k (the same
/// table if the ks are equal).
///
/// # Errors
/// If the metrics or bases differ, `table`'s k is above `larger`'s, a table is larger
/// than its memory or a slice can be, or a thread panicked.
pub fn compare(table: &H48Table, larger: &H48Table, threads: usize) -> Result<Diff, TableError> {
    if table.meta.metric != larger.meta.metric {
        return Err(TableError::Generate(format!(
            "tables of different metrics ({} and {})",
            table.meta.metric, larger.meta.metric
        )));
    }
    if table.meta.base != larger.meta.base {
        return Err(TableError::Generate(format!(
            "tables of different bases ({} and {})",
            table.meta.base, larger.meta.base
        )));
    }
    let base = u64::from(table.meta.base);
    // SAFETY: both views are only loaded, never mutated.
    let (words, larger_words) = unsafe { (table.memory.words()?, larger.memory.words()?) };
    let (rows, factor) = collapse_shape(table.meta.k, larger.meta.k, larger_words.len())?;
    if words.len() < rows * WORDS_PER_ROW {
        return Err(TableError::TooLarge(table.meta.k));
    }
    let total = [(); 4].map(|()| AtomicU64::new(0));
    let table_rows = words.as_chunks::<WORDS_PER_ROW>().0;
    par_rows_chunked(rows, threads, |first, end| {
        let mut counts = [0u64; 4];
        for (row, table_row) in (first..end).zip(&table_rows[first..end]) {
            // SAFETY: a table's words do not change.
            let (xs, ys) = unsafe {
                (
                    read_row(table_row),
                    collapsed_row(&larger_words[row * factor * 16..(row + 1) * factor * 16]),
                )
            };
            if xs == ys {
                counts[0] += ENTRIES_PER_ROW;
                continue;
            }
            for (w, (x, y)) in xs.into_iter().zip(ys).enumerate() {
                let mask = entry_low_bits(w as u64);
                counts[0] += u64::from(mask.count_ones());
                let differ = (x ^ y) | ((x ^ y) >> 1);
                counts[1] += u64::from((differ & mask).count_ones());
                if w.is_multiple_of(2) && (x & 15) != (y & 15) {
                    if (x & 15).min(y & 15) <= base {
                        counts[2] += 1;
                    } else {
                        counts[3] += 1;
                    }
                }
            }
        }
        for (sum, count) in total.iter().zip(counts) {
            sum.fetch_add(count, Relaxed);
        }
    })?;
    let [entries, codes, group_minima, unread_group_minima] = total.map(AtomicU64::into_inner);
    Ok(Diff {
        entries,
        codes,
        group_minima,
        unread_group_minima,
    })
}

fn par_rows(rows: usize, threads: usize, f: impl Fn(usize) + Sync) -> Result<(), WorkerPanicked> {
    par_rows_chunked(rows, threads, |a, b| (a..b).for_each(&f))
}

fn par_rows_chunked(
    rows: usize,
    threads: usize,
    f: impl Fn(usize, usize) + Sync,
) -> Result<(), WorkerPanicked> {
    let chunk = 1 << 12;
    let next = std::sync::atomic::AtomicUsize::new(0);
    crate::parallel::on_threads(threads, |_| loop {
        let a = next.fetch_add(chunk, Relaxed);
        if a >= rows {
            break;
        }
        f(a, (a + chunk).min(rows));
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_codes_is_fieldwise_min() {
        for x in 0..256u64 {
            for y in 0..256u64 {
                let m = min_codes(x, y);
                for f in 0..4 {
                    let (a, b) = ((x >> (2 * f)) & 3, (y >> (2 * f)) & 3);
                    assert_eq!((m >> (2 * f)) & 3, a.min(b), "{x:#x} {y:#x} field {f}");
                }
            }
        }
    }
}
