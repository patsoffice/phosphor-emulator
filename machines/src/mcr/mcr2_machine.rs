//! The machine around one MCR II game: the Z80, the board, and the game's
//! inputs.
//!
//! Games on the Super CPU 90010 differ only in what is wired to it: their ROMs,
//! their control table, their option switches and, for a game with a spinner or
//! a trackball, a little input state of its own. Everything else is the board,
//! so the wrapper is one generic type over [`Mcr2Game`] with a `pub type` alias
//! per game (`pub type TronSystem = Mcr2<Tron>`) plus the delegation macros,
//! called once per alias in the game's own file.
//!
//! The bus needs no game hooks, unlike the Williams machine this is modeled on.
//! `impl Bus for Mcr2Board` in [`crate::mcr::mcr2`] is the whole map, because the
//! only thing a game personalizes is the Super Sound I/O's custom input and
//! output callbacks and no game on this board installs any. A game that does
//! need one, Discs of Tron being the near one, wants a hook on the board rather
//! than a second copy of the map.

use phosphor_core::core::BusMaster;
use phosphor_core::core::machine::{
    DipSwitchBank, DipSwitches, InputConfigurable, InputControl, InputEvent, MachineCore, Nvram,
    Profilable, SaveState,
};
use phosphor_core::cpu::Cpu;
use phosphor_core::cpu::z80::Z80;
use phosphor_core::prelude::Saveable;

use crate::mcr::mcr2::{self, Mcr2Board};
use crate::rom_loader::{RomLoadError, RomSet};

/// A game on the MCR II board: what it brings to the shared machine.
pub trait Mcr2Game {
    /// The game's input state and how it reaches the Super Sound I/O ports.
    type Inputs: Mcr2Inputs;

    /// The registry name, which is also the save-state machine id.
    const MACHINE_ID: &'static str;

    /// The control table.
    const CONTROLS: &'static [InputControl];

    /// The option switches, as banks over the same SSIO input port 3.
    const DIP_BANKS: &'static [DipSwitchBank];

    /// IP3's power-on byte: the DIP at B3, as the switches sit when the game
    /// has never been configured.
    const IP3_POWER_ON: u8;

    /// The byte the sound CPU reads at `0xF000`, which is the Sound I/O
    /// board's own diagnostic switches rather than anything the game reads.
    const SSIO_DIP: u8 = 0x81;

    /// Install the game's ROMs on the board.
    fn load_rom_set(board: &mut Mcr2Board, rom_set: &RomSet) -> Result<(), RomLoadError>;
}

/// A game's input state, and how it reaches the board.
///
/// A game whose controls are all switches keeps no state: it writes each event
/// straight onto an SSIO input port and leaves [`Self::begin_frame`] alone. A
/// game with a spinner accumulates relative motion and drives the port once per
/// frame, because the byte the game reads is a position rather than an event.
pub trait Mcr2Inputs: Saveable + Default {
    /// Record an input event.
    fn handle_input(&mut self, board: &mut Mcr2Board, event: InputEvent);

    /// Drive accumulated analog motion onto the SSIO input ports, once per
    /// frame, before the frame runs.
    #[inline]
    fn begin_frame(&mut self, _board: &mut Mcr2Board) {}
}

/// The machine: a Z80 beside the board it drives, plus the game's inputs.
///
/// `Renderable`, `AudioSource`, `MachineDebug` and `DebugTrace` come from the
/// delegation macros, called once per alias in the game's file.
///
/// The save layout is TLV under version 2. The per-game wrapper this replaced
/// wrote a positional body with no version byte, which begins with component
/// tag 1, so an old save's first byte is `0x01` and fails the version check
/// cleanly instead of being misread. Version 1 would have accepted it.
#[derive(phosphor_macros::BusDebug, phosphor_macros::Saveable)]
#[save_version(2)]
#[save_tlv]
pub struct Mcr2<G: Mcr2Game> {
    /// The Z80 is held beside the board, which is its bus, so its cycles
    /// dispatch at a concrete type.
    #[debug_cpu("Z80 Main")]
    #[save(id = 1)]
    pub cpu: Z80,

    #[debug_bus]
    #[save(id = 2)]
    pub board: Mcr2Board,

    /// The game's input state.
    #[save(id = 3, default)]
    pub(crate) inputs: G::Inputs,
}

impl<G: Mcr2Game> Mcr2<G> {
    pub fn new() -> Self {
        let mut sys = Self {
            cpu: Z80::new(),
            board: Mcr2Board::new(),
            inputs: G::Inputs::default(),
        };
        // Switch positions are set here, once, and not on reset: a switch keeps
        // its position through a reset on the board, and the frontend's saved
        // DIP settings are applied after construction.
        sys.board.ssio.set_input_port(3, G::IP3_POWER_ON);
        sys.board.ssio.set_dip_switches(G::SSIO_DIP);
        sys
    }

    /// One CPU cycle. Returns 1 at an instruction boundary (for the debugger,
    /// which steps instructions rather than cycles).
    pub fn step_cycle(&mut self) -> u32 {
        mcr2::tick(&mut self.cpu, &mut self.board);
        Mcr2Board::instruction_boundaries(&self.cpu)
    }

    /// Read the CPU-facing bus, side effects and all. Distinct from the
    /// debugger's `BusDebug::peek`/`poke`, which avoid side effects.
    pub fn bus_read(&mut self, master: BusMaster, addr: u16) -> u8 {
        phosphor_core::core::Bus::read(&mut self.board, master, addr)
    }

    /// Write the CPU-facing bus, side effects and all. See [`Self::bus_read`].
    pub fn bus_write(&mut self, master: BusMaster, addr: u16, data: u8) {
        phosphor_core::core::Bus::write(&mut self.board, master, addr, data);
    }

    pub(crate) fn overlay_stats_impl(&self) -> Option<String> {
        let total = mcr2::TILE_ROWS * mcr2::TILE_COLS;
        Some(format!(
            "tile dirty: {}/{}",
            self.board.tiles_redrawn, total
        ))
    }

    pub fn load_rom_set(&mut self, rom_set: &RomSet) -> Result<(), RomLoadError> {
        G::load_rom_set(&mut self.board, rom_set)
    }
}

impl<G: Mcr2Game> Default for Mcr2<G> {
    fn default() -> Self {
        Self::new()
    }
}

impl<G: Mcr2Game> InputConfigurable for Mcr2<G> {
    fn input_controls(&self) -> &'static [InputControl] {
        G::CONTROLS
    }

    fn handle_input(&mut self, event: InputEvent) {
        self.inputs.handle_input(&mut self.board, event);
    }
}

impl<G: Mcr2Game> MachineCore for Mcr2<G> {
    crate::machine_core_metadata!(G::MACHINE_ID, mcr2::TIMING, mcr2::clock_tree);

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
        self.inputs.begin_frame(&mut self.board);
        // The board renders on the frame's last cycle inside `tick`, so the
        // single render site is shared with the debugger's `debug_tick` path.
        mcr2::run_frame(&mut self.cpu, &mut self.board);
    }

    fn reset(&mut self) {
        self.board.reset_board();
        self.cpu.reset(&mut self.board, BusMaster::Cpu(0));
        // IP3 and the SSIO switch byte are switch positions and are left as
        // they are: see `new`.
    }
}

impl<G: Mcr2Game> SaveState for Mcr2<G> {
    crate::machine_save_state!();
}

impl<G: Mcr2Game> Nvram for Mcr2<G> {
    fn save_nvram(&self) -> Option<&[u8]> {
        Some(self.board.map.region_data(mcr2::Region::Nvram))
    }

    fn load_nvram(&mut self, data: &[u8]) {
        let nvram = self.board.map.region_data_mut(mcr2::Region::Nvram);
        let len = data.len().min(nvram.len());
        nvram[..len].copy_from_slice(&data[..len]);
    }
}

impl<G: Mcr2Game> Profilable for Mcr2<G> {}

/// Bank 0 is the DIP at B3, which the sound board presents as SSIO input port
/// 3. Every game on this board reads its switches there, so only the bank table
/// is per-game.
impl<G: Mcr2Game> DipSwitches for Mcr2<G> {
    fn dip_banks(&self) -> &'static [DipSwitchBank] {
        G::DIP_BANKS
    }

    fn dip_bank_value(&self, bank: usize) -> u8 {
        match bank {
            0 => self.board.ssio.input_port(3),
            _ => 0,
        }
    }

    fn set_dip_bank_value(&mut self, bank: usize, value: u8) {
        if bank == 0 {
            self.board.ssio.set_input_port(3, value);
        }
    }
}
