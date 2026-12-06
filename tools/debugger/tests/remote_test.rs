//! The debug socket end to end: a host thread owning the engine and polling
//! the socket, as the frontend's loop does, and a client calling tools.

#![cfg(unix)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use phosphor_debugger::remote::{DebugClient, DebugSocket};
use phosphor_debugger::tools::dispatch;
use phosphor_debugger::{Boot, Engine, Out};
use serde_json::json;

fn socket_path(test: &str) -> PathBuf {
    std::env::temp_dir().join(format!("phosphor-dbg-{}-{test}.sock", std::process::id()))
}

/// A host thread: builds the engine, binds the socket, and serves calls
/// until `stop` is set. Returns once the socket is bound.
fn host(path: PathBuf, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    let (ready, bound) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut e = Engine::new(
            Boot::Bare {
                machine: "skyhook".to_string(),
            },
            Vec::new(),
            cancel.clone(),
        )
        .unwrap();
        let socket = DebugSocket::bind(&path, cancel).unwrap();
        ready.send(()).unwrap();
        while !stop.load(Ordering::SeqCst) {
            match socket.try_take() {
                Some(mut call) => {
                    let (tool, args) = call.take();
                    call.answer(dispatch(&mut e, &tool, args));
                }
                None => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    });
    bound.recv().unwrap();
    handle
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
fn calls_cross_the_socket_with_text_images_and_errors() {
    let path = socket_path("calls");
    let stop = Arc::new(AtomicBool::new(false));
    let h = host(path.clone(), stop.clone());

    let mut c = DebugClient::connect(&path).unwrap();
    assert!(text(c.call("status", json!({}))).contains("machine: skyhook"));
    assert!(text(c.call("run_frames", json!({"n": 4}))).contains("frame 0 -> 4"));
    let shot = c.call("screenshot", json!(null)).unwrap();
    let png = shot
        .iter()
        .find_map(|o| match o {
            Out::Png(b) => Some(b),
            Out::Text(_) => None,
        })
        .expect("the image survives the trip");
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    let err = c.call("fly", json!({})).unwrap_err();
    assert!(err.contains("no tool called"), "{err}");

    // The next client gets the same machine once the first has gone.
    drop(c);
    let mut again = DebugClient::connect(&path).unwrap();
    assert!(text(again.call("status", json!({}))).contains("frame: 4"));

    stop.store(true, Ordering::SeqCst);
    h.join().unwrap();
    assert!(!path.exists(), "the socket file goes with the host");
}

#[test]
fn a_cancel_stops_a_long_run_at_the_next_frame() {
    let path = socket_path("cancel");
    let stop = Arc::new(AtomicBool::new(false));
    let h = host(path.clone(), stop.clone());

    let mut c = DebugClient::connect(&path).unwrap();
    let mut canceler = c.canceler().unwrap();
    let run = std::thread::spawn(move || text(c.call("run_frames", json!({"n": 10_000_000}))));
    std::thread::sleep(Duration::from_millis(300));
    canceler.cancel().unwrap();
    let r = run.join().unwrap();
    assert!(r.contains("stopped: canceled"), "{r}");

    stop.store(true, Ordering::SeqCst);
    h.join().unwrap();
}

#[test]
fn a_socket_in_use_is_refused_and_a_stale_one_replaced() {
    let path = socket_path("inuse");
    let stop = Arc::new(AtomicBool::new(false));
    let h = host(path.clone(), stop.clone());
    let err = DebugSocket::bind(&path, Arc::new(AtomicBool::new(false))).err();
    assert!(
        err.is_some_and(|e| e.to_string().contains("in use")),
        "a live socket is not taken over"
    );
    stop.store(true, Ordering::SeqCst);
    h.join().unwrap();

    // A file nobody answers on, as a crash leaves.
    std::fs::write(&path, b"").unwrap();
    let s = DebugSocket::bind(&path, Arc::new(AtomicBool::new(false))).unwrap();
    drop(s);
}
