//! The plain recursive search, one cube at a time: the reference of `lane`,
//! and what `Solver::solve` runs in ATM.

use super::moves::{apply, axis_moves, premove_inverse, CLASS_MOVES, PER_AXIS};
use super::{choose_side, last_move, solution, CLASS_MOVE, NORMAL, NO_AXIS};
use crate::cubie::CubieCube;
use crate::simd::Cube;
use crate::solutions::{Collector, Options, Solutions, Stopped};
use crate::solver::{Solver, Stats};
use std::time::Instant;

/// Lookups between two looks at the clock and the cancel flag.
const LOOKUPS_PER_CHECK: u64 = 4096;

/// A node: the cube and its inverse, their bounds (at most the moves left)
/// and the axis last turned on each.
#[derive(Clone, Copy)]
struct Node {
    cubes: [Cube; 2],
    bounds: [u8; 2],
    last: [u8; 2],
}

/// A search for one solution, or (`collector`) for all of a length.
struct Search<'s, 'a> {
    solver: &'s Solver<'a>,
    /// The moves made on each side.
    path: [Vec<u8>; 2],
    stats: Stats,
    found: Option<Vec<u8>>,
    collector: Option<Collector>,
    options: Option<&'s Options<'s>>,
    started: Instant,
    next_check: u64,
}

impl Search<'_, '_> {
    /// A lower bound on the distance of `cube`.
    fn bound(&mut self, cube: Cube) -> u8 {
        self.stats.lookups += 1;
        self.solver.lower_bound(cube)
    }

    /// Whether to stop: out of time, or cancelled.
    fn give_up(&mut self) -> bool {
        let (Some(options), Some(collector)) = (self.options, &mut self.collector) else {
            return false;
        };
        if self.stats.lookups < self.next_check {
            return false;
        }
        self.next_check = self.stats.lookups + LOOKUPS_PER_CHECK;
        let late = |limit| self.started.elapsed() >= limit;
        let reason = if options.cancelled() {
            Stopped::Cancelled
        } else if options.time_limit.is_some_and(late) {
            Stopped::Time
        } else {
            return false;
        };
        collector.stop(reason)
    }

    /// The path of the current node and then `last` solves the cube: keep
    /// it. Returns whether the search ends.
    fn record(&mut self, last: u8) -> bool {
        let [normal, inverse] = &self.path;
        let solution = solution(&[normal, &[last][..]].concat(), inverse);
        if let Some(collector) = &mut self.collector {
            !collector.offer(&solution)
        } else {
            self.found = Some(solution);
            true
        }
    }

    /// Search `node` for solutions of exactly `remaining` (> 0) more moves.
    /// Returns whether the search ends, else a lower bound on the node's
    /// distance learned from its children (or 0).
    fn search(&mut self, node: &Node, remaining: u8) -> Result<u8, End> {
        if remaining == 1 {
            self.stats.nodes += 1;
            return match last_move(node.cubes[NORMAL], node.last) {
                Some(mv) if self.record(mv) => Err(End),
                _ => Ok(0),
            };
        }
        if self.give_up() {
            return Err(End);
        }
        let (side, todo) = choose_side(node.last, node.bounds, remaining);
        let [moved, other] = [node.cubes[side], node.cubes[1 - side]];
        let mut learned = 0;
        'axes: for axis in 0..3u8 {
            let first = PER_AXIS * usize::from(axis);
            if todo & axis_moves(axis.into()) == 0 {
                continue;
            }
            for (class, class_moves) in CLASS_MOVES.into_iter().enumerate() {
                let mut left = class_moves << first & todo;
                if left == 0 {
                    continue;
                }
                // (A half turn keeps the coset of the other side.)
                let other_bound = if class == 0 {
                    node.bounds[1 - side]
                } else {
                    let bound = self.bound(premove_inverse(other, first + CLASS_MOVE[class]));
                    learned = learned.max(bound);
                    bound
                };
                if other_bound > remaining {
                    continue 'axes;
                }
                if other_bound == remaining {
                    self.stats.nodes += u64::from(left.count_ones());
                    continue;
                }
                while left != 0 {
                    let mv = left.trailing_zeros();
                    left &= left - 1;
                    self.stats.nodes += 1;
                    let index = mv as usize;
                    let cube = apply(moved, index);
                    let mut value = self.bound(cube);
                    if value < remaining && !(value == 0 && cube.is_solved()) {
                        let mut child = *node;
                        child.cubes[side] = cube;
                        child.cubes[1 - side] = premove_inverse(other, index);
                        child.bounds[side] = value;
                        child.bounds[1 - side] = other_bound;
                        child.last[side] = axis;
                        self.path[side].push(u8::try_from(mv).unwrap_or(0));
                        value = value.max(self.search(&child, remaining - 1)?);
                        self.path[side].pop();
                    }
                    learned = learned.max(value);
                    // The rest of the axis is one move away.
                    if value > remaining {
                        continue 'axes;
                    }
                }
            }
        }
        Ok(learned.saturating_sub(1))
    }

    /// Search every target from the root's bounds on.
    fn run(&mut self, root: &Node) {
        let mut target = root.bounds[0].max(root.bounds[1]).max(1);
        if let Some(collector) = &mut self.collector {
            collector.start(target);
        }
        loop {
            let limit = match &self.collector {
                Some(collector) => collector.limit(),
                None => self.solver.max_target(),
            };
            if target > limit || self.search(root, target).is_err() {
                return;
            }
            if let Some(collector) = &mut self.collector {
                if !collector.iteration_done(target, 1) {
                    return;
                }
            }
            target += 1;
        }
    }
}

/// The search ends: a solution was found, or the list is to stop.
struct End;

impl Solver<'_> {
    /// The search of `cube` (not solved) for one solution, or for those of
    /// `options`.
    fn search_atm(
        &self,
        cube: Cube,
        options: Option<&Options>,
    ) -> (Option<Vec<u8>>, Option<Collector>, Stats) {
        let inverse = cube.inverse();
        let cubes = [cube, inverse];
        let root = Node {
            cubes,
            bounds: cubes.map(|cube| self.lower_bound(cube)),
            last: [NO_AXIS; 2],
        };
        let mut search = Search {
            solver: self,
            path: [Vec::new(), Vec::new()],
            stats: Stats::default(),
            found: None,
            collector: options.map(|options| {
                // (No job is dropped here: nothing to add to a solution.)
                Collector::new(self.metric(), options, crate::symstart::SymFilter::NONE)
            }),
            options,
            started: Instant::now(),
            next_check: 0,
        };
        search.run(&root);
        (search.found, search.collector, search.stats)
    }

    /// `Solver::solve` in ATM.
    pub(crate) fn solve_atm(&self, cube: &CubieCube) -> (Option<Vec<u8>>, Stats) {
        let cube = Cube::from_cubie(cube);
        if cube.is_solved() {
            return (Some(vec![]), Stats::default());
        }
        let (solution, _, stats) = self.search_atm(cube, None);
        (solution, stats)
    }

    /// `Solver::all_solutions` in ATM.
    pub(crate) fn all_atm(&self, cube: &CubieCube, options: &Options) -> (Solutions, Stats) {
        let cube = Cube::from_cubie(cube);
        let (_, collector, stats) = if cube.is_solved() {
            (None, None, Stats::default())
        } else {
            self.search_atm(cube, Some(options))
        };
        let solutions = match collector {
            Some(collector) => collector.finish(),
            None => Collector::solved(self.metric(), options),
        };
        (solutions, stats)
    }
}
