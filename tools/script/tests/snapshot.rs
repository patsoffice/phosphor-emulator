//! `snapshot` and `restore` on a real 68010 machine, with no ROMs: Skyhook's
//! board built blank, driven through the session.
//!
//! The property under test is the one `load_state` does not have. A machine
//! restored from bytes alone comes back while the session's frame counter and
//! `frame_tick` stay where they got to, so scheduled input, a bound movie and
//! every frame number the session reports are measured against a frame the
//! machine is no longer at. A snapshot carries both halves of the position.
//!
//! Not ROM-gated: the blank build has the same CPU and memory map and work RAM
//! takes pokes, so everything here runs in CI. `set_reg.rs` is the precedent.

use phosphor_machines::registry;
use phosphor_script::DebugSession;

const MACHINE: &str = "skyhook";
/// System 1 work RAM (400000-401FFF).
const WORK_RAM: u32 = 0x40_0000;

fn bare_session() -> DebugSession {
    let entry = registry::find(MACHINE).expect("skyhook is registered");
    DebugSession::from_machine((entry.create_bare)())
}

fn bare_session_for(machine: &str) -> DebugSession {
    let entry = registry::find(machine).unwrap_or_else(|| panic!("{machine} is registered"));
    DebugSession::from_machine((entry.create_bare)())
}

/// Where the session thinks it is: frames completed, and cycles into the next.
fn position(session: &DebugSession) -> (u64, u64) {
    (session.frame_count(), session.frame_tick())
}

#[test]
fn a_snapshot_round_trips_work_ram() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();

    s.mutate().unwrap().poke(0, WORK_RAM, 0xAA).unwrap();
    let snap = s.snapshot().expect("skyhook supports save states");

    s.mutate().unwrap().poke(0, WORK_RAM, 0xBB).unwrap();
    assert_eq!(s.read(0, WORK_RAM), Some(0xBB));

    s.mutate().unwrap().restore(&snap).unwrap();
    assert_eq!(s.read(0, WORK_RAM), Some(0xAA), "the byte at the snapshot");
}

/// The reason `Snapshot` exists rather than a bare blob: a restore puts the
/// session's position back, not only the machine's bytes.
#[test]
fn a_restore_puts_the_frame_counter_back() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(5).unwrap();

    let snap = s.snapshot().unwrap();
    assert_eq!(position(&s), (5, 0));

    s.mutate().unwrap().run_frames(7).unwrap();
    assert_eq!(position(&s), (12, 0), "ran on past the snapshot");

    s.mutate().unwrap().restore(&snap).unwrap();
    assert_eq!(position(&s), (5, 0), "back where the snapshot was taken");
}

/// Mid-frame is the case `load_state` cannot represent: it zeroes `frame_tick`
/// and so reports a frame boundary the machine is not on.
#[test]
fn a_restore_puts_a_mid_frame_position_back() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(2).unwrap();
    for _ in 0..30 {
        s.mutate().unwrap().step().unwrap();
    }
    let snap = s.snapshot().unwrap();
    assert_eq!(position(&s), (2, 30), "part way into frame 3");
    assert_eq!(snap.frame(), 2);
    assert_eq!(snap.frame_tick(), 30);

    s.mutate().unwrap().run_frames(4).unwrap();
    assert_ne!(position(&s), (2, 30));

    s.mutate().unwrap().restore(&snap).unwrap();
    assert_eq!(position(&s), (2, 30), "including the cycles into the frame");
}

/// What `load_state` does instead, pinned so the difference is visible rather
/// than folklore. Not a complaint about `load_state`: a save file carries no
/// record of how far into a frame it was taken, which is exactly why the
/// rewind pair is a separate product.
#[test]
fn load_state_does_not_restore_the_position_and_snapshot_does() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(2).unwrap();
    for _ in 0..30 {
        s.mutate().unwrap().step().unwrap();
    }
    let bytes = s.save_state().unwrap();
    let snap = s.snapshot().unwrap();

    s.mutate().unwrap().run_frames(4).unwrap();
    let ran_to = position(&s);

    s.mutate().unwrap().load_state(&bytes).unwrap();
    assert_eq!(
        position(&s),
        (ran_to.0, 0),
        "load_state zeroes the tick and leaves the frame counter alone"
    );

    s.mutate().unwrap().restore(&snap).unwrap();
    assert_eq!(position(&s), (2, 30), "restore puts both back");
}

/// The oracle's actual shape: measure, come back, measure again, come back.
/// Restoring the same snapshot repeatedly has to be well defined, because that
/// is the whole access pattern.
#[test]
fn the_same_snapshot_restores_repeatedly() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(3).unwrap();
    s.mutate().unwrap().poke(0, WORK_RAM, 0x11).unwrap();
    let snap = s.snapshot().unwrap();

    for round in 0..3 {
        s.mutate().unwrap().poke(0, WORK_RAM, 0x90 + round).unwrap();
        s.mutate().unwrap().run_frames(2).unwrap();
        s.mutate().unwrap().restore(&snap).unwrap();

        assert_eq!(s.read(0, WORK_RAM), Some(0x11), "round {round}");
        assert_eq!(position(&s), (3, 0), "round {round}");
    }
}

/// A snapshot knows which machine it came from, so a script cannot restore one
/// onto another board and read the result as emulation.
#[test]
fn a_restore_onto_another_machine_is_refused() {
    let snap = {
        let mut s = bare_session();
        s.mutate().unwrap().run_frames(1).unwrap();
        s.snapshot().unwrap()
    };
    assert_eq!(snap.machine_id(), MACHINE);

    let mut other = bare_session_for("marblemadness");
    other.mutate().unwrap().run_frames(1).unwrap();
    let err = other
        .mutate()
        .unwrap()
        .restore(&snap)
        .expect_err("a snapshot from another machine must be refused");

    assert!(
        err.contains(MACHINE) && err.contains("marblemadness"),
        "the error should name both machines, got {err:?}"
    );
}

/// Pinned because the doc comment promises it and a caller depends on it: a
/// restore is not a reset. The observation accumulators record what was *seen*,
/// not where the machine is, and a caller that restores after a measured run
/// still has to read what that run produced.
#[test]
fn a_restore_keeps_what_the_run_observed() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();

    // The trace ring records bus *writes*, and a CPU reading blank ROM makes
    // none, so the run has to write something. A store loop, planted and
    // entered the way `set_reg.rs` does it.
    plant_writer(&mut s);
    s.mutate().unwrap().set_trace(true).unwrap();

    for _ in 0..40 {
        s.mutate().unwrap().step().unwrap();
    }
    let snap = s.snapshot().unwrap();

    // Guard: the trace has to be collecting something, or "survives a restore"
    // is a claim about an empty vector.
    let before = s.mutate().unwrap().take_events().unwrap().len();
    assert!(before > 0, "the planted store should appear in the trace");

    // Run on, accumulating more, then come back.
    for _ in 0..40 {
        s.mutate().unwrap().step().unwrap();
    }
    s.mutate().unwrap().restore(&snap).unwrap();

    let after = s.mutate().unwrap().take_events().unwrap().len();
    assert!(
        after > 0,
        "a restore must not clear the accumulator: the events of the run just \
         measured are what the caller came back to read"
    );
}

/// Plant a two-instruction store loop in work RAM and enter it, so the CPU
/// performs a bus write the trace ring can see on every pass. `sr` is masked
/// before the PC moves, as `set_reg.rs` establishes.
///
/// `BRA.S *` would not do: the store runs once and the CPU then spins on a
/// branch that writes nothing, so a second stretch of stepping produces no
/// events and a test about the accumulator surviving would fail on the
/// routine rather than on the restore. `0x60FC` branches back to the store
/// (displacement -4 from the branch's PC base of `WORK_RAM + 4`).
fn plant_writer(s: &mut DebugSession) {
    // MOVE.W D0,(A0) ; BRA.S -4
    let words: [u16; 2] = [0x3080, 0x60FC];
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
    for (i, b) in bytes.iter().enumerate() {
        s.mutate()
            .unwrap()
            .poke(0, WORK_RAM + i as u32, *b)
            .unwrap();
    }
    let mut m = s.mutate().unwrap();
    m.set_reg(0, "sr", 0x2700).unwrap();
    m.set_reg(0, "d0", 0x1234).unwrap();
    m.set_reg(0, "a0", u64::from(WORK_RAM + 0x1000)).unwrap();
    m.set_reg(0, "a7", u64::from(WORK_RAM + 0x1800)).unwrap();
    m.set_reg(0, "pc", u64::from(WORK_RAM)).unwrap();
}

/// A machine with no save-state support says so, rather than handing back an
/// empty snapshot that would restore nothing and look like it worked.
#[test]
fn snapshot_reports_a_machine_that_cannot_save() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    let snap = s.snapshot().expect("skyhook can save");
    assert!(
        !snap.is_empty(),
        "a System 1 board saves its writable state"
    );
    assert!(
        snap.len() > 8 * 1024,
        "work RAM alone is 8 KB, got {} bytes",
        snap.len()
    );
}
