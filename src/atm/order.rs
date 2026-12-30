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

use super::moves::{axis_moves, ALL_MOVES, AXES, AXIS_OF, N_MOVES, PER_AXIS};

/// What the moves made on a side say about the next one: the last axis (or
/// `NO_AXIS`: none) and, 2 bits for each axis above that, what is left out
/// there: nothing, its slice (1) or all of its moves (2).
pub(super) type State = u8;

/// The number of a slice within its axis.
const SLICE: usize = 2 + 4 * 2 - 1;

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
        if state & 3 == axis || limit(state, axis) > 1 {
            allowed &= !axis_moves(axis);
        } else if limit(state, axis) == 1 {
            allowed &= !(1 << (PER_AXIS * axis + SLICE));
        }
        axis += 1;
    }
    allowed
}

/// The state after each move in each state.
static AFTER: [[State; N_MOVES]; 256] = {
    let mut after = [[0; N_MOVES]; 256];
    let mut i = 0;
    while i < 256 * N_MOVES {
        let (state, mv) = (i / N_MOVES, i % N_MOVES);
        let (axis, turn) = (mv / PER_AXIS, mv % PER_AXIS);
        let mut next = axis;
        let mut other = 0;
        while other < AXES {
            let limit = if other == axis {
                1 + ((turn + 1) % 4 >= 2) as usize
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
};

/// The state after move `mv`. `once`: one path to each position will do.
/// (If not, only the axis turned last counts.)
#[inline(always)]
pub(super) fn after(state: State, mv: u8, once: bool) -> State {
    if once {
        AFTER[usize::from(state)][usize::from(mv)]
    } else {
        AXIS_OF[usize::from(mv)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atm::moves::apply;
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
                        .map(move |mv| (apply(cube, mv.into()), after(state, mv, true)))
                })
                .collect();
            assert_eq!(kept.len(), paths);
            let reached: HashSet<_> = kept.iter().map(|(cube, _)| cube.to_cubie()).collect();
            assert_eq!(reached, all);
        }
    }
}
