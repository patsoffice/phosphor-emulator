//! `#[derive(BusDebug)]`'s `region_access`: RAM against ROM by CPU index,
//! routed like `peek`. Each `#[debug_map]` answers for its CPU, a
//! `#[debug_bus]` field answers for the CPUs it owns, and a CPU with no map
//! anywhere is `None` (unknown), never a guess.

use phosphor_core::core::debug::{BusDebug, DebugCpu, DebugRegister, Debuggable};
use phosphor_core::core::{AccessKind, AddressSpace16, AddressSpace32};
use phosphor_core::cpu::disasm::DisassembledInstruction;
use phosphor_macros::BusDebug;

struct StubCpu;

impl Debuggable for StubCpu {
    fn debug_registers(&self) -> Vec<DebugRegister> {
        Vec::new()
    }
}

impl DebugCpu for StubCpu {
    fn debug_pc(&self) -> u32 {
        0
    }
    fn debug_at_instruction_boundary(&self) -> bool {
        true
    }
    fn debug_disassemble(&self, _addr: u32, _bytes: &[u8]) -> DisassembledInstruction {
        DisassembledInstruction {
            mnemonic: "NOP",
            operands: String::new(),
            byte_len: 1,
            bytes: [0; 10],
            target_addr: None,
        }
    }
}

const ROM: u8 = 1;
const RAM: u8 = 2;

/// A 68000-style space for CPU 0 and an 8-bit one for CPU 1.
#[derive(BusDebug)]
struct Board {
    #[debug_map(cpu = 0)]
    main_map: AddressSpace32,
    #[debug_map(cpu = 1)]
    sound_map: AddressSpace16,
}

/// The CPUs held beside the board, as System 1 holds its 68010; a third CPU
/// has no map at all.
#[derive(BusDebug)]
struct System {
    #[debug_cpu("Main")]
    main: StubCpu,
    #[debug_cpu("Sound")]
    sound: StubCpu,
    #[debug_cpu("Mapless", read = "mapless_read", write = "mapless_write")]
    mapless: StubCpu,
    #[debug_bus]
    board: Board,
}

impl System {
    fn mapless_read(&self, _addr: u16) -> Option<u8> {
        Some(0)
    }
    fn mapless_write(&mut self, _addr: u16, _data: u8) {}
}

fn system() -> System {
    let mut main_map = AddressSpace32::new();
    main_map
        .region(
            ROM,
            "Program ROM",
            0x00_0000,
            0x8_0000,
            AccessKind::ReadOnly,
        )
        .region(RAM, "Work RAM", 0x40_0000, 0x2000, AccessKind::ReadWrite);
    let mut sound_map = AddressSpace16::new();
    sound_map
        .region(RAM, "RAM", 0x0000, 0x1000, AccessKind::ReadWrite)
        .region(ROM, "ROM", 0x8000, 0x8000, AccessKind::ReadOnly);
    System {
        main: StubCpu,
        sound: StubCpu,
        mapless: StubCpu,
        board: Board {
            main_map,
            sound_map,
        },
    }
}

#[test]
fn each_map_answers_for_its_cpu_through_the_nested_bus() {
    let sys = system();
    assert_eq!(sys.region_access(0, 0x04_0160), Some(AccessKind::ReadOnly));
    assert_eq!(sys.region_access(0, 0x40_0160), Some(AccessKind::ReadWrite));
    assert_eq!(sys.region_access(0, 0x50_0000), Some(AccessKind::Unmapped));
    assert_eq!(sys.region_access(1, 0x0100), Some(AccessKind::ReadWrite));
    assert_eq!(sys.region_access(1, 0x8100), Some(AccessKind::ReadOnly));
}

#[test]
fn a_16_bit_map_reports_addresses_past_its_space_as_unmapped() {
    let sys = system();
    assert_eq!(sys.region_access(1, 0x1_0100), Some(AccessKind::Unmapped));
}

#[test]
fn a_cpu_without_a_map_is_unknown() {
    let sys = system();
    assert_eq!(sys.region_access(2, 0x0100), None);
    assert_eq!(sys.region_access(7, 0x0100), None, "past the last CPU");
}
