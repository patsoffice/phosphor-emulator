# phosphor-mcp

A [Model Context Protocol](https://modelcontextprotocol.io) server that lets a
coding agent boot one emulated machine, drive it, and debug it through typed
tools, with no SDL frontend and no script per question. It speaks MCP over
stdio and is backed by `phosphor-script`'s `DebugSession`.

Design: [`docs/designs/mcp-server.md`](../../docs/designs/mcp-server.md).

## Install

```bash
cargo install --locked --path tools/mcp    # puts phosphor-mcp on PATH (~/.cargo/bin)
```

Installing rather than pointing a config at `target/release/` keeps the
command the same on every machine and survives `cargo clean`. Re-run the
install after pulling changes. (The crate is a workspace member but not a
default member, so a plain `cargo build` skips it.)

## Setup for a game project

The server is launched with no arguments. Which machine to boot, from which
ROM zip, with which ELF files, is the session's business, chosen with the
`open` tool, so nothing about a particular checkout or build lives in the
config.

For Claude Code, a `.mcp.json` in the game's repository:

```json
{
  "mcpServers": {
    "phosphor": { "command": "phosphor-mcp" }
  }
}
```

Or, for a client with an `mcp add` command, the equivalent of
`<client> mcp add phosphor --project -- phosphor-mcp`.

The agent then builds the game from its own shell and opens it with absolute
paths:

```json
{"machine": "skyhook",
 "rom_path": "/home/me/skyhook/build/skyhook.zip",
 "elf": ["/home/me/skyhook/build/game.elf", "/home/me/skyhook/build/bios.elf"]}
```

After a rebuild it calls `reload`, which boots the same paths cold. Absolute
paths matter: a relative one resolves against whatever directory the client
started the server in. `status` shows the ROM path resolved, with the zip's
age, and warns when an ELF file is newer than the zip, which means the zip
was packed before the last compile and the machine would run old code.

A project's own instructions (`CLAUDE.md`, `AGENTS.md`) are the place to tell
the agent which machine and paths to open, and that `make` must run first.

stdout carries protocol frames only. Diagnostics go to stderr, and `RUST_LOG`
widens or silences them.

### Launch flags

For a quick manual session, flags can boot a machine before the first call
instead:

```text
phosphor-mcp --machine <name> --rom <zip-or-dir> [--elf <file>]...
phosphor-mcp --machine <name> --bare        # no ROMs: explore a board's map
```

### Attaching to the frontend

To watch while the agent drives, run the machine in the SDL frontend with a
debug socket, and point the server at it:

```text
phosphor <machine> <roms> --debug-socket /tmp/phosphor.sock [--debug-elf <file>]...
phosphor-mcp --attach /tmp/phosphor.sock
```

Every tool works the same, on the window's machine. Each call is served
between frames, and every frame of a long call plays in the window with an
AGENT mark; closing the window cancels the call. `open` and `load_image` are
refused, because the frontend decides how its machine boots, and the ELF
files come from the frontend's `--debug-elf`. The server connects on the
first call and again after the frontend restarts; until one serves the
socket, calls say how to start it.

The machine keeps running between calls unless the window is paused (the
pause key works as usual), so an agent that wants a still machine should ask
for the window to be paused. What the player does is part of the history:
the frontend logs every input, reset, DIP change and memory edit from
power-on, so `run_to_frame` and `reload {replay}` reproduce a session the
player took part in. A save-state load cannot be replayed, and after one
those tools refuse until a hard reset starts a new timeline. The frontend's
instruction and cycle steps are off while the socket is on; `run_until` and
`trace` step instead.

The socket is a Unix-domain socket readable and writable by its owner only;
nothing listens on the network.

## Conventions

- **Numbers.** A JSON number is decimal. A string must start with `0x` or `$`
  and is hex. A bare digit string such as `"880001"` is refused as ambiguous:
  a tool that silently read it as decimal once armed a watchpoint at the
  wrong address and reported zero hits. With ELF files open, an address can
  also be a symbol: `"main"`, `"main+0x1A"`, `"vblank_count+1"` (see
  [Symbols](#symbols)).
- **Frames.** "Frame N" means after N frames have run, everywhere: `status`,
  the replay log, watchpoint hits and the watchdog report. `run_frames` and
  `run_to_frame` end on a frame boundary; `run_until` and `trace` step cycle
  by cycle and can leave the machine part way through a frame, which
  `status` reports as `mid-frame: C cycles into frame N+1`.
- **Default CPU** is 0. `status` lists the CPUs by index.
- **Caps.** `read_memory` returns at most 4096 bytes, `trace` at most 2000
  instructions, and a run at most 500 watchpoint hits. A capped result says
  how much it dropped and where to continue.
- **Errors** are tool results flagged `isError`, with a sentence saying what
  to do differently.

## Tools

| Tool | Arguments | What it does |
|---|---|---|
| `status` | | Machine, ROM path, frame, CPUs, input names, watchdog support, ELF files, replay log, watches |
| `open` | `machine`, `rom_path` (omit for no ROMs), `elf` | Boot a machine; replaces any open one and clears the replay log and watches |
| `reload` | `replay`, `to_frame`, `marker` | Cold boot from the same path (picks up a rebuilt zip or image); clears the replay log, or with `replay` replays it onto the new build; keeps watches |
| `load_image` | `path` | Boot the open machine from a flat program image instead of its ROM set (see [Flat images](#flat-images)) |
| `run_frames` | `n`, `stop_on_watchdog`, `stop_on_hang`, `hang_window` | Run frames; reports hits, exceptions and any watchdog fire; can stop on a hang |
| `run_until` | `cpu`, `pc`, `max_frames`, `stop_on_watch`, `stop_on`, `stop_on_watchdog` | Step until a breakpoint, a watch hit, an exception or a watchdog fire |
| `exceptions` | `cpu`, `interrupts`, `count` | Exceptions taken since the build, most recent last |
| `run_to_frame` | `n` or `marker` | Rebuild from a cold boot and replay the logged inputs and pokes to frame `n`, or to a marker's exact place |
| `mark` | `label` | Name the current place on the timeline |
| `history` | `json` | The replay log with each event's place; `json` exports it whole |
| `replay` | `history`, `to_frame`, `marker`, `allow_different_build` | Replay an exported history from a cold boot |
| `events` | `n`, `kinds`, `max` | Run frames with the board's bus-event trace on and list what it recorded |
| `cpu_state` | `cpu` | PC, the instruction there, registers |
| `disassemble` | `cpu`, `addr` (default PC), `count` | Instructions, with the PC marked `>` |
| `read_memory` | `cpu`, `addr`, `len` | Hexdump; unmapped and I/O bytes show as `--` |
| `write_memory` | `cpu`, `addr`, `bytes` | Debugger poke (logged for replay), then a read back |
| `set_register` | `cpu`, `name`, `value` | Write one register by name (logged for replay), then a read back |
| `snapshot` | `label` | Keep a point on the timeline: machine state and clock. At most 8 |
| `restore` | `label` | Come back to one exactly; makes the timeline unreplayable |
| `diff` | `label` | Saved fields that differ from a snapshot, addressed where they are memory |
| `trace` | `cpu`, `count`, `skip` | Step one CPU through `count` instructions, listing each |
| `watch` | `cpu`, `addr`, `len`, `kind`, `equals`, `mask`, `changed` | Arm a watchpoint over a range |
| `unwatch` | `id` | Remove one watch, or all |
| `input` | `name`, `pressed`, `frames` | Press or release a control; `frames` logs the opposite edge later |
| `trackball` | `axis`, `delta`, `frames` | One relative delta per frame |
| `screenshot` | | The current frame as PNG image content |
| `video` | `layers`, `palette_from`, `palette_count` | The board's video state as data: registers, sprite list, palette; or a PNG of chosen layers |
| `symbols` | `filter` | Symbols from the ELF files whose name contains `filter` |
| `read_var` | `cpu`, `name` | A C variable by name, sized from its symbol, shown as a number |
| `where` | `cpu`, `context` | Backtrace with file:line per frame, and the source around the top one (needs `-g`) |

### Flat images

A homebrew build that produces one flat program image boots without a ROM
zip: `open` the machine (with no `rom_path`, or with one), then
`load_image {path}` with the image's absolute path. The server reads the
file itself, checks that its length is exactly the board's image length,
rebuilds the machine from it and resets it. Only Marble Madness takes one
so far: 0x88000 bytes, the 68010 program at `$000000-$07FFFF` and then the
32 KB slapstic ROM, with the alpha, tile and sound ROMs left blank.

```json
{"machine": "marblemadness", "elf": ["/home/me/game/build/game.elf"]}
{"path": "/home/me/game/build/test.bin"}
```

Loading is a new boot: the replay log is cleared, the ELF files are read
again and the watches stay armed, as on `reload`. The boot keeps the path
and the file's SHA-256, not its bytes. `run_to_frame` reads the file again
and refuses to rebuild if the digest changed, since replaying different code
would look like a nondeterministic machine; `status` warns as soon as the
file on disk differs. `reload` reads the file again and takes its new
digest, which is how a rebuilt image comes in. An ELF file newer than the
image draws the same staleness warning as one newer than a zip.

A wrong length, a missing file, or a machine that has no flat layout is a
tool error, and the open machine is left as it was.

### Symbols

The ELF files given to `open` are read for their symbol tables when the
machine is opened and again on every `reload`, so a rebuilt game brings its
new addresses. A file that cannot be read fails the call; on `reload` the
machine and the old names are left as they were.

Every address a tool prints is then named where a symbol covers it, in angle
brackets after the hex: `pc $010380 <main+$260>`, a watchpoint hit's address
and PC, each PC in the watchdog report, and address registers in `cpu_state`.
Disassembly puts a `name:` line at each symbol start and names the addresses
an instruction refers to in a trailing comment:

```text
_vblank:
  $0100FC  527900400010          ADDQ.W #1,$00400010.L  ; vblank_count
  $010102  4279008A0000          CLR.W $008A0000.L
  $010108  4E73                  RTE
```

An address is named after the nearest symbol at or below it, but only inside
that symbol: a C function or variable covers its size, an assembly label runs
to the end of its section. Where several symbols share an address the most
specific wins (sized over unsized, a function or variable over a label,
global over local), so `$400010` is `vblank_count`, not the linker's
`_bss_start`. Linker constants such as `_stack_top` can be given as addresses
but never name one, and neither does a zero address register.

A file's symbols apply to the CPUs of its architecture: `game.elf` names
68000 addresses, never the sound CPU's. `status` says which CPUs each file
labels.

In an address argument, a name may carry an offset: `main+0x1A`, `main-$4`,
or a single digit (`vblank_count+1`), which reads the same in both bases.
Longer bare digits are refused, by the same rule as every other number. A
name defined in more than one place (a `static` in two files) resolves to its
one global definition, or is refused with the candidates listed.

Watches keep the address they were armed at across a `reload`: a variable
that moved in the rebuild does not take its watch with it.

### Source lines

Build the game with `-g` and give the same ELF files to `open`: the binary
does not change (`objcopy -O binary` drops the debug sections), and the
server reads the DWARF line tables and call frame information beside the
symbols. `status` says which files carry them.

Every code address then carries its line, `$000114 <leaf+$4> main.c:12`, in
exception, watch-hit and watchdog reports. `cpu_state` and a `run_until`
stop show the line with its text, and `trace` and `disassemble` head each
change of line, as `objdump -l` does:

```text
leaf:
    main.c:11: {
> $000110  202F0004              MOVE.L $4(A7),D0
    main.c:12:     depth_seen = x;
  $000114  33C000400000          MOVE.W D0,$00400000.L  ; depth_seen
```

A `"file:line"` works wherever an address does. As a `run_until` breakpoint it
stops at every place the line starts, so a loop the compiler unrolled stops
in each copy; anywhere else it is the first of those places. A line with no
code (a comment, a blank line) moves to the next line that has some, and the
report says so. The file can be its name as compiled (`main.c`, `src/x.c`),
any tail of its path, or its base name if that is unique.

`where` unwinds the CPU's stack with the call frame information and lists
each frame's address, function and line, then the source around the top
frame:

```text
#0  $000114 in leaf  main.c:12:     depth_seen = x;
#1  $00012A in middle  main.c:18:     int y = leaf(x * 2);
#2  $00014C in main  main.c:27:         counter = middle(counter);
#3  $00010A in _start  crt0.S:12:     jsr main
(the backtrace ends at #3: no call frame information covers it ...)
```

Above frame 0 the addresses are return addresses and the lines are the
calls. Assembly carries no call frame information unless it was written
with `.cfi` directives, so the walk ends at the startup code or at an
interrupt handler written in assembly; stopped inside one, `where` shows
just that frame.

### Video state

`video` says what the board is drawing rather than leaving it to the pixels,
on a board that describes its video (Atari System 1 does; another board
answers that it does not). With no arguments it returns tables:

- **video registers**, live: the bank select latch decoded (playfield tile
  bank, motion-object bank and where its list sits, the sound CPU's reset
  line), the scroll pair, the priority pens, and where the beam is;
- **as the last frame was drawn**: the registers the top and bottom rows used.
  System 1 games rewrite the scroll and swap the sprite bank in vertical
  blank, so at a frame boundary the live values are already the next
  frame's, and this table says so when they differ;
- **motion objects** in link order, from the bank the screen was drawn from:
  position, size, first tile code, PROM color and graphics bank, priority,
  flip, link, and whether the entry is off screen or a timer entry;
- **palette banks**: how many entries of each bank are set.

`video {layers: ["playfield"]}` (any of `playfield`, `motion_objects`,
`alpha`) returns a PNG of the frame on screen with only those layers, black
where none draws. Each row is rendered with the registers it was drawn
with, over video RAM as it stands now, so with all three layers it matches
`screenshot` (checked on Marble Madness's attract mode, which scrolls a row
every frame) except where the game rewrote video RAM since the rows were
drawn. Isolating a layer shows what the composite hides: Marble's playfield
runs under both side borders, which opaque alpha cells mask.

`palette_from` (a number or hex string) and `palette_count` (default 16, at
most 256) list palette entries as the raw word and its RGB.

### Going back

The emulator is deterministic, so going back is replay. Every input and every
`write_memory` poke the agent sends is logged against the frame and cycle it
arrives at, so one made at a breakpoint replays on that same cycle. Pokes are
logged because they change the machine as surely as inputs do: a patched
instruction or a seeded variable that vanished on the way back would look like
nondeterminism. `run_to_frame` builds a fresh machine and replays the log,
landing on the same machine state as the straight run did. Sending a new input
or poke drops anything logged for later, so going back and trying something
else branches the timeline instead of inheriting the old one's future. Watches
are re-armed on every rebuild.

A **marker** is the replay way back: `mark {label}` names the current frame and
cycle in the log without changing anything, and `run_to_frame {marker}` rebuilds
and replays to exactly there, mid-frame included. `history` lists the log, with
each event's place and the ones still to come starred.

`snapshot {label}` and `restore {label}` are the other way back, and they trade
differently. A snapshot keeps the machine's writable state and the clock, so
coming back costs the same whether the point is at frame 10 or frame 10,000,
where a replay to frame 10,000 runs ten thousand frames. That is what makes a
snapshot usable at every call site of a routine rather than once a session. The
cost is that a restore cannot be replayed: nothing in the log reproduces opaque
bytes, so `run_to_frame` and `reload {replay}` are refused afterwards until a
rebuild starts a new timeline. At most 8 are held, each being the machine's
entire writable state (about 1 MB on an Atari System 1 board).

One accuracy note, which is why replay came first and still has its place. A
load restarts the CPU's instruction in progress, because the execution state
between instructions is deliberately not saved. A snapshot taken **at an
instruction boundary** therefore comes back exactly, and `run_until` and
`trace` both stop on one; a snapshot taken at an arbitrary cycle mid-instruction
comes back a few clocks off the timeline it left. Replay has no such caveat at
any point.

`diff {label}` reports which saved fields differ from a snapshot, addressed
where the field is a memory region. It makes no judgment about which fields
matter: a board's clocks and its sound subtree differ in any diff spanning real
execution, because they count cycles. And nothing differing is not proof that
nothing ran, since a comparison cannot see a write that stored the value already
present.

### Across rebuilds

A rebuild makes the old machine meaningless, but the inputs that reached a
moment usually still reach it. `reload {replay: true}` keeps the log, boots
the rebuilt zip or image, and replays onto it, by default back to where the
session stood (or `to_frame`, or a `marker`). The report says whether the
build changed, compared by the SHA-256 of the zip or image, since the inputs
then land on the same frames and cycles of a program that may react
differently. It also warns when the log holds pokes: they carry the old
build's addresses, and a variable that moved does not get them. A plain
`reload` still clears the log.

To keep a session past the server's life, `history {json: true}` returns the
whole log as a JSON document, with the machine and the build it ran on.
`replay {history}` takes it back in a later session (the same machine must be
open), rebuilds, and replays it, by default to where it was exported. A
history from a different build is refused unless `allow_different_build` is
set, and the report then says the build changed. The JSON is returned to
the agent rather than written anywhere: the server writes no files.

### Events and hangs

`events {n, kinds, max}` runs `n` frames with the board's bus-event trace on
and lists what it recorded, each with the machine cycle, the CPU and PC (and
source line), the kind, the address and value, and the region. Which events a
board records is its own choice; System 1 records bus writes through its
address map. `kinds` takes the tokens `memwrite`, `memread`, `iowrite`,
`ioread`, `devwrite`, `devread`, `irqassert`, `irqclear`, `irqack`, `dmaread`,
`dmawrite`, `bank`, `watchdog`, `scanline`, `halt`, `resume` and `message`;
the list is capped at `max` (default 200, at most 2000) and says what it
dropped.

`run_frames {stop_on_hang: F}` stops once a running CPU's end-of-frame PC has
stayed inside a `hang_window`-byte span (default 8) for `F` frames in a row,
and names the span. A CPU held in reset since the build is never counted, and
a watchdog reset starts the count over. An idle loop that waits for an
interrupt reads the same as a hung one, and so does a BIOS self-test wait, so
pick `F` longer than the game's legitimate waits.

### The watchdog report

On a board that reports a `Watchdog` debug device (Atari System 1 does), every
run samples it once per frame. When it resets the machine, the run reports the
fire frame, the last frame in which the countdown restarted (a kick shows as
the count not growing), and each running CPU's PC at the end of every frame
between the two.
A CPU whose PC has never moved since the build is left out and named as never
started, since it is almost certainly held in reset. `stop_on_watchdog` ends
the run at the end of the fire frame.

A typical hunt: `run_frames {n: 2000, stop_on_watchdog: true}`, read the PCs,
`run_to_frame` a few frames before the fire, then `trace` and `disassemble`.

### Breakpoints and stepping

`run_until` steps the machine cycle by cycle and stops:

- at a breakpoint: when the CPU is about to execute an instruction at one of
  the `pc` addresses (numbers, hex strings or symbols);
- after the instruction that makes an armed watch hit (`stop_on_watch`,
  default true);
- when a CPU takes an exception of one of the `stop_on` kinds (default
  `["fault"]`; `[]` stops on none), with the CPU on the handler's first
  instruction; a halted CPU stops at once, since it reaches no boundary;
- at the end of a frame in which the watchdog fires (`stop_on_watchdog`).

The machine stays at the stop, part way through a frame, and every tool works
from there: `cpu_state`, `read_memory` and `read_var` see that moment,
`run_until` again finds the next stop, `trace` steps on, and `run_frames`
finishes the frame first. A `screenshot` at a stop shows the rows the beam has
drawn this frame over the previous frame's rest, since System 1 draws row by
row. The search runs at about 10.6 ms a frame on Skyhook (against 3.0 ms for
`run_frames`), still faster than the machine's own 16.7 ms frame.

`trace` steps one CPU through `count` instructions, after `skip` more run
unreported, and lists each with the frame being run, the cycle within it, the
PC and the instruction, with watchpoint hits between them. It advances the
machine like a debugger's step and ends where its last instruction began; a
second `trace` carries on. From a breakpoint, the first line is the
instruction the breakpoint named.

Stepping is exact on System 1: a frame stepped one cycle at a time ends on the
same bytes as one run whole, because the frame's closing work (the watchdog
countdown, the audio flush) and its opening work (the trackball fold) happen
at the frame boundary on both paths. On a board that still does that work only
in `run_frame`, a frame finished by stepping skips it, and the session drifts
from a straight run after a stop.

### Exceptions

A homebrew crash usually lands in an exception vector, so every run reports
what the CPUs took: `run_frames` and `run_until` count exceptions by kind
(fault, trap, halt, interrupt) and list each fault, trap and halt one by one,
up to 20, with the faulting PC, the access for an address error, the saved
PC and SR, and the handler. `trace` shows each as a `! exception:` line in
place. `status` carries a summary line with the count since the build.

`exceptions` lists what the CPUs have taken since the build, most recent
last: frame, CPU, sequence number, kind and vector meaning, the faulting PC,
the access for a bus or address error, the PC and SR the frame saved, and
the handler. It takes an optional `cpu`, an `interrupts` flag (left out by
default, since a game takes one or more a frame) and a `count` (default 32).
The engine keeps the most recent 256; each CPU keeps its most recent 32 plus
a total count, so a burst longer than that between polls shows as a gap in
the sequence numbers while the counts stay exact.

Kinds for `stop_on`: `fault` (bus or address error, illegal opcode, zero
divide, CHK, TRAPV, privilege violation, line A/F, format, uninitialized and
spurious interrupts, reserved vectors; a double-fault halt counts as one),
`trap` (TRAP #n, trace), `interrupt` (autovectors and user vectors). The
default is `["fault"]`.

## Tests

```bash
cargo test -p phosphor-debugger -p phosphor-mcp
PHOSPHOR_SKYHOOK_ZIP=../project-skyhook/build/skyhook.zip cargo test -p phosphor-debugger
```

The engine and its in-process tests live in `tools/debugger`
(`phosphor-debugger`), a synchronous crate the server wraps; this crate
keeps the transport and the stdio test.

The in-process tests drive the tool layer on Skyhook built with no ROMs, poking
a few 68000 instructions into its blank ROM where a test needs the CPU to write
memory or kick the watchdog. The flat image tests boot Marble Madness from a
synthetic image of the same kind of program. The source line tests run a
small gcc `-O2 -g` build on Marble (`tests/fixtures/lines`, with the sources
and the `build.sh` that rebuilt the committed ELF file), so lines,
breakpoints and backtraces are checked against real compiler output. The
stdio test runs the binary and checks that stdout carries nothing but
JSON-RPC frames. The Skyhook ROM test skips unless `PHOSPHOR_SKYHOOK_ZIP` is
set.
