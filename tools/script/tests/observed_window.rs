//! Observing what a window of execution *did*, as opposed to what it left
//! behind.
//!
//! The distinction this file exists for: a before-and-after comparison is blind
//! to any write that stores the value already present, and such writes are
//! common rather than exotic. Project Sisyphus found `$160F6`'s idempotent
//! clears making 24 consecutive calls report "nothing changed" while a watch
//! saw the writes. So the oracle needs a witness, and both sides of a
//! comparison need to compute it the same way.

use phosphor_machines::registry;
use phosphor_script::{CallSpec, DebugSession, RunUntilOptions, Witness};

const MACHINE: &str = "skyhook";
const WORK_RAM: u32 = 0x40_0000;
const STACK_TOP: u32 = 0x40_1F00;
const SENTINEL: u32 = 0x40_1A00;
/// The sound command latch's odd byte, which is the one `bus_write_byte`
/// routes to `write_command`.
const SOUND_COMMAND: u32 = 0xFE_0001;

fn bare_session() -> DebugSession {
    let entry = registry::find(MACHINE).expect("skyhook is registered");
    let mut s = DebugSession::from_machine((entry.create_bare)());
    s.mutate().unwrap().run_frames(1).unwrap();
    s
}

fn plant(s: &mut DebugSession, addr: u32, words: &[u16]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
    for (i, b) in bytes.iter().enumerate() {
        s.mutate().unwrap().poke(0, addr + i as u32, *b).unwrap();
    }
}

/// **The finding, reproduced.** A routine that stores a value already present
/// changes nothing and still did work, so the snapshot comparison and the
/// witness disagree, and only the witness is right about whether anything
/// happened.
#[test]
fn an_idempotent_store_changes_nothing_and_is_still_seen() {
    let mut s = bare_session();
    // CLR.B (A0) ; CLR.B (A0) ; RTS, aimed at a cell that already holds zero.
    plant(&mut s, WORK_RAM, &[0x4210, 0x4210, 0x4E75]);
    let target = WORK_RAM + 0x800;
    assert_eq!(s.read(0, target), Some(0x00), "already zero");

    // Plant the sentinel before the snapshot. `call` writes it at the stack,
    // which is work RAM, so otherwise that write is the difference and the
    // clears are never the thing under test. Writing it twice is itself
    // idempotent, which is the same phenomenon one level down.
    s.mutate()
        .unwrap()
        .write_bytes(0, STACK_TOP, &SENTINEL.to_be_bytes())
        .unwrap();

    let before = s.snapshot().unwrap();
    s.mutate().unwrap().set_trace(true).unwrap();

    let spec = CallSpec::new(0, WORK_RAM, STACK_TOP, SENTINEL).with_reg("a0", u64::from(target));
    let out = s.mutate().unwrap().call(&spec).unwrap();
    let after = s.snapshot().unwrap();

    // The state is identical, byte for byte.
    let map = s.mutate().unwrap().chunk_map(&before).unwrap();
    let work_ram_moved = map
        .diff(&before, &after)
        .unwrap()
        .iter()
        .any(|d| d.name == "Work RAM");
    assert!(!work_ram_moved, "the clears stored a zero over a zero");

    // And the work happened anyway.
    assert!(
        out.writes_to(target) >= 2,
        "both clears should be seen: {:?}",
        out.writes
    );
    assert!(matches!(out.witnessed(), Witness::Writes(n) if n >= 2));
}

/// The reference side of a comparison gets the same four answers as the
/// candidate side, so neither has to bracket the trace by hand.
#[test]
fn an_observed_run_reports_what_a_planted_call_reports() {
    let mut s = bare_session();
    // MOVE.B D0,(A0) ; RTS
    plant(&mut s, WORK_RAM, &[0x1080, 0x4E75]);
    s.mutate().unwrap().set_trace(true).unwrap();

    // Enter it as the game would: push a return address and run to it.
    {
        let mut m = s.mutate().unwrap();
        m.set_reg(0, "sr", 0x2700).unwrap();
        m.set_reg(0, "d0", 0x5A).unwrap();
        m.set_reg(0, "a0", u64::from(WORK_RAM + 0x900)).unwrap();
        m.write_bytes(0, STACK_TOP, &SENTINEL.to_be_bytes())
            .unwrap();
        m.set_reg(0, "a7", u64::from(STACK_TOP)).unwrap();
        m.set_reg(0, "pc", u64::from(WORK_RAM)).unwrap();
    }

    let out = s
        .mutate()
        .unwrap()
        .run_until_observed(0, &[SENTINEL], 2, RunUntilOptions::default())
        .unwrap();

    assert!(out.traced);
    assert_eq!(out.frames_crossed, 0);
    assert!(
        out.writes_to(WORK_RAM + 0x900) >= 1,
        "the store should be seen: {:?}",
        out.writes
    );
    assert!(matches!(out.witnessed(), Witness::Writes(n) if n >= 1));
}

/// Both sides answer the witness question through one code path, so a
/// comparison cannot be judged by two different rules.
#[test]
fn both_sides_report_no_witness_when_nothing_is_watching() {
    let mut s = bare_session();
    plant(&mut s, WORK_RAM, &[0x4E75]); // RTS

    let spec = CallSpec::new(0, WORK_RAM, STACK_TOP, SENTINEL);
    let call = s.mutate().unwrap().call(&spec).unwrap();
    assert_eq!(call.witnessed(), Witness::None);
    assert!(!call.traced);

    {
        let mut m = s.mutate().unwrap();
        m.write_bytes(0, STACK_TOP, &SENTINEL.to_be_bytes())
            .unwrap();
        m.set_reg(0, "a7", u64::from(STACK_TOP)).unwrap();
        m.set_reg(0, "pc", u64::from(WORK_RAM)).unwrap();
    }
    let window = s
        .mutate()
        .unwrap()
        .run_until_observed(0, &[SENTINEL], 2, RunUntilOptions::default())
        .unwrap();
    assert_eq!(window.witnessed(), Witness::None);
    assert!(!window.traced);
}

/// **Multiplicity**, the other thing a snapshot cannot see. Two deliveries to
/// one device register in a single window leave only the second in the latch,
/// so the first is unrecoverable from a before-and-after comparison.
///
/// `sis_diesound` issues `$3A` then `$3B`, which is this shape.
#[test]
fn two_deliveries_to_one_latch_are_both_counted() {
    let mut s = bare_session();
    // MOVE.B D0,(A0) ; MOVE.B D1,(A0) ; RTS
    plant(&mut s, WORK_RAM, &[0x1080, 0x1081, 0x4E75]);
    s.mutate().unwrap().set_trace(true).unwrap();

    let spec = CallSpec::new(0, WORK_RAM, STACK_TOP, SENTINEL)
        .with_reg("d0", 0x3A)
        .with_reg("d1", 0x3B)
        .with_reg("a0", u64::from(SOUND_COMMAND));
    let out = s.mutate().unwrap().call(&spec).unwrap();

    assert_eq!(
        out.writes_to(SOUND_COMMAND),
        2,
        "both deliveries, where the latch holds only the last: {:?}",
        out.writes
    );

    // The latch itself agrees that the first is gone.
    let cmd = s
        .device_registers("Sound")
        .into_iter()
        .find(|(n, _)| n == "CMD")
        .expect("the sound device reports its command latch")
        .1;
    assert_eq!(cmd, 0x3B, "only the second survived in the latch");
}

/// A window reports what it discarded rather than letting a caller's stale
/// events inflate the count, which is the way a hand-rolled bracket goes
/// wrong.
#[test]
fn an_observed_window_reports_the_events_it_discarded() {
    let mut s = bare_session();
    plant(&mut s, WORK_RAM, &[0x4E75]);
    s.mutate().unwrap().set_trace(true).unwrap();

    for i in 0..4u32 {
        s.mutate()
            .unwrap()
            .poke(0, WORK_RAM + 0xA00 + i, 1)
            .unwrap();
    }
    {
        let mut m = s.mutate().unwrap();
        m.write_bytes(0, STACK_TOP, &SENTINEL.to_be_bytes())
            .unwrap();
        m.set_reg(0, "a7", u64::from(STACK_TOP)).unwrap();
        m.set_reg(0, "pc", u64::from(WORK_RAM)).unwrap();
    }

    let out = s
        .mutate()
        .unwrap()
        .run_until_observed(0, &[SENTINEL], 2, RunUntilOptions::default())
        .unwrap();
    assert!(
        out.discarded > 0,
        "the pokes made before the window should be reported as discarded"
    );
    assert_eq!(
        out.writes_to(WORK_RAM + 0xA00),
        0,
        "and must not be counted as the window's own"
    );
}
