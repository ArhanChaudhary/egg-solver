//! The scrambles on stdin, one per line, in the order in which they are
//! solved.

use crate::engine::{with_engine, Run, Solution};
use crate::interrupt::{catch_interrupt, final_status, INTERRUPTED};
use crate::listing::{check_listing, god, Listing};
use crate::one::work_text;
use crate::watch::{self, SEARCHED, SOLVED};
use crate::{length_mark, length_text, print_json, Args};
use anyhow::Context as _;
use egg_solver::cli::screen::{self, paint, time, Look};
use egg_solver::cli::BadInput;
use egg_solver::cubie::CubieCube;
use egg_solver::generators::set::GeneratorSet;
use egg_solver::metric::Metric;
use egg_solver::progress::Watch;
use egg_solver::solutions::Options;
use egg_solver::solver::Stats;
use egg_solver::tables::file::TuneMode;
use std::io::BufRead;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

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
    metric: Metric,
    cubes: AtomicUsize,
    nodes: AtomicU64,
    /// Whether a solution was wrong or missing.
    bad: AtomicBool,
}

impl BatchOutput {
    /// Print the result of cube `i`: `line` with `--json`, else `text`, after a
    /// `BAD` line if the result is not `ok`.
    fn cube(&self, i: usize, ok: bool, nodes: u64, line: &Line, text: &str) {
        self.cubes.fetch_add(1, Ordering::Relaxed);
        SOLVED.fetch_add(1, Ordering::Relaxed);
        self.nodes.fetch_add(nodes, Ordering::Relaxed);
        if !ok {
            self.bad.store(true, Ordering::Relaxed);
        }
        // (A cube's lines together.)
        if self.json {
            if let Ok(line) = serde_json::to_string(line) {
                screen::print(&line);
            }
        } else if ok {
            screen::print(text);
        } else {
            screen::print(&format!("BAD {i}\n{text}"));
        }
    }

    /// Print the solution of cube `index`.
    fn solved(&self, index: usize, solution: Solution, stats: Stats, seconds: f64) {
        let (metric, ok) = (self.metric, solution.ok);
        let Solution { moves, length, .. } = &solution;
        let text = if screen::is_pretty() {
            let length = length_text(metric, *length);
            let time = time(Duration::from_secs_f64(seconds));
            let moves = paint(Look::Good, moves);
            format!("{:>4}.  {length:>8}  {time:>10}  {moves}", index + 1)
        } else {
            let mark = length_mark(metric, *length);
            let nodes = stats.nodes;
            format!("solved {index} {length} {nodes} {seconds:.6} {moves}{mark}")
        };
        let line = Line::Solved {
            index,
            solution,
            metric,
            nodes: stats.nodes,
            lookups: stats.lookups,
            seconds,
            ok,
        };
        self.cube(index, ok, stats.nodes, &line, &text);
    }

    /// Print the solutions of cube `index`, and whether they are `ok`.
    fn listed(
        &self,
        index: usize,
        listing: Listing,
        stats: Stats,
        seconds: f64,
        ok: bool,
        options: &Options,
    ) {
        let text = if screen::is_pretty() {
            let heading = format!("{:>4}.  {}", index + 1, work_text(stats, seconds));
            format!("{heading}\n{}", listing.pretty(options.max_solutions))
        } else {
            listing.lines(index, stats, seconds, options)
        };
        let line = Line::Solutions {
            index,
            listing,
            nodes: stats.nodes,
            lookups: stats.lookups,
            seconds,
            ok,
        };
        self.cube(index, ok, stats.nodes, &line, &text);
    }
}

/// Solve the scrambles on stdin, or with `listing` list every solution of
/// each within those limits.
pub fn run_batch(args: &Args, listing: Option<&Options>) -> anyhow::Result<ExitCode> {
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
    let concurrency = args.concurrency;
    let mode = TuneMode::of_concurrency(concurrency);
    let max_active = if concurrency == 0 {
        usize::MAX
    } else {
        concurrency
    };
    let output = BatchOutput {
        json: args.json,
        metric,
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
            watch: Watch {
                stop: &INTERRUPTED,
                progress: screen::is_live().then_some(&SEARCHED),
            },
        };
        if listing.is_some() || screen::is_live() {
            catch_interrupt();
        }
        let shown = watch::Watch::start(watch::Search {
            metric,
            generators: set.is_some(),
            list: listing.is_some(),
            longest: listing.and_then(|options| options.max_length).or(god),
            plus: listing.and_then(|options| options.plus),
            batch: Some(cubes.len()),
            at_once: max_active.min(cubes.len()),
        });
        let start = Instant::now();
        if let Some(options) = listing {
            let done = |i: usize, list: Listing, stats: Stats, seconds: f64| {
                let ok = list.ok(god);
                output.listed(i, list, stats, seconds, ok, options);
            };
            engine.list(&cubes, run, options, &done)?;
        } else {
            let done = |i: usize, solution: Option<Solution>, stats: Stats, seconds: f64| {
                // (No solution, or one that does not solve the cube: BAD.)
                output.solved(i, solution.unwrap_or_default(), stats, seconds);
            };
            engine.solve(&cubes, run, &done)?;
        }
        let wall = start.elapsed().as_secs_f64();
        shown.end();
        Ok((wall, lanes))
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
    if screen::is_pretty() {
        let is_stopped = INTERRUPTED.load(Ordering::SeqCst);
        screen::print(&format!(
            "{cubes} cube{}{} in {}, {} each",
            if cubes == 1 { "" } else { "s" },
            if is_stopped { ", then stopped," } else { "" },
            time(Duration::from_secs_f64(wall)),
            time(Duration::from_secs_f64(wall_per_cube))
        ));
        return Ok(());
    }
    let metric_note = match metric {
        Metric::Htm => String::new(),
        _ => format!(" metric {metric}"),
    };
    screen::print(&format!(
        "total {cubes} cubes wall {wall:.6} wall/cube {wall_per_cube:.6} nodes/cube {nodes_per_cube:.0} threads {threads} lanes {lanes} concurrency {concurrency}{metric_note}"
    ));
    Ok(())
}
