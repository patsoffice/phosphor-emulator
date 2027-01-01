//! Every tool by name: its argument type and how a call reaches the engine.
//!
//! A host that receives tool calls as data (the MCP server over stdio, the
//! frontend over its debug socket) hands each one to [`dispatch`] as a name
//! and a JSON object of arguments, exactly as MCP's `tools/call` carries
//! them. The argument types derive `JsonSchema`, so the MCP server builds
//! its tool schemas from the same types the calls are checked against here.
//!
//! `open` is the one tool not dispatched here: it creates the engine rather
//! than calling one, so it belongs to whoever owns the engine.

use phosphor_core::core::debug::ExceptionKind;
use phosphor_core::core::debug_trace::DebugEventKind;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::args::Num;
use crate::engine::{self, Engine, HangCheck, Target, ToolResult, WatchKind};

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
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
    /// Boot a ROM set whose files do not match their recorded CRC32s: a
    /// modified dump or a development build. Every file must still be present
    /// at the right size. Default false.
    ///
    /// Set this for a zip your own build produced. Without it such a set is
    /// refused outright, and because `open` is the only way in, the refusal
    /// takes every other tool with it.
    #[serde(default)]
    pub no_verify: bool,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct LoadImageArgs {
    /// Absolute path to the flat program image, read on the server's side.
    /// Its length must be exactly what the board takes (marblemadness:
    /// 0x88000 bytes, the 68010 program then the slapstic ROM).
    pub path: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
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

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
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

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct MarkArgs {
    /// A name for the current place on the timeline. Reusing one moves it.
    pub label: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct HistoryArgs {
    /// Return the whole log as a JSON document to keep and pass to replay
    /// later, instead of the listing.
    #[serde(default)]
    pub json: bool,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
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

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct LoadMovieArgs {
    /// Absolute path to the input movie (`.phmi`), read on the server's
    /// side. The machine must already be open from its ROM set.
    pub path: String,
    /// ROM revision to boot, as for disasm replay --rom-set: a set name from
    /// the machine's declared revisions. Default: the movie's own.
    pub rom_set: Option<String>,
    /// Run to this frame of the recording. Default: its full span; running
    /// longer simply continues with no further input.
    pub to_frame: Option<u64>,
    /// Replay a movie recorded against a different dump of the same machine
    /// (the digest check is skipped). Divergence past the bind is the
    /// caller's problem. Default false.
    #[serde(default)]
    pub no_verify: bool,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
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

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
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

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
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

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct RunToFrameArgs {
    /// Frame to stop at, counted from a cold boot.
    pub n: Option<u64>,
    /// A marker to stop at instead, at its exact frame and cycle.
    pub marker: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct CpuArgs {
    /// CPU index (see status). Default 0.
    #[serde(default)]
    pub cpu: usize,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct DisassembleArgs {
    /// CPU index. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// Start address. Default: the CPU's PC.
    pub addr: Option<Num>,
    /// Instructions to show. Default 16, at most 256.
    pub count: Option<usize>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ReadMemoryArgs {
    /// CPU whose address space to read. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// Start address.
    pub addr: Num,
    /// Bytes to read. Default 64, at most 4096 per call.
    pub len: Option<usize>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SnapshotArgs {
    /// Name for the snapshot. Reusing a name replaces that snapshot.
    pub label: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SetRegisterArgs {
    /// CPU whose register to write. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// Register name, as `cpu_state` reports it (case-insensitive).
    pub name: String,
    /// Value to write; masked to the register's width.
    pub value: Num,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct WriteMemoryArgs {
    /// CPU whose address space to write. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// Start address.
    pub addr: Num,
    /// Bytes to write, in order.
    pub bytes: Vec<Num>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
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

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct WatchArgs {
    /// CPU whose address space to watch. Default 0. With all_cpus it only
    /// says whose symbols name addr.
    #[serde(default)]
    pub cpu: usize,
    /// Watch the same bytes in every CPU's address space. Watchpoints are
    /// per CPU, and on a multi-CPU board a video, scroll or sound register
    /// is often written by a sub-CPU, so a watch on cpu 0 alone can catch
    /// nothing and read as silence. Each hit names the CPU that made it.
    #[serde(default)]
    pub all_cpus: bool,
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

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct UnwatchArgs {
    /// Watch id from watch or status. Omit to remove every watch.
    pub id: Option<u32>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SymbolsArgs {
    /// Case-insensitive substring of the name. Omit to list every symbol.
    #[serde(default)]
    pub filter: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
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

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct WhereArgs {
    /// CPU to unwind. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// Source lines to show either side of the top frame's line. Default 3.
    pub context: Option<u32>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ReadVarArgs {
    /// CPU whose address space to read. Default 0.
    #[serde(default)]
    pub cpu: usize,
    /// A sized symbol: a C variable or table, e.g. "vblank_count".
    pub name: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct InputArgs {
    /// Control's stable name (status lists them), e.g. "coin", "p1_start".
    pub name: String,
    /// true to press, false to release.
    pub pressed: bool,
    /// If set, log the opposite edge this many frames later (a timed press).
    pub frames: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct TrackballArgs {
    /// Relative control's stable name, e.g. "p1_trackball_x".
    pub axis: String,
    /// Motion per frame, in device units; the sign is the direction.
    pub delta: f32,
    /// Frames to apply the delta on, starting now. Default 1.
    pub frames: Option<u64>,
}

/// Tools that run frames, which a client's cancel stops at the next frame.
pub const CANCELABLE: &[&str] = &[
    "reload",
    "replay",
    "events",
    "run_frames",
    "run_until",
    "run_to_frame",
];

/// Decode a tool's arguments; a tool that takes none accepts `null` too.
fn args<T: serde::de::DeserializeOwned>(name: &str, value: Value) -> Result<T, String> {
    let value = if value.is_null() {
        Value::Object(Default::default())
    } else {
        value
    };
    serde_json::from_value(value).map_err(|e| format!("arguments for {name}: {e}"))
}

/// Run the tool `name` with `value`, its JSON arguments, on `e`.
pub fn dispatch(e: &mut Engine, name: &str, value: Value) -> ToolResult {
    match name {
        "status" => e.status(),
        "screenshot" => e.screenshot(),
        "reload" => {
            let a: ReloadArgs = args(name, value)?;
            let to = Target::from_args(a.to_frame, a.marker)?;
            if !a.replay {
                if to.is_some() {
                    return Err("to_frame and marker only apply with replay: true".to_string());
                }
                return e.reload();
            }
            e.reload_replay(to)
        }
        "mark" => {
            let a: MarkArgs = args(name, value)?;
            e.mark(&a.label)
        }
        "history" => {
            let a: HistoryArgs = args(name, value)?;
            e.history(a.json)
        }
        "replay" => {
            let a: ReplayArgs = args(name, value)?;
            let to = Target::from_args(a.to_frame, a.marker)?;
            e.replay(&a.history, to, a.allow_different_build)
        }
        "load_movie" => {
            let a: LoadMovieArgs = args(name, value)?;
            e.load_movie(
                &a.path,
                a.rom_set.as_deref(),
                a.no_verify,
                Target::from_args(a.to_frame, None)?,
            )
        }
        "events" => {
            let a: EventsArgs = args(name, value)?;
            let kinds = a
                .kinds
                .iter()
                .map(|k| {
                    DebugEventKind::from_token(k).ok_or_else(|| {
                        format!("kind {k:?} is not one of {}", DebugEventKind::token_list())
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            e.events(a.n, &kinds, a.max.unwrap_or(200))
        }
        "load_image" => {
            let a: LoadImageArgs = args(name, value)?;
            e.load_image(&a.path)
        }
        "run_frames" => {
            let a: RunFramesArgs = args(name, value)?;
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
            e.run_frames_checked(a.n, a.stop_on_watchdog, hang)
        }
        "run_until" => {
            let a: RunUntilArgs = args(name, value)?;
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
        }
        "run_to_frame" => {
            let a: RunToFrameArgs = args(name, value)?;
            let target = Target::from_args(a.n, a.marker)?
                .ok_or_else(|| "give n (a frame) or a marker".to_string())?;
            e.run_to(&target)
        }
        "cpu_state" => {
            let a: CpuArgs = args(name, value)?;
            e.cpu_state(a.cpu)
        }
        "disassemble" => {
            let a: DisassembleArgs = args(name, value)?;
            let addr = a
                .addr
                .as_ref()
                .map(|n| e.addr_arg(a.cpu, n, "addr"))
                .transpose()?;
            e.disassemble(a.cpu, addr, a.count.unwrap_or(16))
        }
        "read_memory" => {
            let a: ReadMemoryArgs = args(name, value)?;
            let addr = e.addr_arg(a.cpu, &a.addr, "addr")?;
            e.read_memory(a.cpu, addr, a.len.unwrap_or(64))
        }
        "write_memory" => {
            let a: WriteMemoryArgs = args(name, value)?;
            let addr = e.addr_arg(a.cpu, &a.addr, "addr")?;
            let bytes = a
                .bytes
                .iter()
                .enumerate()
                .map(|(i, b)| b.byte(&format!("bytes[{i}]")))
                .collect::<Result<Vec<u8>, String>>()?;
            e.write_memory(a.cpu, addr, &bytes)
        }
        "snapshot" => {
            let a: SnapshotArgs = args(name, value)?;
            e.snapshot(&a.label)
        }
        "restore" => {
            let a: SnapshotArgs = args(name, value)?;
            e.restore(&a.label)
        }
        "diff" => {
            let a: SnapshotArgs = args(name, value)?;
            e.diff(&a.label)
        }
        "set_register" => {
            let a: SetRegisterArgs = args(name, value)?;
            e.set_register(a.cpu, &a.name, a.value.value("value")?)
        }
        "trace" => {
            let a: TraceArgs = args(name, value)?;
            e.trace(a.cpu, a.count.unwrap_or(200), a.skip)
        }
        "watch" => {
            let a: WatchArgs = args(name, value)?;
            let addr = e.addr_arg(a.cpu, &a.addr, "addr")?;
            let kind = WatchKind::parse(a.kind.as_deref().unwrap_or("write"))?;
            let cond = engine::condition(a.equals.as_ref(), a.mask.as_ref(), a.changed)?;
            e.watch(a.cpu, a.all_cpus, addr, a.len.unwrap_or(1), kind, cond)
        }
        "unwatch" => {
            let a: UnwatchArgs = args(name, value)?;
            e.unwatch(a.id)
        }
        "input" => {
            let a: InputArgs = args(name, value)?;
            e.input(&a.name, a.pressed, a.frames)
        }
        "trackball" => {
            let a: TrackballArgs = args(name, value)?;
            e.trackball(&a.axis, a.delta, a.frames.unwrap_or(1))
        }
        "symbols" => {
            let a: SymbolsArgs = args(name, value)?;
            e.symbols(&a.filter)
        }
        "video" => {
            let a: VideoArgs = args(name, value)?;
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
            e.video(a.layers.as_deref(), palette)
        }
        "where" => {
            let a: WhereArgs = args(name, value)?;
            e.backtrace(a.cpu, a.context.unwrap_or(3))
        }
        "read_var" => {
            let a: ReadVarArgs = args(name, value)?;
            e.read_var(a.cpu, &a.name)
        }
        "exceptions" => {
            let a: ExceptionsArgs = args(name, value)?;
            e.exceptions(a.cpu, a.interrupts, a.count.unwrap_or(32))
        }
        "open" => Err("open creates the engine, so its owner handles it, not dispatch".to_string()),
        other => Err(format!("no tool called {other:?}")),
    }
}
