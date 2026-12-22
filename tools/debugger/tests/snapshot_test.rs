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

/// Every logged event, in the order the log holds them, as
/// `history {json: true}` exports it.
fn logged_positions(e: &Engine) -> Vec<(u64, u64)> {
    let json = text(e.history(true));
    let doc: serde_json::Value = serde_json::from_str(&json).expect("a history document");
    doc["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|ev| {
            (
                ev["frame"].as_u64().expect("frame"),
                ev["cycle"].as_u64().expect("cycle"),
            )
        })
        .collect()
}

/// The replay log is kept sorted by position, and a restore must not break
/// that.
///
/// `restore` puts the machine back but used to leave the cursor, the index of
/// the first undelivered event, where it was. With the cursor ahead of the
/// machine, the next `input` computed its truncation point from there and
/// inserted the new event at the cursor, behind entries with later positions.
/// `marker_at`, `history` and `deliver_due` all read the log as sorted, and
/// `history {json: true}` exports the damaged order for a later `replay` to
/// take back, so the guard that hides it (a restore marks the timeline
/// unreplayable) does not outlive the damage.
#[test]
fn a_restore_leaves_the_replay_log_sorted() {
    let mut e = bare();

    text(e.run_frames(2, false));
    text(e.input("coin", true, None));
    text(e.snapshot("here"));

    // Run on and log more, so the cursor advances past the snapshot's place.
    text(e.run_frames(3, false));
    text(e.input("p1_start", true, None));

    text(e.restore("here"));

    // An input after the restore lands at the restored position, which is
    // behind events the log still holds.
    text(e.input("coin", false, None));

    let positions = logged_positions(&e);
    let mut sorted = positions.clone();
    sorted.sort_unstable();
    assert_eq!(
        positions, sorted,
        "the log must stay sorted by position; got {positions:?}"
    );
}

/// A restore rewinds the cursor rather than truncating, so an edge scheduled
/// for a frame the restore went behind is due again.
///
/// `input {frames: N}` logs the release at a future frame. Dropping those on a
/// restore would strand the control: running forward from the restored point
/// would press the button and never release it.
#[test]
fn a_restore_leaves_a_scheduled_release_still_due() {
    let mut e = bare();

    // Press now, release logged ten frames out.
    text(e.input("coin", true, Some(10)));
    let before = text(e.history(false));
    assert!(
        before.contains("2 event(s), 1 delivered"),
        "the press is delivered and the release is not: {before}"
    );

    text(e.snapshot("pressed"));
    // Run past the release, which delivers it.
    text(e.run_frames(12, false));
    let after = text(e.history(false));
    assert!(
        after.contains("2 event(s), 2 delivered"),
        "the release has fired: {after}"
    );

    // Back to before it fired: it has to be waiting again.
    text(e.restore("pressed"));
    let restored = text(e.history(false));
    assert!(
        restored.contains("2 event(s), 1 delivered"),
        "the release is due again rather than lost: {restored}"
    );

    // And running forward delivers it a second time.
    text(e.run_frames(12, false));
    let replayed = text(e.history(false));
    assert!(
        replayed.contains("2 event(s), 2 delivered"),
        "the release fires again on the way forward: {replayed}"
    );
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
