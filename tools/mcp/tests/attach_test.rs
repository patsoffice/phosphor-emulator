//! `phosphor-mcp --attach`: the binary over stdio, forwarding to a debug
//! socket that a host thread here serves the way the frontend does.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use phosphor_debugger::remote::DebugSocket;
use phosphor_debugger::tools::dispatch;
use phosphor_debugger::{Boot, Engine};
use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(60);

struct Client {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl Client {
    fn spawn(socket: &PathBuf) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_phosphor-mcp"))
            .arg("--attach")
            .arg(socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawning phosphor-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut c = Self {
            child,
            stdin,
            lines,
        };
        c.request(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "attach-test", "version": "0"}
            }),
        );
        c.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        c
    }

    fn send(&mut self, msg: Value) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let line = self
                .lines
                .recv_timeout(TIMEOUT)
                .unwrap_or_else(|_| panic!("no response to {method}"));
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == json!(id) {
                return v;
            }
        }
    }

    /// A tool call's text, and whether it was a tool error.
    fn call(&mut self, id: u64, tool: &str, args: Value) -> (String, bool) {
        let r = self.request(id, "tools/call", json!({"name": tool, "arguments": args}));
        let result = &r["result"];
        let text = result["content"]
            .as_array()
            .and_then(|c| c.iter().find(|b| b["type"] == "text"))
            .and_then(|b| b["text"].as_str())
            .unwrap_or_default()
            .to_string();
        (text, result["isError"].as_bool().unwrap_or(false))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// A host thread serving the socket until `stop`.
fn host(path: PathBuf, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    let (ready, bound) = channel();
    let h = std::thread::spawn(move || {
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
    h
}

#[test]
fn an_attached_server_forwards_calls_and_refuses_open() {
    let path =
        std::env::temp_dir().join(format!("phosphor-mcp-attach-{}.sock", std::process::id()));
    let mut c = Client::spawn(&path);

    // No frontend yet: the call says how to start one, and the next call
    // connects once one is up.
    let (t, err) = c.call(2, "status", json!({}));
    assert!(err && t.contains("no frontend is serving"), "{t}");

    let stop = Arc::new(AtomicBool::new(false));
    let h = host(path.clone(), stop.clone());
    let (t, err) = c.call(3, "status", json!({}));
    assert!(!err && t.contains("machine: skyhook"), "{t}");
    let (t, _) = c.call(4, "run_frames", json!({"n": 5}));
    assert!(t.contains("frame 0 -> 5"), "{t}");
    let (t, err) = c.call(5, "read_memory", json!({"addr": "400000"}));
    assert!(
        err && t.contains("ambiguous"),
        "errors come back as tool errors: {t}"
    );
    let (t, err) = c.call(6, "open", json!({"machine": "joust"}));
    assert!(err && t.contains("not available attached"), "{t}");

    // A client cancel stops a long run at its next frame.
    c.send(json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": {"name": "run_frames", "arguments": {"n": 10_000_000}}
    }));
    std::thread::sleep(Duration::from_millis(300));
    c.send(json!({
        "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": 7, "reason": "test"}
    }));
    let (t, _) = c.call(8, "status", json!({}));
    assert!(
        t.contains("machine: skyhook"),
        "the session goes on after a cancel: {t}"
    );

    stop.store(true, Ordering::SeqCst);
    h.join().unwrap();
}
