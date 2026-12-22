//! A bounded ring of [`Snapshot`] checkpoints: the model behind "hold a key to
//! step back through recent play".
//!
//! This is the player-facing rewind of [`docs/designs/rewind.md`], and it holds
//! nothing SDL-shaped, nothing about keys and nothing about frames being
//! presented. It is a container with an eviction rule and a way to walk
//! backward through what it holds. The capture hook, the binding and the
//! overlay are the frontend's.
//!
//! It lives here rather than in `phosphor-frontend` because [`Snapshot`] is
//! here. A checkpoint has to carry the machine's bytes, the machine it came
//! from and the position on the timeline, and a restore has to move the machine
//! and the clock together or it moves neither usefully: that is
//! [`SessionMut::restore`](crate::SessionMut::restore), and a ring built on a
//! bare `save_state`/`load_state` pair would have to reinvent it. Three callers
//! want the same ring: the frontend's hotkey, a script, and eventually a cache
//! for the debugger's `run_to_frame`.
//!
//! # Why two limits
//!
//! Both, and eviction on whichever binds first. The survey in
//! `machines/tests/save_state_tests.rs` is what settled this: save-state sizes
//! span 219 to 1 across the registry, from 4,943 bytes on Lunar Lander to
//! 1,084,022 on Road Runner. A byte budget alone binds on four machines and
//! nothing else, so Road Runner gets 30 seconds of history and Lunar Lander
//! gets 113 minutes, which is undo nobody asked for sitting in memory. A depth
//! cap alone would let the fat boards take a gigabyte.
//!
//! # What a checkpoint does not restore
//!
//! Exactly what a save state does not, and a rewind inherits every bit of it.
//! The restore resumes at an instruction boundary where the machine it was
//! taken from did not, so a rewind is not cycle-exact: see
//! `phosphor-emulator-ltu8`, which measured four clocks on Skyhook. Restoring
//! the same checkpoint twice gives the same game, which is what a player needs
//! and is all this ring claims. It is not a mechanism for going back to an
//! exact cycle, and the debugger has a better one.

use std::collections::VecDeque;

use crate::session::Snapshot;

/// Frames between checkpoints: about half a second at 60 Hz.
///
/// The granularity a player feels, and deliberately the same on every machine.
/// A per-board interval would make the feel of the control depend on which game
/// is loaded; [`REWIND_MAX_CHECKPOINTS`] is what evens out the history instead.
pub const CHECKPOINT_INTERVAL: u64 = 30;

/// Most bytes of machine state the ring will hold.
///
/// Binds on the boards with a megabyte-scale save: Road Runner, Marble Madness
/// and Skyhook reach it at 61 checkpoints, so about 30 seconds. Raising it to
/// 128 MB would buy those three the full minute that everything else gets, and
/// was not done because a resident undo buffer that size is not a default to
/// impose. It is a one-line change if 30 seconds proves short on them.
pub const REWIND_BUDGET_BYTES: usize = 64 << 20;

/// Most checkpoints the ring will hold: 60 seconds at [`CHECKPOINT_INTERVAL`].
///
/// Binds on everything the budget does not, which is most of the roster. Joust
/// reaches it at 6.5 MB and Pac-Man at 751 KB.
pub const REWIND_MAX_CHECKPOINTS: usize = 120;

/// One checkpoint: a snapshot and the frame its holder counts it at.
///
/// The frame is stated by the pusher rather than read off the snapshot, which
/// an earlier draft of this module did and which was wrong. A `Snapshot`
/// carries the position of the *session* it was taken from, and a caller need
/// not be advancing that session's counter: the SDL frontend runs
/// `machine.run_frame()` directly and keeps its own frame number, so every
/// snapshot it takes reports frame 0 and a ring ordered by that collapses into
/// one entry. The snapshot's own position is still what a restore moves, and is
/// still right for a caller that does drive the session. The ring just does not
/// assume the two are the same thing.
struct Checkpoint {
    frame: u64,
    snapshot: Snapshot,
}

/// A bounded ring of checkpoints, oldest first.
///
/// Push a checkpoint per [`CHECKPOINT_INTERVAL`] frames; walk back through them
/// with [`step_back`](Self::step_back). Both limits are enforced on every push.
pub struct RewindRing {
    /// Checkpoints in increasing frame order, oldest first. Never holds two at
    /// the same frame: [`push`](Self::push) drops forward history first.
    checkpoints: VecDeque<Checkpoint>,
    /// The checkpoint at the start of the timeline, held out of the ring so
    /// eviction cannot reach it. See [`pin_start`](Self::pin_start).
    start: Option<Checkpoint>,
    budget: usize,
    depth: usize,
    /// Bytes held, `start` included. Summed from each checkpoint's own length
    /// rather than assumed per machine, because a save state's length moves
    /// inside a small band as its audio resamplers fill.
    used: usize,
}

impl Default for RewindRing {
    fn default() -> Self {
        Self::new()
    }
}

impl RewindRing {
    /// A ring with the shipping limits.
    pub fn new() -> Self {
        Self::with_limits(REWIND_BUDGET_BYTES, REWIND_MAX_CHECKPOINTS)
    }

    /// A ring with limits of its own, for tests and for a caller that knows
    /// better than the defaults.
    ///
    /// A `depth` of 0 is raised to 1: a ring that can hold nothing is not a
    /// configuration, it is a disabled feature, and the caller should not
    /// construct one.
    pub fn with_limits(budget: usize, depth: usize) -> Self {
        Self {
            checkpoints: VecDeque::new(),
            start: None,
            budget,
            depth: depth.max(1),
            used: 0,
        }
    }

    /// Whether `frame` is one the run loop should checkpoint at.
    pub fn due(frame: u64) -> bool {
        frame.is_multiple_of(CHECKPOINT_INTERVAL)
    }

    /// Hold `snapshot` as the start of the timeline, exempt from eviction.
    ///
    /// The frontend calls this at frame 0 of a fresh boot. It is separate from
    /// [`push`](Self::push) because a bounded ring cannot otherwise promise
    /// what the design promises: with a 120-deep ring, the frame-0 checkpoint
    /// is gone two minutes into play, and "rewind to the start" would stop
    /// working exactly when a player had been playing long enough to want it.
    /// Pinning it costs one snapshot and buys back the whole motivating case,
    /// which is reaching the start without an `F5` and a self-test.
    ///
    /// Replaces whatever was pinned, so a rebuild can re-pin without clearing.
    pub fn pin_start(&mut self, frame: u64, snapshot: Snapshot) {
        if let Some(old) = self.start.take() {
            self.used -= old.snapshot.len();
        }
        self.used += snapshot.len();
        self.start = Some(Checkpoint { frame, snapshot });
    }

    /// Add a checkpoint taken at `frame`, evicting until both limits hold.
    ///
    /// Anything already held at or after `frame` is dropped first. That is the
    /// tape rule: a checkpoint taken after a rewind begins a new branch, and
    /// the old branch's future is not reachable from it. Doing it here rather
    /// than trusting the caller means the rule holds however the run loop got
    /// to this frame.
    pub fn push(&mut self, frame: u64, snapshot: Snapshot) {
        self.truncate_from(frame);
        self.used += snapshot.len();
        self.checkpoints.push_back(Checkpoint { frame, snapshot });
        self.evict();
    }

    /// Take the newest checkpoint strictly before `frame`, dropping it and
    /// everything after it, ready to restore.
    ///
    /// One press, or one repeat of a held key, is one call. Walking back ends
    /// at the pinned start, and then returns `None`, which is the caller's cue
    /// that there is nowhere further to go. The frame comes back with the
    /// snapshot, because that frame is what the caller's own counter has to be
    /// set to.
    ///
    /// **The checkpoint it returns is removed, not kept**, and that is the
    /// whole correctness of repeated calls. An earlier version kept it, on the
    /// reasoning that the caller would ask again from exactly the frame it
    /// landed on; the caller does not, because the machine keeps running
    /// between one repeat and the next. Two frames later the head sits just
    /// *past* the checkpoint it landed on, "the newest checkpoint before the
    /// head" is that same one again, and the rewind restores it forever
    /// without moving. Removing it makes the ring's newest entry always
    /// strictly behind the head, however far the head has drifted, so a
    /// sequence of presses walks back instead of stalling.
    ///
    /// Nothing is lost by removing it: it is where the machine now *is*, so it
    /// is the one checkpoint a rewind can never want, and playing forward from
    /// here pushes a fresh one at the next interval.
    /// Owned rather than borrowed, because the caller restores from it while
    /// holding the ring, and because handing back the checkpoint it removes is
    /// what makes the removal free: the clone this used to need at the call
    /// site is now the move out of the ring.
    pub fn step_back(&mut self, frame: u64) -> Option<(u64, Snapshot)> {
        // Drop everything at or after the head first, then take the newest of
        // what is left.
        self.truncate_from(frame);
        match self.checkpoints.pop_back() {
            Some(taken) => {
                self.used -= taken.snapshot.len();
                Some((taken.frame, taken.snapshot))
            }
            // Nothing in the ring is old enough, so the start is the only
            // place left to go, and only if the machine is not already there.
            // Cloned, because the start stays pinned however often it is
            // reached.
            None => self
                .start
                .as_ref()
                .filter(|c| c.frame < frame)
                .map(|c| (c.frame, c.snapshot.clone())),
        }
    }

    /// The pinned start of the timeline, if one was pinned.
    pub fn start(&self) -> Option<(u64, &Snapshot)> {
        self.start.as_ref().map(|c| (c.frame, &c.snapshot))
    }

    /// Checkpoints held, the pinned start excluded.
    pub fn len(&self) -> usize {
        self.checkpoints.len()
    }

    /// Whether no checkpoint is held. The pinned start is not a checkpoint:
    /// a ring with only a start can still be rewound, once.
    pub fn is_empty(&self) -> bool {
        self.checkpoints.is_empty()
    }

    /// Bytes of machine state held, the pinned start included.
    pub fn used_bytes(&self) -> usize {
        self.used
    }

    /// Frames from the oldest held checkpoint to the newest, which is the
    /// history the overlay reports. The pinned start is excluded: it is not
    /// part of the continuous history, and counting it would report a span
    /// most of which cannot be rewound into.
    pub fn span_frames(&self) -> u64 {
        match (self.checkpoints.front(), self.checkpoints.back()) {
            (Some(a), Some(b)) => b.frame.saturating_sub(a.frame),
            _ => 0,
        }
    }

    /// Drop every checkpoint and the pinned start. For a machine change or a
    /// rebuild, after which no held snapshot would restore.
    pub fn clear(&mut self) {
        self.checkpoints.clear();
        self.start = None;
        self.used = 0;
    }

    /// Drop everything held at or after `frame`.
    fn truncate_from(&mut self, frame: u64) {
        while let Some(last) = self.checkpoints.back() {
            if last.frame < frame {
                break;
            }
            let dropped = self.checkpoints.pop_back().expect("just observed");
            self.used -= dropped.snapshot.len();
        }
    }

    /// Evict oldest until both limits hold.
    ///
    /// The newest checkpoint is never evicted, so a single snapshot larger
    /// than the whole budget leaves the ring over budget rather than empty.
    /// That is the better failure: a ring holding one checkpoint can still
    /// rewind by one, and a ring holding none has silently turned the feature
    /// off. No board is anywhere near 64 MB, so this is a guard rather than a
    /// case, but an eviction loop that can empty itself is the kind of thing
    /// that is only ever found by the machine that trips it.
    fn evict(&mut self) {
        while self.checkpoints.len() > 1
            && (self.used > self.budget || self.checkpoints.len() > self.depth)
        {
            let dropped = self.checkpoints.pop_front().expect("len > 1");
            self.used -= dropped.snapshot.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A snapshot of a stated size, carrying a position that is deliberately
    /// **not** the frame it gets pushed at.
    ///
    /// The ring orders by the frame its pusher states, not by the one inside
    /// the snapshot, for the reason on [`Checkpoint`]. Giving every snapshot
    /// the same wrong frame means any regression to reading `snapshot.frame()`
    /// collapses the ordering and fails the walk-back tests, rather than
    /// passing because the two happened to agree.
    fn cp(len: usize) -> Snapshot {
        Snapshot::for_test(999, len)
    }

    /// The budget is enforced in bytes, so a fat machine holds fewer entries
    /// than a thin one at the same budget. This is the whole reason the ring is
    /// not a fixed-length array.
    #[test]
    fn a_byte_budget_holds_fewer_fat_checkpoints_than_thin_ones() {
        let budget = 10_000;

        let mut fat = RewindRing::with_limits(budget, REWIND_MAX_CHECKPOINTS);
        for i in 0..50 {
            fat.push(i * 30, cp(2_000));
        }
        let mut thin = RewindRing::with_limits(budget, REWIND_MAX_CHECKPOINTS);
        for i in 0..50 {
            thin.push(i * 30, cp(500));
        }

        assert_eq!(fat.len(), 5, "10,000 bytes holds five 2,000-byte entries");
        assert_eq!(thin.len(), 20, "and twenty 500-byte ones");
        assert!(fat.used_bytes() <= budget, "fat ring is within budget");
        assert!(thin.used_bytes() <= budget, "thin ring is within budget");
    }

    /// Never exceed the budget, checked after every single push rather than
    /// only at the end: an eviction rule that lets the ring spike and then
    /// settle still has the peak resident.
    #[test]
    fn the_budget_holds_after_every_push() {
        let budget = 4_096;
        let mut ring = RewindRing::with_limits(budget, REWIND_MAX_CHECKPOINTS);
        for i in 0..200 {
            ring.push(i * 30, cp(700));
            assert!(
                ring.used_bytes() <= budget,
                "over budget after push {i}: {} bytes",
                ring.used_bytes()
            );
        }
    }

    /// The depth cap is the limit that binds on a machine with a small save
    /// state, and it is what stops the ring hoarding an hour of history.
    #[test]
    fn the_depth_cap_binds_when_the_budget_does_not() {
        let mut ring = RewindRing::with_limits(REWIND_BUDGET_BYTES, 10);
        for i in 0..100 {
            ring.push(i * 30, cp(6_257));
        }
        assert_eq!(ring.len(), 10, "the depth cap binds, not the 64 MB budget");
        assert!(ring.used_bytes() < REWIND_BUDGET_BYTES);
    }

    /// A checkpoint bigger than the whole budget leaves one entry held, not
    /// none. See [`RewindRing::evict`].
    #[test]
    fn one_oversized_checkpoint_is_kept_rather_than_evicting_to_empty() {
        let mut ring = RewindRing::with_limits(1_000, REWIND_MAX_CHECKPOINTS);
        ring.push(0, cp(5_000));
        assert_eq!(ring.len(), 1, "the only checkpoint survives");
        assert_eq!(ring.used_bytes(), 5_000, "and the ring admits it is over");

        ring.push(30, cp(5_000));
        assert_eq!(ring.len(), 1, "the newer one replaces it");
        assert_eq!(ring.checkpoints.back().expect("one held").frame, 30);
    }

    /// **The regression test for the stall.** The head keeps moving while the
    /// key repeats, so a press asks from a frame a little *past* the one it
    /// last landed on, not from that frame exactly.
    ///
    /// The first version of this ring kept the checkpoint it returned, and the
    /// walk-back test below fed it the exact landed frame, which is the caller
    /// nobody wrote. In the frontend the machine ran on for a frame or two
    /// between repeats, "the newest checkpoint before the head" was the one
    /// just landed on, and every press restored it again: the reported frame
    /// never moved. Any fix has to hold with the head drifting.
    #[test]
    fn repeated_presses_walk_back_even_as_the_head_drifts_forward() {
        // One is what the frontend actually does: a rewind steps a single
        // frame to repaint the screen, so the head ends at `landed + 1`. The
        // larger values are the same shape with the machine left running, which
        // is how the bug was first seen.
        for drift in [1u64, 2, 5] {
            let mut ring = RewindRing::with_limits(REWIND_BUDGET_BYTES, REWIND_MAX_CHECKPOINTS);
            for i in 0..10 {
                ring.push(i * 30, cp(100));
            }

            // Start where the newest checkpoint is, as the run loop would.
            let mut head = 270;
            let mut landed = Vec::new();
            for _ in 0..5 {
                let Some((frame, _)) = ring.step_back(head) else {
                    break;
                };
                landed.push(frame);
                head = frame + drift;
            }

            assert_eq!(
                landed,
                vec![240, 210, 180, 150, 120],
                "each press must reach a checkpoint older than the last (drift {drift})"
            );
        }
    }

    /// The same walk with the head parked exactly where it landed, which is
    /// what a paused rewind gives. Both callers have to work.
    #[test]
    fn repeated_presses_walk_back_with_a_parked_head() {
        let mut ring = RewindRing::with_limits(REWIND_BUDGET_BYTES, REWIND_MAX_CHECKPOINTS);
        for i in 0..10 {
            ring.push(i * 30, cp(100));
        }

        let mut head = 270;
        let mut landed = Vec::new();
        while let Some((frame, _)) = ring.step_back(head) {
            landed.push(frame);
            head = frame;
        }

        assert_eq!(landed, vec![240, 210, 180, 150, 120, 90, 60, 30, 0]);
    }

    /// Stepping back walks strictly backward, one checkpoint per call.
    #[test]
    fn step_back_walks_strictly_backward() {
        let mut ring = RewindRing::with_limits(REWIND_BUDGET_BYTES, REWIND_MAX_CHECKPOINTS);
        for i in 0..5 {
            ring.push(i * 30, cp(100));
        }

        // From frame 120 (the newest checkpoint's own frame) the first step
        // goes to 90, not to 120: strictly before.
        assert_eq!(ring.step_back(120).map(|(f, _)| f), Some(90));
        assert_eq!(ring.step_back(90).map(|(f, _)| f), Some(60));
        assert_eq!(ring.step_back(60).map(|(f, _)| f), Some(30));
        assert_eq!(ring.step_back(30).map(|(f, _)| f), Some(0));
    }

    /// Walking back stops at the start of what is held rather than wrapping or
    /// handing back the same checkpoint forever.
    #[test]
    fn step_back_stops_at_the_oldest_checkpoint() {
        let mut ring = RewindRing::with_limits(REWIND_BUDGET_BYTES, REWIND_MAX_CHECKPOINTS);
        ring.push(0, cp(100));
        ring.push(30, cp(100));

        assert_eq!(ring.step_back(30).map(|(f, _)| f), Some(0));
        assert!(
            ring.step_back(0).is_none(),
            "nothing is older than frame 0, so the walk ends"
        );
    }

    /// Stepping back drops the forward history, so resuming from a rewound
    /// point and checkpointing again cannot reach the abandoned branch.
    #[test]
    fn stepping_back_discards_forward_history() {
        let mut ring = RewindRing::with_limits(REWIND_BUDGET_BYTES, REWIND_MAX_CHECKPOINTS);
        for i in 0..5 {
            ring.push(i * 30, cp(100));
        }
        assert_eq!(ring.len(), 5);

        // Frames 0, 30, 60, 90, 120 held; the head is at 120. Stepping back
        // takes 90 out and drops 120 with it: 120 is the abandoned future and
        // 90 is where the machine now is.
        assert_eq!(ring.step_back(120).map(|(f, _)| f), Some(90));
        assert_eq!(ring.len(), 3, "frames 0, 30 and 60 are what is left");
        assert_eq!(ring.used_bytes(), 300, "and the rest is released");

        // Play forward from 90 and checkpoint again: the new branch.
        ring.push(120, cp(100));
        assert_eq!(ring.len(), 4);
        assert_eq!(ring.span_frames(), 120);
    }

    /// A push lands on a frame the ring already holds, because the player
    /// rewound and played the same frames again. The old entry at that frame
    /// goes, rather than the ring holding two.
    #[test]
    fn a_push_at_a_held_frame_replaces_it_and_its_future() {
        let mut ring = RewindRing::with_limits(REWIND_BUDGET_BYTES, REWIND_MAX_CHECKPOINTS);
        for i in 0..5 {
            ring.push(i * 30, cp(100));
        }
        ring.push(60, cp(100));

        assert_eq!(ring.len(), 3, "frames 0, 30 and the new 60");
        assert_eq!(ring.used_bytes(), 300);
        assert_eq!(ring.checkpoints.back().expect("held").frame, 60);
    }

    /// The start of the timeline survives any amount of play, which a bounded
    /// ring cannot promise on its own.
    #[test]
    fn the_pinned_start_outlives_eviction() {
        let mut ring = RewindRing::with_limits(REWIND_BUDGET_BYTES, 4);
        ring.pin_start(0, cp(100));
        for i in 1..50 {
            ring.push(i * 30, cp(100));
        }

        assert_eq!(ring.len(), 4, "the depth cap evicted the rest");
        assert_eq!(ring.start().map(|(f, _)| f), Some(0), "but not the start");
        assert_eq!(
            ring.used_bytes(),
            500,
            "which is counted: four plus the start"
        );
    }

    /// With the start pinned, walking back past the oldest held checkpoint
    /// reaches it rather than stopping short.
    #[test]
    fn step_back_reaches_the_pinned_start_last() {
        let mut ring = RewindRing::with_limits(REWIND_BUDGET_BYTES, 2);
        ring.pin_start(0, cp(100));
        for i in 1..20 {
            ring.push(i * 30, cp(100));
        }

        // Held: frames 540 and 570. Walk back off the end of them.
        assert_eq!(ring.step_back(570).map(|(f, _)| f), Some(540));
        assert_eq!(
            ring.step_back(540).map(|(f, _)| f),
            Some(0),
            "the walk falls through to the pinned start"
        );
        assert!(
            ring.step_back(0).is_none(),
            "and then there is nowhere left to go"
        );
        assert!(ring.is_empty(), "the abandoned checkpoints are gone");
    }

    /// Re-pinning does not double-count, so a rebuild can re-pin as often as
    /// it likes.
    #[test]
    fn re_pinning_the_start_replaces_rather_than_accumulates() {
        let mut ring = RewindRing::with_limits(REWIND_BUDGET_BYTES, REWIND_MAX_CHECKPOINTS);
        ring.pin_start(0, cp(100));
        ring.pin_start(0, cp(250));
        assert_eq!(ring.used_bytes(), 250);
    }

    /// A rebuild clears everything: no snapshot held would restore onto the
    /// new machine.
    #[test]
    fn clear_releases_the_start_too() {
        let mut ring = RewindRing::with_limits(REWIND_BUDGET_BYTES, REWIND_MAX_CHECKPOINTS);
        ring.pin_start(0, cp(100));
        ring.push(30, cp(100));
        ring.clear();

        assert!(ring.is_empty());
        assert_eq!(ring.used_bytes(), 0);
        assert!(ring.start().is_none());
        assert_eq!(ring.span_frames(), 0);
    }

    /// An empty ring answers every question without panicking, since the run
    /// loop asks before it has pushed anything.
    #[test]
    fn an_empty_ring_is_answerable() {
        let mut ring = RewindRing::new();
        assert!(ring.is_empty());
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.used_bytes(), 0);
        assert_eq!(ring.span_frames(), 0);
        assert!(ring.start().is_none());
        assert!(ring.step_back(600).is_none());
    }

    /// The capture hook's test: every interval, and frame 0.
    #[test]
    fn checkpoints_are_due_on_the_interval() {
        assert!(RewindRing::due(0));
        assert!(RewindRing::due(CHECKPOINT_INTERVAL));
        assert!(RewindRing::due(CHECKPOINT_INTERVAL * 7));
        assert!(!RewindRing::due(1));
        assert!(!RewindRing::due(CHECKPOINT_INTERVAL - 1));
    }

    /// The shipping limits are the ones the survey chose.
    #[test]
    fn the_shipping_limits_match_the_survey() {
        let ring = RewindRing::new();
        assert_eq!(ring.budget, 64 << 20);
        assert_eq!(ring.depth, 120);
        assert_eq!(
            REWIND_MAX_CHECKPOINTS as u64 * CHECKPOINT_INTERVAL / 60,
            60,
            "the depth cap is 60 seconds of history at 60 Hz"
        );
    }

    /// A depth of zero is a disabled feature rather than a configuration.
    #[test]
    fn a_zero_depth_still_holds_one() {
        let mut ring = RewindRing::with_limits(REWIND_BUDGET_BYTES, 0);
        ring.push(0, cp(100));
        ring.push(30, cp(100));
        assert_eq!(ring.len(), 1);
    }
}
