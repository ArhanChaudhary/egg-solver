//! Turns of layers: of the faces (`R`), of a face and the slice next to it
//! (wide moves, `r` or `Rw`), of the slices (`M`, `E` and `S`, which turn as
//! `L`, `D` and `F` do) and of all three layers (rotations, `x`, `y` and `z`,
//! which turn as `R`, `U` and `F` do).
//!
//! The solvers keep the centres in place. For them, a wide move is a turn of
//! the opposite face and one of the whole cube, and a slice move two turns of
//! faces and one of the whole cube. The moves after it, or after a rotation,
//! are made with the cube held another way: a `Grip`.

use crate::cubie::{symmetries, Symmetry, FACE_NAMES};
use std::sync::LazyLock;

/// The names of the slices, and the faces that they turn with.
const SLICES: [(char, u8); 3] = [('M', 3), ('E', 1), ('S', 4)];
/// The names of the rotations, and the faces that they turn with.
const ROTATIONS: [(char, u8); 3] = [('x', 2), ('y', 0), ('z', 4)];
/// Layers: the faces, the wide moves in the same order, the slices, then the
/// rotations.
const WIDE: u8 = 6;
const SLICE: u8 = 12;
const ROTATION: u8 = 15;
/// The number of turns.
#[cfg(test)]
pub(crate) const N_TURNS: u8 = 3 * 18;

/// The faces around R, U and F: a clockwise turn of the whole cube as that
/// face brings to each the next one.
const AROUND: [(u8, [u8; 4]); 3] = [(2, [0, 4, 1, 5]), (0, [4, 2, 5, 3]), (4, [0, 3, 1, 2])];

/// A turn of a layer: 3 times the layer, plus 0, 1 or 2 for a clockwise, a
/// half and an anticlockwise turn. (So the turns of the faces are the moves
/// of `cubie::Move`.)
pub type Turn = u8;

/// The layer whose name `text` begins with, and the characters of the name.
#[must_use]
pub fn layer(text: &[char]) -> Option<(u8, usize)> {
    let name = *text.first()?;
    let mut others = SLICES.iter().chain(&ROTATIONS).zip(SLICE..);
    if let Some((_, layer)) = others.find(|((other, _), _)| *other == name) {
        return Some((layer, 1));
    }
    let (_, face) = FACE_NAMES
        .iter()
        .zip(0..)
        .find(|(face, _)| face.eq_ignore_ascii_case(&name))?;
    match (name.is_ascii_lowercase(), text.get(1)) {
        (true, _) => Some((WIDE + face, 1)),
        (false, Some('w')) => Some((WIDE + face, 2)),
        (false, _) => Some((face, 1)),
    }
}

/// The turns that `text` names: "R U2 F' D3 B1", "r U' M2 Rw' x". (Suffixes
/// are `2` and `'`, or 1 to 3 quarter turns.)
#[must_use]
pub fn parse_turns(text: &str) -> Option<Vec<Turn>> {
    let text: Vec<char> = text.chars().collect();
    let mut turns = Vec::new();
    let mut next = 0;
    while let Some(symbol) = text.get(next) {
        if symbol.is_whitespace() {
            next += 1;
            continue;
        }
        let (layer, len) = layer(&text[next..])?;
        next += len;
        let (kind, len) = match text.get(next) {
            Some('1') => (0, 1),
            Some('2') => (1, 1),
            Some('3' | '\'') => (2, 1),
            _ => (0, 0),
        };
        next += len;
        turns.push(3 * layer + kind);
    }
    Some(turns)
}

/// How the cube is held: at each face, the one that was there at first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Grip([u8; 6]);

impl Grip {
    /// As at first.
    pub const FIRST: Grip = Grip([0, 1, 2, 3, 4, 5]);

    /// After the whole cube was turned as `face` is by `quarters` clockwise
    /// quarter turns.
    fn turned(self, face: u8, quarters: usize) -> Grip {
        let mut turned = self;
        for (axis, around) in AROUND {
            // (Opposite faces turn opposite ways.)
            let quarters = match face ^ axis {
                0 => quarters,
                1 => 4 - quarters,
                _ => continue,
            };
            for (i, &face) in around.iter().enumerate() {
                turned.0[usize::from(face)] = self.0[usize::from(around[(i + quarters) % 4])];
            }
        }
        turned
    }

    /// This one, and from there `next`.
    #[must_use]
    pub fn then(self, next: Grip) -> Grip {
        Grip(next.0.map(|face| self.0[usize::from(face)]))
    }

    /// The one that leads back.
    #[must_use]
    pub fn inverse(self) -> Grip {
        let mut inverse = self;
        for (at, face) in (0..).zip(self.0) {
            inverse.0[usize::from(face)] = at;
        }
        inverse
    }

    /// This one as `sym` shows it.
    #[must_use]
    pub fn conjugate(self, sym: &Symmetry) -> Grip {
        let image = |face: u8| sym.move_map[usize::from(3 * face)] / 3;
        let mut conjugate = self;
        for (at, face) in (0..).zip(self.0) {
            conjugate.0[usize::from(image(at))] = image(face);
        }
        conjugate
    }

    /// The turn of a face, as it is called with the cube held as at first.
    #[must_use]
    pub fn first_name(self, turn: Turn) -> Turn {
        let face = self.0.get(usize::from(turn / 3)).copied();
        3 * face.unwrap_or(turn / 3) + turn % 3
    }

    /// The symmetry (of `cubie::symmetries`) that takes each turn to its
    /// `first_name`.
    #[must_use]
    pub fn symmetry(self) -> u8 {
        /// By the faces that U and R are called at first.
        static SYMMETRIES: LazyLock<[[u8; 6]; 6]> = LazyLock::new(|| {
            let mut by_faces = [[0; 6]; 6];
            for (i, sym) in (0..).zip(symmetries()).filter(|(_, sym)| !sym.mirror) {
                let [up, right] = [0, 6].map(|turn| usize::from(sym.move_map[turn] / 3));
                by_faces[up][right] = i;
            }
            by_faces
        });
        let [up, _, right, ..] = self.0.map(usize::from);
        SYMMETRIES[up][right]
    }
}

/// The turns of faces that do the same as `turns` but for how the cube is
/// held, as they are called with the cube held as at first; `grip` is how it
/// is held before, and then after them.
#[must_use]
pub fn face_turns(turns: &[Turn], grip: &mut Grip) -> Vec<u8> {
    let mut faces = Vec::with_capacity(turns.len());
    for &turn in turns {
        let (layer, kind) = (turn / 3, turn % 3);
        let (first, second) = match layer {
            ..WIDE => (Some(turn), None),
            WIDE..SLICE => {
                let face = layer - WIDE;
                *grip = grip.turned(face, usize::from(kind) + 1);
                (Some(3 * (face ^ 1) + kind), None)
            }
            SLICE..ROTATION => {
                let (_, face) = SLICES[usize::from(layer - SLICE)];
                *grip = grip.turned(face, usize::from(kind) + 1);
                (Some(3 * (face ^ 1) + kind), Some(3 * face + 2 - kind))
            }
            ROTATION.. => {
                let (_, face) = ROTATIONS[usize::from(layer - ROTATION) % ROTATIONS.len()];
                *grip = grip.turned(face, usize::from(kind) + 1);
                (None, None)
            }
        };
        // (The whole cube turns about the axis of these faces.)
        faces.extend(
            [first, second]
                .into_iter()
                .flatten()
                .map(|turn| grip.first_name(turn)),
        );
    }
    faces
}

/// The turns of faces that make the cube that `turns` make, held as it is
/// after them. So the turns that solve it do so after `turns`.
#[must_use]
pub fn held_after(turns: &[Turn]) -> Vec<u8> {
    let mut grip = Grip::FIRST;
    let faces = face_turns(turns, &mut grip);
    let back = grip.inverse();
    faces
        .into_iter()
        .map(|turn| back.first_name(turn))
        .collect()
}

/// The turn of a slice that turns of two faces are together (with one of the
/// whole cube), if they are one, and the face that the slice turns with.
fn slice_turn(first: u8, second: u8) -> Option<(Turn, u8)> {
    if first / 3 != (second / 3) ^ 1 || first % 3 + second % 3 != 2 {
        return None;
    }
    SLICES.iter().zip(SLICE..).find_map(|(&(_, face), slice)| {
        let mut turns = [first, second].into_iter();
        let other = turns.find(|turn| turn / 3 == face ^ 1)?;
        Some((3 * slice + other % 3, face))
    })
}

/// The turns of faces `faces`, but turns of a slice where two in a row are one,
/// as they are called with the cube held as it is then: `face_turns` makes
/// `faces` of them.
#[must_use]
pub fn with_slices(mut faces: &[u8]) -> Vec<Turn> {
    let mut grip = Grip::FIRST;
    let mut turns = Vec::with_capacity(faces.len());
    while let Some((&first, rest)) = faces.split_first() {
        let back = grip.inverse();
        let turn = back.first_name(first);
        let next = rest.split_first();
        let slice = next.and_then(|(&next, rest)| {
            let (slice, face) = slice_turn(turn, back.first_name(next))?;
            Some((slice, grip.turned(face, usize::from(slice % 3) + 1), rest))
        });
        let (turn, next_grip, rest) = slice.unwrap_or((turn, grip, rest));
        turns.push(turn);
        (grip, faces) = (next_grip, rest);
    }
    turns
}

/// `turns` as text that `parse_turns` reads: "R U2 M' r".
#[must_use]
pub fn format_turns(turns: &[Turn]) -> String {
    let name = |&turn: &Turn| {
        let (layer, suffix) = (turn / 3, ["", "2", "'"][usize::from(turn % 3)]);
        let face = FACE_NAMES.get(usize::from(layer % WIDE));
        let mut others = SLICES.iter().chain(&ROTATIONS);
        let name = match layer {
            ..WIDE => face.copied(),
            WIDE..SLICE => face.map(char::to_ascii_lowercase),
            SLICE.. => others
                .nth(usize::from(layer - SLICE))
                .map(|(name, _)| *name),
        };
        format!("{}{suffix}", name.unwrap_or('?'))
    };
    turns.iter().map(name).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::{conjugate, format_moves, inverse_move, parse_moves, CubieCube, Move};
    use crate::generators::effect::Effect;

    /// Stickers as places in space: `turned` moves those whose place along
    /// the axis of a face is one of `layers` (1: at the face).
    mod space {
        pub type Place = [i8; 3];
        pub const AXES: [Place; 6] = [
            [0, 1, 0],
            [0, -1, 0],
            [1, 0, 0],
            [-1, 0, 0],
            [0, 0, 1],
            [0, 0, -1],
        ];
        fn dot(a: Place, b: Place) -> i8 {
            a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
        }
        /// A quarter turn, clockwise as seen from outside the face.
        fn quarter(axis: Place, v: Place) -> Place {
            let cross = [
                axis[1] * v[2] - axis[2] * v[1],
                axis[2] * v[0] - axis[0] * v[2],
                axis[0] * v[1] - axis[1] * v[0],
            ];
            let along = dot(axis, v);
            [0, 1, 2].map(|i| axis[i] * along - cross[i])
        }
        /// The places (cubie and side) of the 54 stickers.
        pub fn stickers() -> Vec<(Place, Place)> {
            let mut stickers = Vec::new();
            for side in AXES {
                for i in 0..27i8 {
                    let place = [i / 9 - 1, i / 3 % 3 - 1, i % 3 - 1];
                    if dot(place, side) == 1 {
                        stickers.push((place, side));
                    }
                }
            }
            stickers
        }
        pub fn turned(
            stickers: &mut [(Place, Place)],
            face: usize,
            layers: &[i8],
            quarters: usize,
        ) {
            let axis = AXES[face];
            for (place, side) in stickers {
                if layers.contains(&dot(*place, axis)) {
                    for _ in 0..quarters {
                        (*place, *side) = (quarter(axis, *place), quarter(axis, *side));
                    }
                }
            }
        }
    }

    /// Where the 54 stickers go, with the slices and wide moves turned as
    /// layers in space.
    fn in_space(turns: &[Turn]) -> Vec<(space::Place, space::Place)> {
        let mut stickers = space::stickers();
        for &turn in turns {
            let (layer, quarters) = (turn / 3, usize::from(turn % 3) + 1);
            let (face, layers) = match layer {
                ..WIDE => (layer, &[1][..]),
                WIDE..SLICE => (layer - WIDE, &[1, 0][..]),
                SLICE..ROTATION => (SLICES[usize::from(layer - SLICE)].1, &[0][..]),
                _ => (ROTATIONS[usize::from(layer - ROTATION)].1, &[1, 0, -1][..]),
            };
            space::turned(&mut stickers, face.into(), layers, quarters);
        }
        stickers
    }

    /// The stickers after the whole cube is turned from the first grip to
    /// `grip`.
    fn regripped(
        stickers: &[(space::Place, space::Place)],
        grip: Grip,
    ) -> Vec<(space::Place, space::Place)> {
        let to = |v: space::Place| {
            let mut image = [0; 3];
            for (at, face) in grip.0.into_iter().enumerate() {
                let (from, to) = (space::AXES[usize::from(face)], space::AXES[at]);
                let along: i8 = (0..3).map(|i| from[i] * v[i]).sum();
                for i in 0..3 {
                    image[i] += to[i] * along.max(0);
                }
            }
            image
        };
        stickers.iter().map(|&(p, s)| (to(p), to(s))).collect()
    }

    /// Slices, wide moves and rotations do in space what their face turns and
    /// the turn of the whole cube do.
    #[test]
    fn layers_turn_as_in_space() {
        let mut rng = crate::cubie::Rng(8);
        for length in [1, 1, 1, 2, 3, 5, 8, 20] {
            for turn in 0..N_TURNS {
                let more = (1..length).map(|_| rng.below_u8(N_TURNS));
                let turns: Vec<Turn> = std::iter::once(turn).chain(more).collect();
                let mut grip = Grip::FIRST;
                let faces = face_turns(&turns, &mut grip);
                assert!(faces.iter().all(|&turn| turn < 18));
                assert_eq!(regripped(&in_space(&faces), grip), in_space(&turns));
                let held = regripped(&space::stickers(), grip);
                let then_held: Vec<_> = held_after(&turns);
                // The whole cube first, then the turns as held after it.
                let mut stickers = held;
                for &turn in &then_held {
                    let (face, quarters) = (usize::from(turn / 3), usize::from(turn % 3) + 1);
                    space::turned(&mut stickers, face, &[1], quarters);
                }
                assert_eq!(stickers, in_space(&turns));
            }
        }
    }

    #[test]
    fn known_sequences() {
        let faces = |text: &str| {
            let mut grip = Grip::FIRST;
            (
                format_moves(&face_turns(&parse_turns(text).unwrap(), &mut grip)),
                grip,
            )
        };
        let held = |text: &str| format_moves(&held_after(&parse_turns(text).unwrap()));
        assert_eq!(faces("M").0, "R L'");
        assert_eq!(faces("E2").0, "U2 D2");
        assert_eq!(faces("S'").0, "B' F");
        assert_eq!(faces("r U").0, "L F");
        assert_eq!(faces("Rw U").0, "L F");
        assert_eq!(faces("M' U").0, "R' L F");
        assert_eq!(faces("u R").0, "D B");
        assert_eq!(faces("f U").0, "B L");
        assert_eq!(faces("r r'").1, Grip::FIRST);
        assert_eq!(faces("x U").0, "F");
        assert_eq!(faces("y R").0, "B");
        assert_eq!(faces("z' U").0, "R");
        assert_eq!(faces("x y2 z'").0, "");
        for (text, same) in [
            ("r", "L x"),
            ("l'", "R' x"),
            ("M", "R L' x'"),
            ("E2", "U2 D2 y2"),
            ("S'", "F B' z'"),
            ("x y x'", "z"),
            ("x2 y2", "z2"),
            ("y R y'", "B"),
        ] {
            let does = |text: &str| Effect::of(&parse_turns(text).unwrap());
            assert_eq!(does(text), does(same), "{text}");
        }
        assert_eq!(held("M"), "R L'");
        assert_eq!(held("r U"), "L U");
        assert_eq!(held("M U"), "R L' U");
        assert_eq!(held("E R"), "U D' R");
        assert_eq!(held("x"), "");
        assert_eq!(held("R U x"), "R B");
        assert_eq!(held("x R U"), "R U");
    }

    /// Face turns are written with slices, and read as the same face turns.
    #[test]
    fn slices_are_found() {
        let written = |text| format_turns(&with_slices(&parse_moves(text).unwrap()));
        for (faces, slices) in [
            ("", ""),
            ("R", "R"),
            ("R L'", "M"),
            ("L' R", "M"),
            ("L R'", "M'"),
            ("R L", "R L"),
            ("R2 L2 U", "M2 D"),
            ("U D' R", "E B"),
            ("F' B U", "S R"),
            ("R L' U D' F B'", "M S' M"),
            ("R2 L U", "R2 L U"),
            ("R U' D L F2", "R E' B L2"),
        ] {
            assert_eq!(written(faces), slices, "{faces}");
        }
        let mut rng = crate::cubie::Rng(9);
        for _ in 0..if cfg!(miri) { 3 } else { 500 } {
            let faces: Vec<u8> = (0..12).map(|_| rng.below_u8(18)).collect();
            let faces = crate::metric::simplify(&faces);
            let turns = with_slices(&faces);
            assert_eq!(parse_turns(&format_turns(&turns)).unwrap(), turns);
            assert_eq!(turns.len(), crate::Metric::Stm.length(&faces));
            let mut grip = Grip::FIRST;
            let read = crate::metric::simplify(&face_turns(&turns, &mut grip));
            assert_eq!(read, faces);
            assert_eq!(
                turns.iter().any(|&turn| turn >= 3 * SLICE),
                turns.len() < faces.len()
            );
        }
    }

    #[test]
    fn names_of_turns() {
        let turns = |text| parse_turns(text).unwrap();
        assert_eq!(format_turns(&turns("r Rw2 M' U E2 S")), "r r2 M' U E2 S");
        assert_eq!(format_turns(&turns("x y3Rz2")), "x y' R z2");
        assert_eq!(turns("xy2 z'"), [45, 49, 53]);
        assert_eq!(turns("rRwUw2 M3E1 S'"), [24, 24, 19, 38, 39, 44]);
        assert_eq!(turns("urflbd"), turns("Uw Rw Fw Lw Bw Dw"));
        for text in ["m", "R w", "rw", "Mw", "X", "xw", "R 2", "r2'", "2R"] {
            assert_eq!(parse_turns(text), None, "{text}");
        }
    }

    #[test]
    fn grips_are_the_rotations() {
        let mut grips = vec![Grip::FIRST];
        let mut i = 0;
        while let Some(&grip) = grips.get(i) {
            for face in 0..6 {
                let next = grip.turned(face, 1);
                assert_eq!(next, grip.then(Grip::FIRST.turned(face, 1)));
                assert_eq!(next.turned(face, 3), grip);
                assert_eq!(next.turned(face ^ 1, 1), grip);
                if !grips.contains(&next) {
                    grips.push(next);
                }
            }
            i += 1;
        }
        assert_eq!(grips.len(), 24);
        let cube = CubieCube::SOLVED
            .apply_moves(&parse_moves("R U F2 L' D").unwrap())
            .unwrap();
        for &grip in &grips {
            assert_eq!(grip.then(grip.inverse()), Grip::FIRST);
            let sym = &symmetries()[usize::from(grip.symmetry())];
            assert!(!sym.mirror);
            for turn in 0..18 {
                let named = Move::ALL[usize::from(grip.first_name(turn))];
                assert_eq!(named.index(), usize::from(sym.move_map[usize::from(turn)]));
            }
            for &next in &grips {
                let next_sym = &symmetries()[usize::from(next.symmetry())];
                let both = &symmetries()[usize::from(grip.then(next).symmetry())];
                assert_eq!(
                    conjugate(&conjugate(&cube, next_sym), sym),
                    conjugate(&cube, both)
                );
            }
        }
    }

    #[test]
    fn turns_undo_each_other() {
        for turn in 0..N_TURNS {
            let turns = [turn, inverse_move(turn)];
            let mut grip = Grip::FIRST;
            let cube = CubieCube::SOLVED.apply_moves(&face_turns(&turns, &mut grip));
            assert_eq!((cube, grip), (Some(CubieCube::SOLVED), Grip::FIRST));
        }
    }
}
