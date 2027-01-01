//! `load_image`: a bare Marble Madness booted from a synthetic flat image.
//!
//! The image is the board's whole `maincpu` region (0x88000 bytes), zeros
//! except for reset vectors and a few 68000 instructions at `$100` that
//! store two markers into work RAM and then loop forever, storing a counter
//! and kicking the watchdog. The counter makes the RAM contents depend on
//! the exact cycle count, which is what a replay comparison needs.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use phosphor_core::core::watchpoint::WatchpointCondition;
use phosphor_debugger::engine::WatchKind;
use phosphor_debugger::{Boot, Engine, Out};

use phosphor_symbols::test_elf as elf;

use elf::Sym;

const IMAGE_LEN: usize = 0x88000;
/// The first marker's address: the start of the test ELF's `.bss`.
const MARKER: u32 = 0x40_0010;

/// A flat image whose program stores `marker` at `$400010` and `$C0DE` at
/// `$400012`, then loops storing an incrementing D0 at `$400014` and
/// kicking the watchdog at `$880000`.
fn image(marker: u16) -> Vec<u8> {
    let mut img = vec![0u8; IMAGE_LEN];
    // SSP = $00402000, PC = $00000100.
    img[..8].copy_from_slice(&[0x00, 0x40, 0x20, 0x00, 0x00, 0x00, 0x01, 0x00]);
    let m = marker.to_be_bytes();
    let code = [
        0x33, 0xFC, m[0], m[1], 0x00, 0x40, 0x00, 0x10, // MOVE.W #marker,$400010
        0x33, 0xFC, 0xC0, 0xDE, 0x00, 0x40, 0x00, 0x12, // MOVE.W #$C0DE,$400012
        0x33, 0xC0, 0x00, 0x40, 0x00, 0x14, // $110: MOVE.W D0,$400014
        0x33, 0xC0, 0x00, 0x88, 0x00, 0x00, // MOVE.W D0,$880000 (kick)
        0x52, 0x40, // ADDQ.W #1,D0
        0x60, 0xF0, // BRA.S $110
    ];
    img[0x100..0x100 + code.len()].copy_from_slice(&code);
    img
}

/// Write `bytes` under the temp directory, named for the test.
fn write_temp(test: &str, bytes: &[u8]) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "phosphor-mcp-flat-{}-{test}.bin",
        std::process::id()
    ));
    std::fs::write(&path, bytes).expect("writing the test image");
    path
}

fn bare(machine: &str, elfs: Vec<PathBuf>) -> Engine {
    Engine::new(
        Boot::Bare {
            machine: machine.to_string(),
        },
        elfs,
        Arc::new(AtomicBool::new(false)),
    )
    .expect("the bare machine builds")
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

fn load(e: &mut Engine, path: &std::path::Path) -> String {
    text(e.load_image(path.to_str().expect("UTF-8 temp path")))
}

#[test]
fn a_flat_image_boots_runs_and_reads_back_its_markers() {
    let path = write_temp("boots", &image(0x1234));
    let elf = elf::write_temp("flat-boots", &[Sym::object("marker", MARKER, 2, 2, true)]);
    let mut e = bare("marblemadness", vec![elf]);

    let s = load(&mut e, &path);
    assert!(s.contains("loaded 557056 bytes"), "{s}");
    assert!(s.contains("boot: flat image"), "{s}");
    assert!(s.contains("sha256 "), "{s}");
    assert!(s.contains("frame: 0"), "a fresh boot: {s}");

    let run = text(e.run_frames(10, false));
    assert!(!run.contains("watchdog fired"), "the program kicks: {run}");
    let mem = text(e.read_memory(0, MARKER, 4));
    assert!(mem.starts_with("$400010  12 34 C0 DE"), "{mem}");
    let var = text(e.read_var(0, "marker"));
    assert!(var.contains("= $1234"), "{var}");
    let cpu = text(e.cpu_state(0));
    assert!(cpu.contains("pc $00011"), "running the loop: {cpu}");
}

#[test]
fn bad_paths_wrong_sizes_and_other_machines_are_tool_errors() {
    let mut e = bare("marblemadness", Vec::new());

    let missing = std::env::temp_dir().join("phosphor-mcp-flat-no-such-image.bin");
    let err = e.load_image(missing.to_str().unwrap()).unwrap_err();
    assert!(err.contains("cannot open image"), "{err}");

    let dir = std::env::temp_dir();
    let err = e.load_image(dir.to_str().unwrap()).unwrap_err();
    assert!(err.contains("is not a file"), "{err}");

    for len in [IMAGE_LEN - 2, IMAGE_LEN + 2, 0x1000] {
        let short = write_temp(&format!("len{len}"), &vec![0u8; len]);
        let err = e.load_image(short.to_str().unwrap()).unwrap_err();
        assert!(
            err.contains(&format!("is {len} bytes")) && err.contains("exactly 557056 ($88000)"),
            "{err}"
        );
    }

    // Every failure left the bare machine as it was.
    let s = text(e.status());
    assert!(s.contains("bare (no ROMs loaded)"), "{s}");

    let path = write_temp("other", &image(1));
    let mut sky = bare("skyhook", Vec::new());
    let err = sky.load_image(path.to_str().unwrap()).unwrap_err();
    assert!(
        err.contains("skyhook cannot boot from a flat image") && err.contains("ROM set"),
        "{err}"
    );
}

#[test]
fn reload_picks_up_a_rewritten_image_and_run_to_frame_refuses_it_first() {
    let path = write_temp("reload", &image(0x1111));
    let mut e = bare("marblemadness", Vec::new());
    load(&mut e, &path);
    text(e.run_frames(2, false));
    assert!(text(e.read_memory(0, MARKER, 2)).starts_with("$400010  11 11"));

    std::fs::write(&path, image(0x2222)).unwrap();
    let s = text(e.status());
    assert!(s.contains("has changed on disk"), "{s}");
    let err = e.run_to_frame(2).unwrap_err();
    assert!(
        err.contains("has changed since it was loaded") && err.contains("reload"),
        "{err}"
    );
    // The refused rebuild left the machine where it was.
    assert_eq!(e.frame(), 2);

    let s = text(e.reload());
    assert!(
        !s.contains("has changed on disk"),
        "the new digest is taken: {s}"
    );
    text(e.run_frames(2, false));
    assert!(text(e.read_memory(0, MARKER, 2)).starts_with("$400010  22 22"));
    text(e.run_to_frame(3));
    assert!(text(e.read_memory(0, MARKER, 2)).starts_with("$400010  22 22"));
}

#[test]
fn run_to_frame_replays_the_image_and_the_pokes_exactly() {
    let path = write_temp("replay", &image(0x5A5A));
    let mut e = bare("marblemadness", Vec::new());
    load(&mut e, &path);
    text(e.run_frames(3, false));
    text(e.write_memory(0, 0x40_0020, &[0xAB, 0xCD]));
    text(e.run_frames(5, false));
    let straight = text(e.read_memory(0, MARKER, 32));
    let pc = text(e.cpu_state(0));
    assert!(straight.contains("AB CD"), "{straight}");

    let s = text(e.run_to_frame(8));
    assert!(s.contains("frame 0 -> 8"), "{s}");
    assert_eq!(text(e.read_memory(0, MARKER, 32)), straight);
    assert_eq!(text(e.cpu_state(0)), pc);
}

#[test]
fn load_image_clears_the_log_and_keeps_the_watches() {
    let path = write_temp("watches", &image(0x0F0F));
    let mut e = bare("marblemadness", Vec::new());
    text(e.write_memory(0, 0x40_0020, &[1]));
    text(e.watch(
        0,
        false,
        MARKER,
        2,
        WatchKind::Write,
        WatchpointCondition::Always,
    ));

    let s = load(&mut e, &path);
    assert!(s.contains("cleared 1 logged event(s)"), "{s}");
    assert!(s.contains("replay log: 0 event(s)"), "{s}");
    assert!(s.contains("#1 cpu0 write $400010-$400011"), "{s}");

    let run = text(e.run_frames(1, false));
    assert!(run.contains("watchpoint hits"), "{run}");
    assert!(run.contains("W $400010 = $0F0F"), "{run}");
}
