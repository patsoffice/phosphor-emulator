//! Road Runner (Atari System 1) video timing conformance, from a synthetic ROM.
//!
//! Design: `docs/designs/roadrunner-video-conformance.md`.
//!
//! A machine with **no arcade ROMs at all** takes an assembled 68000 image poked
//! into its program-ROM window through `BusDebug::write`
//! (`AddressSpace32::debug_write` ignores `AccessKind`, so the `ReadOnly` region
//! takes the write), and `M68000::reset` fetches both reset vectors out of it
//! through the bus. The program then measures the board it is running on and
//! writes its verdict into work RAM. Because no arcade ROM is involved, this is
//! the only test in the tree that asks what a machine draws *and* runs in CI.
//!
//! Three groups of assertion:
//!
//! - **The loader.** The stack pointer the CPU was handed, a checksum of the
//!   whole image read back through the *real* bus, and the number of vblank
//!   edges the program survived. The last is the watchdog: this board reboots
//!   after 8 frames without a strobe to `880001` (`roadrunner.rs:773-775`), and
//!   a reboot clears the result block, so a program that did not feed it cannot
//!   reach the target count.
//! - **The video signals**, whose verdict is a word in RAM: the VBLANK level,
//!   IRQ4 and its ack, and the motion-object timer interrupt placed on a
//!   scanline the program picks. Every position is counted in iterations of one
//!   self-calibrating poll loop, so there is no cycle constant anywhere.
//! - **The picture.** The program draws all three layers and then performs two
//!   mid-frame writes at a scanline the timer interrupt names. **Both of those
//!   assertions describe behaviour that is wrong**, held as a ratchet against
//!   `phosphor-emulator-raster-sampling-6kae.3`; see [`KNOWN_DEFECTS`].

use phosphor_core::core::machine::FrontendMachine;
use phosphor_machines::atari::system1::roadrunner::RoadRunnerSystem;
use phosphor_machines::registry;

mod common;

/// The assembled test program, a flat 8 KB image loaded at `0x000000`.
///
/// Built from `tests/roms/roadrunner_video.asm` with `asl` and `p2bin`, both in
/// the Nix dev shell; the exact commands are at the top of the source and in
/// [`the_committed_binary_matches_its_source`], which re-assembles and compares
/// so the two cannot drift.
const PROGRAM: &[u8] = include_bytes!("roms/roadrunner_video.bin");

/// The same source assembled with `-D HWBUILD=1`: the image to burn for a
/// hardware run, which renders the result block on screen and re-runs on a start
/// button. See `phosphor-emulator-9sr9.3` and
/// `docs/designs/hardware-conformance.md`.
///
/// It is **not** the image the conformance assertions run against. Everything
/// above the display code is shared, and the result block is identical, but only
/// the default build is what MAME is cross-checked against.
const PROGRAM_HW: &[u8] = include_bytes!("roms/roadrunner_video_hw.bin");

/// Where the image is poked, and where the 68000 looks for its reset vectors.
const LOAD_ADDR: u32 = 0x00_0000;
/// The `p2bin -r` window, and therefore the range the program checksums.
const IMAGE_LEN: usize = 0x2000;

const MACHINE: &str = "roadrunner";

/// Frames to run before giving up. The program spends its first frame on entry
/// and the image checksum and then rides [`VB_TARGET`] vblank edges, so twice
/// that is a wide margin which still fails fast on a wedge.
const MAX_FRAMES: usize = 64;

// --- Result block, mirroring the equates in the assembly --------------------

const RES: u32 = 0x40_0000;
const R_MAGIC: u32 = RES;
const R_PHASE: u32 = RES + 2;
const R_TRAP: u32 = RES + 4;
const R_TRAPV: u32 = RES + 6;
const R_SSP: u32 = RES + 8;
const R_CKSUM: u32 = RES + 12;
const R_VBCOUNT: u32 = RES + 14;
const R_T1_BLANK: u32 = RES + 16;
const R_T1_ACTIVE: u32 = RES + 18;
const R_T1_BLANK2: u32 = RES + 20;
const R_T2_COUNT: u32 = RES + 22;
const R_T2_HELD: u32 = RES + 24;
const R_T2_VB: u32 = RES + 26;
const R_T3_POLL_A: u32 = RES + 28;
const R_T3_END_A: u32 = RES + 30;
const R_T3_POLL_B: u32 = RES + 32;
const R_T4_CNT: u32 = RES + 34;
const R_T4_FIRST: u32 = RES + 36;
const R_T5_POLL: u32 = RES + 38;
const R_TIMEOUT: u32 = RES + 40;
const RESLEN: u32 = 48;

const MAGIC: u16 = 0x5A5A;
const TRAPPED: u16 = 0xDEAD;
const IRQ3_STORM: u16 = 0xDEA3;
const FINAL_PHASE: u16 = 17;

// --- Board geometry the expectations are derived from -----------------------
//
// `atari_system1::TIMING`: 262 scanlines of 456 cycles, and `VBLANK_SCANLINE`
// is 240, so the display is active for lines 0-239 and blanked for 240-261.

/// Active scanlines per frame.
const ACTIVE_LINES: f64 = 240.0;
/// Blanked scanlines per frame (`262 - VBLANK_SCANLINE`).
const BLANK_LINES: f64 = 22.0;

/// The scanline the first motion-object timer entry targets.
const TIMER_LINE_A: f64 = 64.0;
/// ... and the second, 96 lines further down.
const TIMER_LINE_B: f64 = 160.0;
/// The scanline the picture phases perform their mid-frame writes on.
const TIMER_LINE_C: usize = 120;

// --- Synthetic graphics -----------------------------------------------------
//
// A board built with no ROM set has no tile or font graphics, so every playfield
// pixel and every motion-object pixel is pen 0 and nothing can be drawn. The
// harness therefore builds a font and a tile set of its own and installs them
// through the same `load_alpha`/`load_gfx` the ROM loader uses. They are defined
// here rather than captured, so the expected picture is derivable.
//
// The bit layouts below are the ones `atari_system1.rs` decodes with, restated:
// `ALPHA_LAYOUT` at `:86-93` and `tile_layout` at `:130-142`. Restating them is
// a coupling, and a deliberate one. Get either wrong, here or there, and the
// picture assertions fail rather than quietly drawing the wrong thing.

/// Alpha `x_offsets`, from `ALPHA_LAYOUT` (`atari_system1.rs:88`).
const ALPHA_X_OFFSETS: [usize; 8] = [0, 1, 2, 3, 8, 9, 10, 11];
/// Alpha rows are 16 bits apart and a glyph is 128 bits, i.e. 16 bytes.
const ALPHA_ROW_BITS: usize = 16;
const ALPHA_GLYPH_BYTES: usize = 16;
/// `ALPHA_TILE_COUNT` (`atari_system1.rs:94`).
const ALPHA_TILES: usize = 512;
/// `plane_offsets` is `{4, 0}`, so pen bit 0 sits 4 bits into each cell.
const ALPHA_PEN0_BIT: usize = 4;

/// Tile planes are `0x80000` **bits** apart, i.e. `0x10000` bytes
/// (`TILE_PLANES_4`, `atari_system1.rs:123`).
const TILE_PLANE_STRIDE: usize = 0x1_0000;
/// A tile is 64 bits per plane: eight rows of one byte, MSB at x 0.
const TILE_BYTES: usize = 8;
/// Enough for four planes of 4096 tiles. Reads past the end decode as pen 0
/// (`decode_gfx` bounds-checks per byte), so this only has to cover the planes
/// the pens below actually use.
const TILE_ROM_LEN: usize = 3 * TILE_PLANE_STRIDE + 4096 * TILE_BYTES;

/// 8x8 glyphs, `#` for pen 1 and anything else transparent. Index is the alpha
/// code the ROM writes; 0 is blank, and is also what the alpha layer is cleared
/// to.
const GLYPHS: [[&str; 8]; 8] = [
    [
        "........", "........", "........", "........", "........", "........", "........",
        "........",
    ],
    [
        ".####...", ".#...#..", ".#...#..", ".####...", ".#..#...", ".#...#..", ".#...#..",
        "........",
    ], // R
    [
        "..###...", ".#...#..", ".#...#..", ".#...#..", ".#...#..", ".#...#..", "..###...",
        "........",
    ], // O
    [
        "..###...", ".#...#..", ".#...#..", ".#####..", ".#...#..", ".#...#..", ".#...#..",
        "........",
    ], // A
    [
        ".####...", ".#...#..", ".#...#..", ".#...#..", ".#...#..", ".#...#..", ".####...",
        "........",
    ], // D
    [
        ".#...#..", ".#...#..", ".#...#..", ".#...#..", ".#...#..", ".#...#..", "..###...",
        "........",
    ], // U
    [
        ".#...#..", ".##..#..", ".#.#.#..", ".#.#.#..", ".#..##..", ".#...#..", ".#...#..",
        "........",
    ], // N
    [
        ".#####..", ".#......", ".#......", ".####...", ".#......", ".#......", ".#####..",
        "........",
    ], // E
];

/// The alpha font ROM: [`GLYPHS`] encoded into `ALPHA_LAYOUT`'s bit order.
fn font_rom() -> Vec<u8> {
    let mut rom = vec![0u8; ALPHA_TILES * ALPHA_GLYPH_BYTES];
    for (code, glyph) in GLYPHS.iter().enumerate() {
        for (y, row) in glyph.iter().enumerate() {
            for (x, c) in row.chars().take(8).enumerate() {
                if c != '#' {
                    continue;
                }
                let bit = code * ALPHA_GLYPH_BYTES * 8
                    + y * ALPHA_ROW_BITS
                    + ALPHA_X_OFFSETS[x]
                    + ALPHA_PEN0_BIT;
                rom[bit / 8] |= 0x80 >> (bit % 8);
            }
        }
    }
    rom
}

/// The playfield and motion-object tile ROM.
///
/// Tiles 1 to 4 are solid blocks of pen N. **Tile 5 is deliberately asymmetric**:
/// pen 1 across its left four columns and pen 2 across its right four. A solid
/// tile is its own mirror image, so nothing built from tiles 1 to 4 can say
/// anything about horizontal flip; tile 5 swaps its halves when mirrored and is
/// the only reason the flip assertions can fail.
fn tile_rom() -> Vec<u8> {
    let mut rom = vec![0u8; TILE_ROM_LEN];
    let plane_rows = |rom: &mut Vec<u8>, tile: usize, plane: usize, byte: u8| {
        let base = plane * TILE_PLANE_STRIDE + tile * TILE_BYTES;
        rom[base..base + TILE_BYTES].fill(byte);
    };
    for tile in 1..=4usize {
        for plane in 0..4 {
            if tile & (1 << plane) != 0 {
                plane_rows(&mut rom, tile, plane, 0xFF);
            }
        }
    }
    // A row byte is MSB-first across x, so 0xF0 is x 0-3 and 0x0F is x 4-7.
    plane_rows(&mut rom, 5, 0, 0xF0); // pen bit 0 on the left half
    plane_rows(&mut rom, 5, 1, 0x0F); // pen bit 1 on the right half

    // Tile 6 is the other axis: pen 1 across its top four rows and pen 2 across
    // its bottom four, so a vertically mirrored copy is visibly upside down.
    // Nothing on this board can produce one, and that is what it is here to pin.
    for row in 0..8 {
        let plane = usize::from(row >= 4);
        rom[plane * TILE_PLANE_STRIDE + 6 * TILE_BYTES + row] = 0xFF;
    }
    rom
}

/// The two mapping PROMs, as one 1 KB image: playfield `prom1` at `0x000` and
/// `prom2` at `0x200`, motion objects at `0x100` and `0x300`
/// (`build_tile_gfx`, `atari_system1.rs:229-267`).
///
/// Every entry is the same: `prom1` `0x00` leaves the active-low bank-1 select
/// asserted and the tile offset at zero, and `prom2` `0x0F` leaves the
/// plane-4 enable clear (so 4bpp) with the negative-logic colour mask all ones,
/// which is colour 0. So both layers land in colour 0 and the palette indices
/// are `0x100 + pen` for a sprite and `0x200 + pen` for the playfield.
fn prom() -> Vec<u8> {
    let mut prom = vec![0u8; 0x400];
    prom[0x200..0x400].fill(0x0F);
    prom
}

/// Vector 0 of the image: the supervisor stack pointer `cpu.reset` fetches
/// through the bus, parked in work RAM well clear of the result block.
const STACK_TOP: u32 = 0x40_1F00;

/// Vblank edges the program rides before declaring itself done. Double the
/// board's 8-frame watchdog timeout, on purpose.
const VB_TARGET: u16 = 16;

// --- Harness ----------------------------------------------------------------

/// The first picture phase; phases [`FIRST_SHOT_PHASE`] to 14 are captured.
const FIRST_SHOT_PHASE: u16 = 11;
const SHOT_COUNT: usize = 6;

struct Run {
    results: Vec<u8>,
    frames: usize,
    /// The frames in which `R_PHASE` first read 3 and first read 4: the first
    /// vblank edge of the watchdog ride, and its last.
    ///
    /// The **span** between them is the assertion, not either one on its own.
    /// Pinning the absolute frame of the second was tried first and encoded
    /// something that is not a property of the board at all: how long the
    /// program's entry sequence happens to take before it starts riding. Adding
    /// work to entry broke it, which is exactly what it should not do.
    ride_first: Option<usize>,
    ride_last: Option<usize>,
    /// One frame captured per picture phase, in phase order.
    shots: [Option<Shot>; SHOT_COUNT],
}

struct Shot {
    w: usize,
    rgb: Vec<u8>,
}

impl Shot {
    fn pixel(&self, x: usize, y: usize) -> (u8, u8, u8) {
        let i = (y * self.w + x) * 3;
        (self.rgb[i], self.rgb[i + 1], self.rgb[i + 2])
    }
}

fn peek(m: &dyn FrontendMachine, addr: u32) -> u8 {
    m.debug_bus()
        .expect("machine exposes a debug bus")
        .read(0, addr)
        .unwrap_or_else(|| panic!("{addr:#08X} is not readable through the debug bus"))
}

fn render(m: &mut dyn FrontendMachine) -> Shot {
    let (w, h) = m.display_size();
    let mut rgb = vec![0u8; w as usize * h as usize * 3];
    m.render_frame(&mut rgb);
    Shot { w: w as usize, rgb }
}

/// Build the machine, install the synthetic graphics, poke the program, run.
///
/// **Built directly rather than through `MachineEntry::create_bare`**, which is
/// what the signal-only version of this file used. The picture phases need tile
/// and font graphics, and a bare board has none: `PlayfieldGfx::empty` leaves one
/// blank placeholder bank, so every playfield and sprite pixel decodes to pen 0
/// and the compositor has nothing to draw. `load_alpha` and `load_gfx` are the
/// same entry points the real ROM loader uses, so the graphics go in the way a
/// cartridge's would. Still no arcade ROMs, still CI-safe.
fn run() -> Run {
    // The registry lookup is kept even though the machine is built by hand: it
    // is what fails if the name this file is about stops being registered.
    registry::find(MACHINE).unwrap_or_else(|| panic!("{MACHINE} is not registered"));

    let mut sys = RoadRunnerSystem::new();
    sys.board.load_alpha(&font_rom());
    sys.board.load_gfx(&prom(), &tile_rom());
    let mut m: Box<dyn FrontendMachine> = Box::new(sys);

    // The 68000 fetches the supervisor stack pointer from 0 and the program
    // counter from 4 through the bus, so the reset inside here picks up the
    // vectors the image just installed.
    common::load_and_reset(&mut *m, MACHINE, PROGRAM, LOAD_ADDR);

    let mut frames = 0;
    let mut ride_first = None;
    let mut ride_last = None;
    let mut shots: [Option<Shot>; SHOT_COUNT] = std::array::from_fn(|_| None);
    for _ in 0..MAX_FRAMES {
        m.run_frame();
        frames += 1;
        let phase = word(&*m, R_PHASE);
        if ride_first.is_none() && phase >= 3 {
            ride_first = Some(frames);
        }
        if ride_last.is_none() && phase >= 4 {
            ride_last = Some(frames);
        }
        // Each picture phase is published at the vblank edge of the frame it
        // describes and is the last thing written in that frame, so the frame
        // that just ended is the one to capture. The program holds phase 14 for
        // a whole frame before publishing 15 for exactly this reason.
        if (FIRST_SHOT_PHASE..FIRST_SHOT_PHASE + SHOT_COUNT as u16).contains(&phase) {
            let slot = (phase - FIRST_SHOT_PHASE) as usize;
            if shots[slot].is_none() {
                shots[slot] = Some(render(&mut *m));
            }
        }
        if word(&*m, R_MAGIC) == MAGIC {
            break;
        }
    }

    let results = (0..RESLEN).map(|i| peek(&*m, RES + i)).collect();
    Run {
        results,
        frames,
        ride_first,
        ride_last,
        shots,
    }
}

fn word(m: &dyn FrontendMachine, addr: u32) -> u16 {
    u16::from_be_bytes([peek(m, addr), peek(m, addr + 1)])
}

impl Run {
    fn word(&self, addr: u32) -> u16 {
        let o = (addr - RES) as usize;
        u16::from_be_bytes([self.results[o], self.results[o + 1]])
    }

    fn long(&self, addr: u32) -> u32 {
        ((self.word(addr) as u32) << 16) | self.word(addr + 2) as u32
    }

    /// Fail loudly and early if the program never finished, and say why.
    ///
    /// A zero result block is a wedge, not a pass. `R_PHASE` says how far the
    /// program got and `R_TRAP` says whether an exception is the reason, which
    /// is the difference between "the loader never worked" and "the program ran
    /// and then fell over", and those two want completely different next steps.
    fn assert_completed(&self) {
        // Checked before the magic word, because a stall is what the magic
        // word's absence would otherwise be blamed on. The program bounds every
        // wait and parks itself here rather than spinning until the watchdog
        // reboots it, which is what makes R_PHASE name the stage that stalled
        // instead of whatever the restarted run reached.
        match self.word(R_TIMEOUT) {
            0 => {}
            TRAPPED => panic!(
                "a wait gave up in phase {}: the signal it was polling for never \
                 arrived, or never went away again. This is a stalled stage, not \
                 a wrong number, so look at what phase {} waits on.",
                self.word(R_PHASE),
                self.word(R_PHASE)
            ),
            IRQ3_STORM => panic!(
                "IRQ3 fired more times in phase {} than a one-scanline pulse can: \
                 nothing acks it, so a level held longer than its line traps the \
                 CPU in its own handler. The interrupt is not being released at \
                 the line boundary.",
                self.word(R_PHASE)
            ),
            other => panic!("unknown stall marker {other:#06X} in the result block"),
        }
        if self.word(R_TRAP) == TRAPPED {
            panic!(
                "the conformance program took a stray exception at phase {}: \
                 the 68010 frame's vector-offset word was {:#06X} (vector {}). \
                 Every vector but reset points at the handler that recorded this.",
                self.word(R_PHASE),
                self.word(R_TRAPV),
                self.word(R_TRAPV) / 4
            );
        }
        assert_eq!(
            self.word(R_MAGIC),
            MAGIC,
            "the conformance program did not finish in {} frames (reached phase \
             {}, expected {FINAL_PHASE}). A zero result block is a wedge, not a \
             pass; phase 0 means it never executed at all, and anything past 3 \
             with a low R_VBCOUNT ({}) means the watchdog rebooted it.",
            self.frames,
            self.word(R_PHASE),
            self.word(R_VBCOUNT)
        );
        assert_eq!(self.word(R_PHASE), FINAL_PHASE, "phase mismatch");
    }
}

// ---------------------------------------------------------------------------
// The loader
// ---------------------------------------------------------------------------

/// A 68000 program executes out of poked ROM on a machine with no arcade ROMs.
///
/// The precondition for everything below and the whole point of this step: the
/// Williams loading mechanism rests on `AddressSpace16` and an M6809, and until
/// this passed, the rest of the epic was speculation.
#[test]
fn the_conformance_program_runs_to_completion() {
    run().assert_completed();
}

/// `cpu.reset` fetched the supervisor stack pointer out of the poked image.
///
/// The program records `A7` before touching it. The program counter half of the
/// reset fetch is self-evident from the program running at all; this is the
/// other half, and it fails rather than wanders if vector 0 did not arrive.
#[test]
fn the_reset_vectors_come_from_the_poked_image() {
    let r = run();
    r.assert_completed();
    assert_eq!(
        r.long(R_SSP),
        STACK_TOP,
        "the stack pointer the CPU started with should be vector 0 of the image"
    );
}

/// The CPU reads the whole 8 KB image back through the bus it actually drives.
///
/// The poke went in through the debug bus, which is not the bus the program
/// runs on. This is the assertion that every byte arrived at the right address:
/// the program sums 4096 big-endian words with 16-bit wraparound and the test
/// sums the committed file the same way. A load at the wrong offset, a short
/// image, or a poke that silently dropped `ReadOnly` writes all move it.
///
/// The image is padded with `$A5` rather than zero precisely so this stays a
/// real check: a ROM-less board's program ROM is already zero-filled, so with a
/// zero pad a truncated load would sum to the same value as a complete one. It
/// did, when this was first written with `-l 0x00`.
#[test]
fn the_whole_image_reads_back_through_the_cpu_bus() {
    let expected = PROGRAM
        .as_chunks::<2>()
        .0
        .iter()
        .fold(0u16, |acc, w| acc.wrapping_add(u16::from_be_bytes(*w)));
    let r = run();
    r.assert_completed();
    assert_eq!(
        r.word(R_CKSUM),
        expected,
        "the CPU's checksum of 000000-001FFF should match the committed image"
    );
}

/// The program rides twice the watchdog's timeout without being rebooted.
///
/// `RoadRunnerSystem::run_frame` resets the machine after 8 frames with no write
/// to `880001`. A reboot re-enters at the reset vector, which clears the result
/// block, so the count cannot creep past 8 unless every strobe landed: delete
/// `PetDog` from the vblank loop and this reads back somewhere below 8 with the
/// magic word absent, which is the failure the design doc records.
///
/// The frame count is asserted alongside it because the count alone would also
/// be satisfied by a poll loop that saw 16 edges inside one frame. One edge per
/// frame is the property; the total is only the symptom.
#[test]
fn the_program_outlives_the_watchdog() {
    let r = run();
    r.assert_completed();
    assert_eq!(
        r.word(R_VBCOUNT),
        VB_TARGET,
        "vblank edges observed; the watchdog reboots at 8 frames, so anything \
         short of this means a strobe was missed"
    );
    let (first, last) = (
        r.ride_first.expect("the ride's first edge was never seen"),
        r.ride_last.expect("the ride's last edge was never seen"),
    );
    assert_eq!(
        last - first,
        VB_TARGET as usize - 1,
        "one vblank edge per frame: the ride's first edge landed in frame \
         {first} and its {VB_TARGET}th in frame {last}, spanning {} frames \
         rather than {}. More means an edge was missed, fewer means the edge \
         detector is retriggering inside one blank. The span is what is pinned \
         and not the absolute frames, because how long the program's entry \
         sequence takes before it starts riding is not a property of the board.",
        last - first,
        VB_TARGET - 1
    );
}

// ---------------------------------------------------------------------------
// The video signals the CPU can observe
//
// Every position below is a count of iterations of one shared poll loop, and
// every expectation is that count divided by iterations-per-line, which the
// program measures in the same run (T1's active dwell over 240 lines). There is
// no cycle count and no fitted constant anywhere in this section: a machine
// running at a different rate, or a poll loop of a different length, cancels.
// ---------------------------------------------------------------------------

/// Iterations of the shared poll loop per scanline, from T1's own calibration.
fn iters_per_line(r: &Run) -> f64 {
    let active = r.word(R_T1_ACTIVE) as f64;
    assert!(
        active > 100.0,
        "the calibration dwell is {active} iterations, far too short to divide by"
    );
    active / ACTIVE_LINES
}

/// The VBLANK level at `F60000` bit 4 blanks 22 of the frame's 262 lines.
///
/// `TIMING` gives 262 scanlines and `VBLANK_SCANLINE` is 240, so the display is
/// active for lines 0-239 and blanked for 240-261. The active dwell defines
/// iterations-per-line, so the *assertion* is on the blank: 22 lines of it.
///
/// The blank is measured twice, a frame apart, because a ratio that comes out
/// right once can come out right by accident. Both readings must agree.
#[test]
fn vblank_blanks_twenty_two_of_the_frames_lines() {
    let r = run();
    r.assert_completed();
    let ipl = iters_per_line(&r);

    let blank = r.word(R_T1_BLANK) as f64 / ipl;
    assert!(
        (blank - BLANK_LINES).abs() < 1.0,
        "VBLANK is asserted for {blank:.2} scanlines; 262 total less \
         VBLANK_SCANLINE 240 derives {BLANK_LINES}"
    );
    // The loop samples the beam asynchronously, so two readings of the same
    // interval can differ by the one sample that straddles its edge, and no
    // more. Requiring them to be identical was tried first and held only by
    // coincidence of the loop period at the time.
    let drift = r.word(R_T1_BLANK) as i32 - r.word(R_T1_BLANK2) as i32;
    assert!(
        drift.abs() <= 1,
        "the same blank measured a frame later read {} against {}, {drift} \
         samples apart. One sample of slack is the polling; more is the signal \
         moving.",
        r.word(R_T1_BLANK),
        r.word(R_T1_BLANK2)
    );
}

/// IRQ4 fires once a frame, during the blank, and is held until `8A0001` acks it.
///
/// Two frames that differ only in whether the handler acks on its first entry.
/// With an immediate ack the level drops and the handler runs once. With the ack
/// deferred by one entry the level is still asserted when RTE lowers the mask,
/// so the handler is re-entered at once and runs twice.
///
/// Both halves are needed. A count of 1 alone is also produced by an
/// edge-triggered interrupt that no ack could hold, and a count of 2 alone says
/// nothing about the ack working; it is the pair that pins `8A0001` as the thing
/// that clears the latch.
#[test]
fn the_vblank_interrupt_is_held_until_it_is_acked() {
    let r = run();
    r.assert_completed();
    assert_eq!(
        r.word(R_T2_COUNT),
        1,
        "IRQ4 entries in one frame with an immediate ack"
    );
    assert_eq!(
        r.word(R_T2_HELD),
        2,
        "IRQ4 entries in one frame with the ack deferred by one entry. A count \
         of 1 here means the level is not held, so nothing needs 8A0001."
    );
    assert_eq!(
        r.word(R_T2_VB),
        1,
        "the VBLANK line should still be asserted inside the IRQ4 handler: the \
         interrupt is raised at scanline 240, which is the first blanked line"
    );
}

/// A motion-object timer entry raises IRQ3 at the scanline the program picks.
///
/// Entry 0 of the sprite list is flagged `$FFFF` in word 1, which makes it a
/// timer rather than a sprite. The band is
/// `(256 - (word0 >> 5) - vsize * 8 - 1) & 0x1FF`, so with `vsize` 1 the program
/// writes `(247 - line) << 5` and names the line directly. The assertion is
/// against that line, not against what the board computes.
///
/// Measured from the vblank edge at scanline 240, so a timer at line L is
/// `22 + L` lines away.
///
/// **Two placements, and that is the point.** One placement is satisfied by an
/// interrupt hard-wired to a fixed scanline that never reads the list at all,
/// which is exactly the wrong thing to pin. The second is 96 lines away and the
/// interrupt has to move the whole way with it.
#[test]
fn a_motion_object_timer_places_irq3_on_the_scanline_it_names() {
    let r = run();
    r.assert_completed();
    let ipl = iters_per_line(&r);

    let a = r.word(R_T3_POLL_A) as f64 / ipl;
    let b = r.word(R_T3_POLL_B) as f64 / ipl;
    assert!(
        (a - (BLANK_LINES + TIMER_LINE_A)).abs() < 1.0,
        "the timer named line {TIMER_LINE_A}, which is {} lines past the vblank \
         edge, but IRQ3 asserted {a:.2} lines past it",
        BLANK_LINES + TIMER_LINE_A
    );
    assert!(
        (b - (BLANK_LINES + TIMER_LINE_B)).abs() < 1.0,
        "the timer named line {TIMER_LINE_B}, which is {} lines past the vblank \
         edge, but IRQ3 asserted {b:.2} lines past it",
        BLANK_LINES + TIMER_LINE_B
    );
    assert!(
        (b - a - (TIMER_LINE_B - TIMER_LINE_A)).abs() < 1.0,
        "moving the timer entry {} lines down moved IRQ3 by {:.2} lines. An \
         interrupt anchored to a fixed scanline would not move at all.",
        TIMER_LINE_B - TIMER_LINE_A,
        b - a
    );
}

/// IRQ3 is a pulse one scanline wide, not a level that latches.
///
/// Measured as the span between the poll loop first seeing `2E0000` bit 7 set
/// and first seeing it clear again. It reads a little **under** one line, and
/// systematically so: the `rts`/`bsr` between the two loops is time that passes
/// without the counter advancing, worth about one and a half iterations out of
/// the eleven a line contains. The band is wide enough to absorb that and still
/// separate one line from two, and from the 240 a latched level would give.
#[test]
fn the_scanline_interrupt_lasts_one_scanline() {
    let r = run();
    r.assert_completed();
    let ipl = iters_per_line(&r);
    let width = (r.word(R_T3_END_A) - r.word(R_T3_POLL_A)) as f64 / ipl;
    assert!(
        (0.5..1.5).contains(&width),
        "IRQ3 stayed asserted for {width:.2} scanlines. A latched level would \
         read as the rest of the frame; a width near zero would mean the poll \
         loop is outrunning the pulse."
    );
}

/// The interrupt path and the poll path see the same pulse in the same place.
///
/// The two cannot be measured in one frame. IRQ3 is a level held for a scanline
/// that nothing acknowledges, so RTE lowers the mask back into a still-asserted
/// interrupt and the handler is re-entered before the interrupted loop advances
/// a single iteration; with the mask down the poll loop gets **no** iterations
/// during the one line it is trying to observe. So the program takes a frame
/// each, and agreeing across the two is the check that the level at `2E0000`
/// bit 7 and the autovector at level 3 are one signal rather than two.
///
/// The entry count is asserted only as "more than one", which is what a level
/// with no ack and a handler far shorter than a scanline has to produce, and is
/// the same distinction IRQ4's count of exactly 1 makes from the other side. Its
/// exact value is a function of this handler's length and is not a property of
/// the board, so it is not pinned.
#[test]
fn irq3_arrives_where_the_status_bit_says_it_does() {
    let r = run();
    r.assert_completed();
    let ipl = iters_per_line(&r);

    assert!(
        r.word(R_T4_CNT) > 1,
        "the IRQ3 handler was entered {} times in a frame. Nothing acks IRQ3, so \
         a level held for a whole scanline must re-enter a handler this short.",
        r.word(R_T4_CNT)
    );
    let irq = r.word(R_T4_FIRST) as f64 / ipl;
    let poll = r.word(R_T3_POLL_A) as f64 / ipl;
    assert!(
        (irq - poll).abs() < 1.0,
        "the level at 2E0000 asserted {poll:.2} lines past the vblank edge and \
         the level-3 autovector was taken at {irq:.2}. They are supposed to be \
         the same signal."
    );
}

/// The display list is read live, so a timer written mid-frame fires that frame.
///
/// `timer_irq_at_scanline` walks the live sprite RAM while the compositor
/// renders from `mo_shadow`, a copy taken at the start of vblank. So a timer
/// entry written part way down a frame moves the interrupt in that frame and
/// the picture only in the next one. This is the interrupt half of that
/// asymmetry; the picture half needs a framebuffer.
///
/// No timing constant is involved in placing the write: the line-64 interrupt is
/// itself the trigger. When it arrives, entry 1 becomes a timer at line 160, and
/// the second assertion has to appear 96 lines later in the same frame, at the
/// same place a timer installed before the frame started would have put it.
#[test]
fn a_timer_written_mid_frame_moves_the_interrupt_in_that_frame() {
    let r = run();
    r.assert_completed();
    let ipl = iters_per_line(&r);
    let live = r.word(R_T5_POLL) as f64 / ipl;
    assert!(
        (live - (BLANK_LINES + TIMER_LINE_B)).abs() < 1.0,
        "a timer entry installed at line {TIMER_LINE_A} of this frame, naming \
         line {TIMER_LINE_B}, fired {live:.2} lines past the vblank edge; the \
         list is read live, so it should fire at {}",
        BLANK_LINES + TIMER_LINE_B
    );
    let pre = r.word(R_T3_POLL_B) as f64 / ipl;
    assert!(
        (live - pre).abs() < 1.0,
        "the same line reached {pre:.2} lines in when the timer was installed \
         before the frame and {live:.2} when installed during it. A list latched \
         at the frame boundary would put the mid-frame one a whole frame later."
    );
}

// ---------------------------------------------------------------------------
// The picture
//
// Colours are IRGB-4444 at full intensity, which `irgb4444_to_rgb` resolves as
// (15 * 255) >> 8 = 254 rather than 255.
// ---------------------------------------------------------------------------

const RED: (u8, u8, u8) = (254, 0, 0);
const GREEN: (u8, u8, u8) = (0, 254, 0);
const BLUE: (u8, u8, u8) = (0, 0, 254);
const WHITE: (u8, u8, u8) = (254, 254, 254);

/// A screen column clear of the text and the sprite, inside the playfield cell
/// column the T7 writes land in.
const PROBE_X: usize = 34;
/// Screen row of the T7 cell that is above the beam at the moment of the write.
const T7_ABOVE_Y: usize = 50;
/// ... and of the one below it.
const T7_BELOW_Y: usize = 202;

fn shot(r: &Run, phase: u16) -> &Shot {
    r.shots[(phase - FIRST_SHOT_PHASE) as usize]
        .as_ref()
        .unwrap_or_else(|| panic!("no frame was captured at phase {phase}"))
}

/// All three layers composite, on a board with no arcade ROMs.
///
/// This is the assertion that the picture the two tests below are about is
/// actually being drawn, rather than the two of them agreeing about a black
/// screen. It also pins one thing from each layer's own path: the playfield's
/// PROM lookup and palette bank, the motion object's link walk and its per-row
/// tile stepping, and the alpha layer's glyph decode and transparent pen 0.
#[test]
fn the_program_draws_a_picture_through_all_three_layers() {
    let r = run();
    r.assert_completed();
    let s = shot(&r, 11);

    assert_eq!(
        s.pixel(PROBE_X, 100),
        RED,
        "the playfield is filled with tile 1, which is solid pen 1, and pen 1 is \
         red. Black here means the synthetic tile ROM decoded to pen 0."
    );

    // The sprite is four tiles tall at (160, 80), stepping tile codes 1 to 4, so
    // each 8-row band is a different pen and a different palette entry.
    for (y, expected, band) in [(84, WHITE, 1), (92, BLUE, 2), (100, GREEN, 3)] {
        assert_eq!(
            s.pixel(163, y),
            expected,
            "screen row {y} is the sprite's tile-{band} band"
        );
    }

    // 'R' of the text at alpha cell (2, 8): screen row 16 is its top bar,
    // ".####...", so x 64 is background showing through and 65 is the glyph.
    assert_eq!(
        s.pixel(65, 16),
        WHITE,
        "the top bar of the first glyph should be alpha pen 1"
    );
    assert_eq!(
        s.pixel(64, 16),
        RED,
        "pen 0 of a glyph is transparent, so the playfield shows through it"
    );
}

// ---------------------------------------------------------------------------
// The two assertions that were held as a ratchet, now collected
// ---------------------------------------------------------------------------

/// **These two tests were written in advance to assert behaviour that was WRONG
/// on purpose, and they have been rewritten to the real expectation.**
///
/// Road Runner used to be one of the render-once machines in
/// `docs/designs/raster-sampling-fidelity.md`: `AtariSystem1Board::render`
/// composited the whole frame at the frame boundary out of whatever state the
/// board held at that moment. So a palette entry changed part way down a frame
/// recoloured the entire picture, and a playfield cell written part way down a
/// frame appeared everywhere at once, including in rows the beam drew long
/// before the write.
///
/// Hardware does neither, and now neither does this board: W4 landed on
/// `atari_system1` and every row is composited at its own scanline boundary out
/// of live state. The rows already scanned out keep the old colour and the old
/// contents; only the rows below the beam take the change.
///
/// The ratchet fired exactly as designed. Before the rewrite below, the first of
/// these reported "121 rows kept the red they were drawn with and 119 came out
/// green" and the second reported "screen row 50 is RED", which are the two
/// correct answers stated in the messages the tests carried. Both are now
/// asserted positively, so they discriminate in the other direction: a
/// regression back to whole-frame compositing turns them red again.
/// T6, the palette split.
///
/// The playfield is uniformly pen 1 and pen 1 is red. At scanline 120, named by
/// the motion-object timer interrupt rather than by counting cycles, pen 1
/// becomes green.
///
/// The rows above the write keep the red they were drawn with and the rows below
/// come out green, with exactly one transition, within a row or two of the line
/// the interrupt named. The palette is read where each row resolves, so this is
/// the whole of the mechanism.
#[test]
fn a_mid_frame_palette_write_splits_the_picture_at_the_beam() {
    let r = run();
    r.assert_completed();
    let s = shot(&r, 12);

    let reds = (0..240).filter(|&y| s.pixel(PROBE_X, y) == RED).count();
    let greens = (0..240).filter(|&y| s.pixel(PROBE_X, y) == GREEN).count();

    // Ordered so the diagnosis is right in both directions: no green means the
    // write never landed (a broken fixture), no red means the board went back
    // to reading the palette once for the whole frame.
    assert!(
        greens > 0,
        "no row is green, so the mid-frame palette write never landed at all. \
         That is a broken fixture rather than a rendering-model question."
    );
    assert!(
        reds > 0,
        "no row kept its red, so the palette is being read once for the whole \
         frame again rather than as the beam passes."
    );
    assert_eq!(
        reds + greens,
        240,
        "every row is one colour or the other: {reds} red, {greens} green"
    );

    // One transition, at the line the timer interrupt named. The band is two
    // lines wide because the interrupt names the line and the handler's write
    // lands a little after it.
    let first_green = (0..240).find(|&y| s.pixel(PROBE_X, y) == GREEN).unwrap();
    assert!(
        (TIMER_LINE_C - 1..=TIMER_LINE_C + 2).contains(&first_green),
        "the split lands at the scanline the timer named: first green row is \
         {first_green}, timer line is {TIMER_LINE_C}"
    );
    assert!(
        (0..first_green).all(|y| s.pixel(PROBE_X, y) == RED),
        "every row above the split kept its red"
    );
    assert!(
        (first_green..240).all(|y| s.pixel(PROBE_X, y) == GREEN),
        "every row below the split took the new colour: exactly one transition"
    );
}

/// T7, the beam has already passed.
///
/// At scanline 120, again named by the timer interrupt, two playfield cells
/// become pen 2, which is green: one covering screen rows 48-55, drawn long
/// before, and one covering 200-207, not yet reached.
///
/// In the frame of the write only the lower row changes; on the next frame both
/// have. Get the render order wrong in either direction and one of the two
/// captures is wrong, which is what makes this discriminate rather than merely
/// observe.
#[test]
fn a_mid_frame_playfield_write_spares_the_rows_the_beam_already_drew() {
    let r = run();
    r.assert_completed();

    let during = shot(&r, 13);
    assert_eq!(
        during.pixel(PROBE_X, T7_BELOW_Y),
        GREEN,
        "screen row {T7_BELOW_Y} was written before the beam reached it, so it \
         must show the change on this frame. Red here means the write never \
         landed."
    );
    assert_eq!(
        during.pixel(PROBE_X, T7_ABOVE_Y),
        RED,
        "screen row {T7_ABOVE_Y} was drawn long before the write, so this frame \
         must keep what the beam drew. Green here means the board is compositing \
         the whole frame at the boundary again."
    );

    // What separates "the write landed late" from "the write never landed".
    let after = shot(&r, 14);
    for y in [T7_ABOVE_Y, T7_BELOW_Y] {
        assert_eq!(
            after.pixel(PROBE_X, y),
            GREEN,
            "on the frame after the write, screen row {y} must show it"
        );
    }
}

// ---------------------------------------------------------------------------
// The rest of the compositor
//
// Phase 15 draws every path the picture above leaves out, in bands that do not
// overlap so one capture covers all of them. Nothing here is about *when* the
// board draws, so none of it is affected by the whole-frame model and none of it
// is held as a defect.
// ---------------------------------------------------------------------------

const YELLOW: (u8, u8, u8) = (254, 254, 0);
const MAGENTA: (u8, u8, u8) = (254, 0, 254);

/// Horizontal flip, on a motion object and on a playfield cell.
///
/// Tile 5 is pen 1 across its left four columns and pen 2 across its right four,
/// so mirroring it swaps the halves. Solid tiles cannot show this at all: a
/// block of one pen is its own mirror image, which is why the first picture had
/// nothing to say about flip and why this tile exists.
///
/// The sprite pens resolve through the motion-object palette bank
/// (`0x100 + pen`) and the playfield pens through its own (`0x200 + pen`), so
/// the two rows below are also checking that a mirrored tile still lands in the
/// right bank.
#[test]
fn a_mirrored_tile_swaps_its_halves_on_both_layers() {
    let r = run();
    r.assert_completed();
    let s = shot(&r, 15);

    // Motion objects at y 40-47: (40, 40) plain, (56, 40) mirrored.
    assert_eq!(
        s.pixel(41, 43),
        WHITE,
        "sprite, unmirrored, left half is pen 1"
    );
    assert_eq!(
        s.pixel(45, 43),
        BLUE,
        "sprite, unmirrored, right half is pen 2"
    );
    assert_eq!(
        s.pixel(57, 43),
        BLUE,
        "sprite, MIRRORED: the left half should now be the tile's right, pen 2. \
         White here means word0 bit 15 did nothing."
    );
    assert_eq!(
        s.pixel(61, 43),
        WHITE,
        "sprite, mirrored, right half is pen 1"
    );

    // Playfield cells at y 160-167: col 2 plain, col 3 mirrored.
    assert_eq!(
        s.pixel(17, 163),
        RED,
        "cell, unmirrored, left half is pen 1"
    );
    assert_eq!(
        s.pixel(21, 163),
        GREEN,
        "cell, unmirrored, right half is pen 2"
    );
    assert_eq!(
        s.pixel(25, 163),
        GREEN,
        "cell, MIRRORED: the left half should now be the tile's right, pen 2. \
         Red here means the cell's bit 15 did nothing."
    );
    assert_eq!(s.pixel(29, 163), RED, "cell, mirrored, right half is pen 1");
}

/// A high-priority sprite blends through the translucent bank instead of drawing.
///
/// The merge does not put a high-priority sprite's own colour on the screen. It
/// resolves the pixel to `0x300 + (playfield pen << 4) + sprite pen`, so the
/// result depends on **both** layers: a pen-2 sprite over the pen-1 background is
/// entry `0x312`, which the program paints yellow and which neither layer's own
/// palette contains.
///
/// Beside it, the one pen the merge excludes: a high-priority sprite pixel whose
/// pen is 1 draws nothing at all and the playfield shows through unchanged.
#[test]
fn a_high_priority_sprite_blends_through_the_translucent_bank() {
    let r = run();
    r.assert_completed();
    let s = shot(&r, 15);

    assert_eq!(
        s.pixel(44, 63),
        YELLOW,
        "a high-priority pen-2 sprite over playfield pen 1 resolves to palette \
         entry 0x312, not to the sprite's own colour. Blue here means it drew \
         itself; red means it did not draw at all."
    );
    assert_eq!(
        s.pixel(60, 63),
        RED,
        "a high-priority sprite pixel whose pen is 1 is the case the merge \
         excludes: it must leave the playfield alone"
    );
}

/// The `840000` mask lets the playfield stand in front of a low-priority sprite.
///
/// Two identical low-priority sprites of the same tile, differing only in what
/// is behind them. `840000` bit 2 says the playfield wins for colour-0 pen 2, so
/// the sprite over the pen-2 cell loses and the one over the pen-1 background
/// draws normally.
///
/// Both halves are needed: a board that ignored the mask entirely would draw
/// both, and one that dropped every low-priority sprite would draw neither.
#[test]
fn the_priority_mask_puts_chosen_playfield_pens_in_front_of_sprites() {
    let r = run();
    r.assert_completed();
    let s = shot(&r, 15);

    assert_eq!(
        s.pixel(44, 83),
        WHITE,
        "playfield pen 1 is not in the 840000 mask, so the sprite draws over it"
    );
    assert_eq!(
        s.pixel(60, 83),
        GREEN,
        "the same sprite over playfield pen 2, which IS in the mask, must lose to \
         it. White here means the mask was not consulted."
    );
}

/// The alpha layer's force-opaque bit and its colour field.
///
/// The cell's glyph is code 0, which is blank, so every one of its pens is 0 and
/// a normal cell would draw nothing. Bit 13 forces it opaque anyway, and the
/// colour field picks the palette entry: `colour * 4 + pen`, which for colour 1
/// and pen 0 is entry 4.
///
/// So this fails if the opaque bit is ignored (the playfield shows through), and
/// separately if the colour field is (entry 0 rather than 4).
#[test]
fn a_force_opaque_alpha_cell_paints_its_colour_over_a_blank_glyph() {
    let r = run();
    r.assert_completed();
    let s = shot(&r, 15);

    assert_eq!(
        s.pixel(18, 179),
        MAGENTA,
        "an alpha cell with bit 13 set paints palette entry colour*4 + pen even \
         where its glyph is transparent. Red means the opaque bit was ignored; \
         any other colour means the colour field was."
    );
    assert_eq!(
        s.pixel(18, 171),
        RED,
        "the row above it has no alpha cell and must be untouched, so the block \
         is one cell tall rather than the whole column"
    );
}

/// Compare two 8x8 blocks pixel for pixel, having first proved the left one is
/// not blank.
///
/// The blank check is the point. Two identical *empty* blocks compare equal, so
/// without it every "these two draw the same" assertion below would be a null
/// check comparing two silences and could never fail.
fn assert_blocks_identical(s: &Shot, a: (usize, usize), b: (usize, usize), what: &str) {
    let drawn = (0..8)
        .flat_map(|dy| (0..8).map(move |dx| (dx, dy)))
        .filter(|&(dx, dy)| s.pixel(a.0 + dx, a.1 + dy) != RED)
        .count();
    assert!(
        drawn > 4,
        "{what}: the reference block at {a:?} drew only {drawn} pixels over the \
         background, so comparing it with anything proves nothing"
    );
    for dy in 0..8 {
        for dx in 0..8 {
            assert_eq!(
                s.pixel(a.0 + dx, a.1 + dy),
                s.pixel(b.0 + dx, b.1 + dy),
                "{what}: the two blocks differ at offset ({dx}, {dy})"
            );
        }
    }
}

/// Neither the alpha layer nor a motion object can be flipped vertically, and
/// the alpha layer cannot be flipped at all.
///
/// This pins an *absence*, which is worth doing because it is the kind of thing
/// a later refactor adds by accident while generalising a tilemap. All three
/// facts are in the hardware description rather than inferred:
///
/// - The alpha layer's tile info carries no flip flag: its only flag is
///   force-opaque, which is a layer bit (`0x10`) well clear of the flip bits
///   (`0x01` and `0x02`). Bits 14 and 15 of an alpha cell word are not decoded.
/// - The playfield's flags come from cell bit 15 alone, which is `TILE_FLIPX`;
///   there is no source for `TILE_FLIPY`.
/// - The motion-object descriptor gives a horizontal-flip mask of `0x8000` in
///   word 0 and a vertical-flip mask of **zero**.
///
/// So: the same asymmetric glyph twice, once with both spare alpha bits set, and
/// the same vertically asymmetric sprite twice, once with every bit word 0 and
/// word 2 do not decode set. Both pairs must be identical, and the sprite must
/// be the right way up.
#[test]
fn nothing_on_this_board_flips_vertically_and_the_alpha_layer_not_at_all() {
    let r = run();
    r.assert_completed();
    let s = shot(&r, 15);

    // Tile 6 is pen 1 over pen 2. Upside down would be blue over white.
    assert_eq!(s.pixel(44, 122), WHITE, "sprite tile 6, top half, is pen 1");
    assert_eq!(
        s.pixel(44, 126),
        BLUE,
        "sprite tile 6, bottom half, is pen 2. Swapped with the top means \
         something is flipping vertically."
    );
    assert_blocks_identical(s, (40, 120), (56, 120), "motion object spare bits");

    assert_blocks_identical(s, (48, 192), (64, 192), "alpha cell spare bits");
}

/// Scrolling moves the playfield and leaves the other two layers where they are.
///
/// Both scrolls go to 8. The playfield map is 512 x 512 and the visible origin is
/// the scroll, so screen `(x, y)` shows map `(x + 8, y + 8)` and everything on
/// the playfield moves up and left by 8. The mirrored cell pair is what makes the
/// move unambiguous: it is the only part of the playfield that is not uniform, so
/// a shift is a change of colour rather than a change of nothing.
///
/// The alpha and motion-object layers are not scrolled by these registers, and
/// asserting they stayed put is the half that catches a scroll applied in the
/// wrong place.
#[test]
fn the_scroll_registers_move_the_playfield_and_nothing_else() {
    let r = run();
    r.assert_completed();
    let before = shot(&r, 15);
    let after = shot(&r, 16);

    // The unmirrored cell was at screen x 16-23, y 160-167; scrolled by 8 it is
    // at x 8-15, y 152-159, and its pen-1 and pen-2 halves come with it.
    assert_eq!(
        before.pixel(9, 155),
        RED,
        "before the scroll this is background"
    );
    assert_eq!(
        after.pixel(9, 155),
        RED,
        "the cell's pen-1 half should have moved here"
    );
    assert_eq!(
        after.pixel(13, 155),
        GREEN,
        "and its pen-2 half beside it. Red here means the playfield did not move."
    );
    assert_eq!(
        after.pixel(17, 155),
        GREEN,
        "the mirrored cell's left half, now pen 2, follows into the next 8 pixels"
    );

    // The layers the scroll registers do not reach.
    assert_eq!(
        after.pixel(65, 16),
        WHITE,
        "the alpha layer is drawn 1:1 from the origin and does not scroll"
    );
    assert_eq!(
        after.pixel(44, 83),
        WHITE,
        "the sprite layer has its own fixed offsets and does not scroll either"
    );
}

// ---------------------------------------------------------------------------
// The second opinion: the same binary under MAME
// ---------------------------------------------------------------------------

/// Run the identical image on MAME's Road Runner and compare the result block.
///
/// **Every expected value in this file is derived from our own board code**,
/// which makes the suite a regression guard immediately and a correctness guard
/// only once each figure has been checked against something that is not us.
/// This is that something.
///
/// The ROM was built for it. It never waits on a cycle count, and every position
/// it reports is divided by an iterations-per-line figure it measures in the
/// same run, so a CPU core with different cycle timings cancels out. That was a
/// design claim for three issues and this is the first thing to test it. The raw
/// counts differ by 3%: the shared poll loop gets 1562 iterations across the 240
/// active lines here and 1608 under MAME, because our core charges 68000 branch
/// timings on a 68010 and the loop contains one not-taken byte branch, which the
/// 68010 does in 6 cycles rather than 8 (`phosphor-emulator-zi4z`). Every derived
/// figure still lands within a tenth of a scanline, which is what the
/// calibration is for.
///
/// **What is compared and what is not.** Counts and identities are compared
/// exactly. Positions are compared in scanlines, never in iterations, because
/// the raw counts are exactly the thing the calibration exists to cancel and
/// asserting on them would be asserting that two 68000 cores have identical
/// cycle timings, which they do not and need not. `R_T4_CNT` is left out
/// entirely: it counts how many times a handler re-enters inside one scanline,
/// which is a function of how long that handler takes and is not a property of
/// the board.
///
/// **The picture is not compared, and cannot be from here.** MAME is running the
/// real graphics ROMs while this harness installs synthetic ones, so the two
/// draw different pictures from the same writes: our alpha codes come out in the
/// real motherboard font and our playfield cell resolves through the real PROM
/// to a different colour entirely. Substituting the graphics would need MAME to
/// re-decode them, and its Lua interface exposes no way to invalidate a decoded
/// tile. The script still dumps MAME's frames beside the result block, as an
/// artifact to look at rather than something asserted on.
///
/// Gated on `PHOSPHOR_MAME` the way the drift guard is gated on `PHOSPHOR_ASM`,
/// and for the same reason: with the variable set, a missing `mame` is a failure
/// rather than a skip, so this cannot quietly report green while comparing
/// nothing.
#[test]
fn mame_agrees_about_every_signal_the_rom_measures() {
    use std::path::PathBuf;
    use std::process::Command;

    let required = std::env::var_os("PHOSPHOR_MAME").is_some();
    if !required {
        eprintln!("skipping: set PHOSPHOR_MAME=1 to cross-check against MAME");
        return;
    }

    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = manifest.join("../tools/mame_roadrunner_conformance.lua");
    let image = manifest.join("tests/roms/roadrunner_video.bin");
    let roms = std::env::var("PHOSPHOR_ROMS").unwrap_or_else(|_| {
        format!(
            "{}/ws/mame-runtime/roms",
            std::env::var("HOME").unwrap_or_default()
        )
    });
    let out = std::env::temp_dir().join("phosphor_roadrunner_mame");
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).expect("create the MAME output directory");

    let status = Command::new("mame")
        .args(["roadrunn", "-rompath", &roms])
        .arg("-autoboot_script")
        .arg(&script)
        .args(["-autoboot_delay", "0"])
        // Headless and unthrottled; the script exits the machine when the
        // program finishes, and -str is only a backstop if it never does.
        .args([
            "-video",
            "none",
            "-sound",
            "none",
            "-nothrottle",
            "-str",
            "120",
        ])
        // Keep MAME's droppings out of the working tree. The snapshot
        // directory matters even though this test wants no pictures: the
        // shared script captures one per picture phase for the harness that
        // does, and without this they land in machines/snap/.
        .arg("-cfg_directory")
        .arg(out.join("cfg"))
        .arg("-nvram_directory")
        .arg(out.join("nvram"))
        .arg("-snapshot_directory")
        .arg(&out)
        .env("PHOSPHOR_CONFORMANCE_BIN", &image)
        .env("PHOSPHOR_CONFORMANCE_OUT", &out)
        .status();

    let status = match status {
        Ok(s) => s,
        Err(e) => panic!(
            "PHOSPHOR_MAME is set, so `mame` is supposed to be on PATH, but \
             running it failed: {e}. A skip here would report green while \
             comparing nothing."
        ),
    };
    assert!(status.success(), "mame exited with {status}");

    let result = out.join("mame_result.txt");
    let text = std::fs::read_to_string(&result).unwrap_or_else(|e| {
        panic!(
            "MAME ran but wrote no result block at {}: {e}. Check its output for \
             a Lua error in tools/mame_roadrunner_conformance.lua.",
            result.display()
        )
    });
    let mame: std::collections::HashMap<&str, i64> = text
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter_map(|(k, v)| v.trim().parse().ok().map(|v| (k, v)))
        .collect();
    let m = |k: &str| -> i64 {
        *mame
            .get(k)
            .unwrap_or_else(|| panic!("MAME's result block has no {k}:\n{text}"))
    };

    let r = run();
    r.assert_completed();

    assert_eq!(
        m("R_TRAP"),
        0,
        "MAME took a stray exception the ROM did not arrange, at vector {} \
         (offset {:#06X}), in phase {}. Ours did not.",
        m("R_TRAPV") / 4,
        m("R_TRAPV"),
        m("R_PHASE")
    );
    assert_eq!(m("R_TIMEOUT"), 0, "a wait gave up under MAME");
    assert_eq!(
        m("R_MAGIC"),
        MAGIC as i64,
        "MAME did not reach the magic word"
    );

    // Counts and identities: no cycle dependence, so these must match exactly.
    for (name, ours) in [
        ("R_PHASE", r.word(R_PHASE)),
        ("R_CKSUM", r.word(R_CKSUM)),
        ("R_VBCOUNT", r.word(R_VBCOUNT)),
        ("R_T2_COUNT", r.word(R_T2_COUNT)),
        ("R_T2_HELD", r.word(R_T2_HELD)),
        ("R_T2_VB", r.word(R_T2_VB)),
    ] {
        assert_eq!(
            m(name),
            ours as i64,
            "{name}: MAME {} against our {ours}. This one carries no cycle \
             dependence, so the two are supposed to be identical.",
            m(name)
        );
    }
    assert_eq!(
        (m("R_SSP_HI") << 16) | m("R_SSP_LO"),
        i64::from(r.long(R_SSP)),
        "the stack pointer each core fetched from vector 0 of the same image"
    );

    // Positions, in scanlines. Each side divides by the iterations-per-line it
    // measured for itself, which is the whole point.
    let ours_ipl = iters_per_line(&r);
    let mame_ipl = m("R_T1_ACTIVE") as f64 / ACTIVE_LINES;
    for (what, ours_raw, mame_raw) in [
        (
            "the VBLANK dwell",
            r.word(R_T1_BLANK) as f64,
            m("R_T1_BLANK") as f64,
        ),
        (
            "the VBLANK dwell again",
            r.word(R_T1_BLANK2) as f64,
            m("R_T1_BLANK2") as f64,
        ),
        (
            "IRQ3 at line 64",
            r.word(R_T3_POLL_A) as f64,
            m("R_T3_POLL_A") as f64,
        ),
        (
            "IRQ3 at line 160",
            r.word(R_T3_POLL_B) as f64,
            m("R_T3_POLL_B") as f64,
        ),
        (
            "the level-3 autovector",
            r.word(R_T4_FIRST) as f64,
            m("R_T4_FIRST") as f64,
        ),
        (
            "the mid-frame timer",
            r.word(R_T5_POLL) as f64,
            m("R_T5_POLL") as f64,
        ),
        (
            "the IRQ3 pulse width",
            (r.word(R_T3_END_A) - r.word(R_T3_POLL_A)) as f64,
            (m("R_T3_END_A") - m("R_T3_POLL_A")) as f64,
        ),
    ] {
        let ours_lines = ours_raw / ours_ipl;
        let mame_lines = mame_raw / mame_ipl;
        assert!(
            (ours_lines - mame_lines).abs() < 0.5,
            "{what}: {ours_lines:.2} scanlines here against {mame_lines:.2} under \
             MAME. The raw counts ({ours_raw} and {mame_raw}) are expected to \
             differ, since the two cores do not share cycle timings; the figures \
             in scanlines are not."
        );
    }
}

// ---------------------------------------------------------------------------
// The hardware display build (-D HWBUILD=1)
// ---------------------------------------------------------------------------
//
// These assert the CODES written into alpha RAM, not pixels, and that is the
// whole contract worth testing here. A ROM-less board has no font, so this
// suite installs a synthetic one that defines a handful of low codes; the
// hardware build writes ASCII, which that font does not define. Rendering it in
// CI would therefore prove nothing about what a cabinet shows, while the codes
// are exactly what the real motherboard font turns into glyphs.
//
// What makes the codes trustworthy is `machines/src/atari_system1.rs`'s
// `alpha_hex_code`, read off a sheet of the genuine ROM
// (`disasm gfxview --machine roadrunner --region alpha`).

/// Alpha RAM, and the visible window inside it.
const ALPHA: u32 = 0x00A0_3000;

/// Run the hardware build and return its alpha RAM, one `u16` per cell.
fn run_hw() -> Vec<u16> {
    let mut sys = RoadRunnerSystem::new();
    sys.board.load_alpha(&font_rom());
    sys.board.load_gfx(&prom(), &tile_rom());
    let mut m: Box<dyn FrontendMachine> = Box::new(sys);
    common::load_and_reset(&mut *m, MACHINE, PROGRAM_HW, LOAD_ADDR);

    // The display is drawn straight after the magic word, so give it a couple of
    // extra frames to finish rather than reading mid-draw.
    let mut drawn = 0;
    for _ in 0..MAX_FRAMES {
        m.run_frame();
        if word(&*m, R_MAGIC) == MAGIC {
            drawn += 1;
            if drawn == 3 {
                break;
            }
        }
    }
    assert_eq!(
        word(&*m, R_MAGIC),
        MAGIC,
        "the hardware build should reach the same completion as the default one; \
         phase {}, trap {:#06X}",
        word(&*m, R_PHASE),
        word(&*m, R_TRAP)
    );

    (0..64 * 32)
        .map(|i| {
            let a = ALPHA + i * 2;
            u16::from_be_bytes([peek(&*m, a), peek(&*m, a + 1)])
        })
        .collect()
}

/// Read `len` cells from (row, col) back as text, mapping the font's ASCII codes
/// to characters and code 0 to a space.
fn cells(alpha: &[u16], row: usize, col: usize, len: usize) -> String {
    (0..len)
        .map(|i| match alpha[row * 64 + col + i] & 0x3FF {
            0 => ' ',
            c @ 0x20..=0x7E => c as u8 as char,
            c => panic!(
                "cell ({row},{}) holds {c:#05X}, which is not a character",
                col + i
            ),
        })
        .collect()
}

/// The display puts every result word on screen with its expectation beside it.
///
/// Indices 0-10 run down the left column and 11-20 down the right, two rows
/// apart so a photograph of a CRT stays legible.
#[test]
fn the_hardware_build_draws_every_result_with_its_expectation() {
    let alpha = run_hw();

    assert_eq!(cells(&alpha, 1, 6, 29), "ROAD RUNNER VIDEO CONFORMANCE");
    assert_eq!(cells(&alpha, 3, 3, 12), "IX EXPT ACTL");
    assert_eq!(cells(&alpha, 3, 24, 12), "IX EXPT ACTL");

    // Index 0 is the magic word: its expectation and its measurement are both
    // 5A5A, which is also the proof the renderer reads the live block.
    assert_eq!(cells(&alpha, 5, 3, 12), "00 5A5A 5A5A");
    // Index 1 is the final phase, 17 decimal.
    assert_eq!(cells(&alpha, 7, 3, 12), "01 0011 0011");
    // Index 4-5 are the stack pointer the CPU was handed, as two words.
    assert_eq!(cells(&alpha, 13, 3, 12), "04 0040 0040");
    assert_eq!(cells(&alpha, 15, 3, 12), "05 1F00 1F00");
    // Index 7 is the vblank ride, 16 decimal.
    assert_eq!(cells(&alpha, 19, 3, 12), "07 0010 0010");

    // The right column starts at index 11, the first IRQ4 count.
    assert_eq!(cells(&alpha, 5, 24, 12), "11 0001 0001");
    assert_eq!(cells(&alpha, 7, 24, 12), "12 0002 0002");
    assert_eq!(cells(&alpha, 9, 24, 12), "13 0001 0001");
    // Index 20 is the timeout marker, last in the right column.
    assert_eq!(cells(&alpha, 23, 24, 12), "20 0000 0000");

    assert_eq!(cells(&alpha, 25, 24, 15), "---- = MEASURED");
    assert_eq!(cells(&alpha, 27, 3, 21), "PRESS START TO RE-RUN");
}

/// The burned image's checksum is what the operator checks index 6 against.
///
/// Index 6 carries no expectation inside the ROM, because a sum of the image
/// stored in the image would have to predict its own bytes. The value therefore
/// lives in `docs/designs/hardware-conformance.md` instead, and this is what
/// stops that number going stale: edit the hardware build and this fails,
/// naming the new sum to copy across.
///
/// It is also the EPROM check. A burn that dropped or doubled a byte shows a
/// different number here than the one on screen at the cabinet.
#[test]
fn the_hardware_image_checksums_to_the_value_the_design_doc_records() {
    const RECORDED: u16 = 0x0C90;
    let actual = PROGRAM_HW
        .as_chunks::<2>()
        .0
        .iter()
        .fold(0u16, |acc, w| acc.wrapping_add(u16::from_be_bytes(*w)));
    assert_eq!(
        actual, RECORDED,
        "the hardware image now sums to {actual:#06X}; update the burn-check \
         value in docs/designs/hardware-conformance.md to match"
    );
}

/// A measured quantity draws dashes where its expectation would go.
///
/// Nine of the twenty-one results are ratios the harness divides by
/// iterations-per-line, and one (the image checksum) is a sum of the image that
/// would have to predict its own bytes. Printing a number for any of them would
/// be a value that can never match, which is the exact failure this display is
/// built to avoid, so they get `----` and their measurement.
#[test]
fn a_measured_result_draws_dashes_rather_than_an_expectation() {
    let alpha = run_hw();

    // Index 6, the checksum: dashes, and a measurement that is not zero.
    let cksum = cells(&alpha, 17, 3, 12);
    assert_eq!(
        &cksum[..8],
        "06 ---- ",
        "the checksum carries no fixed value"
    );
    assert_ne!(&cksum[8..], "0000", "but it is still measured and shown");

    // Index 9, the active-display calibration: the count every ratio divides by.
    let active = cells(&alpha, 23, 3, 12);
    assert_eq!(&active[..8], "09 ---- ");
    assert_ne!(&active[8..], "0000");

    // And the entries either side of the split keep their columns.
    assert_eq!(cells(&alpha, 25, 3, 8), "10 ---- ");
    assert_eq!(cells(&alpha, 11, 24, 8), "14 ---- ");
}

/// Everything the display draws sits inside the margin it claims.
///
/// Alpha RAM is 64x32 and the display is 336x240, so columns past 41 and rows
/// past 29 are written but never seen. The layout keeps a further row of margin
/// at the top and two at the bottom, because under our own compositor the top
/// scanline of a row-0 glyph is already clipped and a CRT's overscan eats more
/// at every edge. This is the test that a later edit cannot quietly spend that
/// margin: the renderer clears all 2048 cells first, so anything outside the
/// band is something this build drew.
#[test]
fn the_hardware_display_stays_inside_its_margin() {
    let alpha = run_hw();
    for row in 0..32 {
        for col in 0..64 {
            let c = alpha[row * 64 + col] & 0x3FF;
            if c == 0 {
                continue;
            }
            assert!(
                (1..=27).contains(&row) && col < 42,
                "cell ({row},{col}) holds {c:#05X}, outside rows 1-27 / columns 0-41"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// The committed binary cannot drift from its source
// ---------------------------------------------------------------------------

/// Re-assemble `roadrunner_video.asm` and compare against the committed binary.
///
/// The committed image is the one artifact here that no reviewer can check by
/// reading, so this is the only thing standing between an edited source and a
/// stale binary. It therefore must not be allowed to pass by doing nothing:
/// `PHOSPHOR_ASM` is exported by the Nix dev shell, and when it is set a missing
/// assembler is a failure rather than a skip. CI has no dev shell, sets nothing,
/// and skips with a printed note.
///
/// The Williams guard this is copied from reported green for its entire life
/// because `asl` was on `PATH` nowhere, which is why the trap exists and why it
/// is re-demonstrated rather than inherited on faith.
#[test]
fn the_committed_binary_matches_its_source() {
    common::assert_binary_matches_source(
        "roadrunner_video.asm",
        "roadrunner_video",
        &[
            common::Image {
                committed: PROGRAM,
                name: "roadrunner_video.bin",
                base: LOAD_ADDR,
                len: IMAGE_LEN,
                fill: 0xA5,
                define: None,
            },
            // The hardware-display build, which shares every line of the source
            // with the image above. A source edit that only breaks one of them
            // is exactly what a single-image guard would miss.
            common::Image {
                committed: PROGRAM_HW,
                name: "roadrunner_video_hw.bin",
                base: LOAD_ADDR,
                len: IMAGE_LEN,
                fill: 0xA5,
                define: Some("HWBUILD=1"),
            },
        ],
    );
}

/// The image is exactly the `p2bin -r` window, with both reset vectors in it.
///
/// A wrong window produces a short file rather than a wrong one, and a wrong
/// origin produces a vector pointing outside the image; neither is visible by
/// reading the binary.
#[test]
fn the_image_carries_its_reset_vectors() {
    assert_eq!(
        PROGRAM.len(),
        IMAGE_LEN,
        "expected an 8 KB 000000-001FFF image"
    );
    let long = |o: usize| u32::from_be_bytes(PROGRAM[o..o + 4].try_into().unwrap());
    assert_eq!(
        long(0),
        STACK_TOP,
        "vector 0 is the supervisor stack pointer"
    );
    let entry = long(4);
    assert!(
        (0x400..IMAGE_LEN as u32).contains(&entry),
        "vector 1 should point at code inside the image, past the 1 KB vector \
         table, but it is {entry:#08X}"
    );
}
