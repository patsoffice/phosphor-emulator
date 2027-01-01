# Design: MCP Server for Agent-Driven Run and Debug

> **Status: proposed.** Tracked in beads epic
> `phosphor-emulator-mcp-server-uim2`. The proof of concept is children `.1`
> to `.3`; everything after is ordered behind it.
>
> Related designs: [`headless-debugging.md`](headless-debugging.md) (the
> `disasm trace` rig and the `Harness` this builds on),
> [`session-commands.md`](session-commands.md) (the frontend's command drain,
> which a later live-attach slice would feed),
> [`input-movie.md`](input-movie.md) (the replay guarantees "go back" leans
> on), [`rewind.md`](rewind.md) (a frontend feature this design does not
> need).

## Goal

Let a coding agent boot a registered machine, drive it, and debug it through
Model Context Protocol tools, without the SDL frontend and without writing a
script per question.

The first consumer is the Skyhook homebrew on Atari System 1: a gcc
`m68k-none-elf` C program, packaged as `skyhook.zip` with either the real
mainboard BIOS dumps or the project's minute-BIOS shim. Its first job is a
reset that appears with the real BIOS and not with the shim. Every choice
below is judged by whether it gets an agent to the cause of that reset
quickly; the general tool falls out of doing that one job well.

## Context

### What already exists

- **`DebugSession`** (`tools/script/src/session.rs`) is the Rhai console's
  backend and the frontend's console session. It owns a `Harness` and already
  has boot (`open`, `open_set`), `run_frames`, single-cycle `step`, memory
  `read` and `poke`, `pc`, `regs`, `disasm`, `device_names` and
  `device_registers`, conditional watchpoints with a hit log, the event trace,
  hang detection, `save_state` and `load_state`, DIPs, inputs by stable name
  (button, axis, relative), and `screenshot`. Mutating verbs sit behind
  `SessionMut`, which the movie lock can refuse in one place.
- **`disasm trace`** (`tools/disasm/src/trace.rs`) has the per-cycle loop that
  reconstructs an instruction trace from `debug_tick`, `debug_pc`, `read` and
  `debug_disassemble`, plus `--break-pc`.
- **ROM resolution** (`harness/src/rom_path.rs`, `resolve.rs`) loads a zip at
  any path, so `skyhook.zip` from the game's `build/` directory boots with no
  harness change.
- **Skyhook's ELF files are unstripped.** `game.elf` (cartridge at `$10000`)
  and `bios.elf` (shim at `$0`) carry full symbol tables. There is no DWARF
  yet; the build does not pass `-g`. (Since `.6`, a `-g` build gets source
  lines and `where`.)

### What the first watchdog hunt showed

A manual pass with `disasm trace` on 2026-12-03 found the gaps this design
closes, each of which cost a round trip:

1. **The System 1 watchdog fires silently.** `SkyhookSystem::run_frame`
   calls `reset()` when `advance_watchdog()` reaches 8 frames, with no event,
   log line or counter. A trace cannot tell a watchdog reboot from a stall.
2. **The watchdog counts only in `run_frame`.** The `debug_tick` path never
   advances it, so a cycle-level trace that crosses a would-be fire shows no
   fire.
3. **`disasm` reads a bare number as decimal.** `--watch 0:880001:w` armed a
   watchpoint at `$D6D81`, and the run reported zero hits without
   complaint.
4. **The hang detector reports a CPU held in reset.** Skyhook loads no sound
   program, so the 6502 sits at `$0000` by design, and `--hang` reported it
   as stuck.
5. **The real BIOS appears to kick the watchdog at the even address.** It ran
   134 frames with no write to `$880001` and did not reset, while the board
   treats both `$880000` and `$880001` as a kick. A watchpoint on one byte
   saw none of them.
6. **A boot-time fault is cheap to reach by replay.** The cartridge's first
   kick lands at frame 134, a little over two seconds of machine time, and
   the whole 600-frame trace ran in under six seconds under the dev profile.

## Placement

A new crate, `tools/mcp` (`phosphor-mcp`), with a binary of the same name.

- **Dependencies:** `phosphor-script` (for `DebugSession`), `phosphor-harness`,
  `phosphor-machines`, `phosphor-core`; `rmcp` 3.x with the `server`,
  `transport-io` and `macros` features; `tokio` (current-thread runtime,
  `io-std`); `serde`, `serde_json`; `png`. tokio, rmcp and their tree stay in
  this crate; nothing in `core`, `machines`, `harness` or `frontend` gains
  them. The crate is a workspace member but not a default member, like the
  other tools.
- **Transport:** stdio. The client launches the server per project.
- **Threading:** the session lives on one dedicated `std::thread`, which
  builds it, so `DebugSession` never has to be `Send`. Tool handlers send a
  request over a channel and await a one-shot reply. A long `run_frames`
  therefore never blocks the protocol loop, and a cancel flag (an
  `AtomicBool` checked once per frame) can stop it.
- **stdout is the protocol.** `env_logger` writes to stderr, which is already
  its default. A test asserts that a full tool round trip writes nothing to
  stdout except JSON-RPC frames, so a stray `println!` in a library is caught
  before it corrupts a session.

## Session model

One machine per server process.

- **Launch arguments** set the defaults: `--machine skyhook --rom
  ../project-skyhook/build/skyhook.zip [--elf build/game.elf --elf
  build/bios.elf]`. With them, the session is booted before the first tool
  call. `open` can switch machine or path later.
- **`reload` is a fresh build, not a reset.** It re-resolves the same ROM
  path into a new machine through `Harness::build`, so a rebuilt zip is
  picked up and the starting state is exactly that of a cold boot. It also
  re-reads the ELF files. The server never loads or writes NVRAM files.
- **A flat image is a boot, not a poke.** `load_image {path}` rebuilds the
  open machine from one flat program file (Marble Madness's 0x88000-byte
  `maincpu` image, other ROMs blank) and resets it, so a homebrew build
  needs no ROM zip. The boot keeps the path and the file's SHA-256, never
  the bytes: `run_to_frame` reads the file again and refuses a changed
  digest rather than replay different code, and `reload` reads it again
  and takes the new digest. A second flat-bootable board is one row in the
  engine's table of targets.
- **Going back is replay.** The emulator is deterministic and its movies
  depend on that. The server logs every input the agent sends as `(frame,
  event)`. `run_to_frame {n}` builds a fresh machine and replays the log up
  to frame `n`. That is the whole "go back" mechanism for the proof of
  concept: no snapshot ring, and no dependency on the rewind epic, which is
  a frontend feature with its own budget and bindings. A ring of
  `save_state` snapshots is a later speed-up if replay to the frames that
  matter proves slow.
- **Frame alignment is preserved.** Every mutating tool in the proof of
  concept leaves the machine on a frame boundary. `trace` is the one that
  needs care, and is defined below so that it does.

## Conventions

- **Addresses and values.** A JSON number is decimal. A string must carry
  `0x` or `$` and is hex. A bare digit string is rejected as ambiguous, with
  an error saying so. This is finding 3 turned into a rule: a tool that
  silently reads `"880001"` as decimal is worse than one that refuses.
  Where an address is wanted, a string that starts with a letter, `_` or `.`
  is a symbol (`.3`).
- **Default CPU** is 0 for every tool that takes one.
- **Results are inline.** A screenshot is MCP image content (PNG). Memory is a
  hexdump, disassembly is text lines. No tool writes to a client-chosen path
  in the proof of concept.
- **Every stream is capped** and says when it truncated, with the count it
  dropped: memory reads at 4 KB, traces at 2,000 instructions, watchpoint
  hits at 500 per call. An agent that asks for too much gets a useful prefix
  and a hint, not a context window full of hex.
- **Errors** are tool results with `isError` set and a sentence saying what
  to do differently, not protocol errors.

## Watchdog observability (`.1`)

The board gets a `Watchdog` debug device: a small struct implementing
`Debuggable`, declared with `#[debug_device("Watchdog")]` on
`AtariSystem1Board`, reporting two registers.

- `count`: the live countdown (frames since the last kick), which already
  exists as `watchdog_count` and is already saved.
- `fires`: how many times the watchdog has reset the machine since it was
  built. Diagnostic, so `#[save_skip]`.

Each fire also logs at `debug` level. Every System 1 wrapper that calls
`advance_watchdog` is covered, not only Skyhook.

The server reads these through `DebugSession::device_registers("Watchdog")`,
so there is no core trait change. The device name and the two register names
are a convention: another board that adopts them gets `stop_on_watchdog` with
no server change. The server checks for the device at `open` and reports
whether the machine supports watchdog stops in `status`.

## Proof-of-concept tools (`.2`)

| Tool | Arguments | Returns | Backed by |
|---|---|---|---|
| `status` | | machine, ROM path, frame, CPUs, input names, watchdog support, ELF files loaded | session accessors |
| `open` | `machine`, `rom_path` | as `status` | `DebugSession::open` |
| `reload` | | as `status` | fresh `Harness::build`, input log cleared |
| `run_frames` | `n`, `stop_on_watchdog` | frames run, stop reason, watchpoint hits, and on a fire the report below | `SessionMut::run_frames`, one frame at a time |
| `run_to_frame` | `n` | as `run_frames` | fresh build, input log replayed |
| `cpu_state` | `cpu` | PC, registers, flags | `pc`, `regs` |
| `disassemble` | `cpu`, `addr` (default PC), `count` | text lines | `disasm` |
| `read_memory` | `cpu`, `addr`, `len` | hexdump | `read` |
| `write_memory` | `cpu`, `addr`, `bytes` | bytes written | `poke` |
| `trace` | `cpu`, `count`, `skip` | instruction lines from the current frame boundary | per-cycle loop, then restore (below) |
| `watch` / `unwatch` | `cpu`, `all_cpus`, `addr`, `len`, `kind`, `condition` | the active set | `watch`, `watch_cpu`, `clear_watchpoints` |
| `input` | `name`, `pressed`, optional `frames` to hold | the logged event | `input`, logged for replay |
| `trackball` | `axis`, `delta`, `frames` | the logged events | `input_relative`, logged for replay |
| `screenshot` | | PNG image content | `screenshot` path, encoded in memory |

**`watch` takes a range.** `len` defaults to 1. A watch on `$880000` with
`len 2` covers both kick addresses, which is finding 5 made impossible to
repeat. The bound is 1 to 4096 bytes, shared with `phosphor-script`, which
arms the same range through the same session call; a range is one watchpoint
per byte, per CPU, so the cost grows with the length times the CPU count.

**`all_cpus` watches every CPU's address space**, and is off by default.
Watchpoints are scoped per CPU, so a watch on cpu 0 alone is an answer about
cpu 0 and nothing else: on galaga, `watch {addr: $9100, len: 4, kind:
"write"}` reports not one hit in 30 frames of attract, and the same call with
`all_cpus` reports 105, every one of them from cpu 1. The silence is the
danger, because nothing in the report distinguishes "this address is quiet"
from "the CPU that writes it was not being watched". `cpu` still says whose
ELF names `addr`, each hit names the CPU that made it, and the active-set line
reads `all cpus` rather than `cpu0`. `phosphor-script`'s `watch*` default to
every CPU for the same reason; here the default stays one CPU, so an agent's
existing calls keep reporting what they reported.

**The watchdog report.** With `stop_on_watchdog`, `run_frames` samples
`count`, `fires` and every running CPU's PC once per frame. A frame in which
`fires` increases is a fire. The run stops at the end of that frame and
reports the fire frame, the last kick, and the PC samples between the two.
A kick is a frame in which `count` did not grow by one. It cannot be "the
last frame on which `count` read zero", as this design first said: a kick
zeroes the count during the frame and the VBLANK ending it counts one, so a
kicked frame reads 1 and zero is only seen after a reset. The same
arithmetic puts the fire seven frames after the last kicked frame, not
eight. The PC samples answer "where was
the CPU while it stopped kicking". To look closer, the agent calls
`run_to_frame` with a frame before the fire, then `trace`.

**`trace` steps the session forward** (since `.4`; see below for why). It
runs the per-cycle loop for `skip` plus `count` instructions on the chosen
CPU and leaves the machine where its last instruction began. As first
designed it saved state, traced and loaded the save back, so the session
stayed on its frame boundary, but a load is not exact, so that version
nudged the session off its timeline on every call. Each line carries the
frame, the cycle within the frame, the PC with its `symbol+offset` label, and
the instruction.

**Hang reports separate a CPU that never started.** Finding 4: a CPU whose
PC has not changed once since the machine was built is reported as "never
started (held in reset?)", not as hung, and is left out of the watchdog
report's PC samples.

## Symbols (`.3`)

Read ELF symbol tables with the `object` crate (ELF and read features only).

- Labels as `$addr <name+$off>` in `cpu_state` (the PC and address
  registers), `disassemble`, `trace`, watchpoint hits, watches and the
  watchdog report. The `$` offset matches every other hex number the tools
  print.
- Address arguments accept `symbol` and `symbol+offset`.
- `symbols {filter}` lists matches; `read_var {name}` reads a data symbol
  using its ELF size.
- Loaded with `open` (or the `--elf` launch flag), reloaded on every
  `reload`.

The loader starts in `phosphor-mcp`. If the frontend debugger wants labels
too, it moves into `phosphor-script` beside `DebugSession`.

Decisions made while building it, each forced by Skyhook's own ELF:

- **A label only applies inside its symbol.** A sized symbol covers its
  size, an unsized one (an assembly label) runs to the end of its section.
  Past either, the address is unlabeled instead of being blamed on the last
  symbol below it.
- **The most specific name wins an address.** Sized beats unsized, a
  function or object beats a bare label, global beats local, and fewer
  leading underscores win. Skyhook has four symbols at `$400010`:
  `vblank_count` and the linker's `_bss_start`, `_data_start` and
  `_data_end`.
- **Absolute symbols resolve but never label.** `_stack_top` is a linker
  constant, not a place, and labeling `$401F00` with it would mislead.
- **Symbols apply by architecture.** `game.elf` is an M68k file, so it names
  addresses on the 68010 and never on the 6502. A file whose architecture is
  not in the table names CPU 0 only.
- **Operand addresses are found in the text.** The 68000 disassembler
  reports a target only for branches and jumps, so a store such as
  `ADDQ.W #1,$00400010.L` would go unnamed. The tool also reads the
  disassembler's absolute forms (`$hex.L`, `$hex.W`, `$hex(PC)`) out of the
  operand string, leaving core untouched.
- **Offsets follow the number rule.** `main+0x1A` and `main+$1A` are hex; a
  single bare digit is accepted because it reads the same in both bases;
  `main+16` is refused as ambiguous.
- **Zero is never labeled in a register.** `bios.elf` puts `_vectors` at
  `$0`, and every null address register would otherwise point at it.

## Breakpoints and stepping (`.4`)

`run_until {cpu, pc, max_frames, stop_on_watch, stop_on_watchdog}` steps the
machine cycle by cycle and stops at a PC breakpoint (the CPU on the
instruction's boundary, about to execute it), after the instruction that
makes an armed watch hit, or at the end of a frame in which the watchdog
fires. The machine stays at the stop, part way through a frame, and every
tool goes on from there.

What building it settled:

- **A save state cannot be the way back, or the way around.** The first
  version searched each frame from a save of its start and loaded the save
  back to run the frame whole. A save, a load and a `run_frame` measured 4
  clocks off a straight run on Skyhook, with no stepping involved: the 68000
  saves its registers but not the instruction in progress (its prefetch
  queue, pending bus cycles and body state are `#[save_skip]`, on the
  assumption that saves happen at instruction boundaries), and a frame
  boundary almost always cuts an instruction. The `.2` trace had the same
  flaw. Nothing in the server saves or loads now; replay is the only way
  back.
- **So stepping must be exact, and on System 1 it now is.** Finding 2 was
  that `run_frame` does work the tick path skips. For System 1 that was three
  things: the trackball fold before the frame (Marble Madness and Skyhook),
  and the watchdog countdown and audio flush after it (all three games). The
  fold now happens at scanline 0 in the shared drive (`begin_frame` on the
  bus view), and the closing work in each wrapper's `end_frame`, which both
  `run_frame` and `step_cycle` call on the cycle that ends the frame. The
  frame-path suite now reports 0 save-state bytes and 0 audio samples
  different for Marble Madness, Road Runner and Skyhook, where it reported 5
  and about 88,000. Golden frames, movies (including Marble's recorded
  trackball session) and boot checks are unchanged.
- **`DebugSession` keeps frame accounting while stepping.** It counts cycles
  into the current frame; the step that completes a frame advances the frame
  count, drains audio and samples the hang detector, and the first step of a
  frame applies its scheduled input. `run_frames` finishes a part-stepped
  frame by stepping before running whole frames.
- **The replay log records the cycle.** An input or poke is logged at
  `(frame, cycle)`, and `run_to_frame` steps through any frame with an event
  inside it, so a poke made at a breakpoint replays on its cycle.
- **Throughput:** the search runs at 10.6 ms a frame on Skyhook against 3.0
  ms for `run_frames`, faster than the machine's own 16.7 ms frame, so the
  snapshot-and-replay optimization the issue held in reserve is not needed.
- **A screenshot at a stop is current up to the beam** (the question
  `phosphor-emulator-ifs0` raised): System 1 composites each row at its
  scanline boundary, so rows above the beam are this frame's and the rest the
  previous frame's.
- **Other boards are not exact yet.** Any board that still does frame work
  only in `run_frame` drifts after a stop. The frame-path suite's state and
  audio diff counts say which.

## 68000 exception reporting (`.5`)

A homebrew crash usually lands in an exception vector, so the 68000 records
each exception it takes: vector, faulting PC, the PC the frame saved, SR,
handler, and for an address error the access. The record is exposed through
two defaulted `DebugCpu` methods (`debug_exception_count`,
`debug_recent_exceptions`), so other CPUs are untouched until they opt in.

What building it settled:

- **The record is staged, then committed.** An entry stages its record when
  it starts (`exception`, the address-error path) and commits it only when
  the body that took it completes. A body that suspends runs again from the
  top, and recording at the entry itself would log one exception once per
  run. Interrupt entry has no body: it runs from the state machine, never
  runs twice, and commits directly. A fault that cuts an entry short clears
  the staged record so only the address error is logged, and a fault inside
  the address-error entry marks the record a halt instead. The log keeps the
  most recent 32 plus a total count, is `#[save_skip]` (it never feeds back
  into execution), and survives a reset, which is often what is being
  explained.
- **Classification follows the vector table.** Faults: bus and address
  error, illegal instruction, zero divide, CHK, TRAPV, privilege violation,
  line A/F, format error, uninitialized and spurious interrupts, reserved
  vectors. Traps: TRAP #n and trace. Interrupts: autovectors and user
  vectors. A double fault is a halt, and `stop_on` counts it as a fault.
- **The engine polls by count.** Each CPU reports a cheap total; the engine
  keeps the last count it saw per CPU and reads the recent list only when the
  count moves, tagging each new record with the frame it noticed it in (at
  most 256 kept). A burst longer than the CPU's 32 between polls shows as a
  gap in the sequence numbers while the counts stay exact.
- **`run_until` stops at the handler.** `Until.on_exceptions` names the
  kinds; the stop lands with the CPU on the handler's first instruction, the
  frame on the stack. A halted CPU reaches no boundary again, so it stops at
  once (checked again at the frame end for a halt mid-frame). Server-side,
  `run_until` gains `stop_on`, defaulting to `["fault"]`, and a new
  `exceptions` tool lists the history with the interrupts left out unless
  asked for. Run reports count by kind and list the non-interrupts; `trace`
  shows them inline; `status` carries a summary.

## Source lines and `where` (`.6`)

A game built with `-g` carries DWARF line tables and `.debug_frame` call
frame information in its ELF file, while `objcopy -O binary` drops them, so
the binary the machine runs is byte-identical (checked on the Sisyphus
skeleton: the `.text` of a `-g` build matches the shipped one). `gimli`
reads both sections when the ELF files are read, on `open` and every
`reload`; a file without them still gives symbols, and status says which
files carry what.

- **An address is on the line of the last row at or below it**, inside its
  sequence. Code addresses print with their line everywhere a PC appears
  (exceptions, watch hits, the watchdog report), `cpu_state` and stop
  reports show the line's text, and `trace` and `disassemble` put a
  `file:line: text` header where the line changes, as `objdump -l` does.
- **A `file:line` is an address.** As a `run_until` breakpoint it covers every
  place the line starts (the first row of each block of that line, so an
  unrolled loop stops in each copy and a continuation row does not stop
  twice); anywhere else it is the lowest of them. A line with no code moves
  to the next line that has some, and the report says so. A file is matched
  by its recorded name, then by path suffix, then by base name, and two
  equal matches are refused with both listed.
- **`where` unwinds with the CFI**, from the CPU's registers mapped to DWARF
  numbers (D0-D7 are 0-7, A0-A7 are 8-15, gcc's return column is 24).
  Above frame 0 the address is a return address, and its function and line
  are looked up one byte back, inside the call. The walk ends at code with
  no CFI, which on these games is the startup and interrupt assembly, at a
  zero return address, or where the stack stops moving up. Only M68k CFI is
  unwound; only CFA rules of register plus offset are supported, which is
  all gcc emits for the 68000.

The test fixture is a three-deep call chain built by gcc with the game's own
flags plus `-g` (`tools/debugger/tests/fixtures/lines`, rebuilt by its
`build.sh`), turned into a Marble flat image in the test and run, so the
assertions are against the line tables and frames gcc actually emits.

## Reproducible state across builds (`.7`)

The issue asked for the input log saved as a movie, markers, replay onto a
new build with the digest check bypassed on request, named save slots, and
capped event-trace and hang tools. Two of those changed shape on contact
with what `.4` established and with this design's own non-goals:

- **No save slots: markers.** A save is not exact at a frame boundary (a load
  restarts the 68000's instruction in progress), so a named slot would put
  the agent a few clocks off the timeline. A marker is a named place in the
  replay log, frame and cycle, that changes nothing; `run_to_frame {marker}`
  replays to it exactly, mid-frame included.
- **No movie file: a JSON history returned inline.** The movie format is
  frame-granular and has no pokes, so it cannot carry this log (pokes, and
  inputs at a cycle) without loss, and writing a file at a path a tool
  argument names is a non-goal. `history {json}` returns the log with the
  machine, the build's SHA-256 and the place it was exported; `replay`
  takes it back, refuses another machine, and refuses another build unless
  `allow_different_build` is set, in which case the report says the build
  changed.

The rest is as asked. `reload {replay}` keeps the log, boots the rebuilt zip
or image and replays onto it, back to where the session stood by default,
and reports whether the build changed (the zip's or image's SHA-256, taken
at boot) and how many replayed pokes carry the old build's addresses.
`events` runs frames with the board's bus-event trace on and lists what it
records, filtered by kind and capped. `run_frames {stop_on_hang}` feeds each
started CPU's end-of-frame PC to core's `HangDetector` and stops on the first
report; a watchdog reset starts the count over.

## Video introspection (`.8`)

**A generic hook, board-specific content.** `MachineDebug::debug_video`
returns an optional `&dyn VideoDebug` (core's `debug_video` module), `None` by
default, the same shape as `debug_bus`: no board that has not described its
video changes at all. A `VideoDebug` returns named tables whose columns are
the board's own (a sprite list on one board is not another's), its layer
names, a render with chosen layers, and its palette. A System 1 specific tool
was the alternative; it would have needed a downcast the registry's
`dyn FrontendMachine` does not offer, and the next board would have needed
another.

**System 1 renders layers from the registers each row was drawn with.** The
first version rendered from the live registers and disagreed with the
screenshot on 35 % of Marble Madness's attract-mode pixels: the game writes
the scroll pair and swaps the motion-object bank in vertical blank, so at a
frame boundary the live values are the next frame's, and the attract mode
scrolls a row a frame. The board now records the four registers a row uses
as the live pass draws it (`row_regs`, `#[save_skip]`, written by the live
path and never read by it, so it is a record and not a latch), and the
layer render reads them over video RAM as it stands now. All three layers
then match the screenshot pixel for pixel on that same frame. The sprite
table follows the same rule: it lists the bank the screen was drawn from and
notes when the game has already switched.

The motion-object pass was split into the list walk (`mo_row`) and the merge
so a layer render can take the objects alone; the draw functions take their
registers as an argument. The golden frames of Marble Madness and Road
Runner are byte-identical across both changes.

## Later slices

Each has its own beads child with the details.

- **`.9` Live attach to the SDL frontend**: done, designed in
  [`mcp-frontend-attach.md`](mcp-frontend-attach.md). The engine moved to the
  synchronous `phosphor-debugger` crate, the frontend serves it on a local
  socket (`--debug-socket`), and `phosphor-mcp --attach` forwards to it.

## Non-goals

- No change to `MachineCore`, `FrontendMachine` or any CPU in the proof of
  concept. The only machine change is the watchdog device.
- No rewind, no snapshot ring, no save-state format change. (`.4` found
  that saves are not exact mid-instruction, which rules snapshots out as a
  way back until the CPU cores save their in-flight state.) Partly overtaken:
  `snapshot`, `restore` and `diff` are on the surface now, and `restore` marks
  the timeline unreplayable rather than pretending otherwise. The *ring* stays
  off, and the speed-up noted above waits on two things:
  `phosphor-emulator-ltu8` for exactness and
  `phosphor-emulator-restore-cursor-d56m` for a replay cursor that survives a
  restore. [`rewind.md`](rewind.md) carries the argument.
- No arbitrary file writes from tool arguments.
- No string command language beyond the tool schemas. Rhai stays the
  scripting surface; an `eval` tool can come later if the typed tools prove
  too narrow.
- No network transport. stdio only.

## Testing

- **`.1`:** in `phosphor-machines`, a synthetic boot (the existing shim-BIOS
  test fixture in `skyhook.rs`) that stops kicking fires exactly once, eight
  frames after the last kick, and the `Watchdog` device reports `fires = 1`;
  a boot that keeps kicking never fires. The registry suites still pass,
  since the device is observer state.
- **`.2`:** in `phosphor-mcp`, drive the tool layer in-process (no stdio)
  against a `create_bare` machine: `status`, `run_frames`, `read_memory`,
  `write_memory` round trip, the hex and decimal argument rules including the
  rejected bare string, cap truncation, and `trace` leaving `save_state`
  bytes unchanged. A stdio round trip test checks that stdout carries only
  protocol frames. A ROM-gated test boots Skyhook from
  `PHOSPHOR_SKYHOOK_ZIP` if set, screenshots, and checks `run_to_frame`
  reproduces the same PC as a straight run.
- **`.3`:** symbol lookup against an ELF fixture the tests assemble byte by
  byte (`tools/symbols/src/test_elf.rs`), so neither a cross compiler nor a
  checked-in binary is needed. The ROM-gated Skyhook test also opens the
  build's own `game.elf` and `bios.elf` when they sit beside the zip.
- **Gates:** `cargo fmt`, the exact CI clippy line, `cargo test -p
  phosphor-machines`, `cargo test -p phosphor-mcp`. `.1` touches a machine,
  so also the golden frame suite with ROMs; the expected result is no change,
  since the watchdog device draws nothing.

## Setup for a game project

Documented in `tools/mcp/README.md` as part of `.2`. For Claude Code, a
`.mcp.json` in the game's repository:

```json
{
  "mcpServers": {
    "phosphor": {
      "command": "/path/to/phosphor-emulator/target/release/phosphor-mcp",
      "args": ["--machine", "skyhook", "--rom", "build/skyhook.zip",
               "--elf", "build/game.elf", "--elf", "build/bios.elf"]
    }
  }
}
```

The agent rebuilds with `make` from its own shell and calls `reload`.

## Open questions

- Whether replay from a cold boot stays fast enough once the interesting
  frames are thousands in rather than hundreds. If not, `.7` adds a snapshot
  every N frames to replay from.
- Whether the `Watchdog` device convention should become a capability on
  `MachineDebug` once a second board family adopts it.

## Resolved

- **The even-address kick (finding 5) is the BIOS, not Phosphor's decode.**
  The TTL rev 2 BIOS kicks with `MOVE.W D0,$880000` (at `$075E` before the
  cartridge handoff and at `$5294` in its POST loop), a word write the board
  correctly treats as a kick. Settled 2026-12-03 from a second `disasm trace`
  watching both addresses.
- **The Skyhook reset itself was the game, not the emulator.** The real
  BIOS's VBLANK handler `JMP`s to the cartridge's `$10006` slot and leaves the
  acknowledge and the `RTE` to it, as Marble Madness's handler does; Skyhook's
  returned with `RTS`, which popped the interrupt frame as a return address.
  The BIOS default handler then returned into the same fault on every pass,
  the stack walked down through work RAM, the kicks stopped, and the watchdog
  rebooted the board. Finding it took the trace plus disassembly of the
  BIOS's `$300` and `$34A` handlers, which is the loop the proof-of-concept
  tools exist to shorten.
