//! Table files: where a table's `k` and `base` are stored, and how its data
//! is brought into memory.
//!
//! A table file holds the table data at offset 0 (so that it can be mapped
//! as is), followed by a 4 KiB text trailer in the last 4 KiB of the file:
//! a magic line, then `key value` lines (`layout`, `k`, `base`, `bytes`, and
//! the code `distribution` and `checksum` of the data when known), padded
//! with NUL bytes. Unknown keys are ignored, but not unknown layouts: a
//! variant table must not be read as an h48 one. The layouts are `h48` (the
//! index layout of `coord`, HTM distances), `h48-qtm`, `h48-atm`, `h48-stm` and
//! `h48-cw` (the same with distances in that metric, which are no lower bounds
//! for every search: `metric`), `h48-atm-dense-halves` and
//! `h48-stm-dense-halves` (`dense`).
//!
//! Files on hugetlbfs are whole 1 GiB pages; their trailer sits in the
//! slack after the data, so that a table without one can be stamped in place
//! (`gen stamp`). Tables without a trailer are described by a `<path>.meta`
//! sidecar (`k base`, or `k base qtm`, `atm`, `stm` or `cw`), or, for tables on
//! hugetlbfs (and `/mnt/huge` paths), by `tables/<name>.hugemeta` in the build
//! folder. A table can also be loaded
//! into a shared memory segment that outlives the process (`LoadMode::Shm`,
//! see `tables::shm`).

pub use super::shm::ShmPages;
use super::{Codes, H48Meta};
use crate::metric::Metric;
use std::io::{Read, Seek, SeekFrom, Write};

/// Size of the trailer at the end of a table file.
pub const TRAILER_BYTES: u64 = 4096;
/// `TRAILER_BYTES` as a length.
pub(crate) const TRAILER_LEN: usize = 4096;
const _: () = assert!(TRAILER_LEN as u64 == TRAILER_BYTES);
pub(crate) const MAGIC: &str = "egg-solver h48 table v1\n";
const LEGACY_MAGIC: &str = "cubeopt h48 table v1\n";
/// The index layout of the tables this code reads and writes.
pub const LAYOUT: &str = "h48";
/// `LAYOUT` with QTM, ATM, STM and CW distances (see the module docs).
pub const LAYOUT_QTM: &str = "h48-qtm";
pub const LAYOUT_ATM: &str = "h48-atm";
pub const LAYOUT_STM: &str = "h48-stm";
pub const LAYOUT_CW: &str = "h48-cw";
/// The layout of `dense`, with ATM and STM distances.
pub const LAYOUT_ATM_DENSE: &str = "h48-atm-dense-halves";
pub const LAYOUT_STM_DENSE: &str = "h48-stm-dense-halves";

/// Page size of hugetlbfs mounts used for tables (files there are whole pages).
pub const HUGE_PAGE: u64 = 1 << 30;

/// Why a table file (or the bytes of one in memory) cannot be read,
/// written or used. Errors of the file at `path` carry its path.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TableError {
    /// Reading or writing the file failed.
    #[error("{path}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    /// Neither a trailer nor a meta file gives the table's `k` and base.
    #[error("{path}: not a table (no trailer, no {meta_path})")]
    NoMeta { path: String, meta_path: String },
    /// A meta file that is not `k base`, or with values the search cannot
    /// use (`k` above 11, a base above `Metric::max_base`).
    #[error("invalid meta file: {0:?}")]
    BadMeta(String),
    /// A trailer whose text does not parse.
    #[error("invalid trailer: {0}")]
    MalformedTrailer(String),
    /// A trailer with values the search cannot use, or whose data size is
    /// not that of its `k`.
    #[error("{path}: invalid trailer: {trailer}, {bytes} bytes", bytes = .trailer.data_bytes)]
    BadTrailer { path: String, trailer: Trailer },
    /// A file whose size does not match the table's `k`.
    #[error("{path}: wrong size: {bytes} bytes, h{k} needs {needed}")]
    WrongSize {
        path: String,
        bytes: u64,
        k: u32,
        needed: u64,
    },
    /// A table larger than the address space (h7 and up on wasm32).
    #[error("h{0} exceeds the address space")]
    TooLarge(u32),
    /// `write_trailer`: no room after the data.
    #[error("{path}: no room for a trailer: {bytes} bytes, {data_bytes} of data")]
    NoRoom {
        path: String,
        bytes: u64,
        data_bytes: u64,
    },
    /// `write_trailer`: the trailer does not read back as written.
    #[error("{path}: trailer not written")]
    ReadBack { path: String },
    /// Table bytes in memory (`H48Table::from_file_memory`) shorter than a
    /// trailer.
    #[error("not a table ({0} bytes)")]
    NotATableFile(u64),
    /// Table bytes in memory without a trailer at the end.
    #[error("not a table (no trailer)")]
    NoTrailer,
    /// Table bytes in memory with an unusable trailer (as `BadTrailer`).
    #[error("invalid trailer: {0}, {bytes} bytes", bytes = .0.data_bytes)]
    UnusableTrailer(Trailer),
    /// Table bytes in memory of another size than their trailer's `k`
    /// needs.
    #[error("wrong size: {bytes} bytes, h{k} needs {needed} and a trailer")]
    WrongMemorySize { bytes: u64, k: u32, needed: u64 },
    /// The data's checksum is not the trailer's.
    #[error("corrupt table: checksum {got:016x}, expected {want:016x}")]
    Checksum { got: u64, want: u64 },
    /// `LoadMode::Shm` off Linux.
    #[error("shared memory (--load shm) requires Linux")]
    ShmUnsupported,
    /// `LoadMode::Shm` of a table without a checksum, which could not be told
    /// from another table in a segment.
    #[error("{path}: shared memory requires a checksum in the trailer (add one: `gen stamp`)")]
    ShmNoChecksum { path: String },
    /// The segment under the table's key holds another table (say an older
    /// one of the same k and base): never used.
    #[error(
        "shared memory segment {key:#010x} holds {held}, not {path} ({wanted}); remove it: {hint}"
    )]
    ShmOtherTable {
        key: u32,
        path: String,
        held: String,
        wanted: String,
        hint: String,
    },
    /// Another process is loading the segment (try again later).
    #[error("shared memory segment {key:#010x} is being loaded by process {pid}")]
    ShmLoading { key: u32, pid: i32 },
    /// The segment cannot be made or used; the message says why and how to
    /// fix it (memory, kernel limits, an interrupted load).
    #[error("shared memory segment {key:#010x}: {message}")]
    Shm { key: u32, message: String },
    /// A shared memory call failed.
    #[error("shared memory segment {key:#010x}: {call}")]
    ShmCall {
        key: u32,
        call: &'static str,
        source: std::io::Error,
    },
    /// Table memory cannot be allocated (or mapped).
    #[error("cannot allocate {bytes} bytes")]
    Alloc {
        bytes: usize,
        source: std::io::Error,
    },
    /// Memory larger than a slice can be on this target (2 GiB on 32-bit
    /// targets).
    #[error("{0} bytes exceed the maximum slice on this target")]
    TooLargeForSlice(usize),
    /// A worker thread panicked (only where panics unwind, as in tests).
    #[error(transparent)]
    Worker(#[from] crate::parallel::WorkerPanicked),
    /// An environment variable set to a value it cannot have.
    #[error("{var}={value:?}: expected {expected}")]
    BadEnv {
        var: &'static str,
        value: String,
        expected: &'static str,
    },
    /// The cocsep table does not come out as it must (a bug in the cube
    /// model).
    #[error("internal error: cocsep table: {what} {found}, expected {expected}")]
    CocsepModel {
        what: &'static str,
        found: usize,
        expected: usize,
    },
    /// A table of generators, of other ones than those asked for.
    #[error("table is for generators {table}, not {asked}")]
    OtherGenerators { table: String, asked: String },
    /// Generators whose text is too long for a table's trailer.
    #[error("generators too long (maximum: about 3900 characters)")]
    LongGenerators,
    /// Table generation asked for something out of range.
    #[error("table generation: {0}")]
    Generate(String),
    /// A search in a metric whose distances the table's values do not bound
    /// (QTM tables cannot bound an HTM search, CW tables bound only a CW
    /// one, and an ATM search needs ATM tables: `Metric::admits`).
    #[error("{table} table cannot be used for {search}")]
    WrongMetric {
        search: crate::metric::Metric,
        table: crate::metric::Metric,
    },
    /// A dense table, which only ATM and STM searches read, in another metric.
    #[error("dense table cannot be used for {0} (only atm and stm)")]
    DenseTable(crate::metric::Metric),
}

/// `TableError::Io` of the file at `path`.
pub(crate) fn io_error(path: &str) -> impl Fn(std::io::Error) -> TableError + Copy + '_ {
    move |source| TableError::Io {
        path: path.to_string(),
        source,
    }
}

/// What a table's trailer says about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trailer {
    pub k: u32,
    pub base: u8,
    /// Bytes of table data at the start of the file.
    pub data_bytes: u64,
    /// Number of real entries with each 2-bit code, if recorded.
    pub distribution: Option<[u64; 4]>,
    /// `checksum` of the data, if recorded.
    pub checksum: Option<u64>,
    /// The metric of the distances and the kind of the codes (`layout`).
    pub metric: Metric,
    pub codes: Codes,
}

/// As in "h7 base 9, checksum a8f0d2657a36a775".
impl std::fmt::Display for Trailer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (metric, codes) = (self.metric.label(), self.codes.label());
        write!(f, "h{} base {}{metric}{codes}, ", self.k, self.base)?;
        match self.checksum {
            Some(checksum) => write!(f, "checksum {checksum:016x}"),
            None => write!(f, "no checksum"),
        }
    }
}

/// The name of a table's layout in its trailer.
fn layout(metric: Metric, codes: Codes) -> &'static str {
    match (metric, codes) {
        (Metric::Htm, _) => LAYOUT,
        (Metric::Qtm, _) => LAYOUT_QTM,
        (Metric::Atm, Codes::Min) => LAYOUT_ATM,
        (Metric::Atm, Codes::Dense) => LAYOUT_ATM_DENSE,
        (Metric::Stm, Codes::Min) => LAYOUT_STM,
        (Metric::Stm, Codes::Dense) => LAYOUT_STM_DENSE,
        (Metric::Cw, _) => LAYOUT_CW,
    }
}

impl Trailer {
    /// Which table it describes, usable or not.
    pub(super) fn table(&self) -> H48Meta {
        H48Meta {
            k: self.k,
            base: self.base,
            metric: self.metric,
            codes: self.codes,
        }
    }

    /// Which table it describes, if a search can use it.
    #[must_use]
    pub fn meta(&self) -> Option<H48Meta> {
        Some(self.table()).filter(|meta| meta.is_usable())
    }

    /// `meta`, if the data has the size of that table.
    pub(super) fn sized_meta(&self) -> Option<H48Meta> {
        self.meta()
            .filter(|meta| self.data_bytes == super::h48_bytes(meta.k))
    }

    /// The trailer as stored: text lines padded with NUL bytes (the text is
    /// far shorter than the trailer).
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        use std::fmt::Write as _;
        let mut text = String::with_capacity(TRAILER_LEN);
        text.push_str(MAGIC);
        let _ = writeln!(text, "layout {}", layout(self.metric, self.codes));
        let _ = writeln!(text, "k {}", self.k);
        let _ = writeln!(text, "base {}", self.base);
        let _ = writeln!(text, "bytes {}", self.data_bytes);
        if let Some(d) = self.distribution {
            let _ = writeln!(text, "distribution {} {} {} {}", d[0], d[1], d[2], d[3]);
        }
        if let Some(c) = self.checksum {
            let _ = writeln!(text, "checksum {c:016x}");
        }
        let mut bytes = text.into_bytes();
        bytes.resize(TRAILER_LEN, 0);
        bytes
    }

    /// Parse a trailer. Returns `Ok(None)` if `bytes` does not start with the
    /// magic line (a file without a trailer).
    ///
    /// # Errors
    /// `MalformedTrailer` if the magic line is there but the rest is
    /// malformed.
    pub fn parse(bytes: &[u8]) -> Result<Option<Trailer>, TableError> {
        let Some(text) = trailer_text(bytes)? else {
            return Ok(None);
        };
        let invalid = |what: &str| TableError::MalformedTrailer(what.to_string());
        let (mut k, mut base, mut data_bytes) = (None, None, None);
        let (mut distribution, mut checksum) = (None, None);
        let (mut metric, mut codes) = (Metric::Htm, Codes::Min);
        for line in text.lines() {
            let mut words = line.split_whitespace();
            let key = words.next().unwrap_or("");
            let values: Vec<&str> = words.collect();
            let number = |i: usize| -> Result<u64, TableError> {
                values
                    .get(i)
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| invalid(line))
            };
            match key {
                "layout" if values == [LAYOUT] => metric = Metric::Htm,
                "layout" if values == [LAYOUT_QTM] => metric = Metric::Qtm,
                "layout" if values == [LAYOUT_ATM] => metric = Metric::Atm,
                "layout" if values == [LAYOUT_CW] => metric = Metric::Cw,
                "layout" if values == [LAYOUT_STM] => metric = Metric::Stm,
                "layout" if values == [LAYOUT_ATM_DENSE] => {
                    (metric, codes) = (Metric::Atm, Codes::Dense);
                }
                "layout" if values == [LAYOUT_STM_DENSE] => {
                    (metric, codes) = (Metric::Stm, Codes::Dense);
                }
                "layout" => {
                    return Err(invalid(&format!("unsupported layout {values:?}")));
                }
                "k" => k = Some(number(0)?),
                "base" => base = Some(number(0)?),
                "bytes" => data_bytes = Some(number(0)?),
                "distribution" => {
                    distribution = Some([number(0)?, number(1)?, number(2)?, number(3)?]);
                }
                "checksum" => {
                    let v = values.first().ok_or_else(|| invalid(line))?;
                    checksum = Some(u64::from_str_radix(v, 16).map_err(|_| invalid(line))?);
                }
                // Unknown keys are allowed (later versions may add some).
                _ => {}
            }
        }
        let (Some(k), Some(base), Some(data_bytes)) = (k, base, data_bytes) else {
            return Err(invalid("k, base or bytes missing"));
        };
        let k = u32::try_from(k).map_err(|_| invalid("k"))?;
        let base = u8::try_from(base).map_err(|_| invalid("base"))?;
        Ok(Some(Trailer {
            k,
            base,
            data_bytes,
            distribution,
            checksum,
            metric,
            codes,
        }))
    }
}

/// The lines after the magic line of a trailer, or `None` if `bytes` does not
/// start with one.
///
/// # Errors
/// If they are not text.
pub(crate) fn trailer_text(bytes: &[u8]) -> Result<Option<&str>, TableError> {
    let Some(rest) = bytes
        .strip_prefix(MAGIC.as_bytes())
        .or_else(|| bytes.strip_prefix(LEGACY_MAGIC.as_bytes()))
    else {
        return Ok(None);
    };
    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    match std::str::from_utf8(&rest[..end]) {
        Ok(text) => Ok(Some(text)),
        Err(_) => Err(TableError::MalformedTrailer("not text".to_string())),
    }
}

/// Whether `path` is on a hugetlbfs mount (whose files are whole huge pages
/// and can only be written through a mapping).
#[must_use]
pub fn is_hugetlbfs(path: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        // The statfs magic of hugetlbfs.
        const HUGETLBFS_MAGIC: i64 = 0x9584_58f6;
        let Ok(c_path) = std::ffi::CString::new(path) else {
            return false;
        };
        // A missing file: judge by its folder (the file may be about to be
        // created there).
        let dir = std::path::Path::new(path)
            .parent()
            .and_then(|p| std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).ok());
        for p in [Some(c_path), dir].into_iter().flatten() {
            // SAFETY: `p` is a NUL-terminated path, `st` a valid out-pointer.
            unsafe {
                let mut st: libc::statfs = std::mem::zeroed();
                if libc::statfs(p.as_ptr(), &raw mut st) == 0 {
                    #[allow(clippy::unnecessary_cast, reason = "f_type's type varies by target")]
                    return st.f_type as i64 == HUGETLBFS_MAGIC;
                }
            }
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

/// File size of a new table of `data_bytes` with its trailer.
#[must_use]
pub fn file_bytes(data_bytes: u64, hugetlbfs: bool) -> u64 {
    let len = data_bytes + TRAILER_BYTES;
    if hugetlbfs {
        len.div_ceil(HUGE_PAGE) * HUGE_PAGE
    } else {
        len
    }
}

/// Read the trailer of a table file, if it has one.
///
/// # Errors
/// If the file cannot be read, or has a malformed trailer.
pub fn read_trailer(path: &str) -> Result<Option<Trailer>, TableError> {
    match read_end(path)? {
        Some(bytes) => Trailer::parse(&bytes),
        None => Ok(None),
    }
}

/// The last `TRAILER_BYTES` of the file at `path` (`None`: it has fewer).
///
/// # Errors
/// If the file cannot be read.
pub(crate) fn read_end(path: &str) -> Result<Option<Vec<u8>>, TableError> {
    let read = || {
        let f = std::fs::File::open(path)?;
        let len = f.metadata()?.len();
        if len < TRAILER_BYTES {
            return Ok(None);
        }
        let mut buf = vec![0u8; TRAILER_LEN];
        (&f).seek(SeekFrom::Start(len - TRAILER_BYTES))?;
        (&f).read_exact(&mut buf)?;
        Ok(Some(buf))
    };
    read().map_err(io_error(path))
}

/// Write `trailer` into the last 4 KiB of an existing table file, then read
/// it back.
///
/// # Errors
/// If the file is too small to hold the data and a trailer after it (the
/// data region is never written), or on any I/O error, or if the trailer
/// does not read back as written.
/// # Safety
/// Nobody may truncate the file or access its trailer during this call. On
/// hugetlbfs this function writes through a temporary shared mapping.
pub unsafe fn write_trailer(path: &str, trailer: &Trailer) -> Result<(), TableError> {
    // SAFETY: the caller's contract.
    unsafe { write_end(path, trailer.data_bytes, &trailer.to_bytes()) }?;
    match read_trailer(path)? {
        Some(t) if t == *trailer => Ok(()),
        _ => Err(TableError::ReadBack {
            path: path.to_string(),
        }),
    }
}

/// Write a trailer (`TRAILER_BYTES`) at the end of a table file that begins
/// with `data_bytes` of data.
///
/// # Errors
/// If there is no room for it after the data, or it cannot be written.
///
/// # Safety
/// As `write_trailer`.
pub(crate) unsafe fn write_end(
    path: &str,
    data_bytes: u64,
    trailer: &[u8],
) -> Result<(), TableError> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(io_error(path))?;
    let len = f.metadata().map_err(io_error(path))?.len();
    if data_bytes
        .checked_add(TRAILER_BYTES)
        .is_none_or(|needed| len < needed)
    {
        return Err(TableError::NoRoom {
            path: path.to_string(),
            bytes: len,
            data_bytes,
        });
    }
    let write = || -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        if is_hugetlbfs(path) {
            // SAFETY: nobody else accesses the trailer (the caller's
            // contract), and it is past the data (checked above).
            return unsafe { write_end_mapped(&f, len, trailer) };
        }
        (&f).seek(SeekFrom::Start(len - TRAILER_BYTES))?;
        (&f).write_all(trailer)?;
        f.sync_data()
    };
    write().map_err(io_error(path))
}

/// Write `bytes` (at most `TRAILER_BYTES`) at the end of `f`, a file of `len`
/// bytes, through a mapping of its last page: hugetlbfs has no `write`.
///
/// # Safety
/// Nobody may truncate the file or access those bytes meanwhile.
#[cfg(target_os = "linux")]
unsafe fn write_end_mapped(f: &std::fs::File, len: u64, bytes: &[u8]) -> std::io::Result<()> {
    let page = HUGE_PAGE.min(len);
    let page_len = usize::try_from(page).map_err(std::io::Error::other)?;
    let offset = libc::off_t::try_from(len - page).map_err(std::io::Error::other)?;
    let protection = libc::PROT_READ | libc::PROT_WRITE;
    let p = super::mmap(page_len, protection, libc::MAP_SHARED, Some((f, offset)))?;
    // SAFETY: the end of our fresh mapping, which is at least as long as a
    // trailer.
    unsafe {
        let end = p.add(page_len - bytes.len());
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), end, bytes.len());
        libc::munmap(p.cast(), page_len);
    }
    Ok(())
}

/// Bytes per chunk of `checksum`.
pub const CHECKSUM_CHUNK: usize = 1 << 20;

fn mix(h: u64, x: u64) -> u64 {
    (h ^ x).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29)
}

/// Hash of each `CHECKSUM_CHUNK` bytes of `data` (the last chunk may be
/// shorter), in parallel.
///
/// # Errors
/// If a worker thread panicked.
pub fn chunk_hashes(
    data: &[u8],
    threads: usize,
) -> Result<Vec<u64>, crate::parallel::WorkerPanicked> {
    fn chunk_hash(chunk: &[u8]) -> u64 {
        // Four independent lanes (no single dependency chain), then folded.
        let mut lanes = [1u64, 2, 3, 4];
        let (words, rest) = chunk.as_chunks::<32>();
        for w in words {
            for (lane, x) in lanes.iter_mut().zip(w.as_chunks::<8>().0) {
                *lane = mix(*lane, u64::from_le_bytes(*x));
            }
        }
        let mut h = lanes.iter().fold(chunk.len() as u64, |h, &l| mix(h, l));
        for &b in rest {
            h = mix(h, u64::from(b));
        }
        h
    }
    let n = data.len().div_ceil(CHECKSUM_CHUNK);
    let threads = threads.clamp(1, n.max(1));
    let per = n.div_ceil(threads);
    Ok(crate::parallel::on_threads(threads, |t| {
        data.chunks(CHECKSUM_CHUNK)
            .skip(t * per)
            .take(per)
            .map(chunk_hash)
            .collect::<Vec<u64>>()
    })?
    .concat())
}

/// The checksum of `len` bytes of data from its `chunk_hashes` (so that a
/// table generated in parts aligned to chunks needs no second pass).
#[must_use]
pub fn combine_hashes(len: u64, hashes: &[u64]) -> u64 {
    hashes.iter().fold(len, |h, &x| mix(h, x))
}

/// Checksum of table data: a hash of each 1 MiB chunk (in parallel), then of
/// the chunk hashes in order. Detects corruption (bit flips, truncation),
/// not tampering.
///
/// # Errors
/// If a worker thread panicked.
pub fn checksum(data: &[u8], threads: usize) -> Result<u64, crate::parallel::WorkerPanicked> {
    Ok(combine_hashes(
        data.len() as u64,
        &chunk_hashes(data, threads)?,
    ))
}

/// How `H48Table::open` brings a table file into memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadMode {
    /// The table's shared memory segment if there is one that holds it
    /// (`Shm`, Linux); else `Map` for files on hugetlbfs or `/dev/shm`
    /// (already in memory) and on other unix systems; `Copy` for other files
    /// on Linux (anonymous memory gets transparent huge pages reliably, the
    /// page cache may not) and where there are no file mappings (WASI,
    /// Windows).
    Auto,
    /// Map the file read-only (shared with other processes using it).
    Map,
    /// Copy the file into anonymous memory (transparent huge pages where
    /// available), then drop it from the page cache.
    Copy,
    /// Attach the table's shared memory segment, made from the file first if
    /// there is none (Linux; see `tables::shm`). `Auto` also uses a segment
    /// that is there, if it holds this file's table.
    Shm,
}

/// Options of `H48Table::open_with`.
#[derive(Clone, Copy, Debug)]
pub struct LoadOptions {
    pub mode: LoadMode,
    /// With `Map`: fault the whole table in at open (a sequential read), not
    /// on first use (random reads, slow until the table is cached). With
    /// `Shm`: map all of the segment's pages at attach.
    pub prefault: bool,
    /// With `Shm`: the page sizes a new segment may get.
    pub shm_pages: ShmPages,
    /// The segment's key [default: `shm::table_key` of the table].
    pub shm_key: Option<u32>,
}

impl Default for LoadOptions {
    fn default() -> LoadOptions {
        LoadOptions {
            mode: LoadMode::Auto,
            prefault: true,
            shm_pages: ShmPages::ALL,
            shm_key: None,
        }
    }
}

/// The environment variable `var` as `parse` reads it, if it is set.
///
/// # Errors
/// If `parse` refuses its value (`expected`: what it takes).
fn setting<T>(
    var: &'static str,
    expected: &'static str,
    parse: impl FnOnce(&str) -> Option<T>,
) -> Result<Option<T>, TableError> {
    let Ok(value) = crate::env::var(var) else {
        return Ok(None);
    };
    match parse(&value) {
        Some(parsed) => Ok(Some(parsed)),
        None => Err(TableError::BadEnv {
            var,
            value,
            expected,
        }),
    }
}

impl LoadOptions {
    /// Options from the environment: `EGG_SOLVER_LOAD` = `auto` | `map` |
    /// `copy` | `shm`, `EGG_SOLVER_PREFAULT` = `1` | `0`, `EGG_SOLVER_SHM_PAGES`
    /// (`ShmPages::parse`) and `EGG_SOLVER_SHM_KEY` (`shm::parse_key`).
    ///
    /// # Errors
    /// If a variable is set to another value.
    pub fn from_env() -> Result<LoadOptions, TableError> {
        let default = LoadOptions::default();
        let mode = setting("EGG_SOLVER_LOAD", "auto, map, copy or shm", |v| match v {
            "auto" | "" => Some(LoadMode::Auto),
            "map" => Some(LoadMode::Map),
            "copy" => Some(LoadMode::Copy),
            "shm" => Some(LoadMode::Shm),
            _ => None,
        })?;
        let shm_pages = setting("EGG_SOLVER_SHM_PAGES", "e.g. 1g,2m,4k", ShmPages::parse)?;
        let shm_key = setting(
            "EGG_SOLVER_SHM_KEY",
            "e.g. 0x636f0709",
            super::shm::parse_key,
        )?;
        let prefault = setting("EGG_SOLVER_PREFAULT", "0 or 1", |v| match v {
            "1" | "" => Some(true),
            "0" => Some(false),
            _ => None,
        })?;
        Ok(LoadOptions {
            mode: mode.unwrap_or(default.mode),
            prefault: prefault.unwrap_or(default.prefault),
            shm_pages: shm_pages.unwrap_or(default.shm_pages),
            shm_key,
        })
    }

    /// The mode used for the file at `path` (resolves `Auto`, unless a
    /// segment of the table is there: see `H48Table::open_reporting`).
    #[must_use]
    pub fn mode_for(&self, path: &str) -> LoadMode {
        match self.mode {
            LoadMode::Auto => {
                let in_memory = path.starts_with("/dev/shm") || is_hugetlbfs(path);
                if cfg!(unix) && (!cfg!(target_os = "linux") || in_memory) {
                    LoadMode::Map
                } else {
                    LoadMode::Copy
                }
            }
            m => m,
        }
    }
}

/// Where `bench tune` saves a table's best lane counts. Hugetlbfs cannot
/// write small files: keep tuning beside the metadata on regular storage.
pub(crate) fn tune_path(table: &str) -> String {
    if is_hugetlbfs(table) {
        format!("{}.tune", super::meta_path(table))
    } else {
        format!("{table}.tune")
    }
}

/// The first line of a tune file whose numbers are of the search speed of
/// `solve`'s two modes. A file without it is not used.
const TUNE_HEADER: &str = "# egg-solver tune 2";

/// How `solve` runs, as far as the best lane count goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TuneMode {
    /// Many cubes in progress at once (`solve -c 0`, the default).
    Batch,
    /// One cube at a time on all threads (`solve -c 1`, a single scramble).
    OneCube,
}

impl TuneMode {
    /// The mode of `solve -c concurrency`.
    #[must_use]
    pub fn of_concurrency(concurrency: usize) -> TuneMode {
        if concurrency == 1 {
            TuneMode::OneCube
        } else {
            TuneMode::Batch
        }
    }

    /// The word that starts the mode's lines in a tune file (and names it
    /// in `bench tune`'s output).
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            TuneMode::Batch => "batch",
            TuneMode::OneCube => "one",
        }
    }
}

/// Save the best lane count per mode and thread count (after the header,
/// `mode threads lanes` lines).
///
/// # Errors
/// If the file cannot be written (e.g. the table's folder is read-only).
pub fn save_tuned_lanes(table: &str, best: &[(TuneMode, usize, usize)]) -> std::io::Result<String> {
    use std::fmt::Write as _;
    let mut text = format!("{TUNE_HEADER}\n");
    for (mode, threads, lanes) in best {
        let _ = writeln!(text, "{} {threads} {lanes}", mode.word());
    }
    let path = tune_path(table);
    std::fs::write(&path, text)?;
    Ok(path)
}

/// Lanes per thread when not tuned (`bench tune`): `lanes::DEFAULT_LANES`, the
/// fastest for `solve`'s search (the work-sharing mode) with every table from
/// h6 to h10, on one thread and on many
/// (docs/performance/PARALLELISM.md). In CW `lanes::DEFAULT_LANES_CW`, fewer:
/// each lane makes up to six lookups at once (`cw::batch`).
#[must_use]
pub fn untuned_lanes(metric: Metric) -> usize {
    match metric {
        Metric::Cw => crate::lanes::DEFAULT_LANES_CW,
        _ => crate::lanes::DEFAULT_LANES,
    }
}

/// Lanes per thread of `bench stream` (independent cubes, one per lane)
/// for a table of `k`, unless asked otherwise: `bench tune` measures the
/// work-sharing mode, whose lanes are larger, not this one. h7 and h8 gain up
/// to 10% from 40 lanes, h11 loses; h9 and h10 get a number in between, not
/// measured. (In CW as `untuned_lanes`.)
#[must_use]
pub fn untuned_stream_lanes(k: u32, metric: Metric) -> usize {
    match (metric, k) {
        (Metric::Cw, _) => crate::lanes::DEFAULT_LANES_CW,
        (_, 0..=8) => 40,
        (_, 9 | 10) => 32,
        _ => crate::lanes::DEFAULT_LANES,
    }
}

/// The entries (`threads`, `lanes`) of `mode` in the text of a tune file;
/// none if the text is not of this `bench tune` (`TUNE_HEADER`).
fn tuned_entries(text: &str, mode: TuneMode) -> Vec<(usize, usize)> {
    let mut lines = text.lines();
    if lines.next() != Some(TUNE_HEADER) {
        return Vec::new();
    }
    lines
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            if words.next()? != mode.word() {
                return None;
            }
            let mut numbers = words.map(|word| word.parse::<usize>().ok());
            Some((numbers.next()??, numbers.next()??))
        })
        .filter(|&(threads, lanes)| threads > 0 && lanes > 0)
        .collect()
}

/// Of `entries` (`threads`, `lanes`), the lanes of the thread count
/// nearest to `threads` as a ratio (4 threads are nearer to 8 than to 1;
/// of two as near, the larger count's).
fn nearest_lanes(entries: &[(usize, usize)], threads: usize) -> Option<usize> {
    // (The ratio of the larger to the smaller of two counts, as a fraction.)
    let ratio = |t: usize| (t.max(threads) as u128, t.min(threads).max(1) as u128);
    entries
        .iter()
        .min_by(|&&(a, _), &&(b, _)| {
            let ((a_top, a_bottom), (b_top, b_bottom)) = (ratio(a), ratio(b));
            (a_top * b_bottom).cmp(&(b_top * a_bottom)).then(b.cmp(&a))
        })
        .map(|&(_, lanes)| lanes)
}

/// Whether the table at `path` has a tune file that `default_lanes` uses
/// (made by this `bench tune`, with an entry).
#[must_use]
pub fn is_tuned(path: &str) -> bool {
    std::fs::read_to_string(tune_path(path))
        .is_ok_and(|text| !tuned_entries(&text, TuneMode::Batch).is_empty())
}

/// The default lanes per thread for `threads` threads in `mode` on the
/// table at `path`: from `<path>.tune` (`bench tune`: the entry of the
/// mode, or else of the batch mode, at the nearest thread count), else
/// `untuned_lanes(metric)`.
pub fn default_lanes(path: &str, metric: Metric) -> impl Fn(usize, TuneMode) -> usize {
    let text = std::fs::read_to_string(tune_path(path)).unwrap_or_default();
    let batch = tuned_entries(&text, TuneMode::Batch);
    let one = tuned_entries(&text, TuneMode::OneCube);
    move |threads, mode| {
        let of_mode = match mode {
            TuneMode::OneCube => nearest_lanes(&one, threads),
            TuneMode::Batch => None,
        };
        of_mode
            .or_else(|| nearest_lanes(&batch, threads))
            .unwrap_or_else(|| untuned_lanes(metric))
    }
}

#[cfg(test)]
mod tests {
    use super::{nearest_lanes, tuned_entries, TuneMode, TUNE_HEADER};
    use crate::metric::Metric;

    /// A tune file: the entries of each mode; lines of other kinds and the
    /// files of the previous `bench tune` (no header) are not used.
    #[test]
    fn tune_files_are_read_by_mode() {
        let text =
            format!("{TUNE_HEADER}\nbatch 1 24\nbatch 16 12\none 1 32\nlater 3 4\none x 8\n");
        assert_eq!(tuned_entries(&text, TuneMode::Batch), [(1, 24), (16, 12)]);
        assert_eq!(tuned_entries(&text, TuneMode::OneCube), [(1, 32)]);
        // (As the previous `bench tune` wrote them, and one with zeros.)
        assert_eq!(tuned_entries("1 48\n8 24\n", TuneMode::Batch), []);
        let zeros = format!("{TUNE_HEADER}\nbatch 0 24\nbatch 4 0\n");
        assert_eq!(tuned_entries(&zeros, TuneMode::Batch), []);
        assert_eq!(tuned_entries("", TuneMode::Batch), []);
    }

    /// The entry of the nearest thread count is the nearest as a ratio.
    #[test]
    fn nearest_thread_count_is_by_ratio() {
        let entries = [(1, 10), (8, 20), (16, 30)];
        let lanes = |threads| nearest_lanes(&entries, threads);
        assert_eq!(lanes(1), Some(10));
        assert_eq!(lanes(2), Some(10));
        // (4 is 4 times 1 and half of 8.)
        assert_eq!(lanes(4), Some(20));
        assert_eq!(lanes(8), Some(20));
        assert_eq!(lanes(12), Some(30));
        assert_eq!(lanes(16), Some(30));
        assert_eq!(lanes(1000), Some(30));
        // As near to both: the larger count's.
        assert_eq!(nearest_lanes(&[(1, 10), (16, 30)], 4), Some(30));
        assert_eq!(nearest_lanes(&[(16, 30), (1, 10)], 4), Some(30));
        assert_eq!(nearest_lanes(&[], 4), None);
        assert_eq!(
            nearest_lanes(&[(usize::MAX, 7), (1, 9)], usize::MAX),
            Some(7)
        );
    }

    /// `default_lanes` on a table's tune file: the mode's entry, else the
    /// batch's, else the untuned default (also for a file of the previous
    /// `bench tune`).
    #[test]
    #[cfg_attr(miri, ignore = "files")]
    fn default_lanes_use_the_tune_file() {
        let dir = std::env::temp_dir().join(format!("egg-solver-tune-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let table = dir.join("h0").to_str().unwrap().to_string();
        let untuned = super::untuned_lanes(Metric::Htm);
        assert!(!super::is_tuned(&table));
        assert_eq!(
            super::default_lanes(&table, Metric::Htm)(8, TuneMode::Batch),
            untuned
        );
        let best = [
            (TuneMode::Batch, 1, 12),
            (TuneMode::Batch, 8, 16),
            (TuneMode::OneCube, 8, 20),
        ];
        let saved = super::save_tuned_lanes(&table, &best).unwrap();
        assert_eq!(saved, format!("{table}.tune"));
        assert!(super::is_tuned(&table));
        let lanes = super::default_lanes(&table, Metric::Htm);
        assert_eq!(lanes(1, TuneMode::Batch), 12);
        assert_eq!(lanes(6, TuneMode::Batch), 16);
        assert_eq!(lanes(1, TuneMode::OneCube), 20);
        // Only batch entries: for both modes.
        super::save_tuned_lanes(&table, &best[..2]).unwrap();
        assert_eq!(
            super::default_lanes(&table, Metric::Htm)(8, TuneMode::OneCube),
            16
        );
        // A file of the previous `bench tune`.
        std::fs::write(&saved, "1 48\n8 48\n").unwrap();
        assert!(!super::is_tuned(&table));
        assert_eq!(
            super::default_lanes(&table, Metric::Htm)(8, TuneMode::Batch),
            untuned
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn previous_table_magic_is_accepted() {
        let trailer = super::Trailer {
            k: 0,
            base: 8,
            data_bytes: crate::tables::h48_bytes(0),
            distribution: None,
            checksum: Some(123),
            metric: Metric::Htm,
            codes: Codes::Min,
        };
        let modern = trailer.to_bytes();
        let mut previous = super::LEGACY_MAGIC.as_bytes().to_vec();
        previous.extend_from_slice(modern.strip_prefix(super::MAGIC.as_bytes()).unwrap());
        previous.resize(super::TRAILER_LEN, 0);
        assert_eq!(super::Trailer::parse(&previous).unwrap(), Some(trailer));
        assert_eq!(super::Trailer::parse(&modern).unwrap(), Some(trailer));
    }

    use super::*;

    #[test]
    fn trailer_roundtrip() {
        let t = Trailer {
            k: 7,
            base: 9,
            data_bytes: 3_891_363_840,
            distribution: Some([88_529_771, 897_323_586, 6_126_261_227, 7_936_519_016]),
            checksum: Some(0x0123_4567_89ab_cdef),
            metric: Metric::Htm,
            codes: Codes::Min,
        };
        let bytes = t.to_bytes();
        assert_eq!(bytes.len() as u64, TRAILER_BYTES);
        assert_eq!(Trailer::parse(&bytes).unwrap(), Some(t));
        let bare = Trailer {
            distribution: None,
            checksum: None,
            ..t
        };
        assert_eq!(Trailer::parse(&bare.to_bytes()).unwrap(), Some(bare));
        // No magic: no trailer. Magic but garbage: an error.
        assert_eq!(Trailer::parse(&[0u8; 64]).unwrap(), None);
        assert!(Trailer::parse(format!("{MAGIC}k 7\n").as_bytes()).is_err());
        assert!(Trailer::parse(format!("{MAGIC}k x\nbase 9\nbytes 1\n").as_bytes()).is_err());
        // Another index layout is refused, unknown keys are not.
        let other = format!("{MAGIC}layout h48-parity\nk 7\nbase 9\nbytes 1\n");
        assert!(Trailer::parse(other.as_bytes()).is_err());
        let extra = format!("{MAGIC}k 7\nbase 9\nbytes 1\nmade-by gen 2\n");
        assert_eq!(
            Trailer::parse(extra.as_bytes()).unwrap().map(|t| t.k),
            Some(7)
        );
        // QTM tables: their own layout, which round-trips; HTM tables keep
        // the bytes they had.
        let qtm = Trailer {
            metric: Metric::Qtm,
            codes: Codes::Min,
            ..t
        };
        let text = qtm.to_bytes();
        assert!(String::from_utf8_lossy(&text).contains("\nlayout h48-qtm\n"));
        assert_eq!(Trailer::parse(&text).unwrap(), Some(qtm));
        assert!(String::from_utf8_lossy(&t.to_bytes()).contains("\nlayout h48\n"));
        let qtm_text = format!("{MAGIC}layout h48-qtm\nk 7\nbase 9\nbytes 1\n");
        assert_eq!(
            Trailer::parse(qtm_text.as_bytes())
                .unwrap()
                .map(|t| t.metric),
            Some(Metric::Qtm)
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "files")]
    fn trailer_write_keeps_data() {
        let path = crate::tables::scratch_path("trailer")
            .to_string_lossy()
            .into_owned();
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let t = Trailer {
            k: 0,
            base: 7,
            data_bytes: data.len() as u64,
            distribution: None,
            checksum: Some(checksum(&data, 3).unwrap()),
            metric: Metric::Htm,
            codes: Codes::Min,
        };
        // Too small for data plus trailer: refused, file untouched.
        std::fs::write(&path, &data).unwrap();
        assert!(unsafe { write_trailer(&path, &t) }.is_err());
        let overflowing = Trailer {
            data_bytes: u64::MAX,
            ..t
        };
        assert!(unsafe { write_trailer(&path, &overflowing) }.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), data);
        let mut with_room = data.clone();
        with_room.resize(data.len() + usize::try_from(TRAILER_BYTES).unwrap(), 0xAA);
        std::fs::write(&path, &with_room).unwrap();
        unsafe { write_trailer(&path, &t) }.unwrap();
        assert_eq!(read_trailer(&path).unwrap(), Some(t));
        assert_eq!(&std::fs::read(&path).unwrap()[..data.len()], &data[..]);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn checksum_sees_every_byte() {
        let mut data = vec![0u8; 3 << 20 | 0x4D];
        let c0 = checksum(&data, 4).unwrap();
        assert_eq!(
            c0,
            checksum(&data, 1).unwrap(),
            "independent of the thread count"
        );
        let (a, b) = data.split_at(2 * CHECKSUM_CHUNK);
        let parts = [chunk_hashes(a, 2).unwrap(), chunk_hashes(b, 3).unwrap()].concat();
        assert_eq!(combine_hashes(data.len() as u64, &parts), c0, "from parts");
        for pos in [0, 5, 1 << 20, (3 << 20) + 76] {
            data[pos] ^= 1;
            assert_ne!(checksum(&data, 4).unwrap(), c0, "flip at {pos}");
            data[pos] ^= 1;
        }
        assert_ne!(checksum(&data[1..], 4).unwrap(), c0);
    }
}
