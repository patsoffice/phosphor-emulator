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

## Conventions

- **Numbers.** A JSON number is decimal. A string must start with `0x` or `$`
  and is hex. A bare digit string such as `"880001"` is refused as ambiguous:
  a tool that silently read it as decimal once armed a watchpoint at the
  wrong address and reported zero hits. With ELF files open, an address can
  also be a symbol: `"main"`, `"main+0x1A"`, `"vblank_count+1"` (see
  [Symbols](#symbols)).
- **Frames.** The machine always rests on a frame boundary. "Frame N" means
  after N frames have run, everywhere: `status`, the replay log, watchpoint
  hits and the watchdog report.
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
| `reload` | | Cold boot from the same path (picks up a rebuilt zip); clears the replay log, keeps watches |
| `run_frames` | `n`, `stop_on_watchdog` | Run frames; reports hits and any watchdog fire |
| `run_to_frame` | `n` | Rebuild from a cold boot and replay the logged inputs and pokes to frame `n` |
| `cpu_state` | `cpu` | PC, the instruction there, registers |
| `disassemble` | `cpu`, `addr` (default PC), `count` | Instructions, with the PC marked `>` |
| `read_memory` | `cpu`, `addr`, `len` | Hexdump; unmapped and I/O bytes show as `--` |
| `write_memory` | `cpu`, `addr`, `bytes` | Debugger poke (logged for replay), then a read back |
| `trace` | `cpu`, `count`, `skip` | Instruction trace from the current frame; the machine is restored after |
| `watch` | `cpu`, `addr`, `len`, `kind`, `equals`, `mask`, `changed` | Arm a watchpoint over a range |
| `unwatch` | `id` | Remove one watch, or all |
| `input` | `name`, `pressed`, `frames` | Press or release a control; `frames` logs the opposite edge later |
| `trackball` | `axis`, `delta`, `frames` | One relative delta per frame |
| `screenshot` | | The current frame as PNG image content |
| `symbols` | `filter` | Symbols from the ELF files whose name contains `filter` |
| `read_var` | `cpu`, `name` | A C variable by name, sized from its symbol, shown as a number |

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

### Going back

The emulator is deterministic, so going back is replay. Every input and every
`write_memory` poke the agent sends is logged against the frame it arrives on.
Pokes are logged because they change the machine as surely as inputs do: a
patched instruction or a seeded variable that vanished on the way back would
look like nondeterminism. `run_to_frame` builds a fresh machine and replays the
log, landing on the same machine state as the straight run did. Sending a new
input or poke drops anything logged for later frames, so going back and trying
something else branches the timeline instead of inheriting the old one's
future. Watches are re-armed on every rebuild.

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

### Trace

`trace` saves the machine, runs it cycle by cycle until it has `skip` plus
`count` instructions on the chosen CPU, and loads the save back, so the session
stays on its frame boundary. Each line is the frame being run, the cycle within
it, the PC and the instruction; watchpoint hits are interleaved. Logged inputs
due during the trace are delivered at their frame boundaries, as a run would.

## Tests

```bash
cargo test -p phosphor-mcp
PHOSPHOR_SKYHOOK_ZIP=../project-skyhook/build/skyhook.zip cargo test -p phosphor-mcp
```

The in-process tests drive the tool layer on Skyhook built with no ROMs, poking
a few 68000 instructions into its blank ROM where a test needs the CPU to write
memory or kick the watchdog. The stdio test runs the binary and checks that
stdout carries nothing but JSON-RPC frames. The Skyhook ROM test skips unless
`PHOSPHOR_SKYHOOK_ZIP` is set.
