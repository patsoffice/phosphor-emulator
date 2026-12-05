//! The M68000's exception record for debuggers: what `DebugCpu` reports
//! about the exceptions the CPU has taken.
//!
//! The property that matters most is "once": exception entry runs as a body
//! that suspends on each bus cycle and runs again, so a record taken at the
//! entry itself would appear several times per exception.

mod common;

use common::TestBus68k;
use phosphor_core::core::debug::{DebugCpu, ExceptionKind};
use phosphor_core::core::{BusMaster, BusMasterComponent};
use phosphor_core::cpu::m68000::M68000;

const M: BusMaster = BusMaster::Cpu(0);

/// Program at 0x1000, supervisor stack at 0x2000.
fn setup(words: &[u16]) -> (M68000, TestBus68k) {
    let mut cpu = M68000::new();
    cpu.set_pc_flush(0x1000);
    cpu.a[7] = 0x2000;
    let mut bus = TestBus68k::new();
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
    bus.load(0x1000, &bytes);
    (cpu, bus)
}

fn vector(bus: &mut TestBus68k, vector: u8, handler: u32) {
    bus.load(vector as u32 * 4, &handler.to_be_bytes());
}

fn step(cpu: &mut M68000, bus: &mut TestBus68k) {
    let mut ticks = 0;
    while !cpu.tick_with_bus(bus, M) {
        ticks += 1;
        assert!(ticks < 200, "execution did not reach a boundary");
    }
}

#[test]
fn a_trap_is_recorded_once_with_its_frame() {
    let (mut cpu, mut bus) = setup(&[0x4E43]); // TRAP #3
    vector(&mut bus, 35, 0x4000);
    assert_eq!(cpu.debug_exception_count(), 0);
    step(&mut cpu, &mut bus);
    assert_eq!(cpu.debug_exception_count(), 1, "one entry, one record");
    let e = &cpu.debug_recent_exceptions()[0];
    assert_eq!(e.seq, 1);
    assert_eq!(e.kind, ExceptionKind::Trap);
    assert_eq!((e.vector, e.label.as_str()), (35, "TRAP #3"));
    assert_eq!((e.pc, e.frame_pc), (0x1000, 0x1002));
    assert_eq!((e.sr, e.handler), (0x2700, 0x4000));
    assert_eq!(e.access, None);
}

#[test]
fn a_zero_divide_is_a_fault() {
    let (mut cpu, mut bus) = setup(&[0x80FC, 0x0000]); // DIVU #0,D0
    vector(&mut bus, 5, 0x4000);
    step(&mut cpu, &mut bus);
    let e = &cpu.debug_recent_exceptions()[0];
    assert_eq!(e.kind, ExceptionKind::Fault);
    assert_eq!((e.vector, e.label.as_str()), (5, "zero divide"));
    assert_eq!(e.pc, 0x1000);
}

#[test]
fn an_interrupt_names_the_instruction_it_preempted() {
    let (mut cpu, mut bus) = setup(&[0x4E71]); // NOP
    cpu.set_interrupt_mask(2);
    vector(&mut bus, 24 + 3, 0x4000);
    bus.irq_level = 3;
    step(&mut cpu, &mut bus);
    assert_eq!(cpu.debug_exception_count(), 1);
    let e = &cpu.debug_recent_exceptions()[0];
    assert_eq!(e.kind, ExceptionKind::Interrupt);
    assert_eq!((e.vector, e.label.as_str()), (27, "level 3 autovector"));
    assert_eq!((e.pc, e.frame_pc), (0x1000, 0x1000), "the NOP never ran");
}

#[test]
fn an_address_error_records_the_access() {
    let (mut cpu, mut bus) = setup(&[0x3010]); // MOVE.W (A0),D0
    cpu.a[0] = 0x3001;
    vector(&mut bus, 3, 0x5000);
    step(&mut cpu, &mut bus);
    assert_eq!(cpu.debug_exception_count(), 1);
    let e = &cpu.debug_recent_exceptions()[0];
    assert_eq!(e.kind, ExceptionKind::Fault);
    assert_eq!((e.vector, e.label.as_str()), (3, "address error"));
    assert_eq!(e.pc, 0x1000);
    assert_eq!(e.access, Some((0x3001, false)));
    assert_eq!(e.handler, 0x5000);
}

/// An odd supervisor stack makes the address-error frame fault too: a double
/// fault, which halts. That is one record, a halt, and nothing for the entry
/// that never completed.
#[test]
fn a_double_fault_is_recorded_as_a_halt() {
    let (mut cpu, mut bus) = setup(&[0x3010]); // MOVE.W (A0),D0
    cpu.a[0] = 0x3001;
    cpu.a[7] = 0x2001;
    for _ in 0..400 {
        cpu.tick_with_bus(&mut bus, M);
    }
    assert_eq!(cpu.debug_exception_count(), 1);
    let e = &cpu.debug_recent_exceptions()[0];
    assert_eq!(e.kind, ExceptionKind::Halt);
    assert_eq!(e.vector, 3);
    assert_eq!(e.handler, 0, "no handler was reached");
}

/// A TRAP whose own frame push faults never completes; the address error it
/// turns into is the one record.
#[test]
fn a_trap_that_faults_on_entry_records_only_the_address_error() {
    let (mut cpu, mut bus) = setup(&[0x4E40]); // TRAP #0
    vector(&mut bus, 32, 0x4000);
    vector(&mut bus, 3, 0x5000);
    cpu.a[7] = 0x2001;
    for _ in 0..400 {
        cpu.tick_with_bus(&mut bus, M);
    }
    let all = cpu.debug_recent_exceptions();
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].vector, 3);
}

/// The log keeps the most recent 32 and counts all of them; `seq` places each
/// in the whole history.
#[test]
fn the_log_keeps_the_recent_ones_and_counts_all() {
    // Forty TRAP #0s, each returning through an RTE handler.
    let (mut cpu, mut bus) = setup(&[0x4E40; 40]);
    vector(&mut bus, 32, 0x4000);
    bus.load(0x4000, &0x4E73u16.to_be_bytes()); // RTE
    for _ in 0..80 {
        step(&mut cpu, &mut bus);
    }
    assert_eq!(cpu.debug_exception_count(), 40);
    let recent = cpu.debug_recent_exceptions();
    assert_eq!(recent.len(), 32);
    assert_eq!((recent[0].seq, recent[31].seq), (9, 40));
    assert_eq!(recent[31].frame_pc, 0x1000 + 40 * 2);
}
