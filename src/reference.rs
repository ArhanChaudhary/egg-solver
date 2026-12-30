//! What the plain recursive searches of ATM and CW (`atm::reference`,
//! `cw::reference`) share: the iterations over the target length, the
//! solutions found, and when to give up.

use crate::simd::Cube;
use crate::solutions::{Collector, Options, Solutions, Stopped};
use crate::solver::{Solver, Stats};
use crate::symstart::SymFilter;
use std::time::Instant;

/// Lookups between two looks at the clock and the cancel flag.
const LOOKUPS_PER_CHECK: u64 = 4096;

/// The solutions wanted: one, or all of some lengths.
#[derive(Clone, Copy)]
pub(crate) enum Record<'o> {
    One,
    All(&'o Options<'o>),
}

/// The search ends: a solution was found, or the list is to stop.
pub(crate) struct End;

/// The search of one cube.
pub(crate) struct Search<'s, 'a> {
    solver: &'s Solver<'a>,
    /// The moves made on each side.
    pub(crate) path: [Vec<u8>; 2],
    pub(crate) stats: Stats,
    found: Option<Vec<u8>>,
    collector: Option<Collector>,
    options: Option<&'s Options<'s>>,
    started: Instant,
    next_check: u64,
}

impl<'s, 'a> Search<'s, 'a> {
    pub(crate) fn new(solver: &'s Solver<'a>, record: Record<'s>) -> Self {
        let options = match record {
            Record::One => None,
            Record::All(options) => Some(options),
        };
        Search {
            solver,
            path: [Vec::new(), Vec::new()],
            stats: Stats::default(),
            found: None,
            // (No job is dropped here: nothing to add to a solution.)
            collector: options
                .map(|options| Collector::new(solver.metric(), options, SymFilter::NONE)),
            options,
            started: Instant::now(),
            next_check: 0,
        }
    }

    /// A lower bound on the distance of `cube`.
    pub(crate) fn bound(&mut self, cube: Cube) -> u8 {
        self.stats.lookups += 1;
        self.solver.lower_bound(cube)
    }

    /// `End` if the search is out of time, or cancelled.
    pub(crate) fn check_limits(&mut self) -> Result<(), End> {
        let (Some(options), Some(collector)) = (self.options, &mut self.collector) else {
            return Ok(());
        };
        if self.stats.lookups < self.next_check {
            return Ok(());
        }
        self.next_check = self.stats.lookups + LOOKUPS_PER_CHECK;
        let late = |limit| self.started.elapsed() >= limit;
        let reason = if options.cancelled() {
            Stopped::Cancelled
        } else if options.time_limit.is_some_and(late) {
            Stopped::Time
        } else {
            return Ok(());
        };
        if collector.stop(reason) {
            Err(End)
        } else {
            Ok(())
        }
    }

    /// Keep a solution. `End` if no more are wanted.
    pub(crate) fn record(&mut self, solution: Vec<u8>) -> Result<(), End> {
        let goes_on = if let Some(collector) = &mut self.collector {
            collector.offer(&solution)
        } else {
            self.found = Some(solution);
            false
        };
        if goes_on {
            Ok(())
        } else {
            Err(End)
        }
    }

    /// Run `search` for every target from `first` on.
    pub(crate) fn iterate(
        &mut self,
        first: u8,
        mut search: impl FnMut(&mut Self, u8) -> Result<(), End>,
    ) {
        let step = self.solver.target_step();
        let mut target = first;
        if let Some(collector) = &mut self.collector {
            collector.start(target);
        }
        loop {
            let limit = match &self.collector {
                Some(collector) => collector.limit(),
                None => self.solver.max_target(),
            };
            if target > limit || search(self, target).is_err() {
                return;
            }
            if let Some(collector) = &mut self.collector {
                if !collector.iteration_done(target, step) {
                    return;
                }
            }
            target += step;
        }
    }

    /// The solution found, if any.
    pub(crate) fn one(self) -> (Option<Vec<u8>>, Stats) {
        (self.found, self.stats)
    }

    /// The solutions found, for `options`.
    pub(crate) fn all(self, options: &Options) -> (Solutions, Stats) {
        let list = match self.collector {
            Some(collector) => collector.finish(),
            None => Collector::solved(self.solver.metric(), options),
        };
        (list, self.stats)
    }

    /// `all` for the solved cube.
    pub(crate) fn solved(solver: &Solver, options: &Options) -> (Solutions, Stats) {
        let list = Collector::solved(solver.metric(), options);
        (list, Stats::default())
    }
}
