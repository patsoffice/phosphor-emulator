//! Skyhook (homebrew) on Atari System 1.
//!
//! Skyhook is a homebrew game built for Marble Madness hardware. All of the
//! shared hardware (the MC68010, the M6502 sound board, the Slapstic, the
//! EEPROM, and the tilemap + motion-object video pipeline) lives in
//! [`AtariSystem1Board`], and the machine around it is the wrapper every
//! System 1 cartridge shares (`atari::system1::machine`). This module adds only
//! Skyhook's ROM manifest and loader. The cartridge hardware is Marble's: its
//! slapstic chip (137412-103), and its 45-degree-mounted **trackball** ports at
//! `0xF20000`, which are [`MarbleTrackballs`] itself rather than a copy.
//!
//! # ROM contract (the Skyhook build emits all of these files)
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
//! * `gfx_b1_p0_lo.bin` to `gfx_b1_p3_hi.bin` and `gfx_b2_p0.bin` to
//!   `gfx_b2_p2.bin` (16384 bytes each): the tile ROMs as Marble's chips lay
//!   them out, in MAME chip order (non-inverted). Bank 1 has four planes, each
//!   a lo and a hi half; bank 2 has planes 0-2, upper half only, since the
//!   board has no bank-2 plane-3 chip. The wrapper inverts on load, like the
//!   Marble tiles. See [`SKYHOOK_TILE_ROM`] for the offsets.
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

use phosphor_core::core::machine::InputControl;

use crate::atari::system1::board::AtariSystem1Board;
use crate::atari::system1::machine::{System1, System1Cartridge, impl_system1_delegation};
use crate::atari::system1::marblemadness::{MARBLE_CONTROLS, MarbleTrackballs};
use crate::disasm_registry::{DisasmCpu, DisasmRegion};
use crate::rom_loader::{RomEntry, RomLoadError, RomRegion, RomSet};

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

/// Saucer tile bank + PROM remap. Same INVERT convention as the Marble
/// tiles: the build emits MAME-order (non-inverted) plane data and the
/// wrapper inverts on load. Gaps load as 0x00, so the invert turns them
/// to 0xFF: bank 1 covers its bank exactly, but bank 2 ships no
/// plane-3 chip, and that window would set pen bit 3 on every bank-2
/// pixel. The stock board reads no plane there, so clear it back.
pub static SKYHOOK_TILE_ROM: RomRegion = RomRegion {
    size: 0xC0000,
    entries: &[
        // Bank 1, planes 0-3, lo/hi halves (tiles 0-2047 / 2048-4095).
        RomEntry {
            name: "gfx_b1_p0_lo.bin",
            size: 0x4000,
            offset: 0x00000,
            crc32: &[],
        },
        RomEntry {
            name: "gfx_b1_p0_hi.bin",
            size: 0x4000,
            offset: 0x04000,
            crc32: &[],
        },
        RomEntry {
            name: "gfx_b1_p1_lo.bin",
            size: 0x4000,
            offset: 0x10000,
            crc32: &[],
        },
        RomEntry {
            name: "gfx_b1_p1_hi.bin",
            size: 0x4000,
            offset: 0x14000,
            crc32: &[],
        },
        RomEntry {
            name: "gfx_b1_p2_lo.bin",
            size: 0x4000,
            offset: 0x20000,
            crc32: &[],
        },
        RomEntry {
            name: "gfx_b1_p2_hi.bin",
            size: 0x4000,
            offset: 0x24000,
            crc32: &[],
        },
        RomEntry {
            name: "gfx_b1_p3_lo.bin",
            size: 0x4000,
            offset: 0x30000,
            crc32: &[],
        },
        RomEntry {
            name: "gfx_b1_p3_hi.bin",
            size: 0x4000,
            offset: 0x34000,
            crc32: &[],
        },
        // Bank 2, planes 0-2, upper half only (no plane-3 chip on the board).
        RomEntry {
            name: "gfx_b2_p0.bin",
            size: 0x4000,
            offset: 0x84000,
            crc32: &[],
        },
        RomEntry {
            name: "gfx_b2_p1.bin",
            size: 0x4000,
            offset: 0x94000,
            crc32: &[],
        },
        RomEntry {
            name: "gfx_b2_p2.bin",
            size: 0x4000,
            offset: 0xA4000,
            crc32: &[],
        },
    ],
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
// The cartridge: Skyhook's ROMs on Marble Madness cartridge hardware
// ---------------------------------------------------------------------------

/// The Skyhook cartridge: Marble's slapstic and trackball ports, and Marble's
/// control table reused whole, since Skyhook ships on the same cabinet wiring
/// (trackballs, start, coin, service). Only the ROMs are its own.
pub struct Skyhook;

impl System1Cartridge for Skyhook {
    type Ports = MarbleTrackballs;
    const MACHINE_ID: &'static str = "skyhook";
    const CONTROLS: &'static [InputControl] = MARBLE_CONTROLS;

    /// Slapstic 137412-103 and no speech: Marble Madness hardware exactly.
    fn new_board() -> AtariSystem1Board {
        AtariSystem1Board::new(103, false)
    }

    fn load_rom_set(board: &mut AtariSystem1Board, rom_set: &RomSet) -> Result<(), RomLoadError> {
        let image = load_maincpu_image(rom_set)?;
        board.load_program(&image);

        // Alpha (text/HUD) font tiles, best-effort: the game writes no text
        // yet, so a set without the Marble alpha ROM keeps the blank font
        // (all pen 0, transparent) and still boots. Drop the real dump in
        // and it applies itself with no code change.
        match crate::atari::system1::marblemadness::MARBLE_ALPHA_ROM.load(rom_set) {
            Ok(alpha) => board.load_alpha(&alpha),
            Err(RomLoadError::MissingFile(_)) => {}
            Err(other) => return Err(other),
        }

        // Saucer tile banks + PROM remap. Same INVERT convention as the
        // Marble tiles: the build emits MAME-order (non-inverted) plane data
        // and the wrapper inverts on load. The absent bank-2 plane-3 window
        // inverts to 0xFF, which would set pen bit 3 on every bank-2 pixel, so
        // it is cleared back (see [`SKYHOOK_TILE_ROM`]).
        let mut tiles = SKYHOOK_TILE_ROM.load_skip_checksums(rom_set)?;
        for b in tiles.iter_mut() {
            *b = !*b;
        }
        tiles[0xB0000..0xC0000].fill(0x00);
        let prom = SKYHOOK_PROM.load_skip_checksums(rom_set)?;
        board.load_gfx(&prom, &tiles);

        // No M6502 sound program: the game is silent and never touches the
        // sound latch, so the sound CPU stays in reset. Wire one here when
        // sound exists.
        Ok(())
    }
}

/// Skyhook (homebrew) on System 1: the shared board plus Marble's
/// trackballs, Slapstic 103, and no sound program.
pub type SkyhookSystem = System1<Skyhook>;
impl_system1_delegation!(SkyhookSystem);

// ---------------------------------------------------------------------------
// Registry + disassembly
// ---------------------------------------------------------------------------

crate::register_machine!(SkyhookSystem, "skyhook", &["skyhook"], MARBLE_CONTROLS);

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
    use crate::atari::system1::board::{self, Region, VBLANK_SCANLINE};
    use crate::atari::system1::machine::{INPUT_START1, System1Ports};
    use crate::atari::system1::marblemadness::{CTRL_P1_TRACK_X, CTRL_P1_TRACK_Y};
    use phosphor_core::core::BusMaster;
    use phosphor_core::core::machine::{
        InputConfigurable, InputEvent, InputId, MachineCore, SaveState,
    };
    use phosphor_core::cpu::m68000::M68kVariant;

    const TIMING: phosphor_core::core::TimingConfig = board::TIMING;
    const M: BusMaster = BusMaster::Cpu(0);

    /// `files` plus a blank chip for every tile ROM [`SKYHOOK_TILE_ROM`]
    /// names, so the fixture follows the ROM definitions as they change.
    fn with_tiles(files: &[(&str, &[u8])]) -> RomSet {
        let chips: Vec<(&str, Vec<u8>)> = SKYHOOK_TILE_ROM
            .entries
            .iter()
            .map(|e| (e.name, vec![0u8; e.size]))
            .collect();
        let mut all: Vec<(&str, &[u8])> = chips.iter().map(|(n, d)| (*n, d.as_slice())).collect();
        all.extend_from_slice(files);
        RomSet::from_slices(&all)
    }

    /// A minimal dev set: shim BIOS booting at $10000, a tiny game, blank
    /// saucer art. Mirrors the Skyhook build outputs (game-only dir boots:
    /// no alpha ROM needed).
    fn dev_set(bios: Vec<u8>, game: Vec<u8>) -> RomSet {
        with_tiles(&[
            ("bios.bin", &bios),
            ("game.bin", &game),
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
        let rom_set = with_tiles(&[
            ("136032.205.l13", &vec![0u8; 0x4000]),
            ("136032.206.l12", &vec![0u8; 0x4000]),
            ("bios.bin", &shim_bios()),
            ("game.bin", &tiny_game()),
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
        let rom_set = with_tiles(&[
            ("bios.bin", &shim_bios()),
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
        let rom_set = with_tiles(&[
            ("bios.bin", &shim_bios()),
            ("game.bin", &tiny_game()),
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
        sys.ports.begin_frame();
        assert_eq!(
            sys.ports.trackball.each_ref().map(|c| c.counter()),
            [246, 3, 0, 0]
        );

        // The 45-degree rotation: X port = x+y, Y port = x-y. The even read
        // latches both, so the odd read sees the same snapshot.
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
            stepped.ports.trackball[1].counter(),
            3,
            "folded on the frame's first cycle"
        );
        for _ in 1..TIMING.cycles_per_frame() {
            stepped.step_cycle();
        }
        assert_eq!(
            stepped.ports.trackball.each_ref().map(|c| c.counter()),
            whole.ports.trackball.each_ref().map(|c| c.counter())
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
