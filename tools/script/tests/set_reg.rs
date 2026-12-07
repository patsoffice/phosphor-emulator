//! `set_reg` on a real 68000 machine, with no ROMs: Skyhook's board built
//! blank, a routine planted in work RAM with `poke`, and the CPU pointed at it
//! with `set_reg`.
//!
//! Not ROM-gated: the blank build has the same CPU and memory map, and work
//! RAM takes pokes, so everything here runs in CI.

use phosphor_machines::registry;
use phosphor_script::DebugSession;

const MACHINE: &str = "skyhook";
/// System 1 work RAM (400000-401FFF).
const WORK_RAM: u32 = 0x40_0000;

fn bare_session() -> DebugSession {
    let entry = registry::find(MACHINE).expect("skyhook is registered");
    DebugSession::from_machine((entry.create_bare)())
}

fn reg(session: &mut DebugSession, name: &str) -> u64 {
    session
        .regs(0)
        .into_iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no register {name}"))
        .1
}

fn poke_words(session: &mut DebugSession, addr: u32, words: &[u16]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
    for (i, b) in bytes.iter().enumerate() {
        assert!(
            session
                .mutate()
                .unwrap()
                .poke(0, addr + i as u32, *b)
                .unwrap()
        );
    }
}

#[test]
fn registers_written_by_name_read_back_through_regs() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    {
        let mut m = s.mutate().unwrap();
        m.set_reg(0, "d0", 0x1234_5678).unwrap();
        m.set_reg(0, "A3", 0x0040_1000).unwrap();
        m.set_reg(0, "sr", 0x2700).unwrap();
    }
    assert_eq!(reg(&mut s, "D0"), 0x1234_5678);
    assert_eq!(reg(&mut s, "A3"), 0x0040_1000);
    assert_eq!(reg(&mut s, "SR"), 0x2700);
}

#[test]
fn a_planted_pc_runs_a_routine_from_work_ram() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    // MOVEQ #42,D1 ; MOVEQ #7,D2 ; BRA.S * (spin in place).
    poke_words(&mut s, WORK_RAM, &[0x722A, 0x7407, 0x60FE]);
    {
        let mut m = s.mutate().unwrap();
        m.set_reg(0, "sr", 0x2700).unwrap(); // interrupts masked before PC moves
        m.set_reg(0, "a7", u64::from(WORK_RAM + 0x1000)).unwrap();
        m.set_reg(0, "pc", u64::from(WORK_RAM)).unwrap();
    }
    assert_eq!(s.pc(0), Some(WORK_RAM));
    for _ in 0..200 {
        s.mutate().unwrap().step().unwrap();
    }
    assert_eq!(reg(&mut s, "D1"), 42);
    assert_eq!(reg(&mut s, "D2"), 7);
    assert_eq!(s.pc(0), Some(WORK_RAM + 4), "spinning on the BRA");
}

fn writable(session: &mut DebugSession) -> bool {
    let bus = session.machine_mut().debug_bus().expect("debug bus");
    bus.cpus()[0].1.debug_registers_writable()
}

#[test]
fn a_write_mid_instruction_first_finishes_the_instruction() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    // DIVU #1,D0 is long enough to stop inside.
    poke_words(&mut s, WORK_RAM, &[0x80FC, 0x0001, 0x60FE]);
    s.mutate().unwrap().set_reg(0, "sr", 0x2700).unwrap();
    s.mutate()
        .unwrap()
        .set_reg(0, "pc", u64::from(WORK_RAM))
        .unwrap();
    s.mutate().unwrap().set_reg(0, "d0", 10).unwrap();
    let mut ticks = 0;
    while writable(&mut s) {
        s.mutate().unwrap().step().unwrap();
        ticks += 1;
        assert!(ticks < 50, "the DIVU never started");
    }
    let before = s.frame_tick();
    s.mutate().unwrap().set_reg(0, "d3", 0xBEEF).unwrap();
    assert!(writable(&mut s), "the write waited for a boundary");
    assert!(s.frame_tick() > before, "by stepping the machine");
    assert_eq!(
        reg(&mut s, "D0") & 0xFFFF,
        10,
        "the DIVU completed (10 / 1)"
    );
    assert_eq!(reg(&mut s, "D3"), 0xBEEF);
}

#[test]
fn an_unknown_name_and_an_odd_pc_are_refused() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    let mut m = s.mutate().unwrap();
    let err = m.set_reg(0, "D9", 0).unwrap_err();
    assert!(err.contains("valid names are"), "{err}");
    let err = m.set_reg(0, "pc", u64::from(WORK_RAM + 1)).unwrap_err();
    assert!(err.contains("odd"), "{err}");
}

#[test]
fn the_sound_cpu_refuses_register_writes_with_the_reason() {
    // Index 1 is the sound board's 6502, which keeps the trait's default.
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    let err = s.mutate().unwrap().set_reg(1, "A", 0).unwrap_err();
    assert!(err.contains("does not support register writes"), "{err}");
}
