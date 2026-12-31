//! What the search is doing, on the terminal while it runs: a line for each
//! length that is done, and live lines about the current one.

use crate::length_text;
use egg_solver::cli::estimate::Estimator;
use egg_solver::cli::progress::Live;
use egg_solver::cli::screen::{self, bar, count, paint, rough_time, time, Look};
use egg_solver::metric::Metric;
use egg_solver::progress::{Depth, Progress, View};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How far the running search is.
pub static SEARCHED: Progress = Progress::new();

/// The cubes that wait for the running one, and those that are solved.
pub static WAITING: AtomicUsize = AtomicUsize::new(0);
pub static SOLVED: AtomicUsize = AtomicUsize::new(0);

/// Lengths that take less are told in one line.
const SHORT: Duration = Duration::from_millis(50);

/// What is searched for.
#[derive(Clone, Copy, Debug)]
pub struct Search {
    pub metric: Metric,
    /// With generators, not the face turns.
    pub generators: bool,
    /// For all solutions, not one.
    pub list: bool,
    /// The longest solutions searched for, if that is known.
    pub longest: Option<u8>,
    /// How many moves more than an optimal solution those have at most.
    pub plus: Option<u8>,
    /// How many cubes there are, if they are not told of one by one.
    pub batch: Option<usize>,
    /// How many cubes are solved at a time.
    pub at_once: usize,
}

/// A search that is watched.
pub struct Watching {
    search: Search,
    estimator: Estimator,
    began: Instant,
    cube: usize,
    /// How many lengths were told.
    told: usize,
}

/// Watches a search until it is dropped.
pub struct Watch {
    watching: Arc<Mutex<Watching>>,
    live: Option<Live>,
}

fn locked(watching: &Mutex<Watching>) -> MutexGuard<'_, Watching> {
    watching.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Watch {
    /// Watch `search`, which starts now.
    pub fn start(search: Search) -> Watch {
        SEARCHED.clear();
        SOLVED.store(0, Ordering::Relaxed);
        let watching = Arc::new(Mutex::new(Watching::new(search)));
        let shown = Arc::clone(&watching);
        // (Without a terminal the lengths are logged.)
        let live = Live::start(log::log_enabled!(log::Level::Info), move || {
            let mut watching = locked(&shown);
            let view = SEARCHED.read();
            watching.tell_lengths(&view);
            watching.lines(&view, Instant::now())
        });
        Watch {
            watching,
            live: Some(live),
        }
    }

    pub fn watching(&self) -> Arc<Mutex<Watching>> {
        Arc::clone(&self.watching)
    }

    /// The search is over; returns how long it took.
    pub fn end(mut self) -> Duration {
        let mut watching = locked(&self.watching);
        let took = watching.began.elapsed();
        watching.tell_lengths(&SEARCHED.read());
        drop(watching);
        self.live = None;
        took
    }
}

/// The live lines of `watching`, as they are now.
pub fn lines_now(watching: &Mutex<Watching>) -> Vec<String> {
    locked(watching).lines(&SEARCHED.read(), Instant::now())
}

/// The longest length of which `search` has shown that no solution has it, or a
/// shorter one.
pub fn excluded(view: &View, search: &Search) -> Option<u8> {
    let (current, before) = view.depths.split_last()?;
    let lengths = u8::try_from(current.lengths).unwrap_or(u8::MAX);
    let bound = || {
        let step = search.step();
        current.target.saturating_sub(lengths.saturating_mul(step))
    };
    let excluded = before.last().map_or_else(bound, |last| last.target);
    Some(excluded).filter(|&length| length > 0)
}

impl Search {
    /// How far the lengths that are tried are apart. (All solutions of a cube
    /// have the same parity in QTM and CW. That of generators may not.)
    fn step(&self) -> u8 {
        let has_parity = !self.generators && matches!(self.metric, Metric::Qtm | Metric::Cw);
        1 + u8::from(has_parity)
    }
}

impl Watching {
    fn new(search: Search) -> Watching {
        Watching {
            search,
            estimator: Estimator::new((!search.generators).then_some(search.metric)),
            began: Instant::now(),
            cube: 0,
            told: 0,
        }
    }

    /// Print a line for each length that ended since the last call.
    fn tell_lengths(&mut self, view: &View) {
        if view.cube != self.cube {
            (self.cube, self.told) = (view.cube, 0);
        }
        if self.search.batch.is_some() {
            return;
        }
        for line in self.lengths(view) {
            if screen::is_live() {
                screen::note(&line);
            } else {
                log::info!("{}", line.trim());
            }
        }
    }

    /// Those lines. The first lengths are told together once one takes long.
    fn lengths(&mut self, view: &View) -> Vec<String> {
        let ended = view.depths.windows(2).map(|two| (two[0], two[1]));
        let ended: Vec<(Depth, Depth)> = ended.collect();
        let mut lines = Vec::new();
        while let Some(untold) = ended.get(self.told..).filter(|untold| !untold.is_empty()) {
            let is_long = |(depth, next): &(Depth, Depth)| next.began - depth.began >= SHORT;
            let first_long = untold.iter().position(is_long);
            let n = match (self.told, first_long) {
                (0, None) => break,
                (0, Some(short @ 1..)) => short,
                _ => 1,
            };
            if let (Some((from, _)), Some((last, to))) = (untold.first(), untold.get(n - 1)) {
                let together = self.told == 0 && (n > 1 || last.lengths > 1);
                lines.push(length_line(from, last, to, together));
            }
            self.told += n;
        }
        lines
    }

    /// The live lines.
    fn lines(&mut self, view: &View, now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(cubes) = self.search.batch {
            lines.push(self.batch_line(cubes, now));
        }
        if self.search.at_once == 1 {
            lines.extend(self.length_lines(view, now));
        }
        match WAITING.load(Ordering::Relaxed) {
            0 => {}
            1 => lines.push(paint(Look::Faint, "  1 cube waits")),
            n => lines.push(paint(Look::Faint, &format!("  {n} cubes wait"))),
        }
        lines
    }

    /// How many cubes are solved.
    #[expect(clippy::cast_precision_loss, reason = "a share")]
    fn batch_line(&self, cubes: usize, now: Instant) -> String {
        let solved = SOLVED.load(Ordering::Relaxed);
        let elapsed = now - self.began;
        let share = solved as f64 / cubes.max(1) as f64;
        let left = if solved == 0 {
            String::new()
        } else {
            let left = elapsed.mul_f64((1.0 - share) / share);
            format!(", about {} left", rough_time(left))
        };
        let elapsed = format!("  {}{left}", time(elapsed));
        let bar = bar(share, 24);
        format!(
            "  {solved} of {cubes} solved  {bar}{}",
            paint(Look::Faint, &elapsed)
        )
    }

    /// How much longer the next length is: as the last one was, or as usual.
    fn next_step(&self, view: &View) -> u8 {
        match view.depths.as_slice() {
            [.., before, last] => last.target.saturating_sub(before.target).max(1),
            _ => self.search.step(),
        }
    }

    /// Whether solutions of `next` moves are searched for if none are found
    /// before, or if all are to be listed.
    fn goes_on(&self, view: &View, next: u8) -> bool {
        let of_optimal = optimal(view).zip(self.search.plus);
        let limits = [
            self.search.longest,
            of_optimal.map(|(optimal, plus)| optimal.saturating_add(plus)),
        ];
        limits.into_iter().flatten().all(|limit| next <= limit)
    }

    /// What is known of the current length, and of the search.
    fn length_lines(&mut self, view: &View, now: Instant) -> Vec<String> {
        let elapsed = time(now - self.began);
        let (Some(depth), Some(estimate)) = (view.depths.last(), self.estimator.update(view, now))
        else {
            return vec![format!("  starting  {}", paint(Look::Faint, &elapsed))];
        };
        let left = match estimate.left {
            Some(_) if estimate.share >= 0.99 => "nearly done".to_string(),
            // (One solution is found before all of its length is searched.)
            Some(left) if !self.search.list => format!("up to {} left", rough_time(left)),
            Some(left) => format!("about {} left", rough_time(left)),
            None => "searching".to_string(),
        };
        let current = format!(
            "  depth {:>2}  {} {:3.0}%  {left}",
            depth.target,
            bar(estimate.share, 24),
            100.0 * estimate.share,
        );
        let mut about = vec![
            elapsed,
            format!("{} nodes", count(view.nodes)),
            format!("{} nodes/s", count(rounded(estimate.speed))),
        ];
        if self.search.list && view.listed > 0 {
            about.push(format!("{} found", view.listed));
        }
        let next = depth.target.saturating_add(self.next_step(view));
        if let Some(time) = estimate.next.filter(|_| self.goes_on(view, next)) {
            let when = if self.search.list {
                "then"
            } else {
                "if none, then"
            };
            about.push(format!("{when} depth {next}, about {}", rough_time(time)));
        }
        vec![
            current,
            paint(Look::Faint, &format!("  {}", about.join(" · "))),
        ]
    }
}

/// The line of the lengths `from` to `last`, which ended when `next` began.
fn length_line(from: &Depth, last: &Depth, next: &Depth, together: bool) -> String {
    let name = if together { "up to" } else { "depth" };
    let listed = next.listed_before - from.listed_before;
    let found = match listed {
        0 => paint(Look::Faint, "no solution"),
        1 => "1 solution".to_string(),
        n => format!("{n} solutions"),
    };
    format!(
        "  {name} {:>2}  {:>12}  {:>7} nodes  {found}",
        last.target,
        time(next.began - from.began),
        count(next.nodes_before - from.nodes_before),
    )
}

/// The length of the first solutions listed.
fn optimal(view: &View) -> Option<u8> {
    let after = view.depths.iter().skip(1).map(|next| next.listed_before);
    let mut listed = view.depths.iter().zip(after.chain([view.listed]));
    let (depth, _) = listed.find(|&(_, listed)| listed > 0)?;
    Some(depth.target)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "nodes per second"
)]
fn rounded(speed: f64) -> u64 {
    speed.max(0.0) as u64
}

/// What to say of a search for one solution that was stopped, and has shown that
/// none has at most `excluded` moves.
pub fn stopped_text(excluded: Option<u8>, metric: Metric) -> String {
    match excluded {
        Some(length) => {
            let length = length_text(metric, usize::from(length));
            format!("no solution of {length} or fewer")
        }
        None => "nothing found".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: Search = Search {
        metric: Metric::Htm,
        generators: false,
        list: false,
        longest: Some(20),
        plus: None,
        batch: None,
        at_once: 1,
    };

    /// A search whose lengths from 14 on take these milliseconds, a million
    /// nodes each.
    fn view(milliseconds: &[u64]) -> View {
        let start = Instant::now();
        let mut began = start;
        let mut depths = Vec::new();
        for (target, more) in (14..).zip(milliseconds) {
            depths.push(Depth {
                target,
                lengths: 1,
                began,
                nodes_before: (u64::from(target) - 14) * 1_000_000,
                listed_before: 0,
            });
            began += Duration::from_millis(*more);
        }
        let nodes = milliseconds.len() as u64 * 1_000_000;
        View {
            depths,
            nodes,
            ..View::default()
        }
    }

    #[test]
    fn short_lengths_are_told_together() {
        let mut watching = Watching::new(ONE);
        let none: Vec<String> = Vec::new();
        assert_eq!(watching.lengths(&view(&[1, 5, 0])), none);
        let lines = watching.lengths(&view(&[1, 5, 70, 0]));
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("  up to 15       6.00 ms   2.00 M nodes"));
        assert!(lines[1].starts_with("  depth 16       70.0 ms   1.00 M nodes"));
        assert_eq!(watching.lengths(&view(&[1, 5, 70, 0])), none);
        assert_eq!(watching.lengths(&view(&[1, 5, 70, 900, 0])).len(), 1);
    }

    #[test]
    fn a_stopped_search_tells_what_it_showed() {
        let text = |view: &View| stopped_text(excluded(view, &ONE), Metric::Htm);
        assert_eq!(text(&view(&[1, 5, 0])), "no solution of 15 moves or fewer");
        assert_eq!(text(&view(&[1])), "no solution of 13 moves or fewer");
        assert_eq!(text(&View::default()), "nothing found");
        let mut first_pass = view(&[1]);
        first_pass.depths[0].lengths = 4;
        assert_eq!(text(&first_pass), "no solution of 10 moves or fewer");
        let qtm = Search {
            metric: Metric::Qtm,
            ..ONE
        };
        assert_eq!(excluded(&first_pass, &qtm), Some(6));
    }

    /// A list ends at its limits.
    #[test]
    fn the_next_length_is_within_the_limits() {
        let mut view = view(&[1, 5, 70, 0]);
        let goes_on = |view: &View, plus: Option<u8>, longest: Option<u8>| {
            let search = Search {
                list: true,
                plus,
                longest,
                ..ONE
            };
            Watching::new(search).goes_on(view, 18)
        };
        assert!(goes_on(&view, Some(1), Some(18)) && !goes_on(&view, None, Some(17)));
        view.listed = 3;
        assert!(goes_on(&view, Some(1), None) && !goes_on(&view, Some(0), None));
        view.depths[3].listed_before = 2;
        assert!(goes_on(&view, Some(2), None) && !goes_on(&view, Some(1), None));
    }

    #[test]
    fn live_lines() {
        let mut watching = Watching::new(ONE);
        let view = view(&[1, 5, 70, 0]);
        let lines = watching.lines(&view, Instant::now() + Duration::from_secs(1));
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("  depth 17  "), "{lines:?}");
        assert!(lines[1].contains("4.00 M nodes") && lines[1].contains("if none, then depth 18"));
        let mut watching = Watching::new(Search {
            batch: Some(8),
            at_once: 8,
            ..ONE
        });
        let lines = watching.lines(&view, Instant::now());
        assert!(lines.len() == 1 && lines[0].starts_with("  0 of 8 solved"));
    }
}
