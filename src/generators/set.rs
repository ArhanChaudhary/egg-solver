//! A set of generators, the moves that it gives in a metric, and how
//! sequences of them are written.
//!
//! Slices, wide moves and rotations turn the whole cube (`layers`), so that the
//! same move does something else after them. `GeneratorSet::grips` are the ways
//! in which the cube can be held then. A cube is solved in whichever grip.
//!
//! Often the grip does not matter: with the turns of all faces and slices, say,
//! the moves of any grip do the same as those of the first one, in another
//! order. Then a solution is searched for as if the cube were held as at
//! first throughout, and its moves are renamed when it is written. Rotations do
//! nothing then, and are left out.

use super::effect::{from_first, Effect};
use super::group::Solvable;
use super::word::{repeated, Word, WordError};
use crate::coord::{cocsep, edge_key};
use crate::cubie::{format_moves, symmetries, CubieCube};
use crate::layers::{face_turns, layer, Grip};
use crate::metric::Metric;
use crate::simd::Cube;
use std::collections::HashSet;
use std::fmt::Write as _;

/// The number of a move of a set.
pub type MoveIndex = u16;

/// The most moves of a set.
pub const MAX_MOVES: usize = 10_000;

/// Why there is no set of generators.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SetError {
    /// A generator that cannot be read.
    #[error("invalid generator {text:?}: {error}")]
    Word { text: String, error: WordError },
    /// ATM, whose moves are pairs of face turns.
    #[error("generators do not support {0} (supported: htm, qtm, cw)")]
    Metric(Metric),
    /// No generator changes the cube.
    #[error("generators have no effect")]
    NoMoves,
    /// More than `MAX_MOVES` moves.
    #[error("generators have {0} moves (maximum: {MAX_MOVES})")]
    TooManyMoves(usize),
}

/// A generator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Generator {
    /// As it was given, with single spaces.
    pub text: String,
    pub word: Word,
    /// How often it must be repeated to change nothing.
    pub order: u32,
}

impl Generator {
    fn new(text: &str) -> Result<Generator, SetError> {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let word = match Word::parse(&text) {
            Ok(word) => word,
            Err(error) => return Err(SetError::Word { text, error }),
        };
        let repeats = powers(&word.effect).take_while(|effect| *effect != Effect::NONE);
        let order = u32::try_from(repeats.count() + 1).unwrap_or(u32::MAX);
        Ok(Generator { text, word, order })
    }

    /// It `power` times (backwards if negative) as text: `(U L)10`, `U'`.
    fn write(&self, power: i32, text: &mut String) {
        // (Of a single turn, the characters after the name of the layer.)
        let symbols: Vec<char> = self.text.chars().collect();
        let suffix = layer(&symbols).map(|(_, len)| symbols.len() - len);
        let suffix = suffix.filter(|_| self.word.turns.len() == 1);
        if suffix == Some(0) || suffix == Some(1) && power == 1 {
            text.push_str(&self.text);
        } else {
            let _ = write!(text, "({})", self.text);
        }
        if power.unsigned_abs() != 1 {
            let _ = write!(text, "{}", power.unsigned_abs());
        }
        if power < 0 {
            text.push('\'');
        }
    }
}

/// `effect`, `effect` twice, three times, ...
fn powers(effect: &Effect) -> impl Iterator<Item = Effect> + '_ {
    std::iter::successors(Some(*effect), |last| Some(last.then(effect)))
}

/// A move: a generator, repeated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Move {
    pub generator: usize,
    /// How often. (Negative: its inverse as often.)
    pub power: i32,
    pub effect: Effect,
    /// The first move of its group: any two moves of a group are one move
    /// apart, in either order of making them.
    pub group: MoveIndex,
}

/// The most moves of a set whose groups are looked for. (Those of a set with
/// more are the repeats of a generator.)
const MAX_GROUPED: usize = 2_000;

/// The symmetries of a set of generators, by their numbers in
/// `cubie::symmetries`: a cube and what it is seen as through one of them are
/// equally far from solved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symmetries {
    /// Those that take the moves to one another, the identity first.
    pub same: Vec<u8>,
    /// The first one that takes the moves to what undoes them: the identity if
    /// every move can be undone by one, or none.
    pub undoing: Option<u8>,
}

/// A set of generators with its moves in a metric.
#[derive(Clone, Debug)]
pub struct GeneratorSet {
    metric: Metric,
    generators: Vec<Generator>,
    moves: Vec<Move>,
    grips: Vec<Grip>,
    solvable: Solvable,
}

impl GeneratorSet {
    /// The set of the generators in `text`, separated by commas, semicolons
    /// or line breaks. Their moves in `metric`, each of length 1:
    ///
    /// * QTM: each generator and its inverse,
    /// * HTM: each generator repeated any number of times,
    /// * CW: each generator as it is written.
    ///
    /// Of moves that do the same, only one is left, and none that does
    /// nothing.
    ///
    /// # Errors
    /// If a generator cannot be read, the metric is ATM or STM, or there are no
    /// moves or too many.
    pub fn parse(text: &str, metric: Metric) -> Result<GeneratorSet, SetError> {
        let generators = text
            .split([',', ';', '\n'])
            .filter(|part| !part.trim().is_empty())
            .map(Generator::new)
            .collect::<Result<Vec<_>, _>>()?;
        if metric.turns_axes() {
            return Err(SetError::Metric(metric));
        }
        let mut seen = HashSet::new();
        let mut moves = Vec::new();
        for (i, generator) in generators.iter().enumerate() {
            let order = i32::try_from(generator.order).unwrap_or(i32::MAX);
            for (power, effect) in (1..order).zip(powers(&generator.word.effect)) {
                let is_move = match metric {
                    Metric::Qtm => power == 1 || power == order - 1,
                    Metric::Cw => power == 1,
                    Metric::Htm | Metric::Atm | Metric::Stm => true,
                };
                if is_move && seen.insert(effect) {
                    let backwards = metric != Metric::Cw && power > order / 2;
                    moves.push(Move {
                        generator: i,
                        power: if backwards { power - order } else { power },
                        effect,
                        group: 0,
                    });
                }
            }
        }
        let mut grips = vec![Grip::FIRST];
        if any_grip_is_the_first(&moves) {
            // (Rather a move that does not turn the whole cube.)
            let still = moves.iter().filter(|mv| mv.effect.grip == Grip::FIRST);
            let still: HashSet<CubieCube> = still.map(|mv| mv.effect.cube).collect();
            let mut seen = HashSet::from([CubieCube::SOLVED]);
            moves.retain(|mv| {
                let is_best = mv.effect.grip == Grip::FIRST || !still.contains(&mv.effect.cube);
                is_best && seen.insert(mv.effect.cube)
            });
        } else {
            grips = all_grips(&moves);
        }
        if moves.is_empty() {
            return Err(SetError::NoMoves);
        }
        if moves.len() > MAX_MOVES {
            return Err(SetError::TooManyMoves(moves.len()));
        }
        let solvable = Solvable::new(grips.len(), |grip| {
            let effects = generators.iter().map(|generator| generator.word.effect);
            effects.map(|e| seen_from_first(&grips, grip, &e)).collect()
        });
        let mut set = GeneratorSet {
            metric,
            generators,
            moves,
            grips,
            solvable,
        };
        set.group_moves();
        Ok(set)
    }

    /// Put the moves of each group next to one another, and in a group those
    /// that do the same to the coordinates of the other side's cube.
    fn group_moves(&mut self) {
        let effects: Vec<Effect> = self.moves.iter().map(|mv| self.effect(mv)).collect();
        let undone: Vec<Effect> = effects.iter().map(Effect::inverse).collect();
        let is_move: HashSet<&Effect> = effects.iter().collect();
        let is_apart = |a: usize, b: usize| {
            is_move.contains(&undone[a].then(&effects[b]))
                && is_move.contains(&undone[b].then(&effects[a]))
                && is_move.contains(&effects[a].then(&undone[b]))
                && is_move.contains(&effects[b].then(&undone[a]))
        };
        let n = effects.len();
        let is_large = n > MAX_GROUPED;
        let are_repeats = self.metric == Metric::Htm;
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for i in 0..n {
            let fits = |group: &&mut Vec<usize>| {
                if is_large {
                    are_repeats && self.moves[group[0]].generator == self.moves[i].generator
                } else {
                    group.iter().all(|&other| is_apart(other, i))
                }
            };
            match groups.iter_mut().find(fits) {
                Some(group) => group.push(i),
                None => groups.push(vec![i]),
            }
        }
        let mut moves = Vec::with_capacity(n);
        for mut group in groups {
            group.sort_by_key(|&i| full_coordinate(Cube::from_cubie(&undone[i].cube)));
            let first = MoveIndex::try_from(moves.len()).unwrap_or(0);
            moves.extend(group.iter().map(|&i| Move {
                group: first,
                ..self.moves[i]
            }));
        }
        self.moves = moves;
    }

    #[must_use]
    pub fn metric(&self) -> Metric {
        self.metric
    }

    #[must_use]
    pub fn generators(&self) -> &[Generator] {
        &self.generators
    }

    /// The moves, those of each group one after the other.
    #[must_use]
    pub fn moves(&self) -> &[Move] {
        &self.moves
    }

    /// The grips that the moves lead to and that matter, the first one first.
    #[must_use]
    pub fn grips(&self) -> &[Grip] {
        &self.grips
    }

    /// The cubes that the generators solve.
    #[must_use]
    pub fn solvable(&self) -> &Solvable {
        &self.solvable
    }

    /// What a move does, as far as it matters.
    #[must_use]
    pub fn effect(&self, mv: &Move) -> Effect {
        let mut effect = mv.effect;
        if self.grips.len() == 1 {
            effect.grip = Grip::FIRST;
        }
        effect
    }

    /// What a move of effect `effect` does from grip `grip`, seen from the
    /// first one, and the grip after it. (By their numbers in `grips`.)
    #[must_use]
    pub fn seen_from_first(&self, grip: usize, effect: &Effect) -> (CubieCube, usize) {
        seen_from_first(&self.grips, grip, effect)
    }

    fn effects(&self) -> HashSet<Effect> {
        self.moves.iter().map(|mv| self.effect(mv)).collect()
    }

    /// Whether every move can be undone by one move.
    #[must_use]
    pub fn has_inverses(&self) -> bool {
        let effects = self.effects();
        effects.iter().all(|mv| effects.contains(&mv.inverse()))
    }

    /// Whether the half turns of all three slices are moves (`M2`, or `R2 L2`).
    #[must_use]
    pub fn has_slice_half_turns(&self) -> bool {
        let effects = self.effects();
        let half_turns = [[1, 4], [7, 10], [13, 16]].map(|turns| Effect::of(&turns).cube);
        half_turns
            .iter()
            .all(|cube| effects.iter().any(|mv| mv.cube == *cube))
    }

    /// See `Symmetries`.
    #[must_use]
    pub fn symmetries(&self) -> Symmetries {
        let effects = self.effects();
        let takes_them_to = |undone: bool| {
            let effects = &effects;
            (0..).zip(symmetries()).filter_map(move |(i, sym)| {
                let mut images = effects.iter().map(|mv| mv.conjugate(sym));
                let is_one = images.all(|image| {
                    let image = if undone { image.inverse() } else { image };
                    effects.contains(&image)
                });
                is_one.then_some(i)
            })
        };
        Symmetries {
            same: takes_them_to(false).collect(),
            undoing: takes_them_to(true).next(),
        }
    }

    /// Whether every move is an odd permutation of the corners, so that the
    /// lengths of a cube's solutions are all even or all odd.
    #[must_use]
    pub fn has_parity(&self) -> bool {
        let mut moves = self.moves.iter();
        moves.all(|mv| mv.effect.cube.corner_parity() == 1)
    }

    /// Whether `other` has the same moves (however its generators are
    /// written).
    #[must_use]
    pub fn same_moves(&self, other: &GeneratorSet) -> bool {
        self.effects() == other.effects()
    }

    /// Whether some move turns the whole cube.
    #[must_use]
    pub fn turns_the_cube(&self) -> bool {
        self.moves.iter().any(|mv| mv.effect.grip != Grip::FIRST)
    }

    /// The generators as text, which `parse` reads.
    #[must_use]
    pub fn text(&self) -> String {
        let texts: Vec<&str> = self.generators.iter().map(|g| g.text.as_str()).collect();
        texts.join(", ")
    }

    /// The moves with these numbers. If the grip does not matter, they are
    /// numbered as if the cube were held as at first throughout: those that
    /// do the same as it is held.
    fn as_held<'a>(&'a self, moves: &'a [MoveIndex]) -> impl Iterator<Item = &'a Move> {
        let mut grip = Grip::FIRST;
        let is_renamed = self.grips.len() == 1;
        moves.iter().filter_map(move |&mv| {
            let mv = self.moves.get(usize::from(mv))?;
            if !is_renamed || grip == Grip::FIRST {
                grip = grip.then(mv.effect.grip);
                return Some(mv);
            }
            let cube = from_first(&mv.effect.cube, grip.inverse());
            let held = self.moves.iter().find(|mv| mv.effect.cube == cube)?;
            grip = grip.then(held.effect.grip);
            Some(held)
        })
    }

    /// The generators of a sequence of moves, each with how often it is
    /// repeated (negative: its inverse).
    fn steps(&self, moves: &[MoveIndex]) -> Vec<(&Generator, i32)> {
        let moves = self.as_held(moves);
        let mut steps: Vec<(usize, i32)> = Vec::new();
        for mv in moves {
            match steps.last_mut() {
                Some((last, power))
                    if *last == mv.generator && power.signum() == mv.power.signum() =>
                {
                    *power += mv.power;
                }
                _ => steps.push((mv.generator, mv.power)),
            }
        }
        let steps = steps.into_iter();
        steps
            .map(|(i, power)| (&self.generators[i], power))
            .collect()
    }

    /// A sequence of moves as text: `(U L)10 (F R B)'`. Repeats of a
    /// generator are written together: three moves of CW as `(U L)3`.
    #[must_use]
    pub fn write(&self, moves: &[MoveIndex]) -> String {
        let mut text = String::new();
        for (generator, power) in self.steps(moves) {
            if !text.is_empty() {
                text.push(' ');
            }
            generator.write(power, &mut text);
        }
        text
    }

    /// The turns of faces that do the same as a sequence of moves but for how
    /// the cube is held (`layers::face_turns`): those of `write`'s text.
    #[must_use]
    pub fn face_turns(&self, moves: &[MoveIndex]) -> Vec<u8> {
        let steps = self.steps(moves).into_iter();
        let turns = steps.flat_map(|(generator, power)| {
            repeated(
                &generator.word.turns,
                power.unsigned_abs() as usize,
                power < 0,
            )
        });
        let mut grip = Grip::FIRST;
        face_turns(&turns.collect::<Vec<_>>(), &mut grip)
    }

    /// One line about the set, for people.
    #[must_use]
    pub fn describe(&self) -> String {
        let parts = self.generators.iter().map(|generator| {
            let mut grip = Grip::FIRST;
            let turns = format_moves(&face_turns(&generator.word.turns, &mut grip));
            let rotation = (grip != Grip::FIRST).then(|| "a rotation".to_string());
            let parts = [Some(turns).filter(|turns| !turns.is_empty()), rotation];
            let parts: Vec<String> = parts.into_iter().flatten().collect();
            format!("({}) of order {}", parts.join(" and "), generator.order)
        });
        let parts: Vec<String> = parts.collect();
        let grips = match self.grips.len() {
            1 => String::new(),
            n => format!(" in {n} grips"),
        };
        format!(
            "{}; {} moves in {}; they reach {} positions{grips}",
            parts.join(", "),
            self.moves.len(),
            self.metric.name(),
            self.solvable.count(),
        )
    }
}

/// All that a table can say of a cube: what does the same to two cubes that
/// have this in common (moves of the other side of a search) leads to cubes
/// that have it in common, seen through any symmetry.
pub(super) fn full_coordinate(cube: Cube) -> (usize, u64) {
    (cocsep(cube), edge_key(cube))
}

/// Whether `moves` do the same, in some order, however the cube is held, and
/// each of them turns the whole cube only as it stays the same move.
fn any_grip_is_the_first(moves: &[Move]) -> bool {
    let cubes: HashSet<CubieCube> = moves.iter().map(|mv| mv.effect.cube).collect();
    let grips: HashSet<Grip> = moves.iter().map(|mv| mv.effect.grip).collect();
    let is_same_after = |mv: &Move| from_first(&mv.effect.cube, mv.effect.grip) == mv.effect.cube;
    let mut from_all = (grips.iter())
        .filter(|grip| **grip != Grip::FIRST)
        .flat_map(|grip| cubes.iter().map(|cube| from_first(cube, *grip)));
    moves.iter().all(is_same_after) && from_all.all(|cube| cubes.contains(&cube))
}

/// The grips that `moves` lead to.
fn all_grips(moves: &[Move]) -> Vec<Grip> {
    let mut grips = vec![Grip::FIRST];
    let mut i = 0;
    while let Some(&grip) = grips.get(i) {
        for mv in moves {
            let next = grip.then(mv.effect.grip);
            if !grips.contains(&next) {
                grips.push(next);
            }
        }
        i += 1;
    }
    grips
}

/// `GeneratorSet::seen_from_first`.
fn seen_from_first(grips: &[Grip], grip: usize, effect: &Effect) -> (CubieCube, usize) {
    let next = grips[grip].then(effect.grip);
    let next = grips.iter().position(|&grip| grip == next);
    (from_first(&effect.cube, grips[grip]), next.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(text: &str, metric: Metric) -> GeneratorSet {
        GeneratorSet::parse(text, metric).unwrap()
    }

    /// The moves of a set, each as text.
    fn moves(set: &GeneratorSet) -> Vec<String> {
        (0..set.moves.len())
            .map(|i| set.write(&[MoveIndex::try_from(i).unwrap()]))
            .collect()
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn moves_of_each_metric() {
        let text = "U L, F R B";
        let qtm = set(text, Metric::Qtm);
        assert_eq!(moves(&qtm), ["(U L)", "(U L)'", "(F R B)", "(F R B)'"]);
        assert_eq!(moves(&set(text, Metric::Cw)), ["(U L)", "(F R B)"]);
        let htm = set(text, Metric::Htm);
        let texts = moves(&htm);
        assert_eq!(texts.len(), 104 + 89);
        for expected in ["(U L)10", "(F R B)6'", "(U L)52", "(U L)52'", "(F R B)45"] {
            assert!(texts.iter().any(|text| text == expected), "{expected}");
        }
        for set in [&qtm, &htm] {
            assert!(set.has_inverses());
        }
        assert!(!set(text, Metric::Cw).has_inverses());
        assert_eq!(
            GeneratorSet::parse(text, Metric::Atm).unwrap_err(),
            SetError::Metric(Metric::Atm)
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn groups_of_moves() {
        const FACES: &str = "U, D, R, L, F, B";
        let sizes = |text: &str, metric| {
            let set = set(text, metric);
            let groups = set.moves().chunk_by(|a, b| a.group == b.group);
            let mut first = 0;
            let check = |group: &[Move]| {
                assert_eq!(usize::from(group[0].group), first);
                first += group.len();
                group.len()
            };
            groups.map(check).collect::<Vec<_>>()
        };
        assert_eq!(sizes(FACES, Metric::Htm), [3; 6]);
        assert_eq!(sizes(FACES, Metric::Qtm), [1; 12]);
        assert_eq!(sizes(FACES, Metric::Cw), [1; 6]);
        // The turns of an axis, in whatever order they are given.
        let turns = |a, b| format!("{a} {b}, {b}, {a} {b}', {a} {b}2, {a}, {a}2 {b}");
        let axes = [turns("U", "D"), turns("R", "L"), turns("F", "B")];
        assert_eq!(sizes(&axes.join(","), Metric::Htm), [15; 3]);
        let mixed = "U, R, F, D, L, B, U D, R L, F B, U D', R L', F B', U D2, R L2, F B2, \
                     U2 D, R2 L, F2 B";
        assert_eq!(sizes(mixed, Metric::Htm), [15; 3]);
        assert_eq!(sizes("U L, F R B", Metric::Htm), [104, 89]);
        assert_eq!(sizes("U2, D2, U2 D2", Metric::Qtm), [3]);
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn slice_half_turns() {
        for (text, metric, expected) in [
            ("U, D, R, L, F, B, M, E, S", Metric::Htm, true),
            ("U, R, F, M, E, S", Metric::Htm, true),
            ("U, D, R, L, F, B, M, E, S", Metric::Qtm, false),
            ("U, U2 D2, F2 B2, R2 L2", Metric::Qtm, true),
            ("U, D, R, L, F, B", Metric::Htm, false),
            ("U, R, F, M, E", Metric::Htm, false),
        ] {
            assert_eq!(set(text, metric).has_slice_half_turns(), expected, "{text}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn symmetries_of_sets() {
        const FACES: &str = "U, D, R, L, F, B";
        const IDENTITY: Option<u8> = Some(0);
        for (text, metric, count, undoing) in [
            (FACES, Metric::Htm, 48, IDENTITY),
            ("U, D, R, L, F, B, M, E, S", Metric::Htm, 48, IDENTITY),
            (FACES, Metric::Cw, 24, Some(1)),
            ("U, R, F", Metric::Qtm, 6, IDENTITY),
            ("U, R", Metric::Htm, 4, IDENTITY),
            ("U2, D2, R, L, F, B", Metric::Htm, 16, IDENTITY),
            // (The mirror that swaps U and R takes `U R` to `R' U'`, its undoing.)
            ("U R", Metric::Qtm, 2, IDENTITY),
            ("U R2", Metric::Qtm, 1, IDENTITY),
            ("U L, F R B", Metric::Cw, 1, None),
            // (The half turn that swaps U and R takes `U R'` to `R U'`, its undoing.)
            ("U R'", Metric::Cw, 1, Some(1)),
            ("r, u", Metric::Qtm, 4, IDENTITY),
            ("r U", Metric::Cw, 1, None),
        ] {
            let Symmetries {
                same,
                undoing: found,
            } = set(text, metric).symmetries();
            assert_eq!((same.len(), same[0]), (count, 0), "{text} {metric:?}");
            let kind = |found: Option<u8>| found.map(|sym| sym > 0);
            assert_eq!(kind(found), kind(undoing), "{text} {metric:?}");
        }
    }

    /// Every move does what its text and its face turns say.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn moves_do_what_is_written() {
        for metric in [Metric::Htm, Metric::Qtm, Metric::Cw] {
            for text in ["U L, F R B", "U, R2, (F D)'", "(R U R' U')3, B2 D"] {
                let set = set(text, metric);
                for (i, mv) in set.moves().iter().enumerate() {
                    let i = MoveIndex::try_from(i).unwrap();
                    let written = Word::parse(&set.write(&[i])).unwrap();
                    assert_eq!(written.effect, mv.effect);
                    assert_eq!(written.turns, set.face_turns(&[i]));
                    assert!(set.solvable().contains(&mv.effect.cube));
                }
            }
        }
    }

    #[test]
    fn moves_that_do_the_same_are_left_out() {
        for (text, metric, expected) in [
            ("U, U", Metric::Qtm, &["U", "U'"][..]),
            ("U, U'", Metric::Qtm, &["U", "U'"]),
            ("U, U'", Metric::Cw, &["U", "U'"]),
            ("U U', R", Metric::Qtm, &["R", "R'"]),
            ("U2, R", Metric::Qtm, &["U2", "R", "R'"]),
            ("U2, U", Metric::Htm, &["U", "U'", "U2"]),
            ("U', R2", Metric::Htm, &["U'", "(U')'", "(U')2", "R2"]),
        ] {
            assert_eq!(moves(&set(text, metric)), expected, "{text}");
        }
        assert_eq!(
            GeneratorSet::parse("U4, , (R L)0", Metric::Htm).unwrap_err(),
            SetError::NoMoves
        );
        assert!(matches!(
            GeneratorSet::parse("U, R X", Metric::Htm),
            Err(SetError::Word { text, .. }) if text == "R X"
        ));
        // (Rotations alone solve nothing.)
        for metric in [Metric::Htm, Metric::Qtm, Metric::Cw] {
            let error = GeneratorSet::parse("x, y2, x z'", metric).unwrap_err();
            assert_eq!(error, SetError::NoMoves);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn repeats_are_written_together() {
        let cw = set("U L; F", Metric::Cw);
        let sequence = [vec![0; 104], vec![1, 1], vec![0]].concat();
        assert_eq!(cw.write(&sequence), "(U L)104 F2 (U L)");
        assert_eq!(cw.face_turns(&sequence).len(), 208 + 1 + 2);
        let qtm = set("U  L\nF", Metric::Qtm);
        assert_eq!(qtm.write(&[1, 1, 0, 3, 3, 2]), "(U L)2' (U L) F2' F");
        assert_eq!(qtm.text(), "U L, F");
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn sets_with_the_same_moves() {
        let six = set("U, D, R, L, F, B", Metric::Qtm);
        assert!(six.same_moves(&set("B', L, U, R, (D')3, F", Metric::Qtm)));
        assert!(!six.same_moves(&set("U, D, R, L, F, B", Metric::Htm)));
        assert!(!six.same_moves(&set("U, D, R, L, F", Metric::Qtm)));
        assert!(six.has_parity());
        assert!(!set("U L, F", Metric::Qtm).has_parity());
        assert!(six.same_moves(&set("u, d, r, l, f, b", Metric::Qtm)));
        assert!(!six.same_moves(&set("U, D, R, L, F, B, M", Metric::Qtm)));
        assert!(!set("R, U, M", Metric::Qtm).same_moves(&set("R, U, r", Metric::Qtm)));
    }

    /// Sets whose moves turn the whole cube: the grips that matter, and
    /// solutions as the cube is held when each move is made.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn moves_that_turn_the_cube() {
        for (text, metric, n_moves, n_grips) in [
            ("U, D, R, L, F, B, M, E, S", Metric::Htm, 27, 1),
            ("U, D, R, L, F, B, M, E, S", Metric::Qtm, 18, 1),
            ("M, E, S", Metric::Qtm, 6, 1),
            ("r, l, u, d, f, b", Metric::Qtm, 12, 1),
            // (`l` does the same as `R`.)
            ("r, l, R, L, u, d, f, b", Metric::Htm, 18, 1),
            // (But not for an `S` after it.)
            ("l, R, S", Metric::Qtm, 6, 24),
            ("M, U", Metric::Qtm, 4, 4),
            ("M2, U", Metric::Qtm, 3, 2),
            ("R, U, M", Metric::Qtm, 6, 4),
            ("r, u", Metric::Cw, 2, 24),
            ("U, x", Metric::Htm, 6, 4),
            ("U, R, x, y, z", Metric::Qtm, 10, 24),
            ("U, x2", Metric::Cw, 2, 2),
            ("U x", Metric::Cw, 1, 4),
            // (Rotations do nothing where the grip does not matter.)
            ("U, D, R, L, F, B, x, y, z", Metric::Htm, 18, 1),
            ("U, D, x2", Metric::Cw, 2, 1),
            ("U, y", Metric::Qtm, 2, 1),
        ] {
            let set = set(text, metric);
            assert_eq!(set.moves().len(), n_moves, "{text}");
            assert_eq!(set.grips().len(), n_grips, "{text}");
        }
        assert!(set("l, r, u, d, f, b", Metric::Qtm).turns_the_cube());
        assert!(!set("x, U, D, R, L, F, B", Metric::Qtm).turns_the_cube());
        let rotated = set("U, x, U2 y'", Metric::Htm);
        let at = |power: i32, generator| {
            let mut moves = rotated.moves().iter();
            let at = moves.position(|mv| (mv.generator, mv.power) == (generator, power));
            MoveIndex::try_from(at.unwrap()).unwrap()
        };
        let sequence = [at(1, 0), at(-1, 1), at(2, 0), at(2, 1), at(1, 2), at(1, 0)];
        assert_eq!(rotated.write(&sequence), "U x' U2 x2 (U2 y') U");
        assert_eq!(format_moves(&rotated.face_turns(&sequence)), "U B2 F2 F");
        assert!(!set("l, r, U, D, R, L, F, B", Metric::Qtm).turns_the_cube());
        let slices = set("U, F, D, B, L, R, M, E, S", Metric::Qtm);
        let numbered = |text: &str| {
            let all = moves(&slices);
            let at = |name: &str| all.iter().position(|mv| mv == name).unwrap();
            let numbers = text
                .split(' ')
                .map(|name| MoveIndex::try_from(at(name)).unwrap());
            numbers.collect::<Vec<_>>()
        };
        // (`M` brings U to F and F to D.)
        assert_eq!(slices.write(&numbered("M U F M E")), "M F D M E'");
        assert_eq!(
            format_moves(&slices.face_turns(&numbered("M U F M E"))),
            "R L' U F R L' D' U"
        );
    }
}
