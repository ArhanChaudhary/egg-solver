//! How long a search still takes.
//!
//! A length takes a number of nodes that is the one of the length before times
//! a growth, which changes little from one to the next, and nodes are visited
//! at a steady rate. (The share of the jobs that are taken says less: the
//! longest jobs come first, in some metrics by far.)

use crate::metric::Metric;
use crate::progress::View;
use std::time::{Duration, Instant};

/// A search as it is seen now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Estimate {
    /// The share of the current length that is searched, 0 to 1.
    pub share: f64,
    /// The time left until all of it is, if it can be told.
    pub left: Option<Duration>,
    /// The time that the length after it takes.
    pub next: Option<Duration>,
    /// Nodes per second.
    pub speed: f64,
}

/// Estimates the time that a search takes from how it goes.
#[derive(Clone, Debug)]
pub struct Estimator {
    /// The growth in the metric, if it is known: that of the face turns.
    usual: Option<f64>,
    /// How many lengths there were at the last call, and the share shown then:
    /// it does not go back.
    shown: (usize, f64),
}

/// Fewer nodes than these say nothing about the growth.
const FEW: f64 = 20_000.0;

impl Estimator {
    /// For a search with the face turns in `metric`, or with generators (none).
    #[must_use]
    pub fn new(metric: Option<Metric>) -> Estimator {
        // (Measured on random cubes with h4; of two moves at once in QTM and CW.)
        let usual = metric.map(|metric| match metric {
            Metric::Htm => 14.0,
            Metric::Qtm => 100.0,
            Metric::Atm | Metric::Cw => 30.0,
            Metric::Stm => 19.0,
        });
        Estimator {
            usual,
            shown: (0, 0.0),
        }
    }

    /// How many times the nodes of a length those of the next are.
    fn growth(&self, nodes: &[f64], first_pass: bool) -> Option<f64> {
        let measured = match nodes {
            [.., before, last] if *before >= FEW && !first_pass => Some(last / before),
            _ => None,
        };
        match (measured, self.usual) {
            (Some(measured), Some(usual)) => Some(measured.clamp(usual / 3.0, usual * 3.0)),
            (Some(measured), None) => Some(measured.max(1.0)),
            (None, usual) => usual,
        }
    }

    /// What `view`, read at `now`, says. (None before the first length.)
    #[expect(clippy::cast_precision_loss, reason = "an estimate")]
    pub fn update(&mut self, view: &View, now: Instant) -> Option<Estimate> {
        let (first, current) = (view.depths.first()?, view.depths.last()?);
        let seconds = |from: Instant| now.saturating_duration_since(from).as_secs_f64();
        // The nodes of the lengths before, and of the current one so far.
        let steps = view.depths.windows(2);
        let finished: Vec<f64> = steps
            .map(|two| two[1].nodes_before.saturating_sub(two[0].nodes_before) as f64)
            .collect();
        let nodes = view.nodes.saturating_sub(current.nodes_before) as f64;
        // (A length that has just begun has not told much yet.)
        let elapsed = seconds(current.began);
        let speed = if elapsed > 0.5 {
            nodes / elapsed
        } else {
            view.nodes as f64 / seconds(first.began).max(1e-6)
        };
        let first_pass = view
            .depths
            .iter()
            .rev()
            .take(3)
            .any(|depth| depth.lengths > 1);
        let growth = self.growth(&finished, first_pass);
        let expected = growth
            .zip(finished.last())
            .map(|(growth, last)| growth * last);
        let whole = expected_nodes(expected, nodes, view);
        let (depths, shown) = self.shown;
        let shown = if depths == view.depths.len() {
            shown
        } else {
            0.0
        };
        let share = whole.map_or(view.done, |whole| nodes / whole.max(1.0));
        let share = share.clamp(shown, 0.99_f64.max(shown));
        self.shown = (view.depths.len(), share);
        let time = |nodes: f64| {
            (speed > 0.0)
                .then(|| Duration::try_from_secs_f64(nodes.max(0.0) / speed).ok())
                .flatten()
        };
        let next = whole.zip(growth).map(|(whole, growth)| whole * growth);
        Some(Estimate {
            share,
            left: whole.and_then(|whole| time(whole - nodes)),
            next: next.and_then(time),
            speed,
        })
    }
}

/// All the nodes of the current length of `view`: `expected` from the lengths
/// before, `nodes` of them visited.
fn expected_nodes(expected: Option<f64>, nodes: f64, view: &View) -> Option<f64> {
    // If the jobs left were as long as those before, which are longer.
    let at_most = |share: f64, least: f64| (share >= least && nodes > 0.0).then(|| nodes / share);
    // (Each lane takes a job at once: at the start, few of those taken are done.)
    let done = view.done.min(view.taken);
    let Some(expected) = expected else {
        return at_most(done, 0.1);
    };
    let least = at_most(view.taken, 0.02).map_or(nodes, |most| nodes + 0.15 * (most - nodes));
    let most = at_most(done, 0.02).unwrap_or(f64::INFINITY);
    Some(expected.max(least).min(most))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::Depth;

    /// A search at 100 M nodes/s with this many M nodes in the lengths before,
    /// `nodes` in the current one.
    fn view(finished: &[u64], nodes: u64, taken: f64) -> (View, Instant) {
        let start = Instant::now();
        let mut before = 0;
        let mut depths = Vec::new();
        for (target, more) in (10..).zip(finished.iter().chain([&0])) {
            depths.push(Depth {
                target,
                lengths: 1,
                began: start + Duration::from_millis(before * 10),
                nodes_before: before * 1_000_000,
                listed_before: 0,
            });
            before += more;
        }
        let nodes = before + nodes;
        let view = View {
            cube: 0,
            depths,
            taken,
            done: taken,
            nodes: nodes * 1_000_000,
            listed: 0,
        };
        (view, start + Duration::from_millis(nodes * 10))
    }

    fn close(duration: Option<Duration>, seconds: f64) -> bool {
        duration.is_some_and(|time| (time.as_secs_f64() / seconds - 1.0).abs() < 0.01)
    }

    #[test]
    fn a_length_is_estimated_from_those_before() {
        let mut estimator = Estimator::new(Some(Metric::Htm));
        // 10, 100 and then 1000 M nodes, of which 250 are visited.
        let (view, now) = view(&[10, 100], 250, 0.2);
        let estimate = estimator.update(&view, now).unwrap();
        assert!((estimate.share - 0.25).abs() < 0.01, "{estimate:?}");
        assert!(
            close(estimate.left, 7.5) && close(estimate.next, 100.0),
            "{estimate:?}"
        );
        assert!((estimate.speed / 1e8 - 1.0).abs() < 0.01, "{estimate:?}");
    }

    #[test]
    fn the_usual_growth_and_the_jobs_stand_in() {
        let mut estimator = Estimator::new(Some(Metric::Htm));
        let (one, now) = view(&[100], 140, 0.1);
        let estimate = estimator.update(&one, now).unwrap();
        assert!(close(estimate.left, 12.6), "{estimate:?}");
        // Generators: only what is measured, or the jobs.
        let mut estimator = Estimator::new(None);
        let (one, now) = view(&[100], 60, 0.01);
        let estimate = estimator.update(&one, now).unwrap();
        assert_eq!((estimate.left, estimate.next), (None, None));
        let (one, now) = view(&[100], 100, 0.5);
        let estimate = estimator.update(&one, now).unwrap();
        assert!(close(estimate.left, 1.0), "{estimate:?}");
    }

    /// The jobs that all lanes take when a length starts are not done yet.
    #[test]
    fn the_first_jobs_taken_say_nothing() {
        let (mut view, now) = view(&[10, 100], 20, 0.03);
        view.done = 0.001;
        let mut estimator = Estimator::new(Some(Metric::Htm));
        let estimate = estimator.update(&view, now).unwrap();
        assert!(close(estimate.left, 9.8), "{estimate:?}");
    }

    /// A length that has more nodes than expected goes on, and the share shown
    /// neither goes back nor ends.
    #[test]
    fn the_share_only_grows() {
        let mut estimator = Estimator::new(Some(Metric::Htm));
        let mut last = 0.0;
        for (nodes, taken) in [(0, 0.0), (500, 0.4), (1100, 0.6), (1500, 0.8), (1900, 1.0)] {
            let (view, now) = view(&[10, 100], nodes, taken);
            let estimate = estimator.update(&view, now).unwrap();
            assert!(
                estimate.share >= last && estimate.share < 1.0,
                "{estimate:?}"
            );
            last = estimate.share;
        }
        let (next, now) = view(&[10, 100, 1900], 10, 0.0);
        assert!(estimator.update(&next, now).unwrap().share < 0.01);
        assert_eq!(estimator.update(&View::default(), now), None);
    }
}
