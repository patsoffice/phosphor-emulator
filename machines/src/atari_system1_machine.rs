//! The machine around the Atari System 1 board, shared by every cartridge.
//!
//! A System 1 game is the shared motherboard plus a cartridge. The cartridge
//! brings the ROMs, the board options its circuit implies (slapstic, speech,
//! the scanline interrupt), the controls, and a few ports of its own: Marble
//! Madness's trackballs at F20000, Road Runner's joystick ADC at F40000.
//! Everything else is the same for every game and lives here once: the frame
//! loop, the work that ends a frame, reset, the start, service and coin
//! inputs, and the debug, save and NVRAM plumbing.
//!
//! [`system1_machine!`] writes one concrete wrapper per cartridge. It is a
//! macro rather than a generic `System1<C>` only because the `Saveable` and
//! `BusDebug` derives do not take type parameters yet
//! (phosphor-emulator-a5rp); everything that can be generic already is.

use phosphor_core::core::bus::InterruptState;
use phosphor_core::core::machine::{InputControl, InputEvent};
use phosphor_core::core::save_state::Saveable;
use phosphor_core::core::{Bus, Bus16, BusMaster, BusSignals};

use crate::atari_system1::{AtariSystem1Board, AtariSystem1Bus};
use crate::rom_loader::{RomLoadError, RomSet};
use crate::set_bit_active_low;

/// Start 1 (F60000 bit 0, active low). Every cartridge's control table uses
/// the same four ids for the controls the motherboard reads.
pub const INPUT_START1: u8 = 0;
/// Start 2 (F60000 bit 1, active low).
pub const INPUT_START2: u8 = 1;
/// Service / self-test switch (F60000 bit 6, active-low `PORT_SERVICE`).
pub const INPUT_SERVICE: u8 = 2;
/// Coin insert (sound port 0x1820 bit 0, active low).
pub const INPUT_COIN: u8 = 3;

/// A game cartridge: what it brings to the shared board.
pub(crate) trait System1Cartridge {
    /// The cartridge's own ports and the state behind them.
    type Ports: System1Ports;

    /// The registry name, which is also the save-state machine id.
    const MACHINE_ID: &'static str;

    /// The control table, using [`INPUT_START1`] and its siblings for the
    /// motherboard's controls.
    const CONTROLS: &'static [InputControl];

    /// The board this cartridge plugs into, configured as its circuit
    /// implies.
    fn new_board() -> AtariSystem1Board;

    /// Load the cartridge's ROMs onto the board.
    fn load_rom_set(board: &mut AtariSystem1Board, rom_set: &RomSet) -> Result<(), RomLoadError>;
}

/// A cartridge's own ports: the addresses it decodes ahead of the board, the
/// interrupt line it drives, and the controls behind them.
///
/// Every method has a do-nothing default, so a cartridge with no ports of
/// its own implements only [`Self::new`].
pub(crate) trait System1Ports: Saveable + Sized {
    /// Power-on state.
    fn new() -> Self;

    /// Back to power-on state, as part of a machine reset.
    fn reset(&mut self) {
        *self = Self::new();
    }

    /// Frame-start work, before the frame's first cycle (a trackball fold).
    /// The drive calls it at scanline 0 whether the frame is run whole or
    /// stepped by the debugger.
    fn begin_frame(&mut self) {}

    /// A word read this cartridge answers, or `None` to leave it to the board.
    fn read(
        &mut self,
        _board: &mut AtariSystem1Board,
        _master: BusMaster,
        _addr: u32,
    ) -> Option<u16> {
        None
    }

    /// A byte read this cartridge answers, or `None` to leave it to the board.
    fn read_byte(
        &mut self,
        _board: &mut AtariSystem1Board,
        _master: BusMaster,
        _addr: u32,
    ) -> Option<u8> {
        None
    }

    /// See a word write. Returns whether the board sees it too; it normally
    /// should, since the board's write path is where watchpoints fire.
    fn write(
        &mut self,
        _board: &mut AtariSystem1Board,
        _master: BusMaster,
        _addr: u32,
        _data: u16,
    ) -> bool {
        true
    }

    /// See a byte write. Returns whether the board sees it too.
    fn write_byte(
        &mut self,
        _board: &mut AtariSystem1Board,
        _master: BusMaster,
        _addr: u32,
        _data: u8,
    ) -> bool {
        true
    }

    /// Drive the board's interrupt inputs before it resolves priority.
    fn update_interrupts(&mut self, _board: &mut AtariSystem1Board) {}

    /// An input event the motherboard controls did not take.
    fn handle_input(&mut self, _event: InputEvent) {}

    /// Clear conditioned analog state (accumulated motion, a held deflection)
    /// that releasing the digital controls cannot reach.
    fn release_all(&mut self) {}
}

/// The bus the 68010 drives: the board, with the cartridge's ports decoded
/// ahead of it.
pub(crate) struct System1Bus<'a, P> {
    pub(crate) board: &'a mut AtariSystem1Board,
    pub(crate) ports: &'a mut P,
}

impl<P: System1Ports> AtariSystem1Bus for System1Bus<'_, P> {
    #[inline]
    fn board(&mut self) -> &mut AtariSystem1Board {
        self.board
    }

    #[inline]
    fn begin_frame(&mut self) {
        self.ports.begin_frame();
    }
}

impl<P: System1Ports> Bus for System1Bus<'_, P> {
    type Address = u32;
    type Data = u16;

    fn is_halted_for(&self, master: BusMaster) -> bool {
        self.board.bus_is_halted_for(master)
    }

    fn observe_bus_cycle(&mut self, master: BusMaster, addr: u32, signals: BusSignals) {
        self.board.bus_observe_cycle(master, addr, signals);
    }

    #[inline]
    fn read(&mut self, master: BusMaster, addr: u32) -> u16 {
        match self.ports.read(self.board, master, addr) {
            Some(v) => v,
            None => self.board.bus_read(master, addr),
        }
    }

    #[inline]
    fn write(&mut self, master: BusMaster, addr: u32, data: u16) {
        if self.ports.write(self.board, master, addr, data) {
            self.board.bus_write(master, addr, data);
        }
    }

    fn check_interrupts(&mut self, target: BusMaster) -> InterruptState {
        self.ports.update_interrupts(self.board);
        self.board.bus_check_interrupts(target)
    }
}

impl<P: System1Ports> Bus16 for System1Bus<'_, P> {
    #[inline]
    fn read_byte(&mut self, master: BusMaster, addr: u32) -> u8 {
        match self.ports.read_byte(self.board, master, addr) {
            Some(v) => v,
            None => self.board.bus_read_byte(master, addr),
        }
    }

    #[inline]
    fn write_byte(&mut self, master: BusMaster, addr: u32, data: u8) {
        if self.ports.write_byte(self.board, master, addr, data) {
            self.board.bus_write_byte(master, addr, data);
        }
    }
}

/// Apply an input event: the motherboard's start, service and coin controls
/// here, anything else to the cartridge's ports.
pub(crate) fn handle_input<P: System1Ports>(
    board: &mut AtariSystem1Board,
    ports: &mut P,
    event: InputEvent,
) {
    if let InputEvent::Button { id, pressed } = event {
        match id.0 {
            id if id == u16::from(INPUT_START1) => {
                return set_bit_active_low(&mut board.f60000_buttons, 0, pressed);
            }
            id if id == u16::from(INPUT_START2) => {
                return set_bit_active_low(&mut board.f60000_buttons, 1, pressed);
            }
            id if id == u16::from(INPUT_SERVICE) => {
                return set_bit_active_low(&mut board.f60000_buttons, 6, pressed);
            }
            // Coins are read on the sound board's 0x1820 port.
            id if id == u16::from(INPUT_COIN) => return board.sound.set_coin(0, pressed),
            _ => {}
        }
    }
    ports.handle_input(event);
}

/// Write the machine wrapper for one cartridge: `system1_machine!(Name,
/// Cartridge)` with optional doc comments ahead of the name.
///
/// The wrapper holds the 68010, the board and the cartridge's ports. A frame
/// stepped one cycle at a time ends on the same bytes as one run whole: the
/// ports' frame-start work runs at scanline 0 through the drive, and the
/// frame's closing work (the watchdog, the audio flush) in `end_frame`, which
/// `run_frame` and `step_cycle` both call on the cycle that ends the frame.
macro_rules! system1_machine {
    ($(#[$meta:meta])* $name:ident, $cart:ty) => {
        $(#[$meta])*
        #[derive(phosphor_macros::BusDebug, phosphor_macros::Saveable)]
        #[save_version(2)]
        #[save_tlv]
        pub struct $name {
            /// The 68010 is held beside the bus view over the board.
            #[debug_cpu("M68010")]
            #[save(id = 1)]
            pub cpu: phosphor_core::cpu::m68000::M68000,

            #[debug_bus]
            #[save(id = 2)]
            pub board: $crate::atari_system1::AtariSystem1Board,

            /// The cartridge's own ports.
            #[save(id = 3)]
            pub(crate) ports:
                <$cart as $crate::atari_system1_machine::System1Cartridge>::Ports,
        }

        impl $name {
            pub fn new() -> Self {
                Self {
                    cpu: $crate::atari_system1::AtariSystem1Board::new_cpu(),
                    board: <$cart as $crate::atari_system1_machine::System1Cartridge>::new_board(),
                    ports: <<$cart as $crate::atari_system1_machine::System1Cartridge>::Ports
                        as $crate::atari_system1_machine::System1Ports>::new(),
                }
            }

            pub fn load_rom_set(
                &mut self,
                rom_set: &$crate::rom_loader::RomSet,
            ) -> Result<(), $crate::rom_loader::RomLoadError> {
                <$cart as $crate::atari_system1_machine::System1Cartridge>::load_rom_set(
                    &mut self.board,
                    rom_set,
                )
            }

            /// Borrow the CPU and the bus it drives as two disjoint pieces.
            #[inline]
            fn split(
                &mut self,
            ) -> (
                &mut phosphor_core::cpu::m68000::M68000,
                $crate::atari_system1_machine::System1Bus<
                    '_,
                    <$cart as $crate::atari_system1_machine::System1Cartridge>::Ports,
                >,
            ) {
                (
                    &mut self.cpu,
                    $crate::atari_system1_machine::System1Bus {
                        board: &mut self.board,
                        ports: &mut self.ports,
                    },
                )
            }

            /// One CPU cycle, returning the instruction-boundary mask the
            /// debugger steps instructions with: bit 0 the 68010, bit 1 the
            /// sound board's 6502. The cycle that ends a frame also ends it
            /// here, exactly as `run_frame` does.
            pub fn step_cycle(&mut self) -> u32 {
                let (cpu, mut bus) = self.split();
                $crate::atari_system1::tick(cpu, &mut bus);
                let mask = $crate::atari_system1::AtariSystem1Board::instruction_boundaries(
                    &self.cpu,
                    &self.board.sound,
                );
                if self.board.at_frame_start() {
                    self.end_frame();
                }
                mask
            }

            /// The work that closes a frame: the watchdog counts the VBLANK
            /// and may reset the machine, and the frame's audio is flushed.
            fn end_frame(&mut self) {
                // System 1 reboots after 8 VBLANKs without a strobe to 0x880001.
                if self.board.advance_watchdog() {
                    phosphor_core::core::machine::MachineCore::reset(self);
                }
                self.board.end_frame_audio();
            }

            /// Read the CPU-facing bus, side effects and all. Distinct from
            /// the debugger's `BusDebug::peek`/`poke`, which avoid side
            /// effects.
            pub fn bus_read(&mut self, master: phosphor_core::core::BusMaster, addr: u32) -> u16 {
                phosphor_core::core::Bus::read(&mut self.split().1, master, addr)
            }

            /// Write the CPU-facing bus, side effects and all. See
            /// [`Self::bus_read`].
            pub fn bus_write(
                &mut self,
                master: phosphor_core::core::BusMaster,
                addr: u32,
                data: u16,
            ) {
                phosphor_core::core::Bus::write(&mut self.split().1, master, addr, data);
            }

            // -- Bring-up diagnostics (forwarded to the board) ---------------

            pub fn get_cpu_state(&self) -> phosphor_core::cpu::state::M68000State {
                use phosphor_core::cpu::CpuStateTrait;
                self.cpu.snapshot()
            }

            pub fn clock(&self) -> u64 {
                self.board.clock()
            }

            pub fn sound_debug(&self) -> (bool, u64, bool, bool) {
                self.board.sound_debug()
            }

            pub fn eeprom_debug(&self) -> (usize, u64) {
                self.board.eeprom_debug()
            }

            pub fn video_ram_stats(&self) -> (usize, usize, usize) {
                self.board.video_ram_stats()
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        // Renderable and AudioSource delegate to the board (24-bit,
        // 16-bit-data bus). MachineDebug is written out because it also
        // hands debuggers the board's video description.
        $crate::impl_board_renderable!($name, board, $crate::atari_system1::TIMING);
        $crate::impl_board_audio!($name, board);

        impl phosphor_core::core::machine::MachineDebug for $name {
            fn debug_bus(&self) -> Option<&dyn phosphor_core::core::debug::BusDebug> {
                Some(self)
            }
            fn debug_bus_mut(&mut self) -> Option<&mut dyn phosphor_core::core::debug::BusDebug> {
                Some(self)
            }
            fn cycles_per_frame(&self) -> u64 {
                $crate::atari_system1::TIMING.cycles_per_frame()
            }
            fn debug_tick(&mut self) -> u32 {
                self.step_cycle()
            }
            fn debug_video(
                &self,
            ) -> Option<&dyn phosphor_core::core::debug_video::VideoDebug> {
                Some(&self.board)
            }
        }

        impl phosphor_core::core::machine::MachineCore for $name {
            $crate::machine_core_metadata!(
                <$cart as $crate::atari_system1_machine::System1Cartridge>::MACHINE_ID,
                $crate::atari_system1::TIMING,
                $crate::atari_system1::clock_tree
            );

            fn run_frame(&mut self) {
                {
                    let (cpu, mut bus) = self.split();
                    $crate::atari_system1::run_frame(cpu, &mut bus);
                }
                self.end_frame();
            }

            fn reset(&mut self) {
                self.board.reset();
                $crate::atari_system1_machine::System1Ports::reset(&mut self.ports);
                let (cpu, mut bus) = self.split();
                phosphor_core::cpu::Cpu::reset(cpu, &mut bus, phosphor_core::core::BusMaster::Cpu(0));
            }
        }

        impl phosphor_core::core::machine::InputConfigurable for $name {
            fn input_controls(&self) -> &'static [phosphor_core::core::machine::InputControl] {
                <$cart as $crate::atari_system1_machine::System1Cartridge>::CONTROLS
            }

            fn handle_input(&mut self, event: phosphor_core::core::machine::InputEvent) {
                $crate::atari_system1_machine::handle_input(&mut self.board, &mut self.ports, event);
            }

            /// Also clears conditioned analog state: the digital releases
            /// cannot reach accumulated motion or a held deflection.
            fn release_all_inputs(&mut self) {
                phosphor_core::core::machine::release_all_controls(self);
                $crate::atari_system1_machine::System1Ports::release_all(&mut self.ports);
            }
        }

        // `machine_save_state!` calls `MachineCore` methods by name, so it
        // needs the trait in scope; the block keeps the import out of the
        // cartridge's module.
        const _: () = {
            use phosphor_core::core::machine::MachineCore;
            impl phosphor_core::core::machine::SaveState for $name {
                $crate::machine_save_state!();
            }
        };

        // The 2804 EEPROM is the machine's battery-backed store; the frontend
        // persists it through the Nvram trait (high scores, config, the boot
        // game-id byte).
        impl phosphor_core::core::machine::Nvram for $name {
            fn save_nvram(&self) -> Option<&[u8]> {
                Some(self.board.nvram())
            }

            fn load_nvram(&mut self, data: &[u8]) {
                self.board.load_nvram(data);
            }
        }

        // No sub-span profiling.
        impl phosphor_core::core::machine::Profilable for $name {}
        $crate::impl_map_debug_trace!($name, board.map);

        // No System 1 game has operator DIP switches: coinage and game options
        // live in the EEPROM and the sound-board config.
        impl phosphor_core::core::machine::DipSwitches for $name {}
    };
}
pub(crate) use system1_machine;
