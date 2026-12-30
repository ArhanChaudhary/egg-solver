//! Splitting a busy lane's remaining moves: for another lane of the thread, or
//! for a thread without work (a piece in its mailbox).

use super::first_pass::phase_target;
use super::worker::{after, joined, joined_ref};
use super::{
    Mailbox, Worker, C_DONATED, C_PIECES, C_ROUNDS, C_SPLITS, FILL, FULL, IDLE, NO_SLOT,
    TRACE_COUNTERS, WANT,
};
use crate::lanes::MAXD;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::time::Instant;

/// Smallest remaining depth of a node split for another lane of the same
/// thread, and for another thread.
const SPLIT_R_LOCAL: u8 = 4;
const SPLIT_R_REMOTE: u8 = 5;
/// Most active lanes of a thread for it to split one of them for an idle
/// one (`Worker::split`).
const TAIL_LANES: usize = 8;

/// Moves of `todo` to give away: the upper half of its faces, never the face
/// `current_face` of the child in progress (an X' child relies on the
/// other-side value noted by its X sibling) and never all of them.
fn split_moves(todo: u32, current_face: u8) -> Option<u32> {
    let mut faces = 0u32;
    for f in 0..6 {
        if todo & (7 << (3 * f)) != 0 {
            faces |= 1 << f;
        }
    }
    let mut left = faces.count_ones() / 2;
    let mut give = 0;
    for f in (0..6u8).rev() {
        if left == 0 {
            break;
        }
        if faces & (1 << f) != 0 && f != current_face {
            give |= todo & (7 << (3 * f));
            left -= 1;
        }
    }
    (give != 0).then_some(give)
}

impl<'w, 'a, const QTM: bool, const ALL: bool> Worker<'w, 'a, QTM, ALL> {
    pub(super) fn mailbox(&self) -> Option<&Mailbox> {
        self.pool.mail.get(self.id).map(|m| &**m)
    }

    /// Ask for a piece.
    pub(super) fn want(&self) {
        if let Some(m) = self.mailbox() {
            if m.state.load(Relaxed) == IDLE {
                m.state.store(WANT, Release);
                self.pool.hungry.fetch_add(1, Relaxed);
            }
        }
    }

    /// Withdraw a request for a piece (one already on its way is taken by
    /// `piece` later).
    pub(super) fn unwant(&self) {
        if let Some(m) = self.mailbox() {
            if m.state
                .compare_exchange(WANT, IDLE, AcqRel, Relaxed)
                .is_ok()
            {
                self.pool.hungry.fetch_sub(1, Relaxed);
            }
        }
    }

    /// Start the piece in this thread's mailbox in lane `li`.
    pub(super) fn piece(&mut self, li: usize) -> bool {
        let pool = self.pool;
        let Some(mailbox) = pool.mail.get(self.id) else {
            return false;
        };
        if mailbox.state.load(Acquire) != FULL {
            return false;
        }
        let (ctx, job, phase) = {
            // SAFETY: `FULL`: the slot is ours until we store `IDLE`.
            let piece = unsafe { &mut *mailbox.piece.get() };
            // (The lane is idle: its stack is free.)
            // SAFETY: `li < lanes.len()` (see `restart`); a piece's depth is
            // a lane depth (below MAXD), and a full piece has its cube.
            debug_assert!(piece.depth < MAXD && piece.ctx.is_some());
            unsafe {
                let lane = &mut self.lanes.get_unchecked_mut(li).lane;
                lane.stack
                    .get_unchecked_mut(..piece.depth + 1)
                    .copy_from_slice(piece.nodes.get_unchecked(..piece.depth + 1));
                lane.depth = piece.depth;
                (piece.ctx.take().unwrap_unchecked(), piece.job, piece.phase)
            }
        };
        mailbox.state.store(IDLE, Release);
        // (A solved cube's outstanding count no longer matters.)
        if ctx.done.load(Relaxed) {
            return false;
        }
        let Some(slot) = self.local(&ctx) else {
            return false;
        };
        // SAFETY: `local` returns a joined slot.
        let loc = unsafe { joined(&mut self.locals, slot) };
        loc.pending += 1;
        loc.claimed += 1;
        let inner = ctx.inner();
        if inner.phases > 1 {
            // SAFETY: the donor's phase is below `phases <= MAX_PHASES`.
            unsafe {
                *loc.phase_pending.get_unchecked_mut(usize::from(phase)) += 1;
                *loc.phase_claimed.get_unchecked_mut(usize::from(phase)) += 1;
            }
        }
        // SAFETY: `li < lanes.len()`; the donor's job is one of the
        // iteration's (it cannot end while the piece is outstanding).
        debug_assert!((job as usize) < inner.jobs.len());
        let sl = unsafe { self.lanes.get_unchecked_mut(li) };
        let lane = &mut sl.lane;
        // (A shared lane has its one job slot: `SharedLane::new`.)
        unsafe { *lane.jobs.get_unchecked_mut(0) = *inner.jobs.get_unchecked(job as usize) };
        lane.target = phase_target::<QTM>(inner, phase);
        lane.child_stats = [0.0; 18];
        sl.slot = slot;
        sl.job = job;
        sl.entry = job;
        sl.lead_children = 0;
        sl.split = true;
        sl.phase = phase;
        sl.nodes_at_start = lane.stats.nodes;
        sl.start_round = self.counts[C_ROUNDS];
        sl.started = Instant::now();
        self.counts[C_PIECES] += 1;
        true
    }

    /// The lane and node to split for another lane: the active lane (other
    /// than `exclude`) with the shallowest node (remaining depth at least
    /// `min_r`) that has moves of two faces left. (lane, depth, moves to
    /// give away.)
    fn find_split(&self, min_r: u8, exclude: usize) -> Option<(usize, usize, u32)> {
        let mut best = None;
        let mut best_r = min_r - 1;
        // (Run once per round while threads wait for work: no bounds checks.)
        // SAFETY: `active_lanes <= lanes.len()`; a lane's depth is below
        // MAXD (see `Lane::advance`).
        let active = unsafe { self.lanes.get_unchecked(..self.active_lanes) };
        for (index, sl) in active.iter().enumerate() {
            if index == exclude || sl.slot == NO_SLOT {
                continue;
            }
            let lane = &sl.lane;
            debug_assert!(lane.depth < MAXD);
            for depth in 0..=lane.depth {
                // SAFETY: see above.
                let node = unsafe { lane.stack.get_unchecked(depth) };
                if node.remaining_depth <= best_r {
                    break;
                }
                if node.todo == 0 {
                    continue;
                }
                // (An active lane's pending child is `pending_move`.)
                let face = if depth < lane.depth {
                    // SAFETY: `depth + 1 <= lane.depth < MAXD`.
                    unsafe { lane.stack.get_unchecked(depth + 1) }.mv / 3
                } else {
                    lane.pending_move / 3
                };
                if let Some(give) = split_moves(node.todo, face) {
                    best = Some((index, depth, give));
                    best_r = node.remaining_depth;
                    break;
                }
            }
        }
        best
    }

    /// Give lane `li` part of a busy lane's remaining moves.
    pub(super) fn split(&mut self, li: usize) -> bool {
        // In an iteration's tail (nothing left to claim), splitting the
        // thread's own lanes into all its idle ones would keep every lane slow
        // (a round visits them all; idle threads take pieces instead) and lose
        // the bounds that the split nodes learn from their children.
        if self.active_lanes > TAIL_LANES {
            return false;
        }
        let Some((busy, depth, give)) = self.find_split(SPLIT_R_LOCAL, li) else {
            return false;
        };
        // (Two lanes: `find_split` excludes lane `li`.)
        let Ok([from, to]) = self.lanes.get_disjoint_mut([busy, li]) else {
            return false;
        };
        // SAFETY: `find_split` returns a depth of the lane's stack (below
        // MAXD).
        debug_assert!(depth < MAXD);
        let (to_stack, from_stack) = unsafe {
            (
                to.lane.stack.get_unchecked_mut(..depth + 1),
                from.lane.stack.get_unchecked_mut(..depth + 1),
            )
        };
        to_stack.copy_from_slice(from_stack);
        for node in &mut to_stack[..depth] {
            node.todo = 0;
        }
        to_stack[depth].todo = give;
        from_stack[depth].todo &= !give;
        to.lane.depth = depth;
        to.lane.child_stats = [0.0; 18];
        // SAFETY: a shared lane has its one job slot (`SharedLane::new`).
        unsafe { *to.lane.jobs.get_unchecked_mut(0) = *from.lane.jobs.get_unchecked(0) };
        to.lane.target = from.lane.target;
        to.slot = from.slot;
        to.job = from.job;
        to.entry = from.entry;
        to.lead_children = 0;
        from.lead_children = 0;
        to.phase = from.phase;
        to.split = true;
        from.split = true;
        to.nodes_at_start = to.lane.stats.nodes;
        to.start_round = self.counts[C_ROUNDS];
        to.started = Instant::now();
        // SAFETY: the busy lane's slot is joined; phases are below
        // `phases <= MAX_PHASES`.
        let loc = unsafe { joined(&mut self.locals, from.slot) };
        loc.pending += 1;
        if loc.ctx.inner().phases > 1 {
            unsafe { *loc.phase_pending.get_unchecked_mut(usize::from(from.phase)) += 1 };
        }
        if self.pool.trace_bits & TRACE_COUNTERS != 0 {
            loc.ctx
                .rarely_written
                .iteration_splits
                .fetch_add(1, Relaxed);
        }
        self.counts[C_SPLITS] += 1;
        true
    }

    /// Donate part of a busy lane's remaining moves to a hungry thread.
    pub(super) fn donate(&mut self, round: u32) {
        if !after(round, self.donate_wait) {
            return;
        }
        let Some((busy, depth, give)) = self.find_split(SPLIT_R_REMOTE, usize::MAX) else {
            self.donate_backoff = (self.donate_backoff * 2).clamp(4, 256);
            self.donate_wait = round.wrapping_add(self.donate_backoff);
            return;
        };
        self.donate_backoff = 0;
        // a thread waiting for a piece
        let pool = self.pool;
        let mailboxes = pool.mail.len();
        let next = |k: usize| &*pool.mail[(self.id + k) % mailboxes];
        let Some(mailbox) = (1..mailboxes).map(next).find(|mailbox| {
            mailbox.state.load(Relaxed) == WANT
                && mailbox
                    .state
                    .compare_exchange(WANT, FILL, AcqRel, Relaxed)
                    .is_ok()
        }) else {
            return;
        };
        pool.hungry.fetch_sub(1, Relaxed);
        // SAFETY: `find_split` returns an active lane, whose slot is joined.
        let sl = unsafe { self.lanes.get_unchecked_mut(busy) };
        sl.split = true;
        let ctx = unsafe { joined_ref(&self.locals, sl.slot) }.ctx.clone();
        // (The job is outstanding, so the iteration cannot end before the
        // piece is counted.)
        ctx.outstanding.fetch_add(1, Relaxed);
        if ctx.inner().phases > 1 {
            // SAFETY: phases are below `phases <= MAX_PHASES`.
            unsafe { ctx.phase_left.get_unchecked(usize::from(sl.phase)) }.fetch_add(1, Relaxed);
        }
        if pool.trace_bits & TRACE_COUNTERS != 0 {
            ctx.rarely_written.iteration_donations.fetch_add(1, Relaxed);
        }
        {
            // SAFETY: `FILL` (ours): the owner reads the slot once `FULL`.
            let piece = unsafe { &mut *mailbox.piece.get() };
            // SAFETY: `find_split` returns a depth of the lane's stack.
            debug_assert!(depth < MAXD);
            let (nodes, path) = unsafe {
                (
                    piece.nodes.get_unchecked_mut(..depth + 1),
                    sl.lane.stack.get_unchecked(..depth + 1),
                )
            };
            nodes.copy_from_slice(path);
            for node in &mut nodes[..depth] {
                node.todo = 0;
            }
            nodes[depth].todo = give;
            piece.ctx = Some(ctx);
            piece.job = sl.job;
            piece.phase = sl.phase;
            piece.depth = depth;
        }
        // SAFETY: as above.
        unsafe { sl.lane.stack.get_unchecked_mut(depth) }.todo &= !give;
        mailbox.state.store(FULL, Release);
        self.counts[C_DONATED] += 1;
    }
}
