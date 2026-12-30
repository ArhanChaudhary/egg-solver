//! The axial-turn metric (ATM): the solvers' ATM lengths against brute force
//! (a breadth-first search over the 45 turns of an axis, met in the middle),
//! the ATM corner and H48 tables against brute force, and consistency with
//! HTM. Every solution is replayed. The tables are small ones made in memory
//! (no table file needed).

mod common;

use common::engines::{
    check_engines, check_full_lists, check_lists, check_lists_can_be_stopped, check_run,
    check_stopped_searches_return, run, Engine, ENGINES, FEW_ENGINES, LIST_ENGINES,
};
use common::{
    ball, bfs_h0, check_corner_depths, check_table, corners, cube_of, default_h0, dfs_table, h0,
    meet, positions, same_bytes, solver_on_htm_tables, solver_on_own_tables, unfiltered, Ball,
};
use egg_solver::coord::cocsep;
use egg_solver::cubie::{CubieCube, Move, Rng};
use egg_solver::metric::Metric;
use egg_solver::simd::Cube;
use egg_solver::solver::Solver;
use egg_solver::tables::entry_depth;
use std::sync::OnceLock;

/// The cubes one ATM move from `cube`: opposite faces turned by any amounts
/// (each made by single face turns here, not by the solver's axis moves).
fn neighbors(cube: Cube) -> impl Iterator<Item = Cube> {
    let turned = |cube: Cube, face: usize, amount: usize| match amount.checked_sub(1) {
        Some(kind) => cube.apply_move(Move::from_index(3 * face + kind).unwrap()),
        None => cube,
    };
    (0..3).flat_map(move |axis| {
        (1..16).map(move |turn| turned(turned(cube, 2 * axis, turn % 4), 2 * axis + 1, turn / 4))
    })
}

/// The ball of radius 4 around solved (built once).
fn solved_ball() -> &'static Ball {
    static BALL: OnceLock<Ball> = OnceLock::new();
    BALL.get_or_init(|| ball(Cube::solved(), 4, neighbors))
}

/// The exact ATM distance of `cube`, which is at most 7.
fn distance(cube: &CubieCube) -> usize {
    let around = ball(Cube::from_cubie(cube), 3, neighbors);
    meet(&around, solved_ball()).unwrap().into()
}

/// Random scrambles of `length` ATM moves (no axis twice in a row).
fn scrambles(seed: u64, length: usize, count: usize) -> Vec<CubieCube> {
    let mut rng = Rng(seed);
    let mut scramble = || {
        let mut cube = CubieCube::SOLVED;
        let mut axis = rng.below_u8(3);
        for _ in 0..length {
            axis = (axis + 1 + rng.below_u8(2)) % 3;
            let turn = 1 + rng.below_u8(15);
            for (face, amount) in [(2 * axis, turn % 4), (2 * axis + 1, turn / 4)] {
                if amount > 0 {
                    cube = cube.apply_moves(&[3 * face + amount - 1]).unwrap();
                }
            }
        }
        cube
    };
    (0..count).map(|_| scramble()).collect()
}

/// The number of positions at each ATM distance up to 4: 45 moves, then
/// 45 * 30 pairs less the three that are the same in either order (`U2 D2`
/// commutes with `R2 L2`).
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn balls_grow_as_known() {
    let mut counts = [0; 5];
    for &d in solved_ball().values() {
        counts[usize::from(d)] += 1;
    }
    assert_eq!(counts, [1, 45, 45 * 30 - 3, 39_631, 1_152_290]);
}

/// Every engine gives brute force's lengths on cubes up to 7 moves away.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_lengths_match_brute_force() {
    let mut cubes = vec![CubieCube::SOLVED];
    for length in 1..=7 {
        cubes.extend(scrambles(2026 + length as u64, length, 12));
    }
    cubes.extend(
        [
            "U2 D2 R2 L2 F2 B2",
            "R L'",
            "U D' R L' F B' U D'",
            "R2 L2 U2 D2",
        ]
        .map(cube_of),
    );
    let want: Vec<usize> = cubes.iter().map(distance).collect();
    assert!((0..=7).all(|length| want.contains(&length)), "{want:?}");
    let solver = solver_on_own_tables(Metric::Atm);
    check_engines("brute force", &ENGINES, &solver, &cubes, &want);
}

/// Deeper cubes (9 to 11 random moves), some with symmetries: the engines
/// agree with the recursive solver, with and without the symmetry filter.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_engines_agree_on_deeper_cubes() {
    let mut cubes = scrambles(5, 9, 6);
    cubes.extend(scrambles(6, 10, 6));
    cubes.extend(scrambles(7, 11, 3));
    // Cubes with symmetries.
    cubes.extend(
        [
            "U2 D2 R2 L2 F2 B2",
            "F2 R2 F2 R2 F2 R2",
            "R L U2 F' U2 F2 R2 U2 L U2 F' B' U2",
            "U D' R L' F B' U D'",
            "U R L' F' B U' D R L'",
        ]
        .map(cube_of),
    );
    let solver = solver_on_own_tables(Metric::Atm);
    let want = run(Engine::Recursive, &solver, &cubes).lengths(Metric::Atm);
    assert!(want.iter().any(|&length| length >= 10), "{want:?}");
    check_engines("deeper cubes", &ENGINES, &solver, &cubes, &want);
    let plain = unfiltered(solver);
    check_engines("no symmetry filter", &FEW_ENGINES, &plain, &cubes, &want);
}

/// On the same cubes, the HTM length is at least the ATM one and at most an
/// ATM solution's face turns; ATM tables bound an HTM and a QTM search.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_is_at_most_htm() {
    let cubes = scrambles(8, 6, 12);
    let one = Engine::Share(3, 8, 1);
    let atm = run(one, &solver_on_own_tables(Metric::Atm), &cubes).solutions;
    let htm = solver_on_htm_tables(Metric::Htm, 8);
    let htm = run(Engine::Recursive, &htm, &cubes).solutions;
    for (atm, htm) in atm.iter().zip(&htm) {
        let length = Metric::Atm.length(atm);
        assert!(length <= htm.len() && htm.len() <= atm.len());
        assert!(length <= Metric::Atm.length(htm));
    }
    let (atm_corners, atm_h0) = (corners(Metric::Atm), default_h0(Metric::Atm));
    let want: Vec<usize> = htm.iter().map(Vec::len).collect();
    let solver = Solver::with_metric(atm_corners, atm_h0, Metric::Htm).unwrap();
    check_engines(
        "ATM tables",
        &[Engine::Recursive, one],
        &solver,
        &cubes,
        &want,
    );
    let solver = solver_on_htm_tables(Metric::Qtm, 8);
    let want = run(Engine::Recursive, &solver, &cubes).lengths(Metric::Qtm);
    let solver = Solver::with_metric(corners(Metric::Htm), atm_h0, Metric::Qtm).unwrap();
    check_run("ATM h0", Engine::Recursive, &solver, &cubes, &want);
}

/// Which tables a search in each metric takes, and the metric of a solver
/// by its tables.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_metric_rules() {
    let (htm, atm) = (corners(Metric::Htm), corners(Metric::Atm));
    let (htm_h0, atm_h0) = (h0(Metric::Htm, 8), default_h0(Metric::Atm));
    for (corner_table, table, ok) in [
        (atm, atm_h0, true),
        (atm, htm_h0, false),
        (htm, atm_h0, false),
        (htm, htm_h0, false),
    ] {
        let solver = Solver::with_metric(corner_table, table, Metric::Atm);
        assert_eq!(solver.is_ok(), ok);
        assert!(Solver::with_metric(corner_table, table, Metric::Htm).is_ok());
        let metric = if ok { Metric::Atm } else { Metric::Htm };
        assert_eq!(Solver::new(corner_table, table).metric(), metric);
    }
    let solver = Solver::new(atm, atm_h0);
    assert_eq!(solver.solve(&CubieCube::SOLVED).0, Some(vec![]));
}

/// A stopped pool returns with its cubes unsolved.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn stopped_searches_return() {
    check_stopped_searches_return(&solver_on_own_tables(Metric::Atm));
}

/// The ATM corner table: the HTM one's classes and symmetries, at most the
/// HTM depths, and the distances of the corners from brute force.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_corner_table() {
    check_corner_depths(Metric::Atm, Metric::Htm);
    let atm = corners(Metric::Atm);
    // (A search of its own over the coordinates, from a cube of each.)
    let mut depth = vec![u8::MAX; atm.entries().len()];
    let solved = Cube::solved();
    depth[cocsep(solved)] = 0;
    let mut order = vec![solved];
    let mut head = 0;
    while let Some(&cube) = order.get(head) {
        head += 1;
        for next in neighbors(cube) {
            if depth[cocsep(next)] == u8::MAX {
                depth[cocsep(next)] = depth[cocsep(cube)] + 1;
                order.push(next);
            }
        }
    }
    let table: Vec<u8> = atm.entries().iter().map(|&e| entry_depth(e)).collect();
    assert!(depth == table);
    assert_eq!(atm.max_depth(), 9);
    assert_eq!(
        atm.distribution()[..10],
        [1, 9, 86, 612, 3366, 15780, 54372, 70512, 8256, 96]
    );
}

/// ATM tables with a small base against brute force (every entry within 4
/// moves: codes and group minima), h0 by BFS and h2 by depth-first passes;
/// and h0 by those passes is the same table, for any prefix depth.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_tables_match_brute_force() {
    let bfs = bfs_h0(Metric::Atm, 2);
    assert_eq!(bfs.meta().metric, Metric::Atm);
    for table in [&bfs, &dfs_table(Metric::Atm, 2, 2, 2)] {
        check_table(table, 4, positions(solved_ball()));
    }
    for prefix_depth in [1, 2, 4] {
        let table = dfs_table(Metric::Atm, 0, 2, prefix_depth);
        assert!(same_bytes(&table, &bfs), "prefix depth {prefix_depth}");
    }
}

/// Every solution of at most `max_length` moves by brute force: sequences
/// of turns of an axis, none twice in a row, that pass no position twice.
fn all_by_brute_force(cube: &CubieCube, max_length: usize) -> Vec<Vec<u8>> {
    fn go(
        path: &mut Vec<u8>,
        seen: &mut Vec<Cube>,
        last: usize,
        left: usize,
        out: &mut Vec<Vec<u8>>,
    ) {
        let cube = seen[seen.len() - 1];
        if cube.is_solved() {
            out.push(path.clone());
            return;
        }
        let distance = solved_ball().get(&cube.to_bytes());
        if left == 0 || (left <= 4 && distance.is_none_or(|&d| usize::from(d) > left)) {
            return;
        }
        for axis in (0..3).filter(|&axis| axis != last) {
            for (turn, next) in (1..16u8).zip(neighbors(cube).skip(15 * axis)) {
                if seen.contains(&next) {
                    continue;
                }
                let n = path.len();
                let first = 6 * u8::try_from(axis).unwrap();
                for (face, amount) in [(first, turn % 4), (first + 3, turn / 4)] {
                    if amount > 0 {
                        path.push(face + amount - 1);
                    }
                }
                seen.push(next);
                go(path, seen, axis, left - 1, out);
                seen.pop();
                path.truncate(n);
            }
        }
    }
    let mut out = Vec::new();
    let mut seen = vec![Cube::from_cubie(cube)];
    go(&mut Vec::new(), &mut seen, 3, max_length, &mut out);
    out.sort_by(|a, b| (Metric::Atm.length(a), a).cmp(&(Metric::Atm.length(b), b)));
    out
}

/// Half turns of both faces of an axis commute with those of the other axes.
/// A search for one solution makes use of that (`atm::order`), and a list
/// still holds every order of the moves: brute force's list, on any number
/// of threads and lanes.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_lists_hold_every_order_of_commuting_moves() {
    let cubes = [
        "U2 D2 R2 L2",
        "U2 D2 R2 L2 F2 B2",
        "F U2 D2 R2 L2 F",
        "U R2 L2 D",
        "U2 D' F2 B2 U D",
        "U D2 R2 L2 F2 B2 U'",
        "F U2 D2 R2 L2 F U",
        "R F2 B2 U2 D2 L U'",
        "F U R2 L2 D' B",
        "R' U R2 L2 F2 B2 D",
    ]
    .map(cube_of);
    let solver = solver_on_own_tables(Metric::Atm);
    let lengths: Vec<usize> = cubes.iter().map(distance).collect();
    check_engines("commuting moves", &ENGINES, &solver, &cubes, &lengths);
    let plain = unfiltered(solver_on_own_tables(Metric::Atm));
    for max_length in [5, 6] {
        let truth = cubes.map(|cube| all_by_brute_force(&cube, max_length.into()));
        for (all, &length) in truth.iter().zip(&lengths) {
            let optimal = |moves: &&Vec<u8>| Metric::Atm.length(moves) == length;
            assert!(all.iter().filter(optimal).count() > 1, "one order only");
        }
        for solver in [&solver, &plain] {
            check_full_lists(&LIST_ENGINES, solver, &cubes, max_length, &truth);
        }
    }
}

/// Lists of all solutions against brute force: up to 2 moves above the
/// optimum, up to 5 above it for a cube one move away (whose longer
/// solutions have detours), and for cubes with symmetries.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_solutions_match_brute_force() {
    let mut cubes = vec![CubieCube::SOLVED];
    for length in 1..=4 {
        cubes.extend(scrambles(40 + length as u64, length, 4));
    }
    cubes.extend(
        [
            "U2 D2 R2 L2",
            "U2 D2",
            "R L'",
            "U2 D2 R2 L2 F2 B2",
            "U D' R L' F B'",
        ]
        .map(cube_of),
    );
    check_lists(
        Metric::Atm,
        &cubes,
        &[1, 4, 5, 6],
        &[0, 1],
        all_by_brute_force,
    );
}

/// Lists that are cut short say so, and hold every shorter solution: by a
/// number of solutions, by the clock and by the cancel flag.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_lists_can_be_stopped() {
    let cubes = [cube_of("U D' R L2 F"), cube_of("R L' F2 U D")];
    check_lists_can_be_stopped(&solver_on_own_tables(Metric::Atm), &cubes, 7);
}
