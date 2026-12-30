//! The axial-turn metric (ATM): the solvers' ATM lengths against brute force
//! (a breadth-first search over the 45 turns of an axis, met in the middle),
//! the ATM corner and H48 tables against brute force, and consistency with
//! HTM. Every solution is replayed. The tables are small ones made in memory
//! (no table file needed).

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

/// The corner table with ATM depths (built once).
fn corners_atm() -> &'static Cocsep {
    static CORNERS: OnceLock<Cocsep> = OnceLock::new();
    CORNERS.get_or_init(|| Cocsep::generate_metric(Metric::Atm).unwrap())
}

/// h0 of `metric` with `base`, by BFS.
fn bfs_h0(metric: Metric, base: u8) -> H48Table {
    let threads = egg_solver::thread_count();
    unsafe { egg_solver::generate_metric(corners(), 0, base, metric, None, &[], threads) }
        .unwrap()
        .0
}

/// An ATM h0 with the default base (generated once).
fn h0_atm() -> &'static H48Table {
    static TABLE: OnceLock<H48Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        let base = egg_solver::tables::default_base_metric(0, Metric::Atm);
        bfs_h0(Metric::Atm, base)
    })
}

/// An HTM h0 (generated once).
fn h0_htm() -> &'static H48Table {
    static TABLE: OnceLock<H48Table> = OnceLock::new();
    TABLE.get_or_init(|| bfs_h0(Metric::Htm, 8))
}

fn atm_solver() -> Solver<'static> {
    Solver::with_metric(corners_atm(), h0_atm(), Metric::Atm).unwrap()
}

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

/// Positions (as bytes) and their ATM distances.
type Ball = HashMap<[u8; 32], u8>;

/// Every position within `radius` ATM moves of `start`.
fn ball(start: Cube, radius: u8) -> Ball {
    let mut seen = Ball::new();
    seen.insert(start.to_bytes(), 0);
    let mut frontier = vec![start];
    for distance in 1..=radius {
        let mut next = Vec::new();
        for child in frontier.into_iter().flat_map(neighbors) {
            if let std::collections::hash_map::Entry::Vacant(e) = seen.entry(child.to_bytes()) {
                e.insert(distance);
                next.push(child);
            }
        }
        frontier = next;
    }
    seen
}

/// The ball of radius 4 around solved (built once).
fn solved_ball() -> &'static Ball {
    static BALL: OnceLock<Ball> = OnceLock::new();
    BALL.get_or_init(|| ball(Cube::solved(), 4))
}

/// The exact ATM distance of `cube`, which is at most 7.
fn distance(cube: &CubieCube) -> usize {
    ball(Cube::from_cubie(cube), 3)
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

/// Check a solution: it solves the cube, is canonical and has `length`
/// moves.
fn check(engine: &str, cube: &CubieCube, solution: &[u8], length: usize) {
    let text = format_moves(solution);
    let end = cube.apply_moves(solution);
    assert_eq!(end, Some(CubieCube::SOLVED), "{engine}: {text}");
    assert_eq!(Metric::Atm.length(solution), length, "{engine}: {text}");
    assert_eq!(egg_solver::metric::simplify(solution), solution, "{engine}");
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
    for moves in [
        "U2 D2 R2 L2 F2 B2",
        "R L'",
        "U D' R L' F B' U D'",
        "R2 L2 U2 D2",
    ] {
        cubes.push(cube_of(moves));
    }
    let want: Vec<usize> = cubes.iter().map(distance).collect();
    assert!((0..=7).all(|length| want.contains(&length)), "{want:?}");
    check_engines(&atm_solver(), &cubes, &want);
}

/// Deeper cubes (9 to 11 random moves), some with symmetries: the engines
/// agree with the recursive solver, with and without the symmetry filter,
/// and an ATM solution is no longer than an HTM-optimal one.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_engines_agree_on_deeper_cubes() {
    let mut cubes = scrambles(5, 9, 6);
    cubes.extend(scrambles(6, 10, 6));
    cubes.extend(scrambles(7, 11, 3));
    // Cubes with symmetries.
    for moves in [
        "U2 D2 R2 L2 F2 B2",
        "F2 R2 F2 R2 F2 R2",
        "R L U2 F' U2 F2 R2 U2 L U2 F' B' U2",
        "U D' R L' F B' U D'",
        "U R L' F' B U' D R L'",
    ] {
        cubes.push(cube_of(moves));
    }
    let solver = atm_solver();
    let mut plain = atm_solver();
    plain.sym_start = false;
    let want: Vec<usize> = recursive(&solver, &cubes)
        .iter()
        .map(|solution| Metric::Atm.length(solution))
        .collect();
    assert!(want.iter().any(|&length| length >= 10), "{want:?}");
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

/// On the same cubes, the HTM length is at least the ATM one and at most an
/// ATM solution's face turns; ATM tables bound an HTM and a QTM search.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_is_at_most_htm() {
    let cubes = scrambles(8, 6, 12);
    let atm = interleaved(&atm_solver(), &cubes, 3, 8, Some(1));
    let htm = recursive(&Solver::new(corners(), h0_htm()), &cubes);
    let qtm = |table| Solver::with_metric(corners(), table, Metric::Qtm).unwrap();
    let qtm_lengths = |solver: &Solver| -> Vec<usize> {
        (recursive(solver, &cubes).iter())
            .map(|solution| Metric::Qtm.length(solution))
            .collect()
    };
    let on_atm = Solver::with_metric(corners_atm(), h0_atm(), Metric::Htm).unwrap();
    let htm_on_atm = recursive(&on_atm, &cubes);
    let share_on_atm = interleaved(&on_atm, &cubes, 3, 8, Some(1));
    for (i, cube) in cubes.iter().enumerate() {
        let length = Metric::Atm.length(&atm[i]);
        assert!(length <= htm[i].len() && htm[i].len() <= atm[i].len());
        assert!(length <= Metric::Atm.length(&htm[i]));
        for solution in [&htm_on_atm[i], &share_on_atm[i]] {
            assert_eq!(cube.apply_moves(solution), Some(CubieCube::SOLVED));
            assert_eq!(solution.len(), htm[i].len());
        }
    }
    assert_eq!(qtm_lengths(&qtm(h0_atm())), qtm_lengths(&qtm(h0_htm())));
}

/// Which tables a search in each metric takes, and the metric of a solver
/// by its tables.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_metric_rules() {
    let (htm, atm) = (corners(), corners_atm());
    for (corner_table, table, ok) in [
        (atm, h0_atm(), true),
        (atm, h0_htm(), false),
        (htm, h0_atm(), false),
        (htm, h0_htm(), false),
    ] {
        let solver = Solver::with_metric(corner_table, table, Metric::Atm);
        assert_eq!(solver.is_ok(), ok);
        assert!(Solver::with_metric(corner_table, table, Metric::Htm).is_ok());
        let metric = if ok { Metric::Atm } else { Metric::Htm };
        assert_eq!(Solver::new(corner_table, table).metric(), metric);
    }
    let solver = Solver::new(atm, h0_atm());
    assert_eq!(solver.solve(&CubieCube::SOLVED).0, Some(vec![]));
}

/// A stopped pool returns with its cubes unsolved.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn stopped_searches_return() {
    // (A random cube: hours of work on this table.)
    let mut rng = Rng(9);
    let cubes: Vec<CubieCube> = (0..8).map(|_| CubieCube::random(&mut rng)).collect();
    let get = |i: usize| cubes.get(i).copied();
    let solver = atm_solver();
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

/// The ATM corner table: the HTM one's classes and symmetries, at most the
/// HTM depths, and the distances of the corners from brute force.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_corner_table() {
    let (htm, atm) = (corners(), corners_atm());
    assert_eq!((htm.metric(), atm.metric()), (Metric::Htm, Metric::Atm));
    for (&h, &a) in htm.entries().iter().zip(atm.entries()) {
        assert_eq!(entry_class(h), entry_class(a));
        assert_eq!(entry_sym_to_rep(h), entry_sym_to_rep(a));
        assert!(entry_depth(a) <= entry_depth(h));
    }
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

/// An ATM hk of base `base` made by depth-first passes (`gen::dfs`).
fn dfs_table(k: u32, base: u8, prefix_depth: u8) -> H48Table {
    use egg_solver::gen::dfs;
    let settings = dfs::Settings {
        k,
        base,
        threads: egg_solver::thread_count(),
        prefix_depth,
        verbose: false,
        metric: Metric::Atm,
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
    let metric = Metric::Atm;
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

/// ATM tables with a small base against brute force (every entry within 4
/// moves: codes and group minima), h0 by BFS and h2 by depth-first passes;
/// and h0 by those passes is the same table, for any prefix depth.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_tables_match_brute_force() {
    let base = 2;
    let bfs = bfs_h0(Metric::Atm, base);
    assert_eq!(bfs.meta().metric, Metric::Atm);
    for (k, table) in [(0, &bfs), (2, &dfs_table(2, base, 2))] {
        let mut best: HashMap<u64, u8> = HashMap::new();
        for (bytes, &d) in solved_ball() {
            let cube = Cube::from_bytes(*bytes).unwrap();
            let e = best.entry(corners().index(cube, k)).or_insert(d);
            *e = (*e).min(d);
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
    }
    let len = usize::try_from(h48_bytes(0)).unwrap();
    let data = |table: &H48Table| table.memory().bytes().unwrap()[..len].to_vec();
    for prefix_depth in [1, 2, 4] {
        let table = dfs_table(0, base, prefix_depth);
        assert!(data(&table) == data(&bfs), "prefix depth {prefix_depth}");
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

/// The lists of the recursive solver and of the work-sharing mode.
fn lists(solver: &Solver, cubes: &[CubieCube], options: &Options) -> Vec<Vec<Solutions>> {
    lists_with(solver, cubes, options, &[(3, 5, 1), (3, 5, usize::MAX)])
}

/// The lists of the recursive solver and of the work-sharing mode with each
/// of `shares`: threads, lanes and cubes in progress.
fn lists_with(
    solver: &Solver,
    cubes: &[CubieCube],
    options: &Options,
    shares: &[(usize, usize, usize)],
) -> Vec<Vec<Solutions>> {
    let share = |&(threads, lanes, max_active): &(usize, usize, usize)| {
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
    std::iter::once(recursive.collect())
        .chain(shares.iter().map(share))
        .collect()
}

/// Half turns of both faces of an axis commute with those of the other axes.
/// A search for one solution makes use of that (`atm::order`), and a list
/// still holds every order of the moves: brute force's list, on any number
/// of threads and lanes.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn atm_lists_hold_every_order_of_commuting_moves() {
    let cubes: Vec<CubieCube> = [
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
    .map(cube_of)
    .into();
    let shares = [
        (1, 1, 1),
        (1, 6, usize::MAX),
        (2, 3, 1),
        (3, 5, usize::MAX),
        (8, 4, 1),
        (16, 8, 2),
    ];
    let solver = atm_solver();
    let lengths: Vec<usize> = cubes.iter().map(distance).collect();
    check_engines(&solver, &cubes, &lengths);
    let mut plain = atm_solver();
    plain.sym_start = false;
    for max_length in [5, 6] {
        let want: Vec<_> = cubes
            .iter()
            .map(|cube| all_by_brute_force(cube, max_length))
            .collect();
        for (want, &length) in want.iter().zip(&lengths) {
            let optimal = |moves: &&Vec<u8>| Metric::Atm.length(moves) == length;
            assert!(want.iter().filter(optimal).count() > 1, "one order only");
        }
        let options = Options::max_length(u8::try_from(max_length).unwrap());
        for solver in [&solver, &plain] {
            for engine in lists_with(solver, &cubes, &options, &shares) {
                for ((cube, list), want) in cubes.iter().zip(&engine).zip(&want) {
                    assert_eq!(&list.solutions, want, "{cube:?}, up to {max_length}");
                }
            }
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
    for moves in [
        "U2 D2 R2 L2",
        "U2 D2",
        "R L'",
        "U2 D2 R2 L2 F2 B2",
        "U D' R L' F B'",
    ] {
        cubes.push(cube_of(moves));
    }
    let solver = atm_solver();
    let mut plain = atm_solver();
    plain.sym_start = false;
    for max_length in [4, 5, 6] {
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
                    let optimal = want.first().map(|first| Metric::Atm.length(first));
                    assert_eq!(list.optimal.map(usize::from), optimal, "{text}");
                    assert!(!list.truncated && list.stopped.is_none());
                    assert_eq!(list.complete_length, list.max_length);
                }
            }
        }
        for plus in 0..2u8 {
            for engine in lists(&solver, &cubes, &Options::plus(plus)) {
                for (list, want) in engine.iter().zip(&want) {
                    let optimal = want.first().map_or(0, |first| Metric::Atm.length(first));
                    let limit = optimal + usize::from(plus);
                    if want.is_empty() || limit > max_length {
                        continue;
                    }
                    let within = |moves: &&Vec<u8>| Metric::Atm.length(moves) <= limit;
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
fn atm_lists_can_be_stopped() {
    let solver = atm_solver();
    let cubes = [cube_of("U D' R L2 F"), cube_of("R L' F2 U D")];
    let full = &lists(&solver, &cubes, &Options::max_length(7))[0];
    assert!(full.iter().all(|list| list.solutions.len() > 20));
    for engine in lists(
        &solver,
        &cubes,
        &Options::max_length(7).with_max_solutions(10),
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
        let within = |moves: &&Vec<u8>| Metric::Atm.length(moves) <= complete;
        list.solutions.iter().filter(within).cloned().collect()
    };
    assert_eq!(short(list), short(full));
    assert!(list
        .solutions
        .iter()
        .all(|moves| full.solutions.contains(moves)));
}
