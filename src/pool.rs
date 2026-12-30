//! The threads of the ATM and CW searches (`atm`, `cw`): a set of cubes,
//! whose jobs all threads share. The searches differ in their lanes (`Lane`).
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
//! An iteration first searches the leads that the last one left: nodes deep in
//! its jobs whose bounds let it go on there, best first. They are few, and
//! hold many of the solutions. Beside its first jobs it looks for leads on the
//! cube's second side, and searches them at once: its scouts are the last
//! iteration's jobs from there, with one move more below a lead. The jobs cover
//! the whole iteration, leads included, so leads and scouts can be dropped at
//! any time: they get a small share of its nodes (`LEAD_SHARE`). On cubes with
//! weak bounds nearly all nodes are below leads, and there it has neither
//! (`FEW_BELOW`). (Nor in a search for all solutions.)
//!
//! Longer jobs of an iteration are made from the shorter ones of the last by
//! listing their moves alone: a lane looks a job's root up when it starts
//! it, so that this work is spread over the threads as well.

use crate::cubie::CubieCube;
use crate::lanes::share::AllDone;
use crate::simd::Cube;
use crate::solutions::{Collector, Options, Stopped};
use crate::solver::{Solver, Stats};
use crate::symstart::SymFilter;
use crossbeam_utils::CachePadded;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// Room for the moves of a job.
pub(crate) const MAX_JOB_LEN: usize = 6;

/// Room for the moves of a lead.
pub(crate) const MAX_PATH: usize = 8;

/// Moves from the root of a cube's search.
#[derive(Clone, Copy, Default)]
pub(crate) struct Path {
    moves: [u8; MAX_PATH],
    len: u8,
    /// The moves made on the second side (a bit each).
    second: u8,
}

impl Path {
    /// The path of a job: `moves` on the first side.
    pub(crate) fn of_job(moves: &[u8]) -> Path {
        let mut path = Path::default();
        for &mv in moves {
            path = path.then(0, mv).unwrap_or(path);
        }
        path
    }

    /// The path followed by move `mv` on `side`, if there is room.
    pub(crate) fn then(mut self, side: usize, mv: u8) -> Option<Path> {
        *self.moves.get_mut(usize::from(self.len))? = mv;
        self.second |= u8::from(side != 0) << self.len;
        self.len += 1;
        Some(self)
    }

    pub(crate) fn len(&self) -> u8 {
        self.len
    }

    /// The side of the last move.
    pub(crate) fn last_side(&self) -> usize {
        self.moves().last().map_or(0, |(side, _)| side)
    }

    /// The moves in order, each with its side.
    pub(crate) fn moves(&self) -> impl Iterator<Item = (usize, u8)> + '_ {
        let moves = self.moves.iter().take(self.len.into()).enumerate();
        moves.map(|(i, &mv)| (usize::from(self.second >> i & 1), mv))
    }
}

/// A node that a lane searched below without finding a solution.
#[derive(Clone, Copy)]
pub(crate) struct Lead {
    pub(crate) path: Path,
    /// The bound of the side that its last move did not turn.
    pub(crate) bound: u8,
    /// `rank` of the statistic of its search.
    pub(crate) rank: u8,
}

/// What a lane's search of a job has come to.
#[derive(Default)]
pub(crate) struct Outcome {
    /// The bounds of the job's root, once looked up.
    pub(crate) root_bounds: Option<[u8; 2]>,
    /// The job's statistic: larger, the closer to solved its nodes got.
    pub(crate) stat: u64,
    pub(crate) stats: Stats,
    /// See `Visit::Found`.
    pub(crate) solution: Vec<u8>,
    /// Moves left at the nodes to note as leads (0: at none), and those noted.
    pub(crate) lead_remaining: u8,
    pub(crate) leads: Vec<Lead>,
    /// `CubeSearch::once` of the cube.
    pub(crate) once: bool,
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
    /// Moves of the longest jobs (at most `MAX_JOB_LEN`).
    const JOB_LEN: usize;
    /// A part of a lane's search for another lane.
    type Piece: Send;
    /// Lanes visited one after the other, whose lookups are made together
    /// after that (`make_lookups`) and read together before the next visits
    /// (`read_lookups`).
    const GROUP: usize;
    /// The lookups of a group. (`()`: lanes that make their own.)
    type Batch: Default;

    fn new() -> Self;

    /// The two sides of the search of `cube`, which are equally far from
    /// solved.
    fn sides(cube: Cube) -> [Cube; 2];

    /// The second side after move `mv` on the first.
    fn turn_other(cube: Cube, mv: u8) -> Cube;

    /// The moves (a bit each) that may follow those of `job`, if every path
    /// is needed or only one to each position (`once`).
    fn moves_after(job: &[u8], once: bool) -> u64;

    /// Whether `filter` keeps `job`.
    fn keep(filter: &SymFilter, job: &[u8]) -> bool;

    /// Start the job `prefix` of the cube `root` (both sides) for solutions
    /// of `target` moves in all. `bounds`: those of the job's root, if known.
    fn start(
        &mut self,
        solver: &Solver,
        root: [Cube; 2],
        prefix: &[u8],
        target: u8,
        bounds: Option<[u8; 2]>,
    );

    /// Moves left at the leads that an iteration for `target` notes for the
    /// next one (0: it notes none).
    fn lead_remaining(solver: &Solver, target: u8) -> u8;

    /// Whether the search is below a node noted as a lead, by this lane or
    /// another.
    fn is_below_lead(&self) -> bool;

    /// Start the search of `lead` for solutions of `target` moves in all.
    fn start_lead(&mut self, root: [Cube; 2], lead: &Lead, target: u8);

    /// Start the job `prefix` of the cube `root` as an iteration for `target`
    /// would search it, but with one move more below its leads: a search for
    /// solutions of `target + 1` moves in those alone.
    fn start_scout(&mut self, solver: &Solver, root: [Cube; 2], prefix: &[u8], target: u8);

    /// Read the lookups that a group made in its last round.
    fn read_lookups(batch: &mut Self::Batch, solver: &Solver);

    /// Search on to the next lookups.
    fn visit(&mut self, solver: &Solver, batch: &mut Self::Batch) -> Visit;

    /// Make the lookups that the lanes of a group asked for.
    fn make_lookups(batch: &mut Self::Batch, solver: &Solver);

    fn outcome(&mut self) -> &mut Outcome;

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

/// Lists that a thread sorts its leads into, one for each power of 2 of their
/// statistics, and the most leads in one.
const LEAD_LISTS: usize = 64;
const MAX_NOTED: usize = 1 << 14;

/// Leads and scouts get at most 1 in `LEAD_SHARE` of the nodes that their
/// iteration is expected to search.
const LEAD_SHARE: u64 = 20;
/// There are none if the last iteration had more than 1 in `FEW_BELOW` of its
/// nodes below leads: about 1 in 20 is common, and with weak bounds nearly all.
const FEW_BELOW: u64 = 4;
/// The most that an iteration is expected to grow on the last one: about the
/// moves of a node that turn no axis twice.
const MAX_GROWTH: u64 = 32;
/// Rounds between two checks of what the lanes are at.
const CHECK_ROUNDS: u64 = 256;

/// `lock` of a mutex whose data stay valid if a holder panicked.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A prefix of the solution, of `Iteration::job_len` moves.
#[derive(Clone, Copy)]
struct Job {
    moves: [u8; MAX_JOB_LEN],
    /// Lower bounds of the two sides of its root: from the tables if
    /// `looked_up`, else what its parent's say.
    bounds: [u8; 2],
    looked_up: bool,
}

/// One target length of a cube's search.
struct Iteration {
    cube: Arc<CubeSearch>,
    target: u8,
    job_len: usize,
    /// Best first. Only the first `feasible` can hold a solution of this
    /// length, and only they are claimed.
    jobs: Vec<Job>,
    feasible: usize,
    /// Searched before the jobs, best first.
    /// (A task is a lead, a scout or a job: numbered in this order.)
    leads: Leads,
    /// Then, beside the jobs, the leads of the second side: this many jobs, to
    /// be searched from there (`Lane::start_scout`).
    scouts: usize,
    /// The nodes that the cube's leads and scouts may have had by the end of
    /// this iteration.
    lead_budget: u64,
    /// The nodes of all jobs of the cube before this iteration, and those of
    /// the last iteration's.
    job_nodes: [u64; 2],
    /// The leads for the next iteration, by thread.
    noted: Vec<CachePadded<Mutex<Noted>>>,
    /// Per job: its statistic, summed over its pieces, and its root's
    /// bounds once looked up (`pack_bounds`).
    stats: Vec<AtomicU64>,
    bounds: Vec<AtomicU16>,
    /// The next job, and the next lead or scout, to claim.
    next: CachePadded<AtomicUsize>,
    next_lead: CachePadded<AtomicUsize>,
    /// Jobs, leads and scouts claimed, and pieces not finished yet.
    left: CachePadded<AtomicUsize>,
}

/// Leads that a thread noted.
#[derive(Default)]
struct Noted {
    /// By statistic.
    lists: Vec<Vec<Lead>>,
    /// `Slot::sampled` of its lanes on jobs.
    sampled: [u64; 2],
}

impl Noted {
    /// Take the leads of a lane.
    fn take(&mut self, leads: &mut Vec<Lead>) {
        self.lists.resize_with(LEAD_LISTS, Vec::new);
        for lead in leads.drain(..) {
            // (4 ranks to a power of 2.)
            let list = &mut self.lists[usize::from(lead.rank / 4) % LEAD_LISTS];
            if list.len() < MAX_NOTED {
                list.push(lead);
            }
        }
    }
}

/// Leads, best first, in lists.
#[derive(Default)]
struct Leads {
    lists: Vec<Vec<Lead>>,
    /// The number of the last lead of each list, plus 1.
    ends: Vec<usize>,
}

impl Leads {
    /// Those that the threads noted, best first (but for the order of leads
    /// whose statistics are within a power of 2).
    fn gather(noted: &[CachePadded<Mutex<Noted>>]) -> Leads {
        let mut by_thread: Vec<_> = noted
            .iter()
            .map(|noted| std::mem::take(&mut lock(noted).lists))
            .collect();
        let mut leads = Leads::default();
        for i in (0..LEAD_LISTS).rev() {
            for lists in &mut by_thread {
                if let Some(list) = lists.get_mut(i).filter(|list| !list.is_empty()) {
                    leads.ends.push(leads.len() + list.len());
                    leads.lists.push(std::mem::take(list));
                }
            }
        }
        leads
    }

    fn len(&self) -> usize {
        self.ends.last().copied().unwrap_or(0)
    }

    fn get(&self, i: usize) -> Option<&Lead> {
        let list = self.ends.partition_point(|&end| end <= i);
        let from_end = self.ends.get(list)? - i;
        let list = &self.lists[list];
        list.get(list.len() - from_end)
    }
}

/// Bounds as looked up, in a word (0: not looked up).
fn pack_bounds(bounds: [u8; 2]) -> u16 {
    u16::from_le_bytes(bounds) + 0x0101
}

fn unpack_bounds(word: u16) -> Option<[u8; 2]> {
    word.checked_sub(0x0101).map(u16::to_le_bytes)
}

impl Iteration {
    /// The number of the first task that is a job.
    fn first_job(&self) -> usize {
        self.leads.len() + self.scouts
    }

    /// Whether a task is a job searched from the second side.
    fn is_scout(&self, task: usize) -> bool {
        (self.leads.len()..self.first_job()).contains(&task)
    }

    /// Jobs not claimed yet.
    fn unclaimed(&self) -> usize {
        self.feasible.saturating_sub(self.next.load(Relaxed))
    }

    /// Whether leads and scouts are to be dropped: they had their share, or no
    /// job waits.
    fn is_over_for_leads(&self) -> bool {
        self.unclaimed() == 0 || self.cube.lead_nodes.load(Relaxed) > self.lead_budget
    }

    /// How many to claim of `n` that wait, for one of `threads` threads.
    fn chunk(n: usize, threads: usize) -> usize {
        (n / (4 * threads.max(1))).clamp(1, MAX_CHUNK)
    }

    /// Claim jobs for one of `threads` threads.
    fn claim(&self, threads: usize) -> std::ops::Range<usize> {
        let unclaimed = self.unclaimed();
        if unclaimed == 0 {
            return 0..0;
        }
        let chunk = Self::chunk(unclaimed, threads);
        let first = self.next.fetch_add(chunk, Relaxed);
        progress::claimed(first + chunk, self.feasible);
        let number = |job: usize| self.first_job() + job.min(self.feasible);
        number(first)..number(first + chunk)
    }

    /// Claim leads and scouts for one of `threads` threads.
    fn claim_leads(&self, threads: usize) -> std::ops::Range<usize> {
        let end = self.first_job();
        let unclaimed = end.saturating_sub(self.next_lead.load(Relaxed));
        if unclaimed == 0 {
            return 0..0;
        }
        if self.is_over_for_leads() {
            self.next_lead.store(end, Relaxed);
            return 0..0;
        }
        let chunk = Self::chunk(unclaimed, threads);
        let first = self.next_lead.fetch_add(chunk, Relaxed);
        let claimed = first.min(end)..(first + chunk).min(end);
        // (None for an iteration that is finished.)
        let more = |left| (left > 0).then_some(left + claimed.len());
        match self.left.try_update(AcqRel, Acquire, more) {
            Ok(_) => claimed,
            Err(_) => 0..0,
        }
    }

    /// Let no more jobs be claimed. Returns the number of those not claimed.
    fn close(&self) -> usize {
        let next = self.next.swap(self.feasible, Relaxed);
        self.feasible.saturating_sub(next)
    }
}

/// A cube in progress.
struct CubeSearch {
    index: usize,
    started: Instant,
    /// The two sides of its search (`Lane::sides`).
    cubes: [Cube; 2],
    filter: SymFilter,
    /// The search has ended: lanes drop their jobs of it.
    ended: AtomicBool,
    nodes: AtomicU64,
    /// Those of leads and scouts.
    lead_nodes: AtomicU64,
    lookups: AtomicU64,
    /// The solution, and when it was found (seconds from the start).
    solution: Mutex<Option<(Vec<u8>, f64)>>,
    /// In a search for all solutions: those found.
    collector: Option<Mutex<Collector>>,
}

impl CubeSearch {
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
    /// (Off only to compare with a search without leads.)
    use_leads: bool,
    /// There are no more cubes to start.
    no_fresh: AtomicBool,
    /// Cubes started and not reported.
    active: CachePadded<AtomicUsize>,
    /// The current iteration of each of them, oldest first.
    open: CachePadded<Mutex<Vec<Arc<Iteration>>>>,
    /// Bumped when there may be new jobs or room for a new cube, and when a
    /// cube's search ends.
    published: CachePadded<AtomicU64>,
    ended: CachePadded<AtomicU64>,
    /// Threads that have started to work.
    started: AtomicUsize,
    /// Threads waiting for work, and the pieces given to them.
    hungry: CachePadded<AtomicUsize>,
    pieces: CachePadded<Mutex<Vec<Task<L>>>>,
    n_pieces: AtomicUsize,
}

/// A piece of the search of a task.
struct Task<L: Lane> {
    iteration: Arc<Iteration>,
    number: usize,
    piece: L::Piece,
}

/// Where a pool's cubes come from: `cubes(i)` for each `i` that `next`
/// counts up to, until it returns None.
#[derive(Clone, Copy)]
pub(crate) struct Source<'s> {
    pub(crate) cubes: &'s (dyn Fn(usize) -> Option<CubieCube> + Sync),
    pub(crate) next: &'s AtomicUsize,
}

/// What a pool searches for, and who is told.
pub(crate) enum Output<'o> {
    /// One optimal solution (`lanes::share::Done`).
    One(&'o mut dyn FnMut(usize, Option<Vec<u8>>, Stats, f64)),
    /// Every solution within the options' limits.
    All(&'o Options<'o>, &'o AllDone<'o>),
}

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
            use_leads: true,
            no_fresh: AtomicBool::new(false),
            active: CachePadded::new(AtomicUsize::new(0)),
            open: CachePadded::new(Mutex::new(Vec::new())),
            published: CachePadded::new(AtomicU64::new(0)),
            ended: CachePadded::new(AtomicU64::new(0)),
            started: AtomicUsize::new(0),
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
        solver: &Solver,
        source: Source,
        lanes: usize,
        stop: &AtomicBool,
        output: Output,
    ) -> (Stats, Counts) {
        let mut worker = Worker {
            shared: self,
            id: self.started.fetch_add(1, Relaxed),
            solver,
            source,
            output,
            lanes: (0..lanes.max(1))
                .map(|_| Slot {
                    task: None,
                    sampled: [0; 2],
                    lane: L::new(),
                })
                .collect(),
            batches: (0..lanes.max(1).div_ceil(L::GROUP))
                .map(|_| L::Batch::default())
                .collect(),
            busy: 0,
            scouting: 0,
            current: None,
            claimed: 0..0,
            claimed_leads: 0..0,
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
    fn publish(&self, old: Option<&Arc<Iteration>>, new: &Arc<Iteration>) {
        progress::published(new);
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
    fn find_open(&self) -> Option<Arc<Iteration>> {
        lock(&self.open)
            .iter()
            .find(|iteration| iteration.unclaimed() > 0)
            .cloned()
    }
}

/// A lane, and the job it is on.
struct Slot<L> {
    task: Option<(Arc<Iteration>, usize)>,
    /// Checks (`check_lanes`) that found the lane above leads, and below one.
    sampled: [u64; 2],
    lane: L,
}

/// Visit lanes in order, up to the first whose visit does not end with
/// lookups: how many, and how the last one's ended. `idle`: set if a lane has
/// no job.
#[inline(always)]
fn visit_lanes<L: Lane>(
    lanes: &mut [Slot<L>],
    batch: &mut L::Batch,
    solver: &Solver,
    idle: &mut bool,
) -> (usize, Visit) {
    let n = lanes.len();
    for (i, slot) in lanes.iter_mut().enumerate() {
        if slot.task.is_none() {
            *idle = true;
            continue;
        }
        let visit = slot.lane.visit(solver, batch);
        if !matches!(visit, Visit::Pending) {
            return (i + 1, visit);
        }
    }
    (n, Visit::Pending)
}

/// A thread of a pool.
struct Worker<'w, 'a, 'o, L: Lane> {
    shared: &'w Shared<L>,
    /// The number of this thread.
    id: usize,
    solver: &'w Solver<'a>,
    source: Source<'w>,
    output: Output<'o>,
    lanes: Vec<Slot<L>>,
    /// One per `Lane::GROUP` lanes.
    batches: Vec<L::Batch>,
    /// Lanes on a task, and those on a scout.
    busy: usize,
    scouting: usize,
    /// The iteration that this thread is on, and its jobs, and its leads and
    /// scouts, claimed here and not started.
    current: Option<Arc<Iteration>>,
    claimed: std::ops::Range<usize>,
    claimed_leads: std::ops::Range<usize>,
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
            L::read_lookups(&mut self.batches[group], self.solver);
            let end = self.lanes.len().min((group + 1) * L::GROUP);
            let mut next = group * L::GROUP;
            while next < end {
                let lanes = &mut self.lanes[next..end];
                let batch = &mut self.batches[group];
                let (visited, last) = visit_lanes(lanes, batch, self.solver, &mut idle);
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
            L::make_lookups(&mut self.batches[group], self.solver);
        }
        if self.counts.rounds.is_multiple_of(CHECK_ROUNDS) {
            self.check_lanes();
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
        let Some(task) = self.claim() else {
            return false;
        };
        let Some(iteration) = &self.current else {
            return false;
        };
        let (cubes, target) = (iteration.cube.cubes, iteration.target);
        let noting = self.lead_remaining(target);
        let lane = &mut self.lanes[i].lane;
        lane.outcome().once = iteration.cube.once();
        if let Some(lead) = iteration.leads.get(task) {
            lane.outcome().lead_remaining = 0;
            lane.start_lead(cubes, lead, target);
        } else if iteration.is_scout(task) {
            let job = iteration.jobs[task - iteration.leads.len()];
            let [first, second] = cubes;
            self.scouting += 1;
            lane.start_scout(
                self.solver,
                [second, first],
                &job.moves[..iteration.job_len],
                target - 1,
            );
        } else {
            lane.outcome().lead_remaining = noting;
            let job = iteration.jobs[task - iteration.first_job()];
            lane.start(
                self.solver,
                cubes,
                &job.moves[..iteration.job_len],
                target,
                job.looked_up.then_some(job.bounds),
            );
        }
        self.lanes[i].task = Some((iteration.clone(), task));
        self.busy += 1;
        self.counts.jobs += 1;
        true
    }

    /// `Lane::lead_remaining`, if this pool uses leads.
    fn lead_remaining(&self, target: u8) -> u8 {
        match self.output {
            Output::One(_) if self.shared.use_leads => L::lead_remaining(self.solver, target),
            _ => 0,
        }
    }

    /// A task of `self.current` for a lane, which is set to another cube's
    /// iteration if it has none left.
    fn claim(&mut self) -> Option<usize> {
        if let Some(task) = self.claim_lead().or_else(|| self.claimed.next()) {
            return Some(task);
        }
        let published = self.shared.published.load(Acquire);
        if self.exhausted == Some(published) {
            return None;
        }
        loop {
            if let Some(current) = &self.current {
                self.claimed = current.claim(self.shared.threads);
                if !self.claimed.is_empty() {
                    return self.claim_lead().or_else(|| self.claimed.next());
                }
                self.drop_claimed_leads();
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

    /// A lead or scout of `self.current`, if there is one. Scouts get at most
    /// half of the lanes: they are worth less than leads, and for nothing if a
    /// job has the solution. (What the threads share is read for a new chunk
    /// only: every task comes this way.)
    fn claim_lead(&mut self) -> Option<usize> {
        let current = self.current.as_ref()?;
        if self.claimed_leads.is_empty() {
            self.claimed_leads = current.claim_leads(self.shared.threads);
        }
        if 2 * self.scouting >= self.lanes.len() && current.is_scout(self.claimed_leads.start) {
            return None;
        }
        self.claimed_leads.next()
    }

    fn drop_claimed_leads(&mut self) {
        let dropped = std::mem::take(&mut self.claimed_leads).len();
        if let Some(current) = self.current.clone() {
            self.release(&current, dropped);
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
                        let list = Collector::solved(self.solver.metric(), options);
                        done(index, list, Stats::default(), 0.0);
                    }
                }
                shared.leave();
                continue;
            }
            let iteration = Arc::new(self.first_iteration(index, cube));
            shared.publish(None, &iteration);
            self.current = Some(iteration);
            return true;
        }
    }

    fn first_iteration(&self, index: usize, cube: Cube) -> Iteration {
        let started = Instant::now();
        let cubes = L::sides(cube);
        let bounds = cubes.map(|cube| self.solver.lower_bound(cube));
        let target = self.solver.first_target(cube, bounds[0], bounds[1]);
        let mut filter = self.solver.sym_filter(cubes[0], cubes[1]);
        let collector = match &self.output {
            Output::One(_) => None,
            Output::All(options, _) => {
                // (`dedup` would drop solutions: `crate::solutions`.)
                filter = filter.without_dedup();
                let mut collector = Collector::new(self.solver.metric(), options, filter);
                collector.start(target);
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
            lead_nodes: AtomicU64::new(0),
            lookups: AtomicU64::new(2),
            solution: Mutex::new(None),
            collector,
        };
        let root = Job {
            moves: [0; MAX_JOB_LEN],
            bounds,
            looked_up: true,
        };
        iteration::<L>(
            self.solver,
            Arc::new(search),
            target,
            vec![root],
            0,
            Leads::default(),
            self.shared.threads,
        )
    }

    /// Lane `i` found a solution.
    #[cold]
    fn found(&mut self, i: usize) {
        let slot = &mut self.lanes[i];
        let Some((iteration, task)) = &slot.task else {
            return;
        };
        let cube = &iteration.cube;
        let mut moves = std::mem::take(&mut slot.lane.outcome().solution);
        if iteration.is_scout(*task) {
            // (A solution of the inverse.)
            let turns: Vec<u8> = moves
                .iter()
                .rev()
                .map(|&mv| crate::cubie::inverse_move(mv))
                .collect();
            moves = crate::metric::simplify(&turns);
        }
        let ends = if let Some(collector) = &cube.collector {
            !lock(collector).offer(&moves)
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
    fn end(&mut self, iteration: &Arc<Iteration>) {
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
            let leads = std::mem::take(&mut self.claimed_leads).len();
            let dropped = std::mem::take(&mut self.claimed).len() + leads;
            self.current = None;
            self.release(&current, dropped);
        }
        for i in 0..self.lanes.len() {
            let ended =
                |(iteration, _): &(Arc<Iteration>, usize)| iteration.cube.ended.load(Acquire);
            if self.lanes[i].task.as_ref().is_some_and(ended) {
                self.finish(i);
            }
        }
    }

    /// Drop the leads and scouts that are over, and sample where the jobs'
    /// lanes are.
    fn check_lanes(&mut self) {
        let current = self.current.as_ref();
        if !self.claimed_leads.is_empty() && current.is_some_and(|it| it.is_over_for_leads()) {
            self.drop_claimed_leads();
        }
        for i in 0..self.lanes.len() {
            let slot = &mut self.lanes[i];
            match &slot.task {
                Some((iteration, task)) if *task < iteration.first_job() => {}
                Some(_) => {
                    slot.sampled[usize::from(slot.lane.is_below_lead())] += 1;
                    continue;
                }
                None => continue,
            }
            self.count(i);
            let task = self.lanes[i].task.as_ref();
            if task.is_some_and(|(iteration, _)| iteration.is_over_for_leads()) {
                self.finish(i);
            }
        }
    }

    /// Count the nodes that lane `i` has searched since the last time.
    fn count(&mut self, i: usize) {
        let slot = &mut self.lanes[i];
        let Some((iteration, task)) = &slot.task else {
            return;
        };
        let stats = std::mem::take(&mut slot.lane.outcome().stats);
        let cube = &iteration.cube;
        cube.nodes.fetch_add(stats.nodes, Relaxed);
        cube.lookups.fetch_add(stats.lookups, Relaxed);
        if *task < iteration.first_job() {
            cube.lead_nodes.fetch_add(stats.nodes, Relaxed);
        }
        self.work.nodes += stats.nodes;
        self.work.lookups += stats.lookups;
    }

    /// Lane `i` is done with its job, or drops it.
    fn finish(&mut self, i: usize) {
        self.count(i);
        let slot = &mut self.lanes[i];
        let Some((iteration, task)) = slot.task.take() else {
            return;
        };
        self.busy -= 1;
        self.scouting -= usize::from(iteration.is_scout(task));
        let outcome = slot.lane.outcome();
        if let Some(job) = task.checked_sub(iteration.first_job()) {
            iteration.stats[job].fetch_add(outcome.stat, Relaxed);
            if let Some(bounds) = outcome.root_bounds {
                iteration.bounds[job].store(pack_bounds(bounds), Relaxed);
            }
            let sampled = std::mem::take(&mut slot.sampled);
            if sampled != [0; 2] || !outcome.leads.is_empty() {
                let mine = &iteration.noted[self.id % iteration.noted.len()];
                let mut noted = lock(mine);
                noted.take(&mut outcome.leads);
                noted.sampled[0] += sampled[0];
                noted.sampled[1] += sampled[1];
            }
        }
        let cube = &iteration.cube;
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
    fn release(&mut self, iteration: &Arc<Iteration>, n: usize) {
        if n == 0 || iteration.left.fetch_sub(n, AcqRel) != n {
            return;
        }
        let cube = &iteration.cube;
        let step = self.solver.target_step();
        let goes_on = !cube.ended.load(Acquire)
            && match &cube.collector {
                Some(collector) => lock(collector).iteration_done(iteration.target, step),
                None => iteration.target < self.solver.max_target(),
            };
        if goes_on {
            self.counts.builds += 1;
            let next = Arc::new(next_iteration::<L>(self.solver, iteration));
            self.shared.publish(Some(iteration), &next);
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

    fn report(&mut self, cube: &CubeSearch) {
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
                        Collector::new(self.solver.metric(), options, SymFilter::NONE),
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
            let (iteration, task) = slot.task.as_ref()?;
            if *task < iteration.first_job() {
                return None;
            }
            let piece = slot.lane.split()?;
            // (The lane's own job is not finished: the iteration goes on.)
            iteration.left.fetch_add(1, Relaxed);
            Some(Task {
                iteration: iteration.clone(),
                number: *task,
                piece,
            })
        })
    }

    fn start_piece(&mut self, i: usize, task: Task<L>) {
        let noting = self.lead_remaining(task.iteration.target);
        let slot = &mut self.lanes[i];
        slot.lane.outcome().lead_remaining = noting;
        slot.lane.outcome().once = task.iteration.cube.once();
        slot.lane.start_piece(&task.piece);
        slot.task = Some((task.iteration, task.number));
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

/// The iteration of `cube` for `target`, on `leads` and `jobs` (best first).
fn iteration<L: Lane>(
    solver: &Solver,
    cube: Arc<CubeSearch>,
    target: u8,
    mut jobs: Vec<Job>,
    mut job_len: usize,
    leads: Leads,
    threads: usize,
) -> Iteration {
    while job_len < wanted_job_len::<L>(solver, target) {
        jobs = extend::<L>(&cube, &jobs, job_len);
        job_len += 1;
    }
    let remaining = usize::from(target).saturating_sub(job_len);
    // (The others stay for the longer targets.)
    let (mut sorted, rest): (Vec<Job>, Vec<Job>) = jobs
        .iter()
        .partition(|job| usize::from(job.bounds[0].max(job.bounds[1])) <= remaining);
    let feasible = sorted.len();
    sorted.extend(rest);
    // (For smaller targets the jobs are few themselves. With an antisymmetry
    // both sides have the same leads.)
    let worthwhile = target > solver.max_value + 3 && !cube.filter.antisymmetric();
    let scouts = if leads.len() > 0 && worthwhile {
        sorted.len()
    } else {
        0
    };
    Iteration {
        cube,
        target,
        job_len,
        feasible,
        stats: sorted.iter().map(|_| AtomicU64::new(0)).collect(),
        bounds: sorted.iter().map(|_| AtomicU16::new(0)).collect(),
        jobs: sorted,
        next: CachePadded::new(AtomicUsize::new(0)),
        next_lead: CachePadded::new(AtomicUsize::new(0)),
        left: CachePadded::new(AtomicUsize::new(feasible)),
        leads,
        scouts,
        lead_budget: 0,
        job_nodes: [0; 2],
        noted: (0..threads.max(1))
            .map(|_| CachePadded::default())
            .collect(),
    }
}

/// The iteration after `last`, all of whose jobs are finished.
fn next_iteration<L: Lane>(solver: &Solver, last: &Iteration) -> Iteration {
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
    let lead_nodes = last.cube.lead_nodes.load(Relaxed);
    let before = last.cube.nodes.load(Relaxed) - lead_nodes;
    let [before_last, second_last] = last.job_nodes;
    let nodes = before - before_last;
    // (It grows as the last one did.)
    let growth = nodes.checked_div(second_last).unwrap_or(1);
    let expected = nodes * growth.clamp(1, MAX_GROWTH);
    let sampled = |i: usize| last.noted.iter().map(|noted| lock(noted).sampled[i]).sum();
    let [above, below]: [u64; 2] = [sampled(0), sampled(1)];
    let few_leads = below * FEW_BELOW <= above + below;
    let leads = few_leads.then(|| Leads::gather(&last.noted));
    let next = iteration::<L>(
        solver,
        last.cube.clone(),
        last.target + solver.target_step(),
        jobs,
        last.job_len,
        leads.unwrap_or_default(),
        last.noted.len(),
    );
    Iteration {
        lead_budget: lead_nodes + expected / LEAD_SHARE,
        job_nodes: [before, nodes],
        ..next
    }
}

/// The order of a job by its statistic: twice, and three quarters of the way
/// to twice, are different ranks (4 to each power of 2).
pub(crate) fn rank(stat: u64) -> u8 {
    let exponent = stat.checked_ilog2().unwrap_or(0);
    let fraction = stat.unbounded_shl(63 - exponent) >> 61 & 3;
    u8::try_from(4 * u64::from(exponent) + fraction).unwrap_or(u8::MAX)
}

/// The length of the jobs of an iteration: 1 more for each move that the
/// target is above the largest bound of the tables, up to `Lane::JOB_LEN`.
fn wanted_job_len<L: Lane>(solver: &Solver, target: u8) -> usize {
    usize::from(target.saturating_sub(solver.max_value)).min(L::JOB_LEN)
}

/// `jobs`, of `len` moves each, by one more move, in the same order.
fn extend<L: Lane>(cube: &CubeSearch, jobs: &[Job], len: usize) -> Vec<Job> {
    let mut longer =
        Vec::with_capacity(jobs.len() * L::moves_after(&[], false).count_ones() as usize);
    for job in jobs {
        let mut moves = L::moves_after(&job.moves[..len], cube.once());
        while moves != 0 {
            #[expect(clippy::cast_possible_truncation, reason = "a move")]
            let mv = moves.trailing_zeros() as u8;
            moves &= moves - 1;
            let mut child = Job {
                bounds: job.bounds.map(|bound| bound.saturating_sub(1)),
                looked_up: false,
                ..*job
            };
            child.moves[len] = mv;
            if L::keep(&cube.filter, &child.moves[..=len]) {
                longer.push(child);
            }
        }
    }
    // (By the second sides: the classes are those of the cubes.)
    cube.filter.dedup(
        &mut longer,
        |job| &job.moves[..=len],
        |job| {
            let moves = job.moves[..=len].iter();
            moves.fold(cube.cubes[1], |cube, &mv| L::turn_other(cube, mv))
        },
    );
    longer
}

/// (WebAssembly) The search's progress, for a page's progress bar
/// (`lanes::share::SEARCH_PROGRESS`).
mod progress {
    #[cfg(target_family = "wasm")]
    pub(super) fn published(iteration: &super::Iteration) {
        crate::lanes::share::search_published(iteration.target.into(), 1, iteration.feasible);
    }

    #[cfg(target_family = "wasm")]
    pub(super) fn claimed(claimed: usize, jobs: usize) {
        let count = |n| u32::try_from(n).unwrap_or(u32::MAX);
        crate::lanes::share::search_claimed(count(claimed.min(jobs)), count(jobs));
    }

    #[cfg(not(target_family = "wasm"))]
    pub(super) fn published(_: &super::Iteration) {}

    #[cfg(not(target_family = "wasm"))]
    pub(super) fn claimed(_: usize, _: usize) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cubie::{parse_moves, CubieCube, Rng};
    use crate::metric::Metric;
    use crate::tables::{Cocsep, H48Table};

    /// A path gives back its moves, and takes no more than there is room for.
    #[test]
    fn paths_keep_their_moves() {
        let mut path = Path::of_job(&[3, 44]);
        let mut want = vec![(0, 3), (0, 44)];
        for (side, mv) in [(1, 7), (0, 20), (1, 0), (1, 31), (0, 1), (1, 9)] {
            path = path.then(side, mv).unwrap();
            want.push((side, mv));
        }
        assert_eq!(path.moves().collect::<Vec<_>>(), want);
        assert_eq!(usize::from(path.len()), MAX_PATH);
        assert!(path.then(0, 5).is_none());
        assert_eq!(path.last_side(), 1);
    }

    /// The leads of all threads, by falling powers of 2 of their statistics.
    #[test]
    fn leads_come_best_first() {
        let lead = |stat, mv| Lead {
            path: Path::of_job(&[mv]),
            bound: 0,
            rank: rank(stat),
        };
        let threads = [
            vec![lead(1 << 20, 0), lead(1 << 44, 1), lead(3 << 19, 2)],
            vec![],
            vec![lead(1 << 21, 3), lead(1 << 20, 4)],
        ];
        let noted: Vec<_> = (threads.iter())
            .map(|leads| {
                let mut noted = Noted::default();
                noted.take(&mut leads.clone());
                CachePadded::new(Mutex::new(noted))
            })
            .collect();
        let leads = Leads::gather(&noted);
        let moves: Vec<u8> = (0..leads.len())
            .filter_map(|i| leads.get(i)?.path.moves().next())
            .map(|(_, mv)| mv)
            .collect();
        assert_eq!(moves, [1, 3, 0, 2, 4]);
        assert!(leads.get(5).is_none());
        assert_eq!(Leads::default().len(), 0);
        assert!(Leads::default().get(0).is_none());
    }

    /// The lengths and nodes of the solutions of `cubes`, with 4 lanes of one
    /// thread.
    fn lengths_and_nodes(
        solver: &Solver,
        cubes: &[CubieCube],
        use_leads: bool,
    ) -> Vec<(usize, u64)> {
        let mut shared = Shared::<crate::atm::lane::Lane>::new(1, 1);
        shared.use_leads = use_leads;
        let (next, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
        let source = Source {
            cubes: &|i| cubes.get(i).copied(),
            next: &next,
        };
        let mut found = Vec::new();
        let mut done = |_, solution: Option<Vec<u8>>, stats: Stats, _| {
            found.push((Metric::Atm.length(&solution.unwrap()), stats.nodes));
        };
        shared.run(solver, source, 4, &stop, Output::One(&mut done));
        found
    }

    /// Cubes whose corners are solved, on the corners' bounds alone: nearly
    /// all of an iteration is below leads, and they do not make the search
    /// longer.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn leads_cost_little_on_weak_bounds() {
        let corners = Cocsep::generate_metric(Metric::Atm).unwrap().cut(5);
        let mut table = H48Table::zeroed(0, 1);
        table.meta.metric = Metric::Atm;
        let solver = Solver::with_metric(&corners, &table, Metric::Atm).unwrap();
        let cubes = [
            "F2 U R' L F2 R L' U F2",
            "R F2 U R' L F2 R L' U F2 R'",
            "F2 U R' L F2 R L' U F2 D2 F2 U R' L F2 R L' U F2 D2",
        ]
        .map(|moves| {
            let moves = parse_moves(moves).unwrap();
            CubieCube::SOLVED.apply_moves(&moves).unwrap()
        });
        let with = lengths_and_nodes(&solver, &cubes, true);
        let without = lengths_and_nodes(&solver, &cubes, false);
        for ((length, nodes), (want, most)) in with.into_iter().zip(without) {
            assert_eq!(length, want);
            assert!(nodes <= most + most / 10, "{nodes} nodes, {most} without");
        }
    }

    /// Cubes whose last iterations use leads and scouts, on bounds of at most
    /// 5 moves: the lengths are the recursive solver's.
    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    fn leads_and_scouts_find_optimal_solutions() {
        let corners = Cocsep::generate_metric(Metric::Atm).unwrap().cut(5);
        let mut table = H48Table::zeroed(0, 1);
        table.meta.metric = Metric::Atm;
        let solver = Solver::with_metric(&corners, &table, Metric::Atm).unwrap();
        let mut rng = Rng(3);
        let cubes: Vec<CubieCube> = (0..2)
            .map(|_| {
                // (A turn of each axis but the last one's, nine times.)
                let mut axis = 0;
                let moves = (0..9).map(|_| {
                    axis = (axis + 1 + rng.below_u8(2)) % 3;
                    15 * axis + rng.below_u8(15)
                });
                let turns = crate::atm::moves::to_face_turns(&moves.collect::<Vec<u8>>());
                CubieCube::SOLVED.apply_moves(&turns).unwrap()
            })
            .collect();
        let recursive: Vec<usize> = cubes
            .iter()
            .map(|cube| Metric::Atm.length(&solver.solve(cube).0.unwrap()))
            .collect();
        assert!(recursive.contains(&9), "{recursive:?}");
        // (Else they would be tested for nothing.)
        let nodes = |use_leads| lengths_and_nodes(&solver, &cubes, use_leads);
        assert_ne!(nodes(true), nodes(false));
        let get = |i: usize| cubes.get(i).copied();
        let stop = AtomicBool::new(false);
        let solutions: Vec<_> = cubes.iter().map(|_| Mutex::new(None)).collect();
        for (threads, lanes) in [(1, 1), (3, 5)] {
            let pool = crate::lanes::share::Pool::new(&get, 1, threads);
            std::thread::scope(|scope| {
                for _ in 0..threads {
                    scope.spawn(|| {
                        pool.run(&solver, lanes, &stop, |i, solution, _, _| {
                            *lock(&solutions[i]) = solution;
                        })
                    });
                }
            });
            for ((cube, solution), &length) in cubes.iter().zip(&solutions).zip(&recursive) {
                let solution = lock(solution).take().unwrap();
                assert_eq!(cube.apply_moves(&solution), Some(CubieCube::SOLVED));
                assert_eq!(Metric::Atm.length(&solution), length);
            }
        }
    }
}
