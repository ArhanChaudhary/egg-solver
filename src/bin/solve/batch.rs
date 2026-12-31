//! The scrambles on stdin, one per line, in the order in which they are
//! solved.

use crate::engine::{with_engine, Run, Solution};
use crate::interrupt::{catch_interrupt, final_status, INTERRUPTED};
use crate::listing::{check_listing, god, Listing};
use crate::{length_mark, print_json, Args};
use anyhow::Context as _;
use egg_solver::cli::BadInput;
use egg_solver::cubie::CubieCube;
use egg_solver::generators::set::GeneratorSet;
use egg_solver::metric::Metric;
use egg_solver::solutions::Options;
use egg_solver::solver::Stats;
use egg_solver::tables::file::TuneMode;
use std::io::{BufRead, Stdout, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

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
