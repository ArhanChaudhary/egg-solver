//! One lane of the interleaved search: the depth-first search of a job, a
//! visit at a time. A visit takes in the values of the lookups that the last
//! one asked for and asks for the next ones, one for each axis with moves
//! left to look up.
//!
//! A node looks its children up before the search goes into any of them.
//! In each axis it first looks up the three parity classes on the side that
//! is not moved (four children per lookup), then the moves left one by one,
//! until none is left or a bound prunes the axis. All axes are at the same
//! step of this: sets of moves and values are words with a 16-bit field per
//! axis, one operation on a word does the step of every axis, and the two
//! kinds of steps run the same code.
//!
//! The lanes of a group ask for lookups in a list (`Batch`). Once all of
//! them have been visited, a loop over the list computes the indices and
//! prefetches the entries, and another one reads them before the next
//! visits. So the long chains of the index computation overlap, whatever the
//! branches of the visits do.
//!
//! A job moves one side only: after a move on it, it has at most 30 moves,
//! while the other side has at least 36 (`super::choose_side`).

use super::moves::{
    premove_inverse, AXES, AXIS_OF, CLASSES, CLASS_MOVES, INVERSE, N_MOVES, PER_AXIS,
};
use super::order::{self, State};
use super::{choose_side, last_move, moves, solution, CLASS_MOVE, NORMAL, NO_AXIS};
use crate::pool::{self, Lead, Outcome, Path, Visit};
use crate::simd::{Aligned32, Cube, AXIS_TURNS};
use crate::solver::{Solver, MAX_TARGET};
use crate::symstart::SymFilter;
use std::hint::select_unpredictable;

/// The deepest a lane's stack gets (a node with one move left is searched
/// on the spot).
const MAX_NODES: usize = MAX_TARGET as usize;
const _: () = assert!(MAX_NODES <= 32, "a bit each in `Lane::open_nodes`");

/// The longest solution that is common.
const COMMON_LENGTH: u8 = 14;

/// The fewest moves left at a node that is split for another lane.
const SPLIT_REMAINING: u8 = 4;

/// The 16-bit fields of a word, one per axis: 1 in each, and the top bit of
/// each. Values are below the top bit, and moves are the 15 bits below it.
const ONES: u64 = 0x0001_0001_0001;
const TOPS: u64 = 0x8000 * ONES;
const FIELD: usize = 16;

/// All moves of the axes whose top bit is set in `tops`.
#[inline(always)]
const fn whole_axes(tops: u64) -> u64 {
    tops - (tops >> 15)
}

/// A set of moves (a bit each, `PER_AXIS` per axis) as a word of fields.
const fn to_fields(moves: u64) -> u64 {
    let mut fields = 0;
    let mut axis = 0;
    while axis < AXES {
        fields |= (moves >> (PER_AXIS * axis) & moves::AXIS_MOVES) << (FIELD * axis);
        axis += 1;
    }
    fields
}

/// The move of a bit of a word of fields.
#[inline(always)]
#[expect(clippy::cast_possible_truncation, reason = "a move")]
const fn move_of(bit: usize) -> u8 {
    (bit - bit / FIELD) as u8
}

/// The last step of a node, which looks up moves. (The others look up the
/// class of their number: class 0 needs no lookup.)
const MOVES: usize = 0;
const _: () = assert!(CLASSES == 4);

/// A node of the path of a lane.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Node {
    /// The side that is not moved and the one that is.
    cubes: [Cube; 2],
    /// Moves that are not looked up yet.
    todo: u64,
    /// Moves whose bounds allow a solution, not searched yet.
    open: u64,
    /// The values of each step last taken in: for a class, the other side's
    /// bounds of its children (a field per axis).
    values: [u64; CLASSES],
    /// That of the children of class 0, which is the node's own.
    other_bound: u8,
    /// The step whose lookups are next (`MOVES`, or a class).
    step: u8,
    /// Moves left to the target.
    remaining: u8,
    /// The move that led here.
    mv: u8,
    /// What may follow it (`order`).
    state: State,
    /// The job's statistic on the way in.
    stat: u64,
}
const _: () = assert!(size_of::<Node>() == 128);

/// The moves allowed in each state (`order`) if the other side's bound is as
/// large as the moves left (0: then without half turns) or not (1).
static ALLOWED: [[u64; 2]; 256] = {
    let mut table = [[0; 2]; 256];
    let mut state = 0;
    while state < 256 {
        #[expect(clippy::cast_possible_truncation, reason = "below 256")]
        let allowed = order::allowed(state as State);
        table[state] = [to_fields(allowed & !moves::HALF_TURNS), to_fields(allowed)];
        state += 1;
    }
    table
};

impl Node {
    fn new(cubes: [Cube; 2]) -> Node {
        Node {
            cubes,
            todo: 0,
            open: 0,
            values: [0; CLASSES],
            other_bound: 0,
            step: 1,
            remaining: 0,
            mv: 0,
            state: NO_AXIS,
            stat: 0,
        }
    }

    /// Make this the node of `cubes`, which are set, after a move `mv` that
    /// led to `state`. `other_bound`: that of the side that is not moved.
    #[inline(always)]
    fn enter(&mut self, state: State, other_bound: u8, remaining: u8, mv: u8) {
        let loose = usize::from(other_bound < remaining);
        self.todo = ALLOWED[usize::from(state)][loose];
        self.state = state;
        self.open = 0;
        self.other_bound = other_bound;
        self.step = 1;
        self.remaining = remaining;
        self.mv = mv;
    }
}

/// Lanes of a `Batch`.
const GROUP: u8 = 16;
const LANES: usize = GROUP as usize;

/// The lookups of a visit have a slot per axis (and one to spare).
const SLOTS: usize = AXES + 1;

/// See `pool::Lane::Batch`.
pub(crate) struct Batch {
    /// Those of the last round and those of this one.
    made: Box<Lookups>,
    asked: Box<Lookups>,
    operands: Box<Operands>,
    cubes: Box<Cubes>,
}

/// The lookups that the visits of a round ask for.
struct Lookups {
    /// Visits so far.
    visits: u8,
    /// The slots with a lookup (`SLOTS` per visit), and room for a whole
    /// word after them.
    slots: [u8; SLOTS * (LANES + 1)],
    n_slots: usize,
    /// By slot: the lookup is of the cube composed of these `Operands`.
    left: [[u8; SLOTS]; LANES],
    right: [[u8; SLOTS]; LANES],
    /// By slot: the table entry and the corner bound.
    indices: [[u64; SLOTS]; LANES],
    corner_bounds: [[u8; SLOTS]; LANES],
    /// By slot: its value, once read. (0: no lookup.)
    values: [[u16; SLOTS]; LANES],
}

impl Lookups {
    const EMPTY: Lookups = Lookups {
        visits: 0,
        slots: [0; SLOTS * (LANES + 1)],
        n_slots: 0,
        left: [[0; SLOTS]; LANES],
        right: [[0; SLOTS]; LANES],
        indices: [[0; SLOTS]; LANES],
        corner_bounds: [[0; SLOTS]; LANES],
        values: [[0; SLOTS]; LANES],
    };

    /// Compute the indices and prefetch the entries: in two loops, so that
    /// half as long a chain of dependent steps is under way for each lookup
    /// (the corner table is larger than the first cache). `DENSE`: the table
    /// has dense codes.
    #[inline(always)]
    fn make<const DENSE: bool>(&mut self, solver: &Solver, operands: &Operands, cubes: &mut Cubes) {
        let (left, right) = (self.left.as_flattened(), self.right.as_flattened());
        let slots = self.slots.iter().take(self.n_slots);
        let to = cubes.cubes.iter_mut().zip(&mut cubes.corners);
        for (&slot, (cube, corners)) in slots.clone().zip(to) {
            let slot = usize::from(slot) % (SLOTS * LANES);
            let operand = |number: u8| operands.0[usize::from(number)];
            *cube = operand(left[slot]).compose(operand(right[slot]));
            *corners = solver.corner_entry(*cube);
        }
        let indices = self.indices.as_flattened_mut();
        let corner_bounds = self.corner_bounds.as_flattened_mut();
        for (&slot, (&cube, &corners)) in slots.zip(cubes.cubes.iter().zip(&cubes.corners)) {
            let slot = usize::from(slot) % (SLOTS * LANES);
            (indices[slot], corner_bounds[slot]) = if DENSE {
                solver.dense_index_by_corners(cube, corners)
            } else {
                solver.index_by_corners(cube, corners)
            };
            if DENSE {
                solver.dense_prefetch(indices[slot]);
            } else {
                solver.prefetch(indices[slot]);
            }
        }
    }

    /// Read the entries. `DENSE`: as in `make`.
    #[inline(always)]
    fn read<const DENSE: bool>(&mut self, solver: &Solver) {
        let indices = self.indices.as_flattened();
        let corner_bounds = self.corner_bounds.as_flattened();
        let values = self.values.as_flattened_mut();
        for &slot in self.slots.iter().take(self.n_slots) {
            let slot = usize::from(slot) % (SLOTS * LANES);
            let value = if DENSE {
                solver.dense_value(indices[slot], corner_bounds[slot])
            } else {
                solver.value(indices[slot], corner_bounds[slot])
            };
            values[slot] = value.into();
        }
    }

    /// The values of a visit, a field per axis.
    #[inline(always)]
    fn values(&self, visit: u8) -> u64 {
        let [x, y, z, _] = self.values[usize::from(visit % GROUP)].map(u64::from);
        x | y << FIELD | z << (2 * FIELD)
    }
}

/// The cubes that lookups are composed of: the moves by their bits,
/// `NO_TURN`, the turns of classes (`CLASS_TURNS`), and the cubes of the
/// round's visits (`CUBES`).
struct Operands([Cube; 256]);

/// The cubes looked up, in the order of `Lookups::slots`, and their corners'
/// entries.
struct Cubes {
    cubes: [Cube; SLOTS * LANES],
    corners: [u32; SLOTS * LANES],
}

const NO_TURN: u8 = 63;
/// The inverse of a move of each class (1 to 3) and axis: number
/// `4 * class + axis` from here.
const CLASS_TURNS: u8 = 64;
/// Two per visit: `GROUP` first ones, then the second ones.
const CUBES: u8 = 128;
const _: () = assert!(GROUP.is_power_of_two() && GROUP <= 64 && SLOTS == 4);

static MOVE_TURNS: [Aligned32; FIELD * AXES] = {
    let mut turns = [Aligned32([0; 32]); FIELD * AXES];
    let mut mv = 0;
    while mv < N_MOVES {
        turns[mv + mv / PER_AXIS] = AXIS_TURNS[mv];
        mv += 1;
    }
    turns
};

impl Default for Batch {
    fn default() -> Batch {
        let mut operands = Box::new(Operands([Cube::solved(); 256]));
        for (to, turn) in operands.0.iter_mut().zip(&MOVE_TURNS) {
            *to = Cube::from_aligned(turn);
        }
        for class in 1..CLASSES {
            for axis in 0..AXES {
                let mv = PER_AXIS * axis + CLASS_MOVE[class];
                operands.0[usize::from(CLASS_TURNS) + 4 * class + axis] =
                    moves::cube_of(usize::from(INVERSE[mv]));
            }
        }
        Batch {
            made: Box::new(Lookups::EMPTY),
            asked: Box::new(Lookups::EMPTY),
            operands,
            cubes: Box::new(Cubes {
                cubes: [Cube::solved(); SLOTS * LANES],
                corners: [0; SLOTS * LANES],
            }),
        }
    }
}

/// The moves of each class, in every axis.
static CLASS_FIELDS: [u64; CLASSES] = {
    let mut fields = [0; CLASSES];
    let mut class = 0;
    while class < CLASSES {
        fields[class] = CLASS_MOVES[class] * ONES;
        class += 1;
    }
    fields
};

/// The class of each move, by its bit.
static CLASS_OF_BIT: [u8; FIELD * AXES] = {
    let mut classes = [0; FIELD * AXES];
    let mut mv = 0;
    while mv < N_MOVES {
        #[expect(clippy::cast_possible_truncation, reason = "a class")]
        let class = moves::class_of(mv % PER_AXIS) as u8;
        classes[mv + mv / PER_AXIS] = class;
        mv += 1;
    }
    classes
};

/// The axes of each set of axes (a bit each), in order, as the bytes of a
/// word, and their number in its last byte.
static AXIS_LISTS: [u32; 8] = {
    let mut lists = [0; 8];
    let mut set = 0;
    while set < 8 {
        let (mut len, mut axis) = (0, 0);
        while axis < 3 {
            if set >> axis & 1 == 1 {
                lists[set] |= axis << (8 * len);
                len += 1;
            }
            axis += 1;
        }
        lists[set] |= len << 24;
        set += 1;
    }
    lists
};

/// What an evaluated child adds to its job's statistic, by its bound: 16
/// times as much for each move closer to solved (as far as sums fit). (0: an
/// axis without a lookup.)
static WEIGHTS: [u64; 16] = {
    let mut weights = [0; 16];
    let mut value = 1;
    while value < 16 {
        let clamped = if value < 3 {
            3
        } else if value > 14 {
            14
        } else {
            value
        };
        weights[value] = 1 << (4 * (14 - clamped));
        value += 1;
    }
    weights
};

/// A part of a lane's search for another lane: the path to a node, whose
/// `open` moves are the part.
pub(crate) struct Piece {
    nodes: Vec<Node>,
    side: u8,
    prefix: Path,
}

/// Where a lane's search is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The bounds of the job's root are to be looked up.
    Root,
    RootAsked,
    Search,
}

/// See the module docs.
#[repr(C, align(64))]
pub(crate) struct Lane {
    /// The moves whose bounds were asked for (0: none).
    asked: u64,
    /// The number of that visit in its round.
    visit: u8,
    depth: usize,
    /// The nodes of the path with `open` moves, a bit each. (The last one's
    /// is set when all of its children are looked up.)
    open_nodes: u32,
    phase: Phase,
    /// The side moved.
    side: u8,
    /// The moves of the job, or to the lead.
    prefix: Path,
    /// Depth of the nodes to note as leads (`usize::MAX`: of none).
    lead_depth: usize,
    /// The depth from which on nodes are below a lead.
    below_leads: usize,
    /// In a scout, the depth of the leads, which get one move more
    /// (`usize::MAX`: no scout).
    scout_depth: usize,
    /// (The statistic: `WEIGHTS`.)
    outcome: Outcome,
    nodes: [Node; MAX_NODES],
}

impl pool::Lane for Lane {
    const JOB_LEN: usize = 3;
    type Piece = Piece;
    const GROUP: usize = LANES;
    type Batch = Batch;

    fn sides(cube: Cube) -> [Cube; 2] {
        [cube, cube.inverse()]
    }

    fn turn_other(cube: Cube, mv: u8) -> Cube {
        premove_inverse(cube, mv.into())
    }

    fn moves_after(job: &[u8], once: bool) -> u64 {
        let after = |state, &mv: &u8| order::after(state, mv, once);
        order::allowed(job.iter().fold(NO_AXIS, after))
    }

    fn keep(filter: &SymFilter, job: &[u8]) -> bool {
        filter.keep_axis_turns(job)
    }

    fn new() -> Lane {
        Lane {
            asked: 0,
            visit: 0,
            depth: 0,
            open_nodes: 0,
            phase: Phase::Search,
            side: 0,
            prefix: Path::default(),
            lead_depth: usize::MAX,
            below_leads: usize::MAX,
            scout_depth: usize::MAX,
            outcome: Outcome::default(),
            nodes: [Node::new([Cube::solved(); 2]); MAX_NODES],
        }
    }

    /// Start the job `prefix` of the cube `root` (with its inverse) for
    /// solutions of `target` moves in all. `bounds`: those of the job's
    /// root, if known. (The job is searched from the next visit on.)
    fn start(
        &mut self,
        _: &Solver,
        root: [Cube; 2],
        prefix: &[u8],
        target: u8,
        bounds: Option<[u8; 2]>,
    ) {
        self.go_to(root, Path::of_job(prefix), target);
        self.outcome.root_bounds = bounds;
        self.phase = Phase::Root;
        if let Some(bounds) = bounds {
            self.enter_job(bounds);
        }
    }

    /// Where nodes with both bounds below the moves left get rare.
    fn lead_remaining(solver: &Solver, target: u8) -> u8 {
        // (Few cubes need more moves than that: few leads will do for them.)
        let rare = u8::from(target >= COMMON_LENGTH);
        solver.max_value.saturating_sub(2 + rare)
    }

    fn is_below_lead(&self) -> bool {
        self.depth >= self.below_leads
    }

    fn start_lead(&mut self, root: [Cube; 2], lead: &Lead, target: u8) {
        self.go_to(root, lead.path, target);
        self.outcome.root_bounds = None;
        self.enter_root(lead.path.last_side(), lead.bound);
    }

    fn start_scout(&mut self, solver: &Solver, root: [Cube; 2], prefix: &[u8], target: u8) {
        self.outcome.lead_remaining = Self::lead_remaining(solver, target);
        self.start(solver, root, prefix, target, None);
        self.scout_depth = std::mem::replace(&mut self.lead_depth, usize::MAX);
        self.below_leads = usize::MAX;
    }

    #[inline(always)]
    fn read_lookups(batch: &mut Batch, solver: &Solver) {
        std::mem::swap(&mut batch.made, &mut batch.asked);
        (batch.asked.visits, batch.asked.n_slots) = (0, 0);
        if solver.is_dense {
            batch.made.read::<true>(solver);
        } else {
            batch.made.read::<false>(solver);
        }
    }

    #[inline(always)]
    fn make_lookups(batch: &mut Batch, solver: &Solver) {
        let (operands, cubes) = (&batch.operands, &mut batch.cubes);
        if solver.is_dense {
            batch.asked.make::<true>(solver, operands, cubes);
        } else {
            batch.asked.make::<false>(solver, operands, cubes);
        }
    }

    /// Search on to the next lookups.
    #[inline(always)]
    fn visit(&mut self, _: &Solver, batch: &mut Batch) -> Visit {
        let mut todo = if self.asked != 0 {
            self.resolve(&batch.made)
        } else {
            if self.phase != Phase::Search {
                if let Some(result) = self.visit_root(batch) {
                    return result;
                }
            }
            self.nodes[self.depth].todo
        };
        if todo == 0 {
            todo = match self.step() {
                Ok(todo) => todo,
                Err(result) => return result,
            };
        }
        self.ask(batch, todo);
        Visit::Pending
    }

    #[inline(always)]
    fn outcome(&mut self) -> &mut Outcome {
        &mut self.outcome
    }

    /// Split off part of the search for another lane: half of the open moves
    /// of the first node of the path that has any, or all of them if the
    /// path goes on below it.
    fn split(&mut self) -> Option<Piece> {
        if self.phase != Phase::Search {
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
        if node.open == 0 {
            self.open_nodes &= !(1 << i);
        }
        let mut nodes = self.nodes[..=i].to_vec();
        for node in &mut nodes {
            (node.open, node.todo) = (0, 0);
        }
        if let Some(node) = nodes.last_mut() {
            node.open = given;
        }
        Some(Piece {
            nodes,
            side: self.side,
            prefix: self.prefix,
        })
    }

    /// Go on with a piece of another lane.
    fn start_piece(&mut self, piece: &Piece) {
        for (to, node) in self.nodes.iter_mut().zip(&piece.nodes) {
            *to = *node;
        }
        self.asked = 0;
        self.depth = piece.nodes.len().saturating_sub(1);
        self.open_nodes = 0;
        self.phase = Phase::Search;
        self.side = piece.side;
        self.prefix = piece.prefix;
        self.scout_depth = usize::MAX;
        // (A lead on the path is noted by the lane that went into it.)
        self.lead_depth = self.lead_depth_of(piece.nodes.first().map_or(0, |root| root.remaining));
        self.below_leads = self.lead_depth;
        if self.lead_depth <= self.depth {
            self.lead_depth = usize::MAX;
        }
        self.outcome.root_bounds = None;
        self.outcome.stat = 0;
    }
}

impl Lane {
    /// Look up the job's root, or go on from there. `Some` if the visit, or
    /// the job, ends there.
    #[cold]
    fn visit_root(&mut self, batch: &mut Batch) -> Option<Visit> {
        let root = &self.nodes[0];
        if self.phase == Phase::Root {
            let asked = &mut batch.asked;
            let visit = asked.visits % GROUP;
            self.visit = visit;
            let numbers = [CUBES + visit, CUBES + GROUP + visit];
            let slot = 4 * visit;
            let visit = usize::from(visit);
            for (number, cube) in numbers.into_iter().zip(root.cubes) {
                batch.operands.0[usize::from(number)] = cube;
            }
            asked.left[visit] = [numbers[0], numbers[1], 0, 0];
            asked.right[visit] = [NO_TURN; SLOTS];
            asked.slots[asked.n_slots..asked.n_slots + 2].copy_from_slice(&[slot, slot + 1]);
            asked.n_slots += 2;
            asked.visits += 1;
            self.outcome.stats.lookups += 2;
            self.phase = Phase::RootAsked;
            return Some(Visit::Pending);
        }
        let [normal, _, inverse, ..] = batch.made.values(self.visit).to_le_bytes();
        self.outcome.root_bounds = Some([normal, inverse]);
        if normal.max(inverse) > root.remaining || root.cubes[NORMAL].is_solved() {
            self.phase = Phase::Search;
            return Some(Visit::Done);
        }
        self.enter_job([normal, inverse]);
        None
    }

    /// Start at the node of `path`, for solutions of `target` moves in all.
    /// (Its cubes are the cube and its inverse until `enter_root`.)
    fn go_to(&mut self, root: [Cube; 2], path: Path, target: u8) {
        let mut cubes = root;
        for (side, mv) in path.moves() {
            cubes[side] = moves::apply(cubes[side], mv.into());
            cubes[side ^ 1] = premove_inverse(cubes[side ^ 1], mv.into());
        }
        self.prefix = path;
        self.asked = 0;
        self.depth = 0;
        self.open_nodes = 0;
        self.nodes[0] = Node::new(cubes);
        self.nodes[0].remaining = target.saturating_sub(path.len());
        self.lead_depth = self.lead_depth_of(self.nodes[0].remaining);
        self.below_leads = self.lead_depth;
        self.scout_depth = usize::MAX;
        self.outcome.stat = 0;
    }

    /// `lead_depth` of a search from a node with `remaining` moves left.
    fn lead_depth_of(&self, remaining: u8) -> usize {
        match self.outcome.lead_remaining {
            0 => usize::MAX,
            // (A job's root is none: the next iteration has the job.)
            lead => remaining
                .checked_sub(lead)
                .filter(|&depth| depth > 0)
                .map_or(usize::MAX, usize::from),
        }
    }

    /// The node of depth `lead_depth` is searched: note it as a lead.
    #[cold]
    fn note_lead(&mut self) {
        let Some([_, path @ ..]) = self.nodes.get(..=self.lead_depth) else {
            return;
        };
        let Some(node) = path.last() else {
            return;
        };
        let rank = pool::rank(self.outcome.stat - node.stat);
        let bound = node.other_bound;
        let side = usize::from(self.side);
        let path = path
            .iter()
            .try_fold(self.prefix, |path, node| path.then(side, node.mv));
        if let Some(path) = path {
            self.outcome.leads.push(Lead { path, bound, rank });
        }
    }

    /// Search the job's root, whose bounds are known, from now on.
    fn enter_job(&mut self, bounds: [u8; 2]) {
        let remaining = self.nodes[0].remaining;
        let (side, _) = choose_side([order::last_axis(self.state()), NO_AXIS], bounds, remaining);
        self.enter_root(side, bounds[side ^ 1]);
    }

    /// Search the root by moves on `side`, `other_bound` being the other
    /// one's, from now on.
    fn enter_root(&mut self, side: usize, other_bound: u8) {
        let state = self.state();
        let root = &mut self.nodes[0];
        if side == NORMAL {
            root.cubes.swap(0, 1);
        }
        root.enter(state, other_bound, root.remaining, 0);
        if root.remaining <= 1 {
            // (`finish_root`.)
            root.todo = 0;
        }
        self.side = u8::from(side != NORMAL);
        self.phase = Phase::Search;
    }

    /// The state after the moves to the root.
    fn state(&self) -> State {
        let moves = self.prefix.moves();
        moves.fold(NO_AXIS, |state, (_, mv)| {
            order::after(state, mv, self.outcome.once)
        })
    }

    /// Take the values of the node's lookups in. The moves left to look up.
    #[inline(always)]
    fn resolve(&mut self, made: &Lookups) -> u64 {
        let node = &mut self.nodes[self.depth];
        let step = usize::from(node.step) % CLASSES;
        let values = made.values(self.visit);
        // The axes whose value is at least the moves left, those above them,
        // which are pruned, and those one further, which prune the node.
        let excess = (values | TOPS) - u64::from(node.remaining) * ONES;
        let fail = whole_axes(excess & TOPS);
        let prune = whole_axes((excess - ONES) & TOPS);
        let far = (excess - 2 * ONES) & TOPS;
        // (Axes after the first of the last kind do not count.)
        let counted = far ^ far.wrapping_sub(1);
        let kept = if far == 0 { !prune } else { 0 };
        let values = values & counted;
        let weight = |axis: usize| WEIGHTS[(values >> (FIELD * axis) & 0xF) as usize];
        self.outcome.stat += weight(0) + weight(1) + weight(2);
        // Moves are looked up now, whatever their value. Those of a class are
        // still to look up on the moved side if it passes.
        let moves = if step == MOVES { u64::MAX } else { 0 };
        let asked = self.asked & counted;
        let known = asked & (fail | moves);
        self.outcome.stats.nodes += u64::from(known.count_ones());
        let todo = node.todo & !known & kept;
        node.todo = todo;
        node.open = (node.open | asked & !fail & moves) & kept;
        node.values[step] = values;
        node.step = (node.step + u8::from(step != MOVES)) % 4;
        let first_far = far & counted;
        if (excess - 3 * ONES) & first_far != 0 {
            let value = values >> (first_far.trailing_zeros() as usize & 0x30) & 0xF;
            self.prune_path(value);
        }
        todo
    }

    /// Prune the path above the current node, which is at least `value` moves
    /// from solved: its parent is at least one less, and so on. (As with the
    /// bounds of children: `super`.)
    #[cold]
    fn prune_path(&mut self, value: u64) {
        let (mut bound, mut mv) = (value, self.nodes[self.depth].mv);
        for depth in (0..self.depth).rev() {
            let node = &mut self.nodes[depth];
            let remaining = u64::from(node.remaining);
            bound = bound.saturating_sub(1);
            if bound <= remaining {
                break;
            }
            node.open &= if bound > remaining + 1 {
                0
            } else {
                !(moves::AXIS_MOVES << (FIELD * usize::from(AXIS_OF[usize::from(mv)])))
            };
            if node.open == 0 {
                self.open_nodes &= !(1 << depth);
            }
            mv = node.mv;
        }
    }

    /// Ask for what the current node needs next: a lookup for each axis with
    /// moves left (`todo`, its moves to look up).
    #[inline(always)]
    fn ask(&mut self, batch: &mut Batch, todo: u64) {
        let node = &self.nodes[self.depth];
        let asked = &mut batch.asked;
        let visit = asked.visits % GROUP;
        let step = usize::from(node.step) % CLASSES;
        let axes = (todo + (TOPS - ONES)) & TOPS;
        // (Bits 0, 16 and 32 to 0, 1 and 2.)
        let set = (axes >> 15).wrapping_mul(1 << 32 | 1 << 17 | 1 << 2) >> 32 & 7;
        let list = AXIS_LISTS[set as usize];
        // The lowest move of each axis, or its class.
        let lowest = |axis: usize| (todo >> (FIELD * axis)).trailing_zeros();
        let lowest = (lowest(0) | lowest(1) << 8 | lowest(2) << 16) + 0x0020_1000;
        let class = (u32::from(CLASS_TURNS) + 4 * u32::from(node.step)) * 0x0101_0101 + 0x0002_0100;
        let cube = u32::from(CUBES + visit) * 0x0101_0101;
        // (On the moved side a turn comes last, on the other one first.)
        let moves = step == MOVES;
        let lowest_moves = todo & !(todo - (axes >> 15));
        let (left, right) = select_unpredictable(moves, (cube, lowest), (class, cube));
        self.asked = select_unpredictable(moves, lowest_moves, CLASS_FIELDS[step]);
        self.visit = visit;
        let slots = list + u32::from(visit) * 0x0004_0404;
        let visit = usize::from(visit);
        batch.operands.0[usize::from(CUBES) + visit] = node.cubes[usize::from(moves)];
        asked.left[visit] = left.to_le_bytes();
        asked.right[visit] = right.to_le_bytes();
        asked.values[visit] = [0; SLOTS];
        asked.visits += 1;
        let first = asked.n_slots.min(SLOTS * LANES);
        asked.slots[first..first + 4].copy_from_slice(&slots.to_le_bytes());
        let len = list >> 24;
        asked.n_slots = first + len as usize;
        self.outcome.stats.lookups += u64::from(len);
    }

    /// Go into the next open child of the path, or end the job: all children
    /// of the current node are looked up. The child's moves to look up.
    #[inline(always)]
    fn step(&mut self) -> Result<u64, Visit> {
        self.asked = 0;
        self.open_nodes |= u32::from(self.nodes[self.depth].open != 0) << self.depth;
        loop {
            if self.depth >= self.lead_depth && self.open_nodes >> self.lead_depth == 0 {
                self.note_lead();
                self.depth = 0;
            }
            if self.open_nodes == 0 {
                return Err(self.finish_root());
            }
            let depth = self.open_nodes.ilog2() as usize % (MAX_NODES - 1);
            let [node, child, ..] = &mut self.nodes[depth..] else {
                return Err(Visit::Done);
            };
            let bit = node.open.trailing_zeros() as usize % (FIELD * AXES);
            node.open &= node.open.wrapping_sub(1);
            self.open_nodes &= !(u32::from(node.open == 0) << depth);
            let (mv, axis) = (move_of(bit), bit / FIELD);
            child.cubes = [
                premove_inverse(node.cubes[0], mv.into()),
                node.cubes[1].compose(Cube::from_aligned(&MOVE_TURNS[bit])),
            ];
            let class = usize::from(CLASS_OF_BIT[bit]) % CLASSES;
            #[expect(clippy::cast_possible_truncation, reason = "a value")]
            let other_bound = match class {
                0 => node.other_bound,
                _ => (node.values[class] >> (FIELD * axis)) as u8,
            };
            if other_bound == 0 && child.cubes[0].is_solved() {
                continue;
            }
            let remaining = node.remaining - 1 + u8::from(depth + 1 == self.scout_depth);
            if remaining == 1 {
                if let Some(solution) = self.solution_by_last(depth, mv) {
                    self.depth = depth;
                    self.outcome.solution = solution;
                    return Err(Visit::Found);
                }
                continue;
            }
            let state = order::after(node.state, mv, self.outcome.once);
            child.enter(state, other_bound, remaining, mv);
            child.stat = self.outcome.stat;
            self.depth = depth + 1;
            return Ok(child.todo);
        }
    }

    /// The solution by a single move after the move `mv` of node `depth`, if
    /// there is one. (The node of that move has its cubes.)
    #[cold]
    fn solution_by_last(&self, depth: usize, mv: u8) -> Option<Vec<u8>> {
        let side = usize::from(self.side);
        let mut last = [NO_AXIS; 2];
        last[side] = AXIS_OF[usize::from(mv)];
        let end = last_move(self.nodes[depth + 1].cubes[side ^ 1], last)?;
        Some(self.path(depth + 1, &[(side, mv), (NORMAL, end)]))
    }

    /// The root of the job has no moves left to search, but for the last one
    /// if it is the only one: the solution by it, if any.
    #[cold]
    fn finish_root(&mut self) -> Visit {
        let last = order::last_axis(self.state());
        let root = &mut self.nodes[0];
        if root.remaining != 1 {
            return Visit::Done;
        }
        root.remaining = 0;
        match last_move(root.cubes[usize::from(self.side ^ 1)], [last, NO_AXIS]) {
            Some(end) => {
                self.outcome.solution = self.path(1, &[(NORMAL, end)]);
                Visit::Found
            }
            None => Visit::Done,
        }
    }

    /// The solution: the moves to the root, those of the path's first `n_nodes`
    /// nodes and then `more` (each with its side).
    #[cold]
    fn path(&self, n_nodes: usize, more: &[(usize, u8)]) -> Vec<u8> {
        let mut sides = [Vec::new(), Vec::new()];
        let nodes = self.nodes[..n_nodes].iter().skip(1);
        let moves = nodes.map(|node| (usize::from(self.side), node.mv));
        let moves = self.prefix.moves().chain(moves);
        for (side, mv) in moves.chain(more.iter().copied()) {
            sides[side].push(mv);
        }
        let [normal, inverse] = sides;
        solution(&normal, &inverse)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::{CubieCube, Rng};
    use crate::metric::Metric;
    use crate::pool::Lane as _;
    use crate::tables::{Cocsep, H48Table};

    /// Scouts for cubes 8 moves away find solutions of 8 moves, and only
    /// those, though not of every cube.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn scouts_find_solutions() {
        let corners = Cocsep::generate_metric(Metric::Atm).unwrap().cut(5);
        let mut table = H48Table::zeroed(0, 1);
        table.meta.metric = Metric::Atm;
        let solver = Solver::with_metric(&corners, &table, Metric::Atm).unwrap();
        let mut rng = Rng(5);
        let mut found = 0;
        for _ in 0..8 {
            let mut axis = 0;
            let moves = (0..8).map(|_| {
                axis = (axis + 1 + rng.below_u8(2)) % 3;
                15 * axis + rng.below_u8(15)
            });
            let turns = moves::to_face_turns(&moves.collect::<Vec<u8>>());
            let cube = CubieCube::SOLVED.apply_moves(&turns).unwrap();
            let cube = Cube::from_cubie(&cube);
            let (mut lane, mut batch) = (Lane::new(), Batch::default());
            for mv in 0..45 {
                lane.start_scout(&solver, [cube, cube.inverse()], &[mv], 7);
                let end = loop {
                    Lane::read_lookups(&mut batch, &solver);
                    let visit = lane.visit(&solver, &mut batch);
                    Lane::make_lookups(&mut batch, &solver);
                    if !matches!(visit, Visit::Pending) {
                        break visit;
                    }
                };
                if matches!(end, Visit::Found) {
                    let solution = &lane.outcome().solution;
                    assert_eq!(Metric::Atm.length(solution), 8);
                    let end = cube.to_cubie().apply_moves(solution);
                    assert_eq!(end, Some(CubieCube::SOLVED));
                    found += 1;
                }
            }
        }
        assert!(found > 0);
    }
}
