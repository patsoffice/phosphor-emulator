//! The binary over real stdio.
//!
//! stdout is the protocol, so anything else written there (a stray `println!`
//! in a library, a log line) corrupts the session. This drives a full round
//! trip and checks every stdout line is a JSON-RPC frame.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(60);

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    seen: Vec<String>,
}

impl Server {
    fn spawn(args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_phosphor-mcp"))
            .args(args)
            .env("RUST_LOG", "debug")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawning phosphor-mcp");
        let stdin = child.stdin.take();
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
        Self {
            child,
            stdin,
            lines,
            seen: Vec::new(),
        }
    }

    fn send(&mut self, msg: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    }

    /// Send a request and wait for the response with its id.
    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let line = self
                .lines
                .recv_timeout(TIMEOUT)
                .unwrap_or_else(|_| panic!("no response to {method} within {TIMEOUT:?}"));
            self.seen.push(line.clone());
            let v: Value = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {line:?}"));
            if v["id"] == json!(id) {
                return v;
            }
        }
    }

    fn call(&mut self, id: u64, tool: &str, args: Value) -> Value {
        let r = self.request(id, "tools/call", json!({"name": tool, "arguments": args}));
        assert!(r.get("error").is_none(), "{tool}: protocol error {r}");
        r["result"].clone()
    }

    /// Close stdin, wait for exit, and return every stdout line seen.
    fn finish(mut self) -> Vec<String> {
        drop(self.stdin.take());
        for _ in 0..600 {
            if self.child.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        self.seen.extend(self.lines.try_iter());
        self.seen
    }
}

fn first_text(result: &Value) -> String {
    result["content"]
        .as_array()
        .and_then(|c| c.iter().find(|b| b["type"] == "text"))
        .and_then(|b| b["text"].as_str())
        .unwrap_or_default()
        .to_string()
}

#[test]
fn a_full_round_trip_writes_only_protocol_frames_to_stdout() {
    // Launched with no arguments, as a project config does: the session
    // chooses the machine through open.
    let mut s = Server::spawn(&[]);

    let init = s.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "stdio-test", "version": "0"}
        }),
    );
    assert!(init["result"]["serverInfo"].is_object(), "{init}");
    s.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));

    let tools = s.request(2, "tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .expect("a tool list")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for want in [
        "status",
        "open",
        "reload",
        "load_image",
        "where",
        "mark",
        "history",
        "replay",
        "events",
        "video",
        "run_frames",
        "run_to_frame",
        "cpu_state",
        "disassemble",
        "read_memory",
        "write_memory",
        "trace",
        "watch",
        "unwatch",
        "input",
        "trackball",
        "screenshot",
    ] {
        assert!(names.contains(&want), "missing tool {want}: {names:?}");
    }

    // No ROM path: the machine is built with blank memory.
    let opened = s.call(3, "open", json!({"machine": "skyhook"}));
    assert_eq!(opened["isError"], json!(false), "{opened}");
    let t = first_text(&opened);
    assert!(t.contains("machine: skyhook"), "{t}");
    assert!(t.contains("bare (no ROMs loaded)"), "{t}");

    // A failed open says why and leaves the open machine in place.
    let missing = s.call(
        30,
        "open",
        json!({"machine": "skyhook", "rom_path": "/no/such/skyhook.zip"}),
    );
    assert_eq!(missing["isError"], json!(true), "{missing}");
    let status = s.call(31, "status", json!({}));
    assert!(
        first_text(&status).contains("bare (no ROMs loaded)"),
        "{status}"
    );

    let run = s.call(4, "run_frames", json!({"n": 3}));
    assert!(first_text(&run).contains("frame 0 -> 3"), "{run}");

    // The number rule, end to end: a bare digit string is a tool error.
    let bad = s.call(5, "read_memory", json!({"addr": "400000", "len": 4}));
    assert_eq!(bad["isError"], json!(true), "{bad}");
    assert!(first_text(&bad).contains("ambiguous"), "{bad}");

    let wrote = s.call(
        6,
        "write_memory",
        json!({"addr": "$400000", "bytes": [1, "0x02", 255]}),
    );
    assert!(
        first_text(&wrote).contains("read back: 01 02 FF"),
        "{wrote}"
    );
    let read = s.call(7, "read_memory", json!({"addr": 4194304, "len": 3}));
    assert!(first_text(&read).contains("01 02 FF"), "{read}");

    let shot = s.call(8, "screenshot", json!({}));
    let image = shot["content"]
        .as_array()
        .and_then(|c| c.iter().find(|b| b["type"] == "image"))
        .unwrap_or_else(|| panic!("no image content: {shot}"));
    assert_eq!(image["mimeType"], "image/png");
    assert!(
        image["data"]
            .as_str()
            .is_some_and(|d| d.starts_with("iVBOR"))
    );

    let lines = s.finish();
    assert!(!lines.is_empty());
    for line in lines {
        let v: Value = serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("stdout carried a non-protocol line ({e}): {line:?}"));
        assert_eq!(v["jsonrpc"], "2.0", "{line}");
    }
}

#[test]
fn without_a_machine_tools_say_how_to_open_one() {
    let mut s = Server::spawn(&[]);
    s.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "stdio-test", "version": "0"}
        }),
    );
    s.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let r = s.call(2, "status", json!({}));
    assert_eq!(r["isError"], json!(true), "{r}");
    assert!(first_text(&r).contains("call open"), "{r}");
    s.finish();
}

/// A fresh clone has no build/ until `make` runs. The launch boot fails,
/// the server stays up, and every tool says why, naming the directory a
/// relative path resolved against.
#[test]
fn a_missing_rom_zip_is_reported_with_the_directory_it_was_looked_for_in() {
    let mut s = Server::spawn(&["--machine", "skyhook", "--rom", "build/no-such.zip"]);
    s.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "stdio-test", "version": "0"}
        }),
    );
    s.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let r = s.call(2, "status", json!({}));
    assert_eq!(r["isError"], json!(true), "{r}");
    let t = first_text(&r);
    assert!(t.contains("launch boot failed"), "{t}");
    assert!(t.contains("relative paths resolve against /"), "{t}");
    assert!(t.contains("Build the ROM zip"), "{t}");
    s.finish();
}
