//! The debug socket: tool calls to an engine in another process, over a
//! local Unix-domain socket, with nothing but std.
//!
//! The frontend binds a [`DebugSocket`] when launched with
//! `--debug-socket PATH` and polls it from its loop at a point where the
//! machine is free. `phosphor-mcp --attach PATH` connects a [`DebugClient`]
//! and forwards each MCP tool call through it. Design:
//! `docs/designs/mcp-frontend-attach.md`.
//!
//! The wire format is one JSON object per line. A request is
//! `{"id": N, "tool": "run_frames", "arguments": {...}}`, the arguments as
//! MCP's `tools/call` carries them; `{"cancel": true}` asks a running call
//! to stop at its next frame. A reply is `{"id": N, "ok": [...]}`, each block
//! `{"text": "..."}` or `{"png": "<base64>"}`, or `{"id": N, "error": "..."}`.
//!
//! One client at a time: a second connection waits until the first closes.
//! The socket file is made readable and writable by its owner only, and
//! nothing listens on the network.

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use base64::Engine as _;
use serde_json::{Value, json};

#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

use crate::engine::{Out, ToolResult};

/// A tool call that arrived on the socket, waiting for the host to run it.
pub struct Pending {
    id: Value,
    tool: String,
    arguments: Value,
    reply: mpsc::Sender<String>,
}

impl Pending {
    pub fn tool(&self) -> &str {
        &self.tool
    }

    pub fn arguments(&self) -> &Value {
        &self.arguments
    }

    /// The tool name and arguments, for [`crate::tools::dispatch`].
    pub fn take(&mut self) -> (String, Value) {
        (
            std::mem::take(&mut self.tool),
            std::mem::take(&mut self.arguments),
        )
    }

    /// Send the result back. A client that has gone away loses it.
    pub fn answer(self, result: ToolResult) {
        let line = encode_reply(&self.id, result);
        let _ = self.reply.send(line);
    }
}

/// A bound debug socket.
pub struct DebugSocket {
    path: PathBuf,
    calls: mpsc::Receiver<Pending>,
}

impl DebugSocket {
    /// Bind `path` and start accepting. A file left by a session that is
    /// gone is replaced; one something still answers on is an error.
    /// `cancel` is set by a client's cancel line, for the engine's run
    /// loops to see.
    #[cfg(unix)]
    pub fn bind(path: &Path, cancel: Arc<AtomicBool>) -> io::Result<Self> {
        if path.exists() {
            if UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("{} is in use by another session", path.display()),
                ));
            }
            std::fs::remove_file(path)?;
        }
        let listener = UnixListener::bind(path)?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        let (tx, calls) = mpsc::channel();
        std::thread::Builder::new()
            .name("debug-socket".to_string())
            .spawn(move || accept_loop(listener, tx, cancel))?;
        Ok(Self {
            path: path.to_path_buf(),
            calls,
        })
    }

    #[cfg(not(unix))]
    pub fn bind(_path: &Path, _cancel: Arc<AtomicBool>) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the debug socket needs Unix-domain sockets",
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The next call waiting, without blocking.
    pub fn try_take(&self) -> Option<Pending> {
        self.calls.try_recv().ok()
    }
}

impl Drop for DebugSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Accept clients one at a time; each is read until it closes.
#[cfg(unix)]
fn accept_loop(listener: UnixListener, calls: mpsc::Sender<Pending>, cancel: Arc<AtomicBool>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let Ok(writer) = stream.try_clone() else {
            continue;
        };
        let (reply, replies) = mpsc::channel::<String>();
        // Replies are written on their own thread, so a slow client never
        // blocks the host that answers.
        let writing = std::thread::spawn(move || {
            let mut writer = writer;
            for line in replies {
                if writer.write_all(line.as_bytes()).is_err() || writer.flush().is_err() {
                    break;
                }
            }
        });
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(&line) {
                Ok(msg) if msg.get("cancel").and_then(Value::as_bool) == Some(true) => {
                    cancel.store(true, Ordering::SeqCst);
                }
                Ok(msg) => {
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    let Some(tool) = msg.get("tool").and_then(Value::as_str) else {
                        let _ = reply.send(encode_reply(
                            &id,
                            Err("a request needs a \"tool\" name".to_string()),
                        ));
                        continue;
                    };
                    let pending = Pending {
                        id,
                        tool: tool.to_string(),
                        arguments: msg.get("arguments").cloned().unwrap_or(Value::Null),
                        reply: reply.clone(),
                    };
                    if calls.send(pending).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let _ = reply.send(encode_reply(
                        &Value::Null,
                        Err(format!("a request line is not JSON: {e}")),
                    ));
                }
            }
        }
        drop(reply);
        let _ = writing.join();
    }
}

fn encode_reply(id: &Value, result: ToolResult) -> String {
    let msg = match result {
        Ok(outs) => {
            let blocks: Vec<Value> = outs
                .into_iter()
                .map(|o| match o {
                    Out::Text(t) => json!({ "text": t }),
                    Out::Png(b) => {
                        json!({ "png": base64::engine::general_purpose::STANDARD.encode(b) })
                    }
                })
                .collect();
            json!({ "id": id, "ok": blocks })
        }
        Err(e) => json!({ "id": id, "error": e }),
    };
    format!("{msg}\n")
}

fn decode_reply(msg: &Value) -> ToolResult {
    if let Some(e) = msg.get("error").and_then(Value::as_str) {
        return Err(e.to_string());
    }
    let blocks = msg
        .get("ok")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("a reply with neither ok nor error: {msg}"))?;
    blocks
        .iter()
        .map(|b| {
            if let Some(t) = b.get("text").and_then(Value::as_str) {
                Ok(Out::Text(t.to_string()))
            } else if let Some(p) = b.get("png").and_then(Value::as_str) {
                base64::engine::general_purpose::STANDARD
                    .decode(p)
                    .map(Out::Png)
                    .map_err(|e| format!("a reply's PNG is not base64: {e}"))
            } else {
                Err(format!("a reply block of no known kind: {b}"))
            }
        })
        .collect()
}

/// A connection to a debug socket, for a process that forwards tool calls
/// (phosphor-mcp `--attach`) and for tests.
pub struct DebugClient {
    #[cfg(unix)]
    writer: UnixStream,
    #[cfg(unix)]
    reader: BufReader<UnixStream>,
    next_id: u64,
}

impl DebugClient {
    #[cfg(unix)]
    pub fn connect(path: &Path) -> io::Result<Self> {
        let writer = UnixStream::connect(path)?;
        let reader = BufReader::new(writer.try_clone()?);
        Ok(Self {
            writer,
            reader,
            next_id: 1,
        })
    }

    #[cfg(not(unix))]
    pub fn connect(_path: &Path) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the debug socket needs Unix-domain sockets",
        ))
    }

    /// A handle that can send a cancel while a call is waiting.
    #[cfg(unix)]
    pub fn canceler(&self) -> io::Result<Canceler> {
        Ok(Canceler(self.writer.try_clone()?))
    }

    #[cfg(not(unix))]
    pub fn canceler(&self) -> io::Result<Canceler> {
        Ok(Canceler)
    }

    /// Call `tool` and wait for its reply. A broken connection is an error
    /// starting with [`HOST_GONE`], so a caller can reconnect.
    #[cfg(unix)]
    pub fn call(&mut self, tool: &str, arguments: Value) -> ToolResult {
        let id = self.next_id;
        self.next_id += 1;
        let line = format!(
            "{}\n",
            json!({ "id": id, "tool": tool, "arguments": arguments })
        );
        let gone = |e: io::Error| format!("{HOST_GONE} is gone ({e})");
        self.writer.write_all(line.as_bytes()).map_err(gone)?;
        self.writer.flush().map_err(gone)?;
        loop {
            let mut reply = String::new();
            if self.reader.read_line(&mut reply).map_err(gone)? == 0 {
                return Err(format!("{HOST_GONE} closed the connection"));
            }
            let msg: Value = serde_json::from_str(&reply)
                .map_err(|e| format!("a reply line is not JSON: {e}"))?;
            // Replies come in order; one with no id answers a bad line.
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                return decode_reply(&msg);
            }
        }
    }

    #[cfg(not(unix))]
    pub fn call(&mut self, _tool: &str, _arguments: Value) -> ToolResult {
        Err("the debug socket needs Unix-domain sockets".to_string())
    }
}

/// How every broken-connection error from [`DebugClient::call`] begins.
pub const HOST_GONE: &str = "the debug socket's host";

/// Sends a cancel line on a client's connection.
#[cfg(unix)]
pub struct Canceler(UnixStream);

#[cfg(not(unix))]
pub struct Canceler;

impl Canceler {
    #[cfg(unix)]
    pub fn cancel(&mut self) -> io::Result<()> {
        self.0.write_all(b"{\"cancel\":true}\n")?;
        self.0.flush()
    }

    #[cfg(not(unix))]
    pub fn cancel(&mut self) -> io::Result<()> {
        Ok(())
    }
}
