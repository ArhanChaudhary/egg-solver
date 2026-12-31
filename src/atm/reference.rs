//! The plain recursive search, one cube at a time: the reference of `lane`,
//! and what `Solver::solve` runs in ATM and STM.

use super::moves::{apply, axis_moves, premove_inverse, CLASS_MOVES, DOUBLES, PER_AXIS};
use super::{choose_side, cost, last_move, sides, solution, CLASS_MOVE, NORMAL, NO_AXIS};
use crate::cubie::CubieCube;
use crate::reference::{End, Method, Search};
use crate::simd::Cube;
use crate::solutions::{Options, Solutions};
use crate::solver::{Solver, Stats};

/// A node: the cube and its inverse, their bounds (at most the moves left)
/// and the axis last turned on each.
#[derive(Clone, Copy)]
struct Node {
    cubes: [Cube; 2],
    bounds: [u8; 2],
    last: [u8; 2],
}

/// Search `node` for solutions of exactly `remaining` (> 0) more moves, in STM
/// if `STM`, else in ATM. Returns whether the search ends, else a lower bound
/// on the node's distance learned from its children (or 0).
fn search<const STM: bool>(run: &mut Search, node: &Node, remaining: u8) -> Result<u8, End> {
    // The turns of an axis are at most this far apart.
    let apart = 1 + u8::from(STM);
    if remaining == 1 {
        run.stats.nodes += 1;
        if let Some(mv) = last_move::<STM>(node.cubes[NORMAL], node.last) {
            run.path[NORMAL].push(mv);
            let solution = solution(&run.path);
            run.path[NORMAL].pop();
            run.record(solution)?;
        }
        return Ok(0);
    }
    run.check_limits()?;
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
                // (Some of the class cost one.)
                let bound = run.bound(premove_inverse(other, first + CLASS_MOVE[class]));
                learned = learned.max(bound.saturating_sub(1));
                bound
            };
            if other_bound > remaining {
                continue 'axes;
            }
            if other_bound == remaining {
                run.stats.nodes += u64::from(left.count_ones());
                continue;
            }
            if STM && other_bound + 1 == remaining {
                run.stats.nodes += u64::from((left & DOUBLES).count_ones());
                left &= !DOUBLES;
            }
            while left != 0 {
                let mv = left.trailing_zeros();
                left &= left - 1;
                run.stats.nodes += 1;
                let index = mv as usize;
                let cube = apply(moved, index);
                let mut value = run.bound(cube);
                let cost = cost::<STM>(index);
                if cost == remaining {
                    // (Two moves are left, and this one is two.)
                    if value == 0 && cube.is_solved() && node.last[1 - side] != axis {
                        run.path[side].push(u8::try_from(mv).unwrap_or(0));
                        let solution = solution(&run.path);
                        run.path[side].pop();
                        run.record(solution)?;
                    }
                } else if value <= remaining - cost && !(value == 0 && cube.is_solved()) {
                    let mut child = *node;
                    child.cubes[side] = cube;
                    child.cubes[1 - side] = premove_inverse(other, index);
                    child.bounds[side] = value;
                    child.bounds[1 - side] = other_bound;
                    child.last[side] = axis;
                    run.path[side].push(u8::try_from(mv).unwrap_or(0));
                    value = value.max(search::<STM>(run, &child, remaining - cost)?);
                    run.path[side].pop();
                }
                learned = learned.max(value.saturating_sub(cost));
                // No other move of the axis is nearer to solved by as much.
                if value >= remaining + apart {
                    continue 'axes;
                }
            }
        }
    }
    Ok(learned)
}

const fn method<const STM: bool>() -> Method {
    Method {
        sides,
        search: |run, cubes, bounds, target| {
            let root = Node {
                cubes,
                bounds,
                last: [NO_AXIS; 2],
            };
            search::<STM>(run, &root, target).map(drop)
        },
    }
}

impl Solver<'_> {
    /// `Solver::solve` in STM if `STM`, else in ATM.
    pub(crate) fn solve_axes<const STM: bool>(&self, cube: &CubieCube) -> (Option<Vec<u8>>, Stats) {
        method::<STM>().solve(self, cube)
    }

    /// `Solver::all_solutions` in STM if `STM`, else in ATM.
    pub(crate) fn all_axes<const STM: bool>(
        &self,
        cube: &CubieCube,
        options: &Options,
    ) -> (Solutions, Stats) {
        method::<STM>().all(self, cube, options)
    }
}
