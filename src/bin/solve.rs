//! Solve cubes optimally with the work-sharing lanes (`lanes::share`): a
//! scramble on the command line with all threads (`run_one`), those on stdin,
//! one per line (`run_batch`), or those typed at a prompt (`run_prompt`). Every
//! solution is verified. `solve --help` has the options and the output
//! (`OUTPUT_HELP`).
//!
//! The table is the file that `--table` names, or the best one for the metric
//! or the generators in the folder that it names (`tables` if none), where one
//! is made if there is none (`cli::tables`).
//!
//! `--all-optimal`, `--plus K` and `--max-length N` list every distinct
//! solution of each cube up to a length instead of one optimal solution
//! (`egg_solver::solutions`), at most `--max-solutions` of them. A list ends
//! early, with what was found, after `--time-limit` seconds per cube or on
//! Ctrl-C (exit status 130).
//!
//! `--generators LIST` solves with move sequences as the moves
//! (`egg_solver::generators`), on a table for them or, if they reach few
//! positions, without one.
//!
//! `solve --shm-load TABLE` loads a table into a shared memory segment that
//! later runs attach at once (`--shm`; `docs/reference/USER_GUIDE.md` "Shared
//! memory"), `solve --shm-remove TABLE` removes it.

// No intentional panics in shipped code (user request; asserts, which no
// lint covers, are checked by tests/no_runtime_panics.rs).
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented
    )
)]

use anyhow::Context as _;
use clap::{parser::ValueSource, CommandFactory as _, FromArgMatches as _, Parser};
use egg_solver::cli::tables::{self, Moves};
use egg_solver::cli::{self, BadInput, Common, LoadArgs, MetricArgs};
use egg_solver::cubie::{format_moves, parse_cube, CubeInputError, CubieCube};
use egg_solver::generators::positions::{Positions, MAX_ORDER};
use egg_solver::generators::search::{Search, MAX_LENGTH};
use egg_solver::generators::set::{GeneratorSet, MoveIndex};
use egg_solver::generators::table::Table;
use egg_solver::generators::word::Word;
use egg_solver::lanes::share::{all_solutions, Pool};
use egg_solver::metric::Metric;
use egg_solver::solutions::{Options, Solutions, Stopped, DEFAULT_MAX_SOLUTIONS};
use egg_solver::solver::{Solver, Stats};
use egg_solver::tables::file::TuneMode;
use egg_solver::tables::Cocsep;
use std::io::{BufRead, IsTerminal as _, Stdout, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

// `share::Worker::rounds`'s section starts on a page boundary, `SHARE_LINE`
// bytes before the library's 64-byte pad (a binary's module asm comes before
// the library's), so the round loop starts at page offset 0x310 whatever code
// or data is added before it (`.text` starts after the unwind tables, which
// grow with every function): its speed depends on that offset.
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
const SHARE_LINE: usize = 0x300;
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
core::arch::global_asm!(
    ".pushsection .text.hot_share,\"ax\",@progbits",
    ".p2align 12",
    ".skip {pad}, 0xcc",
    ".popsection",
    pad = const SHARE_LINE,
);

/// `share::solve_all` with `Pool::run_pinned`: each worker's state and stack
/// frames at fixed offsets within a page, which the speed of -c 1 depends on.
fn solve_all_pinned(
    solver: &Solver,
    cubes: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
    threads: usize,
    lanes: usize,
    max_active: usize,
    done: &(dyn Fn(usize, Option<Vec<u8>>, Stats, f64) + Sync),
) -> anyhow::Result<()> {
    let pool = Pool::new(cubes, max_active, threads);
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let mut spawned = Vec::with_capacity(threads.max(1));
        let mut result = Ok(());
        for _ in 0..threads.max(1) {
            let thread = std::thread::Builder::new()
                .spawn_scoped(scope, || pool.run_pinned(solver, lanes, &stop, done));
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
struct Solution {
    moves: String,
    /// The face turns that the moves are, if those are generators or slices.
    #[serde(skip_serializing_if = "Option::is_none")]
    turns: Option<String>,
    /// In the metric of the search.
    length: usize,
    /// Whether it solves the cube (always, unless a bug).
    #[serde(skip)]
    ok: bool,
}

/// How many threads and lanes solve, and how many cubes at a time.
#[derive(Clone, Copy)]
struct Run {
    threads: usize,
    lanes: usize,
    max_active: usize,
}

/// What finds the solutions: with the face turns, or with generators.
trait Engine {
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
        solve_all_pinned(&self.0, &get, run.threads, run.lanes, run.max_active, &done)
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
        let Run {
            threads,
            lanes,
            max_active,
        } = run;
        all_solutions(&self.0, &get, threads, lanes, max_active, options, &done)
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
        Search::new(self.0).solve(&get, run.threads, run.lanes, run.max_active, &done)?;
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
        let Run {
            threads,
            lanes,
            max_active,
        } = run;
        Search::new(self.0).solve_all(&get, threads, lanes, max_active, options, &done)?;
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
        _run: Run,
        options: &Options,
        done: &(dyn Fn(usize, Listing, Stats, f64) + Sync),
    ) -> anyhow::Result<()> {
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
fn with_engine<T>(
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
            let positions = Positions::new(set).context("the group is too large")?;
            then(&SmallGroup { set, positions }, 1)
        }
    }
}

/// Solve Rubik's cubes in the fewest moves.
///
/// SCRAMBLE is solved with all threads. Without one, scrambles are read from
/// stdin, one per line, or asked for on a terminal. The table that the search
/// needs is made at the first run, in the folder tables.
#[derive(Parser, Debug)]
#[command(
    name = "solve",
    version,
    after_help = EXAMPLES,
    after_long_help = format!("{EXAMPLES}\n\n{OUTPUT_HELP}"),
    // (--all-optimal, --plus, --max-length: any of them asks for a list.)
    group = clap::ArgGroup::new("listing").multiple(true),
)]
struct Args {
    /// The cube to solve: moves such as "R U2 F'", or its 54 stickers.
    ///
    /// Moves are those of faces (`R`), wide moves (`r` or `Rw`) and slices
    /// (`M`, `E`, `S`), each alone or with `2` or `'`. The stickers are those
    /// of the faces U, R, F, D, L and B, in any six symbols. If the first
    /// word is neither, it is the table (as with --table).
    #[arg(value_name = "SCRAMBLE")]
    words: Vec<String>,
    /// The table to solve with: a file made by `gen`, or a folder to look for
    /// one in, or make one [default: the folder tables].
    ///
    /// In a folder, that is the largest table of the metric or the generators
    /// that there is memory for. If there is none, one of about 0.5 GiB is
    /// made there, in seconds. `gen 7` makes a larger one, for faster solves.
    #[arg(
        long = "table",
        id = "table_flag",
        value_name = "FILE|FOLDER",
        env = egg_solver::env::name("EGG_SOLVER_TABLE")
    )]
    table: Option<String>,
    /// Threads.
    #[arg(
        short,
        long,
        env = egg_solver::env::name("EGG_SOLVER_THREADS"),
        default_value_t = egg_solver::thread_count(),
        value_parser = cli::positive(),
    )]
    threads: usize,
    /// Print JSON lines: one object per cube, then the total (for one
    /// SCRAMBLE: one object).
    #[arg(long)]
    json: bool,
    /// Cubes of stdin in progress at once: 0 all of them (the most cubes per
    /// second), 1 one at a time with all threads (the least time per cube).
    #[arg(short, long, default_value_t = 0, help_heading = SPEED)]
    concurrency: usize,
    /// Solve only the first COUNT scrambles of stdin.
    #[arg(short = 'n', long, help_heading = SPEED)]
    count: Option<usize>,
    /// Interleaved lanes per thread [default: what `bench tune` found for the
    /// table, else 24, or 16 with `--metric cw` and 8 with `--generators`].
    #[arg(short, long, value_parser = cli::positive(), help_heading = SPEED)]
    lanes: Option<usize>,
    /// Read exactly one scramble from stdin, and print it as SCRAMBLE is.
    #[arg(long, conflicts_with_all = ["concurrency", "count"], help_heading = SPEED)]
    fast: bool,
    /// For one scramble: a cube solved before it, to warm up threads, caches
    /// and TLBs. (The time printed is without it, and without the loading of
    /// the table.)
    #[arg(long, value_name = "SCRAMBLE", help_heading = SPEED)]
    warmup: Option<String>,
    /// List every distinct optimal solution of each cube, not just one (the
    /// same as --plus 0).
    #[arg(long, group = "listing", conflicts_with = "plus", help_heading = LISTS)]
    all_optimal: bool,
    /// List every distinct solution of at most K moves more than an optimal
    /// one (0: the optimal ones).
    #[arg(long, value_name = "K", group = "listing", help_heading = LISTS)]
    plus: Option<u8>,
    /// List every distinct solution of at most N moves.
    ///
    /// With --plus K: of at most K above optimal and at most N. N is at most
    /// 20 (with --metric qtm: 26, with cw: 60; with --generators: 250).
    #[arg(long, value_name = "N", group = "listing", help_heading = LISTS)]
    max_length: Option<u8>,
    /// List at most M solutions per cube. If a cube has more, its search
    /// stops and its list is marked truncated.
    #[arg(
        long,
        value_name = "M",
        requires = "listing",
        default_value_t = DEFAULT_MAX_SOLUTIONS,
        value_parser = cli::positive(),
        help_heading = LISTS
    )]
    max_solutions: usize,
    /// Stop a cube's search after SECONDS, and list what was found until then,
    /// marked as stopped. (So does Ctrl-C, with exit status 130.)
    #[arg(
        long,
        value_name = "SECONDS",
        requires = "listing",
        value_parser = parse_time_limit,
        help_heading = LISTS
    )]
    time_limit: Option<std::time::Duration>,
    #[command(flatten)]
    metric: MetricArgs,
    /// Solve with moves of your own instead of the face turns: sequences
    /// separated by commas, such as "U L, F R B" or "r, U, M".
    ///
    /// With `--metric qtm` a move is one of these generators or its inverse,
    /// with `htm` a generator repeated any number of times, in either
    /// direction, and with `cw` (or `ctm`) a generator as it is written.
    /// Generators that reach at most 2 million positions need no table.
    #[arg(long, value_name = "LIST", display_order = 1)]
    generators: Option<String>,
    #[command(flatten)]
    load: LoadArgs,
    /// Load TABLE into its shared memory segment (as `--shm` does, if it is
    /// not there yet), print the segment and exit: later runs on TABLE
    /// attach it at once.
    #[arg(
        long,
        value_name = "TABLE",
        conflicts_with_all = ["fast", "shm_remove"],
        display_order = 95,
        help_heading = cli::LOADING
    )]
    shm_load: Option<String>,
    /// Remove TABLE's shared memory segment (as `ipcrm -M KEY`) and exit: its
    /// memory is freed once no process has it attached.
    #[arg(
        long,
        value_name = "TABLE",
        conflicts_with = "fast",
        display_order = 96,
        help_heading = cli::LOADING
    )]
    shm_remove: Option<String>,
    #[command(flatten)]
    common: Common,
}

const SPEED: &str = "Many cubes, and speed";
const LISTS: &str = "All solutions";

const EXAMPLES: &str = "\
Examples:
  solve \"R U R' U' F2\"                      one cube
  solve --metric qtm < scrambles.txt          a file of them, one per line
  solve --generators \"U L, F R B\"            with moves of your own; asks for cubes
  solve --all-optimal \"R L' F2\"              every optimal solution";

const OUTPUT_HELP: &str = "\
Output, one line per cube in completion order, then a summary:
  solved <index> <length> <nodes> <seconds> <solution>
  total <cubes> cubes wall <s> wall/cube <s> nodes/cube <n> threads <t> lanes <l> concurrency <c>
<seconds> is the cube's time from its start to its solution (with -c 1, its
latency). Every solution is verified: a wrong one is reported as BAD <index>
and makes the exit status 1. With --metric qtm, atm, stm or cw, <length> is of
that metric, each solution is followed by it as (<length>q), (<length>a),
(<length>s) or (<length>c), and the summary ends with metric qtm, atm, stm or
cw. With --json, the same as JSON lines (\"length\" in the metric):
  {\"type\":\"solved\",\"index\":..,\"moves\":..,\"length\":..,\"metric\":\"htm\",\"nodes\":..,\"lookups\":..,\"seconds\":..,\"ok\":true}
  {\"type\":\"total\",\"cubes\":..,\"wall\":..,\"wall_per_cube\":..,\"nodes_per_cube\":..,\"threads\":..,\"lanes\":..,\"concurrency\":..,\"metric\":\"htm\"}

For one SCRAMBLE, and with --fast:
  table    <path>
  threads  <t> (all on this one cube)
  scramble <moves>
  solution <moves>
  length   <n> moves (optimal, verified)
  time     <ms> ms   (<n> M nodes, <rate> M nodes/s)
(with --metric qtm: length <n>q, atm: <n>a, stm: <n>s, cw: <n>c; with --json one
object: table, threads, lanes, scramble, solution, length, metric, nodes,
lookups, seconds, ms, nodes_per_second).

With --all-optimal, --plus K or --max-length N, every distinct solution of
each cube up to that length (commuting moves in one order, U D not D U; no
sequence that only adds a loop to a shorter solution), by length:
  solutions <index> <count> <optimal> <max> <nodes> <seconds>
  solution <index> <length> <solution>
  total <cubes> cubes wall <s> ... (as above)
<count> solutions follow; <max> is the length limit (optimal + K, or N) and
<optimal> the optimal length (- if the cube has no solution of <max> moves).
A cube with more than --max-solutions M solutions gets, after its first line,
  truncated <index> <M> <complete>
and M solutions: all of at most <complete> moves, some of the longer ones.
A cube whose search was stopped by --time-limit or by Ctrl-C gets
  stopped <index> <time|cancelled> <complete>
and the solutions found until then: all of at most <complete> moves, maybe
some longer ones (<optimal> is - if none was found). After Ctrl-C the cubes
not started are left out and the exit status is 130; a second Ctrl-C ends
the program at once.
With --json: {\"type\":\"solutions\",\"index\":..,\"count\":..,\"optimal\":..,
\"max_length\":..,\"truncated\":false,\"stopped\":null,\"complete_length\":..,
\"metric\":\"htm\",\"by_length\":[{\"length\":..,\"count\":..}],
\"solutions\":[{\"moves\":..,\"length\":..}],\"nodes\":..,\"lookups\":..,\"seconds\":..,
\"ok\":true} (\"stopped\": null, \"time\" or \"cancelled\"). For one SCRAMBLE:
optimal, listed and (if so) truncated or stopped lines, then the solutions
under a line per length.

With --metric stm, turns of slices are written M, E and S, and the moves after
them as the cube is held then: M U for R L' B. JSON and the output for one
SCRAMBLE also have the face turns, as with --generators.

With --generators, solutions are written in the generators, a count and a
prime meaning repeats and the inverse: (U L)2' (F R B). JSON also has their
face turns (\"turns\", after \"moves\" or \"solution\") and, in the total or
the object of one SCRAMBLE, \"generators\". For one SCRAMBLE both are printed
too, and table none (null in JSON) if the generators need none. Face turns are written as if the
centres never moved: M as R L', whichever way the cube is held then.";

/// A line of `--json` output.
#[derive(serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Line {
    /// A solved cube (`index`: its line among the scrambles, from 0).
    Solved {
        index: usize,
        #[serde(flatten)]
        solution: Solution,
        metric: Metric,
        nodes: u64,
        lookups: u64,
        seconds: f64,
        /// Whether the solution solves the cube (always, unless a bug).
        ok: bool,
    },
    /// Every distinct solution of a cube up to a length (`--all-optimal`,
    /// `--plus`, `--max-length`).
    Solutions {
        index: usize,
        #[serde(flatten)]
        listing: Listing,
        nodes: u64,
        lookups: u64,
        seconds: f64,
        /// Whether every solution solves the cube (always, unless a bug).
        ok: bool,
    },
    /// The summary, after all cubes.
    Total {
        cubes: usize,
        wall: f64,
        wall_per_cube: f64,
        nodes_per_cube: f64,
        threads: usize,
        lanes: usize,
        concurrency: usize,
        metric: Metric,
        #[serde(skip_serializing_if = "Option::is_none")]
        generators: Option<String>,
    },
}

/// Print `value` as one line of JSON (stdout flushes at the newline).
fn print_json(value: &impl serde::Serialize) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

fn main() -> ExitCode {
    let matches = Args::command().get_matches();
    let mut args = Args::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    if args.common.print_completions::<Args>() {
        return ExitCode::SUCCESS;
    }
    args.common.start();
    let table_named = matches.value_source("table_flag") == Some(ValueSource::CommandLine);
    let result = args
        .table_and_scramble(table_named)
        .and_then(|(table, scramble)| {
            args.table = table.or(args.table.take());
            run(&args, scramble)
        });
    cli::exit_status("solve", result)
}

/// What `args` ask for, with the scramble on the command line if there is one.
fn run(args: &Args, scramble: Option<String>) -> anyhow::Result<ExitCode> {
    let faces = Moves::Faces(args.metric.metric);
    if let Some(table) = &args.shm_load {
        // SAFETY: Mapped/shared CLI inputs are required to remain unchanged while loaded (README contract).
        return unsafe {
            args.load
                .shm_load(&tables::existing(table, faces, args.load)?)
        };
    }
    if let Some(table) = &args.shm_remove {
        // SAFETY: the table segment follows the documented storage contract.
        return unsafe {
            args.load
                .shm_remove(&tables::existing(table, faces, args.load)?)
        };
    }
    let listing = args.listing();
    let listing = listing.as_ref();
    if let Some(scramble) = scramble {
        return run_one(args, &scramble, listing);
    }
    let is_terminal = std::io::stdin().is_terminal();
    if args.fast && !is_terminal {
        return run_one(args, &only_line()?, listing);
    }
    if args.warmup.is_some() {
        return Err(BadInput("--warmup is for one SCRAMBLE, or --fast".into()).into());
    }
    if is_terminal {
        run_prompt(args, listing)
    } else {
        run_batch(args, listing)
    }
}

/// The cubes of the scrambles on stdin, one per line (blank lines skipped),
/// each read by `read`: at least one, at most `count`.
fn read_scrambles(
    count: usize,
    read: impl Fn(&str) -> Result<CubieCube, String>,
) -> anyhow::Result<Vec<CubieCube>> {
    let mut cubes = Vec::new();
    for (n, line) in std::io::stdin().lock().lines().enumerate() {
        let line = line.context("cannot read stdin")?;
        if line.trim().is_empty() {
            continue;
        }
        if cubes.len() >= count {
            break;
        }
        let cube = read(&line).map_err(|message| BadInput(format!("line {}: {message}", n + 1)))?;
        cubes.push(cube);
    }
    if cubes.is_empty() {
        return Err(BadInput("no scrambles on stdin".into()).into());
    }
    Ok(cubes)
}

/// The output of a batch: each cube's lines as it is done, and what the
/// summary needs.
struct BatchOutput {
    json: bool,
    stdout: Mutex<Stdout>,
    cubes: AtomicUsize,
    nodes: AtomicU64,
    /// Whether a solution was wrong or missing.
    bad: AtomicBool,
}

impl BatchOutput {
    /// Print the result of cube `i`: `line` with `--json`, else what `text`
    /// writes, after a `BAD` line if the result is not `ok`.
    fn cube(
        &self,
        i: usize,
        ok: bool,
        nodes: u64,
        line: impl FnOnce() -> Line,
        text: impl FnOnce(&mut Stdout) -> std::io::Result<()>,
    ) {
        self.cubes.fetch_add(1, Ordering::Relaxed);
        self.nodes.fetch_add(nodes, Ordering::Relaxed);
        if !ok {
            self.bad.store(true, Ordering::Relaxed);
        }
        // (A cube's lines together.)
        let mut out = self.stdout.lock().unwrap_or_else(PoisonError::into_inner);
        if self.json {
            let _ = serde_json::to_writer(&mut *out, &line());
            let _ = writeln!(out);
        } else {
            if !ok {
                let _ = writeln!(out, "BAD {i}");
            }
            let _ = text(&mut out);
        }
        let _ = out.flush();
    }
}

/// Solve the scrambles on stdin, or with `listing` list every solution of
/// each within those limits.
fn run_batch(args: &Args, listing: Option<&Options>) -> anyhow::Result<ExitCode> {
    let metric = args.metric.metric;
    let set = args.generators()?;
    let set = set.as_ref();
    let god = god(metric, set);
    check_listing(args, set, listing)?;
    let cubes = read_scrambles(args.count.unwrap_or(usize::MAX), |line| {
        args.read_cube(line, set)
    })?;
    let path = args.table(set)?;
    let path = path.as_deref();
    if listing.is_some() {
        catch_interrupt();
    }
    let concurrency = args.concurrency;
    let mode = TuneMode::of_concurrency(concurrency);
    let max_active = if concurrency == 0 {
        usize::MAX
    } else {
        concurrency
    };
    let output = BatchOutput {
        json: args.json,
        stdout: Mutex::new(std::io::stdout()),
        cubes: AtomicUsize::new(0),
        nodes: AtomicU64::new(0),
        bad: AtomicBool::new(false),
    };
    let (wall, lanes) = with_engine(args, set, path, mode, |engine, lanes| {
        log::info!(
            "{} cubes, at most {concurrency} at once (0: all), {metric}{}",
            cubes.len(),
            listing.map_or_else(String::new, |options| format!(", {options:?}"))
        );
        let run = Run {
            threads: args.threads,
            lanes,
            max_active,
        };
        let start = Instant::now();
        if let Some(options) = listing {
            let done = |index: usize, listing: Listing, stats: Stats, seconds: f64| {
                let ok = listing.ok(god);
                let mut text = Vec::new();
                if !args.json {
                    let _ = listing.write(&mut text, index, stats, seconds, options);
                }
                let line = || Line::Solutions {
                    index,
                    listing,
                    nodes: stats.nodes,
                    lookups: stats.lookups,
                    seconds,
                    ok,
                };
                output.cube(index, ok, stats.nodes, line, |out| out.write_all(&text));
            };
            engine.list(&cubes, run, options, &done)?;
        } else {
            let done = |index: usize, solution: Option<Solution>, stats: Stats, seconds: f64| {
                // (No solution, or one that does not solve the cube: BAD.)
                let solution = solution.unwrap_or_default();
                let ok = solution.ok;
                let text = format!(
                    "solved {index} {} {} {seconds:.6} {}{}",
                    solution.length,
                    stats.nodes,
                    solution.moves,
                    length_mark(metric, solution.length)
                );
                let line = || Line::Solved {
                    index,
                    solution,
                    metric,
                    nodes: stats.nodes,
                    lookups: stats.lookups,
                    seconds,
                    ok,
                };
                output.cube(index, ok, stats.nodes, line, |out| writeln!(out, "{text}"));
            };
            engine.solve(&cubes, run, &done)?;
        }
        Ok((start.elapsed().as_secs_f64(), lanes))
    })?;
    let reported = output.cubes.into_inner();
    // (After Ctrl-C the cubes not started are not reported: the total is
    // of those that were.)
    let n = if INTERRUPTED.load(Ordering::SeqCst) {
        reported
    } else {
        cubes.len()
    };
    anyhow::ensure!(reported == n, "{reported} of {n} cubes reported");
    print_total(args, set, lanes, n, output.nodes.into_inner(), wall)?;
    Ok(final_status(output.bad.into_inner()))
}

/// Print the summary of a batch: `cubes` done with `nodes` in `wall` seconds.
#[expect(clippy::cast_precision_loss, reason = "statistics")]
fn print_total(
    args: &Args,
    set: Option<&GeneratorSet>,
    lanes: usize,
    cubes: usize,
    nodes: u64,
    wall: f64,
) -> anyhow::Result<()> {
    let (threads, concurrency, metric) = (args.threads, args.concurrency, args.metric.metric);
    let wall_per_cube = wall / cubes.max(1) as f64;
    let nodes_per_cube = nodes as f64 / cubes.max(1) as f64;
    if args.json {
        return print_json(&Line::Total {
            cubes,
            wall,
            wall_per_cube,
            nodes_per_cube,
            threads,
            lanes,
            concurrency,
            metric,
            generators: set.map(GeneratorSet::text),
        });
    }
    let metric_note = match metric {
        Metric::Htm => String::new(),
        _ => format!(" metric {metric}"),
    };
    println!(
        "total {cubes} cubes wall {wall:.6} wall/cube {wall_per_cube:.6} nodes/cube {nodes_per_cube:.0} threads {threads} lanes {lanes} concurrency {concurrency}{metric_note}"
    );
    Ok(())
}

/// The one scramble on stdin (blank lines skipped).
fn only_line() -> anyhow::Result<String> {
    let mut scramble = None;
    for line in std::io::stdin().lock().lines() {
        let line = line.context("cannot read stdin")?;
        if line.trim().is_empty() {
            continue;
        }
        if scramble.is_some() {
            let message = "--fast is for exactly one scramble: leave it out for more";
            return Err(BadInput(message.into()).into());
        }
        scramble = Some(line);
    }
    scramble.ok_or_else(|| BadInput("no scramble on stdin".into()).into())
}

/// A length with its unit: `18 moves` in HTM, `22q` in QTM, `14a` in ATM,
/// `16s` in STM, `27c` in CW.
fn length_text(metric: Metric, length: usize) -> String {
    match metric {
        Metric::Htm => format!("{length} moves"),
        _ => format!("{length}{}", metric.suffix()),
    }
}

/// What follows a solution in the text output: nothing in HTM, else its
/// length marked with the metric (` (22q)`).
fn length_mark(metric: Metric, length: usize) -> String {
    match metric {
        Metric::Htm => String::new(),
        _ => format!(" ({})", length_text(metric, length)),
    }
}

/// What was found for one cube.
enum Found {
    Solution(Solution),
    List(Listing),
}

/// `Found` in the JSON object of one cube.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum FoundReport {
    Solution {
        solution: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        turns: Option<String>,
        /// In the metric of the search.
        length: usize,
        metric: Metric,
    },
    List(Listing),
}

impl Found {
    /// Fails unless every solution solves the cube.
    fn check(&self) -> anyhow::Result<()> {
        match self {
            Found::Solution(solution) => anyhow::ensure!(
                solution.ok,
                "BAD: {} does not solve the scramble",
                solution.moves
            ),
            Found::List(list) => anyhow::ensure!(
                list.solutions.iter().all(|solution| solution.ok),
                "BAD: a listed solution does not solve the scramble"
            ),
        }
        Ok(())
    }

    fn report(self, metric: Metric) -> FoundReport {
        match self {
            Found::Solution(solution) => FoundReport::Solution {
                solution: solution.moves,
                turns: solution.turns,
                length: solution.length,
                metric,
            },
            Found::List(list) => FoundReport::List(list),
        }
    }

    /// Print the text lines (`OUTPUT_HELP`).
    fn print(&self, metric: Metric, max_solutions: usize) {
        match self {
            Found::Solution(solution) => {
                println!("solution {}", solution.moves);
                if let Some(turns) = &solution.turns {
                    println!("turns    {turns}");
                }
                let length = length_text(metric, solution.length);
                let note = match (metric, &solution.turns) {
                    (Metric::Htm, _) => String::new(),
                    (Metric::Cw, Some(_)) => "clockwise-turn metric; ".to_string(),
                    _ => format!("{}; ", metric.long_name()),
                };
                println!("length   {length} ({note}optimal, verified)");
            }
            Found::List(list) => list.print(max_solutions),
        }
    }
}

/// The JSON object of one cube.
#[derive(serde::Serialize)]
struct OneReport<'a> {
    /// (None: for a small group of generators.)
    table: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generators: Option<String>,
    threads: usize,
    lanes: usize,
    scramble: &'a str,
    #[serde(flatten)]
    found: FoundReport,
    nodes: u64,
    lookups: u64,
    seconds: f64,
    ms: f64,
    nodes_per_second: f64,
}

/// Cubes solved one at a time, with all threads on each.
struct OneCube<'a> {
    args: &'a Args,
    set: Option<&'a GeneratorSet>,
    table: Option<&'a str>,
    engine: &'a dyn Engine,
    lanes: usize,
    listing: Option<&'a Options<'a>>,
}

impl OneCube<'_> {
    /// Solve `cube`, of `scramble`, or with `listing` list every solution
    /// within those limits, and print that. Before it, `warmup` is solved.
    #[expect(clippy::cast_precision_loss, reason = "statistics")]
    fn run(
        &self,
        scramble: &str,
        cube: CubieCube,
        warmup: Option<CubieCube>,
    ) -> anyhow::Result<()> {
        let (args, threads) = (self.args, self.args.threads);
        let metric = args.metric.metric;
        let god = god(metric, self.set);
        let cubes: Vec<CubieCube> = warmup.into_iter().chain([cube]).collect();
        let last = cubes.len() - 1;
        // (`found`: None for a cube without a solution.)
        let result = Mutex::new(None);
        let keep = |i: usize, found: Option<Found>, stats: Stats, seconds: f64| {
            if i == last {
                *result.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some((found, stats, seconds));
            }
        };
        let run = Run {
            threads,
            lanes: self.lanes,
            max_active: 1,
        };
        if let Some(options) = self.listing {
            let done = |i: usize, list: Listing, stats: Stats, seconds: f64| {
                let found = (!list.unsolved(god)).then_some(Found::List(list));
                keep(i, found, stats, seconds);
            };
            log::info!("listing, {metric}, {options:?}");
            self.engine.list(&cubes, run, options, &done)?;
        } else {
            let done = |i: usize, solution: Option<Solution>, stats: Stats, seconds: f64| {
                keep(i, solution.map(Found::Solution), stats, seconds);
            };
            self.engine.solve(&cubes, run, &done)?;
        }
        let result = result.into_inner().unwrap_or_else(PoisonError::into_inner);
        let Some((found, stats, seconds)) = result else {
            // (Ctrl-C before the scramble's search began, e.g. in the warm-up.)
            anyhow::ensure!(INTERRUPTED.load(Ordering::SeqCst), "not solved");
            return Ok(());
        };
        let found = found.with_context(|| match god {
            Some(god) => {
                format!("no solution within {god} moves ({metric}): is the table damaged?")
            }
            None => format!(
                "no solution within {MAX_LENGTH} moves ({metric}), and searches go no further"
            ),
        })?;
        found.check()?;
        // Match the precision of the plain-text solve output.
        let seconds: f64 = format!("{seconds:.6}").parse()?;
        let ms = seconds * 1000.0;
        let nodes_per_second = if seconds > 0.0 {
            stats.nodes as f64 / seconds
        } else {
            0.0
        };
        if args.json {
            print_json(&OneReport {
                table: self.table,
                generators: self.set.map(GeneratorSet::text),
                threads,
                lanes: self.lanes,
                scramble,
                found: found.report(metric),
                nodes: stats.nodes,
                lookups: stats.lookups,
                seconds,
                ms,
                nodes_per_second,
            })?;
        } else {
            found.print(metric, args.max_solutions);
            println!(
                "time     {ms:.3} ms   ({:.1} M nodes, {:.0} M nodes/s)",
                stats.nodes as f64 / 1e6,
                nodes_per_second / 1e6
            );
        }
        Ok(())
    }
}

/// Solve `scramble` with all threads.
fn run_one(args: &Args, scramble: &str, listing: Option<&Options>) -> anyhow::Result<ExitCode> {
    let set = args.generators()?;
    let set = set.as_ref();
    check_listing(args, set, listing)?;
    let read = |text: &str| args.read_cube(text, set).map_err(BadInput);
    let warmup = args
        .warmup
        .as_deref()
        .filter(|text| !text.trim().is_empty());
    let warmup = warmup.map(read).transpose()?;
    let cube = read(scramble)?;
    let table = args.table(set)?;
    let table = table.as_deref();
    if listing.is_some() {
        catch_interrupt();
    }
    if !args.json {
        print_setting(args, set, table);
        println!("scramble {scramble}");
    }
    with_engine(args, set, table, TuneMode::OneCube, |engine, lanes| {
        let one = OneCube {
            args,
            set,
            table,
            engine,
            lanes,
            listing,
        };
        one.run(scramble, cube, warmup)
    })?;
    Ok(final_status(false))
}

/// Print what solves one cube.
fn print_setting(args: &Args, set: Option<&GeneratorSet>, table: Option<&str>) {
    println!("table    {}", table.unwrap_or("none"));
    if let Some(set) = set {
        println!("generators {}", set.text());
    }
    println!("threads  {} (all on this one cube)", args.threads);
}

/// Ask for scrambles on the terminal, and solve each with all threads.
fn run_prompt(args: &Args, listing: Option<&Options>) -> anyhow::Result<ExitCode> {
    let set = args.generators()?;
    let set = set.as_ref();
    check_listing(args, set, listing)?;
    let table = args.table(set)?;
    let table = table.as_deref();
    if !args.json {
        print_setting(args, set, table);
    }
    with_engine(args, set, table, TuneMode::OneCube, |engine, lanes| {
        let one = OneCube {
            args,
            set,
            table,
            engine,
            lanes,
            listing,
        };
        eprintln!("Type a scramble, such as R U2 F', and press Enter (Ctrl-D ends).");
        let mut lines = std::io::stdin().lines();
        let mut left = args.count.unwrap_or(usize::MAX);
        while left > 0 {
            eprint!("> ");
            let Some(line) = lines.next().transpose().context("cannot read stdin")? else {
                eprintln!();
                break;
            };
            if line.trim().is_empty() {
                continue;
            }
            match args.read_cube(&line, set) {
                Ok(cube) => {
                    // (Ctrl-C ends a list, but not the prompt after it.)
                    if listing.is_some() {
                        catch_interrupt();
                    }
                    one.run(line.trim(), cube, None)?;
                    release_interrupt();
                    if !args.json {
                        println!();
                    }
                    left -= 1;
                }
                Err(message) => eprintln!("{message}"),
            }
        }
        Ok(ExitCode::SUCCESS)
    })
}

impl Args {
    /// The set of `--generators`, unless there is none or it is that of the six
    /// faces.
    fn generators(&self) -> anyhow::Result<Option<GeneratorSet>> {
        match &self.generators {
            Some(text) => cli::generators(text, self.metric.metric),
            None => Ok(None),
        }
    }

    /// The cube of a scramble, to be solved with the generators `set` (none:
    /// the face turns).
    fn read_cube(&self, text: &str, set: Option<&GeneratorSet>) -> Result<CubieCube, String> {
        if self.generators.is_some() {
            cli::generators_cube(text, set)
        } else {
            cli::input_cube(text)
        }
    }

    /// The table and the scramble that the words of the command line are: a
    /// scramble, or a table and maybe a scramble after it (unless
    /// `table_named`, by --table).
    fn table_and_scramble(
        &self,
        table_named: bool,
    ) -> anyhow::Result<(Option<String>, Option<String>)> {
        let Some((first, rest)) = self.words.split_first() else {
            return Ok((None, None));
        };
        let all = self.words.join(" ");
        if table_named || self.is_scramble(&all) || self.is_scramble(first) {
            return Ok((None, Some(all)));
        }
        if !tables::is_folder(first) {
            std::fs::metadata(first).map_err(|error| {
                BadInput(format!("{first:?} is no scramble, and no table: {error}"))
            })?;
        }
        let scramble = (!rest.is_empty()).then(|| rest.join(" "));
        Ok((Some(first.clone()), scramble))
    }

    /// Whether `text` is meant as a scramble or stickers.
    fn is_scramble(&self, text: &str) -> bool {
        match parse_cube(text) {
            Ok(_) | Err(CubeInputError::Facelets(_)) => true,
            Err(_) => self.generators.is_some() && Word::parse(text).is_ok(),
        }
    }

    /// The table to solve with the generators `set` (none: the face turns),
    /// made first if there is none, or `None` if they need none.
    fn table(&self, set: Option<&GeneratorSet>) -> anyhow::Result<Option<String>> {
        let given = self.table.as_deref();
        let moves = match set {
            Some(set) if set.solvable().count() <= MAX_ORDER => {
                if let Some(path) = given {
                    log::info!("table {path}: not used, these generators need none");
                }
                return Ok(None);
            }
            Some(set) => Moves::Generators(set),
            None => Moves::Faces(self.metric.metric),
        };
        // SAFETY: Mapped/shared CLI inputs are required to remain unchanged while loaded (README contract).
        unsafe { tables::table(given, moves, self.load, self.threads) }.map(Some)
    }

    /// What to list, if all solutions up to a length are asked for
    /// (`--all-optimal`, `--plus`, `--max-length`): `None` for one optimal
    /// solution per cube.
    fn listing(&self) -> Option<Options<'static>> {
        if !self.all_optimal && self.plus.is_none() && self.max_length.is_none() {
            return None;
        }
        Some(Options {
            // (`--max-length` alone: any number of moves above optimal.)
            plus: self.plus.or(self.all_optimal.then_some(0)),
            max_length: self.max_length,
            max_solutions: self.max_solutions,
            time_limit: self.time_limit,
            // (Ctrl-C: `catch_interrupt`.)
            cancel: Some(&INTERRUPTED),
        })
    }
}

/// `--time-limit`: seconds, more than 0.
fn parse_time_limit(text: &str) -> Result<std::time::Duration, String> {
    let seconds = text.parse::<f64>().ok().filter(|&seconds| seconds > 0.0);
    seconds
        .and_then(|seconds| std::time::Duration::try_from_secs_f64(seconds).ok())
        .ok_or_else(|| "expected a number of seconds above 0, e.g. 60 or 0.5".to_string())
}

/// Set by Ctrl-C while a list is searched (`catch_interrupt`): the searches
/// stop and the lists so far are printed (`Options::cancel`).
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// The SIGINT handler of a list: the first Ctrl-C sets `INTERRUPTED`, a
/// second one ends the process at once. (Only an atomic and `_exit`: both
/// are safe in a signal handler.)
#[cfg(unix)]
extern "C" fn interrupt(_signal: libc::c_int) {
    if INTERRUPTED.swap(true, Ordering::SeqCst) {
        // SAFETY: `_exit` is async-signal-safe and does not return.
        unsafe { libc::_exit(130) };
    }
}

/// From now on Ctrl-C stops the list being searched instead of killing the
/// process (`interrupt`). Only lists do this: a solve for one solution
/// keeps the default handling. (Elsewhere than on Unix: nothing.)
fn catch_interrupt() {
    #[cfg(unix)]
    {
        let handler = interrupt as extern "C" fn(libc::c_int);
        // SAFETY: the handler is async-signal-safe (see `interrupt`).
        unsafe { libc::signal(libc::SIGINT, handler as libc::sighandler_t) };
    }
}

/// Undo `catch_interrupt`, and forget a Ctrl-C.
fn release_interrupt() {
    #[cfg(unix)]
    // SAFETY: the default handling.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_DFL);
    }
    INTERRUPTED.store(false, Ordering::SeqCst);
}

/// The exit status after the output: 130 if Ctrl-C ended a list (as a process
/// killed by SIGINT reports), else 1 if a solution was wrong, else 0.
fn final_status(bad: bool) -> ExitCode {
    if INTERRUPTED.load(Ordering::SeqCst) {
        ExitCode::from(130)
    } else if bad {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The number of solutions of a length, in JSON.
#[derive(serde::Serialize)]
struct LengthCount {
    length: usize,
    count: usize,
}

/// A cube's solutions up to a length, in JSON (`Line::Solutions`,
/// `FoundReport`); lengths in the metric of the search.
#[derive(serde::Serialize)]
struct Listing {
    count: usize,
    /// The optimal length (null: no solution of at most `max_length`).
    optimal: Option<u8>,
    /// The length limit: optimal + K, or N.
    max_length: u8,
    /// More solutions than `--max-solutions`: `count` of them are listed,
    /// all of at most `complete_length` moves and some longer ones.
    truncated: bool,
    /// `"time"` (`--time-limit`) or `"cancelled"` (Ctrl-C) if the search
    /// was stopped (else null): the solutions found until then are listed,
    /// all of at most `complete_length` moves among them.
    stopped: Option<Stopped>,
    complete_length: u8,
    metric: Metric,
    by_length: Vec<LengthCount>,
    solutions: Vec<Solution>,
}

impl Listing {
    /// `list`, each solution as `printed`.
    fn new<M>(list: &Solutions<M>, metric: Metric, printed: impl Fn(&[M]) -> Solution) -> Listing {
        let solutions: Vec<Solution> = list.solutions.iter().map(|moves| printed(moves)).collect();
        let by_length = solutions.chunk_by(|a, b| a.length == b.length);
        let by_length = by_length.map(|group| LengthCount {
            length: group.first().map_or(0, |solution| solution.length),
            count: group.len(),
        });
        Listing {
            count: solutions.len(),
            optimal: list.optimal,
            max_length: list.max_length,
            truncated: list.truncated,
            stopped: list.stopped,
            complete_length: list.complete_length,
            metric,
            by_length: by_length.collect(),
            solutions,
        }
    }

    /// Whether a list searched up to `god` has no solution, which every cube
    /// has (unless the search was stopped).
    fn unsolved(&self, god: Option<u8>) -> bool {
        let is_complete = god.is_some_and(|god| self.max_length >= god) && self.stopped.is_none();
        self.optimal.is_none() && is_complete
    }

    /// Whether the list is right as far as can be checked here: every solution
    /// solves the cube, and there is one if there must be.
    fn ok(&self, god: Option<u8>) -> bool {
        self.solutions.iter().all(|solution| solution.ok) && !self.unsolved(god)
    }

    /// The text lines of the list of cube `i` (`OUTPUT_HELP`): `solutions`,
    /// `truncated` or `stopped` if it is, and a `solution` line each.
    fn write(
        &self,
        out: &mut impl Write,
        i: usize,
        stats: Stats,
        seconds: f64,
        options: &Options,
    ) -> std::io::Result<()> {
        let optimal = self
            .optimal
            .map_or_else(|| "-".to_string(), |optimal| optimal.to_string());
        writeln!(
            out,
            "solutions {i} {} {optimal} {} {} {seconds:.6}",
            self.count, self.max_length, stats.nodes
        )?;
        let complete = self.complete_length;
        if self.truncated {
            writeln!(out, "truncated {i} {} {complete}", options.max_solutions)?;
        }
        if let Some(stopped) = self.stopped {
            writeln!(out, "stopped {i} {} {complete}", stopped.name())?;
        }
        for solution in &self.solutions {
            writeln!(
                out,
                "solution {i} {} {}{}",
                solution.length,
                solution.moves,
                length_mark(self.metric, solution.length)
            )?;
        }
        Ok(())
    }

    /// Print the text lines of one cube (`OUTPUT_HELP`): the optimal length, how
    /// many solutions are listed up to which length (and whether there are
    /// more, or the search was stopped), then the solutions under a line per
    /// length.
    fn print(&self, max_solutions: usize) {
        let metric = self.metric;
        let limit = length_text(metric, usize::from(self.max_length));
        let complete = length_text(metric, usize::from(self.complete_length));
        match self.optimal {
            Some(optimal) => println!("optimal  {}", length_text(metric, usize::from(optimal))),
            // (A stopped search knows less: the lengths it completed.)
            None if self.stopped.is_some() => println!("optimal  more than {complete}"),
            None => println!("optimal  more than {limit}"),
        }
        let plural = |count: usize| if count == 1 { "" } else { "s" };
        println!(
            "listed   {} solution{} of at most {limit} (verified)",
            self.count,
            plural(self.count)
        );
        if self.truncated {
            println!(
                "truncated: there are more than {max_solutions} (--max-solutions); complete up to {complete}"
            );
        }
        match self.stopped {
            Some(Stopped::Time) => {
                println!("stopped: the time limit was reached; complete up to {complete}");
            }
            Some(Stopped::Cancelled) => println!("stopped: cancelled; complete up to {complete}"),
            None => {}
        }
        let mut solutions = self.solutions.iter();
        for &LengthCount { length, count } in &self.by_length {
            println!(
                "{}: {count} solution{}",
                length_text(metric, length),
                plural(count)
            );
            for solution in solutions.by_ref().take(count) {
                println!("  {}", solution.moves);
            }
        }
    }
}

/// The most moves that any cube needs, where that is known: of the face turns,
/// but not of the generators `set`.
fn god(metric: Metric, set: Option<&GeneratorSet>) -> Option<u8> {
    set.is_none().then(|| metric.max_target())
}

/// Check the limits of `listing` against the longest solutions searched for
/// (`--max-length` above them is refused).
fn check_listing(
    args: &Args,
    set: Option<&GeneratorSet>,
    listing: Option<&Options>,
) -> anyhow::Result<()> {
    let metric = args.metric.metric;
    let god = god(metric, set);
    let longest = god.unwrap_or(MAX_LENGTH);
    let max_length = listing.and_then(|options| options.max_length);
    if max_length.is_some_and(|n| n > longest) {
        let why = match god {
            Some(_) => "no position needs more moves, and searches go no further",
            None => "searches go no further",
        };
        return Err(BadInput(format!(
            "--max-length is at most {longest} ({metric}: {why})"
        ))
        .into());
    }
    Ok(())
}
