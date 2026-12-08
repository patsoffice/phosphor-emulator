//! `run_until` on a real 68000 machine with no ROMs, and the full planted-call
//! pattern it exists for: a routine in work RAM, a stack frame whose return
//! address points at an ILLEGAL cell, `set_reg` to aim the CPU, `run_until`
//! the cell, then assert what the routine left.
//!
//! Not ROM-gated: Skyhook's board built blank has the same CPU, memory map
//! and watchdog, and work RAM takes pokes.

use phosphor_machines::registry;
use phosphor_script::{DebugSession, RunUntilOptions, build_engine};

const MACHINE: &str = "skyhook";
/// System 1 work RAM (400000-401FFF).
const WORK_RAM: u32 = 0x40_0000;
/// The routine under test.
const ENTRY: u32 = WORK_RAM;
/// A cell holding ILLEGAL ($4AFC): the planted return address.
const TRAP: u32 = WORK_RAM + 0x100;
/// The stack pointer at entry: the return address, then the arguments.
const STACK: u32 = WORK_RAM + 0x1000;

fn bare_session() -> DebugSession {
    let entry = registry::find(MACHINE).expect("skyhook is registered");
    let mut s = DebugSession::from_machine((entry.create_bare)());
    s.mutate().unwrap().run_frames(1).unwrap();
    s
}

fn reg(session: &mut DebugSession, name: &str) -> u64 {
    session
        .regs(0)
        .into_iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no register {name}"))
        .1
}

fn poke_bytes(session: &mut DebugSession, addr: u32, bytes: &[u8]) {
    for (i, b) in bytes.iter().enumerate() {
        session
            .mutate()
            .unwrap()
            .poke(0, addr + i as u32, *b)
            .unwrap();
    }
}

fn poke_words(session: &mut DebugSession, addr: u32, words: &[u16]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
    poke_bytes(session, addr, &bytes);
}

fn poke_longs(session: &mut DebugSession, addr: u32, longs: &[u32]) {
    let bytes: Vec<u8> = longs.iter().flat_map(|l| l.to_be_bytes()).collect();
    poke_bytes(session, addr, &bytes);
}

/// Plant `routine` at ENTRY, ILLEGAL at TRAP, and a frame at STACK holding
/// the return address and `args`, then aim the CPU at ENTRY.
fn plant_call(session: &mut DebugSession, routine: &[u16], args: &[u32]) {
    poke_words(session, ENTRY, routine);
    poke_words(session, TRAP, &[0x4AFC]);
    let mut frame = vec![TRAP];
    frame.extend_from_slice(args);
    poke_longs(session, STACK, &frame);
    let mut m = session.mutate().unwrap();
    m.set_reg(0, "sr", 0x2700).unwrap();
    m.set_reg(0, "a7", u64::from(STACK)).unwrap();
    m.set_reg(0, "pc", u64::from(ENTRY)).unwrap();
}

#[test]
fn a_planted_call_returns_to_the_trap_with_its_result() {
    let mut s = bare_session();
    // MOVE.L 4(A7),D0 ; ADD.L 8(A7),D0 ; RTS: returns arg1 + arg2 in D0.
    plant_call(&mut s, &[0x202F, 0x0004, 0xD0AF, 0x0008, 0x4E75], &[40, 2]);
    let frames = s.mutate().unwrap().run_until(0, &[TRAP], 2).unwrap();
    assert_eq!(frames, 0, "a five-instruction call ends inside its frame");
    assert_eq!(s.pc(0), Some(TRAP), "stopped at the trap");
    assert_eq!(reg(&mut s, "D0"), 42, "the return value");
    assert_eq!(
        reg(&mut s, "A7"),
        u64::from(STACK + 4),
        "RTS popped the return address"
    );
    assert!(
        s.mutate()
            .unwrap()
            .take_exceptions(Some(0), false, 8)
            .unwrap()
            .is_empty(),
        "the ILLEGAL was never executed"
    );
}

#[test]
fn the_same_call_runs_from_a_script() {
    let s = bare_session();
    let m = std::rc::Rc::new(std::cell::RefCell::new(s));
    let mut scope = rhai::Scope::new();
    scope.push("m", m);
    let script = format!(
        r#"
        let entry = {ENTRY}; let trap = {TRAP}; let stack = {STACK};
        // MOVEQ #1,D0 ; RTS
        // Rhai's indexed loop binds the value first, then the index.
        for (b, i) in [0x70, 0x01, 0x4E, 0x75] {{ m.poke(0, entry + i, b); }}
        m.poke(0, trap, 0x4A); m.poke(0, trap + 1, 0xFC);
        for (b, i) in [(trap >> 24) & 0xFF, (trap >> 16) & 0xFF, (trap >> 8) & 0xFF, trap & 0xFF] {{
            m.poke(0, stack + i, b);
        }}
        m.set_reg(0, "sr", 0x2700);
        m.set_reg(0, "a7", stack);
        m.set_reg(0, "pc", entry);
        let frames = m.run_until(0, trap, 2);
        if m.regs(0)["D0"] != 1 {{ throw "D0 was not 1"; }}
        if m.regs(0)["A7"] != stack + 4 {{ throw "stack not restored"; }}
        frames
        "#
    );
    let frames = build_engine()
        .eval_with_scope::<i64>(&mut scope, &script)
        .unwrap();
    assert_eq!(frames, 0);
}

/// The script above with its fixture planted by `write_bytes` instead of
/// byte pokes: the same call, the same result.
#[test]
fn the_same_call_planted_with_write_bytes() {
    let s = bare_session();
    let m = std::rc::Rc::new(std::cell::RefCell::new(s));
    let mut scope = rhai::Scope::new();
    scope.push("m", m);
    let script = format!(
        r#"
        let entry = {ENTRY}; let trap = {TRAP}; let stack = {STACK};
        m.write_bytes(0, entry, [0x70, 0x01, 0x4E, 0x75]);   // MOVEQ #1,D0 ; RTS
        m.write_bytes(0, trap, [0x4A, 0xFC]);
        m.write_bytes(0, stack, [(trap >> 24) & 0xFF, (trap >> 16) & 0xFF, (trap >> 8) & 0xFF, trap & 0xFF]);
        m.set_reg(0, "sr", 0x2700);
        m.set_reg(0, "a7", stack);
        m.set_reg(0, "pc", entry);
        let frames = m.run_until(0, trap, 2);
        if m.regs(0)["D0"] != 1 {{ throw "D0 was not 1"; }}
        if m.regs(0)["A7"] != stack + 4 {{ throw "stack not restored"; }}
        frames
        "#
    );
    let frames = build_engine()
        .eval_with_scope::<i64>(&mut scope, &script)
        .unwrap();
    assert_eq!(frames, 0);
}

#[test]
fn write_bytes_refuses_io_and_writes_nothing() {
    let mut s = bare_session();
    // The watchdog strobe register: System 1 decodes it in its bus code, so
    // the debug map reports it as not backed rather than as I/O.
    let err = s
        .mutate()
        .unwrap()
        .write_bytes(0, 0x88_0000, &[0, 0])
        .unwrap_err();
    assert!(
        err.contains("$880000 is not backed memory (unmapped, or I/O outside the map), so nothing was written"),
        "{err}"
    );

    // Running off the end of work RAM: the bytes that would have landed in
    // RAM are not written either.
    let last = WORK_RAM + 0x1FFE;
    s.mutate()
        .unwrap()
        .write_bytes(0, last, &[0xAA, 0xBB])
        .unwrap();
    let err = s
        .mutate()
        .unwrap()
        .write_bytes(0, last, &[1, 2, 3, 4])
        .unwrap_err();
    assert!(err.contains("$402000"), "{err}");
    assert!(err.contains("nothing was written"), "{err}");
    assert_eq!(
        (s.read(0, last), s.read(0, last + 1)),
        (Some(0xAA), Some(0xBB)),
        "the RAM half of the refused write was left alone"
    );
}

/// The mistake that cost an afternoon: a trap cell meant for work RAM at
/// $400160, typed as $040160, which is program ROM. A debugger write would
/// patch it and read back, while the routine's own stores to a stack there
/// are dropped. `write_bytes` refuses it on the spot; `poke` still patches.
#[test]
fn write_bytes_refuses_rom_where_poke_patches_it() {
    let mut s = bare_session();
    let err = s
        .mutate()
        .unwrap()
        .write_bytes(0, 0x04_0160, &[0x4A, 0xFC])
        .unwrap_err();
    assert!(
        err.contains("$040160 is read-only memory (ROM), which the CPU cannot write"),
        "{err}"
    );
    let before = s.read(0, 0x04_0160);
    s.mutate().unwrap().poke(0, 0x04_0160, 0x4A).unwrap();
    assert_eq!(s.read(0, 0x04_0160), Some(0x4A), "poke patches ROM");
    assert_ne!(before, Some(0x4A), "and that was a change");
}

#[test]
fn the_array_form_stops_at_the_first_address_reached() {
    let mut s = bare_session();
    // MOVEQ #1,D0 ; BRA.S to +4 (skipping a NOP) ; NOP ; NOP at the target.
    plant_call(&mut s, &[0x7001, 0x6002, 0x4E71, 0x4E71], &[]);
    let never = ENTRY + 4;
    let target = ENTRY + 6;
    s.mutate()
        .unwrap()
        .run_until(0, &[never, target], 1)
        .unwrap();
    assert_eq!(s.pc(0), Some(target), "the skipped NOP was never reached");
}

#[test]
fn a_hung_call_fails_at_the_bound_naming_where_it_is() {
    let mut s = bare_session();
    plant_call(&mut s, &[0x60FE], &[]); // BRA.S *: spins forever
    let err = s.mutate().unwrap().run_until(0, &[TRAP], 2).unwrap_err();
    assert!(
        err.contains("did not reach $400100 within 2 frame(s)"),
        "{err}"
    );
    assert!(err.contains("pc $400000"), "{err}");
}

#[test]
fn a_fault_inside_the_call_fails_at_once() {
    let mut s = bare_session();
    // MOVE.W (A0),D0 with A0 odd: an address error.
    plant_call(&mut s, &[0x3010, 0x4E75], &[]);
    s.mutate()
        .unwrap()
        .set_reg(0, "a0", u64::from(WORK_RAM + 0x201))
        .unwrap();
    let err = s.mutate().unwrap().run_until(0, &[TRAP], 30).unwrap_err();
    assert!(
        err.contains("took an exception before reaching $400100"),
        "{err}"
    );
    assert!(err.contains("address error"), "{err}");
    assert!(
        s.frame_count() < 3,
        "it stopped on the fault, not at the bound (frame {})",
        s.frame_count()
    );
    let taken = s
        .mutate()
        .unwrap()
        .take_exceptions(Some(0), false, 8)
        .unwrap();
    assert!(
        taken
            .iter()
            .any(|e| e.exception.label.contains("address error")),
        "the fault stays queued for exceptions()"
    );
}

#[test]
fn a_watchdog_reset_fails_with_its_own_message() {
    let mut s = bare_session();
    plant_call(&mut s, &[0x60FE], &[]); // spins without strobing the watchdog
    let err = s.mutate().unwrap().run_until(0, &[TRAP], 30).unwrap_err();
    assert!(
        err.contains("the watchdog reset the machine"),
        "a spin longer than 8 VBLANKs is a reboot on System 1: {err}"
    );
}

/// A call that is long, not hung: count D1 down from `iterations`, then
/// return. MOVE.L #n,D1 ; loop: SUBQ.L #1,D1 ; BNE.S loop ; RTS.
fn long_call(iterations: u32) -> [u16; 6] {
    [
        0x223C,
        (iterations >> 16) as u16,
        iterations as u16,
        0x5381,
        0x66FC,
        0x4E75,
    ]
}

/// 14 frames of the loop above (measured): well past the 8-VBLANK watchdog.
const LONG: u32 = 0x1_8000;

const FEED: RunUntilOptions = RunUntilOptions {
    feed_watchdog: true,
};

fn watchdog(session: &mut DebugSession, name: &str) -> u64 {
    session
        .device_registers("Watchdog")
        .into_iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no Watchdog register {name}"))
        .1
}

#[test]
fn a_long_call_without_a_feed_is_a_watchdog_reset() {
    let mut s = bare_session();
    plant_call(&mut s, &long_call(LONG), &[]);
    let err = s.mutate().unwrap().run_until(0, &[TRAP], 60).unwrap_err();
    assert!(err.contains("the watchdog reset the machine"), "{err}");
}

#[test]
fn feed_watchdog_lets_a_long_call_return() {
    let mut s = bare_session();
    let fires = watchdog(&mut s, "fires");
    plant_call(&mut s, &long_call(LONG), &[]);
    let frames = s
        .mutate()
        .unwrap()
        .run_until_with(0, &[TRAP], 60, FEED)
        .unwrap();
    assert!(
        frames > 8,
        "the call outlasted the watchdog timeout ({frames} frames)"
    );
    assert_eq!(s.pc(0), Some(TRAP), "it returned to the trap");
    assert_eq!(reg(&mut s, "D1"), 0, "the loop ran to the end");
    assert_eq!(reg(&mut s, "A7"), u64::from(STACK + 4));
    assert_eq!(watchdog(&mut s, "fires"), fires, "the watchdog never fired");
}

#[test]
fn feed_watchdog_still_stops_a_hang_at_the_bound() {
    let mut s = bare_session();
    plant_call(&mut s, &[0x60FE], &[]); // BRA.S *: spins forever
    let err = s
        .mutate()
        .unwrap()
        .run_until_with(0, &[TRAP], 12, FEED)
        .unwrap_err();
    assert!(
        err.contains("did not reach $400100 within 12 frame(s)"),
        "a fed hang ends at the bound, not in a reboot: {err}"
    );
}

#[test]
fn feed_watchdog_from_a_script() {
    let mut s = bare_session();
    plant_call(&mut s, &long_call(LONG), &[]);
    let m = std::rc::Rc::new(std::cell::RefCell::new(s));
    let mut scope = rhai::Scope::new();
    scope.push("m", m);
    let frames = build_engine()
        .eval_with_scope::<i64>(
            &mut scope,
            &format!("m.run_until(0, {TRAP}, 60, #{{ feed_watchdog: true }})"),
        )
        .unwrap();
    assert!(frames > 8, "{frames} frames");
}
