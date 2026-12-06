//! Markers, history export and replay across builds, the event trace, and
//! hang detection, on a bare Marble Madness running a synthetic flat image.
//!
//! The program stores a marker word, then loops storing an incrementing D0
//! and kicking the watchdog, so RAM and registers depend on the exact cycle
//! count: two runs that agree there agree everywhere that matters.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use phosphor_core::core::debug_trace::DebugEventKind;
use phosphor_debugger::engine::{HangCheck, Stop, Target};
use phosphor_debugger::{Boot, Engine, Out};

const IMAGE_LEN: usize = 0x88000;
const MARKER: u32 = 0x40_0010;
const POKED: u32 = 0x40_0020;

/// The program of `flat_image_test`: `marker` at `$400010`, then a loop at
/// `$110` storing D0 at `$400014`, kicking the watchdog and counting.
fn image(marker: u16) -> Vec<u8> {
    let mut img = vec![0u8; IMAGE_LEN];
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

fn write_image(test: &str, marker: u16) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "phosphor-mcp-history-{}-{test}.bin",
        std::process::id()
    ));
    std::fs::write(&path, image(marker)).unwrap();
    path
}

fn booted(path: &std::path::Path) -> Engine {
    let mut e = Engine::new(
        Boot::Bare {
            machine: "marblemadness".to_string(),
        },
        Vec::new(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    e.load_image(path.to_str().unwrap()).unwrap();
    e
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

/// Everything that should match between two runs at one place.
fn state(e: &mut Engine) -> (u64, u64, String, String) {
    let (f, c) = e.pos();
    (
        f,
        c,
        text(e.cpu_state(0)),
        text(e.read_memory(0, MARKER, 32)),
    )
}

#[test]
fn a_marker_mid_frame_is_reached_again_exactly() {
    let path = write_image("marker", 0x1111);
    let mut e = booted(&path);
    text(e.run_frames(5, false));
    // Part way into frame 6.
    text(e.trace(0, 37, 0));
    assert!(e.pos().1 > 0, "mid-frame");
    let m = text(e.mark("spot"));
    assert!(m.contains("marker \"spot\" at frame 5 cycle"), "{m}");
    let here = state(&mut e);

    text(e.run_frames(20, false));
    let back = text(e.run_to(&Target::Marker("spot".to_string())));
    assert!(back.contains("to marker \"spot\""), "{back}");
    assert_eq!(state(&mut e), here);

    // Marking again moves the label, and an unknown one lists the known.
    text(e.run_frames(3, false));
    let moved = text(e.mark("spot"));
    assert!(moved.contains("moved from frame 5"), "{moved}");
    let err = e.run_to(&Target::Marker("nope".to_string())).unwrap_err();
    assert!(err.contains("the markers are \"spot\""), "{err}");
}

#[test]
fn reload_with_replay_lands_where_it_was_on_the_rebuilt_game() {
    let path = write_image("reload", 0x1111);
    let mut e = booted(&path);
    text(e.run_frames(3, false));
    text(e.write_memory(0, POKED, &[0xAB]));
    text(e.mark("after-poke"));
    text(e.run_frames(3, false));

    // Same build: nothing to warn about.
    let same = text(e.reload_replay(None));
    assert!(same.contains("build: unchanged"), "{same}");
    assert_eq!(e.frame(), 6);

    // A rebuild: the replay says so and warns about the poke's address.
    std::fs::write(&path, image(0x2222)).unwrap();
    let r = text(e.reload_replay(None));
    assert!(r.contains("build: CHANGED"), "{r}");
    assert!(r.contains("1 replayed event(s) are memory pokes"), "{r}");
    assert_eq!(e.frame(), 6, "back where the session stood");
    let mem = text(e.read_memory(0, MARKER, 32));
    assert!(
        mem.starts_with("$400010  22 22"),
        "the new build runs: {mem}"
    );
    assert!(mem.contains("$400020  AB"), "the poke replayed: {mem}");

    let r = text(e.reload_replay(Some(Target::Marker("after-poke".to_string()))));
    assert!(r.contains("replayed to marker \"after-poke\""), "{r}");
    assert_eq!(e.frame(), 3);

    // A plain reload still clears the log.
    let s = text(e.reload());
    assert!(s.contains("replay log: 0 event(s)"), "{s}");
}

#[test]
fn a_history_export_replays_in_a_fresh_session_and_guards_the_build() {
    let path = write_image("export", 0x3333);
    let mut e = booted(&path);
    text(e.run_frames(4, false));
    text(e.write_memory(0, POKED, &[0x5A, 0xA5]));
    text(e.trace(0, 11, 0));
    text(e.mark("end"));
    let json = text(e.history(true));
    let here = state(&mut e);

    let mut fresh = booted(&path);
    let r = text(fresh.replay(&json, None, false));
    assert!(r.contains("build: unchanged"), "{r}");
    assert_eq!(
        state(&mut fresh),
        here,
        "replay lands on the exported place"
    );
    let listing = text(fresh.history(false));
    assert!(
        listing.contains("poke 2 byte(s) at $400020") && listing.contains("marker \"end\""),
        "{listing}"
    );

    // Another build is refused unless asked for, and then said.
    let other = write_image("export-other", 0x4444);
    let mut rebuilt = booted(&other);
    let err = rebuilt.replay(&json, None, false).unwrap_err();
    assert!(err.contains("allow_different_build"), "{err}");
    let r = text(rebuilt.replay(&json, None, true));
    assert!(r.contains("build: CHANGED"), "{r}");
    assert_eq!(rebuilt.pos(), (here.0, here.1));

    // Another machine is refused outright.
    let mut sky = Engine::new(
        Boot::Bare {
            machine: "skyhook".to_string(),
        },
        Vec::new(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let err = sky.replay(&json, None, true).unwrap_err();
    assert!(err.contains("recorded on marblemadness"), "{err}");
    assert!(sky.replay("{}", None, true).is_err());
}

#[test]
fn history_lists_events_and_marks_the_ones_still_to_come() {
    let path = write_image("listing", 0x5555);
    let mut e = booted(&path);
    text(e.run_frames(2, false));
    text(e.input("coin", true, Some(4)));
    let h = text(e.history(false));
    assert!(h.contains("history: 2 event(s), 1 delivered"), "{h}");
    assert!(h.contains("  frame      2 +      0  coin press"), "{h}");
    assert!(h.contains("* frame      6 +      0  coin release"), "{h}");
}

#[test]
fn the_event_trace_lists_bus_writes_capped_and_filtered() {
    let path = write_image("events", 0x6666);
    let mut e = booted(&path);
    let r = text(e.events(2, &[DebugEventKind::MemoryWrite], 20));
    assert!(r.contains("ran 2 frame(s)"), "{r}");
    assert!(r.contains("mem wr $400014"), "the loop's store: {r}");
    assert!(r.contains("(truncated:"), "capped at 20: {r}");
    let lines = r.lines().filter(|l| l.contains("mem wr")).count();
    assert_eq!(lines, 20, "{r}");

    // Only bus events of other kinds: the filter keeps none of the writes.
    let r = text(e.events(1, &[DebugEventKind::DmaRead], 20));
    assert!(r.contains("0 kept"), "{r}");
}

#[test]
fn a_tight_loop_stops_a_run_as_a_hang() {
    let path = write_image("hang", 0x7777);
    let mut e = booted(&path);
    let r = e
        .run_checked(
            100,
            false,
            Some(HangCheck {
                window: 16,
                frames: 10,
            }),
        )
        .unwrap();
    assert_eq!(r.stop, Stop::Hang, "{}", r.text);
    assert!(
        r.text
            .contains("hang: cpu0 (M68010) has ended 10 frames in a row inside $00011"),
        "{}",
        r.text
    );
    assert!(r.frames_run <= 11, "{}", r.text);
    // The sound CPU, held in reset, is never counted.
    assert!(!r.text.contains("cpu1"), "{}", r.text);
}
