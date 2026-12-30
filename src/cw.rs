//! Clockwise quarter turns only (CW).
//!
//! The inverse of a sequence of clockwise turns is one of counterclockwise
//! turns, and a mirror makes them clockwise again. So a cube and the mirror
//! image of its inverse, its *twin*, are equally many clockwise turns from
//! solved. The mirror is the one that takes every face to the opposite one
//! (`SYM_INVERSION`).

use crate::simd::{Cube, SYM_INVERSION};

/// The twin of `cube` (see the module docs), given its inverse.
#[must_use]
pub fn twin_of_inverse(inverse: Cube) -> Cube {
    inverse.transform(SYM_INVERSION)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simd::{SYM_MIRROR, SYM_MOVE_MAP};

    #[test]
    fn the_inversion_makes_turns_clockwise_again() {
        assert!(SYM_MIRROR[SYM_INVERSION]);
        for face in 0..6 {
            let opposite = u8::try_from(3 * (face ^ 1) + 2).unwrap();
            assert_eq!(SYM_MOVE_MAP[SYM_INVERSION][3 * face], opposite, "{face}");
        }
    }
}
