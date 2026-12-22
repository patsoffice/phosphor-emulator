# Design: Checkpoint Rewind

> **Status: proposed.** A bounded ring of `save_state()` checkpoints in the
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

Budget the ring in **bytes, not entries**.

A Williams save state is about 50 KB — `save_state` writes VideoRam (48 KB),
16 palette bytes, CMOS, sound RAM and optional SRAM, and no ROM
(`machines/src/williams.rs:750-769`). But that is a per-board number, and boards
carrying large persisted pixel buffers will differ substantially. A fixed entry
count would give one machine a generous history and another an unbounded memory
footprint.

How substantially has since been measured. An Atari System 1 save is
**1,083,032 bytes** on Skyhook, because the board maps a 1 MB cartridge-RAM
window at `900000-9FFFFF` and the region is sized to it
(`snapshot-call-oracle.md:701-705`, measured 2026-12-18). That is twenty times
the Williams figure, and it is the number the budget has to survive: at 64 MB
and a 30-frame interval it buys about 59 checkpoints, so roughly 30 seconds of
history, where Williams is limited by nothing. The spread is the whole argument
for budgeting in bytes, and the survey now starts with its worst case known.

```rust
// phosphor-script, beside Snapshot: SDL-free, unit-tested
const REWIND_BUDGET_BYTES: usize = 64 << 20;
const CHECKPOINT_INTERVAL: u32 = 30;   // ~0.5 s at 60 Hz, see below

pub struct RewindRing {
    checkpoints: VecDeque<Snapshot>,
    budget: usize,
    used: usize,
}
```

There is no `Checkpoint` struct because there does not need to be one.
`phosphor_script::Snapshot` already carries the machine's bytes, the machine id,
`frame` and `frame_tick`, and its `len()` is documented as "what a caller keeping
a ring of these budgets against" (`tools/script/src/session.rs:120-124`). The
ring is the one piece that type was built to be held in and does not yet have.

A machine with a compact save state gets a long history; a fat one gets a
shorter history rather than blowing the budget. Both tunables are global, not
per machine.

**Measure before fixing the interval.** A registry-driven test reporting
`save_state().len()` for every machine costs almost nothing and turns
`CHECKPOINT_INTERVAL` from a guess into a decision — it sets how many seconds of
history the budget buys on the worst machine, and whether ~0.5 s is the right
trade against `save_state()` call cost. This is Phase 1.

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

* **Capture** — after each frame, if `frame % CHECKPOINT_INTERVAL == 0`, push a
  checkpoint and evict oldest until within budget. Also push at frame 0 after
  `reset()`, so rewind-to-start always exists.
* **Rewind**: `HostAction::Rewind` as a *hold* binding (default `R` / `Pad
  Back`). While held, step back one checkpoint per repeat interval, `restore`
  it, and truncate the ring past it. `DebugSession::restore` moves the frame
  counter and `frame_tick` with the machine, so there is no separate "set the
  frame counter" step; which counter the frontend's own UI follows is the
  Phasing section's second obligation.
* **Resync after load.** `input::resync` must run after every restore. Its
  own doc comment states the requirement: a state load "rewrite[s] the machine's
  port bits with no corresponding key event"
  (`frontend/src/input.rs:700-710`), so without it a direction held across a
  rewind goes dead until the player releases and re-presses it.
* **Overlay** — show the rewound-to frame and the seconds of history held, so
  the granularity is visible rather than surprising.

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

Beyond unit tests, the property rewind relies on is restore against restore, and
`save_state_tests.rs` and `save_state_rom_test.rs` already cover it. Do not add a
test comparing a rewind against a machine that ran straight through: it would
fail, for the reason in the Context section, and the failure would be
`phosphor-emulator-ltu8` rather than anything this epic did.

Manual acceptance: rewind during play on a Williams machine (large save state, a
CMOS fixture, and two CPUs) and on Tempest (analog control, so the `resync` path
matters), confirming input stays live across the jump.

## Phasing

1. **Save-state size survey** — a registry-driven test reporting
   `save_state().len()` per machine; pick `CHECKPOINT_INTERVAL` from it.
2. **`RewindRing` in `phosphor-script`**, beside `Snapshot`, plus unit tests. No
   wiring, and nothing in `phosphor-frontend` yet.
3. **Wiring**: capture hook in the frame loop, `HostAction::Rewind`,
   `resync`-after-load, the debug-socket guards below, settings-panel entry,
   overlay readout.

Phase 3 has two obligations that only exist because the debug socket shipped
after this document was first written, and both are quiet failures rather than
loud ones.

* **Tell an attached engine.** `frontend/src/debug_attach.rs:218` already marks
  the timeline unreplayable when a save state is loaded, and `note_unreplayable`
  (`:229`) is the hook. A rewind that skips it leaves an agent's `run_to_frame`
  claiming to be exact about a timeline the player moved underneath it.
* **Say which frame counter moves.** The frontend keeps
  `debug_state.frame_count` for its own UI and breakpoints, while the engine's
  timeline is the *session's* count (`tools/debugger/src/engine.rs:1012`).
  Rewinding the session's counter under an attached engine puts `Engine::cursor`
  ahead of the machine, which is its own bug (see References).

The mutual-exclusion guard therefore covers an attached debug socket serving a
call as well as an armed recording.

Phase 1 is still worth running on its own even if the rest waits. It is a
five-line test, and although the roster's worst case is now known (see Sizing)
the shape of the rest of the spread is not.

## Open questions

* **Checkpoint interval.** Decided by the Phase 1 survey, not up front. The
  question it has to answer is now specific: 64 MB at 30 frames buys about 30
  seconds on an Atari System 1 board, so is that enough history, or does the
  interval widen on the boards with a megabyte-scale save?
* **Hold vs. toggle.** Hold is the proposal. Toggle is cheaper on a gamepad but
  collides with the existing pause chord; hold first, toggle is one binding
  change if it proves awkward.
* **Audio across a jump.** The ring will hold or drop briefly on `load_state`.
  Whether that wants a short fade — the transport already has fade-in/fade-out
  ramps — is a question for the first person to hear it.

## References

* Property this relies on (restore against restore, and the header saying why
  it is only that): `machines/tests/save_state_tests.rs:34-40`,
  `harness/tests/save_state_rom_test.rs`.
* Why it is only that: `phosphor-emulator-ltu8`, which measured four clocks on
  Skyhook and names the `#[save_skip]` fields responsible.
* Save-state sizes: `machines/src/williams.rs:750-769` (about 50 KB), and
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
