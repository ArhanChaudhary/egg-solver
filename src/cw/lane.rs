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
    Again, Last, NO_TURN,
};
use crate::metric::Metric;
use crate::pool::{self, Outcome, Visit, MAX_JOB_LEN};
use crate::simd::Cube;
use crate::solver::Solver;
use crate::symstart::SymFilter;

/// The deepest a lane's stack gets (a node with one move left is searched
/// on the spot).
const MAX_NODES: usize = Metric::Cw.max_target() as usize;
const _: () = assert!(MAX_NODES <= 64);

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
    /// The bounds here, and those of the children by face (two are unused),
    /// on the moved side and on the other one.
    bounds: [u8; 2],
    moved_bounds: [u8; 8],
    other_bounds: [u8; 8],
}
const _: () = assert!(size_of::<Node>() == 128);

impl Node {
    fn new() -> Node {
        Node {
            cubes: [Cube::solved(); 2],
            todo: 0,
            other_todo: 0,
            open: 0,
            remaining: 0,
            side: 0,
            last: [NO_TURN; 2],
            again: Again::NONE,
            bounds: [0; 2],
            moved_bounds: [0; 8],
            other_bounds: [0; 8],
        }
    }

    /// Make this the node of its `cubes`, with all of its turns to look up.
    /// (Bounds of children are written before they are read.)
    #[inline(always)]
    fn enter(&mut self, bounds: [u8; 2], last: [Last; 2], again: Again, remaining: u8) {
        let (side, faces) = choose_side(last, bounds, again, remaining);
        #[expect(clippy::cast_possible_truncation, reason = "0 or 1")]
        let side = side as u8;
        self.todo = faces;
        self.other_todo = 0;
        self.open = 0;
        self.remaining = remaining;
        self.side = side;
        self.last = last;
        self.again = again;
        self.bounds = bounds;
    }
}

/// A pair by side, `[moved, other]` for side 0 moved. (By a rotation: the
/// side is unpredictable, and bytes stored one by one do not forward to a
/// load of both.)
#[inline(always)]
fn by_side(side: usize, moved: u8, other: u8) -> [u8; 2] {
    let shift = if side == 0 { 0 } else { 8 };
    u16::from_le_bytes([moved, other])
        .rotate_left(shift)
        .to_le_bytes()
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

/// What the next visit begins with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The lookups of the job's root.
    Root,
    /// The last turn: the job leaves one move.
    LastTurn,
    /// The lookups of the current node.
    Search,
}

/// See the module docs.
pub(crate) struct Lane {
    /// One per face (at the root of a job: one per side); two are unused.
    lookups: [Lookup; 8],
    /// The node whose lookups are pending.
    depth: usize,
    /// The nodes of the path with open turns, a bit each by depth: the
    /// highest one is where the search goes on, without a climb.
    open_nodes: u64,
    stage: Stage,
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
        let more = set != 0;
        set &= set.wrapping_sub(1);
        more.then_some(face & 7)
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
        Lane {
            lookups: [NO_LOOKUP; 8],
            depth: 0,
            open_nodes: 0,
            stage: Stage::Search,
            prefix: [0; MAX_JOB_LEN],
            prefix_len: 0,
            outcome: Outcome::default(),
            nodes: [Node::new(); MAX_NODES],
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
        self.open_nodes = 0;
        let remaining = target.saturating_sub(self.prefix_len);
        let last = [last_of(prefix), NO_TURN];
        let node = &mut self.nodes[0];
        node.cubes = cubes;
        node.enter(bounds.unwrap_or([0; 2]), last, Again::NONE, remaining);
        self.outcome.root_bounds = bounds;
        if bounds.is_none() {
            self.stage = Stage::Root;
            for (lookup, cube) in self.lookups.iter_mut().zip(cubes) {
                *lookup = prefetched(solver, cube);
            }
            self.outcome.stats.lookups += 2;
        } else {
            self.start_search(solver);
        }
    }

    #[inline(always)]
    fn read_lookups((): &mut (), _: &Solver) {}

    #[inline(always)]
    fn make_lookups((): &mut (), _: &Solver) {}

    /// Search on to the next lookups.
    #[inline(always)]
    fn visit(&mut self, solver: &Solver, (): &mut ()) -> Visit {
        match self.stage {
            Stage::Search => {
                if self.resolve(solver) {
                    return Visit::Pending;
                }
                self.step(solver)
            }
            Stage::Root => self.enter_root(solver),
            Stage::LastTurn => self.last_turn(),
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
        if self.open_nodes == 0 {
            return None;
        }
        let depth = self.depth;
        let i = self.open_nodes.trailing_zeros() as usize;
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
        self.open_nodes &= !(u64::from(node.open == 0) << i);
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
        self.open_nodes = 1 << self.depth;
        self.stage = Stage::Search;
        self.outcome.root_bounds = None;
        self.outcome.stat = 0;
    }
}

impl Lane {
    /// The job's root is looked up.
    #[cold]
    fn enter_root(&mut self, solver: &Solver) -> Visit {
        let [normal, twin, ..] = self.lookups;
        let bounds = [normal, twin].map(|x| solver.value(x.index, x.corner_bound));
        self.outcome.root_bounds = Some(bounds);
        let root = &mut self.nodes[0];
        root.bounds = bounds;
        if bounds[0].max(bounds[1]) > root.remaining || root.cubes[0].is_solved() {
            self.end_search();
            return Visit::Done;
        }
        self.start_search(solver);
        Visit::Pending
    }

    /// Search the job from its root, whose bounds are known.
    fn start_search(&mut self, solver: &Solver) {
        let root = &self.nodes[0];
        if root.remaining == 1 {
            self.stage = Stage::LastTurn;
        } else {
            self.stage = Stage::Search;
            let cube = root.cubes[usize::from(root.side & 1)];
            for face in faces(root.todo) {
                self.lookups[face] = prefetched(solver, turn(cube, face));
            }
            self.outcome.stats.lookups += u64::from(root.todo.count_ones());
        }
    }

    /// The job is done: the next visit finds nothing to search.
    fn end_search(&mut self) {
        self.stage = Stage::Search;
        self.nodes[0].todo = 0;
    }

    /// Try the last turn at the root of the job.
    #[cold]
    fn last_turn(&mut self) -> Visit {
        self.end_search();
        match last_turn(self.nodes[0].cubes[0]) {
            Some(end) => {
                self.outcome.solution = self.path(1, &[(0, end)]);
                Visit::Found
            }
            None => Visit::Done,
        }
    }

    /// Read the lookups of the current node. True if they lead to others,
    /// on its other side.
    #[inline(always)]
    fn resolve(&mut self, solver: &Solver) -> bool {
        let depth = self.depth;
        let Some(node) = self.nodes.get_mut(depth) else {
            return false;
        };
        let left = node.remaining.wrapping_sub(1);
        let moved = node.todo != 0;
        let asked = if moved { node.todo } else { node.other_todo };
        let bounds = if moved {
            &mut node.moved_bounds
        } else {
            &mut node.other_bounds
        };
        let mut allowed = 0;
        self.outcome.stat += u64::from(asked.count_ones()) * weight(left);
        for face in faces(asked) {
            let lookup = self.lookups[face];
            let value = solver.value(lookup.index, lookup.corner_bound);
            bounds[face] = value;
            allowed |= u8::from(value <= left) << face;
        }
        if !moved {
            node.other_todo = 0;
            node.open |= allowed;
            self.open_nodes |= u64::from(node.open != 0) << depth;
            return false;
        }
        self.outcome.stats.nodes += u64::from(asked.count_ones());
        node.todo = 0;
        // The other side's bound of a turn made again is known. (Of another
        // turn, it is overwritten or not read.)
        let Again { side, face, bound } = node.again;
        node.other_bounds[usize::from(face & 7)] = bound;
        node.open = allowed & u8::from(side == node.side) << (face & 7);
        self.open_nodes |= u64::from(node.open != 0) << depth;
        node.other_todo = allowed ^ node.open;
        let cube = node.cubes[usize::from(node.side & 1) ^ 1];
        for face in faces(node.other_todo) {
            self.lookups[face] = prefetched(solver, turn_other(cube, face));
        }
        self.outcome.stats.lookups += u64::from(node.other_todo.count_ones());
        node.other_todo != 0
    }

    /// Go into the next open child of the path and look its turns up, or end
    /// the job.
    #[inline(always)]
    fn step(&mut self, solver: &Solver) -> Visit {
        loop {
            let Some(depth) = self.open_nodes.checked_ilog2() else {
                return Visit::Done;
            };
            let depth = depth as usize;
            // (The path ends above the last node: `MAX_NODES`.)
            let below = self.nodes.get_mut(depth..);
            let Some([node, child]) = below.and_then(<[Node]>::first_chunk_mut) else {
                return Visit::Done;
            };
            let face = (node.open.trailing_zeros() & 7) as usize;
            node.open &= node.open.wrapping_sub(1);
            self.open_nodes ^= u64::from(node.open == 0) << depth;
            let side = usize::from(node.side & 1);
            child.cubes[side] = turn(node.cubes[side], face);
            child.cubes[1 - side] = turn_other(node.cubes[1 - side], face);
            let bounds = by_side(side, node.moved_bounds[face], node.other_bounds[face]);
            if bounds == [0; 2] && child.cubes[0].is_solved() {
                continue;
            }
            #[expect(clippy::cast_possible_truncation, reason = "a face")]
            let again = Again {
                side: node.side,
                face: face as u8,
                bound: node.bounds[1 - side],
            };
            let remaining = node.remaining.wrapping_sub(1);
            if remaining == 1 {
                if let Some(end) = last_turn(child.cubes[0]) {
                    self.outcome.solution = self.path(depth + 1, &[(side, again.face), (0, end)]);
                    return Visit::Found;
                }
                continue;
            }
            let last = by_side(side, turned(node.last[side], face), node.last[1 - side]);
            child.enter(bounds, last, again, remaining);
            let cube = child.cubes[usize::from(child.side & 1)];
            for face in faces(child.todo) {
                self.lookups[face] = prefetched(solver, turn(cube, face));
            }
            self.outcome.stats.lookups += u64::from(child.todo.count_ones());
            self.depth = depth + 1;
            return Visit::Pending;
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
