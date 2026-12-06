//! The MCP surface: tool schemas, argument checks, and the hop to the
//! session thread.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine as _;
use phosphor_core::core::debug::ExceptionKind;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::args::Num;
use crate::engine::{self, Boot, HangCheck, Out, Target, ToolResult, WatchKind};
use crate::worker::{Slot, Worker};
use phosphor_core::core::debug_trace::DebugEventKind;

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

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OpenArgs {
    /// Registered machine name, e.g. "skyhook".
    pub machine: String,
    /// Absolute path to the ROM set: a zip or a directory. Omit it to build
    /// the machine with no ROMs (blank memory, for exploring the board).
    pub rom_path: Option<String>,
    /// Absolute paths to ELF files for the loaded code. Their symbols name
    /// addresses in every tool's output and can be given as addresses; they
    /// are read again on every reload. When one is newer than the ROM zip,
    /// status warns that the zip may be stale.
    #[serde(default)]
    pub elf: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LoadImageArgs {
    /// Absolute path to the flat program image, read on the server's side.
    /// Its length must be exactly what the board takes (marblemadness:
    /// 0x88000 bytes, the 68010 program then the slapstic ROM).
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunFramesArgs {
    /// Frames to run.
    pub n: u64,
    /// Stop at the end of the frame in which the board's watchdog resets the
    /// machine, and report where the CPUs were since the last kick.
    #[serde(default)]
    pub stop_on_watchdog: bool,
    /// Stop when a running CPU's end-of-frame PC has stayed inside a small
    /// window for this many frames in a row (an idle or hung loop). Pick it
    /// longer than the game's legitimate waits.
    pub stop_on_hang: Option<u32>,
    /// The hang window in bytes. Default 8, a tight loop.
    pub hang_window: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReloadArgs {
    /// Keep the replay log and replay it onto the new build, by default to
    /// where the session stood (frame and cycle). Default false: the log is
    /// cleared.
    #[serde(default)]
    pub replay: bool,
    /// With replay: replay to this frame instead.
    pub to_frame: Option<u64>,
    /// With replay: replay to this marker instead.
    pub marker: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MarkArgs {
    /// A name for the current place on the timeline. Reusing one moves it.
    pub label: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HistoryArgs {
    /// Return the whole log as a JSON document to keep and pass to replay
    /// later, instead of the listing.
    #[serde(default)]
    pub json: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReplayArgs {
    /// A history {json: true} export, as the JSON text it returned.
    pub history: String,
    /// Replay to this frame. Default: where the history was exported.
    pub to_frame: Option<u64>,
    /// Replay to this marker instead.
    pub marker: Option<String>,
    /// Replay a history recorded on a different build (ROM zip or image).
    /// The report says the build changed.
    #[serde(default)]
    pub allow_different_build: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EventsArgs {
    /// Frames to run with the event trace on.
    pub n: u64,
    /// Event kinds to keep, by token: memwrite, memread, iowrite, ioread,
    /// devwrite, devread, irqassert, irqclear, irqack, dmaread, dmawrite,
    /// bank, watchdog, scanline, halt, resume, message. Default: all.
    #[serde(default)]
    pub kinds: Vec<String>,
    /// Most events to list. Default 200, at most 2000.
    pub max: Option<usize>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunUntilArgs {
    /// CPU the pc addresses belong to. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// Breakpoints: stop when the CPU is about to execute an instruction at
    /// one of these addresses (numbers, hex strings, symbols, or "file:line"
    /// with -g line tables, which covers every place the line starts).
    #[serde(default)]
    pub pc: Vec<Num>,
    /// Frames to search before giving up. Default 600, at most 18000.
    pub max_frames: Option<u64>,
    /// Stop after the instruction that makes an armed watch hit. Default
    /// true.
    #[serde(default = "default_true")]
    pub stop_on_watch: bool,
    /// Stop at the end of a frame in which the watchdog resets the machine.
    #[serde(default)]
    pub stop_on_watchdog: bool,
    /// Exception kinds to stop on, at the handler's first instruction: any of
    /// "fault" (bus or address error, illegal opcode, zero divide, privilege
    /// violation and the like; a double-fault halt counts too), "trap"
    /// (TRAP, trace) and "interrupt". Default ["fault"]; [] stops on none.
    pub stop_on: Option<Vec<String>>,
}

/// Parse `stop_on` names; omitted means faults.
fn exception_kinds(names: Option<&[String]>) -> Result<Vec<ExceptionKind>, String> {
    let Some(names) = names else {
        return Ok(vec![ExceptionKind::Fault]);
    };
    names
        .iter()
        .map(|n| match n.as_str() {
            "fault" | "faults" => Ok(ExceptionKind::Fault),
            "trap" | "traps" => Ok(ExceptionKind::Trap),
            "interrupt" | "interrupts" => Ok(ExceptionKind::Interrupt),
            other => Err(format!(
                "stop_on {other:?} is not one of fault, trap, interrupt"
            )),
        })
        .collect()
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExceptionsArgs {
    /// Only this CPU's exceptions. Default: every CPU.
    pub cpu: Option<usize>,
    /// Include interrupts, which a game takes one or more of a frame.
    /// Default false.
    #[serde(default)]
    pub interrupts: bool,
    /// How many of the most recent to list. Default 32.
    pub count: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunToFrameArgs {
    /// Frame to stop at, counted from a cold boot.
    pub n: Option<u64>,
    /// A marker to stop at instead, at its exact frame and cycle.
    pub marker: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CpuArgs {
    /// CPU index (see status). Default 0.
    #[serde(default)]
    pub cpu: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DisassembleArgs {
    /// CPU index. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// Start address. Default: the CPU's PC.
    pub addr: Option<Num>,
    /// Instructions to show. Default 16, at most 256.
    pub count: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadMemoryArgs {
    /// CPU whose address space to read. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// Start address.
    pub addr: Num,
    /// Bytes to read. Default 64, at most 4096 per call.
    pub len: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteMemoryArgs {
    /// CPU whose address space to write. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// Start address.
    pub addr: Num,
    /// Bytes to write, in order.
    pub bytes: Vec<Num>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TraceArgs {
    /// CPU to trace. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// Instructions to return. Default 200, at most 2000.
    pub count: Option<usize>,
    /// Instructions to run, unreported, before the first one returned.
    #[serde(default)]
    pub skip: u64,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WatchArgs {
    /// CPU whose address space to watch. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// First address.
    pub addr: Num,
    /// Bytes covered from addr. Default 1. A word register at an even
    /// address needs len 2 to see byte accesses to both halves.
    pub len: Option<u32>,
    /// "read", "write" or "rw". Default "write".
    pub kind: Option<String>,
    /// Fire only when the value equals this (with mask: when value & mask
    /// equals it).
    pub equals: Option<Num>,
    /// Bit mask applied before comparing with equals.
    pub mask: Option<Num>,
    /// Fire only when the value differs from the last one seen.
    #[serde(default)]
    pub changed: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UnwatchArgs {
    /// Watch id from watch or status. Omit to remove every watch.
    pub id: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SymbolsArgs {
    /// Case-insensitive substring of the name. Omit to list every symbol.
    #[serde(default)]
    pub filter: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct VideoArgs {
    /// Render only these layers of the current video state as a PNG
    /// (System 1: "playfield", "motion_objects", "alpha"). Omit for the
    /// text tables instead.
    pub layers: Option<Vec<String>>,
    /// List palette entries from this index (decimal number or hex string).
    pub palette_from: Option<Num>,
    /// How many palette entries to list. Default 16, at most 256.
    pub palette_count: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WhereArgs {
    /// CPU to unwind. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// Source lines to show either side of the top frame's line. Default 3.
    pub context: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadVarArgs {
    /// CPU whose address space to read. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// A sized symbol: a C variable or table, e.g. "vblank_count".
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InputArgs {
    /// Control's stable name (status lists them), e.g. "coin", "p1_start".
    pub name: String,
    /// true to press, false to release.
    pub pressed: bool,
    /// If set, log the opposite edge this many frames later (a timed press).
    pub frames: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TrackballArgs {
    /// Relative control's stable name, e.g. "p1_trackball_x".
    pub axis: String,
    /// Motion per frame, in device units; the sign is the direction.
    pub delta: f32,
    /// Frames to apply the delta on, starting now. Default 1.
    pub frames: Option<u64>,
}

/// The MCP server.
#[derive(Clone)]
pub struct PhosphorServer {
    worker: Arc<Worker>,
    tool_router: ToolRouter<Self>,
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
            worker: Arc::new(worker),
            tool_router: Self::tool_router(),
        }
    }

    async fn call(
        &self,
        job: impl FnOnce(&mut Slot) -> ToolResult + Send + 'static,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(to_result(self.worker.call(job).await))
    }

    /// A call that runs frames: a client cancel stops it at the next frame.
    async fn call_cancelable(
        &self,
        ct: CancellationToken,
        job: impl FnOnce(&mut Slot) -> ToolResult + Send + 'static,
    ) -> Result<CallToolResult, ErrorData> {
        let mut guard = CancelGuard {
            flag: self.worker.cancel_flag(),
            armed: true,
        };
        let fut = self.worker.call(job);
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
}

#[tool_router]
impl PhosphorServer {
    #[tool(
        description = "Machine, ROM path, frame, CPUs (index, name, PC, whether started), input names, watchdog support, ELF files, replay log and watches."
    )]
    async fn status(&self) -> Result<CallToolResult, ErrorData> {
        self.call(|s| s.engine()?.status()).await
    }

    #[tool(
        description = "Boot a machine: the registered name, an absolute ROM zip or directory path (omit for no ROMs), and optional absolute ELF paths for the loaded code. Replaces any open machine and clears the replay log and watches. Returns status."
    )]
    async fn open(&self, Parameters(a): Parameters<OpenArgs>) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| {
            let boot = match a.rom_path {
                Some(rom_path) => Boot::Rom {
                    machine: a.machine,
                    rom_path,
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
        self.call_cancelable(ct, move |s| {
            let to = Target::from_args(a.to_frame, a.marker)?;
            if !a.replay {
                if to.is_some() {
                    return Err("to_frame and marker only apply with replay: true".to_string());
                }
                return s.engine()?.reload();
            }
            s.engine()?.reload_replay(to)
        })
        .await
    }

    #[tool(
        description = "Name the current place on the timeline (frame and cycle). Changes nothing; run_to_frame {marker} comes back to it exactly, reload {replay, marker} reaches it on a rebuilt game, and history lists it. Reusing a label moves it."
    )]
    async fn mark(&self, Parameters(a): Parameters<MarkArgs>) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| s.engine()?.mark(&a.label)).await
    }

    #[tool(
        description = "The replay log: every input, poke and marker with the frame and cycle it was logged at (at most 500 listed). With json: the whole log as a JSON document; keep it and pass it to replay in this session or a later one."
    )]
    async fn history(
        &self,
        Parameters(a): Parameters<HistoryArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| s.engine()?.history(a.json)).await
    }

    #[tool(
        description = "Make a history {json} export the replay log, rebuild from a cold boot and replay it, by default to where it was exported (or to_frame, or a marker). The machine must match; a history from a different build is refused unless allow_different_build is set, and the report then says so."
    )]
    async fn replay(
        &self,
        Parameters(a): Parameters<ReplayArgs>,
        ct: CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        self.call_cancelable(ct, move |s| {
            let to = Target::from_args(a.to_frame, a.marker)?;
            s.engine()?.replay(&a.history, to, a.allow_different_build)
        })
        .await
    }

    #[tool(
        description = "Run n frames with the board's bus-event trace on and list what it recorded (cycle, CPU and PC, kind, address and value, region), filtered by kinds, at most max (default 200). What a board records is its own: System 1 records bus writes."
    )]
    async fn events(
        &self,
        Parameters(a): Parameters<EventsArgs>,
        ct: CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        self.call_cancelable(ct, move |s| {
            let kinds = a
                .kinds
                .iter()
                .map(|k| {
                    DebugEventKind::from_token(k).ok_or_else(|| {
                        format!("kind {k:?} is not one of {}", DebugEventKind::token_list())
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            s.engine()?.events(a.n, &kinds, a.max.unwrap_or(200))
        })
        .await
    }

    #[tool(
        description = "Boot the open machine from a flat program image file instead of its ROM set, for homebrew (marblemadness only: open it, bare is fine, then load_image). The file is read server-side and must be exactly the board's image length; the machine is rebuilt from it and reset. Clears the replay log, keeps watches and the ELF files (read again). run_to_frame rebuilds from the same file and refuses if it changed; reload reads it again, which is how a rebuilt image comes in. Returns status."
    )]
    async fn load_image(
        &self,
        Parameters(a): Parameters<LoadImageArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| s.engine()?.load_image(&a.path)).await
    }

    #[tool(
        description = "Run n frames. Reports watchpoint hits (at most 500) and, if the watchdog fires, the fire frame, the last kick and per-frame PCs between them. stop_on_watchdog stops at the fire; stop_on_hang {frames} stops when a running CPU's end-of-frame PC stays in a hang_window-byte loop (default 8) that many frames in a row."
    )]
    async fn run_frames(
        &self,
        Parameters(a): Parameters<RunFramesArgs>,
        ct: CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        self.call_cancelable(ct, move |s| {
            let hang = match (a.stop_on_hang, a.hang_window) {
                (Some(frames), w) => Some(HangCheck {
                    frames: frames.max(1),
                    window: w.unwrap_or(8),
                }),
                (None, Some(_)) => {
                    return Err("hang_window needs stop_on_hang {frames}".to_string());
                }
                (None, None) => None,
            };
            s.engine()?
                .run_frames_checked(a.n, a.stop_on_watchdog, hang)
        })
        .await
    }

    #[tool(
        description = "Step the machine until a CPU is about to execute an instruction at a breakpoint (pc: addresses or symbols), right after an instruction makes an armed watch hit (stop_on_watch, default true), when a CPU takes an exception of a stop_on kind (default faults: address error, illegal opcode, zero divide and the like, stopping at the handler's first instruction), or at the end of a frame in which the watchdog fires; at most max_frames frames (default 600). The machine stays at the stop, part way through a frame: every tool works from there, run_until again finds the next stop, trace steps on, run_frames finishes the frame first."
    )]
    async fn run_until(
        &self,
        Parameters(a): Parameters<RunUntilArgs>,
        ct: CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        self.call_cancelable(ct, move |s| {
            let e = s.engine()?;
            let (pcs, notes) = e.pc_args(a.cpu, &a.pc)?;
            let pcs = pcs.into_iter().map(|addr| (a.cpu, addr)).collect();
            let max = a.max_frames.unwrap_or(600);
            if max > engine::MAX_UNTIL_FRAMES {
                return Err(format!(
                    "max_frames {max} is more than {}; search in pieces, since run_until \
                     continues where it stopped",
                    engine::MAX_UNTIL_FRAMES
                ));
            }
            let until = engine::Until {
                pcs,
                on_watch: a.stop_on_watch,
                on_watchdog: a.stop_on_watchdog,
                on_exceptions: exception_kinds(a.stop_on.as_deref())?,
                notes,
            };
            e.run_until(&until, max)
        })
        .await
    }

    #[tool(
        description = "Rebuild the machine from a cold boot and replay the logged inputs and memory pokes up to frame n, or to a marker's exact frame and cycle. This is how to go back: e.g. to a few frames before a watchdog fire, then trace."
    )]
    async fn run_to_frame(
        &self,
        Parameters(a): Parameters<RunToFrameArgs>,
        ct: CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        self.call_cancelable(ct, move |s| {
            let target = Target::from_args(a.n, a.marker)?
                .ok_or_else(|| "give n (a frame) or a marker".to_string())?;
            s.engine()?.run_to(&target)
        })
        .await
    }

    #[tool(description = "PC, the instruction there, and every register of one CPU.")]
    async fn cpu_state(
        &self,
        Parameters(a): Parameters<CpuArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| s.engine()?.cpu_state(a.cpu)).await
    }

    #[tool(description = "Disassemble from addr (default PC). The line at the PC is marked >.")]
    async fn disassemble(
        &self,
        Parameters(a): Parameters<DisassembleArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| {
            let e = s.engine()?;
            let addr = a
                .addr
                .as_ref()
                .map(|n| e.addr_arg(a.cpu, n, "addr"))
                .transpose()?;
            e.disassemble(a.cpu, addr, a.count.unwrap_or(16))
        })
        .await
    }

    #[tool(
        description = "Hexdump of memory as the CPU sees it, without side effects. Unmapped and I/O bytes show as --. At most 4096 bytes per call."
    )]
    async fn read_memory(
        &self,
        Parameters(a): Parameters<ReadMemoryArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| {
            let e = s.engine()?;
            let addr = e.addr_arg(a.cpu, &a.addr, "addr")?;
            e.read_memory(a.cpu, addr, a.len.unwrap_or(64))
        })
        .await
    }

    #[tool(
        description = "Poke bytes into memory as a debugger write (ROM included), then read them back; I/O ignores it. Logged for replay like an input, so run_to_frame repeats it, and like an input it drops anything logged for later frames."
    )]
    async fn write_memory(
        &self,
        Parameters(a): Parameters<WriteMemoryArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| {
            let e = s.engine()?;
            let addr = e.addr_arg(a.cpu, &a.addr, "addr")?;
            let bytes = a
                .bytes
                .iter()
                .enumerate()
                .map(|(i, b)| b.byte(&format!("bytes[{i}]")))
                .collect::<Result<Vec<u8>, String>>()?;
            e.write_memory(a.cpu, addr, &bytes)
        })
        .await
    }

    #[tool(
        description = "Step one CPU through count instructions from where the machine is, listing frame, cycle within the frame, PC and instruction, with watchpoint hits interleaved; skip runs that many more first without listing them. Advances the machine like a debugger step (run_to_frame goes back). At most 2000 lines."
    )]
    async fn trace(
        &self,
        Parameters(a): Parameters<TraceArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| s.engine()?.trace(a.cpu, a.count.unwrap_or(200), a.skip))
            .await
    }

    #[tool(
        description = "Arm a watchpoint over len bytes from addr on one CPU. Hits are reported by run_frames and trace. Returns the active set."
    )]
    async fn watch(
        &self,
        Parameters(a): Parameters<WatchArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| {
            let e = s.engine()?;
            let addr = e.addr_arg(a.cpu, &a.addr, "addr")?;
            let kind = WatchKind::parse(a.kind.as_deref().unwrap_or("write"))?;
            let cond = engine::condition(a.equals.as_ref(), a.mask.as_ref(), a.changed)?;
            e.watch(a.cpu, addr, a.len.unwrap_or(1), kind, cond)
        })
        .await
    }

    #[tool(description = "Remove a watch by id, or every watch when id is omitted.")]
    async fn unwatch(
        &self,
        Parameters(a): Parameters<UnwatchArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| s.engine()?.unwatch(a.id)).await
    }

    #[tool(
        description = "Press or release a control now, logged for replay. With frames, the opposite edge is logged that many frames later. Inputs logged after the current frame are dropped: the timeline branches."
    )]
    async fn input(
        &self,
        Parameters(a): Parameters<InputArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| s.engine()?.input(&a.name, a.pressed, a.frames))
            .await
    }

    #[tool(
        description = "Feed a relative trackball or spinner delta, once per frame for frames frames starting now, logged for replay."
    )]
    async fn trackball(
        &self,
        Parameters(a): Parameters<TrackballArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| {
            s.engine()?
                .trackball(&a.axis, a.delta, a.frames.unwrap_or(1))
        })
        .await
    }

    #[tool(description = "The current frame as a PNG image, oriented as the cabinet shows it.")]
    async fn screenshot(&self) -> Result<CallToolResult, ErrorData> {
        self.call(|s| s.engine()?.screenshot()).await
    }

    #[tool(
        description = "List symbols from the loaded ELF files whose name contains filter: address, size, kind, name, scope and file. At most 500."
    )]
    async fn symbols(
        &self,
        Parameters(a): Parameters<SymbolsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| s.engine()?.symbols(&a.filter)).await
    }

    #[tool(
        description = "What the board is drawing, as data (boards that describe their video; System 1 does). Without layers: the video registers (bank selects, scroll, priority pens, beam), the motion-object list in link order (position, size, tile code, color, priority, flip, link), and palette bank use. With layers: a PNG of the current video state with only those layers. palette_from/palette_count list palette entries."
    )]
    async fn video(
        &self,
        Parameters(a): Parameters<VideoArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| {
            let palette = match (a.palette_from, a.palette_count) {
                (Some(from), count) => Some((
                    usize::try_from(from.value("palette_from")?)
                        .map_err(|_| "palette_from is too large".to_string())?,
                    count.unwrap_or(16),
                )),
                (None, Some(_)) => {
                    return Err("palette_count needs palette_from".to_string());
                }
                (None, None) => None,
            };
            s.engine()?.video(a.layers.as_deref(), palette)
        })
        .await
    }

    #[tool(
        name = "where",
        description = "Backtrace of one CPU from where it stands: each frame's address, function and file:line with the source text, unwound with the ELF files' call frame information (build with -g), then the source around the top frame. Ends at code with no call frame information, such as startup or interrupt assembly."
    )]
    async fn where_tool(
        &self,
        Parameters(a): Parameters<WhereArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| s.engine()?.backtrace(a.cpu, a.context.unwrap_or(3)))
            .await
    }

    #[tool(
        description = "Read a C variable by name, using its symbol's size. 1, 2 and 4 byte variables are shown as a number in the ELF's byte order (and a 4-byte one as a pointer when it lands on a symbol); larger ones as a hexdump."
    )]
    async fn read_var(
        &self,
        Parameters(a): Parameters<ReadVarArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| s.engine()?.read_var(a.cpu, &a.name))
            .await
    }

    #[tool(
        description = "The exceptions the CPUs have taken since the build, most recent last: frame, kind (fault, trap, interrupt, HALT), what the vector means, the faulting PC, the access for an address error, the PC and SR the frame saved, and the handler. Interrupts are left out unless asked for."
    )]
    async fn exceptions(
        &self,
        Parameters(a): Parameters<ExceptionsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.call(move |s| {
            s.engine()?
                .exceptions(a.cpu, a.interrupts, a.count.unwrap_or(32))
        })
        .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for PhosphorServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(INSTRUCTIONS)
    }
}
