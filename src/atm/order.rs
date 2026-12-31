//! Which moves may follow others on a side.
//!
//! No axis is turned twice in a row. A search for one solution leaves more
//! paths out (`after`), since a half turn of both faces of an axis (its
//! *slice*) commutes with the slices of the other axes. So if `a` and `b`
//! are moves of one axis with slice `s`, and `m` is made of slices of other
//! axes, then `a m b = (a s) m (s b)`. Of such paths to one position the
//! search keeps
//!
//! * the shorter one, if `b = s` or `a = s`,
//! * else the one whose first move turns the axis's first face by less than
//!   a half turn,
//! * and of `s m` and `m s`, with `m` a slice of a lower axis, the latter.
//!
//! Each step makes the path shorter, or smaller at the first place where it
//! changes (in an order of the moves with the slices last, by axis), so the
//! smallest of the shortest paths to a position is never left out.
//!
//! In STM (`moves::slice_cost`) `a s` can cost more than `a`, if `a` is a
//! quarter turn of a face, or less, if it is that and a half turn of the other
//! face, else as much. So after an `a` of the first kind only `s` is left out,
//! after one of the second kind (or of the third, if it is the larger one)
//! all but the first kind, and after `s` itself everything. The steps are
//! then smaller by cost, else by the number of moves, else as above.

use super::moves::{axis_moves, class_of, ALL_MOVES, AXES, AXIS_OF, N_MOVES, PER_AXIS};

/// What the moves made on a side say about the next one: the last axis (or
/// `NO_AXIS`: none) and, 2 bits for each axis above that, what is left out
/// there: nothing, its slice (1), all but quarter turns of a face (2) or all
/// of its moves (3).
pub(super) type State = u8;

/// The number of a slice within its axis.
const SLICE: usize = 2 + 4 * 2 - 1;

/// The quarter turns of a face, of axis 0.
const FACE_QUARTERS: u64 = 1 << 0 | 1 << 2 | 1 << 3 | 1 << 11;

/// The axis last turned, or `NO_AXIS`.
pub(super) const fn last_axis(state: State) -> u8 {
    state & 3
}

/// What is left out on `axis`.
const fn limit(state: usize, axis: usize) -> usize {
    state >> (2 + 2 * axis) & 3
}

/// The moves allowed in a state.
pub(super) const fn allowed(state: State) -> u64 {
    let state = state as usize;
    let mut allowed = ALL_MOVES;
    let mut axis = 0;
    while axis < AXES {
        if state & 3 == axis || limit(state, axis) == 3 {
            allowed &= !axis_moves(axis);
        } else if limit(state, axis) == 2 {
            allowed &= !((axis_moves(0) & !FACE_QUARTERS) << (PER_AXIS * axis));
        } else if limit(state, axis) == 1 {
            allowed &= !(1 << (PER_AXIS * axis + SLICE));
        }
        axis += 1;
    }
    allowed
}

/// What is left out on an axis after its move numbered `turn` and slices of
/// other axes, in STM if `stm`.
const fn limit_after(turn: usize, stm: bool) -> usize {
    let is_larger = (turn + 1) % 4 >= 2;
    let is_quarter = FACE_QUARTERS >> turn & 1 == 1;
    let has_one_quarter = matches!(class_of(turn), 1 | 2);
    if turn == SLICE || (!stm && is_larger) {
        3
    } else if !stm || is_quarter || !(has_one_quarter || is_larger) {
        1
    } else {
        2
    }
}

/// The state after each move in each state, in ATM and in STM.
static AFTER: [[[State; N_MOVES]; 256]; 2] = [states_after(false), states_after(true)];

const fn states_after(stm: bool) -> [[State; N_MOVES]; 256] {
    let mut after = [[0; N_MOVES]; 256];
    let mut i = 0;
    while i < 256 * N_MOVES {
        let (state, mv) = (i / N_MOVES, i % N_MOVES);
        let (axis, turn) = (mv / PER_AXIS, mv % PER_AXIS);
        let mut next = axis;
        let mut other = 0;
        while other < AXES {
            let limit = if other == axis {
                limit_after(turn, stm)
            } else if turn != SLICE {
                0
            } else if limit(state, other) == 0 && other < axis {
                1
            } else {
                limit(state, other)
            };
            next |= limit << (2 + 2 * other);
            other += 1;
        }
        #[expect(clippy::cast_possible_truncation, reason = "8 bits")]
        let next = next as State;
        after[state][mv] = next;
        i += 1;
    }
    after
}

/// The state after move `mv`, in STM if `STM`, else in ATM. `once`: one path
/// to each position will do. (If not, only the axis turned last counts.)
#[inline(always)]
pub(super) fn after<const STM: bool>(state: State, mv: u8, once: bool) -> State {
    if once {
        AFTER[usize::from(STM)][usize::from(state)][usize::from(mv)]
    } else {
        AXIS_OF[usize::from(mv)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atm::moves::{apply, slice_cost};
    use crate::atm::NO_AXIS;
    use crate::simd::Cube;
    use std::collections::HashSet;

    /// The paths that are kept reach every position up to 3 moves away, by
    /// a shortest path, and few of them twice.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn kept_paths_reach_every_position() {
        let mut seen = HashSet::from([Cube::solved().to_cubie()]);
        let (mut all, mut kept) = (seen.clone(), vec![(Cube::solved(), NO_AXIS)]);
        for (positions, paths) in [(45, 45), (1347, 1347), (39_631, 39_649)] {
            all = (all.iter())
                .flat_map(|cube| (0..N_MOVES).map(|mv| apply(Cube::from_cubie(cube), mv)))
                .map(Cube::to_cubie)
                .filter(|cube| !seen.contains(cube))
                .collect();
            seen.extend(&all);
            assert_eq!(all.len(), positions);
            kept = (kept.iter())
                .flat_map(|&(cube, state)| {
                    (0..45u8)
                        .filter(move |mv| allowed(state) >> mv & 1 == 1)
                        .map(move |mv| (apply(cube, mv.into()), after::<false>(state, mv, true)))
                })
                .collect();
            assert_eq!(kept.len(), paths);
            let reached: HashSet<_> = kept.iter().map(|(cube, _)| cube.to_cubie()).collect();
            assert_eq!(reached, all);
        }
    }

    /// The same in STM, up to 4 moves away.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn kept_paths_reach_every_position_in_stm() {
        let steps: Vec<usize> = (0..N_MOVES).filter(|&mv| slice_cost(mv) == 1).collect();
        assert_eq!(steps.len(), 27);
        let mut seen = HashSet::from([Cube::solved().to_cubie()]);
        let mut all = seen.clone();
        let mut kept = vec![vec![(Cube::solved(), NO_AXIS)]];
        for (positions, paths) in [(27, 27), (501, 501), (9175, 9193), (164_900, 168_780)] {
            all = (all.iter())
                .flat_map(|cube| steps.iter().map(|&mv| apply(Cube::from_cubie(cube), mv)))
                .map(Cube::to_cubie)
                .filter(|cube| !seen.contains(cube))
                .collect();
            seen.extend(&all);
            let mut next = Vec::new();
            for (cost, from) in (1..=2).zip(kept.iter().rev()) {
                for &(cube, state) in from {
                    let moves = (0..45u8).filter(|&mv| {
                        allowed(state) >> mv & 1 == 1 && slice_cost(mv.into()) == cost
                    });
                    next.extend(
                        moves.map(|mv| (apply(cube, mv.into()), after::<true>(state, mv, true))),
                    );
                }
            }
            let reached: HashSet<_> = next.iter().map(|(cube, _)| cube.to_cubie()).collect();
            assert!(all.is_subset(&reached));
            assert_eq!((all.len(), next.len()), (positions, paths));
            kept.push(next);
        }
    }
}
