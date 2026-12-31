//! Every position that a small set of generators solves with the first move of a
//! shortest solution: no table and no search. (Positions are cubes as they are
//! held.)

use super::effect::Effect;
use super::search::{Sequences, MAX_LENGTH};
use super::set::{GeneratorSet, MoveIndex};
use crate::cubie::CubieCube;
use crate::metric::Metric;
use crate::solutions::{Collector, Options, Solutions, Stopped};
use crate::symstart::SymFilter;
use hashbrown::hash_map::{Entry, HashMap};
use std::time::Instant;

/// The largest group whose positions are listed: about 200 MB.
pub const MAX_ORDER: u128 = 2_000_000;

/// See the module docs.
pub struct Positions<'s> {
    set: &'s GeneratorSet,
    /// What each move does.
    effects: Vec<Effect>,
    steps: HashMap<Key, Step>,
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

impl<'s> Positions<'s> {
    /// The positions that `set` solves, or `None` if they are too many.
    #[must_use]
    pub fn new(set: &'s GeneratorSet) -> Option<Positions<'s>> {
        if set.solvable().count() > MAX_ORDER {
            return None;
        }
        let mut positions = HashMap::new();
        let solved = Step { mv: 0, length: 0 };
        positions.insert(key(&CubieCube::SOLVED), solved);
        let effects: Vec<Effect> = set.moves().iter().map(|mv| set.effect(mv)).collect();
        // What undoes each move, by generator.
        let undo: Vec<(MoveIndex, usize, Effect)> = (0..)
            .zip(set.moves().iter().zip(&effects))
            .map(|(i, (mv, effect))| (i, mv.generator, effect.inverse()))
            .collect();
        let any_repeat = set.metric() == Metric::Htm;
        let mut last = vec![CubieCube::SOLVED];
        for length in 1.. {
            let mut next = Vec::new();
            for cube in &last {
                for moves in undo.chunk_by(|a, b| a.1 == b.1) {
                    for (mv, _, undo) in moves {
                        let before = undo.on(cube);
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
        Some(Positions {
            set,
            effects,
            steps: positions,
        })
    }

    /// A shortest solution of `cube`, or `None` if there is none.
    #[must_use]
    pub fn solve(&self, cube: &CubieCube) -> Option<Vec<MoveIndex>> {
        let mut cube = *cube;
        let mut solution = Vec::new();
        loop {
            let step = self.steps.get(&key(&cube))?;
            if step.length == 0 {
                return Some(solution);
            }
            solution.push(step.mv);
            cube = self.effects[usize::from(step.mv)].on(&cube);
        }
    }

    /// Every solution of `cube` within the limits of `options`: those of
    /// `Search::solve_all`.
    #[must_use]
    pub fn solve_all(&self, cube: &CubieCube, options: &Options) -> Solutions<MoveIndex> {
        let notation = Sequences::new(self.set);
        if *cube == CubieCube::SOLVED {
            return Collector::solved(notation, options);
        }
        let mut collector = Collector::new(notation, options, SymFilter::NONE);
        let shortest = self.steps.get(&key(cube)).map(|step| step.length);
        if let Some(shortest) = shortest.and_then(|length| u8::try_from(length).ok()) {
            collector.start(shortest);
            let mut walk = Walk {
                positions: self,
                options,
                collector,
                started: Instant::now(),
                steps: 0,
                moves: Vec::new(),
                path: vec![*cube],
            };
            for length in shortest..=MAX_LENGTH {
                if length > walk.collector.limit() {
                    break;
                }
                walk.on(length);
                if !walk.collector.iteration_done(length, 1) {
                    break;
                }
            }
            collector = walk.collector;
        }
        collector.finish()
    }
}

/// A search for all solutions of a length.
struct Walk<'w> {
    positions: &'w Positions<'w>,
    options: &'w Options<'w>,
    collector: Collector<Sequences>,
    started: Instant,
    steps: u32,
    moves: Vec<MoveIndex>,
    /// The cube before and after each move.
    path: Vec<CubieCube>,
}

impl Walk<'_> {
    /// Go on from the end of the path with `left` moves. False if the search
    /// is to stop.
    fn on(&mut self, left: u8) -> bool {
        let Some(&cube) = self.path.last() else {
            return true;
        };
        if left == 0 {
            return self.collector.offer(&self.moves);
        }
        self.steps = self.steps.wrapping_add(1);
        if self.steps.is_multiple_of(1024) {
            let is_over = |limit| self.started.elapsed() >= limit;
            let reason = if self.options.cancelled() {
                Some(Stopped::Cancelled)
            } else {
                let is_over = self.options.time_limit.is_some_and(is_over);
                is_over.then_some(Stopped::Time)
            };
            if let Some(reason) = reason {
                self.collector.stop(reason);
                return false;
            }
        }
        let moves = self.positions.set.moves();
        // (In HTM no generator follows itself.)
        let last = self
            .moves
            .last()
            .map(|&mv| moves[usize::from(mv)].generator);
        let last = last.filter(|_| self.positions.set.metric() == Metric::Htm);
        for (i, (mv, effect)) in (0..).zip(moves.iter().zip(&self.positions.effects)) {
            if last == Some(mv.generator) {
                continue;
            }
            let next = effect.on(&cube);
            let step = self.positions.steps.get(&key(&next));
            if step.is_none_or(|step| step.length >= left.into()) || self.path.contains(&next) {
                continue;
            }
            self.moves.push(i);
            self.path.push(next);
            let goes_on = self.on(left - 1);
            self.moves.pop();
            self.path.pop();
            if !goes_on {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::Rng;
    use crate::generators::{search::Search, table::Table, word::Word};
    use crate::solver::Stats;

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
            "M, U",
            "M, E, S",
            "M2, u",
            "r R', F2",
            "r2, U2",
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
                            .entry(set.effect(mv).inverse().on(&cube))
                            .or_insert_with_key(|c| {
                                list.push(*c);
                                length
                            });
                    }
                    i += 1;
                }
                assert_eq!(list.len() as u128, set.solvable().count(), "{text}");
                assert_eq!(positions.steps.len(), list.len());
                for cube in list.iter().step_by(list.len().div_ceil(20_000)) {
                    let solution = positions.solve(cube).unwrap();
                    assert_eq!(solution.len(), lengths[cube], "{text} {metric:?}");
                    let end = cube.apply_moves(&set.face_turns(&solution));
                    assert_eq!(end, Some(CubieCube::SOLVED));
                    assert!(set.solvable().contains(cube));
                    // The same as it is written, from the grip that the cube
                    // is held in.
                    let written = Word::parse(&set.write(&solution)).unwrap().effect;
                    assert_eq!(written.on(cube), CubieCube::SOLVED, "{text} {metric:?}");
                }
                let other = CubieCube::random(&mut Rng(1));
                assert!(!set.solvable().contains(&other));
                assert_eq!(positions.solve(&other), None);
            }
        }
    }

    /// Lists of solutions, against those of the search with a table.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn all_solutions() {
        for (text, metric, options) in [
            ("U2, R2", Metric::Qtm, Options::plus(4)),
            ("U, D2", Metric::Htm, Options::max_length(4)),
            ("U L", Metric::Htm, Options::plus(5)),
            ("U, D2", Metric::Cw, Options::plus(3).with_max_solutions(5)),
            (
                "U2, D2, R2, L2, F2, B2",
                Metric::Htm,
                Options::all_optimal(),
            ),
            ("R U R' U', F2", Metric::Qtm, Options::plus(1)),
            ("M, U", Metric::Qtm, Options::max_length(8)),
            ("M, U", Metric::Htm, Options::all_optimal()),
            ("M2, u", Metric::Cw, Options::plus(3)),
            ("M, E, S", Metric::Htm, Options::max_length(4)),
        ] {
            let set = GeneratorSet::parse(text, metric).unwrap();
            let positions = Positions::new(&set).unwrap();
            let table = Table::generate(&set, 0, 4, 2, |_| {}).unwrap();
            let search = Search::new(&table);
            let mut rng = Rng(3);
            let cubes: Vec<_> = (0..12)
                .map(|length| {
                    (0..length).fold(CubieCube::SOLVED, |cube, _| {
                        set.effect(&set.moves()[rng.below_usize(set.moves().len())])
                            .on(&cube)
                    })
                })
                .chain([CubieCube::random(&mut Rng(4))])
                .collect();
            let get = |i: usize| cubes.get(i).copied();
            let done = |i: usize, list: Solutions<MoveIndex>, _: Stats, _: f64| {
                let expected = positions.solve_all(&cubes[i], &options);
                assert_eq!(list.optimal, expected.optimal);
                assert_eq!(list.truncated, expected.truncated);
                assert_eq!(list.solutions.len(), expected.solutions.len());
                if !list.truncated {
                    assert_eq!(list, expected, "{text}");
                }
            };
            search.solve_all(&get, 2, 4, 1, &options, &done).unwrap();
        }
    }

    #[test]
    fn large_groups_are_refused() {
        let set = GeneratorSet::parse("U, R", Metric::Qtm).unwrap();
        assert!(Positions::new(&set).is_none());
    }
}
