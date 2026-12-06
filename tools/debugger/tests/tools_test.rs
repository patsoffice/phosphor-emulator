//! Tool calls by name with JSON arguments, as a socket or stdio delivers
//! them.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use phosphor_debugger::tools::dispatch;
use phosphor_debugger::{Boot, Engine, Out};
use serde_json::json;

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

#[test]
fn calls_by_name_reach_the_engine() {
    let mut e = bare();
    assert!(text(dispatch(&mut e, "status", json!(null))).contains("machine: skyhook"));
    assert!(text(dispatch(&mut e, "status", json!({}))).contains("frame: 0"));
    let r = text(dispatch(&mut e, "run_frames", json!({"n": 3})));
    assert!(r.contains("frame 0 -> 3"), "{r}");
    let w = text(dispatch(
        &mut e,
        "write_memory",
        json!({"addr": "0x400000", "bytes": [1, "0x02"]}),
    ));
    assert!(w.contains("read back: 01 02"), "{w}");
    let back = text(dispatch(&mut e, "run_to_frame", json!({"n": 3})));
    assert!(back.contains("frame 0 -> 3"), "{back}");
}

#[test]
fn bad_names_and_arguments_are_tool_errors() {
    let mut e = bare();
    let err = dispatch(&mut e, "fly", json!({})).unwrap_err();
    assert!(err.contains("no tool called \"fly\""), "{err}");
    let err = dispatch(&mut e, "run_frames", json!({"n": "lots"})).unwrap_err();
    assert!(err.contains("arguments for run_frames"), "{err}");
    let err = dispatch(&mut e, "read_memory", json!({"addr": "400000"})).unwrap_err();
    assert!(
        err.contains("ambiguous"),
        "the number rule still applies: {err}"
    );
    let err = dispatch(&mut e, "open", json!({"machine": "skyhook"})).unwrap_err();
    assert!(err.contains("open creates the engine"), "{err}");
}
