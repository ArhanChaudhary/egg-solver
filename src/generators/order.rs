//! Which moves may follow others: short sequences that do the same as a
//! shorter or an earlier one are left out of the search.
//!
//! All sequences up to some length are tried, shorter ones first and those
//! of one length in the order of their moves. A sequence that comes to a
//! position reached before, held in the same grip, is *forbidden*, and so is
//! every longer one that has it inside. The rules that this finds are, among others, that no move
//! follows its inverse, or in HTM the same generator, and that commuting
//! generators come in one order.
//!
//! A search for one shortest solution may leave out every path with a
//! forbidden sequence on either side: replace it by the one that does the
//! same, and the path ends as it did. It is no longer than before, and at the
//! first move that is another one, in the order in which the search makes
//! them, an earlier one. So the first of the shortest paths in that order has
//! nothing forbidden in it. (Which side the search moves depends on the moves
//! before alone.)

use super::effect::Effect;
use super::set::{full_coordinate, GeneratorSet, MoveIndex};
use crate::cubie::CubieCube;
use crate::metric::Metric;
use crate::simd::Cube;
use hashbrown::{HashMap, HashSet};

/// Sequences tried, at most: lengths are added while the next one stays
/// below.
const MAX_TRIED: usize = 400_000;
/// The largest table of states, in moves.
const MAX_TABLE: usize = 1 << 16;

/// A state: what the moves made so far say about the next one.
pub type State = u16;

/// The state before any move.
pub const START: State = 0;

/// The number of a grip in `GeneratorSet::grips`.
pub(crate) type GripIndex = u8;

/// What moves do to a cube, from each grip.
#[derive(Clone)]
pub(crate) struct Moves {
    /// The number of moves.
    len: usize,
    /// Of each grip and move (`at`), what it does, seen from the first grip,
    /// and the grip after it.
    pub(crate) cubes: Vec<Cube>,
    pub(crate) grips: Vec<GripIndex>,
}

impl Moves {
    fn new(set: &GeneratorSet, effects: &[Effect]) -> Moves {
        let grips = 0..set.grips().len();
        let (cubes, grips) = grips
            .flat_map(|grip| effects.iter().map(move |mv| set.seen_from_first(grip, mv)))
            .map(|(cube, grip)| {
                let grip = GripIndex::try_from(grip).unwrap_or(0);
                (Cube::from_cubie(&cube), grip)
            })
            .unzip();
        Moves {
            len: effects.len(),
            cubes,
            grips,
        }
    }

    /// Where `cubes` and `grips` have move `mv` from `grip`.
    #[inline(always)]
    pub(crate) fn at(&self, grip: GripIndex, mv: MoveIndex) -> usize {
        usize::from(grip) * self.len + usize::from(mv)
    }

    /// The number of grips.
    pub(crate) fn n_grips(&self) -> usize {
        self.cubes.len() / self.len.max(1)
    }

    pub(crate) fn all_grips(&self) -> std::ops::Range<GripIndex> {
        0..GripIndex::try_from(self.n_grips()).unwrap_or(GripIndex::MAX)
    }

    /// The numbers of the moves.
    pub(crate) fn all(&self) -> std::ops::Range<MoveIndex> {
        0..MoveIndex::try_from(self.len).unwrap_or(MoveIndex::MAX)
    }

    /// `cube`, held in `grip`, after move `mv`.
    #[inline(always)]
    pub(crate) fn turn(&self, (cube, grip): (Cube, GripIndex), mv: MoveIndex) -> (Cube, GripIndex) {
        let at = self.at(grip, mv);
        (cube.compose(self.cubes[at]), self.grips[at])
    }
}

/// See the module docs.
#[derive(Clone, Debug)]
pub struct Order {
    /// Of each state, the moves that may follow, with the state after each:
    /// `follow[first[state]..first[state + 1]]`.
    first: Vec<u32>,
    follow: Vec<(MoveIndex, State)>,
}

impl Order {
    /// The order of `moves`. `generators`: of each move the generator, if any
    /// two moves of one generator together are a third one or nothing (HTM).
    #[must_use]
    pub(crate) fn new(moves: &Moves, generators: Option<&[usize]>) -> Order {
        let mut forbidden = HashSet::new();
        let start = (Cube::solved(), 0);
        let mut seen: HashSet<(CubieCube, GripIndex)> = HashSet::from([(CubieCube::SOLVED, 0)]);
        let mut paths = vec![(Vec::new(), start)];
        let mut tried = 0;
        while !paths.is_empty() && paths.len() * moves.len <= MAX_TRIED {
            let mut longer = Vec::new();
            for (path, held) in &paths {
                for mv in moves.all() {
                    let path: Vec<MoveIndex> = path.iter().copied().chain([mv]).collect();
                    if (0..path.len()).any(|i| forbidden.contains(&path[i..])) {
                        continue;
                    }
                    let held = moves.turn(*held, mv);
                    if seen.insert((held.0.to_cubie(), held.1)) {
                        longer.push((path, held));
                    } else {
                        forbidden.insert(path);
                    }
                }
            }
            paths = longer;
            tried += 1;
        }
        // (What is left if there are too many moves to try any two of them.)
        let mut best = match generators {
            Some(generators) => Order::by_generator(generators),
            None => Order::without(moves, &HashSet::new()),
        };
        // The rules of the longest sequences whose table is not too large.
        let (mut fits, mut too_long) = (1, tried + 1);
        let mut length = tried;
        while fits < length {
            let rules = forbidden.iter().filter(|path| path.len() <= length);
            let order = Order::without(moves, &rules.cloned().collect());
            if order.follow.len() <= MAX_TABLE {
                best = order;
                fits = length;
            } else {
                too_long = length;
            }
            length = usize::midpoint(fits, too_long);
        }
        best
    }

    /// The order for a search for every solution: it leaves out a move that
    /// undoes the last one, and with `generators` (as in `new`) one of the
    /// same generator. (As far as there are not too many moves to try.)
    #[must_use]
    pub(crate) fn of_all_paths(moves: &Moves, generators: Option<&[usize]>) -> Order {
        if let Some(generators) = generators {
            return Order::by_generator(generators);
        }
        let mut undone = HashSet::new();
        if moves.len * moves.len <= MAX_TRIED {
            for a in moves.all() {
                let first = moves.turn((Cube::solved(), 0), a);
                let undoing = moves.all().filter(|&b| {
                    let (cube, grip) = moves.turn(first, b);
                    cube.is_solved() && grip == 0
                });
                undone.extend(undoing.map(|b| vec![a, b]));
            }
        }
        Order::without(moves, &undone)
    }

    /// The order that forbids two moves of a generator in a row.
    fn by_generator(generators: &[usize]) -> Order {
        let n = generators.iter().max().map_or(0, |last| last + 1);
        // (State 0: no move yet.)
        let after = |last: usize| {
            let next = generators.iter().map(move |&generator| generator + 1);
            next.map(|next| (next != last).then_some(next)).collect()
        };
        Order::smallest(&(0..=n).map(after).collect::<Vec<_>>())
    }

    /// The order that forbids the sequences `forbidden` (none of them inside
    /// another) of `moves`.
    fn without(moves: &Moves, forbidden: &HashSet<Vec<MoveIndex>>) -> Order {
        // A state for each beginning of a forbidden sequence: the longest one
        // that the moves made end with.
        let mut beginnings: Vec<&[MoveIndex]> = forbidden
            .iter()
            .flat_map(|path| (0..path.len()).map(|len| &path[..len]))
            .chain([&[][..]])
            .collect();
        beginnings.sort_unstable_by_key(|path| (path.len(), *path));
        beginnings.dedup();
        let states: HashMap<&[MoveIndex], usize> = beginnings.iter().copied().zip(0..).collect();
        let next = |state: usize, mv: MoveIndex| {
            let path: Vec<MoveIndex> = beginnings[state].iter().copied().chain([mv]).collect();
            let mut ends = (0..=path.len()).map(|i| &path[i..]);
            let is_forbidden = ends.clone().any(|end| forbidden.contains(end));
            let state = ends.find_map(|end| states.get(end).copied());
            if is_forbidden {
                None
            } else {
                state
            }
        };
        let table: Vec<Vec<Option<usize>>> = (0..beginnings.len())
            .map(|state| moves.all().map(|mv| next(state, mv)).collect())
            .collect();
        Order::smallest(&table)
    }

    /// The order with the states of `table` (after each move, or `None`),
    /// where those that forbid the same from there on are one.
    fn smallest(table: &[Vec<Option<usize>>]) -> Order {
        // Split classes of states until those of a class agree on the classes
        // after each move. (The first state stays in class 0.)
        let mut class = vec![0; table.len()];
        let mut n_classes = 1;
        loop {
            let mut classes = HashMap::new();
            let split = (table.iter())
                .zip(&class)
                .map(|(row, &own)| {
                    let row: Vec<_> = row
                        .iter()
                        .map(|next| next.map(|next| class[next]))
                        .collect();
                    let new = classes.len();
                    *classes.entry((own, row)).or_insert(new)
                })
                .collect();
            class = split;
            if classes.len() == n_classes {
                break;
            }
            n_classes = classes.len();
        }
        let mut order = Order {
            first: vec![0],
            follow: Vec::new(),
        };
        for new in 0..n_classes {
            let state = class.iter().position(|&class| class == new).unwrap_or(0);
            for (mv, next) in (0..).zip(&table[state]) {
                if let Some(next) = *next {
                    let next = State::try_from(class[next]).unwrap_or(START);
                    order.follow.push((mv, next));
                }
            }
            order
                .first
                .push(u32::try_from(order.follow.len()).unwrap_or(u32::MAX));
        }
        order
    }

    /// The moves that may follow in `state`, in order, each with the state
    /// after it.
    #[inline(always)]
    #[must_use]
    pub fn after(&self, state: State) -> &[(MoveIndex, State)] {
        let state = usize::from(state);
        &self.follow[self.first[state] as usize..self.first[state + 1] as usize]
    }

    /// The state after `moves`, which may follow one another. (`START` if
    /// they may not.)
    #[must_use]
    pub fn state_after(&self, moves: &[MoveIndex]) -> State {
        let next = |state, mv: &MoveIndex| {
            let follow = self.after(state);
            let found = follow.binary_search_by_key(mv, |&(mv, _)| mv);
            found.ok().map(|i| follow[i].1)
        };
        moves.iter().try_fold(START, next).unwrap_or(START)
    }

    /// The number of states.
    #[must_use]
    pub fn n_states(&self) -> usize {
        self.first.len() - 1
    }
}

/// What the moves do on one side of a search: that of the cube (0) or that of
/// its inverse (1). Each side has a grip: that in which the cube is held after
/// the moves made on it. On the second side these are the last moves of the
/// solution, from the grip at its end backwards.
pub(crate) struct Side {
    /// On this side's cube (which each move follows).
    pub(crate) moved: Moves,
    /// Each move (`Moves::at`) seen from the other side: what comes before
    /// its cube.
    pub(crate) other: Vec<Cube>,
    /// Of each move, a number that it has in common with those that lead to
    /// the same table entry on the other side (from any cube), and `Side::OWN`
    /// if that is the entry that the other side's cube has before the move.
    /// (If there are several grips, a number of its own.)
    pub(crate) entries: Vec<u16>,
    pub(crate) order: Order,
}

impl Side {
    pub(crate) const OWN: u16 = 0;

    /// `Side::entries` of moves that do `other` to the other side.
    fn entries(other: &[Cube]) -> Vec<u16> {
        let own = (full_coordinate(Cube::solved()), Side::OWN);
        let mut known: HashMap<_, _> = HashMap::from([own]);
        let numbers = other.iter().map(|&cube| {
            let next = u16::try_from(known.len()).unwrap_or(u16::MAX);
            *known.entry(full_coordinate(cube)).or_insert(next)
        });
        numbers.collect()
    }

    /// Whether some moves need no lookup of their own on the other side.
    pub(crate) fn has_common_entries(&self) -> bool {
        let mut known: HashSet<_> = HashSet::from([Side::OWN]);
        self.entries.iter().any(|entry| !known.insert(*entry))
    }

    pub(crate) fn both(set: &GeneratorSet) -> [Side; 2] {
        let moves = set.moves().iter();
        let effects: Vec<Effect> = moves.clone().map(|mv| set.effect(mv)).collect();
        let inverses: Vec<Effect> = effects.iter().map(Effect::inverse).collect();
        let generators: Vec<usize> = moves.map(|mv| mv.generator).collect();
        let generators = (set.metric() == Metric::Htm).then_some(&generators[..]);
        [effects, inverses].map(|effects| {
            let turns = Moves::new(set, &effects);
            let other: Vec<Cube> = turns.cubes.iter().map(|cube| cube.inverse()).collect();
            Side {
                entries: if turns.n_grips() == 1 {
                    Side::entries(&other)
                } else {
                    turns.all().map(|mv| mv + 1).collect()
                },
                other,
                order: Order::new(&turns, generators),
                moved: turns,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moves_and_order(text: &str, metric: Metric) -> (Moves, Order) {
        let set = GeneratorSet::parse(text, metric).unwrap();
        let [side, _] = Side::both(&set);
        (side.moved, side.order)
    }

    /// The paths that are kept reach every position by a shortest path, also
    /// beyond the lengths that were tried, and few of them twice.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn kept_paths_reach_every_position() {
        use Metric::{Cw, Htm, Qtm};
        for (text, metric, lengths) in [
            ("U L, F R B", Qtm, 11),
            ("U L, F R B", Cw, 15),
            ("U L, F R B", Htm, 2),
            ("U, R", Qtm, 12),
            ("U, R", Htm, 9),
            ("U, D, R2", Qtm, 12),
            ("U, D, R, L, F, B", Qtm, 5),
            ("U, D, R, L, F, B", Htm, 4),
            ("U, D, R, L, F, B", Cw, 7),
            ("R U R' U', F2, U", Qtm, 9),
            ("U2, R2", Qtm, 20),
            ("R, U, M", Qtm, 7),
            ("R, U, r2", Htm, 5),
            ("r, u", Qtm, 9),
            ("r U, F", Cw, 12),
        ] {
            let (moves, order) = moves_and_order(text, metric);
            let start = (Cube::solved(), 0);
            let number = |(cube, grip): (Cube, GripIndex)| (cube.to_cubie(), grip);
            let mut seen: HashSet<_> = HashSet::from([number(start)]);
            let mut all = vec![start];
            let mut kept = vec![(start, START)];
            let (mut positions, mut paths) = (0, 0);
            for length in 1..=lengths {
                let next = all
                    .iter()
                    .flat_map(|&held| moves.all().map(move |mv| (held, mv)))
                    .map(|(held, mv)| moves.turn(held, mv));
                all = next.filter(|&held| seen.insert(number(held))).collect();
                let next = kept.iter().flat_map(|&(held, state)| {
                    let follow = order.after(state).iter();
                    follow.map(move |&(mv, state)| (held, mv, state))
                });
                kept = next
                    .map(|(held, mv, state)| (moves.turn(held, mv), state))
                    .collect();
                let reached: HashSet<_> = kept.iter().map(|&(held, _)| number(held)).collect();
                let here = all.iter().map(|&held| number(held));
                let missed = here.filter(|cube| !reached.contains(cube)).count();
                assert_eq!(missed, 0, "{text} {metric:?} at {length} moves");
                positions += all.len();
                paths += kept.len();
            }
            // (Groups that end are walked on through.)
            let is_small = positions < 100;
            assert!(
                is_small || paths * 10 <= positions * 11,
                "{text}: {paths} {positions}"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn rules_that_are_found() {
        let of = |text, metric| moves_and_order(text, metric).1;
        let moves = |order: &Order, state| -> Vec<MoveIndex> {
            order.after(state).iter().map(|&(mv, _)| mv).collect()
        };
        // No move after its inverse: the last move is all that counts.
        let qtm = of("U L, F R B", Metric::Qtm);
        assert_eq!(qtm.n_states(), 5);
        assert_eq!(moves(&qtm, START), [0, 1, 2, 3]);
        let after: Vec<_> = qtm
            .after(START)
            .iter()
            .map(|&(_, s)| moves(&qtm, s))
            .collect();
        assert_eq!(after, [[0, 2, 3], [1, 2, 3], [0, 1, 2], [0, 1, 3]]);
        // Not the same generator again. (Some repeats of the two commute.)
        let htm = of("U L, F R B", Metric::Htm);
        assert_eq!(htm.n_states(), 7);
        for &(mv, state) in htm.after(START) {
            let is_first = |mv: MoveIndex| mv < 104;
            let follow = moves(&htm, state);
            assert!(follow.iter().all(|&next| is_first(next) != is_first(mv)));
        }
        // (Too many moves to try them.)
        let many = of("R U2 D' B D', F", Metric::Htm);
        assert_eq!(many.n_states(), 3);
        assert_eq!(moves(&many, START).len(), 1259 + 3);
        assert_eq!(moves(&many, many.after(START)[0].1), [1259, 1260, 1261]);
        // Nothing to leave out.
        assert_eq!(of("U L, F R B", Metric::Cw).n_states(), 1);
        // One order of commuting generators.
        let faces = of("U, D", Metric::Htm);
        let after_u = faces.after(START)[0].1;
        let after_d = faces.after(START)[3].1;
        assert_eq!(moves(&faces, after_u), [3, 4, 5]);
        assert_eq!(moves(&faces, after_d), []);
    }
}
