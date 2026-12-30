//! Clockwise turns only (CW): the solvers' lengths against brute force (a
//! breadth-first search over the six clockwise quarter turns, met in the
//! middle), the CW corner and H48 tables against brute force, and consistency
//! with QTM. Every solution is replayed. The tables are small ones made in
//! memory (no table file needed).

use egg_solver::coord::{cocsep, N_SLOTS};
use egg_solver::cubie::{format_moves, parse_moves, CubieCube, Move, Rng};
use egg_solver::lanes::share;
use egg_solver::metric::Metric;
use egg_solver::simd::Cube;
use egg_solver::solutions::{Options, Solutions, Stopped};
use egg_solver::solver::Solver;
use egg_solver::tables::{
    entry_class, entry_depth, entry_sym_to_rep, h48_bytes, h48_rows, Cocsep, Codes, H48Meta,
    H48Table, Memory,
};
use std::collections::HashMap;
use std::sync::OnceLock;

/// The corner table, HTM depths (built once).
fn corners() -> &'static Cocsep {
    static CORNERS: OnceLock<Cocsep> = OnceLock::new();
    CORNERS.get_or_init(|| Cocsep::generate().unwrap())
}

/// The corner table with CW depths (built once).
fn corners_cw() -> &'static Cocsep {
    static CORNERS: OnceLock<Cocsep> = OnceLock::new();
    CORNERS.get_or_init(|| Cocsep::generate_metric(Metric::Cw).unwrap())
}

/// h0 of `metric` with `base`.
fn h0(metric: Metric, base: u8) -> H48Table {
    let threads = egg_solver::thread_count();
    egg_solver::generate_table_metric(corners(), 0, base, metric, threads, false).unwrap()
}

/// A CW h0 with the default base (generated once).
fn h0_cw() -> &'static H48Table {
    static TABLE: OnceLock<H48Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        let base = egg_solver::tables::default_base_metric(0, Metric::Cw);
        h0(Metric::Cw, base)
    })
}

/// A QTM h0 (generated once).
fn h0_qtm() -> &'static H48Table {
    static TABLE: OnceLock<H48Table> = OnceLock::new();
    TABLE.get_or_init(|| h0(Metric::Qtm, 9))
}

fn cw_solver() -> Solver<'static> {
    Solver::with_metric(corners_cw(), h0_cw(), Metric::Cw).unwrap()
}

/// The six quarter turns: clockwise, or (`back`) counterclockwise ones.
fn turns(back: bool) -> impl Iterator<Item = Move> {
    (0..6).map(move |face| Move::from_index(3 * face + if back { 2 } else { 0 }).unwrap())
}

/// Positions (as bytes) and their distances.
type Ball = HashMap<[u8; 32], u8>;

/// The positions that at most `radius` clockwise turns reach from `start`
/// or, if `back`, from which they reach it.
fn ball(start: Cube, radius: u8, back: bool) -> Ball {
    let mut seen = Ball::new();
    seen.insert(start.to_bytes(), 0);
    let mut frontier = vec![start];
    for distance in 1..=radius {
        let mut next = Vec::new();
        for cube in frontier {
            for child in turns(back).map(|mv| cube.apply_move(mv)) {
                if let std::collections::hash_map::Entry::Vacant(e) = seen.entry(child.to_bytes()) {
                    e.insert(distance);
                    next.push(child);
                }
            }
        }
        frontier = next;
    }
    seen
}

/// Every position that at most 8 clockwise turns solve (built once).
fn solved_ball() -> &'static Ball {
    static BALL: OnceLock<Ball> = OnceLock::new();
    BALL.get_or_init(|| ball(Cube::solved(), 8, true))
}

/// The fewest clockwise turns that solve `cube`, at most 14.
fn distance(cube: &CubieCube) -> usize {
    ball(Cube::from_cubie(cube), 6, false)
        .iter()
        .filter_map(|(position, &d)| solved_ball().get(position).map(|&e| d + e))
        .min()
        .unwrap()
        .into()
}

fn cube_of(moves: &str) -> CubieCube {
    CubieCube::SOLVED
        .apply_moves(&parse_moves(moves).unwrap())
        .unwrap()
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

/// Check a solution: it solves the cube, has `length` moves, all clockwise
/// quarter turns, and is in canonical order.
fn check(engine: &str, cube: &CubieCube, solution: &[u8], length: usize) {
    let text = format_moves(solution);
    let end = cube.apply_moves(solution);
    assert_eq!(end, Some(CubieCube::SOLVED), "{engine}: {text}");
    assert_eq!(solution.len(), length, "{engine}: {text}");
    assert!(solution.iter().all(|mv| mv % 3 == 0), "{engine}: {text}");
    assert_eq!(Metric::Cw.write(solution), solution, "{engine}");
}

/// Solve with the recursive solver, on all threads.
fn recursive(solver: &Solver, cubes: &[CubieCube]) -> Vec<Vec<u8>> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let solutions: Vec<_> = cubes.iter().map(|_| OnceLock::new()).collect();
    std::thread::scope(|s| {
        for _ in 0..egg_solver::thread_count() {
            s.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(cube) = cubes.get(i) else { break };
                let (solution, _) = solver.solve(cube);
                solutions[i].set(solution.expect("no solution")).unwrap();
            });
        }
    });
    solutions
        .into_iter()
        .map(|s| s.into_inner().unwrap())
        .collect()
}

/// Solve with `threads` threads of the stream (`max_active` None) or of the
/// work-sharing mode. Every cube is reported once.
fn interleaved(
    solver: &Solver,
    cubes: &[CubieCube],
    threads: usize,
    lanes: usize,
    max_active: Option<usize>,
) -> Vec<Vec<u8>> {
    let get = |i: usize| cubes.get(i).copied();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let solutions: Vec<_> = cubes.iter().map(|_| OnceLock::new()).collect();
    let done = |i: usize, solution: Option<Vec<u8>>, _, _| {
        let set = solutions[i].set(solution.expect("no solution"));
        set.expect("reported twice");
    };
    let pool = max_active.map(|n| share::Pool::new(&get, n, threads));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| match &pool {
                Some(pool) => {
                    pool.run(solver, lanes, &stop, done);
                }
                None => egg_solver::lanes::run_lanes(solver, &get, &next, &stop, lanes, done),
            });
        }
    });
    (solutions.into_iter())
        .map(|solution| solution.into_inner().expect("not reported"))
        .collect()
}

/// Every engine's solutions of `cubes` have the lengths `want`.
fn check_engines(solver: &Solver, cubes: &[CubieCube], want: &[usize]) {
    let runs = [
        ("recursive", recursive(solver, cubes)),
        ("stream, 1 lane", interleaved(solver, cubes, 1, 1, None)),
        ("stream", interleaved(solver, cubes, 3, 7, None)),
        ("batch", interleaved(solver, cubes, 3, 5, Some(usize::MAX))),
        ("one at a time", interleaved(solver, cubes, 4, 5, Some(1))),
        ("one lane each", interleaved(solver, cubes, 8, 1, Some(2))),
    ];
    for (engine, solutions) in runs {
        for ((cube, solution), &length) in cubes.iter().zip(&solutions).zip(want) {
            check(engine, cube, solution, length);
        }
    }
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
    let reached = ball(Cube::solved(), 6, false);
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
    for moves in [
        "U",
        "U'",
        "U2 D2 R2 L2",
        "R L'",
        "R' L",
        "U D' R L'",
        "R2 L2 U2",
    ] {
        cubes.push(cube_of(moves));
    }
    let want: Vec<usize> = std::thread::scope(|scope| {
        solved_ball();
        let runs: Vec<_> = cubes
            .chunks(cubes.len().div_ceil(egg_solver::thread_count().min(8)))
            .map(|cubes| scope.spawn(|| cubes.iter().map(distance).collect::<Vec<_>>()))
            .collect();
        runs.into_iter()
            .flat_map(|run| run.join().unwrap())
            .collect()
    });
    assert!((0..=14).all(|length| want.contains(&length)), "{want:?}");
    check_engines(&cw_solver(), &cubes, &want);
}

/// The two ways between two positions are not equally long, but a cube and
/// the mirror image of its inverse are equally far from solved, and so are a
/// cube and its rotations.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_is_not_symmetric() {
    let solver = cw_solver();
    let length = |cube: Cube| solver.solve(&cube.to_cubie()).0.unwrap().len();
    assert_eq!(length(Cube::from_cubie(&cube_of("U'"))), 1);
    assert_eq!(length(Cube::from_cubie(&cube_of("U"))), 3);
    let mut inverses_differ = 0;
    for cube in scrambles(77, 5, 12) {
        let cube = Cube::from_cubie(&cube);
        let want = length(cube);
        inverses_differ += usize::from(length(cube.inverse()) != want);
        for sym in 0..48 {
            let mirror = egg_solver::simd::SYM_MIRROR[sym];
            let image = if mirror { cube.inverse() } else { cube };
            if sym % 5 == 0 {
                assert_eq!(length(image.transform(sym)), want, "symmetry {sym}");
            }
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
    for moves in [
        "U2 D2 R2 L2 F2 B2",
        "F2 R2 F2 R2 F2 R2",
        "U D' R L' F B' U D'",
        "U D R L",
        "U' D' R' L' F' B' U' D' R' L' F' B' U' D' R' L'",
        "U2 R2 F2 U2 R2 F2",
    ] {
        cubes.push(cube_of(moves));
    }
    let solver = cw_solver();
    let mut plain = cw_solver();
    plain.sym_start = false;
    let want: Vec<usize> = recursive(&solver, &cubes).iter().map(Vec::len).collect();
    assert!(want.iter().any(|&length| length >= 18), "{want:?}");
    check_engines(&solver, &cubes, &want);
    for solutions in [
        interleaved(&plain, &cubes, 3, 5, Some(1)),
        interleaved(&plain, &cubes, 3, 5, Some(usize::MAX)),
    ] {
        for ((cube, solution), &length) in cubes.iter().zip(&solutions).zip(&want) {
            check("no symmetry filter", cube, solution, length);
        }
    }
}

/// On the same cubes, the CW length is at least the QTM one and at most
/// three times that; tables of the other metrics bound a CW search too.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_is_at_least_qtm() {
    let cubes = scrambles(8, 13, 12);
    let cw = interleaved(&cw_solver(), &cubes, 3, 8, Some(1));
    let (htm, atm) = (h0(Metric::Htm, 7), h0(Metric::Atm, 6));
    let qtm_corners = Cocsep::generate_metric(Metric::Qtm).unwrap();
    let atm_corners = Cocsep::generate_metric(Metric::Atm).unwrap();
    let qtm_solver = Solver::with_metric(&qtm_corners, h0_qtm(), Metric::Qtm).unwrap();
    for (solution, qtm) in cw.iter().zip(recursive(&qtm_solver, &cubes)) {
        let qtm = Metric::Qtm.length(&qtm);
        assert!(qtm <= solution.len() && solution.len() <= 3 * qtm);
        assert_eq!(qtm % 2, solution.len() % 2);
    }
    let want: Vec<usize> = cw.iter().map(Vec::len).collect();
    for (corner_table, table) in [
        (corners_cw(), h0_qtm()),
        (&qtm_corners, h0_qtm()),
        (&qtm_corners, h0_cw()),
        (corners(), &htm),
        (&atm_corners, &atm),
    ] {
        let solver = Solver::with_metric(corner_table, table, Metric::Cw).unwrap();
        check_engines(&solver, &cubes, &want);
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
        let table = h0(metric, base);
        let mut entries = (0..).map_while(|index| table.get(index));
        assert!(entries.any(|entry| entry == (3, 15)), "{metric:?}");
        let solver = Solver::with_metric(corners_cw(), &table, Metric::Cw).unwrap();
        check_engines(&solver, &cubes, &want);
    }
}

/// A search in another metric takes no CW table, and a solver of a CW table
/// or corner table is one of CW.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_metric_rules() {
    for (corner_table, table) in [
        (corners_cw(), h0_cw()),
        (corners_cw(), h0_qtm()),
        (corners(), h0_cw()),
    ] {
        for metric in Metric::ALL {
            let solver = Solver::with_metric(corner_table, table, metric);
            assert_eq!(solver.is_ok(), metric == Metric::Cw);
        }
        assert_eq!(Solver::new(corner_table, table).metric(), Metric::Cw);
    }
    let solver = cw_solver();
    assert_eq!(solver.solve(&CubieCube::SOLVED).0, Some(vec![]));
    let threads = egg_solver::thread_count();
    // SAFETY: no output files.
    let bfs =
        unsafe { egg_solver::generate_metric(corners(), 0, 6, Metric::Cw, None, &[], threads) };
    assert!(bfs.is_err(), "no CW table by BFS");
}

/// A stopped pool returns with its cubes unsolved.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn stopped_searches_return() {
    // (A random cube: hours of work on this table.)
    let mut rng = Rng(9);
    let cubes: Vec<CubieCube> = (0..8).map(|_| CubieCube::random(&mut rng)).collect();
    let get = |i: usize| cubes.get(i).copied();
    let solver = cw_solver();
    for max_active in [1, usize::MAX] {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let pool = share::Pool::new(&get, max_active, 3);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| pool.run(&solver, 6, &stop, |_, _, _, _| {}));
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
}

/// The CW corner table: the HTM one's classes and symmetries, at least the
/// QTM depths, and the distances of the corners from brute force.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_corner_table() {
    let (htm, cw) = (corners(), corners_cw());
    let qtm = Cocsep::generate_metric(Metric::Qtm).unwrap();
    assert_eq!((htm.metric(), cw.metric()), (Metric::Htm, Metric::Cw));
    for ((&h, &c), &q) in htm.entries().iter().zip(cw.entries()).zip(qtm.entries()) {
        assert_eq!(entry_class(h), entry_class(c));
        assert_eq!(entry_sym_to_rep(h), entry_sym_to_rep(c));
        assert!(entry_depth(q) <= entry_depth(c));
    }
    // (Each turn takes a coordinate to one: no depth can be lowered by a
    // turn, and each but solved's is one more than that after some turn.)
    let table: Vec<u8> = cw.entries().iter().map(|&e| entry_depth(e)).collect();
    let mut cube_of_coordinate = vec![None; table.len()];
    let mut order = vec![Cube::solved()];
    cube_of_coordinate[cocsep(Cube::solved())] = Some(Cube::solved());
    let mut head = 0;
    while let Some(&cube) = order.get(head) {
        head += 1;
        for next in turns(false).map(|mv| cube.apply_move(mv)) {
            let slot = &mut cube_of_coordinate[cocsep(next)];
            if slot.is_none() {
                *slot = Some(next);
                order.push(next);
            }
        }
    }
    for (&depth, cube) in table.iter().zip(&cube_of_coordinate) {
        let cube = cube.unwrap();
        let next = turns(false).map(|mv| table[cocsep(cube.apply_move(mv))]);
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

/// A CW hk of base `base` with the prefix up to `prefix_depth`.
fn dfs_table(k: u32, base: u8, prefix_depth: u8) -> H48Table {
    use egg_solver::gen::dfs;
    let settings = dfs::Settings {
        k,
        base,
        threads: egg_solver::thread_count(),
        prefix_depth,
        verbose: false,
        metric: Metric::Cw,
        codes: Codes::Min,
    };
    let generator = dfs::Generator::new(corners(), settings).unwrap();
    let memory = Memory::anonymous(usize::try_from(h48_bytes(k)).unwrap()).unwrap();
    let rows = h48_rows(k);
    let part = dfs::Part {
        // SAFETY: fresh writable memory, read only after the workers finish.
        words: unsafe { memory.words().unwrap() },
        first_slot: 0,
        end_slot: rows * N_SLOTS as u64,
    };
    generator.generate(&(0..rows), &part).unwrap();
    let metric = Metric::Cw;
    H48Table::from_memory(
        memory,
        H48Meta {
            k,
            base,
            metric,
            codes: Codes::Min,
        },
    )
    .unwrap()
}

/// CW tables with a small base against brute force (every entry within 8
/// moves: codes and group minima), for h0 and h2; and the same table for any
/// prefix depth. An entry is that of the nearest position it stands for,
/// mirror images included.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_tables_match_brute_force() {
    let base = 6;
    let bytes = |table: &H48Table| table.memory().bytes().unwrap().to_vec();
    for k in [0, 2] {
        let table = dfs_table(k, base, 4);
        assert_eq!(table.meta().metric, Metric::Cw);
        let mut best: HashMap<u64, u8> = HashMap::new();
        for (bytes, &d) in solved_ball() {
            let cube = Cube::from_bytes(*bytes).unwrap();
            for image in [cube, cube.transform(egg_solver::simd::SYM_INVERSION)] {
                let e = best.entry(corners().index(image, k)).or_insert(d);
                *e = (*e).min(d);
            }
        }
        let mut group_min: HashMap<u64, u8> = HashMap::new();
        for (&index, &d) in &best {
            let (code, _) = table.get(index).unwrap();
            assert_eq!(code, d.saturating_sub(base), "h{k} index {index}");
            let g = group_min.entry(index >> 6).or_insert(d);
            *g = (*g).min(d);
        }
        let codes = table.distribution().unwrap();
        let within = codes[0] + codes[1] + codes[2];
        assert_eq!(within, best.len() as u64, "h{k}: no entry too low");
        for (&g, &d) in &group_min {
            assert_eq!(table.get(g << 6 | 2).unwrap().1, d, "h{k} group {g}");
        }
        for prefix_depth in [1, 3, 6, 8] {
            let same = bytes(&dfs_table(k, base, prefix_depth)) == bytes(&table);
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
    check_bases(0, &h0(Metric::Cw, 9), h0_cw());
}

/// (About 10^11 leaves: minutes.)
#[test]
#[ignore = "takes minutes"]
fn cw_tables_of_high_bases_agree() {
    for base in 13..=Metric::Cw.max_base() {
        check_bases(0, h0_cw(), &h0(Metric::Cw, base));
    }
}

/// The tables bound the distance of cubes made by up to 24 turns, and those
/// of brute force.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_bounds_are_lower_bounds() {
    let solver = cw_solver();
    for length in 1..=24 {
        for cube in scrambles(300 + length as u64, length, 5_000) {
            let bound = solver.lower_bound(Cube::from_cubie(&cube));
            assert!(usize::from(bound) <= length);
        }
    }
    for (bytes, &d) in solved_ball() {
        assert!(solver.lower_bound(Cube::from_bytes(*bytes).unwrap()) <= d);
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
        for mv in turns(false) {
            path.push(mv as u8);
            go(path, cube.apply_move(mv), left - 1, out);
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

/// The lists of the recursive solver and of the work-sharing mode.
fn lists(solver: &Solver, cubes: &[CubieCube], options: &Options) -> [Vec<Solutions>; 3] {
    let share = |threads, lanes, max_active| {
        let get = |i: usize| cubes.get(i).copied();
        let lists: Vec<_> = cubes.iter().map(|_| OnceLock::new()).collect();
        let done = |i: usize, list, _, _| lists[i].set(list).expect("reported twice");
        share::all_solutions(solver, &get, threads, lanes, max_active, options, &done).unwrap();
        (lists.into_iter())
            .map(|list| list.into_inner().expect("not reported"))
            .collect()
    };
    let recursive = cubes
        .iter()
        .map(|cube| solver.all_solutions(cube, options).0);
    [recursive.collect(), share(3, 5, 1), share(3, 5, usize::MAX)]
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
    for moves in ["U2 D2", "U D'", "R L'", "U2 D2 R2 L2", "U D R L", "U"] {
        cubes.push(cube_of(moves));
    }
    let solver = cw_solver();
    let mut plain = cw_solver();
    plain.sym_start = false;
    for max_length in [8, 9, 10] {
        let want: Vec<_> = cubes
            .iter()
            .map(|cube| all_by_brute_force(cube, max_length))
            .collect();
        let limit = u8::try_from(max_length).unwrap();
        for solver in [&solver, &plain] {
            for engine in lists(solver, &cubes, &Options::max_length(limit)) {
                for ((cube, list), want) in cubes.iter().zip(&engine).zip(&want) {
                    let text = format!("{cube:?}, up to {max_length}");
                    assert_eq!(&list.solutions, want, "{text}");
                    let optimal = want.first().map(Vec::len);
                    assert_eq!(list.optimal.map(usize::from), optimal, "{text}");
                    assert!(!list.truncated && list.stopped.is_none());
                    assert_eq!(list.complete_length, list.max_length);
                }
            }
        }
        for plus in 0..3u8 {
            for engine in lists(&solver, &cubes, &Options::plus(plus)) {
                for (list, want) in engine.iter().zip(&want) {
                    let limit = want.first().map_or(0, Vec::len) + usize::from(plus);
                    if want.is_empty() || limit > max_length {
                        continue;
                    }
                    let within = |moves: &&Vec<u8>| moves.len() <= limit;
                    let want: Vec<&Vec<u8>> = want.iter().filter(within).collect();
                    assert_eq!(list.solutions.iter().collect::<Vec<_>>(), want);
                }
            }
        }
    }
}

/// Lists that are cut short say so, and hold every shorter solution: by a
/// number of solutions, by the clock and by the cancel flag.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn cw_lists_can_be_stopped() {
    let solver = cw_solver();
    let cubes = [cube_of("U2 D2 R2"), cube_of("R L' F2 U' D'")];
    let full = &lists(&solver, &cubes, &Options::max_length(16))[0];
    let counts: Vec<usize> = full.iter().map(|list| list.solutions.len()).collect();
    assert!(counts.iter().all(|&count| count > 20), "{counts:?}");
    for engine in lists(
        &solver,
        &cubes,
        &Options::max_length(16).with_max_solutions(10),
    ) {
        for (list, full) in engine.iter().zip(full) {
            assert!(list.truncated && list.solutions.len() == 10);
            check_part(list, full);
        }
    }
    let far = [
        CubieCube::random(&mut Rng(3)),
        CubieCube::random(&mut Rng(4)),
    ];
    let limit = std::time::Duration::from_millis(100);
    for engine in lists(&solver, &far, &Options::plus(0).with_time_limit(limit)) {
        for list in engine {
            assert_eq!(list.stopped, Some(Stopped::Time));
        }
    }
    for wait in [0, 20, 100] {
        let cancel = std::sync::atomic::AtomicBool::new(wait == 0);
        let options = Options::plus(0).with_cancel(&cancel);
        let reported = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(wait));
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            let get = |i: usize| far.get(i).copied();
            let done = |i: usize, list: Solutions, _, _| {
                assert_eq!(list.stopped, Some(Stopped::Cancelled));
                reported.lock().unwrap().push(i);
            };
            share::all_solutions(&solver, &get, 3, 4, 2, &options, &done).unwrap();
        });
        let mut reported = reported.into_inner().unwrap();
        reported.sort_unstable();
        // (Every cube that was started, once.)
        assert!(
            reported == [0, 1] || (wait < 100 && reported.len() < 2),
            "{reported:?}"
        );
    }
}

/// `list` holds every solution of `full` up to its `complete_length`, and
/// only solutions of `full`.
fn check_part(list: &Solutions, full: &Solutions) {
    let complete = usize::from(list.complete_length);
    let short = |list: &Solutions| -> Vec<Vec<u8>> {
        let within = |moves: &&Vec<u8>| moves.len() <= complete;
        list.solutions.iter().filter(within).cloned().collect()
    };
    assert_eq!(short(list), short(full));
    assert!(list
        .solutions
        .iter()
        .all(|moves| full.solutions.contains(moves)));
}
