# Design: Checkpoint Rewind

> **Status: done**, verified at the window on 2026-12-22. `Shift+F4` rewinds a
> checkpoint at a time; held, it scrubs. A bounded ring of `save_state()`
> checkpoints in the
> frontend, so a player can undo a recent mistake. Granularity is the checkpoint
> interval, **not** one frame.
>
> Split out of an earlier `deterministic-timeline` draft that bundled this with
> an input-movie format. The two share no types, no traits and no crates (this
> is `phosphor-script` plus a binding in `phosphor-frontend`, that is
> `phosphor-harness` plus `phosphor-disasm`), so they are separate epics. See
> [`input-movie.md`](input-movie.md) for the other half and for the one
> interaction between them.

## Context

The only way to revisit a past moment today is `F5` reset plus re-running. At
60 Hz that is tens of seconds to get back through a self-test and attract loop
before play even starts, so a misjudged jump in Marble Madness or a cheap death
in Robotron costs the whole session.

This is a **player affordance**, in the spirit of a fighting game's training
mode. It is deliberately *not* pitched as a debugging tool: the debugger already
has stepping, breakpoints, watchpoints and a 4096-event trace ring, and a
checkpoint ring adds nothing to that story.

The machinery it needs already exists and is already tested, and it is worth
being exact about *what* is tested.
`machines/tests/save_state_tests.rs` and `harness/tests/save_state_rom_test.rs`
prove that several machines with different histories, all loading the same
snapshot, then behave identically: **restore against restore**. They
deliberately do not compare a restore against the machine the snapshot was taken
from. That file's own header says why: the CPU cores exclude their
mid-instruction temporaries from the save format (`#[save_skip]`), so a restored
machine resumes at an instruction boundary while the machine it was saved from
does not.

`phosphor-emulator-ltu8` measured the gap. On Skyhook a save, a load and one
frame end four clocks off a straight run, and that issue says in so many words
that snapshots cannot serve as an exact rewind.

Restore against restore is nevertheless the whole of what a player needs: two
rewinds to the same checkpoint give the same game, and four clocks are not
perceptible. So this epic adds no new determinism obligations, and the reason it
adds none is a bounded one. It is a claim about *this* use, not a license to
reuse the ring where a cycle is the unit of account. See [Why this stays out of
script and MCP](#why-this-stays-out-of-script-and-mcp).

## Goals

1. Let a player step back through recent play and resume from there.
2. Bounded, predictable memory cost across a roster with very different
   save-state sizes.
3. No cost when not rewinding beyond one `save_state()` per checkpoint interval.
4. Change no machine, no board and no core trait.

## Non-goals

* **Frame-accurate seek.** See below.
* Branching or persistent history.
* Debugging use. That is the debugger's job, and the debugger's way back is
  already better: see [Why this stays out of script and
  MCP](#why-this-stays-out-of-script-and-mcp).
* Rewinding across a machine change or a `SAVE_VERSION` change.

## What it is, honestly

A ring of `save_state()` checkpoints. Holding Rewind steps backward through
them; releasing resumes live from the checkpoint reached. Forward history past
that point is discarded, like a tape.

```text
timeline:  ──●────●────●────●────●──▶  live head
                            ↑ hold Rewind walks back, checkpoint by checkpoint
                              release → resume live, forward history dropped
```

**Granularity is the checkpoint interval.** An earlier draft called this
"frame-accurate rewind" and listed frame granularity as a goal while specifying
60-frame checkpoint jumps with no resimulation; those cannot both be true, and
the honest description is the one above.

Frame-accurate seek *is* achievable later — load the nearest checkpoint and
replay an input movie forward to the target frame — but that requires a movie to
always be recording, which it is not during normal play. It is a possible
follow-on once [`input-movie.md`](input-movie.md) exists, and explicitly not
this design.

## Sizing

Budget the ring in **bytes and entries both**. An earlier draft of this section
said bytes and not entries; the survey below is what corrected it.

A Williams save state is about 50 KB — `save_state` writes VideoRam (48 KB),
16 palette bytes, CMOS, sound RAM and optional SRAM, and no ROM
(`machines/src/williams/board.rs:750-769`). But that is a per-board number, and boards
carrying large persisted pixel buffers will differ substantially. A fixed entry
count alone would give one machine a generous history and another an unbounded
memory footprint.

### What the survey found

Phase 1 is done: `machines/tests/save_state_tests.rs`,
`save_state_sizes_are_surveyed_and_stay_in_band`. Fifty-seven machines, blank
ROMs, largest of six samples between frames 30 and 80.

| Machine | Bytes | Per 64 MB | History at 30 frames |
|---|---|---|---|
| `roadrunner` | 1,084,022 | 61 | 30.5 s |
| `marblemadness` | 1,083,038 | 61 | 30.5 s |
| `skyhook` | 1,083,032 | 61 | 30.5 s |
| `irobot` | 156,791 | 428 | 3.6 min |
| `toobin` | 72,791 | 921 | 7.7 min |
| `joust` | 54,229 | 1,237 | 10.3 min |
| `pacman` | 6,257 | 10,725 | 89 min |
| `lunarlander` | 4,943 | 13,576 | 113 min |

Mean 76,602 bytes. The three Atari System 1 boards are 219 times Lunar Lander,
because they map a 1 MB cartridge-RAM window at `900000-9FFFFF` and the region
is sized to it.

**A save state is not a fixed size.** Its length jitters inside a narrow band,
by up to 120 bytes on Gyruss and tens of bytes on most of the roster, and the
whole of it is audio resamplers: `Ay8910.channel_resamplers` moves between 1,278
and 1,314 bytes, `VotraxSc01.resampler` between 422 and 434, and the board total
moves by exactly as much. Gyruss is the widest band because it has five AYs.
This is a band, not growth: the figures go down as often as up, which is why the
test samples six times and bounds the spread rather than asserting a constant.
It does not affect the accounting, since the ring sums each checkpoint's own
length, and the test exists so that a machine whose length really does follow
the run gets noticed rather than quietly widening the band.

### What a checkpoint costs in time

The survey measured size; `phosphor-bench --checkpoint 30` measures the time,
and the answer is that goal 3 holds. Release build, 600 frames, 7 reps, fastest
reported:

| Machine | One checkpoint | Amortized | Emulation | Size |
|---|---|---|---|---|
| `marblemadness` | 2.018 ms | 0.067 ms/f | 5.511 ms/f | 1058 KB |
| `roadrunner` | 2.060 ms | 0.069 ms/f | 3.476 ms/f | 1059 KB |
| `irobot` | 0.295 ms | 0.010 ms/f | 2.255 ms/f | 154 KB |
| `joust` | 0.102 ms | 0.003 ms/f | 1.810 ms/f | 53 KB |
| `qbert` | 0.056 ms | 0.002 ms/f | 2.645 ms/f | 27 KB |
| `pacman` | 0.015 ms | 0.000 ms/f | 1.483 ms/f | 7 KB |

Read the first column for whether a player can feel it and the second for what
the feature costs to leave on. On the worst board a checkpoint is **2 ms on one
frame in thirty**: that frame costs about 5.5 ms against a 16.67 ms budget at
60 Hz, so it does not come close to a dropped frame. Amortized it is 0.07 ms a
frame, which is 0.4% of the budget and about 2% of what that board already
spends emulating. Everything else is an order of magnitude cheaper.

So `CHECKPOINT_INTERVAL` stays at 30 and no board needs an exception. The figure
to re-measure is the first column, and only if `save_state` changes shape or a
board arrives with a larger window than System 1's megabyte.

Two notes on the measurement. The reported size matches the ROM-less survey to
the kilobyte (1058 KB against 1,083,038 bytes), which is worth having: the
survey runs on blank ROMs and this run booted the real set, so the two agree
about what a board saves. And the two System 1 boards showed a 35% to 46% run to
run spread in their *emulation* column where every other board was inside 2%.
That is not the checkpoint, whose own figure held within 3% across three runs,
and it predates this flag.

### The sizing decision

**A byte budget alone is the wrong shape**, and the survey is what shows it. At
64 MB the budget binds on four machines and nothing else: Road Runner gets 30.5
seconds of history, and Lunar Lander gets 113 minutes. Nobody wants 113 minutes
of undo, and holding it means a long session sits at the full 64 MB to store
attract mode from an hour ago.

So the ring takes **two** limits, and evicts on whichever binds first:

```rust
const REWIND_BUDGET_BYTES: usize = 64 << 20;  // bounds the fat boards
const REWIND_MAX_CHECKPOINTS: usize = 120;    // 60 s at CHECKPOINT_INTERVAL
const CHECKPOINT_INTERVAL: u32 = 30;          // ~0.5 s at 60 Hz
```

What that costs, worst case per machine: Road Runner is byte-bound at 61
checkpoints and 64 MB; Joust is depth-bound at 120 checkpoints and 6.5 MB;
Pac-Man is depth-bound at 751 KB. History is a uniform 60 seconds everywhere
except the three System 1 boards, which get 30.

Two things deliberately not done. The interval does **not** vary per machine:
granularity a player can feel should not depend on which game is loaded, and
the depth cap is what equalizes the history instead. And the budget stays at 64
MB rather than the 128 MB that would buy System 1 the full 60 seconds too, on
the grounds that a quarter of a gigabyte of resident undo buffer is not a
default to impose; raising it is a one-line change if 30 seconds proves short on
those three boards.

```rust
// phosphor-script, beside Snapshot: SDL-free, unit-tested
struct Checkpoint {
    frame: u64,
    snapshot: Snapshot,
}

pub struct RewindRing {
    checkpoints: VecDeque<Checkpoint>,
    /// Exempt from eviction; see "Pin the start" below.
    start: Option<Checkpoint>,
    budget: usize,
    depth: usize,
    used: usize,
}
```

`phosphor_script::Snapshot` carries the machine's bytes, the machine id, `frame`
and `frame_tick`, and its `len()` is documented as "what a caller keeping a ring
of these budgets against" (`tools/script/src/session.rs:120-124`). The ring is
the one piece that type was built to be held in and did not yet have.

A `Checkpoint` pairs a snapshot with **the frame its pusher counts it at**, and
that pairing is not redundant. An earlier draft of this section said there was no
need for the struct because the snapshot already knows its frame; wiring phase 3
showed that wrong. A `Snapshot` carries the position of the *session* it came
from, and a caller need not be advancing that session's counter: the SDL frontend
calls `machine.run_frame()` directly and keeps its own frame number
(`debug_state.frame_count`), so every snapshot it takes reports frame 0, and a
ring ordered by that collapses to one entry. The snapshot's own position is still
what a restore moves, and is still right for a caller that drives the session.
The ring simply does not assume the two agree.

All three tunables are global, not per machine.

## Frontend integration

The *binding* is frontend-local; the ring is not, and an earlier draft of this
section had that wrong. It said rewind needs only `machine.save_state()`,
`machine.load_state()` and the frontend's own frame counter, and that it does
not need `Harness`, citing a grep of `frontend/src`. The grep is still literally
true and the conclusion no longer is: `frontend/src/emulator.rs:567` owns the
machine as an `Rc<RefCell<DebugSession>>`, so the frontend already holds a
`Harness` transitively, and with it `DebugSession::snapshot` and `restore`.

Use them. A bare `load_state` moves the machine and leaves the clock wherever it
got to, which is the desynchronization `DebugSession::restore` exists to prevent:
it restores the frame counter and `frame_tick` together and re-points a bound
movie's cursor (`tools/script/src/session.rs:1604-1621`). Writing the pair afresh
in `frontend/src/rewind.rs` would reintroduce a bug that is already fixed one
crate down.

Scheduled input needs no special handling. `Harness::apply_scheduled_input`
matches on `self.frame == p.at` against a table it retains
(`harness/src/harness.rs:427-441`), so a press scheduled for a frame the rewind
went behind fires again on the way forward, which is what a replaying timeline
wants. (`snapshot-call-oracle.md:552` still says a snapshot must capture that
table. The shipped one does not, and does not need to, for this reason.)

* **Capture**: after each frame, if `RewindRing::due(frame)`, `push` a
  checkpoint. The ring evicts for itself, on both limits.
* **Pin the start.** At frame 0 of a fresh boot, `pin_start` rather than
  `push`. An earlier draft of this list said to push at frame 0 "so
  rewind-to-start always exists", which a bounded ring cannot deliver: with a
  120-checkpoint cap the frame-0 entry is evicted a minute into play, and
  rewind-to-start would stop working exactly when a player had been playing
  long enough to want it. `pin_start` holds one snapshot outside the ring,
  exempt from eviction, which costs at most 1.06 MB and buys back the whole
  motivating case in the Context section: reaching the start without an `F5`
  and a self-test.
* **Rewind**: `HostAction::Rewind` on `Shift+F4`, where MAME puts its rewind
  step. Each press steps back one checkpoint, restores it, sets the frontend's
  frame counter to the checkpoint's frame, and truncates the ring past it.
  **The hold is SDL's key autorepeat**, which settles the open question this
  design carried: held down, the OS repeats the press and the machine scrubs
  backward a checkpoint at a time, so there is no key-up edge to track and no
  repeat timer to write. `FrameAdvance` already works exactly that way, which
  is the precedent. The default is `Shift+F4` rather than the `R` the draft
  proposed, because `R` is MAME's rotate and the shifted function key was
  already reserved here for this.
* **Several repeats in one batch are one restore.** The command is queued like
  every other hotkey, and the drain counts the repeats rather than applying
  them; the loop then walks back that many checkpoints and restores once. Four
  repeats are one restore of the fourth checkpoint back, not four restores of
  1.06 MB each.
* **A rewind runs one frame, then holds.** Both halves of that were found by
  testing at the window, in two passes.

  Holding matters because a machine that runs on between one key repeat and the
  next runs forward through the history the player is trying to look at, and
  there is no key-up edge to resume on: the repeat is SDL's autorepeat, not a
  held-key timer. The player resumes with the pause key, which the notice names
  from the live bindings. MAME's rewind works from a pause for the same reason.

  **Holding outright was wrong, though, and the reason is worth knowing: these
  boards draw per-scanline during `run_frame`, and `render_frame` copies the
  finished buffer rather than drawing it.** Restoring machine state therefore
  repaints nothing. A rewind that only held left the screen showing the picture
  from before the jump, so the player could see where they had landed only
  after resuming, which is useless for aiming a rewind. One frame from the
  restored state repaints it, and `RunMode::StepFrame` re-holds on its own, so
  a held key animates the scrub.

  That single frame is also why `step_back` must remove what it returns. The
  head ends at `frame + 1`, so a ring that kept the checkpoint at `frame` would
  hand it straight back on the next press.

  Capture is gated on a frame having run, and the stepped frame lands at
  `frame + 1`, which is never on the interval, so nothing is captured
  mid-scrub.
* **Resync after load.** `input::resync` must run after every restore. Its
  own doc comment states the requirement: a state load "rewrite[s] the machine's
  port bits with no corresponding key event"
  (`frontend/src/input.rs:700-710`), so without it a direction held across a
  rewind goes dead until the player releases and re-presses it.
* **Feedback** is a `Notices` line: the frame landed on and the seconds of
  history held, so the granularity is visible rather than surprising, plus a
  distinct line for each of the two ways a press can do nothing ("nothing
  recorded yet" against "at the oldest checkpoint"). Those two matter because
  silence is otherwise indistinguishable from a key that is not working.

* **Overlay**, beside that notice and for a different job. `REWIND frame 1110
  (18.0 s held)` stands over the picture for as long as the machine stays held
  at the rewound point, and goes when it runs again. The notice confirms the
  action and is right to fade after 2.5 s; a player *aiming* a rewind needs the
  position in front of them the whole time, which is what the draft meant by an
  overlay and what a fading line cannot do.

  It stacks with the movie counter through the same composer, above the
  machine's own stats, and like the movie counter it is not gated on the FPS
  toggle: somebody scrubbing needs to see where they are whether or not they
  asked for a frame counter. The two can never both be up, since a rewind is
  refused for the whole of a take.
* **Guards.** Refused while a movie is recording or replaying, in the same
  `enable` arms that refuse a state load, and refused while the debug socket is
  attached. See the Phasing notes for why the socket is a refusal rather than a
  reconciliation.

## What rewind does not restore

Host wall clock and audio transport. The frame pacer resumes from
`Instant::now()`; the SPSC ring keeps draining and will briefly hold or drop
samples across the jump. Neither is in `Saveable` and neither should be — the
model stores *machine* time, not host time.

The ring is **not persisted**. It is volatile session state; persisting it would
bloat `state.toml` with binary blobs valid for exactly one `SAVE_VERSION`.

## Why this stays out of script and MCP

The ring is a player affordance and stays one. The reason is not taste, it is
the Context section's four clocks, and it is worth writing down because "rewind
for the debugger too" is the obvious next thought and is wrong.

A debugger trades in exact positions. The engine's way back is already a replay:
it logs every input as `(frame, event)` and `run_to_frame {n}` rebuilds from a
cold boot and replays to `n` (`mcp-server.md:118-125`). `mark` plus
`run_to_frame {marker}` lands on an exact cycle, replaying whole frames and then
stepping (`tools/debugger/src/engine.rs:1901-1923`). That is *more* exact than a
checkpoint, not less, and `mcp-server.md:463` already records the non-goal with
the same cause this document now cites:

> No rewind, no snapshot ring, no save-state format change. (`.4` found that
> saves are not exact mid-instruction, which rules snapshots out as a way back
> until the CPU cores save their in-flight state.)

Note what follows for the frame-accurate seek listed above as a possible
follow-on. It needs a movie to always be recording, which never happens during
play but is exactly what the engine does, so the debugger *already has* the
feature this document defers. Adding a ring there would put a coarser and less
exact way back beside a finer and exact one.

The one shape a ring could legitimately take on that surface is a **cache for
`run_to_frame`**: restore the nearest checkpoint taken on the same log instead
of rebuilding from power-on, turning a replay of `n` frames into a replay of
`n - m`. It changes no meaning and needs no new tool, which is what makes it
safe, and `mcp-server.md:124` anticipates it as "a later speed-up if replay to
the frames that matter proves slow". It is blocked on `phosphor-emulator-ltu8`
and not on this epic: until the cores serialize their in-flight state, the cache
would quietly make `run_to_frame` inexact, which is worse than slow.

A script wanting a ring today needs no Rust at all. `snapshot`, `restore`,
`frame`, `frame_tick` and `len` are all registered already
(`tools/script/src/rhai_api.rs:682-711`), so the ring is a dozen lines of Rhai
over them, and a `RewindRing` in `phosphor-script` is that pattern promoted
rather than a new capability.

## Interaction with input movies

[`input-movie.md`](input-movie.md) is a separate epic and neither blocks the
other. The only overlap is that a rewind mid-take would break a movie's "flat
forward trace from reset" invariant.

**v1 rule: rewind is disabled while a recording is armed.** One guard, added by
whichever epic lands second. Truncating an in-progress movie to the checkpoint
frame is the obvious later refinement — and because a rewind lands exactly on a
checkpoint boundary, that truncation is exact when someone wants it.

## Testing

In the ring's own `#[cfg(test)]` in `phosphor-script`, over real `Snapshot`s
taken from `test_support::stub_session`, which the crate already has:

* byte-budget eviction — a ring fed oversized states holds fewer entries and
  never exceeds the budget;
* checkpoint selection walks strictly backward and stops at frame 0;
* truncate semantics — resuming discards forward history;
* a checkpoint is always present at frame 0 after reset.

All four are in, plus: the budget holds after *every* push rather than only at
the end, the depth cap binds where the budget does not, a push onto a held frame
replaces it and its future, the pinned start outlives eviction and is reached
last by a walk back, re-pinning does not double-count, and an empty ring answers
every question without panicking. One guard is there for a case no board
reaches: a checkpoint larger than the whole budget leaves the ring holding one
entry and over budget, rather than evicting itself to empty and turning the
feature off in silence.

**The test that was missing, and what it cost.** Those walk-back tests fed
`step_back` the exact frame it had just returned, which is the caller the
design imagined and not the one that got written: in the run loop the machine
keeps running between one key repeat and the next, so a press asks from a frame
slightly *past* the last landing. The ring kept the checkpoint it handed out, so
"the newest checkpoint before the head" was that same one again, and in the
window every press restored the same frame. The log read `Rewound to frame
1110` forty times over.

`step_back` now **removes** the checkpoint it returns, which keeps the ring's
newest entry strictly behind the head however far the head has drifted, and the
regression test walks back with a head that advances two frames after each
press. Nothing is lost by removing it: it is where the machine now is, so it is
the one checkpoint a rewind can never want.

The general lesson is worth more than the fix. A unit test that stands in for a
caller encodes an assumption about that caller, and this one encoded the
assumption the bug was hiding in, so it passed and kept passing while the
feature did not work at all. Where a test simulates its caller, make it simulate
the caller's *inconvenient* behavior.

Beyond unit tests, the property rewind relies on is restore against restore, and
`save_state_tests.rs` and `save_state_rom_test.rs` already cover it. Do not add a
test comparing a rewind against a machine that ran straight through: it would
fail, for the reason in the Context section, and the failure would be
`phosphor-emulator-ltu8` rather than anything this epic did.

Manual acceptance, **still outstanding**: rewind during play on a Williams
machine (large save state, a CMOS fixture, and two CPUs) and on Tempest (analog
control, so the `resync` path matters), confirming input stays live across the
jump. Nothing automated covers the wiring, because the run loop needs SDL and a
window; what the tests cover is the ring, the guards, and the drain's counting of
repeats. Two things to watch for that only a person at the window can see:

* whether a held `Shift+F4` scrubs at a usable rate, since the interval is the
  OS's key-repeat setting rather than ours;
* what the audio does across the jump. The transport keeps draining and will
  briefly hold or drop samples, and whether that wants one of the fade ramps it
  already has is the open question below.

## Phasing

1. **Save-state size survey.** Done, as
   `save_state_sizes_are_surveyed_and_stay_in_band` in
   `machines/tests/save_state_tests.rs`. See [What the survey
   found](#what-the-survey-found) for the numbers and the depth cap they forced.
2. **`RewindRing` in `phosphor-script`.** Done, in `tools/script/src/rewind.rs`
   beside `Snapshot`, with the three constants and sixteen unit tests. No
   wiring, and nothing in `phosphor-frontend` yet.
3. **Wiring.** Done: `HostAction::Rewind` on `Shift+F4`,
   `SessionCommand::Rewind`, the capture hook after each executed frame, the
   restore serviced by the loop, `resync` after it, the pinned start taken at
   boot and after every rebuild, the ring cleared by a rebuild, and the two
   guards. The settings panel and the key legend both iterate
   `host_keys::DEFAULTS`, so the action appears in each with no code of its own.

Phase 3 had two obligations that only existed because the debug socket shipped
after this document was first written. Both were quiet failures rather than loud
ones, and both are resolved the same way: **rewind is refused while the socket is
attached.**

* **Telling an attached engine** that the timeline moved is what
  `frontend/src/debug_attach.rs:229` exists for, and a rewind that skipped it
  would leave an agent's `run_to_frame` claiming to be exact about a timeline the
  player moved underneath it.
* **Which frame counter moves** has a real answer and it is not the obvious one.
  The frontend keeps `debug_state.frame_count` for its own UI and breakpoints;
  the engine's timeline is the *session's* count
  (`tools/debugger/src/engine.rs:1012`). Rewinding the session's counter under an
  attached engine puts `Engine::cursor` ahead of the machine, which is
  `phosphor-emulator-restore-cursor-d56m`.

Refusing is the better trade than reconciling the two: the attached case has a
better way back already (`run_to_frame`), so the feature being off there costs
the player nothing, and the error message says exactly that. Reconciling could
only be justified once the cursor bug is fixed, and even then it would be work in
service of a worse mechanism.

The same refusal covers a movie: recording or replaying both reject a rewind, in
the `enable` arms that already reject a state load.

Phase 1 is still worth running on its own even if the rest waits. It is a
five-line test, and although the roster's worst case is now known (see Sizing)
the shape of the rest of the spread is not.

## Open questions

* ~~**Checkpoint interval.**~~ Settled by the survey: 30 frames, with a
  120-checkpoint depth cap beside the 64 MB budget. The remaining judgment call
  is whether 30 seconds of history on the three Atari System 1 boards is short
  enough to want a larger budget, and that is answerable only by rewinding on
  one.
* ~~**Cost of a checkpoint on the fat boards.**~~ Measured, and affordable. See
  below.
* ~~**Hold vs. toggle.**~~ Settled, and the question turned out to be the wrong
  one. SDL's key autorepeat makes a held `Shift+F4` scrub backward with no
  key-up edge and no repeat timer, so the hold cost nothing to have and the
  binding model needed no change. The repeat rate is the OS's, which is a
  consequence worth knowing: a player with key repeat turned off gets a step per
  press, which is MAME's behavior and is a reasonable floor.
* ~~**Gamepad.**~~ Bindable now. `HostChord` grew a `Pad` arm, so any host
  action can sit on a controller button, set from the settings panel.

  No action *defaults* to a pad, which is the part worth stating: an action
  holds exactly one chord, so giving rewind a pad button by default would take
  `Shift+F4` away from it. The arm exists so a player holding a controller can
  choose, since reaching for the keyboard mid-game is the thing a rewind is
  meant to save them from.

  A pad chord has no modifier to hide behind, so unlike a shifted key it always
  shadows a machine bound to the same button. `conflicts` reports that at launch
  beside the keyboard shadowing it already reported, which matters most on a
  cabinet whose pad is the player's only control.
* **Audio across a jump.** The ring will hold or drop briefly on `load_state`.
  Whether that wants a short fade — the transport already has fade-in/fade-out
  ramps — is a question for the first person to hear it.

## References

* Property this relies on (restore against restore, and the header saying why
  it is only that): `machines/tests/save_state_tests.rs:34-40`,
  `harness/tests/save_state_rom_test.rs`.
* Why it is only that: `phosphor-emulator-ltu8`, which measured four clocks on
  Skyhook and names the `#[save_skip]` fields responsible.
* Save-state sizes: `machines/src/williams/board.rs:750-769` (about 50 KB), and
  `snapshot-call-oracle.md:701-705` (1,083,032 bytes on Atari System 1).
* The ring's building block: `phosphor_script::Snapshot` and
  `DebugSession::snapshot`/`restore`, `tools/script/src/session.rs:92-144` and
  `:1604-1621`; registered for Rhai at `tools/script/src/rhai_api.rs:682-711`.
* Why the debugger does not get one: [`mcp-server.md`](mcp-server.md), "Going
  back is replay" (`:118-125`) and the non-goal at `:463`.
* The other precondition for a `run_to_frame` cache:
  `phosphor-emulator-restore-cursor-d56m`, a cursor left ahead of the machine by
  `Engine::restore`.
* Resync-after-state-load requirement: `frontend/src/input.rs:700-710`.
* Telling an attached engine: `frontend/src/debug_attach.rs:218` and `:229`.
* Companion epic: [`input-movie.md`](input-movie.md).
