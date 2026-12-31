//! Move metrics: how the length of a solution is counted, and with which
//! moves.
//!
//! * HTM (half-turn metric, the default): any turn of a face is one move.
//! * QTM (quarter-turn metric): a quarter turn is one move, a half turn two.
//! * ATM (axial-turn metric): the turns of two opposite faces together are
//!   one move, by any amounts (`U`, `U2 D`, `R' L`): the length is the
//!   number of runs of turns about one axis.
//! * STM (slice-turn metric): any turn of a slice is one move, like one of a
//!   face. A slice turned by itself is both faces next to it turned together
//!   the other way (`M'` is `R L'`), and the whole cube with them. Other turns
//!   of two opposite faces are two moves.
//! * CW (clockwise turns only): the moves are the six clockwise quarter
//!   turns. `U2` is written `U U` and `U'` is `U U U`: a turn of a face
//!   costs one, two or three.
//!
//! CW is no metric in the mathematical sense: the way from one position to
//! another is not as long as the way back (`U` one way, `U U U` the other).
//! So a cube and its inverse are not equally far from solved, nor a cube and
//! its mirror image; but a cube and the mirror image of its inverse are, and
//! so are a cube and its rotations (`cw`).
//!
//! The search is the same in HTM and QTM: the 18 face turns, in canonical
//! order (`solver::ALLOWED_AFTER`), with a half turn charged two moves of
//! the target in QTM. A QTM-optimal solution has a canonical form of the
//! same QTM length: `X X` is `X2`, and three turns of one axis (`U D U`) are
//! two (`U2 D`). God's number is 20 in HTM and 26 in QTM. ATM has a search
//! of its own, over the 45 turns of an axis (`atm`); its God's number is
//! at most HTM's. That of STM is the same, with 18 of these turns charged two
//! moves. CW has one too, over its six moves (`cw`); 60 moves are
//! enough there (three for each of 20 face turns), far fewer suffice.
//!
//! Every quarter turn is an odd permutation of the corners (a 4-cycle), and
//! a half turn an even one, so the QTM and CW lengths of every solution of a
//! cube have the parity of its corner permutation: iterations step by two.
//!
//! Table values of one metric are lower bounds for another only one way: an
//! ATM distance is at most the STM distance (a turn of a face or slice is one
//! ATM move), which is at most the HTM distance (a face turn is one STM move),
//! which is at most the QTM distance (a half turn is one HTM move but two QTM
//! moves), which is at most the CW distance (a clockwise turn is a quarter
//! turn). So the tables of a metric can bound a search in it and in those
//! after it: ATM, STM, HTM, QTM, CW.

use crate::cubie::format_moves;
use crate::layers;

/// A move metric (see the module docs). (In JSON: `"htm"`, `"qtm"`,
/// `"atm"`, `"cw"` or `"stm"`.)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "cli",
    derive(serde::Serialize),
    serde(rename_all = "lowercase")
)]
pub enum Metric {
    /// Half-turn metric: every face turn is one move.
    #[default]
    Htm,
    /// Quarter-turn metric: a half turn is two moves.
    Qtm,
    /// Axial-turn metric: turning two opposite faces together is one move.
    Atm,
    /// Clockwise quarter turns only.
    Cw,
    /// Slice-turn metric: every turn of a face or of a slice is one move.
    Stm,
}

impl Metric {
    /// Every metric.
    pub const ALL: [Metric; 5] = [
        Metric::Htm,
        Metric::Qtm,
        Metric::Atm,
        Metric::Cw,
        Metric::Stm,
    ];

    /// The metric's name: `htm`, `qtm`, `atm`, `cw` or `stm`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Metric::Htm => "htm",
            Metric::Qtm => "qtm",
            Metric::Atm => "atm",
            Metric::Cw => "cw",
            Metric::Stm => "stm",
        }
    }

    /// What follows a table's name in messages: nothing for an HTM table,
    /// else the metric (" qtm").
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Metric::Htm => "",
            Metric::Qtm => " qtm",
            Metric::Atm => " atm",
            Metric::Cw => " cw",
            Metric::Stm => " stm",
        }
    }

    /// The metric's name in words.
    #[must_use]
    pub const fn long_name(self) -> &'static str {
        match self {
            Metric::Htm => "half-turn metric",
            Metric::Qtm => "quarter-turn metric",
            Metric::Atm => "axial-turn metric",
            Metric::Cw => "clockwise quarter turns only",
            Metric::Stm => "slice-turn metric",
        }
    }

    /// The metric named `name` (`htm`, `qtm`, `atm`, `stm` or `cw`, also called
    /// `ctm`, the clockwise-turn metric; any case).
    #[must_use]
    pub fn parse(name: &str) -> Option<Metric> {
        let name = name.trim();
        if name.eq_ignore_ascii_case("ctm") {
            return Some(Metric::Cw);
        }
        Metric::ALL
            .into_iter()
            .find(|metric| metric.name().eq_ignore_ascii_case(name))
    }

    /// The suffix of a length in this metric, as in "18f", "22q",
    /// "14a", "27c" and "16s".
    #[must_use]
    pub const fn suffix(self) -> char {
        match self {
            Metric::Htm => 'f',
            Metric::Qtm => 'q',
            Metric::Atm => 'a',
            Metric::Cw => 'c',
            Metric::Stm => 's',
        }
    }

    /// Whether this is QTM (for the searches' `const QTM: bool` parameter).
    #[must_use]
    pub const fn is_qtm(self) -> bool {
        matches!(self, Metric::Qtm)
    }

    /// Whether the search is over the turns of an axis (`atm`).
    #[must_use]
    pub const fn turns_axes(self) -> bool {
        matches!(self, Metric::Atm | Metric::Stm)
    }

    /// The length of a move sequence (of moves numbered as `cubie::Move`)
    /// in this metric. (In STM a run of turns about one axis has that of what
    /// it does in all.)
    #[must_use]
    pub fn length(self, moves: &[u8]) -> usize {
        match self {
            Metric::Htm => moves.len(),
            Metric::Qtm => moves
                .iter()
                .map(|&mv| usize::from(move_cost(true, mv)))
                .sum(),
            Metric::Atm => moves.chunk_by(|a, b| a / 6 == b / 6).count(),
            Metric::Cw => moves.iter().map(|&mv| usize::from(mv % 3 + 1)).sum(),
            Metric::Stm => moves
                .chunk_by(|a, b| a / 6 == b / 6)
                .filter_map(crate::atm::moves::from_face_turns)
                .map(|mv| usize::from(crate::atm::moves::slice_cost(mv.into())))
                .sum(),
        }
    }

    /// `moves` as solutions of this metric are written: in canonical form
    /// (`simplify`), in CW with every turn as clockwise quarter turns.
    #[must_use]
    pub fn write(self, moves: &[u8]) -> Vec<u8> {
        let canonical = simplify(moves);
        match self {
            Metric::Cw => canonical
                .iter()
                .flat_map(|&mv| std::iter::repeat_n(mv - mv % 3, usize::from(mv % 3 + 1)))
                .collect(),
            _ => canonical,
        }
    }

    /// `moves`, written as solutions are (`write`), as text: a name for each
    /// move of this metric but ATM (which has none for turns of two faces). So
    /// in STM turns of slices are `M`, `E` and `S`, and the turns after them are
    /// called as the cube is held then (`layers`).
    #[must_use]
    pub fn text(self, moves: &[u8]) -> String {
        match self {
            Metric::Stm => layers::format_turns(&layers::with_slices(moves)),
            _ => format_moves(moves),
        }
    }

    /// Whether every move is an odd permutation of the corners, so that all
    /// solutions of a cube have lengths of the same parity.
    #[must_use]
    pub const fn has_parity(self) -> bool {
        matches!(self, Metric::Qtm | Metric::Cw)
    }

    /// The last target a search tries: no position needs more moves. God's
    /// number in HTM (20) and QTM (26); in ATM and STM HTM's and in CW three
    /// times that, upper bounds.
    #[must_use]
    pub const fn max_target(self) -> u8 {
        match self {
            Metric::Htm | Metric::Atm | Metric::Stm => crate::solver::MAX_TARGET,
            Metric::Qtm => crate::solver::MAX_TARGET_QTM,
            Metric::Cw => 3 * crate::solver::MAX_TARGET,
        }
    }

    /// The largest base of a table. (The HTM and QTM searches need bounds, up
    /// to `base + 3`, below 16.)
    #[must_use]
    pub const fn max_base(self) -> u8 {
        match self {
            Metric::Cw => 16,
            _ => 12,
        }
    }

    /// Whether lower bounds for distances in metric `of` are also lower
    /// bounds in this metric: a table of `of` can bound a search in `self`.
    #[must_use]
    pub const fn admits(self, of: Metric) -> bool {
        match self {
            Metric::Cw => true,
            Metric::Qtm => !matches!(of, Metric::Cw),
            Metric::Htm => matches!(of, Metric::Htm | Metric::Stm | Metric::Atm),
            Metric::Stm => matches!(of, Metric::Stm | Metric::Atm),
            Metric::Atm => matches!(of, Metric::Atm),
        }
    }
}

impl std::fmt::Display for Metric {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for Metric {
    type Err = String;

    fn from_str(text: &str) -> Result<Metric, String> {
        Metric::parse(text)
            .ok_or_else(|| format!("unknown metric {text:?}: expected htm, qtm, atm, stm or cw"))
    }
}

/// The cost of move `mv` in QTM if `qtm`, else in HTM (the searches'
/// `const QTM: bool` form): 2 for a half turn in QTM, else 1.
#[must_use]
#[inline(always)]
pub const fn move_cost(qtm: bool, mv: u8) -> u8 {
    1 + (qtm && mv % 3 == 1) as u8
}

/// A move sequence in canonical form, with the same cube effect: the turns
/// of each run of consecutive moves on one axis are merged per face (`R R`
/// is `R2`, `U D U` is `U2 D`, `R R'` nothing) and ordered as the search
/// orders them (U before D, R before L, F before B). No metric's length
/// grows. A QTM search can return `X X` where its two sides meet (the same
/// QTM length as `X2`); this gives the usual form.
#[must_use]
pub fn simplify(moves: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(moves.len());
    for &mv in moves {
        let face = mv / 3;
        let n = out.len();
        // The earlier move of the same face, if `mv` can merge with it: the
        // last one, or the one before it if the last turns the opposite
        // face (they commute). (Kept as an invariant: no two moves of a face
        // and no three of an axis follow each other in `out`.)
        let same = if n >= 1 && out[n - 1] / 3 == face {
            Some(n - 1)
        } else if n >= 2 && out[n - 1] / 6 == mv / 6 && out[n - 2] / 3 == face {
            Some(n - 2)
        } else {
            None
        };
        if let Some(i) = same {
            match (out[i] % 3 + mv % 3 + 2) % 4 {
                0 => {
                    out.remove(i);
                }
                quarter_turns => out[i] = 3 * face + quarter_turns - 1,
            }
        } else {
            out.push(mv);
            // (U before D, R before L, F before B.)
            if n >= 1 && out[n - 1] / 6 == mv / 6 && out[n - 1] > mv {
                out.swap(n - 1, n);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::{parse_moves, CubieCube, Rng};

    fn moves(text: &str) -> Vec<u8> {
        parse_moves(text).unwrap()
    }

    #[test]
    fn costs_and_lengths() {
        assert_eq!(Metric::Htm.length(&moves("R U2 F' B2")), 4);
        assert_eq!(Metric::Qtm.length(&moves("R U2 F' B2")), 6);
        for (text, length) in [
            ("", 0),
            ("R", 1),
            ("R L'", 1),
            ("L2 R L", 1),
            ("R U2 F' B2", 3),
            ("U D R L U D", 3),
        ] {
            assert_eq!(Metric::Atm.length(&moves(text)), length, "{text}");
        }
        for (text, length) in [
            ("", 0),
            ("R", 1),
            ("R L'", 1),
            ("R2 L2", 1),
            ("L' R U D' F2", 3),
            ("R L", 2),
            ("R L2", 2),
            ("R L R2", 1),
            ("R R'", 0),
            ("R U D2 L", 4),
        ] {
            assert_eq!(Metric::Stm.length(&moves(text)), length, "{text}");
        }
        assert_eq!(Metric::parse("QTM"), Some(Metric::Qtm));
        assert_eq!(Metric::parse("Atm"), Some(Metric::Atm));
        assert_eq!(Metric::parse("CW"), Some(Metric::Cw));
        assert_eq!(Metric::Cw.length(&moves("R U2 F' B2")), 8);
        assert_eq!(Metric::Cw.write(&moves("D U D R' R2")), moves("U D D R"));
        assert_eq!(Metric::Cw.write(&moves("F' R2")), moves("F F F R R"));
        assert_eq!(Metric::parse("htm"), Some(Metric::Htm));
        assert_eq!(Metric::parse("stm"), Some(Metric::Stm));
        assert_eq!(Metric::parse("etm"), None);
        assert_eq!(Metric::default(), Metric::Htm);
        assert!(Metric::Qtm.admits(Metric::Htm) && Metric::Qtm.admits(Metric::Qtm));
        assert!(Metric::Htm.admits(Metric::Htm) && !Metric::Htm.admits(Metric::Qtm));
        assert!(Metric::ALL.iter().all(|metric| metric.admits(Metric::Atm)));
        for metric in Metric::ALL {
            assert!(Metric::Cw.admits(metric));
            assert_eq!(metric.admits(Metric::Cw), metric == Metric::Cw);
        }
        // (From the shortest distances to the longest.)
        let order = [
            Metric::Atm,
            Metric::Stm,
            Metric::Htm,
            Metric::Qtm,
            Metric::Cw,
        ];
        for (i, search) in order.into_iter().enumerate() {
            for (j, table) in order.into_iter().enumerate() {
                assert_eq!(search.admits(table), j <= i, "{search} {table}");
            }
        }
        for mv in 0..18u8 {
            assert_eq!(move_cost(false, mv), 1);
            assert_eq!(move_cost(true, mv), if mv % 3 == 1 { 2 } else { 1 });
        }
    }

    #[test]
    fn simplify_merges_axis_runs() {
        let cases = [
            ("R R", "R2"),
            ("U D U", "U2 D"),
            ("D U", "U D"),
            ("R R'", ""),
            ("F R R' F", "F2"),
            ("U R L R' L' U'", ""),
            ("U2 D U2", "D"),
            ("R U F", "R U F"),
            ("L R", "R L"),
            ("B F B", "F B2"),
        ];
        for (input, want) in cases {
            assert_eq!(simplify(&moves(input)), moves(want), "{input}");
        }
        // Random sequences: the same cube, canonical, no longer in any
        // metric.
        let mut rng = Rng(3);
        for _ in 0..2000 {
            let n = rng.below_usize(12);
            let seq: Vec<u8> = (0..n).map(|_| rng.below_u8(18)).collect();
            let out = simplify(&seq);
            let cube = |m: &[u8]| CubieCube::SOLVED.apply_moves(m).unwrap();
            assert_eq!(cube(&seq), cube(&out), "{seq:?} -> {out:?}");
            for w in out.windows(2) {
                let (a, b) = (w[0] / 3, w[1] / 3);
                assert!(a != b && !(a / 2 == b / 2 && a > b), "{seq:?} -> {out:?}");
            }
            for w in out.windows(3) {
                assert!(!(w[0] / 6 == w[1] / 6 && w[1] / 6 == w[2] / 6), "{out:?}");
            }
            for metric in Metric::ALL {
                assert!(metric.length(&out) <= metric.length(&seq));
            }
            let lengths = [
                Metric::Atm,
                Metric::Stm,
                Metric::Htm,
                Metric::Qtm,
                Metric::Cw,
            ]
            .map(|metric| metric.length(&out));
            assert!(lengths.is_sorted(), "{out:?} {lengths:?}");
        }
    }
}
