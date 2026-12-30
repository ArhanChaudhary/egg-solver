//! Clockwise turns only (CW): the solvers' lengths against brute force (a
//! breadth-first search over the six clockwise quarter turns, met in the
//! middle), the CW corner and H48 tables against brute force, and consistency
//! with QTM. Every solution is replayed. The tables are small ones made in
//! memory (no table file needed).

mod common;

use common::engines::{
    check_engines, check_lists, check_lists_can_be_stopped, check_stopped_searches_return,
    parallel_map, run, Engine, ENGINES, FEW_ENGINES,
};
use common::{
    ball, check_corner_depths, check_table, corners, cube_of, default_h0, dfs_table, h0, meet,
    new_h0, positions, same_bytes, solver_on_own_tables, unfiltered, Ball,
};
use egg_solver::coord::{cocsep, N_SLOTS};
use egg_solver::cubie::{CubieCube, Move, Rng};
use egg_solver::metric::Metric;
use egg_solver::simd::{Cube, SYM_INVERSION, SYM_MIRROR};
use egg_solver::solver::Solver;
use egg_solver::tables::{entry_depth, h48_rows, H48Table};
use std::sync::OnceLock;

/// The cubes one clockwise quarter turn from `cube`.
fn after(cube: Cube) -> impl Iterator<Item = Cube> {
    (0..6).map(move |face| cube.apply_move(Move::from_index(3 * face).unwrap()))
}

/// The cubes that one clockwise quarter turn takes to `cube`.
fn before(cube: Cube) -> impl Iterator<Item = Cube> {
    (0..6).map(move |face| cube.apply_move(Move::from_index(3 * face + 2).unwrap()))
}

/// Every position that at most 8 clockwise turns solve (built once).
fn solved_ball() -> &'static Ball {
    static BALL: OnceLock<Ball> = OnceLock::new();
    BALL.get_or_init(|| ball(Cube::solved(), 8, before))
}

/// The fewest clockwise turns that solve `cube`, at most 14.
fn distance(cube: &CubieCube) -> usize {
    let around = ball(Cube::from_cubie(cube), 6, after);
    meet(&around, solved_ball()).unwrap().into()
}

/// Random cubes that at most `length` clockwise turns solve (made by as many
/// counterclockwise ones, no face four times in a row).
fn scrambles(seed: u64, length: usize, count: usize) -> Vec<CubieCube> {
    let mut rng = Rng(seed);
    let mut scramble = || {
        let mut moves: Vec<u8> = Vec::new();
        while moves.len() < length {
            let mv = 3 * rng.below_u8(6) + 2;
            if !moves.ends_with(&[mv; 3]) {
                moves.push(mv);
            }
        }
        CubieCube::SOLVED.apply_moves(&moves).unwrap()
    };
    (0..count).map(|_| scramble()).collect()
}

/// The number of positions at each distance up to 8: 6 turns, then 36 pairs
/// less the three that are the same in either order (`U D`). There are as
/// many that so many clockwise turns reach as they solve, the inverses, but
/// other ones.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn balls_grow_as_known() {
    let count = |ball: &Ball| {
        let mut counts = [0; 9];
        for &d in ball.values() {
            counts[usize::from(d)] += 1;
        }
        counts
    };
    let counts = count(solved_ball());
    assert_eq!(counts[..3], [1, 6, 33]);
    let reached = ball(Cube::solved(), 6, after);
    assert_eq!(counts[..7], count(&reached)[..7]);
    let same = |cube: &&[u8; 32]| solved_ball().get(*cube) == reached.get(*cube);
    assert!(reached.keys().filter(same).count() < reached.len() / 2);
}

/// Every engine gives brute force's lengths on cubes up to 14 moves away.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_lengths_match_brute_force() {
    let mut cubes = vec![CubieCube::SOLVED];
    for length in 1..=14 {
        cubes.extend(scrambles(2026 + length as u64, length, 8));
    }
    cubes.extend(
        [
            "U",
            "U'",
            "U2 D2 R2 L2",
            "R L'",
            "R' L",
            "U D' R L'",
            "R2 L2 U2",
        ]
        .map(cube_of),
    );
    let want = parallel_map(&cubes, egg_solver::thread_count().min(8), distance);
    assert!((0..=14).all(|length| want.contains(&length)), "{want:?}");
    let solver = solver_on_own_tables(Metric::Cw);
    check_engines("brute force", &ENGINES, &solver, &cubes, &want);
}

/// The two ways between two positions are not equally long, but a cube and
/// the mirror image of its inverse are equally far from solved, and so are a
/// cube and its rotations.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_is_not_symmetric() {
    let solver = solver_on_own_tables(Metric::Cw);
    let length = |cube: Cube| solver.solve(&cube.to_cubie()).0.unwrap().len();
    assert_eq!(length(Cube::from_cubie(&cube_of("U'"))), 1);
    assert_eq!(length(Cube::from_cubie(&cube_of("U"))), 3);
    let mut inverses_differ = 0;
    for cube in scrambles(77, 5, 12) {
        let cube = Cube::from_cubie(&cube);
        let want = length(cube);
        inverses_differ += usize::from(length(cube.inverse()) != want);
        for sym in (0..48).step_by(5) {
            let image = if SYM_MIRROR[sym] {
                cube.inverse()
            } else {
                cube
            };
            assert_eq!(length(image.transform(sym)), want, "symmetry {sym}");
        }
    }
    assert!(inverses_differ > 6, "{inverses_differ}");
}

/// Deeper cubes (16 to 20 random moves), some with symmetries: the engines
/// agree with the recursive solver, with and without the symmetry filter.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_engines_agree_on_deeper_cubes() {
    let mut cubes = scrambles(5, 16, 6);
    cubes.extend(scrambles(6, 18, 6));
    cubes.extend(scrambles(7, 20, 2));
    // Cubes with symmetries.
    cubes.extend(
        [
            "U2 D2 R2 L2 F2 B2",
            "F2 R2 F2 R2 F2 R2",
            "U D' R L' F B' U D'",
            "U D R L",
            "U' D' R' L' F' B' U' D' R' L' F' B' U' D' R' L'",
            "U2 R2 F2 U2 R2 F2",
        ]
        .map(cube_of),
    );
    let solver = solver_on_own_tables(Metric::Cw);
    let want = run(Engine::Recursive, &solver, &cubes).lengths(Metric::Cw);
    assert!(want.iter().any(|&length| length >= 18), "{want:?}");
    check_engines("deeper cubes", &ENGINES, &solver, &cubes, &want);
    let plain = unfiltered(solver);
    check_engines("no symmetry filter", &FEW_ENGINES, &plain, &cubes, &want);
}

/// On the same cubes, the CW length is at least the QTM one and at most
/// three times that; tables of the other metrics bound a CW search too.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_is_at_least_qtm() {
    let cubes = scrambles(8, 13, 12);
    let cw = solver_on_own_tables(Metric::Cw);
    let cw = run(Engine::Share(3, 8, 1), &cw, &cubes).lengths(Metric::Cw);
    let qtm = solver_on_own_tables(Metric::Qtm);
    let qtm = run(Engine::Recursive, &qtm, &cubes).lengths(Metric::Qtm);
    for (&cw, &qtm) in cw.iter().zip(&qtm) {
        assert!(qtm <= cw && cw <= 3 * qtm, "CW {cw}, QTM {qtm}");
        assert_eq!(qtm % 2, cw % 2);
    }
    for (corners_of, table) in [
        (Metric::Cw, default_h0(Metric::Qtm)),
        (Metric::Qtm, default_h0(Metric::Qtm)),
        (Metric::Qtm, default_h0(Metric::Cw)),
        (Metric::Htm, h0(Metric::Htm, 7)),
        (Metric::Atm, h0(Metric::Atm, 6)),
    ] {
        let name = format!("{corners_of} corners, {} h0", table.meta().metric);
        let solver = Solver::with_metric(corners(corners_of), table, Metric::Cw).unwrap();
        check_engines(&name, &ENGINES, &solver, &cubes, &cw);
    }
}

/// Brute force's lengths also on tables of a base so low that no entry of
/// some groups is within its codes: their minimum, 15, is no bound.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_lengths_on_tables_of_low_bases() {
    let cubes: Vec<_> = (4..=11)
        .flat_map(|length| scrambles(60 + length as u64, length, 3))
        .collect();
    let want: Vec<usize> = cubes.iter().map(distance).collect();
    for (metric, base) in [
        (Metric::Htm, 4),
        (Metric::Qtm, 5),
        (Metric::Atm, 4),
        (Metric::Cw, 6),
    ] {
        let table = new_h0(metric, base);
        let mut entries = (0..).map_while(|index| table.get(index));
        assert!(entries.any(|entry| entry == (3, 15)), "{metric:?}");
        let solver = Solver::with_metric(corners(Metric::Cw), &table, Metric::Cw).unwrap();
        let name = format!("{metric} h0 base {base}");
        check_engines(&name, &ENGINES, &solver, &cubes, &want);
    }
}

/// A search in another metric takes no CW table, and a solver of a CW table
/// or corner table is one of CW.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_metric_rules() {
    let (htm, cw) = (corners(Metric::Htm), corners(Metric::Cw));
    let (qtm_h0, cw_h0) = (default_h0(Metric::Qtm), default_h0(Metric::Cw));
    for (corner_table, table) in [(cw, cw_h0), (cw, qtm_h0), (htm, cw_h0)] {
        for metric in Metric::ALL {
            let solver = Solver::with_metric(corner_table, table, metric);
            assert_eq!(solver.is_ok(), metric == Metric::Cw);
        }
        assert_eq!(Solver::new(corner_table, table).metric(), Metric::Cw);
    }
    let solver = solver_on_own_tables(Metric::Cw);
    assert_eq!(solver.solve(&CubieCube::SOLVED).0, Some(vec![]));
    let threads = egg_solver::thread_count();
    // SAFETY: no output files.
    let bfs = unsafe { egg_solver::generate_metric(htm, 0, 6, Metric::Cw, None, &[], threads) };
    assert!(bfs.is_err(), "no CW table by BFS");
}

/// A stopped pool returns with its cubes unsolved.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn stopped_searches_return() {
    check_stopped_searches_return(&solver_on_own_tables(Metric::Cw));
}

/// The CW corner table: the HTM one's classes and symmetries, at least the
/// QTM depths, and the distances of the corners from brute force.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_corner_table() {
    check_corner_depths(Metric::Htm, Metric::Cw);
    check_corner_depths(Metric::Qtm, Metric::Cw);
    let cw = corners(Metric::Cw);
    // (Each turn takes a coordinate to one: no depth can be lowered by a
    // turn, and each but solved's is one more than that after some turn.)
    let table: Vec<u8> = cw.entries().iter().map(|&e| entry_depth(e)).collect();
    let mut cube_of_coordinate = vec![None; table.len()];
    let mut order = vec![Cube::solved()];
    cube_of_coordinate[cocsep(Cube::solved())] = Some(Cube::solved());
    let mut head = 0;
    while let Some(&cube) = order.get(head) {
        head += 1;
        for next in after(cube) {
            let slot = &mut cube_of_coordinate[cocsep(next)];
            if slot.is_none() {
                *slot = Some(next);
                order.push(next);
            }
        }
    }
    for (&depth, cube) in table.iter().zip(&cube_of_coordinate) {
        let cube = cube.unwrap();
        let next = after(cube).map(|next| table[cocsep(next)]);
        let is_solved = cocsep(cube) == cocsep(Cube::solved());
        let want = if is_solved {
            0
        } else {
            next.min().unwrap() + 1
        };
        assert_eq!(depth, want);
    }
    assert_eq!(cw.max_depth(), 13);
    assert_eq!(
        cw.distribution()[..14],
        [1, 6, 27, 108, 326, 840, 2160, 5370, 12768, 27228, 43344, 41088, 18192, 1632]
    );
}

/// CW tables with a small base against brute force (every entry within 8
/// moves: codes and group minima), for h0 and h2; and the same table for any
/// prefix depth. An entry is that of the nearest position it stands for,
/// mirror images included.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_tables_match_brute_force() {
    let near = || {
        positions(solved_ball())
            .flat_map(|(cube, d)| [(cube, d), (cube.transform(SYM_INVERSION), d)])
    };
    for k in [0, 2] {
        let table = dfs_table(Metric::Cw, k, 6, 4);
        assert_eq!(table.meta().metric, Metric::Cw);
        check_table(&table, 8, near());
        for prefix_depth in [1, 3, 6, 8] {
            let other = dfs_table(Metric::Cw, k, 6, prefix_depth);
            let same = same_bytes(&other, &table);
            assert!(same, "h{k} prefix depth {prefix_depth}");
        }
    }
}

/// The tables of a low and a high base agree on every entry, also if depths
/// up to the high base do not fit the group minima (15 stands for more).
fn check_bases(k: u32, low: &H48Table, high: &H48Table) {
    let (low_base, high_base) = (low.meta().base, high.meta().base);
    for index in 0..h48_rows(k) * N_SLOTS as u64 {
        if index % 64 < 2 {
            // (No entries: the group minima.)
            continue;
        }
        let ((low_code, low_min), (high_code, high_min)) =
            (low.get(index).unwrap(), high.get(index).unwrap());
        // The depths that a code stands for.
        let depths = |base: u8, code: u8| match code {
            0 => (0, base),
            3 => (base + 3, u8::MAX),
            _ => (base + code, base + code),
        };
        let (a, b) = (depths(low_base, low_code), depths(high_base, high_code));
        assert!(a.0.max(b.0) <= a.1.min(b.1), "h{k} index {index}");
        if low_min <= low_base + 2 && low_min < 15 {
            assert_eq!(high_min, low_min, "h{k} index {index}");
        } else {
            assert!(high_min > low_base + 2, "h{k} index {index}");
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_tables_of_two_bases_agree() {
    check_bases(0, &new_h0(Metric::Cw, 9), default_h0(Metric::Cw));
}

/// (About 10^11 leaves: minutes.)
#[test]
#[ignore = "takes minutes"]
fn cw_tables_of_high_bases_agree() {
    for base in 13..=Metric::Cw.max_base() {
        check_bases(0, default_h0(Metric::Cw), &new_h0(Metric::Cw, base));
    }
}

/// The tables bound the distance of cubes made by up to 24 turns, and those
/// of brute force.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_bounds_are_lower_bounds() {
    let solver = solver_on_own_tables(Metric::Cw);
    for length in 1..=24 {
        for cube in scrambles(300 + length as u64, length, 5_000) {
            let bound = solver.lower_bound(Cube::from_cubie(&cube));
            assert!(usize::from(bound) <= length);
        }
    }
    for (cube, d) in positions(solved_ball()) {
        assert!(solver.lower_bound(cube) <= d);
    }
}

/// Every solution of at most `max_length` moves by brute force: sequences of
/// clockwise turns that pass no position twice in any order of their
/// commuting turns, each once.
fn all_by_brute_force(cube: &CubieCube, max_length: usize) -> Vec<Vec<u8>> {
    fn go(path: &mut Vec<u8>, cube: Cube, left: usize, out: &mut Vec<Vec<u8>>) {
        if cube.is_solved() {
            out.push(path.clone());
        }
        let distance = solved_ball().get(&cube.to_bytes());
        if left == 0 || (left <= 8 && distance.is_none_or(|&d| usize::from(d) > left)) {
            return;
        }
        for (face, next) in (0..6).zip(after(cube)) {
            path.push(3 * face);
            go(path, next, left - 1, out);
            path.pop();
        }
    }
    /// Whether some part of `moves` does nothing, in some order.
    fn loops(moves: &[u8]) -> bool {
        let turned = |moves: &[u8]| CubieCube::SOLVED.apply_moves(moves).unwrap();
        // (Every order: neighbors that commute swapped until nothing is new.)
        let mut orders = vec![moves.to_vec()];
        let mut head = 0;
        while let Some(order) = orders.get(head).cloned() {
            head += 1;
            let ends = |start: usize| start + 1..=order.len();
            let parts = (0..order.len()).flat_map(|start| ends(start).map(move |end| start..end));
            if parts
                .into_iter()
                .any(|part| turned(&order[part]) == CubieCube::SOLVED)
            {
                return true;
            }
            for i in 1..order.len() {
                if order[i - 1] / 6 == order[i] / 6 && order[i - 1] != order[i] {
                    let mut swapped = order.clone();
                    swapped.swap(i - 1, i);
                    if !orders.contains(&swapped) {
                        orders.push(swapped);
                    }
                }
            }
        }
        false
    }
    let mut out = Vec::new();
    go(
        &mut Vec::new(),
        Cube::from_cubie(cube),
        max_length,
        &mut out,
    );
    // (Of the orders of a sequence the one with U before D and so on.)
    let sorted = |moves: &Vec<u8>| {
        moves
            .windows(2)
            .all(|pair| pair[0] / 6 != pair[1] / 6 || pair[0] <= pair[1])
    };
    out.retain(|moves| sorted(moves) && !loops(moves));
    out.sort_by(|a, b| (a.len(), a).cmp(&(b.len(), b)));
    out
}

/// Lists of all solutions against brute force, some moves above the optimum
/// and for cubes with symmetries.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_solutions_match_brute_force() {
    let mut cubes = vec![CubieCube::SOLVED];
    for length in 1..=8 {
        cubes.extend(scrambles(40 + length as u64, length, 2));
    }
    cubes.extend(["U2 D2", "U D'", "R L'", "U2 D2 R2 L2", "U D R L", "U"].map(cube_of));
    check_lists(
        Metric::Cw,
        &cubes,
        &[1, 8, 9, 10],
        &[0, 1, 2],
        all_by_brute_force,
    );
}

/// Lists that are cut short say so, and hold every shorter solution: by a
/// number of solutions, by the clock and by the cancel flag.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_lists_can_be_stopped() {
    let cubes = [cube_of("U2 D2 R2"), cube_of("R L' F2 U' D'")];
    check_lists_can_be_stopped(&solver_on_own_tables(Metric::Cw), &cubes, 16);
}
