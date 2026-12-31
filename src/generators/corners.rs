//! The corners' part of a table's coordinate (`cocsep`), up to the symmetries
//! of a set of generators: a class of coordinates that they take to one
//! another has one place in the table.

use super::order::{GripIndex, Moves};
use super::set::{GeneratorSet, Symmetries};
use crate::coord::{cocsep, N_COCSEP};
use crate::cubie::symmetries;
use crate::simd::{Cube, SYM_INVERSES};
use std::sync::LazyLock;

/// What the corners of a cube say: the class of their coordinate, the symmetry
/// that takes the cube to the class's representative, and the least number of
/// moves for the corners.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Entry(u32);

impl Entry {
    fn new(class: usize, sym: usize, depth: u8) -> Entry {
        let entry = class << 14 | sym << 8 | usize::from(depth);
        Entry(u32::try_from(entry).unwrap_or(0))
    }

    #[inline(always)]
    pub(super) fn class(self) -> u32 {
        self.0 >> 14
    }

    #[inline(always)]
    pub(super) fn sym(self) -> usize {
        (self.0 >> 8 & 63) as usize
    }

    #[inline(always)]
    #[expect(clippy::cast_possible_truncation, reason = "the lowest byte")]
    pub(super) fn depth(self) -> u8 {
        self.0 as u8
    }
}
const _: () = assert!(N_COCSEP <= 1 << 18);

/// The symmetry that does what `first` and then `second` do.
#[inline(always)]
fn then(first: u8, second: u8) -> u8 {
    /// By first and second.
    static PRODUCTS: LazyLock<[[u8; 48]; 48]> = LazyLock::new(|| {
        let maps = || symmetries().iter().map(|sym| sym.move_map);
        let mut products = [[0; 48]; 48];
        for (row, first) in products.iter_mut().zip(maps()) {
            for (product, second) in row.iter_mut().zip(maps()) {
                let both = first.map(|mv| second[usize::from(mv)]);
                *product = (0..)
                    .zip(maps())
                    .find(|(_, map)| *map == both)
                    .map_or(0, |(i, _)| i);
            }
        }
        products
    });
    PRODUCTS[usize::from(first)][usize::from(second)]
}

/// The classes of the coordinates.
pub(super) struct Classes {
    /// Of each coordinate its class, and the symmetry that takes it to the
    /// class's representative, its first one.
    of: Vec<(u32, u8)>,
    /// Of each class, the symmetries that leave its representative as it is.
    pub(super) fixing: Vec<Vec<u8>>,
}

/// A cube of each coordinate.
fn cube_of_each() -> Vec<Cube> {
    let mut cubes = vec![None; N_COCSEP];
    cubes[cocsep(Cube::solved())] = Some(Cube::solved());
    let mut reached = vec![Cube::solved()];
    while let Some(cube) = reached.pop() {
        for mv in crate::cubie::Move::ALL {
            let next = cube.apply_move(mv);
            let known = &mut cubes[cocsep(next)];
            if known.is_none() {
                *known = Some(next);
                reached.push(next);
            }
        }
    }
    let cubes = cubes.into_iter();
    cubes.map(|cube| cube.unwrap_or(Cube::solved())).collect()
}

impl Classes {
    /// Those by the symmetries `group`. `cubes`: one of each coordinate.
    fn new(group: &[u8], cubes: &[Cube]) -> Classes {
        const NONE: u32 = u32::MAX;
        let mut classes = Classes {
            of: vec![(NONE, 0); N_COCSEP],
            fixing: Vec::new(),
        };
        for (i, cube) in cubes.iter().enumerate() {
            if classes.of[i].0 != NONE {
                continue;
            }
            let class = u32::try_from(classes.fixing.len()).unwrap_or(NONE);
            let mut fixing = Vec::new();
            for &sym in group {
                let image = cocsep(cube.transform(sym.into()));
                if classes.of[image].0 == NONE {
                    classes.of[image] = (class, SYM_INVERSES[usize::from(sym)]);
                }
                if image == i {
                    fixing.push(sym);
                }
            }
            classes.fixing.push(fixing);
        }
        classes
    }

    pub(super) fn count(&self) -> usize {
        self.fixing.len()
    }
}

/// How many classes there are by the symmetries `group`. (Burnside: as many as
/// one of them leaves coordinates as they are, on average.)
pub(super) fn count_classes(group: &[u8]) -> usize {
    static FIXED: LazyLock<Vec<usize>> = LazyLock::new(|| {
        let cubes = cube_of_each();
        let fixed = |sym: usize| {
            let images = cubes.iter().map(|cube| cocsep(cube.transform(sym)));
            images.enumerate().filter(|(i, image)| i == image).count()
        };
        (0..symmetries().len()).map(fixed).collect()
    });
    let fixed = group.iter().map(|&sym| FIXED[usize::from(sym)]);
    fixed.sum::<usize>() / group.len().max(1)
}

/// The corners' part of the coordinates of a set.
pub(super) struct Corners {
    /// Of each side of a search, grip and coordinate.
    entries: Vec<Entry>,
    n_grips: usize,
    /// 2 if the second side of a search has a half of the table for itself.
    pub(super) halves: usize,
    pub(super) classes: Classes,
}

impl Corners {
    /// Those of `set`; `moves`: of each side, what the moves do.
    pub(super) fn new(set: &GeneratorSet, moves: [&Moves; 2]) -> Corners {
        let Symmetries { same, undoing } = set.symmetries();
        let cubes = cube_of_each();
        let classes = Classes::new(&same, &cubes);
        let mut entries = Vec::new();
        for side in [0, 1] {
            // (The cubes that `n` moves solve are the inverses of what `n`
            // moves make, so products of what the moves do on the other side.)
            let depths = depths(moves[1 - side]);
            // (Unless the second side has a half of the table for itself.)
            let to_first = if side == 0 { 0 } else { undoing.unwrap_or(0) };
            for (grip, depths) in set.grips().iter().zip(depths.chunks(N_COCSEP)) {
                let seen = then(grip.inverse().symmetry(), to_first);
                let to_representative: Vec<u8> = (0..48).map(|sym| then(seen, sym)).collect();
                entries.extend(cubes.iter().zip(depths).map(|(cube, &depth)| {
                    let (class, sym) = classes.of[cocsep(cube.transform(seen.into()))];
                    let sym = to_representative[usize::from(sym)];
                    Entry::new(class as usize, sym.into(), depth)
                }));
            }
        }
        Corners {
            entries,
            n_grips: set.grips().len(),
            halves: if undoing.is_some() { 1 } else { 2 },
            classes,
        }
    }

    /// What the corners of the cube of side `side`, held in `grip`, say.
    #[inline(always)]
    pub(super) fn entry(&self, cube: Cube, side: usize, grip: GripIndex) -> Entry {
        let map = side * self.n_grips + usize::from(grip);
        self.entries[map * N_COCSEP + cocsep(cube)]
    }

    /// Whether every cube is seen as it is.
    pub(super) fn are_as_they_are(&self) -> bool {
        self.entries.iter().all(|entry| entry.sym() == 0)
    }

    /// The largest of the least numbers of moves.
    pub(super) fn max_depth(&self) -> u8 {
        let depths = self.entries.iter().map(|entry| entry.depth());
        depths.max().unwrap_or(0)
    }

    /// The other symmetries that take a cube with this entry to its class's
    /// representative.
    pub(super) fn others(&self, entry: Entry) -> impl Iterator<Item = u8> + '_ {
        let fixing = &self.classes.fixing[entry.class() as usize][1..];
        #[expect(clippy::cast_possible_truncation, reason = "below 48")]
        fixing.iter().map(move |&sym| then(entry.sym() as u8, sym))
    }
}

/// For each grip, the least number of moves to each `cocsep` coordinate from
/// solved in any grip. (0 for those that the moves do not reach.)
pub(super) fn depths(moves: &Moves) -> Vec<u8> {
    let coordinate = |(cube, grip): (Cube, GripIndex)| cocsep(cube) + usize::from(grip) * N_COCSEP;
    let mut depths = vec![u8::MAX; moves.n_grips() * N_COCSEP];
    let mut last: Vec<_> = moves
        .all_grips()
        .map(|grip| (Cube::solved(), grip))
        .collect();
    for solved in &last {
        depths[coordinate(*solved)] = 0;
    }
    // (Lengths beyond any target count as the last one.)
    let lengths = (1..u8::MAX - 1).chain(std::iter::repeat(u8::MAX - 1));
    for depth in lengths {
        let mut next = Vec::new();
        for held in &last {
            for mv in moves.all() {
                let held = moves.turn(*held, mv);
                let to = &mut depths[coordinate(held)];
                if *to == u8::MAX {
                    *to = depth;
                    next.push(held);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        last = next;
    }
    for depth in &mut depths {
        if *depth == u8::MAX {
            *depth = 0;
        }
    }
    depths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::Rng;
    use crate::metric::Metric;

    #[test]
    fn products_of_symmetries() {
        let mut rng = Rng(3);
        let cube = Cube::from_cubie(&crate::cubie::CubieCube::random(&mut rng));
        for first in 0..48 {
            for second in 0..48 {
                let both = cube.transform(first.into()).transform(second.into());
                assert!(both.equals(cube.transform(then(first, second).into())));
            }
        }
    }

    /// Symmetries of a set take a cube to the same class, its representative's
    /// coordinate is that of the class, and there are as many as counted.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn classes_of_sets() {
        let mut rng = Rng(4);
        let cubes = cube_of_each();
        for (text, metric, count) in [
            (
                "U, D, R, L, F, B",
                Metric::Htm,
                Some(crate::coord::N_CLASSES),
            ),
            ("U, D, R, L, F, B", Metric::Cw, None),
            ("U, R, F", Metric::Qtm, None),
            ("U L, F R B", Metric::Cw, Some(N_COCSEP)),
            ("r, U, R", Metric::Htm, None),
            ("r, u", Metric::Cw, None),
        ] {
            let set = GeneratorSet::parse(text, metric).unwrap();
            let [first, second] = super::super::order::Side::both(&set);
            let corners = Corners::new(&set, [&first.moved, &second.moved]);
            let same = set.symmetries().same;
            let n = corners.classes.count();
            assert_eq!(n, count_classes(&same), "{text}");
            assert_eq!(count.unwrap_or(n), n, "{text}");
            for _ in 0..200 {
                let cube = Cube::from_cubie(&crate::cubie::CubieCube::random(&mut rng));
                for side in [0, 1] {
                    let entry = corners.entry(cube, side, 0);
                    let seen = cocsep(cube.transform(entry.sym()));
                    let first = |i: &usize| corners.classes.of[*i].0 == entry.class();
                    assert_eq!((0..N_COCSEP).find(first), Some(seen));
                    for other in corners.others(entry) {
                        assert_eq!(cocsep(cube.transform(other.into())), seen);
                    }
                    for &sym in &same {
                        let image = corners.entry(cube.transform(sym.into()), side, 0);
                        assert_eq!(
                            (image.class(), image.depth()),
                            (entry.class(), entry.depth())
                        );
                    }
                }
            }
            assert!(cubes.iter().enumerate().all(|(i, cube)| cocsep(*cube) == i));
        }
    }

    /// The bounds by corners alone: at most the length of any solution, and
    /// one apart from neighbours at most.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn corner_bounds() {
        for (text, grips) in [("U L, F R B", 1), ("U L, r F", 4)] {
            let set = GeneratorSet::parse(text, Metric::Cw).unwrap();
            assert_eq!(set.grips().len(), grips);
            let sides = crate::generators::order::Side::both(&set);
            let mut rng = Rng(2);
            for half in 0..2 {
                let moves = &sides[1 - half].moved;
                let depths = super::depths(moves);
                let depth = |(cube, grip): (Cube, GripIndex)| {
                    depths[cocsep(cube) + usize::from(grip) * N_COCSEP]
                };
                assert_eq!(depths.iter().filter(|depth| **depth < 1).count(), grips);
                for _ in 0..200 {
                    let mut held = (Cube::solved(), 0);
                    for length in 1..40u8 {
                        let next = moves.turn(held, rng.below_u8(2).into());
                        assert!(depth(next) <= depth(held) + 1);
                        assert!(depth(next) <= length);
                        held = next;
                    }
                }
            }
        }
    }
}
