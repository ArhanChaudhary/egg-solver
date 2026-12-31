//! One lane of the interleaved search with generators: the depth-first
//! search of a job, a visit at a time (`pool`).
//!
//! A node moves one of its two sides, the cube or its inverse. It looks its
//! children up in chunks: those of a chunk on one side, then those left on
//! the other side, and the search goes into the ones left then before the next
//! chunk. It begins with the side that is moved, unless several moves lead to
//! the same table entry on the other one (`Side::entries`): then with that
//! one, by fewer lookups.
//!
//! What a bound says of a child, it says of its neighbours too, less one for
//! each move between them. So where moves can be undone by a move, one child
//! far from solved rules its node out, and one a little less far all children
//! by moves of the same group (`set::Move::group`).
//!
//! If the moves turn the whole cube, both sides are kept as seen from the
//! first grip, with the grips that they are held in: that before the moves
//! left, and that after them. The latter is one of those in which a cube can
//! end up solved. All of them are looked up, and the other side is moved only
//! once a single one is left.

use super::order::{GripIndex, Side, State, START};
use super::search::{Search, Sequences, MAX_LENGTH};
use super::set::MoveIndex;
use crate::pool::{self, Outcome, Prefix, Visit};
use crate::simd::Cube;
use crate::symstart::SymFilter;

/// The most children looked up at once.
pub(super) const CHUNK: usize = 16;

/// The most lookups at once: those of a chunk, or of a job's root for one
/// side and each of 24 grips of the other.
const LOOKUPS: usize = 25;
const _: () = assert!(CHUNK <= LOOKUPS);

/// The most moves of a job.
pub(super) const MAX_JOB_LEN: usize = 12;
type Job = [MoveIndex; MAX_JOB_LEN];

/// A node of the path of a lane.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Node {
    /// The cube and its inverse.
    cubes: [Cube; 2],
    /// Of each side, what its moves say about the next one.
    states: [State; 2],
    bounds: [u8; 2],
    /// Moves left to the target.
    remaining: u8,
    /// The side moved here.
    side: u8,
    /// The move that led here, and its side.
    mv: MoveIndex,
    mv_side: u8,
    /// The grips of the sides: of the second one only if `ends` is one.
    grips: [GripIndex; 2],
    /// The grips in which the solution can end, a bit each.
    ends: u32,
    /// The moves from here (of `Order::after`): the current chunk from
    /// `first` to `next`, then those not looked up yet up to `end`.
    first: MoveIndex,
    next: MoveIndex,
    end: MoveIndex,
    /// The children of the chunk to search, a bit each.
    open: u16,
    moved_bounds: [u8; CHUNK],
    other_bounds: [u8; CHUNK],
}
const _: () = assert!(size_of::<Node>() == 128);

impl Node {
    const fn new(cubes: [Cube; 2]) -> Node {
        Node {
            cubes,
            states: [START; 2],
            bounds: [0; 2],
            remaining: 0,
            side: 0,
            mv: 0,
            mv_side: 0,
            grips: [0; 2],
            ends: 1,
            first: 0,
            next: 0,
            end: 0,
            open: 0,
            moved_bounds: [0; CHUNK],
            other_bounds: [0; CHUNK],
        }
    }

    /// The grip of `side`.
    #[inline(always)]
    fn grip<const TURNS: bool>(&self, side: usize) -> GripIndex {
        if TURNS {
            self.grips[side]
        } else {
            0
        }
    }

    /// Set the grips in which the solution can end.
    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, reason = "at most 32")]
    fn end_in(&mut self, ends: u32) {
        self.ends = ends;
        if ends.is_power_of_two() {
            self.grips[1] = ends.trailing_zeros() as GripIndex;
        }
    }

    /// Whether the node is a solution, if no moves are left.
    #[inline(always)]
    fn is_solved<const TURNS: bool>(&self) -> bool {
        let can_end = !TURNS || self.ends >> self.grips[0] & 1 == 1;
        self.bounds == [0; 2] && can_end && self.cubes[0].is_solved()
    }

    /// Choose the side to move, that with fewer moves, else with the larger
    /// bound, and begin with its moves.
    #[inline(always)]
    fn enter<const TURNS: bool>(&mut self, search: &Search, once: bool) {
        let n_moves = [0, 1].map(|side| search.order(side, once).after(self.states[side]).len());
        let is_second = (n_moves[1], self.bounds[0]) < (n_moves[0], self.bounds[1]);
        let side = usize::from(is_second && (!TURNS || self.ends.is_power_of_two()));
        (self.first, self.next, self.open) = (0, 0, 0);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "0 or 1, and at most `MAX_MOVES`"
        )]
        {
            self.side = side as u8;
            self.end = n_moves[side] as MoveIndex;
        }
    }
}

/// A part of a lane's search for another lane: the path to a node, whose
/// open children and moves are the part.
pub(super) struct Piece {
    nodes: Vec<Node>,
    /// `Lane::ends` of the last one.
    ends: [u32; CHUNK],
    prefix: Prefix<Job>,
}

/// What the next visit begins with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The job.
    Start,
    /// The lookups of the job's root.
    Root,
    /// The lookups of children of a chunk on the side moved.
    Moved,
    /// Those on the other side.
    Other,
    /// The path: nothing was looked up.
    Open,
}

/// See the module docs. `TURNS`: whether the moves turn the whole cube, that
/// is, there are several grips.
pub(super) struct Lane<const TURNS: bool> {
    stage: Stage,
    /// The current node.
    depth: usize,
    /// The lookups made, by child (at the root, by side): the entry and the
    /// bound by corners.
    lookups: [(u64, u8); LOOKUPS],
    /// The grip that the children are looked up in on the other side, and
    /// those to look them up in after it, a bit each.
    grip: GripIndex,
    grips_left: u32,
    /// Of the open children that are looked up now, those whose entry is not
    /// that of the node.
    read: u16,
    prefix: Prefix<Job>,
    outcome: Outcome<MoveIndex>,
    /// (One more than the longest path.)
    nodes: Box<[Node]>,
    /// Of each node's chunk, the grips in which the solution can end after
    /// each child, if there are several grips.
    ends: Box<[[u32; CHUNK]]>,
}

impl<const TURNS: bool> pool::Lane for Lane<TURNS> {
    type Rules<'a> = Search<'a>;
    type Notation = Sequences;
    type Move = MoveIndex;
    type Job = Job;
    type Piece = Piece;
    const GROUP: usize = 1;
    type Batch = ();

    fn new() -> Self {
        let node = Node::new([Cube::solved(); 2]);
        Lane {
            stage: Stage::Open,
            depth: 0,
            lookups: [(0, 0); LOOKUPS],
            grip: 0,
            grips_left: 0,
            read: 0,
            prefix: Prefix::default(),
            outcome: Outcome::default(),
            nodes: vec![node; usize::from(MAX_LENGTH) + 2].into(),
            ends: vec![[0; CHUNK]; usize::from(MAX_LENGTH) + 2].into(),
        }
    }

    fn max_job_len(search: &Search, once: bool) -> usize {
        search.max_job_len(once)
    }

    fn sides(cube: Cube) -> [Cube; 2] {
        [cube, cube.inverse()]
    }

    fn turn_other(search: &Search, cube: Cube, job: &[MoveIndex]) -> Cube {
        let (mut cubes, mut grip) = ([Cube::solved(), cube], 0);
        for &mv in job {
            let at = search.sides[0].moved.at(grip, mv);
            cubes = search.turn(cubes, 0, at);
            grip = search.sides[0].moved.grips[at];
        }
        cubes[1]
    }

    fn moves_after(
        search: &Search,
        job: &[MoveIndex],
        once: bool,
        mut with: impl FnMut(MoveIndex),
    ) {
        let order = search.order(0, once);
        let state = order.state_after(job);
        order.after(state).iter().for_each(|&(mv, _)| with(mv));
    }

    fn keep(_: &SymFilter, _: &[MoveIndex]) -> bool {
        true
    }

    /// (The job is searched from the next visit on.)
    fn start(
        &mut self,
        root: [Cube; 2],
        prefix: &[MoveIndex],
        target: u8,
        bounds: Option<[u8; 2]>,
    ) {
        self.prefix = Prefix::new(prefix.iter().copied());
        self.stage = Stage::Start;
        self.depth = 0;
        self.nodes[0] = Node::new(root);
        self.nodes[0].remaining = target.saturating_sub(self.prefix.len());
        self.outcome.stat = 0;
        self.outcome.root_bounds = bounds;
    }

    fn read_lookups((): &mut (), _: &Search) {}

    fn make_lookups((): &mut (), _: &Search) {}

    #[inline(always)]
    fn visit(&mut self, search: &Search, (): &mut ()) -> Visit {
        match self.stage {
            Stage::Moved => {
                if self.read_moved(search) {
                    return Visit::Pending;
                }
            }
            Stage::Other => {
                if self.read_other(search) {
                    return Visit::Pending;
                }
            }
            Stage::Open => {}
            Stage::Start | Stage::Root => {
                if let Some(visit) = self.enter(search) {
                    return visit;
                }
            }
        }
        self.step(search)
    }

    #[inline(always)]
    fn outcome(&mut self) -> &mut Outcome<MoveIndex> {
        &mut self.outcome
    }

    /// Split off part of the search for another lane: half of what is left at
    /// the first node of the path with any, or all of it if this lane has
    /// more.
    fn split(&mut self) -> Option<Piece> {
        if matches!(self.stage, Stage::Start | Stage::Root) {
            return None;
        }
        // (A chunk that is looked up now stays here.)
        let is_asked = self.stage != Stage::Open;
        let depth = self.depth;
        let open = |i: usize, node: &Node| if i == depth && is_asked { 0 } else { node.open };
        let i = (0..=depth).find(|&i| {
            let node = &self.nodes[i];
            open(i, node) != 0 || node.next < node.end
        })?;
        let node = &mut self.nodes[i];
        let open = open(i, node);
        let more = i < depth || is_asked;
        let left = node.end - node.next;
        if node.remaining < MIN_SPLIT || !more && u32::from(left) + open.count_ones() == 1 {
            return None;
        }
        let mut given = *node;
        if left > 0 {
            node.end -= left.div_ceil(2);
            (given.open, given.next) = (0, node.end);
        } else {
            given.open = open;
            for _ in 0..open.count_ones() / 2 {
                given.open &= given.open - 1;
            }
            node.open &= !given.open;
        }
        let mut nodes = self.nodes[..i].to_vec();
        for node in &mut nodes {
            (node.open, node.next) = (0, node.end);
        }
        nodes.push(given);
        Some(Piece {
            nodes,
            ends: self.ends[i],
            prefix: self.prefix,
        })
    }

    fn start_piece(&mut self, piece: &Piece) {
        self.nodes[..piece.nodes.len()].copy_from_slice(&piece.nodes);
        self.depth = piece.nodes.len() - 1;
        self.ends[self.depth] = piece.ends;
        self.stage = Stage::Open;
        self.prefix = piece.prefix;
        self.outcome.root_bounds = None;
        self.outcome.stat = 0;
    }
}

/// The fewest moves left at a node that is split for another lane.
const MIN_SPLIT: u8 = 4;

impl<const TURNS: bool> Lane<TURNS> {
    /// A visit to the job's root: how it ends, or `None` if the search of its
    /// children begins.
    #[cold]
    fn enter(&mut self, search: &Search) -> Option<Visit> {
        let once = self.outcome.once;
        let root = &mut self.nodes[0];
        if self.stage == Stage::Start {
            for &mv in self.prefix.moves::<MoveIndex>() {
                let moved = &search.sides[0].moved;
                let at = moved.at(root.grips[0], mv);
                root.cubes = search.turn(root.cubes, 0, at);
                root.grips[0] = moved.grips[at];
            }
            root.states[0] = search.order(0, once).state_after(self.prefix.moves());
            if self.outcome.root_bounds.is_none() || TURNS {
                self.stage = Stage::Root;
                let first = [(0, root.grips[0])].into_iter();
                let sides = first.chain((0..search.n_grips).map(|grip| (1, grip)));
                for (lookup, (side, grip)) in self.lookups.iter_mut().zip(sides) {
                    *lookup = search.table.index(root.cubes[side], side, grip);
                    search.table.prefetch(lookup.0);
                }
                self.outcome.stats.lookups += 1 + u64::from(search.n_grips);
                return Some(Visit::Pending);
            }
        }
        let bounds = if self.stage == Stage::Root {
            let mut bounds = [search.table.value(self.lookups[0]), u8::MAX];
            let mut ends = 0;
            for grip in 0..search.n_grips {
                let bound = search.table.value(self.lookups[1 + usize::from(grip)]);
                ends |= u32::from(bound <= root.remaining) << grip;
                bounds[1] = bounds[1].min(bound);
            }
            root.end_in(ends);
            bounds
        } else {
            self.outcome.root_bounds.unwrap_or_default()
        };
        self.outcome.root_bounds = Some(bounds);
        self.stage = Stage::Open;
        if bounds[0].max(bounds[1]) > root.remaining || root.cubes[0].is_solved() {
            return Some(Visit::Done);
        }
        root.bounds = bounds;
        root.enter::<TURNS>(search, once);
        None
    }

    /// The moves that may follow at the current node.
    #[inline(always)]
    fn moves<'s>(&self, search: &'s Search) -> &'s [(MoveIndex, State)] {
        let node = &self.nodes[self.depth];
        let side = usize::from(node.side);
        let order = search.order(side, self.outcome.once);
        order.after(node.states[side])
    }

    /// Begin with the next chunk of the current node.
    #[inline(always)]
    fn ask(&mut self, search: &Search) {
        let moves = self.moves(search);
        let node = &mut self.nodes[self.depth];
        let moves = &moves[usize::from(node.next)..usize::from(node.end)];
        let n = search.chunk_of(moves);
        node.first = node.next;
        #[expect(clippy::cast_possible_truncation, reason = "at most `CHUNK`")]
        {
            node.next += n as MoveIndex;
        }
        node.open = u16::MAX >> (CHUNK - n);
        self.outcome.stats.nodes += n as u64;
        self.outcome.stat += n as u64 * search.weight(node.remaining);
        if self.begins_with_other(search) {
            self.ask_other(search);
        } else {
            self.ask_moved(search);
        }
    }

    /// Whether the current node looks its children up on the other side first.
    #[inline(always)]
    fn begins_with_other(&self, search: &Search) -> bool {
        let side = usize::from(self.nodes[self.depth].side);
        !TURNS && search.has_common_entries[side]
    }

    /// Look the open children up on the side that is moved.
    #[inline(always)]
    fn ask_moved(&mut self, search: &Search) {
        let moves = self.moves(search);
        let node = &self.nodes[self.depth];
        let side = usize::from(node.side);
        let held = (node.cubes[side], node.grip::<TURNS>(side));
        for child in bits(node.open) {
            let (mv, _) = moves[usize::from(node.first) + child];
            let (cube, grip) = search.sides[side].moved.turn(held, mv);
            self.lookups[child] = search.table.index(cube, side, grip);
            search.table.prefetch(self.lookups[child].0);
        }
        self.outcome.stats.lookups += u64::from(node.open.count_ones());
        self.stage = Stage::Moved;
    }

    /// Read the bounds of the open children on the side that is moved. True if
    /// some are looked up on the other side now.
    #[inline(always)]
    fn read_moved(&mut self, search: &Search) -> bool {
        let is_done = self.begins_with_other(search);
        let node = &mut self.nodes[self.depth];
        for child in bits(node.open) {
            node.moved_bounds[child] = search.table.value(self.lookups[child]);
        }
        let bounds = node.moved_bounds;
        node.keep(search, self.outcome.once, &bounds);
        if node.open == 0 || is_done {
            self.stage = Stage::Open;
            return false;
        }
        if TURNS {
            self.grips_left = if node.side == 0 {
                node.ends
            } else {
                1 << node.grips[0]
            };
            node.other_bounds = [u8::MAX; CHUNK];
            self.ends[self.depth] = [0; CHUNK];
        }
        self.ask_other(search);
        true
    }

    /// Look the open children up on the other side, in the next of
    /// `grips_left`.
    #[inline(always)]
    fn ask_other(&mut self, search: &Search) {
        #[expect(clippy::cast_possible_truncation, reason = "at most 32")]
        if TURNS {
            self.grip = self.grips_left.trailing_zeros() as GripIndex;
            self.grips_left &= self.grips_left.wrapping_sub(1);
        }
        let moves = self.moves(search);
        let node = &mut self.nodes[self.depth];
        let side = usize::from(node.side);
        let Side {
            moved,
            other,
            entries,
            ..
        } = &search.sides[side];
        self.read = node.open;
        let mut last = (Side::OWN, (0, 0));
        for child in bits(node.open) {
            let (mv, _) = moves[usize::from(node.first) + child];
            if !TURNS {
                let entry = entries[usize::from(mv)];
                if entry == Side::OWN {
                    node.other_bounds[child] = node.bounds[1 - side];
                    self.read &= !(1 << child);
                    continue;
                }
                if entry == last.0 {
                    self.lookups[child] = last.1;
                    continue;
                }
                last.0 = entry;
            }
            let at = moved.at(node.grip::<TURNS>(side), mv);
            let cube = other[at].compose(node.cubes[1 - side]);
            last.1 = search.table.index(cube, 1 - side, self.grip);
            self.lookups[child] = last.1;
            search.table.prefetch(last.1 .0);
            self.outcome.stats.lookups += 1;
        }
        self.stage = Stage::Other;
    }

    /// Read the bounds of the open children on the other side. True if some are
    /// looked up in another grip or on the side that is moved now.
    #[inline(always)]
    fn read_other(&mut self, search: &Search) -> bool {
        let is_done = !self.begins_with_other(search);
        let node = &mut self.nodes[self.depth];
        for child in bits(self.read) {
            let bound = search.table.value(self.lookups[child]);
            if TURNS {
                let can_end = u32::from(bound < node.remaining);
                self.ends[self.depth][child] |= can_end << self.grip;
                node.other_bounds[child] = node.other_bounds[child].min(bound);
            } else {
                node.other_bounds[child] = bound;
            }
        }
        if TURNS && self.grips_left != 0 {
            self.ask_other(search);
            return true;
        }
        let bounds = node.other_bounds;
        node.keep(search, self.outcome.once, &bounds);
        if node.open == 0 || is_done {
            self.stage = Stage::Open;
            return false;
        }
        self.ask_moved(search);
        true
    }

    /// Go into the next open child of the path and look its first chunk up,
    /// or else the next chunk of the path, or end the job.
    #[inline(always)]
    fn step(&mut self, search: &Search) -> Visit {
        loop {
            // (The last node has no moves left: the path ends above it.)
            let Some([node, child, ..]) = self.nodes.get_mut(self.depth..) else {
                return Visit::Done;
            };
            if node.open == 0 {
                if node.next < node.end {
                    self.ask(search);
                    return Visit::Pending;
                }
                if self.depth == 0 {
                    return Visit::Done;
                }
                self.depth -= 1;
                continue;
            }
            let i = (node.open.trailing_zeros() & 15) as usize;
            node.open &= node.open - 1;
            let side = usize::from(node.side);
            let moves = search
                .order(side, self.outcome.once)
                .after(node.states[side]);
            let (mv, state) = moves[usize::from(node.first) + i];
            let turns = &search.sides[side].moved;
            let at = turns.at(node.grip::<TURNS>(side), mv);
            child.cubes = search.turn(node.cubes, side, at);
            if TURNS {
                child.grips = node.grips;
                child.grips[side] = turns.grips[at];
                child.end_in(if side == 1 {
                    1 << child.grips[1]
                } else {
                    self.ends[self.depth][i]
                });
            }
            child.states = node.states;
            child.states[side] = state;
            child.bounds[side] = node.moved_bounds[i];
            child.bounds[1 - side] = node.other_bounds[i];
            child.remaining = node.remaining - 1;
            (child.mv_side, child.mv) = (node.side, mv);
            if child.is_solved::<TURNS>() {
                if child.remaining > 0 {
                    continue;
                }
                self.outcome.solution = self.solution();
                return Visit::Found;
            }
            if child.remaining > 0 {
                child.enter::<TURNS>(search, self.outcome.once);
                self.depth += 1;
            }
        }
    }

    /// The solution that ends at the node after the current one.
    #[cold]
    fn solution(&self) -> Vec<MoveIndex> {
        let nodes = self.nodes[1..=self.depth + 1].iter();
        let moves = nodes.map(|node| (usize::from(node.mv_side), node.mv));
        let [mut solution, ends] = self.prefix.then(moves);
        solution.extend(ends.iter().rev());
        solution
    }
}

impl Node {
    /// Of the open children, all of which have `bounds`, keep those whose
    /// bounds allow it, and rule out what the others' say (the module docs).
    #[inline(always)]
    fn keep(&mut self, search: &Search, once: bool, bounds: &[u8; CHUNK]) {
        let (mut near, mut far, mut largest) = (0, 0, 0);
        for (child, &bound) in bounds.iter().enumerate() {
            let is_open = self.open >> child & 1;
            near |= u16::from(bound < self.remaining) << child;
            far |= (u16::from(bound > self.remaining) & is_open) << child;
            largest = largest.max(bound * is_open.to_le_bytes()[0]);
        }
        self.open &= near;
        if search.has_inverses && largest > self.remaining + 1 {
            (self.open, self.next) = (0, self.end);
        } else if far != 0 {
            self.rule_groups_out(search, once, far);
        }
    }

    /// Rule out the moves of the groups of the children `far`.
    #[inline(always)]
    fn rule_groups_out(&mut self, search: &Search, once: bool, far: u16) {
        let side = usize::from(self.side);
        let moves = search.order(side, once).after(self.states[side]);
        let group = |i: usize| search.groups[usize::from(moves[i].0)];
        let first = usize::from(self.first);
        for child in bits(far) {
            let far = group(first + child);
            for other in bits(self.open) {
                if group(first + other) == far {
                    self.open &= !(1 << other);
                }
            }
            while self.next < self.end && group(usize::from(self.next)) == far {
                self.next += 1;
            }
        }
    }
}

/// The numbers of the bits of `set`.
#[inline(always)]
fn bits(mut set: u16) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        let bit = (set.trailing_zeros() & 15) as usize;
        let more = set != 0;
        set &= set.wrapping_sub(1);
        more.then_some(bit)
    })
}
