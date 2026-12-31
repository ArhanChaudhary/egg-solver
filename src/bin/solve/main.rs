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

mod batch;
mod editor;
mod engine;
mod interrupt;
mod listing;
mod one;
mod session;
mod watch;

use batch::run_batch;
use clap::{parser::ValueSource, CommandFactory as _, FromArgMatches as _, Parser};
use egg_solver::cli::tables::{self, Moves};
use egg_solver::cli::{self, screen, BadInput, Common, LoadArgs, MetricArgs};
use egg_solver::cubie::{parse_cube, CubeInputError, CubieCube};
use egg_solver::generators::positions::MAX_ORDER;
use egg_solver::generators::set::GeneratorSet;
use egg_solver::generators::word::Word;
use egg_solver::metric::Metric;
use egg_solver::solutions::{Options, DEFAULT_MAX_SOLUTIONS};
use interrupt::INTERRUPTED;
use one::{only_line, run_one};
use session::run_session;
use std::io::IsTerminal as _;
use std::process::ExitCode;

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
/// Solve Rubik's cubes in the fewest moves.
///
/// SCRAMBLE is solved with all threads. Without one, scrambles are read from
/// stdin, one per line, or on a terminal asked for (type help there for the
/// commands). The table that the search needs is made at the first run, in the
/// folder tables.
#[derive(Clone, Parser, Debug)]
#[command(
    name = "solve",
    version,
    after_help = EXAMPLES,
    after_long_help = format!("{EXAMPLES}\n\n{OUTPUT_HELP}"),
    // (--all-optimal, --plus, --max-length: any of them asks for a list.)
    group = clap::ArgGroup::new("listing").multiple(true),
)]
#[expect(clippy::struct_excessive_bools, reason = "options without a value")]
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
    /// Ask for scrambles and commands, after SCRAMBLE if it is given.
    ///
    /// A terminal is asked without this if there is no SCRAMBLE. From a file or
    /// a pipe, stdin is read as if it were typed. `help` lists the commands.
    #[arg(short, long, conflicts_with_all = ["fast", "warmup", "concurrency"])]
    interactive: bool,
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
On a terminal the results are laid out to be read, and while a cube is solved
there are lines about the search: each length that is done, how far the current
one is, and how long it takes at most. Ctrl-C ends the search with what is
known by then, and exit status 130. NO_COLOR=1 leaves the colours out. In files
and pipes the output is as follows.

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

/// Print `value` as one line of JSON.
fn print_json(value: &impl serde::Serialize) -> anyhow::Result<()> {
    screen::print(&serde_json::to_string(value)?);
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
    let is_terminal = std::io::stdin().is_terminal();
    let is_asked = is_terminal && scramble.is_none() && args.warmup.is_none();
    if args.interactive || is_asked {
        return run_session(args, scramble.as_deref());
    }
    let listing = args.listing();
    let listing = listing.as_ref();
    if let Some(scramble) = scramble {
        return run_one(args, &scramble, listing);
    }
    if args.fast {
        return run_one(args, &only_line()?, listing);
    }
    if args.warmup.is_some() {
        return Err(BadInput("--warmup requires SCRAMBLE or --fast".into()).into());
    }
    run_batch(args, listing)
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
            let is_path = first.contains(['/', '\\', '.', '-', '_']);
            std::fs::metadata(first).map_err(|error| {
                BadInput(if is_path {
                    format!("cannot open table: {first}: {error}")
                } else {
                    cli::invalid_scramble(&all)
                })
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
            progress: None,
        })
    }
}

/// `--time-limit`: seconds, more than 0.
fn parse_time_limit(text: &str) -> Result<std::time::Duration, String> {
    let seconds = text.parse::<f64>().ok().filter(|&seconds| seconds > 0.0);
    seconds
        .and_then(|seconds| std::time::Duration::try_from_secs_f64(seconds).ok())
        .ok_or_else(|| "expected seconds above 0".to_string())
}
