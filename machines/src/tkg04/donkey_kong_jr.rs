use phosphor_core::core::machine::{
    DipApplyTiming, DipChoice, DipOption, DipSwitchBank, InputControl,
};

use crate::rom_loader::{RomEntry, RomLoadError, RomRegion, RomSet};
use crate::tkg04::board::{self, MainRegion, SoundRegion, Tkg04Board};
use crate::tkg04::donkeykongjunior_sound::DkongJrDiscreteSound;
use crate::tkg04::machine::{Tkg04Game, Tkg04System};

// ---------------------------------------------------------------------------
// Donkey Kong Jr ROM definitions
// ---------------------------------------------------------------------------
// Primary definitions use the "dkongjr2" MAME set (three contiguous 8KB ROMs).
// The parent "dkongjr" set uses ROM_CONTINUE for non-contiguous loading; see
// `load_parent_program_rom()` for that fallback path.

/// Main CPU program ROMs: 24KB at 0x0000-0x5FFF (three 8KB chips).
pub static DKONGJR_PROGRAM_ROM: RomRegion = RomRegion {
    size: 0x6000,
    entries: &[
        RomEntry {
            name: "0",
            size: 0x2000,
            offset: 0x0000,
            crc32: &[0xdc1f1d12],
        },
        RomEntry {
            name: "1",
            size: 0x2000,
            offset: 0x2000,
            crc32: &[0xf1f286d0],
        },
        RomEntry {
            name: "2",
            size: 0x2000,
            offset: 0x4000,
            crc32: &[0x4cb856c4],
        },
    ],
};

/// Sound CPU ROM: 4KB at 0x0000-0x0FFF (single chip, no mirroring needed).
pub static DKONGJR_SOUND_ROM: RomRegion = RomRegion {
    size: 0x1000,
    entries: &[RomEntry {
        name: "8",
        size: 0x1000,
        offset: 0x0000,
        crc32: &[0x715da5f8],
    }],
};

/// Tile GFX: 8KB (two 4KB ROMs, one per bitplane).
pub static DKONGJR_TILE_ROM: RomRegion = RomRegion {
    size: 0x2000,
    entries: &[
        RomEntry {
            name: "9",
            size: 0x1000,
            offset: 0x0000,
            crc32: &[0x8d51aca9],
        },
        RomEntry {
            name: "10",
            size: 0x1000,
            offset: 0x1000,
            crc32: &[0x4ef64ba5],
        },
    ],
};

/// Sprite GFX: 8KB (four 2KB ROMs, same interleaved layout as DK).
pub static DKONGJR_SPRITE_ROM: RomRegion = RomRegion {
    size: 0x2000,
    entries: &[
        RomEntry {
            name: "v_7c.bin",
            size: 0x0800,
            offset: 0x0000,
            crc32: &[0xdc7f4164],
        },
        RomEntry {
            name: "v_7d.bin",
            size: 0x0800,
            offset: 0x0800,
            crc32: &[0x0ce7dcf6],
        },
        RomEntry {
            name: "v_7e.bin",
            size: 0x0800,
            offset: 0x1000,
            crc32: &[0x24d1ff17],
        },
        RomEntry {
            name: "v_7f.bin",
            size: 0x0800,
            offset: 0x1800,
            crc32: &[0x0f8c083f],
        },
    ],
};

/// Palette PROMs: c-2e (256B), c-2f (256B), v-2n (256B color codes).
pub static DKONGJR_PALETTE_PROMS: RomRegion = RomRegion {
    size: 0x0300,
    entries: &[
        RomEntry {
            name: "c-2e.bpr",
            size: 0x0100,
            offset: 0x0000,
            crc32: &[0x463dc7ad],
        },
        RomEntry {
            name: "c-2f.bpr",
            size: 0x0100,
            offset: 0x0100,
            crc32: &[0x47ba0042],
        },
        RomEntry {
            name: "v-2n.bpr",
            size: 0x0100,
            offset: 0x0200,
            crc32: &[0xdbf185bf],
        },
    ],
};

// ---------------------------------------------------------------------------
// Input button IDs (same layout as DK: 4-way joystick + jump)
// ---------------------------------------------------------------------------
pub const INPUT_P1_RIGHT: u8 = 0;
pub const INPUT_P1_LEFT: u8 = 1;
pub const INPUT_P1_UP: u8 = 2;
pub const INPUT_P1_DOWN: u8 = 3;
pub const INPUT_P1_JUMP: u8 = 4;
pub const INPUT_P1_START: u8 = 5;
pub const INPUT_P2_START: u8 = 6;
pub const INPUT_COIN: u8 = 7;
pub const INPUT_P2_RIGHT: u8 = 8;
pub const INPUT_P2_LEFT: u8 = 9;
pub const INPUT_P2_UP: u8 = 10;
pub const INPUT_P2_DOWN: u8 = 11;
pub const INPUT_P2_JUMP: u8 = 12;

// ---------------------------------------------------------------------------
// Donkey Kong Jr game wrapper
// ---------------------------------------------------------------------------

/// The Donkey Kong Junior game on the shared TKG-04 machine.
///
/// Key hardware differences from DK:
/// - 24KB program ROM (0x0000-0x5FFF) vs DK's 16KB
/// - 8KB tile ROM with gfx_bank select (256 extra tiles)
/// - 4KB sound ROM (no mirroring), no tune ROM
/// - Sound CPU MOVX reads sound latch directly (5 bits, no tune ROM banking)
/// - P2 virtual port: bit 6 from ls259.4h, bit 4 from dev_6h bit 6, XOR 0x70
/// - ls259.4h latch at 0x7C80-0x7C87 for sound/gfx control
pub struct DonkeyKongJr;

impl Tkg04Game for DonkeyKongJr {
    type Sound = DkongJrDiscreteSound;
    const MACHINE_ID: &'static str = "donkeykongjunior";
    // Identical input layout to Donkey Kong.
    const CONTROLS: &'static [InputControl] = crate::tkg04::donkey_kong::DKONG_CONTROLS;

    fn new_board() -> Tkg04Board {
        Tkg04Board::new(0x1000) // 8KB tile ROM → plane 1 at 0x1000
    }

    fn new_sound() -> DkongJrDiscreteSound {
        DkongJrDiscreteSound::new()
    }

    fn load_rom_set(board: &mut Tkg04Board, rom_set: &RomSet) -> Result<(), RomLoadError> {
        // Try "dkongjr2" contiguous layout first, then fall back to the parent
        // "dkongjr" set which uses ROM_CONTINUE (non-contiguous loading).
        let rom_data = match DKONGJR_PROGRAM_ROM.load(rom_set) {
            Ok(data) => data,
            Err(_) => load_parent_program_rom(rom_set)?,
        };
        board.main_map.load_region(MainRegion::Rom, &rom_data);

        let sound_data = DKONGJR_SOUND_ROM.load(rom_set)?;
        board.sound_map.load_region(SoundRegion::Rom, &sound_data);
        // DK Jr has no tune ROM (board.tune_rom stays zeroed)

        let tile_data = DKONGJR_TILE_ROM.load(rom_set)?;
        board.tile_rom.copy_from_slice(&tile_data);

        let sprite_data = DKONGJR_SPRITE_ROM.load(rom_set)?;
        board.sprite_rom.copy_from_slice(&sprite_data);

        let prom_data = DKONGJR_PALETTE_PROMS.load(rom_set)?;
        board.palette_prom.copy_from_slice(&prom_data[..0x200]);
        board.color_prom.copy_from_slice(&prom_data[0x200..0x300]);

        board.build_palette();
        board.decode_gfx_roms();
        Ok(())
    }

    /// IN2: DK Jr does not have the MCU line connected (bit 6 always 0).
    fn read_in2(board: &Tkg04Board) -> u8 {
        board.in2 & !0x40
    }

    fn write_port(board: &mut Tkg04Board, sound: &mut DkongJrDiscreteSound, addr: u16, data: u8) {
        let value = data & 1 != 0;
        match addr {
            // ls259.4h latch (0x7C80-0x7C87): sound/gfx control
            0x7C80..=0x7C87 => {
                let bit = (addr & 0x07) as u8;
                board.sound_control_latch_4h.write(bit, value);
                // Bit 0 of ls259.4h is also the gfx bank select
                if bit == 0 {
                    board.gfx_bank = data & 1;
                }
            }

            // 74LS259 sound control latch (dev_6h). Bits 0-2 trigger walking,
            // jump and climbing; bit 7 picks which pair of counter taps the
            // walking voice uses, so the same trigger makes two pitches. Bits
            // 3-6 reach the sound CPU rather than this circuit.
            0x7D00..=0x7D07 => sound.write_sound_bit((addr & 0x07) as u8, value),

            // ls259.5h latch (0x7D80-0x7D87). 0x7D80 is also the sound CPU
            // IRQ trigger, which the shared decode has taken.
            0x7D80 => sound.write_latch_5h_bit(0, value),

            // Bit 1 is the falling voice's enable. Unlike the other three
            // effects it is a level rather than a trigger: there is no one-shot
            // on its part of the drawing, and the game holds it for the length
            // of the fall.
            0x7D81 => sound.write_latch_5h_bit(1, value),

            _ => {}
        }
    }

    /// MOVX/`INS A,BUS`: DK Jr has no tune ROM, so it always reads the sound
    /// latch (ls174.3d, maskout 0xe0: only bits 0-4 are valid).
    fn sound_bus_read(board: &Tkg04Board, _addr: u16) -> u8 {
        board.sound_latch & 0x1F
    }

    /// The virtual P2 port (m_dev_vp2): bit 6 from ls259.4h bit 1, bit 5 from
    /// dev_6h bit 3, bit 4 from dev_6h bit 6, then XOR 0x70 (inverting bits
    /// 4, 5 and 6).
    fn sound_p2_read(board: &Tkg04Board) -> u8 {
        let mut val = board.sound_p2;
        val = (val & !0x40)
            | if board.sound_control_latch_4h.bit(1) {
                0x40
            } else {
                0x00
            };
        val = (val & !0x20)
            | if board.sound_control_latch.bit(3) {
                0x20
            } else {
                0x00
            };
        val = (val & !0x10)
            | if board.sound_control_latch.bit(6) {
                0x10
            } else {
                0x00
            };
        val ^ 0x70
    }
}

/// Donkey Kong Junior (Nintendo, 1982) on the shared TKG-04 machine.
pub type DkongJrSystem = Tkg04System<DonkeyKongJr>;

// ---------------------------------------------------------------------------
// Machine traits (MachineCore + capabilities)
// ---------------------------------------------------------------------------

// Audio comes from the game's own sound device rather than from the board, so
// the three delegation impls are spelled out instead of taken together.
crate::impl_board_renderable!(DkongJrSystem, board, board::TIMING, orientation);
crate::impl_board_audio!(DkongJrSystem, sound);
crate::impl_board_debug!(DkongJrSystem, board, board::TIMING);
/// DIP switch metadata for Donkey Kong Jr's DSW0 byte (read at 0x7D80). Same
/// layout as Donkey Kong except the Bonus Life thresholds; the option defaults
/// OR to the historical 0x80 (3 lives, 10000 bonus, 1C/1C, upright).
const DKONGJR_DIP_BANKS: &[DipSwitchBank] = &[DipSwitchBank {
    name: "DSW0",
    options: &[
        DipOption {
            name: "Lives",
            mask: 0x03,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "3",
                    value: 0x00,
                },
                DipChoice {
                    label: "4",
                    value: 0x01,
                },
                DipChoice {
                    label: "5",
                    value: 0x02,
                },
                DipChoice {
                    label: "6",
                    value: 0x03,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Bonus Life",
            mask: 0x0C,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "10000",
                    value: 0x00,
                },
                DipChoice {
                    label: "15000",
                    value: 0x04,
                },
                DipChoice {
                    label: "20000",
                    value: 0x08,
                },
                DipChoice {
                    label: "25000",
                    value: 0x0C,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Coinage",
            mask: 0x70,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "1 Coin/1 Credit",
                    value: 0x00,
                },
                DipChoice {
                    label: "2 Coins/1 Credit",
                    value: 0x10,
                },
                DipChoice {
                    label: "1 Coin/2 Credits",
                    value: 0x20,
                },
                DipChoice {
                    label: "3 Coins/1 Credit",
                    value: 0x30,
                },
                DipChoice {
                    label: "1 Coin/3 Credits",
                    value: 0x40,
                },
                DipChoice {
                    label: "4 Coins/1 Credit",
                    value: 0x50,
                },
                DipChoice {
                    label: "1 Coin/4 Credits",
                    value: 0x60,
                },
                DipChoice {
                    label: "5 Coins/1 Credit",
                    value: 0x70,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Cabinet",
            mask: 0x80,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "Cocktail",
                    value: 0x00,
                },
                DipChoice {
                    label: "Upright",
                    value: 0x80,
                },
            ],
            conditional: &[],
        },
    ],
}];

crate::impl_dip_switches!(DkongJrSystem, DKONGJR_DIP_BANKS, board.dsw0);

#[cfg(test)]
mod dip_tests {
    use super::*;
    use phosphor_core::core::machine::DipSwitches;

    #[test]
    fn dip_default_and_metadata() {
        let sys = DkongJrSystem::new();
        assert_eq!(sys.dip_bank_value(0), 0x80);
        crate::assert_dip_banks_valid(sys.dip_banks(), &[sys.dip_bank_value(0)]);
    }

    #[test]
    fn set_dip_option_masks_only_its_bits() {
        let mut sys = DkongJrSystem::new();
        // Bonus Life is option 1 (mask 0x0C); pick "25000" (0x0C).
        sys.set_dip_option(0, 1, 0x0C);
        assert_eq!(sys.dip_bank_value(0), 0x8C);
        sys.set_dip_bank_value(0, 0x55);
        assert_eq!(sys.dip_bank_value(0), 0x55);
    }
}
crate::impl_board_debug_trace!(DkongJrSystem, board);

// ---------------------------------------------------------------------------
// Parent "dkongjr" ROM set support (ROM_CONTINUE layout)
// ---------------------------------------------------------------------------

/// Load program ROMs from the parent "dkongjr" MAME set.
///
/// The parent set uses ROM_CONTINUE for non-contiguous loading:
/// - djr1-c_5b_f-2.5b (16KB, CRC 0xdea28158): first 8KB → 0x0000, next 8KB → 0x4000
/// - djr1-c_5c_f-2.5c (8KB,  CRC 0x6a9a2e6f): → 0x2000
fn load_parent_program_rom(rom_set: &RomSet) -> Result<Vec<u8>, RomLoadError> {
    const PARENT_5B_CRC: u32 = 0xdea28158;
    const PARENT_5C_CRC: u32 = 0x6a9a2e6f;

    let rom_5b = rom_set
        .find_by_crc32(PARENT_5B_CRC, 0x4000)
        .map(|(_, data)| data)
        .ok_or_else(|| RomLoadError::MissingFile("djr1-c_5b_f-2.5b".to_string()))?;
    let rom_5c = rom_set
        .find_by_crc32(PARENT_5C_CRC, 0x2000)
        .map(|(_, data)| data)
        .ok_or_else(|| RomLoadError::MissingFile("djr1-c_5c_f-2.5c".to_string()))?;

    let mut region = vec![0u8; 0x6000];
    region[0x0000..0x2000].copy_from_slice(&rom_5b[..0x2000]);
    region[0x2000..0x4000].copy_from_slice(rom_5c);
    region[0x4000..0x6000].copy_from_slice(&rom_5b[0x2000..]);
    Ok(region)
}

// ---------------------------------------------------------------------------
// Machine registry
// ---------------------------------------------------------------------------

crate::register_machine!(
    DkongJrSystem,
    "donkeykongjunior",
    &["dkongjr", "dkongjr2"],
    crate::tkg04::donkey_kong::DKONG_CONTROLS,
    former_names = &["dkongjr"]
);
