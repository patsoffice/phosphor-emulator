//! Standalone CPU disassembler CLI.
//!
//! Disassembles a ROM with one of the per-CPU disassemblers in `phosphor-core`,
//! without spinning up the SDL/egui debug UI. Useful for inspecting sound/CPU
//! ROMs (e.g. the Mario Bros 8049 sound program) from the terminal.
//!
//! Disassembly input modes:
//! - `raw`     — a raw, already-extracted ROM file + an explicit `--cpu`.
//! - `rom`     — a `.zip`/directory ROM set + a member filename + `--cpu`.
//! - `machine` — a machine name + region; CPU and origin are resolved from the
//!   [`phosphor_machines::disasm_registry`].
//!
//! Plus graphics/video modes:
//! - `gfxview`   — a machine name + region; decodes a tile/sprite GFX ROM to a
//!   PNG sheet, resolved from the [`phosphor_machines::gfx_registry`].
//! - `frameshot` — boot a registered machine for N frames and dump the rendered
//!   frame to a PNG (a headless screenshot), optionally diffing it against a
//!   reference image (e.g. a MAME snapshot).
//! - `imgdiff`   — compare two RGB PNGs and report the pixel diff percentage,
//!   optionally writing a red-highlight image of the differing pixels.
//!
//! Every comparison here reports **where** the pictures differ, not only how
//! many pixels do. A count on its own cannot tell a missing sprite from a
//! drifted palette cycle, which is the usual question, so each diff carries the
//! bounding box of the changed region and either writes a comparison image
//! (`--diff-png`) or names the `imgdiff` command that would.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use phosphor_core::cpu::{Disassemble, hex_bytes};
use phosphor_core::cpu::{I8035, I8088, M6502, M6800, M6809, M68000, Mb88xx, Z80};
use phosphor_core::gfx::decode::decode_gfx;
use phosphor_machines::disasm_registry::{self, DisasmCpu};
use phosphor_machines::gfx_registry;
use phosphor_machines::registry;

use phosphor_harness::movie::{Movie, MovieRecord, hex};
use phosphor_harness::{
    Harness, hash_frame, hash_vectors, load_revision_set, load_revision_set_lenient, load_rom_set,
    render_oriented, stem_revision,
};

mod audiodiff;
mod cycle_driver;
mod dumpsave;
mod gfxsheet;
mod profile;
mod slapstic_encode;
mod slapstic_roundtrip;
mod slapstic_trace;
mod trace;
use gfxsheet::SheetConfig;
use trace::TraceFormat;

/// Shown by `disasm --help`, above the subcommand list.
///
/// The positional/flag split is not arbitrary and is easy to trip over when
/// moving between `raw`/`rom` and the machine-driven subcommands, so it is
/// stated once here rather than left to be inferred from seven usage lines.
const CLI_LONG_ABOUT: &str = "\
Disassemble a ROM with a chosen CPU (phosphor-core disassemblers), and inspect \
registered machines headlessly.

Argument convention, uniform across subcommands:

  positional   WHERE the bytes come from — a raw file, or a ROM set (`.zip` or a
               directory of loose files), plus a member name where one file must
               be picked out of the set. Positional because it is the argument
               that varies per invocation and benefits from shell completion.

  --flag       WHAT to look at and how to read it — `--cpu`, `--machine`,
               `--region`, `--org`, output and range options.

So the two families read:

  raw/rom      you supply the CPU and origin, because a bare ROM says nothing
               about them:
                 disasm raw --cpu z80 --org 0x8000 sound.bin
                 disasm rom --cpu m6809 roms.zip cpu.6e

  machine/…    you name a registered machine and the CPU, origin, and mapping
               come from its registry entry:
                 disasm machine --machine mariobros --region sound roms/
                 disasm trace   --machine joust --frames 60 --events bank roms/

`--machine` is a flag rather than a positional on purpose: it selects a
registry entry, not a path, and keeps the ROM set in the same positional slot
it occupies everywhere else. Subcommands that only list what is available
(`machine` and `gfxview` with no `--region`) take no ROM set at all.";

#[derive(Parser)]
#[command(
    name = "disasm",
    about = "Disassemble a ROM with a chosen CPU (phosphor-core disassemblers)",
    long_about = CLI_LONG_ABOUT
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Disassemble a raw, already-extracted ROM file.
    Raw {
        /// CPU whose disassembler to use.
        #[arg(long)]
        cpu: CpuArg,
        /// Load/origin address of the first byte (hex `0x..` or decimal).
        #[arg(long, default_value = "0", value_parser = parse_u32_auto)]
        org: u32,
        #[command(flatten)]
        range: RangeArgs,
        /// Raw ROM file.
        file: PathBuf,
    },
    /// Disassemble a member file of a ROM set (`.zip` or directory).
    Rom {
        /// CPU whose disassembler to use.
        #[arg(long)]
        cpu: CpuArg,
        /// Load/origin address of the first byte (hex `0x..` or decimal).
        #[arg(long, default_value = "0", value_parser = parse_u32_auto)]
        org: u32,
        #[command(flatten)]
        range: RangeArgs,
        /// ROM set: a `.zip` archive or a directory of loose ROM files.
        path: String,
        /// File within the ROM set to disassemble.
        member: String,
    },
    /// Disassemble a known machine's code region (CPU + origin auto-resolved).
    Machine {
        /// Machine CLI name (e.g. `mariobros`).
        #[arg(long)]
        machine: String,
        /// Region to disassemble (e.g. `sound`). Omit to list available regions.
        #[arg(long)]
        region: Option<String>,
        /// ROM revision to read: a set name from the machine's declared
        /// revisions (`disasm machines` lists the sets). Defaults to the first
        /// declared revision.
        #[arg(long, value_name = "NAME")]
        rom_set: Option<String>,
        #[command(flatten)]
        range: RangeArgs,
        /// ROM set: a `.zip` archive or a directory of loose ROM files
        /// (not needed when listing regions).
        path: Option<String>,
        #[command(flatten)]
        verify: VerifyArgs,
    },
    /// Decode a machine's graphics ROM region to a PNG tile/sprite sheet.
    Gfxview {
        /// Machine CLI name (e.g. `congobongo`).
        #[arg(long)]
        machine: String,
        /// Region to decode (e.g. `sprites`). Omit to list available regions.
        #[arg(long)]
        region: Option<String>,
        /// ROM revision to read: a set name from the machine's declared
        /// revisions (`disasm machines` lists the sets). Defaults to the first
        /// declared revision.
        #[arg(long, value_name = "NAME")]
        rom_set: Option<String>,
        /// Elements per row in the output sheet.
        #[arg(long, default_value_t = 16)]
        cols: usize,
        /// Integer nearest-neighbor upscale factor.
        #[arg(long, default_value_t = 1)]
        scale: usize,
        /// Output PNG path (default: `<machine>_<region>.png`).
        #[arg(short = 'o', long)]
        out: Option<PathBuf>,
        /// ROM set: a `.zip` archive or a directory of loose ROM files
        /// (not needed when listing regions).
        path: Option<String>,
        #[command(flatten)]
        verify: VerifyArgs,
    },
    /// Boot a registered machine for N frames and dump the rendered frame to a
    /// PNG — a headless equivalent of a frontend screenshot, for validating a
    /// machine's video output against a reference (e.g. a MAME snapshot).
    Frameshot {
        /// Machine CLI name (e.g. `mrdo`).
        #[arg(long)]
        machine: String,
        /// ROM revision to boot: a set name from the machine's declared
        /// revisions (`disasm machines` lists the sets). Defaults to the first
        /// declared revision.
        #[arg(long, value_name = "NAME")]
        rom_set: Option<String>,
        /// Number of frames to run (from reset) before capturing.
        #[arg(long, default_value_t = 0)]
        frames: usize,
        /// Output PNG path (default: `<machine>_f<frames>.png`).
        #[arg(short = 'o', long)]
        out: Option<PathBuf>,
        /// Optional reference PNG to diff the captured frame against. The
        /// report gives the differing-pixel count and the bounding box of the
        /// changed region.
        #[arg(long)]
        compare: Option<PathBuf>,
        /// With --compare, also write a comparison image here: differing
        /// pixels solid red, the rest dimmed. The count alone cannot
        /// distinguish a missing sprite from a drifted palette cycle; this
        /// shows which it is.
        #[arg(long, requires = "compare")]
        diff_png: Option<PathBuf>,
        /// Load a factory-initialized NVRAM before running (skips the on-boot
        /// self-test / factory-restore so attract mode is reached sooner).
        #[arg(long)]
        nvram: Option<PathBuf>,
        /// Write the machine's NVRAM to this path after the run (to capture a
        /// factory-initialized fixture for `--nvram`).
        #[arg(long)]
        dump_nvram: Option<PathBuf>,
        /// Pulse the machine's coin input at this frame (to add a credit and
        /// trigger coin-insert speech/SFX).
        #[arg(long)]
        coin_at: Option<usize>,
        /// Write the full run's audio to this path as a 16-bit mono WAV.
        #[arg(long)]
        audio_out: Option<PathBuf>,
        /// Set operator DIP switches before running: comma-separated
        /// `<option>=<choice>` entries using the machine's published names
        /// (e.g. `Coinage=Free Play`, `Self-Test=On`). `bank<N>=<value>` sets a
        /// whole bank byte. An unknown name is an error listing what is
        /// available. The same syntax `trace` takes.
        #[arg(long)]
        dip: Option<String>,
        /// ROM set: a `.zip` archive or a directory of loose ROM files.
        path: String,
        #[command(flatten)]
        verify: VerifyArgs,
    },
    /// Boot a registered machine, run N frames, and observe CPU/bus state
    /// headlessly: the board's event ring (`--events`) and memory watchpoints
    /// (`--watch`), correlated by cycle. The headless counterpart of the
    /// interactive debugger's event/watchpoint panels, in text or JSONL.
    Trace {
        /// Machine CLI name (e.g. `joust`). Not needed with `--movie`, which
        /// names its own machine; given both, they must agree.
        #[arg(long)]
        machine: Option<String>,
        /// ROM revision to boot: a set name from the machine's declared
        /// revisions (`disasm machines` lists the sets). Defaults to the first
        /// declared revision.
        #[arg(long, value_name = "NAME")]
        rom_set: Option<String>,
        /// Input movie (`.phmi`) to replay instead of booting from reset.
        /// The machine, NVRAM, DIP bytes and per-frame input come from the
        /// recording, so `--press`/`--move`/`--coin-at`/`--nvram`/`--dip`
        /// cannot be combined with it. `--frames` defaults to the movie's
        /// span; running longer is allowed and simply continues with no
        /// further input. This is how a watchpoint meets a real playthrough:
        /// `--watch` on a recorded game instead of on scripted boot inputs.
        #[arg(long, value_name = "MOVIE")]
        movie: Option<PathBuf>,
        /// Number of frames to run (from reset).
        #[arg(long, default_value_t = 0)]
        frames: usize,
        /// Start emitting output only at/after this frame (run fast to N with
        /// observers off, then observe — a cheap "seek").
        #[arg(long, default_value_t = 0)]
        from_frame: usize,
        /// Pulse the machine's coin input at this frame.
        #[arg(long)]
        coin_at: Option<usize>,
        /// Script input presses to reach gameplay: comma-separated
        /// `<control>@<frame>[:<hold>]` (e.g. `fire1@120`, `coin@60:8`).
        /// `control` is a stable input name from the machine's control table.
        #[arg(long)]
        press: Option<String>,
        /// Script trackball/spinner motion: comma-separated
        /// `<control>@<frame>[:<frames>][=<delta>]` (e.g.
        /// `p1_trackball_x@120:60=3.0`). One delta is fed per frame; `frames`
        /// defaults to 1 and `delta` to 1.0.
        #[arg(long = "move")]
        motion: Option<String>,
        /// Load a factory-initialized NVRAM before running.
        #[arg(long)]
        nvram: Option<PathBuf>,
        /// Diagnostic: replay a recorded entropy sequence (whitespace- or
        /// comma-separated hex bytes) in place of the machine's PRNG, so a
        /// run can be diffed instruction-for-instruction against a reference
        /// emulator whose PRNG cannot be recomputed.
        #[arg(long)]
        entropy_file: Option<PathBuf>,
        /// Set operator DIP switches before running: comma-separated
        /// `<option>=<choice>` entries using the machine's published names
        /// (e.g. `Coinage=Free Play`, `Lives=5`). `bank<N>=<value>` sets a
        /// whole bank byte. An unknown name is an error listing what is
        /// available.
        #[arg(long)]
        dip: Option<String>,
        /// Enable event tracing and include these event kinds: a comma-separated
        /// list (e.g. `devwrite,bank,watchdog`) or `all`.
        #[arg(long)]
        events: Option<String>,
        /// Set memory watchpoint(s): comma-separated `cpu:addr:kind[:cond]`
        /// specs, kind = `r`/`w`/`rw`. `cpu` is an index or a name, as for
        /// `--cpu`; an index the machine does not have is an error rather than
        /// a watchpoint nothing can trip. Optional `cond` gates on the value:
        /// `=HEX` equals, `&MASK=HEX` bit test, `chg` changed (hex operands).
        /// E.g. `0:0x87cf:w`, `0:0x4000:w:=4E5F`, `1:0x20:w:chg`.
        /// Every spec's hit count, zero included, is reported on stderr when the
        /// run ends: a watch on the wrong CPU is a common and otherwise silent
        /// mistake. Runs the per-cycle loop, which drains every hit as it fires
        /// (bound long runs with `--from-frame`).
        #[arg(long)]
        watch: Option<String>,
        /// Instruction-trace these CPU(s): comma-separated `<name|idx>[:regs]`
        /// (e.g. `main`, `0:regs`, `0,1`). `:regs` appends a register snapshot.
        /// Switches to the per-cycle loop; large traces — bound with
        /// `--from-frame`/`--frames`.
        #[arg(long)]
        cpu: Option<String>,
        /// Stop when a CPU reaches an address: comma-separated `<cpu>:<addr>`
        /// (e.g. `0:0xF000`). Also switches to the per-cycle loop.
        #[arg(long)]
        break_pc: Option<String>,
        /// Stop at the first watchpoint hit.
        #[arg(long)]
        stop_on_watch: bool,
        /// Detect hangs: report a CPU whose PC stays in a small window for
        /// ~120 frames (a stuck loop), with its registers and recent events.
        #[arg(long)]
        hang: bool,
        /// Stop when a hang is detected.
        #[arg(long)]
        stop_on_hang: bool,
        /// Output format.
        #[arg(long, value_enum, default_value_t = TraceFormat::Text)]
        format: TraceFormat,
        /// Output file (default: stdout).
        #[arg(short = 'o', long)]
        out: Option<PathBuf>,
        /// ROM set: a `.zip` archive or a directory of loose ROM files.
        path: String,
        #[command(flatten)]
        verify: VerifyArgs,
    },
    /// Boot Marble, trace the Slapstic FSM over a frame window, and emit one
    /// JSON object per line: every access that moved the FSM plus every
    /// banked-window read with the bank it saw. The run replays the log
    /// against the flat slapstic image and fails when a read does not
    /// resolve. See `docs/disassembler.md` for the format and worked example.
    SlapsticTrace {
        /// Machine CLI name. Only Marble's board carries the tap.
        #[arg(long, default_value = "marblemadness")]
        machine: String,
        /// ROM revision to boot: a set name from the machine's declared
        /// revisions (`disasm machines` lists the sets). Defaults to the first
        /// declared revision.
        #[arg(long, value_name = "NAME")]
        rom_set: Option<String>,
        /// Frames to run with the tap armed (from reset, after --from-frame).
        #[arg(long, default_value_t = 600)]
        frames: usize,
        /// Seek: run this many frames with the tap off first.
        #[arg(long, default_value_t = 0)]
        from_frame: usize,
        /// Output file (default: stdout).
        #[arg(short = 'o', long)]
        out: Option<PathBuf>,
        /// Boot a flat homebrew image instead of a ROM set: the 68010 program
        /// at $000000-$07FFFF, then the 32 KB slapstic ROM ($88000 bytes).
        #[arg(long, conflicts_with_all = ["rom_set", "path"])]
        image: Option<PathBuf>,
        /// ROM set: a `.zip` archive or a directory of loose ROM files.
        #[arg(required_unless_present = "image")]
        path: Option<String>,
        #[command(flatten)]
        verify: VerifyArgs,
    },
    /// Build a homebrew image that switches through every mode and bank,
    /// boot it on Marble's board with no ROMs, trace it, replay the trace,
    /// and check every windowed read saw the bank the program intended. See
    /// `docs/disassembler.md`.
    SlapsticRoundtrip {
        /// Where to write the trace (JSONL).
        #[arg(short = 'o', long)]
        out: Option<PathBuf>,
        /// Also write the homebrew image, for `slapstic-trace --image` or the
        /// debugger's `load_image`.
        #[arg(long)]
        out_image: Option<PathBuf>,
    },
    /// Lay four 8 KB banks into a flat slapstic image and generate a
    /// bank-switch trampoline per --switch, placed from --org outside the
    /// window and proven on the emulator's own CPU core (every bus cycle,
    /// instruction fetches included, fed to the chip) before anything is
    /// written. See `docs/disassembler.md`.
    SlapsticEncode {
        /// Slapstic part number: 101 (Empire Strikes Back, MC6809), 103
        /// (Marble Madness, MC68010) or 108 (Road Runner, MC68010).
        #[arg(long)]
        chip: u16,
        /// The four bank files, bank 0 first, each at most 8 KB (padded with
        /// 0xFF). Omit to generate trampolines only.
        #[arg(long, num_args = 4, value_name = "FILE", requires = "out_image")]
        banks: Vec<PathBuf>,
        /// A switch to generate: `NAME=BANK[:MODE][:OPTION]...`, MODE one of
        /// direct (default), alt or bit. OPTION is `word` (return the commit
        /// access's word in d0, zero-extended) or `select` (emit the
        /// alternate select step alone, with no arm and no commit, for
        /// splicing into a sequence the caller owns). Repeat per switch.
        #[arg(
            long = "switch",
            value_name = "NAME=BANK[:MODE][:OPTION]...",
            required = true
        )]
        switches: Vec<String>,
        /// Address of the trampoline block: program ROM outside the slapstic
        /// window that stays mapped while it runs. The trampolines only work
        /// at the address they were proven at.
        #[arg(long, value_parser = parse_u32_auto)]
        org: u32,
        /// Where to write the flat 32 KB image (bank i at i * 0x2000).
        #[arg(long, requires = "banks")]
        out_image: Option<PathBuf>,
        /// Where to write the trampoline block, to load at --org.
        #[arg(long)]
        out_code: PathBuf,
        /// Where to write the block as assembler source: data directives that
        /// reproduce the proven bytes, mnemonics in the comments.
        #[arg(long)]
        out_source: Option<PathBuf>,
    },
    /// Replay a recorded input movie and capture the resulting frame — the
    /// gameplay counterpart of `frameshot`, which can only reach attract mode.
    /// The machine and its starting conditions come from the movie.
    Replay {
        /// Movie file (`.phmi`) to replay.
        #[arg(long)]
        movie: PathBuf,
        /// ROM revision to boot, overriding the movie's own (its recorded
        /// set, or v2 digest inference). The movie's digest check still
        /// verifies the booted dump, unless `--no-verify` skips it.
        #[arg(long, value_name = "NAME")]
        rom_set: Option<String>,
        /// Frames to run. Defaults to the movie's own span; running longer is
        /// allowed and simply continues with no further input.
        #[arg(long)]
        frames: Option<usize>,
        /// Output PNG path (default: `<machine>_f<frames>.png`).
        #[arg(short = 'o', long)]
        out: Option<PathBuf>,
        /// Optional reference PNG to diff the captured frame against. The
        /// report gives the differing-pixel count and the bounding box of the
        /// changed region.
        #[arg(long)]
        compare: Option<PathBuf>,
        /// With --compare, also write a comparison image here: differing
        /// pixels solid red, the rest dimmed.
        #[arg(long, requires = "compare")]
        diff_png: Option<PathBuf>,
        /// Write the replayed session's audio to this path as a 16-bit mono
        /// WAV, for comparing a recorded game by ear or by spectrum against a
        /// reference capture.
        #[arg(long)]
        audio_out: Option<PathBuf>,
        /// ROM set: a `.zip` archive or a directory of loose ROM files.
        path: String,
        #[command(flatten)]
        verify: VerifyArgs,
    },
    /// Profile one CPU over a movie replay and report per-routine cycle
    /// totals as JSON: self and inclusive time plus call counts, with
    /// interrupts attributed to their handlers.
    Profile {
        /// Movie file (`.phmi`) driving the session.
        #[arg(long)]
        movie: PathBuf,
        /// ROM revision to boot, overriding the movie's own (its recorded
        /// set, or v2 digest inference). The movie's digest check still
        /// verifies the booted dump, unless `--no-verify` skips it.
        #[arg(long, value_name = "NAME")]
        rom_set: Option<String>,
        /// Frames to run. Defaults to the movie's own span; running longer
        /// is allowed and simply continues with no further input.
        #[arg(long)]
        frames: Option<usize>,
        /// Skip ahead this many frames before observing (the replay runs
        /// fast to the window with the profiler off).
        #[arg(long, default_value_t = 0)]
        from_frame: usize,
        /// Profiled CPU by debug-bus index (default the main CPU).
        #[arg(long, default_value_t = 0)]
        cpu: usize,
        /// Game-build ELF for routine names; addresses rank fine without it.
        #[arg(long)]
        symbols: Option<PathBuf>,
        /// Output path for the JSON report (default: stdout).
        #[arg(short = 'o', long)]
        out: Option<PathBuf>,
        /// ROM set: a `.zip` archive or a directory of loose ROM files.
        path: String,
        #[command(flatten)]
        verify: VerifyArgs,
    },
    /// Inspect and verify input movies.
    Movie {
        #[command(subcommand)]
        cmd: MovieCommand,
    },
    /// Compare two RGB PNGs pixel-by-pixel; print the diff percentage and,
    /// optionally, write a highlight image (differing pixels in red).
    Imgdiff {
        /// First PNG.
        a: PathBuf,
        /// Second PNG.
        b: PathBuf,
        /// Optional highlight-image output path.
        #[arg(short = 'o', long)]
        out: Option<PathBuf>,
        /// Per-pixel channel-sum threshold above which a pixel counts as different.
        #[arg(long, default_value_t = 12)]
        threshold: u32,
    },
    /// Compare two WAV captures and report where they differ: level, DC,
    /// clipping, spectrum and per-band energy. The audio sibling of `imgdiff`.
    ///
    /// Exits non-zero when a tolerance is exceeded, so it can gate. Read the
    /// band-energy deltas first: they are scale-invariant, so a pure gain
    /// difference leaves them all at zero and anything large is a filter, mix
    /// or source difference.
    ///
    /// With only one WAV it describes that capture instead of comparing.
    Audiodiff {
        /// First WAV.
        a: PathBuf,
        /// Second WAV. Omit to describe `a` on its own.
        b: Option<PathBuf>,
        /// Write a log-magnitude spectrogram PNG of each input. With two
        /// inputs, `-a`/`-b` are appended to the stem so both are written.
        #[arg(long)]
        png: Option<PathBuf>,
        /// How to fold a multi-channel WAV to mono.
        #[arg(long, default_value = "downmix")]
        channels: audiodiff::ChannelPolicy,
        /// Largest allowed band-energy delta, in percentage points.
        #[arg(long, default_value_t = 10.0)]
        band_tolerance: f64,
        /// Largest allowed spectral-centroid difference, as a fraction.
        #[arg(long, default_value_t = 0.25)]
        centroid_tolerance: f64,
        /// Largest allowed AC RMS difference, in dB.
        #[arg(long, default_value_t = 6.0)]
        rms_tolerance: f64,
        /// Largest allowed difference between the two captures' discontinuity
        /// ratios (largest sample step over the typical one), which is what
        /// catches a glitch a windowed measurement averages away.
        #[arg(long, default_value_t = 2.0)]
        step_tolerance: f64,
        /// Spectrogram height in pixels.
        #[arg(long, default_value_t = 512)]
        png_height: u32,
        /// Window for the pitch track, in milliseconds.
        ///
        /// This is one trade and both ends of it bite. The window has to hold
        /// three periods of the pitch you are after, so it sets the lowest note
        /// the track can see at all: 25 ms bottoms out at 120 Hz and 10 ms at
        /// 300 Hz. But a voice whose pitch moves *inside* one window does not
        /// correlate with itself and reads as unvoiced, so a warbled voice needs
        /// a window shorter than its warble. Watch `voiced %`: if it is low, the
        /// window is too long for what the voice is doing.
        #[arg(long, default_value_t = 25.0)]
        pitch_window_ms: f64,
        /// Compare only `START:END` seconds of each input, e.g. `1.2:2.8`.
        ///
        /// A capture that walks through several effects averages them together,
        /// and the average describes none of them. Compare one at a time.
        #[arg(long)]
        range: Option<String>,
        /// Apply a different range to the second input, when the two captures
        /// place the same effect at different times.
        #[arg(long)]
        range_b: Option<String>,
        /// Write out what this command produced: with one input the capture as
        /// trimmed by `--range`, with two inputs `a - b`.
        ///
        /// One input is the trimming case. MAME's `-wavwrite` starts at reset,
        /// so a reference runs 23 s with the effect at 17-21 s, while a
        /// `sndcmp capture` holds only the analysis window. The two describe
        /// the same event at different origins, so `--range` plus this writes
        /// them at a common one and they can be played back to back without
        /// trimming either by hand.
        ///
        /// Two inputs isolate what `a` has that `b` does not, and report the
        /// write instead of comparing: for two runs of one machine on one input
        /// schedule differing only in whether a control was held, they are
        /// identical until it matters, so the difference is that control's
        /// effect and nothing else. Needs a shared rate and sample alignment,
        /// which holds within an emulator's own pair.
        #[arg(long)]
        write_to: Option<PathBuf>,
    },
    /// Print the chunk tree of a save-state file: which component owns each
    /// chunk, how long it is, and where it starts.
    ///
    /// The tree comes from loading the file into a bare machine of the id its
    /// header names, with the reader recording what it enters, so the names
    /// are the reader's, not a guess from the bytes. A file that fails to load
    /// still prints everything read before it stopped, which is normally where
    /// the problem is.
    ///
    /// Needs no ROM set: the state layout does not depend on ROM contents.
    ///
    /// With `--machine` and no file it saves a freshly built machine and dumps
    /// that instead: the layout this build expects. Diff it against a file
    /// that will not load to see which chunk the two disagree about.
    DumpSave {
        /// Save-state file. Omit with `--machine` to dump that machine's own
        /// expected layout.
        file: Option<PathBuf>,
        /// Machine to load the file as, when the header's id is not a
        /// registered name (`disasm machines` lists them). Without a file,
        /// the machine whose layout to dump.
        #[arg(long)]
        machine: Option<String>,
        /// Show only chunks this many levels deep (0 = top-level components).
        /// A `#[save_tlv]` struct frames every field, so its innards are chunks
        /// too and a whole machine can run to a few hundred lines.
        #[arg(long)]
        max_depth: Option<usize>,
    },
    /// List the registered machines (the `--machine` values accepted by
    /// `frameshot`/`trace`/`machine`/`gfxview`), with their ROM-set names.
    Machines,
}

#[derive(Subcommand)]
enum MovieCommand {
    /// Describe a movie: its machine, ROM digest, starting conditions, record
    /// counts per kind, busiest frames and markers.
    ///
    /// Needs neither a ROM set nor the machine — the header is self-describing,
    /// which is what makes a binary format acceptable for the trace itself.
    Info {
        /// Movie file (`.phmi`).
        movie: PathBuf,
    },
    /// Replay a movie and print the resulting frame hash, for CI that has ROMs
    /// but no reference PNG. The hash is the same one `frames.toml` pins, so it
    /// can be compared directly against a golden entry.
    Check {
        /// Movie file (`.phmi`).
        movie: PathBuf,
        /// ROM revision to boot, overriding the movie's own (its recorded
        /// set, or v2 digest inference). The movie's digest check still
        /// verifies the booted dump, unless `--no-verify` skips it.
        #[arg(long, value_name = "NAME")]
        rom_set: Option<String>,
        /// Frames to run (default: the movie's own span).
        #[arg(long)]
        frames: Option<usize>,
        /// ROM set: a `.zip` archive or a directory of loose ROM files.
        path: String,
        #[command(flatten)]
        verify: VerifyArgs,
    },
    /// Rewrite a movie's registry name, for carrying a recording across a
    /// machine rename. Records address controls by stable name, so a rename
    /// that keeps the control table intact replays byte-identically; verify
    /// with `movie check` against the golden hash.
    Retarget {
        /// Movie file (`.phmi`).
        movie: PathBuf,
        /// New registry name.
        #[arg(long)]
        machine: String,
        /// Where to write the retargeted movie.
        #[arg(long)]
        out: PathBuf,
    },
}

/// Address-range / instruction-count limits shared by every mode.
///
/// Addresses are absolute (in the same space as `--org`/the region origin).
#[derive(Args)]
struct RangeArgs {
    /// Start disassembling at this address (default: the load origin).
    #[arg(long, value_parser = parse_u32_auto)]
    start: Option<u32>,
    /// Stop at this address, exclusive (hex `0x..` or decimal).
    #[arg(long, value_parser = parse_u32_auto)]
    end: Option<u32>,
    /// Stop after N instructions.
    #[arg(long)]
    count: Option<usize>,
}

/// Skip ROM verification. Flattened into every subcommand that loads ROM
/// sets or replays movies.
#[derive(Args)]
struct VerifyArgs {
    /// Boot without CRC32 verification, for modified or development-build
    /// ROMs (sizes still enforced), and replay movies recorded against
    /// other ROM dumps of the same machine.
    #[arg(long)]
    no_verify: bool,
}

/// CPUs with a `phosphor-core` disassembler. Value names are lowercase
/// (`--cpu z80`, `--cpu m68000`, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "lower")]
enum CpuArg {
    I8035,
    I8088,
    Z80,
    M6809,
    M6800,
    M6502,
    M68000,
    Mb88xx,
}

impl From<DisasmCpu> for CpuArg {
    fn from(c: DisasmCpu) -> Self {
        match c {
            DisasmCpu::I8035 => CpuArg::I8035,
            DisasmCpu::I8088 => CpuArg::I8088,
            DisasmCpu::Z80 => CpuArg::Z80,
            DisasmCpu::M6809 => CpuArg::M6809,
            DisasmCpu::M6800 => CpuArg::M6800,
            DisasmCpu::M6502 => CpuArg::M6502,
            DisasmCpu::M68000 => CpuArg::M68000,
            DisasmCpu::Mb88xx => CpuArg::Mb88xx,
        }
    }
}

fn main() -> ExitCode {
    // Silent unless RUST_LOG says otherwise: this tool's stdout is parsed, and
    // env_logger defaults to `error`. `RUST_LOG=debug` opens up whatever the
    // core and machine crates have to say about the ROM being disassembled.
    env_logger::init();
    let cli = Cli::parse();
    match run_command(cli.command) {
        Ok(out) => {
            print!("{out}");
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("disasm: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run_command(cmd: Command) -> Result<String, String> {
    match cmd {
        Command::Raw {
            cpu,
            org,
            range,
            file,
        } => {
            let data =
                std::fs::read(&file).map_err(|e| format!("reading {}: {e}", file.display()))?;
            disassemble(cpu, &data, org, &range)
        }
        Command::Rom {
            cpu,
            org,
            range,
            path,
            member,
        } => {
            let set =
                load_rom_set(&path, &[]).map_err(|e| format!("loading ROM set {path}: {e}"))?;
            let data = set.get(&member).ok_or_else(|| {
                format!(
                    "'{member}' not in ROM set; available: {}",
                    set.file_names().join(", ")
                )
            })?;
            disassemble(cpu, data, org, &range)
        }
        Command::Machine {
            machine,
            region,
            rom_set,
            range,
            path,
            verify,
        } => run_machine(
            &machine,
            region.as_deref(),
            &range,
            path.as_deref(),
            rom_set.as_deref(),
            verify.no_verify,
        ),
        Command::Gfxview {
            machine,
            region,
            rom_set,
            cols,
            scale,
            out,
            path,
            verify,
        } => run_gfxview(
            &machine,
            region.as_deref(),
            cols,
            scale,
            out.as_deref(),
            path.as_deref(),
            rom_set.as_deref(),
            verify.no_verify,
        ),
        Command::Frameshot {
            machine,
            rom_set,
            frames,
            out,
            compare,
            diff_png,
            nvram,
            dump_nvram,
            coin_at,
            audio_out,
            dip,
            path,
            verify,
        } => run_frameshot(
            &machine,
            rom_set.as_deref(),
            frames,
            out.as_deref(),
            compare.as_deref(),
            diff_png.as_deref(),
            nvram.as_deref(),
            dump_nvram.as_deref(),
            coin_at,
            audio_out.as_deref(),
            dip.as_deref(),
            &path,
            verify.no_verify,
        ),
        Command::Trace {
            machine,
            movie,
            rom_set,
            frames,
            from_frame,
            coin_at,
            press,
            motion,
            nvram,
            entropy_file,
            dip,
            events,
            watch,
            cpu,
            break_pc,
            stop_on_watch,
            hang,
            stop_on_hang,
            format,
            out,
            path,
            verify,
        } => {
            let loaded = movie.as_deref().map(load_movie).transpose()?;
            let resolved_machine: String = match (&machine, &loaded) {
                (Some(given), Some(m)) if given != &m.header.machine => {
                    return Err(format!(
                        "--machine '{given}' does not match the movie's machine '{}'; \
                         retarget the movie with `disasm movie retarget` first",
                        m.header.machine
                    ));
                }
                (_, Some(m)) => m.header.machine.clone(),
                (Some(given), None) => given.clone(),
                (None, None) => {
                    return Err("trace needs --machine (or --movie, which supplies it)".to_string());
                }
            };
            trace::run_trace(trace::TraceOptions {
                machine: &resolved_machine,
                movie: loaded,
                rom_set: rom_set.as_deref(),
                frames,
                from_frame,
                coin_at,
                press: press.as_deref(),
                motion: motion.as_deref(),
                nvram: nvram.as_deref(),
                entropy_file: entropy_file.as_deref(),
                dip: dip.as_deref(),
                events: events.as_deref(),
                watch: watch.as_deref(),
                cpu: cpu.as_deref(),
                break_pc: break_pc.as_deref(),
                stop_on_watch,
                hang,
                stop_on_hang,
                format,
                out: out.as_deref(),
                no_verify: verify.no_verify,
                ..trace::TraceOptions::new(&resolved_machine, &path)
            })
        }
        Command::SlapsticTrace {
            machine,
            rom_set,
            frames,
            from_frame,
            out,
            image,
            path,
            verify,
        } => slapstic_trace::run_slapstic_trace(slapstic_trace::SlapsticTraceOptions {
            machine: &machine,
            rom_set: rom_set.as_deref(),
            frames,
            from_frame,
            out: out.as_deref(),
            path: path.as_deref(),
            image: image.as_deref(),
            no_verify: verify.no_verify,
        }),
        Command::SlapsticRoundtrip { out, out_image } => {
            slapstic_roundtrip::run_slapstic_roundtrip(out.as_deref(), out_image.as_deref())
        }
        Command::SlapsticEncode {
            chip,
            banks,
            switches,
            org,
            out_image,
            out_code,
            out_source,
        } => slapstic_encode::run_slapstic_encode(slapstic_encode::SlapsticEncodeOptions {
            chip,
            banks: &banks,
            switches: &switches,
            org,
            out_image: out_image.as_deref(),
            out_code: &out_code,
            out_source: out_source.as_deref(),
        }),
        Command::Replay {
            movie,
            rom_set,
            frames,
            out,
            compare,
            diff_png,
            audio_out,
            path,
            verify,
        } => run_replay(
            &movie,
            rom_set.as_deref(),
            frames,
            out.as_deref(),
            compare.as_deref(),
            diff_png.as_deref(),
            audio_out.as_deref(),
            &path,
            verify.no_verify,
        ),
        Command::Profile {
            movie,
            rom_set,
            frames,
            from_frame,
            cpu,
            symbols,
            out,
            path,
            verify,
        } => profile::run_profile(profile::ProfileOptions {
            movie_path: &movie,
            rom_set: rom_set.as_deref(),
            frames,
            from_frame,
            cpu,
            symbols: symbols.as_deref(),
            out: out.as_deref(),
            roms: &path,
            no_verify: verify.no_verify,
        }),
        Command::Movie { cmd } => match cmd {
            MovieCommand::Info { movie } => run_movie_info(&movie),
            MovieCommand::Check {
                movie,
                rom_set,
                frames,
                path,
                verify,
            } => run_movie_check(&movie, rom_set.as_deref(), frames, &path, verify.no_verify),
            MovieCommand::Retarget {
                movie,
                machine,
                out,
            } => run_movie_retarget(&movie, &machine, &out),
        },
        Command::Imgdiff {
            a,
            b,
            out,
            threshold,
        } => run_imgdiff(&a, &b, out.as_deref(), threshold),
        Command::Audiodiff {
            a,
            b,
            png,
            channels,
            band_tolerance,
            centroid_tolerance,
            rms_tolerance,
            step_tolerance,
            png_height,
            pitch_window_ms,
            range,
            range_b,
            write_to,
        } => run_audiodiff(
            AudiodiffInputs {
                a: &a,
                b: b.as_deref(),
                range: range.as_deref(),
                range_b: range_b.as_deref(),
                pitch_window_s: pitch_window_ms / 1000.0,
            },
            channels,
            audiodiff::Tolerance {
                band_pp: band_tolerance,
                centroid_frac: centroid_tolerance,
                rms_db: rms_tolerance,
                step_ratio: step_tolerance,
            },
            AudiodiffOutputs {
                png: png.as_deref(),
                png_height,
                write_to: write_to.as_deref(),
            },
        ),
        Command::DumpSave {
            file,
            machine,
            max_depth,
        } => dumpsave::run(file.as_deref(), machine.as_deref(), max_depth),
        Command::Machines => Ok(list_machines()),
    }
}

/// Render the registered machines (name + ROM-set names), one per line,
/// alphabetically. This is the discoverable counterpart to the machine list
/// that an unknown `--machine` error prints.
fn list_machines() -> String {
    let mut entries = registry::all();
    entries.sort_by_key(|e| e.name);
    let mut out = format!(
        "{} registered machines (first ROM set listed is the default):\n",
        entries.len()
    );
    for e in entries {
        out.push_str(&format!(
            "  {:<12} roms: {}\n",
            e.name,
            e.archive_names().join(", ")
        ));
    }
    out
}

/// Boot a registered machine, run `frames` frames from reset, and write the
/// rendered frame to a PNG. With `--compare`, also report the pixel diff against
/// a reference image.
#[allow(clippy::too_many_arguments)]
fn run_frameshot(
    machine: &str,
    rom_set: Option<&str>,
    frames: usize,
    out: Option<&Path>,
    compare: Option<&Path>,
    diff_png: Option<&Path>,
    nvram: Option<&Path>,
    dump_nvram: Option<&Path>,
    coin_at: Option<usize>,
    audio_out: Option<&Path>,
    dip: Option<&str>,
    path: &str,
    no_verify: bool,
) -> Result<String, String> {
    let mut harness = if no_verify {
        Harness::build_lenient(machine, path, rom_set, nvram, coin_at, &[], &[])?
    } else {
        Harness::build(machine, path, rom_set, nvram, coin_at, &[], &[])?
    };
    // Before the first frame, so a switch that only takes effect at boot (a
    // self-test toggle, say) is already set when the machine looks at it.
    if let Some(spec) = dip {
        trace::apply_dip_string(&mut harness, spec)?;
    }
    let (audio, rate, channels) = run_capturing_audio(&mut harness, frames);
    let machine_box = harness.machine_mut();

    // Render native, then apply the machine's declared orientation centrally —
    // mirroring the frontend — so the PNG matches what the cabinet displays for
    // machines that declare a rotation/cocktail flip. Shared with the golden
    // suite so both produce identical bytes.
    let (w, h, buf) = phosphor_harness::render_oriented(machine_box);

    let n_audio = audio.len();
    let peak = audio.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);

    let out_path = out
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("{machine}_f{frames}.png")));
    gfxsheet::write_png(&out_path, &buf, w, h)
        .map_err(|e| format!("writing {}: {e}", out_path.display()))?;

    let mut msg = format!(
        "wrote {machine} frame {frames} -> {} ({w}×{h})\n\
         audio: {n_audio} samples @ {rate} Hz, peak {peak}\n",
        out_path.display()
    );

    // Optionally write the whole run's audio as a WAV (for offline analysis /
    // comparison against a MAME `-wavwrite` capture).
    if let Some(ap) = audio_out {
        write_wav(ap, &audio, rate, channels)
            .map_err(|e| format!("writing audio {}: {e}", ap.display()))?;
        msg.push_str(&format!(
            "audio: wrote {n_audio} samples -> {}\n",
            ap.display()
        ));
    }

    // Optionally dump the machine's NVRAM (e.g. to capture a factory fixture).
    if let Some(dnv) = dump_nvram {
        match machine_box.save_nvram() {
            Some(data) => {
                std::fs::write(dnv, data)
                    .map_err(|e| format!("writing nvram {}: {e}", dnv.display()))?;
                msg.push_str(&format!(
                    "nvram: wrote {} bytes -> {}\n",
                    data.len(),
                    dnv.display()
                ));
            }
            None => msg.push_str("nvram: machine has no NVRAM to dump\n"),
        }
    }

    if let Some(reference) = compare {
        let (rw, rh, rgb) = load_png(reference)?;
        if (rw, rh) != (w, h) {
            return Err(format!(
                "reference {} is {rw}×{rh}, rendered frame is {w}×{h}",
                reference.display()
            ));
        }
        msg.push_str(&format!(
            "diff vs {}: {}\n",
            reference.display(),
            diff_report(&buf, &rgb, w, DIFF_THRESHOLD)
        ));
        msg.push_str(&diff_png_note(diff_png, &buf, &rgb, w, h, out, reference)?);
    }
    Ok(msg)
}

/// Run `frames` frames, draining audio after each one.
///
/// Draining per frame is not an optimisation, it is the only correct way to
/// capture a run. `SampleRing` grows by doubling to `SampleRing::MAX_CAPACITY`
/// — about three seconds at 44.1 kHz — and past that it drops its *oldest*
/// samples (`core/src/audio/ring.rs`). A loop that runs to completion and only
/// then drains therefore keeps the last three seconds and silently discards
/// everything before, which for a typical 1800-3100 frame capture is most of it.
fn run_capturing_audio(harness: &mut Harness, frames: usize) -> (Vec<i16>, u32, u32) {
    let rate = harness.machine().audio_sample_rate();
    let channels = harness.machine().audio_channels();
    let mut audio: Vec<i16> = Vec::new();
    let mut chunk = vec![0i16; (rate as usize * channels.max(1) as usize).max(1)];
    for _ in 0..frames {
        harness.run_frame();
        let machine = harness.machine_mut();
        loop {
            let n = machine.fill_audio(&mut chunk);
            if n == 0 {
                break;
            }
            audio.extend_from_slice(&chunk[..n]);
        }
    }
    (audio, rate, channels)
}

// ---------------------------------------------------------------------------
// Input movies
// ---------------------------------------------------------------------------

/// Read and decode a movie, reporting the path in any error.
fn load_movie(path: &Path) -> Result<Movie, String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("reading movie {}: {e}", path.display()))?;
    Movie::decode(&bytes).map_err(|e| format!("reading movie {}: {e}", path.display()))
}

/// Replay a movie and capture the frame it reaches.
///
/// The gameplay counterpart of `frameshot`. Everything about the machine — which
/// one, its ROM digest, NVRAM, DIP bytes and audio rate — comes from the movie,
/// so the only thing the caller supplies is where the ROMs live.
#[allow(clippy::too_many_arguments)]
fn run_replay(
    movie_path: &Path,
    rom_set: Option<&str>,
    frames: Option<usize>,
    out: Option<&Path>,
    compare: Option<&Path>,
    diff_png: Option<&Path>,
    audio_out: Option<&Path>,
    roms: &str,
    no_verify: bool,
) -> Result<String, String> {
    let movie = load_movie(movie_path)?;
    let machine = movie.header.machine.clone();
    let span = movie.header.frames as usize;
    // Running past the movie's span is legitimate — it simply continues with no
    // further input, which is how you look at what a recorded session settles
    // into a few seconds later.
    let frames = frames.unwrap_or(span);

    let mut harness = if no_verify {
        Harness::from_movie_lenient(roms, movie, rom_set)?
    } else {
        Harness::from_movie(roms, movie, rom_set)?
    };
    let (audio, rate, channels) = run_capturing_audio(&mut harness, frames);

    let machine_box = harness.machine_mut();
    let (w, h, buf) = render_oriented(machine_box);

    let out_path = out
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("{machine}_f{frames}.png")));
    gfxsheet::write_png(&out_path, &buf, w, h)
        .map_err(|e| format!("writing {}: {e}", out_path.display()))?;

    let mut msg = format!(
        "replayed {machine} {frames} frame(s) (movie spans {span}) -> {} ({w}×{h})\n\
         frame: {}\n\
         audio: {} samples @ {rate} Hz, peak {}\n",
        out_path.display(),
        hash_frame(w, h, &buf),
        audio.len(),
        audio.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0),
    );

    if let Some(ap) = audio_out {
        write_wav(ap, &audio, rate, channels)
            .map_err(|e| format!("writing audio {}: {e}", ap.display()))?;
        msg.push_str(&format!(
            "audio: wrote {} samples -> {}\n",
            audio.len(),
            ap.display()
        ));
    }

    if let Some(reference) = compare {
        let (rw, rh, rgb) = load_png(reference)?;
        if (rw, rh) != (w, h) {
            return Err(format!(
                "reference {} is {rw}×{rh}, replayed frame is {w}×{h}",
                reference.display()
            ));
        }
        msg.push_str(&format!(
            "diff vs {}: {}\n",
            reference.display(),
            diff_report(&buf, &rgb, w, DIFF_THRESHOLD)
        ));
        msg.push_str(&diff_png_note(diff_png, &buf, &rgb, w, h, out, reference)?);
    }
    Ok(msg)
}

/// Rewrite a movie's registry name, keeping every record. The rename is only
/// sound across a machine rename that keeps the control table intact; the
/// caller proves it with `movie check` against the golden hash.
fn run_movie_retarget(movie_path: &Path, machine: &str, out: &Path) -> Result<String, String> {
    let mut movie = load_movie(movie_path)?;
    // The target must resolve: a typo here would otherwise fail only at
    // replay. The source name is not checked, since a rename is exactly
    // when it stops resolving.
    registry::find(machine).ok_or_else(|| {
        let avail: Vec<&str> = registry::all().iter().map(|e| e.name).collect();
        format!(
            "unknown machine '{machine}'; available: {}",
            avail.join(", ")
        )
    })?;
    let from = movie.header.machine.clone();
    movie.header.machine = machine.to_string();
    std::fs::write(out, movie.encode())
        .map_err(|e| format!("writing retargeted movie {}: {e}", out.display()))?;
    Ok(format!(
        "retargeted {} -> {} ({} record(s)) -> {}\n",
        from,
        machine,
        movie.records.len(),
        out.display()
    ))
}

/// Describe a movie without booting anything.
fn run_movie_info(movie_path: &Path) -> Result<String, String> {
    let m = load_movie(movie_path)?;
    let h = &m.header;

    let mut buttons = 0usize;
    let mut absolute = 0usize;
    let mut relative = 0usize;
    let mut release_all = 0usize;
    let mut dips = 0usize;
    let mut markers = 0usize;
    for r in &m.records {
        match r {
            MovieRecord::Button { .. } => buttons += 1,
            MovieRecord::Absolute { .. } => absolute += 1,
            MovieRecord::Relative { .. } => relative += 1,
            MovieRecord::ReleaseAll { .. } => release_all += 1,
            MovieRecord::Dip { .. } => dips += 1,
            MovieRecord::Marker { .. } => markers += 1,
        }
    }

    let mut out = format!(
        "{}\n\
         machine:     {}\n\
         rom set:     {}\n\
         rom digest:  {}\n\
         frames:      {}\n\
         host rate:   {} Hz\n\
         dip bytes:   {}\n\
         nvram:       {}\n\
         controls:    {}{}\n\
         records:     {} total\n",
        movie_path.display(),
        h.machine,
        if h.rom_set.is_empty() {
            "(none recorded; matched by digest at replay)".to_string()
        } else {
            h.rom_set.clone()
        },
        hex(&h.rom_digest),
        h.frames,
        h.host_sample_rate,
        if h.dip.is_empty() {
            "none".to_string()
        } else {
            h.dip
                .iter()
                .map(|b| format!("{b:#04x}"))
                .collect::<Vec<_>>()
                .join(" ")
        },
        match &h.nvram {
            Some(nv) => format!("{} bytes", nv.len()),
            None => "none".to_string(),
        },
        h.controls.len(),
        if h.controls.is_empty() {
            String::new()
        } else {
            format!(" ({})", h.controls.join(", "))
        },
        m.records.len(),
    );

    // A movie that recorded nothing is almost always a mistake — a capture that
    // was armed but never played, or one whose input never reached the machine.
    // Say so rather than printing an empty breakdown and looking healthy.
    if m.records.is_empty() {
        out.push_str("  (no input was recorded)\n");
    }

    for (label, n) in [
        ("button", buttons),
        ("absolute", absolute),
        ("relative", relative),
        ("release-all", release_all),
        ("dip", dips),
        ("marker", markers),
    ] {
        if n > 0 {
            out.push_str(&format!("  {label:<12} {n}\n"));
        }
    }

    // The busiest frames are what a human wants to see: they are where the
    // player was actually doing something.
    let mut hist = m.frame_histogram();
    if !hist.is_empty() {
        let frames_with_input = hist.len();
        hist.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        out.push_str(&format!(
            "input on {frames_with_input} of {} frame(s); busiest:\n",
            h.frames
        ));
        for (frame, n) in hist.iter().take(5) {
            out.push_str(&format!("  frame {frame:<8} {n} record(s)\n"));
        }
    }

    let markers: Vec<(u32, &str)> = m.markers().collect();
    if !markers.is_empty() {
        out.push_str("markers:\n");
        for (frame, label) in markers {
            out.push_str(&format!("  frame {frame:<8} {label}\n"));
        }
    }
    Ok(out)
}

/// Replay a movie and print the frame fingerprint, for CI without a reference
/// PNG. The hash is the one `frames.toml` pins, so it compares directly.
fn run_movie_check(
    movie_path: &Path,
    rom_set: Option<&str>,
    frames: Option<usize>,
    roms: &str,
    no_verify: bool,
) -> Result<String, String> {
    let movie = load_movie(movie_path)?;
    let machine = movie.header.machine.clone();
    let span = movie.header.frames as usize;
    let frames = frames.unwrap_or(span);

    let mut harness = if no_verify {
        Harness::from_movie_lenient(roms, movie, rom_set)?
    } else {
        Harness::from_movie(roms, movie, rom_set)?
    };
    for _ in 0..frames {
        harness.run_frame();
    }

    let machine_box = harness.machine_mut();
    let (w, h, buf) = render_oriented(machine_box);
    let mut msg = format!(
        "{machine} @ frame {frames} ({w}×{h})\nframe:   {}\n",
        hash_frame(w, h, &buf)
    );
    // For the vector games the display list, not the rasterised frame, is what
    // the frontend draws — so report both, exactly as the golden suite pins both.
    if let Some(lines) = machine_box.vector_display_list() {
        msg.push_str(&format!(
            "vectors: {} ({} line(s))\n",
            hash_vectors(lines),
            lines.len()
        ));
    }
    Ok(msg)
}

/// Write 16-bit interleaved PCM samples as a WAV file.
///
/// `channels` comes from the machine that produced the samples. A stereo
/// capture written with a mono header plays at half speed with the channels
/// alternating, which is a confusing way to discover that a board is stereo.
fn write_wav(path: &Path, samples: &[i16], rate: u32, channels: u32) -> std::io::Result<()> {
    use std::io::Write;
    let channels = channels.clamp(1, 2) as u16;
    let block_align = channels * 2;
    let data_len = (samples.len() * 2) as u32;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data_len).to_le_bytes())?;
    f.write_all(b"WAVE")?;
    f.write_all(b"fmt ")?;
    f.write_all(&16u32.to_le_bytes())?; // PCM fmt chunk size
    f.write_all(&1u16.to_le_bytes())?; // audio format: PCM
    f.write_all(&channels.to_le_bytes())?; // channels
    f.write_all(&rate.to_le_bytes())?; // sample rate
    f.write_all(&(rate * block_align as u32).to_le_bytes())?; // byte rate
    f.write_all(&block_align.to_le_bytes())?; // block align
    f.write_all(&16u16.to_le_bytes())?; // bits per sample
    f.write_all(b"data")?;
    f.write_all(&data_len.to_le_bytes())?;
    for s in samples {
        f.write_all(&s.to_le_bytes())?;
    }
    f.flush()
}

/// Compare two RGB PNGs and (optionally) write a highlight image.
fn run_imgdiff(a: &Path, b: &Path, out: Option<&Path>, threshold: u32) -> Result<String, String> {
    let (aw, ah, ap) = load_png(a)?;
    let (bw, bh, bp) = load_png(b)?;
    if (aw, ah) != (bw, bh) {
        return Err(format!("size mismatch: {aw}×{ah} vs {bw}×{bh}"));
    }
    if let Some(out_path) = out {
        write_diff_png(out_path, &ap, &bp, aw, ah, threshold)?;
    }

    Ok(format!("diff: {}\n", diff_report(&ap, &bp, aw, threshold)))
}

/// The captures to compare, and the window taken from each.
struct AudiodiffInputs<'a> {
    a: &'a Path,
    /// Absent for a one-input run, which describes `a` instead of comparing.
    b: Option<&'a Path>,
    range: Option<&'a str>,
    range_b: Option<&'a str>,
    /// Window for the pitch track, in seconds. An analysis knob like `range`
    /// rather than a tolerance: it decides what the measurement can see.
    pitch_window_s: f64,
}

/// What audiodiff writes, beyond the report it returns.
struct AudiodiffOutputs<'a> {
    /// Spectrogram path. With two inputs, `-a` and `-b` are inserted into the
    /// stem so one flag produces both.
    png: Option<&'a Path>,
    png_height: u32,
    /// Write the result here: the ranged capture for one input, `a - b` for
    /// two.
    write_to: Option<&'a Path>,
}

/// Compare two WAV captures, or describe one.
///
/// Out-of-tolerance is a *result*, not an error: the report still goes to
/// stdout in full, and only the one-line verdict goes to stderr along with the
/// non-zero exit. That is what lets this be dropped into a CI step without the
/// evidence disappearing when it fails.
///
/// The nine things this needs arrive as two groups rather than nine parameters:
/// what is being read, and what is being written.
fn run_audiodiff(
    inputs: AudiodiffInputs<'_>,
    channels: audiodiff::ChannelPolicy,
    tol: audiodiff::Tolerance,
    outputs: AudiodiffOutputs<'_>,
) -> Result<String, String> {
    let AudiodiffInputs {
        a,
        b,
        range,
        range_b,
        pitch_window_s,
    } = inputs;
    let AudiodiffOutputs {
        png,
        png_height,
        write_to,
    } = outputs;

    // `--range` applies to both inputs; `--range-b` overrides it for the second,
    // for the common case where two captures place the same effect at different
    // times.
    let range_a = range.map(audiodiff::parse_range).transpose()?;
    let range_for_b = match range_b {
        Some(r) => Some(audiodiff::parse_range(r)?),
        None => range_a,
    };
    let clip = |c: &audiodiff::Capture, r: Option<(f64, f64)>| match r {
        Some((s, e)) => audiodiff::slice_seconds(c, s, e),
        None => Ok(c.clone()),
    };

    let ca = clip(&audiodiff::read_wav(a, channels)?, range_a)?;
    let label_a = file_label(a);

    // Spectrogram naming: one input keeps the given path, two inputs get `-a`
    // and `-b` inserted so a single --png flag produces both.
    let png_for = |suffix: &str| -> Option<PathBuf> {
        png.map(|p| {
            if suffix.is_empty() {
                return p.to_path_buf();
            }
            let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned());
            let ext = p.extension().map(|s| s.to_string_lossy().into_owned());
            match (stem, ext) {
                (Some(stem), Some(ext)) => p.with_file_name(format!("{stem}{suffix}.{ext}")),
                (Some(stem), None) => p.with_file_name(format!("{stem}{suffix}")),
                _ => p.to_path_buf(),
            }
        })
    };

    let Some(b) = b else {
        let mut out = audiodiff::describe(&ca, &label_a, pitch_window_s);
        if let Some(p) = png_for("") {
            out.push_str(&audiodiff::spectrogram(&ca, &p, png_height)?);
            out.push('\n');
        }
        // One input has no verdict to displace, so the description of the very
        // window being written stands alongside the write: it is what says the
        // range caught the effect and not the silence beside it.
        if let Some(p) = write_to {
            audiodiff::write_wav(p, &ca)?;
            out.push_str(&wrote_line(&label_a, p, &ca));
        }
        return Ok(out);
    };

    let cb = clip(&audiodiff::read_wav(b, channels)?, range_for_b)?;
    let label_b = file_label(b);

    // Subtraction is a different job from comparison: it produces a signal
    // rather than a verdict, so it returns instead of falling through. The
    // verdict would also be worse than useless here, because a subtraction is
    // fed two captures chosen to differ: it would exit non-zero on every run
    // that wrote exactly the file asked for.
    if let Some(out) = write_to {
        let diff = audiodiff::subtract(&ca, &cb)?;
        audiodiff::write_wav(out, &diff)?;
        return Ok(wrote_line(&format!("{label_a} - {label_b}"), out, &diff));
    }
    let (mut report, verdict) =
        audiodiff::compare(&ca, &cb, &label_a, &label_b, tol, pitch_window_s);

    if let (Some(pa), Some(pb)) = (png_for("-a"), png_for("-b")) {
        report.push_str(&audiodiff::spectrogram(&ca, &pa, png_height)?);
        report.push('\n');
        report.push_str(&audiodiff::spectrogram(&cb, &pb, png_height)?);
        report.push('\n');
    }

    if verdict.is_clean() {
        Ok(report)
    } else {
        print!("{report}");
        Err(verdict.summary())
    }
}

/// One line for a WAV `--write-to` just produced: what it is, where it went,
/// and how long it came out.
///
/// The duration is the part worth printing. It is the only immediate check that
/// a `--range` landed where it was meant to, and a range past the end of a
/// capture silently writes a shorter file rather than failing.
fn wrote_line(what: &str, out: &Path, capture: &audiodiff::Capture) -> String {
    format!(
        "{what} -> {} ({} samples at {} Hz, {:.3} s)\n",
        out.display(),
        capture.samples.len(),
        capture.sample_rate as u64,
        capture.samples.len() as f64 / capture.sample_rate
    )
}

/// Short display name for a capture — the file stem, which is what makes a
/// two-column report readable.
fn file_label(p: &Path) -> String {
    p.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

#[inline]
fn channel_sum_delta(a: &[u8], b: &[u8]) -> u32 {
    (a[0].abs_diff(b[0]) as u32) + (a[1].abs_diff(b[1]) as u32) + (a[2].abs_diff(b[2]) as u32)
}

/// Count pixels whose per-channel absolute-difference sum exceeds `threshold`.
fn count_diff(a: &[u8], b: &[u8], threshold: u32) -> (usize, usize) {
    let total = a.len() / 3;
    let ndiff = a
        .as_chunks::<3>()
        .0
        .iter()
        .zip(b.as_chunks::<3>().0)
        .filter(|(pa, pb)| channel_sum_delta(*pa, *pb) > threshold)
        .count();
    (ndiff, total)
}

/// Per-channel difference a pixel must exceed to count as changed, for the
/// `frameshot` comparisons. Loose enough to ignore a one-bit rounding
/// difference and tight enough to catch a palette entry that moved.
const DIFF_THRESHOLD: u32 = 12;

/// Write the comparison image if asked, or say how to get one if not.
///
/// The "or" matters more than the "if". A caller comparing two frames almost
/// always wants to see them once the count says they differ, and a report that
/// names the exact command is the difference between looking and not
/// bothering. `frameshot` is also usually run by something that reads its
/// stdout rather than by a person, so the command has to be in the text.
fn diff_png_note(
    diff_png: Option<&Path>,
    a: &[u8],
    b: &[u8],
    width: u32,
    height: u32,
    rendered: Option<&Path>,
    reference: &Path,
) -> Result<String, String> {
    match (diff_png, rendered) {
        (Some(path), _) => {
            write_diff_png(path, a, b, width, height, DIFF_THRESHOLD)?;
            Ok(format!(
                "diff image: {} (differing pixels red, the rest dimmed)\n",
                path.display()
            ))
        }
        // The rendered frame is on disk, so name the command that compares it.
        (None, Some(shot)) => Ok(format!(
            "for a diff image: disasm imgdiff {} {} --out diff.png\n",
            shot.display(),
            reference.display()
        )),
        // Nothing was written, so there is nothing to point imgdiff at. Say
        // which flag fixes that rather than printing a command that cannot run.
        (None, None) => Ok(
            "for a diff image: re-run with --diff-png <PATH> (or --out to keep the \
                frame)\n"
                .to_string(),
        ),
    }
}

/// The smallest rectangle containing every differing pixel, as
/// `(x, y, width, height)`, or `None` when nothing differs.
///
/// This is what makes a difference count mean something. A bare "373/80640"
/// says a picture moved but not where, and under drift that number is nearly
/// meaningless: a changed palette cycle and a missing sprite produce the same
/// sort of figure. The box separates them at a glance, because a sprite is a
/// small box somewhere specific and a drift is a box the size of the screen.
fn diff_bounds(a: &[u8], b: &[u8], width: u32, threshold: u32) -> Option<(u32, u32, u32, u32)> {
    let w = width as usize;
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0usize, 0usize);
    for (i, (pa, pb)) in a
        .as_chunks::<3>()
        .0
        .iter()
        .zip(b.as_chunks::<3>().0)
        .enumerate()
    {
        if channel_sum_delta(pa, pb) > threshold {
            let (x, y) = (i % w, i / w);
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
    }
    match x0 == usize::MAX {
        true => None,
        false => Some((
            x0 as u32,
            y0 as u32,
            (x1 - x0 + 1) as u32,
            (y1 - y0 + 1) as u32,
        )),
    }
}

/// One line describing how two frames differ: the count, the percentage, and
/// where the difference is.
fn diff_report(a: &[u8], b: &[u8], width: u32, threshold: u32) -> String {
    let (ndiff, total) = count_diff(a, b, threshold);
    let pct = 100.0 * ndiff as f64 / total as f64;
    match diff_bounds(a, b, width, threshold) {
        Some((x, y, w, h)) => {
            format!("{ndiff}/{total} ({pct:.2}%), changed region {w}×{h} at ({x},{y})")
        }
        None => format!("{ndiff}/{total} ({pct:.2}%)"),
    }
}

/// Write a comparison image: matching pixels dimmed to a third, differing
/// pixels painted solid red.
fn write_diff_png(
    out: &Path,
    a: &[u8],
    b: &[u8],
    width: u32,
    height: u32,
    threshold: u32,
) -> Result<(), String> {
    let mut hi = vec![0u8; a.len()];
    for (i, (pa, pb)) in a
        .as_chunks::<3>()
        .0
        .iter()
        .zip(b.as_chunks::<3>().0)
        .enumerate()
    {
        if channel_sum_delta(pa, pb) > threshold {
            hi[i * 3] = 255;
        } else {
            hi[i * 3] = pa[0] / 3;
            hi[i * 3 + 1] = pa[1] / 3;
            hi[i * 3 + 2] = pa[2] / 3;
        }
    }
    gfxsheet::write_png(out, &hi, width, height)
        .map_err(|e| format!("writing {}: {e}", out.display()))
}

/// Decode an 8-bit RGB/RGBA PNG into a tightly-packed RGB byte buffer.
fn load_png(path: &Path) -> Result<(u32, u32, Vec<u8>), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("opening {}: {e}", path.display()))?;
    let mut reader = png::Decoder::new(std::io::BufReader::new(file))
        .read_info()
        .map_err(|e| format!("reading {}: {e}", path.display()))?;
    // `output_buffer_size` is fallible: it reports None when the decoded frame
    // would not fit this platform's usize, rather than overflowing the length.
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| format!("{}: decoded size does not fit in memory", path.display()))?;
    let mut buf = vec![0u8; size];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("decoding {}: {e}", path.display()))?;
    let channels = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        other => {
            return Err(format!(
                "{}: unsupported color type {other:?}",
                path.display()
            ));
        }
    };
    let mut rgb = Vec::with_capacity((info.width * info.height * 3) as usize);
    for px in buf[..info.buffer_size()].chunks_exact(channels) {
        rgb.extend_from_slice(&px[..3]);
    }
    Ok((info.width, info.height, rgb))
}

fn run_machine(
    machine: &str,
    region: Option<&str>,
    range: &RangeArgs,
    path: Option<&str>,
    rom_set: Option<&str>,
    no_verify: bool,
) -> Result<String, String> {
    // With no --region, list what's available (no ROM files required).
    let Some(region) = region else {
        return Ok(list_regions(machine));
    };

    let r = disasm_registry::find(machine, region).ok_or_else(|| {
        let avail: Vec<&str> = disasm_registry::regions_for(machine)
            .iter()
            .map(|x| x.region)
            .collect();
        if avail.is_empty() {
            format!("no disasm regions registered for machine '{machine}'")
        } else {
            format!(
                "machine '{machine}' has no region '{region}'; available: {}",
                avail.join(", ")
            )
        }
    })?;

    let path = path.ok_or("a ROM path is required to disassemble a region")?;

    // Regions name member files, which may differ between revisions: a set
    // whose dump lacks the region's members fails at assembly below.
    let entry = registry::find(machine).ok_or_else(|| format!("unknown machine '{machine}'"))?;
    let rev = revision_index(entry, machine, rom_set, path)?;
    // No extra prefix: `load_revision_set` already reports which archive it
    // was loading.
    let set = if no_verify {
        load_revision_set_lenient(entry, path, rev)?
    } else {
        load_revision_set(entry, path, rev)?
    };
    let data = (r.load)(&set).map_err(|e| format!("assembling region '{region}': {e}"))?;
    disassemble(CpuArg::from(r.cpu), &data, r.org, range)
}

/// Revision index for a `--rom-set` choice: the named revision, else a direct
/// archive's stem when it names an accepted set, else the default. An
/// unknown name errors listing what the machine accepts, mirroring the boot
/// path's explicit-choice error; the stem rule mirrors its default boot.
fn revision_index(
    entry: &registry::MachineEntry,
    machine: &str,
    rom_set: Option<&str>,
    path: &str,
) -> Result<usize, String> {
    match rom_set {
        Some(name) => entry.find_revision(name).ok_or_else(|| {
            format!(
                "unknown ROM set '{name}' for machine '{machine}'; known sets: {}",
                entry.archive_names().join(", ")
            )
        }),
        None => Ok(stem_revision(entry, path).unwrap_or(0)),
    }
}

/// Render the available disasm regions for `machine`, with CPU/origin/size.
fn list_regions(machine: &str) -> String {
    let regions = disasm_registry::regions_for(machine);
    if regions.is_empty() {
        return format!("no disasm regions registered for machine '{machine}'\n");
    }
    let mut out = format!("disasm regions for '{machine}':\n");
    for r in regions {
        out.push_str(&format!(
            "  {:<8} {:<6} org 0x{:04X}  {} bytes (0x{:X})\n",
            r.region,
            r.cpu.name(),
            r.org,
            r.size,
            r.size,
        ));
    }
    out
}

/// Decode a machine's GFX region to a PNG sheet (or list regions with no `--region`).
///
/// Mirrors [`run_machine`]: resolve the region via [`gfx_registry`], reuse
/// [`load_rom_set`] with the machine's registry ROM names, assemble the bytes,
/// then decode + composite + write. The palette comes from the region's color
/// PROM when it has one, else a grayscale ramp sized to the layout's bit depth.
#[allow(clippy::too_many_arguments)]
fn run_gfxview(
    machine: &str,
    region: Option<&str>,
    cols: usize,
    scale: usize,
    out: Option<&Path>,
    path: Option<&str>,
    rom_set: Option<&str>,
    no_verify: bool,
) -> Result<String, String> {
    // With no --region, list what's available (no ROM files required).
    let Some(region) = region else {
        return Ok(list_gfx_regions(machine));
    };

    let r = gfx_registry::find(machine, region).ok_or_else(|| {
        let avail: Vec<&str> = gfx_registry::regions_for(machine)
            .iter()
            .map(|x| x.region)
            .collect();
        if avail.is_empty() {
            format!("no gfx regions registered for machine '{machine}'")
        } else {
            format!(
                "machine '{machine}' has no gfx region '{region}'; available: {}",
                avail.join(", ")
            )
        }
    })?;

    let path = path.ok_or("a ROM path is required to decode a region")?;

    // Regions name member files, which may differ between revisions: a set
    // whose dump lacks the region's members fails at assembly below.
    let entry = registry::find(machine).ok_or_else(|| format!("unknown machine '{machine}'"))?;
    let rev = revision_index(entry, machine, rom_set, path)?;
    // No extra prefix: `load_revision_set` already reports which archive it
    // was loading.
    let set = if no_verify {
        load_revision_set_lenient(entry, path, rev)?
    } else {
        load_revision_set(entry, path, rev)?
    };
    let bytes = (r.load)(&set).map_err(|e| format!("assembling gfx region '{region}': {e}"))?;

    let cache = decode_gfx(&bytes, 0, r.count as usize, r.layout);

    // Palette from the color PROM where the region has one; otherwise a
    // grayscale ramp with one level per bit-plane combination (2^planes).
    let palette = match r.palette {
        Some(build) => build(&set).map_err(|e| format!("building palette for '{region}': {e}"))?,
        None => gfxsheet::grayscale_ramp(1 << r.layout.plane_offsets.len()),
    };

    let sheet = gfxsheet::render_sheet(&cache, &palette, &SheetConfig { cols, scale });

    let out_path = out
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("{machine}_{region}.png")));
    gfxsheet::write_png(&out_path, &sheet.rgb, sheet.width, sheet.height)
        .map_err(|e| format!("writing {}: {e}", out_path.display()))?;

    Ok(format!(
        "wrote {region} sheet: {} tiles ({}×{} each) -> {} ({}×{})\n",
        r.count,
        r.width,
        r.height,
        out_path.display(),
        sheet.width,
        sheet.height,
    ))
}

/// Render the available gfx regions for `machine`, with dimensions and palette.
fn list_gfx_regions(machine: &str) -> String {
    let regions = gfx_registry::regions_for(machine);
    if regions.is_empty() {
        return format!("no gfx regions registered for machine '{machine}'\n");
    }
    let mut out = format!("gfx regions for '{machine}':\n");
    for r in regions {
        out.push_str(&format!(
            "  {:<8} {:>3}×{:<3}  {:>4} tiles  {}\n",
            r.region,
            r.width,
            r.height,
            r.count,
            if r.palette.is_some() {
                "PROM palette"
            } else {
                "grayscale"
            },
        ));
    }
    out
}

/// Validate the range against `org`/`data`, then disassemble.
fn disassemble(cpu: CpuArg, data: &[u8], org: u32, range: &RangeArgs) -> Result<String, String> {
    let start = range.start.unwrap_or(org);
    if start < org {
        return Err(format!(
            "--start 0x{start:04X} is below the load origin 0x{org:04X}"
        ));
    }
    if let Some(end) = range.end
        && end <= start
    {
        return Err(format!(
            "--end 0x{end:04X} must be greater than --start 0x{start:04X}"
        ));
    }
    let begin = (start - org) as usize;
    if begin > data.len() {
        return Err(format!(
            "--start 0x{start:04X} is past the end of the region (org 0x{org:04X}, {} bytes)",
            data.len()
        ));
    }
    Ok(dispatch(cpu, data, org, start, range.end, range.count))
}

/// Pick the concrete CPU type and disassemble.
fn dispatch(
    cpu: CpuArg,
    data: &[u8],
    org: u32,
    start: u32,
    end: Option<u32>,
    count: Option<usize>,
) -> String {
    match cpu {
        CpuArg::I8035 => run::<I8035>(data, org, start, end, count),
        CpuArg::Z80 => run::<Z80>(data, org, start, end, count),
        CpuArg::M6809 => run::<M6809>(data, org, start, end, count),
        CpuArg::M6800 => run::<M6800>(data, org, start, end, count),
        CpuArg::M6502 => run::<M6502>(data, org, start, end, count),
        CpuArg::M68000 => run::<M68000>(data, org, start, end, count),
        CpuArg::Mb88xx => run::<Mb88xx>(data, org, start, end, count),
        CpuArg::I8088 => run::<I8088>(data, org, start, end, count),
    }
}

/// Disassemble `data` one instruction at a time, returning the listing.
///
/// Disassembly begins at `start` (byte offset `start - org`) and runs until EOF,
/// the `end` address (exclusive), or `count` instructions — whichever comes
/// first. Each line is `AADDR  HEX BYTES  MNEMONIC operands`. The byte slice
/// handed to the disassembler shrinks toward EOF; the per-CPU disassemblers
/// already return `"???"` for a too-short slice, and the `.max(1)` step guards
/// against any zero-length result wedging the loop. The caller (`disassemble`)
/// guarantees `org <= start` and `start - org <= data.len()`.
fn run<T: Disassemble>(
    data: &[u8],
    org: u32,
    start: u32,
    end: Option<u32>,
    count: Option<usize>,
) -> String {
    let mut out = String::new();
    let mut offset = (start - org) as usize;
    let mut emitted = 0usize;
    while offset < data.len() {
        let addr = org.wrapping_add(offset as u32);
        if end.is_some_and(|e| addr >= e) {
            break;
        }
        if count.is_some_and(|max| emitted >= max) {
            break;
        }
        let insn = T::disassemble(addr, &data[offset..]);
        let len = (insn.byte_len.max(1)) as usize;
        let stop = (offset + len).min(data.len());
        let hex = hex_bytes(&data[offset..stop]);
        out.push_str(&format!("{addr:06X}  {hex:<23} {insn}\n"));
        offset += len;
        emitted += 1;
    }
    out
}

/// Parse a `u32` accepting a `0x`/`0X` hex prefix or plain decimal.
fn parse_u32_auto(s: &str) -> Result<u32, String> {
    let t = s.trim();
    let (radix, digits) = match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(hex) => (16, hex),
        None => (10, t),
    };
    u32::from_str_radix(digits, radix).map_err(|e| format!("invalid number '{s}': {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole ROM, no range/count limits.
    fn all<T: Disassemble>(data: &[u8], org: u32) -> String {
        run::<T>(data, org, org, None, None)
    }

    /// An 8x4 RGB image, all black.
    fn black(w: usize, h: usize) -> Vec<u8> {
        vec![0u8; w * h * 3]
    }

    /// Paint one pixel white.
    fn poke_px(buf: &mut [u8], w: usize, x: usize, y: usize) {
        let i = (y * w + x) * 3;
        buf[i..i + 3].copy_from_slice(&[255, 255, 255]);
    }

    /// Identical frames have no changed region, and the report says so without
    /// inventing a box at the origin.
    #[test]
    fn identical_frames_have_no_changed_region() {
        let a = black(8, 4);
        let b = black(8, 4);
        assert_eq!(diff_bounds(&a, &b, 8, DIFF_THRESHOLD), None);
        let report = diff_report(&a, &b, 8, DIFF_THRESHOLD);
        assert!(report.starts_with("0/32"), "{report}");
        assert!(
            !report.contains("changed region"),
            "nothing changed, so no box: {report}"
        );
    }

    /// The box is the smallest rectangle covering every differing pixel, which
    /// is the whole point: a count of 2 says nothing, a 3×2 box at (2,1) says
    /// where to look.
    #[test]
    fn the_changed_region_is_the_bounding_box_of_the_differences() {
        let a = black(8, 4);
        let mut b = black(8, 4);
        poke_px(&mut b, 8, 2, 1);
        poke_px(&mut b, 8, 4, 2);

        assert_eq!(diff_bounds(&a, &b, 8, DIFF_THRESHOLD), Some((2, 1, 3, 2)));
        let report = diff_report(&a, &b, 8, DIFF_THRESHOLD);
        assert!(report.contains("2/32"), "{report}");
        assert!(report.contains("changed region 3×2 at (2,1)"), "{report}");
    }

    /// A single changed pixel is a 1x1 box at its own coordinates, including
    /// in the last row and column, where an off-by-one in the span arithmetic
    /// would show.
    #[test]
    fn one_changed_pixel_in_the_corner_is_a_unit_box() {
        let a = black(8, 4);
        let mut b = black(8, 4);
        poke_px(&mut b, 8, 7, 3);
        assert_eq!(diff_bounds(&a, &b, 8, DIFF_THRESHOLD), Some((7, 3, 1, 1)));
    }

    /// A difference under the threshold is not a difference, and must not drag
    /// the box out to cover it. This is what keeps the box meaningful on a
    /// frame carrying rounding noise.
    #[test]
    fn a_sub_threshold_difference_does_not_widen_the_box() {
        let a = black(8, 4);
        let mut b = black(8, 4);
        // The pixel at the origin, channel sum 9, under DIFF_THRESHOLD.
        b[0..3].copy_from_slice(&[3, 3, 3]);
        poke_px(&mut b, 8, 5, 2);

        assert_eq!(
            diff_bounds(&a, &b, 8, DIFF_THRESHOLD),
            Some((5, 2, 1, 1)),
            "the faint pixel at the origin is below the threshold"
        );
    }

    #[test]
    fn revision_index_defaults_to_zero_and_rejects_unknown_sets() {
        let entry = registry::find("mariobros").expect("mariobros is registered");
        assert_eq!(
            revision_index(entry, "mariobros", None, "roms").unwrap(),
            0,
            "no --rom-set means the default revision"
        );
        let err = revision_index(entry, "mariobros", Some("not-a-set"), "roms").unwrap_err();
        assert!(err.contains("not-a-set"), "{err}");
        assert!(err.contains("known sets:"), "{err}");
    }

    #[test]
    fn revision_index_follows_a_direct_archives_stem() {
        let entry = registry::find("majorhavoc").expect("majorhavoc is registered");
        assert_eq!(
            revision_index(entry, "majorhavoc", None, "roms/mhavocp.zip").unwrap(),
            2,
            "a stem naming a set picks its revision, like the default boot"
        );
        assert_eq!(
            revision_index(entry, "majorhavoc", None, "roms/renamed.zip").unwrap(),
            0,
            "a stem naming nothing keeps the default"
        );
        assert_eq!(
            revision_index(entry, "majorhavoc", Some("mhavoc"), "roms/mhavocp.zip").unwrap(),
            0,
            "an explicit --rom-set wins over the stem"
        );
    }

    #[test]
    fn region_load_failures_name_the_archive_once() {
        let range = RangeArgs {
            start: None,
            end: None,
            count: None,
        };
        let err = run_machine(
            "mariobros",
            Some("main"),
            &range,
            Some("nowhere/missing.zip"),
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(
            err.matches("loading ROM set").count(),
            1,
            "no doubled prefix: {err}"
        );
        let err = run_gfxview(
            "donkeykong",
            Some("tiles"),
            16,
            2,
            None,
            Some("nowhere/missing.zip"),
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(
            err.matches("loading ROM set").count(),
            1,
            "no doubled prefix: {err}"
        );
    }

    #[test]
    fn parse_u32_hex_and_decimal() {
        assert_eq!(parse_u32_auto("0x1000").unwrap(), 4096);
        assert_eq!(parse_u32_auto("0X1000").unwrap(), 4096);
        assert_eq!(parse_u32_auto("4096").unwrap(), 4096);
        assert_eq!(parse_u32_auto("0").unwrap(), 0);
        assert!(parse_u32_auto("zzz").is_err());
    }

    #[test]
    fn m6809_known_instruction() {
        // Matches core/tests/m6809_disasm_test.rs: LDA #$42.
        let out = all::<M6809>(&[0x86, 0x42], 0x1000);
        assert!(out.contains("001000"), "address column: {out}");
        assert!(out.contains("86 42"), "hex bytes: {out}");
        assert!(out.contains("LDA"), "mnemonic: {out}");
        assert!(out.contains("#$42"), "operand: {out}");
    }

    #[test]
    fn steps_by_instruction_length_and_advances_addr() {
        // LDA #$42 (2 bytes), NOP (1 byte) → two lines, addresses 0 then 2.
        let out = all::<M6809>(&[0x86, 0x42, 0x12], 0x0000);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "expected two instructions: {out}");
        assert!(lines[0].starts_with("000000"));
        assert!(lines[1].starts_with("000002"));
    }

    #[test]
    fn count_limits_output() {
        let out = run::<M6809>(&[0x12, 0x12, 0x12, 0x12], 0, 0, None, Some(2));
        assert_eq!(out.lines().count(), 2);
    }

    #[test]
    fn start_skips_to_address() {
        // org 0x1000; --start 0x1002 skips the first 2-byte instruction.
        let out = run::<M6809>(&[0x86, 0x42, 0x12, 0x12], 0x1000, 0x1002, None, None);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "two NOPs from 0x1002: {out}");
        assert!(lines[0].starts_with("001002"));
        assert!(lines[1].starts_with("001003"));
    }

    #[test]
    fn end_stops_disassembly() {
        // end 0x0002 (exclusive) → only the instruction starting at 0x0000.
        let out = run::<M6809>(&[0x12, 0x12, 0x12], 0, 0, Some(0x0002), None);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "addrs 0 and 1 are < end 2: {out}");
        assert!(lines.last().unwrap().starts_with("000001"));
    }

    #[test]
    fn range_validation_errors() {
        let range = |start, end| RangeArgs {
            start,
            end,
            count: None,
        };
        // start below org
        assert!(
            disassemble(
                CpuArg::M6809,
                &[0x12; 4],
                0x1000,
                &range(Some(0x0FFF), None)
            )
            .is_err()
        );
        // end <= start
        assert!(
            disassemble(
                CpuArg::M6809,
                &[0x12; 4],
                0x1000,
                &range(Some(0x1002), Some(0x1002))
            )
            .is_err()
        );
        // start past end of region
        assert!(
            disassemble(
                CpuArg::M6809,
                &[0x12; 4],
                0x1000,
                &range(Some(0x2000), None)
            )
            .is_err()
        );
        // valid
        assert!(disassemble(CpuArg::M6809, &[0x12; 4], 0x1000, &range(None, None)).is_ok());
    }

    #[test]
    fn short_and_garbage_slice_terminates() {
        // A single trailing byte must not loop forever.
        let out = all::<Z80>(&[0xFF], 0);
        assert_eq!(out.lines().count(), 1);
    }

    #[test]
    fn dispatch_covers_every_cpu() {
        for cpu in [
            CpuArg::I8035,
            CpuArg::Z80,
            CpuArg::M6809,
            CpuArg::M6800,
            CpuArg::M6502,
            CpuArg::M68000,
            CpuArg::Mb88xx,
            CpuArg::I8088,
        ] {
            // Should produce at least one line and never panic.
            let out = dispatch(cpu, &[0x00, 0x00, 0x00, 0x00], 0, 0, None, Some(1));
            assert!(!out.is_empty(), "{cpu:?} produced no output");
        }
    }

    #[test]
    fn machine_mode_resolves_mario_sound_cpu() {
        // Registry wiring smoke test — no ROM files needed.
        let r = disasm_registry::find("mariobros", "sound").expect("region registered");
        assert_eq!(CpuArg::from(r.cpu), CpuArg::I8035);
    }

    #[test]
    fn machines_command_lists_registered_names_and_roms() {
        let out = list_machines();
        // A few known machines and their ROM-set names appear, sorted.
        assert!(out.contains("joust"), "{out}");
        assert!(out.contains("mariobros"), "{out}");
        assert!(out.contains("empirestrikesback"), "{out}");
        assert!(out.contains("registered machines"), "{out}");
        // Names are alphabetized.
        let names: Vec<&str> = out
            .lines()
            .skip(1)
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        assert!(
            names.windows(2).all(|w| w[0] <= w[1]),
            "machines must be sorted: {names:?}"
        );
    }

    #[test]
    fn list_regions_reports_detail_without_roms() {
        // Listing works with no ROM path (uses the registry's size field).
        let out = list_regions("crystalcastles");
        assert!(out.contains("bank0"), "{out}");
        assert!(out.contains("bank1"), "{out}");
        assert!(out.contains("fixed"), "{out}");
        assert!(out.contains("m6502"), "{out}");
        assert!(out.contains("0xA000"), "bank origin: {out}");
        assert!(out.contains("0x4000"), "bank size: {out}");

        // run_machine with no region and no path just lists.
        let listed = run_machine(
            "mariobros",
            None,
            &RangeArgs {
                start: None,
                end: None,
                count: None,
            },
            None,
            None,
            false,
        )
        .unwrap();
        assert!(
            listed.contains("main") && listed.contains("sound"),
            "{listed}"
        );
    }

    /// A capture whose sample value states its own index, so a slice can be
    /// checked for having come from the right place in the timeline rather than
    /// merely being the right length.
    fn ramp(seconds: f64, rate: f64) -> audiodiff::Capture {
        let n = (seconds * rate) as usize;
        audiodiff::Capture {
            samples: (0..n).map(|i| i as f64 / n as f64 * 0.5).collect(),
            sample_rate: rate,
            channels: 1,
            bits: 16,
        }
    }

    fn temp_wav(name: &str, capture: &audiodiff::Capture) -> PathBuf {
        let p = std::env::temp_dir().join(format!("phosphor-writeto-{name}.wav"));
        audiodiff::write_wav(&p, capture).unwrap();
        p
    }

    fn audiodiff_outputs(write_to: Option<&Path>) -> AudiodiffOutputs<'_> {
        AudiodiffOutputs {
            png: None,
            png_height: 512,
            write_to,
        }
    }

    /// One input plus `--write-to` writes the window `--range` selected, which
    /// is the whole point of the flag: a reference that starts at reset and a
    /// capture that starts at the effect become two files at one origin.
    #[test]
    fn write_to_one_input_writes_the_ranged_capture() {
        let rate = 8000.0;
        let src = ramp(4.0, rate);
        let input = temp_wav("ranged-in", &src);
        let output = std::env::temp_dir().join("phosphor-writeto-ranged-out.wav");

        let report = run_audiodiff(
            AudiodiffInputs {
                a: &input,
                b: None,
                range: Some("1:2"),
                range_b: None,
                pitch_window_s: phosphor_core::audio::analysis::PITCH_WINDOW_S,
            },
            audiodiff::ChannelPolicy::Mono,
            audiodiff::Tolerance::default(),
            audiodiff_outputs(Some(&output)),
        )
        .unwrap();

        let written = audiodiff::read_wav(&output, audiodiff::ChannelPolicy::Mono).unwrap();
        assert_eq!(written.samples.len(), 8000, "one second at 8 kHz");
        assert_eq!(written.sample_rate, rate);
        // The samples are the second second of the source, not its start.
        for (i, s) in written.samples.iter().enumerate() {
            let expect = src.samples[8000 + i];
            assert!((s - expect).abs() < 1e-4, "sample {i}: {s} vs {expect}");
        }
        // The description of the window still comes back, and the write is
        // reported with the duration that says the range landed.
        assert!(report.contains("AC RMS"), "one-input description: {report}");
        assert!(
            report.contains(&format!(
                "-> {} (8000 samples at 8000 Hz, 1.000 s)",
                output.display()
            )),
            "{report}"
        );
    }

    /// Two inputs plus `--write-to` writes `a - b` and reports the write rather
    /// than a comparison verdict: the two captures are chosen to differ, so a
    /// verdict would fail every run that did exactly what was asked.
    #[test]
    fn write_to_two_inputs_writes_the_difference() {
        let rate = 8000.0;
        let music: Vec<f64> = (0..8000)
            .map(|i| 0.4 * (std::f64::consts::TAU * 300.0 * i as f64 / rate).sin())
            .collect();
        // `a` carries the music plus an effect in its second half; `b` carries
        // the music alone. The difference is the effect, with the music gone.
        let effect = |i: usize| if i >= 4000 { 0.25 } else { 0.0 };
        let mk = |s: Vec<f64>| audiodiff::Capture {
            samples: s,
            sample_rate: rate,
            channels: 1,
            bits: 16,
        };
        let with = mk(music
            .iter()
            .enumerate()
            .map(|(i, s)| s + effect(i))
            .collect());
        let without = mk(music.clone());
        let a = temp_wav("diff-a", &with);
        let b = temp_wav("diff-b", &without);
        let output = std::env::temp_dir().join("phosphor-writeto-diff-out.wav");

        let report = run_audiodiff(
            AudiodiffInputs {
                a: &a,
                b: Some(&b),
                range: None,
                range_b: None,
                pitch_window_s: phosphor_core::audio::analysis::PITCH_WINDOW_S,
            },
            audiodiff::ChannelPolicy::Mono,
            audiodiff::Tolerance::default(),
            audiodiff_outputs(Some(&output)),
        )
        .unwrap();

        let written = audiodiff::read_wav(&output, audiodiff::ChannelPolicy::Mono).unwrap();
        assert_eq!(written.samples.len(), 8000);
        for (i, s) in written.samples.iter().enumerate() {
            assert!(
                (s - effect(i)).abs() < 1e-3,
                "sample {i}: {s} should be the effect alone ({})",
                effect(i)
            );
        }
        // The write summary replaces the comparison report, exactly as
        // `--subtract-to` did before it was folded into this flag.
        assert!(
            report.contains(&format!("{} - {} ->", file_label(&a), file_label(&b))),
            "{report}"
        );
        assert!(
            !report.contains("STFT distance"),
            "a subtraction must not also compare: {report}"
        );
    }

    /// Without `--write-to`, two inputs still compare: folding the flag in must
    /// not have made the default path write or skip its verdict.
    #[test]
    fn without_write_to_two_inputs_still_compare() {
        let rate = 8000.0;
        let cap = audiodiff::Capture {
            samples: (0..8000)
                .map(|i| 0.5 * (std::f64::consts::TAU * 440.0 * i as f64 / rate).sin())
                .collect(),
            sample_rate: rate,
            channels: 1,
            bits: 16,
        };
        let a = temp_wav("compare-a", &cap);
        let report = run_audiodiff(
            AudiodiffInputs {
                a: &a,
                b: Some(&a),
                range: None,
                range_b: None,
                pitch_window_s: phosphor_core::audio::analysis::PITCH_WINDOW_S,
            },
            audiodiff::ChannelPolicy::Mono,
            audiodiff::Tolerance::default(),
            audiodiff_outputs(None),
        )
        .unwrap();
        assert!(report.contains("STFT distance"), "{report}");
    }

    #[test]
    fn gfxview_unknown_machine_lists_nothing() {
        // No --region → listing path; unknown machine has no gfx regions.
        let out = run_gfxview("does-not-exist", None, 16, 1, None, None, None, false).unwrap();
        assert!(out.contains("no gfx regions registered"), "{out}");
        assert_eq!(list_gfx_regions("does-not-exist"), out);
    }

    #[test]
    fn gfxview_unknown_region_errors_helpfully() {
        // Decoding an unregistered region fails before any ROM is required.
        let err = run_gfxview(
            "does-not-exist",
            Some("sprites"),
            16,
            1,
            None,
            None,
            None,
            false,
        )
        .unwrap_err();
        assert!(err.contains("no gfx regions registered"), "{err}");
    }
}
