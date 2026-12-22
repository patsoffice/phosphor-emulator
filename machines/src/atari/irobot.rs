//! Atari I, Robot (1983) — the first arcade game rendered with real-time
//! filled 3D polygons.
//!
//! # Schematics
//!
//! | Drawing | Source | Pages |
//! |---|---|---|
//! | `I, ROBOT CPU PCB`, SP-251 sheets 2B-6A | `irobot_schematics.zip`, `IROBOT_*.bmp` | sheet 4A carries the audio |
//! | `I, ROBOT Video PCB`, sheets 6B-11A | same | not read |
//! | Mathbox PCB, sheet 11B | same | not read |
//!
//! The audio output on sheet 4A is transcribed in
//! [`docs/schematics/irobot-audio-output.md`](../../docs/schematics/irobot-audio-output.md).
//! The scans are rotated 90 degrees: landscape content on a portrait bitmap.
//!
//! The four POKEY outputs are tied directly together on the board, so they are
//! one [`QuadPokey`] with one load on the shared node: R19 220 ohm into the
//! first LM324 section's virtual ground at `AUD5V`, and C9 0.22 uF to ground.
//! Then C8 into R24, an 18.5 Hz high-pass, and a differential pair that the
//! power supply's amplifier takes in phase (sheet 1B), so mono is right. That
//! amplifier's own circuit is in the power supply manual, which is not in the
//! package, and is not modeled. See `phosphor-emulator-2u1j` and
//! `IRobotBoard::mix_audio`.
//!
//! Hardware (per MAME `src/mame/atari/irobot{,_m,_v}.cpp`):
//! - Main CPU: MC6809E @ 12.096 MHz / 8 = 1.512 MHz
//! - Mathbox: a microcoded AM2901 bit-slice coprocessor (3D transform + display
//!   list generation) — *not* the fixed-function Battlezone/Tempest mathbox
//! - Video: a custom TTL polygon rasterizer into a double-buffered 256×232
//!   6-bit bitmap, plus a 32×32 alphanumeric tile overlay
//! - Sound: 4× POKEY @ 1.512 MHz (quad-pokey, mixed to mono)
//! - ADC0809 8-channel ADC for the analog flight stick; X2212 NOVRAM for scores
//! - Heavy ROM / RAM / mathbox / comm-RAM bank switching
//!
//! Status: complete and playable. The 6809 with full ROM/RAM bank switching,
//! the 32V scanline IRQ, inputs, DIP switches, and X2212 NVRAM; the alphanumeric
//! text layer; the AM2901 microcoded mathbox with its paged 0x2000-0x3FFF window
//! and completion FIRQ; the double-buffered polygon rasterizer composited under
//! the text layer; four POKEYs mixed to mono; and the self-centering analog
//! flight stick via the ADC0809 are all implemented and verified on the real ROM.

use phosphor_core::audio::{DcBlocker, SampleRing};
use phosphor_core::core::bus::InterruptState;
use phosphor_core::core::input::{AnalogAxis, AxisRange};
use phosphor_core::core::machine::{
    ActionRole, AnalogAxisKind, AudioSource, DefaultBinding, DipApplyTiming, DipChoice, DipOption,
    DipSwitchBank, Direction, InputConfigurable, InputControl, InputEvent, InputId, InputKind,
    MachineCore, MouseControl, Nvram, PadAxis, PadControl, Profilable, Renderable, SaveState,
};
use phosphor_core::core::{AccessKind, AddressSpace16};
use phosphor_core::core::{Bus, BusMaster, TimingConfig};
use phosphor_core::cpu::Cpu;
use phosphor_core::cpu::m6809::M6809;
use phosphor_core::device::adc0809::Adc0809;
use phosphor_core::device::irobot_mathbox::IrobotMathbox;
use phosphor_core::device::pokey::{PokeyLoad, PokeyOutputNetwork};
use phosphor_core::device::quad_pokey::QuadPokey;
use phosphor_core::device::x2212::X2212;
use phosphor_core::gfx::decode::{GfxCache, GfxLayout, decode_gfx};
use phosphor_macros::{BusDebug, MemoryRegion, Saveable};

use crate::disasm_registry::{DisasmCpu, DisasmRegion};
use crate::rom_loader::{RomEntry, RomLoadError, RomRegion, RomSet};
use crate::scanline::ScanlineDriven;

// ---------------------------------------------------------------------------
// Memory map region IDs
// ---------------------------------------------------------------------------

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, MemoryRegion)]
enum Region {
    Ram = 1,       // 0x0000-0x07FF  fixed 2K work RAM
    BankedRam = 2, // 0x0800-0x0FFF  3 × 2K banked RAM (backing 0x1800)
    VideoRam = 3,  // 0x1C00-0x1FFF  32×32 alphanumeric RAM
    BankedRom = 5, // 0x4000-0x5FFF  6 × 8K banked ROM (backing 0xC000)
    Rom = 6,       // 0x6000-0xFFFF  40K fixed program ROM
                   // 0x2000-0x3FFF is a paged window into the mathbox (not a region).
}

// ---------------------------------------------------------------------------
// Timing
// ---------------------------------------------------------------------------
// Main 6809E: 12.096 MHz / 8 = 1.512 MHz. Horizontal frequency ≈ 15.75 kHz
// (pixel clock 6.048 MHz / HTOTAL 384) ⇒ 96 CPU cycles per scanline. The video
// line counter is 9-bit; the maskable IRQ follows the 32V line (bit 5). Display
// is 256×232 (visarea), upright (ROT0). VTOTAL chosen for ≈60 Hz.

pub const TIMING: TimingConfig = TimingConfig {
    cpu_clock_hz: 1_512_000,
    cycles_per_scanline: 96,
    total_scanlines: 262,
    display_width: 256,
    display_height: 232,
    display_aspect: Some((4, 3)),
};

/// The board's crystal and everything divided out of it.
///
/// One 12.096 MHz crystal: the 6809E at /8, the pixel clock at /2, and the four
/// POKEYs at the 6809E's own rate.
pub fn clock_tree() -> phosphor_core::core::ClockTree {
    use phosphor_core::core::{ClockDomainName as Clk, ClockTree, RootId};
    let mut t = ClockTree::new(12_096_000);
    let cpu = t.add_domain(Clk::Cpu, RootId::MAIN, 1, 8); // 1.512 MHz 6809E
    let dot = t.add_domain(Clk::Pixel, RootId::MAIN, 1, 2); // 6.048 MHz
    t.add_domain(Clk::Pokey, RootId::MAIN, 1, 8); // POKEYs at the 6809E rate
    t.set_step_domain(cpu);
    // 4:1 off one crystal, so 384 dot clocks is exactly 96 CPU cycles.
    t.set_raster(dot, 384, 0);
    t
}

const VBLANK_LINE: u64 = 224; // status VBLANK flag set at line 224, cleared at 0

// Polygon bitmap geometry. The generator draws into a 256×256 8-bit buffer
// (MAME `BITMAP_WIDTH` × screen height); only the top 232 rows are displayed.
const BITMAP_W: usize = 256;
const BITMAP_H: usize = 256;

// Sound: four POKEYs clocked at the 6809 rate; mixed to mono at 44.1 kHz.
const POKEY_CLOCK: u32 = 1_512_000;

/// The quad POKEY's shared node, sheet 4A: the four `AUD` pins (28, 29, 27,
/// 21) joined, R19 220 ohm to the inverting input of an LM324 section at 11C
/// whose non-inverting input is `AUD5V`, and C9 0.22 uF to ground. `AUD5V` is
/// R276 100k from +5 V with C31 0.47 uF, so +5 V. The op-amp holds R19's far
/// end there, so as the devices see it this is a 220 ohm pull-up to +5 V, and
/// the current through it is what R20 1k turns into the stage's output.
///
/// Against so stiff a pull-up C9 is not negligible, unlike Crystal Castles'
/// 0.01 uF on the same circuit: 3.29 kHz with every device off, rising with the
/// conductance of all sixteen channels together. The pin also never falls far
/// below 5 V, so as on Crystal Castles the device law here is the data sheet's
/// rows extrapolated.
const IROBOT_POKEY_LOAD: PokeyLoad = PokeyLoad::PullUp(PokeyOutputNetwork {
    pullup_ohms: 220.0,
    supply_v: 5.0,
    load_farads: 0.22e-6,
});
fn sample_rate() -> u32 {
    phosphor_core::audio::host_sample_rate() as u32
}

// ---------------------------------------------------------------------------
// ROM definitions ("irobot" parent set)
// ---------------------------------------------------------------------------

/// Main 6809 program: 40K fixed ROM at 0x6000-0xFFFF (loaded from region offset
/// 0x6000) plus 48K banked ROM at 0x4000-0x5FFF (region offset 0x10000).
pub static IROBOT_MAINCPU_ROM: RomRegion = RomRegion {
    size: 0x1c000,
    entries: &[
        RomEntry {
            name: "136029-208.bin",
            size: 0x2000,
            offset: 0x06000,
            crc32: &[0xb4d0be59],
        },
        RomEntry {
            name: "136029-209.bin",
            size: 0x4000,
            offset: 0x08000,
            crc32: &[0xf6be3cd0],
        },
        RomEntry {
            name: "136029-210.bin",
            size: 0x4000,
            offset: 0x0c000,
            crc32: &[0xc0eb2133],
        },
        RomEntry {
            name: "136029-405.bin",
            size: 0x4000,
            offset: 0x10000,
            crc32: &[0x9163efe4],
        },
        RomEntry {
            name: "136029-206.bin",
            size: 0x4000,
            offset: 0x14000,
            crc32: &[0xe114a526],
        },
        RomEntry {
            name: "136029-207.bin",
            size: 0x4000,
            offset: 0x18000,
            crc32: &[0xb4556cb0],
        },
    ],
};

/// Alphanumeric character set: 64 chars, 8×8 1bpp.
pub static IROBOT_ALPHA_ROM: RomRegion = RomRegion {
    size: 0x800,
    entries: &[RomEntry {
        name: "136029-124.bin",
        size: 0x800,
        offset: 0x0000,
        crc32: &[0x848948b6],
    }],
};

/// PROMs: a 32-byte text-color PROM at offset 0, followed by the 13 mathbox
/// microcode PROMs.
pub static IROBOT_PROMS: RomRegion = RomRegion {
    size: 0x3420,
    entries: &[
        RomEntry {
            name: "136029-125.bin",
            size: 0x0020,
            offset: 0x0000,
            crc32: &[0x446335ba],
        },
        RomEntry {
            name: "136029-111.bin",
            size: 0x0400,
            offset: 0x0020,
            crc32: &[0x9fbc9bf3],
        },
        RomEntry {
            name: "136029-112.bin",
            size: 0x0400,
            offset: 0x0420,
            crc32: &[0xb2713214],
        },
        RomEntry {
            name: "136029-113.bin",
            size: 0x0400,
            offset: 0x0820,
            crc32: &[0x7875930a],
        },
        RomEntry {
            name: "136029-114.bin",
            size: 0x0400,
            offset: 0x0c20,
            crc32: &[0x51d29666],
        },
        RomEntry {
            name: "136029-115.bin",
            size: 0x0400,
            offset: 0x1020,
            crc32: &[0x00f9b304],
        },
        RomEntry {
            name: "136029-116.bin",
            size: 0x0400,
            offset: 0x1420,
            crc32: &[0x326aba54],
        },
        RomEntry {
            name: "136029-117.bin",
            size: 0x0400,
            offset: 0x1820,
            crc32: &[0x98efe8d0],
        },
        RomEntry {
            name: "136029-118.bin",
            size: 0x0400,
            offset: 0x1c20,
            crc32: &[0x4a6aa7f9],
        },
        RomEntry {
            name: "136029-119.bin",
            size: 0x0400,
            offset: 0x2020,
            crc32: &[0xa5a13ad8],
        },
        RomEntry {
            name: "136029-120.bin",
            size: 0x0400,
            offset: 0x2420,
            crc32: &[0x2a083465],
        },
        RomEntry {
            name: "136029-121.bin",
            size: 0x0400,
            offset: 0x2820,
            crc32: &[0xadebcb99],
        },
        RomEntry {
            name: "136029-122.bin",
            size: 0x0400,
            offset: 0x2c20,
            crc32: &[0xda7b6f79],
        },
        RomEntry {
            name: "136029-123.bin",
            size: 0x0400,
            offset: 0x3020,
            crc32: &[0x39fff18f],
        },
    ],
};

// Mathbox ROM: four chips interleaved big-endian (`ROM_LOAD16_BYTE`). 104/103
// are the high/low bytes of words 0x0000-0x1FFF; 102/101 the high/low bytes of
// words 0x2000-0x5FFF. Assembled into 0x6000 16-bit words by `load_mathbox_rom`.
static IROBOT_MB_HI_LO: RomRegion = RomRegion {
    size: 0xc000,
    entries: &[
        RomEntry {
            name: "136029-104.bin",
            size: 0x2000,
            offset: 0x0000,
            crc32: &[0x0a6cdcca],
        },
        RomEntry {
            name: "136029-103.bin",
            size: 0x2000,
            offset: 0x2000,
            crc32: &[0x0c83296d],
        },
        RomEntry {
            name: "136029-102.bin",
            size: 0x4000,
            offset: 0x4000,
            crc32: &[0x9d588f22],
        },
        RomEntry {
            name: "136029-101.bin",
            size: 0x4000,
            offset: 0x8000,
            crc32: &[0x62a38c08],
        },
    ],
};

/// Assemble the mathbox ROM into 0x6000 big-endian 16-bit words. The four files
/// are loaded contiguously (104,103,102,101) then interleaved: words
/// 0x0000-0x1FFF from 104(hi)/103(lo), words 0x2000-0x5FFF from 102(hi)/101(lo).
fn load_mathbox_rom(rom_set: &RomSet) -> Result<Vec<u16>, RomLoadError> {
    let raw = IROBOT_MB_HI_LO.load(rom_set)?;
    let (hi0, lo0) = (&raw[0x0000..0x2000], &raw[0x2000..0x4000]);
    let (hi1, lo1) = (&raw[0x4000..0x8000], &raw[0x8000..0xc000]);
    let mut words = vec![0u16; 0x6000];
    for i in 0..0x2000 {
        words[i] = ((hi0[i] as u16) << 8) | lo0[i] as u16;
    }
    for i in 0..0x4000 {
        words[0x2000 + i] = ((hi1[i] as u16) << 8) | lo1[i] as u16;
    }
    Ok(words)
}

/// 8×8 1bpp character layout (MAME `charlayout`): each row is two bytes, the
/// pixels come from bits 4..7 of each byte; 16 bytes per character.
const CHAR_LAYOUT: GfxLayout<'static> = GfxLayout {
    plane_offsets: &[0],
    x_offsets: &[4, 5, 6, 7, 12, 13, 14, 15],
    y_offsets: &[0, 16, 32, 48, 64, 80, 96, 112],
    char_increment: 16 * 8,
};

// ---------------------------------------------------------------------------
// Input control IDs
// ---------------------------------------------------------------------------
const INPUT_COIN1: u16 = 0;
const INPUT_COIN2: u16 = 1;
const INPUT_COIN3: u16 = 2;
const INPUT_SERVICE: u16 = 3;
const INPUT_START1: u16 = 4;
const INPUT_START2: u16 = 5;
const INPUT_FIRE: u16 = 6;
const INPUT_BUTTON2: u16 = 7;
// Analog flight-stick axes (distinct InputId space from the digital controls).
const INPUT_STICK_X: u16 = 8;
const INPUT_STICK_Y: u16 = 9;
// Digital direction keys that drive the self-centering stick.
const INPUT_STICK_LEFT: u16 = 10;
const INPUT_STICK_RIGHT: u16 = 11;
const INPUT_STICK_UP: u16 = 12;
const INPUT_STICK_DOWN: u16 = 13;

// Analog stick channel ranges (MAME AN0/AN1 PORT_MINMAX), centered at 0x80.
const STICK_CENTER: i32 = 0x80;
const STICK_X_MIN: i32 = 96;
const STICK_X_MAX: i32 = 159;
const STICK_Y_MIN: i32 = 96;
const STICK_Y_MAX: i32 = 163;

const IROBOT_CONTROLS: &[InputControl] = &[
    InputControl {
        id: InputId(INPUT_FIRE),
        stable_name: "p1_fire",
        label: "Fire",
        kind: InputKind::Action(ActionRole::Primary),
        player: Some(1),
        // Action role supplies the default key/pad binding (LShift + pad A).
        default_bindings: &[],
    },
    InputControl {
        id: InputId(INPUT_BUTTON2),
        stable_name: "p1_button2",
        label: "Button 2",
        kind: InputKind::Action(ActionRole::Secondary),
        player: Some(1),
        // Action role supplies the default key/pad binding (Space + pad B).
        default_bindings: &[],
    },
    InputControl {
        id: InputId(INPUT_START1),
        stable_name: "p1_start",
        label: "P1 Start",
        kind: InputKind::Start,
        player: Some(1),
        default_bindings: crate::input_defaults::P1_START,
    },
    InputControl {
        id: InputId(INPUT_START2),
        stable_name: "p2_start",
        label: "P2 Start",
        kind: InputKind::Start,
        player: Some(2),
        default_bindings: crate::input_defaults::P2_START,
    },
    InputControl {
        id: InputId(INPUT_COIN1),
        stable_name: "coin1",
        label: "Coin 1",
        kind: InputKind::Coin,
        player: None,
        default_bindings: crate::input_defaults::COIN,
    },
    InputControl {
        id: InputId(INPUT_COIN2),
        stable_name: "coin2",
        label: "Coin 2",
        kind: InputKind::Coin,
        player: None,
        default_bindings: &[],
    },
    InputControl {
        id: InputId(INPUT_COIN3),
        stable_name: "coin3",
        label: "Aux Coin",
        kind: InputKind::Coin,
        player: None,
        default_bindings: &[],
    },
    InputControl {
        id: InputId(INPUT_SERVICE),
        stable_name: "service",
        label: "Self-Test",
        kind: InputKind::Service,
        player: None,
        default_bindings: crate::input_defaults::SERVICE,
    },
    InputControl {
        id: InputId(INPUT_STICK_X),
        stable_name: "stick_x",
        label: "Stick X",
        kind: InputKind::AnalogAxis {
            axis: AnalogAxisKind::X,
        },
        player: Some(1),
        // Right stick, not left: the shared direction defaults (P1_LEFT/RIGHT)
        // already bind LeftX as signed digital, and `update_stick` assigns the
        // axis absolutely — one stick driving both would fight itself.
        default_bindings: &[
            DefaultBinding::Mouse(MouseControl::AxisX),
            DefaultBinding::Pad(PadControl::FullAxis(PadAxis::RightX)),
        ],
    },
    InputControl {
        id: InputId(INPUT_STICK_Y),
        stable_name: "stick_y",
        label: "Stick Y",
        kind: InputKind::AnalogAxis {
            axis: AnalogAxisKind::Y,
        },
        player: Some(1),
        default_bindings: &[
            DefaultBinding::Mouse(MouseControl::AxisY),
            DefaultBinding::Pad(PadControl::FullAxis(PadAxis::RightY)),
        ],
    },
    // Digital direction keys (arrow keys / D-pad) drive the self-centering
    // stick: holding one deflects the axis; releasing returns it to center.
    InputControl {
        id: InputId(INPUT_STICK_LEFT),
        stable_name: "stick_left",
        label: "Stick Left",
        kind: InputKind::DigitalDirection {
            direction: Direction::Left,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_LEFT,
    },
    InputControl {
        id: InputId(INPUT_STICK_RIGHT),
        stable_name: "stick_right",
        label: "Stick Right",
        kind: InputKind::DigitalDirection {
            direction: Direction::Right,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_RIGHT,
    },
    InputControl {
        id: InputId(INPUT_STICK_UP),
        stable_name: "stick_up",
        label: "Stick Up",
        kind: InputKind::DigitalDirection {
            direction: Direction::Up,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_UP,
    },
    InputControl {
        id: InputId(INPUT_STICK_DOWN),
        stable_name: "stick_down",
        label: "Stick Down",
        kind: InputKind::DigitalDirection {
            direction: Direction::Down,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_DOWN,
    },
];

// ---------------------------------------------------------------------------
// System
// ---------------------------------------------------------------------------

/// I, Robot's hardware, everything the 6809 talks *to*. Held apart from the CPU
/// so a cycle dispatches at a concrete bus rather than a trait object (see
/// `docs/designs/concrete-bus-dispatch.md`).
#[derive(BusDebug, Saveable)]
#[save_version(1)]
#[save_tlv]
pub struct IrobotBoard {
    /// The address space persists its own writable regions and its page table,
    /// so the RAM and ROM banks `apply_banking` used to replay on load come
    /// back mapped where they were.
    #[debug_map(cpu = 0)]
    #[save(id = 1)]
    map: AddressSpace16,

    // GFX + palettes.
    #[save_skip]
    char_cache: GfxCache, // 64 × 8×8 1bpp alphanumeric chars
    /// Expanded from the colour PROM, so it is rebuilt at ROM load.
    #[save_skip]
    text_palette: [(u8, u8, u8); 32], // text-layer RGB (PROM 136029-125)
    /// Written by the CPU through `paletteram_w`, so unlike the text palette it
    /// is state.
    #[save(id = 2)]
    poly_palette: [(u8, u8, u8); 64], // polygon RGB (written via paletteram_w)

    // PROMs retained for later phases (text-color PROM + mathbox microcode).
    #[save_skip]
    proms: Vec<u8>, // 0x3420

    // AM2901 microcoded mathbox (owns the paged 0x2000-0x3FFF window memories).
    #[save(id = 3)]
    mathbox: IrobotMathbox,

    /// Polygon video: two 256×256 8-bit (palette-index) buffers,
    /// double-buffered. Boxed fixed-size arrays rather than `Vec`s: both are
    /// allocated once at their constant size and never resize, and a fixed
    /// array is a shape the save-state derive can encode.
    #[save(id = 4)]
    polybitmap: Box<[[u8; BITMAP_W * BITMAP_H]; 2]>,
    #[save(id = 5)]
    bufsel: u8, // current draw buffer (statwr bit 1); displayed = bufsel^1
    #[save(id = 6)]
    vg_clear: bool, // polygon-clear latch (statwr bit 0)
    #[save(id = 7)]
    commbank: u8, // comm-RAM bank read by the polygon generator (statwr bit 7)
    #[save(id = 8)]
    irvg_running: bool, // polygon generator busy flag (status bit 6)

    // Control registers / bank latches.
    #[save(id = 9)]
    out0: u8, // 0x1180: RAM bank, mathbox page/bank, alphamap (bit 7)
    #[save(id = 10)]
    statwr: u8, // 0x1140: polygon/mathbox control (edge-detected)
    #[save(id = 11)]
    rombanksel: u8, // 0x11C0: ROM bank select

    // Inputs (active low: 1 = released) + DIP banks.
    #[save(id = 12)]
    in0: u8,
    #[save(id = 13)]
    in1: u8,
    #[save(id = 14)]
    dsw1: u8,
    #[save(id = 15)]
    dsw2: u8,

    // NVRAM.
    #[save(id = 16)]
    novram: X2212,

    // Analog flight stick: ADC0809 (channel 0 = Y, channel 1 = X) and the
    // current [X, Y] raw stick positions feeding it. `dir_held` tracks the four
    // digital direction keys [left, right, up, down] for self-centering.
    #[save(id = 17)]
    adc: Adc0809,
    /// Saved whole rather than through `position()`, so the held-key flags come
    /// back with the position they belong to.
    #[save(id = 18)]
    stick: [AnalogAxis; 2],

    // Sound: four POKEYs @ 1.512 MHz on one output node. Save id 19 was the
    // four chips held separately, and is retired.
    #[save(id = 24)]
    quad: QuadPokey,
    /// C8 0.22 uF into R24 39k, the coupling into the second LM324 section:
    /// 18.5 Hz.
    #[save(id = 25)]
    stage_coupling: DcBlocker,
    /// Samples already mixed and waiting for the frontend to drain, which the
    /// next frame refills.
    #[save_skip(default)]
    audio_buffer: SampleRing<i16>,

    // Interrupts / timing.
    #[save(id = 20)]
    irq_pending: bool,
    #[save(id = 21)]
    firq_pending: bool,
    #[save(id = 22)]
    prev_v32: bool,
    #[save(id = 23)]
    clock: u64,

    /// Display framebuffer (native 256x232 RGB), filled one row at a time as
    /// the beam reaches each visible scanline.
    ///
    /// Only the **alphanumeric overlay** is a live read here. The polygon layer
    /// underneath it is a genuine hardware double buffer — the generator fills
    /// `polybitmap[bufsel]` while the display reads `polybitmap[bufsel ^ 1]` —
    /// and that indirection stays exactly as it was. What changed is that a row
    /// resolves the displayed buffer and overlays the text from live video RAM
    /// at the moment the beam is on it, rather than the whole frame doing both
    /// at the frame boundary.
    ///
    /// Derived output, so not saved, and not seeded after a load: the rows of
    /// the next frame overwrite every one of them.
    #[save_skip]
    pub(crate) framebuffer: Vec<u8>,
}

/// Atari I, Robot (1983): a 6809 beside the board it drives.
#[derive(BusDebug, Saveable)]
#[save_version(1)]
#[save_tlv]
pub struct IrobotSystem {
    #[debug_cpu("M6809")]
    #[save(id = 1)]
    cpu: M6809,
    #[debug_bus]
    #[save(id = 2)]
    pub board: IrobotBoard,
}

/// One CPU cycle: the scanline boundary, the 6809 against the board (which *is*
/// the bus), then the four POKEYs.
///
/// This is the debugger's path: it tests the frame position on every cycle so
/// that single-stepping still crosses scanline boundaries. A whole frame goes
/// through [`run_scanlines`], which hoists that test out.
#[inline]
pub fn tick(cpu: &mut M6809, board: &mut IrobotBoard) {
    Drive { cpu, board }.tick();
}

/// The CPU and the board as two disjoint borrows, which is what lets a cycle
/// dispatch at a concrete type while the shared drive stays generic.
///
/// Only the raster layers are driven from here. The polygon rasterizer runs to
/// completion off the bus writes that start it, as the real co-processor does,
/// and does not belong to the beam.
struct Drive<'a> {
    cpu: &'a mut M6809,
    board: &'a mut IrobotBoard,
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
fn step_cycle(cpu: &mut M6809, board: &mut IrobotBoard) {
    board.begin_cycle(cpu);
    cpu.execute_cycle(board, BusMaster::Cpu(0));
    board.end_cycle();
}

/// Run `cycles` CPU cycles, scanline-outer and cycle-inner. The caller must
/// start on a scanline boundary and pass a multiple of `cycles_per_scanline`;
/// the debugger's off-boundary stepping goes through [`tick`] instead.
pub fn run_scanlines(cpu: &mut M6809, board: &mut IrobotBoard, cycles: u64) {
    Drive { cpu, board }.run_scanlines(cycles);
}

/// Run one frame's worth of CPU cycles. Whole scanlines go through
/// [`run_scanlines`]; a partial scanline at either end (only after the debugger
/// has left the clock off-boundary) goes through [`tick`].
pub fn run_frame(cpu: &mut M6809, board: &mut IrobotBoard) {
    Drive { cpu, board }.run_frame();
}

/// I, Robot's two stick channels. Their electrical ranges are genuinely
/// asymmetric about the 0x80 rest position — X spans 96..159, Y 96..163 — so an
/// absolute deflection scales by whichever side it is heading toward, which is
/// exactly AnalogAxis::set_absolute's contract.
fn new_stick() -> [AnalogAxis; 2] {
    [
        AnalogAxis::new(AxisRange::new(STICK_X_MIN, STICK_CENTER, STICK_X_MAX)),
        AnalogAxis::new(AxisRange::new(STICK_Y_MIN, STICK_CENTER, STICK_Y_MAX)),
    ]
}

impl Default for IrobotSystem {
    fn default() -> Self {
        Self::new()
    }
}

impl Default for IrobotBoard {
    fn default() -> Self {
        Self::new()
    }
}

impl IrobotSystem {
    pub fn new() -> Self {
        Self {
            cpu: M6809::new(),
            board: IrobotBoard::new(),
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

    /// Read the CPU-facing bus, side effects and all. Distinct from the
    /// debugger's `BusDebug::peek`/`poke`, which avoid side effects.
    pub fn bus_read(&mut self, master: BusMaster, addr: u16) -> u8 {
        self.board.read(master, addr)
    }

    /// Write the CPU-facing bus, side effects and all. See [`Self::bus_read`].
    pub fn bus_write(&mut self, master: BusMaster, addr: u16, data: u8) {
        self.board.write(master, addr, data);
    }
}

impl IrobotBoard {
    pub fn new() -> Self {
        let mut sys = Self {
            map: Self::build_map(),
            char_cache: GfxCache::new(0, 8, 8),
            text_palette: [(0, 0, 0); 32],
            poly_palette: [(0, 0, 0); 64],
            proms: Vec::new(),
            mathbox: IrobotMathbox::new(),
            polybitmap: Box::new([[0; BITMAP_W * BITMAP_H]; 2]),
            bufsel: 0,
            vg_clear: false,
            commbank: 0,
            irvg_running: false,
            out0: 0,
            statwr: 0,
            rombanksel: 0,
            in0: 0xFF,
            in1: 0xFF,
            dsw1: DSW1_DEFAULT,
            dsw2: DSW2_DEFAULT,
            novram: X2212::new(),
            adc: Adc0809::new(),
            stick: new_stick(),
            quad: {
                let mut q = QuadPokey::with_clock(POKEY_CLOCK, sample_rate());
                q.set_output_load(IROBOT_POKEY_LOAD);
                q
            },
            stage_coupling: DcBlocker::with_cutoff(
                (1.0 / (std::f64::consts::TAU * 39_000.0 * 0.22e-6)) as f32,
                sample_rate(),
            ),
            audio_buffer: SampleRing::with_capacity(2048),
            irq_pending: false,
            firq_pending: false,
            prev_v32: false,
            clock: 0,
            framebuffer: vec![
                0u8;
                TIMING.display_width as usize * TIMING.display_height as usize * 3
            ],
        };
        // Seed the ADC with the centered stick so the analog axes read neutral
        // before any input even if the host never calls reset().
        sys.update_adc_inputs();
        sys
    }

    fn build_map() -> AddressSpace16 {
        use Region::*;
        let mut map = AddressSpace16::new();
        map.region(Ram, "Fixed RAM", 0x0000, 0x0800, AccessKind::ReadWrite)
            .backing_region(BankedRam, "Banked RAM", 0x1800)
            .region(VideoRam, "Video RAM", 0x1c00, 0x0400, AccessKind::ReadWrite)
            .backing_region(BankedRom, "Banked ROM", 0xc000)
            .region(Rom, "Program ROM", 0x6000, 0xa000, AccessKind::ReadOnly);
        // Point the banked windows at bank 0.
        map.remap_pages(0x08, 8, BankedRam, 0);
        map.remap_pages(0x40, 0x20, BankedRom, 0);
        map
    }

    pub fn load_rom_set(&mut self, rom_set: &RomSet) -> Result<(), RomLoadError> {
        let main = IROBOT_MAINCPU_ROM.load(rom_set)?;
        self.map.load_region(Region::Rom, &main[0x6000..0x10000]);
        self.map
            .load_region(Region::BankedRom, &main[0x10000..0x1c000]);

        let alpha = IROBOT_ALPHA_ROM.load(rom_set)?;
        self.char_cache = decode_gfx(&alpha, 0, 64, &CHAR_LAYOUT);

        self.proms = IROBOT_PROMS.load(rom_set)?;
        self.build_text_palette();

        // Mathbox: assembled big-endian ROM + the microcode PROMs (the bytes
        // after the 32-byte text-color PROM).
        let mathbox_rom = load_mathbox_rom(rom_set)?;
        self.mathbox.load(&self.proms[0x20..], &mathbox_rom);

        Ok(())
    }

    /// Build the 32-entry text palette from the 32-byte color PROM
    /// (`irobot_state::palette` in `irobot_v.cpp`). 3×2-bit RGB scaled by a
    /// 2-bit intensity; the entry index is bit-swapped so a tile's pen offset
    /// (`color*2 + pixel`) indexes directly.
    fn build_text_palette(&mut self) {
        for i in 0..32usize {
            let v = self.proms.get(i).copied().unwrap_or(0);
            let intensity = (v & 0x03) as u32;
            let r = (28 * ((v >> 6) & 0x03) as u32 * intensity) as u8;
            let g = (28 * ((v >> 4) & 0x03) as u32 * intensity) as u8;
            let b = (28 * ((v >> 2) & 0x03) as u32 * intensity) as u8;
            // MAME bitswap<8>(i,7,6,5,4,3,0,1,2): swap bit0 and bit2 of low 3 bits.
            let swapped = (i & 0xF8) | ((i & 1) << 2) | (i & 2) | ((i >> 2) & 1);
            self.text_palette[swapped] = (r, g, b);
        }
    }

    /// Write the polygon color RAM (`paletteram_w`): 9-bit value (8 data bits +
    /// address LSB), inverted, decoded as 3×2-bit RGB scaled by a 3-bit
    /// intensity. Consumed by the polygon layer in `render`.
    fn paletteram_w(&mut self, offset: u16, data: u8) {
        let color = (((data as u32) << 1) | (offset as u32 & 0x01)) ^ 0x1ff;
        let intensity = color & 0x07;
        let b = (12 * ((color >> 3) & 0x03) * intensity) as u8;
        let g = (12 * ((color >> 5) & 0x03) * intensity) as u8;
        let r = (12 * ((color >> 7) & 0x03) * intensity) as u8;
        self.poly_palette[((offset >> 1) & 0x3f) as usize] = (r, g, b);
    }

    /// Current video line (0..VTOTAL).
    fn scanline(&self) -> u64 {
        (self.clock % TIMING.cycles_per_frame()) / TIMING.cycles_per_scanline
    }

    /// Status register at 0x1080: bit 5 = mathbox done, bit 6 = polygon
    /// generator running, bit 7 = VBLANK. Like MAME's non-timing build, reading
    /// the mathbox-done and generator-running bits clears their flip-flops (so a
    /// started run reads busy exactly once).
    fn status_r(&mut self) -> u8 {
        let mut d = 0;
        if !self.mathbox.running() {
            d |= 0x20;
        }
        self.mathbox.clear_running();
        if self.irvg_running {
            d |= 0x40;
        }
        self.irvg_running = false;
        if self.scanline() >= VBLANK_LINE {
            d |= 0x80;
        }
        d
    }

    /// 0x1140 polygon/mathbox control (MAME `statwr_w`): bit 7 selects the
    /// comm-RAM bank; bit 1 selects the polygon draw buffer; bit 0 is the
    /// polygon-clear latch (rising edge clears the current draw buffer); a rising
    /// edge on bit 2 runs the polygon generator; a rising edge on bit 4 runs the
    /// mathbox + raises the completion FIRQ; bit 6 drives NOVRAM RECALL (active
    /// low).
    fn statwr_w(&mut self, data: u8) {
        self.commbank = (data >> 7) & 1;
        self.mathbox.set_commbank(self.commbank);
        self.bufsel = (data >> 1) & 1;
        if data & 0x01 != 0 && !self.vg_clear {
            self.poly_clear(self.bufsel as usize);
        }
        self.vg_clear = data & 0x01 != 0;
        if data & 0x04 != 0 && self.statwr & 0x04 == 0 {
            self.run_video();
            self.irvg_running = true;
        }
        if data & 0x10 != 0 && self.statwr & 0x10 == 0 {
            self.mathbox.run();
            self.firq_pending = true;
        }
        self.novram.recall(data & 0x40 == 0);
        self.statwr = data;
    }

    /// 0x1180 output latch: RAM bank (bits 6-5), mathbox memory select (bits
    /// 4-3) and bank (bits 2-1), alphamap (bit 7).
    fn out0_w(&mut self, data: u8) {
        self.out0 = data;
        if data & 0x60 != 0x60 {
            let bank = ((data & 0x60) >> 5) as u32;
            self.map
                .remap_pages(0x08, 8, Region::BankedRam, bank * 0x800);
        }
        self.mathbox.set_outx((data & 0x18) >> 3);
        self.mathbox.set_mpage((data & 0x06) >> 1);
    }

    /// 0x11C0 ROM bank select (bits 3-1 select one of six 8K banks).
    fn rom_banksel_w(&mut self, data: u8) {
        self.rombanksel = data;
        if data & 0x0e < 0x0c {
            let bank = ((data & 0x0e) >> 1) as u32;
            self.map
                .remap_pages(0x40, 0x20, Region::BankedRom, bank * 0x2000);
        }
    }

    /// Re-apply the live bank selection (after a state load, which restores the
    /// latches but not the page table).
    fn apply_banking(&mut self) {
        let ram_bank = if self.out0 & 0x60 != 0x60 {
            ((self.out0 & 0x60) >> 5) as u32
        } else {
            0
        };
        self.map
            .remap_pages(0x08, 8, Region::BankedRam, ram_bank * 0x800);
        let rom_bank = if self.rombanksel & 0x0e < 0x0c {
            ((self.rombanksel & 0x0e) >> 1) as u32
        } else {
            0
        };
        self.map
            .remap_pages(0x40, 0x20, Region::BankedRom, rom_bank * 0x2000);
    }

    /// Drive the self-centering stick from the held direction keys: a held
    /// direction deflects the axis to its range limit; releasing returns it to
    /// center. `dir_held` is `[left, right, up, down]`.
    fn update_stick(&mut self) {
        self.update_adc_inputs();
    }

    /// Push the raw stick positions onto the ADC inputs. Channel 0 = Y (AN0,
    /// direct); channel 1 = X (AN1), which MAME drives PORT_REVERSE — reflect it
    /// around the 0x80 center. `stick` is `[X, Y]`.
    fn update_adc_inputs(&mut self) {
        self.adc.set_input(0, self.stick[1].position() as u8);
        self.adc
            .set_input(1, (2 * STICK_CENTER - self.stick[0].position()) as u8);
    }

    /// Absolute deflection in `-1.0..=1.0` mapped to the channel range (centered
    /// at 0x80). `axis` is 0 = X, 1 = Y.
    fn set_stick_abs(&mut self, axis: usize, value: f32, _min: i32, _max: i32) {
        self.stick[axis].set_absolute(value);
        self.update_adc_inputs();
    }

    /// Relative (mouse) motion accumulated into the stick position and clamped.
    fn move_stick_rel(&mut self, axis: usize, delta: f32, _min: i32, _max: i32) {
        self.stick[axis].move_relative(delta);
        self.update_adc_inputs();
    }

    /// Decode a quad-POKEY access (`quad_pokeyn_r/w`): which POKEY (0-3) and
    /// register (0-15) the window offset selects.
    fn quad_pokey_decode(offset: u16) -> (usize, u16) {
        let pokey_num = ((offset >> 3) & !0x04) as usize;
        let reg = (offset & 7) | ((offset & 0x20) >> 2);
        (pokey_num, reg)
    }

    /// Quad-POKEY read. POKEY 0's ALLPOT register is wired directly to DSW2
    /// (MAME `allpot_r().set_ioport("DSW2")`); everything else comes from the
    /// POKEY register file.
    fn quad_pokey_r(&mut self, offset: u16) -> u8 {
        let (num, reg) = Self::quad_pokey_decode(offset);
        if num == 0 && reg == 8 {
            self.dsw2
        } else {
            self.quad.chip_mut(num).read(reg)
        }
    }

    /// Quad-POKEY write.
    fn quad_pokey_w(&mut self, offset: u16, data: u8) {
        let (num, reg) = Self::quad_pokey_decode(offset);
        self.quad.chip_mut(num).write(reg, data);
    }

    /// Board work that leads a CPU cycle: the 32V interrupt edge and the
    /// debugger's access-attribution latch.
    /// Work that only happens on the first cycle of a scanline: the 32V IRQ
    /// edge and compositing the row the beam is about to draw.
    ///
    /// The interrupt used to re-test the frame position inside
    /// [`begin_cycle`](Self::begin_cycle) on every cycle, which is exactly the
    /// test [`run_scanlines`] exists to hoist out.
    ///
    /// Public because the picture only exists once the beam has passed over it:
    /// a caller that wants a frame without running CPU cycles has to step the
    /// beam itself. Blanked lines are ignored, so walking `0..total_scanlines`
    /// draws exactly the visible rows.
    pub fn begin_scanline(&mut self, scanline: u64) {
        // Maskable IRQ follows 32V (line counter bit 5); assert on its rising
        // edge and let the handler clear it via 0x1100.
        let v32 = scanline & 32 != 0;
        if v32 && !self.prev_v32 {
            self.irq_pending = true;
        }
        self.prev_v32 = v32;

        // The visible window is scanlines 0..232, the declared display height.
        // Note this board's status VBLANK flag rises at line 224 instead
        // (`VBLANK_LINE`), eight lines earlier; the two constants disagree and
        // always did. The display size is what the framebuffer and every golden
        // pin are built on, so it is what the beam follows here, and squaring
        // the two is left alone rather than changed under cover of this work.
        if (scanline as usize) < TIMING.display_height as usize {
            self.render_scanline(scanline as usize);
        }
    }

    fn begin_cycle(&mut self, cpu: &M6809) {
        if self.map.has_any_watchpoints() {
            let pc = cpu.at_instruction_boundary().then_some(cpu.pc as u32);
            self.map.latch_access_context(self.clock, pc);
        }
    }

    /// Board work after the CPU's cycle: the POKEYs and the clock.
    fn end_cycle(&mut self) {
        // The four POKEYs run at the CPU clock (1:1).
        self.quad.tick();

        self.clock += 1;
    }

    /// Drain the shared node and carry it to the connector. Called once per
    /// frame.
    ///
    /// The node's output is how far it sits below `AUD5V`, for the devices of
    /// all four chips together. The first LM324 section turns that into
    /// `-R20/R19` = -4.55 times itself about `AUD5V`, a scale; dividing by the
    /// four chips' full drop makes every device on all of them read 1.0. C8
    /// then couples it into the second section at 18.5 Hz, and the second and
    /// third sections give `AUD2` and its inverse `AUD1`, which the power
    /// supply's amplifier takes as its input and its input ground: it hears the
    /// difference, twice either one, in phase. So one channel is the mono mix,
    /// up to a scale. What that amplifier does after its input is not on any
    /// sheet in the package and is not modeled.
    fn mix_audio(&mut self) {
        let full = IROBOT_POKEY_LOAD.full_scale_of_chips(4) as f32;
        for s in self.quad.drain_audio() {
            let coupled = self.stage_coupling.process(s / full);
            self.audio_buffer
                .push((coupled * 32767.0).clamp(i16::MIN as f32, i16::MAX as f32) as i16);
        }
    }

    /// Clear a polygon draw buffer to the background pen.
    fn poly_clear(&mut self, buf: usize) {
        self.polybitmap[buf].fill(0);
    }

    /// Bresenham line into the polygon bitmap, clipped to the 256×256 window
    /// (MAME `draw_line`).
    fn draw_line(bitmap: &mut [u8], x1: i32, y1: i32, x2: i32, y2: i32, col: u8) {
        let dx = (x1 - x2).abs();
        let dy = (y1 - y2).abs();
        let sx = if x1 <= x2 { 1 } else { -1 };
        let sy = if y1 <= y2 { 1 } else { -1 };
        let (mut x, mut y) = (x1, y1);
        let mut cx = dx / 2;
        let mut cy = dy / 2;
        let plot = |bitmap: &mut [u8], x: i32, y: i32| {
            if (0..BITMAP_W as i32).contains(&x) && (0..BITMAP_H as i32).contains(&y) {
                bitmap[((y << 8) + x) as usize] = col;
            }
        };
        if dx >= dy {
            loop {
                plot(bitmap, x, y);
                if x == x2 {
                    break;
                }
                x += sx;
                cx -= dy;
                if cx < 0 {
                    y += sy;
                    cx += dx;
                }
            }
        } else {
            loop {
                plot(bitmap, x, y);
                if y == y2 {
                    break;
                }
                y += sy;
                cy -= dx;
                if cy < 0 {
                    x += sx;
                    cy += dy;
                }
            }
        }
    }

    /// Run the polygon generator (MAME `run_video`): walk the mathbox-built
    /// display list in comm RAM `commbank` and rasterize points / vectors /
    /// filled polygons into the current draw buffer `bufsel`.
    fn run_video(&mut self) {
        const XMAX: i32 = BITMAP_W as i32;
        const YMAX: i32 = BITMAP_H as i32;
        let round = |x: i32| (x >> 7) - 128;
        let sext = |v: i32| if v >= 0x8000 { v - 0x10000 } else { v };

        // Disjoint field borrows: the draw buffer (mut) and the comm RAM (shared).
        let bitmap = &mut self.polybitmap[self.bufsel as usize];
        let comram = self.mathbox.comram(self.commbank as usize);
        // 11-bit (0x800-word) comm-RAM address space wraps, matching the hardware.
        let cw = |i: i32| comram[i as usize & 0x7ff] as i32;

        let mut lpnt: i32 = 0;
        while lpnt < 0x7ff {
            let d1 = cw(lpnt);
            lpnt += 1;
            if d1 == 0xffff {
                break;
            }
            let mut spnt = d1 & 0x07ff;
            match (d1 & 0xf000) >> 12 {
                // Point objects.
                0x8 => {
                    while spnt < 0x7ff {
                        let raw_x = cw(spnt);
                        if raw_x == 0xffff {
                            break;
                        }
                        let raw_y = cw(spnt + 1);
                        let color = (raw_y & 0x3f) as u8;
                        let (x, y) = (round(raw_x), round(raw_y));
                        if (0..XMAX).contains(&x) && (0..YMAX).contains(&y) {
                            bitmap[((y << 8) + x) as usize] = color;
                        }
                        spnt += 2;
                    }
                }
                // Vector (line) objects.
                0xc => {
                    while spnt < 0x7ff {
                        let raw_ey = cw(spnt);
                        if raw_ey == 0xffff {
                            break;
                        }
                        let ey = round(raw_ey);
                        let raw_sy = cw(spnt + 1);
                        let color = (raw_sy & 0x3f) as u8;
                        let sy = round(raw_sy);
                        let sx = cw(spnt + 3);
                        let word1 = sext(cw(spnt + 2));
                        let ex = sx + word1 * (ey - sy + 1);
                        Self::draw_line(bitmap, round(sx), sy, round(ex), ey, color);
                        spnt += 4;
                    }
                }
                // Filled polygon: two slope lists advanced in lockstep, the span
                // between the left/right edges filled on each scanline.
                0x4 => {
                    let mut spnt2 = cw(spnt) & 0x7ff;
                    let mut sx = cw(spnt + 1);
                    let mut sx2 = cw(spnt + 2);
                    let raw_sy = cw(spnt + 3);
                    let color = (raw_sy & 0x3f) as u8;
                    let mut sy = round(raw_sy);
                    spnt += 4;

                    let mut word1 = sext(cw(spnt));
                    let mut ey = cw(spnt + 1);
                    if word1 != -1 || ey != 0xffff {
                        ey = round(ey);
                        spnt += 2;
                        let mut word2 = sext(cw(spnt2));
                        let mut ey2 = round(cw(spnt2 + 1));
                        spnt2 += 2;
                        loop {
                            if (0..YMAX).contains(&sy) {
                                let mut x1 = round(sx);
                                let mut x2 = round(sx2);
                                if x1 > x2 {
                                    std::mem::swap(&mut x1, &mut x2);
                                }
                                x1 = x1.max(0);
                                x2 = x2.min(XMAX - 1);
                                if x1 < x2 {
                                    let start = ((sy << 8) + x1 + 1) as usize;
                                    bitmap[start..start + (x2 - x1) as usize].fill(color);
                                }
                            }
                            sy += 1;
                            if sy > ey {
                                word1 = sext(cw(spnt));
                                ey = cw(spnt + 1);
                                if word1 == -1 && ey == 0xffff {
                                    break;
                                }
                                ey = round(ey);
                                spnt += 2;
                            } else {
                                sx += word1;
                            }
                            if sy > ey2 {
                                word2 = sext(cw(spnt2));
                                ey2 = round(cw(spnt2 + 1));
                                spnt2 += 2;
                            } else {
                                sx2 += word2;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Copy the latest framebuffer into the frontend's `buffer`.
    ///
    /// This does not draw. Each visible row was composited at its own scanline
    /// boundary in [`render_scanline`](Self::render_scanline) as the beam
    /// reached it.
    fn render(&self, buffer: &mut [u8]) {
        buffer.copy_from_slice(&self.framebuffer);
    }

    /// Draw one visible scanline: the displayed polygon buffer through the
    /// polygon palette, then the alphanumeric tile layer (transparent pen 0)
    /// composited on top. Tile color = `((data & 0xC0) >> 6) | (alphamap >> 4)`;
    /// the char gfx is 1bpp.
    ///
    /// **Only the overlay is a live read, and that is the whole point of this
    /// board's migration.** The polygon layer underneath is a genuine hardware
    /// double buffer: the generator fills `polybitmap[bufsel]` while the display
    /// reads `polybitmap[bufsel ^ 1]`, so its contents are latched by the
    /// hardware and a row simply reads the buffer the display is pointed at.
    /// That indirection is unchanged. The alphanumeric layer has no such latch —
    /// it comes straight out of video RAM — so it is read on the row that shows
    /// it, and a write partway down the screen now splits the text there.
    ///
    /// Reading `bufsel` per row rather than once per frame is a real change and
    /// it is the correct one: the display circuit follows the select line, so a
    /// mid-frame swap shows the old buffer above and the new one below. Traced
    /// on this ROM set, the control register at `0x1140` *is* written during
    /// active display — scanlines 125 and 126 of frame 1799 — but bit 1 holds
    /// the same value across those writes, so the selection does not actually
    /// change there and no seam appears. The swaps themselves land in blanking,
    /// at scanlines 234 to 249.
    fn render_scanline(&mut self, y: usize) {
        let w = TIMING.display_width as usize;
        let mut row = [(0u8, 0u8, 0u8); 256];

        // Displayed polygon buffer is the one not currently being drawn into.
        let poly = &self.polybitmap[(self.bufsel ^ 1) as usize];
        for (x, p) in row.iter_mut().enumerate().take(w) {
            *p = self.poly_palette[poly[(y << 8) + x] as usize & 0x3f];
        }

        // The alphanumeric overlay. Guarded rather than unconditional: the char
        // ROM is decoded at load, so a bare board has an empty cache and
        // `GfxCache::pixel` indexes a `Vec`. The polygon layer above still
        // draws, which is what the whole-frame render did too.
        if self.char_cache.count() != 0 {
            let vram = self.map.region_data(Region::VideoRam);
            let alphamap = ((self.out0 & 0x80) >> 4) as usize;
            let ty = y / 8;
            let py = y % 8;
            // One tile row: 32 cells, each contributing 8 pixels of this line,
            // rather than the whole 32x29 grid.
            for tx in 0..32usize {
                let data = vram[ty * 32 + tx] as usize;
                let code = data & 0x3f;
                let color = ((data & 0xc0) >> 6) | alphamap;
                let rgb = self.text_palette[(color * 2 + 1) & 0x1f];
                let line = self.char_cache.row_slice(code, py);
                for (px, &pen) in line.iter().enumerate().take(8) {
                    if pen == 0 {
                        continue; // transparent
                    }
                    row[tx * 8 + px] = rgb;
                }
            }
        }

        let out = y * w * 3;
        for (x, &(r, g, b)) in row.iter().enumerate().take(w) {
            let off = out + x * 3;
            self.framebuffer[off] = r;
            self.framebuffer[off + 1] = g;
            self.framebuffer[off + 2] = b;
        }
    }
}

// ---------------------------------------------------------------------------
// Bus
// ---------------------------------------------------------------------------

// The board is the bus.
impl Bus for IrobotBoard {
    type Address = u16;
    type Data = u8;

    fn is_halted_for(&self, _master: BusMaster) -> bool {
        false
    }

    fn read(&mut self, master: BusMaster, addr: u16) -> u8 {
        let data = match addr {
            0x0000..=0x0fff => self.map.read_backing(addr), // fixed + banked RAM
            0x1000..=0x103f => self.in0,
            0x1040..=0x107f => self.in1,
            0x1080..=0x10bf => self.status_r(),
            0x10c0..=0x10ff => self.dsw1,
            0x1200..=0x12ff => self.novram.read(addr & 0xff),
            0x1300..=0x13ff => self.adc.data_r(), // analog-stick ADC result
            0x1400..=0x143f => self.quad_pokey_r(addr & 0x3f),
            0x1c00..=0x1fff => self.map.read_backing(addr), // video RAM
            0x2000..=0x3fff => self.mathbox.sharedmem_r(addr - 0x2000), // paged mathbox window
            0x4000..=0xffff => self.map.read_backing(addr), // banked + fixed ROM
            _ => 0xff,
        };
        self.map.watch_read(0, master, addr, data);
        data
    }

    fn write(&mut self, master: BusMaster, addr: u16, data: u8) {
        self.map.watch_write(0, master, addr, data);
        match addr {
            0x0000..=0x0fff => self.map.write_backing(addr, data),
            0x1100..=0x113f => self.irq_pending = false, // clear IRQ
            0x1140..=0x117f => self.statwr_w(data),
            0x1180..=0x11bf => self.out0_w(data),
            0x11c0..=0x11ff => self.rom_banksel_w(data),
            0x1200..=0x12ff => self.novram.write(addr & 0xff, data),
            0x1400..=0x143f => self.quad_pokey_w(addr & 0x3f, data),
            0x1800..=0x18ff => self.paletteram_w(addr & 0xff, data),
            0x1900..=0x19ff => {} // watchdog reset (not modelled)
            0x1a00..=0x1a3f => self.firq_pending = false, // clear FIRQ
            0x1b00..=0x1bff => self.adc.address_offset_start_w(addr & 0x03), // ADC start
            0x1c00..=0x1fff => self.map.write_backing(addr, data), // video RAM
            0x2000..=0x3fff => self.mathbox.sharedmem_w(addr - 0x2000, data), // paged mathbox window
            _ => {}                                                           // ROM / unmapped
        }
    }

    fn check_interrupts(&mut self, _target: BusMaster) -> InterruptState {
        InterruptState {
            nmi: false,
            irq: self.irq_pending,
            firq: self.firq_pending,
            irq_vector: 0,
            irq_level: 0,
        }
    }
}

// ---------------------------------------------------------------------------
// Machine traits
// ---------------------------------------------------------------------------

impl Renderable for IrobotSystem {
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

impl AudioSource for IrobotSystem {
    fn fill_audio(&mut self, buffer: &mut [i16]) -> usize {
        self.board.audio_buffer.pop_front_into(buffer)
    }
    fn audio_sample_rate(&self) -> u32 {
        sample_rate()
    }
}

impl MachineCore for IrobotSystem {
    fn gfx_sheets(&self) -> Vec<phosphor_core::core::machine::GfxSheet<'_>> {
        use phosphor_core::core::machine::GfxSheet;
        // I, Robot renders 3-D polygons into a framebuffer; its only decoded
        // GFX is the alphanumeric overlay font.
        vec![GfxSheet {
            name: "chars",
            cache: &self.board.char_cache,
            palette: &self.board.text_palette,
        }]
    }

    fn run_frame(&mut self) {
        run_frame(&mut self.cpu, &mut self.board);
        self.board.mix_audio();
    }

    fn reset(&mut self) {
        self.board.out0 = 0;
        self.board.statwr = 0;
        self.board.rombanksel = 0;
        self.board.irq_pending = false;
        self.board.firq_pending = false;
        self.board.prev_v32 = false;
        self.board.clock = 0;
        self.board.novram.reset();
        self.board.mathbox.reset();
        self.board.adc.reset();
        self.board.stick = new_stick();
        self.board.update_adc_inputs();
        self.board.quad.reset();
        self.board.stage_coupling.reset();
        self.board.audio_buffer.clear();
        self.board.bufsel = 0;
        self.board.vg_clear = false;
        self.board.commbank = 0;
        self.board.irvg_running = false;
        self.board.polybitmap[0].fill(0);
        self.board.polybitmap[1].fill(0);
        self.board.map.region_data_mut(Region::Ram).fill(0);
        self.board.map.region_data_mut(Region::BankedRam).fill(0);
        self.board.map.region_data_mut(Region::VideoRam).fill(0);
        self.board.apply_banking();
        self.cpu.reset(&mut self.board, BusMaster::Cpu(0));
    }

    fn frame_rate_hz(&self) -> f64 {
        TIMING.frame_rate_hz()
    }

    fn machine_id(&self) -> &str {
        "irobot"
    }

    crate::machine_clock_declaration!(TIMING, crate::atari::irobot::clock_tree);
}

impl SaveState for IrobotSystem {
    crate::machine_save_state!();
}

impl Nvram for IrobotSystem {
    fn save_nvram(&self) -> Option<&[u8]> {
        Some(self.board.novram.nvram())
    }
    fn load_nvram(&mut self, data: &[u8]) {
        self.board.novram.load_nvram(data);
    }
}

impl InputConfigurable for IrobotSystem {
    fn input_controls(&self) -> &'static [InputControl] {
        IROBOT_CONTROLS
    }

    fn handle_input(&mut self, event: InputEvent) {
        match event {
            InputEvent::Button { id, pressed } => {
                // All buttons are active low: clear on press, set on release.
                let apply = |reg: &mut u8, bit: u8| {
                    if pressed {
                        *reg &= !(1 << bit);
                    } else {
                        *reg |= 1 << bit;
                    }
                };
                match id.0 {
                    INPUT_SERVICE => apply(&mut self.board.in0, 4),
                    INPUT_COIN3 => apply(&mut self.board.in0, 5),
                    INPUT_COIN1 => apply(&mut self.board.in0, 6),
                    INPUT_COIN2 => apply(&mut self.board.in0, 7),
                    INPUT_FIRE => apply(&mut self.board.in1, 4),
                    INPUT_BUTTON2 => apply(&mut self.board.in1, 5),
                    INPUT_START2 => apply(&mut self.board.in1, 6),
                    INPUT_START1 => apply(&mut self.board.in1, 7),
                    // Digital stick directions feed the self-centering stick.
                    INPUT_STICK_LEFT => {
                        self.board.stick[0].set_held(false, pressed);
                        self.board.update_stick();
                    }
                    INPUT_STICK_RIGHT => {
                        self.board.stick[0].set_held(true, pressed);
                        self.board.update_stick();
                    }
                    INPUT_STICK_UP => {
                        self.board.stick[1].set_held(false, pressed);
                        self.board.update_stick();
                    }
                    INPUT_STICK_DOWN => {
                        self.board.stick[1].set_held(true, pressed);
                        self.board.update_stick();
                    }
                    _ => {}
                }
            }
            // Analog stick: an absolute deflection (-1.0..=1.0) maps straight to
            // the channel range; relative motion (mouse) accumulates and clamps.
            InputEvent::Absolute { id, value } => match id.0 {
                INPUT_STICK_X => self.board.set_stick_abs(0, value, STICK_X_MIN, STICK_X_MAX),
                INPUT_STICK_Y => self.board.set_stick_abs(1, value, STICK_Y_MIN, STICK_Y_MAX),
                _ => {}
            },
            InputEvent::Relative { id, delta } => match id.0 {
                INPUT_STICK_X => self
                    .board
                    .move_stick_rel(0, delta, STICK_X_MIN, STICK_X_MAX),
                INPUT_STICK_Y => self
                    .board
                    .move_stick_rel(1, delta, STICK_Y_MIN, STICK_Y_MAX),
                _ => {}
            },
        }
    }

    /// Also clears conditioned analog state: the digital releases above cannot
    /// reach accumulated motion or a held deflection.
    fn release_all_inputs(&mut self) {
        phosphor_core::core::machine::release_all_controls(self);
        for c in &mut self.board.stick {
            c.release_all();
        }
    }
}

// ---------------------------------------------------------------------------
// DIP switches
// ---------------------------------------------------------------------------
// DSW1 (3J) is read directly at 0x10C0; DSW2 (5E) is read through POKEY 0's
// ALLPOT line. Choice bits/labels follow MAME's `irobot` port layout.
const DSW1_DEFAULT: u8 = 0x00;
const DSW2_DEFAULT: u8 = 0xFF;

const IROBOT_DIP_BANKS: &[DipSwitchBank] = &[
    DipSwitchBank {
        name: "DSW1 (3J)",
        options: &[
            DipOption {
                name: "Coins Per Credit",
                mask: 0x03,
                apply: DipApplyTiming::Immediate,
                choices: &[
                    DipChoice {
                        label: "1 Coin/1 Credit",
                        value: 0x00,
                    },
                    DipChoice {
                        label: "2 Coins/1 Credit",
                        value: 0x01,
                    },
                    DipChoice {
                        label: "3 Coins/1 Credit",
                        value: 0x02,
                    },
                    DipChoice {
                        label: "4 Coins/1 Credit",
                        value: 0x03,
                    },
                ],
                conditional: &[],
            },
            DipOption {
                name: "Right Coin",
                mask: 0x0c,
                apply: DipApplyTiming::Immediate,
                choices: &[
                    DipChoice {
                        label: "×1",
                        value: 0x00,
                    },
                    DipChoice {
                        label: "×4",
                        value: 0x04,
                    },
                    DipChoice {
                        label: "×5",
                        value: 0x08,
                    },
                    DipChoice {
                        label: "×6",
                        value: 0x0c,
                    },
                ],
                conditional: &[],
            },
            DipOption {
                name: "Left Coin",
                mask: 0x10,
                apply: DipApplyTiming::Immediate,
                choices: &[
                    DipChoice {
                        label: "×1",
                        value: 0x00,
                    },
                    DipChoice {
                        label: "×2",
                        value: 0x10,
                    },
                ],
                conditional: &[],
            },
            DipOption {
                name: "Bonus Adder",
                mask: 0xe0,
                apply: DipApplyTiming::Immediate,
                choices: &[
                    DipChoice {
                        label: "None",
                        value: 0x00,
                    },
                    DipChoice {
                        label: "1 Credit / 2 Units",
                        value: 0x20,
                    },
                    DipChoice {
                        label: "1 Credit / 3 Units",
                        value: 0xa0,
                    },
                    DipChoice {
                        label: "1 Credit / 4 Units",
                        value: 0x40,
                    },
                    DipChoice {
                        label: "1 Credit / 5 Units",
                        value: 0x80,
                    },
                    DipChoice {
                        label: "2 Credits / 4 Units",
                        value: 0x60,
                    },
                    DipChoice {
                        label: "Free Play",
                        value: 0xe0,
                    },
                ],
                conditional: &[],
            },
        ],
    },
    DipSwitchBank {
        name: "DSW2 (5E)",
        options: &[
            DipOption {
                name: "Language",
                mask: 0x01,
                apply: DipApplyTiming::Immediate,
                choices: &[
                    DipChoice {
                        label: "German",
                        value: 0x00,
                    },
                    DipChoice {
                        label: "English",
                        value: 0x01,
                    },
                ],
                conditional: &[],
            },
            DipOption {
                name: "Minimum Game Time",
                mask: 0x02,
                apply: DipApplyTiming::Immediate,
                choices: &[
                    DipChoice {
                        label: "90 Seconds",
                        value: 0x00,
                    },
                    DipChoice {
                        label: "None",
                        value: 0x02,
                    },
                ],
                conditional: &[],
            },
            DipOption {
                name: "Bonus Life",
                mask: 0x0c,
                apply: DipApplyTiming::Immediate,
                choices: &[
                    DipChoice {
                        label: "None",
                        value: 0x08,
                    },
                    DipChoice {
                        label: "20000",
                        value: 0x0c,
                    },
                    DipChoice {
                        label: "30000",
                        value: 0x00,
                    },
                    DipChoice {
                        label: "50000",
                        value: 0x04,
                    },
                ],
                conditional: &[],
            },
            DipOption {
                name: "Lives",
                mask: 0x30,
                apply: DipApplyTiming::Immediate,
                choices: &[
                    DipChoice {
                        label: "2",
                        value: 0x20,
                    },
                    DipChoice {
                        label: "3",
                        value: 0x30,
                    },
                    DipChoice {
                        label: "4",
                        value: 0x00,
                    },
                    DipChoice {
                        label: "5",
                        value: 0x10,
                    },
                ],
                conditional: &[],
            },
            DipOption {
                name: "Difficulty",
                mask: 0x40,
                apply: DipApplyTiming::Immediate,
                choices: &[
                    DipChoice {
                        label: "Easy",
                        value: 0x00,
                    },
                    DipChoice {
                        label: "Medium",
                        value: 0x40,
                    },
                ],
                conditional: &[],
            },
            DipOption {
                name: "Demo Mode",
                mask: 0x80,
                apply: DipApplyTiming::Immediate,
                choices: &[
                    DipChoice {
                        label: "Off",
                        value: 0x80,
                    },
                    DipChoice {
                        label: "On",
                        value: 0x00,
                    },
                ],
                conditional: &[],
            },
        ],
    },
];

crate::impl_dip_switches!(IrobotSystem, IROBOT_DIP_BANKS, board.dsw1, board.dsw2);

crate::impl_standalone_debug!(IrobotSystem);
impl Profilable for IrobotSystem {}
impl phosphor_core::core::debug_trace::DebugTrace for IrobotSystem {}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

crate::register_machine!(IrobotSystem, "irobot", &["irobot"], IROBOT_CONTROLS);

inventory::submit! {
    DisasmRegion {
        machine: "irobot",
        region: "main",
        cpu: DisasmCpu::M6809,
        org: 0x6000,
        size: 0xa000,
        load: |rs| IROBOT_MAINCPU_ROM.load(rs).map(|m| m[0x6000..0x10000].to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rom_regions_are_well_formed() {
        assert_eq!(IROBOT_MAINCPU_ROM.size, 0x1c000);
        assert_eq!(IROBOT_ALPHA_ROM.size, 0x800);
        assert_eq!(IROBOT_PROMS.size, 0x3420);
        // PROM entries are contiguous and fill the region exactly.
        let mut next = 0;
        for e in IROBOT_PROMS.entries {
            assert_eq!(e.offset, next, "PROM {} not contiguous", e.name);
            next += e.size;
        }
        assert_eq!(next, IROBOT_PROMS.size);
    }

    #[test]
    fn dip_tables_are_valid() {
        crate::assert_dip_banks_valid(IROBOT_DIP_BANKS, &[DSW1_DEFAULT, DSW2_DEFAULT]);
    }

    #[test]
    fn disasm_region_registered() {
        let main = crate::disasm_registry::find("irobot", "main").expect("main region");
        assert_eq!(main.cpu, crate::disasm_registry::DisasmCpu::M6809);
        assert_eq!((main.org, main.size), (0x6000, 0xa000));
    }

    /// End-to-end check on the real ROM set. Opt-in: set `IROBOT_ROM_DIR` to a
    /// directory of extracted I, Robot ROM files. Skipped (passes) when unset so
    /// CI without ROMs is unaffected.
    #[test]
    fn real_rom_renders_and_sounds() {
        let Ok(dir) = std::env::var("IROBOT_ROM_DIR") else {
            return;
        };
        let rom_set = RomSet::from_directory(std::path::Path::new(&dir)).unwrap();
        let mut sys = IrobotSystem::new();
        sys.load_rom_set(&rom_set).unwrap();
        MachineCore::reset(&mut sys);
        for _ in 0..600 {
            sys.run_frame();
        }
        // The mathbox built a display list that the rasterizer drew.
        let poly_pixels = sys.board.polybitmap[0]
            .iter()
            .chain(&sys.board.polybitmap[1])
            .filter(|&&b| b != 0)
            .count();
        assert!(poly_pixels > 0, "polygons should be rasterized");
        // The sound pipeline produced audio.
        let mut buf = vec![0i16; 8192];
        assert!(sys.fill_audio(&mut buf) > 0, "audio should be produced");
        // The CPU is running in ROM, not crashed into unmapped space.
        assert!(sys.cpu.pc >= 0x4000);
    }

    /// A raw value whose `ROUND_TO_PIXEL` ((v>>7)-128) maps to `px`, with the
    /// low 6 bits set to `color`.
    fn pixel_word(px: i32, color: u16) -> u16 {
        (((px + 128) as u16) << 7) | (color & 0x3f)
    }

    /// Write a 16-bit big-endian comm-RAM word (bank 0) through the CPU's paged
    /// window (out0 selects outx=2 = comm RAM).
    fn write_comram(sys: &mut IrobotSystem, word: u16, val: u16) {
        sys.board.out0_w(0x10); // outx = 2 (comm RAM), bank 0
        let off = 0x2000 + word * 2;
        Bus::write(&mut sys.board, BusMaster::Cpu(0), off, (val >> 8) as u8);
        Bus::write(
            &mut sys.board,
            BusMaster::Cpu(0),
            off + 1,
            (val & 0xff) as u8,
        );
    }

    #[test]
    fn draw_line_plots_clipped_run() {
        let mut bm = vec![0u8; BITMAP_W * BITMAP_H];
        IrobotBoard::draw_line(&mut bm, 2, 5, 6, 5, 9); // horizontal run y=5
        for x in 2..=6 {
            assert_eq!(bm[(5 << 8) + x], 9, "x={x} on the line");
        }
        assert_eq!(bm[(5 << 8) + 7], 0, "past the end");
        // Off-screen endpoints are clipped, not panicking.
        IrobotBoard::draw_line(&mut bm, -50, -50, 300, 300, 1);
    }

    #[test]
    fn run_video_rasterizes_a_point() {
        let mut sys = IrobotSystem::new();
        // Object table: one point object whose data starts at word 2.
        write_comram(&mut sys, 0, 0x8000 | 2);
        write_comram(&mut sys, 1, 0xffff); // end of object table
        write_comram(&mut sys, 2, pixel_word(10, 0)); // X = 10
        write_comram(&mut sys, 3, pixel_word(20, 5)); // Y = 20, color 5
        write_comram(&mut sys, 4, 0xffff); // end of point list
        sys.board.statwr_w(0x04); // bit 2 rising → run the polygon generator (bufsel 0)
        assert_eq!(sys.board.polybitmap[0][(20 << 8) + 10], 5);
    }

    #[test]
    fn run_video_fills_a_polygon() {
        let mut sys = IrobotSystem::new();
        // Object table → polygon data at word 6.
        write_comram(&mut sys, 0, 0x4000 | 6);
        write_comram(&mut sys, 1, 0xffff);
        write_comram(&mut sys, 6, 20); // pointer to second slope list (word 20)
        write_comram(&mut sys, 7, pixel_word(20, 0)); // left edge start X = 20
        write_comram(&mut sys, 8, pixel_word(40, 0)); // right edge start X = 40
        write_comram(&mut sys, 9, pixel_word(10, 3)); // start Y = 10, color 3
        write_comram(&mut sys, 10, 0); // slope 1 = 0 (vertical edge)
        write_comram(&mut sys, 11, pixel_word(15, 0)); // edge 1 ends at Y = 15
        write_comram(&mut sys, 12, 0xffff); // slope-list 1 terminator (word1 = -1)
        write_comram(&mut sys, 13, 0xffff); // ...and ey = 0xffff
        write_comram(&mut sys, 20, 0); // slope 2 = 0
        write_comram(&mut sys, 21, pixel_word(15, 0)); // edge 2 ends at Y = 15
        sys.board.statwr_w(0x04);
        // Spans fill x in [21, 40] for rows 10..=15.
        assert_eq!(
            sys.board.polybitmap[0][(12 << 8) + 30],
            3,
            "inside the polygon"
        );
        assert_eq!(
            sys.board.polybitmap[0][(12 << 8) + 20],
            0,
            "left edge excluded"
        );
        assert_eq!(
            sys.board.polybitmap[0][(9 << 8) + 30],
            0,
            "above the polygon"
        );
        assert_eq!(
            sys.board.polybitmap[0][(16 << 8) + 30],
            0,
            "below the polygon"
        );
    }

    /// Walk the beam over a whole frame's scanlines so every visible row is
    /// drawn. The picture only exists once the beam has passed over it, so a
    /// test that pokes video state has to scan before it can look.
    fn scan_frame(sys: &mut IrobotSystem) {
        for s in 0..TIMING.total_scanlines {
            sys.board.begin_scanline(s);
        }
    }

    #[test]
    fn render_draws_polygon_through_palette() {
        let mut sys = IrobotSystem::new();
        sys.board.poly_palette[7] = (10, 20, 30);
        // bufsel 0 ⇒ the displayed buffer is index 1.
        sys.board.polybitmap[1][(50 << 8) + 60] = 7;
        let (w, h) = sys.display_size();
        let mut buf = vec![0u8; (w * h * 3) as usize];
        scan_frame(&mut sys);
        sys.render_frame(&mut buf);
        let off = (50 * w as usize + 60) * 3;
        assert_eq!(&buf[off..off + 3], &[10, 20, 30]);
    }

    #[test]
    fn render_composites_text_over_polygon() {
        let mut sys = IrobotSystem::new();
        // All-ones char data ⇒ every char pixel is opaque (pen 1).
        sys.board.char_cache = decode_gfx(&[0xFFu8; 0x800], 0, 64, &CHAR_LAYOUT);
        sys.board.text_palette[1] = (200, 10, 20); // tile data 0 → color 0 → pen 1
        // A non-zero polygon background that the text must cover.
        sys.board.poly_palette[4] = (1, 2, 3);
        sys.board.polybitmap[1].fill(4);
        let (w, h) = sys.display_size();
        let mut buf = vec![0u8; (w * h * 3) as usize];
        scan_frame(&mut sys);
        sys.render_frame(&mut buf);
        // Tile (0,0) is opaque text everywhere → text color wins over polygon.
        assert_eq!(&buf[0..3], &[200, 10, 20]);
    }

    // -----------------------------------------------------------------------
    // Per-scanline rendering (W5)
    // -----------------------------------------------------------------------

    const BLUE: (u8, u8, u8) = (0, 0, 0xFF);
    const RED: (u8, u8, u8) = (0xFF, 0, 0);

    fn pixel(sys: &IrobotSystem, x: usize, y: usize) -> (u8, u8, u8) {
        let w = TIMING.display_width as usize;
        let o = (y * w + x) * 3;
        (
            sys.board.framebuffer[o],
            sys.board.framebuffer[o + 1],
            sys.board.framebuffer[o + 2],
        )
    }

    /// A machine whose alphanumeric layer is opaque everywhere, so the tile
    /// data byte's colour field is the only thing that varies.
    fn system_with_opaque_text() -> IrobotSystem {
        let mut sys = IrobotSystem::new();
        sys.board.char_cache = decode_gfx(&[0xFFu8; 0x800], 0, 64, &CHAR_LAYOUT);
        // Tile data 0x00 -> colour 0 -> text_palette[1]; 0x40 -> colour 1 ->
        // text_palette[3].
        sys.board.text_palette[1] = BLUE;
        sys.board.text_palette[3] = RED;
        sys
    }

    /// The live-read half of this board. The alphanumeric overlay comes
    /// straight out of video RAM with no latch anywhere, so rewriting it
    /// partway down the screen changes only the rows below the write.
    ///
    /// The split is at native row 100, which is *inside* character row 12 (rows
    /// 96..103). A whole-frame render draws a character row from one snapshot
    /// and cannot produce this picture at all.
    #[test]
    fn a_mid_frame_video_ram_write_changes_only_the_rows_below_it() {
        const SPLIT_ROW: usize = 100;
        let mut sys = system_with_opaque_text();

        sys.board.map.region_data_mut(Region::VideoRam).fill(0x00);
        for s in 0..SPLIT_ROW as u64 {
            sys.board.begin_scanline(s);
        }
        sys.board.map.region_data_mut(Region::VideoRam).fill(0x40);
        for s in SPLIT_ROW as u64..TIMING.display_height as u64 {
            sys.board.begin_scanline(s);
        }

        assert_eq!(
            pixel(&sys, 100, 0),
            BLUE,
            "row 0 was drawn before the write"
        );
        assert_eq!(
            pixel(&sys, 100, SPLIT_ROW - 1),
            BLUE,
            "the last row above the write keeps the old cell, mid-character-row"
        );
        assert_eq!(
            pixel(&sys, 100, SPLIT_ROW),
            RED,
            "the first row below the write takes the new cell"
        );
        assert_eq!(
            pixel(&sys, 100, TIMING.display_height as usize - 1),
            RED,
            "the bottom row is below the write"
        );
    }

    /// The polygon layer is the other half, and it must NOT behave that way.
    ///
    /// It is a genuine hardware double buffer — the generator fills
    /// `polybitmap[bufsel]` while the display reads `polybitmap[bufsel ^ 1]` —
    /// so writing into the buffer being drawn into changes nothing on screen
    /// however far down the frame it happens. This is the assertion that stops
    /// a future change from "fixing" the polygon layer into a live read the way
    /// the overlay legitimately is.
    #[test]
    fn a_mid_frame_write_to_the_polygon_draw_buffer_changes_nothing() {
        let mut sys = IrobotSystem::new();
        sys.board.poly_palette[4] = BLUE;
        sys.board.poly_palette[7] = RED;
        // bufsel 0, so the DISPLAYED buffer is index 1 and the DRAW buffer is 0.
        sys.board.bufsel = 0;
        sys.board.polybitmap[1].fill(4);

        for s in 0..100u64 {
            sys.board.begin_scanline(s);
        }
        // Mid-frame, the generator scribbles all over the buffer it is drawing
        // into. The beam is reading the other one.
        sys.board.polybitmap[0].fill(7);
        for s in 100..TIMING.display_height as u64 {
            sys.board.begin_scanline(s);
        }

        for y in [0usize, 99, 100, TIMING.display_height as usize - 1] {
            assert_eq!(
                pixel(&sys, 100, y),
                BLUE,
                "row {y} shows the displayed buffer, not the one being drawn into"
            );
        }
    }

    /// The tests above drive `begin_scanline` by hand, which proves nothing
    /// about whether the frame loop ever calls it. This walks the real `tick`
    /// and `run_scanlines` paths.
    #[test]
    fn the_frame_loop_draws_rows_at_scanline_boundaries() {
        let mut sys = system_with_opaque_text();
        sys.board.map.region_data_mut(Region::VideoRam).fill(0x00);
        sys.board.framebuffer.fill(0);

        // The visible window starts at scanline 0, so the very first cycle of a
        // frame crosses a boundary and must draw row 0.
        for _ in 0..TIMING.cycles_per_scanline {
            tick(&mut sys.cpu, &mut sys.board);
        }
        assert_eq!(pixel(&sys, 100, 0), BLUE, "tick() draws row 0");
        assert_eq!(
            pixel(&sys, 100, 1),
            (0, 0, 0),
            "and only row 0: nothing has drawn row 1 yet"
        );

        // And the hoisted loop a whole frame actually runs through draws too.
        run_scanlines(&mut sys.cpu, &mut sys.board, TIMING.cycles_per_scanline);
        assert_eq!(pixel(&sys, 100, 1), BLUE, "run_scanlines() draws row 1");
    }

    /// A blanked line has no row to draw, and drawing one would run off the end
    /// of a framebuffer sized to the visible window.
    #[test]
    fn blanking_scanlines_have_no_row_to_draw() {
        let mut sys = system_with_opaque_text();
        sys.board.framebuffer.fill(0);
        for s in TIMING.display_height as u64..TIMING.total_scanlines {
            sys.board.begin_scanline(s);
        }
        assert!(
            sys.board.framebuffer.iter().all(|&c| c == 0),
            "the blanked lines drew nothing"
        );
    }

    #[test]
    fn fixed_ram_and_rom_decode() {
        let mut sys = IrobotSystem::new();
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x0042, 0xAB);
        assert_eq!(Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x0042), 0xAB);

        sys.board.map.region_data_mut(Region::Rom)[0] = 0x5A; // 0x6000
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x6000, 0x11); // ROM write ignored
        assert_eq!(Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x6000), 0x5A);
    }

    #[test]
    fn ram_bank_switching() {
        let mut sys = IrobotSystem::new();
        // Bank 0 then bank 1 see independent backing at 0x0800.
        sys.board.out0_w(0x00); // ram bank 0
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x0800, 0x10);
        sys.board.out0_w(0x20); // ram bank 1 (bits 6-5 = 01)
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x0800, 0x11);
        sys.board.out0_w(0x00);
        assert_eq!(Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x0800), 0x10);
        sys.board.out0_w(0x20);
        assert_eq!(Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x0800), 0x11);
    }

    #[test]
    fn rom_bank_switching() {
        let mut sys = IrobotSystem::new();
        // Write distinct markers into two banks' backing, then select each.
        sys.board.map.region_data_mut(Region::BankedRom)[0] = 0xA0; // bank 0
        sys.board.map.region_data_mut(Region::BankedRom)[0x2000] = 0xA1; // bank 1
        sys.board.rom_banksel_w(0x00); // bank 0
        assert_eq!(Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x4000), 0xA0);
        sys.board.rom_banksel_w(0x02); // bank 1 (bits 3-1 = 001)
        assert_eq!(Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x4000), 0xA1);
    }

    #[test]
    fn mathbox_window_routes_scratch_ram_through_bus() {
        let mut sys = IrobotSystem::new();
        // out0 bits 4-3 = 11 selects the mathbox scratch RAM page (outx = 3),
        // with RAM bank 0 (bits 6-5 = 00) and mathbox page 0 (bits 2-1 = 00).
        sys.board.out0_w(0x18);
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x2000, 0x12);
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x2001, 0x34);
        assert_eq!(Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x2000), 0x12);
        assert_eq!(Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x2001), 0x34);
    }

    #[test]
    fn dsw_read_paths() {
        let mut sys = IrobotSystem::new();
        sys.board.dsw1 = 0x5A;
        sys.board.dsw2 = 0xC3;
        assert_eq!(Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x10c0), 0x5A);
        // DSW2 via POKEY 0 ALLPOT: offset 0x20 → pokey 0, reg 8.
        assert_eq!(Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x1420), 0xC3);
    }

    #[test]
    fn status_vblank_and_mathbox_done() {
        let mut sys = IrobotSystem::new();
        sys.board.clock = 0; // line 0: no vblank
        assert_eq!(sys.board.status_r() & 0x80, 0);
        assert_eq!(sys.board.status_r() & 0x20, 0x20); // mathbox reported done
        sys.board.clock = VBLANK_LINE * TIMING.cycles_per_scanline; // line 224
        assert_eq!(sys.board.status_r() & 0x80, 0x80);
    }

    #[test]
    fn irq_asserts_on_32v_rising_edge_and_clears_on_write() {
        let mut sys = IrobotSystem::new();
        // Advance to line 32 (32V rising edge).
        sys.board.clock = 32 * TIMING.cycles_per_scanline;
        sys.step_cycle();
        assert!(
            sys.board.irq_pending,
            "IRQ should assert at the 32V rising edge"
        );
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x1100, 0); // clear IRQ
        assert!(!sys.board.irq_pending);
    }

    #[test]
    fn mathbox_start_raises_firq_cleared_by_write() {
        let mut sys = IrobotSystem::new();
        sys.board.statwr_w(0x00);
        sys.board.statwr_w(0x10); // rising edge on bit 4
        assert!(sys.board.firq_pending);
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x1a00, 0); // clear FIRQ
        assert!(!sys.board.firq_pending);
    }

    #[test]
    fn nvram_round_trip_through_bus() {
        let mut sys = IrobotSystem::new();
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x1205, 0x09);
        assert_eq!(
            Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x1205) & 0x0f,
            0x09
        );
        // save/load NVRAM image.
        let img = sys.save_nvram().unwrap().to_vec();
        let mut sys2 = IrobotSystem::new();
        sys2.load_nvram(&img);
        assert_eq!(
            Bus::read(&mut sys2.board, BusMaster::Cpu(0), 0x1205) & 0x0f,
            0x09
        );
    }

    #[test]
    fn inputs_are_active_low() {
        let mut sys = IrobotSystem::new();
        assert_eq!(sys.board.in0, 0xFF);
        sys.handle_input(InputEvent::Button {
            id: InputId(INPUT_COIN1),
            pressed: true,
        });
        assert_eq!(
            sys.board.in0 & 0x40,
            0,
            "coin1 clears IN0 bit 6 while pressed"
        );
        sys.handle_input(InputEvent::Button {
            id: InputId(INPUT_COIN1),
            pressed: false,
        });
        assert_eq!(sys.board.in0 & 0x40, 0x40);
    }

    #[test]
    fn analog_stick_converts_through_adc() {
        let mut sys = IrobotSystem::new();
        // The X channel (AN1) is PORT_REVERSE'd: +X deflection (raw STICK_X_MAX)
        // is reflected around the 0x80 center before the game reads it.
        sys.handle_input(InputEvent::Absolute {
            id: InputId(INPUT_STICK_X),
            value: 1.0,
        });
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x1b01, 0); // start, channel 1
        assert_eq!(
            Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x1300) as i32,
            2 * STICK_CENTER - STICK_X_MAX
        );
        // Y (AN0) is not reversed: full -Y deflection reads the Y min directly.
        sys.handle_input(InputEvent::Absolute {
            id: InputId(INPUT_STICK_Y),
            value: -1.0,
        });
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x1b00, 0); // start, channel 0
        assert_eq!(
            Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x1300) as i32,
            STICK_Y_MIN
        );
    }

    #[test]
    fn digital_stick_self_centers() {
        let mut sys = IrobotSystem::new();
        let read_ch = |sys: &mut IrobotSystem, ch: u16| {
            Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x1b00 | ch, 0);
            Bus::read(&mut sys.board, BusMaster::Cpu(0), 0x1300) as i32
        };
        // At rest both axes read center (X reversed around 0x80 stays 0x80).
        assert_eq!(read_ch(&mut sys, 0), STICK_CENTER); // Y
        assert_eq!(read_ch(&mut sys, 1), STICK_CENTER); // X
        // Hold left: X deflects; releasing returns it to center.
        sys.handle_input(InputEvent::Button {
            id: InputId(INPUT_STICK_LEFT),
            pressed: true,
        });
        assert_ne!(read_ch(&mut sys, 1), STICK_CENTER, "held key deflects X");
        sys.handle_input(InputEvent::Button {
            id: InputId(INPUT_STICK_LEFT),
            pressed: false,
        });
        assert_eq!(read_ch(&mut sys, 1), STICK_CENTER, "release recenters X");
    }

    #[test]
    fn pokey_audio_pipeline_produces_samples() {
        let mut sys = IrobotSystem::new();
        MachineCore::reset(&mut sys);
        // A POKEY register write must route without panicking (AUDC1 on POKEY 2).
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x1410 | 0x01, 0xAF);
        sys.run_frame();
        assert_eq!(sys.audio_sample_rate(), sample_rate());
        assert!(
            !sys.board.audio_buffer.is_empty(),
            "a frame should mix POKEY output"
        );
        let mut buf = vec![0i16; 4096];
        let n = sys.fill_audio(&mut buf);
        assert!(n > 0);
        assert!(
            sys.board.audio_buffer.is_empty(),
            "fill_audio drains the buffer"
        );
    }

    /// Settled node drop with channel 1 of each listed chip volume-only at 15.
    fn node_drop(chips: &[usize]) -> f32 {
        let mut sys = IrobotSystem::new();
        for &n in chips {
            let p = sys.board.quad.chip_mut(n);
            p.write(0x0F, 0x03); // SKCTL: out of reset
            p.write(0x01, 0x1F); // AUDC1: volume only, 15
        }
        for _ in 0..20_000 {
            sys.board.quad.tick();
        }
        *sys.board.quad.drain_audio().last().unwrap()
    }

    /// The four chips share one node on 220 ohm, so a second chip at 15 adds
    /// less than the first did: 1.83 times one chip's drop. Four separate
    /// loads, or the linear mix, give exactly 2.
    #[test]
    fn the_quad_pokey_shares_one_220_ohm_node() {
        let ratio = node_drop(&[0, 2]) / node_drop(&[0]);
        assert!((1.80..1.86).contains(&ratio), "two chips / one = {ratio}");
    }

    #[test]
    fn save_state_round_trip() {
        let mut sys = IrobotSystem::new();
        sys.board.out0_w(0x20);
        sys.board.rom_banksel_w(0x02);
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x0042, 0x7E);
        // Mathbox scratch RAM (via the paged window) is part of the snapshot.
        sys.board.out0_w(0x18); // outx = 3 (scratch RAM)
        Bus::write(&mut sys.board, BusMaster::Cpu(0), 0x2002, 0x5C);
        sys.board.out0_w(0x20); // restore RAM bank 1 selection
        sys.board.clock = 1234;
        let blob = SaveState::save_state(&sys).unwrap();

        let mut sys2 = IrobotSystem::new();
        SaveState::load_state(&mut sys2, &blob).unwrap();
        assert_eq!(sys2.board.out0, 0x20);
        assert_eq!(sys2.board.rombanksel, 0x02);
        assert_eq!(sys2.board.clock, 1234);
        sys2.board.out0_w(0x18); // outx = 3 to read scratch RAM back
        assert_eq!(Bus::read(&mut sys2.board, BusMaster::Cpu(0), 0x2002), 0x5C);
        sys2.board.out0_w(0x20);
        assert_eq!(Bus::read(&mut sys2.board, BusMaster::Cpu(0), 0x0042), 0x7E);
    }

    #[test]
    fn text_palette_decodes_intensity_scaled_rgb() {
        let mut sys = IrobotSystem::new();
        sys.board.proms = vec![0u8; 0x3420];
        // entry 0: full R (bits 7-6=11), intensity 3 (bits 1-0=11) → 28*3*3 = 252
        sys.board.proms[0] = 0b1100_0011;
        sys.board.build_text_palette();
        // index 0 bit-swaps to 0; R channel should be 252.
        assert_eq!(sys.board.text_palette[0].0, 252);
        assert_eq!(sys.board.text_palette[0].1, 0);
    }

    #[test]
    fn boots_many_frames_without_panic() {
        // Build a minimal in-memory ROM set: a tiny program that just loops,
        // placed at the 6809 reset vector. Exercises tick()/run_frame() and the
        // full bus without needing the real ROM files.
        let mut main = vec![0u8; 0x1c000];
        // Program at 0x6000 (region offset 0x6000): SYNC-free busy loop `BRA *`.
        main[0x6000] = 0x20; // BRA
        main[0x6001] = 0xFE; // -2 → branch to self
        // Reset vector 0xFFFE/0xFFFF → 0x6000 (region offset 0xFFFE/0xFFFF).
        main[0xfffe] = 0x60;
        main[0xffff] = 0x00;

        let mut sys = IrobotSystem::new();
        // Load directly (skip CRC) so the synthetic ROM is accepted.
        sys.board
            .map
            .load_region(Region::Rom, &main[0x6000..0x10000]);
        sys.board
            .map
            .load_region(Region::BankedRom, &main[0x10000..0x1c000]);
        MachineCore::reset(&mut sys);

        for _ in 0..120 {
            sys.run_frame();
        }
        // The CPU should be parked in the `BRA *` loop at 0x6000. Assert that
        // it is *in* the loop rather than at one exact PC: the frame boundary
        // can land mid-instruction, where the PC has advanced past the opcode
        // and offset bytes (0x6002) and has not yet been rewritten by the
        // branch. Pinning 0x6000 pinned the cycle phase, not the behaviour.
        assert!(
            (0x6000..=0x6002).contains(&sys.cpu.pc),
            "CPU left the busy loop: pc = {:#06X}",
            sys.cpu.pc
        );

        // Rendering into a correctly-sized buffer must not panic.
        let (w, h) = sys.display_size();
        let mut buf = vec![0u8; (w * h * 3) as usize];
        scan_frame(&mut sys);
        sys.render_frame(&mut buf);
    }
}
