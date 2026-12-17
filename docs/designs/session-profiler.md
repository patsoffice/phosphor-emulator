# Design: Session Profiler: function-level cycle accounting over a movie replay

> **Status: draft for iteration.** Nothing here is implemented. The mechanism
> is specified against the current tree (`disasm trace` cycle loop,
> `MoviePlayer::deliver`, `phosphor-symbols`); open questions are flagged at
> the end rather than assumed.

## Context

Optimizing a C reimplementation of Marble Madness needs a ranked list of
where the build spends its time across real gameplay. The existing
instruments cannot produce it:

* `ab_cycles`-style script stepping pairs calls by index, so it needs the
  two runs in phase; drift breaks pairing entirely.
* Census-style entry breakpoints retire an address after 40 hits (the
  `$2893C` case fired 1,499 times), which is correct for coverage and fatal
  for accounting.
* Script stepping (`m.step()` per cycle) cannot scale to a 13,435-frame
  movie, roughly 1.6 billion 68010 cycles.

What is needed is exact per-routine totals over one full replay: total
cycles, self versus inclusive time, and call counts, with interrupts
attributed to their handlers. Drift is irrelevant because there is no
comparison inside the tool; the movie is only an input driver, and replay
determinism means one run suffices.

## Goals

1. Rank every routine by total cycles (and share of the frame budget) over a
   full movie replay, in one pass at near-native replay speed.
2. Report self time and inclusive time plus call counts for each routine.
3. Attribute interrupt time to handlers, never to the interrupted function.
4. Stay report-only: exit 0, no thresholds, machine-readable output for a
   separate summary step. Never in the landing path.
5. Change neither the game nor the scripting layer; reuse the confirmed
   instruction-boundary stream the trace loop already produces.
6. Compose with `--no-verify`: profiling a development-build ROM against a
   reference-recorded movie must work.

## Non-goals

* Correctness or cross-build comparison inside the tool. Per-routine ratios
  stay with check-cycles; joining runs stays with the consumer's summary
  step.
* Sound CPUs at first: the profiled CPU is selectable, but the rollout
  covers the main 68k first and the sound CPU second. The mechanism is
  CPU-agnostic by construction; see Per-CPU classification.
* Recognizing tail-call `JMP`s, computed jumps, or trap-based calls as
  calls. Documented blind spot; see Limits.
* A live or in-session profiler UI.
* Video, audio, or frame output. The report is the only artifact.

## Substrate (already in the tree)

* **Tick driver** (`tools/disasm/src/trace.rs`, `run_cycle_loop`): drives
  `debug_tick()` once per cycle, applies scheduled input at frame
  boundaries, and confirms each boundary through the `Provisional`
  mechanism (`debug_servicing_interrupt`), so a reported boundary is an
  instruction that actually executed. Boundaries carry frame and cycle
  stamps, so the delta between consecutive confirmed boundaries on one CPU
  is exactly that instruction's cost. No new cycle accounting is needed.
* **Disassembly at the boundary** (`core/src/cpu/disasm.rs`,
  `DisassembledInstruction`): `mnemonic`, `byte_len`, `bytes`, and
  `target_addr`. The accumulator needs only the raw bytes for
  classification (see Per-CPU classification); full disassembly is for
  human-readable output, not for the hot path.
* **Movie input** (`harness/src/movie.rs`, `MoviePlayer::deliver`, called per
  frame by `Harness::run_frame`): the profiler loop applies the same call at
  its own frame boundaries instead of scripted presses.
* **Symbols** (`tools/symbols`, ELF and DWARF readers): function names and
  addresses from the game build ELF. Addresses are ground truth; names are
  labels. PCs with no symbol aggregate under their hex address, so
  hand-written asm and trap vectors still rank.

## Mechanism

A shadow stack over confirmed boundaries on the profiled CPU:

* A boundary classified as a call pushes a frame with the current cycle
  stamp; the frame's entry address is the next confirmed boundary's PC,
  which handles computed targets uniformly. A boundary classified as a
  return pops the top frame and books the cycle delta to it.
  Classification comes from the profiled CPU itself (see Per-CPU
  classification), so the accumulator holds no opcode tables.
* Both self time (delta minus time booked to children popped while the
  frame was open) and inclusive time (the full delta) are accumulated, with
  a call count per routine.
* When the servicing-interrupt flag goes true, push an interrupt frame, so
  the handler's cycles (VBLANK included) land on the handler and the
  interrupted function's self time is unaffected. Its return pops it.
* Software interrupts (`TRAP` on the 68k, `SWI`/`BRK`/`RST`/`INT`
  elsewhere) arrive as interrupt frames through the profiler's
  exception-log edge (see 3 below): the log moves on the entry's first
  tick on any core that records exceptions, and the newest record names
  the frame. No core changes were needed; the 68k already commits an
  exception record per take. The `TRAP` instruction's own cycles book to
  the calling function, which is where it executed, and the entry
  sequence (tens of cycles per take) books there too when the record
  commits late. Handler bodies land on the handler either way.
* The accumulator never materializes the stream: one pass, counters only.
  Expected per-tick cost is unchanged from the trace loop (the boundary
  check already runs every cycle); per-boundary cost is a PC read, already
  performed, plus a word classify.

## Per-CPU classification

The accumulator never matches opcodes itself. Each core classifies its own
boundaries through a defaulted method on the existing `DebugCpu` trait
(`core/src/core/debug.rs`), following the precedent of
`debug_servicing_interrupt`, which already defaults to `false` for cores
that have not modeled interrupt entry:

```rust
pub enum FlowKind { Other, Call, SubroutineReturn, InterruptReturn }

fn debug_flow_kind(&self, addr: u32, bytes: &[u8]) -> FlowKind {
    FlowKind::Other
}
```

The method takes raw bytes at the boundary address, not a disassembled
mnemonic: matching is a few first-word or first-byte range checks against
the core's own opcode map (exact, no string compare), and it costs nothing
like a full disassembly per boundary. The default returns `Other`, so
existing cores compile unchanged and a core gains profiling by overriding
one small function. What each core reports:

* 68000/68010: calls are `JSR` and `BSR`; subroutine returns are `RTS`
  and `RTR`; interrupt returns are `RTE`. First word identifies all of
  them. (`BSR` with a zero displacement reads two words; the word at the
  boundary still classifies it.)
* Z80: calls are `CALL` (all conditions); subroutine returns are `RET`
  (all conditions); interrupt returns are `RETI` and `RETN`. Single-byte
  opcodes plus the `ED` prefix pair.
* 6502: `JSR` calls; `RTS` returns; `RTI` interrupt-returns. Three
  single-byte opcodes.
* 6809: `JSR`/`BSR` calls; `RTS` returns; `RTI` interrupt-returns.

Software interrupts need no entry in these tables. `TRAP`, `SWI`, `BRK`,
`RST`, and `INT` arrive as interrupt frames through the exception-log
edge, with the handler address from the newest record; the per-core
rollout check is that the core logs exceptions (a core reporting a zero
count keeps the blind spot). Cores modelling
`debug_servicing_interrupt` keep that path; the profiler takes the
exception edge only when the flag path did not already open the frame.

Rollout order follows the machine under study: the 68010 first (the
Marble Madness main CPU), then the 6502 (the System 1 sound CPU).
`--cpu` selects the profiled CPU and classification dispatches through
the trait, so no accumulator or CLI change is needed per core; adding a
core is one override plus its unit tests.

## Structural change

Extract the tick-and-confirm driver from `run_cycle_loop`'s line renderer
so the confirmation logic (`Provisional`, vectoring exclusion) is shared,
then hang two consumers off it: the existing trace renderer and the new
profiler accumulator (new module beside `trace.rs`, e.g.
`tools/disasm/src/profile.rs`). The harness changes, if any, are limited
to visibility: if `MoviePlayer::deliver` is not reachable from the disasm
crate, add a small public `Harness` method that applies scheduled-plus-movie
input for a frame without running it, mirroring the first half of
`Harness::run_frame`.

## CLI shape

```text
disasm profile --movie <phmi> [--symbols game.elf] [--cpu 0]
    [--frames N] [--from-frame F] [--out report.json] [--no-verify] <roms>
```

Flags mirror `trace` and `replay` where they overlap (`--frames`,
`--from-frame`, `--no-verify` composes for development-build ROMs). `--cpu`
selects the profiled CPU by index and defaults to the main CPU;
`--symbols` points at the game build ELF for routine names and is optional
(addresses rank fine without it). `--out` defaults to stdout.

Report sketch (one JSON object; the summary step reads one file):

```json
{
  "machine": "marblemadness",
  "movie": "run123.phmi",
  "frames": 13435,
  "cycles": 1600000000,
  "cycles_per_frame": 119000,
  "routines": [
    {"addr": "0x1B5A6", "name": "sis_waypick",
     "calls": 1204, "self_cycles": 892310, "total_cycles": 910022,
     "self_share": 0.0006, "total_share": 0.0006}
  ]
}
```

Shares are fractions of all ticked cycles. Routines with no symbol keep
their hex address and an empty name; interrupt frames appear under their
vector names.

## Verification (of the tool itself)

* Unit tests on the accumulator against a synthetic boundary stream: nested
  calls, recursion, an interrupt landing mid-function, and a vectored-away
  boundary that must book nothing.
* Determinism: two runs of the same movie hash the same report
  byte-for-byte.
* Self-consistency on a ROM-gated replay of a short golden movie: the sum
  of top-level inclusive times equals total ticked cycles, and every booked
  cycle lands inside the run span. No golden hashes change; the tool adds no
  pins.
* Throughput measured once on the golden marble movie during
  implementation, to confirm a full-movie run stays a minutes-scale offline
  job. No performance gate beyond that.

## Limits

* Tail-call and computed `JMP`s read as returns without a matching call
  and vice versa. The stack resynchronizes at the next matched pair; a
  mismatch counter in the report quantifies how often this happened, so a
  pathological binary shows up as a number rather than silent skew.
* Inlined code has no call to observe; it correctly attributes to its
  caller.
* `TRAP`-as-syscall conventions more exotic than vector-per-number need a
  per-game table, explicitly out of scope for the first version.
* Chained exceptions with no boundary between them (an entry that
  faults) surface only the newest record; the skipped frames' cycles
  book to the frame on top, bounded by one entry sequence.
* Entry-sequence cycles book to the interrupted function when the record
  commits late (seen on `TRAP`, whose body commits after its entry
  drains), bounded by tens of cycles per take: noise for ranking, not a
  number for exact accounting.
* Cores whose classification is not yet implemented report every boundary
  as `Other`; the run still completes and still books cycles, but without
  call attribution. A core is either classified or it is not; there is no
  partial table to go stale halfway.

## Rollout

1. Extract the tick-and-confirm driver; `trace` behavior unchanged, its
   suite green.
2. Accumulator plus unit tests.
3. CLI wiring, determinism test, ROM-gated smoke test.
4. Document the subcommand in `docs/disassembler.md`.

## Open questions

1. Decided: single JSON report. The join-and-compare summary step reads
   one file per run.
2. Decided: the summary step lives in the game repo; this tool emits one
   run's facts.
3. Decided: interrupt frames via the profiler's exception-log edge, for
   hardware and software interrupts alike. The servicing-interrupt path
   stays the mechanism for cores that model the flag (only the 6809
   today); the exception edge is the fallback everywhere else, so a
   core modelling both never opens two frames for one take. Cores with
   no exception logging keep the blind spot.
4. Decided: rollout is 68010 first, then the 6502 sound CPU; further cores
   are one trait override each, on demand.
5. Decided against: no trivial detection exists. A `STOP`-class opcode
   would need either per-CPU tables in the profiler (which the design
   forbids) or a new `FlowKind` with per-core overrides plus a report
   field, for one line item. Idle stays inside its caller, where the
   stopped span's cycles already book.
6. Decided: `--from-frame` ships from day one if it falls out of the
   shared tick-and-confirm driver, which it should; dropped from v1 if it
   proves non-trivial.
