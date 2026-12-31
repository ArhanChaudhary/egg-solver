//! The files of the tables of generators: the data, then a trailer like that of
//! the H48 tables (`tables::file`), with a layout of its own, so that searches
//! with the face turns refuse them, and lines for the metric and the
//! generators.

use super::set::GeneratorSet;
use super::table::{table_bytes, Table, MAX_BASE, MAX_K};
use crate::metric::Metric;
use crate::tables::file::{self, LoadOptions, MAGIC, TRAILER_LEN};
use crate::tables::{Memory, TableError};

/// The layout of the trailers.
const LAYOUT: &str = "h48-generators";

/// What a file says of its table.
#[derive(Clone, Debug)]
pub struct Header {
    pub set: GeneratorSet,
    pub k: u32,
    pub base: u8,
    /// `tables::file::checksum` of the data.
    pub checksum: u64,
}

impl Header {
    /// The bytes of data in the file.
    #[must_use]
    pub fn data_bytes(&self) -> u64 {
        table_bytes(&self.set, self.k)
    }

    /// That of the file at `path`, or `None` if it is no table of generators.
    ///
    /// # Errors
    /// If the file cannot be read or its header is damaged.
    pub fn read(path: &str) -> Result<Option<Header>, TableError> {
        match file::read_end(path)? {
            Some(bytes) => Header::parse(&bytes),
            None => Ok(None),
        }
    }

    fn parse(bytes: &[u8]) -> Result<Option<Header>, TableError> {
        let Some(text) = file::trailer_text(bytes)? else {
            return Ok(None);
        };
        let value = |key: &str| {
            let mut lines = text.lines().filter_map(|line| line.split_once(' '));
            lines.find_map(|(name, value)| (name == key).then_some(value))
        };
        if value("layout") != Some(LAYOUT) {
            return Ok(None);
        }
        let invalid = |key: &str| TableError::MalformedTrailer(format!("no usable {key}"));
        let number = |key: &str| value(key)?.parse::<u64>().ok();
        let metric = value("metric").and_then(Metric::parse);
        let metric = metric.ok_or_else(|| invalid("metric"))?;
        let set = value("generators").and_then(|text| GeneratorSet::parse(text, metric).ok());
        let k = number("k").and_then(|k| u32::try_from(k).ok());
        let base = number("base").and_then(|base| u8::try_from(base).ok());
        let checksum = value("checksum").and_then(|sum| u64::from_str_radix(sum, 16).ok());
        let header = Header {
            set: set.ok_or_else(|| invalid("generators"))?,
            k: k.filter(|k| *k <= MAX_K).ok_or_else(|| invalid("k"))?,
            base: base
                .filter(|base| *base <= MAX_BASE)
                .ok_or_else(|| invalid("base"))?,
            checksum: checksum.ok_or_else(|| invalid("checksum"))?,
        };
        if number("bytes") != Some(header.data_bytes()) {
            return Err(invalid("size"));
        }
        Ok(Some(header))
    }

    /// The trailer.
    fn to_bytes(&self) -> Result<Vec<u8>, TableError> {
        let Header {
            set,
            k,
            base,
            checksum,
        } = self;
        let text = format!(
            "{MAGIC}layout {LAYOUT}\nk {k}\nbase {base}\nbytes {}\nmetric {}\ngenerators {}\n\
             checksum {checksum:016x}\n",
            self.data_bytes(),
            set.metric(),
            set.text(),
        );
        let mut bytes = text.into_bytes();
        // (A NUL ends the text.)
        if bytes.len() >= TRAILER_LEN {
            return Err(TableError::LongGenerators);
        }
        bytes.resize(TRAILER_LEN, 0);
        Ok(bytes)
    }

    /// Whether the generators fit into a file.
    ///
    /// # Errors
    /// `LongGenerators` if not.
    pub fn check_length(set: &GeneratorSet) -> Result<(), TableError> {
        let set = set.clone();
        let header = Header {
            set,
            k: MAX_K,
            base: MAX_BASE,
            checksum: 0,
        };
        header.to_bytes().map(drop)
    }

    /// Write it at the end of the file at `path`, after the data.
    ///
    /// # Errors
    /// If the generators are too long, there is no room after the data, or
    /// the file cannot be written.
    ///
    /// # Safety
    /// As `tables::file::write_trailer`.
    pub unsafe fn write(&self, path: &str) -> Result<(), TableError> {
        // SAFETY: the caller's contract.
        unsafe { file::write_end(path, self.data_bytes(), &self.to_bytes()?) }
    }
}

impl Table {
    /// What a file of this table says of it.
    ///
    /// # Errors
    /// If a thread panicked.
    pub fn header(&self, threads: usize) -> Result<Header, TableError> {
        Ok(Header {
            set: self.set().clone(),
            k: self.k(),
            base: self.base(),
            checksum: file::checksum(self.memory().bytes()?, threads)?,
        })
    }

    /// Write the table to a new file at `path`.
    ///
    /// # Errors
    /// If the generators are too long or the file cannot be written.
    pub fn save(&self, path: &str) -> Result<(), TableError> {
        let trailer = self.header(crate::thread_count())?.to_bytes()?;
        let data = self.memory().bytes()?;
        std::fs::write(path, [data, &trailer].concat()).map_err(file::io_error(path))
    }

    /// Load the table at `path` for `set`, whose moves must be those of the
    /// table. Shared memory segments are not used.
    ///
    /// # Errors
    /// If the file is no table of generators, is one of other moves, or cannot
    /// be read, or there is not enough memory.
    ///
    /// # Safety
    /// A mapped file must not be changed or truncated while the table is used.
    pub unsafe fn open(
        path: &str,
        set: &GeneratorSet,
        options: &LoadOptions,
    ) -> Result<Table, TableError> {
        let malformed = |what: &str| TableError::MalformedTrailer(what.to_string());
        let header = Header::read(path)?.ok_or_else(|| malformed("not a table of generators"))?;
        if !header.set.same_moves(set) {
            let name = |set: &GeneratorSet| format!("{} ({})", set.text(), set.metric());
            return Err(TableError::OtherGenerators {
                table: name(&header.set),
                asked: name(set),
            });
        }
        let len =
            usize::try_from(header.data_bytes()).map_err(|_| TableError::TooLarge(header.k))?;
        let file_len = std::fs::metadata(path).map_err(file::io_error(path))?.len();
        if file_len < file::file_bytes(header.data_bytes(), false) {
            return Err(malformed("the file is shorter than its table"));
        }
        // SAFETY: the caller's contract.
        let memory = unsafe { Memory::load(path, len, options.mode_for(path), options.prefault) }?;
        Ok(Table::new(set, memory, header.k, header.base))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::Rng;
    use crate::simd::Cube;
    use crate::tables::file::LoadMode;
    use crate::tables::scratch_path;

    fn set(text: &str, metric: Metric) -> GeneratorSet {
        GeneratorSet::parse(text, metric).unwrap()
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn tables_are_read_as_written() {
        let path = scratch_path("generators");
        let path = path.to_str().unwrap();
        for metric in [Metric::Qtm, Metric::Cw] {
            let table = Table::generate(&set("U L, F R B", metric), 1, 9, 2, |_| {}).unwrap();
            table.save(path).unwrap();
            // (Other text, the same moves.)
            let written = set("F R (B); U4 (U L)", metric);
            for mode in [LoadMode::Copy, LoadMode::Map] {
                let options = LoadOptions {
                    mode,
                    ..LoadOptions::default()
                };
                let read = unsafe { Table::open(path, &written, &options) }.unwrap();
                assert_eq!((read.k(), read.base()), (1, 9));
                assert_eq!(read.set().text(), "F R (B), U4 (U L)");
                let len = table.memory().len();
                assert!(table.memory().bytes().unwrap() == &read.memory().bytes().unwrap()[..len]);
                let mut rng = Rng(5);
                for side in [0, 1] {
                    let mut cube = Cube::solved();
                    for _ in 0..100 {
                        assert_eq!(table.bound(cube, side, 0), read.bound(cube, side, 0));
                        cube = cube.apply_move(crate::cubie::Move::ALL[rng.below_usize(18)]);
                    }
                }
            }
            for other in [set("U L, F R", metric), set("U L, F R B", Metric::Htm)] {
                let opened = unsafe { Table::open(path, &other, &LoadOptions::default()) };
                assert!(matches!(opened, Err(TableError::OtherGenerators { .. })));
            }
            // (The solvers of face turns refuse it.)
            assert!(crate::tables::read_meta(path).is_err());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn damaged_headers_are_refused() {
        let set = set("U L, (F R)2 B'", Metric::Qtm);
        let header = Header {
            set,
            k: 3,
            base: 17,
            checksum: 0xABCD,
        };
        let text = String::from_utf8(header.to_bytes().unwrap()).unwrap();
        let read = Header::parse(text.as_bytes()).unwrap().unwrap();
        assert_eq!((read.k, read.base, read.checksum), (3, 17, 0xABCD));
        assert_eq!(read.set.text(), "U L, (F R)2 B'");
        assert_eq!(read.set.metric(), Metric::Qtm);
        for (from, to) in [
            ("k 3", "k 4"),
            ("k 3", "k 12"),
            ("base 17", "base x"),
            ("base 17", "base 250"),
            ("metric qtm", "metric atm"),
            ("metric qtm", "metric cw"),
            ("generators U L", "generators U X"),
            ("checksum", "sum"),
        ] {
            assert!(text.contains(from));
            let damaged = text.replace(from, to);
            assert!(Header::parse(damaged.as_bytes()).is_err(), "{to}");
        }
        for other in [text.replace("generators\n", "\n"), text.replace("egg", "")] {
            assert!(Header::parse(other.as_bytes()).unwrap().is_none());
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn long_generators_are_refused() {
        let fits = |n: usize| {
            let text = format!("{} , R", "U L ".repeat(n));
            Header::check_length(&set(&text, Metric::Qtm)).is_ok()
        };
        assert!(fits(900));
        assert!(!fits(1000));
    }
}
