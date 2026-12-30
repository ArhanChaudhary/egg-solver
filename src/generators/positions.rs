//! Every position of a small group with the first move of a shortest
//! solution: no table and no search.

use super::set::{GeneratorSet, MoveIndex};
use crate::cubie::CubieCube;
use crate::metric::Metric;
use hashbrown::hash_map::{Entry, HashMap};

/// The largest group whose positions are listed: about 100 MB.
pub const MAX_ORDER: u128 = 2_000_000;

/// See the module docs.
pub struct Positions {
    positions: HashMap<Key, Step>,
}

/// A position: 5 bits for each piece.
type Key = [u8; 16];

fn key(cube: &CubieCube) -> Key {
    let corners = cube.corner_perm.iter().zip(&cube.corner_orient);
    let edges = cube.edge_perm.iter().zip(&cube.edge_orient);
    let pieces = corners.map(|(&piece, &twist)| piece << 2 | twist);
    let pieces = pieces.chain(edges.map(|(&piece, &flip)| piece << 1 | flip));
    let bits = pieces.fold(0, |bits, piece| bits << 5 | u128::from(piece));
    bits.to_le_bytes()
}

/// The first move of a shortest solution, and its length.
#[derive(Clone, Copy)]
struct Step {
    mv: MoveIndex,
    length: u16,
}

impl Positions {
    /// The positions of the group of `set`, or `None` if they are too many.
    #[must_use]
    pub fn new(set: &GeneratorSet) -> Option<Positions> {
        if set.group().order() > MAX_ORDER {
            return None;
        }
        let mut positions = HashMap::new();
        let solved = Step { mv: 0, length: 0 };
        positions.insert(key(&CubieCube::SOLVED), solved);
        // What undoes each move, by generator.
        let undo: Vec<(MoveIndex, usize, CubieCube)> = (0..)
            .zip(set.moves())
            .map(|(i, mv)| (i, mv.generator, mv.cube.inverse()))
            .collect();
        let any_repeat = set.metric() == Metric::Htm;
        let mut last = vec![CubieCube::SOLVED];
        for length in 1.. {
            let mut next = Vec::new();
            for cube in &last {
                for moves in undo.chunk_by(|a, b| a.1 == b.1) {
                    for (mv, _, undo) in moves {
                        let before = cube.compose(undo);
                        match positions.entry(key(&before)) {
                            Entry::Vacant(entry) => {
                                entry.insert(Step { mv: *mv, length });
                                next.push(before);
                            }
                            // (All repeats of a generator lead to the same
                            // positions: those were found from there.)
                            Entry::Occupied(entry) if any_repeat && entry.get().length < length => {
                                break
                            }
                            Entry::Occupied(_) => {}
                        }
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            last = next;
        }
        Some(Positions { positions })
    }

    /// A shortest solution of `cube`, or `None` if it is not of the group.
    #[must_use]
    pub fn solve(&self, set: &GeneratorSet, cube: &CubieCube) -> Option<Vec<MoveIndex>> {
        let mut cube = *cube;
        let mut solution = Vec::new();
        loop {
            let step = self.positions.get(&key(&cube))?;
            if step.length == 0 {
                return Some(solution);
            }
            solution.push(step.mv);
            cube = cube.compose(&set.moves()[usize::from(step.mv)].cube);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::Rng;

    /// Every position of small groups against a plain search by lengths.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn shortest_solutions() {
        for text in [
            "U L",
            "U2, R2",
            "U, D2",
            "R U R' U', F2",
            "U2, D2, R2, L2, F2, B2",
        ] {
            for metric in [Metric::Htm, Metric::Qtm, Metric::Cw] {
                let set = GeneratorSet::parse(text, metric).unwrap();
                let positions = Positions::new(&set).unwrap();
                let mut lengths = std::collections::HashMap::from([(CubieCube::SOLVED, 0)]);
                let mut list = vec![CubieCube::SOLVED];
                let mut i = 0;
                while let Some(cube) = list.get(i).copied() {
                    let length = lengths[&cube] + 1;
                    for mv in set.moves() {
                        lengths
                            .entry(cube.compose(&mv.cube.inverse()))
                            .or_insert_with_key(|c| {
                                list.push(*c);
                                length
                            });
                    }
                    i += 1;
                }
                assert_eq!(list.len() as u128, set.group().order());
                assert_eq!(positions.positions.len(), list.len());
                for cube in list.iter().step_by(list.len().div_ceil(20_000)) {
                    let solution = positions.solve(&set, cube).unwrap();
                    assert_eq!(solution.len(), lengths[cube], "{text} {metric:?}");
                    let end = cube.apply_moves(&set.face_turns(&solution));
                    assert_eq!(end, Some(CubieCube::SOLVED));
                }
                let other = CubieCube::random(&mut Rng(1));
                assert_eq!(positions.solve(&set, &other), None);
            }
        }
    }

    #[test]
    fn large_groups_are_refused() {
        let set = GeneratorSet::parse("U, R", Metric::Qtm).unwrap();
        assert!(Positions::new(&set).is_none());
    }
}
