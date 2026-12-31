//! Making table files.

use super::{preflight, screen};
use crate::gen::{dfs, has_bfs, progress};
use crate::generators::file::Header;
use crate::generators::set::GeneratorSet;
use crate::generators::table::{table_bytes, Table};
use crate::tables::file::{self, Trailer};
use crate::tables::{distribution, h48_bytes, h48_rows, read_meta, Cocsep};
use crate::tables::{Codes, H48Meta, Memory, ROW_BYTES};
use anyhow::Context as _;
use std::fs::{File, TryLockError};
use std::time::Instant;

/// A table to make.
#[derive(Clone, Copy, Debug)]
pub enum Recipe<'a> {
    Faces(FaceTable<'a>),
    Generators(GeneratorTable<'a>),
}

/// A table of face turns to make.
#[derive(Clone, Copy, Debug)]
pub struct FaceTable<'a> {
    pub meta: H48Meta,
    /// By BFS, else by depth-first passes.
    pub bfs: bool,
    /// Depth-first: the row ranges it is made in, one after the other.
    pub parts: u64,
    /// By BFS: smaller tables to derive (K, base and path).
    pub derived: &'a [(u32, u8, String)],
}

/// A table of generators to make.
#[derive(Clone, Copy, Debug)]
pub struct GeneratorTable<'a> {
    pub set: &'a GeneratorSet,
    pub k: u32,
    pub base: u8,
}

impl Recipe<'_> {
    /// Its size in bytes.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        match self {
            Recipe::Faces(table) => h48_bytes(table.meta.k),
            Recipe::Generators(table) => table.bytes(),
        }
    }

    /// Make it in the file `out`.
    ///
    /// # Errors
    /// If there is not enough memory or the file cannot be written.
    pub fn make(&self, out: &str, threads: usize) -> anyhow::Result<()> {
        match self {
            Recipe::Faces(table) => table.make(out, threads).map(drop),
            Recipe::Generators(table) => table.make(out, threads, |_| {}),
        }
    }

    /// Whether the file at `path` is this table, as far as its trailer says.
    #[must_use]
    pub fn is_at(&self, path: &str) -> bool {
        match self {
            Recipe::Faces(FaceTable { meta, .. }) => read_meta(path).is_ok_and(|found| {
                (found.k, found.base) == (meta.k, meta.base)
                    && (found.metric, found.codes) == (meta.metric, meta.codes)
            }),
            Recipe::Generators(table) => Header::read(path).is_ok_and(|header| {
                header.is_some_and(|header| {
                    (header.k, header.base) == (table.k, table.base)
                        && header.set.same_moves(table.set)
                })
            }),
        }
    }
}

/// What the name of a table that is not complete yet ends with.
pub(super) const PARTIAL: &str = ".partial";

/// Make the table `recipe` at `path` with `make`, which is given the name of
/// another file to write it to: so there is no part of a table at `path`. Of
/// runs that do so at the same time one makes it, and the others wait. (None
/// does if it is there.)
///
/// # Errors
/// If `make` fails, or the file cannot be renamed.
pub fn once(
    path: &str,
    recipe: &Recipe<'_>,
    make: impl FnOnce(&str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let partial = format!("{path}{PARTIAL}");
    // (Held until the end.)
    let _lock = locked(&partial, path)?;
    let done = if recipe.is_at(path) {
        std::fs::remove_file(&partial)
    } else {
        make(&partial).inspect_err(|_| drop(std::fs::remove_file(&partial)))?;
        std::fs::rename(&partial, path)
    };
    done.with_context(|| format!("cannot rename or remove {partial}"))
}

/// The file `partial`, made if there is none, once no other run has it locked,
/// which would be making the table `path`.
fn locked(partial: &str, path: &str) -> anyhow::Result<File> {
    loop {
        let file = File::options().create(true).append(true).open(partial);
        let file = file.with_context(|| format!("cannot write {partial}"))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                screen::note(&format!("waiting for another run, which makes {path}"));
                file.lock()
                    .with_context(|| format!("cannot lock {partial}"))?;
            }
            Err(TryLockError::Error(error)) => log::info!("{partial}: no lock: {error}"),
        }
        // (The other run has renamed or removed it.)
        if is_at(&file, partial) {
            return Ok(file);
        }
    }
}

/// Whether `file` is the one at `path`.
#[cfg(unix)]
fn is_at(file: &File, path: &str) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let id = |data: std::fs::Metadata| (data.dev(), data.ino());
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(file), Ok(there)) => id(file) == id(there),
        _ => false,
    }
}

/// Whether `file` is the one at `path` (elsewhere than on Unix: assumed).
#[cfg(not(unix))]
fn is_at(_: &File, _: &str) -> bool {
    true
}

impl FaceTable<'_> {
    /// The table `meta`, made the usual way.
    #[must_use]
    pub fn new(meta: H48Meta) -> Self {
        FaceTable {
            meta,
            bfs: has_bfs(meta.k, meta.metric) && meta.codes != Codes::Dense,
            parts: 1,
            derived: &[],
        }
    }

    /// Make it in the file `out`.
    ///
    /// # Errors
    /// If there is not enough memory or the file cannot be written.
    pub fn make(&self, out: &str, threads: usize) -> anyhow::Result<Trailer> {
        let corners = Cocsep::generate()?;
        if self.bfs {
            self.by_bfs(&corners, out, threads)
        } else {
            self.by_passes(&corners, out, threads)
        }
    }

    /// It (true coordinates) and the derived tables by BFS: on hugetlbfs or
    /// /dev/shm in place, elsewhere in memory, then written.
    fn by_bfs(&self, corners: &Cocsep, out: &str, threads: usize) -> anyhow::Result<Trailer> {
        let meta = self.meta;
        let in_place = file::is_hugetlbfs(out) || out.starts_with("/dev/shm");
        let derived: Vec<(u32, u8, Option<String>)> = self
            .derived
            .iter()
            .map(|(k, base, path)| (*k, *base, Some(path.clone())))
            .collect();
        log::info!(
            "BFS, {}, {} derived tables",
            if in_place {
                "in place"
            } else {
                "in memory, then written"
            },
            derived.len()
        );
        // SAFETY: Output files are exclusively owned during generation and retained unchanged while mapped.
        let (table, derived_tables) = unsafe {
            crate::generate_metric(
                corners,
                meta.k,
                meta.base,
                meta.metric,
                in_place.then_some(out),
                &derived,
                threads,
            )
        }?;
        for derived in &derived_tables {
            progress::line(format_args!(
                "h{} base {} distribution {:?}",
                derived.meta().k,
                derived.meta().base,
                derived.distribution()?
            ));
        }
        if in_place {
            return file::read_trailer(out)?.context("no trailer written");
        }
        let trailer = table.trailer(threads)?;
        write_table(out, table.memory().bytes()?, &trailer)?;
        Ok(trailer)
    }

    /// It by `gen::dfs` in `parts` row ranges, each in anonymous memory, written
    /// into the file when done; then the trailer.
    fn by_passes(&self, corners: &Cocsep, out: &str, threads: usize) -> anyhow::Result<Trailer> {
        let H48Meta {
            k,
            base,
            metric,
            codes,
        } = self.meta;
        let parts = self.parts;
        log::info!("depth-first passes, {parts} parts");
        let settings = dfs::Settings {
            k,
            base,
            threads,
            prefix_depth: dfs::Settings::default_prefix_depth(metric, base),
            verbose: true,
            metric,
            codes,
        };
        let generator = dfs::Generator::new(corners, settings)?;
        let rows = h48_rows(k);
        let data_bytes = h48_bytes(k);
        let f = create_table_file(out, data_bytes)?;
        let mut dist = [0u64; 4];
        let mut hashes = Vec::new();
        let mut start = 0;
        while start < rows {
            let range = start..(start + rows_per_part(k, parts)).min(rows);
            let len = usize::try_from((range.end - range.start) * ROW_BYTES)?;
            let mem = Memory::anonymous(len)?;
            // SAFETY: our writable part, with byte access only after generation.
            let part = dfs::Part::of_rows(unsafe { mem.words()? }, &range, codes);
            generator.generate(&range, &part)?;
            for (d, x) in dist
                .iter_mut()
                .zip(distribution(part.words, codes, threads)?)
            {
                *d += x;
            }
            let bytes = mem.bytes()?;
            hashes.extend(file::chunk_hashes(bytes, threads)?);
            let tw = Instant::now();
            write_at(&f, out, bytes, range.start * ROW_BYTES)?;
            progress::line(format_args!(
                "[gen h{k}] rows {}..{} written in {:.1}s",
                range.start,
                range.end,
                tw.elapsed().as_secs_f64()
            ));
            start = range.end;
        }
        drop(f);
        let trailer = Trailer {
            k,
            base,
            data_bytes,
            distribution: Some(dist),
            checksum: Some(file::combine_hashes(data_bytes, &hashes)),
            metric,
            codes,
        };
        // SAFETY: output storage is exclusively owned; no trailer view is live.
        unsafe { file::write_trailer(out, &trailer) }?;
        Ok(trailer)
    }

    /// Before it is made in the file `out` (and the derived tables in theirs):
    /// room for the files, and memory for the tables built in memory (BFS: each
    /// that is not on hugetlbfs, where they are written through mappings;
    /// depth-first: one part) and the generator's own.
    ///
    /// # Errors
    /// A `BadInput` with the numbers if there is not enough.
    pub fn preflight(&self, out: &str) -> anyhow::Result<()> {
        let files: Vec<(u32, &str)> = std::iter::once((self.meta.k, out))
            .chain(self.derived.iter().map(|(k, _, path)| (*k, path.as_str())))
            .collect();
        let names: Vec<String> = files.iter().map(|(k, _)| format!("h{k}")).collect();
        let outputs: Vec<(&str, &str, u64)> = std::iter::zip(&names, &files)
            .map(|(name, (k, path))| (name.as_str(), *path, h48_bytes(*k)))
            .collect();
        let hint = "free space, or choose another OUT or a smaller k (--force skips this check)";
        let on_hugetlbfs = preflight::files(&outputs, hint)?;
        let in_memory: u64 = if self.bfs {
            std::iter::zip(&outputs, on_hugetlbfs)
                .filter(|(_, on_hugetlbfs)| !on_hugetlbfs)
                .map(|((_, _, bytes), _)| bytes)
                .sum()
        } else {
            rows_per_part(self.meta.k, self.parts) * ROW_BYTES
        };
        let hint = if self.bfs {
            "free memory, generate on hugetlbfs, or use a smaller k (--force skips this check)"
        } else {
            "use --parts N (1/N of the memory), free memory or use a smaller k (--force skips \
         this check)"
        };
        preflight::memory(
            &format!("generating {}", names.join(" and ")),
            in_memory + preflight::GENERATOR_OVERHEAD,
            hint,
        )
    }
}

impl GeneratorTable<'_> {
    /// Its size in bytes.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        table_bytes(self.set, self.k)
    }

    /// Room for it in the file `out`, and memory.
    ///
    /// # Errors
    /// A `BadInput` with the numbers if there is not enough.
    pub fn preflight(&self, out: &str) -> anyhow::Result<()> {
        let bytes = self.bytes();
        let hint = "free space, or choose another OUT or a smaller K (--force skips this check)";
        preflight::files(&[("the table", out, bytes)], hint)?;
        let hint = "free memory or use a smaller K (--force skips this check)";
        preflight::memory("the table", bytes + preflight::GENERATOR_OVERHEAD, hint)
    }

    /// Make it in the file `out`. `done` is told the depth of each pass that
    /// ends.
    ///
    /// # Errors
    /// If there is not enough memory or the file cannot be written.
    pub fn make(&self, out: &str, threads: usize, done: impl FnMut(u8)) -> anyhow::Result<()> {
        let table = Table::generate(self.set, self.k, self.base, threads, done)?;
        let header = table.header(threads)?;
        let file = create_table_file(out, self.bytes())?;
        write_at(&file, out, table.memory().bytes()?, 0)?;
        drop(file);
        // SAFETY: output storage is exclusively owned; no trailer view is live.
        unsafe { header.write(out) }?;
        Ok(())
    }
}

/// The rows of each of the `parts` row ranges that hk is made in (the last
/// one may have fewer): whole 1 MiB (8192 rows), so that writes stay page
/// aligned and parts start at whole checksum chunks.
fn rows_per_part(k: u32, parts: u64) -> u64 {
    let rows = h48_rows(k);
    rows.div_ceil(parts).next_multiple_of(8192).min(rows)
}

/// Create (or truncate) a table file with room for `data_bytes` and a
/// trailer.
fn create_table_file(path: &str, data_bytes: u64) -> anyhow::Result<std::fs::File> {
    let f = std::fs::File::create(path).with_context(|| format!("cannot create {path}"))?;
    // (hugetlbfs files are whole huge pages: the size is rounded up.)
    f.set_len(file::file_bytes(data_bytes, file::is_hugetlbfs(path)))
        .with_context(|| format!("cannot size {path}"))?;
    Ok(f)
}

/// Write all of `data` at `offset` of `f`.
#[cfg(unix)]
fn write_all_at(f: &std::fs::File, data: &[u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, data, offset)
}

/// Write all of `data` at `offset` of `f` (a seek and a write, where there
/// is no positioned write: WASI's is unstable).
#[cfg(not(unix))]
fn write_all_at(mut f: &std::fs::File, data: &[u8], offset: u64) -> std::io::Result<()> {
    use std::io::{Seek, Write};
    f.seek(std::io::SeekFrom::Start(offset))?;
    f.write_all(data)
}

/// Write `data` at `offset` of `f` (the file at `path`), in pieces whose
/// writeback starts as soon as each is written and which are then dropped
/// from the page cache (a table is written once, and read back later if at
/// all): the dirty page cache stays small, and the disk stays busy.
fn write_at(f: &std::fs::File, path: &str, data: &[u8], offset: u64) -> anyhow::Result<()> {
    // hugetlbfs takes no write(2): copy through a shared mapping of the
    // whole file (parts need not start at a huge page).
    if file::is_hugetlbfs(path) {
        let len = usize::try_from(f.metadata()?.len())?;
        let start = usize::try_from(offset)?;
        let end = start
            .checked_add(data.len())
            .context("write range overflow")?;
        anyhow::ensure!(end <= len, "write extends beyond {path}");
        // SAFETY: the output file is ours alone while it is generated (no
        // other handle or mapping touches it, and it is not truncated while
        // mapped); `create` keeps its size, already whole huge pages.
        let mem = unsafe { Memory::map_file(path, len, true) }
            .with_context(|| format!("cannot map {path}"))?;
        anyhow::ensure!(end <= mem.len(), "write extends beyond {path}");
        // SAFETY: `start..end` is inside the writable mapping, which `data`
        // (anonymous memory) does not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), mem.ptr().add(start), data.len());
        }
        return Ok(());
    }
    let piece = 64 << 20;
    for (i, chunk) in data.chunks(piece).enumerate() {
        let at = offset + (i * piece) as u64;
        write_all_at(f, chunk, at).with_context(|| format!("cannot write {path}"))?;
        #[cfg(target_os = "linux")]
        // Start this piece's writeback; wait for the previous piece's and
        // drop it from the page cache.
        // SAFETY: writeback requests and advice on an open file.
        unsafe {
            use std::os::unix::io::AsRawFd;
            let fd = f.as_raw_fd();
            // (Requests and advice only: skipped for ranges beyond `off_t`.)
            let range =
                |at: u64, len: usize| Some((i64::try_from(at).ok()?, i64::try_from(len).ok()?));
            if let Some((start, len)) = range(at, chunk.len()) {
                libc::sync_file_range(fd, start, len, libc::SYNC_FILE_RANGE_WRITE);
            }
            let previous = at.checked_sub(piece as u64).filter(|_| i > 0);
            if let Some((start, len)) = previous.and_then(|at| range(at, piece)) {
                let wait = libc::SYNC_FILE_RANGE_WAIT_BEFORE
                    | libc::SYNC_FILE_RANGE_WRITE
                    | libc::SYNC_FILE_RANGE_WAIT_AFTER;
                libc::sync_file_range(fd, start, len, wait);
                libc::posix_fadvise(fd, start, len, libc::POSIX_FADV_DONTNEED);
            }
        }
    }
    f.sync_data()
        .with_context(|| format!("cannot sync {path}"))?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let tail = offset + (data.len().saturating_sub(1) / piece * piece) as u64;
        if let Ok(tail) = libc::off_t::try_from(tail) {
            // SAFETY: advice on an open file.
            unsafe {
                libc::posix_fadvise(f.as_raw_fd(), tail, 0, libc::POSIX_FADV_DONTNEED);
            }
        }
    }
    Ok(())
}

/// Write a table file: `data`, then `trailer`.
///
/// # Errors
/// If there is less data than the trailer says, or the file cannot be written.
pub fn write_table(path: &str, data: &[u8], trailer: &Trailer) -> anyhow::Result<()> {
    let data = data
        .get(..usize::try_from(trailer.data_bytes)?)
        .context("less data than the trailer says")?;
    let f = create_table_file(path, trailer.data_bytes)?;
    write_at(&f, path, data, 0)?;
    drop(f);
    // SAFETY: output storage is exclusively owned; no trailer view is live.
    unsafe { file::write_trailer(path, trailer) }?;
    Ok(())
}
