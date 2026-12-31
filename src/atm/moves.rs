//! The moves of ATM: the 45 turns of an axis.
//!
//! Move `15 * axis + (a + 4 * b - 1)` turns the axis's first face (U, R or
//! F) by `a` quarter turns and its second one (D, L or B) by `b`, not both
//! 0. A face turn is the case where the other amount is 0, and the order of
//! the two turns makes no difference, so there is nothing to put in
//! canonical order: consecutive moves turn different axes.
//!
//! STM has the same moves, but 6 of each axis cost two there (`slice_cost`),
//! as a half turn does in QTM.
//!
//! Sets of moves are `u64` masks. The moves of an axis fall into four
//! classes by the parities of `a` and `b` (`a % 2 + 2 * (b % 2)`): class 0
//! holds the 3 without a quarter turn, the others 4 each.

use crate::cubie::Move;
use crate::simd::{Cube, AXIS_TURNS};

/// Number of moves, of axes, and of moves of an axis.
pub const N_MOVES: usize = 45;
pub const AXES: usize = 3;
pub const PER_AXIS: usize = 15;
/// Parity classes of the moves of an axis.
pub const CLASSES: usize = 4;

/// Every move.
pub const ALL_MOVES: u64 = (1 << N_MOVES) - 1;

/// The moves of axis 0 (shifted by `PER_AXIS * axis` for the others).
pub const AXIS_MOVES: u64 = (1 << PER_AXIS) - 1;

/// The moves of `axis`.
#[inline(always)]
#[must_use]
pub const fn axis_moves(axis: usize) -> u64 {
    AXIS_MOVES << (PER_AXIS * axis)
}

/// The moves of each parity class of axis 0.
pub const CLASS_MOVES: [u64; CLASSES] = {
    let mut masks = [0; CLASSES];
    let mut turn = 0;
    while turn < PER_AXIS {
        masks[class_of(turn)] |= 1 << turn;
        turn += 1;
    }
    masks
};

/// The moves without a quarter turn, of every axis.
pub const HALF_TURNS: u64 =
    CLASS_MOVES[0] | CLASS_MOVES[0] << PER_AXIS | CLASS_MOVES[0] << (2 * PER_AXIS);

/// What move `mv` costs in STM: 1 for a turn of a face or of a slice (which
/// turns the faces next to it, as seen from its pieces, by opposite amounts:
/// `U D'`), and 2 for the others, which are two of these.
#[inline(always)]
#[must_use]
pub const fn slice_cost(mv: usize) -> u8 {
    let turn = mv % PER_AXIS + 1;
    let (a, b) = (turn % 4, turn / 4);
    1 + (a > 0 && b > 0 && a + b != 4) as u8
}

/// The moves that cost 2 in STM, of every axis.
pub const DOUBLES: u64 = {
    let mut doubles = 0;
    let mut mv = 0;
    while mv < N_MOVES {
        doubles |= ((slice_cost(mv) - 1) as u64) << mv;
        mv += 1;
    }
    doubles
};

/// By the number of a turn within its axis: the turns there that are one STM
/// move away from it.
pub const NEAR: [u64; PER_AXIS] = {
    let mut near = [0; PER_AXIS];
    let mut pair = 0;
    while pair < PER_AXIS * PER_AXIS {
        let (from, to) = (pair / PER_AXIS, pair % PER_AXIS);
        let a = ((to + 1) % 4 + 4 - (from + 1) % 4) % 4;
        let b = ((to + 1) / 4 + 4 - (from + 1) / 4) % 4;
        if from != to && slice_cost(a + 4 * b - 1) == 1 {
            near[from] |= 1 << to;
        }
        pair += 1;
    }
    near
};

/// The parity class of the move numbered `turn` within its axis.
#[inline(always)]
#[must_use]
pub const fn class_of(turn: usize) -> usize {
    let (a, b) = ((turn + 1) % 4, (turn + 1) / 4);
    a % 2 + 2 * (b % 2)
}

/// The axis of each move.
pub const AXIS_OF: [u8; N_MOVES] = {
    let mut axes = [0; N_MOVES];
    let mut mv = 0;
    while mv < N_MOVES {
        #[expect(clippy::cast_possible_truncation, reason = "an axis")]
        let axis = (mv / PER_AXIS) as u8;
        axes[mv] = axis;
        mv += 1;
    }
    axes
};

/// The inverse of each move.
pub const INVERSE: [u8; N_MOVES] = {
    let mut inverses = [0; N_MOVES];
    let mut mv = 0;
    while mv < N_MOVES {
        let turn = mv % PER_AXIS + 1;
        let (a, b) = ((4 - turn % 4) % 4, (4 - turn / 4) % 4);
        #[expect(clippy::cast_possible_truncation, reason = "a move")]
        let inverse = (mv - mv % PER_AXIS + a + 4 * b - 1) as u8;
        inverses[mv] = inverse;
        mv += 1;
    }
    inverses
};

/// The face turns of move `mv` (at most two, the first face's first).
pub fn face_turns(mv: u8) -> impl Iterator<Item = u8> {
    let (axis, turn) = (mv / 15, mv % 15 + 1);
    let first = 6 * axis;
    [(first, turn % 4), (first + 3, turn / 4)]
        .into_iter()
        .filter(|&(_, amount)| amount > 0)
        .map(|(face, amount)| face + amount - 1)
}

/// The face turns of a sequence of moves.
#[must_use]
pub fn to_face_turns(moves: &[u8]) -> Vec<u8> {
    moves.iter().copied().flat_map(face_turns).collect()
}

/// The move that a face turn is.
#[must_use]
pub const fn from_face_turn(mv: Move) -> u8 {
    let mv = mv as u8;
    let amount = mv % 3 + 1;
    let second = mv / 3 % 2 == 1;
    15 * (mv / 6) + if second { 4 * amount } else { amount } - 1
}

/// The move that face turns of one axis are, if they do anything.
#[must_use]
pub fn from_face_turns(turns: &[u8]) -> Option<u8> {
    let mut amounts = [0; 2];
    for &turn in turns {
        amounts[usize::from(turn / 3 % 2)] += turn % 3 + 1;
    }
    let [first, second] = amounts.map(|amount| amount % 4);
    let axis = turns.first()? / 6;
    (first + 4 * second)
        .checked_sub(1)
        .map(|turn| 15 * axis + turn)
}

/// The moves that a move of two in STM can begin with: those of one that are
/// one away from it. (None for a move of one.)
pub fn halves(mv: u8) -> impl Iterator<Item = u8> {
    let first = mv - mv % 15;
    let is_double = DOUBLES >> mv & 1 == 1;
    let near = NEAR[usize::from(mv % 15)] & !DOUBLES;
    (first..first + 15).filter(move |half| is_double && near >> (half - first) & 1 == 1)
}

/// The move that symmetry `sym` makes of `mv` (`t m t⁻¹`).
#[must_use]
pub fn conjugate(sym: usize, mv: u8) -> u8 {
    let map = crate::simd::SYM_MOVE_MAP.get(sym);
    let turns = face_turns(mv).filter_map(|turn| {
        let image = map.and_then(|map| map.get(usize::from(turn)))?;
        Move::from_index(usize::from(*image)).map(from_face_turn)
    });
    // (The images turn opposite faces: `a - 1` and `4 * b - 1` add up to
    // `a + 4 * b - 1` less 1.)
    turns
        .fold(None, |sum: Option<u8>, image| {
            Some(sum.map_or(image, |sum| sum + image % 15 + 1))
        })
        .unwrap_or(mv)
}

/// Move `mv` as a cube.
#[inline(always)]
#[must_use]
pub fn cube_of(mv: usize) -> Cube {
    Cube::from_aligned(&AXIS_TURNS[mv])
}

/// `cube` followed by move `mv`.
#[inline(always)]
#[must_use]
pub fn apply(cube: Cube, mv: usize) -> Cube {
    cube.compose(cube_of(mv))
}

/// Given the inverse of a cube `c`, the inverse of `c` followed by `mv`.
#[inline(always)]
#[must_use]
pub fn premove_inverse(inverse: Cube, mv: usize) -> Cube {
    cube_of(usize::from(INVERSE[mv])).compose(inverse)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::{CubieCube, Rng};

    #[test]
    fn moves_are_the_turns_of_an_axis() {
        let solved = Cube::solved();
        let mut seen: Vec<CubieCube> = vec![CubieCube::SOLVED];
        for mv in 0..45u8 {
            let turns: Vec<u8> = face_turns(mv).collect();
            assert!(turns.iter().all(|turn| turn / 6 == mv / 15), "{mv}");
            let cube = CubieCube::SOLVED.apply_moves(&turns).unwrap();
            let i = usize::from(mv);
            assert_eq!(apply(solved, i).to_cubie(), cube, "{mv}");
            assert!(!seen.contains(&cube), "{mv}");
            seen.push(cube);
            assert_eq!(usize::from(AXIS_OF[i]), i / 15);
            assert_eq!(axis_moves(i / 15) >> i & 1, 1);
            assert!(apply(apply(solved, i), usize::from(INVERSE[i])).is_solved());
            let quarters = |face: u8| turns.iter().any(|t| t / 3 % 2 == face && t % 3 != 1);
            let class = usize::from(quarters(0)) + 2 * usize::from(quarters(1));
            assert_eq!(class_of(i % 15), class);
            assert_eq!(CLASS_MOVES[class] >> (i % 15) & 1, 1);
            assert_eq!(HALF_TURNS >> i & 1 == 1, class == 0);
            assert_eq!(from_face_turns(&turns), Some(mv));
            let begins = |half: u8| {
                let rest = apply(cube_of(half.into()).inverse(), i);
                (0..45u8).any(|mv| slice_cost(mv.into()) == 1 && rest.equals(cube_of(mv.into())))
            };
            let want = (0..45u8).filter(|&half| {
                slice_cost(i) == 2 && half / 15 == mv / 15 && slice_cost(half.into()) == 1
            });
            assert!(halves(mv).eq(want.filter(|&half| begins(half))), "{mv}");
            if let [turn] = turns[..] {
                assert_eq!(from_face_turn(Move::from_index(turn.into()).unwrap()), mv);
            }
        }
        assert_eq!(CLASS_MOVES.map(u64::count_ones), [3, 4, 4, 4]);
        assert_eq!(CLASS_MOVES.iter().sum::<u64>(), AXIS_MOVES);
    }

    /// The costs of STM are the distances within an axis by turns of a face
    /// or of a slice.
    #[test]
    fn slice_costs_are_distances() {
        let unit: Vec<Cube> = ["U", "D", "U D'"]
            .into_iter()
            .flat_map(|text| {
                let turn = crate::cubie::parse_moves(text).unwrap();
                (1..4).map(move |n| CubieCube::SOLVED.apply_moves(&turn.repeat(n)).unwrap())
            })
            .map(|cube| Cube::from_cubie(&cube))
            .collect();
        let is_unit = |cube: Cube| unit.iter().any(|turn| turn.equals(cube));
        assert_eq!(DOUBLES.count_ones(), 18);
        for (from, near) in NEAR.into_iter().enumerate() {
            let cube = cube_of(from);
            assert_eq!(slice_cost(from) == 1, is_unit(cube), "{from}");
            assert!(is_unit(cube) || unit.iter().any(|&turn| is_unit(cube.compose(turn))));
            for axis in 0..AXES {
                let double = DOUBLES >> (PER_AXIS * axis + from) & 1 == 1;
                assert_eq!(double, slice_cost(from) == 2, "{from}");
            }
            for to in 0..PER_AXIS {
                let apart = cube.inverse().compose(cube_of(to));
                assert_eq!(near >> to & 1 == 1, is_unit(apart), "{from} {to}");
            }
        }
    }

    #[test]
    fn moves_act_on_cubes_and_inverses() {
        let mut rng = Rng(11);
        for _ in 0..20 {
            let cube = Cube::from_cubie(&CubieCube::random(&mut rng));
            let inverse = cube.inverse();
            for mv in 0..N_MOVES {
                let child = apply(cube, mv);
                assert!(premove_inverse(inverse, mv).equals(child.inverse()));
            }
        }
    }

    #[test]
    fn conjugates_are_conjugates() {
        for sym in 0..48 {
            for mv in 0..45u8 {
                let image = cube_of(usize::from(conjugate(sym, mv)));
                assert!(image.equals(cube_of(usize::from(mv)).transform(sym)));
            }
        }
    }
}
