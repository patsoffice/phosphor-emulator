//! `DebugCpu::debug_set_register` on the 68000: the register write a script
//! uses to plant a call (stack pointer, argument registers, entry PC, status).
//!
//! What matters beyond the plain round trip is that the special registers go
//! through the same paths the part's own instructions do: a planted PC
//! discards the prefetch queue, an SR write swaps the stack pointers on the S
//! bit, and nothing is written under an instruction in flight.

mod common;

use common::TestBus68k;
use phosphor_core::core::debug::{DebugCpu, Debuggable};
use phosphor_core::core::{BusMaster, BusMasterComponent};
use phosphor_core::cpu::m68000::M68000;

const M: BusMaster = BusMaster::Cpu(0);

/// Program at 0x1000, supervisor stack at 0x2000, user stack at 0x3000.
fn setup(words: &[u16]) -> (M68000, TestBus68k) {
    let mut cpu = M68000::new();
    cpu.sr = 0x2700;
    cpu.set_pc_flush(0x1000);
    cpu.a[7] = 0x2000;
    cpu.usp = 0x3000;
    let mut bus = TestBus68k::new();
    load_words(&mut bus, 0x1000, words);
    (cpu, bus)
}

fn load_words(bus: &mut TestBus68k, addr: u32, words: &[u16]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
    bus.load(addr, &bytes);
}

/// Run to the next instruction boundary.
fn step(cpu: &mut M68000, bus: &mut TestBus68k) {
    let mut ticks = 0;
    while !cpu.tick_with_bus(bus, M) {
        ticks += 1;
        assert!(ticks < 200, "execution did not reach a boundary");
    }
}

fn reg(cpu: &M68000, name: &str) -> u64 {
    cpu.debug_registers()
        .into_iter()
        .find(|r| r.name == name)
        .unwrap_or_else(|| panic!("no register {name}"))
        .value
}

#[test]
fn data_and_address_registers_round_trip_in_any_case() {
    let (mut cpu, _bus) = setup(&[0x4E71]);
    cpu.debug_set_register("D3", 0x1234_5678).unwrap();
    cpu.debug_set_register("a2", 0x00AB_CDEF).unwrap();
    cpu.debug_set_register("d7", 0x1_0000_0001).unwrap();
    assert_eq!(reg(&cpu, "D3"), 0x1234_5678);
    assert_eq!(reg(&cpu, "A2"), 0x00AB_CDEF);
    assert_eq!(reg(&cpu, "D7"), 1, "masked to 32 bits");
}

#[test]
fn sp_and_a7_name_the_active_stack_pointer() {
    let (mut cpu, _bus) = setup(&[0x4E71]);
    cpu.debug_set_register("sp", 0x4000).unwrap();
    assert_eq!(cpu.a[7], 0x4000);
    cpu.debug_set_register("A7", 0x4100).unwrap();
    assert_eq!(cpu.a[7], 0x4100);
}

#[test]
fn usp_and_ssp_are_architectural_in_supervisor_mode() {
    let (mut cpu, _bus) = setup(&[0x4E71]);
    cpu.debug_set_register("SSP", 0x5000).unwrap();
    assert_eq!(cpu.a[7], 0x5000, "in supervisor mode SSP is A7");
    cpu.debug_set_register("USP", 0x6000).unwrap();
    assert_eq!(cpu.usp, 0x6000, "and USP is the parked copy");
    assert_eq!(cpu.a[7], 0x5000);
}

#[test]
fn an_sr_write_swaps_the_stacks_on_the_s_bit_and_masks() {
    let (mut cpu, _bus) = setup(&[0x4E71]);
    cpu.debug_set_register("SR", 0x0000).unwrap();
    assert_eq!(cpu.a[7], 0x3000, "user mode activates USP");
    assert_eq!(cpu.ssp, 0x2000, "and parks SSP");
    // In user mode the names swap roles.
    cpu.debug_set_register("USP", 0x3100).unwrap();
    assert_eq!(cpu.a[7], 0x3100);
    cpu.debug_set_register("SSP", 0x2100).unwrap();
    assert_eq!(cpu.ssp, 0x2100);

    cpu.debug_set_register("SR", 0xFFFF).unwrap();
    assert_eq!(cpu.sr, 0xA71F, "only T, S, the mask and the CCR exist");
    assert_eq!(cpu.a[7], 0x2100, "back in supervisor mode on SSP");
}

#[test]
fn a_planted_pc_discards_the_prefetch_queue() {
    // NOP at 0x1000, then MOVEQ #5,D0 at 0x3000.
    let (mut cpu, mut bus) = setup(&[0x4E71, 0x4E71]);
    load_words(&mut bus, 0x3000, &[0x7005, 0x4E71]);
    step(&mut cpu, &mut bus); // the NOP leaves the queue full of 0x1002's words
    cpu.debug_set_register("PC", 0x3000).unwrap();
    assert_eq!(cpu.pc(), 0x3000);
    step(&mut cpu, &mut bus);
    assert_eq!(
        cpu.d[0], 5,
        "the MOVEQ at the new PC ran, not the stale NOP"
    );
    assert_eq!(cpu.pc(), 0x3002);
}

#[test]
fn a_pc_is_masked_to_the_address_bus() {
    let (mut cpu, _bus) = setup(&[0x4E71]);
    cpu.debug_set_register("pc", 0xFF00_3000).unwrap();
    assert_eq!(cpu.pc(), 0x0000_3000, "the 68000 drives 24 address lines");
}

#[test]
fn an_odd_pc_is_refused() {
    let (mut cpu, _bus) = setup(&[0x4E71]);
    let err = cpu.debug_set_register("PC", 0x3001).unwrap_err();
    assert!(err.contains("odd"), "{err}");
    assert_eq!(cpu.pc(), 0x1000, "nothing was planted");
}

#[test]
fn an_unknown_name_is_refused_with_the_valid_names() {
    let (mut cpu, _bus) = setup(&[0x4E71]);
    for name in ["D8", "A8", "D", "D01", "X", "CCR"] {
        let err = cpu.debug_set_register(name, 0).unwrap_err();
        assert!(err.contains("valid names are"), "{name}: {err}");
    }
}

#[test]
fn a_planted_pc_ends_a_stop() {
    // STOP #$2700 at 0x1000, MOVEQ #7,D1 at 0x3000.
    let (mut cpu, mut bus) = setup(&[0x4E72, 0x2700]);
    load_words(&mut bus, 0x3000, &[0x7207, 0x4E71]);
    step(&mut cpu, &mut bus); // STOP retires
    for _ in 0..8 {
        cpu.tick_with_bus(&mut bus, M); // now waiting in STOP
    }
    assert!(
        !cpu.debug_at_instruction_boundary(),
        "STOP is not a fetch boundary"
    );
    assert!(
        cpu.debug_registers_writable(),
        "but it is between instructions"
    );
    cpu.debug_set_register("PC", 0x3000).unwrap();
    step(&mut cpu, &mut bus);
    assert_eq!(cpu.d[1], 7, "the CPU left STOP and ran from the planted PC");
}

#[test]
fn a_write_under_an_instruction_in_flight_is_refused() {
    let (mut cpu, mut bus) = setup(&[0x80FC, 0x0001]); // DIVU #1,D0: many cycles
    cpu.tick_with_bus(&mut bus, M);
    assert!(!cpu.debug_registers_writable());
    let err = cpu.debug_set_register("D0", 9).unwrap_err();
    assert!(err.contains("not between instructions"), "{err}");
}

#[test]
fn a_halted_cpu_refuses_every_write() {
    // TRAP #0 with an odd stack pointer: the exception frame's first write
    // faults, and a fault while entering a fault's handler halts the part.
    let (mut cpu, mut bus) = setup(&[0x4E40]);
    cpu.a[7] = 0x2001;
    for _ in 0..200 {
        cpu.tick_with_bus(&mut bus, M);
    }
    let err = cpu.debug_set_register("D0", 1).unwrap_err();
    assert!(err.contains("halted"), "{err}");
}
