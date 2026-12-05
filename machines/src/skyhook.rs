//! Skyhook (homebrew) on Atari System 1.
//!
//! Skyhook is a homebrew game built for Marble Madness hardware. All of the
//! shared hardware (the MC68010, the M6502 sound board, the Slapstic, the
//! EEPROM, and the tilemap + motion-object video pipeline) lives in
//! [`AtariSystem1Board`]; this module is the thin game wrapper (repo
//! board-wrapper pattern, like `JoustSystem` on `WilliamsBoard`). It adds only
//! Skyhook's cartridge ROM manifest, its slapstic chip (137412-103, the Marble
//! Madness part), and Marble's 45-degree-mounted **trackball** input at
//! `0xF20000`.
//!
//! The wrapper's [`Bus`] intercepts the trackball (and the unused
//! joystick/ADC window) and forwards every other access to the board.
//!
//! # ROM contract (the Skyhook build emits all four files)
//!
//! * `game.bin` (131072 bytes): the cartridge image at `$10000`, covering
//!   `$10000-$2FFFF` with a Marble-compatible `$10080` checksum directory.
//!   It changes on every build, so it loads by filename with checksums
//!   skipped. It is a flat big-endian image, not an even/odd chip pair.
//! * `bios.bin` (8192 bytes): the minute-BIOS shim, a flat big-endian image of
//!   `$000000-$007FFF` (reset vectors at bytes 0-7). Dev and CI boot path
//!   only. When the ROM set also carries the real Marble motherboard BIOS
//!   dumps (`136032.205.l13` / `136032.206.l12`), those win; the game binary
//!   is identical whichever BIOS boots it, so there are no game variants.
//! * `saucer_gfx.bin` (262144 bytes): tile ROM for one 4bpp bank (bank 1):
//!   four planes 64KB apart in MAME chip order (non-inverted), exactly the
//!   geometry Marble's bank 1 uses. The wrapper inverts on load, like the
//!   Marble tiles.
//! * `saucer_prom.bin` (1024 bytes): the two 512-byte graphics-mapping PROMs
//!   back to back (prom1, then prom2), pinning every playfield and
//!   motion-object entry to bank 1, 4bpp, colour 0, offset 0, so a
//!   motion-object tile code equals the game's word-1 low byte.
//!
//! # What is deliberately not wired
//!
//! * Sound: the game is silent, never touches the sound latch, and runs clean
//!   with no M6502 program, so no sound ROM loads. The sound CPU stays in
//!   reset (bankselect bit 7 clear). Wire one when sound exists.
//! * Alpha: the game writes no text yet. The wrapper best-efforts Marble's
//!   alpha ROM (`136032.104.f5`) when the set carries it and keeps the blank
//!   font otherwise, so a game-only directory boots today and the real font
//!   applies itself once added.
//! * EEPROM: the game never reads or writes `$F00000`, so it runs identically
//!   on a Marble-initialized image, a blank image, or no image at all. NVRAM
//!   persistence is still wired (same 2804 as Marble) for the day the game
//!   stores settings.
//! * Slapstic window (`0x080000-0x087FFF`): the game lives in
//!   `$10000-$2FFFF` and never touches the window, so the banked ROM stays
//!   zero-filled. The chip is still 103, so a stray window access behaves
//!   like Marble hardware.
//!
//! [`Bus`]: phosphor_core::core::Bus

use phosphor_core::core::bus::InterruptState;
use phosphor_core::core::input::{DrainPolicy, RelativeCounter};
use phosphor_core::core::machine::{
    AnalogAxisKind, DefaultBinding, Direction, InputConfigurable, InputControl, InputEvent,
    InputId, InputKind, MachineCore, MouseControl, Nvram, Profilable, SaveState,
};
use phosphor_core::core::{Bus, Bus16, BusMaster, BusSignals, select_byte};
use phosphor_core::cpu::Cpu;
use phosphor_core::cpu::state::M68000State;

use crate::atari_system1::{self, AtariSystem1Board, AtariSystem1Bus};
use crate::disasm_registry::{DisasmCpu, DisasmRegion};
use crate::rom_loader::{RomEntry, RomLoadError, RomRegion, RomSet};
use crate::set_bit_active_low;
use phosphor_core::cpu::m68000::M68000;

// ---------------------------------------------------------------------------
// ROM manifest ("skyhook" homebrew set)
// ---------------------------------------------------------------------------

/// Real Marble motherboard BIOS (TTL Rev 2), preferred when present: even/odd
/// chips, de-interleaved into the big-endian image by [`load_bios`]. Matched
/// by CRC first, so the dumps load under any filenames.
pub static SKYHOOK_BIOS_REAL: RomRegion = RomRegion {
    size: 0x8000,
    entries: &[
        RomEntry {
            name: "136032.205.l13",
            size: 0x4000,
            offset: 0x0000,
            crc32: &[0x88d0be26],
        },
        RomEntry {
            name: "136032.206.l12",
            size: 0x4000,
            offset: 0x4000,
            crc32: &[0x3c79ef05],
        },
    ],
};

/// Minute-BIOS shim the Skyhook build emits: a flat 0x8000-byte big-endian
/// image of `$000000-$007FFF`, loaded by filename with checksums skipped.
pub static SKYHOOK_BIOS_SHIM: RomRegion = RomRegion {
    size: 0x8000,
    entries: &[RomEntry {
        name: "bios.bin",
        size: 0x8000,
        offset: 0x0000,
        crc32: &[],
    }],
};

/// Cartridge image at `$10000` (flat, not even/odd). Changes on every build,
/// so it loads by filename with checksums skipped.
pub static SKYHOOK_PROGRAM_ROM: RomRegion = RomRegion {
    size: 0x20000,
    entries: &[RomEntry {
        name: "game.bin",
        size: 0x20000,
        offset: 0x0000,
        crc32: &[],
    }],
};

/// Saucer tile bank (one 4bpp bank: four planes 64KB apart) in MAME chip
/// order. Loaded by filename with checksums skipped: tiles change with the art.
pub static SKYHOOK_TILE_ROM: RomRegion = RomRegion {
    size: 0x40000,
    entries: &[RomEntry {
        name: "saucer_gfx.bin",
        size: 0x40000,
        offset: 0x0000,
        crc32: &[],
    }],
};

/// Graphics-mapping PROMs (prom1 then prom2, 0x200 each). Loaded by filename
/// with checksums skipped: the mapping changes with the art.
pub static SKYHOOK_PROM: RomRegion = RomRegion {
    size: 0x400,
    entries: &[RomEntry {
        name: "saucer_prom.bin",
        size: 0x400,
        offset: 0x0000,
        crc32: &[],
    }],
};

/// Load the 0x8000-byte BIOS image: the real Marble dumps when the set carries
/// them, else the minute-BIOS shim. Only a missing set falls through; a
/// present-but-corrupt dump errors loudly instead of silently booting the
/// other BIOS. A blank set (registry `create_bare`) answers the real load
/// with zeroes, so CI gets the standard zero-filled bare machine.
fn load_bios(rom_set: &RomSet) -> Result<Vec<u8>, RomLoadError> {
    match SKYHOOK_BIOS_REAL.load(rom_set) {
        Ok(chips) => {
            let mut image = vec![0u8; 0x8000];
            for i in 0..0x4000 {
                image[2 * i] = chips[i]; // even address = high byte
                image[2 * i + 1] = chips[0x4000 + i]; // odd address = low byte
            }
            Ok(image)
        }
        Err(RomLoadError::MissingFile(_)) => SKYHOOK_BIOS_SHIM.load_skip_checksums(rom_set),
        Err(other) => Err(other),
    }
}

/// Build the 0x88000-byte `maincpu` image the board expects: BIOS at
/// 000000-007FFF, the cartridge at 010000-02FFFF, zeroes elsewhere (including
/// the untouched slapstic window at 080000-087FFF).
fn load_maincpu_image(rom_set: &RomSet) -> Result<Vec<u8>, RomLoadError> {
    let bios = load_bios(rom_set)?;
    let game = SKYHOOK_PROGRAM_ROM.load_skip_checksums(rom_set)?;
    let mut image = vec![0u8; 0x88000];
    image[0x00000..0x08000].copy_from_slice(&bios);
    image[0x10000..0x30000].copy_from_slice(&game);
    Ok(image)
}

// ---------------------------------------------------------------------------
// Input IDs
// ---------------------------------------------------------------------------

pub const INPUT_START1: u8 = 0;
pub const INPUT_START2: u8 = 1;
/// Service / self-test switch (F60000 bit 6, active-low `PORT_SERVICE`).
pub const INPUT_SERVICE: u8 = 2;
/// Coin insert (sound port 0x1820 bit 0, active-low).
pub const INPUT_COIN: u8 = 3;
/// P1 trackball direction keys (the keyboard way to roll the ball).
pub const INPUT_P1_TRACK_LEFT: u8 = 4;
pub const INPUT_P1_TRACK_RIGHT: u8 = 5;
pub const INPUT_P1_TRACK_UP: u8 = 6;
pub const INPUT_P1_TRACK_DOWN: u8 = 7;

/// Counter step per frame for a held trackball direction key: a gentle roll
/// in the range of a normal mouse motion (the saucer accelerates from
/// sustained input, so a small constant is plenty).
const TRACK_KEY_STEP: i32 = 6;
/// Max counter change applied per frame, so a fast flick can't alias the 8-bit
/// counter (the game reads the delta as a signed byte, valid to ±127).
const TRACK_MAX_STEP: i32 = 100;

/// Typed control ids for the analog trackball axes: a separate `InputId`
/// namespace from the digital buttons above.
const CTRL_P1_TRACK_X: InputId = InputId(10);
const CTRL_P1_TRACK_Y: InputId = InputId(11);
const CTRL_P2_TRACK_X: InputId = InputId(12);
const CTRL_P2_TRACK_Y: InputId = InputId(13);

/// Marble Madness control table, reused whole: Skyhook ships on the same
/// cabinet wiring (trackballs, start, coin, service).
const SKYHOOK_CONTROLS: &[InputControl] = &[
    InputControl {
        id: InputId(INPUT_COIN as u16),
        stable_name: "coin",
        label: "Coin",
        kind: InputKind::Coin,
        player: None,
        default_bindings: crate::input_defaults::COIN,
    },
    InputControl {
        id: InputId(INPUT_START1 as u16),
        stable_name: "p1_start",
        label: "P1 Start",
        kind: InputKind::Start,
        player: Some(1),
        default_bindings: crate::input_defaults::P1_START,
    },
    InputControl {
        id: InputId(INPUT_START2 as u16),
        stable_name: "p2_start",
        label: "P2 Start",
        kind: InputKind::Start,
        player: Some(2),
        default_bindings: crate::input_defaults::P2_START,
    },
    InputControl {
        id: InputId(INPUT_SERVICE as u16),
        stable_name: "service",
        label: "Service / Self-Test",
        kind: InputKind::Service,
        player: None,
        default_bindings: crate::input_defaults::SERVICE,
    },
    // P1 trackball roll via the keyboard / D-pad (digital fallback for the
    // analog axes below), bound to the standard P1 direction defaults.
    InputControl {
        id: InputId(INPUT_P1_TRACK_LEFT as u16),
        stable_name: "p1_track_left",
        label: "P1 Roll Left",
        kind: InputKind::DigitalDirection {
            direction: Direction::Left,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_LEFT,
    },
    InputControl {
        id: InputId(INPUT_P1_TRACK_RIGHT as u16),
        stable_name: "p1_track_right",
        label: "P1 Roll Right",
        kind: InputKind::DigitalDirection {
            direction: Direction::Right,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_RIGHT,
    },
    InputControl {
        id: InputId(INPUT_P1_TRACK_UP as u16),
        stable_name: "p1_track_up",
        label: "P1 Roll Up",
        kind: InputKind::DigitalDirection {
            direction: Direction::Up,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_UP,
    },
    InputControl {
        id: InputId(INPUT_P1_TRACK_DOWN as u16),
        stable_name: "p1_track_down",
        label: "P1 Roll Down",
        kind: InputKind::DigitalDirection {
            direction: Direction::Down,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_DOWN,
    },
    // Trackballs: P1 drives the mouse; P2 is rebindable (no mouse default).
    InputControl {
        id: CTRL_P1_TRACK_X,
        stable_name: "p1_trackball_x",
        label: "P1 Trackball X",
        kind: InputKind::AnalogAxis {
            axis: AnalogAxisKind::X,
        },
        player: Some(1),
        default_bindings: &[DefaultBinding::Mouse(MouseControl::AxisX)],
    },
    InputControl {
        id: CTRL_P1_TRACK_Y,
        stable_name: "p1_trackball_y",
        label: "P1 Trackball Y",
        kind: InputKind::AnalogAxis {
            axis: AnalogAxisKind::Y,
        },
        player: Some(1),
        default_bindings: &[DefaultBinding::Mouse(MouseControl::AxisY)],
    },
    InputControl {
        id: CTRL_P2_TRACK_X,
        stable_name: "p2_trackball_x",
        label: "P2 Trackball X",
        kind: InputKind::AnalogAxis {
            axis: AnalogAxisKind::X,
        },
        player: Some(2),
        default_bindings: &[],
    },
    InputControl {
        id: CTRL_P2_TRACK_Y,
        stable_name: "p2_trackball_y",
        label: "P2 Trackball Y",
        kind: InputKind::AnalogAxis {
            axis: AnalogAxisKind::Y,
        },
        player: Some(2),
        default_bindings: &[],
    },
];

// ---------------------------------------------------------------------------
// SkyhookSystem: Atari System 1 board configured for the Skyhook homebrew
// ---------------------------------------------------------------------------

/// Skyhook (homebrew) on System 1: the shared board plus Marble's
/// trackballs, Slapstic 103, and no sound program.
#[derive(phosphor_macros::BusDebug, phosphor_macros::Saveable)]
#[save_version(1)]
#[save_tlv]
pub struct SkyhookSystem {
    /// The 68010 is held beside the bus view over the board.
    #[debug_cpu("M68010")]
    #[save(id = 1)]
    pub cpu: M68000,

    #[debug_bus]
    #[save(id = 2)]
    pub board: AtariSystem1Board,

    /// Trackball counters [p1x, p1y, p2x, p2y]: free-running 8-bit counters,
    /// the trackball motion the game samples at 0xF20000.
    #[save(id = 3)]
    trackball: [RelativeCounter; 4],
    /// Per-player 45-degree-rotated counter pair, latched on the even (X) read
    /// so the paired odd (Y) read sees the same snapshot
    /// (see [`Self::trackball_read`]).
    #[save(id = 4)]
    trackball_cur: [[u8; 2]; 2],
}

/// The four trackball counters (P1 X, P1 Y, P2 X, P2 Y). Motion is
/// rate-limited but never discarded, so a fast flick keeps rolling after the
/// input stops: the ball has momentum, which is what distinguishes
/// ClampCarry from the ClampDrop spinners. The X axes negate at apply time to
/// match the cabinet's PORT_REVERSE wiring.
fn new_trackball() -> [RelativeCounter; 4] {
    std::array::from_fn(|axis| {
        RelativeCounter::new(
            0xFF,
            TRACK_KEY_STEP,
            axis % 2 == 0,
            DrainPolicy::ClampCarry {
                max_step: TRACK_MAX_STEP,
            },
        )
    })
}

impl SkyhookSystem {
    pub fn new() -> Self {
        Self {
            cpu: AtariSystem1Board::new_cpu(),
            // Slapstic 103 with no speech: Marble Madness hardware exactly.
            board: AtariSystem1Board::new(103, false),
            trackball: new_trackball(),
            trackball_cur: [[0; 2]; 2],
        }
    }

    pub fn load_rom_set(&mut self, rom_set: &RomSet) -> Result<(), RomLoadError> {
        let image = load_maincpu_image(rom_set)?;
        self.board.load_program(&image);

        // Alpha (text/HUD) font tiles, best-effort: the game writes no text
        // yet, so a set without the Marble alpha ROM keeps the blank font
        // (all pen 0, transparent) and still boots. Drop the real dump in
        // and it applies itself with no code change.
        match crate::marblemadness::MARBLE_ALPHA_ROM.load(rom_set) {
            Ok(alpha) => self.board.load_alpha(&alpha),
            Err(RomLoadError::MissingFile(_)) => {}
            Err(other) => return Err(other),
        }

        // Saucer tile bank + PROM remap. Same INVERT convention as the Marble
        // tiles: the build emits MAME-order (non-inverted) plane data and the
        // wrapper inverts on load. The file covers the bank exactly, so there
        // are no 0xFF gaps to neutralize.
        let mut tiles = SKYHOOK_TILE_ROM.load_skip_checksums(rom_set)?;
        for b in tiles.iter_mut() {
            *b = !*b;
        }
        let prom = SKYHOOK_PROM.load_skip_checksums(rom_set)?;
        self.board.load_gfx(&prom, &tiles);

        // No M6502 sound program: the game is silent and never touches the
        // sound latch, so the sound CPU stays in reset. Wire one here when
        // sound exists.
        Ok(())
    }

    // -- Bring-up diagnostics (forwarded to the board) -----------------------

    pub fn get_cpu_state(&self) -> M68000State {
        use phosphor_core::cpu::CpuStateTrait;
        self.cpu.snapshot()
    }

    pub fn clock(&self) -> u64 {
        self.board.clock()
    }

    pub fn sound_debug(&self) -> (bool, u64, bool, bool) {
        self.board.sound_debug()
    }

    pub fn eeprom_debug(&self) -> (usize, u64) {
        self.board.eeprom_debug()
    }

    pub fn video_ram_stats(&self) -> (usize, usize, usize) {
        self.board.video_ram_stats()
    }

    /// Borrow the CPU and the bus it drives as two disjoint pieces.
    #[inline]
    fn split(&mut self) -> (&mut M68000, SkyhookBus<'_>) {
        (
            &mut self.cpu,
            SkyhookBus {
                board: &mut self.board,
                trackball_cur: &mut self.trackball_cur,
                trackball: &mut self.trackball,
            },
        )
    }

    /// One CPU cycle, returning the instruction-boundary mask the debugger steps
    /// instructions with: bit 0 the 68010, bit 1 the sound board's 6502.
    pub fn step_cycle(&mut self) -> u32 {
        let (cpu, mut bus) = self.split();
        atari_system1::tick(cpu, &mut bus);
        let mask = AtariSystem1Board::instruction_boundaries(&self.cpu, &self.board.sound);
        if self.board.at_frame_start() {
            self.end_frame();
        }
        mask
    }

    /// The work that closes a frame: the watchdog counts the VBLANK and may
    /// reset the machine, and the frame's audio is flushed. Shared by
    /// `run_frame` and `step_cycle`, so a frame the debugger steps through
    /// ends exactly as one run whole, at the same cycle.
    fn end_frame(&mut self) {
        // System 1 reboots after 8 VBLANKs without a strobe to 0x880001.
        if self.board.advance_watchdog() {
            MachineCore::reset(self);
        }
        self.board.end_frame_audio();
    }

    /// Read the CPU-facing bus, side effects and all. Distinct from the
    /// debugger's `BusDebug::peek`/`poke`, which avoid side effects.
    pub fn bus_read(&mut self, master: BusMaster, addr: u32) -> u16 {
        self.split().1.read(master, addr)
    }

    /// Write the CPU-facing bus, side effects and all. See [`Self::bus_read`].
    pub fn bus_write(&mut self, master: BusMaster, addr: u32, data: u16) {
        self.split().1.write(master, addr, data);
    }
}

impl Default for SkyhookSystem {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Bus: Marble ports intercepted, everything else forwarded to the board
// ---------------------------------------------------------------------------

/// The Skyhook bus: the shared board plus Marble's trackballs.
struct SkyhookBus<'a> {
    board: &'a mut AtariSystem1Board,
    trackball_cur: &'a mut [[u8; 2]; 2],
    trackball: &'a mut [RelativeCounter; 4],
}

impl AtariSystem1Bus for SkyhookBus<'_> {
    #[inline]
    fn board(&mut self) -> &mut AtariSystem1Board {
        self.board
    }

    /// Fold this frame's trackball input into the counters the game samples.
    /// Here rather than in `run_frame` so the debugger's tick path folds it
    /// too; there it never happened, and a game stepped by the debugger saw
    /// the ball stand still.
    fn begin_frame(&mut self) {
        for counter in self.trackball.iter_mut() {
            counter.update();
        }
    }
}

impl SkyhookBus<'_> {
    /// Read one of the four rotated trackball counters. The even (X) read
    /// latches both axes so the paired odd (Y) read sees the same snapshot.
    fn trackball_read(&mut self, addr: u32) -> u16 {
        let offset = ((addr >> 1) & 3) as usize;
        let player = (offset >> 1) & 1;
        let which = offset & 1;
        if which == 0 {
            let (x, y) = (
                self.trackball[player * 2].counter(),
                self.trackball[player * 2 + 1].counter(),
            );
            self.trackball_cur[player][0] = x.wrapping_add(y);
            self.trackball_cur[player][1] = x.wrapping_sub(y);
        }
        self.trackball_cur[player][which] as u16
    }
}

impl Bus for SkyhookBus<'_> {
    type Address = u32;
    type Data = u16;

    fn is_halted_for(&self, master: BusMaster) -> bool {
        self.board.bus_is_halted_for(master)
    }

    fn observe_bus_cycle(&mut self, master: BusMaster, addr: u32, signals: BusSignals) {
        self.board.bus_observe_cycle(master, addr, signals);
    }

    fn read(&mut self, master: BusMaster, addr: u32) -> u16 {
        match addr {
            0xF2_0000..=0xF2_0007 => {
                let v = self.trackball_read(addr);
                self.board.note_read(master, addr, v);
                v
            }
            // Joystick/ADC window is unused by this hardware; the port reads
            // 0x00FF.
            0xF4_0000..=0xF4_001F => {
                self.board.note_read(master, addr, 0x00FF);
                0x00FF
            }
            _ => self.board.bus_read(master, addr),
        }
    }

    fn write(&mut self, master: BusMaster, addr: u32, data: u16) {
        self.board.bus_write(master, addr, data);
    }

    fn check_interrupts(&mut self, target: BusMaster) -> InterruptState {
        self.board.bus_check_interrupts(target)
    }
}

impl Bus16 for SkyhookBus<'_> {
    fn read_byte(&mut self, master: BusMaster, addr: u32) -> u8 {
        match addr {
            // The trackball counters are a word-wide port: the bus carries the
            // whole word and the strobe picks a half.
            0xF2_0000..=0xF2_0007 => {
                let v = self.trackball_read(addr & !1);
                self.board.note_read(master, addr, v);
                select_byte(v, addr)
            }
            // No ADC on this hardware; the window reads as an open lower half.
            0xF4_0000..=0xF4_001F => {
                self.board.note_read(master, addr, 0x00FF);
                0xFF
            }
            _ => self.board.bus_read_byte(master, addr),
        }
    }

    fn write_byte(&mut self, master: BusMaster, addr: u32, data: u8) {
        self.board.bus_write_byte(master, addr, data);
    }
}

// ---------------------------------------------------------------------------
// Capability traits
// ---------------------------------------------------------------------------

// Renderable / AudioSource / MachineDebug delegate to the board (24-bit,
// 16-bit-data bus).
crate::impl_board_delegation!(SkyhookSystem, board, atari_system1::TIMING);

impl MachineCore for SkyhookSystem {
    crate::machine_core_metadata!("skyhook", atari_system1::TIMING, atari_system1::clock_tree);

    fn run_frame(&mut self) {
        // The trackball fold happens at scanline 0, in `SkyhookBus::begin_frame`.
        {
            let (cpu, mut bus) = self.split();
            atari_system1::run_frame(cpu, &mut bus);
        }
        self.end_frame();
    }

    fn reset(&mut self) {
        self.board.reset();
        self.trackball = new_trackball();
        self.trackball_cur = [[0; 2]; 2];

        let (cpu, mut bus) = self.split();
        cpu.reset(&mut bus, BusMaster::Cpu(0));
    }
}

impl InputConfigurable for SkyhookSystem {
    fn input_controls(&self) -> &'static [InputControl] {
        SKYHOOK_CONTROLS
    }

    fn handle_input(&mut self, event: InputEvent) {
        match event {
            InputEvent::Button { id, pressed } => match id.0 as u8 {
                INPUT_START1 => set_bit_active_low(&mut self.board.f60000_buttons, 0, pressed),
                INPUT_START2 => set_bit_active_low(&mut self.board.f60000_buttons, 1, pressed),
                INPUT_SERVICE => set_bit_active_low(&mut self.board.f60000_buttons, 6, pressed),
                // Coins are read on the sound board's 0x1820 port.
                INPUT_COIN => self.board.sound.set_coin(0, pressed),
                // P1 keyboard trackball roll (held direction keys).
                INPUT_P1_TRACK_LEFT => self.trackball[0].set_held(false, pressed),
                INPUT_P1_TRACK_RIGHT => self.trackball[0].set_held(true, pressed),
                INPUT_P1_TRACK_UP => self.trackball[1].set_held(false, pressed),
                INPUT_P1_TRACK_DOWN => self.trackball[1].set_held(true, pressed),
                _ => {}
            },
            InputEvent::Relative { id, delta } => {
                // Mouse motion → pending sub-counter movement, drained per frame.
                if id == CTRL_P1_TRACK_X {
                    self.trackball[0].add_delta(delta);
                } else if id == CTRL_P1_TRACK_Y {
                    self.trackball[1].add_delta(delta);
                } else if id == CTRL_P2_TRACK_X {
                    self.trackball[2].add_delta(delta);
                } else if id == CTRL_P2_TRACK_Y {
                    self.trackball[3].add_delta(delta);
                }
            }
            InputEvent::Absolute { .. } => {}
        }
    }

    /// Also clears conditioned analog state: the digital releases above cannot
    /// reach accumulated motion or a held deflection.
    fn release_all_inputs(&mut self) {
        phosphor_core::core::machine::release_all_controls(self);
        for c in &mut self.trackball {
            c.release_all();
        }
    }
}

impl SaveState for SkyhookSystem {
    crate::machine_save_state!();
}

// The 2804 EEPROM is the machine's battery-backed store. The game never
// touches it today; the trait still persists the board image for the day the
// game stores settings.
impl Nvram for SkyhookSystem {
    fn save_nvram(&self) -> Option<&[u8]> {
        Some(self.board.nvram())
    }

    fn load_nvram(&mut self, data: &[u8]) {
        self.board.load_nvram(data);
    }
}

// No sub-span profiling, no event tracing.
impl Profilable for SkyhookSystem {}
crate::impl_map_debug_trace!(SkyhookSystem, board.map);

// No operator DIP switches: like Marble, options (when the game grows any)
// will live in the EEPROM, and the sound board has no config yet.
impl phosphor_core::core::machine::DipSwitches for SkyhookSystem {}

// ---------------------------------------------------------------------------
// Registry + disassembly
// ---------------------------------------------------------------------------

crate::register_machine!(SkyhookSystem, "skyhook", &["skyhook"], SKYHOOK_CONTROLS);

// Disassemblable code for the standalone `disasm` tool: the MC68010 program
// image (000000-02FFFF populated: BIOS at 0, cartridge at 10000). No sound
// region: there is no M6502 program yet.
inventory::submit! {
    DisasmRegion {
        machine: "skyhook",
        region: "main",
        cpu: DisasmCpu::M68000,
        org: 0,
        size: 0x80000,
        load: |rs| load_maincpu_image(rs).map(|mut v| { v.truncate(0x80000); v }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atari_system1::{Region, VBLANK_SCANLINE};
    use phosphor_core::cpu::m68000::M68kVariant;

    const TIMING: phosphor_core::core::TimingConfig = atari_system1::TIMING;
    const M: BusMaster = BusMaster::Cpu(0);

    /// A minimal dev set: shim BIOS booting at $10000, a tiny game, blank
    /// saucer art. Mirrors the Skyhook build outputs (game-only dir boots:
    /// no alpha ROM needed).
    fn dev_set(bios: Vec<u8>, game: Vec<u8>) -> RomSet {
        RomSet::from_slices(&[
            ("bios.bin", &bios),
            ("game.bin", &game),
            ("saucer_gfx.bin", &vec![0u8; 0x40000]),
            ("saucer_prom.bin", &vec![0u8; 0x400]),
        ])
    }

    /// Shim BIOS reset vectors: SSP 0x00401000, PC 0x00010000 (the game).
    fn shim_bios() -> Vec<u8> {
        let mut bios = vec![0u8; 0x8000];
        bios[0..8].copy_from_slice(&[0x00, 0x40, 0x10, 0x00, 0x00, 0x01, 0x00, 0x00]);
        // VBLANK is IRQ4 → autovector 28 (0x70) → handler at 0x500.
        bios[28 * 4..28 * 4 + 4].copy_from_slice(&[0x00, 0x00, 0x05, 0x00]);
        // Handler @ 0x500: bump the interrupt counter, ack VBLANK, return.
        let handler: &[u8] = &[
            0x52, 0xB9, 0x00, 0x40, 0x00, 0x10, // addq.l #1, $00400010
            0x13, 0xFC, 0x00, 0x00, 0x00, 0x8A, 0x00, 0x01, // move.b #0, $008A0001
            0x4E, 0x73, // rte
        ];
        bios[0x500..0x500 + handler.len()].copy_from_slice(handler);
        bios
    }

    /// Tiny game @ $10000: supervisor, then bump the alive counter forever.
    fn tiny_game() -> Vec<u8> {
        let mut game = vec![0u8; 0x20000];
        let main: &[u8] = &[
            0x46, 0xFC, 0x20, 0x00, // move #$2000, sr
            0x52, 0xB9, 0x00, 0x40, 0x00, 0x00, // addq.l #1, $00400000
            0x60, 0xF8, // bra.s loop
        ];
        game[0..main.len()].copy_from_slice(main);
        game
    }

    fn loaded_dev_system() -> SkyhookSystem {
        let rom_set = dev_set(shim_bios(), tiny_game());
        let mut sys = SkyhookSystem::new();
        sys.load_rom_set(&rom_set).unwrap();
        sys
    }

    #[test]
    fn board_is_a_103_marble_system_1() {
        let sys = SkyhookSystem::new();
        assert_eq!(sys.cpu.variant, M68kVariant::M68010);
        // Slapstic 103 powers on to bank 3, Marble hardware exactly.
        assert_eq!(sys.board.slapstic.current_bank(), 3);
    }

    #[test]
    fn map_decodes_documented_windows() {
        let sys = SkyhookSystem::new();
        let map = &sys.board.map;
        assert_eq!(map.region_at(0x00_0000).unwrap().id, Region::Rom.into());
        // The slapstic window (080000-087FFF) is not a map region: it is
        // decoded in the bus and banked by the slapstic.
        assert!(map.region_at(0x08_0000).is_none());
        assert_eq!(map.region_at(0x40_0000).unwrap().id, Region::Ram.into());
        assert_eq!(map.region_at(0x90_0000).unwrap().id, Region::CartRam.into());
        assert_eq!(
            map.region_at(0xA0_0000).unwrap().id,
            Region::Playfield.into()
        );
        assert_eq!(map.region_at(0xA0_2000).unwrap().id, Region::Mob.into());
        assert_eq!(map.region_at(0xA0_3000).unwrap().id, Region::Alpha.into());
        assert_eq!(map.region_at(0xB0_0000).unwrap().id, Region::Palette.into());
    }

    #[test]
    fn blank_set_loads_for_bare_machines() {
        // Registry create_bare path: every sized request answers zeroes.
        let mut sys = SkyhookSystem::new();
        sys.load_rom_set(&RomSet::blank()).unwrap();
        MachineCore::reset(&mut sys);
    }

    #[test]
    fn bios_shim_used_when_real_dumps_missing() {
        let mut bios = shim_bios();
        bios[0..2].copy_from_slice(&[0x12, 0x34]);
        let rom_set = dev_set(bios, tiny_game());
        let mut sys = SkyhookSystem::new();
        sys.load_rom_set(&rom_set).unwrap();
        assert_eq!(sys.bus_read(M, 0x00_0000), 0x1234);
    }

    #[test]
    fn corrupt_real_dumps_error_instead_of_silently_shimming() {
        // Real-named dumps with wrong contents fail checksum: that is
        // corruption, not absence, so the shim must not paper over it.
        let rom_set = RomSet::from_slices(&[
            ("136032.205.l13", &vec![0u8; 0x4000]),
            ("136032.206.l12", &vec![0u8; 0x4000]),
            ("bios.bin", &shim_bios()),
            ("game.bin", &tiny_game()),
            ("saucer_gfx.bin", &vec![0u8; 0x40000]),
            ("saucer_prom.bin", &vec![0u8; 0x400]),
        ]);
        let mut sys = SkyhookSystem::new();
        assert!(matches!(
            sys.load_rom_set(&rom_set),
            Err(RomLoadError::ChecksumMismatch { .. })
        ));
    }

    #[test]
    fn game_bin_loads_flat_at_10000_with_checksums_skipped() {
        // Arbitrary contents load: the file changes on every build, so no
        // checksum can pin it, and it is flat (not even/odd interleaved).
        let mut game = vec![0u8; 0x20000];
        game[0..4].copy_from_slice(&[0xBE, 0xEF, 0xCA, 0xFE]);
        game[0x1FFFC..].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let rom_set = dev_set(shim_bios(), game);
        let mut sys = SkyhookSystem::new();
        sys.load_rom_set(&rom_set).unwrap();
        assert_eq!(sys.bus_read(M, 0x01_0000), 0xBEEF);
        assert_eq!(sys.bus_read(M, 0x02_FFFC), 0xDEAD);
        assert_eq!(sys.bus_read(M, 0x02_FFFE), 0xBEEF);
        // Past the cartridge the image is zero-filled, not game data.
        assert_eq!(sys.bus_read(M, 0x03_0000), 0x0000);
        // The slapstic window the game never touches reads zero-filled too.
        assert_eq!(sys.bus_read(M, 0x08_0000), 0x0000);
    }

    #[test]
    fn missing_game_bin_is_an_error_not_a_blank_boot() {
        let rom_set = RomSet::from_slices(&[
            ("bios.bin", &shim_bios()),
            ("saucer_gfx.bin", &vec![0u8; 0x40000]),
            ("saucer_prom.bin", &vec![0u8; 0x400]),
        ]);
        let mut sys = SkyhookSystem::new();
        assert!(matches!(
            sys.load_rom_set(&rom_set),
            Err(RomLoadError::MissingFile(_))
        ));
    }

    #[test]
    fn saucer_prom_pins_every_entry_to_bank1_4bpp() {
        // Canonical saucer mapping: prom1 0xE0 (bank 1, offset 0), prom2 0xCF
        // (4bpp, colour 0). Both halves, playfield and motion-object.
        let mut prom = vec![0u8; 0x400];
        for &off in &[0x000usize, 0x100] {
            prom[off..off + 0x100].fill(0xE0);
        }
        for &off in &[0x200usize, 0x300] {
            prom[off..off + 0x100].fill(0xCF);
        }
        let rom_set = RomSet::from_slices(&[
            ("bios.bin", &shim_bios()),
            ("game.bin", &tiny_game()),
            ("saucer_gfx.bin", &vec![0u8; 0x40000]),
            ("saucer_prom.bin", &prom),
        ]);
        let mut sys = SkyhookSystem::new();
        sys.load_rom_set(&rom_set).unwrap();
        // offset 0 | bank id 1 | colour 0, on every entry of both lookups.
        assert!(sys.board.playfield.lookup.iter().all(|&e| e == 0x0100));
        assert!(sys.board.playfield.mo_lookup.iter().all(|&e| e == 0x0100));
        // Exactly one decoded bank (plus the blank placeholder), 4bpp.
        assert_eq!(sys.board.playfield.banks.len(), 2);
        assert_eq!(sys.board.playfield.banks[1].bpp, 4);
    }

    #[test]
    fn no_alpha_rom_keeps_the_blank_font_and_still_boots() {
        let mut sys = loaded_dev_system();
        MachineCore::reset(&mut sys);
        assert_eq!(sys.get_cpu_state().pc, 0x0001_0000);
    }

    #[test]
    fn f60000_reports_vblank_and_start_buttons() {
        let mut sys = SkyhookSystem::new();
        // Outside VBLANK (clock at 0 → scanline 0): bit 4 set, bit 7 clear.
        assert_eq!(sys.board.read_f60000() & 0x0090, 0x0010);
        // Inside VBLANK: bit 4 clears.
        sys.board.clock = (VBLANK_SCANLINE as u64) * TIMING.cycles_per_scanline;
        assert_eq!(sys.board.read_f60000() & 0x0010, 0x0000);

        // Start1 is active-low bit 0.
        sys.board.clock = 0;
        sys.handle_input(InputEvent::Button {
            id: InputId(INPUT_START1 as u16),
            pressed: true,
        });
        assert_eq!(sys.board.read_f60000() & 0x0001, 0x0000);
    }

    #[test]
    fn trackball_reads_rotated_counters() {
        let mut sys = SkyhookSystem::new();
        // Move P1's trackball: X +10 (reversed → counter −10 = 246), Y +3. The
        // pending motion is drained into the counters once per frame.
        sys.handle_input(InputEvent::Relative {
            id: CTRL_P1_TRACK_X,
            delta: 10.0,
        });
        sys.handle_input(InputEvent::Relative {
            id: CTRL_P1_TRACK_Y,
            delta: 3.0,
        });
        sys.split().1.begin_frame();
        assert_eq!(
            sys.trackball.each_ref().map(|c| c.counter()),
            [246, 3, 0, 0]
        );

        // The 45-degree rotation: X port = x+y, Y port = x-y. The even read
        // latches both, so the odd read sees the same snapshot.
        let xport = sys.split().1.trackball_read(0xF2_0000); // P1 X
        let yport = sys.split().1.trackball_read(0xF2_0002); // P1 Y
        assert_eq!(xport, 246u16.wrapping_add(3) & 0xFF);
        assert_eq!(yport, 246u16.wrapping_sub(3) & 0xFF);

        // P2 ports are independent and idle at zero.
        assert_eq!(sys.split().1.trackball_read(0xF2_0004), 0);
        assert_eq!(sys.split().1.trackball_read(0xF2_0006), 0);
    }

    /// A frame stepped one cycle at a time folds trackball motion exactly as
    /// a frame run whole does, at the frame's first cycle. The fold used to
    /// live in `run_frame`, so the debugger's path never made it and a
    /// stepped game saw the ball stand still.
    #[test]
    fn the_tick_path_folds_the_trackball_like_run_frame() {
        let roll = |sys: &mut SkyhookSystem| {
            sys.handle_input(InputEvent::Relative {
                id: CTRL_P1_TRACK_Y,
                delta: 3.0,
            });
        };
        let mut whole = loaded_dev_system();
        roll(&mut whole);
        whole.run_frame();

        let mut stepped = loaded_dev_system();
        roll(&mut stepped);
        stepped.step_cycle();
        assert_eq!(
            stepped.trackball[1].counter(),
            3,
            "folded on the frame's first cycle"
        );
        for _ in 1..TIMING.cycles_per_frame() {
            stepped.step_cycle();
        }
        assert_eq!(
            stepped.trackball.each_ref().map(|c| c.counter()),
            whole.trackball.each_ref().map(|c| c.counter())
        );
    }

    /// Frames stepped one cycle at a time end on the same bytes as frames run
    /// whole, across a watchdog fire: the tiny game never kicks, so the
    /// watchdog resets the machine at the end of frame 8. The debugger's
    /// breakpoints rest on this; a frame finished by ticks would otherwise
    /// skip the watchdog and the audio flush and leave a machine a straight
    /// run never reaches.
    #[test]
    fn a_stepped_frame_ends_exactly_like_run_frame() {
        let mut whole = loaded_dev_system();
        let mut stepped = loaded_dev_system();
        MachineCore::reset(&mut whole);
        MachineCore::reset(&mut stepped);
        for frame in 1..=12 {
            whole.run_frame();
            for _ in 0..TIMING.cycles_per_frame() {
                stepped.step_cycle();
            }
            assert!(
                whole.save_state() == stepped.save_state(),
                "frame {frame}: the stepped machine differs"
            );
        }
        assert_eq!(whole.board.watchdog.fires(), 1, "the window spans a fire");
        assert_eq!(stepped.board.watchdog.fires(), 1);
        let (mut a, mut b) = ([0i16; 4096], [0i16; 4096]);
        assert_eq!(
            whole.board.fill_audio(&mut a),
            stepped.board.fill_audio(&mut b),
            "both paths flushed the same audio"
        );
        assert_eq!(a, b);
    }

    /// Boot the dev set on the full board: the shim BIOS vectors into the
    /// game at $10000, the game runs its loop, and the autovectored VBLANK
    /// IRQ fires, with the EEPROM and the sound board untouched.
    #[test]
    fn synthetic_game_boots_from_shim_bios_and_takes_vblank_irq() {
        let mut sys = loaded_dev_system();
        MachineCore::reset(&mut sys);
        assert_eq!(sys.get_cpu_state().pc, 0x0001_0000);

        // Three frames stays under the 8-frame watchdog timeout.
        for _ in 0..3 {
            sys.run_frame();
        }

        // CPU is still executing inside the cartridge.
        let pc = sys.get_cpu_state().pc;
        assert!(
            (0x01_0000..0x03_0000).contains(&pc),
            "PC {pc:#08X} left the game"
        );

        // The "alive" counter advanced → the game loop actually ran.
        let ram = sys.board.map.region_data(Region::Ram);
        let alive = u32::from_be_bytes([ram[0], ram[1], ram[2], ram[3]]);
        assert!(alive > 0, "game loop never ran");

        // The interrupt counter advanced → the autovectored VBLANK IRQ was
        // taken and RTE returned cleanly through the 68010 frame.
        let taken = u32::from_be_bytes([ram[0x10], ram[0x11], ram[0x12], ram[0x13]]);
        assert!(taken > 0, "VBLANK IRQ was never serviced");

        // The game never touches the EEPROM: still erased, zero writes.
        assert_eq!(sys.eeprom_debug(), (0, 0));

        // No sound program, sound latch never touched: CPU held in reset.
        assert!(sys.sound_debug().0, "sound CPU should stay in reset");
    }

    /// The `Watchdog` debug device's registers, read the way a debugger reads
    /// them: through the machine's debug bus, by device name.
    fn watchdog_registers(sys: &SkyhookSystem) -> (u64, u64) {
        use phosphor_core::core::machine::MachineDebug;
        let bus = sys.debug_bus().expect("debug bus");
        let (_, dev) = bus
            .devices()
            .into_iter()
            .find(|(name, _)| *name == "Watchdog")
            .expect("Watchdog device");
        let regs = dev.debug_registers();
        let get = |n: &str| regs.iter().find(|r| r.name == n).unwrap().value;
        (get("count"), get("fires"))
    }

    /// The dev set's tiny game never kicks the watchdog: it fires exactly once,
    /// on the eighth frame, reboots into the game, and the debug device says so.
    #[test]
    fn watchdog_fire_is_visible_on_the_debug_device() {
        let mut sys = loaded_dev_system();
        MachineCore::reset(&mut sys);
        for frame in 1..8 {
            sys.run_frame();
            assert_eq!(watchdog_registers(&sys), (frame, 0), "frame {frame}");
        }
        sys.run_frame();
        assert_eq!(watchdog_registers(&sys), (0, 1), "fires on frame 8");
        // The fire rebooted the machine: the CPU is back at the game's entry.
        assert_eq!(sys.get_cpu_state().pc, 0x0001_0000);
    }

    /// A game that kicks the watchdog in its loop never trips it.
    #[test]
    fn a_kicking_game_never_fires_the_watchdog() {
        let mut game = vec![0u8; 0x20000];
        let main: &[u8] = &[
            0x46, 0xFC, 0x20, 0x00, // move #$2000, sr
            0x13, 0xFC, 0x00, 0x00, 0x00, 0x88, 0x00, 0x01, // move.b #0, $00880001
            0x60, 0xF6, // bra.s loop
        ];
        game[0..main.len()].copy_from_slice(main);
        let mut sys = SkyhookSystem::new();
        sys.load_rom_set(&dev_set(shim_bios(), game)).unwrap();
        MachineCore::reset(&mut sys);
        for _ in 0..40 {
            sys.run_frame();
        }
        assert_eq!(watchdog_registers(&sys).1, 0, "kicked every frame");
    }

    #[test]
    fn disasm_regions_registered() {
        use crate::disasm_registry::{find, regions_for};
        assert_eq!(
            regions_for("skyhook")
                .iter()
                .map(|r| r.region)
                .collect::<Vec<_>>(),
            vec!["main"],
        );
        let main = find("skyhook", "main").expect("main region");
        assert_eq!(main.cpu, DisasmCpu::M68000);
        assert_eq!((main.org, main.size), (0, 0x80000));
    }
}
