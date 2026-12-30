//! One lane of the interleaved search: the depth-first search of a job, a
//! visit at a time. A visit reads the table entries that the last one
//! prefetched and prefetches the next ones, one for each axis with moves
//! left to look up; between two visits the thread runs its other lanes.
//!
//! A node looks its children up before the search goes into any of them.
//! In each axis it first looks up the three parity classes on the side that
//! is not moved (four children per lookup), then the moves left one by one,
//! until none is left or a bound prunes the axis.

use super::moves::{
    apply, axis_moves, premove_inverse, ALL_MOVES, AXES, AXIS_MOVES, AXIS_OF, CLASSES, CLASS_MOVES,
    N_MOVES, PER_AXIS,
};
use super::{choose_side, last_move, solution, ALLOWED_AFTER, CLASS_MOVE, NORMAL, NO_AXIS};
use crate::pool::{self, Outcome, Visit, MAX_JOB_LEN};
use crate::simd::Cube;
use crate::solver::{Solver, MAX_TARGET};
use crate::symstart::SymFilter;

/// The deepest a lane's stack gets (a node with one move left is searched
/// on the spot).
const MAX_NODES: usize = MAX_TARGET as usize;

/// The fewest moves left at a node that is split for another lane.
const SPLIT_REMAINING: u8 = 4;

/// Bits of a node's `classes`, by axis.
const CLASS_BITS: usize = 4;

/// A node of the path of a lane.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Node {
    /// The cube and its inverse.
    cubes: [Cube; 2],
    /// Moves of `side` that are not looked up yet.
    todo: u64,
    /// Moves whose bounds allow a solution, not searched yet.
    open: u64,
    /// The classes (`CLASS_BITS` per axis) not looked up yet.
    classes: u16,
    /// Moves left to the target.
    remaining: u8,
    /// The side moved here.
    side: u8,
    /// The axis last turned on each side.
    last: [u8; 2],
    /// The move that led here (on the parent's side).
    mv: u8,
    /// The largest bound of a child, by axis.
    learned: [u8; AXES],
    /// The other side's bounds of the children, by axis and class.
    other_bounds: [[u8; CLASSES]; AXES],
    /// The moved side's bounds of the `open` children, by move.
    moved_bounds: [u8; N_MOVES],
}
const _: () = assert!(size_of::<Node>() == 192);

impl Node {
    fn new(cubes: [Cube; 2], bounds: [u8; 2], last: [u8; 2], remaining: u8, mv: u8) -> Node {
        let (side, todo) = choose_side(last, bounds, remaining);
        #[expect(clippy::cast_possible_truncation, reason = "0 or 1")]
        let side_byte = side as u8;
        Node {
            cubes,
            // (The last move is tried on the spot: `last_move`.)
            todo: if remaining > 1 { todo } else { 0 },
            open: 0,
            // (Classes 1 to 3; class 0 keeps the other side's bound.)
            classes: 0xEEE,
            remaining,
            side: side_byte,
            last,
            mv,
            learned: [0; AXES],
            other_bounds: [[bounds[1 - side], 0, 0, 0]; AXES],
            moved_bounds: [0; N_MOVES],
        }
    }

    /// A child by a move of `axis` is at least `value` moves from solved:
    /// prune the moves of the axis, and of the others, that this rules out.
    #[inline(always)]
    fn note(&mut self, axis: usize, value: u8) {
        self.learned[axis] = self.learned[axis].max(value);
        if value > self.remaining {
            let pruned = if value > self.remaining + 1 {
                ALL_MOVES
            } else {
                axis_moves(axis)
            };
            self.todo &= !pruned;
            self.open &= !pruned;
        }
    }
}

/// What a pending lookup is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asked {
    Nothing,
    /// The moved side's cube of the child by this move.
    Move(u8),
    /// The other side's cube of the children of a class of moves.
    Class(u8),
}

/// A table entry prefetched for the next visit.
#[derive(Clone, Copy)]
struct Lookup {
    index: u64,
    corner_bound: u8,
    asked: Asked,
}

const NO_LOOKUP: Lookup = Lookup {
    index: 0,
    corner_bound: 0,
    asked: Asked::Nothing,
};

/// A part of a lane's search for another lane: the path to a node, whose
/// `open` moves are the part.
pub(crate) struct Piece {
    nodes: Vec<Node>,
    prefix: [u8; MAX_JOB_LEN],
    prefix_len: u8,
}

/// See the module docs.
pub(crate) struct Lane {
    /// One per axis (at the root of a job: one per side).
    lookups: [Lookup; AXES],
    depth: usize,
    /// The root of the job is being looked up.
    at_root: bool,
    /// The job's moves (on the cube).
    prefix: [u8; MAX_JOB_LEN],
    prefix_len: u8,
    /// (The statistic: `weight`.)
    outcome: Outcome,
    nodes: [Node; MAX_NODES],
}

/// What an evaluated child of bound `value` adds to its job's statistic: 16
/// times as much for each move closer to solved (as far as sums fit).
#[inline(always)]
fn weight(value: u8) -> u64 {
    1 << (4 * (14 - u32::from(value.clamp(3, 14))))
}

impl pool::Lane for Lane {
    const JOB_LEN: usize = 3;
    type Piece = Piece;
    const GROUP: usize = 64;
    type Batch = ();

    fn sides(cube: Cube) -> [Cube; 2] {
        [cube, cube.inverse()]
    }

    fn turn_other(cube: Cube, mv: u8) -> Cube {
        premove_inverse(cube, mv.into())
    }

    fn moves_after(job: &[u8]) -> u64 {
        let axis = job.last().map_or(NO_AXIS, |&mv| AXIS_OF[usize::from(mv)]);
        ALLOWED_AFTER[usize::from(axis)]
    }

    fn keep(filter: &SymFilter, job: &[u8]) -> bool {
        filter.keep_axis_turns(job)
    }

    fn new() -> Lane {
        let solved = [Cube::solved(); 2];
        Lane {
            lookups: [NO_LOOKUP; AXES],
            depth: 0,
            at_root: false,
            prefix: [0; MAX_JOB_LEN],
            prefix_len: 0,
            outcome: Outcome::default(),
            nodes: [Node::new(solved, [0; 2], [NO_AXIS; 2], 1, 0); MAX_NODES],
        }
    }

    /// Start the job `prefix` of the cube `root` (with its inverse) for
    /// solutions of `target` moves in all. `bounds`: those of the job's
    /// root, if known. (The job is searched from the next visit on.)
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
            *to = mv;
            cubes[0] = apply(cubes[0], mv.into());
            cubes[1] = premove_inverse(cubes[1], mv.into());
        }
        self.prefix_len = u8::try_from(prefix.len()).unwrap_or(0);
        let last = prefix
            .last()
            .map_or(NO_AXIS, |&mv| AXIS_OF[usize::from(mv)]);
        self.outcome.stat = 0;
        self.depth = 0;
        self.lookups = [NO_LOOKUP; AXES];
        let remaining = target.saturating_sub(self.prefix_len);
        let known = bounds.unwrap_or([0; 2]);
        self.nodes[0] = Node::new(cubes, known, [last, NO_AXIS], remaining, 0);
        self.outcome.root_bounds = bounds;
        self.at_root = bounds.is_none();
        if self.at_root {
            for (lookup, cube) in self.lookups.iter_mut().zip(cubes) {
                *lookup = prefetched(solver, cube, Asked::Nothing);
            }
            self.outcome.stats.lookups += 2;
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
            match self.step() {
                None => {}
                Some(result) => return result,
            }
        }
    }

    #[inline(always)]
    fn outcome(&mut self) -> &mut Outcome {
        &mut self.outcome
    }

    /// Split off part of the search for another lane: half of the open moves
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
        let busy = i < depth || node.todo != 0;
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
            (node.open, node.todo) = (0, 0);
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
        self.lookups = [NO_LOOKUP; AXES];
        self.at_root = false;
        self.outcome.root_bounds = None;
        self.outcome.stat = 0;
    }
}

impl Lane {
    /// The job's root is looked up. `Some` if the job ends there.
    fn enter_root(&mut self, solver: &Solver) -> Option<Visit> {
        self.at_root = false;
        let [normal, inverse, _] = self.lookups;
        let bounds = [normal, inverse].map(|x| solver.value(x.index, x.corner_bound));
        self.lookups = [NO_LOOKUP; AXES];
        self.outcome.root_bounds = Some(bounds);
        let root = &mut self.nodes[0];
        if bounds[0].max(bounds[1]) > root.remaining || root.cubes[NORMAL].is_solved() {
            return Some(Visit::Done);
        }
        *root = Node::new(root.cubes, bounds, root.last, root.remaining, 0);
        None
    }

    /// Read the pending lookups.
    #[inline(always)]
    fn resolve(&mut self, solver: &Solver) {
        let node = &mut self.nodes[self.depth];
        for (axis, lookup) in self.lookups.iter().enumerate() {
            let asked = match lookup.asked {
                Asked::Nothing => continue,
                Asked::Move(mv) => 1 << mv,
                Asked::Class(class) => CLASS_MOVES[usize::from(class & 3)] << (PER_AXIS * axis),
            };
            // (None left if another axis just pruned the node.)
            let moves = node.todo & asked;
            if moves == 0 {
                continue;
            }
            let value = solver.value(lookup.index, lookup.corner_bound);
            self.outcome.stat += weight(value);
            if let Asked::Class(class) = lookup.asked {
                node.classes &= !(1 << (CLASS_BITS * axis + usize::from(class & 3)));
            }
            match lookup.asked {
                // (The class's moves are still to look up on the moved side.)
                Asked::Class(class) if value < node.remaining => {
                    node.other_bounds[axis][usize::from(class & 3)] = value;
                }
                Asked::Move(mv) if value < node.remaining => {
                    node.todo &= !moves;
                    node.open |= moves;
                    node.moved_bounds[usize::from(mv)] = value;
                    self.outcome.stats.nodes += 1;
                }
                _ => {
                    node.todo &= !moves;
                    self.outcome.stats.nodes += u64::from(moves.count_ones());
                }
            }
            node.note(axis, value);
        }
    }

    /// Prefetch what the current node looks up next. False if all is known.
    #[inline(always)]
    fn look_up(&mut self, solver: &Solver) -> bool {
        let node = &mut self.nodes[self.depth];
        if node.todo == 0 {
            self.lookups = [NO_LOOKUP; AXES];
            return false;
        }
        let side = usize::from(node.side);
        let [moved, other] = [node.cubes[side & 1], node.cubes[(side ^ 1) & 1]];
        for (axis, lookup) in self.lookups.iter_mut().enumerate() {
            let todo = node.todo >> (PER_AXIS * axis) & AXIS_MOVES;
            if todo == 0 {
                lookup.asked = Asked::Nothing;
                continue;
            }
            let classes = node.classes >> (CLASS_BITS * axis) & 0xF;
            *lookup = if classes == 0 {
                #[expect(clippy::cast_possible_truncation, reason = "a move")]
                let mv = (PER_AXIS * axis) as u8 + todo.trailing_zeros() as u8;
                prefetched(solver, apply(moved, mv.into()), Asked::Move(mv))
            } else {
                #[expect(clippy::cast_possible_truncation, reason = "a class")]
                let class = classes.trailing_zeros() as u8;
                let mv = PER_AXIS * axis + CLASS_MOVE[usize::from(class & 3)];
                prefetched(solver, premove_inverse(other, mv), Asked::Class(class))
            };
            self.outcome.stats.lookups += 1;
        }
        true
    }

    /// Go into the next open child of the path (`None`: it has lookups to
    /// make, or none), or end the job.
    #[inline(always)]
    fn step(&mut self) -> Option<Visit> {
        loop {
            let node = &mut self.nodes[self.depth];
            if node.remaining == 1 {
                // (Only at the root of a job, and once.)
                node.remaining = 0;
                let (cube, last) = (node.cubes[NORMAL], node.last);
                return Some(self.finish_path(cube, last));
            }
            if node.open == 0 {
                let learned = node.learned[0].max(node.learned[1]).max(node.learned[2]);
                let axis = AXIS_OF[usize::from(node.mv)];
                let Some(depth) = self.depth.checked_sub(1) else {
                    return Some(Visit::Done);
                };
                self.depth = depth;
                self.nodes[depth].note(axis.into(), learned.saturating_sub(1));
                continue;
            }
            #[expect(clippy::cast_possible_truncation, reason = "a move")]
            let mv = node.open.trailing_zeros() as u8;
            node.open &= node.open - 1;
            let index = usize::from(mv);
            let side = usize::from(node.side & 1);
            let axis = AXIS_OF[index];
            let (mut cubes, mut last) = (node.cubes, node.last);
            cubes[side] = apply(cubes[side], index);
            cubes[1 - side] = premove_inverse(cubes[1 - side], index);
            last[side] = axis;
            let turn = index - PER_AXIS * usize::from(axis);
            let mut bounds = [0; 2];
            bounds[side] = node.moved_bounds[index];
            bounds[1 - side] =
                node.other_bounds[usize::from(axis)][super::moves::class_of(turn) & 3];
            let remaining = node.remaining - 1;
            if bounds == [0; 2] && cubes[NORMAL].is_solved() {
                continue;
            }
            if remaining == 1 {
                if let Some(end) = last_move(cubes[NORMAL], last) {
                    self.outcome.solution = self.path(self.depth + 1, &[(side, mv), (NORMAL, end)]);
                    return Some(Visit::Found);
                }
                continue;
            }
            self.depth += 1;
            self.nodes[self.depth] = Node::new(cubes, bounds, last, remaining, mv);
            return None;
        }
    }

    /// The solution by `last_move` at the root of a job, if any.
    #[cold]
    fn finish_path(&mut self, cube: Cube, last: [u8; 2]) -> Visit {
        match last_move(cube, last) {
            Some(end) => {
                self.outcome.solution = self.path(1, &[(NORMAL, end)]);
                Visit::Found
            }
            None => Visit::Done,
        }
    }

    /// The solution: the job's moves, those of the path's first `n_nodes`
    /// nodes and then `more` (each with its side).
    #[cold]
    fn path(&self, n_nodes: usize, more: &[(usize, u8)]) -> Vec<u8> {
        let mut sides = [
            self.prefix[..usize::from(self.prefix_len)].to_vec(),
            Vec::new(),
        ];
        let nodes = &self.nodes[..n_nodes];
        let moves = nodes
            .windows(2)
            .map(|pair| (pair[0].side.into(), pair[1].mv));
        for (side, mv) in moves.chain(more.iter().copied()) {
            sides[side].push(mv);
        }
        let [normal, inverse] = sides;
        solution(&normal, &inverse)
    }
}

/// A lookup of `cube`, prefetched.
#[inline(always)]
fn prefetched(solver: &Solver, cube: Cube, asked: Asked) -> Lookup {
    let (index, corner_bound) = solver.index(cube);
    solver.prefetch(index);
    Lookup {
        index,
        corner_bound,
        asked,
    }
}
