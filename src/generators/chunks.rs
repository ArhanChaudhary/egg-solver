//! What a search does with the moves that may follow in a state, worked out
//! before it: the children of a node are looked up in chunks.

use super::order::{Order, Side, State};
use super::set::MoveIndex;

/// The most moves of a chunk.
pub(super) const CHUNK: usize = 32;

/// Some of the moves that may follow in a state: whole groups
/// (`set::Move::group`), or a part of a large one alone. A child is a bit in sets.
#[derive(Clone, Debug)]
pub(super) struct Chunk {
    /// The number of the first move in `Order::after`.
    first: MoveIndex,
    /// The number of children.
    pub(super) len: u8,
    /// The number of its entries to look up.
    lookups: u8,
    /// Those to look up first, which have one of each group, and those to look
    /// up then, a bit each. (If no moves have entries in common, a child's entry
    /// has its number, and the second ones are none.)
    pub(super) rounds: [u32; 2],
    /// The children that have the node's own entry on the other side.
    pub(super) own: u32,
    /// Where its entries and the groups of its children begin.
    entries: u32,
    groups: u32,
    /// Whether it goes on with the group that the chunk before it is a part of.
    goes_on: bool,
    /// The number of each child's entry.
    entry_of: [u8; CHUNK],
}

/// A table entry on the other side that children of a chunk have in common.
#[derive(Clone, Copy, Debug)]
pub(super) struct Entry {
    /// A move that leads to it.
    pub(super) mv: MoveIndex,
    pub(super) children: u32,
    /// All children of the groups of these.
    pub(super) groups: u32,
}

/// The chunks of an order.
pub(super) struct Chunks {
    all: Vec<Chunk>,
    entries: Vec<Entry>,
    /// Of each child, the children of the same group.
    groups: Vec<u32>,
    /// Of each state its first chunk and the one after its last, and the number
    /// of moves.
    states: Vec<(u32, u32, u32)>,
}

impl Chunk {
    /// All children.
    #[inline(always)]
    pub(super) fn all(&self) -> u32 {
        u32::MAX >> (CHUNK - usize::from(self.len))
    }

    /// The move of a child, as in `Order::after`.
    #[inline(always)]
    pub(super) fn child(&self, order: &Order, state: State, child: usize) -> (MoveIndex, State) {
        order.after(state)[usize::from(self.first) + child]
    }

    /// The number of a child's entry, if that is not the node's own.
    #[inline(always)]
    pub(super) fn entry_of(&self, child: usize) -> usize {
        usize::from(self.entry_of[child % CHUNK]) % CHUNK
    }
}

impl Chunks {
    /// Those of `order`, for moves in `groups` on side `side`, with at most
    /// `most` moves each.
    pub(super) fn new(order: &Order, groups: &[MoveIndex], side: &Side, most: usize) -> Chunks {
        let mut chunks = Chunks {
            all: Vec::new(),
            entries: Vec::new(),
            groups: Vec::new(),
            states: Vec::new(),
        };
        let number = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        for state in 0..order.n_states() {
            let moves = order.after(State::try_from(state).unwrap_or(0));
            let first = chunks.all.len();
            let group = |i: usize| moves.get(i).map(|&(mv, _)| groups[usize::from(mv)]);
            let mut next = 0;
            while next < moves.len() {
                let goes_on = next > 0 && group(next) == group(next - 1);
                let end = moves.len().min(next + most);
                // (`group` is `None` after the last move.)
                let mut ends = (next + 1..=end).filter(|&i| group(i) != group(i - 1));
                // Whole groups, a part of a large one, or the rest of it.
                let whole = if goes_on {
                    ends.next()
                } else {
                    ends.next_back()
                };
                let end = whole.unwrap_or(end);
                chunks.add(&moves[next..end], next, goes_on, groups, side);
                next = end;
            }
            chunks
                .states
                .push((number(first), number(chunks.all.len()), number(moves.len())));
        }
        chunks
    }

    /// Add the chunk of `moves`, the first of which is number `first`.
    fn add(
        &mut self,
        moves: &[(MoveIndex, State)],
        first: usize,
        goes_on: bool,
        groups: &[MoveIndex],
        side: &Side,
    ) {
        let group_of = |child: usize| {
            let group = |child: usize| groups[usize::from(moves[child].0)];
            let same = (0..moves.len()).filter(|&other| group(other) == group(child));
            same.fold(0, |set, other| set | 1 << other)
        };
        let entry_of = |child: usize| side.entries[usize::from(moves[child].0)];
        // With their numbers of `Side::entries`.
        let mut entries: Vec<(u16, Entry)> = Vec::new();
        let mut own = 0;
        for (child, &(mv, _)) in moves.iter().enumerate() {
            let number = entry_of(child);
            if number == Side::OWN {
                own |= 1 << child;
                continue;
            }
            let known = entries.iter().position(|(other, _)| *other == number);
            let i = known.unwrap_or_else(|| {
                let (children, groups) = (0, 0);
                entries.push((
                    number,
                    Entry {
                        mv,
                        children,
                        groups,
                    },
                ));
                entries.len() - 1
            });
            entries[i].1.children |= 1 << child;
            entries[i].1.groups |= group_of(child);
        }
        let (mut rounds, mut covered) = ([0, 0], 0);
        for (i, (_, entry)) in entries.iter().enumerate() {
            let is_first = !side.has_common_entries() || entry.groups & !covered != 0;
            covered |= entry.groups;
            rounds[usize::from(!is_first)] |= 1 << i;
        }
        let mut numbers = [0; CHUNK];
        for (child, to) in numbers.iter_mut().enumerate().take(moves.len()) {
            let i = entries
                .iter()
                .position(|(number, _)| *number == entry_of(child));
            *to = i.and_then(|i| u8::try_from(i).ok()).unwrap_or(0);
        }
        self.all.push(Chunk {
            first: MoveIndex::try_from(first).unwrap_or(0),
            len: u8::try_from(moves.len()).unwrap_or(0),
            lookups: u8::try_from(entries.len()).unwrap_or(0),
            rounds,
            own,
            entries: u32::try_from(self.entries.len()).unwrap_or(0),
            groups: u32::try_from(self.groups.len()).unwrap_or(0),
            goes_on,
            entry_of: numbers,
        });
        self.entries.extend(entries.iter().map(|(_, entry)| entry));
        self.groups.extend((0..moves.len()).map(group_of));
    }

    /// The first chunk of a state, the one after its last, and the number of
    /// its moves.
    #[inline(always)]
    pub(super) fn of(&self, state: State) -> (u32, u32, u32) {
        self.states[usize::from(state)]
    }

    #[inline(always)]
    pub(super) fn chunk(&self, i: u32) -> &Chunk {
        &self.all[i as usize]
    }

    /// The entries of a chunk that are to be looked up.
    #[inline(always)]
    pub(super) fn lookups(&self, chunk: &Chunk) -> &[Entry] {
        let first = chunk.entries as usize;
        &self.entries[first..first + usize::from(chunk.lookups)]
    }

    /// The children in the same group as `child`.
    #[inline(always)]
    pub(super) fn group_of(&self, chunk: &Chunk, child: usize) -> u32 {
        self.groups[chunk.groups as usize + child]
    }

    /// The first chunk from `next` on, before `end`, that does not go on with a
    /// group.
    #[inline(always)]
    pub(super) fn after_group(&self, mut next: u32, end: u32) -> u32 {
        while next < end && self.chunk(next).goes_on {
            next += 1;
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generators::set::GeneratorSet;
    use crate::metric::Metric;

    /// The chunks of a state have all of its moves, with their groups and
    /// entries.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn chunks_of_states() {
        const AXES: &str = "U, D, U D, U D', U D2, U2 D, R, L, R L, R L', R L2, R2 L, F, B, \
                            F B, F B', F B2, F2 B";
        for (text, metric, most) in [
            (AXES, Metric::Htm, 32),
            ("U, D, R, L, F, B, M, E, S", Metric::Htm, 32),
            ("U, D, R, L, F, B", Metric::Qtm, 5),
            ("U L, F R B", Metric::Htm, 8),
            ("U L, F R B", Metric::Htm, 7),
            ("R, r2 U', M2", Metric::Htm, 8),
            ("U, R, F", Metric::Qtm, 32),
            ("r, U", Metric::Htm, 32),
        ] {
            let set = GeneratorSet::parse(text, metric).unwrap();
            let groups: Vec<MoveIndex> = set.moves().iter().map(|mv| mv.group).collect();
            for side in &Side::both(&set) {
                let order = &side.order;
                let chunks = Chunks::new(order, &groups, side, most);
                for state in 0..order.n_states() {
                    let state = State::try_from(state).unwrap();
                    let (first, end, n_moves) = chunks.of(state);
                    let mut listed = Vec::new();
                    let mut last = None;
                    let mut was_alone = false;
                    for i in first..end {
                        let chunk = chunks.chunk(i);
                        let n = usize::from(chunk.len);
                        assert!((1..=most).contains(&n) && chunk.all().count_ones() as usize == n);
                        let moves: Vec<_> = (0..n).map(|c| chunk.child(order, state, c)).collect();
                        let group = |child: usize| groups[usize::from(moves[child].0)];
                        assert_eq!(chunk.goes_on, last == Some(group(0)), "{text}");
                        // (A group in several chunks has them alone.)
                        assert!(
                            !chunk.goes_on || group(0) == group(n - 1) && was_alone,
                            "{text}"
                        );
                        was_alone = group(0) == group(n - 1);
                        last = Some(group(n - 1));
                        let entries = chunks.lookups(chunk);
                        for child in 0..n {
                            let same = (0..n).filter(|&other| group(other) == group(child));
                            let same = same.fold(0, |set, other| set | 1 << other);
                            assert_eq!(chunks.group_of(chunk, child), same, "{text}");
                            let entry = side.entries[usize::from(moves[child].0)];
                            let is_own = chunk.own >> child & 1 == 1;
                            assert_eq!(is_own, entry == Side::OWN);
                            let has = |known: &&Entry| known.children >> child & 1 == 1;
                            let known: Vec<_> = entries.iter().filter(has).collect();
                            assert_eq!(known.len(), usize::from(!is_own));
                            for known in known {
                                assert_eq!(known.mv, entries[chunk.entry_of(child)].mv);
                                assert_eq!(side.entries[usize::from(known.mv)], entry);
                            }
                        }
                        for (i, entry) in entries.iter().enumerate() {
                            let children = (0..n).filter(|c| entry.children >> c & 1 == 1);
                            let groups = children.map(|c| chunks.group_of(chunk, c));
                            assert_eq!(entry.groups, groups.fold(0, |set, group| set | group));
                            assert!(side.has_common_entries() || entry.children == 1 << i);
                        }
                        let groups = |among: u32| {
                            let some = (0..entries.len()).filter(|i| among >> i & 1 == 1);
                            some.fold(0, |set, i| set | entries[i].groups)
                        };
                        let [first, then] = chunk.rounds;
                        assert_eq!(groups(first), groups(first | then));
                        let all = (0..entries.len()).fold(0, |set, i| set | 1 << i);
                        assert!(first | then == all && first & then == 0);
                        listed.extend(moves);
                    }
                    assert_eq!(listed, order.after(state));
                    assert_eq!(listed.len(), n_moves as usize);
                }
            }
        }
    }
}
