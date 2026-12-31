//! One cube with all threads: the scramble on the command line, or one of a
//! session.

use crate::engine::{with_engine, Engine, Run, Solution};
use crate::interrupt::{catch_interrupt, final_status, release_interrupt, INTERRUPTED};
use crate::listing::{check_listing, god, Listing};
use crate::watch::{self, excluded, stopped_text, Watching, SEARCHED};
use crate::{length_text, print_json, Args};
use anyhow::Context as _;
use egg_solver::cli::screen::{self, count, paint, time, Look};
use egg_solver::cli::BadInput;
use egg_solver::cubie::CubieCube;
use egg_solver::generators::search::MAX_LENGTH;
use egg_solver::generators::set::GeneratorSet;
use egg_solver::metric::Metric;
use egg_solver::progress::Watch;
use egg_solver::solutions::{Options, Stopped};
use egg_solver::solver::Stats;
use egg_solver::tables::file::TuneMode;
use std::io::BufRead;
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// The one scramble on stdin (blank lines skipped).
pub fn only_line() -> anyhow::Result<String> {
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
    /// A search for one solution that was stopped.
    Stopped {
        solution: Option<String>,
        stopped: Stopped,
        /// No solution is as short as this.
        complete_length: Option<u8>,
        metric: Metric,
    },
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

    /// The text lines (`OUTPUT_HELP`).
    fn text(&self, metric: Metric, max_solutions: usize) -> String {
        match self {
            Found::Solution(solution) => {
                let mut lines = vec![format!("solution {}", solution.moves)];
                lines.extend(
                    solution
                        .turns
                        .iter()
                        .map(|turns| format!("turns    {turns}")),
                );
                let length = length_text(metric, solution.length);
                let note = match (metric, &solution.turns) {
                    (Metric::Htm, _) => String::new(),
                    (Metric::Cw, Some(_)) => "clockwise-turn metric; ".to_string(),
                    _ => format!("{}; ", metric.long_name()),
                };
                lines.push(format!("length   {length} ({note}optimal, verified)"));
                lines.join("\n")
            }
            Found::List(list) => list.text(max_solutions),
        }
    }

    /// The same for a person, followed by `work`.
    fn pretty(&self, metric: Metric, max_solutions: usize, work: &str) -> String {
        match self {
            Found::Solution(solution) => {
                let moves = match solution.moves.as_str() {
                    "" => "solved already",
                    moves => moves,
                };
                let mut lines = vec![format!("  {}", paint(Look::Good, moves))];
                let turns = solution.turns.iter();
                lines.extend(turns.map(|turns| format!("  in face turns: {turns}")));
                let length = length_text(metric, solution.length);
                let length = paint(Look::Strong, &format!("{length}, optimal"));
                lines.push(format!("  {length} · {work}"));
                lines.join("\n")
            }
            Found::List(list) => format!("{}\n  {work}", list.pretty(max_solutions)),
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

/// What a search took, for a person.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "statistics"
)]
pub fn work_text(stats: Stats, seconds: f64) -> String {
    let mut parts = vec![time(
        Duration::try_from_secs_f64(seconds).unwrap_or_default(),
    )];
    if stats.nodes > 0 {
        parts.push(format!("{} nodes", count(stats.nodes)));
    }
    // (The speed of a short search says little.)
    if seconds > 0.01 && stats.nodes > 0 {
        let speed = (stats.nodes as f64 / seconds) as u64;
        parts.push(format!("{} nodes/s", count(speed)));
    }
    parts.join(" · ")
}

/// Cubes solved one at a time, with all threads on each.
pub struct OneCube<'a> {
    pub args: &'a Args,
    pub set: Option<&'a GeneratorSet>,
    pub table: Option<&'a str>,
    pub engine: &'a dyn Engine,
    pub lanes: usize,
    pub listing: Option<&'a Options<'a>>,
}

impl OneCube<'_> {
    /// Solve `cube`, of `scramble`, or with `listing` list every solution
    /// within those limits, and print that. Before it, `warmup` is solved.
    /// `watched` is told how to see what the search does.
    pub fn run(
        &self,
        scramble: &str,
        cube: CubieCube,
        warmup: Option<CubieCube>,
        watched: impl FnOnce(Arc<Mutex<Watching>>),
    ) -> anyhow::Result<()> {
        let metric = self.args.metric.metric;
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
            threads: self.args.threads,
            lanes: self.lanes,
            max_active: 1,
            watch: Watch {
                stop: &INTERRUPTED,
                progress: Some(&SEARCHED),
            },
        };
        let search = watch::Search {
            metric,
            generators: self.set.is_some(),
            list: self.listing.is_some(),
            longest: self.listing.and_then(|options| options.max_length).or(god),
            plus: self.listing.and_then(|options| options.plus),
            batch: None,
            at_once: 1,
        };
        let watch = watch::Watch::start(search);
        watched(watch.watching());
        let searched = if let Some(options) = self.listing {
            let done = |i: usize, list: Listing, stats: Stats, seconds: f64| {
                let found = (!list.unsolved(god)).then_some(Found::List(list));
                keep(i, found, stats, seconds);
            };
            log::info!("listing, {metric}, {options:?}");
            self.engine.list(&cubes, run, options, &done)
        } else {
            let done = |i: usize, solution: Option<Solution>, stats: Stats, seconds: f64| {
                keep(i, solution.map(Found::Solution), stats, seconds);
            };
            self.engine.solve(&cubes, run, &done)
        };
        let seconds = watch.end().as_secs_f64();
        searched?;
        let result = result.into_inner().unwrap_or_else(PoisonError::into_inner);
        let Some((found, stats, seconds)) = result else {
            anyhow::ensure!(INTERRUPTED.load(Ordering::SeqCst), "not solved");
            // (Stopped in the search of the cube, not in that of the warm-up.)
            let view = Some(SEARCHED.read()).filter(|view| view.cube == last);
            let view = view.unwrap_or_default();
            let stats = Stats {
                nodes: view.nodes,
                ..Stats::default()
            };
            return self.print_stopped(scramble, excluded(&view, &search), stats, seconds);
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
        self.print(scramble, found, stats, seconds)
    }

    /// Print what was found in `seconds`.
    #[expect(clippy::cast_precision_loss, reason = "statistics")]
    fn print(
        &self,
        scramble: &str,
        found: Found,
        stats: Stats,
        seconds: f64,
    ) -> anyhow::Result<()> {
        let (metric, max_solutions) = (self.args.metric.metric, self.args.max_solutions);
        if self.args.json {
            return self.print_json(scramble, found.report(metric), stats, seconds);
        }
        if screen::is_pretty() {
            let work = paint(Look::Faint, &work_text(stats, seconds));
            screen::print(&found.pretty(metric, max_solutions, &work));
            return Ok(());
        }
        let nodes = stats.nodes as f64 / 1e6;
        screen::print(&format!(
            "{}\ntime     {:.3} ms   ({nodes:.1} M nodes, {:.0} M nodes/s)",
            found.text(metric, max_solutions),
            seconds * 1000.0,
            nodes_per_second(stats, seconds) / 1e6
        ));
        Ok(())
    }

    /// Print that the search was stopped after `seconds`, and has shown that no
    /// solution has at most `excluded` moves.
    fn print_stopped(
        &self,
        scramble: &str,
        excluded: Option<u8>,
        stats: Stats,
        seconds: f64,
    ) -> anyhow::Result<()> {
        let metric = self.args.metric.metric;
        if self.args.json {
            let report = FoundReport::Stopped {
                solution: None,
                stopped: Stopped::Cancelled,
                complete_length: excluded,
                metric,
            };
            return self.print_json(scramble, report, stats, seconds);
        }
        let known = stopped_text(excluded, metric);
        if screen::is_pretty() {
            let work = paint(Look::Faint, &work_text(stats, seconds));
            let stopped = paint(Look::Bad, "stopped");
            screen::print(&format!("  {stopped}: {known} · {work}"));
        } else {
            screen::print(&format!("stopped  {known}"));
        }
        Ok(())
    }

    fn print_json(
        &self,
        scramble: &str,
        found: FoundReport,
        stats: Stats,
        seconds: f64,
    ) -> anyhow::Result<()> {
        // (As precise as the text.)
        let seconds: f64 = format!("{seconds:.6}").parse()?;
        print_json(&OneReport {
            table: self.table,
            generators: self.set.map(GeneratorSet::text),
            threads: self.args.threads,
            lanes: self.lanes,
            scramble,
            found,
            nodes: stats.nodes,
            lookups: stats.lookups,
            seconds,
            ms: seconds * 1000.0,
            nodes_per_second: nodes_per_second(stats, seconds),
        })
    }
}

#[expect(clippy::cast_precision_loss, reason = "statistics")]
fn nodes_per_second(stats: Stats, seconds: f64) -> f64 {
    if seconds > 0.0 {
        stats.nodes as f64 / seconds
    } else {
        0.0
    }
}

/// Solve `scramble` with all threads.
pub fn run_one(args: &Args, scramble: &str, listing: Option<&Options>) -> anyhow::Result<ExitCode> {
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
    if !args.json {
        screen::print(&setting(args, set, table));
        if !screen::is_pretty() {
            screen::print(&format!("scramble {scramble}"));
        }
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
        if listing.is_some() || screen::is_live() {
            catch_interrupt();
        }
        one.run(scramble, cube, warmup, drop)
    })?;
    Ok(final_status(false))
}

/// What solves one cube.
pub fn setting(args: &Args, set: Option<&GeneratorSet>, table: Option<&str>) -> String {
    let threads = args.threads;
    if !screen::is_pretty() {
        let mut lines = vec![format!("table    {}", table.unwrap_or("none"))];
        lines.extend(set.map(|set| format!("generators {}", set.text())));
        lines.push(format!("threads  {threads} (all on this one cube)"));
        return lines.join("\n");
    }
    let mut parts = Vec::new();
    parts.extend(set.map(|set| format!("generators {}", set.text())));
    parts.push(args.metric.metric.long_name().to_string());
    parts.push(table.map_or_else(|| "no table".to_string(), |table| format!("table {table}")));
    parts.push(format!(
        "{threads} thread{}",
        if threads == 1 { "" } else { "s" }
    ));
    paint(Look::Faint, &parts.join(" · "))
}

/// Ask for scrambles on the terminal, and solve each with all threads.
pub fn run_prompt(args: &Args, listing: Option<&Options>) -> anyhow::Result<ExitCode> {
    let set = args.generators()?;
    let set = set.as_ref();
    check_listing(args, set, listing)?;
    let table = args.table(set)?;
    let table = table.as_deref();
    if !args.json {
        screen::print(&setting(args, set, table));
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
                    // (Ctrl-C ends a search, but not the prompt after it.)
                    catch_interrupt();
                    one.run(line.trim(), cube, None, drop)?;
                    release_interrupt();
                    if !args.json {
                        screen::print("");
                    }
                    left -= 1;
                }
                Err(message) => eprintln!("{message}"),
            }
        }
        Ok(ExitCode::SUCCESS)
    })
}
