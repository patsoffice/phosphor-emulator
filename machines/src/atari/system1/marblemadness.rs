//! Atari Marble Madness (1984) — the project's first 16-bit multi-CPU board.
//!
//! Marble Madness runs on **Atari System 1**. All of the shared hardware — the
//! MC68010, the M6502 sound board, the Slapstic, the EEPROM, and the tilemap +
//! motion-object video pipeline — lives in [`AtariSystem1Board`]; this module is
//! the thin game wrapper (repo board-wrapper pattern, like `JoustSystem` on
//! `WilliamsBoard`). It adds only Marble's cartridge ROM manifest, its slapstic
//! chip (137412-103), and its 45°-mounted **trackball** input at `0xF20000`.
//!
//! The machine itself is the System 1 wrapper every cartridge shares
//! (`atari::system1::machine`); this module supplies the cartridge: its ROMs and
//! [`MarbleTrackballs`], the ports that intercept the trackball (and the unused
//! joystick/ADC window) ahead of the board. Skyhook uses the same ports.

use phosphor_core::core::input::{DrainPolicy, RelativeCounter};
use phosphor_core::core::machine::{
    AnalogAxisKind, DefaultBinding, Direction, InputControl, InputEvent, InputId, InputKind,
    MouseControl,
};
use phosphor_core::core::{BusMaster, select_byte};

use crate::atari::system1::board::AtariSystem1Board;
use crate::atari::system1::machine::{
    INPUT_COIN, INPUT_SERVICE, INPUT_START1, INPUT_START2, System1, System1Cartridge, System1Ports,
    impl_system1_delegation,
};
use crate::disasm_registry::{DisasmCpu, DisasmRegion};
use crate::rom_loader::{RomEntry, RomLoadError, RomRegion, RomSet};

// ---------------------------------------------------------------------------
// ROM manifest ("marble" parent set, TTL Rev 2 motherboard BIOS)
// ---------------------------------------------------------------------------

/// All 68010 program chips, concatenated back-to-back in load order, then
/// de-interleaved into the big-endian `maincpu` image by [`load_maincpu_image`].
///
/// Order: BIOS even/odd, then the four cartridge banks (even/odd each), then the
/// two slapstic chips (even/odd). Each chip is 0x4000 bytes; even chip = high
/// byte of the 68k word, odd chip = low byte (standard 16-bit ROM interleave).
pub static MARBLE_PROGRAM_ROM: RomRegion = RomRegion {
    size: 0x30000,
    entries: &[
        // Motherboard BIOS (TTL Rev 2) — holds the reset vectors at 0x000000.
        RomEntry {
            name: "136032.205.l13",
            size: 0x4000,
            offset: 0x00000,
            crc32: &[0x88d0be26],
        },
        RomEntry {
            name: "136032.206.l12",
            size: 0x4000,
            offset: 0x04000,
            crc32: &[0x3c79ef05],
        },
        // Cartridge program banks (even/odd pairs).
        RomEntry {
            name: "136033.623",
            size: 0x4000,
            offset: 0x08000,
            crc32: &[0x284ed2e9],
        },
        RomEntry {
            name: "136033.624",
            size: 0x4000,
            offset: 0x0C000,
            crc32: &[0xd541b021],
        },
        RomEntry {
            name: "136033.625",
            size: 0x4000,
            offset: 0x10000,
            crc32: &[0x563755c7],
        },
        RomEntry {
            name: "136033.626",
            size: 0x4000,
            offset: 0x14000,
            crc32: &[0x860feeb3],
        },
        RomEntry {
            name: "136033.627",
            size: 0x4000,
            offset: 0x18000,
            crc32: &[0xd1dbd439],
        },
        RomEntry {
            name: "136033.628",
            size: 0x4000,
            offset: 0x1C000,
            crc32: &[0x957d6801],
        },
        RomEntry {
            name: "136033.229",
            size: 0x4000,
            offset: 0x20000,
            crc32: &[0xc81d5c14],
        },
        RomEntry {
            name: "136033.630",
            size: 0x4000,
            offset: 0x24000,
            crc32: &[0x687a09f7],
        },
        // Slapstic-banked ROM (even/odd).
        RomEntry {
            name: "136033.107",
            size: 0x4000,
            offset: 0x28000,
            crc32: &[0xf3b8745b],
        },
        RomEntry {
            name: "136033.108",
            size: 0x4000,
            offset: 0x2C000,
            crc32: &[0xe51eecaa],
        },
    ],
};

/// Optional homebrew program extension (sockets 17D/17E/18D/18E): two
/// even/odd 32 KB pairs, de-interleaved into the image at 0x30000 and
/// 0x40000 by [`load_maincpu_image`], inside the already-mapped program
/// window. No reference dump exists, so the entries carry no checksums and
/// match by name; sizes are still enforced. Absent files read back as 0xFF
/// (see [`load_ext_chips`]), so a stock "marble" set boots unchanged.
///
/// 32 KB parts, which is OP3 at 256: pin 27 is /PGM-or-NC on a 16 KB part
/// and A14 on a 32 KB one, so the jumper that straps MA15 there either
/// splits one 64 KB window between the two pairs or feeds a part address
/// line and lets one pair span a window on its own. Four 32 KB parts are
/// 128 KB, 0x030000-0x04FFFF. A real Atari System 1 motherboard decodes
/// ROM3 at 0x030000-0x03FFFF only and 0x040000 aliases ROM0, so this
/// layout exists because the program ROM is modeled as one flat
/// 0x000000-0x07FFFF region here; it is a homebrew window and no Atari
/// set uses it.
pub static MARBLE_EXT_PROGRAM_ROM: RomRegion = RomRegion {
    size: 0x20000,
    entries: &[
        // Extension bank 0 (socket 17D even / 17E odd) → image 0x30000.
        RomEntry {
            name: "136033.631",
            size: 0x8000,
            offset: 0x00000,
            crc32: &[],
        },
        RomEntry {
            name: "136033.632",
            size: 0x8000,
            offset: 0x08000,
            crc32: &[],
        },
        // Extension bank 1 (socket 18D even / 18E odd) → image 0x40000.
        RomEntry {
            name: "136033.633",
            size: 0x8000,
            offset: 0x10000,
            crc32: &[],
        },
        RomEntry {
            name: "136033.634",
            size: 0x8000,
            offset: 0x18000,
            crc32: &[],
        },
    ],
};

/// Alphanumerics character ROM (the shared motherboard font, 136032.104.f5):
/// 512 tiles, 8×8, 2bpp.
pub static MARBLE_ALPHA_ROM: RomRegion = RomRegion {
    size: 0x2000,
    entries: &[RomEntry {
        name: "136032.104.f5",
        size: 0x2000,
        offset: 0x0000,
        crc32: &[0x7a29dc07],
    }],
};

/// Playfield / motion-object tile ROM ("tiles" region, 0x100000). Two 0x80000
/// banks; bank 1 holds five bitplanes, bank 2 three. The region is
/// `ROMREGION_INVERT | ROMREGION_ERASEFF`: erase to 0xFF, place the chips, then
/// invert the whole buffer (gaps 0xFF→0x00 = erase, data → inverted), see
/// [`MarbleSystem::load_rom_set`]. Bank 2's absent plane 3 thus reads 0, keeping
/// sprite pens in 0-7 rather than forcing pen bit 3.
pub static MARBLE_TILE_ROM: RomRegion = RomRegion {
    size: 0x100000,
    entries: &[
        // Bank 1: planes 0-4, each plane two 0x4000 ROMs, planes 0x10000 apart.
        RomEntry {
            name: "136033.137",
            size: 0x4000,
            offset: 0x00000,
            crc32: &[0x7a45f5c1],
        },
        RomEntry {
            name: "136033.138",
            size: 0x4000,
            offset: 0x04000,
            crc32: &[0x7e954a88],
        },
        RomEntry {
            name: "136033.139",
            size: 0x4000,
            offset: 0x10000,
            crc32: &[0x1eb1bb5f],
        },
        RomEntry {
            name: "136033.140",
            size: 0x4000,
            offset: 0x14000,
            crc32: &[0x8a82467b],
        },
        RomEntry {
            name: "136033.141",
            size: 0x4000,
            offset: 0x20000,
            crc32: &[0x52448965],
        },
        RomEntry {
            name: "136033.142",
            size: 0x4000,
            offset: 0x24000,
            crc32: &[0xb4a70e4f],
        },
        RomEntry {
            name: "136033.143",
            size: 0x4000,
            offset: 0x30000,
            crc32: &[0x7156e449],
        },
        RomEntry {
            name: "136033.144",
            size: 0x4000,
            offset: 0x34000,
            crc32: &[0x4c3e4c79],
        },
        RomEntry {
            name: "136033.145",
            size: 0x4000,
            offset: 0x40000,
            crc32: &[0x9062be7f],
        },
        RomEntry {
            name: "136033.146",
            size: 0x4000,
            offset: 0x44000,
            crc32: &[0x14566dca],
        },
        // Bank 2: planes 0-2, data 0x4000 into each plane slot (tiles 2048+).
        RomEntry {
            name: "136033.149",
            size: 0x4000,
            offset: 0x84000,
            crc32: &[0xb6658f06],
        },
        RomEntry {
            name: "136033.151",
            size: 0x4000,
            offset: 0x94000,
            crc32: &[0x84ee1c80],
        },
        RomEntry {
            name: "136033.153",
            size: 0x4000,
            offset: 0xa4000,
            crc32: &[0xdaa02926],
        },
    ],
};

/// Graphics-mapping PROMs ("proms" region, 0x400). `prom1` (136033.118) at 0x000
/// and `prom2` (136033.119) at 0x200 drive the per-tile bank / bpp / colour /
/// offset lookup. Entries 0-255 are the playfield, 256-511 the motion objects.
pub static MARBLE_PROM: RomRegion = RomRegion {
    size: 0x400,
    entries: &[
        RomEntry {
            name: "136033.118",
            size: 0x200,
            offset: 0x000,
            crc32: &[0x2101b0ed],
        },
        RomEntry {
            name: "136033.119",
            size: 0x200,
            offset: 0x200,
            crc32: &[0x19f6e767],
        },
    ],
};

/// M6502 sound program. 64 KB region with ROM at 0x8000-0xFFFF.
pub static MARBLE_SOUND_ROM: RomRegion = RomRegion {
    size: 0x10000,
    entries: &[
        RomEntry {
            name: "136033.421",
            size: 0x4000,
            offset: 0x8000,
            crc32: &[0x78153dc3],
        },
        RomEntry {
            name: "136033.422",
            size: 0x4000,
            offset: 0xC000,
            crc32: &[0x2e66300e],
        },
    ],
};

/// Build the 0x88000-byte `maincpu` image from the concatenated chips: the
/// 68010 program at 000000-07FFFF (with the optional extension banks at
/// 0x30000 and 0x40000 reading as 0xFF when their sockets are empty) and the
/// slapstic ROM at 080000-087FFF, with each even/odd chip pair
/// de-interleaved into big-endian words.
fn load_maincpu_image(rom_set: &RomSet) -> Result<Vec<u8>, RomLoadError> {
    let mut chips = MARBLE_PROGRAM_ROM.load(rom_set)?;
    chips.extend_from_slice(&load_ext_chips(rom_set)?);
    Ok(assemble_maincpu_image(&chips))
}

/// Load the optional extension chips, tolerating absence per chip: a missing
/// file reads back as 0xFF, what an unpopulated socket sees. Present files
/// still go through the size check; with no checksums on homebrew chips
/// there is nothing else to verify.
fn load_ext_chips(rom_set: &RomSet) -> Result<Vec<u8>, RomLoadError> {
    let mut chips = Vec::with_capacity(MARBLE_EXT_PROGRAM_ROM.size);
    for entry in MARBLE_EXT_PROGRAM_ROM.entries {
        match rom_set.require_sized(entry.name, entry.size) {
            Ok(data) => chips.extend_from_slice(data),
            Err(RomLoadError::MissingFile(_)) => {
                chips.resize(chips.len() + entry.size, 0xFF);
            }
            Err(other) => return Err(other),
        }
    }
    Ok(chips)
}

/// De-interleave concatenated even/odd chip pairs into the big-endian image:
/// even chip = high byte, odd chip = low byte (standard 16-bit ROM
/// interleave). Takes the base chips with the extension chips appended.
fn assemble_maincpu_image(chips: &[u8]) -> Vec<u8> {
    let mut image = vec![0u8; 0x88000];
    // (dst_base, even_chip_offset, odd_chip_offset, bytes_per_chip). The
    // size is per pair because Atari's own sockets hold 16 KB parts and the
    // homebrew extension holds 32 KB ones, so the two spans differ.
    const PAIRS: [(usize, usize, usize, usize); 8] = [
        (0x00000, 0x00000, 0x04000, 0x4000), // BIOS
        (0x10000, 0x08000, 0x0C000, 0x4000), // cartridge bank 0
        (0x18000, 0x10000, 0x14000, 0x4000), // cartridge bank 1
        (0x20000, 0x18000, 0x1C000, 0x4000), // cartridge bank 2
        (0x28000, 0x20000, 0x24000, 0x4000), // cartridge bank 3
        (0x80000, 0x28000, 0x2C000, 0x4000), // slapstic
        (0x30000, 0x30000, 0x38000, 0x8000), // extension bank 0 (optional)
        (0x40000, 0x40000, 0x48000, 0x8000), // extension bank 1 (optional)
    ];
    for (dst, even, odd, len) in PAIRS {
        for i in 0..len {
            image[dst + 2 * i] = chips[even + i]; // even address = high byte
            image[dst + 2 * i + 1] = chips[odd + i]; // odd address = low byte
        }
    }
    image
}

// ---------------------------------------------------------------------------
// Input IDs
// ---------------------------------------------------------------------------

// Start 1 and 2, service and coin are the motherboard's, shared by every
// System 1 cartridge: see `atari::system1::machine`.

/// P1 trackball direction keys (the keyboard way to roll the ball).
pub const INPUT_P1_TRACK_LEFT: u8 = 4;
pub const INPUT_P1_TRACK_RIGHT: u8 = 5;
pub const INPUT_P1_TRACK_UP: u8 = 6;
pub const INPUT_P1_TRACK_DOWN: u8 = 7;
/// P2 trackball direction keys. Numbered past the analog axes (10-13), which
/// share the `InputId` namespace.
pub const INPUT_P2_TRACK_LEFT: u8 = 14;
pub const INPUT_P2_TRACK_RIGHT: u8 = 15;
pub const INPUT_P2_TRACK_UP: u8 = 16;
pub const INPUT_P2_TRACK_DOWN: u8 = 17;

/// Counter step per frame for a held trackball direction key — a gentle roll
/// in the range of a normal mouse motion (the marble accelerates from sustained
/// input, so a small constant is plenty).
pub(crate) const TRACK_KEY_STEP: i32 = 6;
/// Max counter change applied per frame, so a fast flick can't alias the 8-bit
/// counter (the game reads the delta as a signed byte, valid to ±127).
const TRACK_MAX_STEP: i32 = 100;

/// Typed control ids for the analog trackball axes — a separate `InputId`
/// namespace from the digital buttons above.
pub(crate) const CTRL_P1_TRACK_X: InputId = InputId(10);
pub(crate) const CTRL_P1_TRACK_Y: InputId = InputId(11);
pub(crate) const CTRL_P2_TRACK_X: InputId = InputId(12);
pub(crate) const CTRL_P2_TRACK_Y: InputId = InputId(13);

pub(crate) const MARBLE_CONTROLS: &[InputControl] = &[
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
    // P2 trackball roll: WASD, and the direction pad and left stick of the
    // second player's pad.
    InputControl {
        id: InputId(INPUT_P2_TRACK_LEFT as u16),
        stable_name: "p2_track_left",
        label: "P2 Roll Left",
        kind: InputKind::DigitalDirection {
            direction: Direction::Left,
        },
        player: Some(2),
        default_bindings: crate::input_defaults::P2_LEFT,
    },
    InputControl {
        id: InputId(INPUT_P2_TRACK_RIGHT as u16),
        stable_name: "p2_track_right",
        label: "P2 Roll Right",
        kind: InputKind::DigitalDirection {
            direction: Direction::Right,
        },
        player: Some(2),
        default_bindings: crate::input_defaults::P2_RIGHT,
    },
    InputControl {
        id: InputId(INPUT_P2_TRACK_UP as u16),
        stable_name: "p2_track_up",
        label: "P2 Roll Up",
        kind: InputKind::DigitalDirection {
            direction: Direction::Up,
        },
        player: Some(2),
        default_bindings: crate::input_defaults::P2_UP,
    },
    InputControl {
        id: InputId(INPUT_P2_TRACK_DOWN as u16),
        stable_name: "p2_track_down",
        label: "P2 Roll Down",
        kind: InputKind::DigitalDirection {
            direction: Direction::Down,
        },
        player: Some(2),
        default_bindings: crate::input_defaults::P2_DOWN,
    },
    // Trackballs: P1 drives the first mouse, P2 the second. P2 stays unbound
    // while only one mouse is present, since no event ever carries its slot.
    // (Before per-mouse slots, P2 deliberately had no mouse default so one
    // mouse would not drive both players.)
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
        default_bindings: &[DefaultBinding::Mouse(MouseControl::AxisX)],
    },
    InputControl {
        id: CTRL_P2_TRACK_Y,
        stable_name: "p2_trackball_y",
        label: "P2 Trackball Y",
        kind: InputKind::AnalogAxis {
            axis: AnalogAxisKind::Y,
        },
        player: Some(2),
        default_bindings: &[DefaultBinding::Mouse(MouseControl::AxisY)],
    },
];

// ---------------------------------------------------------------------------
// The cartridge: Marble's ROMs on slapstic 103, and the trackball ports
// ---------------------------------------------------------------------------

/// The Marble Madness cartridge.
pub struct Marble;

impl System1Cartridge for Marble {
    type Ports = MarbleTrackballs;
    const MACHINE_ID: &'static str = "marblemadness";
    const CONTROLS: &'static [InputControl] = MARBLE_CONTROLS;

    /// Slapstic 137412-103, no speech, no scanline-interrupt circuit.
    fn new_board() -> AtariSystem1Board {
        AtariSystem1Board::new(103, false)
    }

    fn load_rom_set(board: &mut AtariSystem1Board, rom_set: &RomSet) -> Result<(), RomLoadError> {
        let image = load_maincpu_image(rom_set)?;
        board.load_program(&image);

        // Alpha (text/HUD) font tiles.
        let alpha = MARBLE_ALPHA_ROM.load(rom_set)?;
        board.load_alpha(&alpha);

        // Playfield + motion-object tile banks and PROM remap. The tiles region
        // is ROMREGION_INVERT | ROMREGION_ERASEFF: erase to 0xFF, place the
        // chips, then invert the whole buffer, so gaps become 0x00 and chip
        // data is inverted. (Gaps matter: bank 2 has no plane-3 chip, and a
        // 0x00 plane 3 keeps its sprite pens in 0-7; an 0xFF gap would force
        // pen bit 3 and render the marble black.)
        let mut tiles = MARBLE_TILE_ROM.load_erased(rom_set, 0xFF)?;
        for b in tiles.iter_mut() {
            *b = !*b;
        }
        let prom = MARBLE_PROM.load(rom_set)?;
        board.load_gfx(&prom, &tiles);

        // M6502 sound program.
        let sound_image = MARBLE_SOUND_ROM.load(rom_set)?;
        board.load_sound(&sound_image);
        Ok(())
    }
}

/// Marble's 45°-mounted trackball ports at F20000, and the unused
/// joystick/ADC window at F40000. Skyhook runs on the same cartridge
/// hardware and uses these ports as they are.
#[derive(phosphor_macros::Saveable)]
#[save_version(1)]
#[save_tlv]
pub struct MarbleTrackballs {
    /// Trackball counters [p1x, p1y, p2x, p2y]: free-running 8-bit counters,
    /// the trackball motion the game samples at 0xF20000. Motion is
    /// rate-limited but never discarded, so a fast flick keeps rolling after
    /// the input stops: the ball has momentum, which is what distinguishes
    /// ClampCarry from the ClampDrop spinners. The X axes negate at apply
    /// time to match the cabinet's PORT_REVERSE wiring.
    #[save(id = 1)]
    pub(crate) trackball: [RelativeCounter; 4],
    /// Per-player 45°-rotated counter pair, latched on the even (X) read so
    /// the paired odd (Y) read sees the same snapshot (see
    /// [`Self::trackball_read`]).
    #[save(id = 2)]
    pub(crate) trackball_cur: [[u8; 2]; 2],
}

impl MarbleTrackballs {
    /// Read one of the four rotated trackball counters. The trackballs are
    /// mounted at 45°, so the X port yields `x + y` and the paired Y port
    /// `x - y`. The even (X) read latches both from the live counters so the
    /// odd (Y) read sees the same snapshot.
    pub(crate) fn trackball_read(&mut self, addr: u32) -> u16 {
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

impl System1Ports for MarbleTrackballs {
    fn new() -> Self {
        Self {
            trackball: std::array::from_fn(|axis| {
                RelativeCounter::new(
                    0xFF,
                    TRACK_KEY_STEP,
                    axis % 2 == 0,
                    DrainPolicy::ClampCarry {
                        max_step: TRACK_MAX_STEP,
                    },
                )
            }),
            trackball_cur: [[0; 2]; 2],
        }
    }

    /// Fold this frame's trackball input into the counters the game samples:
    /// held direction keys add a fixed step, then each axis drains a
    /// capped amount of its accumulator (mouse plus keys) into the 8-bit
    /// counter. At the frame's start rather than in `run_frame`, so the
    /// debugger's tick path folds it too.
    fn begin_frame(&mut self) {
        for counter in self.trackball.iter_mut() {
            counter.update();
        }
    }

    fn read(&mut self, board: &mut AtariSystem1Board, master: BusMaster, addr: u32) -> Option<u16> {
        match addr {
            0xF2_0000..=0xF2_0007 => {
                let v = self.trackball_read(addr);
                board.note_read(master, addr, v);
                Some(v)
            }
            // The joystick/ADC window is unused; the port reads 0x00FF.
            0xF4_0000..=0xF4_001F => {
                board.note_read(master, addr, 0x00FF);
                Some(0x00FF)
            }
            _ => None,
        }
    }

    fn read_byte(
        &mut self,
        board: &mut AtariSystem1Board,
        master: BusMaster,
        addr: u32,
    ) -> Option<u8> {
        match addr {
            // The trackball counters are a word-wide port: the bus carries the
            // whole word and the strobe picks a half.
            0xF2_0000..=0xF2_0007 => {
                let v = self.trackball_read(addr & !1);
                board.note_read(master, addr, v);
                Some(select_byte(v, addr))
            }
            // No ADC; the window reads as an open lower half.
            0xF4_0000..=0xF4_001F => {
                board.note_read(master, addr, 0x00FF);
                Some(0xFF)
            }
            _ => None,
        }
    }

    fn handle_input(&mut self, event: InputEvent) {
        match event {
            InputEvent::Button { id, pressed } => match id.0 as u8 {
                // Keyboard trackball roll for both players: held direction
                // keys.
                INPUT_P1_TRACK_LEFT => self.trackball[0].set_held(false, pressed),
                INPUT_P1_TRACK_RIGHT => self.trackball[0].set_held(true, pressed),
                INPUT_P1_TRACK_UP => self.trackball[1].set_held(false, pressed),
                INPUT_P1_TRACK_DOWN => self.trackball[1].set_held(true, pressed),
                INPUT_P2_TRACK_LEFT => self.trackball[2].set_held(false, pressed),
                INPUT_P2_TRACK_RIGHT => self.trackball[2].set_held(true, pressed),
                INPUT_P2_TRACK_UP => self.trackball[3].set_held(false, pressed),
                INPUT_P2_TRACK_DOWN => self.trackball[3].set_held(true, pressed),
                _ => {}
            },
            InputEvent::Relative { id, delta } => {
                // Mouse motion → pending sub-counter movement, drained per
                // frame, in whole counts.
                let d = delta as i32;
                if id == CTRL_P1_TRACK_X {
                    self.trackball[0].add_delta(d as f32);
                } else if id == CTRL_P1_TRACK_Y {
                    self.trackball[1].add_delta(d as f32);
                } else if id == CTRL_P2_TRACK_X {
                    self.trackball[2].add_delta(d as f32);
                } else if id == CTRL_P2_TRACK_Y {
                    self.trackball[3].add_delta(d as f32);
                }
            }
            InputEvent::Absolute { .. } => {}
        }
    }

    fn release_all(&mut self) {
        for c in &mut self.trackball {
            c.release_all();
        }
    }
}

/// Atari Marble Madness (System 1): the shared board plus Marble's
/// trackballs.
pub type MarbleSystem = System1<Marble>;
impl_system1_delegation!(MarbleSystem);

// ---------------------------------------------------------------------------
// Registry + disassembly
// ---------------------------------------------------------------------------

crate::register_machine!(
    MarbleSystem,
    "marblemadness",
    &["marble"],
    MARBLE_CONTROLS,
    former_names = &["marble"]
);

// Disassemblable code regions for the standalone `disasm` tool.
// `main`  — the MC68010 program image (000000-07FFFF, de-interleaved).
// `sound` — the M6502 sound program (8000-FFFF).
inventory::submit! {
    DisasmRegion {
        machine: "marblemadness",
        region: "main",
        cpu: DisasmCpu::M68000,
        org: 0,
        size: 0x80000,
        load: |rs| load_maincpu_image(rs).map(|mut v| { v.truncate(0x80000); v }),
    }
}
inventory::submit! {
    DisasmRegion {
        machine: "marblemadness",
        region: "sound",
        cpu: DisasmCpu::M6502,
        org: 0x8000,
        size: 0x8000,
        load: |rs| MARBLE_SOUND_ROM.load(rs).map(|v| v[0x8000..0x10000].to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atari::system1::board::{
        self, DEBUG_SCRATCH_BASE, DEBUG_SCRATCH_END, DEBUG_SCRATCH_LEN, GfxBank, Region,
        VBLANK_SCANLINE, build_tile_gfx, irgb4444_to_rgb,
    };
    use phosphor_core::core::machine::{
        InputConfigurable, MachineCore, Nvram, Renderable, SaveState,
    };
    use phosphor_core::core::{Bus, BusSignals};
    use phosphor_core::cpu::m68000::M68kVariant;
    use phosphor_core::gfx::decode::GfxCache;

    const TIMING: phosphor_core::core::TimingConfig = board::TIMING;

    /// A supervisor data read, which is what the CPU drives when it touches the
    /// slapstic window for an operand. The chip decodes address lines only, so
    /// nothing in here reaches it; the tests below still name a real cycle
    /// rather than an arbitrary one, so they stay honest if that ever changes.
    const SNOOPED_READ: BusSignals = BusSignals {
        is_write: false,
        program: false,
        supervisor: true,
        byte: false,
        rmw: false,
    };

    /// Walk the beam over a whole frame's scanlines so every visible row is
    /// drawn. The picture only exists once the beam has passed over it, so a
    /// test that pokes video state has to scan before `render_frame` can show
    /// it anything.
    fn scan_frame(sys: &mut MarbleSystem) {
        for s in 0..TIMING.total_scanlines as u16 {
            sys.board.begin_scanline(s);
        }
    }

    /// The W4 tests on `board` drive `begin_scanline` by hand, which
    /// proves nothing about whether the frame loop ever calls it. This walks the
    /// real `tick` and `run_scanlines` paths, and lives here because the bus
    /// view they take is the game wrapper's.
    #[test]
    fn the_frame_loop_draws_rows_at_scanline_boundaries() {
        const GREEN: (u8, u8, u8) = (0, 254, 0);
        let mut sys = MarbleSystem::new();
        let mut cache = GfxCache::new(1, 8, 8);
        cache.set_pixel(0, 0, 0, 5);
        sys.board.playfield.banks.push(GfxBank { cache, bpp: 4 });
        sys.board.playfield.mo_lookup[0] = 1 << 8;
        let palette = sys.board.map.region_data_mut(Region::Palette);
        palette[0x105 * 2] = 0xF0;
        palette[0x105 * 2 + 1] = 0xF0;

        // Two sprites, on rows 0 and 1, so "row 0 and only row 0" is
        // distinguishable. Entry 0 sits at y 0 and links to entry 1 at y 1.
        let mob = sys.board.map.region_data_mut(Region::Mob);
        mob[0] = 0x1F; // entry 0 word[0] = 0x1F00 → y 0
        mob[1] = 0x00;
        mob[0xC0 * 2] = 0x00; // entry 0 word[3] = link 1
        mob[0xC0 * 2 + 1] = 0x01;
        mob[2] = 0x1E; // entry 1 word[0] = 0x1EE0 → y 1
        mob[3] = 0xE0;

        let px = |sys: &MarbleSystem, x: usize, y: usize| {
            let o = (y * TIMING.display_width as usize + x) * 3;
            (
                sys.board.framebuffer[o],
                sys.board.framebuffer[o + 1],
                sys.board.framebuffer[o + 2],
            )
        };

        sys.board.framebuffer.fill(0);
        // The visible window starts at scanline 0, so the very first cycle of a
        // frame crosses a boundary and must draw row 0.
        for _ in 0..TIMING.cycles_per_scanline {
            sys.step_cycle();
        }
        assert_eq!(px(&sys, 0, 0), GREEN, "tick() draws row 0");
        assert_eq!(
            px(&sys, 0, 1),
            (0, 0, 0),
            "and only row 0: nothing has drawn row 1 yet"
        );

        // And the hoisted loop a whole frame actually runs through draws too.
        {
            let (cpu, mut bus) = sys.split();
            board::run_scanlines(cpu, &mut bus, TIMING.cycles_per_scanline);
        }
        assert_eq!(px(&sys, 0, 1), GREEN, "run_scanlines() draws row 1");
    }

    #[test]
    fn map_decodes_documented_windows() {
        let sys = MarbleSystem::new();
        let map = &sys.board.map;
        assert_eq!(map.region_at(0x00_0000).unwrap().id, Region::Rom.into());
        // The slapstic window (080000-087FFF) is not a map region — it is decoded
        // in the bus and banked by the slapstic.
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
    fn cpu_is_a_68010() {
        let sys = MarbleSystem::new();
        assert_eq!(sys.cpu.variant, M68kVariant::M68010);
    }

    #[test]
    fn reset_loads_ssp_and_pc_from_bios_vectors() {
        let mut sys = MarbleSystem::new();
        // Reset vectors live in the BIOS at 0x000000: SSP = 0x00401000,
        // PC = 0x00000400.
        let rom = sys.board.map.region_data_mut(Region::Rom);
        rom[0..8].copy_from_slice(&[0x00, 0x40, 0x10, 0x00, 0x00, 0x00, 0x04, 0x00]);
        sys.reset();
        let st = sys.get_cpu_state();
        assert_eq!(st.a[7], 0x0040_1000);
        assert_eq!(st.pc, 0x0000_0400);
    }

    #[test]
    fn ram_word_access_round_trips() {
        let mut sys = MarbleSystem::new();
        sys.bus_write(BusMaster::Cpu(0), 0x40_0000, 0xBEEF);
        assert_eq!(sys.bus_read(BusMaster::Cpu(0), 0x40_0000), 0xBEEF);
    }

    #[test]
    fn palette_and_video_ram_round_trip() {
        let mut sys = MarbleSystem::new();
        sys.bus_write(BusMaster::Cpu(0), 0xB0_0000, 0x0ABC);
        assert_eq!(sys.bus_read(BusMaster::Cpu(0), 0xB0_0000), 0x0ABC);
        sys.bus_write(BusMaster::Cpu(0), 0xA0_3000, 0x1234);
        assert_eq!(sys.bus_read(BusMaster::Cpu(0), 0xA0_3000), 0x1234);
    }

    /// The scratch block answers like RAM at both ends and at every width the
    /// bus offers. A stack is pushed with word writes and read back with byte
    /// reads often enough that "it round-trips a word" is not the whole claim.
    #[test]
    fn debug_scratch_ram_round_trips_at_every_width() {
        let mut sys = MarbleSystem::new();
        let top = DEBUG_SCRATCH_END & !1;

        // Words at the first and last addressable positions.
        sys.bus_write(BusMaster::Cpu(0), DEBUG_SCRATCH_BASE, 0xDEAD);
        sys.bus_write(BusMaster::Cpu(0), top, 0xBEEF);
        assert_eq!(sys.bus_read(BusMaster::Cpu(0), DEBUG_SCRATCH_BASE), 0xDEAD);
        assert_eq!(sys.bus_read(BusMaster::Cpu(0), top), 0xBEEF);

        // Bytes: each strobe writes its own half and leaves the other alone,
        // which is what a byte push onto this stack depends on.
        let (even, odd) = (DEBUG_SCRATCH_BASE + 0x10, DEBUG_SCRATCH_BASE + 0x11);
        sys.bus_write(BusMaster::Cpu(0), even, 0x0000);
        sys.board.bus_write_byte(BusMaster::Cpu(0), odd, 0x5A);
        assert_eq!(sys.bus_read(BusMaster::Cpu(0), even), 0x005A);
        sys.board.bus_write_byte(BusMaster::Cpu(0), even, 0xA5);
        assert_eq!(sys.bus_read(BusMaster::Cpu(0), even), 0xA55A);
        assert_eq!(sys.board.bus_read_byte(BusMaster::Cpu(0), even), 0xA5);
        assert_eq!(sys.board.bus_read_byte(BusMaster::Cpu(0), odd), 0x5A);
    }

    /// The block is 2 KB and it stops. Its neighbors have to stay open bus, or
    /// a tool that walks off the end of its stack gets a plausible zero back
    /// instead of the nothing the board would have given it.
    #[test]
    fn debug_scratch_ram_stops_where_it_says_it_does() {
        let mut sys = MarbleSystem::new();
        assert_eq!(DEBUG_SCRATCH_LEN, 0x800);
        assert_eq!(
            DEBUG_SCRATCH_END,
            DEBUG_SCRATCH_BASE + DEBUG_SCRATCH_LEN - 1
        );

        for addr in [DEBUG_SCRATCH_BASE - 2, DEBUG_SCRATCH_END + 1] {
            sys.bus_write(BusMaster::Cpu(0), addr, 0x1234);
            assert_eq!(
                sys.bus_read(BusMaster::Cpu(0), addr),
                0xFFFF,
                "${addr:06X} is outside the scratch block and must read open bus"
            );
        }

        // And work RAM did not grow. The gap above it is why the block is at
        // 500000 rather than 402000: a tool reading this board's region table
        // must not be able to mistake scratch for more work RAM.
        sys.bus_write(BusMaster::Cpu(0), 0x40_2000, 0x1234);
        assert_eq!(sys.bus_read(BusMaster::Cpu(0), 0x40_2000), 0xFFFF);
    }

    /// Scratch is machine state, so a snapshot round-trips it. Each probe sets
    /// its own stack pointer, but a byte surviving a restore that should not
    /// have is a channel between probes, and a silent one.
    #[test]
    fn debug_scratch_ram_survives_a_save_state_round_trip() {
        let mut sys = MarbleSystem::new();
        sys.bus_write(BusMaster::Cpu(0), DEBUG_SCRATCH_BASE + 0x40, 0xC0DE);
        let data = SaveState::save_state(&sys).expect("save");

        let mut restored = MarbleSystem::new();
        assert_eq!(
            restored.bus_read(BusMaster::Cpu(0), DEBUG_SCRATCH_BASE + 0x40),
            0x0000,
            "a fresh machine starts with scratch clear"
        );
        SaveState::load_state(&mut restored, &data).unwrap();
        assert_eq!(
            restored.bus_read(BusMaster::Cpu(0), DEBUG_SCRATCH_BASE + 0x40),
            0xC0DE
        );
    }

    #[test]
    fn control_latches_and_acks() {
        let mut sys = MarbleSystem::new();
        sys.bus_write(BusMaster::Cpu(0), 0x80_0000, 0x0040);
        sys.bus_write(BusMaster::Cpu(0), 0x82_0000, 0x0020);
        sys.bus_write(BusMaster::Cpu(0), 0x86_0000, 0x00AC);
        assert_eq!(sys.board.xscroll, 0x0040);
        assert_eq!(sys.board.yscroll, 0x0020);
        assert_eq!(sys.board.bankselect, 0xAC);

        // VBLANK IRQ4 asserts, then 0x8A0001 acks it.
        sys.board.video_int = true;
        assert_eq!(sys.board.interrupt_level(), 4);
        sys.bus_write(BusMaster::Cpu(0), 0x8A_0000, 0x0000);
        assert!(!sys.board.video_int);
        let st = sys.split().1.check_interrupts(BusMaster::Cpu(0));
        assert_eq!(st.irq_level, 0);
        assert_eq!(st.irq_vector, 0xFF);
    }

    #[test]
    fn watchdog_strobe_resets_count() {
        let mut sys = MarbleSystem::new();
        sys.board.watchdog.count = 5;
        sys.bus_write(BusMaster::Cpu(0), 0x88_0000, 0x0000);
        assert_eq!(sys.board.watchdog.count, 0);
    }

    #[test]
    fn f60000_reports_vblank_and_start_buttons() {
        let mut sys = MarbleSystem::new();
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
        let mut sys = MarbleSystem::new();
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
        sys.ports.begin_frame();
        assert_eq!(
            sys.ports.trackball.each_ref().map(|c| c.counter()),
            [246, 3, 0, 0]
        );

        // The 45° rotation: X port = x+y, Y port = x-y. The even read latches
        // both, so the odd read sees the same snapshot.
        let xport = sys.ports.trackball_read(0xF2_0000); // P1 X
        let yport = sys.ports.trackball_read(0xF2_0002); // P1 Y
        assert_eq!(xport, 246u16.wrapping_add(3) & 0xFF);
        assert_eq!(yport, 246u16.wrapping_sub(3) & 0xFF);

        // P2 ports are independent and idle at zero.
        assert_eq!(sys.ports.trackball_read(0xF2_0004), 0);
        assert_eq!(sys.ports.trackball_read(0xF2_0006), 0);
    }

    /// A frame stepped one cycle at a time folds trackball motion exactly as
    /// a frame run whole does, at the frame's first cycle. The fold used to
    /// live in `run_frame`, so the debugger's path never made it and a
    /// stepped game saw the ball stand still.
    #[test]
    fn the_tick_path_folds_the_trackball_like_run_frame() {
        let roll = |sys: &mut MarbleSystem| {
            sys.handle_input(InputEvent::Relative {
                id: CTRL_P1_TRACK_Y,
                delta: 3.0,
            });
        };
        let mut whole = MarbleSystem::new();
        roll(&mut whole);
        whole.run_frame();

        let mut stepped = MarbleSystem::new();
        roll(&mut stepped);
        stepped.step_cycle();
        assert_eq!(
            stepped.ports.trackball[1].counter(),
            3,
            "folded on the frame's first cycle"
        );
        for _ in 1..board::TIMING.cycles_per_frame() {
            stepped.step_cycle();
        }
        assert_eq!(
            stepped.ports.trackball.each_ref().map(|c| c.counter()),
            whole.ports.trackball.each_ref().map(|c| c.counter())
        );
    }

    /// P2's keys roll P2's trackball, X reversed like P1's, and leave P1's
    /// alone.
    #[test]
    fn p2_keys_roll_the_p2_trackball() {
        let mut sys = MarbleSystem::new();
        for (id, pressed) in [(INPUT_P2_TRACK_RIGHT, true), (INPUT_P2_TRACK_DOWN, true)] {
            sys.handle_input(InputEvent::Button {
                id: InputId(id as u16),
                pressed,
            });
        }
        sys.ports.begin_frame();
        assert_eq!(
            sys.ports.trackball.each_ref().map(|c| c.counter()),
            [0, 0, (256 - TRACK_KEY_STEP) as u8, TRACK_KEY_STEP as u8]
        );
        let p2_right = MARBLE_CONTROLS
            .iter()
            .find(|c| c.stable_name == "p2_track_right")
            .expect("a P2 roll control");
        assert_eq!(p2_right.player, Some(2));
        assert_eq!(p2_right.default_bindings, crate::input_defaults::P2_RIGHT);
    }

    #[test]
    fn keyboard_rolls_the_trackball() {
        let mut sys = MarbleSystem::new();
        // Holding "roll right" steps the (reversed) X counter each frame.
        sys.handle_input(InputEvent::Button {
            id: InputId(INPUT_P1_TRACK_RIGHT as u16),
            pressed: true,
        });
        sys.ports.begin_frame();
        assert_eq!(
            sys.ports.trackball[0].counter(),
            (256 - TRACK_KEY_STEP) as u8
        );
        sys.ports.begin_frame();
        assert_eq!(
            sys.ports.trackball[0].counter(),
            (256 - 2 * TRACK_KEY_STEP) as u8
        );
        // Releasing stops the roll.
        sys.handle_input(InputEvent::Button {
            id: InputId(INPUT_P1_TRACK_RIGHT as u16),
            pressed: false,
        });
        let held = sys.ports.trackball[0].counter();
        sys.ports.begin_frame();
        assert_eq!(
            sys.ports.trackball[0].counter(),
            held,
            "no motion once released"
        );
    }

    #[test]
    fn fast_trackball_flick_is_capped_to_avoid_aliasing() {
        let mut sys = MarbleSystem::new();
        // A huge one-frame delta is applied a capped step at a time so the 8-bit
        // counter never jumps more than ±127 (which the game would misread).
        sys.handle_input(InputEvent::Relative {
            id: CTRL_P1_TRACK_Y,
            delta: 500.0,
        });
        sys.ports.begin_frame();
        assert_eq!(sys.ports.trackball[1].counter(), TRACK_MAX_STEP as u8);
        sys.ports.begin_frame();
        assert_eq!(sys.ports.trackball[1].counter(), (2 * TRACK_MAX_STEP) as u8);
    }

    /// Boot a hand-assembled 68010 program on the full board and prove the core
    /// runs it, services the autovectored VBLANK IRQ, and stores into RAM —
    /// exercising the 68010 exception frame end-to-end inside the machine.
    #[test]
    fn synthetic_program_boots_and_takes_vblank_irq() {
        let mut sys = MarbleSystem::new();
        {
            let rom = sys.board.map.region_data_mut(Region::Rom);
            // Reset vectors: SSP = 0x00401000, PC = 0x00000400.
            rom[0x00..0x08].copy_from_slice(&[0x00, 0x40, 0x10, 0x00, 0x00, 0x00, 0x04, 0x00]);
            // VBLANK is IRQ4 → autovector 28 (0x70) → handler at 0x500.
            rom[28 * 4..28 * 4 + 4].copy_from_slice(&[0x00, 0x00, 0x05, 0x00]);

            // Main @ 0x400:
            //   move #$2000, sr        ; supervisor, interrupt mask = 0
            //   loop: addq.l #1, $400000
            //         bra.s loop
            let main: &[u8] = &[
                0x46, 0xFC, 0x20, 0x00, // move #$2000, sr
                0x52, 0xB9, 0x00, 0x40, 0x00, 0x00, // addq.l #1, $00400000
                0x60, 0xF8, // bra.s loop
            ];
            rom[0x400..0x400 + main.len()].copy_from_slice(main);

            // IRQ4 handler @ 0x500:
            //   addq.l #1, $400010     ; bump the interrupt counter
            //   move.b #0, $8A0001     ; ack VBLANK IRQ4
            //   rte
            let handler: &[u8] = &[
                0x52, 0xB9, 0x00, 0x40, 0x00, 0x10, // addq.l #1, $00400010
                0x13, 0xFC, 0x00, 0x00, 0x00, 0x8A, 0x00, 0x01, // move.b #0, $008A0001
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

        // CPU is still executing inside the ROM main loop.
        let pc = sys.get_cpu_state().pc;
        assert!(pc < 0x8_0000, "PC {pc:#08X} escaped ROM");

        // The "alive" counter advanced → the core actually ran code.
        let ram = sys.board.map.region_data(Region::Ram);
        let alive = u32::from_be_bytes([ram[0], ram[1], ram[2], ram[3]]);
        assert!(alive > 0, "main loop never ran");

        // The interrupt counter advanced → the autovectored VBLANK IRQ was
        // taken and RTE returned cleanly through the 68010 frame.
        let taken = u32::from_be_bytes([ram[0x10], ram[0x11], ram[0x12], ram[0x13]]);
        assert!(taken > 0, "VBLANK IRQ was never serviced");
    }

    #[test]
    fn disasm_regions_registered() {
        use crate::disasm_registry::{find, regions_for};
        assert_eq!(
            regions_for("marblemadness")
                .iter()
                .map(|r| r.region)
                .collect::<Vec<_>>(),
            vec!["main", "sound"],
        );
        let main = find("marblemadness", "main").expect("main region");
        assert_eq!(main.cpu, DisasmCpu::M68000);
        assert_eq!((main.org, main.size), (0, 0x80000));
        let sound = find("marblemadness", "sound").expect("sound region");
        assert_eq!(sound.cpu, DisasmCpu::M6502);
        assert_eq!((sound.org, sound.size), (0x8000, 0x8000));
    }

    #[test]
    fn irgb4444_decodes_like_hardware() {
        // Black: all nibbles 0.
        assert_eq!(irgb4444_to_rgb(0x0000), (0, 0, 0));
        // Zero intensity forces black regardless of RGB.
        assert_eq!(irgb4444_to_rgb(0x0FFF), (0, 0, 0));
        // Full intensity + full white: (0xFF * 0xFF) >> 8 = 254.
        assert_eq!(irgb4444_to_rgb(0xFFFF), (254, 254, 254));
        // Full intensity, pure red.
        assert_eq!(irgb4444_to_rgb(0xFF00), (254, 0, 0));
        // Half intensity (0x8→0x88), full green: (0x88 * 0xFF) >> 8 = 135.
        assert_eq!(irgb4444_to_rgb(0x80F0), (0, 135, 0));
    }

    // -- Optional program extension (sockets 17D/17E/18D/18E) ----------------

    #[test]
    fn ext_program_manifest_pins_the_homebrew_chips() {
        let chips: Vec<(&str, usize, usize)> = MARBLE_EXT_PROGRAM_ROM
            .entries
            .iter()
            .map(|e| (e.name, e.size, e.offset))
            .collect();
        assert_eq!(
            chips,
            [
                ("136033.631", 0x8000, 0x00000),
                ("136033.632", 0x8000, 0x08000),
                ("136033.633", 0x8000, 0x10000),
                ("136033.634", 0x8000, 0x18000),
            ],
            "extension chips stay 32 KB even/odd pairs in load order"
        );
        assert!(
            MARBLE_EXT_PROGRAM_ROM
                .entries
                .iter()
                .all(|e| e.crc32.is_empty()),
            "homebrew chips have no reference dump to check against"
        );
    }

    #[test]
    fn ext_chips_absent_read_back_unpopulated() {
        let chips = load_ext_chips(&RomSet::from_slices(&[])).unwrap();
        assert_eq!(
            chips,
            vec![0xFF; 0x20000],
            "empty sockets read 0xFF, so a stock set boots unchanged"
        );
    }

    #[test]
    fn ext_chips_load_per_chip_when_partly_present() {
        let even = vec![0x12u8; 0x8000];
        let odd = vec![0x34u8; 0x8000];
        let set = RomSet::from_slices(&[
            ("136033.631", even.as_slice()),
            ("136033.632", odd.as_slice()),
        ]);
        let chips = load_ext_chips(&set).unwrap();
        assert_eq!(&chips[0x00000..0x08000], &even[..]);
        assert_eq!(&chips[0x08000..0x10000], &odd[..]);
        assert_eq!(
            &chips[0x10000..0x20000],
            &vec![0xFF; 0x10000][..],
            "the missing bank still reads unpopulated"
        );
    }

    #[test]
    fn assembled_image_deinterleaves_the_extension_pairs() {
        let mut all = vec![0u8; 0x30000];
        all[0] = 0xAA; // base still maps: BIOS even first byte
        let mut ext = vec![0xFFu8; 0x20000];
        ext[0] = 0x12;
        ext[0x8000] = 0x34;
        ext[0x10000] = 0x56;
        ext[0x18000] = 0x78;
        // The LAST byte of each of the four chips as well, because a base
        // that is right and a length that is half a chip put the first
        // bytes in exactly the same place: without these a bank copied as
        // 16 KB passes every assertion below.
        ext[0x07FFF] = 0x9A;
        ext[0x0FFFF] = 0xBC;
        ext[0x17FFF] = 0xDE;
        ext[0x1FFFF] = 0xF0;
        all.extend_from_slice(&ext);
        let image = assemble_maincpu_image(&all);
        assert_eq!(image[0x00000], 0xAA);
        assert_eq!(&image[0x30000..0x30002], &[0x12, 0x34]);
        assert_eq!(&image[0x40000..0x40002], &[0x56, 0x78]);
        assert_eq!(
            &image[0x3FFFE..0x40000],
            &[0x9A, 0xBC],
            "bank 0 spans a whole 32 KB pair, up to 0x3FFFF"
        );
        assert_eq!(
            &image[0x4FFFE..0x50000],
            &[0xDE, 0xF0],
            "bank 1 spans a whole 32 KB pair, up to 0x4FFFF"
        );
        assert_eq!(
            &image[0x30002..0x3FFFE],
            &vec![0xFF; 0xFFFC][..],
            "the rest of bank 0 is untouched fill"
        );
        assert_eq!(
            &image[0x40002..0x4FFFE],
            &vec![0xFF; 0xFFFC][..],
            "and the rest of bank 1, which nothing checked before"
        );
    }

    #[test]
    fn alpha_layer_composites_palette_through_the_cell() {
        let mut sys = MarbleSystem::new();
        // Palette entry 0 (color 0, pen 0) = IRGB full-intensity red.
        let palette = sys.board.map.region_data_mut(Region::Palette);
        palette[0] = 0xFF;
        palette[1] = 0x00;
        // Top-left alpha cell: code 0, color 0, opaque (bit 13) so pen 0 draws.
        // (The default font cache is all pen 0, so the opaque flag is what makes
        // the cell visible — this exercises the cell decode + palette path.)
        let alpha = sys.board.map.region_data_mut(Region::Alpha);
        alpha[0] = 0x20;
        alpha[1] = 0x00;

        let (w, h) = sys.display_size();
        let mut buf = vec![0u8; (w * h * 3) as usize];
        scan_frame(&mut sys);
        sys.render_frame(&mut buf);
        assert_eq!(&buf[0..3], &[254, 0, 0], "opaque pen 0 → palette entry 0");
    }

    #[test]
    fn alpha_transparent_pen0_stays_black() {
        let mut sys = MarbleSystem::new();
        // Paint palette entry 0 red, but leave the alpha cell transparent
        // (no opaque bit): pen 0 must NOT draw — background stays black.
        let palette = sys.board.map.region_data_mut(Region::Palette);
        palette[0] = 0xFF;
        palette[1] = 0x00;
        // Alpha cell defaults to 0 (code 0, color 0, not opaque).

        let (w, h) = sys.display_size();
        let mut buf = vec![0u8; (w * h * 3) as usize];
        scan_frame(&mut sys);
        sys.render_frame(&mut buf);
        assert_eq!(&buf[0..3], &[0, 0, 0], "transparent pen 0 shows background");
    }

    #[test]
    fn playfield_prom_lookup_decodes_bank_offset_color() {
        let mut prom = vec![0u8; 0x400];
        // Entry 0 → bank 1 (PROM1 bit4 clear), offset 5; 4bpp (PROM2 bit4 clear),
        // colour 0xA (negative-logic low nibble: ~0xC5 & 0xF = 0xA).
        prom[0x000] = 0xE5;
        prom[0x200] = 0xC5;
        let tiles = vec![0u8; 0x100000];
        let gfx = build_tile_gfx(&prom, &tiles);

        // offset 5 | bank-id 1 (first decoded) | colour 0xA.
        assert_eq!(gfx.lookup[0], 0x0005 | (1 << 8) | (0xA << 12));
        assert_eq!(gfx.banks.len(), 2, "blank placeholder + one decoded bank");
        assert_eq!(gfx.banks[1].bpp, 4);
    }

    #[test]
    fn playfield_prom_selects_bpp_and_remaps_unmapped() {
        let mut prom = vec![0u8; 0x400];
        // Entry 0: 6bpp (PROM2 planes 4+5 enabled), bank 1.
        prom[0x000] = 0xE0; // bank 1
        prom[0x200] = 0xF0; // bit4|bit5 set → 6bpp; low nibble 0 → colour 0
        // Entry 1: no bank bits clear anywhere → unmapped → remapped to bank 1.
        prom[0x001] = 0xF0; // all PROM1 bank bits set
        prom[0x201] = 0xC0; // PROM2 bank bits set, planes off (4bpp)
        let tiles = vec![0u8; 0x100000];
        let gfx = build_tile_gfx(&prom, &tiles);

        assert_eq!(gfx.banks[1].bpp, 6, "plane 4+5 enable → 6bpp");
        // Unmapped entry falls back to bank 1 with offset/colour zeroed.
        assert_eq!(gfx.lookup[1], 1 << 8);
    }

    #[test]
    fn playfield_pixel_composites_below_alpha() {
        let mut sys = MarbleSystem::new();
        // One synthetic 4bpp bank: tile 0, pixel (0,0) = pen 3.
        let mut cache = GfxCache::new(1, 8, 8);
        cache.set_pixel(0, 0, 0, 3);
        sys.board.playfield.banks.push(GfxBank { cache, bpp: 4 });
        // Playfield cell (0,0) → lookup[0]: bank id 1, offset 0, colour 0.
        sys.board.playfield.lookup[0] = 1 << 8;
        // Palette entry 0x203 (= 0x100 gfx base + (0x20<<3) + pen 3, landing in
        // the playfield bank at 0x200) = IRGB pure green.
        let palette = sys.board.map.region_data_mut(Region::Palette);
        palette[0x203 * 2] = 0xF0;
        palette[0x203 * 2 + 1] = 0xF0;

        let (w, h) = sys.display_size();
        let mut buf = vec![0u8; (w * h * 3) as usize];
        scan_frame(&mut sys);
        sys.render_frame(&mut buf);
        // Alpha cell 0 is transparent, so the playfield pixel shows through.
        assert_eq!(&buf[0..3], &[0, 254, 0]);
    }

    /// Place one synthetic sprite at screen (0,0) and check it composites over
    /// the playfield in the motion-object palette bank.
    fn sprite_test_system(pen: u8) -> MarbleSystem {
        let mut sys = MarbleSystem::new();
        // Sprite gfx bank 1: tile 0, pixel (0,0) = `pen`.
        let mut cache = GfxCache::new(1, 8, 8);
        cache.set_pixel(0, 0, 0, pen);
        sys.board.playfield.banks.push(GfxBank { cache, bpp: 4 });
        // Colour byte 0 → bank 1, offset 0, palcolor 0.
        sys.board.playfield.mo_lookup[0] = 1 << 8;
        // Active bank 0, entry 0 (split layout): word[0] positions the sprite at
        // screen (0,0) — xpos 0, and ypos_raw 248 cancels the −256 yscroll and
        // the −8 height to land at y=0. words 1-3 stay 0 (colour:code 0, no
        // priority, link 0 → list ends after this entry).
        let mob = sys.board.map.region_data_mut(Region::Mob);
        mob[0] = 0x1F; // word[0] = 0x1F00
        mob[1] = 0x00;
        sys
    }

    #[test]
    fn motion_object_composites_over_playfield() {
        let mut sys = sprite_test_system(5);
        // Sprite pen 5, palcolor 0 → motion bank index 0x105 = pure green.
        let palette = sys.board.map.region_data_mut(Region::Palette);
        palette[0x105 * 2] = 0xF0;
        palette[0x105 * 2 + 1] = 0xF0;

        let (w, h) = sys.display_size();
        let mut buf = vec![0u8; (w * h * 3) as usize];
        scan_frame(&mut sys);
        sys.render_frame(&mut buf);
        assert_eq!(
            &buf[0..3],
            &[0, 254, 0],
            "low-priority sprite drawn opaquely"
        );
    }

    #[test]
    fn high_priority_sprite_blends_through_translucent_bank() {
        let mut sys = sprite_test_system(5);
        // Mark the sprite high priority (word[2] bit 15).
        let mob = sys.board.map.region_data_mut(Region::Mob);
        mob[0x100] = 0x80; // word[2] = 0x8000
        // The playfield pen under it is 0 (blank bank), so the blend index is
        // 0x300 + (0<<4) + 5 = 0x305. Colour it pure green.
        let palette = sys.board.map.region_data_mut(Region::Palette);
        palette[0x305 * 2] = 0xF0;
        palette[0x305 * 2 + 1] = 0xF0;

        let (w, h) = sys.display_size();
        let mut buf = vec![0u8; (w * h * 3) as usize];
        scan_frame(&mut sys);
        sys.render_frame(&mut buf);
        assert_eq!(
            &buf[0..3],
            &[0, 254, 0],
            "high-priority sprite uses the translucent bank"
        );
    }

    /// The sprite scene with the playfield pen colored too, so every layer
    /// has something distinct to show: sprite pixel (0,0) green over a red
    /// playfield.
    fn layered_scene() -> MarbleSystem {
        let mut sys = sprite_test_system(5);
        let palette = sys.board.map.region_data_mut(Region::Palette);
        palette[0x105 * 2] = 0xF0; // motion-object pen 5: green
        palette[0x105 * 2 + 1] = 0xF0;
        palette[0x200 * 2] = 0xFF; // playfield index 0x200: red
        palette[0x200 * 2 + 1] = 0x00;
        scan_frame(&mut sys);
        sys
    }

    #[test]
    fn rendering_every_layer_reproduces_the_live_frame() {
        use phosphor_core::core::machine::MachineDebug;
        let sys = layered_scene();
        let (w, h) = sys.display_size();
        let mut live = vec![0u8; (w * h * 3) as usize];
        sys.render_frame(&mut live);
        let mut layered = vec![1u8; live.len()];
        let video = sys.debug_video().expect("System 1 describes its video");
        video
            .render_layers(&["playfield", "motion_objects", "alpha"], &mut layered)
            .unwrap();
        assert!(
            live == layered,
            "a static frame renders the same either way"
        );
    }

    /// The game rewrites the scroll and swaps the sprite bank in vertical
    /// blank, after the frame's rows are drawn. A layer render must still
    /// show the frame on screen, not one drawn with the next frame's
    /// registers.
    #[test]
    fn registers_rewritten_after_the_frame_do_not_move_the_layer_render() {
        use phosphor_core::core::machine::MachineDebug;
        let mut sys = layered_scene();
        let (w, h) = sys.display_size();
        let mut live = vec![0u8; (w * h * 3) as usize];
        sys.render_frame(&mut live);

        // As if written in vertical blank for the next frame: a scroll, and a
        // switch to an empty sprite bank.
        sys.board.yscroll = 3;
        sys.board.xscroll = 5;
        sys.board.bankselect = 1 << 3;

        let video = sys.debug_video().unwrap();
        let mut layered = vec![1u8; live.len()];
        video
            .render_layers(&["playfield", "motion_objects", "alpha"], &mut layered)
            .unwrap();
        assert!(live == layered, "the render follows the drawn registers");

        let tables = video.video_tables();
        let drawn = &tables[1];
        assert_eq!(drawn.rows[0][2], "$0000", "row 0 drew with y scroll 0");
        assert!(drawn.notes[0].contains("set them for the next frame"));
        let mos = &tables[2];
        assert!(
            mos.title.starts_with("motion objects (bank 0"),
            "the drawn bank"
        );
        assert!(
            mos.notes
                .iter()
                .any(|n| n.contains("switched to bank 1 for the next frame")),
            "{:?}",
            mos.notes
        );
    }

    #[test]
    fn each_layer_renders_alone_on_black() {
        use phosphor_core::core::machine::MachineDebug;
        let sys = layered_scene();
        let video = sys.debug_video().unwrap();
        let (w, h) = sys.display_size();
        let mut buf = vec![0u8; (w * h * 3) as usize];

        video.render_layers(&["motion_objects"], &mut buf).unwrap();
        assert_eq!(&buf[0..3], &[0, 254, 0], "the sprite pixel");
        assert_eq!(&buf[3..6], &[0, 0, 0], "black where no sprite draws");

        video.render_layers(&["playfield"], &mut buf).unwrap();
        assert_eq!(&buf[0..3], &buf[3..6], "no sprite in the playfield layer");
        assert_ne!(&buf[3..6], &[0, 0, 0], "the playfield's own color");

        let err = video.render_layers(&["sprites"], &mut buf).unwrap_err();
        assert!(err.contains("motion_objects"), "{err}");
    }

    #[test]
    fn the_video_tables_read_the_sprite_list_and_registers() {
        use phosphor_core::core::machine::MachineDebug;
        let sys = layered_scene();
        let tables = sys.debug_video().unwrap().video_tables();
        let regs = &tables[0];
        assert_eq!(regs.title, "video registers");
        assert!(regs.rows[0][2].contains("motion-object bank 0 (list at $A02000)"));
        assert_eq!(tables[1].title, "as the last frame was drawn");
        let mos = &tables[2];
        assert!(mos.title.starts_with("motion objects (bank 0"));
        // Entry 0 at (0,0), one 8x8 tile, low priority, linking to itself.
        assert_eq!(
            &mos.rows[0][..10],
            &["0", "0", "0", "0", "8x8", "$0000", "0", "1", "low", ""]
        );
        assert_eq!(mos.rows.len(), 1, "the list ends where it links back");
        assert!(mos.notes[0].contains("loops back to entry 0 after 1"));
        let pal = sys.debug_video().unwrap().palette();
        assert_eq!(pal.len(), 1024);
        assert_eq!(pal[0x105].raw, 0xF0F0);
    }

    #[test]
    fn slip_interrupt_fires_at_timer_scanline() {
        let mut sys = MarbleSystem::new();
        // Active bank 0, entry 0: a timer entry (word[1] = 0xFFFF), word[0]
        // chosen so the interrupt lands on scanline 100:
        // ypos = 256 - (0x1260>>5) - 1*8 - 1 = 256 - 147 - 8 - 1 = 100.
        let mob = sys.board.map.region_data_mut(Region::Mob);
        mob[0] = 0x12; // word[0] = 0x1260 (height 1, Y field 147)
        mob[1] = 0x60;
        mob[0x80] = 0xFF; // word[1] = 0xFFFF marks a timer
        mob[0x81] = 0xFF;

        assert!(
            sys.board.timer_irq_at_scanline(100),
            "fires on the target scanline"
        );
        assert!(
            !sys.board.timer_irq_at_scanline(99),
            "not on adjacent scanlines"
        );
        assert!(!sys.board.timer_irq_at_scanline(101));

        // A non-timer sprite at the same entry must not arm the interrupt.
        let mob = sys.board.map.region_data_mut(Region::Mob);
        mob[0x80] = 0x01; // word[1] no longer 0xFFFF
        mob[0x81] = 0x23;
        assert!(
            !sys.board.timer_irq_at_scanline(100),
            "ordinary sprites don't fire IRQ3"
        );

        // The state bit drives IRQ3 and the 0x2E0000 status read together.
        sys.board.scanline_int = true;
        assert_eq!(sys.board.interrupt_level(), 3);
        assert_eq!(sys.board.int3_state(), 0x0080);
        sys.board.scanline_int = false;
        assert_eq!(sys.board.int3_state(), 0x0000);
    }

    #[test]
    fn slapstic_banks_the_window_through_the_bus() {
        let mut sys = MarbleSystem::new();
        // Distinct marker word at offset 0 of each 8 KB bank.
        for b in 0..4u8 {
            sys.board.slapstic_rom[b as usize * 0x2000] = 0x10 + b;
        }
        // The CPU snoops each cycle onto the slapstic via `observe_bus_cycle`,
        // then performs the read; reproduce that pairing.
        let read = |sys: &mut MarbleSystem, a| {
            let mut bus = sys.split().1;
            bus.observe_bus_cycle(BusMaster::Cpu(0), a, SNOOPED_READ);
            bus.read(BusMaster::Cpu(0), a)
        };

        // Power-on bank is 3; the arming read (offset 0) returns its marker.
        assert_eq!(read(&mut sys, 0x08_0000), 0x1300);
        // Direct-select bank 0 (offset 0x40 → byte 0x80), then read its marker.
        read(&mut sys, 0x08_0080);
        assert_eq!(read(&mut sys, 0x08_0000), 0x1000);
        assert_eq!(sys.board.slapstic.current_bank(), 0);
    }

    #[test]
    fn eeprom_writes_gated_by_unlock_and_relock() {
        let mut sys = MarbleSystem::new();
        let w = |sys: &mut MarbleSystem, a, d| sys.bus_write(BusMaster::Cpu(0), a, d);
        let r = |sys: &mut MarbleSystem, a| sys.bus_read(BusMaster::Cpu(0), a);

        // Locked: the write is dropped (still reads the erased 0xFF).
        w(&mut sys, 0xF0_0000, 0x0042);
        assert_eq!(r(&mut sys, 0xF0_0000), 0x00FF);

        // Unlock (8C0001), then one write sticks...
        w(&mut sys, 0x8C_0001, 0x0001);
        w(&mut sys, 0xF0_0000, 0x0042);
        assert_eq!(r(&mut sys, 0xF0_0000), 0x0042);

        // ...and the 2804 re-locked, so the next write without an unlock is dropped.
        w(&mut sys, 0xF0_0002, 0x0099);
        assert_eq!(r(&mut sys, 0xF0_0002), 0x00FF);
        assert!(!sys.board.eeprom_unlocked);
    }

    #[test]
    fn nvram_exposes_the_eeprom() {
        let mut sys = MarbleSystem::new();
        sys.board.eeprom[0x6E] = 0x42; // the boot game-id byte lives around here
        assert_eq!(Nvram::save_nvram(&sys).unwrap()[0x6E], 0x42);

        let mut sys2 = MarbleSystem::new();
        let snapshot = Nvram::save_nvram(&sys).unwrap().to_vec();
        Nvram::load_nvram(&mut sys2, &snapshot);
        assert_eq!(sys2.board.eeprom[0x6E], 0x42);
    }

    #[test]
    fn save_load_round_trip() {
        let mut sys = MarbleSystem::new();
        sys.board.map.region_data_mut(Region::Ram)[0x100] = 0xAB;
        sys.board.map.region_data_mut(Region::Playfield)[0x10] = 0xCD;
        sys.board.map.region_data_mut(Region::Alpha)[0x20] = 0xEF;
        sys.board.eeprom[0x30] = 0x99;
        // Drive the slapstic to a non-default bank so its state is exercised.
        // Bank 1's select offset is 0x50 (word) → byte address 0x0800A0. The
        // CPU snoops cycles onto the chip via `observe_bus_cycle`.
        sys.split()
            .1
            .observe_bus_cycle(BusMaster::Cpu(0), 0x08_0000, SNOOPED_READ); // arm
        sys.split()
            .1
            .observe_bus_cycle(BusMaster::Cpu(0), 0x08_00A0, SNOOPED_READ); // select bank 1
        assert_eq!(sys.board.slapstic.current_bank(), 1);
        sys.board.xscroll = 0x1234;
        sys.board.bankselect = 0x5A;
        sys.board.video_int = true;
        sys.board.clock = 99_999;
        sys.board.watchdog.count = 4;

        let data = SaveState::save_state(&sys).expect("save");
        let cpu_snap = sys.get_cpu_state();

        let mut sys2 = MarbleSystem::new();
        SaveState::load_state(&mut sys2, &data).unwrap();

        assert_eq!(sys2.get_cpu_state(), cpu_snap);
        assert_eq!(sys2.board.map.region_data(Region::Ram)[0x100], 0xAB);
        assert_eq!(sys2.board.map.region_data(Region::Playfield)[0x10], 0xCD);
        assert_eq!(sys2.board.map.region_data(Region::Alpha)[0x20], 0xEF);
        assert_eq!(sys2.board.eeprom[0x30], 0x99);
        assert_eq!(sys2.board.slapstic.current_bank(), 1);
        assert_eq!(sys2.board.xscroll, 0x1234);
        assert_eq!(sys2.board.bankselect, 0x5A);
        assert!(sys2.board.video_int);
        assert_eq!(sys2.board.clock, 99_999);
        assert_eq!(sys2.board.watchdog.count, 4);
    }
}
