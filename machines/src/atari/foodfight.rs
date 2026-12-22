//! Atari Food Fight (1983) — the project's first MC68000-driven arcade machine.
//!
//! Food Fight runs a single Motorola 68000 @ 6.048 MHz against a sparse 24-bit
//! address space (ROM/RAM/sprite/playfield/NVRAM windows plus a band of memory-
//! mapped I/O). Sound is three POKEY chips; there is no sound CPU. Video is a
//! 32×32 column-scan tilemap playfield (8×8, 2bpp) composited with 16×16 2bpp
//! sprites. This module exists primarily to exercise the `M68000` core inside a
//! full board — see `core/src/cpu/m68000/`.
//!
//! Structurally this mirrors [`crate::atari::crystalcastles`] (single Atari CPU + POKEY +
//! analog stick + NVRAM + GfxCache sprite decode), swapping `AddressSpace16` →
//! `AddressSpace32`, the 6502 → `M68000`, and the bitmap pipeline → a tilemap +
//! sprite pipeline.
//!
//! # Schematics
//!
//! | Drawing | Source | Pages |
//! |---|---|---|
//! | `Food Fight Sound`, Atari SP-229 sheet 10A, 2nd printing | `arcarc.xmission.com/PDF_Arcade_Atari_Kee/Food_Fight/Food_Fight_SP-229_2nd_Printing.pdf` | PDF p19, the whole of the game PCB's audio |
//! | `Regulator/Audio II PCB` 035435-01 rev G, SP-229 sheet 2B | same | PDF p4 |
//!
//! Sheets are stored rotated 90 degrees. Sheet numbering is regular: sheet 1A is
//! PDF page 1 and each side advances one page. The same package carries the video
//! sheets 7B, 8A and 8B already read for this board.
//!
//! The audio output is transcribed in
//! [`docs/schematics/foodfight-audio-output.md`](../../docs/schematics/foodfight-audio-output.md).
//! The three POKEYs reach one node through equal 330k legs, so the plain sum below
//! is the board's 1:1:1 weighting, confirmed. Modeled under
//! `phosphor-emulator-034y`: each POKEY's 910 ohm / 0.015 uF load, the antiphase
//! pair's asymmetric coupling (C48 into R49 on `AUDIO-` only), which the
//! cabinet's bridged speaker hears, and the Regulator/Audio II amplifier. The
//! summer's gain of 11 is a scale.
//!
//! Hardware reference: MAME `src/mame/atari/foodf.cpp`.
//!
//! ## Memory map (word bus, big-endian; base windows only, mirrors ignored)
//! ```text
//!   000000-00FFFF  Program ROM (64 KB, interleaved even/odd chips)
//!   014000-01BFFF  Work RAM
//!   01C000-01C0FF  Sprite / motion-object RAM (64 entries × 2 words)
//!   800000-8007FF  Playfield tilemap RAM (32×32, column-scan)
//!   900000-9001FF  NVRAM (X2212, low byte only)
//!   940001         ADC0809 data read (analog stick)
//!   944000-944007  ADC channel select (write)
//!   948000         Digital inputs (SYSTEM, active-low)
//!   948001         Digital outputs (digital_w): flip, NVRAM store, INT acks
//!   950000-9501FF  Palette RAM (256 entries, low byte = RGB)
//!   954000         NVRAM recall
//!   958000         Watchdog reset
//!   A40000-A4001F  POKEY 2     A80000-A8001F  POKEY 1     AC0000-AC001F  POKEY 3
//! ```
//!
//! ## Byte writes on a word bus
//! The 68000 core turns a byte write into a read-modify-write of the containing
//! word, so the board sees a word read (the RMW read) followed by a word write
//! for every byte the game stores into a low-byte I/O register (POKEY, NVRAM,
//! `digital_w`). We take `data & 0xFF` on I/O writes and keep I/O reads
//! side-effect-light, so the stray RMW read is harmless. This is the documented
//! limitation in the m68000 README and the main thing to watch during bring-up.

use crate::atari::regulator_audio::{C9_01_REV_G, RegulatorAudioII};
use phosphor_core::audio::{DcBlocker, SampleRing};
use phosphor_core::core::bus::InterruptState;
use phosphor_core::core::machine::{
    ActionRole, AnalogAxisKind, AudioSource, DefaultBinding, DipApplyTiming, DipChoice, DipOption,
    DipSwitchBank, Direction, InputConfigurable, InputControl, InputEvent, InputId, InputKind,
    KeyId, MachineCore, MouseControl, Nvram, PadAxis, PadControl, Profilable, Renderable,
    SaveState,
};
use phosphor_core::core::{AccessKind, AddressSpace32};
use phosphor_core::core::{Bus, Bus16, BusMaster, TimingConfig, select_byte};
use phosphor_core::cpu::m68000::M68000;
use phosphor_core::cpu::state::M68000State;
use phosphor_core::cpu::{Cpu, CpuStateTrait};
use phosphor_core::device::pokey::{Pokey, PokeyOutputNetwork};
use phosphor_core::gfx::decode::{GfxCache, GfxLayout, decode_gfx};
use phosphor_core::gfx::{combine_weights, compute_resistor_weights};
use phosphor_macros::{BusDebug, MemoryRegion, Saveable};

use crate::disasm_registry::{DisasmCpu, DisasmRegion};
use crate::rom_loader::{RomEntry, RomLoadError, RomRegion, RomSet};
use crate::scanline::ScanlineDriven;
use crate::set_bit_active_low;

// ---------------------------------------------------------------------------
// Address-space regions (backed memory only; I/O is decoded in the Bus impl)
// ---------------------------------------------------------------------------

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, MemoryRegion)]
enum Region {
    Rom = 1,
    Ram = 2,
    SpriteRam = 3,
    Playfield = 4,
}

// ---------------------------------------------------------------------------
// ROM definitions ("foodf" parent, rev 3)
// ---------------------------------------------------------------------------

/// Program ROM: eight 8 KB chips, loaded back-to-back here and de-interleaved
/// into a 64 KB big-endian image in `load_rom_set` (each pair is an
/// even-byte/odd-byte `ROM_LOAD16_BYTE` chip).
///
/// Concatenation order in the loaded buffer:
///   `[301][302][303][204][305][306][307][208]`
/// Pairs (high-byte = even chip, low-byte = odd chip):
///   301/302 → 0x0000, 303/204 → 0x4000, 305/306 → 0x8000, 307/208 → 0xC000
pub static FOODF_PROGRAM_ROM: RomRegion = RomRegion {
    size: 0x10000,
    entries: &[
        RomEntry {
            name: "136020-301.8c",
            size: 0x2000,
            offset: 0x0000,
            crc32: &[0xdfc3d5a8],
        },
        RomEntry {
            name: "136020-302.9c",
            size: 0x2000,
            offset: 0x2000,
            crc32: &[0xef92dc5c],
        },
        RomEntry {
            name: "136020-303.8d",
            size: 0x2000,
            offset: 0x4000,
            crc32: &[0x64b93076],
        },
        RomEntry {
            name: "136020-204.9d",
            size: 0x2000,
            offset: 0x6000,
            crc32: &[0xea596480],
        },
        RomEntry {
            name: "136020-305.8e",
            size: 0x2000,
            offset: 0x8000,
            crc32: &[0xe6cff1b1],
        },
        RomEntry {
            name: "136020-306.9e",
            size: 0x2000,
            offset: 0xA000,
            crc32: &[0x95159a3e],
        },
        RomEntry {
            name: "136020-307.8f",
            size: 0x2000,
            offset: 0xC000,
            crc32: &[0x17828dbb],
        },
        RomEntry {
            name: "136020-208.9f",
            size: 0x2000,
            offset: 0xE000,
            crc32: &[0x608690c9],
        },
    ],
};

/// The 68000 program as it appears at `000000-00FFFF`: the eight chips loaded
/// back-to-back by [`FOODF_PROGRAM_ROM`], then de-interleaved even/odd into a
/// big-endian 64 KB image, the even chip supplying the high byte of each word.
///
/// Shared by the board's ROM load and by the disassembler's region below, which
/// have to agree: reading the raw concatenation instead would put every word's
/// halves 8 KB apart and disassemble to noise.
pub fn load_program_image(rom_set: &RomSet) -> Result<Vec<u8>, RomLoadError> {
    let chips = FOODF_PROGRAM_ROM.load(rom_set)?;
    let mut image = vec![0u8; 0x1_0000];
    // (dst_base, odd_chip_offset, even_chip_offset)
    const PAIRS: [(usize, usize, usize); 4] = [
        (0x0000, 0x0000, 0x2000),
        (0x4000, 0x4000, 0x6000),
        (0x8000, 0x8000, 0xA000),
        (0xC000, 0xC000, 0xE000),
    ];
    for (dst, odd, even) in PAIRS {
        for i in 0..0x2000 {
            image[dst + 2 * i] = chips[even + i]; // even address = high byte
            image[dst + 2 * i + 1] = chips[odd + i]; // odd address = low byte
        }
    }
    Ok(image)
}

inventory::submit! {
    DisasmRegion {
        machine: "foodfight",
        region: "main",
        cpu: DisasmCpu::M68000,
        org: 0,
        size: FOODF_PROGRAM_ROM.size as u32,
        load: load_program_image,
    }
}

/// Playfield tile ROM: 8 KB, 8×8 2bpp, 512 tiles.
pub static FOODF_TILE_ROM: RomRegion = RomRegion {
    size: 0x2000,
    entries: &[RomEntry {
        name: "136020-109.6lm",
        size: 0x2000,
        offset: 0x0000,
        crc32: &[0xc13c90eb],
    }],
};

/// Sprite ROM: two 8 KB halves (RGN_FRAC 1/2), 16×16 2bpp, 256 sprites.
pub static FOODF_SPRITE_ROM: RomRegion = RomRegion {
    size: 0x4000,
    entries: &[
        RomEntry {
            name: "136020-110.4e",
            size: 0x2000,
            offset: 0x0000,
            crc32: &[0x8870e3d6],
        },
        RomEntry {
            name: "136020-111.4d",
            size: 0x2000,
            offset: 0x2000,
            crc32: &[0x84372edf],
        },
    ],
};

/// Factory-default NVRAM contents (X2212), shipped in the MAME romset. Loaded
/// as the initial NVRAM so the game boots past its checksum check instead of
/// reporting a failure; a player's saved NVRAM file overrides this at startup.
pub static FOODF_NVRAM: RomRegion = RomRegion {
    size: 0x100,
    entries: &[RomEntry {
        name: "foodf.nv",
        size: 0x100,
        offset: 0x0000,
        crc32: &[0xa4186b13],
    }],
};

// ---------------------------------------------------------------------------
// Gfx layouts (translated from MAME charlayout / spritelayout)
// ---------------------------------------------------------------------------

/// 8×8 tiles, 2bpp, 512 tiles in 0x2000. MAME's charlayout planes are
/// `{ 0, 4 }`; `decode_gfx` orders `plane_offsets` LSB-first (entry 0 = pen
/// bit 0), the reverse of MAME's MSB-first `planeoffset`, so the list is
/// reversed to `{4, 0}`. (Getting this wrong swaps pen 1 ↔ pen 2.)
const FOODF_TILE_LAYOUT: GfxLayout<'static> = GfxLayout {
    plane_offsets: &[4, 0],
    x_offsets: &[64, 65, 66, 67, 0, 1, 2, 3],
    y_offsets: &[0, 8, 16, 24, 32, 40, 48, 56],
    char_increment: 128,
};

/// 16×16 sprites, 2bpp. RGN_FRAC(1,2) ⇒ one plane lives 0x10000 bits into the
/// 0x4000-byte region, the other at bit 0. MAME's spritelayout planes are
/// `{ RGN_FRAC(1,2), 0 } = { 0x10000, 0 }`; reversed here for `decode_gfx`'s
/// LSB-first convention (entry 0 = pen bit 0).
const FOODF_SPRITE_LAYOUT: GfxLayout<'static> = GfxLayout {
    plane_offsets: &[0, 0x10000],
    x_offsets: &[
        128, 129, 130, 131, 132, 133, 134, 135, 0, 1, 2, 3, 4, 5, 6, 7,
    ],
    y_offsets: &[
        0, 8, 16, 24, 32, 40, 48, 56, 64, 72, 80, 88, 96, 104, 112, 120,
    ],
    char_increment: 256,
};

// ---------------------------------------------------------------------------
// Input IDs
// ---------------------------------------------------------------------------

pub const INPUT_COIN1: u8 = 0;
pub const INPUT_COIN2: u8 = 1;
pub const INPUT_START1: u8 = 2;
pub const INPUT_START2: u8 = 3;
pub const INPUT_SERVICE: u8 = 4;
pub const INPUT_P1_THROW: u8 = 5;
pub const INPUT_P2_THROW: u8 = 6;
pub const INPUT_P1_LEFT: u8 = 7;
pub const INPUT_P1_RIGHT: u8 = 8;
pub const INPUT_P1_UP: u8 = 9;
pub const INPUT_P1_DOWN: u8 = 10;
/// Self-test / operator switch (SYSTEM bit 7). Hold at boot — or toggle in
/// attract — to enter Food Fight's test menu, where the NVRAM/high-score reset
/// lives.
pub const INPUT_SELFTEST: u8 = 11;

pub const ANALOG_P1_X: u8 = 0;
pub const ANALOG_P1_Y: u8 = 1;
pub const ANALOG_P2_X: u8 = 2;
pub const ANALOG_P2_Y: u8 = 3;

// Typed control ids for the analog axes (distinct from the 0..=11 digital ids).
const CTRL_P1_STICK_X: InputId = InputId(12);
const CTRL_P1_STICK_Y: InputId = InputId(13);
const CTRL_P2_STICK_X: InputId = InputId(14);
const CTRL_P2_STICK_Y: InputId = InputId(15);

/// Typed logical controls. Default bindings mirror the legacy name-matched
/// defaults: the P1 stick axes map to the mouse; the P2 stick axes have no
/// default (the legacy frontend only bound the first two analog axes).
const FOODF_CONTROLS: &[InputControl] = &[
    InputControl {
        id: InputId(INPUT_COIN1 as u16),
        stable_name: "coin1",
        label: "Coin",
        kind: InputKind::Coin,
        player: None,
        default_bindings: crate::input_defaults::COIN,
    },
    InputControl {
        id: InputId(INPUT_COIN2 as u16),
        stable_name: "coin2",
        label: "Coin 2",
        kind: InputKind::Coin,
        player: None,
        default_bindings: &[],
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
        label: "Service",
        kind: InputKind::Service,
        player: None,
        default_bindings: crate::input_defaults::SERVICE,
    },
    InputControl {
        id: InputId(INPUT_P1_THROW as u16),
        stable_name: "p1_throw",
        label: "P1 Throw",
        kind: InputKind::Action(ActionRole::Primary),
        player: Some(1),
        default_bindings: &[],
    },
    InputControl {
        id: InputId(INPUT_P2_THROW as u16),
        stable_name: "p2_throw",
        label: "P2 Throw",
        kind: InputKind::Action(ActionRole::Primary),
        player: Some(2),
        default_bindings: &[],
    },
    InputControl {
        id: InputId(INPUT_P1_LEFT as u16),
        stable_name: "p1_left",
        label: "P1 Left",
        kind: InputKind::DigitalDirection {
            direction: Direction::Left,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_LEFT_NO_STICK,
    },
    InputControl {
        id: InputId(INPUT_P1_RIGHT as u16),
        stable_name: "p1_right",
        label: "P1 Right",
        kind: InputKind::DigitalDirection {
            direction: Direction::Right,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_RIGHT_NO_STICK,
    },
    InputControl {
        id: InputId(INPUT_P1_UP as u16),
        stable_name: "p1_up",
        label: "P1 Up",
        kind: InputKind::DigitalDirection {
            direction: Direction::Up,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_UP_NO_STICK,
    },
    InputControl {
        id: InputId(INPUT_P1_DOWN as u16),
        stable_name: "p1_down",
        label: "P1 Down",
        kind: InputKind::DigitalDirection {
            direction: Direction::Down,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_DOWN_NO_STICK,
    },
    InputControl {
        id: InputId(INPUT_SELFTEST as u16),
        stable_name: "self_test",
        label: "Self-Test",
        kind: InputKind::Service,
        player: None,
        default_bindings: &[DefaultBinding::Key(KeyId::T)],
    },
    InputControl {
        id: CTRL_P1_STICK_X,
        stable_name: "p1_stick_x",
        label: "P1 Stick X",
        kind: InputKind::AnalogAxis {
            axis: AnalogAxisKind::X,
        },
        player: Some(1),
        // THE LEFT STICK, because that is the stick this board's control is.
        // Food Fight's is a true analog stick read through an ADC0809, so the
        // pad's left stick assigns it directly and gets the whole range.
        //
        // Which is only possible because the digital directions below use the
        // `_NO_STICK` defaults. The shared P1_LEFT/RIGHT bind LeftX as signed
        // digital as well, and that path drives the SAME ADC channel through
        // `update_p1_stick`, which produces only 0x00, 0x7F or 0xFF. With both
        // on one axis the digital half wins and the stick reads as eight
        // directions, which is what it did.
        default_bindings: &[
            DefaultBinding::Mouse(MouseControl::AxisX),
            DefaultBinding::Pad(PadControl::FullAxis(PadAxis::LeftX)),
        ],
    },
    InputControl {
        id: CTRL_P1_STICK_Y,
        stable_name: "p1_stick_y",
        label: "P1 Stick Y",
        kind: InputKind::AnalogAxis {
            axis: AnalogAxisKind::Y,
        },
        player: Some(1),
        default_bindings: &[
            DefaultBinding::Mouse(MouseControl::AxisY),
            DefaultBinding::Pad(PadControl::FullAxis(PadAxis::LeftY)),
        ],
    },
    InputControl {
        id: CTRL_P2_STICK_X,
        stable_name: "p2_stick_x",
        label: "P2 Stick X",
        kind: InputKind::AnalogAxis {
            axis: AnalogAxisKind::X,
        },
        player: Some(2),
        default_bindings: &[],
    },
    InputControl {
        id: CTRL_P2_STICK_Y,
        stable_name: "p2_stick_y",
        label: "P2 Stick Y",
        kind: InputKind::AnalogAxis {
            axis: AnalogAxisKind::Y,
        },
        player: Some(2),
        default_bindings: &[],
    },
];

// ---------------------------------------------------------------------------
// Timing
// ---------------------------------------------------------------------------
// Master clock 12.096 MHz. CPU = pixel clock = master/2 = 6.048 MHz, so CPU
// cycles map 1:1 to pixel clocks: HTOTAL 384, VTOTAL 259 → 384 cycles/scanline,
// 259 scanlines/frame, ~60.8 Hz. Display 256×224 (visible h 0-256, v 0-224).
const TIMING: TimingConfig = TimingConfig {
    cpu_clock_hz: 6_048_000,
    cycles_per_scanline: 384,
    total_scanlines: 259,
    display_width: 256,
    display_height: 224,
    display_aspect: Some((4, 3)),
};

/// The board's crystal and everything divided out of it.
///
/// One 12.096 MHz crystal: the 68000 and the pixel clock share master/2, and
/// the POKEYs run at master/20.
pub fn clock_tree() -> phosphor_core::core::ClockTree {
    use phosphor_core::core::{ClockDomainName as Clk, ClockTree, RootId};
    let mut t = ClockTree::new(12_096_000);
    let cpu = t.add_domain(Clk::Cpu, RootId::MAIN, 1, 2); // 6.048 MHz 68000
    let dot = t.add_domain(Clk::Pixel, RootId::MAIN, 1, 2); // same clock as the CPU
    t.add_domain(Clk::Pokey, RootId::MAIN, 1, 20); // 604.8 kHz
    t.set_step_domain(cpu);
    // CPU and pixel clock are the same signal, so HTOTAL is the cycle count.
    t.set_raster(dot, 384, 0);
    t
}

/// POKEY runs at master/20 = 604.8 kHz, i.e. one POKEY clock per 10 CPU cycles.
const POKEY_CLOCK_HZ: u32 = 604_800;
const CPU_PER_POKEY: u64 = 10;

/// Each POKEY's pin 37 load, sheet 10A: 910 ohm to +5 V and 0.015 uF mylar to
/// ground (R73/C54, R72/C53, R74/C55). Tempest's capacitor against a resistor
/// eleven times smaller, so the corner runs from 11.7 kHz with the chip silent
/// upward: above the band, but the stiff pull-up also sets how much a loud mix
/// compresses.
const FOODF_POKEY_LOAD: PokeyOutputNetwork = PokeyOutputNetwork {
    pullup_ohms: 910.0,
    supply_v: 5.0,
    load_farads: 0.015e-6,
};

/// C48 and R49, the coupling into the `AUDIO-` inverter.
const C48: f64 = 0.1e-6;
const R49: f64 = 100_000.0;

/// First blanked scanline, where VBLANK rises and IRQ2 with it.
const VBLANK_SCANLINE: u16 = 224;

/// Scanlines where 32V rises, and IRQ1 with it.
///
/// The vertical counter's 32V tap clocks a 74LS74 with its D input grounded and
/// its preset driven by INT3RST-, so the request is *set* by that divider's
/// rising edge and cleared only when the program pulses digital-output bit 2.
/// 32V is high for lines 32-63, 96-127, 160-191 and 224-255, which puts the
/// rising edges here.
///
/// The last of the four coincides with [`VBLANK_SCANLINE`] by construction: the
/// two request latches drive IPL0- and IPL1- directly, so a frame's fourth 32V
/// edge lands on the same line as VBLANK and the CPU sees level 3 rather than
/// two separate requests. Nothing is lost, because each handler clears only its
/// own latch: the level-3 vector runs the VBLANK handler, which acks bit 3, and
/// the still-pending 32V request is taken as level 1 on the very next
/// instruction boundary.
const SCANLINE_INT_LINES: [u16; 4] = [32, 96, 160, VBLANK_SCANLINE];

const PLAYFIELD_ROWS: usize = 32;

/// Native visible raster. There is no vertical offset on this board: the beam
/// draws native row `n` during scanline `n`, and everything from
/// [`VBLANK_SCANLINE`] to `total_scanlines` is blanked.
const VISIBLE_WIDTH: usize = TIMING.display_width as usize; // 256
const VISIBLE_HEIGHT: usize = TIMING.display_height as usize; // 224

// ---------------------------------------------------------------------------
// FoodFightSystem
// ---------------------------------------------------------------------------

/// Food Fight's hardware, everything the 68000 talks *to*. Held apart from the
/// CPU so a cycle dispatches at a concrete bus rather than a trait object (see
/// `docs/designs/concrete-bus-dispatch.md`).
#[derive(BusDebug, Saveable)]
#[save_version(1)]
#[save_tlv]
#[save_after_load(clamp_adc_channel)]
pub struct FoodFightBoard {
    /// The address space persists its own writable regions: work RAM, sprite
    /// RAM and the playfield here.
    #[debug_map(cpu = 0)]
    #[save(id = 1)]
    map: AddressSpace32,
    /// POKEY 1, 2, 3 (index 0 = chip "pokey1" at 0xA80000).
    #[debug_device("POKEY")]
    #[save(id = 2)]
    pokey: [Pokey; 3],

    // Graphics (not CPU-addressable)
    #[save_skip]
    tile_cache: GfxCache, // 512 × 8×8 × 2bpp
    #[save_skip]
    sprite_cache: GfxCache, // 256 × 16×16 × 2bpp

    // Palette: 256 entries, low byte written by the CPU, pre-converted to RGB24.
    #[save(id = 3)]
    palette_ram: [u8; 256],
    /// Expanded from `palette_ram`, and saved beside it rather than rebuilt:
    /// the rebuild ran only from `reset` and from a load, so forgetting it left
    /// the board showing the palette from before the load.
    #[save(id = 4)]
    palette_rgb: [(u8, u8, u8); 256],

    // NVRAM (X2212): 256 low-byte cells at 0x900000-9001FF.
    #[save(id = 5)]
    nvram: [u8; 256],

    // Analog stick ADC channels: [0]=P2 Y, [1]=P1 Y, [2]=P2 X, [3]=P1 X
    // (MAME adc in_callbacks); selected channel latched by writes to 0x944000.
    #[save(id = 6)]
    stick: [u8; 4],
    /// The latched ADC channel, three bits wide as the address decode makes it.
    #[save(id = 7)]
    adc_channel: u8,
    // P1 digital direction state (keyboard play drives the ADC stick).
    #[save_skip]
    p1_left: bool,
    #[save_skip]
    p1_right: bool,
    #[save_skip]
    p1_up: bool,
    #[save_skip]
    p1_down: bool,

    // Digital SYSTEM port (active-low): see set_input.
    #[save(id = 8)]
    system_input: u8,
    #[save(id = 9)]
    dip_switches: u8,

    #[save(id = 10)]
    playfield_flip: bool,

    // Autovectored interrupt latches (held until acked via digital_w).
    #[save(id = 11)]
    scanline_int: bool, // IRQ1 (32V)
    #[save(id = 12)]
    video_int: bool, // IRQ2 (VBLANK)

    #[save(id = 13)]
    clock: u64,
    #[save(id = 14)]
    watchdog_count: u8,

    /// Samples already mixed and waiting for the frontend to drain, which the
    /// next frame refills.
    #[save_skip(default = SampleRing::with_capacity(2048))]
    audio_buffer: SampleRing<i16>,
    // Save id 15 was the single 10 Hz coupling these replaced, and is retired.
    /// C48 0.1 uF into R49 100k at the `AUDIO-` inverter's virtual ground, a
    /// high-pass at 15.9 Hz on that leg alone.
    #[save(id = 16)]
    audio_minus_coupling: DcBlocker,
    /// The Regulator/Audio II PCB's amplifier, 035435-01 rev G. Its input
    /// coupling C6 is the first series capacitor on `AUDIO+`, which is
    /// DC-coupled from the POKEY pins.
    #[save(id = 17)]
    amp: RegulatorAudioII,

    /// Display framebuffer (native 256x224 RGB), filled one row at a time as
    /// the beam reaches each visible scanline.
    ///
    /// A row holds what the beam drew on that line, out of the playfield RAM,
    /// sprite RAM, the palette and the flip latch as they stood at that line's
    /// boundary. This board raises IRQ1 three times inside the visible window
    /// (scanlines 32, 96 and 160), so it is built to be reprogrammed mid-frame
    /// and rows above such a write genuinely differ from rows below it.
    ///
    /// Consequence worth knowing: the picture a completed frame presents does
    /// *not* contain that frame's own vblank writes, because the beam had
    /// already passed. The whole-frame render this replaced did contain them.
    ///
    /// Derived output, so not saved, and not seeded after a load: the rows of
    /// the next frame overwrite every one of them.
    #[save_skip]
    pub(crate) framebuffer: Vec<u8>,
}

/// Atari Food Fight (1983): a 68000 beside the board it drives.
#[derive(BusDebug, Saveable)]
#[save_version(1)]
#[save_tlv]
pub struct FoodFightSystem {
    #[debug_cpu("M68000")]
    #[save(id = 1)]
    cpu: M68000,
    #[debug_bus]
    #[save(id = 2)]
    pub board: FoodFightBoard,
}

/// One CPU cycle: the scanline boundary, the POKEYs, then the 68000 against the
/// board, which *is* the bus.
///
/// This is the debugger's path: it tests the frame position on every cycle so
/// that single-stepping still crosses scanline boundaries. A whole frame goes
/// through [`run_scanlines`], which hoists that test out.
#[inline]
pub fn tick(cpu: &mut M68000, board: &mut FoodFightBoard) {
    Drive { cpu, board }.tick();
}

/// The CPU and the board as two disjoint borrows, which is what lets a cycle
/// dispatch at a concrete type while the shared drive stays generic.
struct Drive<'a> {
    cpu: &'a mut M68000,
    board: &'a mut FoodFightBoard,
}

impl ScanlineDriven for Drive<'_> {
    const TIMING: phosphor_core::core::machine::TimingConfig = TIMING;

    fn clock(&mut self) -> u64 {
        self.board.clock
    }

    fn begin_scanline(&mut self, scanline: u64) {
        self.board.begin_scanline(scanline);
    }

    #[inline]
    fn step_cycle(&mut self) {
        step_cycle(self.cpu, self.board);
    }
}

/// The part of a cycle with no scanline-boundary test in it.
#[inline]
fn step_cycle(cpu: &mut M68000, board: &mut FoodFightBoard) {
    board.begin_cycle(cpu);
    cpu.execute_cycle(board, BusMaster::Cpu(0));
    board.clock += 1;
}

/// Run `cycles` CPU cycles, scanline-outer and cycle-inner. The caller must
/// start on a scanline boundary and pass a multiple of `cycles_per_scanline`;
/// the debugger's off-boundary stepping goes through [`tick`] instead.
pub fn run_scanlines(cpu: &mut M68000, board: &mut FoodFightBoard, cycles: u64) {
    Drive { cpu, board }.run_scanlines(cycles);
}

/// Run one frame's worth of CPU cycles. Whole scanlines go through
/// [`run_scanlines`]; a partial scanline at either end (only after the debugger
/// has left the clock off-boundary) goes through [`tick`].
pub fn run_frame(cpu: &mut M68000, board: &mut FoodFightBoard) {
    Drive { cpu, board }.run_frame();
}

impl FoodFightSystem {
    pub fn new() -> Self {
        Self {
            cpu: M68000::new(),
            board: FoodFightBoard::new(),
        }
    }

    /// Advance one CPU cycle, returning the instruction-boundary mask.
    pub fn step_cycle(&mut self) -> u32 {
        tick(&mut self.cpu, &mut self.board);
        u32::from(self.cpu.at_instruction_boundary())
    }

    pub fn load_rom_set(&mut self, rom_set: &RomSet) -> Result<(), RomLoadError> {
        self.board.load_rom_set(rom_set)
    }

    pub fn get_cpu_state(&self) -> M68000State {
        self.cpu.snapshot()
    }

    /// Read the CPU-facing bus, side effects and all. Distinct from the
    /// debugger's `BusDebug::peek`/`poke`, which avoid side effects.
    pub fn bus_read(&mut self, master: BusMaster, addr: u32) -> u16 {
        self.board.read(master, addr)
    }

    /// Write the CPU-facing bus, side effects and all. See [`Self::bus_read`].
    pub fn bus_write(&mut self, master: BusMaster, addr: u32, data: u16) {
        self.board.write(master, addr, data);
    }
}

impl Default for FoodFightBoard {
    fn default() -> Self {
        Self::new()
    }
}

impl FoodFightBoard {
    fn build_map() -> AddressSpace32 {
        let mut map = AddressSpace32::new();
        map.region(
            Region::Rom,
            "Program ROM",
            0x00_0000,
            0x1_0000,
            AccessKind::ReadOnly,
        )
        .region(
            Region::Ram,
            "Work RAM",
            0x01_4000,
            0x8000,
            AccessKind::ReadWrite,
        )
        .region(
            Region::SpriteRam,
            "Sprite RAM",
            0x01_C000,
            0x100,
            AccessKind::ReadWrite,
        )
        .region(
            Region::Playfield,
            "Playfield",
            0x80_0000,
            0x800,
            AccessKind::ReadWrite,
        );
        map
    }

    pub fn new() -> Self {
        let rate = phosphor_core::audio::host_sample_rate();
        let pokey = || {
            let mut p = Pokey::with_clock(POKEY_CLOCK_HZ, rate);
            p.set_output_network(FOODF_POKEY_LOAD);
            p
        };
        let mut sys = Self {
            map: Self::build_map(),
            pokey: [pokey(), pokey(), pokey()],
            tile_cache: GfxCache::new(512, 8, 8),
            sprite_cache: GfxCache::new(256, 16, 16),
            palette_ram: [0; 256],
            palette_rgb: [(0, 0, 0); 256],
            nvram: [0; 256],
            stick: [0x7F; 4],
            adc_channel: 0,
            p1_left: false,
            p1_right: false,
            p1_up: false,
            p1_down: false,
            system_input: 0xFF,
            dip_switches: 0x00,
            playfield_flip: false,
            scanline_int: false,
            video_int: false,
            clock: 0,
            watchdog_count: 0,
            audio_buffer: SampleRing::with_capacity(2048),
            audio_minus_coupling: DcBlocker::with_cutoff(
                (1.0 / (std::f64::consts::TAU * R49 * C48)) as f32,
                rate,
            ),
            amp: RegulatorAudioII::new(C9_01_REV_G, rate),
            framebuffer: vec![0u8; VISIBLE_WIDTH * VISIBLE_HEIGHT * 3],
        };
        sys.refresh_dip_pots();
        sys
    }

    pub fn load_rom_set(&mut self, rom_set: &RomSet) -> Result<(), RomLoadError> {
        let image = load_program_image(rom_set)?;
        self.map.load_region(Region::Rom, &image);

        let tiles = FOODF_TILE_ROM.load(rom_set)?;
        self.tile_cache = decode_gfx(&tiles, 0, 512, &FOODF_TILE_LAYOUT);

        let sprites = FOODF_SPRITE_ROM.load(rom_set)?;
        self.sprite_cache = decode_gfx(&sprites, 0, 256, &FOODF_SPRITE_LAYOUT);

        // Factory-default NVRAM (optional — the game reinitializes if absent).
        if let Ok(nv) = FOODF_NVRAM.load(rom_set) {
            let len = nv.len().min(self.nvram.len());
            self.nvram[..len].copy_from_slice(&nv[..len]);
        }

        Ok(())
    }

    pub fn clock(&self) -> u64 {
        self.clock
    }

    /// Bring the latched ADC channel back into the three bits the address
    /// decode gives it, after a load.
    ///
    /// The write path masks with `0x07`, so nothing this writer emits is out of
    /// range; the mask is here because a save is an input.
    fn clamp_adc_channel(&mut self) {
        self.adc_channel &= 0x07;
    }

    /// Feed the DIP switches to POKEY 1's pot inputs. The hardware wires each
    /// DIP bit to a POKEY pot line (`pot_r` returns `(dsw >> n) << 7`); the game
    /// reads the DIP byte back through POKEY POT0-7.
    fn refresh_dip_pots(&mut self) {
        for n in 0..8 {
            let level = if self.dip_switches & (1 << n) != 0 {
                0x80
            } else {
                0x00
            };
            self.pokey[0].set_pot_input(n, level);
        }
    }

    /// Digital outputs latch at 0x948001 (low byte).
    fn digital_w(&mut self, data: u8) {
        self.playfield_flip = data & 0x01 != 0;
        // bit 1 = NVRAM store (we persist NVRAM unconditionally — no-op here)
        if data & 0x04 == 0 {
            self.scanline_int = false; // INT1 ack (active-low)
        }
        if data & 0x08 == 0 {
            self.video_int = false; // INT2 ack (active-low)
        }
        // bits 4-5 LEDs, bits 6-7 coin counters — not modelled
    }

    /// Recompute one RGB24 palette entry. Low byte: R=bits0-2, G=bits3-5,
    /// B=bits6-7, through 1K/470/220Ω resistor weights (no pulldown).
    ///
    /// Scaling each ladder to its own 255 looks like the defect the Zaxxon
    /// family had, where a two-bit blue ladder must stop short of the three-bit
    /// ones, but it is exact here. With no pulldown nothing loads the ladders,
    /// so each one with every bit on reaches the full drive whatever its
    /// conductance, and the shared cross-network scale changes nothing.
    /// `palette_matches_the_shared_scale_model` holds this against that model.
    fn update_palette_entry(&mut self, idx: usize) {
        let rgb3 = compute_resistor_weights(&[1000.0, 470.0, 220.0], None);
        let b2 = compute_resistor_weights(&[470.0, 220.0], None);
        let d = self.palette_ram[idx];
        let r = combine_weights(&rgb3, &[d & 1, (d >> 1) & 1, (d >> 2) & 1]);
        let g = combine_weights(&rgb3, &[(d >> 3) & 1, (d >> 4) & 1, (d >> 5) & 1]);
        let b = combine_weights(&b2, &[(d >> 6) & 1, (d >> 7) & 1]);
        self.palette_rgb[idx] = (r, g, b);
    }

    /// Drive the P1 ADC stick from held direction keys (center = 0x7F).
    fn update_p1_stick(&mut self) {
        // stick[3] = P1 X, stick[1] = P1 Y. These store the raw stick position
        // (left/up = 0x00, right/down = 0xFF); the PORT_REVERSE mirroring is
        // applied when the ADC is read, so both axes end up flipped in-game.
        self.stick[3] = if self.p1_left {
            0x00
        } else if self.p1_right {
            0xFF
        } else {
            0x7F
        };
        self.stick[1] = if self.p1_up {
            0x00
        } else if self.p1_down {
            0xFF
        } else {
            0x7F
        };
    }

    /// Effective interrupt level from the latches (IRQ3 when both pending).
    fn interrupt_level(&self) -> u8 {
        match (self.scanline_int, self.video_int) {
            (true, true) => 3,
            (false, true) => 2,
            (true, false) => 1,
            (false, false) => 0,
        }
    }

    /// Board work that only happens on the first cycle of a scanline: the
    /// raster interrupt latches, and compositing the row the beam is about to
    /// draw.
    ///
    /// Both were already scanline-boundary work; the interrupts used to test
    /// the frame position again inside [`Self::begin_cycle`], on every cycle, which
    /// is exactly the test [`run_scanlines`] exists to hoist out.
    ///
    /// `scanline` is 0..259 and the visible window is `[0, 224)`, so walking
    /// `0..total_scanlines` draws exactly the visible rows. Public because the
    /// picture only exists once the beam has passed over it: a caller that
    /// wants a frame without running CPU cycles has to step the beam itself.
    pub fn begin_scanline(&mut self, scanline: u64) {
        let line = scanline as u16;
        if SCANLINE_INT_LINES.contains(&line) {
            self.scanline_int = true;
        }
        if line == VBLANK_SCANLINE {
            self.video_int = true;
        }

        if (scanline as usize) < VISIBLE_HEIGHT {
            self.render_scanline(scanline as usize);
        }
    }

    /// Board work that leads a CPU cycle: the POKEYs on their divider and the
    /// debugger's attribution latch.
    fn begin_cycle(&mut self, cpu: &M68000) {
        // POKEY runs at master/20 = one tick per 10 CPU cycles.
        if self.clock.is_multiple_of(CPU_PER_POKEY) {
            for p in &mut self.pokey {
                p.tick();
            }
        }

        // Latch watchpoint attribution context before CPU execution.
        if self.map.debug_active() {
            let pc = cpu.at_instruction_boundary().then_some(cpu.pc());
            self.map.latch_access_context(self.clock, pc);
        }
    }

    // -----------------------------------------------------------------------
    // Rendering (per scanline, from the state as it stands at each row)
    // -----------------------------------------------------------------------

    /// Copy the latest framebuffer into the frontend's `buffer`.
    ///
    /// This does not draw. Each visible row was composited at its own scanline
    /// boundary in [`render_scanline`](Self::render_scanline) as the beam
    /// reached it.
    fn render(&self, buffer: &mut [u8]) {
        buffer.copy_from_slice(&self.framebuffer);
    }

    /// Draw one visible scanline into the framebuffer, out of the video state
    /// as it stands at that line's boundary.
    ///
    /// `sy` is a native row in `[0, VISIBLE_HEIGHT)`, drawn during the scanline
    /// of the same number. The playfield covers every pixel of the row (its pen
    /// 0 is opaque), so there is no backdrop fill; sprites then composite over
    /// it. Both layers read the palette and the flip latch here, so a mid-frame
    /// write to either splits the picture at the row it lands on — which this
    /// board is built to do, raising IRQ1 at scanlines 32, 96 and 160.
    ///
    /// No empty-cache guard: unlike the other boards in this epic, both caches
    /// are allocated at full size in [`FoodFightBoard::new`] and merely filled
    /// by `load_rom_set`, so a bare board indexes zeroes rather than panicking.
    ///
    /// No sprite sampling lead is added either. W3's line-buffer delay would
    /// put row `r`'s objects one line earlier, but this board's `ypos` carries
    /// no such term and the schematic reading (`docs/schematics/
    /// sprite-list-scan.md`) does not establish the buffer's alternation, so
    /// the existing constant is left exactly as it was.
    fn render_scanline(&mut self, sy: usize) {
        // The row's playfield pens (0-3), kept for the sprite priority test.
        let mut pf_pen = [0u8; VISIBLE_WIDTH];
        let mut pixels = [(0u8, 0u8, 0u8); VISIBLE_WIDTH];

        self.draw_playfield_row(&mut pixels, &mut pf_pen, sy);
        self.draw_sprites_row(&mut pixels, &pf_pen, sy);

        let out = sy * VISIBLE_WIDTH * 3;
        for (x, &(r, g, b)) in pixels.iter().enumerate() {
            let o = out + x * 3;
            self.framebuffer[o] = r;
            self.framebuffer[o + 1] = g;
            self.framebuffer[o + 2] = b;
        }
    }

    /// Composite the playfield into one native row.
    ///
    /// The tilemap is column-scan (`index = col * rows + row`) and scrolls left
    /// by 8 pixels, with cocktail flip mirroring the source coordinates. The
    /// grid row and the line inside the tile are fixed by `sy`, so they come
    /// out of the loop; the map word and the tile's 8-pixel line are fetched
    /// once per tile column rather than once per pixel, which is 32 fetches a
    /// row instead of 256.
    ///
    /// Cached on the column index rather than on a span, so the flipped case
    /// (which walks the source backwards) and the scroll's wrap at 256 need no
    /// special case of their own.
    fn draw_playfield_row(
        &self,
        pixels: &mut [(u8, u8, u8); VISIBLE_WIDTH],
        pf_pen: &mut [u8; VISIBLE_WIDTH],
        sy: usize,
    ) {
        let playfield = self.map.region_data(Region::Playfield);
        let flip = self.playfield_flip;

        let dy = if flip { VISIBLE_HEIGHT - 1 - sy } else { sy };
        let tile_row = dy / 8; // no vertical scroll
        let py = if flip { 7 - (dy % 8) } else { dy % 8 };

        let mut cached_col = usize::MAX;
        let mut color = 0usize;
        let mut line: &[u8] = &[];

        for (sx, (p, pen_out)) in pixels.iter_mut().zip(pf_pen.iter_mut()).enumerate() {
            let dx = if flip { VISIBLE_WIDTH - 1 - sx } else { sx };
            // Playfield scrolls left by 8 pixels.
            let src_x = (dx as i32 - 8).rem_euclid(256) as usize;
            let tile_col = src_x / 8;

            if tile_col != cached_col {
                cached_col = tile_col;
                let mem = tile_col * PLAYFIELD_ROWS + tile_row;
                let word = if mem * 2 + 1 < playfield.len() {
                    u16::from_be_bytes([playfield[mem * 2], playfield[mem * 2 + 1]])
                } else {
                    0
                };
                let code = ((word & 0xFF) | ((word >> 7) & 0x100)) as usize;
                color = ((word >> 8) & 0x3F) as usize;
                line = self.tile_cache.row_slice(code & 0x1FF, py);
            }

            let px = if flip { 7 - (src_x % 8) } else { src_x % 8 };
            let pen = line[px];
            *pen_out = pen;
            *p = self.palette_rgb[(color * 4 + pen as usize) & 0xFF];
        }
    }

    /// Composite the sprites that cross native row `sy` into `pixels`.
    ///
    /// Motion-object words 0x20..0x80 are walked front-to-back (0x7E down to
    /// 0x20) with first-opaque-pixel-wins priority: a later (lower-offset)
    /// sprite cannot overwrite a pixel an earlier (higher-offset) one already
    /// claimed, so higher offsets sit on top. The `claimed` mask that
    /// implements it is per row because a claim never crosses one — it is
    /// indexed by pixel, and every pixel a sprite writes on this line belongs
    /// to this line.
    ///
    /// Rather than walking all 16 of a sprite's rows and discarding 15, this
    /// inverts the placement to ask which single row lands on `sy`: the wrap at
    /// 256 and the flip make that one modular subtraction, so a sprite not on
    /// this line costs two word reads and a comparison.
    fn draw_sprites_row(
        &self,
        pixels: &mut [(u8, u8, u8); VISIBLE_WIDTH],
        pf_pen: &[u8; VISIBLE_WIDTH],
        sy: usize,
    ) {
        let flip = self.playfield_flip;
        let sprites = self.map.region_data(Region::SpriteRam);
        let read_word = |i: usize| -> u16 {
            if i * 2 + 1 < sprites.len() {
                u16::from_be_bytes([sprites[i * 2], sprites[i * 2 + 1]])
            } else {
                0
            }
        };

        // The screen row this line came from before the flip was applied.
        let want = if flip { 255 - sy } else { sy };
        let mut claimed = [false; VISIBLE_WIDTH];

        for offs in (0x20..0x80).step_by(2).rev() {
            let data1 = read_word(offs);
            let data2 = read_word(offs + 1);
            let ypos = ((0xFFu16.wrapping_sub(data2).wrapping_sub(16)) & 0xFF) as usize;

            // `dy = (ypos + row) & 0xFF` has exactly one solution for `row` in
            // 0..256; the sprite is on this line only if it lands in 0..16.
            let row = (want + 256 - ypos) & 0xFF;
            if row >= 16 {
                continue;
            }

            let pict = (data1 & 0xFF) as usize;
            let color = ((data1 >> 8) & 0x1F) as usize;
            let xpos = ((data2 >> 8) & 0xFF) as usize;
            let hflip = (data1 >> 15) & 1 != 0;
            let vflip = (data1 >> 14) & 1 != 0;
            let pri = (data1 >> 13) & 1 != 0;
            let sr = if vflip { 15 - row } else { row };

            for col in 0..16usize {
                let sc = if hflip { 15 - col } else { col };
                let pen = self.sprite_cache.pixel(pict, sc, sr);
                if pen == 0 {
                    continue; // transparent
                }
                // `dx` is masked to 8 bits and the display is 256 wide, so it
                // is always on screen; only the row needed a range test.
                let dx = (xpos + col) & 0xFF;
                let dx = if flip { 255 - dx } else { dx };

                // First opaque sprite pixel claims the location; later sprites
                // cannot overwrite it.
                if claimed[dx] {
                    continue;
                }
                claimed[dx] = true;
                // Priority: pri=0 always draws over the playfield; pri=1 is
                // hidden behind non-transparent playfield pixels (pen != 0). A
                // blocked pri=1 pixel still claims the location.
                if pri && pf_pen[dx] != 0 {
                    continue;
                }
                pixels[dx] = self.palette_rgb[(color * 4 + pen as usize) & 0xFF];
            }
        }
    }
}

impl Default for FoodFightSystem {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Bus
// ---------------------------------------------------------------------------

// The board is the bus.
impl Bus for FoodFightBoard {
    type Address = u32;
    type Data = u16;

    fn is_halted_for(&self, _master: BusMaster) -> bool {
        false
    }

    fn read(&mut self, master: BusMaster, addr: u32) -> u16 {
        let val = match addr {
            0x00_0000..=0x00_FFFF
            | 0x01_4000..=0x01_BFFF
            | 0x01_C000..=0x01_C0FF
            | 0x80_0000..=0x80_07FF => self.map.read_bus_word_be(addr),
            0x90_0000..=0x90_01FF => self.nvram[((addr >> 1) & 0xFF) as usize] as u16,
            // ADC data (0x940001). The real sticks read reversed (MAME applies
            // PORT_REVERSE on both axes), so mirror the value here — this flips
            // both the digital-direction and analog-mouse input paths at once.
            0x94_0000..=0x94_01FF => 0xFF - self.stick[self.adc_channel as usize] as u16,
            0x94_8000..=0x94_81FF => self.system_input as u16, // SYSTEM
            0x95_8000..=0x95_81FF => {
                self.watchdog_count = 0; // watchdog also resets on read
                0xFFFF
            }
            0xA4_0000..=0xA4_001F => self.pokey[1].read(((addr >> 1) & 0x0F) as u16) as u16,
            0xA8_0000..=0xA8_001F => self.pokey[0].read(((addr >> 1) & 0x0F) as u16) as u16,
            0xAC_0000..=0xAC_001F => self.pokey[2].read(((addr >> 1) & 0x0F) as u16) as u16,
            _ => 0xFFFF,
        };
        self.map.watch_read(0, master, addr, val as u32, 2);
        val
    }

    fn write(&mut self, master: BusMaster, addr: u32, data: u16) {
        self.map.watch_write(0, master, addr, data as u32, 2);
        let byte = (data & 0xFF) as u8;
        match addr {
            0x00_0000..=0x00_FFFF => {} // ROM, ignore
            0x01_4000..=0x01_BFFF | 0x01_C000..=0x01_C0FF | 0x80_0000..=0x80_07FF => {
                self.map.write_bus_word_be(addr, data);
            }
            0x90_0000..=0x90_01FF => self.nvram[((addr >> 1) & 0xFF) as usize] = byte,
            0x94_4000..=0x94_4007 => self.adc_channel = ((addr >> 1) & 0x07) as u8,
            0x94_8000..=0x94_81FF => self.digital_w(byte),
            0x95_0000..=0x95_01FF => {
                let idx = ((addr >> 1) & 0xFF) as usize;
                self.palette_ram[idx] = byte;
                self.update_palette_entry(idx);
            }
            0x95_4000..=0x95_41FF => {} // NVRAM recall — no-op (persistent)
            0x95_8000..=0x95_81FF => self.watchdog_count = 0,
            0xA4_0000..=0xA4_001F => self.pokey[1].write(((addr >> 1) & 0x0F) as u16, byte),
            0xA8_0000..=0xA8_001F => self.pokey[0].write(((addr >> 1) & 0x0F) as u16, byte),
            0xAC_0000..=0xAC_001F => self.pokey[2].write(((addr >> 1) & 0x0F) as u16, byte),
            _ => {}
        }
    }

    fn check_interrupts(&mut self, _target: BusMaster) -> InterruptState {
        InterruptState {
            irq_level: self.interrupt_level(),
            // 0xFF ⇒ the 68000 core autovectors (vector 24 + level).
            irq_vector: 0xFF,
            ..Default::default()
        }
    }
}

/// Which half of the data bus a byte address selects.
///
/// The 68000 drives no A0. It puts an even address on the bus and asserts UDS
/// for the even byte (D8-D15) or LDS for the odd one (D0-D7). Every byte-wide
/// peripheral on this board hangs off **D0-D7**, so it answers only at odd
/// addresses and a UDS transfer never reaches it at all.
#[inline]
fn is_lower_half(addr: u32) -> bool {
    addr & 1 != 0
}

impl Bus16 for FoodFightBoard {
    fn read_byte(&mut self, master: BusMaster, addr: u32) -> u8 {
        match addr {
            // Memory and the word-wide ports: the containing word is what the
            // bus carries, and the strobe picks a half out of it.
            0x00_0000..=0x00_FFFF
            | 0x01_4000..=0x01_BFFF
            | 0x01_C000..=0x01_C0FF
            | 0x80_0000..=0x80_07FF
            | 0x94_8000..=0x94_81FF => {
                let word = self.read(master, addr & !1);
                select_byte(word, addr)
            }
            // The watchdog resets on any access to its address, so either
            // strobe does it; nothing drives data back.
            0x95_8000..=0x95_81FF => {
                self.watchdog_count = 0;
                0xFF
            }
            // Byte-wide parts on D0-D7. An upper-half transfer does not select
            // them, so nothing drives the bus and it reads as all ones, the
            // same as an undecoded address.
            0x90_0000..=0x90_01FF if is_lower_half(addr) => {
                self.nvram[((addr >> 1) & 0xFF) as usize]
            }
            0x94_0000..=0x94_01FF if is_lower_half(addr) => {
                0xFF - self.stick[self.adc_channel as usize]
            }
            0xA4_0000..=0xA4_001F if is_lower_half(addr) => {
                self.pokey[1].read(((addr >> 1) & 0x0F) as u16)
            }
            0xA8_0000..=0xA8_001F if is_lower_half(addr) => {
                self.pokey[0].read(((addr >> 1) & 0x0F) as u16)
            }
            0xAC_0000..=0xAC_001F if is_lower_half(addr) => {
                self.pokey[2].read(((addr >> 1) & 0x0F) as u16)
            }
            _ => 0xFF,
        }
    }

    fn write_byte(&mut self, master: BusMaster, addr: u32, data: u8) {
        self.map.watch_write(0, master, addr, data as u32, 1);
        match addr {
            0x00_0000..=0x00_FFFF => {} // ROM, ignore
            // RAM and the tilemap are word-wide memory, so a byte transfer
            // patches exactly the byte its strobe selects and leaves the other
            // alone. This is the one place a read-modify-write is honest.
            0x01_4000..=0x01_BFFF | 0x01_C000..=0x01_C0FF | 0x80_0000..=0x80_07FF => {
                let word_addr = addr & !1;
                let word = self.map.read_bus_word_be(word_addr);
                let merged = if is_lower_half(addr) {
                    (word & 0xFF00) | data as u16
                } else {
                    (word & 0x00FF) | ((data as u16) << 8)
                };
                self.map.write_bus_word_be(word_addr, merged);
            }
            // Byte-wide parts on D0-D7: selected only when LDS is asserted, so
            // an upper-half transfer does not reach them at all. The digital
            // output and the ADC channel latch are single byte addresses on the
            // real map, both odd.
            0x90_0000..=0x90_01FF => {
                if is_lower_half(addr) {
                    self.nvram[((addr >> 1) & 0xFF) as usize] = data;
                }
            }
            0x94_4000..=0x94_4007 => {
                if is_lower_half(addr) {
                    self.adc_channel = ((addr >> 1) & 0x07) as u8;
                }
            }
            0x94_8000..=0x94_81FF => {
                if is_lower_half(addr) {
                    self.digital_w(data);
                }
            }
            // The palette is word-wide, but only the low eight bits reach the
            // color circuit, so an upper-half transfer changes nothing.
            0x95_0000..=0x95_01FF => {
                if is_lower_half(addr) {
                    let idx = ((addr >> 1) & 0xFF) as usize;
                    self.palette_ram[idx] = data;
                    self.update_palette_entry(idx);
                }
            }
            0x95_4000..=0x95_41FF => {} // NVRAM recall: no-op (persistent)
            // A strobe, not a data write: either half triggers it.
            0x95_8000..=0x95_81FF => self.watchdog_count = 0,
            0xA4_0000..=0xA4_001F => {
                if is_lower_half(addr) {
                    self.pokey[1].write(((addr >> 1) & 0x0F) as u16, data);
                }
            }
            0xA8_0000..=0xA8_001F => {
                if is_lower_half(addr) {
                    self.pokey[0].write(((addr >> 1) & 0x0F) as u16, data);
                }
            }
            0xAC_0000..=0xAC_001F if is_lower_half(addr) => {
                self.pokey[2].write(((addr >> 1) & 0x0F) as u16, data)
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Capability traits
// ---------------------------------------------------------------------------

impl Renderable for FoodFightSystem {
    fn display_size(&self) -> (u32, u32) {
        TIMING.display_size()
    }

    fn display_aspect(&self) -> Option<(u32, u32)> {
        TIMING.display_aspect()
    }

    fn render_frame(&self, buffer: &mut [u8]) {
        self.board.render(buffer);
    }
}

impl AudioSource for FoodFightSystem {
    fn fill_audio(&mut self, buffer: &mut [i16]) -> usize {
        self.board.audio_buffer.pop_front_into(buffer)
    }

    fn audio_sample_rate(&self) -> u32 {
        phosphor_core::audio::host_sample_rate()
    }
}

impl InputConfigurable for FoodFightSystem {
    fn input_controls(&self) -> &'static [InputControl] {
        FOODF_CONTROLS
    }

    fn handle_input(&mut self, event: InputEvent) {
        match event {
            InputEvent::Button { id, pressed } => match id.0 as u8 {
                INPUT_COIN1 => set_bit_active_low(&mut self.board.system_input, 0, pressed),
                INPUT_COIN2 => set_bit_active_low(&mut self.board.system_input, 1, pressed),
                INPUT_START1 => set_bit_active_low(&mut self.board.system_input, 2, pressed),
                INPUT_START2 => set_bit_active_low(&mut self.board.system_input, 3, pressed),
                INPUT_SERVICE => set_bit_active_low(&mut self.board.system_input, 4, pressed),
                INPUT_SELFTEST => set_bit_active_low(&mut self.board.system_input, 7, pressed),
                INPUT_P1_THROW => set_bit_active_low(&mut self.board.system_input, 5, pressed),
                INPUT_P2_THROW => set_bit_active_low(&mut self.board.system_input, 6, pressed),
                INPUT_P1_LEFT => {
                    self.board.p1_left = pressed;
                    self.board.update_p1_stick();
                }
                INPUT_P1_RIGHT => {
                    self.board.p1_right = pressed;
                    self.board.update_p1_stick();
                }
                INPUT_P1_UP => {
                    self.board.p1_up = pressed;
                    self.board.update_p1_stick();
                }
                INPUT_P1_DOWN => {
                    self.board.p1_down = pressed;
                    self.board.update_p1_stick();
                }
                _ => {}
            },
            InputEvent::Relative { id, delta } => {
                let delta = delta as i32;
                let apply = |v: &mut u8, d: i32| *v = (*v as i32 + d).clamp(0, 255) as u8;
                if id == CTRL_P1_STICK_X {
                    apply(&mut self.board.stick[3], delta);
                } else if id == CTRL_P1_STICK_Y {
                    apply(&mut self.board.stick[1], delta);
                } else if id == CTRL_P2_STICK_X {
                    apply(&mut self.board.stick[2], delta);
                } else if id == CTRL_P2_STICK_Y {
                    apply(&mut self.board.stick[0], delta);
                }
            }
            // Pad stick sets an absolute position on the ADC channel. Center is
            // 0x7F and both directions scale by the upper half-span, so full
            // deflection reaches 0x00 and 0xFF, the same endpoints the digital
            // direction keys drive. Without this arm a pad stick did nothing at
            // all and the digital fallback was the only thing moving the stick.
            InputEvent::Absolute { id, value } => {
                let level = |v: f32| {
                    ((0x7F as f32) + v.clamp(-1.0, 1.0) * 0x80 as f32).clamp(0.0, 255.0) as u8
                };
                if id == CTRL_P1_STICK_X {
                    self.board.stick[3] = level(value);
                } else if id == CTRL_P1_STICK_Y {
                    self.board.stick[1] = level(value);
                } else if id == CTRL_P2_STICK_X {
                    self.board.stick[2] = level(value);
                } else if id == CTRL_P2_STICK_Y {
                    self.board.stick[0] = level(value);
                }
            }
        }
    }
}

impl MachineCore for FoodFightSystem {
    crate::machine_core_metadata!("foodfight", TIMING, crate::atari::foodfight::clock_tree);

    fn gfx_sheets(&self) -> Vec<phosphor_core::core::machine::GfxSheet<'_>> {
        use phosphor_core::core::machine::GfxSheet;
        vec![
            GfxSheet {
                name: "tiles",
                cache: &self.board.tile_cache,
                palette: &self.board.palette_rgb,
            },
            GfxSheet {
                name: "sprites",
                cache: &self.board.sprite_cache,
                palette: &self.board.palette_rgb,
            },
        ]
    }

    fn run_frame(&mut self) {
        run_frame(&mut self.cpu, &mut self.board);

        // Watchdog: Food Fight uses an 8-VBLANK timeout. The game strobes the
        // watchdog reset register each frame; if it stops, reboot.
        self.board.watchdog_count = self.board.watchdog_count.saturating_add(1);
        if self.board.watchdog_count >= 8 {
            self.reset();
        }

        // Mix the three POKEYs to mono.
        //
        // Each POKEY's output is how far its pin 37 sits below +5 V. The 1:1:1
        // weighting is the board's: R70, R69 and R71 are all 330k into one node
        // with R68 22k to ground, then a non-inverting gain of 11, which is
        // 11/18 per POKEY at `AUDIO+`. That factor is a scale and cancels here:
        // dividing by all three chips' full drop makes every device on all
        // three read 1.0, the full scale Missile Command and Tempest use, with
        // the amplifier at unity in the band. Cascaded couplings can overshoot
        // their input, so the clamp stays as a guard.
        //
        // `AUDIO+` is DC-coupled from the pins; the amplifier's input coupling
        // is what removes its DC. `AUDIO-` is `AUDIO+` inverted through C48
        // into R49, 15.9 Hz. The cabinet bridges its one speaker across the
        // amplifier's two outputs through the volume control (sheet 1B and the
        // utility panel on sheet 3A, Tempest's wiring), so the speaker hears
        // `AUDIO+` plus `AUDIO+` through C48. The channels are identical and
        // linear, so the difference is taken before one amplifier model rather
        // than after two. Halved, so the band stays at unity.
        let s0 = self.board.pokey[0].drain_audio();
        let s1 = self.board.pokey[1].drain_audio();
        let s2 = self.board.pokey[2].drain_audio();
        let len = s0.len().min(s1.len()).min(s2.len());
        let full = 3.0 * FOODF_POKEY_LOAD.full_drop_v() as f32;
        let b = &mut self.board;
        for i in 0..len {
            let audio_plus = (s0[i] + s1[i] + s2[i]) / full;
            let bridged = 0.5 * (audio_plus + b.audio_minus_coupling.process(audio_plus));
            let mixed = b.amp.process(bridged);
            b.audio_buffer
                .push((mixed * 32767.0).clamp(i16::MIN as f32, i16::MAX as f32) as i16);
        }
    }

    fn reset(&mut self) {
        self.board.scanline_int = false;
        self.board.video_int = false;
        self.board.watchdog_count = 0;
        self.board.playfield_flip = false;
        self.board.adc_channel = 0;
        self.board.system_input = 0xFF;
        self.board.audio_buffer.clear();
        self.board.audio_minus_coupling.reset();
        self.board.amp.reset();
        for p in &mut self.board.pokey {
            p.reset();
        }
        self.board.refresh_dip_pots();

        self.cpu.reset(&mut self.board, BusMaster::Cpu(0));
    }
}

// `MachineDebug` (debug_bus + cycle stepping) via the standalone-debug macro;
// `BusDebug` is `#[derive]`d on the struct above (24-bit `AddressSpace32` bus).
crate::impl_standalone_debug!(FoodFightSystem);

impl SaveState for FoodFightSystem {
    crate::machine_save_state!();
}

impl Nvram for FoodFightSystem {
    fn save_nvram(&self) -> Option<&[u8]> {
        Some(&self.board.nvram)
    }

    fn load_nvram(&mut self, data: &[u8]) {
        let len = data.len().min(self.board.nvram.len());
        self.board.nvram[..len].copy_from_slice(&data[..len]);
    }
}

impl Profilable for FoodFightSystem {}
/// DIP switch metadata for Food Fight's single DIP byte (read back bit-by-bit
/// through POKEY pot lines POT0-7, so bit n of `dip_switches` is DIP switch n).
/// Choice bits and labels follow MAME's `foodf` layout; option defaults OR to
/// the historical 0x00.
const FOODF_DIP_BANKS: &[DipSwitchBank] = &[DipSwitchBank {
    name: "DSW",
    options: &[
        DipOption {
            name: "Bonus Coins",
            mask: 0x07,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "None",
                    value: 0x00,
                },
                DipChoice {
                    label: "1 for every 5",
                    value: 0x01,
                },
                DipChoice {
                    label: "1 for every 4",
                    value: 0x02,
                },
                DipChoice {
                    label: "1 for every 2",
                    value: 0x05,
                },
                DipChoice {
                    label: "2 for every 4",
                    value: 0x06,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Coin A",
            mask: 0x08,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "1 Coin/1 Credit",
                    value: 0x00,
                },
                DipChoice {
                    label: "1 Coin/2 Credits",
                    value: 0x08,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Coin B",
            mask: 0x30,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "1 Coin/1 Credit",
                    value: 0x00,
                },
                DipChoice {
                    label: "1 Coin/5 Credits",
                    value: 0x10,
                },
                DipChoice {
                    label: "1 Coin/4 Credits",
                    value: 0x20,
                },
                DipChoice {
                    label: "1 Coin/6 Credits",
                    value: 0x30,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Coinage",
            mask: 0xC0,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "1 Coin/1 Credit",
                    value: 0x00,
                },
                DipChoice {
                    label: "Free Play",
                    value: 0x40,
                },
                DipChoice {
                    label: "2 Coins/1 Credit",
                    value: 0x80,
                },
                DipChoice {
                    label: "1 Coin/2 Credits",
                    value: 0xC0,
                },
            ],
            conditional: &[],
        },
    ],
}];

crate::impl_dip_switches!(FoodFightSystem, FOODF_DIP_BANKS, board.dip_switches);
crate::impl_map_debug_trace!(FoodFightSystem, board.map);

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

crate::register_machine!(
    FoodFightSystem,
    "foodfight",
    &["foodf"],
    FOODF_CONTROLS,
    former_names = &["foodf"]
);

#[cfg(test)]
mod tests {
    use super::*;
    use phosphor_core::core::machine::DipSwitches;

    /// Pin 37's settled drop below +5 V with channel 1 of `pokey[0]` alone,
    /// volume-only, at `vol`.
    fn pokey0_drop_at(vol: u8) -> f32 {
        let mut board = FoodFightBoard::new();
        board.pokey[0].write(0x0F, 0x03); // SKCTL: out of reset
        board.pokey[0].write(0x01, 0x10 | vol); // AUDC1: volume only
        for _ in 0..20_000 {
            board.pokey[0].tick();
        }
        *board.pokey[0].drain_audio().last().unwrap()
    }

    /// Each POKEY works into 910 ohm to +5 V, so bit 3's device alone pulls
    /// about 18.0 times what bit 0's does: the data sheet's 22.6 to 1,
    /// compressed by the stiff pull-up. The linear mix would give 8, Tempest's
    /// 10k about 6.5 and Crystal Castles' 220 ohm about 21.3, so this fails for
    /// any of them.
    #[test]
    fn each_pokey_works_into_910_ohm() {
        let ratio = pokey0_drop_at(8) / pokey0_drop_at(1);
        assert!((17.5..18.5).contains(&ratio), "vol 8 / vol 1 = {ratio}");
    }

    /// Every palette byte comes out the same as the three ladders solved as one
    /// network: each bit's weight a Thevenin divider against the other bits,
    /// one scale from the ladder with the greatest summed output. That is the
    /// model a two-bit blue ladder needs where a pulldown loads it (Zaxxon),
    /// and with none here it agrees with per-ladder scaling byte for byte.
    #[test]
    fn palette_matches_the_shared_scale_model() {
        use phosphor_core::gfx::compute_resnet_weights;
        let rg = compute_resnet_weights(&[1000.0, 470.0, 220.0], 0.0, 255.0);
        let b = compute_resnet_weights(&[470.0, 220.0], 0.0, 255.0);
        let scale = 255.0 / rg.iter().sum::<f64>().max(b.iter().sum::<f64>());
        let level = |w: &[f64], bits: u8| -> u8 {
            let v: f64 = w
                .iter()
                .enumerate()
                .map(|(k, w)| w * scale * ((bits >> k) & 1) as f64)
                .sum();
            v.round().clamp(0.0, 255.0) as u8
        };
        let mut sys = FoodFightSystem::new();
        for d in 0..=255u8 {
            sys.board.palette_ram[0] = d;
            sys.board.update_palette_entry(0);
            let want = (
                level(&rg, d & 7),
                level(&rg, (d >> 3) & 7),
                level(&b, d >> 6),
            );
            assert_eq!(sys.board.palette_rgb[0], want, "palette byte {d:#04x}");
        }
        assert_eq!(level(&b, 3), 255, "blue at full reaches the others' 255");
    }

    #[test]
    fn dip_default_and_metadata() {
        let sys = FoodFightSystem::new();
        assert_eq!(sys.dip_bank_value(0), 0x00);
        crate::assert_dip_banks_valid(sys.dip_banks(), &[sys.dip_bank_value(0)]);
    }

    /// The stick is analog, and a pad stick must reach the whole ADC range.
    ///
    /// Absolute events used to be dropped on the floor, so the only thing that
    /// ever moved the stick was the digital direction path, which produces
    /// three values per axis. Two axes of three values is eight directions plus
    /// center, which is what a real analog stick felt like on this board.
    #[test]
    fn a_pad_stick_reaches_positions_the_digital_path_cannot() {
        let mut sys = FoodFightSystem::new();
        let stick_x = |sys: &FoodFightSystem| sys.board.stick[3];

        // Endpoints and center match what the direction keys drive.
        for (value, expect) in [(-1.0, 0x00), (0.0, 0x7F), (1.0, 0xFF)] {
            sys.handle_input(InputEvent::Absolute {
                id: CTRL_P1_STICK_X,
                value,
            });
            assert_eq!(stick_x(&sys), expect, "deflection {value}");
        }

        // And the range in between, which is the part the digital path cannot
        // express at all. Four partial deflections, four distinct positions.
        let mut seen = Vec::new();
        for value in [-0.75, -0.25, 0.25, 0.75] {
            sys.handle_input(InputEvent::Absolute {
                id: CTRL_P1_STICK_X,
                value,
            });
            seen.push(stick_x(&sys));
        }
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(
            seen.len(),
            4,
            "partial deflections must be distinct: {seen:?}"
        );
        assert!(seen.iter().all(|&v| v != 0x00 && v != 0x7F && v != 0xFF));
    }

    /// The keyboard and D-pad fallback is unchanged: both still drive the stick
    /// to full deflection, because `_NO_STICK` drops only the analog axis from
    /// those bindings and keeps the key and the D-pad button.
    #[test]
    fn the_digital_directions_still_deflect_fully() {
        let mut sys = FoodFightSystem::new();
        let press = |sys: &mut FoodFightSystem, id: u8, pressed: bool| {
            sys.handle_input(InputEvent::Button {
                id: InputId(id as u16),
                pressed,
            });
        };
        press(&mut sys, INPUT_P1_LEFT, true);
        assert_eq!(sys.board.stick[3], 0x00);
        press(&mut sys, INPUT_P1_LEFT, false);
        assert_eq!(sys.board.stick[3], 0x7F);
        press(&mut sys, INPUT_P1_RIGHT, true);
        assert_eq!(sys.board.stick[3], 0xFF);

        for control in ["p1_left", "p1_right", "p1_up", "p1_down"] {
            let c = FOODF_CONTROLS
                .iter()
                .find(|c| c.stable_name == control)
                .unwrap();
            assert!(
                c.default_bindings
                    .iter()
                    .any(|b| matches!(b, DefaultBinding::Pad(PadControl::Button(_)))),
                "{control} keeps its D-pad button"
            );
            assert!(
                !c.default_bindings
                    .iter()
                    .any(|b| matches!(b, DefaultBinding::Pad(PadControl::Axis(..)))),
                "{control} must not also claim the analog stick"
            );
        }
    }

    #[test]
    fn set_dip_option_masks_only_its_bits() {
        let mut sys = FoodFightSystem::new();
        // Coinage is option 3 (mask 0xC0); pick "Free Play" (0x40).
        sys.set_dip_option(0, 3, 0x40);
        assert_eq!(sys.dip_bank_value(0), 0x40);
    }

    #[test]
    fn map_decodes_documented_windows() {
        let sys = FoodFightSystem::new();
        assert_eq!(
            sys.board.map.region_at(0x00_0000).unwrap().id,
            Region::Rom.into()
        );
        assert_eq!(
            sys.board.map.region_at(0x01_4000).unwrap().id,
            Region::Ram.into()
        );
        assert_eq!(
            sys.board.map.region_at(0x01_C000).unwrap().id,
            Region::SpriteRam.into()
        );
        assert_eq!(
            sys.board.map.region_at(0x80_0000).unwrap().id,
            Region::Playfield.into()
        );
    }

    #[test]
    fn reset_loads_ssp_and_pc_from_vectors() {
        let mut sys = FoodFightSystem::new();
        // Vector 0 (SSP) = 0x00010000, vector 1 (PC) = 0x00000400.
        let rom = sys.board.map.region_data_mut(Region::Rom);
        rom[0..8].copy_from_slice(&[0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00]);
        sys.reset();
        let st = sys.get_cpu_state();
        assert_eq!(st.a[7], 0x0001_0000);
        assert_eq!(st.pc, 0x0000_0400);
    }

    /// Sweep a whole frame and record every line the 32V request is raised on.
    ///
    /// The counter tap clocks a 74LS74, so the request is set by 32V's rising
    /// edge. 32V is high for lines 32-63, 96-127, 160-191 and 224-255, which
    /// makes the four edges 32, 96, 160 and 224. Asserting the whole set rather
    /// than a count is what distinguishes those from the falling edges at 0, 64,
    /// 128 and 192, which are the same four events one tap-width earlier and
    /// would pass any test that only counted them.
    #[test]
    fn the_scanline_interrupt_fires_on_the_rising_edges_of_32v() {
        let mut sys = FoodFightSystem::new();
        let mut fired = Vec::new();
        for line in 0..TIMING.total_scanlines as u16 {
            sys.board.scanline_int = false;
            sys.board.begin_scanline(u64::from(line));
            if sys.board.scanline_int {
                fired.push(line);
            }
        }
        assert_eq!(fired, vec![32, 96, 160, 224]);
    }

    /// The fourth 32V edge shares a line with VBLANK, and the pair is serviced
    /// in two steps rather than one being lost.
    ///
    /// IL3- and IL4- drive IPL0- and IPL1- directly, so both latches set on the
    /// same line reads as level 3. The program's level-3 vector points at its
    /// VBLANK handler, which clears only bit 3, leaving the 32V request to be
    /// taken as level 1 immediately afterwards. This test walks that sequence in
    /// the order the ROM performs it.
    #[test]
    fn the_fourth_32v_edge_coincides_with_vblank_and_reads_as_level_3() {
        let mut sys = FoodFightSystem::new();
        sys.board.begin_scanline(u64::from(VBLANK_SCANLINE));

        assert!(
            sys.board.scanline_int,
            "32V rises on the first blanked line"
        );
        assert!(sys.board.video_int, "and so does VBLANK");
        assert_eq!(sys.board.interrupt_level(), 3, "IPL0- and IPL1- both low");

        // The level-3 vector runs the VBLANK handler: bit 3 low, bit 2 left high.
        sys.board.digital_w(0xF7);
        assert_eq!(
            sys.board.interrupt_level(),
            1,
            "the 32V request survives the VBLANK ack and is taken as level 1"
        );

        // Then the level-1 handler, which acks bit 2 and nothing else.
        sys.board.digital_w(0xFB);
        assert_eq!(sys.board.interrupt_level(), 0);
    }

    // -----------------------------------------------------------------------
    // Per-scanline rendering (W4)
    // -----------------------------------------------------------------------

    const BLUE: (u8, u8, u8) = (0, 0, 0xFF);
    const RED: (u8, u8, u8) = (0xFF, 0, 0);

    /// The native row the split is put at, and the one before it. Native row
    /// 100 is *inside* playfield tile row 12 (rows 96..103), a picture a
    /// whole-frame render cannot produce at all.
    const SPLIT_ROW: usize = 100;

    fn pixel(buffer: &[u8], nx: usize, ny: usize) -> (u8, u8, u8) {
        let o = (ny * VISIBLE_WIDTH + nx) * 3;
        (buffer[o], buffer[o + 1], buffer[o + 2])
    }

    /// A board whose playfield paints one flat color per cell.
    ///
    /// The tile cache is all zeroes on a board that never loaded ROMs, so every
    /// pen is 0 and the palette index is `color * 4` — which makes the map
    /// word's color field the only thing that shows, and that is exactly what
    /// these tests vary. Sprite RAM is zeroed, which puts `ypos` at 239 and no
    /// sprite on any visible line.
    fn board_with_flat_playfield() -> FoodFightSystem {
        let mut sys = FoodFightSystem::new();
        sys.board.palette_rgb[4] = BLUE; // color 1, pen 0
        sys.board.palette_rgb[8] = RED; // color 2, pen 0
        sys
    }

    /// Write one 16-bit word into every cell of the 32x32 column-scan map.
    fn fill_playfield(sys: &mut FoodFightSystem, word: u16) {
        let pf = sys.board.map.region_data_mut(Region::Playfield);
        for cell in pf.as_chunks_mut::<2>().0 {
            *cell = word.to_be_bytes();
        }
    }

    /// The tilemap half of W4: playfield RAM is read as the beam passes it, so
    /// rewriting it partway down the screen changes only the rows below.
    #[test]
    fn a_mid_frame_playfield_write_changes_only_the_rows_below_it() {
        let mut sys = board_with_flat_playfield();
        fill_playfield(&mut sys, 0x0100); // color 1
        for s in 0..SPLIT_ROW as u64 {
            sys.board.begin_scanline(s);
        }
        fill_playfield(&mut sys, 0x0200); // color 2
        for s in SPLIT_ROW as u64..VISIBLE_HEIGHT as u64 {
            sys.board.begin_scanline(s);
        }

        let buffer = &sys.board.framebuffer;
        assert_eq!(
            pixel(buffer, 100, 0),
            BLUE,
            "row 0 was drawn before the write"
        );
        assert_eq!(
            pixel(buffer, 100, SPLIT_ROW - 1),
            BLUE,
            "the last row above the write keeps the old cell, mid-tile-row"
        );
        assert_eq!(
            pixel(buffer, 100, SPLIT_ROW),
            RED,
            "the first row below the write takes the new cell"
        );
        assert_eq!(
            pixel(buffer, 100, VISIBLE_HEIGHT - 1),
            RED,
            "the bottom row is below the write"
        );
    }

    /// The register this board actually writes during active display.
    ///
    /// `digital_w` sets the flip latch on every call, and the IRQ1 handler calls
    /// it from inside the visible window — traced on this ROM set at scanlines
    /// 10, 53, 116 and 181 of frame 1799. It happens to write bit 0 clear every
    /// time, so the picture does not split in the attract loop; this is the
    /// picture it would produce if it ever did.
    #[test]
    fn a_mid_frame_flip_write_mirrors_only_the_rows_below_it() {
        let mut sys = board_with_flat_playfield();
        // Top 14 tile rows color 1, the rest color 2, so the map is asymmetric
        // top to bottom and a mirror is distinguishable from a copy.
        {
            let pf = sys.board.map.region_data_mut(Region::Playfield);
            for col in 0..32usize {
                for row in 0..32usize {
                    let word: u16 = if row < 14 { 0x0100 } else { 0x0200 };
                    let mem = col * PLAYFIELD_ROWS + row;
                    pf[mem * 2..mem * 2 + 2].copy_from_slice(&word.to_be_bytes());
                }
            }
        }

        sys.board.playfield_flip = false;
        for s in 0..SPLIT_ROW as u64 {
            sys.board.begin_scanline(s);
        }
        sys.board.playfield_flip = true;
        for s in SPLIT_ROW as u64..VISIBLE_HEIGHT as u64 {
            sys.board.begin_scanline(s);
        }

        let buffer = &sys.board.framebuffer;
        assert_eq!(
            pixel(buffer, 100, 0),
            BLUE,
            "row 0 is unflipped: source row 0, in the top band"
        );
        assert_eq!(
            pixel(buffer, 100, SPLIT_ROW - 1),
            BLUE,
            "row 99 is still unflipped: source row 99, tile row 12"
        );
        assert_eq!(
            pixel(buffer, 100, SPLIT_ROW),
            RED,
            "row 100 is flipped: source row 123, tile row 15, in the bottom band"
        );
        assert_eq!(
            pixel(buffer, 100, VISIBLE_HEIGHT - 1),
            BLUE,
            "the bottom row is flipped onto source row 0, which is the top band"
        );
    }

    /// The tests above drive `begin_scanline` by hand, which proves nothing
    /// about whether the frame loop ever calls it. Without this one they would
    /// both pass on a board that never drew anything, so this walks the real
    /// `tick` and `run_scanlines` paths.
    ///
    /// It also covers the interrupt latch, which moved into `begin_scanline`
    /// from `begin_cycle`: the 32V test above now drives the hook directly, so
    /// this is what ties it back to the frame position.
    #[test]
    fn the_frame_loop_draws_rows_at_scanline_boundaries() {
        let mut sys = board_with_flat_playfield();
        fill_playfield(&mut sys, 0x0100);
        sys.board.framebuffer.fill(0);

        // The visible window starts at scanline 0 on this board, so the very
        // first cycle of a frame crosses a boundary and must draw row 0.
        for _ in 0..TIMING.cycles_per_scanline {
            tick(&mut sys.cpu, &mut sys.board);
        }
        assert_eq!(
            pixel(&sys.board.framebuffer, 100, 0),
            BLUE,
            "tick() draws row 0"
        );
        assert_eq!(
            pixel(&sys.board.framebuffer, 100, 1),
            (0, 0, 0),
            "and only row 0: nothing has drawn row 1 yet"
        );

        // And the hoisted loop a whole frame actually runs through draws too.
        run_scanlines(&mut sys.cpu, &mut sys.board, TIMING.cycles_per_scanline);
        assert_eq!(
            pixel(&sys.board.framebuffer, 100, 1),
            BLUE,
            "run_scanlines() draws row 1"
        );

        // The same loop is what raises 32V, which used to be tested through
        // `begin_cycle` on every cycle.
        sys.board.scanline_int = false;
        // Two scanlines have run, so this carries the loop up to and including
        // the boundary at scanline 32.
        let through_32 = 33 * TIMING.cycles_per_scanline - sys.board.clock;
        run_scanlines(&mut sys.cpu, &mut sys.board, through_32);
        assert!(
            sys.board.scanline_int,
            "the frame loop reached scanline 32 and raised 32V"
        );
    }

    /// A blanked line has no row to draw, and drawing one would run off the end
    /// of a framebuffer sized to the visible window.
    #[test]
    fn blanking_scanlines_have_no_row_to_draw() {
        let mut sys = board_with_flat_playfield();
        fill_playfield(&mut sys, 0x0100);
        sys.board.framebuffer.fill(0);
        for s in VISIBLE_HEIGHT as u64..TIMING.total_scanlines {
            sys.board.begin_scanline(s);
        }
        assert!(
            sys.board.framebuffer.iter().all(|&c| c == 0),
            "the blanked lines drew nothing"
        );
    }

    #[test]
    fn interrupt_level_encodes_and_acks() {
        let mut sys = FoodFightSystem::new();
        assert_eq!(sys.board.interrupt_level(), 0);
        sys.board.scanline_int = true;
        assert_eq!(sys.board.interrupt_level(), 1);
        sys.board.video_int = true;
        assert_eq!(sys.board.interrupt_level(), 3);
        sys.board.scanline_int = false;
        assert_eq!(sys.board.interrupt_level(), 2);

        // digital_w acks are active-low: bit 2 clears INT1, bit 3 clears INT2.
        sys.board.scanline_int = true;
        sys.board.video_int = true;
        sys.board.digital_w(0x00); // both ack bits low
        assert!(!sys.board.scanline_int);
        assert!(!sys.board.video_int);

        let st = sys.board.check_interrupts(BusMaster::Cpu(0));
        assert_eq!(st.irq_level, 0);
        assert_eq!(st.irq_vector, 0xFF);
    }

    #[test]
    fn nvram_low_byte_round_trips() {
        let mut sys = FoodFightSystem::new();
        // Byte write lands in the low byte of the NVRAM cell.
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x90_0000, 0x1234);
        assert_eq!(sys.board.nvram[0], 0x34);
        assert_eq!(
            Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x90_0000),
            0x0034
        );
    }

    #[test]
    fn ram_word_access_round_trips() {
        let mut sys = FoodFightSystem::new();
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x01_4000, 0xBEEF);
        assert_eq!(
            Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x01_4000),
            0xBEEF
        );
    }

    #[test]
    fn palette_write_updates_rgb() {
        let mut sys = FoodFightSystem::new();
        // All bits set in the low byte → white-ish (max R/G/B).
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x95_0000, 0x00FF);
        assert_eq!(sys.board.palette_rgb[0], (255, 255, 255));
        // All bits clear → black.
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x95_0002, 0x0000);
        assert_eq!(sys.board.palette_rgb[1], (0, 0, 0));
    }

    /// Boot a hand-assembled 68000 program on the full board and prove the core
    /// runs it, services autovectored interrupts, and stores into RAM — the
    /// end-to-end exercise the m68000 core has never had inside a machine.
    #[test]
    fn synthetic_program_boots_and_takes_interrupts() {
        let mut sys = FoodFightSystem::new();
        {
            let rom = sys.board.map.region_data_mut(Region::Rom);

            // Reset vectors: SSP = 0x00018000, PC = 0x00000400.
            rom[0x00..0x08].copy_from_slice(&[0x00, 0x01, 0x80, 0x00, 0x00, 0x00, 0x04, 0x00]);
            // Autovector handlers for IRQ levels 1/2/3 (vectors 25/26/27) → 0x500.
            for v in [25usize, 26, 27] {
                rom[v * 4..v * 4 + 4].copy_from_slice(&[0x00, 0x00, 0x05, 0x00]);
            }

            // Main program @ 0x400:
            //   move  #$2000, sr        ; supervisor, interrupt mask = 0
            //   loop: addq.l #1, $14000 ; bump the "alive" counter
            //         bra.s loop
            let main: &[u8] = &[
                0x46, 0xFC, 0x20, 0x00, // move #$2000, sr
                0x52, 0xB9, 0x00, 0x01, 0x40, 0x00, // addq.l #1, $00014000
                0x60, 0xF8, // bra.s loop
            ];
            rom[0x400..0x400 + main.len()].copy_from_slice(main);

            // IRQ handler @ 0x500:
            //   addq.l #1, $14010       ; bump the interrupt counter
            //   move.b #0, $948001      ; ack INT1/INT2 (digital_w bits 2,3 low)
            //   rte
            let handler: &[u8] = &[
                0x52, 0xB9, 0x00, 0x01, 0x40, 0x10, // addq.l #1, $00014010
                0x13, 0xFC, 0x00, 0x00, 0x00, 0x94, 0x80, 0x01, // move.b #0, $00948001
                0x4E, 0x73, // rte
            ];
            rom[0x500..0x500 + handler.len()].copy_from_slice(handler);
        }

        sys.reset();
        assert_eq!(sys.get_cpu_state().pc, 0x0000_0400);

        // Three frames stays under the 8-frame watchdog timeout.
        for _ in 0..3 {
            sys.run_frame();
        }

        // CPU is executing inside the ROM main loop.
        let pc = sys.get_cpu_state().pc;
        assert!(pc < 0x1_0000, "PC {pc:#08X} escaped ROM");

        // The "alive" counter advanced → the core is actually running code.
        let ram = sys.board.map.region_data(Region::Ram);
        let alive = u32::from_be_bytes([ram[0], ram[1], ram[2], ram[3]]);
        assert!(alive > 0, "main loop never ran");

        // The interrupt counter advanced → autovectored IRQs were taken and RTE
        // returned cleanly (otherwise the handler would not have re-entered).
        let taken = u32::from_be_bytes([ram[0x10], ram[0x11], ram[0x12], ram[0x13]]);
        assert!(taken > 0, "no interrupts were serviced");
    }

    #[test]
    fn save_load_round_trip() {
        let mut sys = FoodFightSystem::new();
        sys.board.map.region_data_mut(Region::Ram)[0x100] = 0xAB;
        sys.board.map.region_data_mut(Region::Playfield)[0x10] = 0xCD;
        sys.board.nvram[0x20] = 0x42;
        sys.board.palette_ram[5] = 0x55;
        sys.board.system_input = 0xF0;
        sys.board.scanline_int = true;
        sys.board.clock = 12_345;
        sys.board.watchdog_count = 3;

        let data = SaveState::save_state(&sys).expect("save");
        let cpu_snap = sys.get_cpu_state();

        let mut sys2 = FoodFightSystem::new();
        SaveState::load_state(&mut sys2, &data).unwrap();

        assert_eq!(sys2.get_cpu_state(), cpu_snap);
        assert_eq!(sys2.board.map.region_data(Region::Ram)[0x100], 0xAB);
        assert_eq!(sys2.board.map.region_data(Region::Playfield)[0x10], 0xCD);
        assert_eq!(sys2.board.nvram[0x20], 0x42);
        assert_eq!(sys2.board.palette_ram[5], 0x55);
        assert_eq!(sys2.board.system_input, 0xF0);
        assert!(sys2.board.scanline_int);
        assert_eq!(sys2.board.clock, 12_345);
        assert_eq!(sys2.board.watchdog_count, 3);
    }
}
