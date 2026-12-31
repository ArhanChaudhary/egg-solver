//! Tables without a name: which file a run uses if it is given none or a
//! folder, and what the files made there are called.

use super::make::{once, FaceTable, GeneratorTable, Recipe, PARTIAL};
use super::progress::{generation, Lines};
use super::screen::note;
use super::{gib, preflight, BadInput, LoadArgs};
use crate::generators::file::Header;
use crate::generators::set::GeneratorSet;
use crate::generators::table::{quick_base, table_bytes, MAX_K};
use crate::metric::Metric;
use crate::tables::file::combine_hashes;
use crate::tables::{default_base_metric, h48_bytes, read_meta, Codes, H48Meta};
use anyhow::Context as _;
use std::cmp::Reverse;
use std::path::Path;
use std::time::Instant;

/// The folder of the tables if none is named, in the current one.
pub const FOLDER: &str = "tables";

/// The moves that a table is for.
#[derive(Clone, Copy, Debug)]
pub enum Moves<'a> {
    Faces(Metric),
    Generators(&'a GeneratorSet),
}

impl Moves<'_> {
    fn describe(self) -> String {
        match self {
            Moves::Faces(metric) => format!("--metric {metric}"),
            Moves::Generators(set) => super::generator_options(set),
        }
    }
}

/// Whether `path` is a folder: one that is there, or a name with a slash at the
/// end.
#[must_use]
pub fn is_folder(path: &str) -> bool {
    path.ends_with('/') || Path::new(path).is_dir()
}

/// The file `name` in `folder`.
#[must_use]
pub fn in_folder(folder: &str, name: &str) -> String {
    format!("{}/{name}", folder.trim_end_matches('/'))
}

/// The table to solve `moves` with: the file `given`, or the best one for them
/// in the folder `given` (none: `FOLDER`). If that is smaller than the one
/// that is made in seconds (`Recipe::first`), or there is none, this one is
/// made, if there is room for it.
///
/// # Errors
/// If there is no table and none can be made.
/// # Safety
/// As `LoadArgs::open`.
pub unsafe fn table(
    given: Option<&str>,
    moves: Moves<'_>,
    load: LoadArgs,
    threads: usize,
) -> anyhow::Result<String> {
    let given = given.filter(|path| !path.is_empty());
    let folder = match given {
        Some(path) if !is_folder(path) => return Ok(path.to_string()),
        folder => folder.unwrap_or(FOLDER),
    };
    if matches!(moves, Moves::Generators(_)) {
        load.check_generators()?;
    }
    // SAFETY: the caller's contract.
    let found = unsafe { find(folder, moves, load) };
    let path = match found {
        Some(Found { path, rank }) if rank.0 >= first_bytes(moves) => path,
        found => match (make_first(folder, &Recipe::first(moves), threads), found) {
            (Err(error), Some(found)) if error.is::<BadInput>() => {
                note(&format!("using smaller table {}: {error:#}", found.path));
                found.path
            }
            (made, _) => made?,
        },
    };
    log::info!("table {path}: for {} in {folder}", moves.describe());
    Ok(path)
}

/// `table`, but an error if there is none.
///
/// # Errors
/// If the folder has no table for `moves`.
/// # Safety
/// As `LoadArgs::open`.
pub unsafe fn existing(given: &str, moves: Moves<'_>, load: LoadArgs) -> anyhow::Result<String> {
    if !is_folder(given) {
        return Ok(given.to_string());
    }
    // SAFETY: the caller's contract.
    let found = unsafe { find(given, moves, load) };
    let none = || BadInput(format!("no table for {} in {given}", moves.describe()));
    Ok(found.ok_or_else(none)?.path)
}

/// A table in a folder.
struct Found {
    path: String,
    rank: Rank,
}

/// How good a table is, the better one of two the greater: its bytes, how far
/// its base is from the best one, whether it is dense, and its base.
type Rank = (u64, Reverse<u8>, bool, u8);

/// The best table of `moves` in `folder` that there is memory for: the largest,
/// of those of a size the one with the base that is the best for it.
unsafe fn find(folder: &str, moves: Moves<'_>, load: LoadArgs) -> Option<Found> {
    let files = std::fs::read_dir(folder).ok()?;
    let mut found: Vec<Found> = files
        .filter_map(|file| {
            let name = file.ok()?.file_name().into_string().ok()?;
            let path = in_folder(folder, &name);
            let rank = rank(&path, moves).filter(|_| !name.ends_with(PARTIAL))?;
            Some(Found { path, rank })
        })
        .collect();
    found.sort_by(|a, b| b.rank.cmp(&a.rank).then_with(|| a.path.cmp(&b.path)));
    let fits = |table: &Found| {
        // SAFETY: the caller's contract.
        let there = unsafe { load.has_memory(&table.path, moves) };
        if let Err(error) = &there {
            note(&format!("skipping table {}: {error:#}", table.path));
        }
        there.is_ok()
    };
    found.into_iter().find(fits)
}

/// How good the file at `path` is as a table of `moves`, or `None` if it is
/// none.
fn rank(path: &str, moves: Moves<'_>) -> Option<Rank> {
    if !Path::new(path).is_file() {
        return None;
    }
    match moves {
        Moves::Faces(metric) => {
            let meta = read_meta(path).ok()?;
            let off = meta.base.abs_diff(default_base_metric(meta.k, metric));
            let dense = meta.codes == Codes::Dense;
            let rank = (h48_bytes(meta.k), Reverse(off), dense, meta.base);
            (meta.metric == metric).then_some(rank)
        }
        Moves::Generators(set) => {
            let header = Header::read(path).ok()??;
            let rank = (header.data_bytes(), Reverse(0), false, header.base);
            header.set.same_moves(set).then_some(rank)
        }
    }
}

/// The file for the table `recipe` in `folder`, which is made if there is none.
///
/// # Errors
/// If the folder cannot be made.
pub fn new_file(folder: &str, recipe: &Recipe<'_>) -> anyhow::Result<String> {
    std::fs::create_dir_all(folder).with_context(|| format!("cannot create folder {folder}"))?;
    Ok(in_folder(folder, &recipe.name()))
}

/// Make the table `recipe` in `folder`, telling so.
fn make_first(folder: &str, recipe: &Recipe<'_>, threads: usize) -> anyhow::Result<String> {
    let path = new_file(folder, recipe)?;
    let bytes = recipe.bytes();
    let smaller = "a smaller table (`gen 2`)";
    let hint = format!("another folder (--table FOLDER), {smaller}");
    preflight::files(&[("table", &path, bytes)], &hint)?;
    let needed = bytes + preflight::GENERATOR_OVERHEAD;
    preflight::memory("generating table", needed, smaller)?;
    once(&path, recipe, |partial| {
        note(&format!("generating table {path} ({:.2} GiB)", gib(bytes)));
        let start = Instant::now();
        let shown = generation("table".to_string(), Lines::Logged);
        recipe.make(partial, threads)?;
        drop(shown);
        note(&format!(
            "generated in {:.1}s",
            start.elapsed().as_secs_f64()
        ));
        Ok(())
    })?;
    Ok(path)
}

/// The name of the file of a table of face turns, such as `htm-h7-base9` and
/// `atm-h4-base6-dense`.
#[must_use]
pub fn face_table_name(meta: H48Meta) -> String {
    let H48Meta {
        k,
        base,
        metric,
        codes,
    } = meta;
    // (Named only if there are two layouts.)
    let layout = match (codes, Codes::best(k, metric)) {
        (Codes::Dense, _) => "-dense",
        (Codes::Min, Codes::Dense) => "-min",
        (Codes::Min, Codes::Min) => "",
    };
    format!("{metric}-h{k}-base{base}{layout}")
}

/// The name of the file of a table of generators, such as `cw-UL_FRB-k4-base26`:
/// a wide move is `Rw` (`r` and `R` can be the same name to a file system), an
/// anticlockwise turn `R3`. (No other move is called `X`, `Y` or `Z`.)
#[must_use]
pub fn generator_table_name(table: &GeneratorTable<'_>) -> String {
    /// Longer lists are cut, and marked with a checksum.
    const LONGEST: usize = 100;
    let GeneratorTable { set, k, base } = table;
    let generators = set.generators().iter().map(|generator| {
        let turns = crate::layers::format_turns(&generator.word.turns);
        let turns = turns.replace(' ', "").replace('\'', "3");
        let letter = |c: char| match c {
            'a'..'x' => format!("{}w", c.to_ascii_uppercase()),
            _ => c.to_string(),
        };
        turns.chars().map(letter).collect::<String>()
    });
    let mut generators = generators.collect::<Vec<_>>().join("_");
    if generators.len() > LONGEST {
        let sum = combine_hashes(0, &generators.bytes().map(u64::from).collect::<Vec<_>>());
        generators.truncate(LONGEST);
        generators = format!("{generators}_etc{sum:016x}");
    }
    format!("{}-{generators}-k{k}-base{base}", set.metric())
}

impl<'a> Recipe<'a> {
    /// The table of `moves` that is made if there is none: in seconds, of about
    /// half a GiB.
    #[must_use]
    pub fn first(moves: Moves<'a>) -> Recipe<'a> {
        match moves {
            Moves::Faces(metric) => Recipe::Faces(FaceTable::first(metric)),
            Moves::Generators(set) => Recipe::Generators(GeneratorTable::first(set)),
        }
    }

    /// The name of its file: all that tells it from other tables.
    #[must_use]
    pub fn name(&self) -> String {
        match self {
            Recipe::Faces(table) => face_table_name(table.meta),
            Recipe::Generators(table) => generator_table_name(table),
        }
    }
}

/// The size of `Recipe::first` in bytes.
fn first_bytes(moves: Moves<'_>) -> u64 {
    match moves {
        Moves::Faces(metric) => h48_bytes(FaceTable::first(metric).meta.k),
        Moves::Generators(set) => table_bytes(set, first_k(set)),
    }
}

/// The largest K for a table of `set` of at most 640 MiB, and of no more bytes
/// than there are positions.
fn first_k(set: &GeneratorSet) -> u32 {
    let most = set.solvable().count().min(640 << 20);
    let fits = |k: &u32| u128::from(table_bytes(set, *k)) <= most;
    (0..=MAX_K).rev().find(fits).unwrap_or(0)
}

impl<'a> GeneratorTable<'a> {
    /// One of about half a GiB that is made in seconds.
    #[must_use]
    pub fn first(set: &'a GeneratorSet) -> Self {
        let k = first_k(set);
        let base = quick_base(set, k);
        GeneratorTable { set, k, base }
    }
}

impl FaceTable<'_> {
    /// h4 with a base that is made in seconds.
    #[must_use]
    pub fn first(metric: Metric) -> Self {
        let (k, base) = match metric {
            Metric::Htm => (4, 8),
            Metric::Qtm => (4, 10),
            Metric::Atm => (4, 6),
            Metric::Stm => (4, 7),
            Metric::Cw => (4, 12),
        };
        let codes = Codes::best(k, metric);
        FaceTable::new(H48Meta {
            k,
            base,
            metric,
            codes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_face_tables() {
        let name = |k, base, metric, codes| {
            face_table_name(H48Meta {
                k,
                base,
                metric,
                codes,
            })
        };
        assert_eq!(name(7, 9, Metric::Htm, Codes::Min), "htm-h7-base9");
        assert_eq!(name(4, 6, Metric::Atm, Codes::Dense), "atm-h4-base6-dense");
        assert_eq!(name(4, 6, Metric::Stm, Codes::Min), "stm-h4-base6-min");
        assert_eq!(name(11, 8, Metric::Atm, Codes::Min), "atm-h11-base8");
    }

    fn generators_name(text: &str, metric: Metric) -> String {
        let set = GeneratorSet::parse(text, metric).unwrap();
        let (k, base) = (4, 9);
        generator_table_name(&GeneratorTable { set: &set, k, base })
    }

    /// The names tell all sets apart, also if case does not count.
    #[test]
    fn names_of_generator_tables() {
        for (text, name) in [
            ("U L, F R B", "UL_FRB"),
            ("(U L)2' , r2", "L3U3L3U3_Rw2"),
            ("R, Rw, M', E2", "R_Rw_M3_E2"),
            ("U, x, r y2 z'", "U_x_Rwy2z3"),
        ] {
            assert_eq!(
                generators_name(text, Metric::Cw),
                format!("cw-{name}-k4-base9")
            );
        }
        assert_eq!(generators_name("U L", Metric::Qtm), "qtm-UL-k4-base9");
        let long = |last: &str| generators_name(&format!("(R U2 F' D)30, {last}"), Metric::Htm);
        assert!(long("U").len() < 150, "{}", long("U"));
        assert_ne!(long("U"), long("D"));
    }

    /// A name is read back as the same generators.
    #[test]
    fn names_are_generators() {
        for text in [
            "U L, F R B",
            "r' u2 M, E' S2 b, D",
            "U2, (R f)3'",
            "R z, x', b y2",
        ] {
            let name = generators_name(text, Metric::Qtm);
            let list = name.split('-').nth(1).unwrap().replace('_', ", ");
            let set = |text: &str| GeneratorSet::parse(text, Metric::Qtm).unwrap();
            assert!(set(&list).same_moves(&set(text)), "{text}: {list}");
        }
    }

    /// The first tables are of about half a GiB, and of small groups smaller.
    #[test]
    fn first_tables() {
        let metrics = [
            Metric::Htm,
            Metric::Qtm,
            Metric::Atm,
            Metric::Stm,
            Metric::Cw,
        ];
        for metric in metrics {
            let table = Recipe::first(Moves::Faces(metric));
            assert_eq!(table.bytes() >> 20, 463);
        }
        for (text, metric, name) in [
            ("U L, F R B", Metric::Cw, "cw-UL_FRB-k4-base26"),
            ("U L, F R B", Metric::Qtm, "qtm-UL_FRB-k5-base16"),
        ] {
            let set = GeneratorSet::parse(text, metric).unwrap();
            assert_eq!(Recipe::first(Moves::Generators(&set)).name(), name);
        }
        let set = GeneratorSet::parse("U2, D2, R2, L2, F2, B2", Metric::Htm).unwrap();
        let bytes = Recipe::first(Moves::Generators(&set)).bytes();
        assert!(bytes < 100 << 20, "{bytes}");
    }

    #[test]
    fn folders() {
        assert!(is_folder("src") && is_folder("new/") && !is_folder("Cargo.toml"));
        assert!(!is_folder("new"));
        assert_eq!(in_folder("a/b/", "c"), "a/b/c");
        assert_eq!(in_folder("/", "c"), "/c");
    }
}
