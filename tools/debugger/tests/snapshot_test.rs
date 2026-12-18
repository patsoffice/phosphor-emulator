//! `snapshot`, `restore`, `diff` and `set_register` through the engine, as a
//! tool call delivers them.
//!
//! The pair exists because `mark` plus `reload {replay}` is a replay from
//! power-on: coming back to frame 10,000 costs ten thousand frames. A snapshot
//! costs the same wherever it was taken, which is what makes it usable at every
//! call site of a routine rather than once a session.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use phosphor_debugger::tools::dispatch;
use phosphor_debugger::{Boot, Engine, Out};
use serde_json::json;

const WORK_RAM: u64 = 0x40_0000;

fn bare() -> Engine {
    Engine::new(
        Boot::Bare {
            machine: "skyhook".to_string(),
        },
        Vec::new(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap()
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

fn err(r: phosphor_debugger::ToolResult) -> String {
    r.expect_err("tool failed")
}

#[test]
fn a_snapshot_restores_the_machine_and_the_clock() {
    let mut e = bare();
    text(dispatch(&mut e, "run_frames", json!({ "n": 3 })));
    text(dispatch(
        &mut e,
        "write_memory",
        json!({ "addr": WORK_RAM, "bytes": [0xAA] }),
    ));

    let taken = text(dispatch(&mut e, "snapshot", json!({ "label": "here" })));
    assert!(taken.contains("frame 3"), "{taken}");
    assert!(taken.contains("held: 1 of 8"), "{taken}");

    text(dispatch(&mut e, "run_frames", json!({ "n": 2 })));
    text(dispatch(
        &mut e,
        "write_memory",
        json!({ "addr": WORK_RAM, "bytes": [0xBB] }),
    ));

    let back = text(dispatch(&mut e, "restore", json!({ "label": "here" })));
    assert!(back.contains("frame 3"), "{back}");
    assert!(back.contains("was at frame 5"), "{back}");

    let mem = text(dispatch(
        &mut e,
        "read_memory",
        json!({ "addr": WORK_RAM, "len": 1 }),
    ));
    assert!(mem.contains("AA"), "the byte came back: {mem}");
}

/// A restore cannot be replayed, so it says so and the log stops being a way
/// back. `host_unreplayable` is the existing machinery for exactly this.
#[test]
fn a_restore_makes_the_timeline_unreplayable() {
    let mut e = bare();
    text(dispatch(&mut e, "run_frames", json!({ "n": 2 })));
    text(dispatch(&mut e, "snapshot", json!({ "label": "a" })));
    let back = text(dispatch(&mut e, "restore", json!({ "label": "a" })));
    assert!(back.contains("refused until a rebuild"), "{back}");

    let refused = err(dispatch(&mut e, "run_to_frame", json!({ "n": 1 })));
    assert!(
        refused.contains("snapshot") || refused.contains("replay"),
        "{refused}"
    );
}

#[test]
fn an_unknown_label_names_the_snapshots_there_are() {
    let mut e = bare();
    let none = err(dispatch(&mut e, "restore", json!({ "label": "nope" })));
    assert!(none.contains("none is held"), "{none}");

    text(dispatch(&mut e, "snapshot", json!({ "label": "start" })));
    let some = err(dispatch(&mut e, "restore", json!({ "label": "nope" })));
    assert!(some.contains("start"), "{some}");
}

/// Bounded, because each snapshot is the machine's whole writable state and an
/// agent taking one per experiment will not think to drop them.
#[test]
fn the_snapshot_store_is_bounded_and_says_how_to_make_room() {
    let mut e = bare();
    for i in 0..8 {
        text(dispatch(
            &mut e,
            "snapshot",
            json!({ "label": format!("s{i}") }),
        ));
    }
    let full = err(dispatch(&mut e, "snapshot", json!({ "label": "one more" })));
    assert!(full.contains("8 snapshots are already held"), "{full}");
    assert!(full.contains("reusing its label"), "{full}");

    // Reusing a label replaces rather than refusing.
    let reused = text(dispatch(&mut e, "snapshot", json!({ "label": "s0" })));
    assert!(reused.contains("replaced"), "{reused}");
    assert!(reused.contains("held: 8 of 8"), "{reused}");
}

#[test]
fn diff_names_the_field_and_the_address_that_changed() {
    let mut e = bare();
    text(dispatch(&mut e, "run_frames", json!({ "n": 1 })));
    text(dispatch(&mut e, "snapshot", json!({ "label": "before" })));
    text(dispatch(
        &mut e,
        "write_memory",
        json!({ "addr": WORK_RAM + 0x1C48, "bytes": [0x3A] }),
    ));

    let out = text(dispatch(&mut e, "diff", json!({ "label": "before" })));
    assert!(out.contains("Work RAM"), "{out}");
    assert!(out.contains("$401C48"), "the address, not an offset: {out}");
}

/// The honest null result: nothing differing is not proof nothing ran, because
/// a comparison cannot see a store of the value already present.
#[test]
fn diff_says_that_no_difference_is_not_proof() {
    let mut e = bare();
    text(dispatch(&mut e, "snapshot", json!({ "label": "x" })));
    let out = text(dispatch(&mut e, "diff", json!({ "label": "x" })));
    assert!(out.contains("nothing"), "{out}");
    assert!(
        out.contains("value already there"),
        "the caveat has to be in the report: {out}"
    );
}

/// Building the diff loads the snapshot to read its layout, so it has to leave
/// the machine where it was.
#[test]
fn diff_leaves_the_machine_where_it_was() {
    let mut e = bare();
    text(dispatch(&mut e, "run_frames", json!({ "n": 4 })));
    text(dispatch(&mut e, "snapshot", json!({ "label": "old" })));
    text(dispatch(&mut e, "run_frames", json!({ "n": 2 })));
    text(dispatch(
        &mut e,
        "write_memory",
        json!({ "addr": WORK_RAM, "bytes": [0x5A] }),
    ));

    text(dispatch(&mut e, "diff", json!({ "label": "old" })));

    assert_eq!(e.frame(), 6, "the frame counter came back");
    let mem = text(dispatch(
        &mut e,
        "read_memory",
        json!({ "addr": WORK_RAM, "len": 1 }),
    ));
    assert!(mem.contains("5A"), "and so did work RAM: {mem}");
}

#[test]
fn set_register_writes_by_name_and_reads_back() {
    let mut e = bare();
    text(dispatch(&mut e, "run_frames", json!({ "n": 1 })));
    let out = text(dispatch(
        &mut e,
        "set_register",
        json!({ "name": "d0", "value": "0x1234" }),
    ));
    assert!(out.contains("D0 = $1234"), "{out}");
    assert!(out.contains("logged for replay"), "{out}");

    let state = text(dispatch(&mut e, "cpu_state", json!({})));
    assert!(state.contains("1234"), "{state}");
}

/// Logged like a poke, so it survives a rebuild-and-replay: the register half
/// of a planted call is reproduced along with the memory half.
#[test]
fn a_logged_register_write_replays() {
    let mut e = bare();
    text(dispatch(&mut e, "run_frames", json!({ "n": 2 })));
    text(dispatch(
        &mut e,
        "set_register",
        json!({ "name": "d1", "value": 0x77 }),
    ));

    let history = text(dispatch(&mut e, "history", json!({})));
    assert!(history.contains("set d1"), "{history}");

    // Export, rebuild onto it, and the register write comes back.
    let json_history = text(dispatch(&mut e, "history", json!({ "json": true })));
    text(dispatch(
        &mut e,
        "replay",
        json!({ "history": json_history }),
    ));
    let state = text(dispatch(&mut e, "cpu_state", json!({})));
    assert!(state.contains("77"), "the replayed write: {state}");
}

/// A history from the version before `SetReg` existed is refused rather than
/// replayed with the register writes silently missing.
#[test]
fn an_older_history_version_is_refused() {
    let mut e = bare();
    let stale = json!({
        "phosphor_mcp_history": 1,
        "machine": "skyhook",
        "build": null,
        "frame": 0,
        "cycle": 0,
        "events": [],
    })
    .to_string();
    let refused = err(dispatch(&mut e, "replay", json!({ "history": stale })));
    assert!(refused.contains("format 1"), "{refused}");
}
