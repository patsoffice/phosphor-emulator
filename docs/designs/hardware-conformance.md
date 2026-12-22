# Design: Running the conformance ROMs on real hardware

> **Status: proposed.** Tracks `phosphor-emulator-9sr9`.
> Nothing here is built. The ROMs exist and run under our emulator and under
> MAME; this is about the third reader.

## Context

Two conformance ROMs exist: `machines/tests/roms/williams_video.asm` and
`roadrunner_video.asm`, described in
[`williams-video-conformance.md`](williams-video-conformance.md) and
[`roadrunner-video-conformance.md`](roadrunner-video-conformance.md). Each runs
under our emulator with no arcade ROMs, and each is cross-checked against MAME.

Every expectation in them is derived from our own board files or, increasingly,
from a schematic. That makes them a regression guard immediately and a
correctness guard only against another *model*. MAME is a second model, not an
authority: this year it has been wrong twice where we were right (the
motion-object special mask it declares and never installs,
`phosphor-emulator-h52k`; the video counter it saturates where the schematic
says it rolls over) and right once where we were wrong (the slow blit).

Real hardware is the only reader that is not a model.

## What is already true, and why this is close

The ROMs were written to need no host, and that was not for this reason, but it
is what makes this cheap:

- **They synchronise on hardware state, never on a cycle count.** Williams polls
  the video counter at `$CB00`; Road Runner polls the VBLANK level and the
  motion-object timer interrupt. A board with different cycle timings still
  lands on the same beam positions.
- **They strobe the watchdog.** Williams writes `$39` to `$CBFF`, which is what
  MAME's `williams_m.cpp` requires and therefore what the hardware requires.
  Road Runner strobes `880001` from its first instruction because that board's
  watchdog bites at 8 frames.
- **They clear their result block at entry**, so a wedged or rebooting program
  reads as a wedge rather than as a pass.
- **They assume nothing about a cold machine**, which two rounds of MAME work
  forced: the sound-latch edge, palette RAM, the motion-object list, and the
  PIA's stale interrupt flags are all initialised rather than inherited.

What they do **not** have is a way to say anything without a debugger attached.
Our harness reads the result block through `BusDebug`; the Lua scripts read it
through MAME's memory interface. On a real board there is neither.

So the work is an output channel and an operator loop. It is not new tests.

## Design

### The screen is the output channel

The verdict is 22 bytes on Williams and about 21 words on Road Runner. Render it
as hex on the display, expected beside actual, and let the operator photograph
the screen.

**Show measured numbers, not `PASS`.** A verdict that renders identically
whether or not the test ran is the failure mode this repository keeps finding,
and it would be worse here than anywhere: nobody is going to re-run a cabinet
test because a green screen looked suspicious. The raw figures are also the
interesting part, because the reason to make the trip is the handful of
questions where our derivation is uncertain, and those want a number.

Per board:

- **Williams** is a bitmap board with no character generator, so the ROM carries
  its own font: sixteen hex glyphs, 8x8, about 128 bytes, blitted per digit. The
  ROM already drives the blitter for its own test patterns, so this is a table
  and a small routine.
- **Road Runner** has an alpha layer and, on real hardware, the cartridge's real
  font ROM. Our CI-safe suite installs a synthetic font precisely because a bare
  board has none, but a hardware run has the genuine article, so text costs a
  string and a loop.

### The operator loop

Poll the board's inputs for a button and use it to page through results and to
re-run a test. Williams reads player inputs on PIA 0 at `$C804`; Road Runner has
its own input port. Both are already documented in the board files.

A test that can be re-run on demand matters more than it sounds: several of the
open questions are about a value that should be *stable*, and watching it stay
put across twenty re-runs at a cabinet is evidence a single capture cannot give.

### What must not change

**The result block stays byte-identical**, and the display code sits behind an
assembly-time flag the way `ROMBASE` already switches Williams' link address.
One source, one drift guard, and the CI-safe suites and MAME cross-checks are
untouched. A hardware build that diverged from the tested build would be
answering questions about a program nothing else runs.

## What a hardware run is for

The point is not to re-run assertions that already pass in two emulators. It is
to settle the things neither can. Ranked by whether the trip can actually answer
them:

| Question | How hardware answers it |
|---|---|
| **Does the Atari System 1 motion-object renderer draw a `$FFFF` entry?** (`phosphor-emulator-k3i6`) | Put a timer entry at X 0 and **look at the screen**. An 8x8 block is there or it is not. No instrumentation at all: the screen is the instrument. This is the cheapest and most decisive item on the list. |
| **Does the Williams video counter alias or saturate above line 255?** | The dwell ratio comes back about 2 or about 1. Derived from the schematic in [`../schematics/williams-video-counter.md`](../schematics/williams-video-counter.md); hardware is the arbiter. |
| **Is Road Runner's sound reset driven by the level of `860001` bit 7 or by its edge?** | Hold with a level write and see whether the sound CPU is actually held. Recorded as a real divergence from MAME and never settled. |
| **Is the Williams scanline count 260?** | Counter wraps against a known number of E clocks. See the dot-clock derivation. |

And one that must be struck from the list rather than carried along:

- **The Williams scanline-256 CB1 guard.** The design doc already establishes
  it is not CPU-observable. No conformance ROM can see it, on hardware or
  anywhere else, and pretending a cabinet trip could settle it would waste the
  trip.

## Costs and risks

- **Burning EPROMs.** Williams is 12 KB across three 2732s or one 27128; Road
  Runner's image replaces the motherboard BIOS rather than the cartridge.
  Ordinary work for anyone with a programmer, and the largest practical barrier
  is simply owning the board.
- **The Atari System 1 slapstic.** Checked under `phosphor-emulator-9sr9.1`:
  the image sits in the motherboard BIOS sockets (reset vectors at 0, per MAME's
  `MOTHERBOARD_BIOS` and our manifest) and no instruction touches `080000-087FFF`
  (audited address constants; MAME steps the slapstic only on accesses inside
  that window, from idle at bank 3). An idle slapstic needs no sequencing. Burn
  note: the BIOS sockets are 16 KB and the image is 8 KB, so duplicate the image
  into both halves of each 27128 and A13 stops mattering.
- **The display path is under test when the display is the output.** For the
  timing assertions that is fine, because they are measured into RAM before
  anything is drawn. For the picture questions it is not a problem but a
  feature: the screen is exactly the thing being asked about.
- **A CRT is a hostile readout.** Misconvergence, overscan and a phone camera
  all argue for large glyphs, hex rather than decimal, and no reliance on
  colour to carry meaning.
- **One person, one board, no CI.** This will never be automated and should not
  pretend to be. The output is a photograph and a note in an issue.

## What this does not cover

Anything needing a logic analyser. If a question needs to observe a signal the
CPU cannot read, a conformance ROM is the wrong instrument no matter what
machine it runs on; the CB1 guard above is the worked example.

It also does not cover audio, input hardware, or anything about the cabinet.

## Sequencing

Filed under `phosphor-emulator-9sr9`:

1. `9sr9.1` confirm the Road Runner image is slapstic-safe, because it gates the
   item with the highest value.
2. `9sr9.2` Williams on-screen results and button paging: **done**. One source
   behind `-D HWBUILD=1`, drift guard covering all three images, display and
   paging tests green, both pages screenshotted under our emulator and
   reviewed. The MAME screenshot cross-check was not run (no `mame` binary in
   this environment), so it stays open for whoever has one. Burn
   `machines/tests/roms/williams_video_hw.bin`, linked at `$D000`.
3. `9sr9.3` Road Runner the same: **done**. One source behind `-D HWBUILD=1`,
   drift guard covering both images, four display tests green, and the result
   screen rendered under our emulator with the genuine font and reviewed. Burn
   `machines/tests/roms/roadrunner_video_hw.bin`, a flat 8 KB at `0x000000`.

The order was deliberate: (1) is research and cheap, and (2) is the board we
have schematics for and the simplest display path.

### The Road Runner hardware display

One page, no paging, which is where it departs from Williams. The display is
336x240 and an alpha cell is 8x8, so 42 columns by 30 rows of the 64x32 alpha
RAM are on screen, and 21 results in two columns of eleven fit with a title and
a prompt. Williams needed two pages because it draws its own font at 2x into a
bitmap; here the hardware does the character generation and the whole verdict is
one photograph, which is better evidence than two.

The layout keeps a row of margin at the top and two at the bottom. Rendered
under our own compositor the top scanline of a row-0 glyph is already clipped,
and a CRT's overscan eats more at every edge;
`the_hardware_display_stays_inside_its_margin` is what stops a later edit
spending that margin.

**The font is the motherboard's, not the cartridge's.** `136032.104.f5` at F5 is
shared by every System 1 game, so it is present whatever cartridge is seated,
and the conformance image replaces the BIOS at L13/L12 rather than anything on
the cartridge. Its codes are plain ASCII over `0x20-0x7F`: digits at
`0x30-0x39`, `A-F` at `0x41-0x46`. Read them off a sheet of the real ROM with:

```bash
cargo run -p phosphor-disasm --bin disasm -- gfxview \
    --machine roadrunner --region alpha --cols 16 --scale 4 /path/to/roms
```

Two codes are traps, and both are recorded in `machines/src/atari/system1/board.rs`
beside `alpha_hex_code`. Code `0x20` is a **solid block** rather than a space,
so blanks are code 0, which is also what clearing alpha RAM paints. And codes
`0x01-0x1A` are a **second A-Z alphabet**, which is the one the CI-safe suite's
synthetic font defines: a string written in the low alphabet is legible in CI
and meaningless on hardware, and one written in ASCII is the other way round.
That asymmetry is why the display tests assert the character codes written into
alpha RAM rather than pixels. Rendering in CI would prove nothing about what a
cabinet shows, because CI has no real font to render through.

**Nine of the twenty-one results draw `----` instead of an expectation.** They
are the ratios the harness divides by iterations-per-line, whose value on
hardware is the measurement rather than a match. A tenth, the image checksum at
index 6, is a sum of the image and so cannot carry an expectation stored inside
that image. Its value for the committed build is **`0x0C90`**, pinned by
`the_hardware_image_checksums_to_the_value_the_design_doc_records` so this number
cannot go stale; it is also the EPROM check, since a burn that dropped or
doubled a byte shows a different number on screen.

The button is `F60000` bits 0 and 1, the two start buttons, **active low**, so
either cabinet's 1P start re-runs. A re-run jumps to the reset entry, which
clears the result block again, so a wedge on the second run still reads as a
wedge. There is no PIA to set up: `F60000` is a plain input port, which is the
one way this board is easier than Williams.

Before drawing, the build zeroes the whole 1024-entry palette and lights only
alpha color 0's three ink pens. That is what makes the display independent of
the seated cartridge: whatever tiles and motion objects are left over, and
whatever the cartridge's tile ROM holds, they draw black on black.
