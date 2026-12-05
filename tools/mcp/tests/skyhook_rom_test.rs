//! Skyhook booted from a real build, when one is available.
//!
//! Gated on `PHOSPHOR_SKYHOOK_ZIP` (the game's `build/skyhook.zip`); skips
//! without it, since the zip is built in another repository.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use phosphor_mcp::{Boot, Engine, Out};

fn skyhook() -> Option<Engine> {
    let Ok(zip) = std::env::var("PHOSPHOR_SKYHOOK_ZIP") else {
        eprintln!("skipping: PHOSPHOR_SKYHOOK_ZIP is not set");
        return None;
    };
    Some(
        Engine::new(
            Boot::Rom {
                machine: "skyhook".to_string(),
                rom_path: zip,
            },
            Vec::new(),
            Arc::new(AtomicBool::new(false)),
        )
        .expect("skyhook boots from PHOSPHOR_SKYHOOK_ZIP"),
    )
}

/// Past the cartridge's first watchdog kick (frame 134 with the real BIOS).
const FRAMES: u64 = 200;

#[test]
fn screenshot_and_run_to_frame_match_a_straight_run() {
    let Some(mut e) = skyhook() else { return };
    e.run_frames(FRAMES, false).unwrap();
    let pc = e.session().pc(0);
    let state = e.session().save_state().unwrap();

    let outs = e.screenshot().unwrap();
    assert!(
        outs.iter()
            .any(|o| matches!(o, Out::Png(b) if b.starts_with(b"\x89PNG"))),
        "no PNG"
    );

    e.run_to_frame(FRAMES).unwrap();
    assert_eq!(e.session().pc(0), pc, "replay reached a different PC");
    assert!(
        e.session().save_state().unwrap() == state,
        "replay reached a different machine state"
    );
}
