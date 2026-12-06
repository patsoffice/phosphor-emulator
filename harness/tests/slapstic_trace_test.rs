//! ROM-gated slapstic trace test: boot Marble, trace the reset window,
//! and replay the log against the flat slapstic image.
//!
//! Gating follows `boot_check_test`: no ROM directory (`PHOSPHOR_ROMS`, else
//! `~/ws/mame-runtime/roms`) or no Marble set in it reads as a skip, so CI
//! stays green without ROMs. Everything past a successful boot is asserted
//! normally: the boot bank, the first switch, and a gapless replay.

use std::path::{Path, PathBuf};

use phosphor_core::core::machine::MachineCore;
use phosphor_harness::{load_revision_set, roms_dir};
use phosphor_machines::MarbleSystem;
use phosphor_machines::registry::find;

/// Resolve the ROM directory, or announce the skip and return `None`.
fn roms() -> Option<PathBuf> {
    let dir = roms_dir();
    if dir.is_none() {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
    }
    dir
}

/// Load Marble's default revision, or `None` when this collection cannot
/// supply it (wrong set, bad CRCs — a skip, not a failure).
fn rom_set(dir: &Path) -> Option<phosphor_machines::rom_loader::RomSet> {
    let entry = find("marblemadness").expect("marblemadness is registered");
    match load_revision_set(entry, dir.to_str().expect("rom dir is UTF-8"), 0) {
        Ok(set) => Some(set),
        Err(e) => {
            eprintln!("skipping marblemadness: {e}");
            None
        }
    }
}

/// The tap records the boot: bank 3 throughout, then a first switch, and
/// every windowed read replays to a byte inside the flat image.
#[test]
fn marble_reset_window_replays_clean() {
    let Some(dir) = roms() else { return };
    let Some(set) = rom_set(&dir) else { return };

    let mut sys = MarbleSystem::new();
    sys.load_rom_set(&set)
        .expect("the Marble set the registry names loads");
    MachineCore::reset(&mut sys);
    sys.board.set_slapstic_trace(true);
    for _ in 0..120 {
        sys.run_frame();
    }
    let events = sys.board.take_slapstic_events();
    assert!(
        !events.is_empty(),
        "a traced boot records slapstic activity"
    );

    // Power-on bank: every event up to the first bank change sees bank 3.
    assert_eq!(events[0].bank_before, 3, "the chip powers on to bank 3");
    let first_switch = events
        .iter()
        .position(|e| e.bank_before != e.bank_after)
        .expect("the boot switches banks within 120 frames");
    assert!(
        events[..first_switch].iter().all(|e| e.bank_after == 3),
        "no read sees another bank before the first switch"
    );
    let switch = &events[first_switch];
    assert!(
        switch.pc.is_some(),
        "the first switch carries the driving PC"
    );

    // Replay names every windowed read's source bank with no gaps.
    let sources = sys
        .board
        .replay_slapstic_log(&events)
        .expect("the traced window replays without gaps");
    assert!(!sources.is_empty(), "a traced boot performs windowed reads");
    assert_eq!(
        sources[0].bank, 3,
        "the first windowed reads see the boot bank"
    );
}
