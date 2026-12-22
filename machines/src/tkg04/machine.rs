//! The machine around Nintendo's TKG-04 board, shared by Donkey Kong and
//! Donkey Kong Jr.
//!
//! The two games decode the same main-CPU map (ROM, RAM, sprite and video
//! pages, the 8257 DMA window, the input ports and most of the output
//! latches) and drive the same sound CPU. What differs is declared by
//! [`Tkg04Game`]: the discrete sound circuit, the ROM loading, and four corners
//! of the I/O decode.
//!
//! - IN2 bit 6: Donkey Kong reports the sound CPU's status there; Jr. leaves
//!   it unconnected.
//! - The output ports beyond the shared ones: which bits of the 74LS259 sound
//!   latch reach the effect circuit, and Jr.'s ls259.4h (with the graphics bank
//!   on bit 0) and ls259.5h (the falling voice) latches.
//! - The sound CPU's MOVX/`INS A,BUS` read: Donkey Kong's tune ROM banked from
//!   P2, or Jr.'s five-bit command latch.
//! - The sound CPU's virtual P2 port, which each game assembles from different
//!   latch bits.
//!
//! [`Tkg04System<G>`] is the machine, generic over the game. Each game is an
//! alias (`pub type DkongSystem = Tkg04System<DonkeyKong>`) plus the
//! delegation, DIP and trace macros, which write `impl Trait for $type`
//! without generics and so are called once per alias in the game's file. The
//! save layout is the `{ cpu, sound_cpu, board, sound }` the per-game wrappers
//! wrote, so their saves still load.
//!
//! The game trait and markers are `pub` rather than `pub(crate)` because a
//! public alias names them, or the `private_bounds` and `private_interfaces`
//! lints fire. This module itself stays `pub(crate)`.

use phosphor_core::core::bus::InterruptState;
use phosphor_core::core::machine::{
    InputConfigurable, InputControl, InputEvent, MachineCore, Nvram, Profilable, SaveState,
};
use phosphor_core::core::{Bus, BusMaster};
use phosphor_core::cpu::Cpu;
use phosphor_core::cpu::i8035::I8035;
use phosphor_core::cpu::z80::Z80;
use phosphor_core::device::Device;

use crate::rom_loader::{RomLoadError, RomSet};
use crate::set_bit_active_high;
use crate::tkg04::board::{self, MainRegion, Tkg04Board, Tkg04Bus, Tkg04Cpus, Tkg04Sound};
use crate::tkg04::donkey_kong::{
    INPUT_COIN, INPUT_P1_DOWN, INPUT_P1_JUMP, INPUT_P1_LEFT, INPUT_P1_RIGHT, INPUT_P1_START,
    INPUT_P1_UP, INPUT_P2_DOWN, INPUT_P2_JUMP, INPUT_P2_LEFT, INPUT_P2_RIGHT, INPUT_P2_START,
    INPUT_P2_UP,
};

/// A game on the TKG-04 board: what it brings to the shared machine.
///
/// The decode hooks are called from the one shared `Bus` impl and
/// monomorphized, so each is a direct call.
pub trait Tkg04Game {
    /// The game's discrete sound circuit, behind the board's latch and DAC.
    type Sound: Tkg04Sound + Device;

    /// The registry name, which is also the save-state machine id.
    const MACHINE_ID: &'static str;

    /// The control table.
    const CONTROLS: &'static [InputControl];

    /// The board, configured for the game's tile ROM size.
    fn new_board() -> Tkg04Board;

    fn new_sound() -> Self::Sound;

    /// Load the game's ROMs onto the board, and build the palette and the
    /// decoded graphics from them.
    fn load_rom_set(board: &mut Tkg04Board, rom_set: &RomSet) -> Result<(), RomLoadError>;

    /// The main CPU's read of IN2 at 0x7D00.
    fn read_in2(board: &Tkg04Board) -> u8;

    /// A main-CPU write to the I/O ports, after the shared decode has run, for
    /// the ports and latch bits the game decodes itself.
    fn write_port(board: &mut Tkg04Board, sound: &mut Self::Sound, addr: u16, data: u8);

    /// The sound CPU's MOVX and `INS A,BUS` read (I/O 0x000-0x100).
    fn sound_bus_read(board: &Tkg04Board, addr: u16) -> u8;

    /// The sound CPU's `IN A,P2` read of the virtual P2 port.
    fn sound_p2_read(board: &Tkg04Board) -> u8;
}

/// The bus the CPUs drive: the board and the game's sound circuit, behind the
/// shared decode and the game's hooks.
pub(crate) struct Tkg04GameBus<'a, G: Tkg04Game> {
    board: &'a mut Tkg04Board,
    sound: &'a mut G::Sound,
}

impl<G: Tkg04Game> Tkg04Bus for Tkg04GameBus<'_, G> {
    type Sound = G::Sound;

    #[inline]
    fn board(&mut self) -> &mut Tkg04Board {
        self.board
    }

    #[inline]
    fn parts(&mut self) -> (&mut Tkg04Board, &mut G::Sound) {
        (self.board, self.sound)
    }
}

impl<G: Tkg04Game> Bus for Tkg04GameBus<'_, G> {
    type Address = u16;
    type Data = u8;

    fn read(&mut self, master: BusMaster, addr: u16) -> u8 {
        let board = &mut *self.board;
        match master {
            // Main CPU (Z80)
            BusMaster::Cpu(0) => {
                let data = match board.main_map.page(addr).region_id {
                    MainRegion::ROM
                    | MainRegion::RAM
                    | MainRegion::SPRITE_RAM
                    | MainRegion::VIDEO_RAM => board.main_map.read_backing(addr),
                    MainRegion::IO_DMA if addr <= 0x7808 => board.dma.read(addr - 0x7800),
                    MainRegion::IO_PORTS => match addr {
                        0x7C00 => board.in0,
                        0x7C80 => board.in1,
                        0x7D00 => G::read_in2(board),
                        0x7D80 => board.dsw0,
                        _ => 0x00,
                    },
                    _ => 0x00,
                };
                board.main_map.watch_read(0, master, addr, data);
                board.trace_main_read(addr, data);
                data
            }

            // Sound CPU (I8035): program memory
            BusMaster::Cpu(1) => board.sound_map.read_backing(addr & 0x0FFF),

            _ => 0x00,
        }
    }

    fn write(&mut self, master: BusMaster, addr: u16, data: u8) {
        let board = &mut *self.board;
        match master {
            BusMaster::Cpu(0) => {
                // Check the watchpoint before the side effect so the hit
                // records pre-write state (WatchpointPhase::Before).
                board.main_map.watch_write(0, master, addr, data);
                board.trace_main_write(addr, data);
                match board.main_map.page(addr).region_id {
                    MainRegion::RAM | MainRegion::SPRITE_RAM | MainRegion::VIDEO_RAM => {
                        board.main_map.write_backing(addr, data);
                    }
                    MainRegion::IO_DMA if addr <= 0x7808 => {
                        board.dma.write(addr - 0x7800, data);
                    }
                    MainRegion::IO_PORTS => {
                        match addr {
                            // Sound latch
                            0x7C00 => board.sound_latch = data,

                            // 74LS259 sound control latch: addr bits 0-2
                            // select the bit. Which bits also reach the
                            // effect circuit is the game's.
                            0x7D00..=0x7D07 => {
                                board.write_sound_control_bit((addr & 0x07) as u8, data & 1 != 0);
                            }

                            // Sound CPU IRQ trigger
                            0x7D80 => board.sound_irq_pending = data != 0,

                            // Flip screen
                            0x7D82 => board.flip_screen = (data & 1) != 0,

                            // Sprite bank select
                            0x7D83 => board.sprite_bank = (data & 1) != 0,

                            // NMI mask
                            0x7D84 => {
                                board.nmi_mask = (data & 1) != 0;
                                if !board.nmi_mask {
                                    board.vblank_nmi_pending = false;
                                }
                            }

                            // DMA DRQ: trigger sprite DMA from i8257 channel 0
                            0x7D85 => board.trigger_sprite_dma(),

                            // Palette bank (2-bit, one bit per address)
                            0x7D86 => {
                                if data & 1 != 0 {
                                    board.palette_bank |= 0x01;
                                } else {
                                    board.palette_bank &= !0x01;
                                }
                            }
                            0x7D87 => {
                                if data & 1 != 0 {
                                    board.palette_bank |= 0x02;
                                } else {
                                    board.palette_bank &= !0x02;
                                }
                            }

                            _ => {}
                        }
                        G::write_port(board, self.sound, addr, data);
                    }
                    _ => {} // ROM or unmapped: ignored
                }
            }

            // Sound CPU writes to program memory are ignored
            BusMaster::Cpu(1) => {}

            _ => {}
        }
    }

    fn io_read(&mut self, master: BusMaster, addr: u16) -> u8 {
        let board = &*self.board;
        match master {
            // Main CPU: no I/O port reads used
            BusMaster::Cpu(0) => 0xFF,

            // Sound CPU I/O
            BusMaster::Cpu(1) => match addr {
                // MOVX and INS A,BUS
                0x00..=0x100 => G::sound_bus_read(board, addr),

                // IN A,P1: read P1 latch
                0x101 => board.sound_p1,

                // IN A,P2: the game's virtual port
                0x102 => G::sound_p2_read(board),

                // T0: inverted bit 5 of sound control latch
                0x110 => u8::from(!board.sound_control_latch.bit(5)),

                // T1: inverted bit 4 of sound control latch
                0x111 => u8::from(!board.sound_control_latch.bit(4)),

                _ => 0xFF,
            },

            _ => 0xFF,
        }
    }

    fn io_write(&mut self, master: BusMaster, addr: u16, data: u8) {
        match master {
            BusMaster::Cpu(0) => {}

            BusMaster::Cpu(1) => match addr {
                // OUTL P1,A: DAC output
                0x101 => self.board.dac.write(data),

                // OUTL P2,A: control port (tracked by I8035 internally)
                0x102 => {}

                _ => {}
            },

            _ => {}
        }
    }

    fn is_halted_for(&self, _master: BusMaster) -> bool {
        false
    }

    fn check_interrupts(&mut self, target: BusMaster) -> InterruptState {
        self.board.check_interrupts(target)
    }
}

/// The machine around one game: the Z80 and I8035 beside the board, and the
/// game's discrete sound circuit.
///
/// `Renderable`, `AudioSource` (from the sound circuit), `MachineDebug`,
/// `DipSwitches` and `DebugTrace` come from the macros, called once per alias
/// in the game's file.
#[derive(phosphor_macros::Saveable, phosphor_macros::BusDebug)]
pub struct Tkg04System<G: Tkg04Game> {
    /// The CPUs are held beside the bus, not inside it, so their cycles
    /// dispatch to a concrete bus view.
    #[debug_cpu("Z80 Main")]
    pub cpu: Z80,
    #[debug_cpu("I8035 Sound")]
    pub sound_cpu: I8035,

    #[debug_bus]
    pub board: Tkg04Board,

    /// The discrete effect circuit. It lives here rather than on the board
    /// because it is the game's, not the TKG-04's: the two games run entirely
    /// different parts behind the same latch and the same DAC.
    #[debug_device("Discrete")]
    pub sound: G::Sound,
}

impl<G: Tkg04Game> Tkg04System<G> {
    pub fn new() -> Self {
        Self {
            cpu: Z80::new(),
            sound_cpu: I8035::new(),
            board: G::new_board(),
            sound: G::new_sound(),
        }
    }

    /// Borrow the CPUs and the bus they drive as two disjoint pieces.
    #[inline]
    fn split(&mut self) -> (Tkg04Cpus<'_>, Tkg04GameBus<'_, G>) {
        (
            Tkg04Cpus {
                main: &mut self.cpu,
                sound: &mut self.sound_cpu,
            },
            Tkg04GameBus {
                board: &mut self.board,
                sound: &mut self.sound,
            },
        )
    }

    /// One CPU cycle. Returns a bitmask of CPUs at an instruction boundary
    /// (for the debugger, which steps instructions rather than cycles).
    pub fn step_cycle(&mut self) -> u32 {
        let (mut cpus, mut bus) = self.split();
        board::tick(&mut cpus, &mut bus);
        Tkg04Cpus::instruction_boundaries(&self.cpu, &self.sound_cpu)
    }

    /// Read the CPU-facing bus, side effects and all. Distinct from the
    /// debugger's `BusDebug::peek`/`poke`, which avoid side effects.
    pub fn bus_read(&mut self, master: BusMaster, addr: u16) -> u8 {
        self.split().1.read(master, addr)
    }

    /// Write the CPU-facing bus, side effects and all. See [`Self::bus_read`].
    pub fn bus_write(&mut self, master: BusMaster, addr: u16, data: u8) {
        self.split().1.write(master, addr, data);
    }

    pub fn load_rom_set(&mut self, rom_set: &RomSet) -> Result<(), RomLoadError> {
        G::load_rom_set(&mut self.board, rom_set)
    }
}

impl<G: Tkg04Game> Default for Tkg04System<G> {
    fn default() -> Self {
        Self::new()
    }
}

impl<G: Tkg04Game> InputConfigurable for Tkg04System<G> {
    fn input_controls(&self) -> &'static [InputControl] {
        G::CONTROLS
    }

    fn handle_input(&mut self, event: InputEvent) {
        let InputEvent::Button { id, pressed } = event else {
            return;
        };
        let board = &mut self.board;
        match id.0 as u8 {
            INPUT_P1_RIGHT => set_bit_active_high(&mut board.in0, 0, pressed),
            INPUT_P1_LEFT => set_bit_active_high(&mut board.in0, 1, pressed),
            INPUT_P1_UP => set_bit_active_high(&mut board.in0, 2, pressed),
            INPUT_P1_DOWN => set_bit_active_high(&mut board.in0, 3, pressed),
            INPUT_P1_JUMP => set_bit_active_high(&mut board.in0, 4, pressed),

            INPUT_P2_RIGHT => set_bit_active_high(&mut board.in1, 0, pressed),
            INPUT_P2_LEFT => set_bit_active_high(&mut board.in1, 1, pressed),
            INPUT_P2_UP => set_bit_active_high(&mut board.in1, 2, pressed),
            INPUT_P2_DOWN => set_bit_active_high(&mut board.in1, 3, pressed),
            INPUT_P2_JUMP => set_bit_active_high(&mut board.in1, 4, pressed),

            INPUT_P1_START => set_bit_active_high(&mut board.in2, 2, pressed),
            INPUT_P2_START => set_bit_active_high(&mut board.in2, 3, pressed),
            INPUT_COIN => set_bit_active_high(&mut board.in2, 7, pressed),

            _ => {}
        }
    }
}

impl<G: Tkg04Game> MachineCore for Tkg04System<G> {
    crate::machine_core_metadata!(G::MACHINE_ID, board::TIMING, board::clock_tree);

    fn run_frame(&mut self) {
        let (mut cpus, mut bus) = self.split();
        board::run_frame(&mut cpus, &mut bus);
    }

    fn reset(&mut self) {
        self.board.reset();
        Tkg04Sound::reset(&mut self.sound);
        // Upright cabinet, 3 lives, the lowest bonus, 1 coin/1 play.
        self.board.dsw0 = 0x80;
        let (cpus, mut bus) = self.split();
        cpus.main.reset(&mut bus, BusMaster::Cpu(0));
        cpus.sound.reset(&mut bus, BusMaster::Cpu(1));
    }

    fn gfx_sheets(&self) -> Vec<phosphor_core::core::machine::GfxSheet<'_>> {
        self.board.gfx_sheets()
    }
}

impl<G: Tkg04Game> SaveState for Tkg04System<G> {
    crate::machine_save_state!();
}

// No battery-backed RAM, and no sub-span profiling.
impl<G: Tkg04Game> Nvram for Tkg04System<G> {}
impl<G: Tkg04Game> Profilable for Tkg04System<G> {}
