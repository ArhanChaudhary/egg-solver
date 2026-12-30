//! The searches with clockwise quarter turns only (CW, `metric`).
//!
//! The search is that of the other metrics (`solver`: IDA* from both ends of
//! the solution at once, bounded by the corner and H48 tables), over single
//! quarter turns: six moves, a face up to three times in a row (four times
//! is nothing). Two things differ:
//!
//! * A solution's inverse is not a solution: its turns are counterclockwise.
//!   So the second side of a search is not the inverse of the cube but the
//!   mirror image of the inverse, its *twin*: a mirror makes the turns
//!   clockwise again. The solutions of the twin are those of the cube, last
//!   turn first, each with the mirrored face. So a cube and its twin are
//!   equally far from solved, and one table bounds both. The mirror is the
//!   one that takes every face to the opposite one (`SYM_INVERSION`).
//!   After a turn of a face on one side, the other side's cube is preceded by
//!   a clockwise turn of the opposite face.
//! * A move is not undone by one move but by three: a child may be further
//!   from solved than its parent, and no child prunes its siblings.
//!
//! What stays: a half turn keeps the table coset of the side that is not
//! moved. So two turns of a face in a row leave that side's bound as it was
//! before the first one: no lookup is needed, and often the second turn is
//! ruled out at once (`Again`).
//!
//! Every turn is an odd permutation: targets step by 2 (`metric`).
//!
//! Tables made for CW bound this search best; those of the other metrics are
//! valid too, since a clockwise turn is a move of each. The H48 index does
//! not tell a coset from its mirror image, so an entry of a CW table is the
//! smaller of their two distances (`gen::dfs`); the corner table has an entry
//! for each.
//!
//! `reference` is the plain recursive search, `lane` the interleaved one,
//! whose threads are those of `pool`: `lanes::run_lanes`, `lanes::share` and
//! `Solver::solve` lead here for a solver of CW. A solution is written as
//! clockwise quarter turns, in canonical order (`Metric::write`).

pub(crate) mod lane;
mod reference;

use crate::cubie::Move;
use crate::metric::Metric;
use crate::simd::{Cube, SYM_INVERSION};

/// Number of faces, and of moves.
const FACES: usize = 6;
/// The face of no turn.
const NO_FACE: u8 = 6;

/// The clockwise turn of each face (and two unused slots, for `& 7`).
const TURNS: [Move; 8] = [
    Move::U,
    Move::D,
    Move::R,
    Move::L,
    Move::F,
    Move::B,
    Move::B,
    Move::B,
];

/// For a turn of each face on one side, the turn that `Cube::premove_inverse`
/// takes for the other side's cube: the inverse of the opposite face's.
const OTHER_SIDE: [Move; 8] = [
    Move::D3,
    Move::U3,
    Move::L3,
    Move::R3,
    Move::B3,
    Move::F3,
    Move::F3,
    Move::F3,
];

/// The turns a side ends with: `NO_TURN`, or `3 * face + count` for `count`
/// (1 to 3) turns of `face` in a row.
type Last = u8;
const NO_TURN: Last = 0;

/// The face of a `Last` (`FACES` for `NO_TURN`).
#[inline(always)]
const fn face_of(last: Last) -> usize {
    match last.checked_sub(1) {
        Some(turn) => (turn / 3) as usize,
        None => FACES,
    }
}

/// `Last` after one more turn, of `face`.
#[inline(always)]
const fn turned(last: Last, face: usize) -> Last {
    if face_of(last) == face {
        last + 1
    } else {
        #[expect(clippy::cast_possible_truncation, reason = "a face")]
        let first = 3 * face as u8 + 1;
        first
    }
}

/// The faces (a bit each) that may turn after a `Last`: not a face a fourth
/// time in a row, and after the second face of an axis (D, L, B) not the
/// first one, as the two orders are the same.
static ALLOWED_AFTER: [u8; 32] = {
    let mut allowed = [0x3F; 32];
    let mut last = 1;
    while last <= 18 {
        let face = (last - 1) / 3;
        if last % 3 == 0 {
            allowed[last] &= !(1 << face);
        }
        if face % 2 == 1 {
            allowed[last] &= !(1 << (face - 1));
        }
        last += 1;
    }
    allowed
};

#[inline(always)]
fn allowed_after(last: Last) -> u8 {
    ALLOWED_AFTER[usize::from(last & 31)]
}

/// `cube` after a clockwise turn of `face`.
#[inline(always)]
fn turn(cube: Cube, face: usize) -> Cube {
    cube.apply_move(TURNS[face & 7])
}

/// The other side's cube after a turn of `face` on one side.
#[inline(always)]
fn turn_other(cube: Cube, face: usize) -> Cube {
    cube.premove_inverse(OTHER_SIDE[face & 7])
}

/// The twin of `cube` (see the module docs), given its inverse.
#[must_use]
pub fn twin_of_inverse(inverse: Cube) -> Cube {
    inverse.transform(SYM_INVERSION)
}

/// The last turn that was made, if it is made again: the side it was on, its
/// face, and what bounds the other side's cube then.
#[derive(Clone, Copy)]
struct Again {
    side: u8,
    face: u8,
    bound: u8,
}

impl Again {
    const NONE: Again = Again {
        side: 0,
        face: NO_FACE,
        bound: 0,
    };
}

/// Which side to move, and the faces to turn there: those allowed after
/// `last`, without the last one if a second turn is ruled out. The side with
/// fewer of them, else that with the larger bound (3% fewer nodes than
/// always the cube; ties: the cube).
#[inline(always)]
fn choose_side(last: [Last; 2], bounds: [u8; 2], again: Again, remaining: u8) -> (usize, u8) {
    let mut allowed = last.map(allowed_after);
    if again.bound >= remaining {
        allowed[usize::from(again.side & 1)] &= !(1 << again.face);
    }
    let n = allowed.map(u8::count_ones);
    if (n[0], bounds[1]) <= (n[1], bounds[0]) {
        (0, allowed[0])
    } else {
        (1, allowed[1])
    }
}

/// The face whose turn solves `cube`, if one does.
fn last_turn(cube: Cube) -> Option<u8> {
    (0..6).find(|&face| turn(cube, face.into()).is_solved())
}

/// The solution of a path: the faces turned on the cube and on its twin, each
/// in the order they were turned.
fn solution(normal: &[u8], twin: &[u8]) -> Vec<u8> {
    let turns: Vec<u8> = (normal.iter().copied())
        .chain(twin.iter().rev().map(|&face| face ^ 1))
        .map(|face| 3 * face)
        .collect();
    Metric::Cw.write(&turns)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::{CubieCube, Rng};
    use crate::simd::{SYM_MIRROR, SYM_MOVE_MAP};

    #[test]
    fn the_inversion_makes_turns_clockwise_again() {
        assert!(SYM_MIRROR[SYM_INVERSION]);
        for (face, (&turn, &other)) in TURNS.iter().zip(&OTHER_SIDE).take(6).enumerate() {
            assert_eq!(turn as usize, 3 * face);
            assert_eq!(other as u8, SYM_MOVE_MAP[SYM_INVERSION][3 * face], "{face}");
        }
    }

    /// A turn on one side is one on the other, both ways, and the twin of the
    /// twin is the cube.
    #[test]
    fn sides_stay_twins() {
        let twin = |cube: Cube| twin_of_inverse(cube.inverse());
        let mut rng = Rng(12);
        for _ in 0..20 {
            let cube = Cube::from_cubie(&CubieCube::random(&mut rng));
            assert!(twin(twin(cube)).equals(cube));
            for face in 0..FACES {
                let child = turn(cube, face);
                assert!(turn_other(twin(cube), face).equals(twin(child)));
                let twin_child = turn(twin(cube), face);
                assert!(turn_other(cube, face).equals(twin(twin_child)));
            }
        }
    }

    #[test]
    fn turns_in_a_row() {
        let mut last = NO_TURN;
        assert_eq!((allowed_after(last), face_of(last)), (0x3F, FACES));
        for (face, allowed) in [
            (0, 0b11_1111),
            (0, 0b11_1111),
            (0, 0b11_1110),
            (1, 0b11_1110),
            (1, 0b11_1110),
            (1, 0b11_1100),
            (4, 0b11_1111),
            (5, 0b10_1111),
        ] {
            last = turned(last, face);
            assert_eq!(face_of(last), face);
            assert_eq!(allowed_after(last), allowed, "{face}");
        }
    }

    #[test]
    fn paths_solve_from_both_ends() {
        let mut rng = Rng(4);
        for _ in 0..50 {
            let mut path = [Vec::new(), Vec::new()];
            let mut sides = [Cube::solved(); 2];
            // (Backwards from solved: what the path must undo.)
            let turns: Vec<(usize, u8)> = (0..12)
                .map(|_| (rng.below_usize(2), rng.below_u8(6)))
                .collect();
            for &(side, face) in turns.iter().rev() {
                for _ in 0..3 {
                    sides[side] = turn(sides[side], face.into());
                    sides[1 - side] = turn_other(sides[1 - side], face.into());
                }
            }
            for &(side, face) in &turns {
                path[side].push(face);
            }
            let moves = solution(&path[0], &path[1]);
            let end = sides[0].to_cubie().apply_moves(&moves);
            assert_eq!(end, Some(CubieCube::SOLVED));
            assert!(moves.iter().all(|mv| mv % 3 == 0));
        }
    }
}
