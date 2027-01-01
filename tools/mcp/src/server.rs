//! The MCP surface: tool schemas and descriptions, and the hop to the
//! session thread.
//!
//! The argument types and what each tool does with them are
//! `phosphor_debugger::tools`; a handler here passes its arguments on as
//! JSON to [`tools::dispatch`], so a call reaches the engine the same way
//! whether it came over stdio or over the frontend's debug socket.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use phosphor_debugger::remote::{Canceler, DebugClient, HOST_GONE};
use phosphor_debugger::tools::{
    self, CpuArgs, DisassembleArgs, EventsArgs, ExceptionsArgs, HistoryArgs, InputArgs,
    LoadImageArgs, LoadMovieArgs, MarkArgs, OpenArgs, ReadMemoryArgs, ReadVarArgs, ReloadArgs,
    ReplayArgs, RunFramesArgs, RunToFrameArgs, RunUntilArgs, SetRegisterArgs, SnapshotArgs,
    SymbolsArgs, TraceArgs, TrackballArgs, UnwatchArgs, VideoArgs, WatchArgs, WhereArgs,
    WriteMemoryArgs,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::engine::{Boot, Out, ToolResult};
use crate::worker::{Slot, Worker};

const INSTRUCTIONS: &str = "\
Drive and debug one emulated machine. Start with open {machine, rom_path, elf}, using \
absolute paths (a relative path resolves against the server's working directory, which \
the client chooses); after rebuilding the ROM zip, call reload. For a homebrew flat \
image, open the machine (rom_path may be omitted), then load_image {path}; reload \
reads the image again. Frame N means after N \
frames have run. run_frames and run_to_frame end on a frame boundary; run_until and \
trace step cycle by cycle and can leave the machine part way through a frame, and \
status says where. Numbers: a JSON number is decimal, a string \
must start with 0x or $ and is hex, and a bare digit string such as \"880001\" is \
refused as ambiguous. With ELF files open, an address can also be a symbol, such as \
\"main\" or \"vblank_count+1\" (offsets are hex with 0x or $, or a single digit), and \
output names addresses as $0100FC <_vblank+$4>. With -g line tables, code addresses \
also show file:line, a \"file:line\" works as a breakpoint or address, and where \
gives a backtrace. Default cpu is 0. Inputs and memory \
writes you send are logged against the frame and cycle they arrive at, and run_to_frame \
rebuilds the machine and replays that log: it is the way back in time. mark names a \
place in the log to come back to exactly; reload {replay: true} replays the log onto a \
rebuilt game.";

/// The MCP server.
#[derive(Clone)]
pub struct PhosphorServer {
    backend: Backend,
    tool_router: ToolRouter<Self>,
}

/// Where tool calls go.
#[derive(Clone)]
enum Backend {
    /// An engine on this process's own session thread.
    Local(Arc<Worker>),
    /// A frontend's debug socket (`--attach`).
    Remote(Arc<Remote>),
}

/// A connection to a frontend's debug socket, made on the first call and
/// made again after the frontend goes away, so the frontend can start after
/// the client, or restart.
pub struct Remote {
    path: PathBuf,
    conn: Mutex<Option<DebugClient>>,
    /// Kept apart from `conn`, which a waiting call holds.
    canceler: Mutex<Option<Canceler>>,
}

impl Remote {
    fn call(&self, name: &str, value: Value) -> ToolResult {
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        if conn.is_none() {
            let client = DebugClient::connect(&self.path).map_err(|e| {
                format!(
                    "no frontend is serving {} ({e}); start one with --debug-socket {}",
                    self.path.display(),
                    self.path.display()
                )
            })?;
            let canceler = client
                .canceler()
                .map_err(|e| format!("connecting to {}: {e}", self.path.display()))?;
            *self.canceler.lock().unwrap_or_else(|p| p.into_inner()) = Some(canceler);
            *conn = Some(client);
        }
        let result = conn
            .as_mut()
            .expect("connected just above")
            .call(name, value);
        if let Err(e) = &result
            && e.starts_with(HOST_GONE)
        {
            *conn = None;
        }
        result
    }

    fn cancel(&self) {
        if let Some(c) = self
            .canceler
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
        {
            let _ = c.cancel();
        }
    }
}

/// Sets the cancel flag if the call is dropped or canceled before its reply
/// arrives, so the session thread stops at the next frame.
struct CancelGuard {
    flag: Arc<AtomicBool>,
    armed: bool,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(true, Ordering::SeqCst);
        }
    }
}

fn to_result(r: ToolResult) -> CallToolResult {
    match r {
        Ok(outs) => CallToolResult::success(
            outs.into_iter()
                .map(|o| match o {
                    Out::Text(t) => ContentBlock::text(t),
                    Out::Png(bytes) => ContentBlock::image(
                        base64::engine::general_purpose::STANDARD.encode(bytes),
                        "image/png",
                    ),
                })
                .collect(),
        ),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(e)]),
    }
}

impl PhosphorServer {
    pub fn new(worker: Worker) -> Self {
        Self {
            backend: Backend::Local(Arc::new(worker)),
            tool_router: Self::tool_router(),
        }
    }

    /// A server that forwards every call to the frontend serving `path`.
    pub fn attached(path: PathBuf) -> Self {
        Self {
            backend: Backend::Remote(Arc::new(Remote {
                path,
                conn: Mutex::new(None),
                canceler: Mutex::new(None),
            })),
            tool_router: Self::tool_router(),
        }
    }

    fn worker(&self) -> Result<&Arc<Worker>, ErrorData> {
        match &self.backend {
            Backend::Local(w) => Ok(w),
            Backend::Remote(_) => Err(ErrorData::internal_error(
                "a local call on an attached server",
                None,
            )),
        }
    }

    async fn call(
        &self,
        job: impl FnOnce(&mut Slot) -> ToolResult + Send + 'static,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(to_result(self.worker()?.call(job).await))
    }

    /// A call that runs frames: a client cancel stops it at the next frame.
    async fn call_cancelable(
        &self,
        ct: CancellationToken,
        job: impl FnOnce(&mut Slot) -> ToolResult + Send + 'static,
    ) -> Result<CallToolResult, ErrorData> {
        let worker = self.worker()?;
        let mut guard = CancelGuard {
            flag: worker.cancel_flag(),
            armed: true,
        };
        let fut = worker.call(job);
        tokio::pin!(fut);
        let r = tokio::select! {
            r = &mut fut => r,
            () = ct.cancelled() => {
                guard.flag.store(true, Ordering::SeqCst);
                fut.await
            }
        };
        guard.armed = false;
        Ok(to_result(r))
    }

    /// Hand a tool call to the engine by name, its arguments as JSON. A
    /// tool that runs frames passes its cancellation token.
    async fn route(
        &self,
        name: &'static str,
        args: impl Serialize,
        ct: Option<CancellationToken>,
    ) -> Result<CallToolResult, ErrorData> {
        let value = serde_json::to_value(args)
            .map_err(|e| ErrorData::internal_error(format!("encoding {name}: {e}"), None))?;
        if let Backend::Remote(remote) = &self.backend {
            return Ok(to_result(Self::remote_call(remote, name, value, ct).await));
        }
        let job = move |s: &mut Slot| tools::dispatch(s.engine()?, name, value);
        match ct {
            Some(ct) => self.call_cancelable(ct, job).await,
            None => self.call(job).await,
        }
    }

    /// Forward a call over the socket on a blocking thread; a client cancel
    /// becomes a cancel line, which stops the frontend's run at its next
    /// frame.
    async fn remote_call(
        remote: &Arc<Remote>,
        name: &'static str,
        value: Value,
        ct: Option<CancellationToken>,
    ) -> ToolResult {
        let r = Arc::clone(remote);
        let fut = tokio::task::spawn_blocking(move || r.call(name, value));
        tokio::pin!(fut);
        let joined = match ct {
            Some(ct) => tokio::select! {
                res = &mut fut => res,
                () = ct.cancelled() => {
                    remote.cancel();
                    fut.await
                }
            },
            None => fut.await,
        };
        joined.unwrap_or_else(|e| Err(format!("the forwarded call failed: {e}")))
    }

    /// Refuse a tool that only makes sense with a machine of our own.
    fn local_only(&self, tool: &str) -> Option<CallToolResult> {
        matches!(self.backend, Backend::Remote(_)).then(|| {
            to_result(Err(format!(
                "{tool} is not available attached to a frontend: the window's machine is the \
                 one open, booted the way the frontend boots it"
            )))
        })
    }
}

#[tool_router]
impl PhosphorServer {
    #[tool(
        description = "Machine, ROM path, frame, CPUs (index, name, PC, whether started), input names, watchdog support, ELF files, replay log and watches."
    )]
    async fn status(&self) -> Result<CallToolResult, ErrorData> {
        self.route("status", Value::Null, None).await
    }

    #[tool(
        description = "Boot a machine: the registered name, an absolute ROM zip or directory path (omit for no ROMs), and optional absolute ELF paths for the loaded code. Set no_verify to boot a modified or development-build dump whose CRC32s do not match. Replaces any open machine and clears the replay log and watches. Returns status."
    )]
    async fn open(&self, Parameters(a): Parameters<OpenArgs>) -> Result<CallToolResult, ErrorData> {
        if let Some(refused) = self.local_only("open") {
            return Ok(refused);
        }
        self.call(move |s| {
            let boot = match a.rom_path {
                Some(rom_path) => Boot::Rom {
                    machine: a.machine,
                    rom_path,
                    lenient: a.no_verify,
                },
                None => Boot::Bare { machine: a.machine },
            };
            s.open(boot, a.elf.into_iter().map(PathBuf::from).collect())?
                .status()
        })
        .await
    }

    #[tool(
        description = "Fresh cold boot from the same ROM path or image (picks up a rebuilt zip or image), and the ELF files read again. Clears the replay log, unless replay is set: then the log is kept and replayed onto the new build, by default back to where the session stood (or to_frame, or a marker), and the report says whether the build changed. Watches stay armed at their addresses."
    )]
    async fn reload(
        &self,
        Parameters(a): Parameters<ReloadArgs>,
        ct: CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("reload", a, Some(ct)).await
    }

    #[tool(
        description = "Name the current place on the timeline (frame and cycle). Changes nothing; run_to_frame {marker} comes back to it exactly, reload {replay, marker} reaches it on a rebuilt game, and history lists it. Reusing a label moves it."
    )]
    async fn mark(&self, Parameters(a): Parameters<MarkArgs>) -> Result<CallToolResult, ErrorData> {
        self.route("mark", a, None).await
    }

    #[tool(
        description = "The replay log: every input, poke and marker with the frame and cycle it was logged at (at most 500 listed). With json: the whole log as a JSON document; keep it and pass it to replay in this session or a later one."
    )]
    async fn history(
        &self,
        Parameters(a): Parameters<HistoryArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("history", a, None).await
    }

    #[tool(
        description = "Make a history {json} export the replay log, rebuild from a cold boot and replay it, by default to where it was exported (or to_frame, or a marker). The machine must match; a history from a different build is refused unless allow_different_build is set, and the report then says so."
    )]
    async fn replay(
        &self,
        Parameters(a): Parameters<ReplayArgs>,
        ct: CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("replay", a, Some(ct)).await
    }

    #[tool(
        description = "Bind a recorded input movie (.phmi) onto the open machine and run it from power-on, the counterpart of disasm replay. The machine must already be open from its ROM set. The movie's NVRAM image and power-on DIP bytes are applied and its per-frame input fed, so the run is the recording; reload rebuilds onto the same movie. The replay log is cleared and watches stay armed: arm a watch, load the movie, run. no_verify skips the ROM digest check, for a movie recorded against another dump of the same machine."
    )]
    async fn load_movie(
        &self,
        Parameters(a): Parameters<LoadMovieArgs>,
        ct: CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("load_movie", a, Some(ct)).await
    }

    #[tool(
        description = "Run n frames with the board's bus-event trace on and list what it recorded (cycle, CPU and PC, kind, address and value, region), filtered by kinds, at most max (default 200). What a board records is its own: System 1 records bus writes."
    )]
    async fn events(
        &self,
        Parameters(a): Parameters<EventsArgs>,
        ct: CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("events", a, Some(ct)).await
    }

    #[tool(
        description = "Boot the open machine from a flat program image file instead of its ROM set, for homebrew (marblemadness only: open it, bare is fine, then load_image). The file is read server-side and must be exactly the board's image length; the machine is rebuilt from it and reset. Clears the replay log, keeps watches and the ELF files (read again). run_to_frame rebuilds from the same file and refuses if it changed; reload reads it again, which is how a rebuilt image comes in. Returns status."
    )]
    async fn load_image(
        &self,
        Parameters(a): Parameters<LoadImageArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("load_image", a, None).await
    }

    #[tool(
        description = "Run n frames. Reports watchpoint hits (at most 500) and, if the watchdog fires, the fire frame, the last kick and per-frame PCs between them. stop_on_watchdog stops at the fire; stop_on_hang {frames} stops when a running CPU's end-of-frame PC stays in a hang_window-byte loop (default 8) that many frames in a row."
    )]
    async fn run_frames(
        &self,
        Parameters(a): Parameters<RunFramesArgs>,
        ct: CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("run_frames", a, Some(ct)).await
    }

    #[tool(
        description = "Step the machine until a CPU is about to execute an instruction at a breakpoint (pc: addresses or symbols), right after an instruction makes an armed watch hit (stop_on_watch, default true), when a CPU takes an exception of a stop_on kind (default faults: address error, illegal opcode, zero divide and the like, stopping at the handler's first instruction), or at the end of a frame in which the watchdog fires; at most max_frames frames (default 600). The machine stays at the stop, part way through a frame: every tool works from there, run_until again finds the next stop, trace steps on, run_frames finishes the frame first."
    )]
    async fn run_until(
        &self,
        Parameters(a): Parameters<RunUntilArgs>,
        ct: CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("run_until", a, Some(ct)).await
    }

    #[tool(
        description = "Rebuild the machine from a cold boot and replay the logged inputs and memory pokes up to frame n, or to a marker's exact frame and cycle. This is how to go back: e.g. to a few frames before a watchdog fire, then trace."
    )]
    async fn run_to_frame(
        &self,
        Parameters(a): Parameters<RunToFrameArgs>,
        ct: CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("run_to_frame", a, Some(ct)).await
    }

    #[tool(description = "PC, the instruction there, and every register of one CPU.")]
    async fn cpu_state(
        &self,
        Parameters(a): Parameters<CpuArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("cpu_state", a, None).await
    }

    #[tool(description = "Disassemble from addr (default PC). The line at the PC is marked >.")]
    async fn disassemble(
        &self,
        Parameters(a): Parameters<DisassembleArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("disassemble", a, None).await
    }

    #[tool(
        description = "Hexdump of memory as the CPU sees it, without side effects. Unmapped and I/O bytes show as --. At most 4096 bytes per call."
    )]
    async fn read_memory(
        &self,
        Parameters(a): Parameters<ReadMemoryArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("read_memory", a, None).await
    }

    #[tool(
        description = "Poke bytes into memory as a debugger write (ROM included), then read them back; I/O ignores it. Logged for replay like an input, so run_to_frame repeats it, and like an input it drops anything logged for later frames."
    )]
    async fn write_memory(
        &self,
        Parameters(a): Parameters<WriteMemoryArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("write_memory", a, None).await
    }

    #[tool(
        description = "Name a point on the timeline that restore comes back to exactly, machine state and clock together. Unlike mark, this keeps the bytes, so coming back costs the same whether the point is at frame 10 or frame 10,000. At most 8 are held, each the machine's whole writable state; reuse a label to replace one."
    )]
    async fn snapshot(
        &self,
        Parameters(a): Parameters<SnapshotArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("snapshot", a, None).await
    }

    #[tool(
        description = "Come back to a snapshot, machine and clock together. No replay reproduces a snapshot, so run_to_frame and reload {replay} are refused afterwards until a rebuild starts a new timeline."
    )]
    async fn restore(
        &self,
        Parameters(a): Parameters<SnapshotArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("restore", a, None).await
    }

    #[tool(
        description = "What has changed in the machine's saved state since a snapshot, named by the field that holds it and addressed where that field is a memory region. No judgment about which fields matter: a board's clocks and its sound subtree differ in any diff spanning real execution. Nothing differing is not proof nothing ran, since a comparison cannot see a write that stored the value already there."
    )]
    async fn diff(
        &self,
        Parameters(a): Parameters<SnapshotArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("diff", a, None).await
    }

    #[tool(
        description = "Write one CPU register by the name cpu_state reports it under, then read it back. Refused unless the CPU is between instructions. Logged for replay like write_memory, so run_to_frame repeats it."
    )]
    async fn set_register(
        &self,
        Parameters(a): Parameters<SetRegisterArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("set_register", a, None).await
    }

    #[tool(
        description = "Step one CPU through count instructions from where the machine is, listing frame, cycle within the frame, PC and instruction, with watchpoint hits interleaved; skip runs that many more first without listing them. Advances the machine like a debugger step (run_to_frame goes back). At most 2000 lines."
    )]
    async fn trace(
        &self,
        Parameters(a): Parameters<TraceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("trace", a, None).await
    }

    #[tool(
        description = "Arm a watchpoint over len bytes from addr, on one CPU or (with all_cpus) on every CPU. Hits are reported by run_frames and trace, each naming the CPU that made it. Returns the active set."
    )]
    async fn watch(
        &self,
        Parameters(a): Parameters<WatchArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("watch", a, None).await
    }

    #[tool(description = "Remove a watch by id, or every watch when id is omitted.")]
    async fn unwatch(
        &self,
        Parameters(a): Parameters<UnwatchArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("unwatch", a, None).await
    }

    #[tool(
        description = "Press or release a control now, logged for replay. With frames, the opposite edge is logged that many frames later. Inputs logged after the current frame are dropped: the timeline branches."
    )]
    async fn input(
        &self,
        Parameters(a): Parameters<InputArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("input", a, None).await
    }

    #[tool(
        description = "Feed a relative trackball or spinner delta, once per frame for frames frames starting now, logged for replay."
    )]
    async fn trackball(
        &self,
        Parameters(a): Parameters<TrackballArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("trackball", a, None).await
    }

    #[tool(description = "The current frame as a PNG image, oriented as the cabinet shows it.")]
    async fn screenshot(&self) -> Result<CallToolResult, ErrorData> {
        self.route("screenshot", Value::Null, None).await
    }

    #[tool(
        description = "List symbols from the loaded ELF files whose name contains filter: address, size, kind, name, scope and file. At most 500."
    )]
    async fn symbols(
        &self,
        Parameters(a): Parameters<SymbolsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("symbols", a, None).await
    }

    #[tool(
        description = "What the board is drawing, as data (boards that describe their video; System 1 does). Without layers: the video registers (bank selects, scroll, priority pens, beam), the motion-object list in link order (position, size, tile code, color, priority, flip, link), and palette bank use. With layers: a PNG of the current video state with only those layers. palette_from/palette_count list palette entries."
    )]
    async fn video(
        &self,
        Parameters(a): Parameters<VideoArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("video", a, None).await
    }

    #[tool(
        name = "where",
        description = "Backtrace of one CPU from where it stands: each frame's address, function and file:line with the source text, unwound with the ELF files' call frame information (build with -g), then the source around the top frame. Ends at code with no call frame information, such as startup or interrupt assembly."
    )]
    async fn where_tool(
        &self,
        Parameters(a): Parameters<WhereArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("where", a, None).await
    }

    #[tool(
        description = "Read a C variable by name, using its symbol's size. 1, 2 and 4 byte variables are shown as a number in the ELF's byte order (and a 4-byte one as a pointer when it lands on a symbol); larger ones as a hexdump."
    )]
    async fn read_var(
        &self,
        Parameters(a): Parameters<ReadVarArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("read_var", a, None).await
    }

    #[tool(
        description = "The exceptions the CPUs have taken since the build, most recent last: frame, kind (fault, trap, interrupt, HALT), what the vector means, the faulting PC, the access for an address error, the PC and SR the frame saved, and the handler. Interrupts are left out unless asked for."
    )]
    async fn exceptions(
        &self,
        Parameters(a): Parameters<ExceptionsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.route("exceptions", a, None).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for PhosphorServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(INSTRUCTIONS)
    }
}
