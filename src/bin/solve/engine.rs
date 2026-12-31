//! What finds the solutions: the search with the face turns, the one with
//! generators, or the table of a small group.

use crate::listing::Listing;
use crate::Args;
use anyhow::Context as _;
use egg_solver::cli;
use egg_solver::cli::progress::step;
use egg_solver::cubie::{format_moves, CubieCube};
use egg_solver::generators::positions::Positions;
use egg_solver::generators::search::Search;
use egg_solver::generators::set::{GeneratorSet, MoveIndex};
use egg_solver::generators::table::Table;
use egg_solver::lanes::share::{all_solutions, Pool};
use egg_solver::metric::Metric;
use egg_solver::progress::Watch;
use egg_solver::solutions::{Options, Solutions};
use egg_solver::solver::{Solver, Stats};
use egg_solver::tables::file::TuneMode;
use egg_solver::tables::Cocsep;
use std::sync::atomic::Ordering;
use std::time::Instant;

/// `share::solve_all` with `Pool::run_pinned`: each worker's state and stack
/// frames at fixed offsets within a page, which the speed of -c 1 depends on.
fn solve_all_pinned(
    solver: &Solver,
    cubes: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
    run: Run,
    done: &(dyn Fn(usize, Option<Vec<u8>>, Stats, f64) + Sync),
) -> anyhow::Result<()> {
    let Run { threads, lanes, .. } = run;
    let Watch { stop, progress } = run.watch;
    let pool = Pool::new(cubes, run.max_active, threads).with_progress(progress);
    std::thread::scope(|scope| {
        let mut spawned = Vec::with_capacity(threads.max(1));
        let mut result = Ok(());
        for _ in 0..threads.max(1) {
            let thread = std::thread::Builder::new()
                .spawn_scoped(scope, || pool.run_pinned(solver, lanes, stop, done));
            match thread {
                Ok(thread) => spawned.push(thread),
                Err(error) => {
                    stop.store(true, Ordering::Relaxed);
                    result = Err(anyhow::Error::from(error).context("cannot start a thread"));
                    break;
                }
            }
        }
        let mut all_ok = true;
        for thread in spawned {
            if thread.join().is_err() {
                stop.store(true, Ordering::Relaxed);
                all_ok = false;
            }
        }
        result?;
        anyhow::ensure!(all_ok, "a thread panicked");
        Ok(())
    })
}

/// A solution as it is printed.
#[derive(Default, serde::Serialize)]
pub struct Solution {
    pub moves: String,
    /// The face turns that the moves are, if those are generators or slices.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turns: Option<String>,
    /// In the metric of the search.
    pub length: usize,
    /// Whether it solves the cube (always, unless a bug).
    #[serde(skip)]
    pub ok: bool,
}

/// How many threads and lanes solve, how many cubes at a time, and who watches.
#[derive(Clone, Copy)]
pub struct Run<'a> {
    pub threads: usize,
    pub lanes: usize,
    pub max_active: usize,
    pub watch: Watch<'a>,
}

impl Run<'_> {
    /// `options`, watched.
    fn listing<'a>(&'a self, options: &Options<'a>) -> Options<'a> {
        Options {
            cancel: Some(self.watch.stop),
            progress: self.watch.progress,
            ..*options
        }
    }
}

/// What finds the solutions: with the face turns, or with generators.
pub trait Engine {
    /// Solve `cubes`, and tell `done` of each (its index, the solution if
    /// there is one, the work, and the seconds from its start) once it is.
    fn solve(
        &self,
        cubes: &[CubieCube],
        run: Run,
        done: &(dyn Fn(usize, Option<Solution>, Stats, f64) + Sync),
    ) -> anyhow::Result<()>;

    /// `solve` for all solutions within the limits of `options`.
    fn list(
        &self,
        cubes: &[CubieCube],
        run: Run,
        options: &Options,
        done: &(dyn Fn(usize, Listing, Stats, f64) + Sync),
    ) -> anyhow::Result<()>;
}

/// Whether `turns` solve `cube` (false without a cube).
fn solves(cube: Option<&CubieCube>, turns: &[u8]) -> bool {
    cube.and_then(|cube| cube.apply_moves(turns)) == Some(CubieCube::SOLVED)
}

/// The search with the face turns.
struct FaceTurns<'a>(Solver<'a>);

impl FaceTurns<'_> {
    fn solution(&self, cube: Option<&CubieCube>, moves: &[u8]) -> Solution {
        let metric = self.0.metric();
        Solution {
            moves: metric.text(moves),
            turns: (metric == Metric::Stm).then(|| format_moves(moves)),
            length: metric.length(moves),
            ok: solves(cube, moves),
        }
    }
}

impl Engine for FaceTurns<'_> {
    fn solve(
        &self,
        cubes: &[CubieCube],
        run: Run,
        done: &(dyn Fn(usize, Option<Solution>, Stats, f64) + Sync),
    ) -> anyhow::Result<()> {
        let get = |i: usize| cubes.get(i).copied();
        let done = |i: usize, solution: Option<Vec<u8>>, stats: Stats, seconds: f64| {
            let solution = solution.map(|moves| self.solution(cubes.get(i), &moves));
            done(i, solution, stats, seconds);
        };
        solve_all_pinned(&self.0, &get, run, &done)
    }

    fn list(
        &self,
        cubes: &[CubieCube],
        run: Run,
        options: &Options,
        done: &(dyn Fn(usize, Listing, Stats, f64) + Sync),
    ) -> anyhow::Result<()> {
        let get = |i: usize| cubes.get(i).copied();
        let done = |i: usize, list: Solutions, stats: Stats, seconds: f64| {
            let list = Listing::new(&list, self.0.metric(), |moves| {
                self.solution(cubes.get(i), moves)
            });
            done(i, list, stats, seconds);
        };
        let options = run.listing(options);
        let Run { threads, lanes, .. } = run;
        all_solutions(
            &self.0,
            &get,
            threads,
            lanes,
            run.max_active,
            &options,
            &done,
        )
        .context("a thread panicked")
    }
}

/// The solution `moves` of generators of `set`, as it is printed.
fn generated(set: &GeneratorSet, cube: Option<&CubieCube>, moves: &[MoveIndex]) -> Solution {
    let turns = set.face_turns(moves);
    Solution {
        moves: set.write(moves),
        turns: Some(format_moves(&turns)),
        length: moves.len(),
        ok: solves(cube, &turns),
    }
}

/// The search with generators.
struct GeneratorSearch<'a>(&'a Table);

impl Engine for GeneratorSearch<'_> {
    fn solve(
        &self,
        cubes: &[CubieCube],
        run: Run,
        done: &(dyn Fn(usize, Option<Solution>, Stats, f64) + Sync),
    ) -> anyhow::Result<()> {
        let get = |i: usize| cubes.get(i).copied();
        let done = |i: usize, solution: Option<Vec<MoveIndex>>, stats: Stats, seconds: f64| {
            let solution = solution.map(|moves| generated(self.0.set(), cubes.get(i), &moves));
            done(i, solution, stats, seconds);
        };
        let search = Search::new(self.0).watched(run.watch);
        search.solve(&get, run.threads, run.lanes, run.max_active, &done)?;
        Ok(())
    }

    fn list(
        &self,
        cubes: &[CubieCube],
        run: Run,
        options: &Options,
        done: &(dyn Fn(usize, Listing, Stats, f64) + Sync),
    ) -> anyhow::Result<()> {
        let set = self.0.set();
        let get = |i: usize| cubes.get(i).copied();
        let done = |i: usize, list: Solutions<MoveIndex>, stats: Stats, seconds: f64| {
            let printed = |moves: &[MoveIndex]| generated(set, cubes.get(i), moves);
            done(
                i,
                Listing::new(&list, set.metric(), printed),
                stats,
                seconds,
            );
        };
        let options = run.listing(options);
        let Run { threads, lanes, .. } = run;
        Search::new(self.0).solve_all(&get, threads, lanes, run.max_active, &options, &done)?;
        Ok(())
    }
}

/// Generators of a small group: a table of all its positions.
struct SmallGroup<'a> {
    set: &'a GeneratorSet,
    positions: Positions<'a>,
}

impl Engine for SmallGroup<'_> {
    fn solve(
        &self,
        cubes: &[CubieCube],
        _run: Run,
        done: &(dyn Fn(usize, Option<Solution>, Stats, f64) + Sync),
    ) -> anyhow::Result<()> {
        for (i, cube) in cubes.iter().enumerate() {
            let start = Instant::now();
            let solution = self.positions.solve(cube);
            let seconds = start.elapsed().as_secs_f64();
            let solution = solution.map(|moves| generated(self.set, Some(cube), &moves));
            done(i, solution, Stats::default(), seconds);
        }
        Ok(())
    }

    fn list(
        &self,
        cubes: &[CubieCube],
        run: Run,
        options: &Options,
        done: &(dyn Fn(usize, Listing, Stats, f64) + Sync),
    ) -> anyhow::Result<()> {
        let options = &run.listing(options);
        for (i, cube) in cubes.iter().enumerate() {
            if options.cancelled() {
                break;
            }
            let start = Instant::now();
            let list = self.positions.solve_all(cube, options);
            let seconds = start.elapsed().as_secs_f64();
            let printed = |moves: &[MoveIndex]| generated(self.set, Some(cube), moves);
            let list = Listing::new(&list, self.set.metric(), printed);
            done(i, list, Stats::default(), seconds);
        }
        Ok(())
    }
}

/// Lanes per thread of a search with generators, unless asked otherwise.
const GENERATOR_LANES: usize = 8;

/// Call `then` with the engine for the generators `set` (none: the face turns)
/// and the table at `path` (none: for a small group), and its number of lanes
/// per thread. `mode`: how many cubes are solved at a time.
pub fn with_engine<T>(
    args: &Args,
    set: Option<&GeneratorSet>,
    path: Option<&str>,
    mode: TuneMode,
    then: impl FnOnce(&dyn Engine, usize) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let threads = args.threads;
    match (set, path) {
        (None, path) => {
            let path = path.context("no table")?;
            let metric = args.metric.metric;
            let corners = Cocsep::generate_metric(metric)?;
            // SAFETY: Mapped/shared CLI inputs are required to remain unchanged while loaded (README contract).
            let table = unsafe { args.load.open(path) }?;
            let lanes = cli::lanes(args.lanes, path, metric, threads, mode);
            let solver = cli::solver(&corners, &table, metric, path)?;
            then(&FaceTurns(solver), lanes)
        }
        (Some(set), Some(path)) => {
            // SAFETY: Mapped/shared CLI inputs are required to remain unchanged while loaded (README contract).
            let table = unsafe { args.load.open_generators(path, set) }?;
            let lanes = args.lanes.unwrap_or(GENERATOR_LANES);
            log::info!("{threads} threads, {lanes} lanes per thread");
            then(&GeneratorSearch(&table), lanes)
        }
        (Some(set), None) => {
            let shown = step("listing the positions".to_string());
            let positions = Positions::new(set).context("the group is too large")?;
            drop(shown);
            then(&SmallGroup { set, positions }, 1)
        }
    }
}
