//! The slice-turn metric (STM): the solvers' STM lengths against brute force
//! (a breadth-first search over the 27 turns of a face or slice, met in the
//! middle), the STM corner and H48 tables against brute force, lists of all
//! solutions, and consistency with ATM, HTM and the search with generators.
//! Every solution is replayed. The tables are small ones made in memory (no
//! table file needed).

mod common;

use common::engines::{
    check_engines, check_full_lists, check_lists, check_lists_can_be_stopped,
    check_stopped_searches_return, run, Engine, ENGINES, FEW_ENGINES, LIST_ENGINES,
};
use common::{
    ball, bfs_h0, check_corner_depths, check_table, corners, cube_of, default_h0, dfs_table, h0,
    meet, positions, same_bytes, solver_on_htm_tables, solver_on_own_tables, unfiltered, Ball,
};
use egg_solver::cubie::{CubieCube, Move, Rng};
use egg_solver::generators::search::Search;
use egg_solver::generators::set::GeneratorSet;
use egg_solver::generators::table::Table;
use egg_solver::metric::Metric;
use egg_solver::simd::Cube;
use egg_solver::solver::Solver;
use std::sync::{Mutex, OnceLock};

/// Quarter turns of the first and of the second face of an axis.
type Amounts = (usize, usize);

/// The moves of an axis: a turn of one face, or both by as much the other
/// way (which turns the slice between them).
const MOVES: [Amounts; 9] = [
    (1, 0),
    (2, 0),
    (3, 0),
    (0, 1),
    (0, 2),
    (0, 3),
    (1, 3),
    (2, 2),
    (3, 1),
];

/// `cube` after turns of the faces of `axis`, each made as a face turn.
fn turned(cube: Cube, axis: usize, (first, second): Amounts) -> Cube {
    [(2 * axis, first), (2 * axis + 1, second)]
        .into_iter()
        .filter(|&(_, amount)| amount > 0)
        .fold(cube, |cube, (face, amount)| {
            cube.apply_move(Move::from_index(3 * face + amount - 1).unwrap())
        })
}

/// The cubes one STM move from `cube`.
fn neighbors(cube: Cube) -> impl Iterator<Item = Cube> {
    (0..3).flat_map(move |axis| MOVES.into_iter().map(move |mv| turned(cube, axis, mv)))
}

/// The ball of radius 4 around solved (built once).
fn solved_ball() -> &'static Ball {
    static BALL: OnceLock<Ball> = OnceLock::new();
    BALL.get_or_init(|| ball(Cube::solved(), 4, neighbors))
}

/// The exact STM distance of `cube`, which is at most 8.
fn distance(cube: &CubieCube) -> usize {
    let around = ball(Cube::from_cubie(cube), 4, neighbors);
    meet(&around, solved_ball()).unwrap().into()
}

/// Random scrambles of `length` STM moves.
fn scrambles(seed: u64, length: usize, count: usize) -> Vec<CubieCube> {
    let mut rng = Rng(seed);
    let mut scramble = || {
        let turn = |cube, _| turned(cube, rng.below_usize(3), MOVES[rng.below_usize(9)]);
        (0..length).fold(Cube::solved(), turn).to_cubie()
    };
    (0..count).map(|_| scramble()).collect()
}

/// The number of positions at each STM distance up to 4: 27 moves, then two of
/// different axes (27 * 18 less the three pairs of half turns of slices that
/// commute) or one of the 18 turns of an axis that take two.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn balls_grow_as_known() {
    let mut counts = [0; 5];
    for &d in solved_ball().values() {
        counts[usize::from(d)] += 1;
    }
    assert_eq!(counts, [1, 27, 27 * 18 - 3 + 18, 9175, 164_900]);
}

/// Every engine gives brute force's lengths on cubes up to 8 moves away.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn stm_lengths_match_brute_force() {
    let mut cubes = vec![CubieCube::SOLVED];
    for length in 1..=8 {
        cubes.extend(scrambles(2026 + length as u64, length, 14));
    }
    cubes.extend(
        [
            "U2 D2 R2 L2 F2 B2",
            "R L'",
            "R L",
            "R L2 U D",
            "U D' R L' F B' U D'",
            "R2 L2 U2 D2",
            "U D R L F B",
        ]
        .map(cube_of),
    );
    let want: Vec<usize> = cubes.iter().map(distance).collect();
    assert!((0..=7).all(|length| want.contains(&length)), "{want:?}");
    let solver = solver_on_own_tables(Metric::Stm);
    check_engines("brute force", &ENGINES, &solver, &cubes, &want);
}

/// Deeper cubes (10 to 13 random moves), some with symmetries: the engines
/// agree with the recursive solver, with and without the symmetry filter.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn stm_engines_agree_on_deeper_cubes() {
    let mut cubes = scrambles(5, 10, 6);
    cubes.extend(scrambles(6, 11, 6));
    cubes.extend(scrambles(7, 13, 4));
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
    let solver = solver_on_own_tables(Metric::Stm);
    let want = run(Engine::Recursive, &solver, &cubes).lengths(Metric::Stm);
    assert!(want.iter().any(|&length| length >= 10), "{want:?}");
    check_engines("deeper cubes", &ENGINES, &solver, &cubes, &want);
    let plain = unfiltered(solver);
    check_engines("no symmetry filter", &FEW_ENGINES, &plain, &cubes, &want);
}

/// The search with generators, a turn of each face and slice, gives the same
/// lengths.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn stm_is_the_length_with_generators() {
    let set = GeneratorSet::parse("U, D, R, L, F, B, M, E, S", Metric::Htm).unwrap();
    let table = Table::generate(&set, 4, 6, egg_solver::thread_count(), |_| {}).unwrap();
    let mut cubes = scrambles(12, 9, 12);
    cubes.extend(scrambles(13, 12, 12));
    let lengths = Mutex::new(vec![0; cubes.len()]);
    let done = |i: usize, solution: Option<Vec<_>>, _, _| {
        lengths.lock().unwrap()[i] = solution.unwrap().len();
    };
    let get = |i: usize| cubes.get(i).copied();
    Search::new(&table).solve(&get, 4, 8, 4, &done).unwrap();
    let want = lengths.into_inner().unwrap();
    let solver = solver_on_own_tables(Metric::Stm);
    check_engines("generators", &FEW_ENGINES, &solver, &cubes, &want);
}

/// On the same cubes, the STM length is at least the ATM one and at most the
/// HTM one, whose solutions are as long as they are; ATM tables bound an STM
/// search, and STM ones an HTM and a QTM search.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn stm_is_between_atm_and_htm() {
    let cubes = scrambles(8, 7, 12);
    let one = Engine::Share(3, 8, 1);
    let lengths = |solver: &Solver| run(one, solver, &cubes).lengths(solver.metric());
    let stm = lengths(&solver_on_own_tables(Metric::Stm));
    let atm = lengths(&solver_on_own_tables(Metric::Atm));
    let htm = lengths(&solver_on_htm_tables(Metric::Htm, 8));
    let qtm = lengths(&solver_on_htm_tables(Metric::Qtm, 8));
    for i in 0..cubes.len() {
        assert!(atm[i] <= stm[i] && stm[i] <= htm[i], "cube {i}");
    }
    let engines = [Engine::Recursive, one];
    for (metric, of, want) in [
        (Metric::Stm, Metric::Atm, &stm),
        (Metric::Htm, Metric::Stm, &htm),
        (Metric::Qtm, Metric::Stm, &qtm),
    ] {
        let solver = Solver::with_metric(corners(of), default_h0(of), metric).unwrap();
        check_engines("tables of another metric", &engines, &solver, &cubes, want);
    }
}

/// Which tables a search in STM takes, and the metric of a solver by its
/// tables.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn stm_metric_rules() {
    let (htm, stm, atm) = (
        corners(Metric::Htm),
        corners(Metric::Stm),
        corners(Metric::Atm),
    );
    let (htm_h0, stm_h0) = (h0(Metric::Htm, 8), default_h0(Metric::Stm));
    let atm_h0 = default_h0(Metric::Atm);
    for (corner_table, table, ok, own) in [
        (stm, stm_h0, true, Metric::Stm),
        (atm, stm_h0, true, Metric::Stm),
        (stm, atm_h0, true, Metric::Stm),
        (atm, atm_h0, true, Metric::Atm),
        (stm, htm_h0, false, Metric::Htm),
        (htm, stm_h0, false, Metric::Htm),
    ] {
        let solver = Solver::with_metric(corner_table, table, Metric::Stm);
        assert_eq!(solver.is_ok(), ok);
        assert!(Solver::with_metric(corner_table, table, Metric::Htm).is_ok());
        assert_eq!(Solver::new(corner_table, table).metric(), own);
    }
    assert!(Solver::with_metric(stm, stm_h0, Metric::Atm).is_err());
    let solver = Solver::new(stm, stm_h0);
    assert_eq!(solver.solve(&CubieCube::SOLVED).0, Some(vec![]));
}

/// A stopped pool returns with its cubes unsolved.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn stopped_searches_return() {
    check_stopped_searches_return(&solver_on_own_tables(Metric::Stm));
}

/// The STM corner table: the HTM one's classes and symmetries, with depths
/// between those of ATM and HTM.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn stm_corner_table() {
    check_corner_depths(Metric::Stm, Metric::Htm);
    check_corner_depths(Metric::Atm, Metric::Stm);
}

/// STM tables with a small base against brute force (every entry within 4
/// moves: codes and group minima), h0 by BFS and h2 by depth-first passes;
/// and h0 by those passes is the same table, for any prefix depth.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn stm_tables_match_brute_force() {
    let bfs = bfs_h0(Metric::Stm, 2);
    assert_eq!(bfs.meta().metric, Metric::Stm);
    for table in [&bfs, &dfs_table(Metric::Stm, 2, 2, 2)] {
        check_table(table, 4, positions(solved_ball()));
    }
    for prefix_depth in [1, 2, 4] {
        let table = dfs_table(Metric::Stm, 0, 2, prefix_depth);
        assert!(same_bytes(&table, &bfs), "prefix depth {prefix_depth}");
    }
    let bfs = bfs_h0(Metric::Stm, 5);
    for prefix_depth in [3, 5] {
        let table = dfs_table(Metric::Stm, 0, 5, prefix_depth);
        assert!(same_bytes(&table, &bfs), "prefix depth {prefix_depth}");
    }
}

/// Every solution of at most `max_length` moves by brute force: sequences of
/// turns of an axis, none twice in a row, that pass no position twice,
/// whichever two moves a turn of two is made of.
fn all_by_brute_force(cube: &CubieCube, max_length: usize) -> Vec<Vec<u8>> {
    /// The turns of an axis, with the moves that they can begin with.
    fn turns() -> impl Iterator<Item = (Amounts, Vec<Amounts>)> {
        (1..16).map(|turn| {
            let whole = (turn % 4, turn / 4);
            let begins = |mv: &Amounts| {
                MOVES.contains(&((4 + whole.0 - mv.0) % 4, (4 + whole.1 - mv.1) % 4))
            };
            let is_move = MOVES.contains(&whole);
            let first = MOVES.into_iter().filter(|mv| !is_move && begins(mv));
            (whole, first.collect())
        })
    }
    fn go(
        path: &mut Vec<u8>,
        seen: &mut Vec<Cube>,
        cube: Cube,
        last: usize,
        left: usize,
        out: &mut Vec<Vec<u8>>,
    ) {
        if cube.is_solved() {
            out.push(path.clone());
            return;
        }
        let distance = solved_ball().get(&cube.to_bytes());
        if left == 0 || (left <= 4 && distance.is_none_or(|&d| usize::from(d) > left)) {
            return;
        }
        for axis in (0..3).filter(|&axis| axis != last) {
            for (whole, begins) in turns() {
                let cost = if begins.is_empty() { 1 } else { 2 };
                if cost > left {
                    continue;
                }
                let (n, n_seen) = (path.len(), seen.len());
                let next = turned(cube, axis, whole);
                let passed = begins.iter().map(|&mv| turned(cube, axis, mv));
                seen.extend(passed.chain([next]));
                let is_new = |cube: &Cube| !seen[..n_seen].contains(cube);
                if seen[n_seen..].iter().all(is_new) {
                    for (face, amount) in [(2 * axis, whole.0), (2 * axis + 1, whole.1)] {
                        if amount > 0 {
                            path.push(u8::try_from(3 * face + amount - 1).unwrap());
                        }
                    }
                    go(path, seen, next, axis, left - cost, out);
                }
                seen.truncate(n_seen);
                path.truncate(n);
            }
        }
    }
    let mut out = Vec::new();
    let cube = Cube::from_cubie(cube);
    go(
        &mut Vec::new(),
        &mut vec![cube],
        cube,
        3,
        max_length,
        &mut out,
    );
    out.sort_by(|a, b| (Metric::Stm.length(a), a).cmp(&(Metric::Stm.length(b), b)));
    out
}

/// Half turns of the slices commute. A search for one solution makes use of
/// that (`atm::order`), and a list still holds every order of the moves: brute
/// force's list, on any number of threads and lanes.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn stm_lists_hold_every_order_of_commuting_moves() {
    let cubes = [
        "U2 D2 R2 L2",
        "U2 D2 R2 L2 F2 B2",
        "F U2 D2 R2 L2 F",
        "U D' R2 L2 U D'",
        "U2 R2 L2 D2 F",
        "U R2 L2 U' D2",
        "F U D R2 L2 U' D'",
        "R F2 B2 U2 D2 L U'",
        "R2 U2 D2 F2 B2 L2 U",
        "R' U D' R2 L2 F2 B2 U D'",
    ]
    .map(cube_of);
    let solver = solver_on_own_tables(Metric::Stm);
    let lengths: Vec<usize> = cubes.iter().map(distance).collect();
    check_engines("commuting moves", &ENGINES, &solver, &cubes, &lengths);
    let plain = unfiltered(solver_on_own_tables(Metric::Stm));
    for max_length in [5, 6] {
        let truth = cubes.map(|cube| all_by_brute_force(&cube, max_length.into()));
        for (all, &length) in truth.iter().zip(&lengths) {
            let optimal = |moves: &&Vec<u8>| Metric::Stm.length(moves) == length;
            assert!(length > max_length.into() || all.iter().filter(optimal).count() > 1);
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
fn stm_solutions_match_brute_force() {
    let mut cubes = vec![CubieCube::SOLVED];
    for length in 1..=4 {
        cubes.extend(scrambles(40 + length as u64, length, 4));
    }
    cubes.extend(
        [
            "U2 D2 R2 L2",
            "U2 D2",
            "R L'",
            "R L",
            "U D2 R",
            "U2 D2 R2 L2 F2 B2",
            "U D' R L' F B'",
        ]
        .map(cube_of),
    );
    check_lists(
        Metric::Stm,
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
fn stm_lists_can_be_stopped() {
    let cubes = [cube_of("U D' R L2 F"), cube_of("R L' F2 U D")];
    check_lists_can_be_stopped(&solver_on_own_tables(Metric::Stm), &cubes, 8);
}
