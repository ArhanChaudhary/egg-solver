//! Searches with generators against the searches with face turns: the turns of
//! the six faces are a set of generators like any other, on a table of the same
//! kind, and must give solutions of the same lengths and lists of the same
//! sizes.

mod common;

use common::engines::{run, Engine};
use common::{scrambles, solver_on_own_tables};
use egg_solver::cubie::CubieCube;
use egg_solver::generators::search::Search;
use egg_solver::generators::set::{GeneratorSet, MoveIndex};
use egg_solver::generators::table::{best_base, Table};
use egg_solver::metric::Metric;
use egg_solver::solver::Stats;
use std::sync::OnceLock;

/// Solutions of `cubes` with the generators of `search`.
fn solve(search: &Search, cubes: &[CubieCube], max_active: usize) -> Vec<Vec<MoveIndex>> {
    let found: Vec<OnceLock<_>> = cubes.iter().map(|_| OnceLock::new()).collect();
    let get = |i: usize| cubes.get(i).copied();
    let done = |i: usize, solution: Option<Vec<MoveIndex>>, _: Stats, _: f64| {
        found[i].set(solution.unwrap()).unwrap();
    };
    search.solve(&get, 4, 8, max_active, &done).unwrap();
    found
        .into_iter()
        .map(|solution| solution.into_inner().unwrap())
        .collect()
}

#[test]
fn the_six_faces_solve_as_the_face_turns() {
    for (metric, lengths) in [
        (Metric::Htm, 1..=11),
        (Metric::Qtm, 1..=8),
        (Metric::Cw, 1..=6),
    ] {
        let set = GeneratorSet::parse("U, D, R, L, F, B", metric).unwrap();
        let table = Table::generate(&set, 0, best_base(&set, 0), 4, |_| {}).unwrap();
        let search = Search::new(&table);
        let cubes = scrambles(77, lengths, 4);
        let solver = solver_on_own_tables(metric);
        let want = run(Engine::Share(4, 8, 1), &solver, &cubes).lengths(metric);
        for max_active in [1, usize::MAX] {
            let solutions = solve(&search, &cubes, max_active);
            for ((cube, solution), &length) in cubes.iter().zip(&solutions).zip(&want) {
                let end = cube.apply_moves(&set.face_turns(solution));
                assert_eq!(end, Some(CubieCube::SOLVED));
                assert_eq!(solution.len(), length, "{metric} {}", set.write(solution));
            }
        }
    }
}

/// U L and F R B generate the whole cube group. A cube that they scrambled is
/// solved in at most as many moves.
#[test]
fn two_generators_solve_what_they_scramble() {
    let set = GeneratorSet::parse("U L, F R B", Metric::Qtm).unwrap();
    assert_eq!(set.solvable().count(), 43_252_003_274_489_856_000);
    let table = Table::generate(&set, 0, best_base(&set, 0), 4, |_| {}).unwrap();
    let search = Search::new(&table);
    let sequences: Vec<Vec<MoveIndex>> = (0..40)
        .map(|n: usize| {
            (0..n / 2)
                .map(|i| MoveIndex::try_from((n * 7 + i * i) % 4).unwrap())
                .collect()
        })
        .collect();
    let cubes: Vec<CubieCube> = sequences
        .iter()
        .map(|moves| {
            CubieCube::SOLVED
                .apply_moves(&set.face_turns(moves))
                .unwrap()
        })
        .collect();
    let solutions = solve(&search, &cubes, usize::MAX);
    for ((cube, moves), solution) in cubes.iter().zip(&sequences).zip(&solutions) {
        let end = cube.apply_moves(&set.face_turns(solution));
        assert_eq!(end, Some(CubieCube::SOLVED));
        assert!(solution.len() <= moves.len());
    }
}
