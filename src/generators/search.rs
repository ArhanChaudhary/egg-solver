//! The search for shortest solutions with generators: IDA* from both ends of
//! the solution, bounded by a table (`table`), on the threads of `pool`.

use super::chunks::{Chunks, CHUNK};
use super::effect::Effect;
use super::lane::{Lane, MAX_JOB_LEN};
use super::order::{GripIndex, Order, Side, START};
use super::set::{GeneratorSet, MoveIndex};
use super::table::Table;
use crate::cubie::CubieCube;
use crate::metric::Metric;
use crate::parallel::{on_threads, WorkerPanicked};
use crate::pool::{self, Output, Rules, Shared, Source};
use crate::progress::Watch;
use crate::simd::Cube;
use crate::solutions::{Notation, Options, Solutions};
use crate::solver::Stats;
use crate::symstart::SymFilter;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Arc;

/// The longest solutions that are searched for.
pub const MAX_LENGTH: u8 = 250;

/// The most jobs of an iteration.
const MAX_JOBS: usize = 300_000;

/// What the searches with a set of generators share.
pub struct Search<'a> {
    pub(super) table: &'a Table,
    pub(super) sides: &'a [Side; 2],
    /// Of each side, the order in a search for all solutions.
    all_paths: [Order; 2],
    /// Whether every move can be undone by one move.
    pub(super) has_inverses: bool,
    /// Of `order`, for each side.
    chunks: [Chunks; 2],
    chunks_of_all_paths: [Chunks; 2],
    /// Whether some moves are one move apart (`set::Move::group`).
    pub(super) has_groups: bool,
    /// Of each side, whether some of its moves lead to an entry in common on
    /// the other one (`Side::entries`).
    pub(super) has_common_entries: [bool; 2],
    /// The moves of the longest jobs of a search for one solution and for all.
    max_job_lens: [usize; 2],
    max_bound: u8,
    /// The number of `GeneratorSet::grips`.
    pub(super) n_grips: GripIndex,
    notation: Sequences,
    watch: Option<Watch<'a>>,
}

impl<'a> Search<'a> {
    /// The search with the generators of `table`.
    #[must_use]
    pub fn new(table: &'a Table) -> Search<'a> {
        let set = table.set();
        let sides = table.sides();
        let any_repeat = set.metric() == Metric::Htm;
        let generators: Vec<usize> = set.moves().iter().map(|mv| mv.generator).collect();
        let groups: Vec<MoveIndex> = set.moves().iter().map(|mv| mv.group).collect();
        let largest = groups.chunk_by(|a, b| a == b).map(<[_]>::len).max();
        // (Fewer at once of large groups: the first ones often rule the others
        // out.)
        let most = if largest.unwrap_or(0) > CHUNK {
            CHUNK / 4
        } else {
            CHUNK
        };
        let all_paths = [0, 1]
            .map(|side| Order::of_all_paths(&sides[side].moved, any_repeat.then_some(&generators)));
        let chunks = |orders: [&Order; 2]| {
            [0, 1].map(|side| Chunks::new(orders[side], &groups, &sides[side], most))
        };
        Search {
            has_inverses: set.has_inverses(),
            chunks: chunks([&sides[0].order, &sides[1].order]),
            chunks_of_all_paths: chunks([&all_paths[0], &all_paths[1]]),
            has_groups: largest.unwrap_or(0) > 1,
            has_common_entries: [0, 1].map(|side| sides[side].has_common_entries()),
            max_job_lens: [&sides[0].order, &all_paths[0]].map(max_job_len),
            all_paths,
            max_bound: table.max_value(),
            n_grips: GripIndex::try_from(set.grips().len()).unwrap_or(GripIndex::MAX),
            notation: Sequences::new(set),
            table,
            sides,
            watch: None,
        }
    }

    /// The same search with `watch` on `solve`, which does not report the cubes
    /// in progress if it is stopped. (`solve_all` has its options for this.)
    #[must_use]
    pub fn watched(mut self, watch: Watch<'a>) -> Search<'a> {
        self.watch = Some(watch);
        self
    }

    /// Which moves may follow on `side`, if one path to each position will do
    /// (`once`) or all are needed.
    #[inline(always)]
    pub(super) fn order(&self, side: usize, once: bool) -> &Order {
        if once {
            &self.sides[side].order
        } else {
            &self.all_paths[side]
        }
    }

    /// The chunks of `order`.
    #[inline(always)]
    pub(super) fn chunks(&self, side: usize, once: bool) -> &Chunks {
        if once {
            &self.chunks[side]
        } else {
            &self.chunks_of_all_paths[side]
        }
    }

    /// The moves of the longest jobs (`once`: of `order`).
    pub(super) fn max_job_len(&self, once: bool) -> usize {
        self.max_job_lens[usize::from(!once)]
    }

    /// A cube and its inverse, after a move on `side` (of number `at`, by
    /// `Moves::at`).
    #[inline(always)]
    pub(super) fn turn(&self, cubes: [Cube; 2], side: usize, at: usize) -> [Cube; 2] {
        let Side { moved, other, .. } = &self.sides[side];
        let turned = cubes[side].compose(moved.cubes[at]);
        let opposite = other[at].compose(cubes[1 - side]);
        if side == 0 {
            [turned, opposite]
        } else {
            [opposite, turned]
        }
    }

    /// What a child of a node with `remaining` moves left adds to its job's
    /// statistic: twice as much for each move further down the search.
    #[inline(always)]
    pub(super) fn weight(&self, remaining: u8) -> u64 {
        1 << self.max_bound.saturating_sub(remaining).min(24)
    }

    /// Solve `cubes(i)` for i = 0, 1, ... until it returns None, with
    /// `threads` threads of `lanes` lanes and at most `max_active` cubes at a
    /// time. `done` is told of each cube: its index, a shortest solution (None
    /// if there is none of up to `MAX_LENGTH` moves), the work done and the seconds
    /// from its start.
    ///
    /// # Errors
    /// If a thread panicked.
    pub fn solve(
        &self,
        cubes: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
        threads: usize,
        lanes: usize,
        max_active: usize,
        done: &(dyn Fn(usize, Option<Vec<MoveIndex>>, Stats, f64) + Sync),
    ) -> Result<(), WorkerPanicked> {
        let never = AtomicBool::new(false);
        let watch = self.watch.unwrap_or(Watch {
            stop: &never,
            progress: None,
        });
        self.run(cubes, threads, lanes, max_active, watch, |run| {
            run(Output::One(&mut |i, solution, stats, seconds| {
                done(i, solution, stats, seconds);
            }));
        })
    }

    /// `solve` for every solution of each cube within the limits of `options`:
    /// all sequences of moves that come to no position twice (in HTM without
    /// repeats of one generator in a row). Once `Options::cancel` is set, the
    /// cubes in progress are reported so, and no others are started.
    ///
    /// # Errors
    /// If a thread panicked.
    pub fn solve_all(
        &self,
        cubes: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
        threads: usize,
        lanes: usize,
        max_active: usize,
        options: &Options,
        done: &(dyn Fn(usize, Solutions<MoveIndex>, Stats, f64) + Sync),
    ) -> Result<(), WorkerPanicked> {
        let never = AtomicBool::new(false);
        let watch = Watch {
            stop: options.cancel.unwrap_or(&never),
            progress: options.progress,
        };
        self.run(cubes, threads, lanes, max_active, watch, |run| {
            run(Output::All(options, done));
        })
    }

    fn run(
        &self,
        cubes: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
        threads: usize,
        lanes: usize,
        max_active: usize,
        watch: Watch<'_>,
        with_output: impl Fn(&dyn Fn(Output<MoveIndex>)) + Sync,
    ) -> Result<(), WorkerPanicked> {
        match (self.n_grips > 1, self.table.is_plain()) {
            (true, _) => self.run_on::<Lane<true, false>>(
                cubes,
                threads,
                lanes,
                max_active,
                watch,
                with_output,
            ),
            (false, false) => self.run_on::<Lane<false, false>>(
                cubes,
                threads,
                lanes,
                max_active,
                watch,
                with_output,
            ),
            (false, true) => self.run_on::<Lane<false, true>>(
                cubes,
                threads,
                lanes,
                max_active,
                watch,
                with_output,
            ),
        }
    }

    fn run_on<L>(
        &self,
        cubes: &(dyn Fn(usize) -> Option<CubieCube> + Sync),
        threads: usize,
        lanes: usize,
        max_active: usize,
        watch: Watch<'_>,
        with_output: impl Fn(&dyn Fn(Output<MoveIndex>)) + Sync,
    ) -> Result<(), WorkerPanicked>
    where
        L: for<'r> pool::Lane<Rules<'r> = Search<'r>, Notation = Sequences, Move = MoveIndex>,
    {
        let shared = Shared::<L>::new(max_active, threads);
        let next = AtomicUsize::new(0);
        let source = Source {
            cubes,
            next: &next,
            progress: watch.progress,
        };
        on_threads(threads, |_| {
            with_output(&|output| {
                shared.run(self, source, lanes, watch.stop, output);
            });
        })?;
        Ok(())
    }
}

/// The length of the longest jobs: those of an iteration are at most
/// `MAX_JOBS`.
fn max_job_len(order: &Order) -> usize {
    let mut states = vec![START];
    (0..MAX_JOB_LEN)
        .take_while(|_| {
            let follow = states.iter().flat_map(|&state| order.after(state));
            states = follow.map(|&(_, state)| state).take(MAX_JOBS + 1).collect();
            states.len() <= MAX_JOBS
        })
        .count()
}

impl Rules for Search<'_> {
    type Notation = Sequences;

    fn notation(&self) -> Sequences {
        self.notation.clone()
    }

    fn has_solution(&self, cube: Cube) -> bool {
        self.table.set().solvable().contains(&cube.to_cubie())
    }

    fn bounds(&self, sides: [Cube; 2]) -> [u8; 2] {
        // (The solution can end in any grip.)
        let last = (0..self.n_grips).map(|grip| self.table.bound(sides[1], 1, grip));
        [self.table.bound(sides[0], 0, 0), last.min().unwrap_or(0)]
    }

    fn max_bound(&self) -> u8 {
        self.max_bound
    }

    fn first_target(&self, cube: Cube, bounds: [u8; 2]) -> u8 {
        let least = bounds[0].max(bounds[1]).max(1);
        let is_other_parity = u32::from(least) % 2 != cube.to_cubie().corner_parity();
        least + u8::from(self.table.set().has_parity() && is_other_parity)
    }

    fn target_step(&self) -> u8 {
        1 + u8::from(self.table.set().has_parity())
    }

    fn max_target(&self) -> u8 {
        MAX_LENGTH
    }

    fn sym_filter(&self, _: [Cube; 2]) -> SymFilter {
        SymFilter::NONE
    }
}

/// Sequences of the moves of a set, as solutions.
#[derive(Clone)]
pub struct Sequences {
    /// What each move does, and in HTM its generator.
    moves: Arc<[(Effect, Option<usize>)]>,
}

impl Sequences {
    pub(super) fn new(set: &GeneratorSet) -> Sequences {
        let any_repeat = set.metric() == Metric::Htm;
        let moves = set.moves().iter();
        Sequences {
            moves: moves
                .map(|mv| (set.effect(mv), any_repeat.then_some(mv.generator)))
                .collect(),
        }
    }
}

impl Notation for Sequences {
    type Move = MoveIndex;

    fn max_length(&self) -> u8 {
        MAX_LENGTH
    }

    fn length(&self, moves: &[MoveIndex]) -> usize {
        moves.len()
    }

    /// (`Search::solve_all` says which ones are solutions.)
    fn canonical(&self, raw: &[MoveIndex]) -> Option<Vec<MoveIndex>> {
        // (What the moves from each position on do is that position undone, as
        // it is held.)
        let mut rest = Effect::NONE;
        let mut positions = vec![rest.cube];
        let mut next = None;
        for &mv in raw.iter().rev() {
            let (effect, generator) = self.moves.get(usize::from(mv))?;
            rest = effect.then(&rest);
            if generator.is_some() && *generator == next || positions.contains(&rest.cube) {
                return None;
            }
            positions.push(rest.cube);
            next = *generator;
        }
        Some(raw.to_vec())
    }

    fn images(&self, _: &SymFilter, _: &[MoveIndex]) -> Vec<Vec<MoveIndex>> {
        Vec::new()
    }

    fn write(&self, moves: &[MoveIndex]) -> Vec<MoveIndex> {
        moves.to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::Rng;
    use crate::generators::word::Word;
    use crate::progress::Progress;
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    /// Solve `cubes`, `max_active` at a time.
    fn solve(
        search: &Search,
        cubes: &[CubieCube],
        threads: usize,
        max_active: usize,
    ) -> Vec<Option<Vec<MoveIndex>>> {
        let found = Mutex::new(vec![None; cubes.len()]);
        let get = |i: usize| cubes.get(i).copied();
        let done = |i: usize, solution, _: Stats, _: f64| {
            let before = found.lock().unwrap()[i].replace(solution);
            assert_eq!(before, None);
        };
        search.solve(&get, threads, 8, max_active, &done).unwrap();
        let found = found.into_inner().unwrap();
        found.into_iter().map(Option::unwrap).collect()
    }

    /// The positions up to `length` moves from solved, with their distances.
    fn positions(set: &GeneratorSet, length: usize) -> Vec<(CubieCube, usize)> {
        let undo = set.moves().iter().map(|mv| set.effect(mv).inverse());
        let undo: Vec<_> = undo.collect();
        let mut known = HashSet::from([CubieCube::SOLVED]);
        let mut distances = vec![(CubieCube::SOLVED, 0)];
        let mut next = 0;
        while let Some(&(cube, distance)) = distances.get(next) {
            next += 1;
            if distance < length {
                let cubes = undo.iter().map(|mv| mv.on(&cube));
                distances.extend(
                    cubes
                        .filter(|cube| known.insert(*cube))
                        .map(|cube| (cube, distance + 1)),
                );
            }
        }
        distances
    }

    /// More moves than a chunk has children, also as written (CW).
    const MANY: &str =
        "U, D, R, L, F, B, U R, R F, F D, D L, L B, B U, U2 F, D2 B, R2 U, L2 D, F2 R, B2 L";

    /// Solutions of the length that a plain search gives, with weak tables, so
    /// that the search itself has to find them.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn solutions_are_shortest() {
        /// Of the cubes that are farthest, and of the others.
        const SAMPLE: usize = 120;
        for (text, metric, base, length) in [
            ("U L, F R B", Metric::Qtm, 1, 11),
            ("U L, F R B", Metric::Cw, 2, 16),
            ("U L, F R B", Metric::Htm, 0, 2),
            ("U, R", Metric::Qtm, 2, 11),
            ("U, R", Metric::Htm, 1, 8),
            ("U, D2, R L", Metric::Cw, 2, 12),
            ("U, D, R2, L2, F2, B2", Metric::Htm, 1, 5),
            ("R U R' U', F, D2", Metric::Htm, 1, 5),
            ("U, D, R, L, F, B", Metric::Qtm, 1, 5),
            (MANY, Metric::Qtm, 1, 4),
            (MANY, Metric::Cw, 1, 4),
            ("R, U, M", Metric::Qtm, 1, 8),
            ("R, U, M", Metric::Cw, 1, 11),
            ("R, U, r", Metric::Htm, 1, 6),
            ("r, u", Metric::Qtm, 1, 9),
            ("R, r2 U', M2", Metric::Htm, 1, 5),
            ("U, D, R, L, F, B, M, E, S", Metric::Htm, 1, 4),
            ("U, D, R, L, F, B, M, E", Metric::Qtm, 1, 4),
        ] {
            let set = GeneratorSet::parse(text, metric).unwrap();
            let table = Table::generate(&set, 0, base, 4, |_| {}).unwrap();
            let search = Search::new(&table);
            let distances = positions(&set, length);
            let near = distances.partition_point(|(_, distance)| *distance < length);
            let (near, far) = distances.split_at(near);
            let sample: Vec<_> = [near, far]
                .into_iter()
                .flat_map(|cubes| cubes.iter().step_by(cubes.len().div_ceil(SAMPLE)))
                .collect();
            let cubes: Vec<_> = sample.iter().map(|(cube, _)| *cube).collect();
            for (threads, max_active) in [(1, usize::MAX), (4, 1)] {
                let solutions = solve(&search, &cubes, threads, max_active);
                for ((cube, distance), solution) in sample.iter().zip(solutions) {
                    let solution = solution.unwrap();
                    let end = cube.apply_moves(&set.face_turns(&solution));
                    assert_eq!(end, Some(CubieCube::SOLVED));
                    let written = Word::parse(&set.write(&solution)).unwrap().effect;
                    assert_eq!(written.on(cube), CubieCube::SOLVED);
                    assert_eq!(solution.len(), *distance, "{text} {metric:?}");
                }
            }
        }
    }

    /// Every solution up to a length, against all sequences of moves.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn all_solutions_are_found() {
        for (text, metric, base, length) in [
            ("U L, F R B", Metric::Qtm, 1, 8),
            ("U L, F R B", Metric::Cw, 1, 10),
            ("U, D, R2", Metric::Qtm, 2, 6),
            ("U, D, R2", Metric::Htm, 1, 5),
            ("R U R' U', F, D2", Metric::Htm, 1, 4),
            (MANY, Metric::Qtm, 1, 3),
            (MANY, Metric::Cw, 1, 3),
            ("R, U, M", Metric::Qtm, 1, 6),
            ("R, U, M", Metric::Cw, 1, 8),
            ("R, U, r", Metric::Htm, 1, 4),
            ("r, u", Metric::Qtm, 1, 6),
            ("U, D, R, L, F, B, M, E, S", Metric::Htm, 1, 3),
        ] {
            let set = GeneratorSet::parse(text, metric).unwrap();
            let table = Table::generate(&set, 0, base, 4, |_| {}).unwrap();
            let search = Search::new(&table);
            // (Sequences by the cube that they solve.)
            let mut all: HashMap<CubieCube, Vec<Vec<MoveIndex>>> = HashMap::new();
            let mut last = vec![(Vec::new(), CubieCube::SOLVED)];
            for _ in 0..length {
                let mut next = Vec::new();
                for (path, _) in &last {
                    for mv in 0..set.moves().len() {
                        let mut path = path.clone();
                        path.push(MoveIndex::try_from(mv).unwrap());
                        let Some(path) = search.notation.canonical(&path) else {
                            continue;
                        };
                        let effects = path.iter().map(|mv| search.notation.moves[*mv as usize].0);
                        let effect = effects.fold(Effect::NONE, |done, mv| done.then(&mv));
                        let cube = effect.cube.inverse();
                        all.entry(cube).or_default().push(path.clone());
                        next.push((path, cube));
                    }
                }
                last = next;
            }
            let mut cubes: Vec<_> = all.keys().copied().collect();
            cubes.sort_unstable_by_key(|cube| (all[cube].len(), all[cube][0].clone()));
            let cubes: Vec<_> = cubes
                .iter()
                .rev()
                .step_by(cubes.len().div_ceil(40))
                .copied()
                .collect();
            let get = |i: usize| cubes.get(i).copied();
            let options = Options::max_length(u8::try_from(length).unwrap());
            let count = AtomicUsize::new(0);
            let done = |i: usize, list: Solutions<MoveIndex>, _: Stats, _: f64| {
                let mut expected = all[&cubes[i]].clone();
                expected.sort_unstable_by_key(|path| (path.len(), path.clone()));
                assert_eq!(list.solutions, expected, "{text} {metric:?}");
                assert_eq!(list.optimal.map(usize::from), Some(expected[0].len()));
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            };
            search.solve_all(&get, 3, 4, 2, &options, &done).unwrap();
            assert_eq!(count.into_inner(), cubes.len());
        }
    }

    /// Lists end at the cancel flag, and hold no solution above the limit of a
    /// cube whose bounds are above it.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn lists_stop_at_cancel_and_at_their_limit() {
        let set = GeneratorSet::parse("U L, F R B", Metric::Qtm).unwrap();
        let table = Table::generate(&set, 0, 4, 4, |_| {}).unwrap();
        let search = Search::new(&table);
        let list = |cube: CubieCube, options: &Options| {
            let found = Mutex::new(Vec::new());
            let get = |i: usize| (i == 0).then_some(cube);
            let done = |_, list: Solutions<MoveIndex>, _: Stats, _| {
                found.lock().unwrap().push(list);
            };
            search.solve_all(&get, 4, 8, 1, options, &done).unwrap();
            let mut found = found.into_inner().unwrap();
            assert_eq!(found.len(), 1);
            found.remove(0)
        };
        let near = (0..5).fold(CubieCube::SOLVED, |cube, _| set.moves()[0].effect.on(&cube));
        let short = list(near, &Options::max_length(1));
        assert!(short.solutions.is_empty() && short.optimal.is_none() && short.stopped.is_none());
        assert_eq!(list(near, &Options::max_length(5)).optimal, Some(5));
        let cancel = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(100));
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            let far = CubieCube::random(&mut Rng(1));
            let options = Options::all_optimal().with_cancel(&cancel);
            let stopped = list(far, &options).stopped;
            assert_eq!(stopped, Some(crate::solutions::Stopped::Cancelled));
        });
    }

    /// A search is followed from another thread, and stopped without a report.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn a_watched_search_is_stopped() {
        let set = GeneratorSet::parse("U L, F R B", Metric::Qtm).unwrap();
        let table = Table::generate(&set, 0, 4, 4, |_| {}).unwrap();
        let (stop, progress) = (AtomicBool::new(false), Progress::new());
        let search = Search::new(&table).watched(Watch {
            stop: &stop,
            progress: Some(&progress),
        });
        let get = |i: usize| (i == 0).then(|| CubieCube::random(&mut Rng(1)));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while progress.read().depths.len() < 3 {
                    std::thread::yield_now();
                }
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            let done = |_, _, _: Stats, _| panic!("reported");
            search.solve(&get, 4, 8, 1, &done).unwrap();
        });
        let view = progress.read();
        let steps = view.depths.windows(2);
        assert!(steps
            .map(|two| two[1].target - two[0].target)
            .all(|n| n == 1));
        assert!(view.nodes > 0 && view.share <= 1.0);
    }

    /// The jobs of an iteration stay within the limit, also of lists.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn jobs_are_limited() {
        let set = GeneratorSet::parse("U, D, R2, U2, D2", Metric::Qtm).unwrap();
        let table = Table::generate(&set, 0, 1, 2, |_| {}).unwrap();
        let search = Search::new(&table);
        for once in [true, false] {
            let order = search.order(0, once);
            let mut states = vec![START];
            for _ in 0..search.max_job_len(once) {
                let follow = states.iter().flat_map(|&state| order.after(state));
                states = follow.map(|&(_, state)| state).collect();
            }
            assert!(states.len() <= MAX_JOBS, "{once} {}", states.len());
        }
        assert!(search.max_job_len(false) < search.max_job_len(true));
    }

    /// Cubes that the generators do not solve are told apart before any
    /// search, and the solved cube needs none.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn cubes_without_a_search() {
        let set = GeneratorSet::parse("U, R", Metric::Qtm).unwrap();
        let table = Table::generate(&set, 0, 1, 2, |_| {}).unwrap();
        let search = Search::new(&table);
        let cubes = [
            CubieCube::random(&mut Rng(1)),
            CubieCube::SOLVED,
            set.moves()[0].effect.cube.inverse(),
        ];
        let solutions = solve(&search, &cubes, 2, 2);
        assert_eq!(solutions, [None, Some(vec![]), Some(vec![0])]);
        let options = Options::all_optimal();
        let done = |i: usize, list: Solutions<MoveIndex>, _: Stats, _: f64| {
            let expected: [&[Vec<MoveIndex>]; 3] = [&[], &[vec![]], &[vec![0]]];
            assert_eq!(list.solutions, expected[i]);
        };
        let get = |i: usize| cubes.get(i).copied();
        search.solve_all(&get, 1, 1, 1, &options, &done).unwrap();
    }
}
