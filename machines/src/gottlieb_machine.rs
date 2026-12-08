//! The machine around the Gottlieb GG-III board, shared by Q*Bert and Q*Bert's
//! Qubes.
//!
//! The two games are the same board with different ROMs. What differs is
//! small and declared by [`GottliebGame`]: the ROM tables, whether the $5803
//! output latch banks the sprites from bit 4 (Qubes), which IN1 bit each coin
//! slot drives (swapped on Qubes), the machine id, the control table and the
//! DIP table. Everything else lives here once: the I8088 beside the board, the
//! profiled frame loop, reset, input wiring, the gfx sheets, NVRAM and the save
//! and debug plumbing.
//!
//! [`Gottlieb<G>`] carries its game only as a `PhantomData`, which writes
//! nothing to a save state and takes no component tag, so its save layout is
//! byte for byte the `{ cpu, board }` the per-game wrappers wrote and their
//! saves still load.
//!
//! Each game is an alias (`pub type QbertSystem = Gottlieb<Qbert>`) plus the
//! delegation, DIP and trace macros, which write `impl Trait for $type`
//! without generics and so are called once per alias in the game's file.
//!
//! The game trait and markers are `pub` rather than `pub(crate)` because a
//! public alias names them, or the `private_bounds` and `private_interfaces`
//! lints fire. This module itself stays `pub(crate)`.

use std::marker::PhantomData;
use std::time::Instant;

use phosphor_core::core::machine::{
    InputConfigurable, InputControl, InputEvent, MachineCore, Nvram, Profilable, ProfileSpan,
    SaveState,
};
use phosphor_core::core::{Bus, BusMaster};
use phosphor_core::cpu::Cpu;
use phosphor_core::cpu::i8088::I8088;

use crate::gottlieb::{self, GottliebBoard};
use crate::rom_loader::{RomLoadError, RomRegion, RomSet};
use crate::{set_bit_active_high, set_bit_active_low};

// Control ids, shared by both games' control tables.
pub(crate) const INPUT_START1: u8 = 0;
pub(crate) const INPUT_START2: u8 = 1;
pub(crate) const INPUT_COIN1: u8 = 2;
pub(crate) const INPUT_COIN2: u8 = 3;
pub(crate) const INPUT_SERVICE: u8 = 4;
// Joystick (diagonal, mapped to 4 directions)
pub(crate) const INPUT_RIGHT: u8 = 10;
pub(crate) const INPUT_LEFT: u8 = 11;
pub(crate) const INPUT_UP: u8 = 12;
pub(crate) const INPUT_DOWN: u8 = 13;

/// IN1's idle value: the service switch (bit 6) is active low.
const IN1_IDLE: u8 = 0x40;

/// A game's ROM regions.
pub struct GottliebRoms {
    /// The I8088 program, loaded at the end of 0x6000-0xFFFF.
    pub program: &'static RomRegion,
    /// The sound board's 6502 program.
    pub sound: &'static RomRegion,
    /// The Votrax SC-01A phoneme ROM. Optional: speech is silent without it.
    pub votrax: &'static RomRegion,
    pub tiles: &'static RomRegion,
    pub sprites: &'static RomRegion,
}

/// A game on the Gottlieb GG-III board: what it brings to the shared machine.
pub trait GottliebGame {
    /// The registry name, which is also the save-state machine id.
    const MACHINE_ID: &'static str;

    /// The control table, using [`INPUT_START1`] and its siblings.
    const CONTROLS: &'static [InputControl];

    /// The IN1 bits the two coin slots drive (Q*Bert: 2 and 3).
    const COIN_BITS: [u8; 2];

    /// Whether the $5803 output latch banks the sprites from bit 4.
    const OUTPUT_BIT4_BANKS_SPRITES: bool = false;

    fn roms() -> GottliebRoms;
}

/// The machine around one game: the I8088 beside the board.
///
/// `Renderable`, `AudioSource`, `MachineDebug`, `DipSwitches` and
/// `DebugTrace` come from the macros, called once per alias in the game's
/// file.
#[derive(phosphor_macros::Saveable, phosphor_macros::BusDebug)]
pub struct Gottlieb<G: GottliebGame> {
    /// The 8088 is held beside the board, which is its bus.
    #[debug_cpu("I8088 Main")]
    pub cpu: I8088,

    #[debug_bus]
    pub board: GottliebBoard,

    /// The game, which is a type and holds no state.
    game: PhantomData<G>,
}

impl<G: GottliebGame> Gottlieb<G> {
    pub fn new() -> Self {
        let mut board = GottliebBoard::new();
        board.input_ports[0] = IN1_IDLE;
        Self {
            cpu: I8088::new(),
            board,
            game: PhantomData,
        }
    }

    /// One CPU cycle, returning the instruction-boundary mask the debugger
    /// steps instructions with: bit 0 the I8088, bit 1 the sound board's 6502.
    pub fn step_cycle(&mut self) -> u32 {
        gottlieb::tick(&mut self.cpu, &mut self.board);
        self.board.instruction_boundaries(&self.cpu)
    }

    /// Read the CPU-facing bus, side effects and all. Distinct from the
    /// debugger's `BusDebug::peek`/`poke`, which avoid side effects.
    pub fn bus_read(&mut self, master: BusMaster, addr: u32) -> u8 {
        Bus::read(&mut self.board, master, addr)
    }

    /// Write the CPU-facing bus, side effects and all. See [`Self::bus_read`].
    pub fn bus_write(&mut self, master: BusMaster, addr: u32, data: u8) {
        Bus::write(&mut self.board, master, addr, data);
    }

    pub fn load_rom_set(&mut self, rom_set: &RomSet) -> Result<(), RomLoadError> {
        let roms = G::roms();

        // Program ROM, loaded at the end of the 0x6000-0xFFFF region.
        let prog_data = roms.program.load(rom_set)?;
        self.board.load_program_rom(&prog_data);

        // Sound ROM, loaded into the sound board.
        let sound_data = roms.sound.load(rom_set)?;
        self.board.load_sound_rom(&sound_data);

        // Votrax SC-01A phoneme ROM (optional; speech disabled if missing).
        if let Ok(votrax_data) = roms.votrax.load(rom_set) {
            self.board.load_votrax_rom(&votrax_data);
        }

        // GFX ROMs.
        let tile_data = roms.tiles.load(rom_set)?;
        let sprite_data = roms.sprites.load(rom_set)?;
        self.board.decode_gfx(&tile_data, &sprite_data);

        // Both games use ROM tiles for all codes (init_romtiles).
        self.board.gfxcharlo = true;
        self.board.gfxcharhi = true;

        self.board.output_bit4_banks_sprites = G::OUTPUT_BIT4_BANKS_SPRITES;

        self.board.input_ports[0] = IN1_IDLE;

        Ok(())
    }

    /// The live clock domains, under the FPS counter.
    ///
    /// This is the board whose speech clock is a VCO the game steers at
    /// runtime, so its rates are the ones actually worth watching move rather
    /// than reading once out of a constructor.
    pub(crate) fn overlay_stats_impl(&self) -> Option<String> {
        Some(self.board.clock_summary())
    }
}

impl<G: GottliebGame> Default for Gottlieb<G> {
    fn default() -> Self {
        Self::new()
    }
}

impl<G: GottliebGame> InputConfigurable for Gottlieb<G> {
    fn input_controls(&self) -> &'static [InputControl] {
        G::CONTROLS
    }

    fn handle_input(&mut self, event: InputEvent) {
        let InputEvent::Button { id, pressed } = event else {
            return;
        };
        let [coin1, coin2] = G::COIN_BITS;
        let in1 = &mut self.board.input_ports[0];
        match id.0 as u8 {
            // IN1: start/coin (active-high, bits 0-3; service active-low, bit 6)
            INPUT_START1 => set_bit_active_high(in1, 0, pressed),
            INPUT_START2 => set_bit_active_high(in1, 1, pressed),
            INPUT_COIN1 => set_bit_active_high(in1, coin1, pressed),
            INPUT_COIN2 => set_bit_active_high(in1, coin2, pressed),
            // Active-LOW: clear on press, set on release
            INPUT_SERVICE => set_bit_active_low(in1, 6, pressed),
            // IN4: joystick (active-high, bits 0-3)
            INPUT_RIGHT => set_bit_active_high(&mut self.board.input_ports[3], 0, pressed),
            INPUT_LEFT => set_bit_active_high(&mut self.board.input_ports[3], 1, pressed),
            INPUT_UP => set_bit_active_high(&mut self.board.input_ports[3], 2, pressed),
            INPUT_DOWN => set_bit_active_high(&mut self.board.input_ports[3], 3, pressed),
            _ => {}
        }
    }
}

impl<G: GottliebGame> MachineCore for Gottlieb<G> {
    crate::machine_core_metadata!(G::MACHINE_ID, gottlieb::TIMING, gottlieb::clock_tree);

    fn gfx_sheets(&self) -> Vec<phosphor_core::core::machine::GfxSheet<'_>> {
        use phosphor_core::core::machine::GfxSheet;
        vec![
            GfxSheet {
                name: "tiles",
                cache: &self.board.tile_rom_cache,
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
        let t0 = self.board.profiling.then(Instant::now);

        // The board renders on the frame's last cycle inside `tick`, so the
        // single render site is shared with the debugger's `debug_tick` path.
        gottlieb::run_frame(&mut self.cpu, &mut self.board);

        if let Some(t0) = t0 {
            // The render now runs inside the loop, so split it back out of the
            // total using the duration the board recorded.
            let total = t0.elapsed();
            let gfx = self.board.last_render;
            self.board.profile_spans.clear();
            self.board.profile_spans.push(ProfileSpan {
                name: "cpu",
                duration: total.saturating_sub(gfx),
            });
            self.board.profile_spans.push(ProfileSpan {
                name: "gfx",
                duration: gfx,
            });
        }
    }

    fn reset(&mut self) {
        self.board.reset_board();
        self.cpu.reset(&mut self.board, BusMaster::Cpu(0));
        // Re-initialize IN1 idle state
        self.board.input_ports[0] = IN1_IDLE;
    }
}

impl<G: GottliebGame> SaveState for Gottlieb<G> {
    crate::machine_save_state!();
}

impl<G: GottliebGame> Nvram for Gottlieb<G> {
    fn save_nvram(&self) -> Option<&[u8]> {
        Some(self.board.map.region_data(gottlieb::Region::Nvram))
    }

    fn load_nvram(&mut self, data: &[u8]) {
        let nvram = self.board.map.region_data_mut(gottlieb::Region::Nvram);
        let len = data.len().min(nvram.len());
        nvram[..len].copy_from_slice(&data[..len]);
    }
}

impl<G: GottliebGame> Profilable for Gottlieb<G> {
    fn set_profiling(&mut self, enabled: bool) {
        self.board.profiling = enabled;
    }

    fn frame_profile_spans(&self) -> &[ProfileSpan] {
        &self.board.profile_spans
    }
}
