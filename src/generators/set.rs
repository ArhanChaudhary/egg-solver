//! A set of generators, the moves that it gives in a metric, and how
//! sequences of them are written.

use super::group::Group;
use super::word::{repeated, Word, WordError};
use crate::cubie::{format_moves, CubieCube};
use crate::metric::Metric;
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
    #[error("generator `{text}`: {error}")]
    Word { text: String, error: WordError },
    /// ATM, whose moves are pairs of face turns.
    #[error("generators have no {}: use htm, qtm or ctm", .0.long_name())]
    Metric(Metric),
    /// No generator changes the cube.
    #[error("no generator changes the cube")]
    NoMoves,
    /// More than `MAX_MOVES` moves.
    #[error("the generators have {0} moves, more than {MAX_MOVES}")]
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
        let repeats = powers(&word.cube).take_while(|cube| *cube != CubieCube::SOLVED);
        let order = u32::try_from(repeats.count() + 1).unwrap_or(u32::MAX);
        Ok(Generator { text, word, order })
    }

    /// It `power` times (backwards if negative) as text: `(U L)10`, `U'`.
    fn write(&self, power: i32, text: &mut String) {
        let is_face = matches!(self.text.as_str(), "U" | "D" | "R" | "L" | "F" | "B");
        let is_one_turn = self.word.turns.len() == 1 && self.text.len() == 2;
        if is_face || is_one_turn && power == 1 {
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

/// `cube`, `cube` twice, three times, ...
fn powers(cube: &CubieCube) -> impl Iterator<Item = CubieCube> + '_ {
    std::iter::successors(Some(*cube), |last| Some(last.compose(cube)))
}

/// A move: a generator, repeated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Move {
    pub generator: usize,
    /// How often. (Negative: its inverse as often.)
    pub power: i32,
    /// What it does to a solved cube.
    pub cube: CubieCube,
}

/// A set of generators with its moves in a metric.
#[derive(Clone, Debug)]
pub struct GeneratorSet {
    metric: Metric,
    generators: Vec<Generator>,
    moves: Vec<Move>,
    group: Group,
}

impl GeneratorSet {
    /// The set of the generators in `text`, separated by commas, semicolons
    /// or line breaks. Their moves in `metric`, each of length 1:
    ///
    /// * QTM: each generator and its inverse,
    /// * HTM: each generator repeated any number of times,
    /// * CW: each generator as it is written.
    ///
    /// A move that does the same as an earlier one is left out, and so is
    /// one that does nothing.
    ///
    /// # Errors
    /// If a generator cannot be read, the metric is ATM, or there are no
    /// moves or too many.
    pub fn parse(text: &str, metric: Metric) -> Result<GeneratorSet, SetError> {
        let generators = text
            .split([',', ';', '\n'])
            .filter(|part| !part.trim().is_empty())
            .map(Generator::new)
            .collect::<Result<Vec<_>, _>>()?;
        if metric == Metric::Atm {
            return Err(SetError::Metric(metric));
        }
        let mut seen = HashSet::new();
        let mut moves = Vec::new();
        for (i, generator) in generators.iter().enumerate() {
            let order = i32::try_from(generator.order).unwrap_or(i32::MAX);
            for (power, cube) in (1..order).zip(powers(&generator.word.cube)) {
                let is_move = match metric {
                    Metric::Qtm => power == 1 || power == order - 1,
                    Metric::Cw => power == 1,
                    Metric::Htm | Metric::Atm => true,
                };
                if is_move && seen.insert(cube) {
                    let backwards = metric != Metric::Cw && power > order / 2;
                    moves.push(Move {
                        generator: i,
                        power: if backwards { power - order } else { power },
                        cube,
                    });
                }
            }
        }
        if moves.is_empty() {
            return Err(SetError::NoMoves);
        }
        if moves.len() > MAX_MOVES {
            return Err(SetError::TooManyMoves(moves.len()));
        }
        let group = Group::generated_by(generators.iter().map(|g| &g.word.cube));
        Ok(GeneratorSet {
            metric,
            generators,
            moves,
            group,
        })
    }

    #[must_use]
    pub fn metric(&self) -> Metric {
        self.metric
    }

    #[must_use]
    pub fn generators(&self) -> &[Generator] {
        &self.generators
    }

    /// The moves, those of each generator one after the other.
    #[must_use]
    pub fn moves(&self) -> &[Move] {
        &self.moves
    }

    /// The group that the generators generate: the cubes that they solve.
    #[must_use]
    pub fn group(&self) -> &Group {
        &self.group
    }

    /// Whether every move can be undone by one move.
    #[must_use]
    pub fn is_symmetric(&self) -> bool {
        let cubes: HashSet<_> = self.moves.iter().map(|mv| mv.cube).collect();
        cubes.iter().all(|cube| cubes.contains(&cube.inverse()))
    }

    /// Whether every move is an odd permutation of the corners, so that the
    /// lengths of a cube's solutions are all even or all odd.
    #[must_use]
    pub fn has_parity(&self) -> bool {
        self.moves.iter().all(|mv| mv.cube.corner_parity() == 1)
    }

    /// Whether `other` has the same moves (however its generators are
    /// written).
    #[must_use]
    pub fn same_moves(&self, other: &GeneratorSet) -> bool {
        let cubes = |set: &GeneratorSet| -> HashSet<_> {
            let cubes = set.moves.iter().map(|mv| mv.cube);
            cubes.collect()
        };
        cubes(self) == cubes(other)
    }

    /// The generators as text, which `parse` reads.
    #[must_use]
    pub fn text(&self) -> String {
        let texts: Vec<&str> = self.generators.iter().map(|g| g.text.as_str()).collect();
        texts.join(", ")
    }

    /// The generators of a sequence of moves, each with how often it is
    /// repeated (negative: its inverse).
    fn steps(&self, moves: &[MoveIndex]) -> Vec<(&Generator, i32)> {
        let moves = moves
            .iter()
            .filter_map(|&mv| self.moves.get(usize::from(mv)));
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

    /// The face turns of a sequence of moves: those of `write`'s text.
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
        turns.collect()
    }

    /// One line about the set, for people.
    #[must_use]
    pub fn describe(&self) -> String {
        let parts = self.generators.iter().map(|generator| {
            let turns = format_moves(&generator.word.turns);
            format!("({turns}) of order {}", generator.order)
        });
        let parts: Vec<String> = parts.collect();
        let order = self.group.order();
        format!(
            "{}; {} moves in {}; they reach {order} positions",
            parts.join(", "),
            self.moves.len(),
            self.metric.name(),
        )
    }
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
            assert!(set.is_symmetric());
        }
        assert!(!set(text, Metric::Cw).is_symmetric());
        assert_eq!(
            GeneratorSet::parse(text, Metric::Atm).unwrap_err(),
            SetError::Metric(Metric::Atm)
        );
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
                    assert_eq!(written.cube, mv.cube);
                    assert_eq!(written.turns, set.face_turns(&[i]));
                    assert!(set.group().contains(&mv.cube));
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
            ("U2, U", Metric::Htm, &["U2", "U", "U'"]),
            ("U', R2", Metric::Htm, &["U'", "(U')2", "(U')'", "R2"]),
        ] {
            assert_eq!(moves(&set(text, metric)), expected, "{text}");
        }
        assert_eq!(
            GeneratorSet::parse("U4, , (R L)0", Metric::Htm).unwrap_err(),
            SetError::NoMoves
        );
        assert!(matches!(
            GeneratorSet::parse("U, R M", Metric::Htm),
            Err(SetError::Word { text, .. }) if text == "R M"
        ));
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
    }
}
