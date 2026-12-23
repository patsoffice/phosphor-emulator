# phosphor-machines

Arcade and system board implementations. Each machine implements the `Bus` trait to connect CPUs to memory, I/O, and peripherals.

## Directory Layout

`machines/src` is being broken up from a flat directory of 99 files into a tree,
tracked by the `phosphor-emulator-cqbc` epic. Two kinds of subdirectory exist,
and they take **opposite** approaches to module paths. Which one you are adding
to decides which rule applies.

- **`support/` is the machine-support library**: `registry`, `rom_loader`,
  `gfx_registry`, `disasm_registry`, `input_defaults`, `scanline`,
  `simple_system`. Not machines, and owned by no board. Its paths stay **flat**:
  `lib.rs` re-exports every module at the crate root, so they are addressed as
  `crate::rom_loader` inside the crate and `phosphor_machines::registry`
  outside. The directory exists to shorten the listing, not to add a namespace.
  Two reasons, and both have to hold for a re-export to be the right call:
  `support` says nothing about what is in it, and these are public API
  (`phosphor_machines::registry` alone has 56 call sites across the harness,
  the tools and the frontend), so a path change would break downstream crates
  for no gain.

- **A board-family directory is the opposite case.** `mcr` or `williams` *does*
  say what is inside it, so a family takes honest paths (`crate::mcr::tron`)
  rather than a re-export that hides where the file lives.

Do not reach for a re-export just because it makes a move smaller. The question
is whether the directory name carries information; where it does, the path
should carry it too.

### What a board-family directory looks like

`mcr/` is the worked example, piloted in `phosphor-emulator-cqbc.3`:

```
mcr/
  mod.rs            the family's table of contents
  mcr2.rs           the MCR II board
  mcr2_machine.rs   Mcr2<G>, the generic wrapper
  mcr_91490.rs      the MCR III board
  satans_hollow.rs  game
  tron.rs           game
  tapper.rs         game
```

- **Named for the board, not the manufacturer.** `mcr`, not `bally_midway`.
  The epic's argument in full: manufacturer sorts by the label on the cabinet
  and board family sorts by what the code shares, and only the second makes
  `cd`-ing into a directory give you everything a change touches.
- **Two board generations can share one directory** when they share code. The
  91490 reuses MCR II's graphics decoders and palette word, so splitting them
  would strand the shared half.
- **Flat inside the family** while it stays scannable. Do not add `board/` and
  `games/` subdirectories to separate six files by role. When a family does
  outgrow a flat listing, nest by **sub-board** (`atari/vector/`,
  `atari/system1/`) rather than by role, because sub-board is the line the
  shared modules actually divide along.
- **A sub-board cannot be a directory when its common name is also one of its
  own games.** Namco was moved twice over this: `namco/galaga/` puts the Galaga
  game module at `namco::galaga::galaga`, and `clippy::module_inception` makes
  that a hard error under the workspace's `-D warnings`, so the nesting does not
  compile clean no matter how sensible the hardware split is. Namco is therefore
  flat with `pac_board.rs`, `galaga_board.rs` and `mappy_board.rs` beside their
  games, and each game aliases its own board on import
  (`use crate::namco::galaga_board::{self as board, ...}`) so the body of a game
  file still reads `board::TIMING` exactly as in every other family. Check for
  this collision *before* creating directories: Atari's `vector`/`system1` split
  is safe because no game is called either, but the lint is the arbiter, not
  taste. Nothing warns until clippy runs, and `cargo build` is happy either way.
- **`mod.rs` is a table of contents, not a re-export shim.** It declares the
  modules and says what each one is. Paths stay honest.
- Keep a machine's type re-export at the crate root if it already had one. The
  `pub use` block in `lib.rs` is the public name for a machine type, and moving
  the module should not move the type: `pub use mcr::satans_hollow::SatansHollowSystem;`.

**Check every referrer, not just the obvious ones.** Eight places, and a move is
not done until all eight are swept:

1. `machines/src/` itself, including the moved files' own test modules.
2. `machines/tests/` and `machines/examples/`.
3. `harness`, `tools` and `frontend`.
4. `lib.rs`, for both `mod` declarations and the crate-root `pub use` block.
5. Macro arguments, doc comments and intra-doc links, which `ast-grep` does not
   rewrite. `cargo build` catches the first, `cargo doc` the last.
6. **`docs/`**, which cites implementation files by path and line
   (`machines/src/williams/board.rs:648`), sometimes as a Markdown link whose
   target needs the same edit as its text.
7. **Tooling config that names source files as data.**
   `tools/sound-compare/targets.toml` carries a `device = "machines/src/..."`
   per row, and `docs/schematics/netlists/*.derive.toml` carries both a
   `device` and an `out` that `netlist derive` *writes to*.

   The two halves differ in whether anything notices. `targets.toml` is read by
   `sndcmp` and by nothing in the test suite, so a stale `device` there is
   silent. The netlist specs **are** covered: `tools/netlist`'s
   `the_generated_file_is_current` re-solves each spec and fails while the
   committed output differs. Because the generated file's header echoes the
   spec's `device`, editing that path makes the output legitimately stale, and
   the fix is to regenerate rather than to revert:

   ```bash
   cargo run -p phosphor-netlist -- derive docs/schematics/netlists/<spec>.derive.toml
   ```

   Expect the diff to be the header line alone. If a constant moves too,
   something other than the path changed and that is a finding, not a rename.
8. **A source path written as a string inside Rust code.**
   `tools/netlist/tests/zaxxon_derive_test.rs` opens
   `machines/src/sega/zaxxon_sound.rs` by path to lint the parts the device
   models. This compiles whatever the path says and fails only when the test
   runs, so neither the build nor a `phosphor_machines::` grep finds it. Sweep
   it with a pattern for the string rather than for the module path:

   ```bash
   sak fs grep -n '"[^"]*machines/src/[a-z_0-9/]*\.rs"' tools harness frontend machines core
   ```

The MCR pilot shipped a broken build once because the sweep stopped at `harness`,
`tools` and `frontend` and forgot the crate's own test directory, where
`clock_tree_test.rs` names boards by path. Worse, the first three moves all
shipped with stale `docs/` paths, because nothing in the build or the test suite
reads them: 25 references across 15 files had to be repaired afterward. Category
7 then went unnoticed for four moves on top of that, which is the stronger
warning: a `device =` path in `targets.toml` is read by `sndcmp`, not by rustc,
so williams, gottlieb, tkg04 and namco each shipped pointing at a file that no
longer existed.

Category 6, and the `targets.toml` half of category 7, are what nothing checks
for you at all; category 8 is checked, but only by a test that has to actually
run. Sweep them by existence rather than by eye, because a path that merely
*looks* plausible still fails:

```bash
for p in $(sak fs grep -o 'machines/src/[a-z_0-9/]*\.rs' \
    tools/sound-compare/targets.toml docs/schematics/netlists/*.derive.toml \
    | sak fs cut -d : -f 2- | sort -u); do
  [ -f "$p" ] || echo "STALE $p"
done
```

Two details in that one-liner are load-bearing. Strip the `line:` prefix with
the `cut`, or every path is tested as `12:machines/src/x.rs`, nothing exists,
and the check reports the whole file stale: a check that flags everything is as
useless as one that flags nothing. And keep the `/` in the character class, or
the pattern stops at the first directory and every already-nested path is
skipped, which reports clean for the files most likely to have moved.

### Board audio goes with its board, not in an audio tree

The 18 board-level audio files (17,897 lines, with `zaxxon_sound.rs` at 4,031
the largest file in the crate) are **not** collected into an `audio/`
directory. A sound module files exactly where the thing it models sits in the
hardware, which is the same rule as everything else here. Settled in
`phosphor-emulator-cqbc.2` on four measurements:

- **The reusable part is already elsewhere.** `DiscreteCircuit`, the
  discrete-analog runtime, is in `phosphor-core` at
  `core/src/device/discrete/mod.rs`. What lives in this crate is per-board
  wiring of that runtime, which has no more claim to a shared directory than
  any other per-board code. The argument for an `audio/` tree was to keep the
  analog modeling legible as one body of work; that is already true, in core.
- **Ten of fifteen sound modules have a fan-in of one.** `zaxxon_sound` serves
  `zaxxon` and nothing else, `congo_sound` serves `congo_bongo`, and so on.
  They are as coupled to their machine as its video code is.
- **The ones that are shared are shared *boards*.** `atari_regulator_audio` is
  Atari's Regulator/Audio II PCB 035435, driven by 8 machines;
  `namco_wsg_output` is the WSG analog stage shared by every board in that
  family. A shared board module goes at the family level, which is the existing
  rule and needs no audio-specific exception.
- **The generated tables are already submodules.** `zaxxon_sound_derived`,
  `asteroids_sound_derived` and `lunarlander_sound_derived` are `pub(super)`
  with a fan-in of one, written to sit under their parent. Pooling them
  elsewhere would mean widening that visibility for nothing.

`tools/sound-compare/targets.toml` remains the place the analog work is
surveyed as a whole. That is a catalog, and a catalog is the right tool for a
cross-cutting view: it does not require the files to be neighbors.

## Adding a New Machine

- Implement the `Bus` trait for whatever the CPU talks *to* — the board, or a small view struct over the board plus the game's bus-visible state — never for the struct that owns the CPU
- Keep CPU state and bus state in separate fields, so `cpu.execute_cycle(&mut bus, ..)` borrow-checks at a concrete type. Form the split **once per run** (per frame), never per cycle: a per-cycle split costs more than the trait object it replaces. See `docs/designs/concrete-bus-dispatch.md`
- A machine exposes one cycle as an inherent `step_cycle() -> u32` returning the instruction-boundary mask; `impl_board_debug!`/`impl_standalone_debug!` wire it to `MachineDebug::debug_tick`
- ROM loading goes through `support/rom_loader.rs` utilities (ZIP extraction is handled by the frontend's `rom_path.rs`)
- Register it with one `crate::register_machine!(JoustSystem, "joust", &["joust"], JOUST_CONTROLS);`: wrapper type, CLI name, ROM identity, control table. The macro emits the factory and the `inventory::submit!`; don't hand-write either. Two extra arms: `new = Type::new(arg)` when the constructor takes a hardware variant, and `configs = ALL_CONFIGS` when several ROM revisions are tried in turn: that arm takes an explicit `&[Revision]` (one per config, paired by position; the counts are asserted at compile time) instead of set names. A single-loader machine with several names gets one revision whose extras are aliases. A factory that does anything more (a reset after load, a non-standard loader) stays hand-written; see `starwars.rs` and `quantum.rs`
- Video rendering is per-scanline during `run_frame()`. See [Video Rendering](#video-rendering) for what that commits you to
- **Give the machine a row in `tools/sound-compare/targets.toml`.** A new machine
  cannot land without one: `every_registered_machine_is_catalogued` fails until
  it has one, which is deliberate. The row records what the board does between
  its sound chips and the speaker, and if nobody has looked, the honest status is
  `unexamined` with notes saying what the code does today. Do NOT reach for
  `partial` because a shared `DcBlocker` is applied; that claims a review nobody
  did, and the whole point of the file is that a status is a claim. This is the
  class of gap that is invisible otherwise, because the sound-chip tests pass
  whether or not the board around the chip is a wire
- Optional: to make the machine's code ROMs disassemblable by the `disasm` tool, add one `inventory::submit! { DisasmRegion { ... } }` per code region (see `support/disasm_registry.rs` and the entries in `mario_bros.rs`). It maps a region name to its CPU, origin, and a `RomRegion` loader. Purely additive; doesn't touch `MachineEntry`/`FrontendMachine`.

## Video Rendering

**New raster machines render per-scanline from live state by default.** At each
visible scanline boundary the board composites that one row out of the video
state as it stands at that moment: tilemap RAM, color RAM, scroll, tile and
sprite banks, flip, palette, and layer order. `render_frame` then copies or
resolves the finished buffer; it does not draw.

Three rules follow from that default.

- **A whole-frame render needs a comment saying why.** Sampling every layer once
  at the frame boundary is a choice to render a moment the beam never drew, so
  the reason belongs next to the code. `mcr/mcr2.rs`'s `render_frame` is the worked
  example: its scanline index does not map to a framebuffer row and the
  constants that would fix that are inside a custom LSI, so it renders
  whole-frame and says so.
- **State that cannot be read per row is an explicit snapshot, read from the
  snapshot and never re-sampled per line.** `galaga.rs`'s `star_frame` is the
  reference: the starfield's shift register is positioned by how many times it
  has been clocked since the frame began, so re-reading the scroll index per row
  would move every star below it rather than recolour one row. Its doc comment
  says what is and is not established about the part, which is the standard for
  a snapshot of this kind.
- **A snapshot that exists to compensate for whole-frame rendering is not a
  hardware latch, and its comment must say which it is.** `atari_system1.rs`'s
  `mo_shadow` was the second kind: the board's motion objects come off a
  double-buffered line buffer and the game publishes its list with a bank swap,
  so the snapshot modelled our renderer, not the circuit. It was misread as a
  latch for exactly as long as its comment described the behavior without
  naming the category. It is gone now, retired with that board's per-scanline
  migration — which is the rule: retire this kind of snapshot when the board
  goes per-scanline, keep it until then. Its removal is also a warning about
  what such a snapshot costs while it lives. It made the picture sample **two
  different moments** — sprites from the start of vblank, playfield and scroll
  from the frame boundary at the end of it — and nothing said so, because each
  half was defensible on its own.

Sprite lists are live-read on every board in the registry, walked once per
scanline into a line buffer that is displayed on the *next* line, so the correct
sampling point for row `r` is the object list as it stood at row `r - 1`. Some
sprite Y constants already fold that one-line delay in, so check the constant
before adding the delay a second time. The nine boards this was read from are
transcribed in `docs/schematics/sprite-list-scan.md`.

Two things a per-scanline board is expected to carry in its tests, because the
first alone passes on a board that never samples anything:

1. a test that a mid-frame write to a video register splits the picture at a
   stated row, and
2. a test that the frame loop actually reaches the scanline hook.

The scanline hook itself is a house pattern: `begin_scanline`, `run_scanlines`,
a scanline-outer `run_frame`, and the same boundary test in `tick` so the
debugger's single-step path samples too. `gottlieb/board.rs` and `btime.rs` are the
copies to work from. Per-row state derived from live registers is `#[save_skip]`
and reseeded from the live value after a load, or the first post-load frame
resolves against another machine's data.

**A row pass iterates the units that vary along the row**, and every board this
was got wrong on paid for it in the profile. A tilemap row crosses about 32
tiles, not 240 pixels: fetch the map cell and its 8-pixel line once per tile
(`GfxCache::row_slice`) and index it, rather than refetching per pixel — and
hoist the grid row and the line inside the tile, which `y` alone fixes. A sprite
pass walks the whole list but takes its vertical range test on the slot's Y byte
before decoding anything else, so a slot not on the line costs one read. The
shared helpers in `phosphor-core`'s `gfx::tilemap` already have the tile-outer
shape; `mrdo.rs`'s `draw_tilemaps_row` is the worked example for a board that
cannot use them directly. What a row pass must **not** do is precompute a
per-frame index of live state — that is a latch, and it reintroduces exactly
what per-scanline rendering exists to remove.

Background: `docs/designs/raster-sampling-fidelity.md`.

## Machine Traits

Every frontend-playable machine implements `MachineCore` (`run_frame`/`reset`/`frame_rate_hz`/`machine_id`) plus the capability traits `Renderable`, `AudioSource`, `InputConfigurable`, `MachineDebug`, `SaveState`, `Nvram`, and `Profilable`. A blanket impl in phosphor-core bundles all of these into the object-safe `FrontendMachine` that the registry and frontend use — never implement `FrontendMachine` directly.

Typical layout:

```rust
impl MachineCore for PacmanSystem {
    crate::machine_core_metadata!("pacman", namco_pac::TIMING);
    fn run_frame(&mut self) { /* game-specific */ }
    fn reset(&mut self) { /* game-specific */ }
}

impl SaveState for PacmanSystem {
    crate::machine_save_state!();
}

impl InputConfigurable for PacmanSystem {
    fn input_controls(&self) -> &'static [InputControl] { /* typed control table */ }
    fn handle_input(&mut self, event: InputEvent) { /* apply to hardware state */ }
}

// No battery RAM and no sub-span profiling → default empty impls
crate::impl_default_frontend_capabilities!(PacmanSystem);
```

Machines with battery-backed RAM write `impl Nvram` by hand (plus `impl Profilable for X {}`); machines with sub-span profiling write `impl Profilable` by hand (see `gottlieb/qbert.rs`).

### DIP switches

The `DipSwitchBank` table is per-game hardware data and stays hand-written; the accessor triple around it is generated:

```rust
crate::impl_dip_switches!(DkongSystem, DKONG_DIP_BANKS, board.dsw0);              // one bank
crate::impl_dip_switches!(DigDugSystem, DIGDUG_DIP_BANKS, board.dswa, board.dswb); // two
// DIPs sharing an input port with live signals: reads mask, writes merge
crate::impl_dip_switches!(GalaxianSystem, GALAXIAN_DIP_BANKS, board.in0 & DIP0_MASK, board.in1 & DIP1_MASK, board.in2 & DIP2_MASK);
```

Anything else keeps a hand-written impl — a side effect on write (`quantum.rs`), a port looked up per hardware config (`pisces.rs`), a per-variant bank table (`docastle.rs`). Note that a `self.…` expression cannot be passed as a macro argument: the generated method's `self` is a different hygiene context from the call site's.

For tests, `crate::dip_test_suite!(PacmanSystem, &[0xC9]);` generates the standard trio — power-on bytes, table validity (via `assert_dip_banks_valid`), and exhaustive per-choice and per-bank round-trip checks derived from the table itself. Machine-specific DIP facts stay hand-written beside it (see `digdug.rs`). A machine not using the suite should still call `crate::assert_dip_banks_valid(sys.dip_banks(), &[…])` rather than inlining its own validity loop.

### Input

Input is fully typed (the old name-matched `InputReceiver` / `InputButton` model is gone). Each machine defines a `&'static [InputControl]` table (stable name, label, `InputKind`, owning player, and `default_bindings`) and implements `InputConfigurable::handle_input(InputEvent)` to apply events to its hardware input state (port bits, trackball accumulators, etc.). Reuse the shared default-binding constants in `support/input_defaults.rs` (P1/P2 directions, coin/start, fire, …) so defaults stay consistent; give analog axes `InputId`s distinct from the digital controls (a single `InputId` namespace). The frontend builds key/pad/mouse bindings from `default_bindings`; nothing keys off display text.

## Board Wrapper Pattern

Games sharing hardware (e.g. Joust/Robotron on Williams, Pac-Man/Ms. Pac-Man on Namco Pac) use a two-level structure:

1. **Board struct** (e.g. `WilliamsBoard`, `NamcoPacBoard`) — owns memory and devices. Provides inherent methods: `render_frame()`, `fill_audio()`, the per-cycle board work, etc.
2. **Game wrapper struct** (e.g. `JoustSystem`) — owns a `board` field plus game-specific state. Implements `MachineCore` and the capability traits, forwarding to the board.

The CPUs live in the *wrapper*, beside the board, and the wrapper derives `BusDebug` with `#[debug_cpu]` on the CPU and `#[debug_bus]` on the board (`pacman.rs`, `galaga.rs`). A board's inherent interrupt helper is named `interrupt_state`, not `check_interrupts` — a board that also implements `Bus` would otherwise shadow itself into infinite recursion.

Obvious delegation is macro-generated, not hand-written. `impl_board_delegation!(Type, board, TIMING, ...)` expands to `Renderable` + `AudioSource` + `MachineDebug` impls with optional flags (`no_audio`, `vectors`, `overlay_stats`, `orientation`); standalone single-CPU machines use `impl_standalone_debug!`. The boundary is strict: macros may generate obvious delegation and standard save-state/core-metadata methods, but machine-specific behavior (`run_frame`, `reset`, `handle_input`, NVRAM mapping, profiling) belongs in normal trait impls in the machine file — don't widen the macro option language to hide it.

When several games share a board and differ only in what is wired to it (ROMs, inputs, a board variant), the wrapper is one generic type over a game trait, with a `pub type` alias per game: `Williams<G: WilliamsGame>` in `williams/machine.rs` (Joust, Robotron, Sinistar), `Gottlieb<G: GottliebGame>` in `gottlieb/machine.rs` (Q*Bert, Qubes), `Tkg04System<G: Tkg04Game>` in `tkg04/machine.rs` (Donkey Kong, Jr.; the I/O decode that differs is four hooks called from one shared `Bus` impl) and `System1<C: System1Cartridge>` in `atari_system1_machine.rs`. The per-game hooks are trait methods (on the game's input type where it has state of its own), so they monomorphize to direct calls. A game with no state of its own is carried as a `PhantomData<G>` field, which writes nothing and takes no component tag, so converting a positional `{ cpu, board }` wrapper that way keeps its saves loading. The delegation macros emit `impl Trait for $type` with no generics, so call them once per alias in the game's file. The game traits and markers must be `pub` (inside a `pub(crate)` module), because a public alias names them.

See `williams/machine.rs` with `williams/joust.rs` (generic, macro-delegated) and `gridlee.rs` (manual impls) as reference examples.

## Shared Board Modules

Games sharing hardware use a shared board struct. When adding a new game on existing hardware, use the appropriate board:

- `williams/board.rs` - Williams 2nd-gen (M6809 + M6800 sound)
- `namco/pac_board.rs` - Namco Pac-Man (Z80 + Namco WSG)
- `namco/galaga_board.rs` - Namco Galaga (Z80 + Namco audio)
- `namco/mappy_board.rs` - Namco Mappy (two M6809 + Namco 15XX)
- `tkg04/board.rs` - Nintendo TKG-04 (Z80 + I8035 + DMA)
- `mcr/mcr2.rs` - Bally Midway MCR II (Z80 + SSIO + CTC)
- `mcr/mcr_91490.rs` - Bally Midway 91490 5 MHz CPU board with the 91464 Super
  Video Gen (Z80 + SSIO + CTC); reuses `mcr/mcr2.rs`'s graphics decoders and palette
  word
- `atari/vector/dvg.rs` - Atari DVG vector (M6502 + DVG)
- `atari/vector/avg.rs` - Atari AVG vector (M6502 + AVG); takes the DVG's rasterizer
- `atari/vector/color_conversions.rs` - Atari's color vector conversion class
- `atari/regulator_audio.rs` - Atari Regulator/Audio II PCB 035435, 8 machines,
  vector and raster both
- `atari/system1/board.rs` - Atari System 1 cartridge motherboard (MC68010 + M6502).
  Carries the one mapped window in this crate that is **not hardware**:
  `DEBUG_SCRATCH_BASE`, 2 KB at `500000`, so a tool that calls a ROM routine
  directly has a stack that cannot land on game data. It is marked as
  not-hardware in the module header, in the `Region` variant and in its own doc
  block, because a region table a tool reads has to say which rows are the board.
  `phosphor-emulator-p4ng` tracks removing it. Do not take it as license for a
  second one: the bar it cleared is that the alternative (a stack in the game's
  own work RAM) was measured, had no placement that worked, and produced wrong
  answers rather than missing ones
- `gottlieb/board.rs` - Gottlieb System 80 (I8088 + M6502 sound)
- `btime/board.rs` - Data East btime (M6502 + M6502 sound + two AY-3-8910s),
  with a `BtimeConfig` per game for the family's variation points
- `sega/zaxxon_video.rs` - Sega Zaxxon family video (Zaxxon, Congo Bongo). A video
  engine rather than a board: it owns the GFX caches, the PROM palette, the
  ROM-resident background pixmap and sprite RAM, and each game's board keeps its
  own CPUs, memory map, control-latch bit assignments and sound path

## Reference Examples

- `williams/machine.rs` and `williams/joust.rs` - Reference for the Board Wrapper Pattern, in its generic form (Williams board)
- `support/simple_system.rs` - Minimal test harnesses: one generic `SimpleSystem<C>` over a flat bus with no I/O devices, plus the `Simple6502System`/`Simple6800System`/`Simple6809System`/`SimpleZ80System`/`SimpleI8035System` aliases and a 32-bit `SimpleSystem32<C>` for 68000-class cores. These replaced the per-CPU `simple*.rs` files; the type names survived the consolidation, the file names did not
