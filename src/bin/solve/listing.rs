//! A cube's solutions up to a length (`--all-optimal`, `--plus`,
//! `--max-length`), as they are printed.

use crate::engine::Solution;
use crate::{length_mark, length_text, Args};
use egg_solver::cli::BadInput;
use egg_solver::generators::search::MAX_LENGTH;
use egg_solver::generators::set::GeneratorSet;
use egg_solver::metric::Metric;
use egg_solver::solutions::{Options, Solutions, Stopped};
use egg_solver::solver::Stats;
use std::io::Write;

/// The number of solutions of a length, in JSON.
#[derive(serde::Serialize)]
pub struct LengthCount {
    length: usize,
    count: usize,
}

/// A cube's solutions up to a length, in JSON (`Line::Solutions`,
/// `FoundReport`); lengths in the metric of the search.
#[derive(serde::Serialize)]
pub struct Listing {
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
    pub solutions: Vec<Solution>,
}

impl Listing {
    /// `list`, each solution as `printed`.
    pub fn new<M>(
        list: &Solutions<M>,
        metric: Metric,
        printed: impl Fn(&[M]) -> Solution,
    ) -> Listing {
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
    pub fn unsolved(&self, god: Option<u8>) -> bool {
        let is_complete = god.is_some_and(|god| self.max_length >= god) && self.stopped.is_none();
        self.optimal.is_none() && is_complete
    }

    /// Whether the list is right as far as can be checked here: every solution
    /// solves the cube, and there is one if there must be.
    pub fn ok(&self, god: Option<u8>) -> bool {
        self.solutions.iter().all(|solution| solution.ok) && !self.unsolved(god)
    }

    /// The text lines of the list of cube `i` (`OUTPUT_HELP`): `solutions`,
    /// `truncated` or `stopped` if it is, and a `solution` line each.
    pub fn write(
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
    pub fn print(&self, max_solutions: usize) {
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
pub fn god(metric: Metric, set: Option<&GeneratorSet>) -> Option<u8> {
    set.is_none().then(|| metric.max_target())
}

/// Check the limits of `listing` against the longest solutions searched for
/// (`--max-length` above them is refused).
pub fn check_listing(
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
