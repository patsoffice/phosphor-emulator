# phosphor-script

A headless [Rhai](https://rhai.rs) script runner for driving and inspecting
phosphor machines — the phosphor analogue of MAME's Lua, built on the shared
`phosphor-harness` boot harness and the `core` debug traits.

Rhai is pure Rust (no C dependency), deterministic, and sandboxed (no ambient
time/RNG, built-in operation limits), which keeps the emulator's replay honesty
intact. The trade-off — no MAME-script portability — is accepted.

The crate is split into a **library** (the engine builder + bindings, also
embedded by the frontend's live console) and this **binary**.

## Usage

```
phosphor-script run <script.rhai> --machine <name> <rompath>
phosphor-script run -e '<source>' --machine <name> <rompath>  # inline, no temp file
phosphor-script run -             --machine <name> <rompath>  # source from stdin
phosphor-script run <script.rhai>       # no pre-bound m; the script calls open(...) itself
phosphor-script machines                # registry names (valid --machine values)
phosphor-script machines <name>         # that machine's ROM sets (valid --rom-set values)
phosphor-script api [--json]            # every binding, generated from the live engine
```

With `--machine <name> <rompath>`, a machine is booted and pre-bound as the
global `m`. Without them, the script opens its own machine(s) via `open(...)` —
which also lets one script open several machines for in-repo A/B comparisons.
`--rom-set <name>` boots one revision of the pre-bound machine instead of the
default, matching the three-argument `open`. `--no-verify` boots it without
CRC32 verification, for modified or development-build ROMs (sizes are still
enforced), matching `open_lenient`. `--elf <path>` (repeatable) loads the
program's ELF files into `m`, so its address arguments can be symbols; see
[Symbols](#symbols).

```bash
# Snapshot galaga after 3100 frames (writes out.png in the current directory)
cargo run -p phosphor-script -- run tools/script/examples/capture.rhai \
    --machine galaga ~/ws/mame-runtime/roms

# Drive an imperative coin/start timeline
cargo run -p phosphor-script -- run tools/script/examples/coin_start.rhai \
    --machine galaga ~/ws/mame-runtime/roms
```

The script's `print`/`debug` output and any result go to stdout; errors go to
stderr and the process exits non-zero.

### Source forms

Exactly one of the three must be given. A one-off — take a screenshot, poke an
address, check a PC — should not cost a temp file:

```bash
# Inline: nudge marblemadness's trackball and report the PC
cargo run -p phosphor-script -- run \
    -e 'm.run_frames(300); m.input_relative("p1_trackball_x", 4.0); print(m.pc(0));' \
    --machine marblemadness ~/ws/mame-runtime/roms

# Stdin: composes with heredocs and pipes
cargo run -p phosphor-script -- run - --machine galaga ~/ws/mame-runtime/roms <<'EOF'
m.run_frames(3100);
m.screenshot("attract.png");
EOF
```

**Positionals are read differently in the inline/stdin forms.** `run` could not
grow a second positional slot without breaking `run <script> [rompath]`, so what
the positionals mean depends on whether `-e` was given: without it the first is
the script and the second the rompath; with it, the sole positional *is* the
rompath. `--rompath <path>` names it explicitly in either form, and supplying it
both ways is an error rather than a silent winner:

```
run capture.rhai ~/roms                 # script = capture.rhai, rompath = ~/roms
run -e 'print(1);' ~/roms               # rompath = ~/roms
run -e 'print(1);' --rompath ~/roms     # same, spelled out
```

Errors name the source: a script file by path, inline source as `<inline>`,
stdin as `<stdin>` — e.g. `phosphor-script: <inline>: Syntax error: …`.

### Imports

A script file resolves `import` statements relative to its own directory, so
library code can live in sibling `.rhai` files next to the script that uses
it. Inline (`-e`) and stdin (`-`) sources have no file to be relative to, so
their imports resolve from the process working directory.

**To import a library from somewhere else, give it a search path.**
`--script-path DIR` (or `-I DIR`, repeatable) adds a directory searched after
the importing script's own, and `PHOSPHOR_SCRIPT_PATH` sets the same thing as a
`:`-separated list so a shared library need not be named on every invocation:

```bash
export PHOSPHOR_SCRIPT_PATH=~/ws/project-skyhook/tests/phosphor
phosphor-script run /tmp/probe.rhai --machine skyhook ~/roms   # import "mach" resolves
```

Without that, a one-off probe has to be written into the tree beside the
library it wants, and then remembered and deleted. Script-relative resolution
stays first, so a module sitting next to the script always wins over one with
the same name on the search path.

### Parameters

`--define KEY=VALUE` (repeatable) sets `params.KEY` to the string `VALUE`.
`import` takes only a literal path, so this is how one script covers several
targets:

```bash
phosphor-script run diff.rhai --machine marblemadness ~/roms --define target=ours
```

```rhai
let entry = if params.target == "ours" { "sis_26bee" } else { 0x26BEE };
let frames = params.frames ?? "10";     // an undefined key reads as ()
m.run_until(0, entry, parse_int(frames));
```

- Values are strings. Convert with `parse_int`, or pass a `0x`/`$` hex string
  straight to an address binding, which reads it as an address (see
  [Symbols](#symbols)).
- `params` is always defined, as an empty map without `--define`, and is a
  constant. The script's own `fn`s and the top level of an imported module
  see it; a function defined *in* an imported module does not, so pass it
  what it needs as an argument.
- A malformed `--define` or a key given twice is an error, not a silent
  winner.

## API

The surface observes and drives a machine: memory read/poke, CPU pc/regs and
register writes, disassemble, run/step/run-until, inputs by stable name,
screenshot, audio capture, watchpoints, event trace, hang detection, save/load
state, and DIP editing (all below). Every method maps 1:1 onto a `DebugSession`
accessor.

### Global functions

| Rhai | Description |
|---|---|
| `open(machine_name, rom_path)` | Boot a machine and return a `Machine` handle. Throws on failure. |
| `open(machine_name, rom_path, rom_set)` | Boot one ROM revision of a machine (strict: no fallback). The set names are the machine's declared revisions; see `phosphor <machine> --list`. |
| `open_lenient(machine_name, rom_path)` | Like `open`, but skips CRC32 verification (sizes still enforced), for modified or development-build ROMs. Throws on failure. |
| `open_lenient(machine_name, rom_path, rom_set)` | Like `open_lenient`, but boots one ROM revision (strict: no fallback). |

### `Machine` methods (`m`)

| Rhai | DebugSession | Returns |
|---|---|---|
| `m.run_frames(n)` | `run_frames` | `()` — advance `n` whole frames |
| `m.load_movie(path)` | `load_movie` | `()` — reset to power-on and replay a recorded `.phmi`; errors on a movie for another machine or ROM dump |
| `m.load_movie_lenient(path)` | `load_movie_lenient` | `()` — like `load_movie`, but replays a movie recorded against a different dump of the same machine; errors on a movie for another machine |
| `m.step()` | `step` | `int` — advance one cycle; bitmask of CPUs at an instruction boundary |
| `m.read(cpu, addr)` | `read` | `int` — byte value, or `-1` if unmapped / no debug support |
| `m.read16_be(cpu, addr)` / `_le` | `read` ×2 | `int`: two bytes composed in the named order, `-1` if either is unmapped |
| `m.read32_be(cpu, addr)` / `_le` | `read` ×4 | `int`: four bytes, the same way |
| `m.pc(cpu)` | `pc` | `int` — program counter, or `-1` if none |
| `m.regs(cpu)` | `regs` | `Map` — register name → value |
| `m.disasm(cpu, addr)` | `disasm` | `String` — one instruction (empty if no debug support) |
| `m.poke(cpu, addr, value)` | `poke` | `bool` — write a debug byte; `false` if the machine has no debug support |
| `m.write_bytes(cpu, addr, bytes)` | `write_bytes` | `()`: poke an array of byte values (or a blob) to ascending addresses from `addr`. All or nothing: throws, writing nothing, if any address is I/O, unmapped or ROM, or on a value outside 0 to 255 |
| `m.set_reg(cpu, name, value)` | `set_reg` | `()`: write one register by the name `regs` reports (any case). Steps to the CPU's next instruction boundary first. Throws on an unknown name (listing the valid ones), a refused value, or a CPU without register writes (68000 only, for now) |
| `m.run_until(cpu, addr, max_frames)` | `run_until` | `int`: frame boundaries crossed before the CPU was about to execute `addr`. Throws at the bound, on a fault or halt on that CPU, or on a watchdog reset |
| `m.run_until(cpu, [addr, ...], max_frames)` | `run_until` | `int`: as above, stopping at the first address reached |
| `m.run_until(cpu, addr or [addr, ...], max_frames, #{ feed_watchdog: true })` | `run_until_with` | `int`: as above, holding the board's watchdog off for a long call (see [Planted calls](#planted-calls)). Throws on an unknown option, and on a board with no `Watchdog` device |
| `m.input(name, on)` | `input` | `()` — immediate button edge, by stable control name |
| `m.input_axis(name, v)` | `input_axis` | `()` — immediate analog value (`-1.0..=1.0`) |
| `m.input_relative(name, d)` | `input_relative` | `()` — immediate relative motion delta (trackball / spinner) |
| `m.screenshot(path)` | `screenshot` | `()` — render current frame to an RGB PNG. Throws on error |
| `m.capture_audio()` | `capture_audio` | `()`: start accumulating audio |
| `m.write_audio(path)` | `write_audio` | `int`: stop, write a 16-bit WAV at the machine's channel count, return the sample count. Throws if `capture_audio()` was never called |
| `m.frame_count()` | `frame_count` | `int` — frames run so far |
| `m.id()` | `machine_id` | `String` — machine's short id |
| `m.display_size()` | `display_size` | `[int; 2]` — native `[width, height]` |
| `m.cpu_count()` | `cpu_count` | `int` — number of CPUs on the debug bus |
| `m.devices()` | `devices` | `[String]`: every device on the bus, in declaration order |
| `m.device_registers(name)` | `device_registers` | `Map`: that device's registers; empty map for an unknown name |
| `m.load_elf(path)` / `m.load_elf([path, ...])` | `load_elf` | `()`: read the program's ELF files for symbol addresses, replacing any loaded before. Throws on a file that is missing or not ELF |
| `m.address(cpu, text)` | `address` | `int`: resolve a string address once, by the rule below. Throws if it does not resolve |
| `m.symbols()` | `symbols` | `[Map]`: every loaded symbol, by address: `name`, `addr`, `size`, `kind` (`func`, `object`, `label`, `abs`), `global`, `source` (a local's C file, or `()`), `elf` |

Every argument named `addr` above, and the address arguments of the
[watchpoint](#watchpoints) bindings, also take a **string**; so does
`set_reg`'s value, for aiming PC or a pointer register at a name. See
[Symbols](#symbols).

`input`/`input_axis`/`input_relative` take a machine's **stable control name**
(e.g. galaga's `coin1`, `p1_start`); see a machine's `input_controls()` for the
list. A name that matches no control is an error naming the controls the machine
does have, not a quiet no-op: a press that silently does not happen leaves the
machine in attract mode, which looks exactly like a machine with nothing to say.

#### Warm up past the self test before coining

**A coin inserted during a board's power-on self test is discarded, and nothing
reports it.** The script runs green, the game sits in attract, and the capture
comes out silent. Both halves of that look like a broken machine rather than a
mistimed press, which is how one such script was filed as a broken audio capture
in this tool.

The wait is per-machine and has to be measured. Two, by bisecting a fresh boot
per candidate frame and watching for the coin sound:

| machine | coin accepted from about |
|---|---|
| pacman | frame 290 |
| galaga | frame 862 |

To measure another, open one machine per candidate and look for any sign the
coin landed. A sound chip's volume registers are the cheapest:

```rhai
let roms = "/path/to/roms";
for n in [200, 400, 800, 1600] {
    let mm = open("galaga", roms);
    mm.run_frames(n);
    mm.input("coin1", true); mm.run_frames(10); mm.input("coin1", false);
    let peak = 0;
    for i in 0..120 {
        mm.run_frames(3);
        let r = mm.device_registers("Namco WSG");
        let v = r["VOL0"] + r["VOL1"] + r["VOL2"];
        if v > peak { peak = v; }
    }
    print("coin at " + n + " -> peak volume " + peak);
}
```

When the exact number does not matter, overshoot: `run_frames(3100)` clears both
of the above with room to spare and costs well under a second headless. It is
not a number anyone has checked against the whole registry, so a machine that
still will not coin up wants the measurement above rather than a larger guess.

A movie sidesteps the question entirely, because it carries the timing that was
recorded with it.

Pick the one the machine actually consumes. Trackball and spinner games (Marble
Madness, Crystal Castles, Missile Command, Quantum, Tempest) accumulate
`input_relative` deltas into a wrapping counter and ignore `input_axis`
entirely; self-centering sticks and yokes (Star Wars, I Robot) take
`input_axis`. Relative deltas accumulate until the machine drains them, so
sustained motion is one call per frame:

```rhai
for i in 0..60 { m.input_relative("p1_trackball_x", 3.0); m.run_frames(1); }
```

`poke` writes to backed memory: RAM, or ROM, which it patches. I/O and
unmapped addresses are ignored (as a
memory-viewer poke would be). It is an explicit *debug* write, distinct from the
legitimate machine inputs `input` drives — and it records a
`DebugAccessSource::Frontend` event, so with tracing on a poke shows up in
`events()` tagged `frontend`, never masquerading as a hardware store.

`write_bytes` is the same write for a run of bytes, with two differences: it
checks every address before writing any, and it throws on an address the CPU
cannot write (I/O, unmapped or ROM) instead of skipping or patching it. A
fixture that lands half in RAM is worse than one that fails. Bytes go to
ascending addresses, so a 68000 word or long is its big-endian bytes in order:

```rhai
let v = 0x00401234;
m.write_bytes(0, SCRATCH_SP + 4, [(v >> 24) & 0xFF, (v >> 16) & 0xFF, (v >> 8) & 0xFF, v & 0xFF]);
```

**ROM is refused because a patched fixture looks fine and is not.** The
debugger's writes to ROM read back, but the routine's own stores there are
dropped. A trap cell and stack frame typed as `$040160` (System 1 program ROM)
for `$400160` (work RAM) planted cleanly, and the call then spun forever on a
loop counter that could not change. `write_bytes` names the address on the
spot instead. Use `poke` when patching ROM is the point.

The check is only as fine as the board's debug map. A register a board decodes
in its bus code rather than its map (System 1's I/O is like this) is refused as
"not backed memory" rather than as I/O. A board with no address space for the
CPU cannot tell RAM from ROM, and there backed memory is accepted.

### Planted calls

`write_bytes` (or `poke`), `set_reg` and `run_until` together call one ROM
function with exact arguments and stop when it returns, so a committed script
can assert what a routine does without driving the game to it. On a 68000, the
return address is a scratch cell holding `ILLEGAL` (`$4AFC`), and `run_until`
stops *before* executing it, so no exception is involved when the call returns
normally:

```rhai
// The ILLEGAL cell, then a frame: return address, then the arguments as longs.
m.write_bytes(0, TRAP, [0x4A, 0xFC]);
// ...write the fixture, and TRAP, slot, x, y at SCRATCH_SP...
m.set_reg(0, "sr", 0x2700);       // first: masks interrupts before PC moves
m.set_reg(0, "a7", SCRATCH_SP);
m.set_reg(0, "pc", 0x17CB8);
m.run_until(0, TRAP, 10);          // throws on the bound, a fault or a reset
if m.regs(0)["D0"] != 1 { throw "expected a hit"; }
if m.regs(0)["A7"] != SCRATCH_SP + 4 { throw "stack not restored"; }
```

- Use SR `$2700` unless the routine needs interrupts: with the mask at 0 the
  game's interrupt handlers run mid-call and can change RAM around the fixture.
- The third argument of `run_until` counts **frames**, not instructions or
  steps, and every form returns the same thing: the frame boundaries crossed
  before the stop, 0 when the call ended inside the frame it started in. The
  array form does not say which address it stopped at; `m.pc(cpu)` does, since
  the CPU is left about to execute it. On a throw there is no return value,
  and the message says where the CPU got to.
- `run_until` steps by cycle, about 60 frames a second on System 1 in a release
  build. A leaf call ends inside its first frame, so a bound of a few frames is
  plenty; the bound only costs anything when the call hangs.
- A fault inside the call throws at once, naming the exception, and stays in
  `exceptions()`. On a board with a watchdog (System 1 reboots after 8 VBLANKs)
  a hang that outlasts it throws as a watchdog reset rather than a timeout.
- A call that is long rather than hung needs the watchdog held off. With SR
  `$2700` the game's main loop never runs, so nothing strobes it, and `poke`
  cannot either (it ignores I/O addresses). Pass `#{ feed_watchdog: true }`:
  the countdown restarts when the call starts and at every frame boundary in
  it, as the game's own strobe would. A hang then ends at `max_frames` instead
  of in a reboot, so size the bound as the longest the call may honestly take.

  ```rhai
  m.run_until(0, TRAP, 120, #{ feed_watchdog: true });   // about 2 s if it hangs
  ```
- The machine is left mid-game after a planted call. Start each case from a
  fresh `open`, or from a [`snapshot`](#save-state--reset) taken once and
  restored per case, rather than running on from the stop. `restore` rather
  than `load_state`: it puts the session's clock back too, which matters as
  soon as a case reports a frame number or drives scheduled input.
- The same sequence is available to Rust callers as `CallSpec` and
  `SessionMut::call`, which own the sentinel, the `sr`-before-`pc` ordering and
  the watchdog option, and which report the writes the call made so a caller can
  tell a working call from a quiet one. There is no rhai binding for it yet; in
  a script the recipe above is still the way.

### Differential call oracle

Compare two runs of one routine on byte-identical entry state: snapshot at the
call site, run the reference, restore, run the candidate, compare. The effect
set is **derived** from the machine's own save layout rather than declared, so a
script never says which bytes to compare and cannot pick the wrong ones.

Every input is a map field, so a routine table can carry the declarations in the
same row as everything else. See
[`docs/designs/snapshot-call-oracle.md`](../../docs/designs/snapshot-call-oracle.md)
for why the pieces are shaped this way.

| Rhai | Returns |
|---|---|
| `m.chunk_map(snapshot)` | `ChunkMap`: every saved field with its byte range. Build once and reuse; the layout is fixed while the machine is open |
| `map.names()` / `map.paths()` | `array`: the fields, by leaf name or `/`-joined path |
| `map.field(path)` | `map`: `name`, `path`, `len`, or empty if unknown |
| `classification(#{...})` | `Classification`: chunk path to one of `state`, `cycle_derived`, `compared_elsewhere`, `correspondence`. Throws on any other word, naming the four |
| `m.writable_regions(cpu)` | `array` of `#{name, base, len, banked}`; `base` is `()` for a banked region, which has no single placement |
| `m.plant_call(#{...})` | `CallOutcome`: plant a call and run it to its return |
| `m.run_until_observed(cpu, addr or [addr, ...], max_frames, #{feed_watchdog})` | `WindowOutcome`: the same, for a run that was not planted |
| `m.compare(#{...})` | `EffectReport` |

Both outcome types answer `frames_crossed()`, `traced()`, `discarded()`,
`write_count()`, `writes()` and `writes_to(addr)`; `CallOutcome` adds
`interrupts_masked()`. They exist as a pair so neither side of a comparison has
to bracket the trace by hand: forgetting to drain it before a window inflates
the count, which turns an `agreed_unwitnessed` into an `agreed`. `discarded()`
says how many stale events the window dropped rather than counting them.

Two things a snapshot comparison cannot see, and `writes_to` can:

- **An idempotent store.** A routine storing the value already present changes
  nothing and still did work. `$160F6`'s dominant behavior is clears of cells
  that already hold zero.
- **A second delivery to one register.** Two writes to a sound latch in one
  window leave only the second behind, so the first is unrecoverable
  afterwards. `sis_diesound` issues `$3A` then `$3B`.

**`plant_call`** takes `entry`, `stack`, `sentinel` (required), plus optional
`cpu`, `regs`, `mask_interrupts` (default `true`), `max_frames` (default 1) and
`feed_watchdog`. It writes the sentinel at `stack`, sets `sr` before `pc`, and
stops on the sentinel. `pc`, `a7`, `sr` and `sp` are refused in `regs`, since
the call owns them. Named `plant_call` because rhai owns `call` as the
function-pointer operator.

```rhai
let out = m.plant_call(#{
  "entry": 0x160F6, "stack": 0x401F00, "sentinel": 0x401A00,
  "regs": #{ "a6": frame }, "mask_interrupts": true, "max_frames": 2,
});
out.write_count()   // writes the call made, when trace(true) is on
out.traced()        // whether anything was watching at all
```

**`compare`** takes `map`, `rules`, `before`, `reference`, `candidate`, plus
optional `cpu`, `witness`, `correspond`, `stack_floor` / `stack_pointer` and
`registers`.

| Report method | Returns |
|---|---|
| `report.verdict()` | `agreed`, `agreed_unwitnessed`, `differs`, or `unclassified` |
| `report.effects()` | `array` of `#{addr, region, path, offset, before, after}` |
| `report.unchanged()` | `array`: comparable fields that held still |
| `report.unclassified()` | `array`: differing fields nobody classified |
| `report.correspondences()` | `array` of `#{what, outcome, failed}`; outcome is `matched`, `neither`, `mismatched` or `unresolved` |
| `report.register_failures()` / `register_permitted()` | `array` of `#{name, reference, candidate}` |
| `report.witnessed()` | `int`: writes seen, or `-1` when nothing was watching |
| `report.to_string()` | the formatted report, for printing |

- **`agreed_unwitnessed` is not a weaker way of saying `agreed`.** A comparison
  cannot see a write that stores the value already there, so byte equality does
  not establish that either run did the work. Pass `witness` (from
  `out.write_count()`) to earn `agreed`. A `witness` of 0 stays unwitnessed:
  arming a watch and seeing nothing is the same evidential position as not
  arming one.
- A row therefore wants **a budget and a quota**, not a call count: how long it
  may search and how many *witnessing* calls it needs. A routine that fires
  every frame and writes nothing will otherwise give a green run over a window
  in which neither side did anything.
- `unclassified` outranks `differs`, so a field nobody classified reads as a
  question rather than as a result.
- `correspond` takes `[[addr, field, len], ...]`: a value the candidate writes
  to `addr` in memory and the reference writes to a named device field. It
  compares **deltas**, so "both changed to the same bytes, or neither changed".
  Comparing values would fail on every call where neither side delivers,
  because a latch keeps the previous request while a mailbox holds nothing.
- `stack_floor` masks the dead frame a returning routine leaves: the window is
  `floor..stack_pointer`, and the region and its base are found from the floor.
  A floor is needed as well as a stack pointer because a stack and the
  program's globals share a region, and masking everything below the pointer
  would mask every global.
- `registers` is `#{ answer, reference, candidate }`, where the two are
  `m.regs(cpu)` maps and `answer` says whether the routine returns a value.
  D2-D7 and A2-A6 must match, D1/A0/A1 are reported as ABI-permitted and never
  fail, D0 follows `answer`, and the PC is not compared.

```rhai
let before = m.snapshot();
let map = m.chunk_map(before);
let rules = classification(#{ "Work RAM": "state", "System1.cpu": "compared_elsewhere" });

m.run_until(0, RTS, 2);                   // the reference routine
let reference = m.snapshot();
let ref_regs = m.regs(0);

m.restore(before);
let out = m.plant_call(spec);             // the candidate
let candidate = m.snapshot();

let report = m.compare(#{
  "map": map, "rules": rules,
  "before": before, "reference": reference, "candidate": candidate,
  "witness": out.write_count(),
  "stack_floor": 0x401C4C,
  "correspond": [[0x401C48, "AtariSystem1SoundBus.soundlatch", 1]],
  "registers": #{ "answer": false, "reference": ref_regs, "candidate": m.regs(0) },
});
print(report.to_string());
if report.verdict() == "differs" { throw "effects differ"; }
```

### Symbols

With the program's ELF files loaded (`--elf game.elf` for the pre-bound `m`,
or `m.load_elf(path)` on a machine the script opened), an address can be
written as a string instead of an `int`. One script can then run against two
builds whose routines sit at different addresses:

```rhai
m.load_elf("build/game.elf");
m.set_reg(0, "pc", "sis_26bee");
m.run_until(0, "trap_cell", 10);
let lo = m.read(0, "tab_lo");
let entry = m.address(0, "main");     // resolve once, keep the int
```

A string address is read by the same rule the MCP debugger applies:

- **`file:line`** (`main.c:42`): the lowest address that line's code starts
  at. Needs an ELF built with `-g`.
- **A name**, with an optional offset: `vblank_count`, `table+$10`,
  `main+0x1A`, `buf-2`. The offset is hex with `0x` or `$`; a single digit
  reads the same in both bases and is allowed bare.
- **A hex number** with `0x` or `$` (`"0x26BEE"`), so an address that arrives
  as text, from a generated `import` file say, needs no parsing in the script.
  Bare digits (`"26BEE"`, `"400010"`) are refused as ambiguous.

A symbol names addresses only on the CPUs that run its file's architecture: an
M68k ELF names 68000 addresses, never a sound CPU's. The `watch` family acts on
every CPU, so its string forms resolve on the first CPU the name applies to.

Every failure throws, naming why: no ELF loaded, an unknown name (with
suggestions), a name defined in more than one file, a CPU the file does not
apply to. That includes `read` and `disasm`, whose `int` forms return `-1` or
an empty string for an unmapped address: a misspelled name is a bug in the
script, not a hole in the memory map.

The table describes the program, not the machine, so it survives `reset` and
`load_state` and is not saved in a state. Load it again after rebuilding the
ELF; nothing checks that it matches the ROM.

### Devices

`devices()` lists what the board declares and `device_registers(name)` reads
one. This is the only route to state that is **neither memory nor a CPU
register**: a sound board's mix latch, a ROM bank select, an inter-CPU handshake
flag, an FM chip's routing pins.

```rhai
m.run_frames(600);
let r = m.device_registers("Sound");
print(`mix=${r["MIX"]} bank=${r["BANK"]} pan=${r["YM_PAN"]}`);
```

Selected by name rather than index, because the index is an accident of
declaration order and a script that hard-codes one breaks silently the next time
a board grows a device. An unknown name gives an empty map rather than an error,
so a script sweeping several machines can ask without guarding.

What a device exposes is its own `Debuggable::debug_registers`, so the answer to
"why can't I see X" is usually that the device has not been asked to show it.
That is worth fixing in the device rather than working around in the script:
these bindings exist because answering "does this game ever pan the FM" once
required accessors compiled into three crates and then removed again.

### Input movies

`m.load_movie(path)` binds a recorded session (see `docs/designs/input-movie.md`)
and resets to power-on. Subsequent `run_frames` deliver the recording — there is
no separate "play" call, because the session's frame loop already applies a bound
movie.

The point is sampling a run cheaply. `disasm replay --frames N` re-runs from
frame 0 for every sample, so hunting for a golden-pin frame costs a whole replay
per guess; a bound movie boots once and walks forward:

```rhai
let m = open("burgertime", "/path/to/roms");
m.load_movie("burgertime-1787015412.phmi");
let prev = 0;
for f in [1500, 2500, 3300, 4324] {
    m.run_frames(f - prev);
    prev = f;
    m.screenshot("bt_" + f + ".png");
}
```

Four samples of a 4324-frame recording take about seven seconds that way, against
~11,600 frames replayed if each were its own `disasm replay`. See
`examples/sample_movie.rhai`.

A movie recorded for another machine, or against a different ROM dump, is
refused before the reset — the first would bind against a control table it was
never recorded against, the second would bind fine and then silently diverge.
The ROM-digest check is skipped only for a session wrapping a machine someone
else booted (the in-frontend console), which has no ROM path to re-derive it
from.

`m.load_movie_lenient(path)` lifts the second refusal on purpose: the machine
check stays, but a recording from another dump of the same machine binds, with
a warning naming both digests. Divergence past the bind is the caller's
problem, so this is for comparing builds of the same game — a MAME dump
against a development build, say — not for mixing games.

### Watchpoints

Set a watchpoint on an address, run frames or step, then drain the hits. The
`kind` is `"read"`, `"write"`, or `"access"` (both).

| Rhai | Fires when | Returns |
|---|---|---|
| `m.watch(addr, [len,] kind)` | any matching access | `int`: CPUs watched |
| `m.watch_value(addr, [len,] kind, v)` | accessed value `== v` | `int` |
| `m.watch_changed(addr, [len,] kind)` | value differs from last | `int` |
| `m.watch_bits(addr, [len,] kind, mask, expected)` | `(value & mask) == expected` | `int` |
| `m.watch_cpu(cpu, addr, [len,] kind)` | any matching access, one CPU | `()` |
| `m.clear_watchpoints()` | — | `()` |
| `m.hits()` | — | `[Map]` — drains the collected hits |

Each hit is a map: `cpu`, `addr`, `kind`, `value`, `width`, `pc` (`-1` if
unknown), `cycle`, `source`, `region`, and `dropped` (how many hits were lost
right after this one because the machine's queue was full; see below).

**A watchpoint is on one byte, and any access that covers the byte fires it.**
The 68000's bus is a word wide, so a long write is two word writes and a byte
at an odd address is usually written as half of a word that starts below it. A
watch on `counter+3`, the low byte of a long, fires on the second of those word
writes. The hit describes the *access*: its `addr` is where the word started,
and `value` and `width` are the whole word, so one access is one hit however
many watched bytes it covers. A condition is compared against the access as
seen from the watched byte: all of it when the access starts there, the bytes
from the watched address on when it starts below. So `watch_value("counter+3",
"write", 42)` matches a word write whose low byte is 42, and a watch on the
word's own address still compares the whole word.

**`len` covers a range**: `len` bytes from `addr`, which is what a struct, a
tilemap row or a whole latch needs. `m.watch(0x3c00, 8, "write")` is all eight
lines of Asteroids' 74LS259, where watching the fire line alone cannot tell
"the game holds this line" from "the game rewrites the latch every frame for
its own reasons". Every family takes it in the second position, and omitting it
means one byte, so a call written before ranges existed means what it did. The
`len` and the 1-to-4096 bound are the same as the MCP `watch` tool's, so the
two instruments refuse the same requests.

A range is one watchpoint **per byte, per CPU**, because an address space
matches addresses rather than spans, and every access to a flagged page is
checked against all of them in a linear scan: the work a watch adds to the hot
path grows with its length times the CPU count, and 4096 bytes on a four-CPU
board is 16384 entries. One access that covers several watched bytes is still
one hit, since the hit describes the access. A length of zero, a negative one
(a computed `end - start` with the ends the wrong way round), or one past 4096
throws rather than quietly arming one byte and reporting success, which would
read downstream as "the game never touched the rest of it". Past the bound, the
[event trace](#event-trace) is the cheaper instrument.

**Watch all CPUs by default.** `watch*` set on *every* CPU, because watchpoints
are scoped per CPU and on multi-CPU boards a video/scroll register is often
written by a *sub*-CPU, not the main one — a single-CPU watch would silently
catch nothing. (On galaga, `0x9100` is written mostly by CPU 1, not CPU 0.) Each
hit's `cpu` field says which CPU fired; use `watch_cpu` to target one
deliberately. `hits()` accumulates across a whole run (hits are drained after
each frame/step so a hot address doesn't overflow the machine's 4096-entry
queue); a single frame can still drop hits past 4096, so `step()` gives exact
capture. The queue was 64 entries until a 960-cell tilemap watch (about 2000
writes a frame) showed how little that held.

**Past 4096 in a frame the queue stops accepting hits, and `dropped` says so**,
as does a warning in the log (`RUST_LOG=warn`).
What survives is the oldest 4096, in the order they fired, so a capture is always
a correct *prefix*; the hit it stopped at carries a nonzero `dropped` counting
what was lost right after it. Summing `dropped` over a run is how a script tells
a complete capture from a truncated one, without measuring the busiest frame by
hand:

```rhai
let kept = 0; let lost = 0;
for f in 0..900 {
    m.run_frames(1);
    for h in m.hits() { kept += 1; lost += h.dropped; }
}
print(`${kept} kept, ${lost} lost`);      // lost == 0 means the capture is whole
```

When `lost` is not zero, partition the traffic with a *condition* rather than
reaching for `step()`: the condition is evaluated in the address space, so a
filtered watchpoint never queues the hits it excludes. Sweep one machine per
slice and merge the runs on each hit's `cycle`, at a few seconds a slice.

```rhai
// One slice: only address-latch writes whose top three bits are `top`.
m.watch_bits(0x2000, "write", 0xE0, top);
for f in 0..900 { m.run_frames(1); for h in m.hits() { print(`${h.cycle} ${h.value}`); } }
```

Both routes agree on Toobin's YM2151 register selects: a single unconditioned
watch keeps 3693 and reports 131 dropped, and eight conditioned slices recover
all 3824 with every slice under the cap. The 3693 it kept are the first 3693 of
the 3824, in order.

```rhai
m.run_frames(3100);
m.watch(0x9100, "write");
m.run_frames(600);
let hits = m.hits();
print(hits.len() + " writes");            // assert on the count to fail loudly on zero
for h in hits { print("cpu" + h.cpu + " wrote " + h.value); }
```

### Event trace

The bus event trace is **CPU-agnostic**, **region-tagged**, and **mirror-resolving**
— strictly better than watchpoints for "which registers are written, and when
within a frame". (Satan's Hollow writes its palette through a VRAM mirror; an
address-exact watchpoint on the un-mirrored base would miss it, but the trace
records it against the resolved region.)

| Rhai | Returns |
|---|---|
| `m.trace(on)` | `()` — enable/disable recording (enabling starts clean) |
| `m.trace_enabled()` | `bool` |
| `m.events()` | `[Map]` — drains the collected events |

Each event is a map: `cycle`, `kind` (`"mem wr"`, `"io wr"`, `"dev wr"`, …),
`write`, `source`, `cpu` (`-1` if n/a), `pc`, `addr`, `value`, `width`,
`region`, `device`, `detail`. Like `hits()`, events accumulate across a run
(drained after each frame/step) and `events()` drains them. Bus-event tracing is
wired for `AddressSpace16/32` boards; a machine without it records nothing.

Filter writes on `write` rather than on the label. It is true for a store the
CPU made (`mem wr`, `io wr`, `dev wr`) and false for `dma wr`, which is somebody
else's write; the obvious guess of a label ending `wr` catches both.

```rhai
m.run_frames(400);
m.trace(true);
m.run_frames(1);                          // capture exactly one frame's writes
for e in m.events() {
    if e.kind == "mem wr" { print(e.region + " <- " + e.value + " @cycle " + e.cycle); }
}
```

### Hang detection

Per-frame PC sampling that flags a CPU stuck in a tight loop (an idle/boot
hang). `detect_hangs()` uses the Dig Dug defaults (8-byte window, 120-frame
threshold); `detect_hangs(window, threshold)` overrides them.

| Rhai | Returns |
|---|---|
| `m.detect_hangs()` / `m.detect_hangs(window, threshold)` | `()` — enable |
| `m.hangs()` | `[Map]` — drains reports (`cpu`, `pc`, `window_lo`, `window_hi`, `frames_stuck`) |
| `m.exceptions(cpu, interrupts, count)` | `[Map]`: drains exceptions taken since boot (`frame`, `cpu`, `kind`, `label`, `pc`, `seq`, `line`). `cpu` is an index, or negative for every CPU; `interrupts` includes hardware interrupts (left out by default, since a game takes one or more a frame); `count` caps how many of the most recent are returned. `kind` is one of `"fault"`, `"trap"`, `"halt"`, `"interrupt"`. |

`run_frames` samples every CPU once per frame; a CPU whose PC stays within
`window` bytes for `threshold` frames reports once, then stays quiet until it
moves on.

### Save state & reset

Two pairs, for two different jobs.

**`save_state` / `load_state`** are the save *file* pair: the snapshot is a
`Blob` a script holds in a variable, and the restore puts the machine's bytes
back. It does not put the session's clock back, so the frame counter stays
where it got to.

| Rhai | Returns |
|---|---|
| `m.save_state()` | `Blob`: machine state (throws if the machine has no save-state support) |
| `m.load_state(blob)` | `()`: restore it (throws on a bad or incompatible blob) |
| `m.reset()` | `()`: power-on reset; zeroes the frame counter and clears the watchpoint/event/hang/exception accumulators |

**`snapshot` / `restore`** are the *rewind* pair: a point on the timeline, with
the machine's state and the session's position together. Use these to come back
to a place and carry on, which is what measuring the same routine twice needs.

| Rhai | Returns |
|---|---|
| `m.snapshot()` | `Snapshot`: machine state plus the frame counter, the cycles into the frame, and a bound movie's cursor |
| `m.restore(snapshot)` | `()`: come back exactly, including the clock (throws if the snapshot came from another machine) |
| `snap.frame()` / `snap.frame_tick()` | `int`: where it was taken |
| `snap.machine_id()` | `string`: which machine it came from |
| `snap.len()` | `int`: bytes of machine state, for budgeting a ring of them |

Prefer `restore` whenever the script will keep running afterwards. `load_state`
zeroes the cycles-into-frame and leaves the frame counter alone, so after it the
session's idea of where it is no longer matches the machine: scheduled input, a
bound movie and every frame number reported are measured against a frame the
machine is not on. That difference does not show up until something depends on
the clock, which is why the rewind pair exists separately.

```rhai
m.run_frames(3100);
let checkpoint = m.snapshot();
m.input("coin1", true); m.run_frames(8); m.input("coin1", false);
m.run_frames(600);
m.restore(checkpoint);           // back to the attract screen, clock and all
print(`back at frame ${checkpoint.frame()}`);
```

A `Snapshot` is opaque: a script holds it and hands it back. That is what lets
it carry the clock and refuse a restore onto a different machine, neither of
which a bare `Blob` can do.

### DIP switches

Read and edit DIP configuration — sweep coinage, lives, difficulty, or bonus
thresholds without recompiling or hand-editing NVRAM.

| Rhai | Returns |
|---|---|
| `m.dip_banks()` | `[Map]` — bank metadata (see below) |
| `m.dip_bank(bank)` | `int` — live byte of a bank |
| `m.set_dip_bank(bank, value)` | `()` — replace a bank's whole byte |
| `m.set_dip_option(bank, option, value)` | `()` — set one option (masked into the byte) |
| `m.set_dip(option_name, choice_label)` | `bool` — set by name; `false` if not found |

`dip_banks()` returns `{ name, options: [{ name, mask, apply, choices:
[{ label, value }] }] }`; `apply` is `"immediate"` or `"on_reset"` (an
`on_reset` option only takes effect after `m.reset()`). `set_dip` is the
ergonomic path — `m.set_dip("Difficulty", "Hard")` — resolving the option and
choice from that metadata.

### Results

By default a script's only output channel is `print`, so a caller reads a
verdict by grepping prose. `--json` makes the verdict a value: the script's
final expression is written to stdout as JSON, and `print`/`debug` move to
stderr so stdout carries only the result.

```bash
phosphor-script run probe.rhai --machine skyhook ~/roms --json | jq .verdict
```

```rhai
let hits = machine().hits();
print(`watched ${hits.len()} writes`);          // stderr
#{ verdict: if hits.is_empty() { "clean" } else { "wrote" }, hits: hits.len() }
```

- Maps, arrays, strings, numbers, booleans, blobs (as byte arrays) and `()`
  (as `null`) convert. A custom type is an error naming the type rather than a
  stringified placeholder: a script ending on `m` has not produced a result,
  and `"Machine"` in the output would be a verdict that looks like data.
- Without `--json` nothing extra is written, so existing scripts are unchanged
  whatever their last expression happens to be.

### Writing helpers

A Rhai `fn` is **pure**: it cannot see the scope that calls it, so it cannot
read the pre-bound `m`. Worse, finding that out costs a whole run, because
`Variable not found: m` arrives when the function is *called* rather than when
the script is parsed, and by then the machine has booted and run however many
frames the script asked for.

Use **`machine()`**, which returns the same handle and is a registered function
rather than a variable, so a helper can reach it with nothing threaded through:

```rhai
fn counter() { machine().read(0, 0x401302) }   // works
fn broken()  { m.read(0, 0x401302) }           // Variable not found: m, at call time
```

`m` is still bound and is still the shorter spelling at the top level, where it
works. `machine()` is defined only when `--machine` and a rompath pre-bound one;
a script that calls `open(...)` itself holds its own handle already.

The same restriction is why `params` has the carve-out described under
[Parameters](#parameters): a function defined inside an imported module cannot
see it either.

### Byte order

`read16_*` and `read32_*` spell the byte order rather than defaulting it,
because nothing in the debug surface reports a CPU's endianness and a wrong
guess produces a plausible wrong number instead of an error. A 68000 board
wants `_be`, a Z80 or 6502 board `_le`:

```rhai
let score = machine().read32_be(0, 0x401302);   // System 1, 68000
let lives = machine().read16_le(0, 0x4E00);     // a Z80 board
```

They exist so that each consumer does not write its own `rd16`/`rd32` and
decide the order again. Any byte unmapped makes the whole read `-1`: a composed
value with a hole in it is not a value.

### Gotchas

- **A negative hex literal does not parse.** `-0x20` is a syntax error
  (`Invalid number: 'x20'`): Rhai's tokenizer reads `-0` and then chokes on the
  rest. A space fixes it, and so does decimal or a subtraction:

  ```rhai
  let a = -0x20;      // Syntax error: Invalid number: 'x20'
  let b = - 0x20;     // -32
  let c = -32;        // -32
  let d = base - 0x20;
  ```

  This is upstream in Rhai rather than in these bindings, so it is a thing to
  know rather than a thing to fix here.

### Determinism & safety

- No ambient time or RNG — Rhai's default engine exposes neither, and the
  bindings add none.
- Runaway guards: the engine caps total operations and call-nesting depth, so an
  infinite loop or unbounded recursion always terminates.
- Read-first at heart: most of the surface observes and drives legitimate
  inputs. The writes it does allow — `poke`, DIP edits, `load_state`, `reset` —
  are explicit debug operations, not disguised hardware state. A `poke` is
  tagged `DebugAccessSource::Frontend` in the event trace, so it stays
  distinguishable from a hardware write.

## Examples

- [`examples/capture.rhai`](examples/capture.rhai) — a `frameshot` equivalent
  (run frames, screenshot, print PC); the basis for end-to-end validation
  against `disasm frameshot`.
- [`examples/coin_start.rhai`](examples/coin_start.rhai) — an imperative input
  timeline. It generalizes what the hard-coded `machines/examples/*_capture.rs`
  binaries did before they were deleted; a sound timeline now belongs in a
  `sndcmp` scenario instead, and this is for input.

## Packaging

`phosphor-script` ships as its **own binary** rather than as a subcommand of the
`disasm` tool (e.g. `disasm script run …`). Both were viable — the engine lives
in this crate's **library**, so either binary is a thin shell over it — and the
choice is deliberately reversible (epic decision deferred to build time).

Kept separate because:

- Scripting is a distinct capability: programmatically *driving* a machine,
  versus what `disasm` does: disassembly plus one-shot *analysis/capture*
  (`frameshot`, `trace`, `imgdiff`, `gfxview`, `rom`). A tool named for what it
  does is more discoverable than a seventeenth subcommand under `disasm`.
- `disasm` already carries sixteen subcommands; folding scripting in would grow
  an already-broad CLI.
- The real reuse point is the **library**, not this binary: the frontend's
  emulator loop (`frontend/src/emulator.rs`) embeds the engine builder directly
  for the live console (`console_ui.rs` is only the input/scrollback panel),
  and a second binary entry point adds no leverage there.

To reverse this later (if usage shows people want scripting where they already
run `trace`/`frameshot`), add a `script` subcommand to `tools/disasm` that
delegates to the library — the whole body is roughly:

```rust
// disasm script run <script.rhai> [--machine <name> <rompath>]
let engine = phosphor_script::build_engine();
let mut scope = rhai::Scope::new();
if let (Some(name), Some(path)) = (machine, rompath) {
    scope.push("m", phosphor_script::open_machine(name, path)?);
}
let ast = engine.compile_file_with_scope(&scope, script.into())?;
engine.run_ast_with_scope(&mut scope, &ast)?;
```

The standalone binary can stay or be retired at that point.
