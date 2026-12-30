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
//!   from solved than its parent, and one that is too far from solved rules
//!   out little else (`barred_after`).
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

mod batch;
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

/// The turns a side ends with: `NO_TURN`, or `4 * face + count` for `count`
/// (1 to 3) turns of `face` in a row, and `BARRED` if the other face of its
/// axis may not follow (`barred_after`).
type Last = u8;
const NO_TURN: Last = 4 * NO_FACE;
const BARRED: Last = 32;

/// `Last` after one more turn, of `face`.
#[inline(always)]
const fn turned(last: Last, face: usize) -> Last {
    if (last >> 2 & 7) as usize == face {
        (last & !BARRED) + 1
    } else {
        #[expect(clippy::cast_possible_truncation, reason = "a face")]
        let first = 4 * face as u8 + 1;
        first
    }
}

/// `BARRED` after a turn of `face`, one of those that the bounds let turn at
/// a node (`passed`), if it is the first face of its axis and the second one
/// did not pass. (`U D` is `D U`: a cube too far from solved after `D` is so
/// after `U D` too, with one move less.) This holds after more turns of
/// `face`, and whatever the other side turns.
#[inline(always)]
const fn barred_after(face: usize, passed: u8) -> Last {
    // (For a second face: itself, which passed.)
    (!passed >> (face & 7 | 1) & 1) * BARRED
}

/// The faces (a bit each) that may turn after a `Last`, and their number in
/// the high byte: not a face a fourth time in a row, and after the second
/// face of an axis (D, L, B) not the first one, as the two orders are the
/// same.
static ALLOWED_AFTER: [u16; 64] = {
    let mut allowed = [0x3Fu16; 64];
    let mut last = 0;
    while last < 64 {
        let (face, count) = (last / 4 % 8, last % 4);
        if face < FACES && count == 3 {
            allowed[last] &= !(1 << face);
        }
        if face < FACES && face % 2 == 1 {
            allowed[last] &= !(1 << (face - 1));
        }
        if face < FACES && last >= BARRED as usize {
            allowed[last] &= !(1 << (face | 1));
        }
        #[expect(clippy::cast_possible_truncation, reason = "at most 6")]
        let n = allowed[last].count_ones() as u16;
        allowed[last] |= n << 8;
        last += 1;
    }
    allowed
};

/// The faces that may turn after a `Last`, a bit each.
#[inline(always)]
fn allowed_after(last: Last) -> u8 {
    ALLOWED_AFTER[usize::from(last & 63)].to_le_bytes()[0]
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

/// The two sides of a search: the cube and its twin.
fn sides(cube: Cube) -> [Cube; 2] {
    [cube, twin_of_inverse(cube.inverse())]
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
///
/// (In whole words and without branches: the choice is unpredictable.)
#[inline(always)]
fn choose_side(last: [Last; 2], bounds: [u8; 2], again: Again, remaining: u8) -> (usize, u8) {
    let [cube, twin] = last.map(|last| u32::from(ALLOWED_AFTER[usize::from(last & 63)]));
    let bit = 16 * u32::from(again.side & 1) + u32::from(again.face & 7);
    let mut allowed = cube | twin << 16;
    let ruled_out = allowed >> bit & u32::from(again.bound >= remaining);
    allowed -= ruled_out << bit | ruled_out << (bit & 16) << 8;
    // By the number of faces, then by the other side's bound.
    let cube_order = allowed & 0xFF00 | u32::from(bounds[1]);
    let twin_order = allowed >> 16 & 0xFF00 | u32::from(bounds[0]);
    let side = usize::from(twin_order < cube_order);
    (side, (allowed >> (16 * side)).to_le_bytes()[0])
}

/// The face whose turn solves `cube`, if one does.
fn last_turn(cube: Cube) -> Option<u8> {
    (0..6).find(|&face| turn(cube, face.into()).is_solved())
}

/// The solution of a path: the faces turned on the cube and on its twin, each
/// in the order they were turned.
fn solution([normal, twin]: &[Vec<u8>; 2]) -> Vec<u8> {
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

    /// The faces of `set`.
    pub(super) fn faces(set: u8) -> impl Iterator<Item = usize> {
        crate::pool::bits(set.into()).map(usize::from)
    }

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
        assert_eq!((allowed_after(last), last >> 2), (0x3F, NO_FACE));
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
            assert_eq!(usize::from(last >> 2), face);
            assert_eq!(allowed_after(last), allowed, "{face}");
        }
    }

    #[test]
    fn second_faces_are_barred_after_the_first() {
        for (face, passed, barred) in [
            (0, 0b11_1101, true),
            (0, 0b00_0011, false),
            (1, 0b11_1110, false),
            (4, 0b01_0000, true),
            (5, 0b10_0000, false),
        ] {
            let bar = barred_after(face, passed);
            assert_eq!(bar, if barred { BARRED } else { 0 }, "{face}");
            for count in 1..4 {
                let last = 4 * u8::try_from(face).unwrap() + count;
                let ruled_out = allowed_after(last) & !allowed_after(last + bar);
                assert_eq!(ruled_out, if barred { 2 << face } else { 0 });
                if count < 3 {
                    assert_eq!(turned(last + bar, face), last + 1);
                }
            }
        }
    }

    /// `choose_side` against its definition.
    #[test]
    fn side_with_fewer_turns_or_larger_bound() {
        let lasts: Vec<Last> = (0..FACES)
            .flat_map(|face| (1..4).map(move |count| 4 * u8::try_from(face).unwrap() + count))
            .flat_map(|last| [last, last + BARRED])
            .chain([NO_TURN])
            .collect();
        let mut rng = Rng(8);
        for _ in 0..100_000 {
            let last = [0; 2].map(|_| lasts[rng.below_usize(lasts.len())]);
            let bounds = [0; 2].map(|_| rng.below_u8(20));
            let remaining = 1 + rng.below_u8(20);
            let again = match rng.below_u8(4) {
                0 => Again::NONE,
                _ => Again {
                    side: rng.below_u8(2),
                    face: rng.below_u8(6),
                    bound: rng.below_u8(20),
                },
            };
            let mut allowed = last.map(allowed_after);
            if again.bound >= remaining {
                allowed[usize::from(again.side)] &= !(1 << again.face);
            }
            let n = allowed.map(u8::count_ones);
            let side = usize::from((n[0], bounds[1]) > (n[1], bounds[0]));
            let choice = choose_side(last, bounds, again, remaining);
            assert_eq!(choice, (side, allowed[side]));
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
            let moves = solution(&path);
            let end = sides[0].to_cubie().apply_moves(&moves);
            assert_eq!(end, Some(CubieCube::SOLVED));
            assert!(moves.iter().all(|mv| mv % 3 == 0));
        }
    }
}
