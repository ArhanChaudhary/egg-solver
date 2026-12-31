//! A cube's solutions up to a length (`--all-optimal`, `--plus`,
//! `--max-length`), as they are printed.

use crate::engine::Solution;
use crate::{length_mark, length_text, Args};
use egg_solver::cli::screen::{paint, Look};
use egg_solver::cli::BadInput;
use egg_solver::generators::search::MAX_LENGTH;
use egg_solver::generators::set::GeneratorSet;
use egg_solver::metric::Metric;
use egg_solver::solutions::{Options, Solutions, Stopped};
use egg_solver::solver::Stats;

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
    pub fn lines(&self, i: usize, stats: Stats, seconds: f64, options: &Options) -> String {
        let optimal = self
            .optimal
            .map_or_else(|| "-".to_string(), |optimal| optimal.to_string());
        let mut lines = vec![format!(
            "solutions {i} {} {optimal} {} {} {seconds:.6}",
            self.count, self.max_length, stats.nodes
        )];
        let complete = self.complete_length;
        if self.truncated {
            lines.push(format!(
                "truncated {i} {} {complete}",
                options.max_solutions
            ));
        }
        if let Some(stopped) = self.stopped {
            lines.push(format!("stopped {i} {} {complete}", stopped.name()));
        }
        lines.extend(self.solutions.iter().map(|solution| {
            let Solution { moves, length, .. } = solution;
            format!(
                "solution {i} {length} {moves}{}",
                length_mark(self.metric, *length)
            )
        }));
        lines.join("\n")
    }

    /// The text lines of one cube (`OUTPUT_HELP`): the optimal length, how
    /// many solutions are listed up to which length (and whether there are
    /// more, or the search was stopped), then the solutions under a line per
    /// length.
    pub fn text(&self, max_solutions: usize) -> String {
        let limit = length_text(self.metric, usize::from(self.max_length));
        let mut lines = vec![
            format!("optimal  {}", self.optimal_text()),
            format!(
                "listed   {} of at most {limit} (verified)",
                solutions(self.count)
            ),
        ];
        lines.extend(self.cut_text(max_solutions));
        self.for_each_length(|length, count, moves| {
            lines.push(format!("{length}: {}", solutions(count)));
            lines.extend(moves.iter().map(|moves| format!("  {moves}")));
        });
        lines.join("\n")
    }

    /// The same for a person.
    pub fn pretty(&self, max_solutions: usize) -> String {
        let mut lines = Vec::new();
        self.for_each_length(|length, count, moves| {
            let is_optimal = lines.is_empty() && self.optimal.is_some();
            let optimal = if is_optimal { ", optimal" } else { "" };
            let heading = format!("{length}{optimal}: {}", solutions(count));
            lines.push(format!("  {}", paint(Look::Strong, &heading)));
            let look = if is_optimal { Look::Good } else { Look::Strong };
            lines.extend(
                moves
                    .iter()
                    .map(|moves| format!("  {}", paint(look, moves))),
            );
        });
        if self.optimal.is_none() {
            lines.push(format!(
                "  the shortest solution has {}",
                self.optimal_text()
            ));
        }
        let cut = self.cut_text(max_solutions);
        lines.extend(cut.map(|cut| format!("  {}", paint(Look::Bad, &cut))));
        lines.join("\n")
    }

    /// The optimal length. (A stopped search knows less: the lengths it
    /// completed.)
    fn optimal_text(&self) -> String {
        let text = |length: u8| length_text(self.metric, usize::from(length));
        match self.optimal {
            Some(optimal) => text(optimal),
            None if self.stopped.is_some() => format!("more than {}", text(self.complete_length)),
            None => format!("more than {}", text(self.max_length)),
        }
    }

    /// Why solutions may be missing, if they may.
    fn cut_text(&self, max_solutions: usize) -> Option<String> {
        let why = match self.stopped {
            _ if self.truncated => {
                format!("truncated: there are more than {max_solutions} (--max-solutions)")
            }
            Some(Stopped::Time) => "stopped: the time limit was reached".to_string(),
            Some(Stopped::Cancelled) => "stopped: cancelled".to_string(),
            None => return None,
        };
        let complete = length_text(self.metric, usize::from(self.complete_length));
        Some(format!("{why}; complete up to {complete}"))
    }

    /// Call `tell` with each length, how many solutions have it, and those.
    fn for_each_length(&self, mut tell: impl FnMut(&str, usize, &[&str])) {
        let mut solutions = self.solutions.iter();
        for &LengthCount { length, count } in &self.by_length {
            let moves = solutions.by_ref().take(count);
            let moves: Vec<&str> = moves.map(|solution| solution.moves.as_str()).collect();
            tell(&length_text(self.metric, length), count, &moves);
        }
    }
}

fn solutions(count: usize) -> String {
    format!("{count} solution{}", if count == 1 { "" } else { "s" })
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
