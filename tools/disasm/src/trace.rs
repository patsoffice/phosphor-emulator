//! Headless CPU/bus trace — the `disasm trace` subcommand.
//!
//! Boots a registered machine (via [`Harness`]), runs it for a frame window,
//! and observes the state streams the interactive debugger produces but that
//! were previously reachable only from the SDL frontend. Two loops, chosen by
//! the requested observers:
//!
//! **Frame loop** (`--events`/`--hang` only): runs whole frames and drains,
//! per frame, the board's [`DebugTrace`](phosphor_core::core::debug_trace::DebugTrace) event ring (`--events <kinds|all>`:
//! device writes, bank switches, interrupt edges, watchdog kicks, …). Records
//! are emitted cycle-sorted. Bounded memory.
//!
//! **Cycle loop** (`--watch`, `--cpu` instruction trace or `--break-pc`):
//! drives `debug_tick()` per cycle, disassembles at each traced CPU's
//! instruction boundaries (optional `:regs` register columns), correlates any
//! watchpoint hits/events by cycle, and honors `--break-pc`/`--stop-on-watch`.
//! It streams straight to the output writer, so an instruction trace is
//! unbounded by design (never materialized in memory). A watch runs in this
//! loop because the watchpoint hit queue is finite and only this loop drains it
//! as it fills; see `run_trace`.
//!
//! Both loops emit human `text` or machine-diffable `jsonl`, and `--from-frame
//! N` seeks cheaply (runs fast to N with the observers off, then arms them) so
//! long runs need not emit from frame 0.
//!
//! **An empty `--watch` result is a stated result, not silence.** Every spec's
//! hit count is written to stderr when the run ends, and a spec that fired zero
//! times gets the machine's CPU roster with it. A watch is easy to address to a
//! CPU that never touches the address — on a three-Z80 board like `xevious` the
//! scroll latch is written by CPU 1, and a `0:` watch returns nothing over 1801
//! frames, which reads exactly like "this game never writes its scroll". The
//! count and the roster are what tell those two apart; the summary goes to
//! stderr so it can never land inside a `jsonl` body or an `--out` file.

use std::collections::VecDeque;
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::cycle_driver::{ConfirmedBoundary, CycleConsumer, CycleDriver};
use clap::ValueEnum;
use phosphor_core::core::debug::{BusDebug, DebugRegister};
use phosphor_core::core::debug_hang::{HangDetector, HangReport};
use phosphor_core::core::debug_trace::{DebugEvent, EventFilter};
use phosphor_core::core::machine::FrontendMachine;
use phosphor_core::core::watchpoint::{
    DebugAccessSource, WatchpointCondition, WatchpointHit, WatchpointKind,
};
use phosphor_core::cpu::disasm::DisassembledInstruction;

use phosphor_harness::{Harness, MotionSpec, Movie, PressSpec};

/// Output serialization for a trace run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
#[value(rename_all = "lower")]
pub enum TraceFormat {
    /// One human-readable, columnar line per record.
    #[default]
    Text,
    /// One JSON object per line (greppable / diffable).
    Jsonl,
}

/// Everything [`run_trace`] needs: one field per `disasm trace` flag.
///
/// Named fields rather than a positional argument list. Two thirds of these
/// are `Option<&str>`/`Option<&Path>`, so a positional call is a row of
/// interchangeable `None`s in which a shifted or omitted argument still type
/// checks — `--events` silently arriving as `--dip`, say. Build with
/// [`TraceOptions::new`] plus struct-update syntax, which names every value
/// that isn't a default and leaves later fields undisturbed when one is added.
#[derive(Debug, Clone, Default)]
pub struct TraceOptions<'a> {
    /// Machine CLI name (e.g. `joust`).
    pub machine: &'a str,
    /// ROM set: a `.zip` archive or a directory of loose ROM files.
    pub path: &'a str,
    /// `--rom-set`: a set name from the machine's declared revisions, or
    /// `None` for the default (first declared) revision.
    pub rom_set: Option<&'a str>,
    /// A decoded `--movie`, moved in by the caller. The movie fixes the
    /// machine (checked against `--machine`), the NVRAM, the DIP bytes and
    /// every frame's input, so scripted inputs and saved state cannot be
    /// combined with it. Owned rather than borrowed because the caller loads
    /// it from a path just to build these options.
    pub movie: Option<Movie>,

    /// Number of frames to run, from reset.
    pub frames: usize,
    /// Emit only at/after this frame; earlier frames run with observers off.
    pub from_frame: usize,

    /// Pulse the coin input at this frame.
    pub coin_at: Option<usize>,
    /// `--press`: `<control>@<frame>[:<hold>]` input script.
    pub press: Option<&'a str>,
    /// `--move`: `<control>@<frame>[:<frames>][=<delta>]` motion script.
    pub motion: Option<&'a str>,

    /// Factory-initialized NVRAM to load before running.
    pub nvram: Option<&'a Path>,
    /// Recorded entropy sequence to replay in place of the machine's PRNG.
    pub entropy_file: Option<&'a Path>,
    /// `--dip`: `<option>=<choice>` / `bank<N>=<value>` switch settings.
    pub dip: Option<&'a str>,

    // Observers — at least one is required.
    /// `--events`: event kinds to report, or `all`.
    pub events: Option<&'a str>,
    /// `--watch`: `cpu:addr:kind[:cond]` watchpoint specs.
    pub watch: Option<&'a str>,
    /// `--cpu`: `<name|idx>[:regs]` instruction-trace targets (cycle loop).
    pub cpu: Option<&'a str>,
    /// `--break-pc`: `<cpu>:<addr>` stop addresses (cycle loop).
    pub break_pc: Option<&'a str>,
    /// Report a CPU whose PC stalls in a small window for ~120 frames.
    pub hang: bool,

    // Stop conditions.
    /// Stop at the first watchpoint hit.
    pub stop_on_watch: bool,
    /// Stop when a hang is detected.
    pub stop_on_hang: bool,

    /// Output serialization.
    pub format: TraceFormat,
    /// Output file. With `None`, the frame loop (`--events`/`--hang` alone)
    /// returns the trace as a string, and the cycle loop (`--watch`, `--cpu`,
    /// `--break-pc`) streams it to stdout and returns an empty string, with its
    /// run summary on stderr. With a file, both return the summary.
    pub out: Option<&'a Path>,
    /// Skip CRC32 verification (and cross-dump movie checks, where they
    /// apply): `--no-verify`.
    pub no_verify: bool,
}

impl<'a> TraceOptions<'a> {
    /// The two settings with no sensible default — which machine, and where
    /// its ROMs are. Everything else starts off/empty.
    pub fn new(machine: &'a str, path: &'a str) -> Self {
        Self {
            machine,
            path,
            ..Self::default()
        }
    }
}

/// A parsed `--watch cpu:addr:kind[:cond]` request (may set two watchpoints
/// for `rw`; both share the condition).
///
/// `cpu` is kept as the raw token and resolved against the booted machine by
/// [`resolve_watch_specs`], the same way `--cpu` and `--break-pc` are. Parsing
/// it as a bare index here is what let `--watch '9:0xD001:w'` be accepted on a
/// machine with three CPUs and report success with no output
/// (`phosphor-emulator-gcny`).
struct WatchSpec {
    cpu: String,
    addr: u32,
    read: bool,
    write: bool,
    condition: WatchpointCondition,
}

/// A [`WatchSpec`] with its CPU token resolved to an index on the booted
/// machine.
#[derive(Debug)]
struct ResolvedWatch {
    cpu: usize,
    addr: u32,
    read: bool,
    write: bool,
    condition: WatchpointCondition,
}

/// How many times each resolved watch actually fired.
///
/// Kept so a run can report `0 hits` as a *result* rather than as silence. A
/// watchpoint that never fires and a watchpoint addressed to a CPU that never
/// touches the address produce identical output otherwise, which is the whole
/// of `phosphor-emulator-gcny`.
#[derive(Default)]
struct WatchTally {
    reads: Vec<usize>,
    writes: Vec<usize>,
    /// Hits that fired but never reached this run, because the hit queue was
    /// full when they did: the sum of every drained hit's `dropped_after`.
    /// They cannot be attributed to a spec, since what was dropped is not
    /// known, so a nonzero total makes every count a lower bound.
    dropped: u64,
}

impl WatchTally {
    fn new(specs: &[ResolvedWatch]) -> Self {
        Self {
            reads: vec![0; specs.len()],
            writes: vec![0; specs.len()],
            dropped: 0,
        }
    }

    /// Attribute one hit to every spec that asked for it, and count any hits
    /// the queue dropped behind it.
    ///
    /// A hit carries the access, which on a word-wide bus can start below the
    /// watched byte, so the test is whether the access covered the spec's
    /// address rather than whether it started there.
    fn note(&mut self, specs: &[ResolvedWatch], hit: &WatchpointHit) {
        self.dropped += u64::from(hit.dropped_after);
        for (i, s) in specs.iter().enumerate() {
            if s.cpu != hit.cpu_index || !hit.covers(s.addr) {
                continue;
            }
            match hit.kind {
                WatchpointKind::Read if s.read => self.reads[i] += 1,
                WatchpointKind::Write if s.write => self.writes[i] += 1,
                _ => {}
            }
        }
    }
}

/// One line per watch spec: what it asked for and how many times it fired.
///
/// A spec that fired zero times gets the CPU roster appended, because the
/// commonest cause of an empty watch is the right address on the wrong CPU —
/// measured on `xevious`, where the scroll latch at `$D001` is written by CPU 1
/// and a `0:` watch is silent over 1801 frames.
fn watch_summary(specs: &[ResolvedWatch], tally: &WatchTally, names: &[String]) -> Vec<String> {
    let roster = || {
        let list: Vec<String> = names
            .iter()
            .enumerate()
            .map(|(i, n)| format!("{i}={n}"))
            .collect();
        format!("machine has {} CPU(s): {}", names.len(), list.join(", "))
    };
    let mut lines = Vec::new();
    for (i, s) in specs.iter().enumerate() {
        let name = names.get(s.cpu).map(String::as_str).unwrap_or("?");
        for (want, n, kind) in [
            (s.read, tally.reads[i], "r"),
            (s.write, tally.writes[i], "w"),
        ] {
            if !want {
                continue;
            }
            let mut line = format!(
                "watch: {}:${:04X}:{kind} (cpu {}) -> {n} hit(s)",
                s.cpu, s.addr, name
            );
            if n == 0 {
                line.push_str(&format!("; {}", roster()));
            }
            lines.push(line);
        }
    }
    if tally.dropped > 0 {
        lines.push(format!(
            "watch: {} more hit(s) fired and were dropped, because the hit queue \
             filled before it was drained; every count above is a lower bound",
            tally.dropped
        ));
    }
    lines
}

/// One observed record, tagged by which stream produced it.
///
/// Both variants carry a machine cycle; [`Self::cycle`] drives the merge sort.
enum Record {
    Event(DebugEvent),
    Watch(WatchpointHit),
}

impl Record {
    fn cycle(&self) -> u64 {
        match self {
            Record::Event(e) => e.cycle,
            Record::Watch(h) => h.cycle,
        }
    }
}

/// How many recent event bodies to carry as a hang report's context tail.
const HANG_CONTEXT: usize = 6;

/// Per-run hang detection: the [`HangDetector`] plus a rolling buffer of recent
/// event bodies (the "immediate causal context" the Dig Dug hunt relied on).
struct HangWatch {
    detector: HangDetector,
    recent: VecDeque<String>,
    format: TraceFormat,
}

impl HangWatch {
    fn new(format: TraceFormat) -> Self {
        Self {
            detector: HangDetector::new(),
            recent: VecDeque::new(),
            format,
        }
    }

    /// Record a recently-traced event body for the context tail (only called
    /// when `--events` is on).
    fn note_event(&mut self, body: String) {
        if self.recent.len() >= HANG_CONTEXT {
            self.recent.pop_front();
        }
        self.recent.push_back(body);
    }

    /// Sample every CPU's PC for `frame` and return a formatted line for each
    /// CPU that just crossed the hang threshold (usually none).
    fn observe_frame(&mut self, machine: &mut dyn FrontendMachine, frame: u64) -> Vec<String> {
        let snaps: Vec<(usize, u32)> = match machine.debug_bus() {
            Some(bus) => bus
                .cpus()
                .iter()
                .enumerate()
                .map(|(i, (_, cpu))| (i, cpu.debug_pc()))
                .collect(),
            None => return Vec::new(),
        };
        let mut lines = Vec::new();
        for (i, pc) in snaps {
            if let Some(report) = self.detector.observe(i, pc) {
                let regs = machine
                    .debug_bus()
                    .map(|bus| bus.cpus()[i].1.debug_registers())
                    .unwrap_or_default();
                let ctx: Vec<&str> = self.recent.iter().map(String::as_str).collect();
                lines.push(render_hang(&report, &regs, &ctx, frame, self.format));
            }
        }
        lines
    }
}

/// Format a hang report as a text banner or a jsonl object.
fn render_hang(
    report: &HangReport,
    regs: &[DebugRegister],
    context: &[&str],
    frame: u64,
    format: TraceFormat,
) -> String {
    match format {
        TraceFormat::Text => {
            let regcols = fmt_regs_text(regs);
            let mut s = format!(
                "=== HANG: cpu{} stuck in ${:04X}..${:04X} for {} frames \
                 (frame {frame}, pc={:04X} {regcols}) ===",
                report.cpu_index,
                report.window_lo,
                report.window_hi,
                report.frames_stuck,
                report.pc,
            );
            if !context.is_empty() {
                s.push_str(&format!("\n    context: {}", context.join(" | ")));
            }
            s
        }
        TraceFormat::Jsonl => {
            let ctx = context
                .iter()
                .map(|b| json_str(b))
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "{{\"stream\":\"hang\",\"frame\":{frame},\"cpu\":{},\"pc\":\"{:X}\",\
                 \"window_lo\":\"{:X}\",\"window_hi\":\"{:X}\",\"frames_stuck\":{},\
                 \"regs\":{},\"context\":[{ctx}]}}",
                report.cpu_index,
                report.pc,
                report.window_lo,
                report.window_hi,
                report.frames_stuck,
                fmt_regs_json(regs),
            )
        }
    }
}

/// Boot `machine`, run `frames` frames, and emit the requested trace.
///
/// Two loops, chosen by the requested observers (they need different
/// granularity):
///
/// - **Frame loop**: `--events`/`--hang` only. Runs `run_frame()` per frame
///   and drains the event ring; records are emitted cycle-sorted. Bounded
///   memory, cheap.
/// - **Cycle loop**: whenever `--watch`, `--cpu` (instruction trace) or
///   `--break-pc` is requested. Drives `debug_tick()` per cycle, drains the
///   watchpoint queue every cycle, disassembles at instruction boundaries, and
///   honors `--break-pc`/`--stop-on-watch`. Streams straight to the output
///   writer, so an instruction trace is unbounded by design.
///
/// At least one observer must be requested (`--cpu`, `--break-pc`, `--events`,
/// or `--watch`), else there is nothing to report.
pub fn run_trace(opts: TraceOptions<'_>) -> Result<String, String> {
    let TraceOptions {
        machine,
        path,
        rom_set,
        movie,
        mut frames,
        from_frame,
        coin_at,
        press,
        motion,
        nvram,
        entropy_file,
        dip,
        events,
        watch,
        cpu,
        break_pc,
        hang,
        stop_on_watch,
        stop_on_hang,
        format,
        out,
        no_verify,
    } = opts;

    if events.is_none() && watch.is_none() && cpu.is_none() && break_pc.is_none() && !hang {
        return Err(
            "trace needs at least one observer: --cpu, --break-pc, --events, --watch, or --hang"
                .to_string(),
        );
    }
    // The movie owns the whole starting state (machine, NVRAM, DIP bytes
    // and every frame's input), so anything that would set those is a
    // conflict, not an override. `--rom-set` stays: it selects which dump a
    // cross-dump movie boots, the same as `replay`.
    if let Some(m) = &movie {
        if press.is_some() || motion.is_some() || coin_at.is_some() {
            return Err("--movie replays the recording's own input: --press/--move/--coin-at cannot be combined with it".to_string());
        }
        if nvram.is_some() || dip.is_some() {
            return Err("--movie replays the recording's own NVRAM and DIP bytes: --nvram/--dip cannot be combined with it".to_string());
        }
        // No `--frames` means the movie's own span, the same default
        // `replay` uses. An explicit zero is indistinguishable from the
        // default and means the same.
        if frames == 0 {
            frames = m.header.frames as usize;
        }
    }
    if from_frame > frames {
        return Err(format!(
            "--from-frame {from_frame} is past --frames {frames}"
        ));
    }

    // Parse every spec up front so bad grammar fails before booting.
    let event_filter = events.map(parse_event_kinds).transpose()?;
    let watch_specs = match watch {
        Some(spec) => parse_watch_specs(spec)?,
        None => Vec::new(),
    };
    let cpu_specs = match cpu {
        Some(spec) => parse_cpu_specs(spec)?,
        None => Vec::new(),
    };
    let break_specs = match break_pc {
        Some(spec) => parse_break_specs(spec)?,
        None => Vec::new(),
    };
    let press_specs = match press {
        Some(spec) => parse_press_specs(spec)?,
        None => Vec::new(),
    };
    let motion_specs = match motion {
        Some(spec) => parse_motion_specs(spec)?,
        None => Vec::new(),
    };
    let dip_specs = match dip {
        Some(spec) => parse_dip_specs(spec)?,
        None => Vec::new(),
    };

    let mut harness = match movie {
        Some(m) => {
            if no_verify {
                Harness::from_movie_lenient(path, m, rom_set)?
            } else {
                Harness::from_movie(path, m, rom_set)?
            }
        }
        None => {
            if no_verify {
                Harness::build_lenient(
                    machine,
                    path,
                    rom_set,
                    nvram,
                    coin_at,
                    &press_specs,
                    &motion_specs,
                )?
            } else {
                Harness::build(
                    machine,
                    path,
                    rom_set,
                    nvram,
                    coin_at,
                    &press_specs,
                    &motion_specs,
                )?
            }
        }
    };
    apply_dip_specs(&mut harness, &dip_specs)?;
    if let Some(p) = entropy_file {
        let values = parse_entropy_file(p)?;
        let n = harness.machine_mut().set_debug_entropy(&values);
        if n == 0 {
            return Err(format!(
                "--entropy-file: machine '{machine}' has no entropy source to override"
            ));
        }
    }
    let cycles_per_frame = harness.machine_mut().cycles_per_frame();

    // A watch runs in the cycle loop too, because only the cycle loop drains the
    // hit queue as it fills. The frame loop drains it once a frame, so a frame
    // with more hits than the queue holds loses the rest: when the queue held
    // 64, watching Q*Bert's Qubes' frame counter for reads and writes together
    // reported 6 of 200 writes, because the main loop's spin reads filled the
    // queue first every frame. The queue is larger now, but a trace should not
    // depend on how dense a watch is. The cost is about 1.2 to 2.5 times the run
    // time. A machine that reports no cycle count has no cycle loop, and falls
    // back to the frame loop with any loss reported (`WatchTally::dropped`).
    let cycle_mode =
        cpu.is_some() || break_pc.is_some() || (watch.is_some() && cycles_per_frame > 0);

    // Resolve CPU names/indices against the booted machine's bus.
    let traced = resolve_cpu_specs(&mut harness, &cpu_specs)?;
    let breaks = resolve_break_specs(&mut harness, &break_specs)?;
    let watches = resolve_watch_specs(&mut harness, &watch_specs)?;
    // Kept for the end-of-run summary, which names the CPUs when a watch that
    // asked for hits got none.
    let watch_cpu_names = if watches.is_empty() {
        Vec::new()
    } else {
        cpu_names(&mut harness)?
    };

    // Seek: run fast to the observation window with observers still off.
    for _ in 0..from_frame {
        harness.run_frame();
    }

    // Arm observers at the start of the window.
    if event_filter.is_some() {
        harness.machine_mut().set_trace_enabled(true);
    }
    for w in &watches {
        if w.read {
            harness.machine_mut().set_watchpoint_cond(
                w.cpu,
                w.addr,
                WatchpointKind::Read,
                w.condition,
            );
        }
        if w.write {
            harness.machine_mut().set_watchpoint_cond(
                w.cpu,
                w.addr,
                WatchpointKind::Write,
                w.condition,
            );
        }
    }
    let mut tally = WatchTally::new(&watches);

    let hang_watch = hang.then(|| HangWatch::new(format));

    let result = if cycle_mode {
        run_cycle_loop(CycleLoop {
            harness: &mut harness,
            from_frame,
            frames,
            cycles_per_frame,
            traced: &traced,
            breaks: &breaks,
            stop_on_watch,
            hang: hang_watch,
            stop_on_hang,
            event_filter: &event_filter,
            format,
            out,
            watches: &watches,
            tally: &mut tally,
        })
    } else {
        run_frame_loop(FrameLoop {
            harness: &mut harness,
            from_frame,
            frames,
            cycles_per_frame,
            event_filter: &event_filter,
            hang: hang_watch,
            stop_on_hang,
            format,
            out,
            watches: &watches,
            tally: &mut tally,
        })
    };

    // Report every watch's hit count, zero included, on stderr: it is metadata
    // about the probe rather than trace data, so it must not land in the middle
    // of a JSONL body or a file the caller is about to parse.
    for line in watch_summary(&watches, &tally, &watch_cpu_names) {
        eprintln!("{line}");
    }

    result
}

/// Parameters for [`run_frame_loop`] (grouped to keep the arg list sane).
struct FrameLoop<'a> {
    harness: &'a mut Harness,
    from_frame: usize,
    frames: usize,
    cycles_per_frame: u64,
    event_filter: &'a Option<EventFilter>,
    hang: Option<HangWatch>,
    stop_on_hang: bool,
    format: TraceFormat,
    out: Option<&'a Path>,
    watches: &'a [ResolvedWatch],
    tally: &'a mut WatchTally,
}

/// The frame loop: run whole frames and collect the event ring + watchpoint
/// hits, emitting them cycle-sorted. Bounded memory. Hang detection (if on)
/// samples each CPU's PC per frame; reports are appended after the trace.
fn run_frame_loop(fl: FrameLoop) -> Result<String, String> {
    let FrameLoop {
        harness,
        from_frame,
        frames,
        cycles_per_frame,
        event_filter,
        mut hang,
        stop_on_hang,
        format,
        out,
        watches,
        tally,
    } = fl;

    // Watchpoint hits reach this loop only on a machine with no cycle count
    // (see `run_trace`), and are drained once a frame, so a frame with more than
    // the queue holds loses hits; `tally` counts the loss and the summary says
    // so. Trace events are drained and cleared every frame so a run longer than the
    // ring capacity does not silently lose early events.
    let mut records: Vec<Record> = Vec::new();
    let mut hang_lines: Vec<String> = Vec::new();
    // `Some(frame)` once `--stop-on-hang` ends the run early.
    let mut stopped: Option<usize> = None;
    for frame_idx in from_frame..frames {
        harness.run_frame();

        while let Some(hit) = harness.machine_mut().take_watchpoint_hit() {
            tally.note(watches, &hit);
            records.push(Record::Watch(hit));
        }

        if let Some(filter) = event_filter {
            let machine = harness.machine_mut();
            for &e in machine.trace_events() {
                if filter.accepts(&e) {
                    if let Some(h) = hang.as_mut() {
                        h.note_event(event_body(&e));
                    }
                    records.push(Record::Event(e));
                }
            }
            machine.clear_trace_events();
        }

        if let Some(h) = hang.as_mut() {
            let lines = h.observe_frame(harness.machine_mut(), frame_idx as u64);
            let hit = !lines.is_empty();
            hang_lines.extend(lines);
            if hit && stop_on_hang {
                stopped = Some(frame_idx);
                break;
            }
        }
    }

    // Stable merge by cycle; equal cycles keep collection order (events and
    // hits recorded in the same cycle stay in the order the board produced).
    records.sort_by_key(|r| r.cycle());

    let mut body = render(&records, cycles_per_frame, format);
    for line in &hang_lines {
        body.push_str(line);
        body.push('\n');
    }

    let span = match stopped {
        Some(frame) => format!("frames {from_frame}..{frame} (stopped on --stop-on-hang)"),
        None => format!("frames {from_frame}..{frames}"),
    };

    match out {
        Some(p) => {
            std::fs::write(p, &body).map_err(|e| format!("writing {}: {e}", p.display()))?;
            Ok(format!(
                "trace: {} record(s), {} hang report(s) over {span} -> {}\n",
                records.len(),
                hang_lines.len(),
                p.display()
            ))
        }
        None => Ok(body),
    }
}

// ---------------------------------------------------------------------------
// Cycle loop (instruction trace + break-pc)
// ---------------------------------------------------------------------------

/// A CPU selected for instruction tracing, with whether to append registers.
struct TracedCpu {
    index: usize,
    regs: bool,
}

/// Parameters for [`run_cycle_loop`] (grouped to keep the arg list sane).
struct CycleLoop<'a> {
    harness: &'a mut Harness,
    from_frame: usize,
    frames: usize,
    cycles_per_frame: u64,
    traced: &'a [TracedCpu],
    breaks: &'a [(usize, u32)],
    stop_on_watch: bool,
    hang: Option<HangWatch>,
    stop_on_hang: bool,
    event_filter: &'a Option<EventFilter>,
    format: TraceFormat,
    out: Option<&'a Path>,
    watches: &'a [ResolvedWatch],
    tally: &'a mut WatchTally,
}

/// Max instruction length across all supported CPUs (M68000 `MOVE.L #,abs.l`).
const MAX_INSN: usize = 10;

/// An instruction boundary observed last cycle, held back until we know the
/// CPU executed the instruction instead of vectoring to an interrupt.
///
/// Being at a boundary only means the CPU is *about* to fetch: it samples its
/// interrupt lines first and may take an interrupt, leaving the instruction at
/// the PC unexecuted. Reporting it anyway makes the trace claim an instruction
/// ran that never did — harmless-looking on its own, but it shifts every later
/// instruction index, which silently corrupts any diff against another
/// emulator's trace.
struct Provisional {
    cpu: usize,
    /// The rendered instruction line, if this CPU is being instruction-traced.
    line: Option<String>,
    /// Whether a `--break-pc` address matched at this boundary.
    breaks: bool,
    /// The frame/cycle the boundary was observed on, so a confirmed
    /// `--break-pc` still reports where it actually hit rather than the
    /// cycle it happened to be confirmed on.
    frame: u64,
    cycle: u64,
}

/// `trace`'s [`CycleConsumer`]: renders confirmed boundaries to instruction
/// lines, drains watchpoint hits and events, and honors `--break-pc`,
/// `--stop-on-watch`, and `--stop-on-hang`. Owns the output sink, so the
/// trace still streams line-by-line and is never materialized in memory.
struct TraceConsumer<'a> {
    traced: &'a [TracedCpu],
    breaks: &'a [(usize, u32)],
    stop_on_watch: bool,
    hang: Option<HangWatch>,
    stop_on_hang: bool,
    event_filter: &'a Option<EventFilter>,
    format: TraceFormat,
    sink: Box<dyn Write>,
    watches: &'a [ResolvedWatch],
    tally: &'a mut WatchTally,
    cycles_per_frame: u64,
    /// Rendered lines (plus break flags) for boundaries observed last
    /// cycle, awaiting confirmation. See `Provisional`.
    provisional: Vec<Provisional>,
    /// Confirmed lines not yet written (`confirm` runs before `end_cycle`).
    queued: Vec<String>,
    emitted: usize,
    stopped: Option<(&'static str, u64, u64)>,
    error: Option<String>,
    hit_break: bool,
    break_at: Option<(u64, u64)>,
}

impl CycleConsumer for TraceConsumer<'_> {
    fn observe(&mut self, bus: &dyn BusDebug, boundaries: u32, frame: u64, cycle: u64) {
        let cpus = bus.cpus();
        for t in self.traced {
            if t.index < cpus.len() && (boundaries >> t.index) & 1 != 0 {
                let cpu = cpus[t.index].1;
                let pc = cpu.debug_pc();
                let mut bytes = [0u8; MAX_INSN];
                for (i, b) in bytes.iter_mut().enumerate() {
                    *b = bus.read(t.index, pc.wrapping_add(i as u32)).unwrap_or(0);
                }
                let insn = cpu.debug_disassemble(pc, &bytes);
                let regs = t.regs.then(|| cpu.debug_registers());
                self.provisional.push(Provisional {
                    cpu: t.index,
                    line: Some(render_instr(
                        self.format,
                        frame,
                        cycle,
                        t.index,
                        pc,
                        &insn,
                        regs.as_deref(),
                    )),
                    breaks: false,
                    frame,
                    cycle,
                });
            }
        }
        for &(bi, baddr) in self.breaks {
            if bi < cpus.len() && (boundaries >> bi) & 1 != 0 && cpus[bi].1.debug_pc() == baddr {
                // Also provisional: a break-pc on an address the CPU
                // vectors away from never actually executed there.
                match self.provisional.iter_mut().find(|p| p.cpu == bi) {
                    Some(p) => p.breaks = true,
                    None => self.provisional.push(Provisional {
                        cpu: bi,
                        line: None,
                        breaks: true,
                        frame,
                        cycle,
                    }),
                }
            }
        }
    }

    fn confirm(&mut self, confirmed: &[ConfirmedBoundary]) {
        // The driver confirms the previous cycle before new observations,
        // so every stash entry belongs to the cycle just resolved: entries
        // for CPUs absent from `confirmed` vectored away and are dropped
        // silently rather than reported as executed.
        for p in self.provisional.drain(..) {
            if !confirmed.iter().any(|c| c.cpu == p.cpu) {
                continue; // vectored: the instruction never ran
            }
            if let Some(line) = p.line {
                self.queued.push(line);
            }
            if p.breaks {
                self.hit_break = true;
                self.break_at = Some((p.frame, p.cycle));
            }
        }
    }

    fn end_cycle(&mut self, harness: &mut Harness, frame: u64, cycle: u64) -> bool {
        // Lines produced this cycle, in a stable sub-cycle order:
        // instruction boundaries first, then watchpoint hits, then events.
        let mut lines: Vec<String> = std::mem::take(&mut self.queued);
        let mut watch_fired = false;
        while let Some(hit) = harness.machine_mut().take_watchpoint_hit() {
            watch_fired = true;
            self.tally.note(self.watches, &hit);
            let f = hit.cycle / self.cycles_per_frame;
            lines.push(render_record(&Record::Watch(hit), f, self.format));
        }

        // Events recorded during this tick (drain + clear the ring).
        if let Some(filter) = self.event_filter {
            let machine = harness.machine_mut();
            let mut evlines: Vec<String> = Vec::new();
            let mut ev_bodies: Vec<String> = Vec::new();
            for &e in machine.trace_events() {
                if filter.accepts(&e) {
                    let f = e.cycle / self.cycles_per_frame;
                    if self.hang.is_some() {
                        ev_bodies.push(event_body(&e));
                    }
                    evlines.push(render_record(&Record::Event(e), f, self.format));
                }
            }
            machine.clear_trace_events();
            lines.extend(evlines);
            if let Some(h) = self.hang.as_mut() {
                for body in ev_bodies {
                    h.note_event(body);
                }
            }
        }

        for line in &lines {
            if !self.write_line(line) {
                return false;
            }
        }
        self.emitted += lines.len();

        let stop = self.hit_break || (self.stop_on_watch && watch_fired);
        if stop {
            let reason = if self.hit_break {
                "--break-pc"
            } else {
                "--stop-on-watch"
            };
            let (sf, sc) = self.break_at.unwrap_or((frame, cycle));
            self.stopped = Some((reason, sf, sc));
        }
        self.hit_break = false;
        self.break_at = None;
        !stop
    }

    fn end_frame(&mut self, harness: &mut Harness, frame_done: u64, cycle: u64) -> bool {
        if let Some(h) = self.hang.as_mut() {
            let mut hang_fired = false;
            for line in h.observe_frame(harness.machine_mut(), frame_done) {
                if !self.write_line(&line) {
                    return false;
                }
                self.emitted += 1;
                hang_fired = true;
            }
            if self.stop_on_hang && hang_fired {
                // A `--break-pc` from the same cycle wins: it was recorded
                // first, in `end_cycle`.
                if self.stopped.is_none() {
                    self.stopped = Some(("--stop-on-hang", frame_done, cycle));
                }
                return false;
            }
        }
        true
    }
}

impl TraceConsumer<'_> {
    /// Write one line, stashing the first error and stopping the run.
    /// The driver has no `Result` channel, so I/O failure ends the run
    /// here and `run_cycle_loop` reports it afterwards.
    fn write_line(&mut self, line: &str) -> bool {
        if let Err(e) = writeln!(self.sink, "{line}") {
            self.error = Some(format!("writing trace: {e}"));
            return false;
        }
        true
    }
}

/// The cycle loop: drive `debug_tick()` per cycle, disassemble at instruction
/// boundaries for traced CPUs, log watchpoint hits and (optionally) events, and
/// honor `--break-pc`/`--stop-on-watch`. Streams line-by-line to `out` (or
/// stdout), so an instruction trace is never materialized in memory.
fn run_cycle_loop(cl: CycleLoop) -> Result<String, String> {
    let CycleLoop {
        harness,
        from_frame,
        frames,
        cycles_per_frame,
        traced,
        breaks,
        stop_on_watch,
        hang,
        stop_on_hang,
        event_filter,
        format,
        out,
        watches,
        tally,
    } = cl;

    // Stream to a file or stdout; BufWriter keeps per-line writes cheap.
    let sink: Box<dyn Write> = match out {
        Some(p) => Box::new(BufWriter::new(
            std::fs::File::create(p).map_err(|e| format!("creating {}: {e}", p.display()))?,
        )),
        None => Box::new(BufWriter::new(std::io::stdout())),
    };

    let mut driver = CycleDriver::new(harness, from_frame, frames, cycles_per_frame)?;
    let mut consumer = TraceConsumer {
        traced,
        breaks,
        stop_on_watch,
        hang,
        stop_on_hang,
        event_filter,
        format,
        sink,
        watches,
        tally,
        cycles_per_frame,
        provisional: Vec::new(),
        queued: Vec::new(),
        emitted: 0,
        stopped: None,
        error: None,
        hit_break: false,
        break_at: None,
    };

    driver.drive(&mut consumer);
    if let Some(e) = consumer.error {
        return Err(e);
    }
    consumer
        .sink
        .flush()
        .map_err(|e| format!("flushing trace: {e}"))?;

    let dest = out
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "stdout".to_string());
    // Say where the run actually ended. A stop condition that fired silently
    // while the summary still advertised the requested range reads exactly like
    // a condition that never fired — and with `--break-pc` alone there are no
    // trace lines to tell the two apart.
    let emitted = consumer.emitted;
    let span = match consumer.stopped {
        Some((reason, frame, cycle)) => {
            format!("frames {from_frame}..{frame} (stopped on {reason} at cycle {cycle})")
        }
        None => format!("frames {from_frame}..{frames}"),
    };
    let summary = format!("trace: {emitted} line(s) over {span} -> {dest}\n");
    // Streamed to stdout, the trace *is* the result, and the caller prints
    // whatever is returned to stdout after it: a summary returned here would
    // land as the last line of the trace, which is not JSON in a jsonl run. It
    // is about the run, so it goes to stderr instead.
    if out.is_none() {
        eprint!("{summary}");
        return Ok(String::new());
    }
    Ok(summary)
}

// ---------------------------------------------------------------------------
// Observer-spec parsing
// ---------------------------------------------------------------------------

/// Parse a `--events` value into the shared [`EventFilter`].
///
/// The grammar and the kind tokens live in `phosphor-core` alongside
/// [`DebugEventKind`](phosphor_core::core::debug_trace::DebugEventKind), so
/// `--events devwrite,bank` and the debugger panel's
/// filter checkboxes agree on what a kind is called. This wrapper only
/// re-labels the "empty list" error with the flag that produced it.
fn parse_event_kinds(spec: &str) -> Result<EventFilter, String> {
    EventFilter::parse_kinds(spec)
        .map_err(|e| e.replace("no event kinds given", "--events was empty"))
}

/// Parse a `--watch` value: comma-separated `cpu:addr:kind` specs.
fn parse_watch_specs(spec: &str) -> Result<Vec<WatchSpec>, String> {
    let mut specs = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        specs.push(parse_watch_spec(part)?);
    }
    if specs.is_empty() {
        return Err("--watch was empty; give one or more cpu:addr:kind specs".to_string());
    }
    Ok(specs)
}

/// Parse one `cpu:addr:kind[:cond]` spec (kind = `r`, `w`, or `rw`).
///
/// The optional 4th field is a value condition: `=HEX` (equals), `&MASK=HEX`
/// (bit test), or `chg` (changed); absent means fire on any access.
fn parse_watch_spec(part: &str) -> Result<WatchSpec, String> {
    let fields: Vec<&str> = part.split(':').collect();
    if fields.len() < 3 || fields.len() > 4 {
        return Err(format!(
            "bad watch spec '{part}'; expected cpu:addr:kind[:cond] (e.g. 0:0x87cf:w or 0:0x4000:w:=4E5F)"
        ));
    }
    let cpu = fields[0].trim();
    if cpu.is_empty() {
        return Err(format!("missing cpu in watch spec '{part}'"));
    }
    let cpu = cpu.to_string();
    let addr = crate::parse_u32_auto(fields[1])
        .map_err(|e| format!("bad address in watch spec '{part}': {e}"))?;
    let (read, write) = match fields[2].trim().to_ascii_lowercase().as_str() {
        "r" => (true, false),
        "w" => (false, true),
        "rw" | "wr" => (true, true),
        other => {
            return Err(format!(
                "bad kind '{other}' in watch spec '{part}'; expected r, w, or rw"
            ));
        }
    };
    let condition = match fields.get(3) {
        Some(cond) => parse_condition(cond)
            .map_err(|e| format!("bad condition in watch spec '{part}': {e}"))?,
        None => WatchpointCondition::Always,
    };
    Ok(WatchSpec {
        cpu,
        addr,
        read,
        write,
        condition,
    })
}

/// Hex-only parse (optional `0x`) for condition operands, which are always hex.
fn parse_cond_hex(s: &str) -> Result<u32, String> {
    let t = s.trim();
    let digits = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    u32::from_str_radix(digits, 16).map_err(|_| format!("invalid hex '{s}'"))
}

/// Parse a watchpoint condition: `=HEX` equals, `&MASK=HEX` bit test, `chg`
/// changed. Operands are hex (with or without a `0x` prefix).
fn parse_condition(spec: &str) -> Result<WatchpointCondition, String> {
    let s = spec.trim();
    if s.eq_ignore_ascii_case("chg") || s.eq_ignore_ascii_case("changed") {
        return Ok(WatchpointCondition::Changed);
    }
    if let Some(rest) = s.strip_prefix('=') {
        return Ok(WatchpointCondition::Equals(parse_cond_hex(rest)?));
    }
    if let Some(rest) = s.strip_prefix('&') {
        let (mask, expected) = rest
            .split_once('=')
            .ok_or_else(|| format!("bad bits condition '{s}'; expected &MASK=HEX"))?;
        return Ok(WatchpointCondition::Bits {
            mask: parse_cond_hex(mask)?,
            expected: parse_cond_hex(expected)?,
        });
    }
    Err(format!(
        "bad condition '{s}'; expected =HEX, &MASK=HEX, or chg"
    ))
}

/// A `--cpu` entry before name resolution: a CPU token plus a `:regs` flag.
struct CpuSpec {
    token: String,
    regs: bool,
}

/// Parse a `--cpu` value: comma-separated `<name|idx>[:regs]` entries.
fn parse_cpu_specs(spec: &str) -> Result<Vec<CpuSpec>, String> {
    let mut specs = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (token, regs) = match part.rsplit_once(':') {
            Some((head, tail)) if tail.eq_ignore_ascii_case("regs") => (head.trim(), true),
            _ => (part, false),
        };
        if token.is_empty() {
            return Err(format!(
                "bad --cpu entry '{part}'; expected <name|idx>[:regs]"
            ));
        }
        specs.push(CpuSpec {
            token: token.to_string(),
            regs,
        });
    }
    if specs.is_empty() {
        return Err("--cpu was empty; give one or more <name|idx>[:regs] entries".to_string());
    }
    Ok(specs)
}

/// Read a recorded entropy sequence: whitespace- or comma-separated hex
/// bytes, `#` to end of line ignored so a recording can carry a provenance
/// comment.
fn parse_entropy_file(path: &Path) -> Result<Vec<u8>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let mut out = Vec::new();
    for (lineno, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("");
        for tok in line.split([',', ' ', '\t']).filter(|t| !t.is_empty()) {
            let v = u8::from_str_radix(tok.trim_start_matches("0x"), 16).map_err(|_| {
                format!(
                    "{}:{}: '{tok}' is not a hex byte",
                    path.display(),
                    lineno + 1
                )
            })?;
            out.push(v);
        }
    }
    if out.is_empty() {
        return Err(format!("{}: no values found", path.display()));
    }
    Ok(out)
}

/// One `--dip` entry: a named option set to a named choice, or a whole bank
/// byte set numerically.
#[derive(Debug, PartialEq, Eq)]
enum DipSpec {
    Option { name: String, choice: String },
    Bank { bank: usize, value: u8 },
}

/// Parse a `--dip` value: comma-separated `<option>=<choice>` entries, plus a
/// `bank<N>=<value>` escape for a bank byte the table has no label for.
///
/// The option/choice names are the ones the machine's DIP table publishes —
/// the same strings the debugger's DIP panel and the Rhai `set_dip` show — so
/// `--dip 'Coinage=Free Play'` reads the way an operator would say it. The
/// `bank<N>=` form is deliberately a distinct prefix rather than a bare index:
/// an option is named, a bank is numbered, and a bare number would be
/// ambiguous the day some machine names an option "1".
///
/// A choice label may contain spaces (`Free Play`) but never a comma, which is
/// what lets the entry separator stay a comma.
fn parse_dip_specs(spec: &str) -> Result<Vec<DipSpec>, String> {
    let mut specs = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (lhs, rhs) = part
            .split_once('=')
            .ok_or_else(|| format!("bad --dip entry '{part}'; expected option=choice"))?;
        let (lhs, rhs) = (lhs.trim(), rhs.trim());
        if lhs.is_empty() {
            return Err(format!("bad --dip entry '{part}'; empty option name"));
        }
        if rhs.is_empty() {
            return Err(format!("bad --dip entry '{part}'; empty choice"));
        }
        // `bank` followed by digits *and nothing else* is the numeric form; an
        // option merely named "bank something" stays an option name.
        if let Some(idx) = lhs
            .strip_prefix("bank")
            .filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))
        {
            let bank = idx
                .parse::<usize>()
                .map_err(|_| format!("bad bank index '{idx}' in --dip entry '{part}'"))?;
            let value = crate::parse_u32_auto(rhs)
                .map_err(|e| format!("bad bank value '{rhs}' in --dip entry '{part}': {e}"))?;
            let value = u8::try_from(value).map_err(|_| {
                format!("bank value '{rhs}' in --dip entry '{part}' exceeds a byte")
            })?;
            specs.push(DipSpec::Bank { bank, value });
        } else {
            specs.push(DipSpec::Option {
                name: lhs.to_string(),
                choice: rhs.to_string(),
            });
        }
    }
    if specs.is_empty() {
        return Err("--dip was empty; give one or more option=choice entries".to_string());
    }
    Ok(specs)
}

/// Parse and apply a `--dip` string against a booted machine.
///
/// The entry point for commands other than `trace` that take the same flag, so
/// one syntax and one set of error messages serve all of them.
pub(crate) fn apply_dip_string(harness: &mut Harness, spec: &str) -> Result<(), String> {
    let specs = parse_dip_specs(spec)?;
    apply_dip_specs(harness, &specs)
}

/// Apply parsed `--dip` entries to the booted machine.
///
/// Runs after boot because the DIP table is a property of the machine (Star
/// Wars and Empire Strikes Back publish different DSW0 tables from the same
/// code), and fails loudly with the available names rather than silently
/// leaving a misspelled option at its default — a silently-ignored DIP would
/// make a whole trace quietly answer the wrong question.
fn apply_dip_specs(harness: &mut Harness, specs: &[DipSpec]) -> Result<(), String> {
    for spec in specs {
        match spec {
            DipSpec::Bank { bank, value } => {
                let banks = harness.machine().dip_banks();
                if *bank >= banks.len() {
                    return Err(format!(
                        "--dip bank{bank}: machine has {} DIP bank(s)",
                        banks.len()
                    ));
                }
                harness.machine_mut().set_dip_bank_value(*bank, *value);
            }
            DipSpec::Option { name, choice } => {
                let banks = harness.machine().dip_banks();
                let found = banks.iter().enumerate().find_map(|(bi, bank)| {
                    bank.options
                        .iter()
                        .enumerate()
                        .find(|(_, o)| o.name == name)
                        .map(|(oi, o)| (bi, oi, o))
                });
                let Some((bi, oi, option)) = found else {
                    let names: Vec<&str> = banks
                        .iter()
                        .flat_map(|b| b.options.iter().map(|o| o.name))
                        .collect();
                    return Err(if names.is_empty() {
                        format!("--dip '{name}': this machine exposes no DIP switches")
                    } else {
                        format!("--dip '{name}': no such option; try {}", names.join(", "))
                    });
                };
                // Resolve against the labels in force for the bank as it stands,
                // so an earlier `--dip` that sets Lives relabels Bonus Life.
                let choices = option.choices_for(harness.machine().dip_bank_value(bi));
                let Some(value) = choices.iter().find(|c| c.label == choice).map(|c| c.value)
                else {
                    let labels: Vec<&str> = choices.iter().map(|c| c.label).collect();
                    return Err(format!(
                        "--dip '{name}={choice}': no such choice; try {}",
                        labels.join(", ")
                    ));
                };
                harness.machine_mut().set_dip_option(bi, oi, value);
            }
        }
    }
    Ok(())
}

/// Parse a `--press` value: comma-separated `<control>@<frame>[:<hold>]`
/// entries (e.g. `fire1@120`, `coin@60:8`). `control` is a machine's stable
/// input name; `hold` frames defaults to the harness default.
fn parse_press_specs(spec: &str) -> Result<Vec<PressSpec>, String> {
    let mut specs = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (control, rest) = part
            .split_once('@')
            .ok_or_else(|| format!("bad --press entry '{part}'; expected control@frame[:hold]"))?;
        let (at_str, hold) = match rest.split_once(':') {
            Some((a, h)) => (
                a,
                h.trim()
                    .parse::<usize>()
                    .map_err(|_| format!("bad hold '{h}' in --press entry '{part}'"))?,
            ),
            None => (rest, 8),
        };
        let at = at_str
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("bad frame '{at_str}' in --press entry '{part}'"))?;
        let control = control.trim();
        if control.is_empty() {
            return Err(format!("bad --press entry '{part}'; empty control name"));
        }
        specs.push(PressSpec {
            control: control.to_string(),
            at,
            hold,
        });
    }
    if specs.is_empty() {
        return Err("--press was empty; give one or more control@frame[:hold] entries".to_string());
    }
    Ok(specs)
}

/// Parse a `--move` value: comma-separated `<control>@<frame>[:<frames>][=<delta>]`
/// entries (e.g. `p1_trackball_x@120:60=3.0`). `control` is a machine's stable
/// input name; `frames` defaults to 1 and `delta` to `1.0`.
///
/// One delta is fed per frame, which is what a trackball or spinner expects —
/// they drain a bounded amount per frame, so `:60=3.0` is not the same input as
/// `:1=180.0`.
fn parse_motion_specs(spec: &str) -> Result<Vec<MotionSpec>, String> {
    let mut specs = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (control, rest) = part.split_once('@').ok_or_else(|| {
            format!("bad --move entry '{part}'; expected control@frame[:frames][=delta]")
        })?;
        let (timing, delta) = match rest.split_once('=') {
            Some((t, d)) => (
                t,
                d.trim()
                    .parse::<f32>()
                    .map_err(|_| format!("bad delta '{d}' in --move entry '{part}'"))?,
            ),
            None => (rest, 1.0),
        };
        let (at_str, frames) = match timing.split_once(':') {
            Some((a, f)) => (
                a,
                f.trim()
                    .parse::<usize>()
                    .map_err(|_| format!("bad frames '{f}' in --move entry '{part}'"))?,
            ),
            None => (timing, 1),
        };
        let at = at_str
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("bad frame '{at_str}' in --move entry '{part}'"))?;
        let control = control.trim();
        if control.is_empty() {
            return Err(format!("bad --move entry '{part}'; empty control name"));
        }
        specs.push(MotionSpec {
            control: control.to_string(),
            at,
            frames,
            delta,
        });
    }
    if specs.is_empty() {
        return Err(
            "--move was empty; give one or more control@frame[:frames][=delta] entries".to_string(),
        );
    }
    Ok(specs)
}

/// Parse a `--break-pc` value: comma-separated `<cpu>:<addr>` entries.
fn parse_break_specs(spec: &str) -> Result<Vec<(String, u32)>, String> {
    let mut specs = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (cpu, addr) = part
            .split_once(':')
            .ok_or_else(|| format!("bad --break-pc entry '{part}'; expected cpu:addr"))?;
        let addr = crate::parse_u32_auto(addr)
            .map_err(|e| format!("bad address in --break-pc entry '{part}': {e}"))?;
        specs.push((cpu.trim().to_string(), addr));
    }
    if specs.is_empty() {
        return Err("--break-pc was empty; give one or more cpu:addr entries".to_string());
    }
    Ok(specs)
}

/// Snapshot the booted machine's CPU names (owned, so the bus borrow ends).
fn cpu_names(harness: &mut Harness) -> Result<Vec<String>, String> {
    let bus = harness
        .machine_mut()
        .debug_bus()
        .ok_or("machine exposes no debug bus (cannot resolve --cpu/--break-pc)")?;
    Ok(bus.cpus().iter().map(|(n, _)| n.to_string()).collect())
}

/// Resolve a CPU token (decimal index or case-insensitive name) to an index.
fn resolve_cpu_token(token: &str, names: &[String]) -> Result<usize, String> {
    if let Ok(idx) = token.parse::<usize>() {
        return if idx < names.len() {
            Ok(idx)
        } else {
            Err(format!(
                "cpu index {idx} out of range (machine has {} CPU(s))",
                names.len()
            ))
        };
    }
    names
        .iter()
        .position(|n| n.eq_ignore_ascii_case(token))
        .ok_or_else(|| format!("unknown cpu '{token}'; available: {}", names.join(", ")))
}

fn resolve_cpu_specs(harness: &mut Harness, specs: &[CpuSpec]) -> Result<Vec<TracedCpu>, String> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let names = cpu_names(harness)?;
    specs
        .iter()
        .map(|s| {
            resolve_cpu_token(&s.token, &names).map(|index| TracedCpu {
                index,
                regs: s.regs,
            })
        })
        .collect()
}

/// Resolve each `--watch` spec's CPU token against the booted machine.
///
/// Shares [`resolve_cpu_token`] with `--cpu` and `--break-pc`, so an
/// out-of-range index is an error rather than a watchpoint nobody can trip, and
/// a CPU *name* works here too.
fn resolve_watch_specs(
    harness: &mut Harness,
    specs: &[WatchSpec],
) -> Result<Vec<ResolvedWatch>, String> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let names = cpu_names(harness)?;
    specs.iter().map(|s| resolve_watch(s, &names)).collect()
}

/// The pure half of [`resolve_watch_specs`], against an already-known CPU
/// roster.
fn resolve_watch(spec: &WatchSpec, names: &[String]) -> Result<ResolvedWatch, String> {
    resolve_cpu_token(&spec.cpu, names)
        .map_err(|e| format!("{e} (in watch spec for ${:04X})", spec.addr))
        .map(|cpu| ResolvedWatch {
            cpu,
            addr: spec.addr,
            read: spec.read,
            write: spec.write,
            condition: spec.condition,
        })
}

fn resolve_break_specs(
    harness: &mut Harness,
    specs: &[(String, u32)],
) -> Result<Vec<(usize, u32)>, String> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let names = cpu_names(harness)?;
    specs
        .iter()
        .map(|(tok, addr)| resolve_cpu_token(tok, &names).map(|idx| (idx, *addr)))
        .collect()
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn render(records: &[Record], cycles_per_frame: u64, format: TraceFormat) -> String {
    let mut out = String::new();
    for r in records {
        let frame = frame_of(r.cycle(), cycles_per_frame);
        match format {
            TraceFormat::Text => out.push_str(&render_text(r, frame)),
            TraceFormat::Jsonl => out.push_str(&render_jsonl(r, frame)),
        }
        out.push('\n');
    }
    out
}

/// Frame index containing `cycle` (0 when the machine reports no frame length).
fn frame_of(cycle: u64, cycles_per_frame: u64) -> u64 {
    cycle.checked_div(cycles_per_frame).unwrap_or(0)
}

/// Render one event/watch record in the requested format (no trailing newline).
fn render_record(record: &Record, frame: u64, format: TraceFormat) -> String {
    match format {
        TraceFormat::Text => render_text(record, frame),
        TraceFormat::Jsonl => render_jsonl(record, frame),
    }
}

/// Register columns for an instruction line, e.g. `A=42 X=1BCC`.
fn fmt_regs_text(regs: &[DebugRegister]) -> String {
    regs.iter()
        .map(|r| {
            let digits = (r.width.max(4) as usize).div_ceil(4);
            format!("{}={:0digits$X}", r.name, r.value)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Registers as a JSON object, e.g. `{"A":"42","X":"1BCC"}`.
fn fmt_regs_json(regs: &[DebugRegister]) -> String {
    let fields: Vec<String> = regs
        .iter()
        .map(|r| {
            let digits = (r.width.max(4) as usize).div_ceil(4);
            format!("{}:\"{:0digits$X}\"", json_str(r.name), r.value)
        })
        .collect();
    format!("{{{}}}", fields.join(","))
}

/// An instruction-trace line for a CPU at an instruction boundary.
fn render_instr(
    format: TraceFormat,
    frame: u64,
    cycle: u64,
    cpu_index: usize,
    pc: u32,
    insn: &DisassembledInstruction,
    regs: Option<&[DebugRegister]>,
) -> String {
    let raw = &insn.bytes[..insn.byte_len.min(insn.bytes.len() as u8) as usize];
    let hex = raw
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ");
    let disasm = format!("{insn}");
    match format {
        TraceFormat::Text => {
            let mut line = format!(
                "frame {frame:<5} cyc {cycle:<10} cpu{cpu_index} pc={pc:04X}  {hex:<14} {disasm}"
            );
            if let Some(regs) = regs {
                line.push_str(&format!("  {}", fmt_regs_text(regs)));
            }
            line.push_str("  ; instr");
            line
        }
        TraceFormat::Jsonl => {
            let regs_json = match regs {
                Some(regs) => fmt_regs_json(regs),
                None => "null".to_string(),
            };
            format!(
                "{{\"frame\":{frame},\"cycle\":{cycle},\"cpu\":{cpu_index},\"pc\":\"{pc:X}\",\
                 \"stream\":\"instr\",\"bytes\":{},\"text\":{},\"regs\":{regs_json}}}",
                json_str(&hex.replace(' ', "")),
                json_str(&disasm),
            )
        }
    }
}

/// `cpuN` label for a source/cpu-index pair.
fn cpu_label(cpu_index: Option<usize>) -> String {
    match cpu_index {
        Some(i) => format!("cpu{i}"),
        None => "cpu-".to_string(),
    }
}

fn pc_col(pc: Option<u32>) -> String {
    match pc {
        Some(p) => format!("pc={p:04X}"),
        None => "pc=----".to_string(),
    }
}

/// Hex-format a value using its access width (2 hex digits per byte).
fn fmt_value(value: u32, width: u8) -> String {
    let digits = (width.max(1) as usize) * 2;
    format!("{value:0digits$X}")
}

/// The semantic body of an event, without the frame/cycle/cpu/pc columns
/// (e.g. `bank $C900=$01 [ROM Bank] banked ROM mapped at $0000-$8FFF`).
fn event_body(e: &DebugEvent) -> String {
    let mut body = e.kind.label().to_string();
    if let Some(addr) = e.addr {
        body.push_str(&format!(" ${addr:04X}"));
        if e.width > 0
            && let Some(v) = e.value
        {
            body.push_str(&format!("=${}", fmt_value(v, e.width)));
        }
    }
    if let Some(region) = e.region {
        body.push_str(&format!(" [{region}]"));
    }
    if let Some(device) = e.device {
        body.push_str(&format!(" ({device})"));
    }
    if let Some(detail) = e.detail {
        body.push_str(&format!(" {detail}"));
    }
    body
}

fn watch_kind_label(kind: WatchpointKind) -> &'static str {
    match kind {
        WatchpointKind::Read => "mem rd",
        WatchpointKind::Write => "mem wr",
    }
}

/// The semantic body of a watchpoint hit (e.g. `mem wr $87CF=$32 [sharedram]`).
fn watch_body(h: &WatchpointHit) -> String {
    let mut body = format!(
        "{} ${:04X}=${}",
        watch_kind_label(h.kind),
        h.addr,
        fmt_value(h.value, h.width)
    );
    if let Some(region) = h.region {
        body.push_str(&format!(" [{region}]"));
    }
    body
}

fn render_text(record: &Record, frame: u64) -> String {
    match record {
        Record::Event(e) => format!(
            "frame {frame:<5} cyc {:<10} {} {}  {}  ; event",
            e.cycle,
            cpu_label(e.cpu_index),
            pc_col(e.pc),
            event_body(e),
        ),
        Record::Watch(h) => format!(
            "frame {frame:<5} cyc {:<10} {} {}  {}  ; watch",
            h.cycle,
            cpu_label(Some(h.cpu_index)),
            pc_col(h.pc),
            watch_body(h),
        ),
    }
}

/// JSON-escape a string for embedding in a jsonl line.
pub(crate) fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `Some(hex)` → `"XXXX"`, `None` → `null`.
pub(crate) fn json_hex(v: Option<u32>) -> String {
    match v {
        Some(v) => format!("\"{v:X}\""),
        None => "null".to_string(),
    }
}

fn json_opt_str(s: Option<&str>) -> String {
    match s {
        Some(s) => json_str(s),
        None => "null".to_string(),
    }
}

fn render_jsonl(record: &Record, frame: u64) -> String {
    match record {
        Record::Event(e) => format!(
            "{{\"frame\":{frame},\"cycle\":{},\"cpu\":{},\"pc\":{},\"stream\":\"event\",\
             \"kind\":{},\"addr\":{},\"value\":{},\"width\":{},\"region\":{},\"device\":{},\"text\":{}}}",
            e.cycle,
            json_cpu(e.cpu_index, e.source),
            json_hex(e.pc),
            json_str(e.kind.label()),
            json_hex(e.addr),
            json_hex(e.value),
            e.width,
            json_opt_str(e.region),
            json_opt_str(e.device),
            json_str(&event_body(e)),
        ),
        Record::Watch(h) => format!(
            "{{\"frame\":{frame},\"cycle\":{},\"cpu\":{},\"pc\":{},\"stream\":\"watch\",\
             \"kind\":{},\"addr\":{},\"value\":{},\"width\":{},\"region\":{},\"device\":null,\"text\":{}}}",
            h.cycle,
            h.cpu_index,
            json_hex(h.pc),
            json_str(watch_kind_label(h.kind)),
            json_hex(Some(h.addr)),
            json_hex(Some(h.value)),
            h.width,
            json_opt_str(h.region),
            json_str(&watch_body(h)),
        ),
    }
}

/// CPU index for jsonl: prefer the event's explicit `cpu_index`, else the CPU
/// carried by the access source, else `null`.
fn json_cpu(cpu_index: Option<usize>, source: DebugAccessSource) -> String {
    let idx = cpu_index.or(match source {
        DebugAccessSource::Cpu(i) => Some(i),
        _ => None,
    });
    match idx {
        Some(i) => i.to_string(),
        None => "null".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phosphor_core::core::debug_trace::DebugEventKind;
    use phosphor_core::core::watchpoint::WatchpointPhase;

    #[test]
    fn watch_spec_kinds() {
        let r = parse_watch_spec("0:0x87cf:w").unwrap();
        assert_eq!(r.cpu, "0");
        assert_eq!(r.addr, 0x87CF);
        assert!(!r.read && r.write);

        let rw = parse_watch_spec("1:0x4000:rw").unwrap();
        assert_eq!(rw.cpu, "1");
        assert_eq!(rw.addr, 0x4000);
        assert!(rw.read && rw.write);

        // Bare numbers parse as decimal (matching the rest of the CLI).
        assert_eq!(parse_watch_spec("0:4000:r").unwrap().addr, 4000);

        // No condition field defaults to Always.
        assert_eq!(r.condition, WatchpointCondition::Always);

        assert!(parse_watch_spec("0:0x10").is_err()); // too few fields
        assert!(parse_watch_spec(":0x10:r").is_err()); // missing cpu
        assert!(parse_watch_spec("0:zz:r").is_err()); // bad addr
        assert!(parse_watch_spec("0:0x10:x").is_err()); // bad kind
        assert!(parse_watch_spec("0:0x10:w:junk").is_err()); // bad condition
        assert!(parse_watch_spec("0:0x10:w:=1:extra").is_err()); // too many fields
    }

    fn names2() -> Vec<String> {
        vec!["Z80 Main".to_string(), "Z80 Sub".to_string()]
    }

    fn hit(cpu_index: usize, addr: u32, kind: WatchpointKind) -> WatchpointHit {
        WatchpointHit {
            cpu_index,
            source: DebugAccessSource::Cpu(cpu_index),
            cycle: 0,
            pc: None,
            addr,
            kind,
            phase: WatchpointPhase::Before,
            value: 0,
            width: 1,
            region: None,
            device: None,
            dropped_after: 0,
        }
    }

    fn spec(cpu: &str, addr: u32, kind: &str) -> WatchSpec {
        parse_watch_spec(&format!("{cpu}:{addr}:{kind}")).unwrap()
    }

    /// `phosphor-emulator-gcny`, the sharpest form: a CPU index that cannot
    /// exist used to be accepted, arm nothing, and exit 0 with no output.
    ///
    /// The check moved from parse time to resolve time, where the machine's
    /// real CPU roster is known — which is also what lets a *name* work.
    #[test]
    fn a_watch_on_a_cpu_that_does_not_exist_is_an_error() {
        let names = names2();

        let err = resolve_watch(&spec("9", 0xD001, "w"), &names).unwrap_err();
        assert!(
            err.contains("out of range") && err.contains("D001"),
            "the error names the bad index and the spec it came from: {err}"
        );

        let err = resolve_watch(&spec("nosuch", 0xD001, "w"), &names).unwrap_err();
        assert!(err.contains("unknown cpu"), "{err}");

        // In-range index and CPU name both resolve, and to the same CPU.
        assert_eq!(resolve_watch(&spec("1", 0x10, "w"), &names).unwrap().cpu, 1);
        assert_eq!(
            resolve_watch(&spec("z80 sub", 0x10, "w"), &names)
                .unwrap()
                .cpu,
            1
        );
    }

    /// The form that actually bit: an in-range but wrong CPU index. Nothing can
    /// reject that up front — the fix is that a watch which fired zero times
    /// says so, and says which CPUs exist.
    ///
    /// Measured on xevious, where `$D001` is written by CPU 1 and a `0:` watch
    /// is silent over 1801 frames.
    #[test]
    fn a_watch_that_never_fires_reports_zero_hits_and_names_the_cpus() {
        let names = names2();
        let watches = vec![
            resolve_watch(&spec("0", 0xD001, "w"), &names).unwrap(),
            resolve_watch(&spec("1", 0xD001, "w"), &names).unwrap(),
        ];
        let mut tally = WatchTally::new(&watches);

        // Only CPU 1 ever writes it.
        tally.note(&watches, &hit(1, 0xD001, WatchpointKind::Write));
        tally.note(&watches, &hit(1, 0xD001, WatchpointKind::Write));

        let lines = watch_summary(&watches, &tally, &names);
        assert_eq!(lines.len(), 2, "one line per watched kind: {lines:?}");

        assert!(
            lines[0].contains("0 hit(s)") && lines[0].contains("machine has 2 CPU(s)"),
            "a zero-hit watch reports the count AND the roster: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("1=Z80 Sub"),
            "the roster names the CPU that would have worked: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("2 hit(s)") && !lines[1].contains("machine has"),
            "a watch that fired reports its count and no roster: {}",
            lines[1]
        );
    }

    /// A word access is counted for every watched byte it covers, though the
    /// hit carries the address it started at (phosphor-emulator-tcia).
    #[test]
    fn a_word_hit_counts_for_the_odd_byte_it_covers() {
        let names = names2();
        let watches: Vec<ResolvedWatch> = [0x40_0011, 0x40_0012, 0x40_0013]
            .iter()
            .map(|&a| resolve_watch(&spec("0", a, "w"), &names).unwrap())
            .collect();
        let mut tally = WatchTally::new(&watches);
        tally.note(
            &watches,
            &WatchpointHit {
                width: 2,
                ..hit(0, 0x40_0012, WatchpointKind::Write)
            },
        );
        assert_eq!(tally.writes, [0, 1, 1]);
    }

    /// Hits the queue dropped are counted from `dropped_after`, and the summary
    /// says the counts are lower bounds. Without that line a watch whose hits
    /// were all dropped reads "0 hit(s)", which says the address was never
    /// touched (phosphor-emulator-ghrs).
    #[test]
    fn dropped_hits_are_counted_and_make_the_counts_lower_bounds() {
        let names = names2();
        let watches = vec![resolve_watch(&spec("0", 0x10, "w"), &names).unwrap()];
        let mut tally = WatchTally::new(&watches);
        tally.note(&watches, &hit(0, 0x10, WatchpointKind::Write));
        let lines = watch_summary(&watches, &tally, &names);
        assert_eq!(lines.len(), 1, "nothing dropped, no warning: {lines:?}");

        let mut last = hit(0, 0x10, WatchpointKind::Write);
        last.dropped_after = 7;
        tally.note(&watches, &last);
        assert_eq!(tally.dropped, 7);
        let lines = watch_summary(&watches, &tally, &names);
        assert!(lines[0].contains("2 hit(s)"), "{lines:?}");
        assert!(
            lines.last().unwrap().contains("7 more hit(s)")
                && lines.last().unwrap().contains("lower bound"),
            "the loss is stated: {lines:?}"
        );
    }

    /// A hit is attributed only to the spec that asked for that CPU, address
    /// and kind — otherwise the summary would launder a hit on one CPU into
    /// evidence for a watch on another, which is the very confusion this is
    /// meant to end.
    #[test]
    fn hits_are_attributed_only_to_the_spec_that_asked_for_them() {
        let names = names2();
        let watches = vec![
            resolve_watch(&spec("0", 0x10, "w"), &names).unwrap(),
            resolve_watch(&spec("1", 0x10, "w"), &names).unwrap(),
            resolve_watch(&spec("0", 0x20, "w"), &names).unwrap(),
            resolve_watch(&spec("0", 0x10, "r"), &names).unwrap(),
        ];
        let mut tally = WatchTally::new(&watches);
        tally.note(&watches, &hit(0, 0x10, WatchpointKind::Write));

        assert_eq!(tally.writes[0], 1, "the matching spec counted it");
        assert_eq!(tally.writes[1], 0, "not the one on another cpu");
        assert_eq!(tally.writes[2], 0, "not the one on another address");
        assert_eq!(tally.reads[3], 0, "not the one on the other kind");
    }

    #[test]
    fn watch_spec_conditions() {
        // Condition operands are hex (no 0x needed).
        assert_eq!(
            parse_watch_spec("0:0x4000:w:=4E5F").unwrap().condition,
            WatchpointCondition::Equals(0x4E5F)
        );
        assert_eq!(
            parse_watch_spec("0:0x20:w:&F0=50").unwrap().condition,
            WatchpointCondition::Bits {
                mask: 0xF0,
                expected: 0x50
            }
        );
        assert_eq!(
            parse_watch_spec("1:0x20:w:chg").unwrap().condition,
            WatchpointCondition::Changed
        );
        // Direct parse_condition coverage.
        assert_eq!(
            parse_condition("=0x1f").unwrap(),
            WatchpointCondition::Equals(0x1F)
        );
        assert!(parse_condition("&F0").is_err()); // missing =EXPECTED
        assert!(parse_condition("=zz").is_err()); // bad hex
        assert!(parse_condition("nope").is_err());
    }

    #[test]
    fn event_kinds_all_and_list() {
        assert!(parse_event_kinds("all").unwrap().is_unfiltered());
        let f = parse_event_kinds("devwrite, bank ,watchdog").unwrap();
        assert!(f.accepts_kind(DebugEventKind::DeviceWrite));
        assert!(f.accepts_kind(DebugEventKind::BankSwitch));
        assert!(!f.accepts_kind(DebugEventKind::MemoryRead));
        assert!(parse_event_kinds("nope").is_err());
        // The empty-list error names the flag the user actually typed.
        let err = parse_event_kinds("").unwrap_err();
        assert!(err.contains("--events was empty"), "{err}");
    }

    #[test]
    fn text_render_event_and_watch() {
        let e = DebugEvent {
            addr: Some(0xC900),
            value: Some(0x01),
            width: 1,
            cpu_index: Some(0),
            pc: Some(0x1BCC),
            region: Some("sharedram"),
            ..DebugEvent::new(
                12_694_000,
                DebugAccessSource::Cpu(0),
                DebugEventKind::BankSwitch,
            )
        };
        let line = render_text(&Record::Event(e), 3100);
        assert!(line.contains("frame 3100"), "{line}");
        assert!(line.contains("cpu0"), "{line}");
        assert!(line.contains("pc=1BCC"), "{line}");
        assert!(line.contains("$C900=$01"), "{line}");
        assert!(line.contains("[sharedram]"), "{line}");
        assert!(line.trim_end().ends_with("; event"), "{line}");

        let h = WatchpointHit {
            cpu_index: 0,
            source: DebugAccessSource::Cpu(0),
            cycle: 12_694_104,
            pc: Some(0x0066),
            addr: 0x87CF,
            kind: WatchpointKind::Write,
            phase: WatchpointPhase::Before,
            value: 0x32,
            width: 1,
            region: Some("sharedram"),
            device: None,
            dropped_after: 0,
        };
        let line = render_text(&Record::Watch(h), 3100);
        assert!(line.contains("mem wr $87CF=$32 [sharedram]"), "{line}");
        assert!(line.trim_end().ends_with("; watch"), "{line}");
    }

    #[test]
    fn jsonl_render_has_structured_fields() {
        let h = WatchpointHit {
            cpu_index: 1,
            source: DebugAccessSource::Cpu(1),
            cycle: 500,
            pc: None,
            addr: 0x4E5F,
            kind: WatchpointKind::Write,
            phase: WatchpointPhase::Before,
            value: 0xAB,
            width: 1,
            region: None,
            device: None,
            dropped_after: 0,
        };
        let line = render_jsonl(&Record::Watch(h), 2);
        assert!(line.contains("\"frame\":2"), "{line}");
        assert!(line.contains("\"cycle\":500"), "{line}");
        assert!(line.contains("\"cpu\":1"), "{line}");
        assert!(line.contains("\"pc\":null"), "{line}");
        assert!(line.contains("\"addr\":\"4E5F\""), "{line}");
        assert!(line.contains("\"value\":\"AB\""), "{line}");
        assert!(line.contains("\"stream\":\"watch\""), "{line}");
        assert!(line.contains("\"region\":null"), "{line}");
        // Well-formed enough to not contain a dangling brace/quote.
        assert!(line.starts_with('{') && line.ends_with('}'), "{line}");
    }

    #[test]
    fn width_widens_value_hex() {
        assert_eq!(fmt_value(0x1234_5678, 4), "12345678");
        assert_eq!(fmt_value(0x05, 1), "05");
        assert_eq!(fmt_value(0x05, 0), "05"); // width 0 treated as 1
    }

    #[test]
    fn bad_observer_and_range_args_rejected() {
        // No observer requested.
        assert!(
            run_trace(TraceOptions {
                frames: 1,
                ..TraceOptions::new("joust", ".")
            })
            .is_err()
        );
        // from-frame past frames (fails before any boot / ROM load).
        assert!(
            run_trace(TraceOptions {
                frames: 10,
                from_frame: 20,
                events: Some("all"),
                ..TraceOptions::new("joust", ".")
            })
            .is_err()
        );
    }

    #[test]
    fn cpu_specs_parse_tokens_and_regs() {
        let s = parse_cpu_specs("0, main:regs ,1").unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].token, "0");
        assert!(!s[0].regs);
        assert_eq!(s[1].token, "main");
        assert!(s[1].regs);
        assert_eq!(s[2].token, "1");
        assert!(!s[2].regs);

        assert!(parse_cpu_specs("").is_err());
        assert!(parse_cpu_specs(":regs").is_err()); // empty token
    }

    #[test]
    fn break_specs_parse_cpu_and_addr() {
        let s = parse_break_specs("0:0xF000, main:4096").unwrap();
        assert_eq!(s[0], ("0".to_string(), 0xF000));
        assert_eq!(s[1], ("main".to_string(), 4096)); // bare = decimal

        assert!(parse_break_specs("0xF000").is_err()); // no colon
        assert!(parse_break_specs("0:zz").is_err()); // bad addr
        assert!(parse_break_specs("").is_err());
    }

    #[test]
    fn dip_specs_parse_named_options_and_bank_bytes() {
        let s = parse_dip_specs("Coinage=Free Play, Lives=5").unwrap();
        assert_eq!(
            s[0],
            DipSpec::Option {
                name: "Coinage".into(),
                choice: "Free Play".into(), // a choice label may contain spaces
            }
        );
        assert_eq!(
            s[1],
            DipSpec::Option {
                name: "Lives".into(),
                choice: "5".into(),
            }
        );

        // `bank<N>=` is the numeric escape; the value parses hex or decimal.
        assert_eq!(
            parse_dip_specs("bank1=0x00").unwrap(),
            vec![DipSpec::Bank { bank: 1, value: 0 }]
        );
        assert_eq!(
            parse_dip_specs("bank0=243").unwrap(),
            vec![DipSpec::Bank {
                bank: 0,
                value: 0xF3
            }]
        );

        // An option whose name merely starts with "bank" is still an option:
        // only `bank` + digits takes the numeric path.
        assert!(matches!(
            parse_dip_specs("bank switching=On").unwrap()[0],
            DipSpec::Option { .. }
        ));
    }

    #[test]
    fn dip_specs_reject_malformed_entries() {
        assert!(parse_dip_specs("Coinage").is_err()); // no =choice
        assert!(parse_dip_specs("=Free Play").is_err()); // empty option
        assert!(parse_dip_specs("Coinage=").is_err()); // empty choice
        // `bank9x` is not `bank`+digits, so it is read as an option name and
        // fails later, at lookup — not here.
        assert!(matches!(
            parse_dip_specs("bank9x=1").unwrap()[0],
            DipSpec::Option { .. }
        ));
        assert!(parse_dip_specs("bank0=0x100").is_err()); // wider than a byte
        assert!(parse_dip_specs("bank0=zz").is_err()); // bad value
        assert!(parse_dip_specs("").is_err());
    }

    #[test]
    fn press_specs_parse_control_frame_hold() {
        let s = parse_press_specs("fire1@120, coin@60:16").unwrap();
        assert_eq!(s[0].control, "fire1");
        assert_eq!(s[0].at, 120);
        assert_eq!(s[0].hold, 8); // default hold
        assert_eq!(s[1].control, "coin");
        assert_eq!(s[1].at, 60);
        assert_eq!(s[1].hold, 16);

        assert!(parse_press_specs("fire1").is_err()); // no @frame
        assert!(parse_press_specs("fire1@zz").is_err()); // bad frame
        assert!(parse_press_specs("fire1@10:zz").is_err()); // bad hold
        assert!(parse_press_specs("@10").is_err()); // empty control
        assert!(parse_press_specs("").is_err());
    }

    #[test]
    fn motion_specs_parse_control_frame_span_and_delta() {
        let s = parse_motion_specs("p1_trackball_x@120, spinner@60:30, ball@10:5=-2.5").unwrap();
        assert_eq!(s[0].control, "p1_trackball_x");
        assert_eq!((s[0].at, s[0].frames, s[0].delta), (120, 1, 1.0)); // defaults
        assert_eq!((s[1].at, s[1].frames, s[1].delta), (60, 30, 1.0));
        assert_eq!((s[2].at, s[2].frames, s[2].delta), (10, 5, -2.5)); // negative delta

        assert!(parse_motion_specs("ball").is_err()); // no @frame
        assert!(parse_motion_specs("ball@zz").is_err()); // bad frame
        assert!(parse_motion_specs("ball@10:zz").is_err()); // bad frames
        assert!(parse_motion_specs("ball@10:5=zz").is_err()); // bad delta
        assert!(parse_motion_specs("@10").is_err()); // empty control
        assert!(parse_motion_specs("").is_err());
    }

    #[test]
    fn resolve_cpu_token_by_index_and_name() {
        let names = vec!["M6809 Main".to_string(), "M6800 Sound".to_string()];
        assert_eq!(resolve_cpu_token("0", &names).unwrap(), 0);
        assert_eq!(resolve_cpu_token("1", &names).unwrap(), 1);
        // Case-insensitive name match.
        assert_eq!(resolve_cpu_token("m6800 sound", &names).unwrap(), 1);
        assert!(resolve_cpu_token("2", &names).is_err()); // out of range
        assert!(resolve_cpu_token("nope", &names).is_err()); // unknown name
    }

    #[test]
    fn instr_render_text_and_jsonl() {
        let mut bytes = [0u8; 10];
        bytes[0] = 0x86;
        bytes[1] = 0x42;
        let insn = DisassembledInstruction {
            mnemonic: "LDA",
            operands: "#$42".to_string(),
            byte_len: 2,
            bytes,
            target_addr: None,
        };
        let regs = [
            DebugRegister {
                name: "A",
                value: 0x42,
                width: 8,
            },
            DebugRegister {
                name: "X",
                value: 0x1BCC,
                width: 16,
            },
        ];

        let text = render_instr(TraceFormat::Text, 5, 100, 0, 0x1000, &insn, Some(&regs));
        assert!(text.contains("frame 5"), "{text}");
        assert!(text.contains("cpu0 pc=1000"), "{text}");
        assert!(text.contains("86 42"), "{text}");
        assert!(text.contains("LDA"), "{text}");
        assert!(text.contains("#$42"), "{text}");
        assert!(text.contains("A=42"), "{text}");
        assert!(text.contains("X=1BCC"), "{text}");
        assert!(text.trim_end().ends_with("; instr"), "{text}");

        let json = render_instr(TraceFormat::Jsonl, 5, 100, 0, 0x1000, &insn, None);
        assert!(json.contains("\"stream\":\"instr\""), "{json}");
        assert!(json.contains("\"pc\":\"1000\""), "{json}");
        assert!(json.contains("\"bytes\":\"8642\""), "{json}");
        assert!(json.contains("\"regs\":null"), "{json}");
        assert!(json.starts_with('{') && json.ends_with('}'), "{json}");
    }

    #[test]
    fn hang_render_text_and_jsonl() {
        // Mirrors the Dig Dug report: cpu0 stuck at 0x1BCC (B=08), $1BC8..$1BD0.
        let report = HangReport {
            cpu_index: 0,
            pc: 0x1BCC,
            window_lo: 0x1BC8,
            window_hi: 0x1BD0,
            frames_stuck: 120,
        };
        let regs = [DebugRegister {
            name: "B",
            value: 0x08,
            width: 8,
        }];
        let ctx = ["wdog", "bank $C900=$01 [ROM Bank]"];

        let text = render_hang(&report, &regs, &ctx, 3100, TraceFormat::Text);
        assert!(text.contains("HANG: cpu0"), "{text}");
        assert!(text.contains("$1BC8..$1BD0"), "{text}");
        assert!(text.contains("for 120 frames"), "{text}");
        assert!(text.contains("pc=1BCC"), "{text}");
        assert!(text.contains("B=08"), "{text}");
        assert!(text.contains("context: wdog | bank $C900=$01"), "{text}");

        let json = render_hang(&report, &regs, &ctx, 3100, TraceFormat::Jsonl);
        assert!(json.contains("\"stream\":\"hang\""), "{json}");
        assert!(json.contains("\"cpu\":0"), "{json}");
        assert!(json.contains("\"pc\":\"1BCC\""), "{json}");
        assert!(json.contains("\"window_lo\":\"1BC8\""), "{json}");
        assert!(json.contains("\"window_hi\":\"1BD0\""), "{json}");
        assert!(json.contains("\"frames_stuck\":120"), "{json}");
        assert!(json.contains("\"context\":["), "{json}");
        assert!(json.starts_with('{') && json.ends_with('}'), "{json}");
    }

    // ---- ROM-gated end-to-end boot test (skips when ROMs are absent) --------

    // The ROM-dir convention lives in phosphor-harness so this and the
    // phosphor-script end-to-end test share one copy.
    use phosphor_harness::roms_dir;

    /// Extract the `"cycle":N` from a jsonl line (test helper).
    fn cycle_of(line: &str) -> u64 {
        let after = line.split("\"cycle\":").nth(1).expect("cycle field");
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse().expect("cycle number")
    }

    #[test]
    fn joust_headless_trace_emits_bank_and_device_events_in_cycle_order() {
        let Some(roms) = roms_dir() else {
            eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
            return;
        };
        let path = roms.to_str().unwrap();

        let out = run_trace(TraceOptions {
            frames: 120,
            events: Some("bank,devwrite"),
            format: TraceFormat::Jsonl,
            ..TraceOptions::new("joust", path)
        })
        .expect("trace run");

        let lines: Vec<&str> = out.lines().collect();
        assert!(!lines.is_empty(), "expected some events");

        // Joust maps its banked ROM via a bank-switch on the 0xC900 latch and
        // programs its PIAs via device writes — both must appear.
        assert!(
            lines.iter().any(|l| l.contains("\"kind\":\"bank\"")),
            "expected a bank-switch event:\n{out}"
        );
        assert!(
            lines.iter().any(|l| l.contains("\"kind\":\"dev wr\"")),
            "expected a device-write event:\n{out}"
        );

        // Records are emitted cycle-sorted.
        let cycles: Vec<u64> = lines.iter().map(|l| cycle_of(l)).collect();
        assert!(
            cycles.windows(2).all(|w| w[0] <= w[1]),
            "events must be cycle-sorted: {cycles:?}"
        );
    }

    #[test]
    fn joust_headless_watch_hits_bank_latch() {
        let Some(roms) = roms_dir() else {
            eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
            return;
        };
        let path = roms.to_str().unwrap();

        // The 0xC900 bank latch is written during boot; a write watchpoint on
        // it must fire at least once.
        let out = cycle_trace_to_string(
            "watch_c900",
            TraceOptions {
                frames: 30,
                watch: Some("0:0xC900:w"),
                ..TraceOptions::new("joust", path)
            },
        );

        assert!(
            out.lines()
                .any(|l| l.contains("$C900") && l.trim_end().ends_with("; watch")),
            "expected a watchpoint hit on $C900:\n{out}"
        );
    }

    /// A dense watch delivers every hit. Q*Bert's Qubes reads its frame counter
    /// at `$06FE` in a spin loop, hundreds of times a frame; draining once a
    /// frame from a 64-entry queue capped this at 64 per frame and dropped the
    /// rest without a word (phosphor-emulator-ghrs).
    #[test]
    fn a_watch_busier_than_the_hit_queue_loses_nothing() {
        let Some(roms) = roms_dir() else {
            eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
            return;
        };
        let path = roms.to_str().unwrap();
        const FRAMES: usize = 3;

        let p = std::env::temp_dir().join("phosphor_trace_watch_busy.txt");
        match run_trace(TraceOptions {
            frames: 100 + FRAMES,
            from_frame: 100,
            watch: Some("0:0x6fe:r"),
            out: Some(&p),
            ..TraceOptions::new("qbertsqubes", path)
        }) {
            Ok(_) => {}
            Err(e) if e.contains("ROM") || e.contains("rom") => {
                eprintln!("skipping: {e}");
                return;
            }
            Err(e) => panic!("trace run: {e}"),
        }
        let out = std::fs::read_to_string(&p).expect("read trace file");
        let _ = std::fs::remove_file(&p);

        let hits = out.lines().filter(|l| l.contains("$06FE")).count();
        assert!(
            hits > 64 * FRAMES * 4,
            "every spin-loop read arrives, far more than 64 a frame: {hits}"
        );
    }

    #[test]
    fn joust_conditional_watch_fires_only_on_matching_value() {
        let Some(roms) = roms_dir() else {
            return;
        };
        let path = roms.to_str().unwrap();

        // During boot the C900 bank latch takes 0x01 then 0x00. An Equals(0x01)
        // condition must fire on the 0x01 write and NOT on the 0x00 write.
        let out = cycle_trace_to_string(
            "watch_c900_eq01",
            TraceOptions {
                frames: 30,
                watch: Some("0:0xC900:w:=01"),
                ..TraceOptions::new("joust", path)
            },
        );

        let hits: Vec<&str> = out.lines().filter(|l| l.contains("$C900")).collect();
        assert!(!hits.is_empty(), "the =01 write should fire:\n{out}");
        assert!(
            hits.iter().all(|l| l.contains("$C900=$01")),
            "only the =01 write may fire, not =00:\n{out}"
        );
    }

    #[test]
    fn joust_hang_detection_flags_idle_sound_cpu() {
        let Some(roms) = roms_dir() else {
            return;
        };
        let path = roms.to_str().unwrap();

        // End-to-end: joust's M6800 sound CPU (cpu1) sits in a tight wait loop
        // at $F7F8 from boot, so the 120-frame detector reports it — a real,
        // deterministic detection (and a demonstration of the PC-sampling
        // limitation: an idle wait loop reads the same as a hang). --hang
        // alone is a valid observer, and --stop-on-hang halts at the report.
        let out = run_trace(TraceOptions {
            frames: 200,
            hang: true,
            stop_on_hang: true,
            ..TraceOptions::new("joust", path)
        })
        .expect("trace run");

        let hang: Vec<&str> = out.lines().filter(|l| l.contains("=== HANG")).collect();
        assert_eq!(hang.len(), 1, "expected exactly one hang report:\n{out}");
        let line = hang[0];
        assert!(line.contains("cpu1"), "sound CPU should be flagged: {line}");
        assert!(line.contains("pc=F7F8"), "idle loop PC: {line}");
        assert!(line.contains("for 120 frames"), "threshold: {line}");
        assert!(line.contains("SP="), "register columns present: {line}");
    }

    #[test]
    fn from_frame_suppresses_pre_seek_output() {
        let Some(roms) = roms_dir() else {
            return;
        };
        let path = roms.to_str().unwrap();

        // Watching the bank latch, restricting to frames [110, 111): the boot
        // writes at frame 0 must be suppressed, so no record has frame < 110.
        let out = run_trace(TraceOptions {
            frames: 111,
            from_frame: 110,
            events: Some("all"),
            format: TraceFormat::Jsonl,
            ..TraceOptions::new("joust", path)
        })
        .expect("trace run");

        for line in out.lines() {
            let after = line.split("\"frame\":").nth(1).expect("frame field");
            let f: u64 = after
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .unwrap();
            assert!(f >= 110, "frame {f} leaked before the seek point:\n{line}");
        }
    }

    // ---- ROM-gated cycle-loop (instruction trace) tests ---------------------

    /// Run a cycle-loop trace to a temp file and return its contents (the cycle
    /// loop streams to a writer, so tests read the file it wrote).
    fn cycle_trace_to_string(tag: &str, opts: TraceOptions<'_>) -> String {
        let p = std::env::temp_dir().join(format!("phosphor_trace_{tag}.txt"));
        run_trace(TraceOptions {
            out: Some(&p),
            ..opts
        })
        .expect("cycle trace run");
        let s = std::fs::read_to_string(&p).expect("read trace file");
        let _ = std::fs::remove_file(&p);
        s
    }

    /// Parse `pc=XXXX` out of a text instruction line.
    fn instr_pc(line: &str) -> u32 {
        let after = line.split("pc=").nth(1).expect("pc field");
        let hex: String = after
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        u32::from_str_radix(&hex, 16).expect("pc hex")
    }

    #[test]
    fn joust_instruction_trace_pc_monotonic_over_reset_block() {
        let Some(roms) = roms_dir() else {
            eprintln!("skipping: no ROM dir");
            return;
        };
        let out = cycle_trace_to_string(
            "mono",
            TraceOptions {
                frames: 1,
                cpu: Some("0"),
                ..TraceOptions::new("joust", roms.to_str().unwrap())
            },
        );

        let lines: Vec<&str> = out.lines().collect();
        assert!(lines.len() > 6, "expected an instruction stream:\n{out}");
        for l in &lines {
            assert!(l.trim_end().ends_with("; instr"), "not an instr line: {l}");
        }
        // The 6809 reset sequence is straight-line: PC strictly increases over
        // the first handful of instructions (before the first branch/loop).
        let pcs: Vec<u32> = lines.iter().take(6).map(|l| instr_pc(l)).collect();
        assert!(
            pcs.windows(2).all(|w| w[0] < w[1]),
            "reset block PCs must strictly increase: {pcs:04X?}"
        );
    }

    #[test]
    fn joust_break_pc_stops_on_target() {
        let Some(roms) = roms_dir() else {
            return;
        };
        let out = cycle_trace_to_string(
            "brk",
            TraceOptions {
                frames: 1,
                cpu: Some("0"),
                break_pc: Some("0:0xF02B"),
                ..TraceOptions::new("joust", roms.to_str().unwrap())
            },
        );
        let last = out.lines().last().expect("at least one line");
        assert_eq!(
            instr_pc(last),
            0xF02B,
            "run must stop on the break PC:\n{out}"
        );
        // The target appears exactly once (we stop the first time we reach it).
        assert_eq!(
            out.lines().filter(|l| instr_pc(l) == 0xF02B).count(),
            1,
            "break target should appear once:\n{out}"
        );
    }

    #[test]
    fn joust_regs_columns_present_with_regs_suffix() {
        let Some(roms) = roms_dir() else {
            return;
        };
        let out = cycle_trace_to_string(
            "regs",
            TraceOptions {
                frames: 1,
                cpu: Some("0:regs"),
                break_pc: Some("0:0xF031"),
                ..TraceOptions::new("joust", roms.to_str().unwrap())
            },
        );
        assert!(
            out.lines().all(|l| l.contains("A=") && l.contains("CC=")),
            "every :regs line carries register columns:\n{out}"
        );
    }

    #[test]
    fn joust_multi_cpu_trace_labels_both_cpus() {
        let Some(roms) = roms_dir() else {
            return;
        };
        let out = cycle_trace_to_string(
            "multi",
            TraceOptions {
                frames: 1,
                cpu: Some("0,1"),
                ..TraceOptions::new("joust", roms.to_str().unwrap())
            },
        );
        assert!(
            out.lines().any(|l| l.contains("cpu0")),
            "expected cpu0 lines"
        );
        assert!(
            out.lines().any(|l| l.contains("cpu1")),
            "expected cpu1 lines"
        );
    }

    #[test]
    fn joust_cycle_loop_from_frame_suppresses_pre_seek() {
        let Some(roms) = roms_dir() else {
            return;
        };
        // Instruction trace over frames [2, 3): every line's frame must be >= 2.
        let out = cycle_trace_to_string(
            "seek",
            TraceOptions {
                frames: 3,
                from_frame: 2,
                cpu: Some("0"),
                format: TraceFormat::Jsonl,
                ..TraceOptions::new("joust", roms.to_str().unwrap())
            },
        );
        assert!(!out.is_empty(), "expected instructions in the window");
        for line in out.lines() {
            let after = line.split("\"frame\":").nth(1).expect("frame field");
            let f: u64 = after
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .unwrap();
            assert!(f >= 2, "frame {f} leaked before the seek point:\n{line}");
        }
    }

    // The cycle loop's half of the scheduled-input fix (it must drive
    // `apply_scheduled_input`/`advance_frame` itself, since it never calls
    // `Harness::run_frame`) is pinned on the harness API in
    // `phosphor-script`'s `cycle_stepped_driving_applies_the_same_scheduled_input_as_run_frame`.
    // It is not asserted here: joust does not react to a coin inside a short
    // observed window even through the working frame-loop path, so a test
    // built on it would pass whether or not the loop applies the press.

    // ---- Render-once machines: the debugger's frozen-picture guard ---------

    /// Render the machine's current picture as RGB24 (what the frontend shows).
    fn snapshot(machine: &mut dyn FrontendMachine) -> Vec<u8> {
        let (w, h) = machine.display_size();
        let mut buf = vec![0u8; w as usize * h as usize * 3];
        machine.render_frame(&mut buf);
        buf
    }

    /// Machines that render once per frame used to repaint only inside
    /// `run_frame`. The debugger advances a machine with `debug_tick()` and
    /// never calls `run_frame`, so it showed a frozen picture. Driving one
    /// frame purely with `debug_tick` must reach the same image `run_frame`
    /// produces.
    #[test]
    fn debug_tick_advances_picture_like_run_frame() {
        let Some(roms) = roms_dir() else {
            eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
            return;
        };
        let path = roms.to_str().unwrap();
        // Compare across a span rather than a single frame: attract screens hold
        // a still image for long stretches, and a static comparison would pass
        // even with the bug present. The per-machine warmup is the earliest
        // frame each game's attract sequence is actually animating (measured
        // with `frameshot` + `imgdiff`), keeping the run short.
        const ADVANCE: usize = 30;
        let cases = [
            ("galaga", 60usize),
            ("xevious", 60),
            ("digdug", 60),
            ("burgertime", 800),
            ("qbert", 200),
            ("satanshollow", 200),
        ];

        for (machine, warmup) in cases {
            let mut reference =
                Harness::build(machine, path, None, None, None, &[], &[]).expect("boot");
            for _ in 0..warmup {
                reference.run_frame();
            }
            let before = snapshot(reference.machine_mut());
            for _ in 0..ADVANCE {
                reference.run_frame();
            }
            let after = snapshot(reference.machine_mut());

            // Guard the guard: if the picture never changes over the span, the
            // comparison below would pass even with the bug present.
            assert_ne!(
                before,
                after,
                "{machine}: picture is static over frames {warmup}..{}; pick an \
                 animated span so this test can detect a frozen image",
                warmup + ADVANCE
            );

            let mut subject =
                Harness::build(machine, path, None, None, None, &[], &[]).expect("boot");
            for _ in 0..warmup {
                subject.run_frame();
            }
            // Advance the same span using only the debugger's path.
            let cycles = subject.machine_mut().cycles_per_frame();
            for _ in 0..ADVANCE {
                for _ in 0..cycles {
                    subject.machine_mut().debug_tick();
                }
            }

            assert_eq!(
                snapshot(subject.machine_mut()),
                after,
                "{machine}: debug_tick must refresh the displayed picture like run_frame"
            );
        }
    }
}
