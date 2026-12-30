//! Solve scrambles read from stdin (one per line, e.g. `R3 B1 F2 L2 U3`)
//! optimally with the work-sharing lanes (`lanes::share`): `run_batch`, or
//! with `--fast` one scramble with all threads: `run_fast`. Every solution is
//! verified. `solve --help` has the options and the output (`OUTPUT_HELP`).
//!
//! `--all-optimal`, `--plus K` and `--max-length N` list every distinct
//! solution of each cube up to a length instead of one optimal solution
//! (`egg_solver::solutions`), at most `--max-solutions` of them. A list ends
//! early, with what was found, after `--time-limit` seconds per cube or on
//! Ctrl-C (exit status 130).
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
use egg_solver::cli::{self, BadInput, Common, LoadArgs, MetricArgs};
use egg_solver::cubie::{format_moves, CubieCube};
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

/// Solve Rubik's cube scrambles from stdin optimally (fewest moves: any
/// face turn is one move; with --metric qtm a quarter turn is one and a half
/// turn two; with --metric atm turns of two opposite faces together are one;
/// with --metric cw clockwise quarter turns are the only moves).
#[derive(Parser, Debug)]
#[command(
    name = "solve",
    version,
    after_long_help = OUTPUT_HELP,
    // (--all-optimal, --plus, --max-length: any of them asks for a list.)
    group = clap::ArgGroup::new("listing").multiple(true)
)]
struct Args {
    /// The table file (made by `gen`, e.g. `gen 8 auto h8`). With --fast,
    /// this position starts the scramble instead; supply --table explicitly.
    #[arg(required_unless_present_any = [
        "completions",
        "fast",
        "table_flag",
        "shm_load",
        "shm_remove",
    ])]
    table: Option<String>,
    /// The table file (as TABLE).
    #[arg(
        long = "table",
        id = "table_flag",
        value_name = "TABLE",
        env = egg_solver::env::name("EGG_SOLVER_TABLE")
    )]
    table_flag: Option<String>,
    /// Threads.
    #[arg(
        short,
        long,
        env = egg_solver::env::name("EGG_SOLVER_THREADS"),
        default_value_t = egg_solver::thread_count(),
        value_parser = cli::positive(),
    )]
    threads: usize,
    /// Interleaved lanes per thread [default: from `<TABLE>.tune` if `bench
    /// tune` made one, else 24, or 16 with `--metric cw`].
    #[arg(short, long, value_parser = cli::positive())]
    lanes: Option<usize>,
    /// Cubes in progress at once: 1 solves one cube at a time with all
    /// threads (lowest latency); 0 the whole input as a batch (highest
    /// throughput).
    #[arg(short, long, default_value_t = 0)]
    concurrency: usize,
    /// Solve only the first COUNT scrambles.
    #[arg(short = 'n', long)]
    count: Option<usize>,
    /// Print JSON lines: one object per cube, then the total (with --fast:
    /// one object).
    #[arg(long)]
    json: bool,
    /// Solve one scramble from arguments or stdin with all selected threads.
    /// Requires an explicit --table. Time excludes table loading and any
    /// optional --warmup solve.
    #[arg(long, requires = "table_flag", conflicts_with_all = ["concurrency", "count"])]
    fast: bool,
    /// With --fast: the scramble (moves as arguments, or one quoted
    /// string). If omitted, read exactly one nonblank line from stdin.
    #[arg(value_name = "SCRAMBLE", requires = "fast")]
    scramble: Vec<String>,
    /// With --fast: the cube solved first, to warm up threads, caches and
    /// TLBs. No warm-up solve by default.
    #[arg(long, value_name = "SCRAMBLE", requires = "fast")]
    warmup: Option<String>,
    /// List every distinct optimal solution of each cube, not just one (the
    /// same as --plus 0).
    #[arg(long, group = "listing", conflicts_with = "plus", display_order = 70)]
    all_optimal: bool,
    /// List every distinct solution of at most K moves more than an optimal
    /// one (0: the optimal ones).
    #[arg(long, value_name = "K", group = "listing", display_order = 71)]
    plus: Option<u8>,
    /// List every distinct solution of at most N moves (with --plus K: of at
    /// most K above optimal and at most N). At most 20 (with --metric qtm:
    /// 26, with cw: 60).
    #[arg(long, value_name = "N", group = "listing", display_order = 72)]
    max_length: Option<u8>,
    /// With the three options above: list at most M solutions per cube. If
    /// a cube has more, its search stops and its list is marked truncated.
    #[arg(
        long,
        value_name = "M",
        requires = "listing",
        default_value_t = DEFAULT_MAX_SOLUTIONS,
        value_parser = cli::positive(),
        display_order = 73
    )]
    max_solutions: usize,
    /// With the three options above: stop a cube's search after SECONDS and
    /// list what was found until then, marked as stopped. (Ctrl-C stops a
    /// list the same way, with exit status 130.)
    #[arg(
        long,
        value_name = "SECONDS",
        requires = "listing",
        value_parser = parse_time_limit,
        display_order = 74
    )]
    time_limit: Option<std::time::Duration>,
    #[command(flatten)]
    metric: MetricArgs,
    #[command(flatten)]
    load: LoadArgs,
    /// Load TABLE into its shared memory segment (as `--shm` does, if it is
    /// not there yet), print the segment and exit: later runs on TABLE
    /// attach it at once.
    #[arg(
        long,
        value_name = "TABLE",
        conflicts_with_all = ["fast", "shm_remove"],
        display_order = 95
    )]
    shm_load: Option<String>,
    /// Remove TABLE's shared memory segment (as `ipcrm -M KEY`) and exit: its
    /// memory is freed once no process has it attached.
    #[arg(
        long,
        value_name = "TABLE",
        conflicts_with = "fast",
        display_order = 96
    )]
    shm_remove: Option<String>,
    #[command(flatten)]
    common: Common,
}

const OUTPUT_HELP: &str = "\
Output, one line per cube in completion order, then a summary:
  solved <index> <length> <nodes> <seconds> <solution>
  total <cubes> cubes wall <s> wall/cube <s> nodes/cube <n> threads <t> lanes <l> concurrency <c>
<seconds> is the cube's time from its start to its solution (with -c 1, its
latency). Every solution is verified: a wrong one is reported as BAD <index>
and makes the exit status 1. With --metric qtm, atm or cw, <length> is of that
metric, each solution is followed by it as (<length>q), (<length>a) or
(<length>c), and the summary ends with metric qtm, atm or cw. With --json, the
same as JSON lines (\"length\" in the metric):
  {\"type\":\"solved\",\"index\":..,\"moves\":..,\"length\":..,\"metric\":\"htm\",\"nodes\":..,\"lookups\":..,\"seconds\":..,\"ok\":true}
  {\"type\":\"total\",\"cubes\":..,\"wall\":..,\"wall_per_cube\":..,\"nodes_per_cube\":..,\"threads\":..,\"lanes\":..,\"concurrency\":..,\"metric\":\"htm\"}

With --fast:
  table    <path>
  threads  <t> (all on this one cube)
  scramble <moves>
  solution <moves>
  length   <n> moves (optimal, verified)
  time     <ms> ms   (<n> M nodes, <rate> M nodes/s)
(with --metric qtm: length <n>q, atm: <n>a, cw: <n>c; with --json one object: table, threads,
lanes, scramble, solution, length, metric, nodes, lookups, seconds, ms,
nodes_per_second).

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
\"ok\":true} (\"stopped\": null, \"time\" or \"cancelled\"). With --fast: optimal,
listed and (if so) truncated or stopped lines, then the solutions under a
line per length.";

/// A line of `--json` output.
#[derive(serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Line {
    /// A solved cube (`index`: its line among the scrambles, from 0).
    Solved {
        index: usize,
        moves: String,
        /// In the metric of the search.
        length: usize,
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
    },
}

/// Print `value` as one line of JSON (stdout flushes at the newline).
fn print_json(value: &impl serde::Serialize) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

fn main() -> ExitCode {
    let matches = Args::command().get_matches();
    let args = Args::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    if args.common.print_completions::<Args>() {
        return ExitCode::SUCCESS;
    }
    if args.fast && matches.value_source("table_flag") != Some(ValueSource::CommandLine) {
        return cli::exit_status(
            "solve",
            Err(BadInput("--fast requires an explicit --table PATH".into()).into()),
        );
    }
    args.common.init_logging();
    let result = if let Some(path) = &args.shm_load {
        // SAFETY: Mapped/shared CLI inputs are required to remain unchanged while loaded (README contract).
        unsafe { args.load.shm_load(path) }
    } else if let Some(path) = &args.shm_remove {
        // SAFETY: the table segment follows the documented storage contract.
        unsafe { args.load.shm_remove(path) }
    } else if args.fast {
        run_fast(&args, args.listing().as_ref())
    } else {
        run_batch(&args, args.listing().as_ref())
    };
    cli::exit_status("solve", result)
}

/// The cubes of the scrambles on stdin, one per line (blank lines
/// skipped): at least one, at most `count`.
fn read_scrambles(count: usize) -> anyhow::Result<Vec<CubieCube>> {
    if std::io::stdin().is_terminal() {
        return Err(BadInput("provide scrambles on stdin, one per line".into()).into());
    }
    let mut cubes = Vec::new();
    for (n, line) in std::io::stdin().lock().lines().enumerate() {
        let line = line.context("cannot read stdin")?;
        if line.trim().is_empty() {
            continue;
        }
        if cubes.len() >= count {
            break;
        }
        let cube = cli::input_cube(&line)
            .map_err(|message| BadInput(format!("line {}: {message}", n + 1)))?;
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
    let path = (args.table.as_deref())
        .or(args.table_flag.as_deref())
        .context("no table")?;
    let metric = args.metric.metric;
    if let Some(options) = listing {
        start_listing(options, metric)?;
    }
    let cubes = read_scrambles(args.count.unwrap_or(usize::MAX))?;
    let corners = Cocsep::generate_metric(metric)?;
    // SAFETY: Mapped/shared CLI inputs are required to remain unchanged while loaded (README contract).
    let table = unsafe { args.load.open(path) }?;
    let threads = args.threads;
    let concurrency = args.concurrency;
    let mode = TuneMode::of_concurrency(concurrency);
    let lanes = cli::lanes(args.lanes, path, metric, threads, mode);
    log::info!(
        "{} cubes, at most {concurrency} at once (0: all), {metric}{}",
        cubes.len(),
        listing.map_or_else(String::new, |options| format!(", {options:?}"))
    );
    let solver = cli::solver(&corners, &table, metric, path)?;
    let get = |i: usize| cubes.get(i).copied();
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
    let start = Instant::now();
    if let Some(options) = listing {
        let done = |index: usize, list: Solutions, stats: Stats, seconds: f64| {
            let ok = list_ok(cubes.get(index), &list, metric);
            let line = || Line::Solutions {
                index,
                listing: Listing::new(&list, metric),
                nodes: stats.nodes,
                lookups: stats.lookups,
                seconds,
                ok,
            };
            output.cube(index, ok, stats.nodes, line, |out| {
                write_list(out, index, &list, stats, seconds, metric, options)
            });
        };
        all_solutions(&solver, &get, threads, lanes, max_active, options, &done)
            .context("a thread panicked")?;
    } else {
        let done = |index: usize, solution: Option<Vec<u8>>, stats: Stats, seconds: f64| {
            // (No solution, or one that does not solve the cube: BAD.)
            let ok = (solution.as_deref()).is_some_and(|moves| solves(cubes.get(index), moves));
            let solution = solution.unwrap_or_default();
            let length = metric.length(&solution);
            let line = || Line::Solved {
                index,
                moves: format_moves(&solution),
                length,
                metric,
                nodes: stats.nodes,
                lookups: stats.lookups,
                seconds,
                ok,
            };
            output.cube(index, ok, stats.nodes, line, |out| {
                writeln!(
                    out,
                    "solved {index} {length} {} {seconds:.6} {}{}",
                    stats.nodes,
                    format_moves(&solution),
                    length_mark(metric, &solution)
                )
            });
        };
        solve_all_pinned(&solver, &get, threads, lanes, max_active, &done)?;
    }
    let wall = start.elapsed().as_secs_f64();
    let reported = output.cubes.into_inner();
    // (After Ctrl-C the cubes not started are not reported: the total is
    // of those that were.)
    let n = if INTERRUPTED.load(Ordering::SeqCst) {
        reported
    } else {
        cubes.len()
    };
    anyhow::ensure!(reported == n, "{reported} of {n} cubes reported");
    print_total(args, lanes, n, output.nodes.into_inner(), wall)?;
    Ok(final_status(output.bad.into_inner()))
}

/// Print the summary of a batch: `cubes` done with `nodes` in `wall` seconds.
#[expect(clippy::cast_precision_loss, reason = "statistics")]
fn print_total(
    args: &Args,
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

/// Read one explicit scramble, rejecting empty or multi-cube input before
/// loading a table. An explicitly supplied empty argument represents the
/// solved cube; a blank stdin line is ignored, as in batch mode.
fn fast_scramble(args: &Args) -> anyhow::Result<String> {
    // (`TABLE`'s position starts the scramble.)
    let words: Vec<&str> = (args.table.iter().chain(&args.scramble))
        .map(String::as_str)
        .collect();
    if !words.is_empty() {
        return Ok(words.join(" "));
    }
    if std::io::stdin().is_terminal() {
        return Err(BadInput("provide a scramble as arguments or on stdin".into()).into());
    }
    let mut scramble = None;
    for line in std::io::stdin().lock().lines() {
        let line = line.context("cannot read stdin")?;
        if line.trim().is_empty() {
            continue;
        }
        if scramble.is_some() {
            return Err(BadInput(
                "--fast accepts exactly one scramble; use batch mode for multiple lines".into(),
            )
            .into());
        }
        scramble = Some(line);
    }
    scramble.ok_or_else(|| {
        BadInput("no scramble provided; pass one as arguments or on stdin".into()).into()
    })
}

/// A length with its unit: `18 moves` in HTM, `22q` in QTM, `14a` in ATM,
/// `27c` in CW.
fn length_text(metric: Metric, length: usize) -> String {
    match metric {
        Metric::Htm => format!("{length} moves"),
        _ => format!("{length}{}", metric.suffix()),
    }
}

/// What follows a solution in the text output: nothing in HTM, else its
/// length marked with the metric (` (22q)`).
fn length_mark(metric: Metric, solution: &[u8]) -> String {
    match metric {
        Metric::Htm => String::new(),
        _ => format!(" ({})", length_text(metric, metric.length(solution))),
    }
}

/// Whether `moves` solve `cube` (false without a cube).
fn solves(cube: Option<&CubieCube>, moves: &[u8]) -> bool {
    cube.and_then(|cube| cube.apply_moves(moves)) == Some(CubieCube::SOLVED)
}

/// What `--fast` found.
enum Found {
    Solution(Vec<u8>),
    List(Solutions),
}

/// `Found` in `--fast`'s JSON object.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum FoundReport {
    Solution {
        solution: String,
        /// In the metric of the search.
        length: usize,
        metric: Metric,
    },
    List(Listing),
}

impl Found {
    /// Fails unless every solution solves `cube`.
    fn check(&self, cube: &CubieCube) -> anyhow::Result<()> {
        match self {
            Found::Solution(solution) => anyhow::ensure!(
                solves(Some(cube), solution),
                "BAD: {} does not solve the scramble",
                format_moves(solution)
            ),
            Found::List(list) => anyhow::ensure!(
                list.solutions.iter().all(|moves| solves(Some(cube), moves)),
                "BAD: a listed solution does not solve the scramble"
            ),
        }
        Ok(())
    }

    fn report(&self, metric: Metric) -> FoundReport {
        match self {
            Found::Solution(solution) => FoundReport::Solution {
                solution: format_moves(solution),
                length: metric.length(solution),
                metric,
            },
            Found::List(list) => FoundReport::List(Listing::new(list, metric)),
        }
    }

    /// Print the text lines (`OUTPUT_HELP`).
    fn print(&self, metric: Metric, max_solutions: usize) {
        match self {
            Found::Solution(solution) => {
                println!("solution {}", format_moves(solution));
                let length = length_text(metric, metric.length(solution));
                let note = match metric {
                    Metric::Htm => String::new(),
                    _ => format!("{}; ", metric.long_name()),
                };
                println!("length   {length} ({note}optimal, verified)");
            }
            Found::List(list) => print_fast_list(list, metric, max_solutions),
        }
    }
}

/// `--fast`'s JSON object.
#[derive(serde::Serialize)]
struct FastReport<'a> {
    table: &'a str,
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

/// Solve the supplied scramble with all selected threads, or with `listing`
/// list every solution within those limits. Table loading and an explicitly
/// requested warm-up are excluded from the reported time.
#[expect(clippy::cast_precision_loss, reason = "statistics")]
fn run_fast(args: &Args, listing: Option<&Options>) -> anyhow::Result<ExitCode> {
    let path = (args.table_flag.as_deref()).context("--fast requires --table PATH")?;
    let metric = args.metric.metric;
    if let Some(options) = listing {
        start_listing(options, metric)?;
    }
    let scramble = fast_scramble(args)?;
    let parse = |text: &str| cli::input_cube(text).map_err(BadInput);
    // The warm-up cube if any, then the scramble's.
    let mut cubes = Vec::new();
    let warmup = args.warmup.as_deref().unwrap_or("");
    if !warmup.trim().is_empty() {
        cubes.push(parse(warmup)?);
    }
    let last = cubes.len();
    let cube = parse(&scramble)?;
    cubes.push(cube);
    let threads = args.threads;
    if !args.json {
        println!("table    {path}");
        println!("threads  {threads} (all on this one cube)");
        println!("scramble {scramble}");
    }
    let corners = Cocsep::generate_metric(metric)?;
    // SAFETY: Mapped/shared CLI inputs are required to remain unchanged while loaded (README contract).
    let table = unsafe { args.load.open(path) }?;
    let lanes = cli::lanes(args.lanes, path, metric, threads, TuneMode::OneCube);
    let solver = cli::solver(&corners, &table, metric, path)?;
    let get = |i: usize| cubes.get(i).copied();
    // (`found`: None for a cube without a solution.)
    let result = Mutex::new(None);
    let keep = |i: usize, found: Option<Found>, stats: Stats, seconds: f64| {
        if i == last {
            *result.lock().unwrap_or_else(PoisonError::into_inner) = Some((found, stats, seconds));
        }
    };
    if let Some(options) = listing {
        let done = |i: usize, list: Solutions, stats: Stats, seconds: f64| {
            let found = (!unsolved(&list, metric)).then_some(Found::List(list));
            keep(i, found, stats, seconds);
        };
        log::info!("listing, {metric}, {options:?}");
        all_solutions(&solver, &get, threads, lanes, 1, options, &done)
            .context("a thread panicked")?;
    } else {
        let done = |i: usize, solution: Option<Vec<u8>>, stats: Stats, seconds: f64| {
            keep(i, solution.map(Found::Solution), stats, seconds);
        };
        solve_all_pinned(&solver, &get, threads, lanes, 1, &done)?;
    }
    let result = result.into_inner().unwrap_or_else(PoisonError::into_inner);
    let Some((found, stats, seconds)) = result else {
        // (Ctrl-C before the scramble's search began, e.g. in the warm-up.)
        anyhow::ensure!(INTERRUPTED.load(Ordering::SeqCst), "not solved");
        return Ok(final_status(false));
    };
    let found = found.with_context(|| {
        format!(
            "no solution within {} moves ({metric}): is the table damaged?",
            metric.max_target()
        )
    })?;
    found.check(&cube)?;
    // Match the precision of the plain-text solve output.
    let seconds: f64 = format!("{seconds:.6}").parse()?;
    let ms = seconds * 1000.0;
    let nodes_per_second = if seconds > 0.0 {
        stats.nodes as f64 / seconds
    } else {
        0.0
    };
    if args.json {
        print_json(&FastReport {
            table: path,
            threads,
            lanes,
            scramble: &scramble,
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
    Ok(final_status(false))
}

impl Args {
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

/// A solution of a list, in JSON.
#[derive(serde::Serialize)]
struct Listed {
    moves: String,
    /// In the metric of the search.
    length: usize,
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
    stopped: Option<&'static str>,
    complete_length: u8,
    metric: Metric,
    by_length: Vec<LengthCount>,
    solutions: Vec<Listed>,
}

impl Listing {
    fn new(list: &Solutions, metric: Metric) -> Listing {
        let listed = |moves: &Vec<u8>| Listed {
            moves: format_moves(moves),
            length: metric.length(moves),
        };
        Listing {
            count: list.solutions.len(),
            optimal: list.optimal,
            max_length: list.max_length,
            truncated: list.truncated,
            stopped: list.stopped.map(Stopped::name),
            complete_length: list.complete_length,
            metric,
            by_length: (list.counts(metric).into_iter())
                .map(|(length, count)| LengthCount { length, count })
                .collect(),
            solutions: list.solutions.iter().map(listed).collect(),
        }
    }
}

/// Before a listing: check its limits against the metric (`--max-length`
/// above God's number is refused: no search goes further) and let Ctrl-C stop
/// it (also one while the table loads: the search then stops as it starts).
fn start_listing(options: &Options, metric: Metric) -> anyhow::Result<()> {
    let longest = metric.max_target();
    if options.max_length.is_some_and(|n| n > longest) {
        return Err(BadInput(format!(
            "--max-length is at most {longest} ({metric}: no position needs more moves, and \
             searches go no further)"
        ))
        .into());
    }
    catch_interrupt();
    Ok(())
}

/// Whether a list searched up to God's number has no solution, which every
/// cube has (unless the search was stopped).
fn unsolved(list: &Solutions, metric: Metric) -> bool {
    list.optimal.is_none() && list.max_length >= metric.max_target() && list.stopped.is_none()
}

/// Whether a list is right as far as can be checked here: every solution
/// solves `cube`, and there is one if there must be.
fn list_ok(cube: Option<&CubieCube>, list: &Solutions, metric: Metric) -> bool {
    list.solutions.iter().all(|moves| solves(cube, moves)) && !unsolved(list, metric)
}

/// The text lines of cube `i`'s list (`OUTPUT_HELP`): `solutions`,
/// `truncated` or `stopped` if it is, and a `solution` line each.
fn write_list(
    out: &mut impl Write,
    i: usize,
    list: &Solutions,
    stats: Stats,
    seconds: f64,
    metric: Metric,
    options: &Options,
) -> std::io::Result<()> {
    let optimal = list
        .optimal
        .map_or_else(|| "-".to_string(), |optimal| optimal.to_string());
    writeln!(
        out,
        "solutions {i} {} {optimal} {} {} {seconds:.6}",
        list.solutions.len(),
        list.max_length,
        stats.nodes
    )?;
    if list.truncated {
        writeln!(
            out,
            "truncated {i} {} {}",
            options.max_solutions, list.complete_length
        )?;
    }
    if let Some(stopped) = list.stopped {
        writeln!(
            out,
            "stopped {i} {} {}",
            stopped.name(),
            list.complete_length
        )?;
    }
    for solution in &list.solutions {
        writeln!(
            out,
            "solution {i} {} {}{}",
            metric.length(solution),
            format_moves(solution),
            length_mark(metric, solution)
        )?;
    }
    Ok(())
}

/// `--fast`'s text lines of a list (`OUTPUT_HELP`): the optimal length,
/// how many solutions are listed up to which length (and whether there are
/// more, or the search was stopped), then the solutions under a line per
/// length.
fn print_fast_list(list: &Solutions, metric: Metric, max_solutions: usize) {
    let limit = length_text(metric, usize::from(list.max_length));
    let complete = length_text(metric, usize::from(list.complete_length));
    match list.optimal {
        Some(optimal) => println!("optimal  {}", length_text(metric, usize::from(optimal))),
        // (A stopped search knows less: the lengths it completed.)
        None if list.stopped.is_some() => println!("optimal  more than {complete}"),
        None => println!("optimal  more than {limit}"),
    }
    let count = list.solutions.len();
    println!(
        "listed   {count} solution{} of at most {limit} (verified)",
        if count == 1 { "" } else { "s" }
    );
    if list.truncated {
        println!(
            "truncated: there are more than {max_solutions} (--max-solutions); complete up to {complete}"
        );
    }
    match list.stopped {
        Some(Stopped::Time) => {
            println!("stopped: the time limit was reached; complete up to {complete}");
        }
        Some(Stopped::Cancelled) => println!("stopped: cancelled; complete up to {complete}"),
        None => {}
    }
    let mut solutions = list.solutions.iter();
    for (length, count) in list.counts(metric) {
        println!(
            "{}: {count} solution{}",
            length_text(metric, length),
            if count == 1 { "" } else { "s" }
        );
        for solution in solutions.by_ref().take(count) {
            println!("  {}", format_moves(solution));
        }
    }
}
