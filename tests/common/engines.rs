//! Runs of every engine (the recursive solver, the stream, the
//! work-sharing mode) and the checks of what they find.

use super::{solver_on_own_tables, unfiltered};
use egg_solver::cubie::{format_moves, CubieCube, Rng};
use egg_solver::lanes::{run_lanes, share};
use egg_solver::metric::Metric;
use egg_solver::solutions::{Options, Solutions, Stopped};
use egg_solver::solver::{Solver, Stats};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// How to run a search.
#[derive(Clone, Copy, Debug)]
pub enum Engine {
    /// The recursive solver.
    Recursive,
    /// The stream lanes: threads, lanes.
    Stream(usize, usize),
    /// The work-sharing lanes: threads, lanes, cubes in progress.
    Share(usize, usize, usize),
}

/// Every kind of engine.
pub const ENGINES: [Engine; 6] = [
    Engine::Recursive,
    Engine::Stream(1, 1),
    Engine::Stream(3, 7),
    Engine::Share(3, 5, usize::MAX),
    Engine::Share(4, 5, 1),
    Engine::Share(8, 1, 2),
];

/// The recursive solver, and the work-sharing mode with one cube at a time
/// and in batch.
pub const FEW_ENGINES: [Engine; 3] = [
    Engine::Recursive,
    Engine::Share(3, 5, 1),
    Engine::Share(3, 5, usize::MAX),
];

/// `f` of each item, on `threads` threads.
pub fn parallel_map<T: Sync, R: Send + Sync>(
    items: &[T],
    threads: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results = Reports::new(items.len());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Relaxed);
                let Some(item) = items.get(i) else { break };
                results.add(i, f(item));
            });
        }
    });
    results.into_vec()
}

/// What is reported for each cube, once.
struct Reports<T>(Vec<OnceLock<T>>);

impl<T> Reports<T> {
    fn new(n: usize) -> Reports<T> {
        Reports((0..n).map(|_| OnceLock::new()).collect())
    }

    fn add(&self, i: usize, report: T) {
        assert!(self.0[i].set(report).is_ok(), "cube {i} reported twice");
    }

    fn into_vec(self) -> Vec<T> {
        let report = |(i, report): (usize, OnceLock<T>)| {
            let report = report.into_inner();
            report.unwrap_or_else(|| panic!("cube {i} not reported"))
        };
        self.0.into_iter().enumerate().map(report).collect()
    }
}

/// What an engine found.
pub struct Run {
    /// The solution of each cube.
    pub solutions: Vec<Vec<u8>>,
    /// The search nodes of each cube.
    pub nodes: Vec<u64>,
    /// The work-sharing mode's event counters.
    pub counters: String,
}

impl Run {
    /// The length of each solution in `metric`.
    pub fn lengths(&self, metric: Metric) -> Vec<usize> {
        self.solutions.iter().map(|s| metric.length(s)).collect()
    }

    /// The nodes of all cubes.
    pub fn total_nodes(&self) -> u64 {
        self.nodes.iter().sum()
    }

    /// The work-sharing mode's event counter `name`.
    pub fn count(&self, name: &str) -> u64 {
        let mut words = self.counters.split_whitespace();
        assert!(words.any(|word| word == name), "{}", self.counters);
        words.next().unwrap().parse().unwrap()
    }
}

/// Solve `cubes`.
pub fn run(engine: Engine, solver: &Solver, cubes: &[CubieCube]) -> Run {
    let get = |i: usize| cubes.get(i).copied();
    let stop = AtomicBool::new(false);
    let reports = Reports::new(cubes.len());
    let done = |i: usize, solution: Option<Vec<u8>>, stats: Stats, _| {
        reports.add(i, (solution, stats));
    };
    // (A panic stops the other threads: they would wait for its work forever.)
    let on_threads = |threads: usize, work: &(dyn Fn() + Sync)| {
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    if let Err(panic) = catch_unwind(AssertUnwindSafe(work)) {
                        stop.store(true, Relaxed);
                        resume_unwind(panic);
                    }
                });
            }
        });
    };
    let mut counters = String::new();
    let results = match engine {
        Engine::Recursive => {
            parallel_map(cubes, egg_solver::thread_count(), |cube| solver.solve(cube))
        }
        Engine::Stream(threads, lanes) => {
            let next = AtomicUsize::new(0);
            on_threads(threads, &|| {
                run_lanes(solver, &get, &next, &stop, lanes, done);
            });
            reports.into_vec()
        }
        Engine::Share(threads, lanes, max_active) => {
            let pool = share::Pool::new(&get, max_active, threads);
            on_threads(threads, &|| {
                pool.run(solver, lanes, &stop, done);
            });
            counters = pool.counters();
            reports.into_vec()
        }
    };
    let nodes = results.iter().map(|(_, stats)| stats.nodes).collect();
    let solutions = (results.into_iter().enumerate())
        .map(|(i, (solution, _))| {
            solution.unwrap_or_else(|| panic!("{engine:?}: no solution of cube {i}; {counters}"))
        })
        .collect();
    Run {
        solutions,
        nodes,
        counters,
    }
}

/// Check an optimal solution of `cube`: it solves the cube in `length` moves
/// of `metric` and is written as solutions of that metric are. (In HTM two
/// turns of an axis can come in either order.)
pub fn check_solution(
    what: &str,
    metric: Metric,
    cube: &CubieCube,
    solution: &[u8],
    length: usize,
) {
    let text = format_moves(solution);
    let end = cube.apply_moves(solution);
    assert_eq!(end, Some(CubieCube::SOLVED), "{what}: {text}");
    assert_eq!(metric.length(solution), length, "{what}: {text}");
    if metric != Metric::Htm {
        assert_eq!(metric.write(solution), solution, "{what}: {text}");
    }
    if metric == Metric::Cw {
        assert!(solution.iter().all(|mv| mv % 3 == 0), "{what}: {text}");
    }
}

/// Solve `cubes` and check the solutions, of lengths `want`.
pub fn check_run(
    name: &str,
    engine: Engine,
    solver: &Solver,
    cubes: &[CubieCube],
    want: &[usize],
) -> Run {
    assert_eq!(cubes.len(), want.len());
    let run = run(engine, solver, cubes);
    let metric = solver.metric();
    for (i, ((cube, solution), &length)) in cubes.iter().zip(&run.solutions).zip(want).enumerate() {
        let what = format!("{metric}, {name}, {engine:?}, cube {i} {}", run.counters);
        check_solution(&what, metric, cube, solution, length);
    }
    run
}

/// `check_run` with each of `engines`.
pub fn check_engines(
    name: &str,
    engines: &[Engine],
    solver: &Solver,
    cubes: &[CubieCube],
    want: &[usize],
) {
    for &engine in engines {
        check_run(name, engine, solver, cubes, want);
    }
}

/// A stopped pool returns with its cubes unsolved.
pub fn check_stopped_searches_return(solver: &Solver) {
    // (Random cubes: hours of work on an h0.)
    let mut rng = Rng(9);
    let cubes: Vec<CubieCube> = (0..8).map(|_| CubieCube::random(&mut rng)).collect();
    let get = |i: usize| cubes.get(i).copied();
    for max_active in [1, usize::MAX] {
        let stop = AtomicBool::new(false);
        let pool = share::Pool::new(&get, max_active, 3);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| pool.run(solver, 6, &stop, |_, _, _, _| {}));
            }
            std::thread::sleep(Duration::from_millis(200));
            stop.store(true, Relaxed);
        });
    }
}

// Lists of all solutions

/// Every kind of engine that lists solutions.
pub const LIST_ENGINES: [Engine; 7] = [
    Engine::Recursive,
    Engine::Share(1, 1, 1),
    Engine::Share(1, 6, usize::MAX),
    Engine::Share(2, 3, 1),
    Engine::Share(3, 5, usize::MAX),
    Engine::Share(8, 4, 1),
    Engine::Share(16, 8, 2),
];

/// The lists of `cubes`, in their order.
pub fn lists(
    engine: Engine,
    solver: &Solver,
    cubes: &[CubieCube],
    options: &Options,
) -> Vec<Solutions> {
    lists_of(
        engine,
        solver,
        cubes.len(),
        &|i| cubes.get(i).copied(),
        options,
    )
}

/// The lists of the `n` cubes that `get` gives.
pub fn lists_of(
    engine: Engine,
    solver: &Solver,
    n: usize,
    get: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
    options: &Options,
) -> Vec<Solutions> {
    match engine {
        Engine::Recursive => (0..n)
            .map(|i| solver.all_solutions(&get(i).unwrap(), options).0)
            .collect(),
        Engine::Stream(..) => panic!("the stream makes no lists"),
        Engine::Share(threads, lanes, max_active) => {
            let reports = Reports::new(n);
            let done = |i: usize, list, _, _| reports.add(i, list);
            share::all_solutions(solver, get, threads, lanes, max_active, options, &done).unwrap();
            reports.into_vec()
        }
    }
}

/// Check the lists of all solutions of at most `max_length` moves against
/// `truth`: those of each cube, by length, then by the moves.
pub fn check_full_lists(
    engines: &[Engine],
    solver: &Solver,
    cubes: &[CubieCube],
    max_length: u8,
    truth: &[Vec<Vec<u8>>],
) {
    assert_eq!(cubes.len(), truth.len());
    let metric = solver.metric();
    for &engine in engines {
        let lists = lists(engine, solver, cubes, &Options::max_length(max_length));
        for ((cube, list), want) in cubes.iter().zip(&lists).zip(truth) {
            let what = format!("{metric}, {engine:?}, {cube:?}, up to {max_length}");
            assert_eq!(&list.solutions, want, "{what}");
            let optimal = want.first().map(|first| metric.length(first));
            assert_eq!(list.optimal.map(usize::from), optimal, "{what}");
            assert!(!list.truncated && list.stopped.is_none(), "{what}");
            assert_eq!(list.max_length, max_length, "{what}");
            assert_eq!(list.complete_length, max_length, "{what}");
        }
    }
}

/// Check the lists of `metric` against `all_solutions` (of a cube, of at most
/// so many moves, as in `check_full_lists`): up to each of `max_lengths`, also
/// without the symmetric-start filter, and up to each of `plus` above the
/// optimum.
pub fn check_lists(
    metric: Metric,
    cubes: &[CubieCube],
    max_lengths: &[u8],
    plus: &[u8],
    all_solutions: impl Fn(&CubieCube, usize) -> Vec<Vec<u8>>,
) {
    let solver = solver_on_own_tables(metric);
    let plain = unfiltered(solver_on_own_tables(metric));
    for &max_length in max_lengths {
        let truth: Vec<_> = (cubes.iter())
            .map(|cube| all_solutions(cube, max_length.into()))
            .collect();
        for solver in [&solver, &plain] {
            check_full_lists(&FEW_ENGINES, solver, cubes, max_length, &truth);
        }
        for &plus in plus {
            for engine in FEW_ENGINES {
                let lists = lists(engine, &solver, cubes, &Options::plus(plus));
                for ((cube, list), all) in cubes.iter().zip(&lists).zip(&truth) {
                    let Some(first) = all.first() else { continue };
                    let limit = metric.length(first) + usize::from(plus);
                    if limit > usize::from(max_length) {
                        continue;
                    }
                    let within = |moves: &&Vec<u8>| metric.length(moves) <= limit;
                    let want: Vec<&Vec<u8>> = all.iter().filter(within).collect();
                    let got: Vec<&Vec<u8>> = list.solutions.iter().collect();
                    assert_eq!(got, want, "{metric}, {engine:?}, {cube:?}, plus {plus}");
                }
            }
        }
    }
}

/// Lists that are cut short say so, and hold every shorter solution: by a
/// number of solutions, by the clock and by the cancel flag. (`cubes`: of
/// more than 20 solutions of at most `max_length` moves.)
pub fn check_lists_can_be_stopped(solver: &Solver, cubes: &[CubieCube], max_length: u8) {
    let metric = solver.metric();
    let all = Options::max_length(max_length);
    let full = lists(Engine::Recursive, solver, cubes, &all);
    let counts: Vec<usize> = full.iter().map(|list| list.solutions.len()).collect();
    assert!(counts.iter().all(|&count| count > 20), "{counts:?}");
    for engine in FEW_ENGINES {
        let cut = lists(engine, solver, cubes, &all.with_max_solutions(10));
        for (list, full) in cut.iter().zip(&full) {
            assert!(list.truncated, "{engine:?}");
            assert_eq!(list.solutions.len(), 10, "{engine:?}");
            let complete = usize::from(list.complete_length);
            let short = |list: &Solutions| -> Vec<Vec<u8>> {
                let within = |moves: &&Vec<u8>| metric.length(moves) <= complete;
                list.solutions.iter().filter(within).cloned().collect()
            };
            assert_eq!(short(list), short(full), "{engine:?}: up to {complete}");
            let known = |moves| full.solutions.contains(moves);
            assert!(list.solutions.iter().all(known), "{engine:?}");
        }
    }
    let far = [3, 4].map(|seed| CubieCube::random(&mut Rng(seed)));
    let timed = Options::plus(0).with_time_limit(Duration::from_millis(100));
    for engine in FEW_ENGINES {
        for list in lists(engine, solver, &far, &timed) {
            assert_eq!(list.stopped, Some(Stopped::Time), "{engine:?}");
        }
    }
    for wait in [0, 20, 100] {
        let cancel = AtomicBool::new(wait == 0);
        let options = Options::plus(0).with_cancel(&cancel);
        let reported = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(wait));
                cancel.store(true, Relaxed);
            });
            let get = |i: usize| far.get(i).copied();
            let done = |i: usize, list: Solutions, _, _| {
                assert_eq!(list.stopped, Some(Stopped::Cancelled));
                reported.lock().unwrap().push(i);
            };
            share::all_solutions(solver, &get, 3, 4, 2, &options, &done).unwrap();
        });
        let mut reported = reported.into_inner().unwrap();
        reported.sort_unstable();
        // (Every cube that was started, once.)
        assert!(
            reported == [0, 1] || (wait < 100 && reported.len() < 2),
            "after {wait} ms: {reported:?}"
        );
    }
}
