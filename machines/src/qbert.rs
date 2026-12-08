//! Q*Bert (1982, Gottlieb) — Gottlieb System 80 (GG-III) platform.
//!
//! The game's ROMs and its control and DIP tables, on the machine Q*Bert's
//! Qubes shares (`gottlieb_machine`). This file also holds the board's `Bus`
//! implementation for the main I8088's memory map, which both games decode.

use phosphor_core::core::bus::InterruptState;
use phosphor_core::core::machine::{
    DipApplyTiming, DipChoice, DipOption, DipSwitchBank, Direction, InputControl, InputId,
    InputKind,
};
use phosphor_core::core::{Bus, BusMaster};
use phosphor_core::gfx::GfxLayout;

use crate::disasm_registry::{DisasmCpu, DisasmRegion};
use crate::gottlieb::{self, GottliebBoard};
use crate::gottlieb_machine::{
    Gottlieb, GottliebGame, GottliebRoms, INPUT_COIN1, INPUT_COIN2, INPUT_DOWN, INPUT_LEFT,
    INPUT_RIGHT, INPUT_SERVICE, INPUT_START1, INPUT_START2, INPUT_UP,
};
use crate::rom_loader::{RomEntry, RomRegion};

// ---------------------------------------------------------------------------
// ROM definitions (from MAME gottlieb.cpp — qbert parent set)
// ---------------------------------------------------------------------------

static QBERT_PROGRAM_ROM: RomRegion = RomRegion {
    size: 0x6000, // 24KB (3 × 8KB)
    entries: &[
        RomEntry {
            name: "qb-rom2.bin",
            size: 0x2000,
            offset: 0x0000,
            crc32: &[0xfe434526],
        },
        RomEntry {
            name: "qb-rom1.bin",
            size: 0x2000,
            offset: 0x2000,
            crc32: &[0x55635447],
        },
        RomEntry {
            name: "qb-rom0.bin",
            size: 0x2000,
            offset: 0x4000,
            crc32: &[0x8e318641],
        },
    ],
};

static QBERT_SOUND_ROM: RomRegion = RomRegion {
    size: 0x2000, // 8KB (2 × 2KB, loaded at end of region)
    entries: &[
        RomEntry {
            name: "qb-snd1.bin",
            size: 0x0800,
            offset: 0x1000,
            crc32: &[0x15787c07],
        },
        RomEntry {
            name: "qb-snd2.bin",
            size: 0x0800,
            offset: 0x1800,
            crc32: &[0x58437508],
        },
    ],
};

static QBERT_TILE_ROM: RomRegion = RomRegion {
    size: 0x2000, // 8KB (2 × 4KB)
    entries: &[
        RomEntry {
            name: "qb-bg0.bin",
            size: 0x1000,
            offset: 0x0000,
            crc32: &[0x7a9ba824],
        },
        RomEntry {
            name: "qb-bg1.bin",
            size: 0x1000,
            offset: 0x1000,
            crc32: &[0x22e5b891],
        },
    ],
};

static QBERT_SPRITE_ROM: RomRegion = RomRegion {
    size: 0x8000, // 32KB (4 × 8KB — one per bitplane)
    entries: &[
        RomEntry {
            name: "qb-fg3.bin",
            size: 0x2000,
            offset: 0x0000,
            crc32: &[0xdd436d3a],
        },
        RomEntry {
            name: "qb-fg2.bin",
            size: 0x2000,
            offset: 0x2000,
            crc32: &[0xf69b9483],
        },
        RomEntry {
            name: "qb-fg1.bin",
            size: 0x2000,
            offset: 0x4000,
            crc32: &[0x224e8356],
        },
        RomEntry {
            name: "qb-fg0.bin",
            size: 0x2000,
            offset: 0x6000,
            crc32: &[0x2f695b85],
        },
    ],
};

/// Votrax SC-01A internal phoneme ROM (optional — speech works only if present).
static QBERT_VOTRAX_ROM: RomRegion = RomRegion {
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

// The control ids are shared with Qubes and live in `gottlieb_machine`.

/// Typed logical controls. `InputId`s reuse the `INPUT_*` numbering; default
/// bindings mirror the legacy name-matched defaults.
const QBERT_CONTROLS: &[InputControl] = &[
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
// QbertSystem
// ---------------------------------------------------------------------------

/// The Q*Bert game on the shared Gottlieb machine: Q*Bert's ROMs (a 24 KB
/// program from $A000 and 32 KB of sprites), COIN1 on IN1 bit 2.
pub struct Qbert;

impl GottliebGame for Qbert {
    const MACHINE_ID: &'static str = "qbert";
    const CONTROLS: &'static [InputControl] = QBERT_CONTROLS;
    const COIN_BITS: [u8; 2] = [2, 3];

    fn roms() -> GottliebRoms {
        GottliebRoms {
            program: &QBERT_PROGRAM_ROM,
            sound: &QBERT_SOUND_ROM,
            votrax: &QBERT_VOTRAX_ROM,
            tiles: &QBERT_TILE_ROM,
            sprites: &QBERT_SPRITE_ROM,
        }
    }
}

/// Q*Bert (1982, Gottlieb) on the Gottlieb System 80 (GG-III) platform.
pub type QbertSystem = Gottlieb<Qbert>;

// ---------------------------------------------------------------------------
// Bus — I8088 main CPU memory map (20-bit address masked to 16-bit)
// ---------------------------------------------------------------------------

impl Bus for GottliebBoard {
    type Address = u32;
    type Data = u8;

    #[inline]
    fn read(&mut self, master: BusMaster, addr: u32) -> u8 {
        let addr16 = (addr & 0xFFFF) as u16;
        // Fast path: a backed read with nothing observing, inlined here because
        // the decode below is too large to be. It covers NVRAM, RAM, char RAM
        // and the 40 KB program ROM, which is where the instruction fetches
        // come from.
        //
        // 0x3000-0x3FFF IS EXCLUDED, and that exclusion is the whole hazard this
        // board is the worked example of. Sprite RAM and video RAM are each
        // declared as a 2 KB region but READ folded, to 256 bytes and to 1 KB,
        // so for an address above the fold the page table holds a byte the
        // decode never returns. Declaring the mirrors instead would let the
        // fast path cover them too, but it would resize both regions and their
        // save-state payloads, which is a larger change than this is worth.
        //
        // Nothing is mapped at 0x5000-0x5FFF: the palette is `palette_ram` and
        // the I/O ports are a decode, so `fast_read` declines there on its own.
        // The trace is the map's own (`impl_map_debug_trace!`), so `fast_read`
        // already tests it.
        if addr16 & 0xF000 != 0x3000
            && let Some(data) = self.map.fast_read(addr16)
        {
            return data;
        }
        let data = match addr16 {
            // NVRAM: 0x0000-0x0FFF
            0x0000..=0x0FFF => self.map.read_backing(addr16),

            // RAM: 0x1000-0x2FFF
            0x1000..=0x2FFF => self.map.read_backing(addr16),

            // Sprite RAM: 0x3000-0x37FF (256 bytes mirrored)
            0x3000..=0x37FF => {
                let offset = addr16 & 0xFF;
                self.map.read_backing(0x3000 + offset)
            }

            // Video RAM: 0x3800-0x3FFF (1KB mirrored)
            0x3800..=0x3FFF => {
                let offset = addr16 & 0x3FF;
                self.map.read_backing(0x3800 + offset)
            }

            // Char RAM: 0x4000-0x4FFF
            0x4000..=0x4FFF => self.map.read_backing(addr16),

            // Palette RAM: 0x5000-0x57FF (32 bytes mirrored)
            0x5000..=0x57FF => {
                let offset = (addr16 & 0x1F) as usize;
                self.palette_ram[offset]
            }

            // I/O ports: 0x5800-0x5FFF (3-bit decode)
            0x5800..=0x5FFF => self.io_port_read(addr16 as u8),

            // Program ROM: 0x6000-0xFFFF
            0x6000..=0xFFFF => self.map.read_backing(addr16),
        };
        self.map.watch_read(0, master, addr16, data);
        data
    }

    fn write(&mut self, master: BusMaster, addr: u32, data: u8) {
        let addr16 = (addr & 0xFFFF) as u16;
        self.map.watch_write(0, master, addr16, data);
        match addr16 {
            // NVRAM: 0x0000-0x0FFF
            0x0000..=0x0FFF => self.map.write_backing(addr16, data),

            // RAM: 0x1000-0x2FFF
            0x1000..=0x2FFF => self.map.write_backing(addr16, data),

            // Sprite RAM: 0x3000-0x37FF (256 bytes mirrored)
            0x3000..=0x37FF => {
                let offset = addr16 & 0xFF;
                self.map.write_backing(0x3000 + offset, data);
            }

            // Video RAM: 0x3800-0x3FFF (1KB mirrored)
            0x3800..=0x3FFF => {
                let offset = addr16 & 0x3FF;
                self.map.write_backing(0x3800 + offset, data);
            }

            // Char RAM: 0x4000-0x4FFF
            0x4000..=0x4FFF => {
                let offset = (addr16 - 0x4000) as usize;
                self.charram_write(offset, data);
            }

            // Palette RAM: 0x5000-0x57FF (32 bytes mirrored)
            0x5000..=0x57FF => {
                let offset = (addr16 & 0x1F) as usize;
                self.update_palette(offset, data);
            }

            // I/O ports: 0x5800-0x5FFF
            0x5800..=0x5FFF => self.io_port_write(addr16 as u8, data),

            _ => {} // ROM and unmapped: writes ignored
        }
    }

    fn is_halted_for(&self, _master: BusMaster) -> bool {
        false
    }

    /// The board's RDY1, which the 8284 turns into the 8088's READY.
    ///
    /// From the logic board drawing: RDY1 is J9 (7408) of two terms, each of
    /// which holds one RAM's accesses off while the video side owns it.
    ///
    /// - K13 (74LS32) is `/FRSEL` ORed with J13's extended horizontal blank.
    ///   Object RAM, B6's Y6 at 0x3000-0x37FF, is open to the CPU only inside
    ///   that blank, H = 254 (H15's decode) through the end of HBLANK, and
    ///   waits for it everywhere else. The rest of the line belongs to the
    ///   object scan, which is gated by `/HBLANK` and reads 64 entries at four
    ///   pixel clocks each across the 256 active clocks
    ///   (`docs/schematics/qbert-object-enable.md`). The polarity is taken from
    ///   that cadence: the label at J13's Q as read does not settle it.
    /// - J8 (74LS32) is `/BRSEL OR V3 OR /VBLANK`. The playfield RAM, B6's Y7
    ///   at 0x3800-0x3FFF, waits on the first eight lines of vertical blank.
    ///
    /// The 8284 synchronizes RDY1 to the clock, which is not modeled: the
    /// window is applied on the clock the CPU asks in. Transcribed, with what
    /// the drawing does not settle, in `docs/schematics/qbert-playfield-buffer.md`.
    fn memory_ready(&self, _master: BusMaster, addr: u32) -> bool {
        let h = self.clock % gottlieb::TIMING.cycles_per_scanline;
        let v =
            self.clock / gottlieb::TIMING.cycles_per_scanline % gottlieb::TIMING.total_scanlines;
        match addr & 0xF800 {
            0x3000 => (254..318).contains(&h),
            0x3800 => !(240..248).contains(&v),
            _ => true,
        }
    }

    fn check_interrupts(&mut self, target: BusMaster) -> InterruptState {
        match target {
            BusMaster::Cpu(0) => {
                // VBLANK NMI: asserted during blanking period (scanlines 240-255)
                let scanline = self.clock / gottlieb::TIMING.cycles_per_scanline
                    % gottlieb::TIMING.total_scanlines;
                let in_vblank = scanline >= gottlieb::VISIBLE_LINES;
                InterruptState {
                    nmi: in_vblank,
                    ..Default::default()
                }
            }
            _ => InterruptState::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Machine traits (MachineCore + capabilities)
// ---------------------------------------------------------------------------

crate::impl_board_delegation!(
    QbertSystem,
    board,
    gottlieb::TIMING,
    orientation,
    overlay_stats
);

/// DIP switch metadata for Q*bert's DSW byte (read flat at 0x5800, which the
/// Gottlieb board exposes as I/O port 0 -> `board.dsw`). Choice bits and labels
/// follow MAME's `qbert` layout; option defaults OR to the historical 0x00 the
/// board powers on with (note: this leaves Kicker Off, where MAME's factory
/// default is On). Bits 0x20/0x40/0x80 are unused.
const QBERT_DIP_BANKS: &[DipSwitchBank] = &[DipSwitchBank {
    name: "DSW",
    options: &[
        DipOption {
            name: "Demo Sounds",
            mask: 0x01,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "On",
                    value: 0x00,
                },
                DipChoice {
                    label: "Off",
                    value: 0x01,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Kicker",
            mask: 0x02,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "Off",
                    value: 0x00,
                },
                DipChoice {
                    label: "On",
                    value: 0x02,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Cabinet",
            mask: 0x04,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "Upright",
                    value: 0x00,
                },
                DipChoice {
                    label: "Cocktail",
                    value: 0x04,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Demo Mode (Cheat)",
            mask: 0x08,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "Off",
                    value: 0x00,
                },
                DipChoice {
                    label: "On",
                    value: 0x08,
                },
            ],
            conditional: &[],
        },
        DipOption {
            name: "Free Play",
            mask: 0x10,
            apply: DipApplyTiming::Immediate,
            choices: &[
                DipChoice {
                    label: "Off",
                    value: 0x00,
                },
                DipChoice {
                    label: "On",
                    value: 0x10,
                },
            ],
            conditional: &[],
        },
    ],
}];

crate::impl_dip_switches!(QbertSystem, QBERT_DIP_BANKS, board.dsw);

crate::impl_map_debug_trace!(QbertSystem, board.map);

// ---------------------------------------------------------------------------
// Machine registry
// ---------------------------------------------------------------------------

crate::register_machine!(QbertSystem, "qbert", &["qbert"], QBERT_CONTROLS);

// ---------------------------------------------------------------------------
// Disassembly regions
// ---------------------------------------------------------------------------
//
// The origins are where each image sits in its CPU's space, not where it sits
// in the ROM file, because that is what a relative branch in the listing
// resolves against.

// The main 8088's program ROM. `load_program_rom` puts the image at the END of
// the 0x6000-0xFFFF region, so a 24 KB ROM occupies 0xA000 upward and the reset
// vector at the top of the space is the last bytes of the file.
inventory::submit! {
    DisasmRegion {
        machine: "qbert",
        region: "main",
        cpu: DisasmCpu::I8088,
        org: 0x1_0000 - QBERT_PROGRAM_ROM.size as u32,
        size: QBERT_PROGRAM_ROM.size as u32,
        load: |rs| QBERT_PROGRAM_ROM.load(rs),
    }
}

// The sound board's 6502 ROM, which the board maps at 0x6000. A15 is not
// decoded on that side, which is how the reset vector at 0xFFFC reaches the
// end of this 8 KB image.
inventory::submit! {
    DisasmRegion {
        machine: "qbert",
        region: "sound",
        cpu: DisasmCpu::M6502,
        org: 0x6000,
        size: QBERT_SOUND_ROM.size as u32,
        load: |rs| QBERT_SOUND_ROM.load(rs),
    }
}

// ---------------------------------------------------------------------------
// Graphics viewer regions
// ---------------------------------------------------------------------------

/// The sprite decode `gottlieb::decode_gfx` builds at load time, restated as a
/// `'static` layout for `disasm gfxview`.
///
/// The plane offsets there are computed from the ROM length (`(3 - p) * len/4 *
/// 8`); this region is a fixed 0x8000 bytes, so they are the constants below.
/// Both must describe the same decode: a divergence would show up as a viewer
/// that disagrees with the screen.
static QBERT_SPRITE_LAYOUT: GfxLayout<'static> = GfxLayout {
    plane_offsets: &[0x30000, 0x20000, 0x10000, 0],
    x_offsets: &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    y_offsets: &[
        0, 16, 32, 48, 64, 80, 96, 112, 128, 144, 160, 176, 192, 208, 224, 240,
    ],
    char_increment: 256,
};

// Q*Bert has no color PROM: its palette is 16 entries of RAM written by the
// CPU, so there is nothing to hand the viewer and it falls back to a grayscale
// ramp. The shape of a sprite is readable; its colors are not.
inventory::submit! {
    crate::gfx_registry::GfxRegion {
        machine: "qbert",
        region: "sprites",
        count: 256, // 0x8000 bytes / 128 bytes per 16x16 4bpp sprite
        width: 16,
        height: 16,
        layout: &QBERT_SPRITE_LAYOUT,
        load: |rs| QBERT_SPRITE_ROM.load(rs),
        palette: None,
    }
}

inventory::submit! {
    crate::gfx_registry::GfxRegion {
        machine: "qbert",
        region: "tiles",
        count: 256, // 0x2000 bytes / 32 bytes per 8x8 4bpp tile
        width: 8,
        height: 8,
        layout: &gottlieb::GOTTLIEB_TILE_LAYOUT,
        load: |rs| QBERT_TILE_ROM.load(rs),
        palette: None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use phosphor_core::core::machine::{DipSwitches, InputConfigurable, InputEvent, SaveState};

    /// RDY1's two windows, at their edges. Object RAM is open to the CPU only
    /// in the extended horizontal blank, and the playfield RAM is closed only
    /// on the eight vblank lines its DMA copy runs on. Everything else is
    /// always ready.
    #[test]
    fn rdy1_holds_object_ram_outside_hblank_and_the_playfield_during_its_dma() {
        let mut board = GottliebBoard::new();
        let line = gottlieb::TIMING.cycles_per_scanline;
        let mut ready_at = |v: u64, h: u64, addr: u32| {
            board.clock = v * line + h;
            board.memory_ready(BusMaster::Cpu(0), addr)
        };

        assert!(!ready_at(100, 0, 0x3000), "object RAM, active line");
        assert!(!ready_at(100, 253, 0x30FF), "the clock before the window");
        assert!(ready_at(100, 254, 0x3000), "H15's decode opens it");
        assert!(ready_at(100, 317, 0x37FF), "and the last HBLANK clock");
        assert!(
            ready_at(245, 0, 0x3000) == ready_at(100, 0, 0x3000),
            "V plays no part"
        );

        assert!(ready_at(239, 0, 0x3800), "playfield, last visible line");
        assert!(!ready_at(240, 0, 0x3800), "the DMA's first line");
        assert!(!ready_at(247, 317, 0x3FFF), "and its last");
        assert!(ready_at(248, 0, 0x3800), "V3 set again: open");

        assert!(ready_at(244, 100, 0x4000), "char RAM is never held");
        assert!(
            !ready_at(240, 0, 0xE3800),
            "the segment E000 alias is held too"
        );
    }

    #[test]
    fn dip_default_and_metadata() {
        let sys = QbertSystem::new();
        assert_eq!(sys.dip_bank_value(0), 0x00);
        crate::assert_dip_banks_valid(sys.dip_banks(), &[sys.dip_bank_value(0)]);
    }

    #[test]
    fn declares_native_dims_and_rot270() {
        use phosphor_core::core::machine::{Orientation, Renderable};
        let sys = QbertSystem::new();
        // display_size() is the NATIVE (unrotated) framebuffer; the frontend
        // applies the declared ROT270 to present it portrait.
        assert_eq!(sys.display_size(), (256, 240));
        assert_eq!(sys.orientation(), Orientation::ROT270);
        assert!(sys.orientation().swaps_axes());
        assert_eq!(sys.display_aspect(), Some((3, 4)));
    }

    #[test]
    fn render_frame_emits_native_unrotated_rgb() {
        use phosphor_core::core::machine::Renderable;
        let mut sys = QbertSystem::new();
        // Tag a known native pixel and a palette entry, then confirm render_frame
        // writes it at the native row-major position (no baked rotation).
        //
        // The palette is sampled per scanline, so the row has to have been
        // scanned with this palette live for `render_frame` to resolve against
        // it -- that is what `begin_scanline` stands for here.
        let (nx, ny) = (5usize, 7usize);
        sys.board.palette_rgb[1] = (10, 20, 30);
        sys.board.begin_scanline(ny as u64);
        sys.board.pixel_buffer[ny * 256 + nx] = 1;
        let mut buf = vec![0u8; 256 * 240 * 3];
        sys.render_frame(&mut buf);
        let i = (ny * 256 + nx) * 3;
        assert_eq!(&buf[i..i + 3], &[10, 20, 30]);
    }

    #[test]
    fn set_dip_option_masks_only_its_bits() {
        let mut sys = QbertSystem::new();
        // Kicker is option 1 (mask 0x02); pick "On" (0x02).
        sys.set_dip_option(0, 1, 0x02);
        assert_eq!(sys.dip_bank_value(0), 0x02);
        // Free Play is option 4 (mask 0x10); enabling it preserves Kicker.
        sys.set_dip_option(0, 4, 0x10);
        assert_eq!(sys.dip_bank_value(0), 0x12);
    }

    #[test]
    fn save_load_round_trip() {
        let mut sys = QbertSystem::new();

        // Set known state
        sys.board.map.region_data_mut(gottlieb::Region::Nvram)[0x100] = 0xAA;
        sys.board.map.region_data_mut(gottlieb::Region::Ram)[0x50] = 0xBB;
        sys.board.map.region_data_mut(gottlieb::Region::VideoRam)[0x10] = 0xCC;
        sys.board.palette_ram[0] = 0x55;
        sys.board.clock = 50_000;
        sys.board.watchdog_counter = 42;
        sys.board.video_control = 1;
        sys.board.sprite_bank = 2;

        // Save
        let data = sys.save_state().expect("save_state should return Some");

        // Load into fresh system
        let mut sys2 = QbertSystem::new();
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
        assert_eq!(sys2.board.sprite_bank, 2);
    }

    #[test]
    fn input_active_high_joystick() {
        let mut sys = QbertSystem::new();

        // Initially joystick is idle (0x00)
        assert_eq!(sys.board.input_ports[3], 0x00);

        // Press right
        sys.handle_input(InputEvent::Button {
            id: InputId((INPUT_RIGHT) as u16),
            pressed: true,
        });
        assert_eq!(sys.board.input_ports[3], 0x01); // bit 0 set

        // Release right
        sys.handle_input(InputEvent::Button {
            id: InputId((INPUT_RIGHT) as u16),
            pressed: false,
        });
        assert_eq!(sys.board.input_ports[3], 0x00);

        // Press up
        sys.handle_input(InputEvent::Button {
            id: InputId((INPUT_UP) as u16),
            pressed: true,
        });
        assert_eq!(sys.board.input_ports[3], 0x04); // bit 2 set
    }

    #[test]
    fn input_coin_and_start() {
        let mut sys = QbertSystem::new();

        // IN1 starts with service bit 6 idle high
        assert_eq!(sys.board.input_ports[0], 0x40);

        // Press coin 1 (active-high, bit 2)
        sys.handle_input(InputEvent::Button {
            id: InputId((INPUT_COIN1) as u16),
            pressed: true,
        });
        assert_eq!(sys.board.input_ports[0], 0x44);

        // Press service (active-low, bit 6 → clear)
        sys.handle_input(InputEvent::Button {
            id: InputId((INPUT_SERVICE) as u16),
            pressed: true,
        });
        assert_eq!(sys.board.input_ports[0], 0x04); // bit 6 cleared

        // Release service (bit 6 → set)
        sys.handle_input(InputEvent::Button {
            id: InputId((INPUT_SERVICE) as u16),
            pressed: false,
        });
        assert_eq!(sys.board.input_ports[0], 0x44);
    }

    #[test]
    fn palette_rgb_decode() {
        let mut sys = QbertSystem::new();

        // Write palette entry 0: even byte G=0xF B=0x0, odd byte R=0xF
        sys.bus_write(BusMaster::Cpu(0), 0x5000, 0xF0); // G=15, B=0
        sys.bus_write(BusMaster::Cpu(0), 0x5001, 0x0F); // R=15

        assert_eq!(sys.board.palette_rgb[0], (255, 255, 0)); // R=255, G=255, B=0
    }

    #[test]
    fn palette_resistor_weighted() {
        let mut sys = QbertSystem::new();

        // Value 4 (0100): resistor DAC = 70, not linear 68
        sys.bus_write(BusMaster::Cpu(0), 0x5000, 0x40); // G=4, B=0
        sys.bus_write(BusMaster::Cpu(0), 0x5001, 0x04); // R=4
        assert_eq!(sys.board.palette_rgb[0], (70, 70, 0));

        // Value 12 (1100): resistor DAC = 206, not linear 204
        sys.bus_write(BusMaster::Cpu(0), 0x5002, 0xC0); // G=12, B=0
        sys.bus_write(BusMaster::Cpu(0), 0x5003, 0x0C); // R=12
        assert_eq!(sys.board.palette_rgb[1], (206, 206, 0));
    }

    #[test]
    fn palette_mirror() {
        let mut sys = QbertSystem::new();

        // Write through mirror (0x5020 maps to same as 0x5000)
        sys.bus_write(BusMaster::Cpu(0), 0x5020, 0xAB);
        assert_eq!(sys.board.palette_ram[0], 0xAB);
    }

    #[test]
    fn memory_map_ram_read_write() {
        let mut sys = QbertSystem::new();

        sys.bus_write(BusMaster::Cpu(0), 0x1000, 0x55);
        assert_eq!(sys.bus_read(BusMaster::Cpu(0), 0x1000), 0x55);
    }

    #[test]
    fn sprite_ram_mirror() {
        let mut sys = QbertSystem::new();

        sys.bus_write(BusMaster::Cpu(0), 0x3010, 0xBB);
        // Mirror: 0x3110 maps to 0x3010 (offset 0x10)
        assert_eq!(sys.bus_read(BusMaster::Cpu(0), 0x3110), 0xBB);
        assert_eq!(sys.bus_read(BusMaster::Cpu(0), 0x3210), 0xBB);
    }

    #[test]
    fn video_ram_mirror() {
        let mut sys = QbertSystem::new();

        sys.bus_write(BusMaster::Cpu(0), 0x3900, 0xCC);
        // Mirror: 0x3D00 maps to 0x3900 (offset 0x100, bit 10 don't-care)
        assert_eq!(sys.bus_read(BusMaster::Cpu(0), 0x3D00), 0xCC);
    }

    #[test]
    fn address_wraps_to_16_bit() {
        let mut sys = QbertSystem::new();

        // I8088 physical address 0x10042 should wrap to 0x0042 (NVRAM)
        sys.bus_write(BusMaster::Cpu(0), 0x10042, 0xDD);
        assert_eq!(sys.bus_read(BusMaster::Cpu(0), 0x0042), 0xDD);
    }

    /// A distinguishable byte per region offset, which must differ between
    /// offsets that are 256 apart.
    ///
    /// The obvious `(i ^ key) as u8` does not: it aliases every 256 bytes, so
    /// it cannot see a 256-byte fold, which is precisely the fold this board
    /// has. Folding the high bits back in is what makes the guard able to fail.
    fn fill(i: usize, key: u8) -> u8 {
        (i ^ (i >> 8) ^ key as usize) as u8
    }

    /// Wherever the fast path answers, it answers with what the full decode
    /// would have returned, for every address in the space.
    ///
    /// The guard that belongs on every board adopting `fast_read`. This board
    /// is the one the hazard was named for: sprite RAM and video RAM are each
    /// declared as a 2 KB region and read folded, to 256 bytes and to 1 KB, so
    /// a blanket fast path would return a byte the decode never does. The
    /// exclusion of 0x3000-0x3FFF in `read` is what makes the two agree, and
    /// this is what holds that exclusion in place: widen the fast path to cover
    /// 0x3000 and this fails at 0x3100.
    #[test]
    fn the_fast_path_never_disagrees_with_the_full_decode() {
        let mut sys = QbertSystem::new();
        for (region, key) in [
            (gottlieb::Region::Nvram, 0x5Au8),
            (gottlieb::Region::Ram, 0xA5),
            (gottlieb::Region::SpriteRam, 0x3C),
            (gottlieb::Region::VideoRam, 0xC3),
            (gottlieb::Region::CharRam, 0x69),
            (gottlieb::Region::ProgramRom, 0x96),
        ] {
            for (i, b) in sys.board.map.region_data_mut(region).iter_mut().enumerate() {
                *b = fill(i, key);
            }
        }

        let mut answered = 0usize;
        for addr in 0..=0xFFFFu16 {
            if addr & 0xF000 == 0x3000 {
                continue; // deliberately off the fast path; see `read`
            }
            if let Some(fast) = sys.board.map.fast_read(addr) {
                answered += 1;
                assert_eq!(
                    fast,
                    sys.bus_read(BusMaster::Cpu(0), u32::from(addr)),
                    "fast path disagrees at {addr:#06X}"
                );
            }
        }
        // NVRAM 0x1000 + RAM 0x2000 + char RAM 0x1000 + program ROM 0xA000.
        assert_eq!(answered, 0x1000 + 0x2000 + 0x1000 + 0xA000);
    }

    /// The excluded window is excluded for a reason: inside it the page table
    /// and the decode genuinely disagree, because the decode folds and the map
    /// does not. If this ever stops being true the fold has been replaced by a
    /// declared mirror, and the exclusion in `read` can go.
    #[test]
    fn the_folded_window_is_why_the_fast_path_skips_it() {
        let mut sys = QbertSystem::new();
        for (i, b) in sys
            .board
            .map
            .region_data_mut(gottlieb::Region::SpriteRam)
            .iter_mut()
            .enumerate()
        {
            *b = fill(i, 0x3C);
        }
        // 0x3100 folds to sprite-RAM offset 0x00; the page table holds 0x100.
        let decoded = sys.bus_read(BusMaster::Cpu(0), 0x3100);
        let paged = sys.board.map.fast_read(0x3100).expect("backed");
        assert_ne!(
            decoded, paged,
            "if these agree the fold is gone and read's exclusion is stale"
        );
    }
}
