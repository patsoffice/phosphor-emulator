//! The machine around the Williams gen-1 board, shared by Joust, Robotron and
//! Sinistar.
//!
//! A game is the shared board plus what is wired to it: its ROMs, the board
//! variant it needs ([`WilliamsConfig`]), its control table, and the input
//! circuit between the controls and the PIAs. Everything else is the same for
//! every game and lives here once: the two CPUs beside the board, the frame
//! loop, reset, CMOS NVRAM, and the debug and save plumbing.
//!
//! [`Williams<G>`] is that machine, generic over the game. Each game is an
//! alias (`pub type JoustSystem = Williams<Joust>`) plus the delegation
//! macros, which write `impl Trait for $type` without generics and so are
//! called once per alias in the game's own file, where Sinistar's turned
//! monitor already makes its `Renderable` its own.
//!
//! # Inputs
//!
//! Every game applies its inputs at the same points: on construction and
//! reset, at the start of each frame, and on each input event. Joust's LS157
//! control mux is the one per-cycle circuit, since the Widget PIA's CB2 output
//! selects which player it shows; it runs through the bus view's hooks, which
//! are empty inline calls for the other games.
//!
//! The PIA input latches start at zero and the board never writes them, so
//! applying an all-released input at construction and reset is a no-op for the
//! games that did not do it before, and applying on every event makes the
//! per-cycle push Robotron's debugger path used to do redundant.
//!
//! The game traits, markers and input types are `pub` rather than
//! `pub(crate)` because a public alias names them, or the `private_bounds`
//! and `private_interfaces` lints fire. This module itself stays `pub(crate)`.

use phosphor_core::core::bus::InterruptState;
use phosphor_core::core::machine::{
    DipSwitches, InputConfigurable, InputControl, InputEvent, MachineCore, Nvram, Profilable,
    SaveState,
};
use phosphor_core::core::save_state::Saveable;
use phosphor_core::core::{Bus, BusMaster};
use phosphor_core::cpu::Cpu;
use phosphor_core::cpu::m6800::M6800;
use phosphor_core::cpu::m6809::M6809;

use crate::rom_loader::{RomLoadError, RomRegion, RomSet};
use crate::williams::{self, WilliamsBoard, WilliamsBus, WilliamsConfig, WilliamsCpus};

/// A game on the Williams gen-1 board: what it brings to the shared machine.
pub trait WilliamsGame {
    /// The game's input state and the circuit that drives it onto the PIAs.
    type Inputs: WilliamsInputs;

    /// The registry name, which is also the save-state machine id.
    const MACHINE_ID: &'static str;

    /// The control table.
    const CONTROLS: &'static [InputControl];

    /// The board variant this game needs. Fixed at construction and not part
    /// of the save state.
    const CONFIG: WilliamsConfig = WilliamsConfig::gen1_standard();

    /// The banked program ROMs, the fixed program ROMs and the sound ROM, in
    /// the order [`WilliamsBoard::load_rom_regions`] takes them.
    fn rom_regions() -> [&'static RomRegion; 3];
}

/// A game's input state, and how it reaches the board.
///
/// The hooks other than [`Self::apply`] and [`Self::handle_input`] default to
/// nothing and are called through a generic bus view, so a game without a
/// per-cycle circuit pays nothing for them.
pub trait WilliamsInputs: Saveable + Default {
    /// Drive the current inputs onto the PIA input pins. The machine also
    /// drives the ROM PIA's Port A from the board's `rom_pia_input` (coin and
    /// service switches) at the same points, so this need not.
    fn apply(&self, board: &mut WilliamsBoard);

    /// Per-cycle work, run before the board's own cycle (Joust's mux).
    #[inline]
    fn begin_cycle(&self, _board: &mut WilliamsBoard) {}

    /// Work before a CPU read reaches the board (Joust re-drives its mux
    /// ahead of a Widget PIA read).
    #[inline]
    fn before_read(&self, _board: &mut WilliamsBoard, _master: BusMaster, _addr: u16) {}

    /// Record an input event. Coin and service switches go to the board's
    /// `rom_pia_input`; the machine applies everything afterwards.
    fn handle_input(&mut self, board: &mut WilliamsBoard, event: InputEvent);
}

/// The bus the CPUs drive: the board, with the game's input hooks in front of
/// it.
pub(crate) struct WilliamsGameBus<'a, I> {
    board: &'a mut WilliamsBoard,
    inputs: &'a I,
}

impl<I: WilliamsInputs> WilliamsBus for WilliamsGameBus<'_, I> {
    #[inline]
    fn board(&mut self) -> &mut WilliamsBoard {
        self.board
    }

    #[inline]
    fn begin_cycle(&mut self) {
        self.inputs.begin_cycle(self.board);
    }
}

impl<I: WilliamsInputs> Bus for WilliamsGameBus<'_, I> {
    type Address = u16;
    type Data = u8;

    #[inline]
    fn read(&mut self, master: BusMaster, addr: u16) -> u8 {
        self.inputs.before_read(self.board, master, addr);
        self.board.bus_read(master, addr)
    }

    #[inline]
    fn write(&mut self, master: BusMaster, addr: u16, data: u8) {
        self.board.bus_write(master, addr, data);
    }

    #[inline]
    fn is_halted_for(&self, master: BusMaster) -> bool {
        self.board.bus_is_halted_for(master)
    }

    #[inline]
    fn check_interrupts(&mut self, target: BusMaster) -> InterruptState {
        self.board.bus_check_interrupts(target)
    }
}

/// The machine around one game: the M6809 and M6800 beside the board, and the
/// game's inputs.
///
/// `Renderable`, `AudioSource`, `MachineDebug` and `DebugTrace` come from the
/// delegation macros, called once per alias in the game's file.
///
/// The save layout is TLV under version 2. The per-game wrappers this
/// replaced wrote a positional body with no version byte, which begins with
/// component tag 1, so an old save's first byte is 0x01 and fails the version
/// check cleanly instead of being misread. Version 1 would have accepted it.
#[derive(phosphor_macros::BusDebug, phosphor_macros::Saveable)]
#[save_version(2)]
#[save_tlv]
pub struct Williams<G: WilliamsGame> {
    /// The CPUs are held beside the bus, not inside it, so their cycles
    /// dispatch to a concrete bus view (see [`Self::split`]).
    #[debug_cpu("M6809 Main")]
    #[save(id = 1)]
    pub cpu: M6809,
    #[debug_cpu("M6800 Sound")]
    #[save(id = 2)]
    pub sound_cpu: M6800,

    #[debug_bus]
    #[save(id = 3)]
    pub board: WilliamsBoard,

    /// The game's input state.
    #[save(id = 4)]
    pub(crate) inputs: G::Inputs,
}

impl<G: WilliamsGame> Williams<G> {
    pub fn new() -> Self {
        let mut sys = Self {
            cpu: M6809::new(),
            sound_cpu: M6800::new(),
            board: WilliamsBoard::with_config(G::CONFIG),
            inputs: G::Inputs::default(),
        };
        sys.apply_inputs();
        sys
    }

    /// Borrow the CPUs and the bus they drive as two disjoint pieces.
    ///
    /// The input state is bus state (the Widget PIA reads through it) while
    /// the CPUs are bus masters, so they sit on opposite sides of the split.
    #[inline]
    fn split(&mut self) -> (WilliamsCpus<'_>, WilliamsGameBus<'_, G::Inputs>) {
        (
            WilliamsCpus {
                main: &mut self.cpu,
                sound: &mut self.sound_cpu,
            },
            WilliamsGameBus {
                board: &mut self.board,
                inputs: &self.inputs,
            },
        )
    }

    /// Drive the game's inputs and the coin and service switches onto the
    /// PIAs.
    fn apply_inputs(&mut self) {
        self.inputs.apply(&mut self.board);
        self.board
            .rom_pia
            .set_port_a_input(self.board.rom_pia_input);
    }

    /// Main-CPU register snapshot (the CPUs live here, not on the board).
    pub fn get_cpu_state(&self) -> phosphor_core::cpu::state::M6809State {
        use phosphor_core::cpu::CpuStateTrait;
        self.cpu.snapshot()
    }

    /// Sound-CPU register snapshot.
    pub fn get_sound_cpu_state(&self) -> phosphor_core::cpu::state::M6800State {
        use phosphor_core::cpu::CpuStateTrait;
        self.sound_cpu.snapshot()
    }

    /// Read the CPU-facing bus, side effects and all.
    ///
    /// The bus is a view over the board rather than the machine itself, so
    /// tests and tools reach it through here. Distinct from the debugger's
    /// `BusDebug::peek`/`poke`, which deliberately avoid side effects.
    pub fn bus_read(&mut self, master: BusMaster, addr: u16) -> u8 {
        self.split().1.read(master, addr)
    }

    /// Write the CPU-facing bus, side effects and all. See [`Self::bus_read`].
    pub fn bus_write(&mut self, master: BusMaster, addr: u16, data: u8) {
        self.split().1.write(master, addr, data);
    }

    /// One CPU cycle. Returns a bitmask of CPUs at an instruction boundary
    /// (for the debugger, which steps instructions rather than cycles).
    pub fn step_cycle(&mut self) -> u32 {
        let (mut cpus, mut bus) = self.split();
        williams::tick(&mut cpus, &mut bus);
        WilliamsCpus::instruction_boundaries(&self.cpu, &self.sound_cpu)
    }

    /// Tick one cycle.
    pub fn tick(&mut self) {
        self.step_cycle();
    }

    /// Load the game's ROMs. Matches ROM files by CRC32 (for MAME sets under
    /// any filename) with a fallback to the name.
    pub fn load_rom_set(&mut self, rom_set: &RomSet) -> Result<(), RomLoadError> {
        // Validate the decoder PROMs (shared across gen-1 boards, not yet
        // wired into memory, but required to be present).
        williams::WILLIAMS_DECODER_PROM.load(rom_set)?;
        let [banked, program, sound] = G::rom_regions();
        self.board.load_rom_regions(rom_set, banked, program, sound)
    }
}

impl<G: WilliamsGame> Default for Williams<G> {
    fn default() -> Self {
        Self::new()
    }
}

impl<G: WilliamsGame> MachineCore for Williams<G> {
    crate::machine_core_metadata!(G::MACHINE_ID, williams::TIMING, williams::clock_tree);

    fn run_frame(&mut self) {
        self.apply_inputs();
        let (mut cpus, mut bus) = self.split();
        williams::run_frame(&mut cpus, &mut bus);
    }

    fn reset(&mut self) {
        self.board.reset();
        self.inputs = G::Inputs::default();
        self.apply_inputs();
        let (cpus, mut bus) = self.split();
        cpus.main.reset(&mut bus, BusMaster::Cpu(0));
        cpus.sound.reset(&mut bus, BusMaster::Cpu(1));
    }
}

impl<G: WilliamsGame> InputConfigurable for Williams<G> {
    fn input_controls(&self) -> &'static [InputControl] {
        G::CONTROLS
    }

    fn handle_input(&mut self, event: InputEvent) {
        self.inputs.handle_input(&mut self.board, event);
        // Applied at once, so a direct PIA read sees the new state rather
        // than waiting for the next frame.
        self.apply_inputs();
    }
}

impl<G: WilliamsGame> SaveState for Williams<G> {
    crate::machine_save_state!();
}

// The CMOS RAM is the machine's battery-backed store (high scores, settings).
impl<G: WilliamsGame> Nvram for Williams<G> {
    fn save_nvram(&self) -> Option<&[u8]> {
        Some(self.board.save_cmos())
    }

    fn load_nvram(&mut self, data: &[u8]) {
        self.board.load_cmos(data);
    }
}

// No sub-span profiling.
impl<G: WilliamsGame> Profilable for Williams<G> {}

// No DIP switches: these games keep their settings in CMOS.
impl<G: WilliamsGame> DipSwitches for Williams<G> {}
