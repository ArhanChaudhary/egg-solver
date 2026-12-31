//! Move sequences in the notation of algorithms: turns of faces (`U`, `R2`,
//! `F'`), wide moves (`r`, `Rw2`), slices (`M`, `E'`, `S`), rotations (`x`,
//! `y'`, `z2`), groups in parentheses, and a count and a prime after any of
//! them: `(U L)10`, `(F R B)6'`, `(R U R' U')3`.

use super::effect::Effect;
use crate::cubie::inverse_move;
use crate::layers::{layer, Turn};

/// The longest sequence, in turns.
const MAX_TURNS: usize = 100_000;
/// The most groups inside each other.
const MAX_NESTING: usize = 64;

/// Why a text is not a move sequence. (Positions count characters from 1.)
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WordError {
    /// A character that begins no move.
    #[error("invalid move \"{symbol}\" at character {position}")]
    NotAMove { symbol: char, position: usize },
    /// A parenthesis without its partner.
    #[error("unmatched parenthesis at character {position}")]
    Unbalanced { position: usize },
    /// More than `MAX_NESTING` groups inside each other.
    #[error("groups nested deeper than {MAX_NESTING}")]
    TooDeep,
    /// More than `MAX_TURNS` turns.
    #[error("more than {MAX_TURNS} turns")]
    TooLong,
}

/// A sequence of turns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Word {
    pub turns: Vec<Turn>,
    pub effect: Effect,
}

impl Word {
    /// Read a sequence. (An empty text is the empty sequence.)
    ///
    /// # Errors
    /// If the text is not in the notation of the module docs.
    pub fn parse(text: &str) -> Result<Word, WordError> {
        let mut parser = Parser {
            text: text.chars().collect(),
            next: 0,
        };
        let turns = parser.sequence(0)?;
        if parser.next < parser.text.len() {
            // (Only a closing parenthesis ends a sequence early.)
            return Err(WordError::Unbalanced {
                position: parser.next + 1,
            });
        }
        let effect = Effect::of(&turns);
        Ok(Word { turns, effect })
    }
}

struct Parser {
    text: Vec<char>,
    /// The next character to read.
    next: usize,
}

impl Parser {
    /// The turns up to the end of the text or of the group.
    fn sequence(&mut self, nesting: usize) -> Result<Vec<Turn>, WordError> {
        if nesting > MAX_NESTING {
            return Err(WordError::TooDeep);
        }
        let mut turns = Vec::new();
        while let Some(&symbol) = self.text.get(self.next) {
            let start = self.next;
            if symbol == ')' {
                break;
            }
            if symbol.is_whitespace() {
                self.next += 1;
                continue;
            }
            let part = if symbol == '(' {
                self.next += 1;
                let part = self.sequence(nesting + 1)?;
                if self.next == self.text.len() {
                    return Err(WordError::Unbalanced {
                        position: start + 1,
                    });
                }
                self.next += 1;
                part
            } else {
                let (layer, len) = layer(&self.text[start..]).ok_or(WordError::NotAMove {
                    symbol,
                    position: start + 1,
                })?;
                self.next += len;
                vec![3 * layer]
            };
            let part = self.suffixed(&part)?;
            if turns.len() + part.len() > MAX_TURNS {
                return Err(WordError::TooLong);
            }
            turns.extend(part);
        }
        Ok(turns)
    }

    /// `part` as often as the count after it says, backwards if there is a
    /// prime.
    fn suffixed(&mut self, part: &[Turn]) -> Result<Vec<Turn>, WordError> {
        let digits = self.text[self.next..].iter();
        let digits: String = digits.take_while(|c| c.is_ascii_digit()).collect();
        self.next += digits.len();
        let count = match digits.as_str() {
            "" => 1,
            digits => digits.parse().map_err(|_| WordError::TooLong)?,
        };
        let inverse = self
            .text
            .get(self.next)
            .is_some_and(|&c| matches!(c, '\'' | '’'));
        self.next += usize::from(inverse);
        if part.len() > 1 && part.len().saturating_mul(count) > MAX_TURNS {
            return Err(WordError::TooLong);
        }
        Ok(repeated(part, count, inverse))
    }
}

/// `turns` repeated `count` times, or what undoes that. (Of a single layer
/// one turn at most.)
#[must_use]
pub fn repeated(turns: &[Turn], count: usize, inverse: bool) -> Vec<Turn> {
    let turns: Vec<Turn> = if inverse {
        turns.iter().rev().map(|&turn| inverse_move(turn)).collect()
    } else {
        turns.to_vec()
    };
    let [turn] = turns[..] else {
        return turns.repeat(count);
    };
    let quarters = u8::try_from(count % 4).unwrap_or(0) * (turn % 3 + 1) % 4;
    match quarters {
        0 => vec![],
        _ => vec![turn - turn % 3 + quarters - 1],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::{format_moves, parse_moves};

    fn turns(text: &str) -> String {
        format_moves(&Word::parse(text).unwrap().turns)
    }

    #[test]
    fn groups_counts_and_primes() {
        for (text, expected) in [
            ("", ""),
            ("U L", "U L"),
            ("UL2F'", "U L2 F'"),
            ("U1 U3 U4 U5 U10 U2' U3'", "U U' U U2 U2 U"),
            ("(U L)", "U L"),
            ("(U L)3", "U L U L U L"),
            ("(U L)'", "L' U'"),
            ("(U L2)2'", "L2 U' L2 U'"),
            ("(F R B)0", ""),
            (" ( R (U F)2 )' D", "F' U' F' U' R' D"),
            ("(U)5 (U2)3", "U U2"),
            ("(U’)", "U'"),
        ] {
            assert_eq!(turns(text), expected, "{text}");
        }
        let long = Word::parse("(U L)104").unwrap();
        assert_eq!(long.turns.len(), 208);
        assert_eq!(long.effect, Word::parse("(U L)'").unwrap().effect);
    }

    #[test]
    fn slices_wide_moves_and_rotations() {
        let word = |text: &str| Word::parse(text).unwrap();
        for (text, same) in [
            ("(M U)2", "M U M U"),
            ("(Rw U M2)'", "M2 U' r'"),
            ("M3 r5 (E)2'", "M' r E2"),
            ("(r U)0 S4", ""),
            ("(R x)2", "R x R x"),
            ("(R y2 z)'", "z' y2 R'"),
            ("x5 y4 z3'", "x z"),
        ] {
            assert_eq!(word(text), word(same), "{text}");
        }
        // (The U after r is the face that was F.)
        assert_eq!(word("r U").effect.cube, word("L F").effect.cube);
        assert_ne!(word("r U").effect, word("L F").effect);
        assert_eq!(word("r U").effect, word("L x U").effect);
        assert_eq!(word("(U x)4").effect, word("U F D B").effect);
        assert_eq!(word("(M U)4 (M U)4'").effect, Effect::NONE);
    }

    #[test]
    fn plain_sequences_read_as_ever() {
        for text in ["R U2 F' D3 B1", "RUR'U'", "L2L", "  U\tD "] {
            assert_eq!(Word::parse(text).unwrap().turns, parse_moves(text).unwrap());
        }
    }

    #[test]
    fn what_is_wrong_is_said() {
        let not_a_move = |symbol, position| WordError::NotAMove { symbol, position };
        for (text, error) in [
            ("U m", not_a_move('m', 3)),
            ("U Mw", not_a_move('w', 4)),
            ("X", not_a_move('X', 1)),
            ("R xw", not_a_move('w', 4)),
            ("U ' ", not_a_move('\'', 3)),
            ("U''", not_a_move('\'', 3)),
            ("U'2", not_a_move('2', 3)),
            ("(U (L)", WordError::Unbalanced { position: 1 }),
            ("U L) F", WordError::Unbalanced { position: 4 }),
            ("(U L)50001", WordError::TooLong),
            ("(U L)99999999999999999999999", WordError::TooLong),
            ("((U L)1000)1000", WordError::TooLong),
        ] {
            assert_eq!(Word::parse(text), Err(error), "{text}");
        }
        let nested = |n| format!("{}U L{}", "(".repeat(n), ")".repeat(n));
        assert!(Word::parse(&nested(MAX_NESTING)).is_ok());
        assert_eq!(Word::parse(&nested(100_000)), Err(WordError::TooDeep));
    }
}
