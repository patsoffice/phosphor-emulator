//! Run a trampoline's machine code on the real CPU core and feed every bus
//! cycle to the chip's state machine.
//!
//! The Slapstic decodes address lines and nothing else, so it sees every cycle
//! the CPU drives: operand reads, but also each instruction prefetch, each
//! stack access and each 6809 dummy cycle at `$FFFF`. A sequence checked from
//! its operand reads alone can pass and still fail on the bus. The alternate
//! sequence's valid and select steps must each be the very next cycle, and a
//! prefetch between them drops the chip back to `active`; a prefetch that
//! happens to match chip 103's anywhere-matcher just before a select read
//! swallows the select. Both depend on where the code sits, so the only honest
//! check is to run the bytes at their address, which is what this does. The
//! cores and the state machine are the ones the boards use, and both boards
//! feed the chip every cycle (System 1 through `observe_bus_cycle`, Empire
//! Strikes Back through its read and write paths), so a trampoline that
//! passes here does what the emulator will do with it.

use std::collections::HashMap;

use phosphor_core::core::{Bus, Bus16, BusMaster, BusSignals, InterruptState};
use phosphor_core::cpu::m68000::M68kVariant;
use phosphor_core::cpu::{M6809, M68000};
use phosphor_core::device::slapstic::Slapstic;

/// Where a simulated run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// Bank the window presents after the trampoline returned.
    pub bank: u8,
    /// Bank an unfinished sequence has assembled, which its commit will
    /// present. The only thing a fragment that performs no commit changes,
    /// so the only thing one can be checked against.
    pub pending: u8,
    /// FSM state after the trampoline returned.
    pub state: &'static str,
    /// Whether the code returned to its caller within the cycle budget. A
    /// trampoline that never returns is a failure whatever the bank says.
    pub returned: bool,
    /// The state the chip left on its last return to idle, which names the
    /// mechanism that actually switched: `active` for a direct select,
    /// `alt-commit` or `bit-set-odd`/`bit-set-even` for the others. A
    /// sequence can land on the right bank by another route (on System 1 the
    /// alt commit address is also bank 0's direct select), and this is how a
    /// trampoline is held to the mode it claims.
    pub committed_from: Option<&'static str>,
}

/// The chip plus a record of the state it last committed from.
struct Chip {
    slapstic: Slapstic,
    committed_from: Option<&'static str>,
}

impl Chip {
    fn new(slapstic: Slapstic) -> Self {
        Self {
            slapstic,
            committed_from: None,
        }
    }

    fn test(&mut self, addr: u32) {
        let before = self.slapstic.state_label();
        self.slapstic.test(addr);
        if before != "idle" && self.slapstic.state_label() == "idle" {
            self.committed_from = Some(before);
        }
    }

    fn outcome(&self, returned: bool) -> Outcome {
        Outcome {
            bank: self.slapstic.current_bank(),
            pending: self.slapstic.pending_bank(),
            state: self.slapstic.state_label(),
            returned,
            committed_from: self.committed_from,
        }
    }
}

/// Cycle budget for one run: far more than any trampoline needs, so running
/// out means the code went somewhere it should not have.
const MAX_CYCLES: u32 = 20_000;

/// Sparse memory: the trampoline block and the stack, nothing else. Every
/// other address reads as `0xFF`, which is what an open bus or an unprogrammed
/// EPROM gives; nothing in a trampoline depends on what a read returns.
struct Memory {
    bytes: HashMap<u32, u8>,
}

impl Memory {
    fn new(org: u32, code: &[u8]) -> Self {
        let bytes = code
            .iter()
            .enumerate()
            .map(|(i, &b)| (org + i as u32, b))
            .collect();
        Self { bytes }
    }

    fn get(&self, addr: u32) -> u8 {
        self.bytes.get(&addr).copied().unwrap_or(0xFF)
    }

    fn set(&mut self, addr: u32, data: u8) {
        self.bytes.insert(addr, data);
    }
}

/// The 68010 side of a System 1 board, reduced to memory and the chip.
struct Bus68k {
    mem: Memory,
    chip: Chip,
}

impl Bus for Bus68k {
    type Address = u32;
    type Data = u16;

    fn read(&mut self, _master: BusMaster, addr: u32) -> u16 {
        let a = addr & !1;
        u16::from_be_bytes([self.mem.get(a), self.mem.get(a + 1)])
    }

    fn write(&mut self, _master: BusMaster, addr: u32, data: u16) {
        let a = addr & !1;
        let [hi, lo] = data.to_be_bytes();
        self.mem.set(a, hi);
        self.mem.set(a + 1, lo);
    }

    /// The board's hook: every cycle, at its exact byte address.
    fn observe_bus_cycle(&mut self, _master: BusMaster, addr: u32, _signals: BusSignals) {
        self.chip.test(addr);
    }

    fn is_halted_for(&self, _master: BusMaster) -> bool {
        false
    }

    fn check_interrupts(&mut self, _target: BusMaster) -> InterruptState {
        InterruptState::default()
    }
}

impl Bus16 for Bus68k {
    fn read_byte(&mut self, _master: BusMaster, addr: u32) -> u8 {
        self.mem.get(addr)
    }

    fn write_byte(&mut self, _master: BusMaster, addr: u32, data: u8) {
        self.mem.set(addr, data);
    }
}

/// The 6809 side of the Empire Strikes Back board, reduced to memory and the
/// chip. The board feeds the chip from its read and write paths, which the
/// core also drives for its dummy cycles, so this does the same.
struct Bus6809 {
    mem: Memory,
    chip: Chip,
}

impl Bus for Bus6809 {
    type Address = u16;
    type Data = u8;

    fn read(&mut self, _master: BusMaster, addr: u16) -> u8 {
        self.chip.test(u32::from(addr));
        self.mem.get(u32::from(addr))
    }

    fn write(&mut self, _master: BusMaster, addr: u16, data: u8) {
        self.chip.test(u32::from(addr));
        self.mem.set(u32::from(addr), data);
    }

    fn is_halted_for(&self, _master: BusMaster) -> bool {
        false
    }

    fn check_interrupts(&mut self, _target: BusMaster) -> InterruptState {
        InterruptState::default()
    }
}

/// Run 68010 code at `entry` (inside the block `code` loaded at `org`) as a
/// subroutine, on a chip already in whatever state `slapstic` holds. The
/// return address is `ret`, pushed on a stack at `stack`.
///
/// The chip comes back along with the outcome, so a caller can keep driving
/// it: a fragment that performs part of a sequence is only finished by
/// accesses the trampoline does not make, and there is no other way to check
/// what those accesses then do.
pub fn run_68k(
    slapstic: Slapstic,
    org: u32,
    code: &[u8],
    entry: u32,
    ret: u32,
    stack: u32,
) -> (Outcome, Slapstic) {
    let mut bus = Bus68k {
        mem: Memory::new(org, code),
        chip: Chip::new(slapstic),
    };
    let sp = stack - 4;
    for (i, b) in ret.to_be_bytes().into_iter().enumerate() {
        bus.mem.set(sp + i as u32, b);
    }
    let mut cpu = M68000::new();
    cpu.variant = M68kVariant::M68010;
    cpu.a[7] = sp;
    cpu.set_pc_flush(entry);
    let master = BusMaster::Cpu(0);
    let mut returned = false;
    for i in 0..MAX_CYCLES {
        cpu.execute_cycle(&mut bus, master);
        if i > 0 && cpu.at_instruction_boundary() && cpu.pc() == ret {
            returned = true;
            break;
        }
    }
    (bus.chip.outcome(returned), bus.chip.slapstic)
}

/// [`run_68k`] for the 6809.
pub fn run_6809(
    slapstic: Slapstic,
    org: u16,
    code: &[u8],
    entry: u16,
    ret: u16,
    stack: u16,
) -> (Outcome, Slapstic) {
    let mut bus = Bus6809 {
        mem: Memory::new(u32::from(org), code),
        chip: Chip::new(slapstic),
    };
    let sp = stack - 2;
    for (i, b) in ret.to_be_bytes().into_iter().enumerate() {
        bus.mem.set(u32::from(sp) + i as u32, b);
    }
    let mut cpu = M6809::new();
    cpu.s = sp;
    cpu.pc = entry;
    let master = BusMaster::Cpu(0);
    let mut returned = false;
    for i in 0..MAX_CYCLES {
        cpu.execute_cycle(&mut bus, master);
        if i > 0 && cpu.at_instruction_boundary() && cpu.pc == ret {
            returned = true;
            break;
        }
    }
    (bus.chip.outcome(returned), bus.chip.slapstic)
}
