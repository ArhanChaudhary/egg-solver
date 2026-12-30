//! One lane of the interleaved search: the depth-first search of a job, a
//! visit at a time. A visit reads the bounds that the last one asked for and
//! asks for the next ones; between two visits the thread runs its other
//! lanes.
//!
//! A node looks its children up before the search goes into any of them: all
//! of them on the side that is moved, then those left on the other side
//! (without a lookup if a turn is made again: `Again`). The lookups of
//! several lanes are made together (`batch`).

use super::batch::{faces, Asked, Batch, Bounds, Lookup, GROUP};
use super::{
    allowed_after, barred_after, choose_side, last_turn, solution, turn, turn_other, turned,
    twin_of_inverse, Again, Last, NO_TURN,
};
use crate::metric::Metric;
use crate::pool::{self, Lead, Outcome, Visit, MAX_JOB_LEN};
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
    /// Faces (a bit each) whose turns the bounds allow, and those of them not
    /// searched yet: none before all bounds are read, as `barred_after` and
    /// so another lane (`split`) needs all that passed.
    passed: u8,
    open: u8,
    /// Moves left to the target.
    remaining: u8,
    /// The side moved here.
    side: u8,
    /// The turns each side ends with.
    last: [Last; 2],
    /// The turn that led here.
    again: Again,
    /// The bounds here, and those of the children on the moved side and on
    /// the other one.
    bounds: [u8; 2],
    moved_bounds: Bounds,
    other_bounds: Bounds,
}
const _: () = assert!(size_of::<Node>() == 128);

impl Node {
    fn new() -> Node {
        Node {
            cubes: [Cube::solved(); 2],
            passed: 0,
            open: 0,
            remaining: 0,
            side: 0,
            last: [NO_TURN; 2],
            again: Again::NONE,
            bounds: [0; 2],
            moved_bounds: Bounds::NONE,
            other_bounds: Bounds::NONE,
        }
    }

    /// Make this the node of its `cubes`. Returns the faces to turn. (The
    /// children's bounds are written before they are read.)
    #[inline(always)]
    fn enter(&mut self, bounds: [u8; 2], last: [Last; 2], again: Again, remaining: u8) -> u8 {
        let (side, faces) = choose_side(last, bounds, again, remaining);
        #[expect(clippy::cast_possible_truncation, reason = "0 or 1")]
        let side = side as u8;
        self.passed = 0;
        self.open = 0;
        self.remaining = remaining;
        self.side = side;
        self.last = last;
        self.again = again;
        self.bounds = bounds;
        faces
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
    /// The job.
    Start,
    /// The lookups of the job's root.
    Root,
    /// The bounds that the last visit asked for.
    Search,
    /// The open turns of the path: nothing was asked for.
    Open,
}

/// See the module docs.
pub(crate) struct Lane {
    /// What the last visit asked for, of the current node.
    asked: Asked,
    /// The turns asked for are of the other side.
    on_other_side: bool,
    stage: Stage,
    /// The current node.
    depth: usize,
    /// The nodes of the path with open turns, a bit each by depth: the
    /// highest one is where the search goes on, without a climb.
    open_nodes: u64,
    /// The faces turned by the job (on the cube).
    prefix: [u8; MAX_JOB_LEN],
    prefix_len: u8,
    /// Those of the job's root, by side.
    root_lookups: [Lookup; 2],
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

/// The turns that a side ends with after those of `job` (moves).
fn last_of(job: &[u8]) -> Last {
    job.iter()
        .fold(NO_TURN, |last, &mv| turned(last, usize::from(mv / 3)))
}

impl pool::Lane for Lane {
    const JOB_LEN: usize = 6;
    type Piece = Piece;
    const GROUP: usize = GROUP;
    type Batch = Batch;

    fn sides(cube: Cube) -> [Cube; 2] {
        [cube, twin_of_inverse(cube.inverse())]
    }

    fn turn_other(cube: Cube, mv: u8) -> Cube {
        turn_other(cube, usize::from(mv / 3))
    }

    fn moves_after(job: &[u8], _: bool) -> u64 {
        faces(allowed_after(last_of(job))).fold(0, |moves, face| moves | 1 << (3 * face))
    }

    fn keep(filter: &SymFilter, job: &[u8]) -> bool {
        filter.keep_clockwise_turns(job)
    }

    fn new() -> Lane {
        Lane {
            asked: Asked::NOTHING,
            on_other_side: false,
            stage: Stage::Open,
            depth: 0,
            open_nodes: 0,
            prefix: [0; MAX_JOB_LEN],
            prefix_len: 0,
            root_lookups: [Lookup::NONE; 2],
            outcome: Outcome::default(),
            nodes: [Node::new(); MAX_NODES],
        }
    }

    /// (The job is searched from the next visit on.)
    fn start(
        &mut self,
        _: &Solver,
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
        self.stage = Stage::Start;
        self.depth = 0;
        self.open_nodes = 0;
        let node = &mut self.nodes[0];
        node.cubes = cubes;
        node.last = [last_of(prefix), NO_TURN];
        node.remaining = target.saturating_sub(self.prefix_len);
        self.outcome.stat = 0;
        self.outcome.root_bounds = bounds;
    }

    /// (No leads.)
    fn lead_remaining(_: &Solver, _: u8) -> u8 {
        0
    }

    fn is_below_lead(&self) -> bool {
        false
    }

    fn start_lead(&mut self, _: [Cube; 2], _: &Lead, _: u8) {}

    fn start_scout(&mut self, _: &Solver, _: [Cube; 2], _: &[u8], _: u8) {}

    #[inline(always)]
    fn read_lookups(batch: &mut Batch, solver: &Solver) {
        batch.read(solver);
    }

    #[inline(always)]
    fn make_lookups(batch: &mut Batch, solver: &Solver) {
        batch.make(solver);
    }

    /// Search on to the next bounds to ask for.
    #[inline(always)]
    fn visit(&mut self, solver: &Solver, batch: &mut Batch) -> Visit {
        if self.stage == Stage::Search {
            if self.resolve(batch) {
                return Visit::Pending;
            }
        } else if let Some(result) = self.enter(solver, batch) {
            return result;
        }
        self.step(batch)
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
        let busy = i < depth || self.stage == Stage::Search;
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
            node.open = 0;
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
        self.open_nodes = 1 << self.depth;
        self.stage = Stage::Open;
        self.prefix = piece.prefix;
        self.prefix_len = piece.prefix_len;
        self.outcome.root_bounds = None;
        self.outcome.stat = 0;
    }
}

impl Lane {
    /// A visit that has no bounds to read. `None`: the search goes on with
    /// the open turns.
    #[cold]
    fn enter(&mut self, solver: &Solver, batch: &mut Batch) -> Option<Visit> {
        let root = &mut self.nodes[0];
        let bounds = match self.stage {
            Stage::Start => self.outcome.root_bounds,
            Stage::Root => {
                let bounds = self.root_lookups.map(|lookup| lookup.value(solver));
                self.outcome.root_bounds = Some(bounds);
                if bounds[0].max(bounds[1]) > root.remaining || root.cubes[0].is_solved() {
                    self.stage = Stage::Open;
                    return Some(Visit::Done);
                }
                // (They come too late for the choice of the side.)
                Some([0; 2])
            }
            Stage::Open | Stage::Search => {
                self.stage = Stage::Search;
                return None;
            }
        };
        let Some(bounds) = bounds else {
            self.stage = Stage::Root;
            self.root_lookups = root.cubes.map(|cube| Lookup::new(solver, cube, 0));
            self.outcome.stats.lookups += 2;
            return Some(Visit::Pending);
        };
        if root.remaining == 1 {
            self.stage = Stage::Open;
            let Some(end) = last_turn(root.cubes[0]) else {
                return Some(Visit::Done);
            };
            self.outcome.solution = self.path(1, &[(0, end)]);
            return Some(Visit::Found);
        }
        self.stage = Stage::Search;
        let turns = root.enter(bounds, root.last, Again::NONE, root.remaining);
        root.bounds = self.outcome.root_bounds.unwrap_or(bounds);
        let cube = root.cubes[usize::from(root.side & 1)];
        self.ask(batch, false, cube, turns);
        Some(Visit::Pending)
    }

    /// Ask for the bounds of the turns `faces` of the current node, whose
    /// cube on the side `other` or not is `cube`.
    #[inline(always)]
    fn ask(&mut self, batch: &mut Batch, other: bool, cube: Cube, faces: u8) {
        self.asked = batch.ask(other, cube, faces);
        self.on_other_side = other;
        self.outcome.stats.lookups += self.asked.turns;
    }

    /// Read the bounds of the current node. True if they lead to others, on
    /// its other side.
    #[inline(always)]
    fn resolve(&mut self, batch: &mut Batch) -> bool {
        let depth = self.depth;
        let Some(node) = self.nodes.get_mut(depth) else {
            return false;
        };
        let bounds = batch.bounds(self.asked);
        let left = node.remaining.wrapping_sub(1);
        let allowed = bounds.at_most(left);
        self.outcome.stat += self.asked.turns * weight(left);
        if self.on_other_side {
            node.other_bounds = node.other_bounds.and(bounds);
            node.passed |= allowed;
            node.open = node.passed;
            self.open_nodes |= u64::from(node.open != 0) << depth;
            return false;
        }
        self.outcome.stats.nodes += self.asked.turns;
        node.moved_bounds = bounds;
        // The other side's bound of a turn made again is known.
        let Again { side, face, bound } = node.again;
        let again = side == node.side;
        node.other_bounds = if again {
            Bounds::of(face, bound)
        } else {
            Bounds::NONE
        };
        node.passed = allowed & u8::from(again) << (face & 7);
        let others = allowed ^ node.passed;
        if others == 0 {
            node.open = node.passed;
            self.open_nodes |= u64::from(node.open != 0) << depth;
            return false;
        }
        let cube = node.cubes[usize::from(node.side & 1) ^ 1];
        self.ask(batch, true, cube, others);
        true
    }

    /// Go into the next open child of the path and ask for the bounds of its
    /// turns, or end the job.
    #[inline(always)]
    fn step(&mut self, batch: &mut Batch) -> Visit {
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
            let bounds = by_side(
                side,
                node.moved_bounds.get(face),
                node.other_bounds.get(face),
            );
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
                    self.stage = Stage::Open;
                    self.outcome.solution = self.path(depth + 1, &[(side, again.face), (0, end)]);
                    return Visit::Found;
                }
                continue;
            }
            let moved = turned(node.last[side], face) | barred_after(face, node.passed);
            let last = by_side(side, moved, node.last[1 - side]);
            let turns = child.enter(bounds, last, again, remaining);
            let cube = child.cubes[usize::from(child.side & 1)];
            self.depth = depth + 1;
            self.ask(batch, false, cube, turns);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::{CubieCube, Rng};
    use crate::pool::Lane as _;

    /// A lane split after each visit: a piece holds all faces that passed at
    /// its node, as they decide what is barred below.
    #[test]
    fn pieces_hold_all_faces_that_passed() {
        let corners = crate::tables::Cocsep::generate_metric(Metric::Cw).unwrap();
        let table = crate::tables::H48Table::zeroed(0, 14);
        let solver = Solver::with_metric(&corners, &table, Metric::Cw).unwrap();
        let mut rng = Rng(3);
        let mut batch = Batch::default();
        let mut made_again = 0;
        for _ in 0..50 {
            let cube = Cube::from_cubie(&CubieCube::random(&mut rng));
            let mut lane = Lane::new();
            lane.start(&solver, Lane::sides(cube), &[], 15, None);
            for _ in 0..400 {
                Lane::read_lookups(&mut batch, &solver);
                let visit = lane.visit(&solver, &mut batch);
                Lane::make_lookups(&mut batch, &solver);
                if !matches!(visit, Visit::Pending) {
                    break;
                }
                let Some(node) = lane.split().and_then(|piece| piece.nodes.last().copied()) else {
                    continue;
                };
                let (side, left) = (usize::from(node.side), node.remaining - 1);
                let (_, asked) = choose_side(node.last, node.bounds, node.again, node.remaining);
                let passed = faces(asked)
                    .filter(|&face| {
                        solver.lower_bound(turn(node.cubes[side], face)) <= left
                            && solver.lower_bound(turn_other(node.cubes[1 - side], face)) <= left
                    })
                    .fold(0, |set, face| set | 1 << face);
                assert_eq!(node.passed, passed);
                assert_eq!(node.open & !node.passed, 0);
                let again = node.again.side == node.side && passed >> node.again.face & 1 == 1;
                made_again += u32::from(again);
            }
        }
        assert!(made_again > 100, "{made_again}");
    }
}
