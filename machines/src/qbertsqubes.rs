//! Q*Bert's Qubes (1983, Mylstar) on the Gottlieb board.
//!
//! The game's ROMs and its control and DIP tables, on the machine it shares
//! with Q*Bert (`gottlieb_machine`). The `Bus` implementation lives on the
//! shared board (see `qbert.rs`):
//! Qubes decodes the same map, with four program ROMs from $8000 instead of
//! three from $A000 and 64 KB of sprite ROMs instead of 32 KB.
//!
//! The extra sprite half is banked from the $5803 output latch's bit 4 (the
//! reference driver's `qbertqub_output_w`); the loader opts the board into
//! that latch. The coin slots are swapped against Q*Bert (COIN1 on IN1 bit 3,
//! COIN2 on bit 2), and the DIP table is the game's own. Sources: the Qubes
//! manual's logic sheets 1-2 (PDF pp16-20; sheet 3 is absent from the scan)
//! for the program ROMs and shared hardware, the reference driver's `qbert`
//! machine, `qbertqub` ports and `init_qbertqub`, and the game code itself,
//! which toggles the bank bit around sprite work and never writes $5804.

use phosphor_core::core::machine::{
    DipApplyTiming, DipChoice, DipOption, DipSwitchBank, Direction, InputControl, InputId,
    InputKind,
};
use phosphor_core::gfx::GfxLayout;

use crate::disasm_registry::{DisasmCpu, DisasmRegion};
use crate::gottlieb;
use crate::gottlieb_machine::{
    Gottlieb, GottliebGame, GottliebRoms, INPUT_COIN1, INPUT_COIN2, INPUT_DOWN, INPUT_LEFT,
    INPUT_RIGHT, INPUT_SERVICE, INPUT_START1, INPUT_START2, INPUT_UP,
};
use crate::rom_loader::{RomEntry, RomRegion};

// ---------------------------------------------------------------------------
// ROM definitions (from MAME gottlieb.cpp: qbertqub set)
// ---------------------------------------------------------------------------

static QBERTSQUBES_PROGRAM_ROM: RomRegion = RomRegion {
    size: 0x8000, // 32KB (4 × 8KB)
    entries: &[
        RomEntry {
            name: "qq-rom3.bin",
            size: 0x2000,
            offset: 0x0000,
            crc32: &[0xc4dbdcd7],
        },
        RomEntry {
            name: "qq-rom2.bin",
            size: 0x2000,
            offset: 0x2000,
            crc32: &[0x21a6c6cc],
        },
        RomEntry {
            name: "qq-rom1.bin",
            size: 0x2000,
            offset: 0x4000,
            crc32: &[0x63e6c43d],
        },
        RomEntry {
            name: "qq-rom0.bin",
            size: 0x2000,
            offset: 0x6000,
            crc32: &[0x8ddbe438],
        },
    ],
};

static QBERTSQUBES_SOUND_ROM: RomRegion = RomRegion {
    size: 0x2000, // 8KB (2 × 2KB, loaded at end of region)
    entries: &[
        RomEntry {
            name: "qq-snd1.bin",
            size: 0x0800,
            offset: 0x1000,
            crc32: &[0xe704b450],
        },
        RomEntry {
            name: "qq-snd2.bin",
            size: 0x0800,
            offset: 0x1800,
            crc32: &[0xc6a98bf8],
        },
    ],
};

static QBERTSQUBES_TILE_ROM: RomRegion = RomRegion {
    size: 0x2000, // 8KB (2 × 4KB)
    entries: &[
        RomEntry {
            name: "qq-bg0.bin",
            size: 0x1000,
            offset: 0x0000,
            crc32: &[0x050badde],
        },
        RomEntry {
            name: "qq-bg1.bin",
            size: 0x1000,
            offset: 0x1000,
            crc32: &[0x8875902f],
        },
    ],
};

static QBERTSQUBES_SPRITE_ROM: RomRegion = RomRegion {
    size: 0x10000, // 64KB (4 × 16KB); the output latch banks 256-sprite halves
    entries: &[
        RomEntry {
            name: "qq-fg3.bin",
            size: 0x4000,
            offset: 0x0000,
            crc32: &[0x91a949cc],
        },
        RomEntry {
            name: "qq-fg2.bin",
            size: 0x4000,
            offset: 0x4000,
            crc32: &[0x782d9431],
        },
        RomEntry {
            name: "qq-fg1.bin",
            size: 0x4000,
            offset: 0x8000,
            crc32: &[0x71c3ac4c],
        },
        RomEntry {
            name: "qq-fg0.bin",
            size: 0x4000,
            offset: 0xc000,
            crc32: &[0x6192853f],
        },
    ],
};

static QBERTSQUBES_VOTRAX_ROM: RomRegion = RomRegion {
    size: 0x200, // 512 bytes (64 entries × 8 bytes LE-64)
    entries: &[RomEntry {
        name: "sc01a.bin",
        size: 0x200,
        offset: 0x0000,
        crc32: &[0xfc416227],
    }],
};

// ---------------------------------------------------------------------------
// Input definitions
// ---------------------------------------------------------------------------

// The control ids are Q*Bert's and live in `gottlieb_machine`.

/// Typed logical controls. `InputId`s reuse the `INPUT_*` numbering; default
/// bindings mirror the legacy name-matched defaults.
const QBERTSQUBES_CONTROLS: &[InputControl] = &[
    InputControl {
        id: InputId(INPUT_COIN1 as u16),
        stable_name: "coin1",
        label: "Coin 1",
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
        id: InputId(INPUT_RIGHT as u16),
        stable_name: "p1_right",
        label: "P1 Right",
        kind: InputKind::DigitalDirection {
            direction: Direction::Right,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_RIGHT,
    },
    InputControl {
        id: InputId(INPUT_LEFT as u16),
        stable_name: "p1_left",
        label: "P1 Left",
        kind: InputKind::DigitalDirection {
            direction: Direction::Left,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_LEFT,
    },
    InputControl {
        id: InputId(INPUT_UP as u16),
        stable_name: "p1_up",
        label: "P1 Up",
        kind: InputKind::DigitalDirection {
            direction: Direction::Up,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_UP,
    },
    InputControl {
        id: InputId(INPUT_DOWN as u16),
        stable_name: "p1_down",
        label: "P1 Down",
        kind: InputKind::DigitalDirection {
            direction: Direction::Down,
        },
        player: Some(1),
        default_bindings: crate::input_defaults::P1_DOWN,
    },
];

// ---------------------------------------------------------------------------
// QbertQubesSystem
// ---------------------------------------------------------------------------

/// The Qubes game on the shared Gottlieb machine: a 32 KB program from $8000,
/// 64 KB of sprites banked from the output latch's bit 4, and the coin slots
/// swapped against Q*Bert (COIN1 on IN1 bit 3).
pub struct QbertsQubes;

impl GottliebGame for QbertsQubes {
    const MACHINE_ID: &'static str = "qbertsqubes";
    const CONTROLS: &'static [InputControl] = QBERTSQUBES_CONTROLS;
    const COIN_BITS: [u8; 2] = [3, 2];
    const OUTPUT_BIT4_BANKS_SPRITES: bool = true;

    fn roms() -> GottliebRoms {
        GottliebRoms {
            program: &QBERTSQUBES_PROGRAM_ROM,
            sound: &QBERTSQUBES_SOUND_ROM,
            votrax: &QBERTSQUBES_VOTRAX_ROM,
            tiles: &QBERTSQUBES_TILE_ROM,
            sprites: &QBERTSQUBES_SPRITE_ROM,
        }
    }
}

/// Q*Bert's Qubes (1983, Mylstar) on the Gottlieb board. The I8088 memory map
/// is the shared `Bus for GottliebBoard` in `qbert.rs`.
pub type QbertQubesSystem = Gottlieb<QbertsQubes>;

// ---------------------------------------------------------------------------
// Machine traits (MachineCore + capabilities)
// ---------------------------------------------------------------------------

crate::impl_board_delegation!(
    QbertQubesSystem,
    board,
    gottlieb::TIMING,
    orientation,
    overlay_stats
);

/// DIP switch metadata for Qubes' DSW byte (read flat at 0x5800, which the
/// Gottlieb board exposes as I/O port 0 -> `board.dsw`). Choice bits and labels
/// follow MAME's `qbertqub` layout; every option defaults to 0x00, the value
/// the board powers on with.
const QBERTSQUBES_DIP_BANKS: &[DipSwitchBank] = &[DipSwitchBank {
    name: "DSW",
    options: &[
        DipOption {
            name: "Demo Sounds",
            mask: 0x08,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "On",
                    value: 0x00,
                },
                DipChoice {
                    label: "Off",
                    value: 0x08,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Coinage",
            mask: 0x35,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "1 Coin/1 Credit",
                    value: 0x00,
                },
                DipChoice {
                    label: "2 Coins/1 Credit",
                    value: 0x30,
                },
                DipChoice {
                    label: "1 Coin/2 Credits",
                    value: 0x05,
                },
                DipChoice {
                    label: "2 Coins/3 Credits",
                    value: 0x10,
                },
                DipChoice {
                    label: "1 Coin/3 Credits",
                    value: 0x15,
                },
                DipChoice {
                    label: "1 Coin/4 Credits",
                    value: 0x20,
                },
                DipChoice {
                    label: "1 Coin/5 Credits",
                    value: 0x25,
                },
                DipChoice {
                    label: "Free Play",
                    value: 0x11,
                },
                DipChoice {
                    label: "1 Coin/6 Credits",
                    value: 0x01,
                },
                DipChoice {
                    label: "1 Coin/7 Credits",
                    value: 0x04,
                },
                DipChoice {
                    label: "2 Coins/5 Credits",
                    value: 0x24,
                },
                DipChoice {
                    label: "2 Coins/1 Credit 2 Coins/3 Credits",
                    value: 0x14,
                },
                DipChoice {
                    label: "1 Coin/1 Credit 2 Coins/4 Credits",
                    value: 0x34,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Bonus Life at",
            mask: 0x02,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "10000",
                    value: 0x00,
                },
                DipChoice {
                    label: "15000",
                    value: 0x02,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Additional Bonus Life Every",
            mask: 0x40,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "20000",
                    value: 0x00,
                },
                DipChoice {
                    label: "25000",
                    value: 0x40,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Difficulty",
            mask: 0x80,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "Normal",
                    value: 0x00,
                },
                DipChoice {
                    label: "Hard",
                    value: 0x80,
                },
            ],
            conditional: &[],
        },
    ],
}];

crate::impl_dip_switches!(QbertQubesSystem, QBERTSQUBES_DIP_BANKS, board.dsw);

crate::impl_map_debug_trace!(QbertQubesSystem, board.map);

// ---------------------------------------------------------------------------
// Machine registry
// ---------------------------------------------------------------------------

crate::register_machine!(
    QbertQubesSystem,
    "qbertsqubes",
    &["qbertqub"],
    QBERTSQUBES_CONTROLS
);

// ---------------------------------------------------------------------------
// Disassembly regions
// ---------------------------------------------------------------------------
//
// The origins are where each image sits in its CPU's space, not where it sits
// in the ROM file, because that is what a relative branch in the listing
// resolves against.

// The main 8088's program ROM. `load_program_rom` puts the image at the END of
// the 0x6000-0xFFFF region, so a 32 KB ROM occupies 0x8000 upward and the reset
// vector at the top of the space is the last bytes of the file.
inventory::submit! {
    DisasmRegion {
        machine: "qbertsqubes",
        region: "main",
        cpu: DisasmCpu::I8088,
        org: 0x1_0000 - QBERTSQUBES_PROGRAM_ROM.size as u32,
        size: QBERTSQUBES_PROGRAM_ROM.size as u32,
        load: |rs| QBERTSQUBES_PROGRAM_ROM.load(rs),
    }
}

// The sound board's 6502 ROM, which the board maps at 0x6000. A15 is not
// decoded on that side, which is how the reset vector at 0xFFFC reaches the
// end of this 8 KB image.
inventory::submit! {
    DisasmRegion {
        machine: "qbertsqubes",
        region: "sound",
        cpu: DisasmCpu::M6502,
        org: 0x6000,
        size: QBERTSQUBES_SOUND_ROM.size as u32,
        load: |rs| QBERTSQUBES_SOUND_ROM.load(rs),
    }
}

// ---------------------------------------------------------------------------
// Graphics viewer regions
// ---------------------------------------------------------------------------

/// The sprite decode `gottlieb::decode_gfx` builds at load time, restated as a
/// `'static` layout for `disasm gfxview`.
///
/// The plane offsets there are computed from the ROM length (`(3 - p) * len/4 *
/// 8`); this region is a fixed 0x10000 bytes, so they are the constants below.
/// Both must describe the same decode: a divergence would show up as a viewer
/// that disagrees with the screen.
static QBERTSQUBES_SPRITE_LAYOUT: GfxLayout<'static> = GfxLayout {
    plane_offsets: &[0x60000, 0x40000, 0x20000, 0],
    x_offsets: &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    y_offsets: &[
        0, 16, 32, 48, 64, 80, 96, 112, 128, 144, 160, 176, 192, 208, 224, 240,
    ],
    char_increment: 256,
};

// Qubes has no color PROM, like Q*Bert: its palette is 16 entries of RAM
// written by the CPU, so there is nothing to hand the viewer and it falls
// back to a grayscale ramp. The shape of a sprite is readable; its colors
// are not.
inventory::submit! {
    crate::gfx_registry::GfxRegion {
        machine: "qbertsqubes",
        region: "sprites",
        count: 512, // 0x10000 bytes / 128 bytes per 16x16 4bpp sprite
        width: 16,
        height: 16,
        layout: &QBERTSQUBES_SPRITE_LAYOUT,
        load: |rs| QBERTSQUBES_SPRITE_ROM.load(rs),
        palette: None,
    }
}

inventory::submit! {
    crate::gfx_registry::GfxRegion {
        machine: "qbertsqubes",
        region: "tiles",
        count: 256, // 0x2000 bytes / 32 bytes per 8x8 4bpp tile
        width: 8,
        height: 8,
        layout: &gottlieb::GOTTLIEB_TILE_LAYOUT,
        load: |rs| QBERTSQUBES_TILE_ROM.load(rs),
        palette: None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use phosphor_core::core::BusMaster;
    use phosphor_core::core::machine::{DipSwitches, InputConfigurable, InputEvent, SaveState};

    #[test]
    fn dip_default_and_metadata() {
        let sys = QbertQubesSystem::new();
        assert_eq!(sys.dip_bank_value(0), 0x00);
        crate::assert_dip_banks_valid(sys.dip_banks(), &[sys.dip_bank_value(0)]);
    }

    #[test]
    fn set_dip_option_masks_only_its_bits() {
        let mut sys = QbertQubesSystem::new();
        // Difficulty is option 4 (mask 0x80); pick "Hard" (0x80).
        sys.set_dip_option(0, 4, 0x80);
        assert_eq!(sys.dip_bank_value(0), 0x80);
        // Bonus Life is option 2 (mask 0x02); enabling it preserves Difficulty.
        sys.set_dip_option(0, 2, 0x02);
        assert_eq!(sys.dip_bank_value(0), 0x82);
    }

    #[test]
    fn input_coin_slots_are_swapped_against_qbert() {
        let mut sys = QbertQubesSystem::new();

        // IN1 starts with service bit 6 idle high
        assert_eq!(sys.board.input_ports[0], 0x40);

        // Coin 1 lands on bit 3 here (bit 2 on Q*Bert)
        sys.handle_input(InputEvent::Button {
            id: InputId(INPUT_COIN1 as u16),
            pressed: true,
        });
        assert_eq!(sys.board.input_ports[0], 0x48);

        // Coin 2 lands on bit 2
        sys.handle_input(InputEvent::Button {
            id: InputId(INPUT_COIN2 as u16),
            pressed: true,
        });
        assert_eq!(sys.board.input_ports[0], 0x4C);
    }

    #[test]
    fn output_latch_bit4_banks_sprites_through_the_bus() {
        // The board test pins the latch; this pins the address: a $5803 write
        // with the flag set must switch the bank, and without it must not.
        let mut sys = QbertQubesSystem::new();
        sys.bus_write(BusMaster::Cpu(0), 0x5803, 0x10);
        assert_eq!(sys.board.sprite_bank, 0);

        sys.board.output_bit4_banks_sprites = true;
        sys.bus_write(BusMaster::Cpu(0), 0x5803, 0x10);
        assert_eq!(sys.board.sprite_bank, 1);
        sys.bus_write(BusMaster::Cpu(0), 0x5803, 0x00);
        assert_eq!(sys.board.sprite_bank, 0);
    }

    #[test]
    fn save_load_round_trip() {
        let mut sys = QbertQubesSystem::new();

        // Set known state
        sys.board.map.region_data_mut(gottlieb::Region::Nvram)[0x100] = 0xAA;
        sys.board.map.region_data_mut(gottlieb::Region::Ram)[0x50] = 0xBB;
        sys.board.map.region_data_mut(gottlieb::Region::VideoRam)[0x10] = 0xCC;
        sys.board.palette_ram[0] = 0x55;
        sys.board.clock = 50_000;
        sys.board.watchdog_counter = 42;
        sys.board.video_control = 1;
        sys.board.sprite_bank = 1;

        // Save
        let data = sys.save_state().expect("save_state should return Some");

        // Load into fresh system
        let mut sys2 = QbertQubesSystem::new();
        sys2.load_state(&data).unwrap();

        // Verify
        assert_eq!(
            sys2.board.map.region_data(gottlieb::Region::Nvram)[0x100],
            0xAA
        );
        assert_eq!(
            sys2.board.map.region_data(gottlieb::Region::Ram)[0x50],
            0xBB
        );
        assert_eq!(
            sys2.board.map.region_data(gottlieb::Region::VideoRam)[0x10],
            0xCC
        );
        assert_eq!(sys2.board.palette_ram[0], 0x55);
        assert_eq!(sys2.board.clock, 50_000);
        assert_eq!(sys2.board.watchdog_counter, 42);
        assert_eq!(sys2.board.video_control, 1);
        assert_eq!(sys2.board.sprite_bank, 1);
    }
}
