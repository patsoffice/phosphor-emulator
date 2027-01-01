//! The tool layer: one booted machine and the bookkeeping the tools need.
//!
//! Every tool is a synchronous method here returning text or a PNG, so the
//! whole surface is testable in-process without a transport. A host (the
//! phosphor-mcp server, or the frontend) only parses arguments, calls in on
//! the thread that owns the machine, and wraps what comes back.
//!
//! Three invariants hold between calls:
//!
//! - **The machine is on a frame boundary.** Every mutating tool runs whole
//!   frames. `trace` runs cycles, but saves state first and loads it back.
//! - **Every logged event due by now has been delivered.** The replay log is a
//!   timeline of `(frame, event)` records, the events being inputs and memory
//!   pokes; an event logged at frame `f` reaches the machine when `f` frames
//!   have run, before frame `f + 1` starts. Events the agent sends arrive
//!   "now" and are logged at the current frame, so
//!   [`run_to_frame`](Engine::run_to_frame) can rebuild the machine and replay
//!   them to the same effect.
//! - **Frame `N` means "after `N` frames have run".** The status frame, the
//!   frame an input is logged at, a watchpoint hit's frame and the watchdog
//!   report all count the same way.

use std::cell::{RefCell, RefMut};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use phosphor_core::core::debug::{DebugException, ExceptionKind};
use phosphor_core::core::debug_hang::HangDetector;
use phosphor_core::core::debug_trace::{DebugEvent, DebugEventKind};
use phosphor_core::core::debug_video::VideoTable;
use phosphor_core::core::machine::{FrontendMachine, InputEvent, InputId, MachineCore};
use phosphor_core::core::watchpoint::{WatchpointCondition, WatchpointHit, WatchpointKind};
use phosphor_machines::MarbleSystem;
use phosphor_machines::registry;
use phosphor_machines::rom_loader::RomSet;
use phosphor_script::{ChunkMap, DebugSession, Snapshot};
use sha2::{Digest, Sha256};

use crate::args::Num;
use crate::lines::{self, Loc, Regs};
use crate::symbols::{Kind, Symbols};

/// Largest `read_memory` result, in bytes.
pub const MAX_READ: usize = 4096;
/// Most lines one `symbols` listing returns.
pub const MAX_SYMBOLS: usize = 500;
/// Most faults, traps and halts a run report lists one by one.
const MAX_LISTED_EXCEPTIONS: usize = 20;
/// Most frames one `run_until` searches: five minutes of machine time, a
/// few minutes of wall time at the search's pace.
pub const MAX_UNTIL_FRAMES: u64 = 18_000;
/// Most instruction lines one `trace` returns.
pub const MAX_TRACE: usize = 2000;
/// Most watchpoint hits one run reports.
pub const MAX_HITS: usize = 500;
/// Most lines one `disassemble` returns.
pub const MAX_DISASM: usize = 256;
/// Most frames one `where` lists.
pub const MAX_FRAMES: usize = 32;
/// Most lines one `events` returns.
pub const MAX_EVENTS: usize = 2000;
/// Most palette entries one `video` lists.
pub const MAX_PALETTE: usize = 256;
/// Widest `watch` range, in bytes. Defined by the session this engine drives,
/// so the MCP tool and a script refuse the same request for the same reason.
pub use phosphor_script::MAX_WATCH_LEN;
/// How many frames of cycles a `trace` may run before giving up on finding
/// enough instructions. Two seconds of machine time covers a CPU that waits a
/// frame for an interrupt, and stops a trace of a CPU that never runs.
const TRACE_FRAME_BUDGET: u64 = 120;
/// Per-frame PC samples kept for the watchdog report. The System 1 timeout is
/// eight frames, so this is ample.
const PC_RING: usize = 64;
/// The device name and register names a board reports its watchdog under.
/// A convention rather than a trait: any board that adopts them gets
/// `stop_on_watchdog` with no change here.
const WATCHDOG_DEVICE: &str = "Watchdog";
/// Largest file `load_image` reads. Every image a board takes is far smaller;
/// the cap only stops a wrong path from reading a disk image into memory.
pub const MAX_IMAGE: u64 = 4 << 20;

/// A machine that can boot from one flat program image instead of its ROM
/// set. A second one is a new row here.
struct FlatTarget {
    machine: &'static str,
    /// The exact length an image must have. The board slices the image by
    /// fixed offsets, so a short one would panic rather than fail.
    len: usize,
    /// What the bytes are, for the length error.
    layout: &'static str,
    /// Build the machine from a checked image, reset and ready to run.
    build: fn(&[u8]) -> Box<dyn FrontendMachine>,
}

const FLAT_TARGETS: &[FlatTarget] = &[FlatTarget {
    machine: "marblemadness",
    len: 0x88000,
    layout: "the 68010 program at $000000-$07FFFF, then the 32 KB slapstic ROM",
    build: flat_marble,
}];

/// Marble Madness from a flat `maincpu` image: the bare build (blank alpha,
/// tile and sound ROMs), the image installed where the board's own loader
/// puts the de-interleaved chips, then a reset so the 68010 fetches its
/// vectors from the image. The same steps as the board's slapstic trace
/// harness, with the image in place of the ROM set.
fn flat_marble(image: &[u8]) -> Box<dyn FrontendMachine> {
    let mut sys = MarbleSystem::new();
    // A blank set loads every region as zeros and cannot fail.
    let _ = sys.load_rom_set(&RomSet::blank());
    sys.board.load_program(image);
    MachineCore::reset(&mut sys);
    Box::new(sys)
}

fn flat_target(machine: &str) -> Result<&'static FlatTarget, String> {
    FLAT_TARGETS
        .iter()
        .find(|t| t.machine == machine)
        .ok_or_else(|| {
            let known: Vec<&str> = FLAT_TARGETS.iter().map(|t| t.machine).collect();
            format!(
                "{machine} cannot boot from a flat image (only {} can); boot it from its ROM \
                 set with open {{machine, rom_path}}",
                known.join(", ")
            )
        })
}

/// Read a flat image for `machine`: the length is checked against the
/// metadata before reading and against the bytes after. Returns the bytes
/// and their SHA-256.
fn read_flat(machine: &str, path: &Path) -> Result<(Vec<u8>, [u8; 32]), String> {
    let target = flat_target(machine)?;
    let shown = path.display();
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot read image {shown}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("image {shown} is not a file"));
    }
    let wrong_len = |len: u64| {
        format!(
            "image {shown} is {len} bytes; a {machine} image is exactly {} (${:X}) bytes: {}",
            target.len, target.len, target.layout
        )
    };
    if meta.len() > MAX_IMAGE {
        return Err(format!(
            "{}; load_image reads at most {MAX_IMAGE} bytes",
            wrong_len(meta.len())
        ));
    }
    if meta.len() != target.len as u64 {
        return Err(wrong_len(meta.len()));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read image {shown}: {e}"))?;
    // Checked again: the file can be rewritten between the two looks.
    if bytes.len() != target.len {
        return Err(wrong_len(bytes.len() as u64));
    }
    let digest = Sha256::digest(&bytes).into();
    Ok((bytes, digest))
}

/// The first eight bytes of a digest as hex, enough to tell builds apart.
fn short_hex(digest: &[u8; 32]) -> String {
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// A 64-digit hex digest back to bytes.
fn parse_digest(hex: &str) -> Option<[u8; 32]> {
    let hex = hex.trim();
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// How to build the machine. Kept so `reload` and `run_to_frame` can build it
/// again from scratch.
#[derive(Clone, Debug)]
pub enum Boot {
    /// A registered machine booted from a ROM set (a directory or a zip).
    ///
    /// `lenient` skips the CRC32 check, as [`Movie`](Boot::Movie)'s field of
    /// the same name does, so a modified or development-build dump boots as
    /// long as every file is present at the right size. It is carried on the
    /// boot rather than passed per call because every rebuild has to make the
    /// same choice: a `reload` that re-checked CRCs would refuse the machine
    /// out from under a session that had been working on it.
    Rom {
        machine: String,
        rom_path: String,
        lenient: bool,
    },
    /// A registered machine built with no ROMs (`MachineEntry::create_bare`):
    /// for tests, and for exploring a board's map without a dump.
    Bare { machine: String },
    /// A registered machine booted from one flat program image (`load_image`),
    /// for homebrew. A rebuild reads the file again and refuses to go on if
    /// its SHA-256 no longer matches `digest`: a homebrew binary changes with
    /// every compile, and replaying different code would look like a
    /// nondeterministic machine. `reload` takes the new digest.
    Flat {
        machine: String,
        /// Absolute: resolved when the image was loaded.
        image: PathBuf,
        digest: [u8; 32],
    },
    /// A machine the host boots itself: the frontend, whose rebuild carries
    /// NVRAM and DIP settings that a ROM-set boot here would not. `build`
    /// returns the machine ready to run, as of the start of the timeline;
    /// the host swaps in a new `Host` boot when it starts a new timeline (a
    /// hard reset).
    Host {
        machine: String,
        /// What `status` shows on the boot line.
        description: String,
        build: HostBuild,
    },
    /// A registered machine booted from its ROM set with a recorded input
    /// movie bound (`load_movie`): the bind applies the movie's NVRAM image
    /// and power-on DIP bytes and feeds its per-frame input, so a rebuild
    /// replays the same recording from power-on. `movie_digest` pins the
    /// `.phmi` the way `Flat` pins its image: a recording swapped under a
    /// timeline would run different inputs as if they were the same run.
    Movie {
        machine: String,
        /// Absolute: resolved when the movie was loaded.
        movie: PathBuf,
        movie_digest: [u8; 32],
        /// The ROM set the movie boots: carried over from the `Rom` boot
        /// `load_movie` replaced.
        rom_path: String,
        /// Optional revision override, as for `replay --rom-set`.
        rom_set: Option<String>,
        /// Skip the ROM digest check, for a movie recorded against another
        /// dump of the same machine. Divergence past the bind is the caller's
        /// problem, the same caveat `load_movie_lenient` carries.
        lenient: bool,
    },
}

/// A host's cold boot, for [`Boot::Host`].
#[derive(Clone)]
pub struct HostBuild(
    pub std::sync::Arc<dyn Fn() -> Result<Box<dyn FrontendMachine>, String> + Send + Sync>,
);

impl std::fmt::Debug for HostBuild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostBuild(..)")
    }
}

impl Boot {
    fn build(&self) -> Result<DebugSession, String> {
        match self {
            Boot::Rom {
                machine,
                rom_path,
                lenient,
            } => match lenient {
                true => DebugSession::open_lenient(machine, rom_path),
                false => DebugSession::open(machine, rom_path),
            },
            Boot::Bare { machine } => {
                let entry = registry::find(machine).ok_or_else(|| {
                    let avail: Vec<&str> = registry::all().iter().map(|e| e.name).collect();
                    format!(
                        "unknown machine '{machine}'; available: {}",
                        avail.join(", ")
                    )
                })?;
                let mut m = (entry.create_bare)();
                m.reset();
                Ok(DebugSession::from_machine(m))
            }
            Boot::Flat {
                machine,
                image,
                digest,
            } => {
                let (bytes, now) = read_flat(machine, image)?;
                if now != *digest {
                    return Err(format!(
                        "image {} has changed since it was loaded (sha256 {} then, {} now), so \
                         a rebuild would run different code; call reload to boot the new image \
                         (it clears the replay log)",
                        image.display(),
                        short_hex(digest),
                        short_hex(&now)
                    ));
                }
                let target = flat_target(machine)?;
                Ok(DebugSession::from_machine((target.build)(&bytes)))
            }
            Boot::Movie {
                machine,
                movie,
                movie_digest,
                rom_path,
                rom_set,
                lenient,
            } => {
                let bytes = std::fs::read(movie)
                    .map_err(|e| format!("reading movie {}: {e}", movie.display()))?;
                let now: [u8; 32] = Sha256::digest(&bytes).into();
                if now != *movie_digest {
                    return Err(format!(
                        "movie {} has changed since it was loaded (sha256 {} then, {} now), so \
                         a rebuild would run different inputs; load it again",
                        movie.display(),
                        short_hex(movie_digest),
                        short_hex(&now)
                    ));
                }
                let mut session = match rom_set {
                    Some(set) => DebugSession::open_set(machine, rom_path, set)?,
                    None => DebugSession::open(machine, rom_path)?,
                };
                let path = movie.display().to_string();
                if *lenient {
                    session.mutate()?.load_movie_lenient(&path)?;
                } else {
                    session.mutate()?.load_movie(&path)?;
                }
                Ok(session)
            }
            Boot::Host { build, .. } => (build.0)().map(DebugSession::from_machine),
        }
    }

    /// The same boot with any file-derived state read again: a flat image's
    /// digest, for `reload`. ROM and bare boots have none.
    fn refreshed(&self) -> Result<Boot, String> {
        match self {
            Boot::Flat { machine, image, .. } => {
                let (_, digest) = read_flat(machine, image)?;
                Ok(Boot::Flat {
                    machine: machine.clone(),
                    image: image.clone(),
                    digest,
                })
            }
            Boot::Movie {
                machine,
                movie,
                rom_path,
                rom_set,
                lenient,
                ..
            } => {
                let bytes = std::fs::read(movie)
                    .map_err(|e| format!("reading movie {}: {e}", movie.display()))?;
                Ok(Boot::Movie {
                    machine: machine.clone(),
                    movie: movie.clone(),
                    movie_digest: Sha256::digest(&bytes).into(),
                    rom_path: rom_path.clone(),
                    rom_set: rom_set.clone(),
                    lenient: *lenient,
                })
            }
            other => Ok(other.clone()),
        }
    }

    fn machine(&self) -> &str {
        match self {
            Boot::Rom { machine, .. }
            | Boot::Bare { machine }
            | Boot::Flat { machine, .. }
            | Boot::Movie { machine, .. }
            | Boot::Host { machine, .. } => machine,
        }
    }

    /// What identifies the build this boot runs: a flat image's digest, or
    /// the SHA-256 of a ROM zip. `None` for a directory (its files can change
    /// one by one) or a bare machine, where the replay report says the build
    /// is unknown rather than guessing.
    fn build_digest(&self) -> Option<[u8; 32]> {
        match self {
            Boot::Flat { digest, .. } => Some(*digest),
            Boot::Rom { rom_path, .. } | Boot::Movie { rom_path, .. }
                if Path::new(rom_path).is_file() =>
            {
                std::fs::read(rom_path)
                    .ok()
                    .map(|b| Sha256::digest(&b).into())
            }
            _ => None,
        }
    }

    /// The ROM path as booted, resolved to an absolute path (relative paths
    /// resolve against the directory the client started the server in, which
    /// is worth seeing), with the file's age.
    fn describe(&self) -> String {
        match self {
            Boot::Rom {
                rom_path, lenient, ..
            } => {
                let shown = std::fs::canonicalize(rom_path)
                    .map_or_else(|_| rom_path.clone(), |p| p.display().to_string());
                // A lenient boot has to say so here. Every later surprise on a
                // modified dump otherwise reads as an emulator bug, and
                // `status` is the one place that reports what is actually
                // running.
                let mut s = match modified(rom_path).and_then(|t| t.elapsed().ok()) {
                    Some(age) => format!("ROM set {shown} (modified {} ago)", ago(age)),
                    None => format!("ROM set {shown}"),
                };
                if *lenient {
                    s.push_str(" [CRC32 not verified]");
                }
                s
            }
            Boot::Movie {
                movie, rom_path, ..
            } => {
                let shown = std::fs::canonicalize(movie)
                    .map_or_else(|_| movie.display().to_string(), |p| p.display().to_string());
                match modified(rom_path).and_then(|t| t.elapsed().ok()) {
                    Some(age) => {
                        format!(
                            "movie {shown} on ROM set {rom_path} (modified {} ago)",
                            ago(age)
                        )
                    }
                    None => format!("movie {shown} on ROM set {rom_path}"),
                }
            }
            Boot::Bare { .. } => "bare (no ROMs loaded)".to_string(),
            Boot::Host { description, .. } => description.clone(),
            Boot::Flat { image, digest, .. } => {
                let shown = image.display();
                match modified(image).and_then(|t| t.elapsed().ok()) {
                    Some(age) => format!(
                        "flat image {shown} (sha256 {}, modified {} ago; other ROMs blank)",
                        short_hex(digest),
                        ago(age)
                    ),
                    None => format!(
                        "flat image {shown} (sha256 {}; other ROMs blank)",
                        short_hex(digest)
                    ),
                }
            }
        }
    }

    /// A warning when an ELF file is newer than the ROM zip or the flat
    /// image, which means it was packed before the last compile and the
    /// machine is running old code. Not for a directory: its own time says
    /// nothing about the files in it.
    fn staleness(&self, elfs: &[PathBuf]) -> Option<String> {
        let (path, what) = match self {
            Boot::Rom { rom_path, .. } | Boot::Movie { rom_path, .. } => {
                (Path::new(rom_path), "ROM zip")
            }
            Boot::Flat { image, .. } => (image.as_path(), "image"),
            Boot::Bare { .. } | Boot::Host { .. } => return None,
        };
        if !path.is_file() {
            return None;
        }
        let built = modified(path)?;
        let newer: Vec<String> = elfs
            .iter()
            .filter(|e| modified(e).is_some_and(|t| t > built))
            .map(|e| e.display().to_string())
            .collect();
        (!newer.is_empty()).then(|| {
            format!(
                "warning: {} is newer than the {what}, so the {what} may predate the last \
                 build and the machine may be running old code; rebuild the {what}, then reload",
                newer.join(", ")
            )
        })
    }

    /// A warning when the flat image on disk is no longer the one booted,
    /// since `run_to_frame` will then refuse to rebuild.
    fn drift(&self) -> Option<String> {
        let Boot::Flat {
            machine,
            image,
            digest,
        } = self
        else {
            return None;
        };
        let why = match read_flat(machine, image) {
            Ok((_, now)) if now == *digest => return None,
            Ok((_, now)) => format!("has changed on disk (sha256 now {})", short_hex(&now)),
            Err(e) => format!("can no longer be read ({e})"),
        };
        Some(format!(
            "warning: image {} {why} since it was booted; run_to_frame refuses to rebuild \
             from it until reload boots the file as it is now",
            image.display()
        ))
    }
}

fn modified(path: impl AsRef<std::path::Path>) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn ago(d: std::time::Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86_400 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d", s / 86_400),
    }
}

/// One piece of a tool's result.
#[derive(Debug)]
pub enum Out {
    Text(String),
    Png(Vec<u8>),
}

/// What a tool returns: content on success, or a sentence saying what to do
/// differently, which the server reports as a tool error.
pub type ToolResult = Result<Vec<Out>, String>;

fn text(s: String) -> ToolResult {
    Ok(vec![Out::Text(s)])
}

/// One record in the replay log: an input by the control's stable name, or
/// a debugger poke.
///
/// Pokes are logged because they change the machine as surely as an input
/// does. Left out, `run_to_frame` would rebuild a machine without them and
/// land somewhere the agent never was, which reads as nondeterminism.
///
/// A marker changes nothing: it names a place on the timeline, so
/// `run_to_frame {marker}` can come back to it exactly. It stands in for a
/// save slot, which cannot be exact here (a load restarts the 68000's
/// instruction in progress).
///
/// The last four come only from a host driving the machine itself (the
/// frontend's player): an analog stick, a release of every control when the
/// window loses focus, the reset button, and a DIP change. They are logged for
/// the same reason pokes are.
///
/// The serialized form is the `history` export, so a field renamed here
/// breaks histories saved by an earlier server.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Logged {
    Button {
        name: String,
        pressed: bool,
    },
    Relative {
        name: String,
        delta: f32,
    },
    Poke {
        cpu: usize,
        addr: u32,
        bytes: Vec<u8>,
    },
    Marker {
        label: String,
    },
    Absolute {
        name: String,
        value: f32,
    },
    ReleaseAll,
    Reset,
    Dip {
        bank: usize,
        value: u8,
    },
    /// A debugger register write, the setup half of a planted call.
    ///
    /// Logged, unlike a snapshot restore, because it is a small deterministic
    /// event exactly like a [`Poke`](Logged::Poke): replaying it reproduces the
    /// same machine. That is what keeps `write_memory`'s "logged for replay"
    /// promise true for the register half of a call as well as the memory half.
    SetReg {
        cpu: usize,
        name: String,
        value: u64,
    },
}

impl std::fmt::Display for Logged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Logged::Button { name, pressed } => {
                write!(f, "{name} {}", if *pressed { "press" } else { "release" })
            }
            Logged::Relative { name, delta } => write!(f, "{name} {delta:+}"),
            Logged::Poke { cpu, addr, bytes } => {
                write!(
                    f,
                    "poke {} byte(s) at ${addr:06X} on cpu {cpu}",
                    bytes.len()
                )
            }
            Logged::Marker { label } => write!(f, "marker {label:?}"),
            Logged::Absolute { name, value } => write!(f, "{name} at {value:+.3}"),
            Logged::ReleaseAll => write!(f, "release every control"),
            Logged::Reset => write!(f, "reset button"),
            Logged::Dip { bank, value } => write!(f, "DIP bank {bank} = ${value:02X}"),
            Logged::SetReg { cpu, name, value } => {
                write!(f, "set {name} = ${value:X} on cpu {cpu}")
            }
        }
    }
}

/// One logged event with its place on the timeline, as `history` exports
/// it.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct HistoryEvent {
    frame: u64,
    cycle: u64,
    #[serde(flatten)]
    event: Logged,
}

/// The `history` export: the replay log plus what it was recorded on, so a
/// later `replay` can say whether it is going onto the same build.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct History {
    /// Format version; a later change that is not backward compatible bumps
    /// it.
    phosphor_mcp_history: u32,
    machine: String,
    /// SHA-256 of the ROM zip or flat image booted, hex; absent for a
    /// directory or a bare machine.
    #[serde(default)]
    build: Option<String>,
    /// Where the session stood at the export: the default replay target.
    frame: u64,
    cycle: u64,
    events: Vec<HistoryEvent>,
}

/// Format version of a `history {json}` export.
///
/// 2 added [`Logged::SetReg`]. A version 1 history has no register writes in
/// it, so reading one would be sound, but `replay` compares the version for
/// equality and refusing is the safe direction: a *newer* history fed to an
/// older server would silently drop the register half of a planted call and
/// replay a different machine.
const HISTORY_VERSION: u32 = 2;
/// Most events the `history` listing shows; the JSON export has them all.
pub const MAX_HISTORY: usize = 500;

/// Where a replay goes: a frame boundary, or a marker's exact place.
#[derive(Clone, Debug)]
pub enum Target {
    Frame(u64),
    Marker(String),
}

impl Target {
    /// From a tool's optional `n` (or `to_frame`) and `marker`: at most one.
    pub fn from_args(frame: Option<u64>, marker: Option<String>) -> Result<Option<Self>, String> {
        match (frame, marker) {
            (Some(_), Some(_)) => Err("give a frame or a marker, not both".to_string()),
            (Some(n), None) => Ok(Some(Target::Frame(n))),
            (None, Some(m)) => Ok(Some(Target::Marker(m))),
            (None, None) => Ok(None),
        }
    }
}

/// Which accesses a watch covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchKind {
    Read,
    Write,
    ReadWrite,
}

impl WatchKind {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "r" | "read" => Ok(Self::Read),
            "w" | "write" => Ok(Self::Write),
            "rw" | "readwrite" | "access" => Ok(Self::ReadWrite),
            _ => Err(format!("kind {s:?} is not one of read, write, rw")),
        }
    }

    fn kinds(self) -> &'static [WatchpointKind] {
        match self {
            Self::Read => &[WatchpointKind::Read],
            Self::Write => &[WatchpointKind::Write],
            Self::ReadWrite => &[WatchpointKind::Read, WatchpointKind::Write],
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::ReadWrite => "rw",
        }
    }
}

/// An armed watch, kept so it can be listed and re-armed on a fresh build.
#[derive(Clone, Debug)]
struct Watch {
    id: u32,
    /// The CPU whose address space is watched, and whose ELF names the
    /// address. With `all_cpus` it is only the naming: every CPU is armed.
    cpu: usize,
    /// Arm the same bytes in every CPU's address space. See
    /// [`Engine::watch`].
    all_cpus: bool,
    addr: u32,
    len: u32,
    kind: WatchKind,
    cond: WatchpointCondition,
}

impl Watch {
    /// One line for the watch list; `label` names its first address.
    fn describe(&self, label: Option<String>) -> String {
        let label = label.map_or_else(String::new, |l| format!(" <{l}>"));
        let scope = match self.all_cpus {
            true => "all cpus".to_string(),
            false => format!("cpu{}", self.cpu),
        };
        let range = if self.len == 1 {
            format!("${:06X}", self.addr)
        } else {
            format!(
                "${:06X}-${:06X}",
                self.addr,
                self.addr.wrapping_add(self.len - 1)
            )
        };
        let cond = match self.cond {
            WatchpointCondition::Always => String::new(),
            WatchpointCondition::Equals(v) => format!(" when value == ${v:X}"),
            WatchpointCondition::Bits { mask, expected } => {
                format!(" when value & ${mask:X} == ${expected:X}")
            }
            WatchpointCondition::Changed => " when the value changes".to_string(),
        };
        format!(
            "#{} {scope} {} {range}{label}{cond}",
            self.id,
            self.kind.label()
        )
    }
}

/// Per-CPU liveness, so a CPU held in reset is not reported as hung.
struct CpuTrack {
    name: String,
    first_pc: u32,
    started: bool,
}

/// What the run loop knows about the board's watchdog.
struct WatchdogTrack {
    /// `count` after the previous frame.
    prev_count: u64,
    /// `fires` after the previous frame.
    fires: u64,
    /// The last frame in which the countdown restarted, and why.
    restarted: (u64, &'static str),
}

/// Why a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Completed,
    Watchdog,
    Canceled,
    /// A `run_until` PC breakpoint, mid-frame.
    Breakpoint,
    /// A `run_until` watch hit, mid-frame.
    WatchHit,
    /// A `run_until` exception stop: at the handler, or at a halt.
    Exception,
    /// A `run_frames` hang stop: a CPU's PC stayed in a small window for
    /// the asked number of frames.
    Hang,
}

impl Stop {
    fn label(self) -> &'static str {
        match self {
            Stop::Completed => "completed",
            Stop::Watchdog => "watchdog fired",
            Stop::Canceled => "canceled",
            Stop::Breakpoint => "breakpoint",
            Stop::WatchHit => "watch hit",
            Stop::Exception => "exception",
            Stop::Hang => "hang",
        }
    }
}

/// `run_frames` hang detection: stop once a running CPU's end-of-frame PC
/// has stayed within `window` bytes for `frames` frames in a row.
#[derive(Clone, Copy, Debug)]
pub struct HangCheck {
    pub window: u32,
    pub frames: u32,
}

/// A place on the timeline: frames completed, then cycles into the next.
/// Ordered, so the replay log can be kept sorted by it.
type At = (u64, u64);

/// Where a `run_until` stopped: the CPU sitting on the instruction boundary
/// the stop names, at a timeline position. Kept so `trace` can start with
/// that instruction, which it would otherwise miss: it only sees a boundary
/// when a cycle reaches one.
#[derive(Clone, Copy)]
struct StopAt {
    at: At,
    cpu: usize,
    pc: u32,
}

/// What `run_until` stops on, besides running out of frames.
#[derive(Clone, Debug, Default)]
pub struct Until {
    /// `(cpu, address)` pairs: stop when that CPU is about to execute the
    /// instruction at the address.
    pub pcs: Vec<(usize, u32)>,
    /// Stop after the instruction that makes a watch hit.
    pub on_watch: bool,
    /// Stop at the end of a frame in which the watchdog fires.
    pub on_watchdog: bool,
    /// Stop when a CPU takes an exception of one of these kinds, with the CPU
    /// at the handler's first instruction. A halt counts as a fault.
    pub on_exceptions: Vec<ExceptionKind>,
    /// Lines for the top of the report: where each `file:line` landed.
    pub notes: Vec<String>,
}

/// How many exceptions the engine's history keeps.
const EXCEPTION_HISTORY: usize = 256;

/// One exception the engine noticed, with where it noticed it.
#[derive(Clone, Debug)]
struct SeenException {
    /// The frame it happened in, counted as hits are.
    frame: u64,
    cpu: usize,
    exception: DebugException,
}

/// The result of a run, for callers that want more than the text.
#[derive(Debug)]
pub struct RunReport {
    pub frames_run: u64,
    pub stop: Stop,
    pub text: String,
}

/// A booted machine plus the tool layer's own state.
pub struct Engine {
    boot: Boot,
    elfs: Vec<PathBuf>,
    /// Read from `elfs` on `open` and on every `reload`, which is when a
    /// rebuilt game brings new addresses.
    symbols: Symbols,
    /// The machine, shared so a host can hold it too: the frontend's loop and
    /// its console reach the same session. Borrowed per statement through
    /// [`s`](Self::s) and never across a call back into the engine. A rebuild
    /// replaces what is inside, so every holder sees the new machine.
    session: Rc<RefCell<DebugSession>>,
    /// Inputs and pokes by the timeline position they arrived at, sorted.
    log: Vec<(At, Logged)>,
    /// Index of the first logged input not yet delivered.
    cursor: usize,
    watches: Vec<Watch>,
    next_watch: u32,
    /// Hits taken from the session outside a run (a `write_memory` onto a
    /// watched address), reported by the next run.
    pending_hits: Vec<(u64, WatchpointHit)>,
    cancel: Arc<AtomicBool>,
    cpus: Vec<CpuTrack>,
    watchdog: Option<WatchdogTrack>,
    samples: VecDeque<(u64, Vec<u32>)>,
    /// The last `run_until` stop, while the machine has not moved from it.
    stop_at: Option<StopAt>,
    /// Each CPU's exception count when last polled.
    exceptions_seen: Vec<u64>,
    /// The exceptions noticed since the build, most recent last, at most
    /// [`EXCEPTION_HISTORY`].
    exceptions: VecDeque<SeenException>,
    /// [`Boot::build_digest`] of what is booted, taken when it was booted,
    /// so a replay after a rebuild can say the build changed.
    build: Option<[u8; 32]>,
    /// What happened in frames a host ran itself (a watchdog fire, hits past
    /// the cap), told at the top of the agent's next run report.
    host_notes: Vec<String>,
    /// Why the timeline can no longer be replayed exactly (a save state was
    /// loaded), until the next rebuild starts a new one.
    unreplayable: Option<String>,
    /// Called after each frame a tool call runs, so a host with a window can
    /// show an agent's run as it goes. Not called for the host's own frames.
    frame_hook: Option<FrameHook>,
    /// Snapshots an agent has taken, by label, oldest first.
    ///
    /// Bounded at [`MAX_SNAPSHOTS`] because these are the machine's whole
    /// writable state: on a System 1 board about 1.08 MB each, and an agent
    /// that takes one per experiment will not think to drop them.
    snapshots: Vec<(String, Snapshot)>,
}

/// How many snapshots the engine will hold for an agent at once.
///
/// Small on purpose. A snapshot is the machine's entire writable state, so a
/// generous limit is a slow memory leak an agent cannot see; a tight one makes
/// it say which it is finished with.
const MAX_SNAPSHOTS: usize = 8;

/// Differing runs listed per field in a `diff` report, before it says how many
/// more there were.
const MAX_DIFF_RUNS: usize = 8;

/// A host's per-frame callback, given the session after each frame.
pub type FrameHook = Box<dyn FnMut(&DebugSession)>;

/// Something a host's player did to the machine, for its history.
#[derive(Clone, Debug, PartialEq)]
pub enum HostEvent {
    /// A control, by the machine's own input id.
    Input(InputEvent),
    /// Every control released (the window lost focus).
    ReleaseAll,
    /// The reset button.
    Reset,
    /// A whole DIP bank byte.
    Dip { bank: usize, value: u8 },
    /// A memory edit from the host's own debugger.
    Poke {
        cpu: usize,
        addr: u32,
        bytes: Vec<u8>,
    },
}

impl Engine {
    /// Build the machine. `cancel` is the flag a running `run_frames` checks
    /// once per frame.
    pub fn new(boot: Boot, elfs: Vec<PathBuf>, cancel: Arc<AtomicBool>) -> Result<Self, String> {
        let session = Rc::new(RefCell::new(boot.build()?));
        Self::with_session(boot, elfs, session, cancel)
    }

    /// Wrap a machine a host already runs, sharing its session: the frontend
    /// keeps driving and drawing the machine, and the engine works on the
    /// same one. `boot` must build the machine the session started from,
    /// since `run_to_frame` rebuilds with it; a host's own rebuild goes in a
    /// [`Boot::Host`].
    pub fn attach(
        boot: Boot,
        elfs: Vec<PathBuf>,
        session: Rc<RefCell<DebugSession>>,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        Self::with_session(boot, elfs, session, cancel)
    }

    fn with_session(
        boot: Boot,
        elfs: Vec<PathBuf>,
        session: Rc<RefCell<DebugSession>>,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let symbols = Symbols::load(&elfs)?;
        if let Some(warning) = boot.staleness(&elfs) {
            log::warn!("{warning}");
        }
        let mut engine = Self {
            build: boot.build_digest(),
            boot,
            elfs,
            symbols,
            session,
            log: Vec::new(),
            cursor: 0,
            watches: Vec::new(),
            next_watch: 1,
            pending_hits: Vec::new(),
            cancel,
            cpus: Vec::new(),
            watchdog: None,
            samples: VecDeque::new(),
            stop_at: None,
            exceptions_seen: Vec::new(),
            exceptions: VecDeque::new(),
            host_notes: Vec::new(),
            unreplayable: None,
            frame_hook: None,
            snapshots: Vec::new(),
        };
        engine.track_fresh_machine();
        Ok(engine)
    }

    /// Direct access to the session, for tests and hosts.
    pub fn session(&self) -> RefMut<'_, DebugSession> {
        self.s()
    }

    /// The shared session itself, for a host that holds it beside the
    /// engine (the frontend's loop and console).
    pub fn shared_session(&self) -> Rc<RefCell<DebugSession>> {
        Rc::clone(&self.session)
    }

    /// The session, borrowed for one statement.
    fn s(&self) -> RefMut<'_, DebugSession> {
        self.session.borrow_mut()
    }

    /// Watchpoint hits since the last take. A function rather than
    /// `self.s().mutate()?.take_hits()?` inline, because a `for` over that
    /// expression would hold the session borrowed through the loop body.
    fn take_hits(&self) -> Result<Vec<WatchpointHit>, String> {
        self.s().mutate()?.take_hits()
    }

    /// Frames run since the machine was built.
    pub fn frame(&self) -> u64 {
        self.s().frame_count()
    }

    /// Where the machine is: frames completed, and cycles into the next.
    pub fn pos(&self) -> At {
        (self.frame(), self.s().frame_tick())
    }

    /// One cycle, through the session's frame accounting, with any logged
    /// event due at the new position delivered. Returns the instruction
    /// boundary mask.
    fn step(&mut self) -> Result<u32, String> {
        let mask = self.s().mutate()?.step()?;
        self.deliver_due()?;
        Ok(mask)
    }

    /// Reset the per-build observations to a machine that has just been built.
    fn track_fresh_machine(&mut self) {
        let cpus: Vec<(String, u32)> = match self.s().machine_mut().debug_bus() {
            Some(bus) => bus
                .cpus()
                .iter()
                .map(|(name, c)| (name.to_string(), c.debug_pc()))
                .collect(),
            None => Vec::new(),
        };
        self.cpus = cpus
            .into_iter()
            .map(|(name, first_pc)| CpuTrack {
                name,
                first_pc,
                started: false,
            })
            .collect();
        self.watchdog = self.watchdog_regs().map(|(count, fires)| WatchdogTrack {
            prev_count: count,
            fires,
            restarted: (0, "build"),
        });
        self.samples.clear();
        self.pending_hits.clear();
        self.exceptions_seen = self.exception_counts();
        self.exceptions.clear();
    }

    /// Each CPU's count of exceptions taken.
    fn exception_counts(&mut self) -> Vec<u64> {
        match self.s().machine_mut().debug_bus() {
            Some(bus) => bus
                .cpus()
                .iter()
                .map(|(_, c)| c.debug_exception_count())
                .collect(),
            None => Vec::new(),
        }
    }

    /// The exceptions taken since the last poll, which also go into the
    /// history tagged with the frame they happened in. A CPU keeps only its
    /// most recent ones, so a burst longer than that between polls shows as a
    /// gap in the sequence numbers; the counts stay exact.
    fn poll_exceptions(&mut self) -> Vec<(usize, DebugException)> {
        let counts = self.exception_counts();
        let mut fresh = Vec::new();
        for (cpu, &count) in counts.iter().enumerate() {
            let seen = self.exceptions_seen.get(cpu).copied().unwrap_or(0);
            if count <= seen {
                continue;
            }
            let recent: Vec<DebugException> = match self.s().machine_mut().debug_bus() {
                Some(bus) => bus
                    .cpus()
                    .get(cpu)
                    .map(|(_, c)| c.debug_recent_exceptions())
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            fresh.extend(
                recent
                    .into_iter()
                    .filter(|e| e.seq > seen)
                    .map(|e| (cpu, e)),
            );
        }
        self.exceptions_seen = counts;
        let frame = self.hit_frame();
        for (cpu, e) in &fresh {
            if self.exceptions.len() == EXCEPTION_HISTORY {
                self.exceptions.pop_front();
            }
            self.exceptions.push_back(SeenException {
                frame,
                cpu: *cpu,
                exception: e.clone(),
            });
        }
        fresh
    }

    /// One exception as a line: frame, CPU, sequence, kind and label, the
    /// faulting PC, the access for a bus or address error, the saved PC and
    /// SR, and the handler.
    fn exception_line(&self, frame: u64, cpu: usize, e: &DebugException) -> String {
        let kind = match e.kind {
            ExceptionKind::Fault => "fault",
            ExceptionKind::Trap => "trap",
            ExceptionKind::Interrupt => "interrupt",
            ExceptionKind::Halt => "HALT",
        };
        let mut s = format!(
            "frame {frame:>6}  cpu{cpu} #{} {kind}: {}  pc {}",
            e.seq,
            e.label,
            self.code_at(cpu, e.pc)
        );
        if let Some((addr, write)) = e.access {
            let _ = write!(
                s,
                "  access {} {}",
                self.at(cpu, addr),
                if write { "write" } else { "read" }
            );
        }
        let _ = write!(
            s,
            "  frame pc {}  sr ${:04X}",
            self.code_at(cpu, e.frame_pc),
            e.sr
        );
        if e.kind != ExceptionKind::Halt {
            let _ = write!(s, "  -> handler {}", self.code_at(cpu, e.handler));
        }
        s
    }

    /// `(cpu, exception)` pairs as a summary for a run report: counts by kind,
    /// and every fault, trap and halt listed, up to `MAX_LISTED_EXCEPTIONS`.
    /// Interrupts are only counted, since a game takes one or more a frame.
    fn render_exceptions(&self, s: &mut String, seen: &[(u64, usize, DebugException)]) {
        if seen.is_empty() {
            return;
        }
        let count = |k: ExceptionKind| seen.iter().filter(|(_, _, e)| e.kind == k).count();
        let _ = writeln!(
            s,
            "exceptions: {} fault(s), {} trap(s), {} halt(s), {} interrupt(s)",
            count(ExceptionKind::Fault),
            count(ExceptionKind::Trap),
            count(ExceptionKind::Halt),
            count(ExceptionKind::Interrupt)
        );
        let listed: Vec<&(u64, usize, DebugException)> = seen
            .iter()
            .filter(|(_, _, e)| e.kind != ExceptionKind::Interrupt)
            .collect();
        for (frame, cpu, e) in listed.iter().take(MAX_LISTED_EXCEPTIONS) {
            let _ = writeln!(s, "  {}", self.exception_line(*frame, *cpu, e));
        }
        if listed.len() > MAX_LISTED_EXCEPTIONS {
            let _ = writeln!(
                s,
                "  ({} more; the exceptions tool lists the recent ones)",
                listed.len() - MAX_LISTED_EXCEPTIONS
            );
        }
    }

    /// `(count, fires)` from the board's `Watchdog` device, if it has one.
    fn watchdog_regs(&mut self) -> Option<(u64, u64)> {
        let regs = self.s().device_registers(WATCHDOG_DEVICE);
        let get = |n: &str| regs.iter().find(|(name, _)| name == n).map(|(_, v)| *v);
        Some((get("count")?, get("fires")?))
    }

    /// Build a fresh machine from the same boot, keeping the replay log and the
    /// watches. The log is replayed from frame 0 by whoever runs frames next.
    fn rebuild(&mut self) -> Result<(), String> {
        let session = self.boot.build()?;
        self.install(session)
    }

    /// Put a freshly built machine in place, re-arm the watches and deliver
    /// what the log has due at frame 0.
    fn install(&mut self, session: DebugSession) -> Result<(), String> {
        *self.s() = session;
        self.stop_at = None;
        self.cursor = 0;
        self.track_fresh_machine();
        self.arm_watches()?;
        self.deliver_due()
    }

    /// One line saying the machine is part way through a frame, if it is.
    fn mid_note(&self) -> Option<String> {
        let tick = self.s().frame_tick();
        (tick > 0).then(|| {
            format!(
                "mid-frame: {tick} cycles into frame {} (run_frames finishes it first)",
                self.frame() + 1
            )
        })
    }

    fn arm_watches(&mut self) -> Result<(), String> {
        let mut s = self.s();
        let mut m = s.mutate()?;
        m.clear_watchpoints()?;
        for w in &self.watches {
            for &kind in w.kind.kinds() {
                match w.all_cpus {
                    true => {
                        m.watch(w.addr, w.len, kind, w.cond)?;
                    }
                    false => m.watch_cpu(w.cpu, w.addr, w.len, kind, w.cond)?,
                }
            }
        }
        Ok(())
    }

    /// Deliver every logged event due by the current timeline position. An
    /// event logged after `t` cycles of a frame reaches the machine before
    /// cycle `t + 1`, which is when it arrived the first time.
    fn deliver_due(&mut self) -> Result<(), String> {
        let now = self.pos();
        while let Some((at, rec)) = self.log.get(self.cursor) {
            if *at > now {
                break;
            }
            let rec = rec.clone();
            self.apply(&rec)?;
            self.cursor += 1;
        }
        Ok(())
    }

    fn apply(&mut self, rec: &Logged) -> Result<(), String> {
        let mut s = self.s();
        // These act on the machine directly. A reset through the session
        // would also zero its frame counter, which is the engine's timeline.
        match rec {
            Logged::ReleaseAll => {
                s.machine_mut().release_all_inputs();
                return Ok(());
            }
            Logged::Reset => {
                s.machine_mut().reset();
                return Ok(());
            }
            Logged::Dip { bank, value } => {
                s.machine_mut().set_dip_bank_value(*bank, *value);
                return Ok(());
            }
            _ => {}
        }
        let mut m = s.mutate()?;
        match rec {
            Logged::Button { name, pressed } => m.input(name, *pressed),
            Logged::Relative { name, delta } => m.input_relative(name, *delta),
            Logged::Absolute { name, value } => m.input_axis(name, *value),
            Logged::Marker { .. } | Logged::ReleaseAll | Logged::Reset | Logged::Dip { .. } => {
                Ok(())
            }
            Logged::Poke { cpu, addr, bytes } => {
                for (i, &b) in bytes.iter().enumerate() {
                    m.poke(*cpu, addr.wrapping_add(i as u32), b)?;
                }
                Ok(())
            }
            Logged::SetReg { cpu, name, value } => m.set_reg(*cpu, name, *value),
        }
    }

    fn cpu_name(&self, cpu: usize) -> &str {
        self.cpus.get(cpu).map_or("?", |c| c.name.as_str())
    }

    fn check_cpu(&self, cpu: usize) -> Result<(), String> {
        if self.cpus.is_empty() {
            return Err(format!(
                "{} has no debug support, so it exposes no CPUs",
                self.boot.machine()
            ));
        }
        if cpu >= self.cpus.len() {
            return Err(format!(
                "cpu {cpu} does not exist; this machine has {}",
                self.cpu_list()
            ));
        }
        Ok(())
    }

    fn cpu_list(&self) -> String {
        self.cpus
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{i} ({})", c.name))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The symbol name of `addr` on `cpu`, if the ELF files give it one.
    fn label(&self, cpu: usize, addr: u32) -> Option<String> {
        self.symbols.label(cpu, self.cpu_name(cpu), addr)
    }

    /// `addr` on `cpu` as `$XXXXXX`, with its symbol name in angle brackets
    /// when it has one: `$0100FC <_vblank>`.
    fn at(&self, cpu: usize, addr: u32) -> String {
        match self.label(cpu, addr) {
            Some(l) => format!("${addr:06X} <{l}>"),
            None => format!("${addr:06X}"),
        }
    }

    /// A code address on `cpu`, as [`at`](Self::at) writes it, followed by
    /// its source line when the line tables have one:
    /// `$000114 <leaf+$4> main.c:12`.
    fn code_at(&self, cpu: usize, pc: u32) -> String {
        let at = self.at(cpu, pc);
        match self.line_name(cpu, pc) {
            Some(l) => format!("{at} {l}"),
            None => at,
        }
    }

    /// `main.c:12` for a code address, if the line tables cover it.
    fn line_name(&self, cpu: usize, pc: u32) -> Option<String> {
        let loc = self.symbols.line_at(cpu, self.cpu_name(cpu), pc)?;
        Some(format!(
            "{}:{}",
            self.symbols.lines().file(loc.file).display,
            loc.line
        ))
    }

    /// `main.c:12:    depth_seen = x;` for a code address: the line and its
    /// text, or the line alone when the source cannot be read. Returns the
    /// location too, so a listing can print it only when it changes.
    fn source_header(&self, cpu: usize, pc: u32) -> Option<(Loc, String)> {
        let loc = self.symbols.line_at(cpu, self.cpu_name(cpu), pc)?;
        let lines = self.symbols.lines();
        let name = format!("{}:{}", lines.file(loc.file).display, loc.line);
        let header = match lines.source_line(loc.file, loc.line) {
            Some(text) => format!("{name}: {}", text.trim_end()),
            None => name,
        };
        Some((loc, header))
    }

    /// Resolve breakpoint arguments for `cpu`: each a number, a symbol, or a
    /// `file:line`, which may stand for several addresses (an unrolled
    /// loop). Returns the addresses and a note for each `file:line` saying
    /// where it landed.
    pub fn pc_args(&self, cpu: usize, ns: &[Num]) -> Result<(Vec<u32>, Vec<String>), String> {
        let mut pcs = Vec::new();
        let mut notes = Vec::new();
        for n in ns {
            if let Num::Str(s) = n
                && let Some(t) = self
                    .symbols
                    .line_target(cpu, self.cpu_name(cpu), s.trim())?
            {
                let display = &self.symbols.lines().file(t.file).display;
                let places: Vec<String> = t.addrs.iter().map(|&a| self.at(cpu, a)).collect();
                let moved = if t.line == t.asked {
                    String::new()
                } else {
                    format!(
                        " (line {} has no code; the next line with code is {})",
                        t.asked, t.line
                    )
                };
                notes.push(format!(
                    "breakpoint {display}:{}{moved} at {}",
                    t.line,
                    places.join(", ")
                ));
                pcs.extend(t.addrs);
                continue;
            }
            pcs.push(self.addr_arg(cpu, n, "pc")?);
        }
        Ok((pcs, notes))
    }

    /// Resolve an address argument for `cpu`: a number by the number rule,
    /// a `file:line` by the line tables (the lowest address the line starts
    /// at), or a string that starts like a name (`main`, `vblank_count+1`)
    /// by the symbol table.
    pub fn addr_arg(&self, cpu: usize, n: &Num, what: &str) -> Result<u32, String> {
        let Num::Str(s) = n else {
            return n.addr(what);
        };
        match self
            .symbols
            .address(cpu, self.cpu_name(cpu), s)
            .map_err(|e| format!("{what}: {e}"))?
        {
            Some(addr) => Ok(addr),
            None => n.addr(what),
        }
    }

    // ----- tools -------------------------------------------------------------

    /// `status`: what is booted and where it stands.
    pub fn status(&mut self) -> ToolResult {
        let mut s = String::new();
        let id = self.s().machine_id();
        let _ = writeln!(s, "machine: {} ({id})", self.boot.machine());
        let _ = writeln!(s, "boot: {}", self.boot.describe());
        if let Some(warning) = self.boot.staleness(&self.elfs) {
            let _ = writeln!(s, "{warning}");
        }
        if let Some(warning) = self.boot.drift() {
            let _ = writeln!(s, "{warning}");
        }
        let _ = writeln!(s, "frame: {}", self.frame());
        if let Some(note) = self.mid_note() {
            let _ = writeln!(s, "{note}");
        }
        let (w, h) = self.s().display_size();
        let _ = writeln!(s, "display: {w}x{h}");
        let _ = writeln!(s, "cpus:");
        if self.cpus.is_empty() {
            let _ = writeln!(s, "  none (no debug support)");
        }
        for i in 0..self.cpus.len() {
            let pc = self.s().pc(i).unwrap_or(0);
            let c = &self.cpus[i];
            let note = if c.started || pc != c.first_pc {
                String::new()
            } else {
                "  (has not moved since build: held in reset?)".to_string()
            };
            let _ = writeln!(s, "  {i} {}  pc ${pc:06X}{note}", c.name);
        }
        let mut names: Vec<&str> = self
            .s()
            .machine()
            .input_controls()
            .iter()
            .map(|c| c.stable_name)
            .collect();
        names.sort_unstable();
        let _ = writeln!(s, "inputs: {}", names.join(", "));
        match self.watchdog_regs() {
            Some((count, fires)) => {
                let _ = writeln!(
                    s,
                    "watchdog: supported (count {count}, fires {fires}); run_frames can stop_on_watchdog"
                );
            }
            None => {
                let _ = writeln!(
                    s,
                    "watchdog: not reported by this board (no Watchdog device)"
                );
            }
        }
        if self.symbols.is_empty() {
            let _ = writeln!(s, "elf: none (addresses are not labeled)");
        } else {
            let _ = writeln!(s, "elf (read at the last open or reload):");
            for (i, f) in self.symbols.files().iter().enumerate() {
                let cpus: Vec<String> = (0..self.cpus.len())
                    .filter(|&c| self.symbols.applies(i, c, self.cpu_name(c)))
                    .map(|c| format!("{c} ({})", self.cpu_name(c)))
                    .collect();
                let labels = if cpus.is_empty() {
                    "labels no CPU on this machine".to_string()
                } else {
                    format!("labels cpu {}", cpus.join(", "))
                };
                let dwarf = match (f.line_rows, f.frames) {
                    (0, false) => "no DWARF (build with -g for source lines and where)".to_string(),
                    (rows, frames) => format!(
                        "{rows} line row(s), {}",
                        if frames {
                            "call frame info"
                        } else {
                            "no call frame info (where shows one frame)"
                        }
                    ),
                };
                let _ = writeln!(
                    s,
                    "  {}: {:?} {}-endian, {} symbol(s), {dwarf}, {labels}",
                    f.path.display(),
                    f.arch,
                    if f.little_endian { "little" } else { "big" },
                    f.symbols
                );
            }
        }
        self.poll_exceptions();
        let kinds = |k: ExceptionKind| {
            self.exceptions
                .iter()
                .filter(|x| x.exception.kind == k)
                .count()
        };
        let (faults, traps, halts) = (
            kinds(ExceptionKind::Fault),
            kinds(ExceptionKind::Trap),
            kinds(ExceptionKind::Halt),
        );
        let total: u64 = self.exceptions_seen.iter().sum();
        let _ = writeln!(
            s,
            "exceptions: {total} since the build; in the recent history {faults} fault(s), \
             {traps} trap(s), {halts} halt(s) (the exceptions tool lists them)"
        );
        let pending = self.log.len() - self.cursor;
        let _ = writeln!(
            s,
            "replay log: {} event(s) (inputs, pokes and markers), {pending} still to come",
            self.log.len()
        );
        if self.watches.is_empty() {
            let _ = write!(s, "watches: none");
        } else {
            let _ = writeln!(s, "watches:");
            let lines: Vec<String> = self
                .watches
                .iter()
                .map(|w| format!("  {}", self.describe_watch(w)))
                .collect();
            let _ = write!(s, "{}", lines.join("\n"));
        }
        text(s)
    }

    /// `reload`: a fresh build from the same ROM path or flat image, with the
    /// replay log cleared and the ELF files read again. A flat image is read
    /// again too, and its new digest becomes the one `run_to_frame` checks.
    /// Watches stay armed, at the addresses they were armed at: a symbol that
    /// moved in the rebuild does not take its watch with it.
    pub fn reload(&mut self) -> ToolResult {
        self.fresh_build(false)?;
        self.status()
    }

    /// `reload {replay}`: the same fresh build, but the replay log is kept and
    /// replayed onto it, to `to` or by default to where the session stood
    /// (frame and cycle). This is how a rebuilt game gets back to the moment
    /// being debugged. The report says whether the build changed, since the
    /// inputs then land on the same frames of a program that may react
    /// differently, and warns that logged pokes carry the old build's
    /// addresses.
    pub fn reload_replay(&mut self, to: Option<Target>) -> ToolResult {
        self.replayable()?;
        let was = self.pos();
        let old_build = self.build;
        if let Some(Target::Marker(label)) = &to {
            self.marker_at(label)?;
        }
        self.fresh_build(true)?;
        let mut s = String::from("reloaded and replayed the kept history onto the new build\n");
        s.push_str(&self.build_change(old_build, "the previous build"));
        let report = match to {
            Some(t) => self.run_to_target(&t, None)?,
            None => self.run_to_target(&Target::Frame(was.0), Some(was))?,
        };
        s.push_str(&report);
        text(s)
    }

    /// Read the ELF files and the boot's files again and build the machine,
    /// keeping the log (for a replay) or clearing it. Everything is read and
    /// built before anything is replaced: if an ELF file or the image is
    /// mid-write or gone, the machine, the log and the old names stay as
    /// they were.
    fn fresh_build(&mut self, keep_log: bool) -> Result<(), String> {
        let symbols = Symbols::load(&self.elfs)?;
        let boot = self.boot.refreshed()?;
        let session = boot.build()?;
        self.symbols = symbols;
        self.build = boot.build_digest();
        self.boot = boot;
        if !keep_log {
            self.log.clear();
            self.unreplayable = None;
        }
        self.install(session)
    }

    /// An error when the timeline cannot be replayed exactly.
    fn replayable(&self) -> Result<(), String> {
        match &self.unreplayable {
            Some(why) => Err(format!(
                "the history cannot be replayed exactly: {why}; reload (or a hard reset in \
                 the frontend) starts a new timeline"
            )),
            None => Ok(()),
        }
    }

    /// One line saying whether a replay goes onto the build `old` was taken
    /// from (`whose` names it), and a warning when pokes are being replayed
    /// onto a different one.
    fn build_change(&self, old: Option<[u8; 32]>, whose: &str) -> String {
        let pokes = self
            .log
            .iter()
            .filter(|(_, e)| matches!(e, Logged::Poke { .. }))
            .count();
        let short = |d: &[u8; 32]| short_hex(d);
        let mut s = match (old, self.build) {
            (Some(a), Some(b)) if a == b => {
                format!("build: unchanged from {whose} (sha256 {})\n", short(&b))
            }
            (Some(a), Some(b)) => format!(
                "build: CHANGED from {whose} (sha256 {} -> {}): the logged inputs land on the \
                 same frames and cycles, but the program may react to them differently\n",
                short(&a),
                short(&b)
            ),
            _ => format!(
                "build: cannot tell whether it differs from {whose} (a ROM directory or a bare \
                 machine has no single digest)\n"
            ),
        };
        let changed = !matches!((old, self.build), (Some(a), Some(b)) if a == b);
        if changed && pokes > 0 {
            let _ = writeln!(
                s,
                "warning: {pokes} replayed event(s) are memory pokes at the addresses they had \
                 in {whose}; a variable or routine that moved will not get them"
            );
        }
        s
    }

    /// `load_image`: boot the open machine from a flat program image instead
    /// of its ROM set. The machine is built afresh from the image and reset,
    /// so this is a new boot: the replay log is cleared (its events belonged
    /// to the old one), the ELF files are read again, and the watches stay
    /// armed, as on `reload`. The path and digest are kept, never the bytes:
    /// `run_to_frame` and `reload` read the file again.
    pub fn load_image(&mut self, path: &str) -> ToolResult {
        if matches!(self.boot, Boot::Host { .. }) {
            return Err(
                "the host (the frontend) boots this machine itself, so load_image cannot \
                 replace it; flat images are for a headless phosphor-mcp session"
                    .to_string(),
            );
        }
        let machine = self.boot.machine().to_string();
        // An unsupported machine is the answer whatever the path says.
        flat_target(&machine)?;
        let image = std::fs::canonicalize(path).map_err(|e| {
            let cwd = std::env::current_dir()
                .map_or_else(|_| "?".to_string(), |p| p.display().to_string());
            format!("cannot open image {path}: {e} (a relative path resolves against {cwd})")
        })?;
        let (bytes, digest) = read_flat(&machine, &image)?;
        let symbols = Symbols::load(&self.elfs)?;
        let session = DebugSession::from_machine((flat_target(&machine)?.build)(&bytes));
        let cleared = self.log.len();
        self.symbols = symbols;
        self.boot = Boot::Flat {
            machine,
            image,
            digest,
        };
        self.build = Some(digest);
        self.log.clear();
        self.install(session)?;

        let mut s = format!(
            "loaded {} bytes and reset the machine; run_to_frame rebuilds from this image, \
             and reload reads it again (a rebuilt file comes in that way)\n",
            bytes.len()
        );
        if cleared > 0 {
            let _ = writeln!(
                s,
                "cleared {cleared} logged event(s): they belonged to the previous boot"
            );
        }
        for o in self.status()? {
            if let Out::Text(t) = o {
                s.push_str(&t);
            }
        }
        text(s)
    }

    // ----- host hooks ----------------------------------------------------------
    //
    // A host that drives the machine itself (the frontend, with its player at
    // the controls) calls these instead of touching the machine, so the
    // engine's timeline counts its frames and its history holds what the
    // player did. Each applies the action as well as logging it. They act with
    // the session's movie lock lifted: the lock refuses an agent's changes
    // during a take, and these are the player's, which a take records.

    /// Install or remove the per-frame hook. The frontend installs one around
    /// each call it serves, to present the frames an agent's run produces.
    pub fn set_frame_hook(&mut self, hook: Option<FrameHook>) {
        self.frame_hook = hook;
    }

    /// Give the hook the frame just finished, if one is installed.
    fn after_frame(&mut self) {
        if let Some(mut hook) = self.frame_hook.take() {
            hook(&self.session.borrow());
            self.frame_hook = Some(hook);
        }
    }

    /// Run `f` with the session's lock lifted, then put it back.
    fn as_host<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<T, String> {
        let was = self.s().is_locked();
        self.s().set_locked(false);
        let r = f(self);
        self.s().set_locked(was);
        r
    }

    /// Run one frame for the host. Logged events due in it are delivered;
    /// watch hits wait for the agent's next run report (at most
    /// [`MAX_HITS`]), and so does a watchdog fire.
    pub fn host_frame(&mut self) -> Result<(), String> {
        self.as_host(|e| {
            e.stop_at = None;
            e.finish_frame()?;
            let frame = e.frame();
            let mut dropped = 0usize;
            for hit in e.take_hits()? {
                if e.pending_hits.len() < MAX_HITS {
                    e.pending_hits.push((frame, hit));
                } else {
                    dropped += 1;
                }
            }
            if dropped > 0 {
                e.host_notes.push(format!(
                    "dropped {dropped} watch hit(s) in frame {frame}, which the host ran: the \
                     queue for your next report was full"
                ));
            }
            e.poll_exceptions();
            e.sample_pcs(frame);
            if e.observe_watchdog(frame).is_some() {
                e.host_notes.push(format!(
                    "the watchdog fired in frame {frame}, which the host ran"
                ));
            }
            e.deliver_due()
        })
    }

    /// Apply a player's action and log it. Unlike an agent's input, it drops
    /// nothing logged for later: the player pressing a key does not cancel
    /// the release of a press the agent timed.
    pub fn host_apply(&mut self, event: HostEvent) -> Result<(), String> {
        let rec = self.host_record(event)?;
        self.as_host(|e| {
            e.apply(&rec)?;
            e.log_now(rec);
            Ok(())
        })
    }

    /// Log a player's action the host has already applied itself (the
    /// frontend sends input through its own tees, so a movie take records
    /// it too).
    pub fn host_applied(&mut self, event: HostEvent) -> Result<(), String> {
        let rec = self.host_record(event)?;
        self.log_now(rec);
        Ok(())
    }

    /// A host event as a history record, controls by their stable names.
    fn host_record(&self, event: HostEvent) -> Result<Logged, String> {
        Ok(match event {
            HostEvent::Input(InputEvent::Button { id, pressed }) => Logged::Button {
                name: self.control_name(id)?,
                pressed,
            },
            HostEvent::Input(InputEvent::Relative { id, delta }) => Logged::Relative {
                name: self.control_name(id)?,
                delta,
            },
            HostEvent::Input(InputEvent::Absolute { id, value }) => Logged::Absolute {
                name: self.control_name(id)?,
                value,
            },
            HostEvent::ReleaseAll => Logged::ReleaseAll,
            HostEvent::Reset => Logged::Reset,
            HostEvent::Dip { bank, value } => Logged::Dip { bank, value },
            HostEvent::Poke { cpu, addr, bytes } => Logged::Poke { cpu, addr, bytes },
        })
    }

    /// The stable name of the control a host's event addresses.
    fn control_name(&self, id: InputId) -> Result<String, String> {
        self.s()
            .machine()
            .input_controls()
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.stable_name.to_string())
            .ok_or_else(|| format!("input {id:?} is not one of this machine's controls"))
    }

    /// Log `rec` at the current place, keeping what is logged for later.
    fn log_now(&mut self, rec: Logged) {
        let now = self.pos();
        self.log.insert(self.cursor, (now, rec));
        self.cursor += 1;
    }

    /// The host replaced the machine with a fresh build (a hard reset, a movie
    /// arm): a new timeline from power-on. `boot` builds that machine again.
    /// The history is cleared, as `reload` clears it; watches are re-armed on
    /// the new machine.
    pub fn host_rebuilt(&mut self, boot: Boot) -> Result<(), String> {
        self.build = boot.build_digest();
        self.boot = boot;
        self.log.clear();
        self.unreplayable = None;
        self.stop_at = None;
        self.cursor = 0;
        self.track_fresh_machine();
        self.as_host(|e| e.arm_watches())
    }

    /// The host did something a cold boot cannot replay (`what`: "a save
    /// state was loaded", "a debugger device control was used"), so the
    /// history stops being a way back until the next rebuild.
    pub fn host_unreplayable(&mut self, what: &str) {
        let frame = self.frame();
        self.unreplayable = Some(format!("{what} at frame {frame}"));
        self.stop_at = None;
        self.host_notes.push(format!(
            "{what} at frame {frame}: run_to_frame and reload {{replay}} are refused until a \
             rebuild starts a new timeline"
        ));
    }

    /// `run_frames`.
    pub fn run_frames(&mut self, n: u64, stop_on_watchdog: bool) -> ToolResult {
        self.run_frames_checked(n, stop_on_watchdog, None)
    }

    /// `run_frames` with optional hang detection.
    pub fn run_frames_checked(
        &mut self,
        n: u64,
        stop_on_watchdog: bool,
        hang: Option<HangCheck>,
    ) -> ToolResult {
        if stop_on_watchdog && self.watchdog.is_none() {
            return Err(format!(
                "{} reports no Watchdog device, so stop_on_watchdog cannot work here; \
                 run without it",
                self.boot.machine()
            ));
        }
        text(self.run_checked(n, stop_on_watchdog, hang)?.text)
    }

    /// `run_to_frame`: a fresh build, then the replay log replayed to frame `n`.
    /// The only way back in time; also a way forward.
    pub fn run_to_frame(&mut self, n: u64) -> ToolResult {
        self.run_to(&Target::Frame(n))
    }

    /// `run_to_frame` to a frame or a marker.
    pub fn run_to(&mut self, target: &Target) -> ToolResult {
        self.replayable()?;
        if let Target::Marker(label) = target {
            self.marker_at(label)?;
        }
        self.rebuild()?;
        let report = self.run_to_target(target, None)?;
        text(format!(
            "rebuilt from a cold boot and replayed the logged inputs and pokes\n{report}"
        ))
    }

    /// From a fresh build, replay to `target`: whole frames to a frame, or to
    /// a marker's frame and then cycle by cycle to its exact place. `exact`
    /// overrides a frame target with a full position (a replay back to where
    /// the session stood). Returns the report.
    fn run_to_target(&mut self, target: &Target, exact: Option<At>) -> Result<String, String> {
        let (at, what) = match (exact, target) {
            (Some(at), _) => (at, "where the session stood".to_string()),
            (None, Target::Frame(n)) => ((*n, 0), format!("frame {n}")),
            (None, Target::Marker(label)) => (self.marker_at(label)?, format!("marker {label:?}")),
        };
        let report = self.run(at.0, false)?;
        let mut s = report.text;
        if at.1 > 0 && self.frame() == at.0 {
            while self.pos() < at {
                self.step()?;
            }
            let _ = write!(
                s,
                "\nthen stepped {} cycles into frame {}, to {what}",
                at.1,
                at.0 + 1
            );
        } else {
            let _ = write!(s, "\nreplayed to {what}");
        }
        Ok(s)
    }

    /// The place of the marker called `label`.
    fn marker_at(&self, label: &str) -> Result<At, String> {
        self.log
            .iter()
            .find(|(_, e)| matches!(e, Logged::Marker { label: l } if l == label))
            .map(|(at, _)| *at)
            .ok_or_else(|| {
                let known: Vec<String> = self
                    .log
                    .iter()
                    .filter_map(|(_, e)| match e {
                        Logged::Marker { label } => Some(format!("{label:?}")),
                        _ => None,
                    })
                    .collect();
                if known.is_empty() {
                    format!("no marker {label:?}: none is set (mark sets one)")
                } else {
                    format!("no marker {label:?}; the markers are {}", known.join(", "))
                }
            })
    }

    /// `mark`: name the current place on the timeline. Changes nothing and
    /// drops nothing logged for later; `run_to_frame {marker}` comes back
    /// here exactly, and `reload {replay, marker}` gets here on a rebuilt
    /// game. A label already in use moves to here.
    pub fn mark(&mut self, label: &str) -> ToolResult {
        let label = label.trim();
        if label.is_empty() {
            return Err("label is empty: give the marker a name".to_string());
        }
        let now = self.pos();
        let mut moved_from = None;
        self.log.retain(|(at, e)| {
            let same = matches!(e, Logged::Marker { label: l } if l == label);
            if same {
                moved_from = Some(*at);
            }
            !same
        });
        // Keep the cursor on the first undelivered event after the removal.
        self.cursor = self.log.partition_point(|(at, _)| *at <= now);
        self.log.insert(
            self.cursor,
            (
                now,
                Logged::Marker {
                    label: label.to_string(),
                },
            ),
        );
        self.cursor += 1;
        let mut s = format!(
            "marker {label:?} at frame {} cycle {} (run_to_frame {{marker: {label:?}}} comes back \
             here exactly)",
            now.0, now.1
        );
        if let Some((f, c)) = moved_from {
            let _ = write!(s, "\nmoved from frame {f} cycle {c}");
        }
        text(s)
    }

    /// `history`: the replay log, one event per line with its place, at most
    /// [`MAX_HISTORY`]; or, with `json`, the whole log as a document that
    /// `replay` takes back, in this session or a later one.
    pub fn history(&self, json: bool) -> ToolResult {
        if json {
            let h = History {
                phosphor_mcp_history: HISTORY_VERSION,
                machine: self.boot.machine().to_string(),
                build: self
                    .build
                    .map(|d| d.iter().map(|b| format!("{b:02x}")).collect()),
                frame: self.pos().0,
                cycle: self.pos().1,
                events: self
                    .log
                    .iter()
                    .map(|((frame, cycle), event)| HistoryEvent {
                        frame: *frame,
                        cycle: *cycle,
                        event: event.clone(),
                    })
                    .collect(),
            };
            return serde_json::to_string(&h)
                .map_err(|e| format!("encoding the history: {e}"))
                .and_then(text);
        }
        let mut s = format!(
            "history: {} event(s), {} delivered; the session is at frame {} cycle {}\n",
            self.log.len(),
            self.cursor,
            self.pos().0,
            self.pos().1
        );
        if self.log.is_empty() {
            s.push_str("(nothing logged: inputs, pokes and markers are logged as they are sent)");
            return text(s);
        }
        for (i, ((f, c), e)) in self.log.iter().take(MAX_HISTORY).enumerate() {
            let due = if i < self.cursor { " " } else { "*" };
            let _ = writeln!(s, "{due} frame {f:>6} +{c:>7}  {e}");
        }
        if self.log.len() > MAX_HISTORY {
            let _ = writeln!(
                s,
                "(truncated: {} events, {MAX_HISTORY} shown; history {{json: true}} has them all)",
                self.log.len()
            );
        }
        if self.cursor < self.log.len() {
            s.push_str("(* = not delivered yet: logged for later frames)\n");
        }
        text(s.trim_end().to_string())
    }

    /// `replay`: take a history exported by `history {json}`, make it the
    /// replay log, rebuild, and replay to `to` (default: where the history
    /// was exported). A history from another build is refused unless
    /// `allow_different_build` is set, and then the report says so.
    pub fn replay(
        &mut self,
        history: &str,
        to: Option<Target>,
        allow_different_build: bool,
    ) -> ToolResult {
        let h: History = serde_json::from_str(history)
            .map_err(|e| format!("history is not a history {{json: true}} export: {e}"))?;
        if h.phosphor_mcp_history != HISTORY_VERSION {
            return Err(format!(
                "history format {} is not the {HISTORY_VERSION} this server reads",
                h.phosphor_mcp_history
            ));
        }
        if h.machine != self.boot.machine() {
            return Err(format!(
                "the history was recorded on {}, but {} is open; open {} first",
                h.machine,
                self.boot.machine(),
                h.machine
            ));
        }
        let theirs: Option<[u8; 32]> = h.build.as_deref().and_then(parse_digest);
        let differs = matches!((theirs, self.build), (Some(a), Some(b)) if a != b);
        if differs && !allow_different_build {
            return Err(format!(
                "the history was recorded on another build (sha256 {} there, {} here); set \
                 allow_different_build to replay it anyway",
                theirs.map_or_else(|| "?".to_string(), |d| short_hex(&d)),
                self.build
                    .map_or_else(|| "?".to_string(), |d| short_hex(&d))
            ));
        }
        let mut log: Vec<(At, Logged)> = h
            .events
            .into_iter()
            .map(|e| ((e.frame, e.cycle), e.event))
            .collect();
        log.sort_by_key(|(at, _)| *at);
        let old_log = std::mem::replace(&mut self.log, log);
        if let Some(Target::Marker(label)) = &to
            && let Err(e) = self.marker_at(label)
        {
            self.log = old_log;
            return Err(e);
        }
        if let Err(e) = self.rebuild() {
            self.log = old_log;
            return Err(e);
        }
        let mut s = format!(
            "replaced the replay log with the history's {} event(s), rebuilt, and replayed\n",
            self.log.len()
        );
        s.push_str(&self.build_change(theirs, "the history's build"));
        let exported = (h.frame, h.cycle);
        let report = match to {
            Some(t) => self.run_to_target(&t, None)?,
            None => self.run_to_target(&Target::Frame(exported.0), Some(exported))?,
        };
        s.push_str(&report);
        text(s)
    }

    /// `load_movie`: bind a recorded input movie (`.phmi`) onto the open
    /// machine and run it, the engine counterpart of `disasm replay` and
    /// `disasm trace --movie`. The machine must already be open from its ROM
    /// set; the boot becomes a `Boot::Movie`, so `reload` and `run_to_frame`
    /// rebuild onto the same recording. The replay log is cleared, since its
    /// events belonged to the previous timeline, while watches stay armed:
    /// arm a watch, load the movie, run.
    pub fn load_movie(
        &mut self,
        path: &str,
        rom_set: Option<&str>,
        lenient: bool,
        to: Option<Target>,
    ) -> ToolResult {
        if matches!(to, Some(Target::Marker(_))) {
            return Err(
                "a movie runs to a frame: the recording's markers are not addressable".to_string(),
            );
        }
        let rom_path = match &self.boot {
            Boot::Rom { rom_path, .. } | Boot::Movie { rom_path, .. } => rom_path.clone(),
            Boot::Bare { .. } => {
                return Err(
                    "load_movie needs a machine open from its ROM set; a bare machine has no \
                     dump to check the recording against"
                        .to_string(),
                );
            }
            Boot::Flat { .. } => {
                return Err(
                    "load_movie needs a machine open from its ROM set; a flat image is not one"
                        .to_string(),
                );
            }
            Boot::Host { .. } => {
                return Err(
                    "load_movie is not available on a frontend-attached machine: the window's \
                     machine is the one open"
                        .to_string(),
                );
            }
        };
        // Read before touching any state: a missing file must not disturb
        // the open machine.
        let movie =
            std::fs::canonicalize(path).map_err(|e| format!("reading movie {path}: {e}"))?;
        let bytes =
            std::fs::read(&movie).map_err(|e| format!("reading movie {}: {e}", movie.display()))?;
        let old_build = self.build;
        let boot = Boot::Movie {
            machine: self.boot.machine().to_string(),
            movie,
            movie_digest: Sha256::digest(&bytes).into(),
            rom_path,
            rom_set: rom_set.map(str::to_string),
            lenient,
        };
        // `fresh_build` inlined: it would swap the boot before building, so
        // a movie recorded for another machine would leave a `Movie` boot on
        // the old session. Build first, swap only on success.
        let symbols = Symbols::load(&self.elfs)?;
        let session = boot.build()?;
        self.symbols = symbols;
        self.build = boot.build_digest();
        self.boot = boot;
        self.log.clear();
        self.unreplayable = None;
        self.pending_hits.clear();
        self.install(session)?;
        let span = self.s().movie_span().ok_or_else(|| {
            "loaded the movie, but the bound recording reports no span".to_string()
        })?;
        let mut s = "loaded the movie and replayed it from power-on\n".to_string();
        s.push_str(&self.build_change(old_build, "the previously open build"));
        let report = match to {
            Some(t) => self.run_to_target(&t, None)?,
            None => self.run_to_target(&Target::Frame(span), None)?,
        };
        s.push_str(&report);
        text(s)
    }

    /// `events`: run `n` frames with the board's bus-event trace on and list
    /// what it recorded, keeping only `kinds` when given, at most `max`.
    /// What a board records is its own choice (System 1 records bus writes
    /// through its address map); one that records nothing says so.
    pub fn events(&mut self, n: u64, kinds: &[DebugEventKind], max: usize) -> ToolResult {
        self.s().mutate()?.set_trace(true)?;
        let run = self.run(n, false);
        let events = self.s().mutate()?.take_events();
        self.s().mutate()?.set_trace(false)?;
        let report = run?;
        let events = events?;
        let kept: Vec<&DebugEvent> = events
            .iter()
            .filter(|e| kinds.is_empty() || kinds.contains(&e.kind))
            .collect();
        let mut s = format!(
            "{}\nevents: {} recorded, {} kept{}\n",
            report.text,
            events.len(),
            kept.len(),
            if kinds.is_empty() {
                String::new()
            } else {
                let t: Vec<&str> = kinds.iter().map(|k| k.token()).collect();
                format!(" (kinds {})", t.join(", "))
            }
        );
        if events.is_empty() {
            s.push_str(
                "(this board recorded no events in those frames: it may record none, or nothing \
                 of that kind happened)",
            );
            return text(s);
        }
        let shown = max.clamp(1, MAX_EVENTS);
        let _ = writeln!(
            s,
            "columns: cycle, cpu and pc, kind, address = value, region"
        );
        for e in kept.iter().take(shown) {
            let _ = writeln!(s, "{}", self.event_line(e));
        }
        if kept.len() > shown {
            let _ = writeln!(
                s,
                "(truncated: {} kept, {shown} shown; narrow kinds or run fewer frames)",
                kept.len()
            );
        }
        text(s.trim_end().to_string())
    }

    fn event_line(&self, e: &DebugEvent) -> String {
        let mut s = format!("{:>12}", e.cycle);
        match (e.cpu_index, e.pc) {
            (Some(cpu), Some(pc)) => {
                let _ = write!(s, "  cpu{cpu} {}", self.code_at(cpu, pc));
            }
            (Some(cpu), None) => {
                let _ = write!(s, "  cpu{cpu}");
            }
            _ => {}
        }
        let _ = write!(s, "  {}", e.kind.label());
        if let Some(addr) = e.addr {
            let cpu = e.cpu_index.unwrap_or(0);
            let _ = write!(s, " {}", self.at(cpu, addr));
        }
        if let Some(v) = e.value {
            let digits = usize::from(e.width.max(1)) * 2;
            let _ = write!(s, " = ${v:0digits$X}");
        }
        if let Some(r) = e.region {
            let _ = write!(s, "  [{r}]");
        }
        if let Some(d) = e.device {
            let _ = write!(s, "  ({d})");
        }
        if let Some(d) = e.detail {
            let _ = write!(s, "  {d}");
        }
        s
    }

    /// Run to the next frame boundary. A frame already part-run, or one with
    /// a logged event part way through it, goes cycle by cycle so the event
    /// lands on its cycle; any other goes whole through `run_frame`. Both end
    /// on the same bytes on a board whose stepped frame ends like its
    /// `run_frame` (System 1).
    fn finish_frame(&mut self) -> Result<(), String> {
        self.deliver_due()?;
        let f = self.frame();
        let event_inside = self.log[self.cursor..]
            .first()
            .is_some_and(|((ef, _), _)| *ef == f);
        if self.s().frame_tick() > 0 || event_inside {
            while self.frame() == f {
                self.step()?;
            }
        } else {
            self.s().mutate()?.run_frames(1)?;
        }
        Ok(())
    }

    /// The frame a hit taken now happened in, counted the way a frame number
    /// is everywhere else: frame `N` is the `N`th frame run.
    fn hit_frame(&self) -> u64 {
        if self.s().frame_tick() == 0 {
            self.frame()
        } else {
            self.frame() + 1
        }
    }

    /// The run loop shared by `run_frames` and `run_to_frame`. A frame left
    /// part-run by a stop or a trace is finished first and counts as the
    /// first of the `n`.
    pub fn run(&mut self, n: u64, stop_on_watchdog: bool) -> Result<RunReport, String> {
        self.run_checked(n, stop_on_watchdog, None)
    }

    /// [`run`](Self::run), stopping on a hang when `hang` is given: a CPU
    /// that has started (one held in reset since the build would always
    /// count) whose end-of-frame PC stays within the window for the frames.
    /// The count starts with this run, and a watchdog reset starts it over.
    pub fn run_checked(
        &mut self,
        n: u64,
        stop_on_watchdog: bool,
        hang: Option<HangCheck>,
    ) -> Result<RunReport, String> {
        self.cancel.store(false, Ordering::SeqCst);
        self.stop_at = None;
        let start = self.frame();
        let from_tick = self.s().frame_tick();
        let mut stop = Stop::Completed;
        let mut hits: Vec<(u64, WatchpointHit)> = std::mem::take(&mut self.pending_hits);
        let mut fires_seen = 0u64;
        let mut excs: Vec<(u64, usize, DebugException)> = Vec::new();
        let mut fire_report: Option<String> = None;
        let mut detector = hang.map(|h| HangDetector::with_params(h.window, h.frames));
        let mut hang_report: Option<String> = None;

        for _ in 0..n {
            if self.cancel.load(Ordering::SeqCst) {
                stop = Stop::Canceled;
                break;
            }
            self.finish_frame()?;
            self.after_frame();
            let frame = self.frame();
            for hit in self.take_hits()? {
                hits.push((frame, hit));
            }
            for (cpu, e) in self.poll_exceptions() {
                excs.push((frame, cpu, e));
            }
            self.sample_pcs(frame);
            if let Some(report) = self.observe_watchdog(frame) {
                fires_seen += 1;
                fire_report = Some(report);
                if let Some(d) = detector.as_mut() {
                    d.reset();
                }
                if stop_on_watchdog {
                    stop = Stop::Watchdog;
                    break;
                }
            }
            if let Some(d) = detector.as_mut()
                && let Some(report) = self.observe_hang(d, frame)
            {
                hang_report = Some(report);
                stop = Stop::Hang;
                break;
            }
        }
        self.deliver_due()?;

        let end = self.frame();
        let mut s: String = std::mem::take(&mut self.host_notes)
            .into_iter()
            .map(|n| format!("{n}\n"))
            .collect();
        let _ = writeln!(
            s,
            "ran {} frame(s): frame {start} -> {end}; stopped: {}",
            end - start,
            stop.label()
        );
        if from_tick > 0 && end > start {
            let _ = writeln!(
                s,
                "(frame {} was finished from cycle {from_tick}, where the machine had stopped)",
                start + 1
            );
        }
        self.render_hits(&mut s, &hits);
        self.render_exceptions(&mut s, &excs);
        if let Some(report) = fire_report {
            if fires_seen > 1 {
                let _ = writeln!(
                    s,
                    "watchdog fired {fires_seen} times in this run; the last one:"
                );
            }
            s.push_str(&report);
        }
        if let Some(report) = hang_report {
            s.push_str(&report);
        }
        Ok(RunReport {
            frames_run: end - start,
            stop,
            text: s.trim_end().to_string(),
        })
    }

    /// `run_until`: run cycle by cycle for up to `max_frames` frame
    /// boundaries, stopping at the first PC breakpoint or watch hit `until`
    /// asks for, or at a watchdog fire.
    ///
    /// The machine is stepped in place: no save is taken or loaded, because a
    /// load restarts the 68000's instruction in progress and so is never
    /// exact. Stepping is exact on a board whose stepped frame ends like its
    /// `run_frame` (System 1 does: `a_stepped_frame_ends_exactly_like_run_frame`
    /// in `skyhook.rs`), so a stop is simply where the machine now is, and
    /// every tool, `run_until` included, goes on from there.
    ///
    /// A breakpoint stops with the CPU on the instruction's boundary, about to
    /// execute it. A watch stops after the instruction that made the access:
    /// the hit is noted, and the stop waits for that CPU's next boundary.
    pub fn run_until(&mut self, until: &Until, max_frames: u64) -> ToolResult {
        for &(cpu, _) in &until.pcs {
            self.check_cpu(cpu)?;
        }
        let other_stops =
            !until.pcs.is_empty() || until.on_watchdog || !until.on_exceptions.is_empty();
        if !other_stops && !until.on_watch {
            return Err(
                "nothing to stop on: give pc addresses, set stop_on_watch with a watch \
                 armed, set stop_on, or set stop_on_watchdog"
                    .to_string(),
            );
        }
        if until.on_watch && self.watches.is_empty() && !other_stops {
            return Err("stop_on_watch is set but no watch is armed: call watch first".to_string());
        }
        if until.on_watchdog && self.watchdog.is_none() {
            return Err(format!(
                "{} reports no Watchdog device, so stop_on_watchdog cannot work here",
                self.boot.machine()
            ));
        }
        if self.s().machine().cycles_per_frame() == 0 {
            return Err(format!(
                "{} reports 0 cycles per frame, so it cannot be stepped by cycle",
                self.boot.machine()
            ));
        }

        self.cancel.store(false, Ordering::SeqCst);
        self.stop_at = None;
        let first = self.pos();
        let watching = until.on_watch && !self.watches.is_empty();
        let mut hits: Vec<(u64, WatchpointHit)> = std::mem::take(&mut self.pending_hits);
        let mut pending: Option<WatchpointHit> = None;
        let mut stopped: Option<(usize, u32, Option<WatchpointHit>)> = None;
        let mut stop = Stop::Completed;
        let mut fire_report: Option<String> = None;
        // Every exception noticed, for the report; the one being stopped on,
        // waiting for its CPU to reach the handler's first instruction.
        let mut excs: Vec<(u64, usize, DebugException)> = Vec::new();
        let mut exc_stop: Option<(u64, usize, DebugException)> = None;
        let stops_on = |k: ExceptionKind| {
            let k = if k == ExceptionKind::Halt {
                ExceptionKind::Fault
            } else {
                k
            };
            until.on_exceptions.contains(&k)
        };

        let mut frames = 0;
        'run: while frames < max_frames {
            if self.cancel.load(Ordering::SeqCst) {
                stop = Stop::Canceled;
                break;
            }
            let f = self.frame();
            while self.frame() == f {
                let mask = self.step()?;
                for hit in self.take_hits()? {
                    if watching && pending.is_none() {
                        pending = Some(hit);
                    }
                    hits.push((self.hit_frame(), hit));
                }
                if mask == 0 {
                    continue;
                }
                // An exception completes between boundaries, so a boundary of
                // any CPU is the time to look; the count makes it cheap.
                for (cpu, e) in self.poll_exceptions() {
                    let frame = self.hit_frame();
                    if exc_stop.is_none() && stops_on(e.kind) {
                        exc_stop = Some((frame, cpu, e.clone()));
                    }
                    excs.push((frame, cpu, e));
                }
                if let Some((_, cpu, e)) = &exc_stop {
                    // A halted CPU reaches no boundary again: stop at once.
                    if e.kind == ExceptionKind::Halt || (mask >> cpu) & 1 != 0 {
                        let cpu = *cpu;
                        let pc = self.s().pc(cpu).unwrap_or(0);
                        stopped = Some((cpu, pc, None));
                        stop = Stop::Exception;
                        break 'run;
                    }
                }
                if let Some(cpu) = pending.as_ref().map(|h| h.cpu_index) {
                    if (mask >> cpu) & 1 != 0 {
                        let pc = self.s().pc(cpu).unwrap_or(0);
                        stopped = Some((cpu, pc, pending.take()));
                        stop = Stop::WatchHit;
                        break 'run;
                    }
                    continue;
                }
                for &(cpu, addr) in &until.pcs {
                    if (mask >> cpu) & 1 != 0 && self.s().pc(cpu) == Some(addr) {
                        stopped = Some((cpu, addr, None));
                        stop = Stop::Breakpoint;
                        break 'run;
                    }
                }
            }
            frames += 1;
            self.after_frame();
            let frame = self.frame();
            // A CPU that halted mid-frame reached no boundary to be noticed
            // at; look once more at the frame's end.
            for (cpu, e) in self.poll_exceptions() {
                if exc_stop.is_none() && stops_on(e.kind) {
                    exc_stop = Some((frame, cpu, e.clone()));
                }
                excs.push((frame, cpu, e));
            }
            if let Some((_, cpu, e)) = &exc_stop
                && e.kind == ExceptionKind::Halt
            {
                let cpu = *cpu;
                let pc = self.s().pc(cpu).unwrap_or(0);
                stopped = Some((cpu, pc, None));
                stop = Stop::Exception;
                break;
            }
            self.sample_pcs(frame);
            if let Some(report) = self.observe_watchdog(frame) {
                fire_report = Some(report);
                if until.on_watchdog {
                    stop = Stop::Watchdog;
                    break;
                }
            }
        }

        let now = self.pos();
        let mut s: String = until.notes.iter().map(|n| format!("{n}\n")).collect();
        let _ = writeln!(
            s,
            "ran from frame {} cycle {} to frame {} cycle {}; stopped: {}",
            first.0,
            first.1,
            now.0,
            now.1,
            stop.label()
        );
        if let Some((cpu, pc, hit)) = stopped {
            self.stop_at = Some(StopAt { at: now, cpu, pc });
            let line = self
                .disasm_line(cpu, pc)
                .map_or_else(String::new, |l| format!("  {}", l.text));
            let _ = writeln!(
                s,
                "stopped {} cycles into frame {}: cpu{cpu} pc {}{line}",
                now.1,
                now.0 + 1,
                self.at(cpu, pc)
            );
            if let Some((_, header)) = self.source_header(cpu, pc) {
                let _ = writeln!(s, "at {header}");
            }
            if let Some(hit) = hit {
                let _ = writeln!(
                    s,
                    "after the access: {}",
                    self.hit_line(self.hit_frame(), &hit, None)
                );
            }
            if let Some((frame, cpu, e)) = &exc_stop {
                let _ = writeln!(s, "the exception: {}", self.exception_line(*frame, *cpu, e));
                if e.kind == ExceptionKind::Halt {
                    let _ = writeln!(
                        s,
                        "the CPU is halted and only a reset recovers it; cpu_state and \
                         read_memory show what it left"
                    );
                } else {
                    let _ = writeln!(
                        s,
                        "stopped on the handler's first instruction, with the frame on the \
                         stack; frame pc is where the program was"
                    );
                }
            }
            let _ = writeln!(
                s,
                "the machine is at the stop: every tool works from here; run_until and trace \
                 go on from it, run_frames finishes this frame first, run_to_frame goes back"
            );
        }
        self.render_hits(&mut s, &hits);
        self.render_exceptions(&mut s, &excs);
        if let Some(report) = fire_report {
            s.push_str(&report);
        }
        text(s.trim_end().to_string())
    }

    /// `exceptions`: the exceptions noticed since the build, most recent last,
    /// at most `count`. Interrupts are left out unless asked for, since a game
    /// takes one or more a frame.
    pub fn exceptions(&mut self, cpu: Option<usize>, interrupts: bool, count: usize) -> ToolResult {
        if let Some(cpu) = cpu {
            self.check_cpu(cpu)?;
        }
        self.poll_exceptions();
        let shown: Vec<&SeenException> = self
            .exceptions
            .iter()
            .filter(|x| cpu.is_none_or(|c| x.cpu == c))
            .filter(|x| interrupts || x.exception.kind != ExceptionKind::Interrupt)
            .collect();
        let totals: Vec<String> = self
            .exceptions_seen
            .iter()
            .enumerate()
            .filter(|&(i, _)| cpu.is_none_or(|c| c == i))
            .map(|(i, n)| format!("cpu{i} {n}"))
            .collect();
        let mut s = format!(
            "exceptions taken since the build: {} (all kinds, interrupts included)\n",
            totals.join(", ")
        );
        if shown.is_empty() {
            let _ = write!(
                s,
                "none to list{}",
                if interrupts {
                    ""
                } else {
                    " (interrupts are left out; set interrupts to include them)"
                }
            );
            return text(s);
        }
        let skip = shown.len().saturating_sub(count.max(1));
        if skip > 0 {
            let _ = writeln!(s, "({skip} older ones not shown)");
        }
        for x in &shown[skip..] {
            let _ = writeln!(s, "{}", self.exception_line(x.frame, x.cpu, &x.exception));
        }
        let _ = write!(
            s,
            "(the history keeps the last {EXCEPTION_HISTORY}; a gap in the # numbers is a burst \
             the CPU's own record could not hold between looks)"
        );
        text(s)
    }

    /// Feed the last PC sample to the hang detector, for CPUs that have
    /// started; on a hang, the report.
    fn observe_hang(&self, d: &mut HangDetector, frame: u64) -> Option<String> {
        let (_, pcs) = self.samples.back()?;
        for (i, &pc) in pcs.iter().enumerate() {
            if !self.cpus.get(i).is_some_and(|c| c.started) {
                continue;
            }
            if let Some(h) = d.observe(i, pc) {
                return Some(format!(
                    "hang: cpu{i} ({}) has ended {} frames in a row inside {}-{} (window {} \
                     bytes), at frame {frame}: an idle loop or a hung one; where, trace and \
                     disassemble show it\n",
                    self.cpu_name(i),
                    h.frames_stuck,
                    self.code_at(i, h.window_lo),
                    self.code_at(i, h.window_hi),
                    h.window_hi - h.window_lo
                ));
            }
        }
        None
    }

    /// Record every CPU's PC after `frame`, and notice CPUs that start.
    fn sample_pcs(&mut self, frame: u64) {
        let pcs: Vec<u32> = match self.s().machine_mut().debug_bus() {
            Some(bus) => bus.cpus().iter().map(|(_, c)| c.debug_pc()).collect(),
            None => return,
        };
        for (c, &pc) in self.cpus.iter_mut().zip(&pcs) {
            c.started |= pc != c.first_pc;
        }
        if self.samples.len() == PC_RING {
            self.samples.pop_front();
        }
        self.samples.push_back((frame, pcs));
    }

    /// Update the watchdog track after `frame`; on a fire, return the report.
    ///
    /// A kick shows as the countdown not growing by one. It cannot be read as
    /// "the count is zero": a kick zeroes the count during the frame, and the
    /// VBLANK at the frame's end counts one, so a kicked frame reads 1. Zero
    /// is only seen right after a reset.
    fn observe_watchdog(&mut self, frame: u64) -> Option<String> {
        let (count, fires) = self.watchdog_regs()?;
        let wd = self.watchdog.as_mut()?;
        if fires > wd.fires {
            let since = wd.restarted;
            wd.fires = fires;
            wd.prev_count = count;
            wd.restarted = (frame, "reset by the watchdog");
            return Some(self.fire_report(frame, fires, since));
        }
        if count != wd.prev_count + 1 {
            wd.restarted = (frame, "kick");
        }
        wd.prev_count = count;
        None
    }

    fn fire_report(&self, frame: u64, fires: u64, since: (u64, &'static str)) -> String {
        let mut s = format!(
            "watchdog fired in frame {frame} (fires since build: {fires}); the machine was reset\n"
        );
        let (from, why) = since;
        if why == "kick" {
            let _ = writeln!(s, "last kick: frame {from}");
        } else {
            let _ = writeln!(s, "no kick seen since the {why} at frame {from}");
        }
        let live: Vec<usize> = (0..self.cpus.len())
            .filter(|&i| self.cpus[i].started)
            .collect();
        let idle: Vec<String> = (0..self.cpus.len())
            .filter(|&i| !self.cpus[i].started)
            .map(|i| format!("{i} ({})", self.cpus[i].name))
            .collect();
        let _ = writeln!(
            s,
            "PC at the end of each frame, from the last kick to the fire:"
        );
        for (f, pcs) in self
            .samples
            .iter()
            .filter(|(f, _)| *f >= from && *f <= frame)
        {
            let cols: Vec<String> = live
                .iter()
                .filter_map(|&i| {
                    pcs.get(i)
                        .map(|&pc| format!("cpu{i} {}", self.code_at(i, pc)))
                })
                .collect();
            let note = if *f == frame {
                "  (after the reset)"
            } else {
                ""
            };
            let _ = writeln!(s, "  frame {f:>6}  {}{note}", cols.join("  "));
        }
        if !idle.is_empty() {
            let _ = writeln!(
                s,
                "left out, never started (held in reset?): {}",
                idle.join(", ")
            );
        }
        s
    }

    /// `cpu_state`.
    pub fn cpu_state(&mut self, cpu: usize) -> ToolResult {
        self.check_cpu(cpu)?;
        let pc = self.s().pc(cpu).unwrap_or(0);
        let mut s = format!(
            "cpu {cpu} {}  frame {}\npc {}",
            self.cpu_name(cpu),
            self.frame(),
            self.at(cpu, pc)
        );
        if let Some(line) = self.disasm_line(cpu, pc) {
            let _ = write!(s, "  {}", line.text);
        }
        s.push('\n');
        if let Some((_, header)) = self.source_header(cpu, pc) {
            let _ = writeln!(s, "at {header}");
        }
        if let Some(note) = self.mid_note() {
            let _ = writeln!(s, "{note}");
        }
        let regs: Vec<(String, u64, u8)> = match self.s().machine_mut().debug_bus() {
            Some(bus) => bus
                .cpus()
                .get(cpu)
                .map(|(_, c)| {
                    c.debug_registers()
                        .into_iter()
                        .map(|r| (r.name.to_string(), r.value, r.width))
                        .collect()
                })
                .unwrap_or_default(),
            None => Vec::new(),
        };
        for (name, value, width) in regs {
            let mut v = if width == 0 {
                value.to_string()
            } else {
                let digits = usize::from(width).div_ceil(4);
                format!("${value:0digits$X}")
            };
            // Name what address registers point at. Data registers are left
            // alone: a small count would be named after whatever sits near
            // $0. So is a zero address register, which is a null pointer far
            // more often than a pointer to the vector table at $0.
            if is_address_register(&name)
                && let Ok(addr) = u32::try_from(value)
                && addr != 0
                && let Some(l) = self.label(cpu, addr)
            {
                let _ = write!(v, " <{l}>");
            }
            let _ = writeln!(s, "{name:>4} {v}");
        }
        text(s.trim_end().to_string())
    }

    /// One disassembled instruction: its length and display text.
    fn disasm_line(&mut self, cpu: usize, addr: u32) -> Option<DisasmLine> {
        let insn = {
            let mut s = self.s();
            let bus = s.machine_mut().debug_bus()?;
            let cpus = bus.cpus();
            let (_, c) = cpus.get(cpu)?;
            let mut bytes = [0u8; 10];
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = bus.read(cpu, addr.wrapping_add(i as u32)).unwrap_or(0);
            }
            c.debug_disassemble(addr, &bytes)
        };
        let len = insn.byte_len.max(1);
        let raw: String = insn.bytes[..usize::from(len).min(10)]
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect();
        let mut text = if insn.operands.is_empty() {
            insn.mnemonic.to_string()
        } else {
            format!("{} {}", insn.mnemonic, insn.operands)
        };
        // Name the addresses an instruction refers to (a branch target, an
        // absolute or PC-relative operand) in a trailing comment, keeping
        // the hex.
        let mut addrs: Vec<u32> = insn.target_addr.into_iter().collect();
        for a in operand_addrs(&insn.operands) {
            if !addrs.contains(&a) {
                addrs.push(a);
            }
        }
        let labels: Vec<String> = addrs.iter().filter_map(|&a| self.label(cpu, a)).collect();
        if !labels.is_empty() {
            let _ = write!(text, "  ; {}", labels.join(", "));
        }
        Some(DisasmLine { len, raw, text })
    }

    /// `disassemble`.
    pub fn disassemble(&mut self, cpu: usize, addr: Option<u32>, count: usize) -> ToolResult {
        self.check_cpu(cpu)?;
        let pc = self.s().pc(cpu).unwrap_or(0);
        let mut at = addr.unwrap_or(pc);
        let shown = count.clamp(1, MAX_DISASM);
        let mut s = String::new();
        // Start mid-symbol with a header saying where; every symbol start
        // after that gets its own `name:` line, as an assembler listing has.
        if let Some(l) = self.label(cpu, at)
            && self
                .symbols
                .starting_at(cpu, self.cpu_name(cpu), at)
                .is_none()
        {
            let _ = writeln!(s, "{l}:");
        }
        let mut last_loc: Option<Loc> = None;
        for _ in 0..shown {
            let Some(line) = self.disasm_line(cpu, at) else {
                break;
            };
            if let Some(sym) = self.symbols.starting_at(cpu, self.cpu_name(cpu), at) {
                let _ = writeln!(s, "{}:", sym.name);
            }
            // A source line header where the line changes, as objdump -l
            // writes them.
            if let Some((loc, header)) = self.source_header(cpu, at)
                && last_loc.as_ref() != Some(&loc)
            {
                let _ = writeln!(s, "    {header}");
                last_loc = Some(loc);
            }
            let mark = if at == pc { ">" } else { " " };
            let _ = writeln!(s, "{mark} ${at:06X}  {:<20}  {}", line.raw, line.text);
            at = at.wrapping_add(u32::from(line.len));
        }
        if count > MAX_DISASM {
            let _ = writeln!(
                s,
                "(truncated: {count} lines asked, {MAX_DISASM} shown; continue from ${at:06X})"
            );
        }
        text(s.trim_end().to_string())
    }

    /// `read_memory`: a hexdump; unmapped and I/O bytes show as `--`.
    pub fn read_memory(&mut self, cpu: usize, addr: u32, len: usize) -> ToolResult {
        self.check_cpu(cpu)?;
        let shown = len.min(MAX_READ);
        let mut s = String::new();
        let mut row = addr;
        let end = u64::from(addr) + shown as u64;
        while u64::from(row) < end {
            let n = (end - u64::from(row)).min(16) as u32;
            let mut hex = String::new();
            let mut ascii = String::new();
            for i in 0..16 {
                if i < n {
                    match self.s().read(cpu, row.wrapping_add(i)) {
                        Some(b) => {
                            let _ = write!(hex, "{b:02X} ");
                            ascii.push(if b.is_ascii_graphic() || b == b' ' {
                                b as char
                            } else {
                                '.'
                            });
                        }
                        None => {
                            hex.push_str("-- ");
                            ascii.push(' ');
                        }
                    }
                } else {
                    hex.push_str("   ");
                }
                if i == 7 {
                    hex.push(' ');
                }
            }
            let _ = writeln!(s, "${row:06X}  {hex} |{ascii}|");
            row = row.wrapping_add(16);
            if row == 0 {
                break;
            }
        }
        if len > MAX_READ {
            let next = u64::from(addr) + MAX_READ as u64;
            let _ = writeln!(
                s,
                "(truncated: {len} bytes asked, {MAX_READ} shown, {} dropped; read again from ${next:06X})",
                len - MAX_READ
            );
        }
        text(s.trim_end().to_string())
    }

    /// `write_memory`: debugger pokes, logged for replay like an input, then
    /// a read back, since I/O and unmapped addresses ignore a poke.
    pub fn write_memory(&mut self, cpu: usize, addr: u32, bytes: &[u8]) -> ToolResult {
        self.check_cpu(cpu)?;
        if bytes.is_empty() {
            return Err("bytes is empty: give at least one byte to write".to_string());
        }
        if bytes.len() > MAX_READ {
            return Err(format!(
                "{} bytes is more than one write takes ({MAX_READ})",
                bytes.len()
            ));
        }

        let dropped = self.log_inputs(
            Logged::Poke {
                cpu,
                addr,
                bytes: bytes.to_vec(),
            },
            Vec::new(),
        )?;
        let frame = self.frame();
        for hit in self.take_hits()? {
            self.pending_hits.push((frame, hit));
        }
        let back: Vec<String> = (0..bytes.len())
            .map(|i| match self.s().read(cpu, addr.wrapping_add(i as u32)) {
                Some(b) => format!("{b:02X}"),
                None => "--".to_string(),
            })
            .collect();
        let differs = bytes
            .iter()
            .enumerate()
            .any(|(i, b)| self.s().read(cpu, addr.wrapping_add(i as u32)) != Some(*b));
        let mut s = format!(
            "wrote {} byte(s) at ${addr:06X} on cpu {cpu}\nread back: {}",
            bytes.len(),
            back.join(" ")
        );
        if differs {
            s.push_str("\n(some bytes did not take: I/O and unmapped addresses ignore a poke)");
        }
        s.push_str("\nlogged for replay: run_to_frame repeats this poke at this frame");
        note_dropped(&mut s, dropped);

        text(s)
    }

    /// `snapshot`: name a point on the timeline that `restore` comes back to
    /// exactly, machine state and clock together.
    ///
    /// Unlike `mark`, which records a place for a *replay* to reach again,
    /// this keeps the bytes, so coming back costs the same whether the point
    /// is at frame 10 or frame 10,000. That is what makes it usable at every
    /// call site of a routine; `mark` plus `reload {replay}` is a replay from
    /// power-on each time.
    pub fn snapshot(&mut self, label: &str) -> ToolResult {
        let label = label.trim();
        if label.is_empty() {
            return Err("label is empty: give the snapshot a name".to_string());
        }
        let snapshot = self.s().snapshot()?;

        let replaced = self.snapshots.iter().any(|(l, _)| l == label);
        if !replaced && self.snapshots.len() >= MAX_SNAPSHOTS {
            return Err(format!(
                "{MAX_SNAPSHOTS} snapshots are already held ({}); each is the machine's whole \
                 writable state, so drop one by reusing its label before taking another",
                self.labels().join(", ")
            ));
        }
        self.snapshots.retain(|(l, _)| l != label);
        let (frame, cycle) = (snapshot.frame(), snapshot.frame_tick());
        let size = snapshot.len();
        self.snapshots.push((label.to_string(), snapshot));

        let mut s = format!(
            "snapshot {label:?} at frame {frame} cycle {cycle} ({} KB); restore {{{label:?}}} \
             comes back here with the clock",
            size.div_ceil(1024)
        );
        if replaced {
            s.push_str("\nreplaced the snapshot that had this label");
        }
        let _ = write!(
            s,
            "\nheld: {} of {MAX_SNAPSHOTS} ({})",
            self.snapshots.len(),
            self.labels().join(", ")
        );
        text(s)
    }

    /// `restore`: come back to a snapshot, machine and clock together.
    ///
    /// This is the one thing the replay log cannot describe. A snapshot is
    /// opaque bytes, so no sequence of logged events reproduces it, and the
    /// timeline therefore stops being replayable until a rebuild starts a new
    /// one. `host_unreplayable` is the existing machinery for exactly that: it
    /// was built for a save state being loaded in the frontend.
    ///
    /// Logging the bytes as a replay event would make the history replayable
    /// again, and is deliberately not done: a history would become megabytes
    /// and specific to one build. Recorded here so it is not re-derived as a
    /// good idea.
    pub fn restore(&mut self, label: &str) -> ToolResult {
        let snapshot = self.snapshot_named(label)?.clone();
        let was = self.pos();
        self.s().mutate()?.restore(&snapshot)?;
        self.stop_at = None;
        // Put the cursor back where the machine now is: the first event not
        // yet delivered at the restored position. The same expression `mark`
        // uses, and for the same reason.
        //
        // Leaving it ahead is what this used to do, and it broke the log's
        // one invariant. `log_inputs` computes its truncation point from the
        // cursor, so the next input inserted itself there, behind entries with
        // later positions; `marker_at`, `history` and `deliver_due` all read
        // the log as sorted. The timeline being unreplayable after a restore
        // hid it in process but not beyond it, since `history {json: true}`
        // exports the damaged order for a later `replay` to take back.
        //
        // Rewound rather than truncated, which matters for a scheduled edge:
        // `input {frames: N}` logs the release at a future frame, so a restore
        // to before that release has to leave it due rather than drop it, or
        // running forward again leaves the button stuck down.
        self.cursor = self.log.partition_point(|(at, _)| *at <= self.pos());
        self.host_unreplayable("a snapshot was restored");

        text(format!(
            "restored {label:?}: frame {} cycle {} (was at frame {} cycle {})\n\
             run_to_frame and reload {{replay}} are refused until a rebuild, because no replay \
             reproduces a snapshot",
            snapshot.frame(),
            snapshot.frame_tick(),
            was.0,
            was.1
        ))
    }

    /// `set_register`: write one CPU register by name.
    ///
    /// The setup half of a planted call, and logged for replay like a poke,
    /// because it is the same kind of thing: a small deterministic event that
    /// replaying reproduces.
    pub fn set_register(&mut self, cpu: usize, name: &str, value: u64) -> ToolResult {
        self.check_cpu(cpu)?;
        let dropped = self.log_inputs(
            Logged::SetReg {
                cpu,
                name: name.to_string(),
                value,
            },
            Vec::new(),
        )?;

        let back = self
            .s()
            .regs(cpu)
            .into_iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(n, v)| format!("{n} = ${v:X}"))
            .unwrap_or_else(|| format!("{name} (not reported by this CPU)"));
        let mut s = format!(
            "set {name} on cpu {cpu}\nread back: {back}\nlogged for replay: run_to_frame repeats \
             this write at this frame"
        );
        note_dropped(&mut s, dropped);
        text(s)
    }

    /// `diff`: what has changed in the machine's saved state since a snapshot,
    /// by the field that holds it.
    ///
    /// Reports every saved field whose own bytes differ, with an address where
    /// the field is a placed memory region. There is no classification here:
    /// which fields are state and which only advance with cycles is a judgment
    /// about a particular board and a particular question, so the report says
    /// what moved and leaves the reading to the caller. Expect the board's
    /// clocks and its sound subtree in any diff spanning real execution.
    pub fn diff(&mut self, label: &str) -> ToolResult {
        let before = self.snapshot_named(label)?.clone();
        let now = self.s().snapshot()?;
        let map: ChunkMap = self.s().mutate()?.chunk_map(&before)?;
        let diffs = map.diff(&before, &now)?;
        let regions = self.s().writable_regions(0);

        if diffs.is_empty() {
            return text(format!(
                "nothing in the machine's saved state differs from {label:?}\n(a comparison \
                 cannot see a write that stored the value already there, so this is not proof \
                 that nothing ran)"
            ));
        }

        let mut s = format!("{} saved field(s) differ from {label:?}", diffs.len());
        let mut shown = 0usize;
        for d in &diffs {
            let region = regions.iter().find(|r| r.name == d.name);
            let _ = write!(s, "\n{} ({} byte(s))", d.path, d.bytes());
            for run in d.runs.iter().take(MAX_DIFF_RUNS) {
                match region.and_then(|r| r.address_of(run.at as u32)) {
                    Some(addr) => {
                        let _ = write!(s, "\n  ${addr:06X}  {} byte(s)", run.len);
                    }
                    None => {
                        let _ = write!(s, "\n  +{:#X}  {} byte(s)", run.at, run.len);
                    }
                }
                shown += 1;
            }
            if d.runs.len() > MAX_DIFF_RUNS {
                let _ = write!(s, "\n  ({} more run(s))", d.runs.len() - MAX_DIFF_RUNS);
            }
            if shown >= MAX_DIFF_RUNS * 4 {
                break;
            }
        }
        text(s)
    }

    /// The snapshot stored under `label`, or an error naming the ones there
    /// are.
    fn snapshot_named(&self, label: &str) -> Result<&Snapshot, String> {
        let label = label.trim();
        self.snapshots
            .iter()
            .find(|(l, _)| l == label)
            .map(|(_, s)| s)
            .ok_or_else(|| match self.snapshots.is_empty() {
                true => format!("no snapshot {label:?}: none is held (snapshot takes one)"),
                false => format!(
                    "no snapshot {label:?}; the snapshots are {}",
                    self.labels().join(", ")
                ),
            })
    }

    fn labels(&self) -> Vec<&str> {
        self.snapshots.iter().map(|(l, _)| l.as_str()).collect()
    }

    /// `watch`: arm a watch over `len` bytes from `addr`.
    ///
    /// With `all_cpus`, the same bytes are watched in *every* CPU's address
    /// space and `cpu` only says whose ELF names the address. Watchpoints are
    /// scoped per CPU, and on a multi-CPU board a video, scroll or sound
    /// register is often written by a sub-CPU rather than the main one, so a
    /// watch on cpu 0 alone can catch nothing at all and report it as silence.
    /// Each hit names the CPU that made it, so the two are still told apart in
    /// the report.
    pub fn watch(
        &mut self,
        cpu: usize,
        all_cpus: bool,
        addr: u32,
        len: u32,
        kind: WatchKind,
        cond: WatchpointCondition,
    ) -> ToolResult {
        self.check_cpu(cpu)?;
        if len == 0 || len > MAX_WATCH_LEN {
            return Err(format!("len {len} is outside 1 to {MAX_WATCH_LEN}"));
        }
        let w = Watch {
            id: self.next_watch,
            cpu,
            all_cpus,
            addr,
            len,
            kind,
            cond,
        };
        self.next_watch += 1;
        {
            let mut s = self.s();
            let mut m = s.mutate()?;
            for &k in kind.kinds() {
                match all_cpus {
                    true => {
                        m.watch(addr, len, k, cond)?;
                    }
                    false => m.watch_cpu(cpu, addr, len, k, cond)?,
                }
            }
        }
        let line = self.describe_watch(&w);
        self.watches.push(w);
        text(format!("armed {line}\n{}", self.watch_list()))
    }

    /// `unwatch`: remove one watch by id, or all of them.
    pub fn unwatch(&mut self, id: Option<u32>) -> ToolResult {
        match id {
            Some(id) => {
                let before = self.watches.len();
                self.watches.retain(|w| w.id != id);
                if self.watches.len() == before {
                    return Err(format!("no watch #{id}; {}", self.watch_list()));
                }
            }
            None => self.watches.clear(),
        }
        self.arm_watches()?;
        text(self.watch_list())
    }

    fn watch_list(&self) -> String {
        if self.watches.is_empty() {
            return "active watches: none".to_string();
        }
        let lines: Vec<String> = self
            .watches
            .iter()
            .map(|w| format!("  {}", self.describe_watch(w)))
            .collect();
        format!("active watches:\n{}", lines.join("\n"))
    }

    fn describe_watch(&self, w: &Watch) -> String {
        w.describe(self.label(w.cpu, w.addr))
    }

    /// Log `first` now, at the current frame and cycle, and deliver it at
    /// once; `later` events go at the start of their frames. Logged events
    /// after now are dropped first, so a new branch of the timeline does not
    /// inherit the old one's future. Returns how many were dropped.
    fn log_inputs(&mut self, first: Logged, later: Vec<(u64, Logged)>) -> Result<usize, String> {
        let now = self.pos();
        // Delivering first is also the validation: an unknown control is an
        // error and nothing is logged.
        self.apply(&first)?;
        let cut = self.cursor
            + self.log[self.cursor..]
                .iter()
                .position(|(at, _)| *at > now)
                .unwrap_or(self.log.len() - self.cursor);
        let dropped = self.log.len() - cut;
        self.log.truncate(cut);
        self.log.insert(self.cursor, (now, first));
        self.cursor += 1;
        self.log
            .extend(later.into_iter().map(|(frame, rec)| ((frame, 0), rec)));
        Ok(dropped)
    }

    /// `input`: press or release a control now, optionally logging the
    /// opposite edge `frames` later.
    pub fn input(&mut self, name: &str, pressed: bool, frames: Option<u64>) -> ToolResult {
        let frame = self.frame();
        let first = Logged::Button {
            name: name.to_string(),
            pressed,
        };
        let later: Vec<(u64, Logged)> = match frames {
            Some(h) if h > 0 => vec![(
                frame + h,
                Logged::Button {
                    name: name.to_string(),
                    pressed: !pressed,
                },
            )],
            _ => Vec::new(),
        };
        let mut s = format!("frame {frame}: {first}");
        for (at, rec) in &later {
            let _ = write!(s, "\nlogged for frame {at}: {rec}");
        }
        let dropped = self.log_inputs(first, later)?;
        note_dropped(&mut s, dropped);

        text(s)
    }

    /// `trackball`: one relative delta per frame for `frames` frames, the
    /// first now. Trackball machines drain a bounded amount of motion per
    /// frame, so sustained motion is many small deltas, not one large one.
    pub fn trackball(&mut self, axis: &str, delta: f32, frames: u64) -> ToolResult {
        let frame = self.frame();
        let frames = frames.max(1);
        let rec = |d: f32| Logged::Relative {
            name: axis.to_string(),
            delta: d,
        };
        let later: Vec<(u64, Logged)> = (1..frames).map(|k| (frame + k, rec(delta))).collect();
        let mut s = format!("frame {frame}: {}", rec(delta));
        if frames > 1 {
            let _ = write!(
                s,
                "\nlogged the same delta for frames {} to {}",
                frame + 1,
                frame + frames - 1
            );
        }
        let dropped = self.log_inputs(rec(delta), later)?;
        note_dropped(&mut s, dropped);

        text(s)
    }

    /// `screenshot`: the current frame as PNG image content.
    pub fn screenshot(&mut self) -> ToolResult {
        let png = self.s().mutate()?.screenshot_png()?;
        let (w, h) = self.s().display_size();
        let mut s = format!("frame {} ({w}x{h} native)", self.frame());
        if let Some(note) = self.mid_note() {
            // A board that draws row by row as the beam reaches it gives a
            // picture that is this frame above the beam and the last below.
            let _ = write!(
                s,
                "\n{note}\nmid-frame: on a board that draws row by row (System 1 does), rows \
                 the beam has passed are from this frame and the rest from the previous one"
            );
        }
        Ok(vec![Out::Png(png), Out::Text(s)])
    }

    /// `video`: what the board is drawing, as data. With no `layers`, the
    /// board's tables (registers, sprite list, palette banks) as text; with
    /// `layers`, a render of the frame on screen with only those layers, as
    /// a PNG. `palette` lists entries `(first, count)` too.
    pub fn video(
        &mut self,
        layers: Option<&[String]>,
        palette: Option<(usize, usize)>,
    ) -> ToolResult {
        let machine = self.boot.machine().to_string();
        let mid = self.mid_note();
        let frame = self.frame();
        // One borrow for the whole call: the board's description lives in it.
        let sess = self.s();
        let Some(video) = sess.machine().debug_video() else {
            return Err(format!(
                "{machine} does not describe its video to debuggers; screenshot shows the picture"
            ));
        };
        let known = video.video_layers();
        let mut out = Vec::new();
        let mut s = format!("video state at frame {frame}\n");
        if let Some(note) = &mid {
            let _ = writeln!(s, "{note}");
        }

        if let Some(layers) = layers {
            let names: Vec<&str> = layers.iter().map(String::as_str).collect();
            let (w, h) = sess.display_size();
            let mut buf = vec![0u8; w as usize * h as usize * 3];
            video.render_layers(&names, &mut buf)?;
            let png = sess.encode_png(&buf)?;
            let _ = writeln!(
                s,
                "layers {} of {} (black where none of them draws), each row with the \
                 registers it was drawn with, over video RAM as it stands now: what the game \
                 rewrote in RAM since the rows were drawn can differ from the screenshot",
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(", ")
                },
                known.join(", ")
            );
            out.push(Out::Png(png));
        } else {
            for t in video.video_tables() {
                s.push('\n');
                s.push_str(&format_table(&t));
            }
            let _ = writeln!(
                s,
                "\nlayers for video {{layers: [...]}}: {}",
                known.join(", ")
            );
        }

        if let Some((first, count)) = palette {
            let entries = video.palette();
            let end = first
                .saturating_add(count.min(MAX_PALETTE))
                .min(entries.len());
            if first >= entries.len() {
                return Err(format!(
                    "palette_from {first} is past the last entry ({})",
                    entries.len() - 1
                ));
            }
            let _ = writeln!(s, "\npalette ${first:03X}-${:03X}: raw word, RGB", end - 1);
            for (i, e) in entries[first..end].iter().enumerate() {
                let (r, g, b) = e.rgb;
                let _ = writeln!(
                    s,
                    "  ${:03X}  ${:04X}  #{r:02X}{g:02X}{b:02X}",
                    first + i,
                    e.raw
                );
            }
            if count > MAX_PALETTE {
                let _ = writeln!(
                    s,
                    "(truncated: {count} asked, {MAX_PALETTE} shown; continue from ${end:03X})"
                );
            }
        }
        out.push(Out::Text(s.trim_end().to_string()));
        Ok(out)
    }

    /// `trace`: step `cpu` through up to `count` instructions from where the
    /// machine is, after `skip` more run unreported, listing each with its
    /// frame, cycle and PC, and watch hits between them.
    ///
    /// The trace advances the machine, like a debugger's step: it ends where
    /// its last instruction began. It used to save, trace and load back, but
    /// a load restarts the 68000's instruction in progress, so the session
    /// came back a few clocks off the timeline it left. `run_to_frame` is the
    /// way back.
    pub fn trace(&mut self, cpu: usize, count: usize, skip: u64) -> ToolResult {
        self.check_cpu(cpu)?;
        let cpf = self.s().machine().cycles_per_frame();
        if cpf == 0 {
            return Err(format!(
                "{} reports 0 cycles per frame, so it cannot be stepped by cycle",
                self.boot.machine()
            ));
        }
        let start = self.pos();
        let hf = self.hit_frame();
        for hit in self.take_hits()? {
            self.pending_hits.push((hf, hit));
        }
        let want = count.clamp(1, MAX_TRACE);
        let mut s = String::new();
        let mut seen = 0u64;
        let mut shown = 0usize;
        let mut fires = String::new();

        // A boundary is only confirmed on the next cycle: a CPU at a boundary
        // samples its interrupt lines first and may vector instead of running
        // the instruction at its PC. At a run_until stop the CPU already sits
        // on the boundary the stop named, which the loop would never see
        // arrive, so that instruction is the first candidate.
        let mut provisional: Option<(At, u32, Option<String>)> = self
            .stop_at
            .filter(|st| st.at == start && st.cpu == cpu)
            .map(|st| {
                let line = (skip == 0).then(|| {
                    self.disasm_line(cpu, st.pc)
                        .map_or_else(|| "?".to_string(), |l| l.text)
                });
                (start, st.pc, line)
            });
        self.stop_at = None;

        let budget = TRACE_FRAME_BUDGET * cpf;
        let mut ticks = 0u64;
        // The source line last headed, so a header appears where it changes.
        let mut last_loc: Option<Loc> = None;
        while ticks < budget && shown < want {
            let mask = self.step()?;
            ticks += 1;

            if let Some((at, pc, line)) = provisional.take()
                && !self.servicing_interrupt(cpu)
            {
                if let Some(line) = line {
                    if let Some((loc, header)) = self.source_header(cpu, pc)
                        && last_loc.as_ref() != Some(&loc)
                    {
                        let _ = writeln!(s, "    {header}");
                        last_loc = Some(loc);
                    }
                    let pc = self.at(cpu, pc);
                    let _ = writeln!(s, "{}", trace_line(at, &pc, &line));
                    shown += 1;
                }
                seen += 1;
            }

            for hit in self.take_hits()? {
                if seen >= skip {
                    let tick = self.s().frame_tick();
                    let _ = writeln!(
                        s,
                        "  ! {}",
                        self.hit_line(self.hit_frame(), &hit, Some(tick))
                    );
                }
            }
            if mask != 0 {
                for (exc_cpu, e) in self.poll_exceptions() {
                    if seen >= skip {
                        let line = self.exception_line(self.hit_frame(), exc_cpu, &e);
                        let _ = writeln!(s, "  ! exception: {line}");
                    }
                }
            }
            if self.s().frame_tick() == 0 {
                let frame = self.frame();
                self.sample_pcs(frame);
                if let Some(report) = self.observe_watchdog(frame) {
                    let _ = writeln!(s, "  ! watchdog fired at the end of frame {frame}");
                    fires.push_str(&report);
                }
            }

            if shown < want && (mask >> cpu) & 1 != 0 {
                let pc = self.s().pc(cpu).unwrap_or(0);
                // Disassemble only once the skip is used up: a long skip
                // would otherwise format thousands of discarded lines.
                let line = (seen >= skip).then(|| {
                    self.disasm_line(cpu, pc)
                        .map_or_else(|| "?".to_string(), |l| l.text)
                });
                provisional = Some((self.pos(), pc, line));
            }
        }

        let now = self.pos();
        let mut out = format!(
            "trace cpu {cpu} ({}) from frame {} cycle {}: {shown} instruction(s) after \
             skipping {}\ncolumns: frame being run, cycle within it, PC, instruction\n",
            self.cpu_name(cpu),
            start.0 + 1,
            start.1,
            seen.min(skip),
        );
        out.push_str(&s);
        if shown < want {
            let _ = writeln!(
                out,
                "(gave up after {budget} cycles, the length of {TRACE_FRAME_BUDGET} frames, \
                 having found {shown} of {want} instructions: is the CPU halted or held in \
                 reset?)"
            );
        } else if count > MAX_TRACE {
            let _ = writeln!(
                out,
                "(truncated: {count} instructions asked, {MAX_TRACE} shown; trace again to go on)"
            );
        }
        out.push_str(&fires);
        let _ = write!(
            out,
            "(the machine is now {} cycles into frame {}: trace advances it like a step; \
             run_to_frame goes back)",
            now.1,
            now.0 + 1
        );
        text(out)
    }

    fn servicing_interrupt(&mut self, cpu: usize) -> bool {
        self.s()
            .machine_mut()
            .debug_bus()
            .and_then(|b| {
                b.cpus()
                    .get(cpu)
                    .map(|(_, c)| c.debug_servicing_interrupt())
            })
            .unwrap_or(false)
    }
}

struct DisasmLine {
    len: u8,
    raw: String,
    text: String,
}

/// Symbol tools and the formatting that names addresses.
impl Engine {
    /// `symbols`: the loaded symbols whose name contains `filter`.
    pub fn symbols(&self, filter: &str) -> ToolResult {
        if self.symbols.is_empty() {
            return Err("no ELF files are loaded: open with elf [...] to read symbols".to_string());
        }
        let (mut s, matched) = self.symbols.listing(filter, MAX_SYMBOLS);
        if matched == 0 {
            return text(format!("no symbol name contains {filter:?}"));
        }
        let header = format!(
            "{matched} symbol(s){}\ncolumns: address, size, kind, name (scope, file)\n",
            if filter.is_empty() {
                String::new()
            } else {
                format!(" matching {filter:?}")
            }
        );
        if matched > MAX_SYMBOLS {
            let _ = writeln!(
                s,
                "(truncated: {matched} matched, {MAX_SYMBOLS} shown; narrow the filter)"
            );
        }
        text(format!("{header}{}", s.trim_end()))
    }

    /// `where`: a backtrace of `cpu` from where it stands, unwound with the
    /// ELF files' call frame information, and the source around the top
    /// frame, `context` lines either side.
    ///
    /// Frame 0 is the PC. Every frame above it is a return address; its
    /// function and line are looked up one byte back, inside the call
    /// instruction, so a call that ends a function is not blamed on the next
    /// one. The walk ends at code with no call frame information (startup
    /// assembly, an interrupt handler written in assembly), at a zero return
    /// address, or where the stack stops moving up.
    pub fn backtrace(&mut self, cpu: usize, context: u32) -> ToolResult {
        self.check_cpu(cpu)?;
        let name = self.cpu_name(cpu).to_string();
        let pc = self.s().pc(cpu).unwrap_or(0);
        let mut regs = Regs::new();
        if let Some(bus) = self.s().machine_mut().debug_bus()
            && let Some((_, c)) = bus.cpus().get(cpu)
        {
            for r in c.debug_registers() {
                if let (Some(n), Ok(v)) = (lines::m68k_dwarf_reg(r.name), u32::try_from(r.value)) {
                    regs.insert(n, v);
                }
            }
        }
        regs.insert(lines::M68K_PC, pc);

        let mut s = format!(
            "backtrace of cpu {cpu} ({name}) at frame {}\n",
            self.frame()
        );
        if let Some(note) = self.mid_note() {
            let _ = writeln!(s, "{note}");
        }
        // (address shown, address looked up)
        let mut frames: Vec<(u32, u32)> = vec![(pc, pc)];
        let mut cur = regs;
        let ending = loop {
            if frames.len() >= MAX_FRAMES {
                break format!("(stopped at {MAX_FRAMES} frames)");
            }
            let lookup = frames[frames.len() - 1].1;
            let symbols = &self.symbols;
            let mut session = self.s();
            let read = |a: u32| -> Option<u32> {
                (0..4).try_fold(0u32, |v, i| {
                    Some(v << 8 | u32::from(session.read(cpu, a.wrapping_add(i))?))
                })
            };
            match symbols.unwind(cpu, &name, lookup, &cur, read) {
                Ok((caller, ra_reg)) => {
                    let ra = caller[&ra_reg];
                    let up = caller.get(&lines::M68K_SP).copied();
                    if ra == 0 {
                        break "(the return address is 0: this is the outermost frame)".to_string();
                    }
                    if up <= cur.get(&lines::M68K_SP).copied() {
                        break format!(
                            "(the stack did not move up unwinding #{}: the frame chain looks \
                             corrupt, so the walk stops)",
                            frames.len() - 1
                        );
                    }
                    frames.push((ra, ra.wrapping_sub(1)));
                    cur = caller;
                }
                Err(why) => {
                    break format!("(the backtrace ends at #{}: {why})", frames.len() - 1);
                }
            }
        };
        for (i, &(shown, lookup)) in frames.iter().enumerate() {
            let func = self
                .symbols
                .function_at(cpu, &name, lookup)
                .unwrap_or("??")
                .to_string();
            let line = self
                .source_header(cpu, lookup)
                .map_or_else(|| "(no line info)".to_string(), |(_, h)| h);
            let _ = writeln!(s, "#{i:<2} ${shown:06X} in {func}  {line}");
        }
        let _ = writeln!(s, "{ending}");
        if frames.len() > 1 {
            let _ = writeln!(
                s,
                "(above #0 the addresses are return addresses, and the lines are the calls)"
            );
        }
        if !self.symbols.lines().has_lines() {
            let _ = writeln!(
                s,
                "no DWARF is loaded: build with -g and give the ELF file to open for lines and \
                 a full backtrace"
            );
        }
        if let Some(loc) = self.symbols.line_at(cpu, &name, pc) {
            let lines = self.symbols.lines();
            let file = lines.file(loc.file);
            let from = loc.line.saturating_sub(context).max(1);
            let mut listed = String::new();
            for n in from..=loc.line.saturating_add(context) {
                let Some(text) = lines.source_line(loc.file, n) else {
                    break;
                };
                let mark = if n == loc.line { ">" } else { " " };
                let _ = writeln!(listed, "{mark}{n:>5} | {text}");
            }
            if listed.is_empty() {
                let _ = writeln!(
                    s,
                    "source {} is not readable at {}",
                    file.display,
                    file.path.display()
                );
            } else {
                let _ = write!(s, "{}:\n{listed}", file.display);
            }
        }
        text(s.trim_end().to_string())
    }

    /// `read_var`: a variable's bytes, `size` of them from its symbol. One,
    /// two and four byte variables are also shown as a number in the ELF
    /// file's byte order, and a four-byte value that lands on a symbol is
    /// named, since it is usually a pointer.
    pub fn read_var(&mut self, cpu: usize, name: &str) -> ToolResult {
        self.check_cpu(cpu)?;
        let sym = self.symbols.find(cpu, self.cpu_name(cpu), name)?.clone();
        if sym.size == 0 {
            return Err(format!(
                "{name} has no size (it is an assembly label or a linker symbol), so \
                 read_var cannot tell how much to read; use read_memory {{addr: \"{name}\", \
                 len: ...}}"
            ));
        }
        let scope = match (&sym.source, sym.global) {
            (_, true) => "global".to_string(),
            (Some(src), false) => format!("local to {src}"),
            (None, false) => "local".to_string(),
        };
        let kind = match sym.kind {
            Kind::Func => "function",
            Kind::Object => "variable",
            Kind::Label => "label",
            Kind::Absolute => "constant",
        };
        let mut s = format!(
            "{name} at ${:06X}: {kind}, {} byte(s), {scope}\n",
            sym.addr, sym.size
        );
        let bytes: Option<Vec<u8>> = (0..sym.size.min(4))
            .map(|i| self.s().read(cpu, sym.addr.wrapping_add(i)))
            .collect();
        match (sym.size, bytes) {
            (1 | 2 | 4, Some(bytes)) => {
                let le = self.symbols.little_endian(sym.file);
                let value = if le {
                    bytes.iter().rev().fold(0u64, |v, &b| v << 8 | u64::from(b))
                } else {
                    bytes.iter().fold(0u64, |v, &b| v << 8 | u64::from(b))
                };
                let bits = sym.size * 8;
                let signed = if value >> (bits - 1) & 1 == 1 {
                    value as i64 - (1i64 << bits)
                } else {
                    value as i64
                };
                let digits = sym.size as usize * 2;
                let _ = write!(
                    s,
                    "= ${value:0digits$X} (unsigned {value}, signed {signed}; {}-endian)",
                    if le { "little" } else { "big" }
                );
                if sym.size == 4
                    && let Some(l) = self.label(cpu, value as u32)
                {
                    let _ = write!(s, "\nas a pointer: <{l}>");
                }
                text(s)
            }
            _ => {
                let outs = self.read_memory(cpu, sym.addr, sym.size as usize)?;
                for o in outs {
                    if let Out::Text(t) = o {
                        s.push_str(&t);
                    }
                }
                text(s)
            }
        }
    }

    fn hit_line(&self, frame: u64, hit: &WatchpointHit, cycle: Option<u64>) -> String {
        let kind = match hit.kind {
            WatchpointKind::Read => "R",
            WatchpointKind::Write => "W",
        };
        let digits = usize::from(hit.width.max(1)) * 2;
        let mask = if hit.width >= 4 {
            u32::MAX
        } else {
            (1u32 << (u32::from(hit.width.max(1)) * 8)) - 1
        };
        let mut s = format!(
            "frame {frame:>6}  cpu{} {kind} {} = ${:0digits$X}",
            hit.cpu_index,
            self.at(hit.cpu_index, hit.addr),
            hit.value & mask
        );
        if let Some(c) = cycle {
            let _ = write!(s, "  cycle +{c}");
        }
        if let Some(pc) = hit.pc {
            let _ = write!(s, "  pc {}", self.code_at(hit.cpu_index, pc));
        }
        if let Some(r) = hit.region {
            let _ = write!(s, "  [{r}]");
        }
        if hit.dropped_after > 0 {
            let _ = write!(
                s,
                "  ({} more dropped: the machine's hit queue filled within one frame)",
                hit.dropped_after
            );
        }
        s
    }

    fn render_hits(&self, s: &mut String, hits: &[(u64, WatchpointHit)]) {
        if hits.is_empty() {
            return;
        }
        let _ = writeln!(s, "watchpoint hits: {}", hits.len());
        for (frame, hit) in hits.iter().take(MAX_HITS) {
            let _ = writeln!(s, "  {}", self.hit_line(*frame, hit, None));
        }
        if hits.len() > MAX_HITS {
            let _ = writeln!(
                s,
                "  (truncated: {} hits, {MAX_HITS} shown, {} dropped; narrow the watch with len or a condition, or run fewer frames)",
                hits.len(),
                hits.len() - MAX_HITS
            );
        }
    }
}

/// The absolute addresses in an operand string, in the forms the 68000
/// disassembler writes them: `$00400010.L`, `$8000.W` (sign-extended, as
/// the CPU extends it) and `$0100FC(PC)` (a PC-relative operand, already
/// resolved). The disassembler only reports a target for branches and
/// jumps, so without this a `MOVE.W D0,$00400010.L` would go unnamed.
/// Immediates (`#$1A`) and displacements (`$10(A0)`) match none of the
/// forms.
fn operand_addrs(operands: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let b = operands.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'$' || (i > 0 && b[i - 1] == b'#') {
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut end = start;
        while end < b.len() && b[end].is_ascii_hexdigit() {
            end += 1;
        }
        let rest = &operands[end..];
        if let Ok(v) = u32::from_str_radix(&operands[start..end], 16) {
            if rest.starts_with(".L") || rest.starts_with("(PC)") {
                out.push(v);
            } else if rest.starts_with(".W") {
                out.push(v as u16 as i16 as i32 as u32);
            }
        }
        i = end.max(i + 1);
    }
    out
}

/// Registers whose value is an address, by the names CPUs report them
/// under: the 68000's A0 to A7 and stack pointers, and any CPU's SP.
fn is_address_register(name: &str) -> bool {
    let b = name.as_bytes();
    matches!(name, "SP" | "USP" | "SSP" | "ISP" | "MSP")
        || (b.len() == 2 && b[0] == b'A' && (b'0'..=b'7').contains(&b[1]))
}

/// `pc` is the address as [`Engine::at`] writes it, label included.
fn trace_line(at: At, pc: &str, insn: &str) -> String {
    format!("frame {:>6} +{:>7}  {pc}  {insn}", at.0 + 1, at.1)
}

/// A board's video table as aligned text: title, header, rows, notes.
fn format_table(t: &VideoTable) -> String {
    let mut widths: Vec<usize> = t.columns.iter().map(|c| c.len()).collect();
    for row in &t.rows {
        for (i, cell) in row.iter().enumerate() {
            if let Some(w) = widths.get_mut(i) {
                *w = (*w).max(cell.len());
            }
        }
    }
    let line = |cells: &[String]| -> String {
        let parts: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{c:<w$}", w = widths.get(i).copied().unwrap_or(0)))
            .collect();
        format!("  {}\n", parts.join("  ").trim_end())
    };
    let mut s = format!("{}:\n", t.title);
    s.push_str(&line(&t.columns));
    for row in &t.rows {
        s.push_str(&line(row));
    }
    if t.rows.is_empty() {
        s.push_str("  (none)\n");
    }
    for n in &t.notes {
        let _ = writeln!(s, "  ({n})");
    }
    s
}

fn note_dropped(s: &mut String, dropped: usize) {
    if dropped > 0 {
        let _ = write!(
            s,
            "\ndropped {dropped} logged event(s) after this frame: the timeline branches here"
        );
    }
}

/// Build a watch condition from the tool's optional fields.
pub fn condition(
    equals: Option<&Num>,
    mask: Option<&Num>,
    changed: bool,
) -> Result<WatchpointCondition, String> {
    let equals = equals.map(|n| n.value("equals")).transpose()?;
    let mask = mask.map(|n| n.value("mask")).transpose()?;
    let to32 = |v: u64, what: &str| {
        u32::try_from(v).map_err(|_| format!("{what} {v:#X} does not fit in 32 bits"))
    };
    match (equals, mask, changed) {
        (None, None, false) => Ok(WatchpointCondition::Always),
        (None, None, true) => Ok(WatchpointCondition::Changed),
        (Some(v), None, false) => Ok(WatchpointCondition::Equals(to32(v, "equals")?)),
        (Some(v), Some(m), false) => Ok(WatchpointCondition::Bits {
            mask: to32(m, "mask")?,
            expected: to32(v, "equals")?,
        }),
        (None, Some(_), _) => {
            Err("mask needs equals: the hit fires when value & mask == equals".to_string())
        }
        (_, _, true) => Err("changed cannot be combined with equals or mask".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;

    fn touch(path: &std::path::Path, at: SystemTime) {
        std::fs::write(path, b"x").unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    /// An ELF newer than the zip means the zip was packed before the last
    /// compile: the machine would boot old code without a word.
    #[test]
    fn an_elf_newer_than_the_zip_is_flagged_as_stale() {
        let dir = std::env::temp_dir().join(format!("phosphor-mcp-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let zip = dir.join("game.zip");
        let elf = dir.join("game.elf");
        let now = SystemTime::now();
        let boot = Boot::Rom {
            machine: "skyhook".to_string(),
            rom_path: zip.display().to_string(),
            lenient: false,
        };

        touch(&zip, now - Duration::from_secs(60));
        touch(&elf, now);
        let w = boot.staleness(std::slice::from_ref(&elf)).expect("flagged");
        assert!(w.contains("game.elf"), "{w}");

        touch(&zip, now + Duration::from_secs(1));
        assert_eq!(boot.staleness(std::slice::from_ref(&elf)), None);

        let as_dir = Boot::Rom {
            machine: "skyhook".to_string(),
            rom_path: dir.display().to_string(),
            lenient: false,
        };
        assert_eq!(
            as_dir.staleness(std::slice::from_ref(&elf)),
            None,
            "a directory's time says nothing about its files"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lenient boot has to announce itself, because `status` is the only
    /// place that reports what is actually running. Without this line, every
    /// later surprise on a modified dump reads as an emulator bug rather than
    /// as the dump being modified, and the session that most needs the warning
    /// is exactly the one that asked for `no_verify`.
    #[test]
    fn a_boot_that_skipped_the_crc_check_says_so_in_status() {
        let strict = Boot::Rom {
            machine: "skyhook".to_string(),
            rom_path: "/nonexistent/game.zip".to_string(),
            lenient: false,
        };
        let lenient = Boot::Rom {
            machine: "skyhook".to_string(),
            rom_path: "/nonexistent/game.zip".to_string(),
            lenient: true,
        };

        assert!(
            !strict.describe().contains("CRC32"),
            "a verified boot says nothing about CRCs: {}",
            strict.describe()
        );
        assert!(
            lenient.describe().contains("CRC32 not verified"),
            "a lenient boot must say so: {}",
            lenient.describe()
        );
    }

    #[test]
    fn operand_addresses_are_the_absolute_forms_only() {
        assert_eq!(operand_addrs("D0,$00400010.L"), vec![0x400010]);
        assert_eq!(operand_addrs("$8000.W,D1"), vec![0xFFFF_8000]);
        assert_eq!(operand_addrs("$0100FC(PC),A0"), vec![0x100FC]);
        assert_eq!(
            operand_addrs("$00400010.L,$00400012.L"),
            vec![0x400010, 0x400012]
        );
        assert!(operand_addrs("#$0001,$10(A0)").is_empty());
        assert!(operand_addrs("#$00400010,D0").is_empty());
        assert!(operand_addrs("$4(A0,D0.W),D1").is_empty());
    }

    #[test]
    fn ages_read_naturally() {
        assert_eq!(ago(Duration::from_secs(5)), "5s");
        assert_eq!(ago(Duration::from_secs(125)), "2m");
        assert_eq!(ago(Duration::from_secs(3_700)), "1h 1m");
        assert_eq!(ago(Duration::from_secs(200_000)), "2d");
    }
}
