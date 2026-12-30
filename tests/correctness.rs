//! End-to-end correctness: the table generator against brute force, and
//! the solvers (recursive, stream lanes, work-sharing lanes) against known
//! optimal lengths and an independent plain IDA*. The tables here are h0
//! tables generated in memory (no table file needed).

mod common;

use common::engines::{check_engines, check_run, run, Engine};
use common::{
    ball, bfs_h0, check_table, corners, cube_of, dfs_table, dfs_table_in_parts, h0, positions,
    same_bytes, scrambles, solver_on_htm_tables, unfiltered, Ball,
};
use egg_solver::coord::cocsep;
use egg_solver::cubie::{conjugate, symmetries, CubieCube, Move, Rng};
use egg_solver::gen::collapse;
use egg_solver::metric::Metric;
use egg_solver::simd::Cube;
use egg_solver::solver::Solver;
use egg_solver::symstart::SymFilter;
use egg_solver::tables::entry_depth;

/// A solver on an h0 with base 8.
fn solver() -> Solver<'static> {
    solver_on_htm_tables(Metric::Htm, 8)
}

/// The scrambles of `testdata/depth15.txt`: optimal solutions of 15 moves.
fn depth_15() -> Vec<CubieCube> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/depth15.txt");
    let text = std::fs::read_to_string(path).unwrap();
    let scrambles = text.lines().filter(|line| !line.trim().is_empty());
    scrambles.map(cube_of).collect()
}

/// Every position within 5 moves of solved.
fn solved_ball() -> Ball {
    ball(Cube::solved(), 5, |cube| {
        Move::ALL.into_iter().map(move |mv| cube.apply_move(mv))
    })
}

/// Generate h0 with a small base and check every entry of depth <= 5 against
/// brute force (this exercises the BFS and the self-symmetry handling).
#[test]
fn h0_table_matches_brute_force() {
    let (corners, threads) = (corners(Metric::Htm), egg_solver::thread_count());
    // SAFETY: no output files.
    let (table, _) = unsafe { egg_solver::generate(corners, 0, 3, None, &[], threads) }.unwrap();
    check_table(&table, 5, positions(&solved_ball()));
}

/// The optimal lengths of `cubes` by an independent search: plain IDA* with
/// only the corner (cocsep) bound.
fn reference_lengths(cubes: &[CubieCube]) -> Vec<usize> {
    /// A solution of exactly `depth` moves, not starting on `last_face`?
    fn search(cube: Cube, depth: u8, last_face: usize) -> bool {
        if depth == 0 {
            return cube.is_solved();
        }
        if entry_depth(corners(Metric::Htm).entries()[cocsep(cube)]) > depth {
            return false;
        }
        (Move::ALL.into_iter())
            .filter(|mv| mv.index() / 3 != last_face)
            .any(|mv| search(cube.apply_move(mv), depth - 1, mv.index() / 3))
    }
    let length = |cube: &CubieCube| {
        let cube = Cube::from_cubie(cube);
        let length = (0..=20).find(|&depth| search(cube, depth, 6));
        usize::from(length.unwrap())
    };
    cubes.iter().map(length).collect()
}

#[test]
fn solves_known_depth_15() {
    let engines = [Engine::Recursive];
    check_engines(
        "depth 15",
        &engines,
        &solver(),
        &depth_15()[..48],
        &[15; 48],
    );
}

#[test]
fn short_scrambles_are_optimal() {
    let cubes = scrambles(42, 0..=8, 12);
    let want = reference_lengths(&cubes);
    check_engines("short", &[Engine::Recursive], &solver(), &cubes, &want);
}

#[test]
fn symmetric_positions() {
    // Positions with lots of symmetry stress the symmetry handling.
    let cubes = ["U2 D2 R2 L2 F2 B2", "R2 L2 U2 D2", "U D' R L' F B' U D'"].map(cube_of);
    let engines = [Engine::Recursive];
    check_engines("symmetric", &engines, &solver(), &cubes, &[6, 4, 8]);
}

#[test]
fn table_value_is_symmetry_invariant() {
    let code = |cube: Cube| {
        let index = corners(Metric::Htm).index(cube, 0);
        h0(Metric::Htm, 8).get(index).unwrap().0
    };
    let mut rng = Rng(99);
    for _ in 0..500 {
        let cube = Cube::from_cubie(&CubieCube::random(&mut rng));
        for sym in 0..48 {
            assert_eq!(code(cube.transform(sym)), code(cube), "symmetry {sym}");
        }
    }
}

#[test]
fn lanes_solve_known_depth_15() {
    let engines = [Engine::Stream(4, 1), Engine::Stream(4, 7)];
    check_engines(
        "depth 15",
        &engines,
        &solver(),
        &depth_15()[..40],
        &[15; 40],
    );
}

#[test]
fn lanes_short_scrambles_are_optimal() {
    let cubes = scrambles(4242, 0..=8, 10);
    let want = reference_lengths(&cubes);
    check_engines("short", &[Engine::Stream(4, 5)], &solver(), &cubes, &want);
}

#[test]
fn share_solve_known_depth_15() {
    // Batch, one cube at a time, a few at a time; one lane, several lanes.
    let engines = [
        Engine::Share(4, 7, usize::MAX),
        Engine::Share(4, 7, 1),
        Engine::Share(3, 1, 2),
        Engine::Share(1, 5, 3),
    ];
    check_engines(
        "depth 15",
        &engines,
        &solver(),
        &depth_15()[..40],
        &[15; 40],
    );
}

/// One cube at a time with idle lanes and threads: lanes split each other's
/// jobs and threads donate pieces.
#[test]
fn share_splits_and_donates() {
    let engine = Engine::Share(4, 12, 1);
    let run = check_run(
        "depth 15",
        engine,
        &solver(),
        &depth_15()[40..52],
        &[15; 12],
    );
    for name in ["splits", "donated", "pieces"] {
        assert!(run.count(name) > 0, "{name}: {}", run.counters);
    }
}

/// Few cubes in progress for the threads (at most threads / 8): longer
/// prefixes early (extended by two moves in parallel), staged builds, and
/// threads staying with their cubes.
#[test]
fn share_few_cubes() {
    let engines = [
        Engine::Share(8, 3, 1),
        Engine::Share(9, 2, 1),
        Engine::Share(16, 1, 2),
    ];
    check_engines(
        "depth 15",
        &engines,
        &solver(),
        &depth_15()[..24],
        &[15; 24],
    );
}

/// Many short runs with small thread and lane counts (races of the
/// mailboxes, the open list, builds and cube hand-over): every solution
/// optimal, every cube reported once.
#[test]
fn share_stress() {
    let mut cubes = scrambles(4244, 0..=8, 6);
    let mut want = reference_lengths(&cubes);
    cubes.extend(&depth_15()[60..66]);
    want.resize(cubes.len(), 15);
    for run in 0..40 {
        let threads = [2, 3, 8, 9, 16][run % 5];
        let lanes = [1, 2, 5][run % 3];
        let max_active = [1, 2, usize::MAX, 3][run % 4];
        let engine = Engine::Share(threads, lanes, max_active);
        check_run(&format!("run {run}"), engine, &solver(), &cubes, &want);
    }
}

#[test]
fn share_short_scrambles_are_optimal() {
    let cubes = scrambles(4243, 0..=8, 10);
    let want = reference_lengths(&cubes);
    let engines = [Engine::Share(4, 5, usize::MAX), Engine::Share(4, 5, 1)];
    check_engines("short", &engines, &solver(), &cubes, &want);
}

/// Scrambles of 1 to 14 moves in share mode, whose first pass (h0: one
/// pass for the iterations from 10 up to 14, without barriers) reports a
/// solution once the iterations below its length ended: as short as the
/// recursive solver's, in batch and one cube at a time, with splits and
/// donations.
#[test]
fn share_first_pass_finds_the_shortest_solutions() {
    let cubes = scrambles(4245, 1..=14, 3);
    let want = run(Engine::Recursive, &solver(), &cubes).lengths(Metric::Htm);
    for engine in [
        Engine::Share(4, 5, usize::MAX),
        Engine::Share(8, 3, 1),
        Engine::Share(3, 1, 2),
    ] {
        let run = check_run("1 to 14 moves", engine, &solver(), &cubes, &want);
        assert!(run.count("pass_solutions") > 0, "{}", run.counters);
    }
}

/// All conjugates of a cube and of its inverse (by the 48 symmetries) have
/// the same optimal length: recursive, stream (odd lane counts) and share.
#[test]
fn conjugates_have_equal_lengths_in_all_modes() {
    let cubes: Vec<CubieCube> = (scrambles(2027, 9..=9, 3).into_iter())
        .flat_map(|cube| [cube, cube.inverse()])
        .flat_map(|cube| symmetries().iter().map(move |s| conjugate(&cube, s)))
        .collect();
    let want = run(Engine::Recursive, &solver(), &cubes).lengths(Metric::Htm);
    for group in want.chunks(96) {
        assert!(group.iter().all(|&n| n == group[0]), "{group:?}");
    }
    let engines = [
        Engine::Recursive,
        Engine::Stream(4, 1),
        Engine::Stream(4, 3),
        Engine::Stream(4, 21),
        Engine::Share(3, 2, usize::MAX),
        Engine::Share(2, 5, 1),
    ];
    check_engines("conjugates", &engines, &solver(), &cubes, &want);
}

/// The depth-first generator gives the BFS's h0 byte for byte (for any
/// prefix depth), an h2 that matches brute force (codes, group minima, no
/// entry too low), and hk that collapse to h(k-1) (`gen::collapse`).
#[test]
fn dfs_generator_matches_bfs_and_brute_force() {
    let bfs = bfs_h0(Metric::Htm, 3);
    for prefix_depth in [1, 2, 5] {
        let table = dfs_table(Metric::Htm, 0, 3, prefix_depth);
        assert!(same_bytes(&table, &bfs), "h0, prefix depth {prefix_depth}");
    }
    // h2 against all positions within 5 moves (base + 2: every code but 3
    // is decided by them).
    let h2 = dfs_table(Metric::Htm, 2, 3, 2);
    check_table(&h2, 5, positions(&solved_ball()));
    // In parts (rows of several classes and parts of a class): the same.
    let h3 = dfs_table(Metric::Htm, 3, 3, 2);
    for parts in [3, 7] {
        let table = dfs_table_in_parts(Metric::Htm, 3, 3, 2, parts);
        assert!(same_bytes(&table, &h3), "h3 in {parts} parts");
    }
    // Collapse: h3 -> h2, h3 -> h0.
    let threads = egg_solver::thread_count();
    for (small, k) in [(&h2, 2), (&bfs, 0)] {
        let derived = collapse::derive(&h3, k, threads).unwrap();
        assert!(same_bytes(&derived, small), "h3 -> h{k}");
        let diff = collapse::compare(small, &h3, threads).unwrap();
        assert_eq!((diff.codes, diff.group_minima), (0, 0), "{diff:?}");
    }
}

/// Positions with a symmetry (the first 13: random words in moves and move
/// pairs fixed by a symmetry `t`) or an antisymmetry (the last 8:
/// `A · t(A)⁻¹` for an involution `t`), with their optimal lengths (found on
/// h11). Their jobs have 1 to 4 moves with h0 base 8.
const SYMMETRIC_CASES: [(&str, usize); 21] = [
    (
        "U2 D2 L' R U' D' R2 L' L' R' F' B' R L' L' R2 L' R' L' R2 L' R2",
        12,
    ),
    (
        "F' B' D' U2 L' R' U' L' R' D2 U2 L2 R2 U2 U D L2 R2 U D D2 D2 U2",
        12,
    ),
    (
        "L2 R2 R' L' D2 U2 F2 B' F' B' F' D U F B2 B F L R B2 F2 B F'",
        12,
    ),
    (
        "D' U' R' L L' R2 R R' L D2 U2 F B L' R2 R' L' U D L' L' R",
        13,
    ),
    (
        "R2 L' L' R' L R' U' D' R B2 F2 L2 R F' B' D' U' L' R L2 R2 L2 L2 R2 R2 L'",
        13,
    ),
    (
        "R2 L2 B2 F2 U U2 D2 D2 U' D' U R L D' U F2 B2 U2 D2 U' F2 B2 R L D U",
        13,
    ),
    ("L' F2 B2 U D F B L' R2 L R2 L B F U' D' B' F' L R' R L", 14),
    (
        "R2 L2 U D F L' R' F2 B2 F2 B F' B2 F F B' L2 R2 B2 F' R L",
        14,
    ),
    (
        "D2 U2 D' D U2 U' D2 U' D' D' U U' D2 U D' F' B' R' L' U D2 L' R' D2 U F B",
        14,
    ),
    (
        "L' R' L' R R' D' U' R' L' L' R2 D' U' R B' F' R2 L U' D' L R",
        15,
    ),
    (
        "R' F' B' R R L R F' B' L' R L' L2 F' B' D U L L2 L R F' B'",
        15,
    ),
    (
        "L2 R2 F2 B' B F B B F F2 B' U D L' R' B2 F2 U2 D2 B2 F' L' R' F' B D' U'",
        15,
    ),
    (
        "R2 L2 D L R D2 D' U2 B2 F2 D2 U' B F D' U R L D2 U2 L2 R2 U D' U2 D2 D U L2 R2 U' D",
        15,
    ),
    ("R' B' L' U B B2 R U' L' U L D' F2 F' L' U F D", 14),
    ("D L' L R' B2 F' R' U U R R U' F' B2 U' D D' L", 12),
    ("D2 B' B' R' D2 R D D' B F' R R' D' R2 D F F R2", 12),
    ("D D2 L' R' D D' D' F' D2 U2 F' U' U' U R' L' U2 U", 12),
    ("L' R D F' F2 R L2 B F' F' B U2 D F2 F' R D U'", 14),
    ("F R' F2 U2 D2 R' F2 F2 D U' B2 B2 R U2 D2 B2 R B'", 14),
    ("D2 D B F2 U' F' F2 B' F2 D2 U D2 D B D2 U' F' F2", 12),
    ("R2 B B L' D D' D2 R' B' F D R2 R R' U F' F' D2", 12),
];

/// Symmetric start (`symstart`) keeps the optimal lengths in every mode
/// (share mode: in its first pass, h0's iterations up to 14, and after it)
/// and searches fewer nodes; random states are not filtered (same nodes).
#[test]
fn symmetric_start_keeps_optimal_lengths() {
    let cubes = SYMMETRIC_CASES.map(|(scramble, _)| cube_of(scramble));
    let known = SYMMETRIC_CASES.map(|(_, length)| length);
    // (Only the cubes with a symmetry are filtered.)
    for (i, cubie) in cubes.iter().enumerate() {
        let cube = Cube::from_cubie(cubie);
        assert_eq!(SymFilter::new(cube, cube.inverse()).is_active(), i < 13);
    }
    let (filtered, plain) = (solver(), unfiltered(solver()));
    for engine in [
        Engine::Recursive,
        Engine::Stream(3, 5),
        Engine::Share(3, 4, usize::MAX),
        Engine::Share(3, 4, 1),
    ] {
        let run = check_run("filtered", engine, &filtered, &cubes, &known);
        let plain_run = check_run("no filter", engine, &plain, &cubes, &known);
        // (Share mode's counts vary from run to run, by a few percent here;
        // the filter takes about 30% off.)
        let (nodes, plain_nodes) = (run.total_nodes(), plain_run.total_nodes());
        assert!(nodes < plain_nodes, "{engine:?}: {nodes} vs {plain_nodes}");
        if let Engine::Share(..) = engine {
            // (The first pass found the cubes of lengths 12 to 14.)
            assert!(run.count("pass_solutions") > 0, "{}", run.counters);
        }
    }
    // Random states: never filtered, identical search.
    let randoms = &depth_15()[..10];
    let [run, plain_run] = [&filtered, &plain].map(|solver| {
        check_run(
            "random states",
            Engine::Recursive,
            solver,
            randoms,
            &[15; 10],
        )
    });
    assert_eq!(run.nodes, plain_run.nodes);
}
