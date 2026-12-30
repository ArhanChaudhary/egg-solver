//! The quarter-turn metric (QTM): the solvers' QTM lengths against brute
//! force (a breadth-first search over the 12 quarter turns, met in the
//! middle), positions with known QTM distances, and consistency with HTM on
//! random cubes. Every solution is replayed. The tables are h0 tables made
//! in memory (no table file needed): HTM ones bound the QTM search too.

mod common;

use common::engines::{check_engines, check_solution, run, Engine};
use common::{
    ball, bfs_h0, check_corner_depths, check_table, corners, cube_of, default_h0, dfs_table, h0,
    least, meet, positions, same_bytes, scrambles, solver_on_htm_tables, solver_on_own_tables,
    unfiltered, Ball,
};
use egg_solver::coord::cocsep;
use egg_solver::cubie::{CubieCube, Move, Rng};
use egg_solver::metric::{move_cost, Metric};
use egg_solver::simd::Cube;
use egg_solver::solver::Solver;
use egg_solver::tables::{entry_depth, Cocsep, H48Table};
use std::sync::OnceLock;

/// The cubes one quarter turn from `cube`.
fn neighbors(cube: Cube) -> impl Iterator<Item = Cube> {
    let quarter_turns = Move::ALL.into_iter().filter(|mv| mv.index() % 3 != 1);
    quarter_turns.map(move |mv| cube.apply_move(mv))
}

/// Every position within 6 quarter turns of solved (built once).
fn solved_ball() -> &'static Ball {
    static BALL: OnceLock<Ball> = OnceLock::new();
    BALL.get_or_init(|| ball(Cube::solved(), 6, neighbors))
}

/// The exact QTM distance of `cube`, if it is at most `6 + radius`.
fn distance(cube: &CubieCube, radius: u8) -> Option<usize> {
    let around = ball(Cube::from_cubie(cube), radius, neighbors);
    meet(&around, solved_ball()).map(usize::from)
}

/// Random scrambles of 0..=`max_quarter_turns` quarter turns (as random
/// moves of all 18, kept while their QTM length fits), `per_length` each.
fn short_scrambles(seed: u64, max_quarter_turns: usize, per_length: usize) -> Vec<CubieCube> {
    let mut rng = Rng(seed);
    let mut cubes = Vec::new();
    for length in 0..=max_quarter_turns {
        for _ in 0..per_length {
            let mut moves = Vec::new();
            let mut left = length;
            while left > 0 {
                let mv = rng.below_u8(18);
                let cost = usize::from(move_cost(true, mv));
                if cost <= left {
                    moves.push(mv);
                    left -= cost;
                }
            }
            cubes.push(CubieCube::SOLVED.apply_moves(&moves).unwrap());
        }
    }
    cubes
}

/// The recursive solver's QTM lengths equal brute force on random cubes up
/// to 10 quarter turns from solved.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn qtm_lengths_match_brute_force() {
    let cubes = short_scrambles(2026, 10, 24);
    let want: Vec<usize> = cubes.iter().map(|c| distance(c, 4).unwrap()).collect();
    let solver = solver_on_htm_tables(Metric::Qtm, 8);
    check_engines("HTM tables", &[Engine::Recursive], &solver, &cubes, &want);
}

/// Known QTM distances: the checkerboard (6 half turns) is 12q (checked by
/// brute force here too), U2 alone 2q, a quarter turn 1q.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn qtm_known_positions() {
    let solver = solver_on_htm_tables(Metric::Qtm, 8);
    assert_eq!(distance(&cube_of("U2 D2 F2 B2 L2 R2"), 6), Some(12));
    for (moves, length) in [
        ("U2", 2),
        ("R'", 1),
        ("U2 D2 F2 B2 L2 R2", 12),
        ("R U R' U'", 4),
    ] {
        let cube = cube_of(moves);
        let (solution, _) = solver.solve(&cube);
        check_solution(moves, Metric::Qtm, &cube, &solution.unwrap(), length);
    }
    let (solution, _) = solver.solve(&CubieCube::SOLVED);
    assert_eq!(solution, Some(vec![]));
}

/// QTM and HTM on the same scrambles (12 random moves): the QTM length is at
/// least the HTM length, at most the HTM solution's QTM length, and has the
/// parity of the corner permutation; both solutions replay.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn qtm_at_least_htm() {
    let cubes = scrambles(15, 12..=12, 16);
    let htm = solver_on_htm_tables(Metric::Htm, 8);
    let htm = run(Engine::Recursive, &htm, &cubes).solutions;
    let qtm = solver_on_own_tables(Metric::Qtm);
    let qtm = run(Engine::Recursive, &qtm, &cubes).solutions;
    for ((cube, h), q) in cubes.iter().zip(&htm).zip(&qtm) {
        assert_eq!(cube.apply_moves(h), Some(CubieCube::SOLVED));
        assert_eq!(cube.apply_moves(q), Some(CubieCube::SOLVED));
        let q_len = Metric::Qtm.length(q);
        assert!(q_len >= h.len(), "QTM {q_len} below HTM {}", h.len());
        // (The HTM solution's QTM length bounds the optimum from above.)
        assert!(q_len <= Metric::Qtm.length(h));
        assert_eq!(q_len % 2, cube.corner_parity() as usize);
    }
}

/// `Solver::new` picks HTM on HTM tables, which an HTM search takes.
#[test]
fn metric_selection() {
    let (corners, table) = (corners(Metric::Htm), h0(Metric::Htm, 8));
    assert_eq!(Solver::new(corners, table).metric(), Metric::Htm);
    assert!(Solver::with_metric(corners, table, Metric::Htm).is_ok());
}

/// The QTM corner table: the HTM one's classes and symmetries, depths of a
/// quarter-turn BFS (at least the HTM depths, at most 15 for the packed
/// entries, invariant under the 48 symmetries), and the solvers' metric
/// rules: an HTM search refuses QTM data.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn qtm_corner_table() {
    check_corner_depths(Metric::Htm, Metric::Qtm);
    let (htm, qtm) = (corners(Metric::Htm), corners(Metric::Qtm));
    assert_eq!(qtm.distribution().iter().sum::<u64>(), 153_090);
    // (As an independent BFS over Kociemba's corner model gives.)
    assert_eq!(
        &qtm.distribution()[..12],
        &[1, 6, 51, 324, 1430, 5232, 17796, 47394, 61380, 19284, 192, 0]
    );
    assert!(qtm.max_depth() <= 15 && qtm.max_depth() > htm.max_depth());
    // Exact on short scrambles: the QTM depth is the corners' QTM distance.
    let depth = |cube: Cube| entry_depth(qtm.entries()[cocsep(cube)]);
    for (coordinate, d) in least(positions(solved_ball()).map(|(cube, d)| (cocsep(cube), d))) {
        let depth = entry_depth(qtm.entries()[coordinate]);
        assert_eq!(depth, d, "coordinate {coordinate}");
    }
    let mut rng = Rng(77);
    for _ in 0..200 {
        let cube = Cube::from_cubie(&CubieCube::random(&mut rng));
        for sym in 0..48 {
            assert_eq!(depth(cube.transform(sym)), depth(cube), "symmetry {sym}");
        }
    }
    eprintln!("QTM cocsep depths: {:?}", qtm.distribution());
    // Metric rules.
    let (htm_h0, qtm_h0) = (h0(Metric::Htm, 8), default_h0(Metric::Qtm));
    assert!(Solver::with_metric(qtm, htm_h0, Metric::Htm).is_err());
    assert!(Solver::with_metric(htm, qtm_h0, Metric::Htm).is_err());
    assert_eq!(Solver::new(qtm, htm_h0).metric(), Metric::Qtm);
    assert_eq!(Solver::new(htm, qtm_h0).metric(), Metric::Qtm);
    assert_eq!(qtm_h0.meta().metric, Metric::Qtm);
}

/// QTM h0 by BFS with a small base against brute force (every entry within
/// 6 quarter turns: codes and group minima), and by depth-first passes
/// (any prefix depth) the same table byte for byte; a depth-first QTM h2
/// matches brute force too.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn qtm_tables_match_brute_force() {
    let bfs = bfs_h0(Metric::Qtm, 3);
    assert_eq!(bfs.meta().metric, Metric::Qtm);
    for table in [&bfs, &dfs_table(Metric::Qtm, 2, 3, 2)] {
        check_table(table, 6, positions(solved_ball()));
    }
    for prefix_depth in [1, 2, 4] {
        let table = dfs_table(Metric::Qtm, 0, 3, prefix_depth);
        assert!(same_bytes(&table, &bfs), "prefix depth {prefix_depth}");
    }
}

/// Every engine (recursive, stream lanes, share mode in batch and one cube
/// at a time), on HTM and QTM tables and corner tables, gives brute force's
/// QTM lengths.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn qtm_engines_match_brute_force() {
    let cubes = short_scrambles(99, 10, 10);
    let want: Vec<usize> = cubes.iter().map(|c| distance(c, 4).unwrap()).collect();
    let engines = [
        Engine::Recursive,
        Engine::Stream(3, 1),
        Engine::Stream(3, 7),
        Engine::Share(3, 5, usize::MAX),
        Engine::Share(3, 5, 1),
    ];
    let (htm, qtm) = (corners(Metric::Htm), corners(Metric::Qtm));
    let (htm_h0, qtm_h0) = (h0(Metric::Htm, 8), default_h0(Metric::Qtm));
    let setups: [(&Cocsep, &H48Table, &str); 3] = [
        (htm, htm_h0, "HTM h0, HTM corners"),
        (qtm, htm_h0, "HTM h0, QTM corners"),
        (qtm, qtm_h0, "QTM h0, QTM corners"),
    ];
    for (corner_table, table, name) in setups {
        let solver = Solver::with_metric(corner_table, table, Metric::Qtm).unwrap();
        check_engines(name, &engines, &solver, &cubes, &want);
    }
}

/// Deeper cubes (13 random moves, QTM 14-17): all engines and tables agree
/// on the QTM length (the recursive solver without symmetric-start
/// filtering as the reference), positions with symmetry (filtered jobs)
/// included.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn qtm_engines_agree_on_deeper_cubes() {
    let mut cubes = scrambles(16, 13..=13, 8);
    // Symmetric positions (symmetric-start filtering without `dedup`).
    cubes.extend(
        [
            "U2 D2 R2 L2 F2 B2",
            "U D' R L' F B' U D'",
            "R2 L2 U2 D2",
            "U R L' F' B U' D R L'",
            "F2 B2 U D' R2 L2 U D'",
        ]
        .map(cube_of),
    );
    let plain = unfiltered(solver_on_own_tables(Metric::Qtm));
    let want = run(Engine::Recursive, &plain, &cubes).lengths(Metric::Qtm);
    let engines = [
        Engine::Recursive,
        Engine::Stream(3, 6),
        Engine::Share(3, 6, usize::MAX),
        Engine::Share(3, 6, 1),
    ];
    let qtm = corners(Metric::Qtm);
    for (table, name) in [
        (h0(Metric::Htm, 8), "HTM h0"),
        (default_h0(Metric::Qtm), "QTM h0"),
    ] {
        let solver = Solver::with_metric(qtm, table, Metric::Qtm).unwrap();
        check_engines(name, &engines, &solver, &cubes, &want);
    }
}
