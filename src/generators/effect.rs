//! What a move sequence does to a cube.

use crate::cubie::{conjugate, symmetries, CubieCube, Symmetry};
use crate::layers::{face_turns, Grip, Turn};

/// Turns of the faces, and then one of the whole cube.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Effect {
    /// What the turns of the faces do to a solved cube.
    pub cube: CubieCube,
    /// How the cube is held then.
    pub grip: Grip,
}

/// What does `cube` with the cube held as in `grip`, seen from the first grip.
#[must_use]
pub fn from_first(cube: &CubieCube, grip: Grip) -> CubieCube {
    if grip == Grip::FIRST {
        return *cube;
    }
    conjugate(cube, &symmetries()[usize::from(grip.symmetry())])
}

impl Effect {
    pub const NONE: Effect = Effect {
        cube: CubieCube::SOLVED,
        grip: Grip::FIRST,
    };

    /// The effect of `turns`.
    #[must_use]
    pub fn of(turns: &[Turn]) -> Effect {
        let mut grip = Grip::FIRST;
        let faces = face_turns(turns, &mut grip);
        let cube = CubieCube::SOLVED.apply_moves(&faces);
        Effect {
            cube: cube.unwrap_or(CubieCube::SOLVED),
            grip,
        }
    }

    /// This, and then `next`.
    #[must_use]
    pub fn then(&self, next: &Effect) -> Effect {
        Effect {
            cube: self.cube.compose(&from_first(&next.cube, self.grip)),
            grip: self.grip.then(next.grip),
        }
    }

    /// `cube` after this, seen as it is held then.
    #[must_use]
    pub fn on(&self, cube: &CubieCube) -> CubieCube {
        from_first(&cube.compose(&self.cube), self.grip.inverse())
    }

    /// This as `sym` shows it.
    #[must_use]
    pub fn conjugate(&self, sym: &Symmetry) -> Effect {
        Effect {
            cube: conjugate(&self.cube, sym),
            grip: self.grip.conjugate(sym),
        }
    }

    /// What undoes this.
    #[must_use]
    pub fn inverse(&self) -> Effect {
        let back = self.grip.inverse();
        Effect {
            cube: from_first(&self.cube.inverse(), back),
            grip: back,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::{inverse_move, Rng};
    use crate::layers::N_TURNS;

    #[test]
    fn effects_of_sequences() {
        let mut rng = Rng(6);
        for length in 0..12 {
            let turns: Vec<Turn> = (0..2 * length).map(|_| rng.below_u8(N_TURNS)).collect();
            let (first, second) = turns.split_at(length);
            let whole = Effect::of(&turns);
            assert_eq!(whole, Effect::of(first).then(&Effect::of(second)));
            let undo: Vec<Turn> = turns.iter().rev().map(|&turn| inverse_move(turn)).collect();
            assert_eq!(whole.inverse(), Effect::of(&undo));
            assert_eq!(whole.then(&whole.inverse()), Effect::NONE);
            let cube = CubieCube::random(&mut rng);
            assert_eq!(whole.inverse().on(&whole.on(&cube)), cube);
            let [first, second] = [first, second].map(Effect::of);
            assert_eq!(second.on(&first.on(&cube)), whole.on(&cube));
        }
    }

    /// Symmetries of effects: of their turns, of one after another, and of
    /// cubes that they are applied to.
    #[test]
    fn conjugates() {
        let mut rng = Rng(8);
        let turns: Vec<Turn> = (0..10).map(|_| rng.below_u8(N_TURNS)).collect();
        let cube = CubieCube::random(&mut rng);
        let [first, second] = [&turns[..4], &turns[4..]].map(Effect::of);
        for sym in symmetries() {
            let [a, b] = [first, second].map(|effect| effect.conjugate(sym));
            assert_eq!(a.then(&b), first.then(&second).conjugate(sym));
            assert_eq!(a.inverse(), first.inverse().conjugate(sym));
            let seen = conjugate(&cube, sym);
            assert_eq!(a.on(&seen), conjugate(&first.on(&cube), sym));
            for turn in 0..18 {
                let image = sym.move_map[usize::from(turn)];
                let image = Effect::of(&[image]);
                assert_eq!(Effect::of(&[turn]).conjugate(sym), image);
            }
        }
        // (A mirror takes `r` to `l'`: a turn of the whole cube too.)
        let [r, l] = [6 + 2, 6 + 3].map(|layer| Effect::of(&[3 * layer]));
        let swaps = |sym: &&Symmetry| [0, 6, 12].map(|mv| sym.move_map[mv]) == [2, 11, 14];
        let mirror = symmetries().iter().find(swaps).unwrap();
        assert_eq!(r.conjugate(mirror), l.inverse());
    }
}
