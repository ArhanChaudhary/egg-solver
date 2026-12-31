//! The searches of ATM (axial-turn metric, `metric`), where any turns of two
//! opposite faces together are one move, and of STM (slice-turn metric), where
//! they are two unless they turn a slice.
//!
//! The search is that of the other metrics (`solver`: IDA* on the cube and
//! its inverse at once, bounded by the corner and H48 tables), but over the
//! 45 turns of an axis (`moves`) rather than the 18 face turns, so it has
//! code of its own:
//!
//! * All moves of an axis are one move apart. A child whose bound is above
//!   the moves left at its *parent* prunes the whole axis: its siblings are
//!   at most one move closer. One further above it prunes the parent.
//! * A half turn keeps the table coset of the side that is not moved. So on
//!   that side the children of an axis reach only four cosets, one for each
//!   parity class of the moves, and one lookup serves the four children of a
//!   class. The three moves without a quarter turn keep the coset of the node
//!   itself: they need no lookup there, and are left out when the node's
//!   bound on that side is as large as the moves left.
//! * No parity ties the length of a solution to the cube: targets step by 1.
//!
//! In STM the turns of an axis are one move, or two that turn the same axis
//! (`moves::slice_cost`), and one or two moves apart (`moves::NEAR`). Every
//! class but the first has two of either cost.
//!
//! Tables must hold ATM distances, or in STM those or its own
//! (`Metric::admits`): those of the other metrics are longer. They have a
//! layout of their own (`dense`), which tells the few depths apart that count
//! here; that of the other metrics will do.
//!
//! `reference` is the plain recursive search, `lane` the interleaved one,
//! whose threads are those of `pool`: `lanes::run_lanes`, `lanes::share` and
//! `Solver::solve` lead here for a solver of ATM or STM. Solutions are face
//! turns, in canonical order (`metric::simplify`).

pub(crate) mod lane;
pub mod moves;
mod order;
mod reference;

use crate::cubie::inverse_move;
use crate::simd::Cube;
use moves::{ALL_MOVES, AXES, HALF_TURNS, N_MOVES, PER_AXIS};

/// "No axis turned yet" on a side of the search.
const NO_AXIS: u8 = 3;

/// The moves allowed on a side after a move on each axis: not the same axis
/// again (`NO_AXIS`: any).
static ALLOWED_AFTER: [u64; AXES + 1] = [
    ALL_MOVES & !moves::axis_moves(0),
    ALL_MOVES & !moves::axis_moves(1),
    ALL_MOVES & !moves::axis_moves(2),
    ALL_MOVES,
];

/// What move `mv` costs, in STM if `STM`, else in ATM.
#[inline(always)]
const fn cost<const STM: bool>(mv: usize) -> u8 {
    if STM {
        moves::slice_cost(mv)
    } else {
        1
    }
}

/// The two sides of a node: the cube (0) and its inverse (1).
const NORMAL: usize = 0;

fn sides(cube: Cube) -> [Cube; 2] {
    [cube, cube.inverse()]
}

/// Which side to move, and the moves to try there: those allowed after
/// `last` (the axis last turned on each side), without half turns if the
/// other side's bound is tight. The side with fewer of them (ties: the cube).
#[inline(always)]
fn choose_side(last: [u8; 2], bounds: [u8; 2], remaining: u8) -> (usize, u64) {
    let [normal, inverse] = [0, 1].map(|side: usize| {
        let allowed = ALLOWED_AFTER[usize::from(last[side]) & 3];
        if bounds[1 - side] >= remaining {
            allowed & !HALF_TURNS
        } else {
            allowed
        }
    });
    if normal.count_ones() <= inverse.count_ones() {
        (NORMAL, normal)
    } else {
        (1, inverse)
    }
}

/// The move that solves `cube`, if one that is allowed on both sides does (and
/// costs one, if `STM`).
fn last_move<const STM: bool>(cube: Cube, last: [u8; 2]) -> Option<u8> {
    let [normal, inverse] = last.map(|axis| ALLOWED_AFTER[usize::from(axis) & 3]);
    let mut todo = normal & inverse & if STM { !moves::DOUBLES } else { ALL_MOVES };
    while todo != 0 {
        let mv = todo.trailing_zeros() as usize;
        todo &= todo - 1;
        if moves::apply(cube, mv).is_solved() {
            return u8::try_from(mv).ok();
        }
    }
    None
}

/// The solution (as face turns) of a path: the moves on the cube and those on
/// its inverse, each in the order they were made.
fn solution([normal, inverse]: &[Vec<u8>; 2]) -> Vec<u8> {
    let mut turns = moves::to_face_turns(normal);
    // (The two turns of a move commute: reversed, they are in canonical
    // order again only after `simplify`.)
    let premoves = moves::to_face_turns(inverse);
    turns.extend(premoves.iter().rev().map(|&mv| inverse_move(mv)));
    crate::metric::simplify(&turns)
}

/// A move of a parity class (1 to 3) within its axis.
const CLASS_MOVE: [usize; 4] = [1, 0, 3, 4];
const _: () = {
    let mut class = 0;
    while class < 4 {
        assert!(moves::class_of(CLASS_MOVE[class]) == class);
        class += 1;
    }
    assert!(N_MOVES == AXES * PER_AXIS);
};
