//! The plain recursive search, one cube at a time: the reference of `lane`,
//! and what `Solver::solve` runs in ATM.

use super::moves::{apply, axis_moves, premove_inverse, CLASS_MOVES, PER_AXIS};
use super::{choose_side, last_move, sides, solution, CLASS_MOVE, NORMAL, NO_AXIS};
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

/// Search `node` for solutions of exactly `remaining` (> 0) more moves.
/// Returns whether the search ends, else a lower bound on the node's
/// distance learned from its children (or 0).
fn search(run: &mut Search, node: &Node, remaining: u8) -> Result<u8, End> {
    if remaining == 1 {
        run.stats.nodes += 1;
        if let Some(mv) = last_move::<false>(node.cubes[NORMAL], node.last) {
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
                let bound = run.bound(premove_inverse(other, first + CLASS_MOVE[class]));
                learned = learned.max(bound);
                bound
            };
            if other_bound > remaining {
                continue 'axes;
            }
            if other_bound == remaining {
                run.stats.nodes += u64::from(left.count_ones());
                continue;
            }
            while left != 0 {
                let mv = left.trailing_zeros();
                left &= left - 1;
                run.stats.nodes += 1;
                let index = mv as usize;
                let cube = apply(moved, index);
                let mut value = run.bound(cube);
                if value < remaining && !(value == 0 && cube.is_solved()) {
                    let mut child = *node;
                    child.cubes[side] = cube;
                    child.cubes[1 - side] = premove_inverse(other, index);
                    child.bounds[side] = value;
                    child.bounds[1 - side] = other_bound;
                    child.last[side] = axis;
                    run.path[side].push(u8::try_from(mv).unwrap_or(0));
                    value = value.max(search(run, &child, remaining - 1)?);
                    run.path[side].pop();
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

const METHOD: Method = Method {
    sides,
    search: |run, cubes, bounds, target| {
        let root = Node {
            cubes,
            bounds,
            last: [NO_AXIS; 2],
        };
        search(run, &root, target).map(drop)
    },
};

impl Solver<'_> {
    /// `Solver::solve` in ATM.
    pub(crate) fn solve_atm(&self, cube: &CubieCube) -> (Option<Vec<u8>>, Stats) {
        METHOD.solve(self, cube)
    }

    /// `Solver::all_solutions` in ATM.
    pub(crate) fn all_atm(&self, cube: &CubieCube, options: &Options) -> (Solutions, Stats) {
        METHOD.all(self, cube, options)
    }
}
