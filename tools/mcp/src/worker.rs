//! The session thread.
//!
//! The machine lives on one dedicated `std::thread`, which builds it, so
//! `DebugSession` never has to be `Send`. Tool handlers send a closure over a
//! channel and await a one-shot reply, so a long `run_frames` never blocks the
//! protocol loop, and the cancel flag it checks once per frame can be set
//! while it runs.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;

use tokio::sync::oneshot;

use crate::engine::{Boot, Engine, ToolResult};

/// What the session thread owns: the engine once a machine is open.
pub struct Slot {
    engine: Option<Engine>,
    /// Why the launch boot failed, for the error every tool returns until an
    /// `open` succeeds.
    boot_error: Option<String>,
    cancel: Arc<AtomicBool>,
}

impl Slot {
    /// The open engine, or an error that says how to get one.
    pub fn engine(&mut self) -> Result<&mut Engine, String> {
        match (&mut self.engine, &self.boot_error) {
            (Some(e), _) => Ok(e),
            (None, Some(why)) => Err(format!(
                "no machine is open: the launch boot failed ({why}). Build the ROM zip if it \
                 does not exist yet, or fix the path, then call open"
            )),
            (None, None) => Err(
                "no machine is open: call open {machine, rom_path, elf} first, with absolute \
                 paths"
                    .to_string(),
            ),
        }
    }

    /// Replace the machine. On failure the previous machine stays open.
    pub fn open(&mut self, boot: Boot, elfs: Vec<PathBuf>) -> Result<&mut Engine, String> {
        let engine = Engine::new(boot, elfs, self.cancel.clone())?;
        self.boot_error = None;
        Ok(self.engine.insert(engine))
    }
}

type Job = Box<dyn FnOnce(&mut Slot) -> ToolResult + Send>;

/// The handle tool handlers hold.
pub struct Worker {
    tx: mpsc::Sender<(Job, oneshot::Sender<ToolResult>)>,
    cancel: Arc<AtomicBool>,
}

impl Worker {
    /// Start the session thread. With a `boot` (the optional launch flags),
    /// the machine is booted before any call is served (calls queue behind
    /// it); without one, the first `open` boots it.
    pub fn spawn(boot: Option<Boot>, elfs: Vec<PathBuf>) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<(Job, oneshot::Sender<ToolResult>)>();
        let thread_cancel = cancel.clone();
        std::thread::Builder::new()
            .name("phosphor-session".to_string())
            .spawn(move || {
                let mut slot = Slot {
                    engine: None,
                    boot_error: None,
                    cancel: thread_cancel,
                };
                if let Some(boot) = boot {
                    match slot.open(boot, elfs) {
                        Ok(_) => log::info!("machine booted"),
                        Err(e) => {
                            // Name the directory relative paths resolved
                            // against: it is the client's choice, and the
                            // usual reason a path that works in a shell does
                            // not work here. A missing build/ (no `make` yet)
                            // is the other.
                            let cwd = std::env::current_dir()
                                .map_or_else(|_| "?".to_string(), |p| p.display().to_string());
                            let e = format!("{e}; relative paths resolve against {cwd}");
                            log::error!("launch boot failed: {e}");
                            slot.boot_error = Some(e);
                        }
                    }
                }
                while let Ok((job, reply)) = rx.recv() {
                    // A panic in a tool must not take the session thread
                    // with it silently; report it as that call's error.
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        job(&mut slot)
                    }))
                    .unwrap_or_else(|p| {
                        let msg = p
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                            .unwrap_or_else(|| "unknown panic".to_string());
                        log::error!("tool panicked: {msg}");
                        Err(format!(
                            "the emulator panicked during this call ({msg}); the machine state \
                             may be inconsistent, so reload or open before going on"
                        ))
                    });
                    let _ = reply.send(result);
                }
            })
            .expect("spawning the session thread");
        Self { tx, cancel }
    }

    /// The flag a running `run_frames` checks once per frame.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    /// Run `job` on the session thread and wait for its result.
    pub async fn call(
        &self,
        job: impl FnOnce(&mut Slot) -> ToolResult + Send + 'static,
    ) -> ToolResult {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send((Box::new(job), reply))
            .map_err(|_| "the session thread has stopped".to_string())?;
        rx.await
            .map_err(|_| "the session thread dropped the call".to_string())?
    }
}
