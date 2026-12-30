//! What the plain recursive searches of ATM and CW (`atm::reference`,
//! `cw::reference`) share: the iterations over the target length, the
//! solutions found, and when to give up.

use crate::cubie::CubieCube;
use crate::simd::Cube;
use crate::solutions::{Collector, Options, Solutions, Stopped};
use crate::solver::{Solver, Stats};
use crate::symstart::SymFilter;
use std::time::Instant;

/// Lookups between two looks at the clock and the cancel flag.
const LOOKUPS_PER_CHECK: u64 = 4096;

/// The search ends: a solution was found, or the list is to stop.
pub(crate) struct End;

/// A search of a cube, given its two sides and their bounds, for solutions of
/// a target length.
type SearchRoot = fn(&mut Search, [Cube; 2], [u8; 2], u8) -> Result<(), End>;

/// How a metric searches.
pub(crate) struct Method {
    /// The two sides of the search of a cube.
    pub(crate) sides: fn(Cube) -> [Cube; 2],
    pub(crate) search: SearchRoot,
}

impl Method {
    /// `Solver::solve`.
    pub(crate) fn solve(&self, solver: &Solver, cube: &CubieCube) -> (Option<Vec<u8>>, Stats) {
        let cube = Cube::from_cubie(cube);
        if cube.is_solved() {
            return (Some(vec![]), Stats::default());
        }
        let mut run = Search::new(solver, None);
        run.iterate(self, cube);
        (run.found, run.stats)
    }

    /// `Solver::all_solutions`.
    pub(crate) fn all(
        &self,
        solver: &Solver,
        cube: &CubieCube,
        options: &Options,
    ) -> (Solutions, Stats) {
        let cube = Cube::from_cubie(cube);
        let no_moves = || Collector::solved(solver.metric(), options);
        if cube.is_solved() {
            return (no_moves(), Stats::default());
        }
        let mut run = Search::new(solver, Some(options));
        run.iterate(self, cube);
        let list = run.collector.map_or_else(no_moves, Collector::finish);
        (list, run.stats)
    }
}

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
    /// A search for one solution, or for all within the limits of `options`.
    fn new(solver: &'s Solver<'a>, options: Option<&'s Options<'s>>) -> Self {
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

    /// Search `cube` for every target from its first on.
    fn iterate(&mut self, method: &Method, cube: Cube) {
        let cubes = (method.sides)(cube);
        let bounds = cubes.map(|cube| self.solver.lower_bound(cube));
        let mut target = self.solver.first_target(cube, bounds[0], bounds[1]);
        let step = self.solver.target_step();
        if let Some(collector) = &mut self.collector {
            collector.start(target);
        }
        loop {
            let limit = match &self.collector {
                Some(collector) => collector.limit(),
                None => self.solver.max_target(),
            };
            if target > limit || (method.search)(self, cubes, bounds, target).is_err() {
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
}
