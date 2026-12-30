//! The plain recursive search, one cube at a time: the reference of `lane`,
//! and what `Solver::solve` runs in CW.

use super::{
    choose_side, last_turn, solution, turn, turn_other, turned, twin_of_inverse, Again, Last,
    NO_TURN,
};
use crate::cubie::CubieCube;
use crate::reference::{End, Record, Search};
use crate::simd::Cube;
use crate::solutions::{Options, Solutions};
use crate::solver::{Solver, Stats};

/// A node: the cube and its twin, their bounds (at most the moves left) and
/// the turns each side ends with.
#[derive(Clone, Copy)]
struct Node {
    cubes: [Cube; 2],
    bounds: [u8; 2],
    last: [Last; 2],
    again: Again,
}

impl Node {
    fn root(solver: &Solver, cube: Cube) -> Node {
        let cubes = [cube, twin_of_inverse(cube.inverse())];
        Node {
            cubes,
            bounds: cubes.map(|cube| solver.lower_bound(cube)),
            last: [NO_TURN; 2],
            again: Again::NONE,
        }
    }
}

/// Search `node` for solutions of exactly `remaining` (> 0) more turns.
fn search(run: &mut Search, node: &Node, remaining: u8) -> Result<(), End> {
    if remaining == 1 {
        run.stats.nodes += 1;
        return match last_turn(node.cubes[0]) {
            Some(face) => {
                run.path[0].push(face);
                let solution = solution(&run.path[0], &run.path[1]);
                run.path[0].pop();
                run.record(solution)
            }
            None => Ok(()),
        };
    }
    run.check_limits()?;
    let (side, mut faces) = choose_side(node.last, node.bounds, node.again, remaining);
    let left = remaining - 1;
    while faces != 0 {
        let face = faces.trailing_zeros() as usize;
        #[expect(clippy::cast_possible_truncation, reason = "a side and a face")]
        let (this_side, turned_face) = (side as u8, face as u8);
        faces &= faces - 1;
        run.stats.nodes += 1;
        let mut child = *node;
        child.cubes[side] = turn(node.cubes[side], face);
        child.bounds[side] = run.bound(child.cubes[side]);
        if child.bounds[side] > left {
            continue;
        }
        child.cubes[1 - side] = turn_other(node.cubes[1 - side], face);
        let again = (node.again.side, node.again.face) == (this_side, turned_face);
        child.bounds[1 - side] = if again {
            node.again.bound
        } else {
            run.bound(child.cubes[1 - side])
        };
        if child.bounds[1 - side] > left || child.cubes[0].is_solved() {
            continue;
        }
        child.last[side] = turned(node.last[side], face);
        child.again = Again {
            side: this_side,
            face: turned_face,
            bound: node.bounds[1 - side],
        };
        run.path[side].push(turned_face);
        search(run, &child, left)?;
        run.path[side].pop();
    }
    Ok(())
}

impl Solver<'_> {
    /// `Solver::solve` in CW.
    pub(crate) fn solve_cw(&self, cube: &CubieCube) -> (Option<Vec<u8>>, Stats) {
        let cube = Cube::from_cubie(cube);
        if cube.is_solved() {
            return (Some(vec![]), Stats::default());
        }
        let node = Node::root(self, cube);
        let mut run = Search::new(self, Record::One);
        let first = self.first_target(cube, node.bounds[0], node.bounds[1]);
        run.iterate(first, |run, target| search(run, &node, target));
        run.one()
    }

    /// `Solver::all_solutions` in CW.
    pub(crate) fn all_cw(&self, cube: &CubieCube, options: &Options) -> (Solutions, Stats) {
        let cube = Cube::from_cubie(cube);
        if cube.is_solved() {
            return Search::solved(self, options);
        }
        let node = Node::root(self, cube);
        let mut run = Search::new(self, Record::All(options));
        let first = self.first_target(cube, node.bounds[0], node.bounds[1]);
        run.iterate(first, |run, target| search(run, &node, target));
        run.all(options)
    }
}
