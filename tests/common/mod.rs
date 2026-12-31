//! What the tests of the searches and tables share: small tables made in
//! memory (no table file needed), cubes, distances by brute force (a
//! breadth-first search, met in the middle) and the checks of tables against
//! them. `engines` runs the searches.

// (Each test program uses a part of this.)
#![allow(dead_code)]

pub mod engines;

use egg_solver::cubie::{parse_moves, CubieCube, Rng};
use egg_solver::gen::dfs;
use egg_solver::metric::Metric;
use egg_solver::simd::Cube;
use egg_solver::solver::Solver;
use egg_solver::tables::{
    default_base_metric, entry_class, entry_depth, entry_sym_to_rep, h48_bytes, h48_rows, Cocsep,
    Codes, H48Meta, H48Table, Memory, ROW_BYTES,
};
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::hash::Hash;
use std::ops::RangeInclusive;
use std::sync::OnceLock;

// Tables

/// The corner table with depths of `metric` (made once each).
pub fn corners(metric: Metric) -> &'static Cocsep {
    static TABLES: [OnceLock<Cocsep>; 5] = [const { OnceLock::new() }; 5];
    TABLES[metric as usize].get_or_init(|| Cocsep::generate_metric(metric).unwrap())
}

/// A new h0 of `metric` with `base`.
pub fn new_h0(metric: Metric, base: u8) -> H48Table {
    let threads = egg_solver::thread_count();
    egg_solver::generate_table_metric(corners(Metric::Htm), 0, base, metric, threads, false)
        .unwrap()
}

/// h0 of `metric` with `base`, at most 16 (made once each).
pub fn h0(metric: Metric, base: u8) -> &'static H48Table {
    static TABLES: [[OnceLock<H48Table>; 17]; 5] = [const { [const { OnceLock::new() }; 17] }; 5];
    TABLES[metric as usize][usize::from(base)].get_or_init(|| new_h0(metric, base))
}

/// h0 of `metric` with its default base (made once each).
pub fn default_h0(metric: Metric) -> &'static H48Table {
    h0(metric, default_base_metric(0, metric))
}

/// A solver of `metric` on tables of that metric.
pub fn solver_on_own_tables(metric: Metric) -> Solver<'static> {
    let solver = Solver::with_metric(corners(metric), default_h0(metric), metric).unwrap();
    assert_eq!(solver.metric(), metric);
    solver
}

/// A solver of `metric` (HTM or QTM) on HTM tables, h0 with `base`.
pub fn solver_on_htm_tables(metric: Metric, base: u8) -> Solver<'static> {
    let table = h0(Metric::Htm, base);
    let solver = Solver::with_metric(corners(Metric::Htm), table, metric).unwrap();
    assert_eq!(solver.metric(), metric);
    solver
}

/// `solver` without the symmetric-start filter.
pub fn unfiltered(mut solver: Solver) -> Solver {
    solver.sym_start = false;
    solver
}

/// h0 of `metric` (not CW) with `base`, by breadth-first search.
pub fn bfs_h0(metric: Metric, base: u8) -> H48Table {
    let threads = egg_solver::thread_count();
    // SAFETY: no output files.
    unsafe {
        egg_solver::generate_metric(corners(Metric::Htm), 0, base, metric, None, &[], threads)
    }
    .unwrap()
    .0
}

/// hk of `metric` with `base`, by depth-first passes (`gen::dfs`) after a
/// breadth-first prefix of `prefix_depth`.
pub fn dfs_table(metric: Metric, k: u32, base: u8, prefix_depth: u8) -> H48Table {
    dfs_table_in_parts(metric, k, base, prefix_depth, 1)
}

/// `dfs_table` made in `parts` row ranges, each in memory of its own first.
pub fn dfs_table_in_parts(
    metric: Metric,
    k: u32,
    base: u8,
    prefix_depth: u8,
    parts: u64,
) -> H48Table {
    use std::sync::atomic::Ordering::Relaxed;
    let codes = Codes::Min;
    let settings = dfs::Settings {
        k,
        base,
        threads: egg_solver::thread_count(),
        prefix_depth,
        verbose: false,
        metric,
        codes,
    };
    let generator = dfs::Generator::new(corners(Metric::Htm), settings).unwrap();
    let new_memory =
        |rows: u64| Memory::anonymous(usize::try_from(rows * ROW_BYTES).unwrap()).unwrap();
    let rows = h48_rows(k);
    let memory = new_memory(rows);
    // SAFETY: fresh writable memory, that only this function uses.
    let mut words = unsafe { memory.words() }.unwrap().iter();
    let rows_per_part = rows.div_ceil(parts);
    for start in (0..rows).step_by(usize::try_from(rows_per_part).unwrap()) {
        let range = start..(start + rows_per_part).min(rows);
        let part = new_memory(range.end - range.start);
        // SAFETY: fresh writable memory, read only after the workers finish.
        let part = unsafe { part.words() }.unwrap();
        let target = dfs::Part::of_rows(part, &range, codes);
        generator.generate(&range, &target).unwrap();
        for (from, to) in part.iter().zip(&mut words) {
            to.store(from.load(Relaxed), Relaxed);
        }
    }
    assert!(words.next().is_none(), "words after the last row");
    let meta = H48Meta {
        k,
        base,
        metric,
        codes,
    };
    H48Table::from_memory(memory, meta).unwrap()
}

/// Whether two tables of the same k have the same bytes.
pub fn same_bytes(a: &H48Table, b: &H48Table) -> bool {
    assert_eq!(a.meta().k, b.meta().k);
    let len = usize::try_from(h48_bytes(a.meta().k)).unwrap();
    a.memory().bytes().unwrap()[..len] == b.memory().bytes().unwrap()[..len]
}

// Cubes

/// The cube that `moves` make.
pub fn cube_of(moves: &str) -> CubieCube {
    CubieCube::SOLVED
        .apply_moves(&parse_moves(moves).unwrap())
        .unwrap()
}

/// Cubes made by random moves (`random_move`): `per_length` for each number
/// of moves in `lengths`.
pub fn scrambles_of(
    seed: u64,
    lengths: RangeInclusive<usize>,
    per_length: usize,
    random_move: impl Fn(&mut Rng) -> u8,
) -> Vec<CubieCube> {
    let mut rng = Rng(seed);
    let mut cubes = Vec::new();
    for length in lengths {
        for _ in 0..per_length {
            let moves: Vec<u8> = (0..length).map(|_| random_move(&mut rng)).collect();
            cubes.push(CubieCube::SOLVED.apply_moves(&moves).unwrap());
        }
    }
    cubes
}

/// `scrambles_of` with all 18 moves.
pub fn scrambles(seed: u64, lengths: RangeInclusive<usize>, per_length: usize) -> Vec<CubieCube> {
    scrambles_of(seed, lengths, per_length, |rng| rng.below_u8(18))
}

// Distances by brute force

/// Positions (as bytes) and their distances.
pub type Ball = HashMap<[u8; 32], u8>;

/// Every position within `radius` steps of `start`; `neighbors` gives the
/// positions one step from another.
pub fn ball<N: Iterator<Item = Cube>>(
    start: Cube,
    radius: u8,
    neighbors: impl Fn(Cube) -> N,
) -> Ball {
    let mut distances = Ball::from([(start.to_bytes(), 0)]);
    let mut frontier = vec![start];
    for distance in 1..=radius {
        let mut next = Vec::new();
        for cube in frontier.into_iter().flat_map(&neighbors) {
            if let Entry::Vacant(entry) = distances.entry(cube.to_bytes()) {
                entry.insert(distance);
                next.push(cube);
            }
        }
        frontier = next;
    }
    distances
}

/// The positions of `ball` with their distances.
pub fn positions(ball: &Ball) -> impl Iterator<Item = (Cube, u8)> + '_ {
    ball.iter()
        .map(|(bytes, &distance)| (Cube::from_bytes(*bytes).unwrap(), distance))
}

/// The distance between the centers of two balls, if it is at most the sum
/// of their radii: the least sum of the distances of a position in both.
pub fn meet(a: &Ball, b: &Ball) -> Option<u8> {
    a.iter()
        .filter_map(|(position, &d)| b.get(position).map(|&e| d + e))
        .min()
}

/// The least of the distances given for each key.
pub fn least<K: Eq + Hash>(distances: impl Iterator<Item = (K, u8)>) -> HashMap<K, u8> {
    let mut least = HashMap::new();
    for (key, distance) in distances {
        let entry = least.entry(key).or_insert(distance);
        *entry = distance.min(*entry);
    }
    least
}

// Checks of tables

/// Check the codes and group minima of `table` against `near`: every
/// position within `radius` of solved, with its distance. (`base + 2` at
/// least: that decides all codes, the last one meaning "`base + 3` or more".)
pub fn check_table(table: &H48Table, radius: u8, near: impl Iterator<Item = (Cube, u8)>) {
    let H48Meta {
        k, base, metric, ..
    } = table.meta();
    let name = format!("{metric} h{k} base {base}");
    assert!(radius >= base + 2, "{name}: radius {radius}");
    let entries = least(near.map(|(cube, d)| (corners(Metric::Htm).index(cube, k), d)));
    let mut counts = [0; 4];
    for (&index, &distance) in &entries {
        let (code, _) = table.get(index).unwrap();
        let want = distance.saturating_sub(base).min(3);
        assert_eq!(code, want, "{name}: index {index} distance {distance}");
        counts[usize::from(want)] += 1;
    }
    let distribution = table.distribution().unwrap();
    assert_eq!(distribution[..3], counts[..3], "{name}: an entry too low");
    let groups = least(entries.iter().map(|(&index, &d)| (index >> 6, d)));
    for (group, distance) in groups {
        if distance <= base + 2 {
            let (_, minimum) = table.get(group << 6 | 2).unwrap();
            assert_eq!(minimum, distance, "{name}: group {group}");
        }
    }
}

/// Check that the corner tables of two metrics have the same classes and
/// symmetries, and depths in `lower` at most those in `higher`.
pub fn check_corner_depths(lower: Metric, higher: Metric) {
    let (low, high) = (corners(lower), corners(higher));
    assert_eq!((low.metric(), high.metric()), (lower, higher));
    assert_eq!(low.entries().len(), high.entries().len());
    for (i, (&a, &b)) in low.entries().iter().zip(high.entries()).enumerate() {
        assert_eq!(entry_class(a), entry_class(b), "coordinate {i}");
        assert_eq!(entry_sym_to_rep(a), entry_sym_to_rep(b), "coordinate {i}");
        assert!(entry_depth(a) <= entry_depth(b), "coordinate {i}");
    }
}
