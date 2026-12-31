//! The threads of the ATM and CW searches and of that with generators (`atm`,
//! `cw`, `generators`): a set of cubes, whose jobs all threads share. The
//! searches differ in their lanes (`Lane`) and what those search with
//! (`Rules`).
//!
//! A cube's search is a sequence of iterations, one per target length. An
//! `Iteration` is a list of jobs (prefixes of the solution), claimed in
//! chunks by one atomic counter, best first by what the last iteration's
//! searches got close to (`Lane::stat`). The thread that finishes its last
//! job builds the next one. So a solution found is optimal, and ends the
//! cube at once.
//!
//! A lane whose job ends takes another one of the cube its thread is on,
//! else of a new cube (at most `max_active` are searched at once), else of
//! any other cube. If there is none, it gets part of the search of another
//! lane (`Lane::split`), of its own thread or, when all lanes of a thread
//! are idle, of a thread that is still busy.
//!
//! Longer jobs of an iteration are made from the shorter ones of the last by
//! listing their moves alone: a lane looks a job's root up when it starts
//! it, so that this work is spread over the threads as well.

use crate::cubie::CubieCube;
use crate::metric::Metric;
use crate::progress::Progress;
use crate::simd::Cube;
use crate::solutions::{Collector, Notation, Options, Solutions, Stopped};
use crate::solver::{Solver, Stats};
use crate::symstart::SymFilter;
use crossbeam_utils::CachePadded;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// Room for the moves of a job of face turns.
pub(crate) const MAX_JOB_LEN: usize = 6;

/// The moves of the job that a lane is on, as the lane writes them: `A` is an
/// array with room for them.
#[derive(Clone, Copy, Default)]
pub(crate) struct Prefix<A = [u8; MAX_JOB_LEN]> {
    moves: A,
    len: u8,
}

impl<A: Default> Prefix<A> {
    pub(crate) fn new<M>(moves: impl Iterator<Item = M>) -> Prefix<A>
    where
        A: AsMut<[M]>,
    {
        let mut prefix: Prefix<A> = Prefix::default();
        for (to, mv) in prefix.moves.as_mut().iter_mut().zip(moves) {
            *to = mv;
            prefix.len += 1;
        }
        prefix
    }

    pub(crate) fn len(&self) -> u8 {
        self.len
    }

    pub(crate) fn moves<M>(&self) -> &[M]
    where
        A: AsRef<[M]>,
    {
        &self.moves.as_ref()[..usize::from(self.len)]
    }

    /// The moves made on each side: these on the first one, then `more`, each
    /// with its side.
    pub(crate) fn then<M: Clone>(&self, more: impl Iterator<Item = (usize, M)>) -> [Vec<M>; 2]
    where
        A: AsRef<[M]>,
    {
        let mut sides = [self.moves().to_vec(), Vec::new()];
        for (side, mv) in more {
            sides[side].push(mv);
        }
        sides
    }
}

/// What the searches of a pool are made with.
pub(crate) trait Rules: Sync {
    type Notation: Notation;

    fn notation(&self) -> Self::Notation;

    /// Whether `cube` can be solved at all.
    fn has_solution(&self, cube: Cube) -> bool;

    /// Lower bounds on the lengths of the solutions of a search's two sides.
    fn bounds(&self, sides: [Cube; 2]) -> [u8; 2];

    /// The largest bound there is.
    fn max_bound(&self) -> u8;

    /// The first length to try for `cube`, given its bounds, the step from
    /// each to the next, and the last one.
    fn first_target(&self, cube: Cube, bounds: [u8; 2]) -> u8;
    fn target_step(&self) -> u8;
    fn max_target(&self) -> u8;

    /// Which jobs of a cube, given its two sides, are searched.
    fn sym_filter(&self, sides: [Cube; 2]) -> SymFilter;
}

impl Rules for Solver<'_> {
    type Notation = Metric;

    fn notation(&self) -> Metric {
        self.metric()
    }

    fn has_solution(&self, _: Cube) -> bool {
        true
    }

    fn bounds(&self, sides: [Cube; 2]) -> [u8; 2] {
        sides.map(|cube| self.lower_bound(cube))
    }

    fn max_bound(&self) -> u8 {
        self.max_value
    }

    fn first_target(&self, cube: Cube, bounds: [u8; 2]) -> u8 {
        self.first_target(cube, bounds[0], bounds[1])
    }

    fn target_step(&self) -> u8 {
        self.target_step()
    }

    fn max_target(&self) -> u8 {
        self.max_target()
    }

    fn sym_filter(&self, sides: [Cube; 2]) -> SymFilter {
        self.sym_filter(sides[0], sides[1])
    }
}

/// What a lane's search of a job has come to.
pub(crate) struct Outcome<M> {
    /// The bounds of the job's root, once looked up.
    pub(crate) root_bounds: Option<[u8; 2]>,
    /// The job's statistic: larger, the closer to solved its nodes got.
    pub(crate) stat: u64,
    pub(crate) stats: Stats,
    /// See `Visit::Found`.
    pub(crate) solution: Vec<M>,
    /// `CubeSearch::once` of the cube.
    pub(crate) once: bool,
}

impl<M> Default for Outcome<M> {
    fn default() -> Self {
        Outcome {
            root_bounds: None,
            stat: 0,
            stats: Stats::default(),
            solution: Vec::new(),
            once: false,
        }
    }
}

/// What a visit to a lane came to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Visit {
    /// Lookups are pending.
    Pending,
    /// `Outcome::solution` is a solution of the target's length. (Visiting
    /// the lane again goes on with the search.)
    Found,
    /// The job is done.
    Done,
}

/// One lane of an interleaved search: the depth-first search of a job, a
/// visit at a time.
pub(crate) trait Lane: Sized {
    type Rules<'a>: Rules<Notation = Self::Notation>;
    type Notation: Notation<Move = Self::Move>;
    /// A move of a job or of a solution.
    type Move: Copy + Default + Ord + Send + Sync;
    /// Room for the moves of a job: an array of them.
    type Job: Copy + Default + AsRef<[Self::Move]> + AsMut<[Self::Move]> + Send + Sync;
    /// A part of a lane's search for another lane.
    type Piece: Send;
    /// Lanes visited one after the other, whose lookups are made together
    /// after that (`make_lookups`) and read together before the next visits
    /// (`read_lookups`).
    const GROUP: usize;
    /// The lookups of a group. (`()`: lanes that make their own.)
    type Batch: Default;

    fn new() -> Self;

    /// Moves of the longest jobs (at most those that a `Job` has room for), if
    /// every path is needed or only one to each position (`once`).
    fn max_job_len(rules: &Self::Rules<'_>, once: bool) -> usize;

    /// The two sides of the search of `cube`, which are equally far from
    /// solved.
    fn sides(cube: Cube) -> [Cube; 2];

    /// The second side of a cube's search, `cube`, after `job` on the first.
    fn turn_other(rules: &Self::Rules<'_>, cube: Cube, job: &[Self::Move]) -> Cube;

    /// Call `with` with each move that may follow those of `job`, in order, if
    /// every path is needed or only one to each position (`once`).
    fn moves_after(
        rules: &Self::Rules<'_>,
        job: &[Self::Move],
        once: bool,
        with: impl FnMut(Self::Move),
    );

    /// What the moves of `job` add to the length of a solution.
    fn cost(job: &[Self::Move]) -> usize {
        job.len()
    }

    /// Whether `filter` keeps `job`.
    fn keep(filter: &SymFilter, job: &[Self::Move]) -> bool;

    /// Start the job `prefix` of the cube `root` (both sides) for solutions
    /// of `target` moves in all. `bounds`: those of the job's root, if known.
    fn start(
        &mut self,
        root: [Cube; 2],
        prefix: &[Self::Move],
        target: u8,
        bounds: Option<[u8; 2]>,
    );

    /// Read the lookups that a group made in its last round.
    fn read_lookups(batch: &mut Self::Batch, rules: &Self::Rules<'_>);

    /// Search on to the next lookups.
    fn visit(&mut self, rules: &Self::Rules<'_>, batch: &mut Self::Batch) -> Visit;

    /// Make the lookups that the lanes of a group asked for.
    fn make_lookups(batch: &mut Self::Batch, rules: &Self::Rules<'_>);

    fn outcome(&mut self) -> &mut Outcome<Self::Move>;

    /// Split off part of the search for another lane, if it is worth it.
    fn split(&mut self) -> Option<Self::Piece>;

    /// Go on with a piece of another lane.
    fn start_piece(&mut self, piece: &Self::Piece);
}

/// Most jobs claimed at once.
const MAX_CHUNK: usize = 64;

/// With this many lanes at work or fewer, a thread splits their searches for
/// its idle ones.
const FEW_LANES: usize = 8;

/// `lock` of a mutex whose data stay valid if a holder panicked.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A prefix of the solution, of `Iteration::job_len` moves.
#[derive(Clone, Copy)]
struct Job<A> {
    moves: A,
    /// Lower bounds of the two sides of its root: from the tables if
    /// `looked_up`, else what its parent's say.
    bounds: [u8; 2],
    looked_up: bool,
}

/// One target length of a cube's search.
struct Iteration<L: Lane> {
    cube: Arc<CubeSearch<L>>,
    target: u8,
    job_len: usize,
    /// Best first. Only the first `feasible` can hold a solution of this
    /// length, and only they are claimed.
    jobs: Vec<Job<L::Job>>,
    feasible: usize,
    /// Per job: its statistic, summed over its pieces, and its root's
    /// bounds once looked up (`pack_bounds`).
    stats: Vec<AtomicU64>,
    bounds: Vec<AtomicU16>,
    /// The next job to claim.
    next: CachePadded<AtomicUsize>,
    /// Jobs and pieces not finished yet.
    left: CachePadded<AtomicUsize>,
}

/// The numbers of the bits of `set`, from the lowest.
pub(crate) fn bits(mut set: u64) -> impl Iterator<Item = u8> {
    std::iter::from_fn(move || {
        let bit = set.checked_ilog2().map(|_| set.trailing_zeros())?;
        set &= set - 1;
        u8::try_from(bit).ok()
    })
}

/// Bounds as looked up, in a word (0: not looked up).
fn pack_bounds(bounds: [u8; 2]) -> u16 {
    u16::from_le_bytes(bounds) + 0x0101
}

fn unpack_bounds(word: u16) -> Option<[u8; 2]> {
    word.checked_sub(0x0101).map(u16::to_le_bytes)
}

impl<L: Lane> Iteration<L> {
    /// Jobs not claimed yet.
    fn unclaimed(&self) -> usize {
        self.feasible.saturating_sub(self.next.load(Relaxed))
    }

    /// Claim jobs for one of `threads` threads.
    fn claim(&self, threads: usize) -> std::ops::Range<usize> {
        let unclaimed = self.unclaimed();
        if unclaimed == 0 {
            return 0..0;
        }
        let chunk = (unclaimed / (4 * threads.max(1))).clamp(1, MAX_CHUNK);
        let first = self.next.fetch_add(chunk, Relaxed);
        first.min(self.feasible)..(first + chunk).min(self.feasible)
    }

    /// Let no more jobs be claimed. Returns the number of those not claimed.
    fn close(&self) -> usize {
        let next = self.next.swap(self.feasible, Relaxed);
        self.feasible.saturating_sub(next)
    }
}

/// A cube in progress.
struct CubeSearch<L: Lane> {
    index: usize,
    started: Instant,
    /// The two sides of its search (`Lane::sides`).
    cubes: [Cube; 2],
    filter: SymFilter,
    /// The search has ended: lanes drop their jobs of it.
    ended: AtomicBool,
    nodes: AtomicU64,
    lookups: AtomicU64,
    /// The solution, and when it was found (seconds from the start).
    solution: Mutex<Option<(Vec<L::Move>, f64)>>,
    /// In a search for all solutions: those found.
    collector: Option<Mutex<Collector<L::Notation>>>,
}

impl<L: Lane> CubeSearch<L> {
    /// Whether one path to each position will do: any solution is as good as
    /// another. (`filter` relies on the images of paths.)
    fn once(&self) -> bool {
        self.collector.is_none() && !self.filter.is_active()
    }
}

/// What the threads share.
pub(crate) struct Shared<L: Lane> {
    threads: usize,
    max_active: usize,
    /// There are no more cubes to start.
    no_fresh: AtomicBool,
    /// Cubes started and not reported.
    active: CachePadded<AtomicUsize>,
    /// The current iteration of each of them, oldest first.
    open: CachePadded<Mutex<Vec<Arc<Iteration<L>>>>>,
    /// Bumped when there may be new jobs or room for a new cube, and when a
    /// cube's search ends.
    published: CachePadded<AtomicU64>,
    ended: CachePadded<AtomicU64>,
    /// Threads waiting for work, and the pieces given to them.
    hungry: CachePadded<AtomicUsize>,
    pieces: CachePadded<Mutex<Vec<Task<L>>>>,
    n_pieces: AtomicUsize,
}

/// A piece of the search of a job.
struct Task<L: Lane> {
    iteration: Arc<Iteration<L>>,
    job: usize,
    piece: L::Piece,
}

/// Where a pool's cubes come from: `cubes(i)` for each `i` that `next`
/// counts up to, until it returns None. `progress` is told how the search
/// goes.
#[derive(Clone, Copy)]
pub(crate) struct Source<'s> {
    pub(crate) cubes: &'s (dyn Fn(usize) -> Option<CubieCube> + Sync),
    pub(crate) next: &'s AtomicUsize,
    pub(crate) progress: Option<&'s Progress>,
}

/// What a pool searches for, and who is told of each cube: its index, what
/// was found, the work done and the seconds from its start.
pub(crate) enum Output<'o, M> {
    /// One optimal solution (`lanes::share::Done`).
    One(&'o mut dyn FnMut(usize, Option<Vec<M>>, Stats, f64)),
    /// Every solution within the options' limits (`lanes::share::AllDone`).
    All(&'o Options<'o>, &'o AllDone<'o, M>),
}

type AllDone<'o, M> = dyn Fn(usize, Solutions<M>, Stats, f64) + Sync + 'o;

/// Event counts of a thread, for `Pool::counters`.
#[derive(Default, Clone, Copy)]
pub(crate) struct Counts {
    pub(crate) rounds: u64,
    pub(crate) visits: u64,
    pub(crate) jobs: u64,
    pub(crate) fresh: u64,
    pub(crate) pieces: u64,
    pub(crate) splits: u64,
    pub(crate) donated: u64,
    pub(crate) builds: u64,
    pub(crate) idle_waits: u64,
}

impl<L: Lane> Shared<L> {
    pub(crate) fn new(max_active: usize, threads: usize) -> Self {
        Shared {
            threads: threads.max(1),
            max_active: max_active.max(1),
            no_fresh: AtomicBool::new(false),
            active: CachePadded::new(AtomicUsize::new(0)),
            open: CachePadded::new(Mutex::new(Vec::new())),
            published: CachePadded::new(AtomicU64::new(0)),
            ended: CachePadded::new(AtomicU64::new(0)),
            hungry: CachePadded::new(AtomicUsize::new(0)),
            pieces: CachePadded::new(Mutex::new(Vec::new())),
            n_pieces: AtomicUsize::new(0),
        }
    }

    /// Work on the cubes of `source` with `lanes` lanes until all are
    /// reported, or `stop` is set. (Then a search for one solution returns
    /// at once; one for all reports every cube in progress as cancelled.)
    pub(crate) fn run(
        &self,
        rules: &L::Rules<'_>,
        source: Source,
        lanes: usize,
        stop: &AtomicBool,
        output: Output<L::Move>,
    ) -> (Stats, Counts) {
        let mut worker = Worker {
            shared: self,
            rules,
            source,
            output,
            lanes: (0..lanes.max(1))
                .map(|_| Slot {
                    task: None,
                    lane: L::new(),
                })
                .collect(),
            batches: (0..lanes.max(1).div_ceil(L::GROUP))
                .map(|_| L::Batch::default())
                .collect(),
            busy: 0,
            current: None,
            claimed: 0..0,
            exhausted: None,
            ended: 0,
            work: Stats::default(),
            counts: Counts::default(),
        };
        worker.run(stop);
        (worker.work, worker.counts)
    }

    /// No cube is in progress, and none is left to start.
    fn finished(&self) -> bool {
        self.no_fresh.load(Acquire) && self.active.load(Acquire) == 0
    }

    /// A cube is no longer in progress.
    fn leave(&self) {
        self.active.fetch_sub(1, AcqRel);
        self.published.fetch_add(1, Release);
    }

    /// Replace `old`'s iteration by the next one of its cube.
    fn publish(&self, old: Option<&Arc<Iteration<L>>>, new: &Arc<Iteration<L>>) {
        let mut open = lock(&self.open);
        match open
            .iter_mut()
            .find(|slot| old.is_some_and(|old| Arc::ptr_eq(slot, old)))
        {
            Some(slot) => *slot = new.clone(),
            None => open.push(new.clone()),
        }
        drop(open);
        self.published.fetch_add(1, Release);
    }

    /// An iteration of some cube with unclaimed jobs, the oldest cube first.
    fn find_open(&self) -> Option<Arc<Iteration<L>>> {
        lock(&self.open)
            .iter()
            .find(|iteration| iteration.unclaimed() > 0)
            .cloned()
    }
}

/// A lane, and the job it is on.
struct Slot<L: Lane> {
    task: Option<(Arc<Iteration<L>>, usize)>,
    lane: L,
}

/// Visit lanes in order, up to the first whose visit does not end with
/// lookups: how many, and how the last one's ended. `idle`: set if a lane has
/// no job.
#[inline(always)]
fn visit_lanes<L: Lane>(
    lanes: &mut [Slot<L>],
    batch: &mut L::Batch,
    rules: &L::Rules<'_>,
    idle: &mut bool,
) -> (usize, Visit) {
    let n = lanes.len();
    for (i, slot) in lanes.iter_mut().enumerate() {
        if slot.task.is_none() {
            *idle = true;
            continue;
        }
        let visit = slot.lane.visit(rules, batch);
        if !matches!(visit, Visit::Pending) {
            return (i + 1, visit);
        }
    }
    (n, Visit::Pending)
}

/// A thread of a pool.
struct Worker<'w, 'a, 'o, L: Lane> {
    shared: &'w Shared<L>,
    rules: &'w L::Rules<'a>,
    source: Source<'w>,
    output: Output<'o, L::Move>,
    lanes: Vec<Slot<L>>,
    /// One per `Lane::GROUP` lanes.
    batches: Vec<L::Batch>,
    /// Lanes on a job.
    busy: usize,
    /// The iteration that this thread is on, and its jobs claimed here and
    /// not started.
    current: Option<Arc<Iteration<L>>>,
    claimed: std::ops::Range<usize>,
    /// `Shared::published` before the last claim that found no job.
    exhausted: Option<u64>,
    /// `Shared::ended` when the lanes were last checked.
    ended: u64,
    work: Stats,
    counts: Counts,
}

impl<L: Lane> Worker<'_, '_, '_, L> {
    fn run(&mut self, stop: &AtomicBool) {
        loop {
            if stop.load(Relaxed) && self.stop() {
                return;
            }
            if self.busy == 0 {
                self.fill();
                if self.busy == 0 && !self.wait(stop) {
                    return;
                }
                continue;
            }
            self.round();
        }
    }

    /// A visit to every lane, and what follows from them.
    fn round(&mut self) {
        self.counts.rounds += 1;
        self.counts.visits += self.busy as u64;
        let ended = self.shared.ended.load(Relaxed);
        if ended != self.ended {
            self.ended = ended;
            self.drop_ended();
        }
        let mut idle = false;
        for group in 0..self.batches.len() {
            L::read_lookups(&mut self.batches[group], self.rules);
            let end = self.lanes.len().min((group + 1) * L::GROUP);
            let mut next = group * L::GROUP;
            while next < end {
                let lanes = &mut self.lanes[next..end];
                let batch = &mut self.batches[group];
                let (visited, last) = visit_lanes(lanes, batch, self.rules, &mut idle);
                next += visited;
                match last {
                    Visit::Pending => {}
                    Visit::Found => self.found(next - 1),
                    Visit::Done => {
                        self.finish(next - 1);
                        self.refill(next - 1);
                    }
                }
            }
            L::make_lookups(&mut self.batches[group], self.rules);
        }
        if idle {
            self.fill();
        }
        // (Read first, without a lock: seldom is a thread waiting.)
        let hungry = self.shared.hungry.load(Relaxed);
        if hungry > 0 && hungry > self.shared.n_pieces.load(Relaxed) {
            self.donate();
        }
    }

    /// Give every idle lane a job, or part of another lane's.
    fn fill(&mut self) {
        for i in 0..self.lanes.len() {
            if self.lanes[i].task.is_none() && !self.refill(i) {
                break;
            }
        }
        if self.busy == 0 || self.busy > FEW_LANES {
            return;
        }
        for i in 0..self.lanes.len() {
            if self.lanes[i].task.is_some() {
                continue;
            }
            let Some(task) = self.split() else { return };
            self.counts.splits += 1;
            self.start_piece(i, task);
        }
    }

    /// Start a job, or a waiting piece, in lane `i`. False if there is none.
    fn refill(&mut self, i: usize) -> bool {
        if self.shared.n_pieces.load(Relaxed) > 0 && self.take_piece(i) {
            return true;
        }
        let Some(job) = self.claim() else {
            return false;
        };
        let Some(iteration) = &self.current else {
            return false;
        };
        let prefix = iteration.jobs[job];
        let lane = &mut self.lanes[i].lane;
        lane.outcome().once = iteration.cube.once();
        lane.start(
            iteration.cube.cubes,
            &prefix.moves.as_ref()[..iteration.job_len],
            iteration.target,
            prefix.looked_up.then_some(prefix.bounds),
        );
        self.lanes[i].task = Some((iteration.clone(), job));
        self.busy += 1;
        self.counts.jobs += 1;
        true
    }

    /// A job of `self.current` for a lane, which is set to another cube's
    /// iteration if it has none left.
    fn claim(&mut self) -> Option<usize> {
        if let Some(job) = self.claimed.next() {
            return Some(job);
        }
        let published = self.shared.published.load(Acquire);
        if self.exhausted == Some(published) {
            return None;
        }
        loop {
            if let Some(current) = &self.current {
                self.claimed = current.claim(self.shared.threads);
                if let Some(progress) = self.source.progress {
                    progress.taken(self.claimed.end);
                }
                if let Some(job) = self.claimed.next() {
                    return Some(job);
                }
            }
            if !self.start_cube() {
                self.current = self.shared.find_open();
                if self.current.is_none() {
                    self.exhausted = Some(published);
                    return None;
                }
            }
        }
    }

    /// Start a new cube, if there is one and room for it, and make it this
    /// thread's. (Solved ones are reported on the way.)
    fn start_cube(&mut self) -> bool {
        let shared = self.shared;
        loop {
            if shared.no_fresh.load(Relaxed) {
                return false;
            }
            let room = |active| (active < shared.max_active).then_some(active + 1);
            if shared.active.try_update(AcqRel, Acquire, room).is_err() {
                return false;
            }
            let index = self.source.next.fetch_add(1, Relaxed);
            let Some(cube) = (self.source.cubes)(index) else {
                shared.no_fresh.store(true, Release);
                shared.leave();
                return false;
            };
            self.counts.fresh += 1;
            let cube = Cube::from_cubie(&cube);
            if cube.is_solved() {
                match &mut self.output {
                    Output::One(done) => done(index, Some(Vec::new()), Stats::default(), 0.0),
                    Output::All(options, done) => {
                        let list = Collector::solved(self.rules.notation(), options);
                        done(index, list, Stats::default(), 0.0);
                    }
                }
                shared.leave();
                continue;
            }
            if !self.rules.has_solution(cube) {
                match &mut self.output {
                    Output::One(done) => done(index, None, Stats::default(), 0.0),
                    Output::All(options, done) => {
                        let none = Collector::new(self.rules.notation(), options, SymFilter::NONE);
                        done(index, none.finish(), Stats::default(), 0.0);
                    }
                }
                shared.leave();
                continue;
            }
            let Some(iteration) = self.first_iteration(index, cube) else {
                shared.leave();
                continue;
            };
            let iteration = Arc::new(iteration);
            self.publish(None, &iteration);
            self.current = Some(iteration);
            return true;
        }
    }

    /// `Shared::publish`, told to `Source::progress`.
    fn publish(&self, old: Option<&Arc<Iteration<L>>>, new: &Arc<Iteration<L>>) {
        if let Some(progress) = self.source.progress {
            progress.depth(new.cube.index, new.target, 1, new.feasible);
        }
        self.shared.publish(old, new);
    }

    /// The first iteration of a new cube; `None` if its list is empty, as its
    /// bounds are above the limit (it is reported here).
    fn first_iteration(&self, index: usize, cube: Cube) -> Option<Iteration<L>> {
        let started = Instant::now();
        let cubes = L::sides(cube);
        let bounds = self.rules.bounds(cubes);
        let target = self.rules.first_target(cube, bounds);
        let mut filter = self.rules.sym_filter(cubes);
        let collector = match &self.output {
            Output::One(_) => None,
            Output::All(options, done) => {
                // (`dedup` would drop solutions: `crate::solutions`.)
                filter = filter.without_dedup();
                let mut collector = Collector::new(self.rules.notation(), options, filter);
                collector.start(target);
                if target > collector.limit() {
                    let seconds = started.elapsed().as_secs_f64();
                    done(index, collector.finish(), Stats::default(), seconds);
                    return None;
                }
                Some(Mutex::new(collector))
            }
        };
        let search = CubeSearch {
            index,
            started,
            cubes,
            filter,
            ended: AtomicBool::new(false),
            nodes: AtomicU64::new(0),
            lookups: AtomicU64::new(2),
            solution: Mutex::new(None),
            collector,
        };
        let root = Job {
            moves: L::Job::default(),
            bounds,
            looked_up: true,
        };
        let search = Arc::new(search);
        Some(iteration(self.rules, search, target, vec![root], 0))
    }

    /// Lane `i` found a solution.
    #[cold]
    fn found(&mut self, i: usize) {
        let slot = &mut self.lanes[i];
        let Some((iteration, _)) = &slot.task else {
            return;
        };
        let cube = &iteration.cube;
        let moves = std::mem::take(&mut slot.lane.outcome().solution);
        let ends = if let Some(collector) = &cube.collector {
            let mut collector = lock(collector);
            let ends = !collector.offer(&moves);
            if let Some(progress) = self.source.progress {
                progress.listed(collector.count());
            }
            ends
        } else {
            let seconds = cube.started.elapsed().as_secs_f64();
            lock(&cube.solution).get_or_insert((moves, seconds));
            true
        };
        if ends {
            let iteration = iteration.clone();
            self.end(&iteration);
        }
    }

    /// End the search of an iteration's cube: its unclaimed jobs are dropped
    /// here, those of the lanes by `drop_ended`.
    fn end(&mut self, iteration: &Arc<Iteration<L>>) {
        iteration.cube.ended.store(true, Release);
        let unclaimed = iteration.close();
        self.shared.ended.fetch_add(1, Release);
        // (Not the last: this thread, or the finder's lane, still has one.)
        self.release(iteration, unclaimed);
    }

    /// Drop the claimed jobs, and those of the lanes, of the cubes whose
    /// search has ended.
    fn drop_ended(&mut self) {
        let current = self.current.clone();
        if let Some(current) = current.filter(|current| current.cube.ended.load(Acquire)) {
            let dropped = std::mem::take(&mut self.claimed).len();
            self.current = None;
            self.release(&current, dropped);
        }
        for i in 0..self.lanes.len() {
            let ended =
                |(iteration, _): &(Arc<Iteration<L>>, usize)| iteration.cube.ended.load(Acquire);
            if self.lanes[i].task.as_ref().is_some_and(ended) {
                self.finish(i);
            }
        }
    }

    /// Lane `i` is done with its job, or drops it.
    fn finish(&mut self, i: usize) {
        let slot = &mut self.lanes[i];
        let Some((iteration, job)) = slot.task.take() else {
            return;
        };
        self.busy -= 1;
        let outcome = slot.lane.outcome();
        iteration.stats[job].fetch_add(outcome.stat, Relaxed);
        if let Some(bounds) = outcome.root_bounds {
            iteration.bounds[job].store(pack_bounds(bounds), Relaxed);
        }
        let stats = std::mem::take(&mut outcome.stats);
        let cube = &iteration.cube;
        cube.nodes.fetch_add(stats.nodes, Relaxed);
        cube.lookups.fetch_add(stats.lookups, Relaxed);
        self.work.nodes += stats.nodes;
        self.work.lookups += stats.lookups;
        if let Some(progress) = self.source.progress {
            progress.work(1, stats.nodes);
        }
        if let (Output::All(options, _), Some(collector)) = (&self.output, &cube.collector) {
            let is_over = |limit| cube.started.elapsed() >= limit;
            if options.time_limit.is_some_and(is_over)
                && !cube.ended.load(Relaxed)
                && lock(collector).stop(Stopped::Time)
            {
                self.end(&iteration);
            }
        }
        self.release(&iteration, 1);
    }

    /// `n` jobs or pieces of `iteration` are finished: with the last one,
    /// build the next iteration or report the cube.
    fn release(&mut self, iteration: &Arc<Iteration<L>>, n: usize) {
        if n == 0 || iteration.left.fetch_sub(n, AcqRel) != n {
            return;
        }
        let cube = &iteration.cube;
        let step = self.rules.target_step();
        let goes_on = !cube.ended.load(Acquire)
            && match &cube.collector {
                Some(collector) => lock(collector).iteration_done(iteration.target, step),
                None => iteration.target < self.rules.max_target(),
            };
        if goes_on {
            self.counts.builds += 1;
            let next = Arc::new(next_iteration(self.rules, iteration));
            self.publish(Some(iteration), &next);
            if next.feasible == 0 {
                // (No job of this length: an empty iteration ends at once.)
                next.left.store(1, Relaxed);
                self.release(&next, 1);
            }
        } else {
            lock(&self.shared.open).retain(|open| !Arc::ptr_eq(open, iteration));
            self.report(cube);
            self.shared.leave();
        }
    }

    fn report(&mut self, cube: &CubeSearch<L>) {
        let stats = Stats {
            nodes: cube.nodes.load(Relaxed),
            lookups: cube.lookups.load(Relaxed),
        };
        let elapsed = cube.started.elapsed().as_secs_f64();
        match &mut self.output {
            Output::One(done) => {
                let (solution, seconds) = match lock(&cube.solution).take() {
                    Some((moves, seconds)) => (Some(moves), seconds),
                    None => (None, elapsed),
                };
                done(cube.index, solution, stats, seconds);
            }
            Output::All(options, done) => {
                let list = match &cube.collector {
                    Some(collector) => std::mem::replace(
                        &mut *lock(collector),
                        Collector::new(self.rules.notation(), options, SymFilter::NONE),
                    ),
                    None => return,
                };
                done(cube.index, list.finish(), stats, elapsed);
            }
        }
    }

    /// Part of the search of one of this thread's lanes.
    fn split(&mut self) -> Option<Task<L>> {
        self.lanes.iter_mut().find_map(|slot| {
            let (iteration, job) = slot.task.as_ref()?;
            let piece = slot.lane.split()?;
            // (The lane's own job is not finished: the iteration goes on.)
            iteration.left.fetch_add(1, Relaxed);
            Some(Task {
                iteration: iteration.clone(),
                job: *job,
                piece,
            })
        })
    }

    fn start_piece(&mut self, i: usize, task: Task<L>) {
        let slot = &mut self.lanes[i];
        slot.lane.outcome().once = task.iteration.cube.once();
        slot.lane.start_piece(&task.piece);
        slot.task = Some((task.iteration, task.job));
        self.busy += 1;
        self.counts.pieces += 1;
    }

    /// Give part of a lane's search to a waiting thread.
    #[cold]
    fn donate(&mut self) {
        if let Some(task) = self.split() {
            self.counts.donated += 1;
            let mut pieces = lock(&self.shared.pieces);
            pieces.push(task);
            self.shared.n_pieces.store(pieces.len(), Release);
        }
    }

    /// Take a piece that a thread gave, in lane `i`.
    fn take_piece(&mut self, i: usize) -> bool {
        let mut pieces = lock(&self.shared.pieces);
        let task = pieces.pop();
        self.shared.n_pieces.store(pieces.len(), Release);
        drop(pieces);
        let Some(task) = task else { return false };
        // (A piece of an ended cube is dropped with the next round.)
        self.ended = self.ended.wrapping_sub(1);
        self.start_piece(i, task);
        true
    }

    /// No lane has work: wait for some. False if there is none to come.
    #[cold]
    fn wait(&mut self, stop: &AtomicBool) -> bool {
        self.counts.idle_waits += 1;
        self.shared.hungry.fetch_add(1, Relaxed);
        let mut spins = 0u32;
        let more = loop {
            let published = self.shared.published.load(Acquire);
            self.fill();
            if self.busy > 0 {
                break true;
            }
            if self.shared.finished() {
                break false;
            }
            if stop.load(Relaxed) {
                std::thread::yield_now();
                break true;
            }
            while self.shared.published.load(Relaxed) == published
                && self.shared.n_pieces.load(Relaxed) == 0
                && !stop.load(Relaxed)
            {
                spins += 1;
                if spins < 256 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            }
        };
        self.shared.hungry.fetch_sub(1, Relaxed);
        more
    }

    /// The stop flag is set. Returns whether to return: in a search for one
    /// solution at once, in one for all when every cube in progress, ended
    /// here, is reported. (Called until then: a cube may be between two
    /// iterations.)
    fn stop(&mut self) -> bool {
        let Output::All(..) = self.output else {
            return true;
        };
        self.shared.no_fresh.store(true, Release);
        let open = lock(&self.shared.open).clone();
        for iteration in open {
            let Some(collector) = &iteration.cube.collector else {
                continue;
            };
            let stopped = lock(collector).stop(Stopped::Cancelled);
            if stopped {
                self.end(&iteration);
            }
        }
        self.shared.finished()
    }
}

/// The iteration of `cube` for `target`, on `jobs` (best first).
fn iteration<L: Lane>(
    rules: &L::Rules<'_>,
    cube: Arc<CubeSearch<L>>,
    target: u8,
    mut jobs: Vec<Job<L::Job>>,
    mut job_len: usize,
) -> Iteration<L> {
    // (One move more for each that the target is above the largest bound.)
    let above = target.saturating_sub(rules.max_bound());
    while job_len < L::max_job_len(rules, cube.once()).min(above.into()) {
        jobs = extend(rules, &cube, &jobs, job_len);
        job_len += 1;
    }
    // (The others stay for the longer targets.)
    let (mut sorted, rest): (Vec<_>, Vec<_>) = jobs.iter().partition(|job| {
        let bound = usize::from(job.bounds[0].max(job.bounds[1]));
        L::cost(&job.moves.as_ref()[..job_len]) + bound <= target.into()
    });
    let feasible = sorted.len();
    sorted.extend(rest);
    Iteration {
        cube,
        target,
        job_len,
        feasible,
        stats: sorted.iter().map(|_| AtomicU64::new(0)).collect(),
        bounds: sorted.iter().map(|_| AtomicU16::new(0)).collect(),
        jobs: sorted,
        next: CachePadded::new(AtomicUsize::new(0)),
        left: CachePadded::new(AtomicUsize::new(feasible)),
    }
}

/// The iteration after `last`, all of whose jobs are finished.
fn next_iteration<L: Lane>(rules: &L::Rules<'_>, last: &Iteration<L>) -> Iteration<L> {
    let ranks: Vec<u8> = (last.stats.iter())
        .map(|stat| rank(stat.load(Relaxed)))
        .collect();
    // (A counting sort, highest rank first, that keeps the order within one.)
    let mut starts = [0usize; 257];
    for &rank in &ranks {
        starts[256 - usize::from(rank)] += 1;
    }
    let mut start = 0;
    for slot in &mut starts {
        start += std::mem::replace(slot, start);
    }
    let mut jobs = last.jobs.clone();
    for ((&rank, bounds), &job) in ranks.iter().zip(&last.bounds).zip(&last.jobs) {
        let slot = &mut starts[256 - usize::from(rank)];
        let sorted = &mut jobs[*slot];
        *slot += 1;
        *sorted = job;
        if let Some(bounds) = unpack_bounds(bounds.load(Relaxed)) {
            (sorted.bounds, sorted.looked_up) = (bounds, true);
        }
    }
    iteration(
        rules,
        last.cube.clone(),
        last.target + rules.target_step(),
        jobs,
        last.job_len,
    )
}

/// The order of a job by its statistic: twice, and three quarters of the way
/// to twice, are different ranks (4 to each power of 2).
fn rank(stat: u64) -> u8 {
    let exponent = stat.checked_ilog2().unwrap_or(0);
    let fraction = stat.unbounded_shl(63 - exponent) >> 61 & 3;
    u8::try_from(4 * u64::from(exponent) + fraction).unwrap_or(u8::MAX)
}

/// `jobs`, of `len` moves each, by one more move, in the same order.
fn extend<L: Lane>(
    rules: &L::Rules<'_>,
    cube: &CubeSearch<L>,
    jobs: &[Job<L::Job>],
    len: usize,
) -> Vec<Job<L::Job>> {
    let mut n_moves = 0;
    L::moves_after(rules, &[], false, |_| n_moves += 1);
    let mut longer = Vec::with_capacity(jobs.len() * n_moves);
    for job in jobs {
        L::moves_after(rules, &job.moves.as_ref()[..len], cube.once(), |mv| {
            let cost = u8::try_from(L::cost(&[mv])).unwrap_or(u8::MAX);
            let mut child = Job {
                bounds: job.bounds.map(|bound| bound.saturating_sub(cost)),
                looked_up: false,
                ..*job
            };
            child.moves.as_mut()[len] = mv;
            if L::keep(&cube.filter, &child.moves.as_ref()[..=len]) {
                longer.push(child);
            }
        });
    }
    // (By the second sides: the classes are those of the cubes.)
    cube.filter.dedup(
        &mut longer,
        |job| &job.moves.as_ref()[..=len],
        |job| L::turn_other(rules, cube.cubes[1], &job.moves.as_ref()[..=len]),
    );
    longer
}
