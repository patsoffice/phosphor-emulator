//! Skyhook booted from a real build, when one is available.
//!
//! Gated on `PHOSPHOR_SKYHOOK_ZIP` (the game's `build/skyhook.zip`); skips
//! without it, since the zip is built in another repository.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use phosphor_debugger::{Boot, Engine, Out};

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
                lenient: false,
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

fn text(r: phosphor_debugger::ToolResult) -> String {
    r.expect("tool succeeded")
        .into_iter()
        .filter_map(|o| match o {
            Out::Text(t) => Some(t),
            Out::Png(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The ELF files the build leaves beside the zip name the game's code: the
/// VBLANK handler's counter is labeled where the handler stores it, and the
/// running CPU's PC lands in a named function.
#[test]
fn the_build_elf_files_name_the_game() {
    let Ok(zip) = std::env::var("PHOSPHOR_SKYHOOK_ZIP") else {
        eprintln!("skipping: PHOSPHOR_SKYHOOK_ZIP is not set");
        return;
    };
    let dir = std::path::Path::new(&zip)
        .parent()
        .expect("the zip has a directory")
        .to_path_buf();
    let elfs: Vec<_> = ["game.elf", "bios.elf"]
        .iter()
        .map(|f| dir.join(f))
        .filter(|p| p.exists())
        .collect();
    if !elfs.iter().any(|p| p.ends_with("game.elf")) {
        eprintln!("skipping: no game.elf beside {zip}");
        return;
    }
    let mut e = Engine::new(
        Boot::Rom {
            machine: "skyhook".to_string(),
            rom_path: zip,
            lenient: false,
        },
        elfs,
        Arc::new(AtomicBool::new(false)),
    )
    .expect("skyhook boots with its ELF files");
    e.run_frames(FRAMES, false).unwrap();

    let vblank = e
        .addr_arg(0, &phosphor_debugger::args::Num::from("_vblank"), "addr")
        .expect("_vblank is a symbol");
    let d = text(e.disassemble(0, Some(vblank), 4));
    eprintln!("{d}");
    assert!(d.starts_with("_vblank:"), "{d}");
    assert!(d.contains("; vblank_count"), "{d}");

    let s = text(e.cpu_state(0));
    eprintln!("{s}");
    assert!(s.lines().nth(1).is_some_and(|l| l.contains('<')), "{s}");

    let v = text(e.read_var(0, "vblank_count"));
    eprintln!("{v}");
    assert!(v.contains("2 byte(s)"), "{v}");
}

/// A healthy build takes its VBLANK interrupt every frame and no fault: the
/// exception report is the first thing to read after a crash, so it must be
/// quiet when nothing is wrong.
#[test]
fn a_healthy_build_takes_interrupts_and_no_faults() {
    let Some(mut e) = skyhook() else { return };
    let r = text(e.run_frames(FRAMES, false));
    eprintln!("{r}");
    assert!(
        r.contains("exceptions: 0 fault(s), 0 trap(s), 0 halt(s)"),
        "{r}"
    );
    assert!(!r.contains(", 0 interrupt(s)"), "VBLANK is taken: {r}");
}
