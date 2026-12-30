//! The lookups of a group of lanes, made together and read together, in loops
//! over all of them.
//!
//! How many children of a node are looked up is unpredictable, and known only
//! at the end of a visit: a loop over them there would stall the thread more
//! often than not. So a visit notes what it asks for (`Batch::ask`, without
//! a branch), and the lookups follow the visits of all lanes of the group.

use super::{turn, turn_other};
use crate::simd::Cube;
use crate::solver::Solver;

/// The faces of `set`, from the lowest.
#[inline(always)]
pub(super) fn faces(mut set: u8) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        let face = set.trailing_zeros() as usize;
        let more = set != 0;
        set &= set.wrapping_sub(1);
        more.then_some(face & 7)
    })
}

/// A byte of 1 for each of eight.
const EACH: u64 = 0x0101_0101_0101_0101;

/// The bounds of a node's children on one side, a byte each by face (the
/// first is the lowest; two are unused).
#[derive(Clone, Copy)]
pub(super) struct Bounds(u64);

impl Bounds {
    /// No bound where nothing is looked up: larger than any.
    pub(super) const NO_BOUND: u8 = 0x7F;
    pub(super) const NONE: Bounds = Bounds(Bounds::NO_BOUND as u64 * EACH);

    /// `bound` for `face` alone.
    #[inline(always)]
    pub(super) fn of(face: u8, bound: u8) -> Bounds {
        Bounds(Bounds::NONE.0 ^ u64::from(bound ^ Bounds::NO_BOUND) << (8 * (face & 7)))
    }

    #[inline(always)]
    pub(super) fn get(self, face: usize) -> u8 {
        self.0.to_le_bytes()[face & 7]
    }

    /// The bounds of two sets of faces with none in common.
    #[inline(always)]
    pub(super) fn and(self, other: Bounds) -> Bounds {
        Bounds(self.0 & other.0)
    }

    /// The faces of bounds up to `left` (below 0x7F).
    #[inline(always)]
    pub(super) fn at_most(self, left: u8) -> u8 {
        // (Bytes from 0x80 up less bytes below it: no borrows.)
        let high = 0x80 * EACH;
        let at_most = ((u64::from(left | 0x80) * EACH).wrapping_sub(self.0) & high) >> 7;
        // (Byte `i`'s bit lands at 56 + `i`.)
        at_most.wrapping_mul(0x0102_0408_1020_4080).to_le_bytes()[7]
    }
}

/// Lanes whose lookups are made together.
pub(super) const GROUP: usize = 8;
const _: () = assert!(GROUP.is_power_of_two() && GROUP <= 32);

/// A table entry, prefetched, and the slot that its value goes to.
#[derive(Clone, Copy)]
pub(super) struct Lookup {
    index: u64,
    corner_bound: u8,
    slot: u8,
}

impl Lookup {
    pub(super) const NONE: Lookup = Lookup {
        index: 0,
        corner_bound: 0,
        slot: 0,
    };

    /// The lookup of `cube`, prefetched.
    #[inline(always)]
    pub(super) fn new(solver: &Solver, cube: Cube, slot: u8) -> Lookup {
        Lookup::by_corners(solver, cube, solver.corner_entry(cube), slot)
    }

    /// `new` for a cube whose corners were looked up (`corner_entry`).
    #[inline(always)]
    fn by_corners(solver: &Solver, cube: Cube, corners: u32, slot: u8) -> Lookup {
        let (index, corner_bound) = solver.index_by_corners(cube, corners);
        solver.prefetch(index);
        Lookup {
            index,
            corner_bound,
            slot,
        }
    }

    #[inline(always)]
    pub(super) fn value(self, solver: &Solver) -> u8 {
        solver.value(self.index, self.corner_bound)
    }
}

/// Turns that lanes ask for, as slots: `8 * row + face`.
struct Slots {
    /// (Written eight at a time.)
    slots: [u8; 8 * GROUP + 8],
    len: usize,
}

/// A cube to look up, and the entry of its corners (`Solver::corner_entry`).
#[derive(Clone, Copy)]
struct Child {
    cube: Cube,
    corners: u32,
    slot: u8,
}

/// The lookups of a group of lanes: each lane asks for turns of one cube in
/// a visit, and has a row for it.
pub(crate) struct Batch {
    /// By row.
    cubes: [Cube; GROUP],
    bounds: [[u8; 8]; GROUP],
    rows: usize,
    /// Turns on the side that a node moves, and turns seen from the other.
    moved: Slots,
    other: Slots,
    /// The lookups made of them.
    children: [Child; 8 * GROUP],
    lookups: [Lookup; 8 * GROUP],
    n_lookups: usize,
}

impl Default for Batch {
    fn default() -> Batch {
        let none = || Slots {
            slots: [0; 8 * GROUP + 8],
            len: 0,
        };
        Batch {
            cubes: [Cube::solved(); GROUP],
            bounds: [Bounds::NONE.0.to_le_bytes(); GROUP],
            rows: 0,
            moved: none(),
            other: none(),
            children: [Child {
                cube: Cube::solved(),
                corners: 0,
                slot: 0,
            }; 8 * GROUP],
            lookups: [Lookup::NONE; 8 * GROUP],
            n_lookups: 0,
        }
    }
}

/// The faces of each set, a byte each from the lowest, and in the highest
/// byte their number.
static FACE_LISTS: [u64; 64] = {
    let mut lists = [0; 64];
    let mut set = 0;
    while set < 64 {
        let (mut face, mut n) = (0, 0);
        while face < 6 {
            if set >> face & 1 == 1 {
                lists[set] |= face << (8 * n);
                n += 1;
            }
            face += 1;
        }
        lists[set] |= n << 56;
        set += 1;
    }
    lists
};

/// What a lane asked for: the row of the bounds, and the number of turns.
#[derive(Clone, Copy)]
pub(super) struct Asked {
    row: usize,
    pub(super) turns: u64,
}

impl Asked {
    pub(super) const NOTHING: Asked = Asked { row: 0, turns: 0 };
}

impl Batch {
    /// Ask for the bounds of the turns `faces` of `cube`: as those of a side
    /// that is moved, or (`other`) as seen from the other side.
    #[inline(always)]
    pub(super) fn ask(&mut self, other: bool, cube: Cube, faces: u8) -> Asked {
        let row = self.rows % GROUP;
        self.rows += 1;
        self.cubes[row] = cube;
        let list = FACE_LISTS[usize::from(faces & 63)];
        let turns = list >> 56;
        let to = if other {
            &mut self.other
        } else {
            &mut self.moved
        };
        // (Without a loop: those after the last are written over.)
        let slots = list.wrapping_add(8 * row as u64 * EACH);
        if let Some(to) = to.slots.get_mut(to.len..).and_then(<[u8]>::first_chunk_mut) {
            *to = slots.to_le_bytes();
        }
        let n = turns as usize;
        to.len += n;
        Asked { row, turns }
    }

    /// The bounds that a lane asked for in the last round.
    #[inline(always)]
    pub(super) fn bounds(&self, asked: Asked) -> Bounds {
        Bounds(u64::from_le_bytes(self.bounds[asked.row % GROUP]))
    }

    /// Make the lookups that were asked for: in two loops, so that the long
    /// chain of one lookup keeps fewer others out of the processor's window.
    #[inline(always)]
    pub(super) fn make(&mut self, solver: &Solver) {
        let (n, others) = (self.moved.len, self.other.len);
        let (moved, other) = self.children.split_at_mut(n.min(8 * GROUP));
        look_up_corners(moved, &self.cubes, &self.moved, solver, turn);
        look_up_corners(other, &self.cubes, &self.other, solver, turn_other);
        self.n_lookups = n + others;
        let children = self.children.iter().take(self.n_lookups);
        for (child, to) in children.zip(&mut self.lookups) {
            *to = Lookup::by_corners(solver, child.cube, child.corners, child.slot);
        }
        (self.moved.len, self.other.len) = (0, 0);
    }

    /// Read the lookups made.
    #[inline(always)]
    pub(super) fn read(&mut self, solver: &Solver) {
        self.bounds = [Bounds::NONE.0.to_le_bytes(); GROUP];
        let bounds = self.bounds.as_flattened_mut();
        for lookup in self.lookups.iter().take(self.n_lookups) {
            bounds[usize::from(lookup.slot) % (8 * GROUP)] = lookup.value(solver);
        }
        self.rows = 0;
    }
}

/// Make the children of `slots`, whose turns `turn` makes, and look their
/// corners up.
#[inline(always)]
fn look_up_corners(
    to: &mut [Child],
    cubes: &[Cube; GROUP],
    slots: &Slots,
    solver: &Solver,
    turn: impl Fn(Cube, usize) -> Cube,
) {
    for (&slot, to) in slots.slots.iter().take(slots.len).zip(to) {
        let cube = turn(cubes[usize::from(slot >> 3) % GROUP], usize::from(slot & 7));
        *to = Child {
            cube,
            corners: solver.corner_entry(cube),
            slot,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::Rng;
    use crate::cw::FACES;
    use crate::metric::Metric;

    #[test]
    fn bounds_by_face() {
        let mut rng = Rng(6);
        for _ in 0..10_000 {
            let asked = rng.below_u8(64);
            let mut bytes = [Bounds::NO_BOUND; 8];
            for face in faces(asked) {
                bytes[face] = rng.below_u8(30);
            }
            let bounds = Bounds(u64::from_le_bytes(bytes));
            let left = rng.below_u8(61);
            let allowed = faces(asked).filter(|&face| bytes[face] <= left);
            assert_eq!(
                bounds.at_most(left),
                allowed.fold(0, |set, face| set | 1 << face)
            );
            let (face, bound) = (rng.below_u8(6), rng.below_u8(30));
            for (i, &byte) in bytes.iter().enumerate() {
                assert_eq!(bounds.get(i), byte);
                let alone = if i == usize::from(face) {
                    bound
                } else {
                    Bounds::NO_BOUND
                };
                assert_eq!(Bounds::of(face, bound).get(i), alone);
                if asked >> face & 1 == 0 {
                    let both = Bounds::of(face, bound).and(bounds);
                    assert_eq!(both.get(i), alone.min(byte));
                }
            }
        }
    }

    /// Every lane's turns get their own values, whatever the others ask for.
    #[test]
    fn a_batch_gives_each_lane_its_bounds() {
        // (Under Miri with corner bounds that are quick to make, and few.)
        let corners = if cfg!(miri) {
            crate::tables::Cocsep::truncated(1)
        } else {
            crate::tables::Cocsep::generate_metric(Metric::Cw).unwrap()
        };
        let table = crate::tables::H48Table::zeroed(0, 14);
        let solver = Solver::with_metric(&corners, &table, Metric::Cw).unwrap();
        let mut batch = Batch::default();
        let mut rng = Rng(9);
        for _ in 0..if cfg!(miri) { 4 } else { 200 } {
            batch.read(&solver);
            let asked: Vec<_> = (0..=rng.below_usize(GROUP))
                .map(|_| {
                    let cube = crate::cubie::CubieCube::random(&mut rng);
                    let (cube, set) = (Cube::from_cubie(&cube), 1 + rng.below_u8(63));
                    let other = rng.below_u8(2) == 1;
                    (cube, set, other, batch.ask(other, cube, set))
                })
                .collect();
            batch.make(&solver);
            batch.read(&solver);
            for (cube, set, other, asked) in asked {
                assert_eq!(asked.turns, u64::from(set.count_ones()));
                let bounds = batch.bounds(asked);
                for face in 0..FACES {
                    let child = if other {
                        turn_other(cube, face)
                    } else {
                        turn(cube, face)
                    };
                    let bound = if set >> face & 1 == 1 {
                        solver.lower_bound(child)
                    } else {
                        Bounds::NO_BOUND
                    };
                    assert_eq!(bounds.get(face), bound);
                }
            }
        }
    }
}
