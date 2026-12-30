//! Move sequences in the notation of algorithms: face turns (`U`, `R2`,
//! `F'`), groups in parentheses, and a count and a prime after either:
//! `(U L)10`, `(F R B)6'`, `(R U R' U')3`.

use crate::cubie::{inverse_move, CubieCube, Move, FACE_NAMES};

/// The longest sequence, in face turns.
const MAX_TURNS: usize = 100_000;
/// The most groups inside each other.
const MAX_NESTING: usize = 64;

/// Why a text is not a move sequence. (Positions count characters from 1.)
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WordError {
    /// A character that begins no move.
    #[error(
        "`{symbol}` (character {position}) is not a move: the moves are turns of the faces \
         U, D, R, L, F and B, as in R U2 F', and groups of them, as in (R U)3 and (R U)'"
    )]
    NotAMove { symbol: char, position: usize },
    /// A parenthesis without its partner.
    #[error("the parenthesis at character {position} has no partner")]
    Unbalanced { position: usize },
    /// More than `MAX_NESTING` groups inside each other.
    #[error("groups are nested more than {MAX_NESTING} deep")]
    TooDeep,
    /// More than `MAX_TURNS` turns.
    #[error("it has more than {MAX_TURNS} face turns")]
    TooLong,
}

/// A sequence of face turns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Word {
    /// The turns, numbered as `Move`.
    pub turns: Vec<u8>,
    /// What they do to a solved cube.
    pub cube: CubieCube,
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
        let cube = turns.iter().fold(CubieCube::SOLVED, |cube, &turn| {
            Move::from_index(turn.into()).map_or(cube, |mv| cube.apply_move(mv))
        });
        Ok(Word { turns, cube })
    }
}

struct Parser {
    text: Vec<char>,
    /// The next character to read.
    next: usize,
}

impl Parser {
    /// The turns up to the end of the text or of the group.
    fn sequence(&mut self, nesting: usize) -> Result<Vec<u8>, WordError> {
        if nesting > MAX_NESTING {
            return Err(WordError::TooDeep);
        }
        let mut turns = Vec::new();
        while let Some(&symbol) = self.text.get(self.next) {
            let start = self.next;
            if symbol == ')' {
                break;
            }
            self.next += 1;
            if symbol.is_whitespace() {
                continue;
            }
            let part = if symbol == '(' {
                let part = self.sequence(nesting + 1)?;
                if self.next == self.text.len() {
                    return Err(WordError::Unbalanced {
                        position: start + 1,
                    });
                }
                self.next += 1;
                part
            } else {
                let face = (0..).zip(FACE_NAMES).find(|&(_, name)| name == symbol);
                let (face, _) = face.ok_or(WordError::NotAMove {
                    symbol,
                    position: start + 1,
                })?;
                vec![3 * face]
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
    fn suffixed(&mut self, part: &[u8]) -> Result<Vec<u8>, WordError> {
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

/// `turns` repeated `count` times, or what undoes that. (Of a single face
/// one turn at most.)
#[must_use]
pub fn repeated(turns: &[u8], count: usize, inverse: bool) -> Vec<u8> {
    let turns: Vec<u8> = if inverse {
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
        assert_eq!(long.cube, Word::parse("(U L)'").unwrap().cube);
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
            ("U M", not_a_move('M', 3)),
            ("x", not_a_move('x', 1)),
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
