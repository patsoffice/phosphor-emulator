# Standalone Disassembler (`disasm`)

`disasm` is a command-line tool that disassembles a ROM with any of the per-CPU
disassemblers in `phosphor-core`, without launching the SDL/egui debug UI. It's
the quickest way to read a sound or CPU ROM from the terminal — for example, the
Mario Bros 8049 sound program — and to diff against MAME or a datasheet while
hunting a CPU/sound bug.

It lives in [`tools/disasm`](../tools/disasm) as the `phosphor-disasm` crate and
depends only on `phosphor-core` and `phosphor-machines` (no SDL3/C toolchain).

## Building and running

```bash
# Build just the tool
cargo build -p phosphor-disasm

# Run via cargo (note the `--` separating cargo args from disasm args)
cargo run -p phosphor-disasm --bin disasm -- <MODE> ...

# Or invoke the built binary directly
target/debug/disasm <MODE> ...
```

Use `disasm --help` (and `disasm <mode> --help`) for the full option list.

## Supported CPUs

`--cpu` accepts: `i8035`, `z80`, `m6809`, `m6800`, `m6502`, `m68000`, `mb88xx`.
These map to the disassemblers in `core/src/cpu/*/disasm.rs`.

## Modes

### `raw` — a raw, extracted ROM file

You already have the exact ROM bytes on disk and know the CPU and load address.

```bash
disasm raw --cpu i8035 --org 0 sound.rom
disasm raw --cpu z80 --org 0x0000 --count 40 program.bin
```

- `--org <addr>` — address of the first byte (hex `0x..` or decimal; default `0`).
  Used for branch/jump target resolution.

All modes also accept the range options below.

### `rom` — a member file of a ROM set

Point at a `.zip` archive or a directory of loose ROM files and name the member
to disassemble — no manual extraction needed. The CPU is still explicit.

```bash
disasm rom --cpu i8035 ~/mame/roms/mario.zip tma1-c-6k_e.6k --count 8
```

If the member name is wrong, the tool lists the files actually present in the set.

### `machine` — a known machine's code region

The most convenient mode: name a machine and a region, and the CPU + origin are
resolved automatically from the machine's registered disasm regions. Point at the
same rompath/zip you'd pass to the emulator.

```bash
# List the regions a machine exposes (no ROM path needed)
disasm machine --machine mariobros
#   disasm regions for 'mariobros':
#     main     z80    org 0x0000  24576 bytes (0x6000)
#     sound    i8035  org 0x0000  4096 bytes (0x1000)

# Disassemble the I8035 sound program
disasm machine --machine mariobros --region sound ~/mame/roms --count 20

# Disassemble the Z80 game program
disasm machine --machine mariobros --region main ~/mame/roms
```

Listing the regions (omit `--region`) needs no ROM files; a `<path>` is only
required to disassemble a region. `<path>` resolves the same way the frontend
does: a `.zip` file directly, a directory containing `<machine>.zip`, or a
directory of loose ROM files.

## Selecting a range

By default the whole region is disassembled. These options (available in every
mode) narrow the output and compose with each other:

- `--start <addr>` — begin at this address instead of the origin.
- `--end <addr>` — stop at this address (exclusive). An instruction straddling
  the boundary is still printed.
- `--count <n>` — stop after `n` instructions.

Addresses are absolute — the same space as `--org` / the region origin.

```bash
# Just the routine at 0x0146-0x01FF of the Mario sound ROM
disasm machine --machine mariobros --region sound ~/mame/roms --start 0x0146 --end 0x0200

# 40 instructions from a fixed point
disasm raw --cpu z80 --org 0 program.bin --start 0x0130 --count 40
```

## Banked ROM

Bank switching (e.g. Crystal Castles' and Williams' program ROM) is a *runtime*
operation: the game writes a bank register to repoint an address window at a
different ROM. The standalone tool has no runtime state, so it can't know which
bank is live — the live debug UI is the bank-aware option there, since it reads
through the bus.

Instead, each bank is registered as its own region. Crystal Castles, for
example, exposes both banks (which share the `0xA000-0xDFFF` window) plus the
fixed ROM:

```bash
disasm machine --machine crystalcastles
#   disasm regions for 'crystalcastles':
#     bank0    m6502  org 0xA000  16384 bytes (0x4000)
#     bank1    m6502  org 0xA000  16384 bytes (0x4000)
#     fixed    m6502  org 0xE000  8192 bytes (0x2000)

disasm machine --machine crystalcastles --region bank1 ~/mame/roms
```

For a `raw`/`rom` dump of a banked image, use `--org` to set the window base and
`--start`/`--end` to carve out a single bank's bytes.

## Graphics: `gfxview`

`gfxview` decodes a machine's tile/sprite GFX ROM region into a PNG sheet, using
the same bit-plane layout and color PROM the runtime renderer uses (both come
from the [`gfx_registry`](../machines/src/support/gfx_registry.rs)), so the sheet is what
the machine actually draws with — a fast way to confirm a planar decode and
palette before wiring up rendering.

Omit `--region` to list a machine's registered gfx regions (no ROM path needed):

```bash
disasm gfxview --machine mrdo
#   gfx regions for 'mrdo':
#     bg         8×8     512 tiles  PROM palette
#     fg         8×8     512 tiles  PROM palette
#     sprites   16×16    128 tiles  PROM palette
```

With a region and a ROM path it writes the sheet:

```bash
# Sprite sheet, 16 per row, 3× upscaled
disasm gfxview --machine mrdo --region sprites --cols 16 --scale 3 \
    -o mrdo_sprites.png ~/mame/roms
```

- `--cols <n>` — elements per row in the sheet (default 16).
- `--scale <n>` — integer nearest-neighbor upscale (default 1).
- `-o/--out <path>` — output PNG (default `<machine>_<region>.png`).

Regions with no color PROM (e.g. Williams, which colors from RAM) fall back to a
grayscale ramp sized to the layout's bit depth.

## Video: `frameshot` and `imgdiff`

`frameshot` boots a registered machine, runs it for N frames from reset, and
writes the rendered frame to a PNG — a headless screenshot, with no SDL/egui
window. It's the fastest way to validate a machine's video output against a
reference (e.g. a MAME snapshot) in a loop.

```bash
# Boot Mr. Do! for 200 frames, dump the title screen
disasm frameshot --machine mrdo --frames 200 -o mrdo_200.png ~/mame/roms

# Compare directly against a MAME snapshot while capturing
disasm frameshot --machine mrdo --frames 3100 --compare mame_3100.png \
    -o mine_3100.png ~/mame/roms
#   wrote mrdo frame 3100 -> mine_3100.png (192×240)
#   diff vs mame_3100.png: 233/46080 (0.5%)
```

`imgdiff` compares two already-captured RGB PNGs (any size, as long as they
match), reporting the fraction of differing pixels and — with `-o` — writing a
highlight image that dims the matching pixels and paints the differences red, so
you can see *where* they disagree at a glance.

```bash
disasm imgdiff mine_3100.png mame_3100.png -o diff.png
#   diff: 233/46080 (0.51%)

# --threshold sets the per-pixel channel-sum delta that counts as "different"
disasm imgdiff a.png b.png --threshold 24
```

The `--compare`/`imgdiff` percentage is the workhorse of the render-vs-MAME
loop: capture a MAME snapshot at frame N (its Lua `emu.register_frame_done` +
`manager.machine.video:snapshot()`, headless via `SDL_VIDEODRIVER=offscreen mame
<set> -video soft`), then iterate `frameshot --compare` until the residual is
just scroll/animation phase.

### Reaching attract mode: `--nvram`, `--dump-nvram`, `--coin-at`

Some games run a lengthy self-test / factory-restore before attract mode. To get
there quickly, capture a factory-initialized NVRAM once and reload it:

```bash
# 1. Run past the self-test once and dump the (now factory-valid) NVRAM.
disasm frameshot --machine sinistar --frames 800 \
    --dump-nvram sinistar.nv -o /dev/null ~/mame/roms

# 2. Reload it to skip straight to attract, and pulse the coin to add a credit
#    (Sinistar: the coin-up "I hunger" speech). --coin-at N presses the machine's
#    `coin` control at frame N (held briefly, then released). --audio-out dumps
#    the whole run's audio as a 16-bit mono WAV.
disasm frameshot --machine sinistar --nvram sinistar.nv \
    --frames 900 --coin-at 820 --audio-out coin.wav -o attract.png ~/mame/roms
```

`--nvram` loads after reset (before the run); `--coin-at` pulses the control
whose `stable_name` is `coin`; `--audio-out` writes the run's audio for offline
comparison against a MAME `-wavwrite` capture.

Audio note: many Williams games are silent until a credit is inserted (Joust),
so a flat capture is often just silence — verify with a game that has power-on
sound (Robotron) or by inserting a coin. Sinistar's coin plays the CVSD "I
hunger": with `--coin-at`, `--audio-out` shows a ~1 s speech burst a few frames
after the coin.

For matched game states, Sinistar renders **pixel-identical to MAME** — e.g. the
self-test at frame 400 and the attract high-score table (reached via `--nvram`)
both `imgdiff` at `0/70080 (0.00%)`. A frame-number mismatch between a fresh
boot and MAME just means the two are at different points in the boot sequence
(our fresh boot is still on "FACTORY SETTINGS RESTORED" while MAME has advanced),
which is why the NVRAM shortcut is used to align states before diffing.

## Output format

Each line is:

```text
000000  34 00                   CALL  $0100
ADDRESS HEX BYTES               MNEMONIC OPERANDS
```

- **ADDRESS** — `--org` plus the byte offset, 6 hex digits.
- **HEX BYTES** — the raw instruction bytes (`byte_len` of them).
- **MNEMONIC/OPERANDS** — the same rendering the in-app debug UI shows.

Bytes past the end of the ROM, or an undecodable opcode, render as `???` with a
one-byte step, so the listing always terminates.

## Debugging workflow

This tool exists to debug sound/CPU ROMs. A typical loop (the Mario Bros sound
bug that motivated it):

1. **Dump the suspect ROM.** `disasm machine --machine mariobros --region sound
   ~/mame/roms > sound.lst`.
2. **Diff against ground truth.** Compare `sound.lst` to MAME's debugger
   disassembly (`mame mario -debug`, then `dasm`) or a datasheet. Divergence in
   mnemonics/operands points at a disassembler bug; divergence in *behavior* with
   matching disassembly points at an execution bug.
3. **Cross-reference addresses.** Because `--org` resolves branch/jump targets,
   you can follow `CALL`/`JMP` targets to the routine of interest and set a
   breakpoint there in the live debug UI (F1 → run to address).
4. **Re-dump after a fix** and confirm the bytes/decoding line up.

Because `disasm` shares the exact disassemblers used by the debug UI, what you
read here is what the emulator decodes at runtime.

## Profiling: `profile`

Profile one CPU over a movie replay and report per-routine cycle totals
as JSON: self and inclusive time plus call counts, with interrupts
attributed to their handlers. The use case is optimizing a C
reimplementation: record a gameplay movie, profile a full run, and rank
every routine by total cycles to see where the build spends its time.

```sh
disasm profile --movie run123.phmi --frames 2413 ~/ws/mame-runtime/roms/marble.zip
disasm profile --movie run123.phmi --cpu 0 --symbols game.elf -o report.json ~/ws/mame-runtime/roms/marble.zip
```

Flags mirror `replay` where they overlap: `--movie` drives the session
(the machine and its starting conditions come from the movie),
`--frames` defaults to the movie's own span, `--rom-set` overrides the
boot revision, and `--no-verify` composes for development-build ROMs.
`--cpu` selects the profiled CPU by debug-bus index (default the main
CPU); `--from-frame` seeks cheaply to a window before observing.
`--symbols` points at the game-build ELF for routine names and is
optional: addresses rank fine without it. `--out` defaults to stdout.

The report is one JSON object. The top level echoes the run (`machine`,
`movie`, `frames`, `cycles_per_frame`) beside the booked `cycles` total.
`routines` is sorted by address; each row carries the entry address,
the symbol name (empty without `--symbols`),
the call count, `self_cycles` (time in the routine itself, excluding open
children) and `total_cycles` (entry to return, including children), plus
each as a share of all booked cycles. The top-level `cycles` is the
booked total, and some routine's inclusive time always equals it exactly:
the run is one root span, so the report is self-checking. `mismatches`
counts returns with no matching call (tail-call jumps read as returns),
which resynchronize at the next matched pair instead of skewing silently.
Interrupt frames appear as routines too, named for their vectors when
symbols resolve them.

The tool stays report-only: exit 0, no thresholds, no frame or audio
output. Joining runs and comparing builds happens in a separate summary
step outside this repo, which reads one report file per run.

## Watching a recorded session: `trace --movie`

`replay` renders a movie's frames and `profile` ranks its routines; `trace
--movie` observes it with everything `trace` can do: watchpoints,
instruction traces, break addresses, event streams and hang detection, all
driven by the recording's own input instead of scripted boot inputs. The
use case is a question about a real playthrough, such as which level first
writes a record field: point a watch at the address and sweep the whole
game.

```sh
disasm trace --movie run123.phmi --watch '0:0x4009BC:w' --stop-on-watch ~/ws/mame-runtime/roms/marble.zip
```

Flags mirror `replay` where they overlap: the machine, NVRAM, DIP bytes
and per-frame input come from the movie, `--frames` defaults to its span,
and `--rom-set` overrides the boot revision. `--press`/`--move`/`--coin-at`
`--nvram`/`--dip` cannot be combined with a movie; they would set the
starting state the recording already owns. `--from-frame` seeks cheaply to
a window before observing, and `--no-verify` composes for
development-build ROMs.

## Slapstic trace: `slapstic-trace`

Boot Marble headlessly, arm the Slapstic FSM tap for a frame window, and
emit one JSON object per line: every access that moved the FSM, plus every
banked-window read with the bank it saw. The run then replays the log
against the flat 32 KB slapstic image in-process, so a window whose reads
do not all resolve fails the command instead of writing a trace that names
nothing.

```sh
disasm slapstic-trace --machine marblemadness --frames 60 ~/ws/mame-runtime/roms --out marble-slap.jsonl
disasm slapstic-trace --image homebrew.bin --frames 2 --out homebrew-slap.jsonl
```

The second form boots Marble's board from a flat homebrew image instead
of a ROM set, with no ROMs at all: the 68010 program at `$000000-$07FFFF`
followed by the 32 KB slapstic ROM, `$88000` bytes. That is the same
layout the debugger's `load_image` takes.

One object per line (no trailing blank line):

```text
{"cycle":3303408,"pc":"2FFBE","addr":"80000","bank_before":3,"bank_after":3,"state_before":"idle","state_after":"active"}
```

- **cycle** — board clock of the access, bare number. Cycles order the log;
  two events can share one (the read that armed the chip and the read that
  saw the armed state).
- **pc** — latched 68010 PC, quoted uppercase hex, or `null` before the
  first instruction boundary. It is the instruction executing while the
  access happened, which is exactly the point for prefetch arming: the
  program counter stays behind while the prefetcher ranges ahead.
- **addr** — full bus address the chip decoded, quoted hex.
- **bank_before / bank_after** — the window's bank on either side, bare.
- **state_before / state_after** — the FSM state on either side, from
  `idle`, `active`, `alt-valid`, `alt-select`, `alt-commit`, `bit-load`,
  `bit-set-odd`, `bit-set-even`.

An event whose banks *and* states match is a windowed read: before and
after are the same because a read never moves the machine. Anything else
is a transition. Replay walks the log in order, requires each event to
continue the bank and state the previous one left, and resolves every
read to `bank * 0x2000 + (addr & 0x1FFE)` inside the flat image — a gap
or an out-of-range read fails the run with the event index.

Worked example: reset to the first bank switch on the Marble set. The
first three lines of a 60-frame trace are the whole story:

```text
{"cycle":3303408,"pc":"2FFBE","addr":"80000","bank_before":3,"bank_after":3,"state_before":"idle","state_after":"active"}
{"cycle":3303408,"pc":"2FFBE","addr":"80000","bank_before":3,"bank_after":3,"state_before":"active","state_after":"active"}
{"cycle":3303464,"pc":"2FFD0","addr":"80080","bank_before":3,"bank_after":0,"state_before":"active","state_after":"idle"}
```

While executing at `$2FFBE`, a read of the window base (`$80000`, the
re-arm address) arms the chip from `idle` — bank unchanged at the boot
bank 3, which the second line confirms the next read sees. One access
later, at `$80080` (pc `$2FFD0`), a direct bank select flips the window
to bank 0 and the machine drops back to `idle`. The full 60-frame window
records 32352 events (32344 windowed reads), visits all four banks, and
replays with no unmapped gaps:

```text
slapstic-trace: 32352 event(s), 32344 windowed read(s), banks [3, 0, 1, 2] over frames 0..60 -> marble-slap.jsonl
replay: every read resolved; first switch at cycle 3303464 (bank 3->0 via active->idle)
```

The switch falls in frame 27, and the whole of that frame is committed as
the reference trace
[`docs/slapstic/marble-first-switch.jsonl`](slapstic/marble-first-switch.jsonl)
(567 events, the three above first):

```sh
disasm slapstic-trace --from-frame 27 --frames 1 -o docs/slapstic/marble-first-switch.jsonl ~/ws/mame-runtime/roms
```

A ROM-gated test in `tools/disasm` holds the live trace to it.

Two lifecycle notes. The tap arms per window (`--from-frame` seeks with
it off) and a machine reset disarms it: a reset puts the chip back on its
start bank, so events buffered across one would replay against a bank the
machine no longer holds. And the log is only as complete as the window is
quiet: coin-ups and input change which sequences the game drives, so a
reference trace names its inputs (this one uses none — a bare boot).

## Slapstic encode: `slapstic-encode`

The other direction, for homebrew. Every Slapstic presents one of four 8 KB
banks in its window, and the chip switches when the CPU touches a sequence of
addresses. `slapstic-encode` lays your four banks into the flat 32 KB image
and generates one bank-switch subroutine (a trampoline) per `--switch`:

```sh
disasm slapstic-encode --chip 103 \
    --banks b0.bin b1.bin b2.bin b3.bin \
    --switch intro=0 --switch level=1:alt --switch boss=3:bit \
    --org 0x10000 --out-image slap.bin --out-code tramp.bin --out-source tramp.s
```

```text
137412-103 (MC68010): 3 trampoline(s), 148 bytes at 0x10000-0x10093 -> tramp.bin
  0x010000  intro_direct             bank 0                14 bytes
  0x01000E  level_alt                bank 1                84 bytes, 28 NOP(s) to keep prefetches off the matchers
  0x010062  boss_bit                 bank 3                50 bytes
flat image: 32768 bytes -> slap.bin
source: tramp.s
```

- **--chip** is the part number: 101 (Empire Strikes Back's MC6809 board),
  103 (Marble Madness) or 108 (Road Runner), both on System 1's MC68010.
- **--switch NAME=BANK[:MODE][:OPTION]...** names the subroutine and the bank
  it leaves the window on, from any state the game left the chip in. The mode
  is `direct` (the default and the cheapest), `bit` or `alt`. The options are
  `word` and `select`, below.
- **--org** is where the trampoline block goes: program ROM outside the
  slapstic window, which stays mapped while a trampoline runs.
- **--banks** is optional; without it only the trampolines are generated.
  Short bank files are padded with `0xFF`.

Load `tramp.bin` at `--org` and `jsr` to an entry; when it returns, the
window holds the new bank. `tramp.s` is the same block as assembler source.
It is written as data directives (`.byte` for the 68010, `fcb` for the
6809) with each instruction's mnemonic in a comment. That way an assembler
cannot change any instruction's size or address.

The exact addresses matter because the chip decodes every bus cycle, not
only the reads a trampoline means to make: instruction fetches, stack
accesses and the 6809's dummy cycles at `$FFFF` all reach it. Checking the
address sequence alone is not enough. The 68010's alternate sequence needs
start, valid and select as three consecutive cycles, and five plain reads
always have prefetches between them. A prefetch that happens to match the
103's anywhere-matcher just before a select read swallows the select. So
every trampoline is run on the emulator's own CPU core at its final
address, with each bus cycle fed to the chip. That run starts from every
state a game can leave the chip in (idle, active, each alternate and
bitwise step), in each bank. It must return on the requested bank, switched
by the mode it names: an alternate switch that landed through a direct
select does not count. Where a prefetch lands on a matcher, NOPs move it
off. Nothing is written unless every trampoline passes.

The alternate trampoline is `cmpm.b (a0)+,(a1)+`, whose two reads are
consecutive. Its alt-start step is not an instruction at all: it is the
prefetch just before those reads, and the NOPs align it with the
matcher. The source names it:

```text
    .byte 0xB3,0x08     | 010058: cmpm.b (a0)+,(a1)+  alt valid, then alt select; alt start is the prefetch of 0x01005A just before them
```

Chip 101 has no alternate trampoline. Its alt-valid step has to be a cycle
outside the window between two reads, and the only 6809 forms found that
do that read their pointer from the window itself. The command refuses and
says why. Direct and bitwise work on all three chips.

### Standing in for a ROM routine: `word` and `select`

The options above exist for replacing a bank routine a game already has
rather than writing a new one, where matching the routine matters more than
switching cheaply. Both are MC68010 only, and both are refused where they
have no meaning (`select` without `alt`, `word` with `select`, either on the
101) by name, before any placement search.

```sh
disasm slapstic-encode --chip 103 --org 0x10000 --out-code tramp.bin \
    --switch intro=0 --switch answer=1:word --switch splice=2:alt:select
```

```text
137412-103 (MC68010): 3 trampoline(s), 92 bytes at 0x10000-0x1005B -> tramp.bin
  0x010000  intro_direct             bank 0                14 bytes
  0x01000E  answer_direct_word       bank 1, word in d0    16 bytes
  0x01001E  splice_alt_select        bank 2 pending        62 bytes, 23 NOP(s) to keep prefetches off the matchers
```

The name carries the options and the summary says what each entry leaves
behind, because `bank 2` alone would read as a switch that a fragment is not.

**`word`** makes the commit a word read whose value reaches the caller in
`d0`, zero-extended to 32 bits, instead of a byte read that is dropped.
Routines exist whose answer *is* that word: Marble's is `move.w (0,a0,d0.w),d0`
on the window, and its caller gets the bank-switch and the word together.
The zero extension is the part that is easy to miss. A caller comparing a
32-bit return against the routine's own sees the whole register, and the ROM
reaches its commit with the high half already clear, so a trampoline that
left an earlier read's leftovers up there would differ in the only place the
comparison looks. The chip cannot tell the two reads apart: A0 is in none of
the matchers, so a byte read and a word read of the same even address present
the same lines, and the two encodings are the same length, so nothing moves.

**`select`** emits the alternate sequence's select step alone, with no arm
before it and no commit after it:

```text
| bank 2 SELECTED but NOT COMMITTED: an alternate-select fragment, entry 0x1001E
| NOT a switch and NOT callable on its own. The chip must already be
| armed when this runs, and the window still shows the old bank when it
| returns: bank 2 is only pending, and the caller's own next access
| to the window commits it.
```

That is for a routine which is a *fragment of its caller's transaction*
rather than a transaction of its own, which is a shape a game's own code
takes: one entry point used both as a whole switch and as the middle of a
longer sequence. Dropping a complete trampoline into the second place arms
and commits twice and lands on the wrong bank. A fragment is proven
differently too, because it changes nothing the window shows: the run has to
start from an armed chip and end with the chip in `alt-commit` holding the
requested bank *pending*, with the window still on the bank it came in on.
Checking it against the window would pass whatever it emitted.

What the encoder still has no mode for is a sequence that **starts** the
bitwise mode and then runs the alternate one without re-arming between.
There is no mode because the modes here are switches and that is not one: from
`bit-load` the alt start, valid and select accesses are all inert, and the alt
commit address doubles as bit-load's on these chips, so the sequence loads the
bank already showing and parks the chip in a bit phase with the window
unmoved. The outcome is a no-op, not an alternate switch. A port driving a
routine with per-flag-bit arms must therefore drive them in the ROM's order
rather than treating the alternate bit as dominant;
`an_uncanceled_bit_start_swallows_the_alt_sequence_after_it` in
`core/src/device/slapstic.rs` pins it.

## Slapstic round trip: `slapstic-roundtrip`

`slapstic-roundtrip` is the proof that the encoder and the trace agree, run
on Marble's board rather than on the encoder's own simulation. It builds a
homebrew image with the encoder from three parts:

- four banks, bank `i` filled with `0x11 * (i + 1)`;
- twelve trampolines at `$10000`, one for every (mode, bank) pair, ordered
  so every switch changes the bank;
- a 68010 program at `$400` that calls each trampoline and then reads a tag
  at its own window address (`$80100 + 2k`).

It boots the image with no ROMs, traces two frames and replays the trace.
Then it checks three things, and fails if any of them does not hold:

- every windowed read resolved;
- each tag read saw the bank its trampoline switched to;
- that switch committed from its mode's own state.

```sh
disasm slapstic-roundtrip -o homebrew-slap.jsonl --out-image homebrew.bin
```

```text
slapstic-roundtrip: 12 switch(es) through every mode and bank, 120 event(s), 64 windowed read(s) over 2 frame(s)
replay: every read resolved; every tag read saw its bank, by its mode
  s01_direct   bank 3->0 via active->idle at cycle 52; tag read at $80100 saw bank 0
  s02_alt      bank 0->2 via alt-commit->idle at cycle 284; tag read at $80102 saw bank 2
  s03_bit      bank 2->1 via bit-set-even->idle at cycle 448; tag read at $80104 saw bank 1
  ...
  s12_direct   bank 2->3 via active->idle at cycle 2628; tag read at $80116 saw bank 3
trace -> homebrew-slap.jsonl
```

The trace shows the alternate trampoline's alignment working on the board.
Here are `s02_alt`'s transitions from re-arm to commit (the windowed-read
line after each in-window access is left out):

```text
{"cycle":120,"pc":"1000E","addr":"80000","bank_before":0,"bank_after":0,"state_before":"idle","state_after":"active"}
{"cycle":260,"pc":"10056","addr":"1005A","bank_before":0,"bank_after":0,"state_before":"active","state_after":"alt-valid"}
{"cycle":264,"pc":"10058","addr":"87A28","bank_before":0,"bank_after":0,"state_before":"alt-valid","state_after":"alt-select"}
{"cycle":268,"pc":"10058","addr":"87A4C","bank_before":0,"bank_after":0,"state_before":"alt-select","state_after":"alt-commit"}
{"cycle":284,"pc":"1005A","addr":"80080","bank_before":0,"bank_after":2,"state_before":"alt-commit","state_after":"idle"}
```

Alt start fires on `$1005A`, a prefetch in fixed ROM, while the PC is still
two words behind at `$10056`. The `cmpm` at `$10058` then reads valid and
select on the next two bus cycles, at cycles 264 and 268, with nothing in
between. The commit read 16 cycles later lands on bank 2: the select
address `$87A4C` carries the bank in its low bits.

The trace is committed as
[`docs/slapstic/homebrew-roundtrip.jsonl`](slapstic/homebrew-roundtrip.jsonl).
A test in `tools/disasm` reruns the round trip and compares against it, and
because it needs no ROMs, it runs in CI. A change to CPU timing moves the
cycle numbers. If the round trip still passes, regenerate the reference
with `PHOSPHOR_GOLDEN_UPDATE=1` and say in the commit why the cycles moved.
`homebrew.bin` boots in the debugger too (`load_image`), for stepping
through the switches one instruction at a time.

## Adding a machine to `machine` mode

`machine` mode is backed by the disasm registry in
[`machines/src/support/disasm_registry.rs`](../machines/src/support/disasm_registry.rs). Only
machines that register regions appear there (Mario Bros and Crystal Castles are
seeded). To expose a new machine's code ROMs, add one `inventory::submit!` per
region next to the machine's ROM definitions — see the flat `DisasmRegion`
entries in [`machines/src/mario_bros.rs`](../machines/src/mario_bros.rs), the
region-per-bank entries in
[`machines/src/atari/crystalcastles.rs`](../machines/src/atari/crystalcastles.rs), and the note in
[`machines/AGENTS.md`](../machines/AGENTS.md). For banked ROM, register one
region per bank (same `org`, a `load` closure that slices that bank, and a
distinct name). Until a machine is registered, `raw` and `rom` modes still work
for any ROM with an explicit `--cpu`.
