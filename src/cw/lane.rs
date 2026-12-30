//! One lane of the interleaved search: the depth-first search of a job, a
//! visit at a time. A visit reads the table entries that the last one
//! prefetched and prefetches the next ones; between two visits the thread
//! runs its other lanes.
//!
//! A node looks its children up before the search goes into any of them: all
//! of them on the side that is moved, then those left on the other side
//! (without a lookup if a turn is made again: `Again`).

use super::{
    allowed_after, choose_side, last_turn, solution, turn, turn_other, turned, twin_of_inverse,
    Again, Last, FACES, NO_TURN,
};
use crate::metric::Metric;
use crate::pool::{self, Outcome, Visit, MAX_JOB_LEN};
use crate::simd::Cube;
use crate::solver::Solver;
use crate::symstart::SymFilter;

/// The deepest a lane's stack gets (a node with one move left is searched
/// on the spot).
const MAX_NODES: usize = Metric::Cw.max_target() as usize;

/// The fewest moves left at a node that is split for another lane.
const SPLIT_REMAINING: u8 = 8;

/// A node of the path of a lane.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Node {
    /// The cube and its twin.
    cubes: [Cube; 2],
    /// Faces (a bit each) whose turns are to look up on the moved side, and
    /// those left to look up on the other side.
    todo: u8,
    other_todo: u8,
    /// Faces whose turns the bounds allow, not searched yet.
    open: u8,
    /// Moves left to the target.
    remaining: u8,
    /// The side moved here.
    side: u8,
    /// The turns each side ends with.
    last: [Last; 2],
    /// The turn that led here.
    again: Again,
    /// The bounds here, and those of the children by face, on the moved side
    /// and on the other one.
    bounds: [u8; 2],
    moved_bounds: [u8; FACES],
    other_bounds: [u8; FACES],
}
const _: () = assert!(size_of::<Node>() == 128);

impl Node {
    fn new(cubes: [Cube; 2], bounds: [u8; 2], last: [Last; 2], again: Again, left: u8) -> Node {
        let (side, faces) = choose_side(last, bounds, again, left);
        #[expect(clippy::cast_possible_truncation, reason = "0 or 1")]
        let side = side as u8;
        Node {
            cubes,
            // (The last move is tried on the spot: `last_turn`.)
            todo: if left > 1 { faces } else { 0 },
            other_todo: 0,
            open: 0,
            remaining: left,
            side,
            last,
            again,
            bounds,
            moved_bounds: [0; FACES],
            other_bounds: [0; FACES],
        }
    }
}

/// A table entry prefetched for the next visit.
#[derive(Clone, Copy)]
struct Lookup {
    index: u64,
    corner_bound: u8,
}

const NO_LOOKUP: Lookup = Lookup {
    index: 0,
    corner_bound: 0,
};

/// A part of a lane's search for another lane: the path to a node, whose
/// `open` turns are the part.
pub(crate) struct Piece {
    nodes: Vec<Node>,
    prefix: [u8; MAX_JOB_LEN],
    prefix_len: u8,
}

/// See the module docs.
pub(crate) struct Lane {
    /// One per face (at the root of a job: one per side).
    lookups: [Lookup; FACES],
    depth: usize,
    /// The root of the job is being looked up.
    at_root: bool,
    /// The faces turned by the job (on the cube).
    prefix: [u8; MAX_JOB_LEN],
    prefix_len: u8,
    /// (The statistic: `weight`.)
    outcome: Outcome,
    nodes: [Node; MAX_NODES],
}

/// What a child with `left` moves left adds to its job's statistic: twice as
/// much for each move further down the search. (By this order the solutions
/// of whole last iterations, 387 of 40 random cubes, lie on average at 38.5%
/// of the nodes, by the children's bounds at 41.8%.)
#[inline(always)]
fn weight(left: u8) -> u64 {
    1 << (24 - left.min(24))
}

/// The faces of `set`, from the lowest.
#[inline(always)]
fn faces(mut set: u8) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        let face = set.trailing_zeros() as usize;
        set &= set.wrapping_sub(1);
        // (8 of an empty set.)
        (face < FACES).then_some(face)
    })
}

/// The turns that a side ends with after those of `job` (moves).
fn last_of(job: &[u8]) -> Last {
    job.iter()
        .fold(NO_TURN, |last, &mv| turned(last, usize::from(mv / 3)))
}

impl pool::Lane for Lane {
    const JOB_LEN: usize = 6;
    type Piece = Piece;
    const GROUP: usize = 64;
    type Batch = ();

    fn sides(cube: Cube) -> [Cube; 2] {
        [cube, twin_of_inverse(cube.inverse())]
    }

    fn turn_other(cube: Cube, mv: u8) -> Cube {
        turn_other(cube, usize::from(mv / 3))
    }

    fn moves_after(job: &[u8]) -> u64 {
        faces(allowed_after(last_of(job))).fold(0, |moves, face| moves | 1 << (3 * face))
    }

    fn keep(filter: &SymFilter, job: &[u8]) -> bool {
        filter.keep_clockwise_turns(job)
    }

    fn new() -> Lane {
        let solved = [Cube::solved(); 2];
        Lane {
            lookups: [NO_LOOKUP; FACES],
            depth: 0,
            at_root: false,
            prefix: [0; MAX_JOB_LEN],
            prefix_len: 0,
            outcome: Outcome::default(),
            nodes: [Node::new(solved, [0; 2], [NO_TURN; 2], Again::NONE, 1); MAX_NODES],
        }
    }

    /// (The job is searched from the next visit on.)
    fn start(
        &mut self,
        solver: &Solver,
        root: [Cube; 2],
        prefix: &[u8],
        target: u8,
        bounds: Option<[u8; 2]>,
    ) {
        let mut cubes = root;
        for (to, &mv) in self.prefix.iter_mut().zip(prefix) {
            let face = usize::from(mv / 3);
            *to = mv / 3;
            cubes = [turn(cubes[0], face), turn_other(cubes[1], face)];
        }
        self.prefix_len = u8::try_from(prefix.len()).unwrap_or(0);
        self.outcome.stat = 0;
        self.depth = 0;
        let remaining = target.saturating_sub(self.prefix_len);
        let known = bounds.unwrap_or([0; 2]);
        let last = [last_of(prefix), NO_TURN];
        self.nodes[0] = Node::new(cubes, known, last, Again::NONE, remaining);
        self.outcome.root_bounds = bounds;
        self.at_root = bounds.is_none();
        if self.at_root {
            for (lookup, cube) in self.lookups.iter_mut().zip(cubes) {
                *lookup = prefetched(solver, cube);
            }
            self.outcome.stats.lookups += 2;
        } else {
            self.look_up(solver);
        }
    }

    #[inline(always)]
    fn read_lookups((): &mut (), _: &Solver) {}

    #[inline(always)]
    fn make_lookups((): &mut (), _: &Solver) {}

    /// Search on to the next lookups.
    #[inline(always)]
    fn visit(&mut self, solver: &Solver, (): &mut ()) -> Visit {
        if self.at_root {
            if let Some(result) = self.enter_root(solver) {
                return result;
            }
        } else {
            self.resolve(solver);
        }
        loop {
            if self.look_up(solver) {
                return Visit::Pending;
            }
            if let Some(result) = self.step() {
                return result;
            }
        }
    }

    #[inline(always)]
    fn outcome(&mut self) -> &mut Outcome {
        &mut self.outcome
    }

    /// Split off part of the search for another lane: half of the open turns
    /// of the first node of the path that has any, or all of them if the
    /// path goes on below it.
    fn split(&mut self) -> Option<Piece> {
        if self.at_root {
            return None;
        }
        let depth = self.depth;
        let i = self.nodes[..=depth]
            .iter()
            .position(|node| node.open != 0)?;
        let node = &mut self.nodes[i];
        let busy = i < depth || node.todo | node.other_todo != 0;
        if node.remaining < SPLIT_REMAINING || (!busy && node.open.is_power_of_two()) {
            return None;
        }
        let mut given = node.open;
        for _ in 0..node.open.count_ones() / 2 {
            given &= given - 1;
        }
        node.open &= !given;
        let mut nodes = self.nodes[..=i].to_vec();
        for node in &mut nodes {
            (node.open, node.todo, node.other_todo) = (0, 0, 0);
        }
        if let Some(node) = nodes.last_mut() {
            node.open = given;
        }
        Some(Piece {
            nodes,
            prefix: self.prefix,
            prefix_len: self.prefix_len,
        })
    }

    /// Go on with a piece of another lane.
    fn start_piece(&mut self, piece: &Piece) {
        for (to, node) in self.nodes.iter_mut().zip(&piece.nodes) {
            *to = *node;
        }
        self.depth = piece.nodes.len().saturating_sub(1);
        self.prefix = piece.prefix;
        self.prefix_len = piece.prefix_len;
        self.at_root = false;
        self.outcome.root_bounds = None;
        self.outcome.stat = 0;
    }
}

impl Lane {
    /// The job's root is looked up. `Some` if the job ends there.
    fn enter_root(&mut self, solver: &Solver) -> Option<Visit> {
        self.at_root = false;
        let [normal, twin, ..] = self.lookups;
        let bounds = [normal, twin].map(|x| solver.value(x.index, x.corner_bound));
        self.outcome.root_bounds = Some(bounds);
        let root = &mut self.nodes[0];
        if bounds[0].max(bounds[1]) > root.remaining || root.cubes[0].is_solved() {
            return Some(Visit::Done);
        }
        root.bounds = bounds;
        None
    }

    /// Read the lookups of the current node.
    #[inline(always)]
    fn resolve(&mut self, solver: &Solver) {
        let node = &mut self.nodes[self.depth];
        // (At most this for a child: one move less, and `todo` faces only
        // with more than one left.)
        let left = node.remaining.saturating_sub(1);
        let moved = node.todo != 0;
        let mut allowed = 0;
        let asked = node.todo | node.other_todo;
        self.outcome.stat += u64::from(asked.count_ones()) * weight(left);
        for face in faces(asked) {
            let lookup = self.lookups[face];
            let value = solver.value(lookup.index, lookup.corner_bound);
            if moved {
                node.moved_bounds[face] = value;
            } else {
                node.other_bounds[face] = value;
            }
            allowed |= u8::from(value <= left) << face;
        }
        if moved {
            self.outcome.stats.nodes += u64::from(node.todo.count_ones());
            node.todo = 0;
            node.other_todo = allowed;
            // The other side's bound of a turn made again is known.
            let Again { side, face, bound } = node.again;
            if side == node.side && allowed >> face & 1 == 1 {
                node.other_bounds[usize::from(face)] = bound;
                node.other_todo &= !(1 << face);
                node.open = 1 << face;
            }
        } else {
            node.other_todo = 0;
            node.open |= allowed;
        }
    }

    /// Prefetch what the current node looks up next. False if all is known.
    #[inline(always)]
    fn look_up(&mut self, solver: &Solver) -> bool {
        let node = &self.nodes[self.depth];
        let side = usize::from(node.side & 1);
        if node.todo != 0 {
            for face in faces(node.todo) {
                self.lookups[face] = prefetched(solver, turn(node.cubes[side], face));
            }
        } else {
            for face in faces(node.other_todo) {
                self.lookups[face] = prefetched(solver, turn_other(node.cubes[side ^ 1], face));
            }
        }
        let asked = node.todo | node.other_todo;
        self.outcome.stats.lookups += u64::from(asked.count_ones());
        asked != 0
    }

    /// Go into the next open child of the path (`None`: it has lookups to
    /// make), or end the job.
    #[inline(always)]
    fn step(&mut self) -> Option<Visit> {
        loop {
            let node = &mut self.nodes[self.depth];
            if node.remaining == 1 {
                // (Only at the root of a job, and once.)
                node.remaining = 0;
                let cube = node.cubes[0];
                return Some(self.finish_path(cube));
            }
            if node.open == 0 {
                let Some(depth) = self.depth.checked_sub(1) else {
                    return Some(Visit::Done);
                };
                self.depth = depth;
                continue;
            }
            #[expect(clippy::cast_possible_truncation, reason = "a face")]
            let face = node.open.trailing_zeros() as u8;
            node.open &= node.open - 1;
            let index = usize::from(face);
            let side = usize::from(node.side & 1);
            let (mut cubes, mut last, mut bounds) = (node.cubes, node.last, [0; 2]);
            cubes[side] = turn(cubes[side], index);
            cubes[1 - side] = turn_other(cubes[1 - side], index);
            last[side] = turned(last[side], index);
            bounds[side] = node.moved_bounds[index];
            bounds[1 - side] = node.other_bounds[index];
            if bounds == [0; 2] && cubes[0].is_solved() {
                continue;
            }
            let again = Again {
                side: node.side,
                face,
                bound: node.bounds[1 - side],
            };
            let remaining = node.remaining - 1;
            if remaining == 1 {
                if let Some(end) = last_turn(cubes[0]) {
                    self.outcome.solution = self.path(self.depth + 1, &[(side, face), (0, end)]);
                    return Some(Visit::Found);
                }
                continue;
            }
            self.depth += 1;
            self.nodes[self.depth] = Node::new(cubes, bounds, last, again, remaining);
            return None;
        }
    }

    /// The solution by `last_turn` at the root of a job, if any.
    #[cold]
    fn finish_path(&mut self, cube: Cube) -> Visit {
        match last_turn(cube) {
            Some(end) => {
                self.outcome.solution = self.path(1, &[(0, end)]);
                Visit::Found
            }
            None => Visit::Done,
        }
    }

    /// The solution: the job's turns, those of the path's first `n_nodes`
    /// nodes and then `more` (each a face with its side).
    #[cold]
    fn path(&self, n_nodes: usize, more: &[(usize, u8)]) -> Vec<u8> {
        let mut sides = [
            self.prefix[..usize::from(self.prefix_len)].to_vec(),
            Vec::new(),
        ];
        let turns = self.nodes[1..n_nodes]
            .iter()
            .map(|node| (node.again.side.into(), node.again.face));
        for (side, face) in turns.chain(more.iter().copied()) {
            sides[side].push(face);
        }
        solution(&sides[0], &sides[1])
    }
}

/// A lookup of `cube`, prefetched.
#[inline(always)]
fn prefetched(solver: &Solver, cube: Cube) -> Lookup {
    let (index, corner_bound) = solver.index(cube);
    solver.prefetch(index);
    Lookup {
        index,
        corner_bound,
    }
}
