//! `DebugSession`: a booted machine plus read-first inspection accessors.
//!
//! Wraps the shared [`phosphor_harness::Harness`] (boot + frame stepping) and
//! layers on the read-only "observe + drive" surface the Rhai bindings expose:
//! memory read, CPU pc/regs, disassemble, `run_frames`/`step`, inputs by stable
//! name, and screenshot-to-PNG. This is the only genuinely new code in v1;
//! everything above it is binding.
//!
//! Every accessor routes through the machine's existing debug traits, exactly
//! as the `disasm trace` cycle loop and the frontend's `debug_ui` already do:
//! reads go through [`MachineDebug::debug_bus`](phosphor_core::core::machine::MachineDebug::debug_bus)
//! → [`BusDebug::read`](phosphor_core::core::debug::BusDebug::read);
//! `pc`/`regs`/`disasm` go through
//! [`BusDebug::cpus`](phosphor_core::core::debug::BusDebug::cpus) →
//! [`DebugCpu`](phosphor_core::core::debug::DebugCpu)/[`Debuggable`](phosphor_core::core::debug::Debuggable).
//! Machines without debug support yield
//! `None`/empty, so scripts can check.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use phosphor_core::core::address_space::{DebugRead, DebugRegion};
use phosphor_core::core::debug::{DebugException, ExceptionKind};
use phosphor_core::core::debug_hang::{HangDetector, HangReport};
use phosphor_core::core::debug_trace::DebugEvent;
use phosphor_core::core::machine::{
    DipSwitchBank, FrontendMachine, InputEvent, InputId, Orientation,
};
use phosphor_core::core::watchpoint::{WatchpointCondition, WatchpointHit, WatchpointKind};
use phosphor_harness::Harness;
use phosphor_harness::movie::Movie;
use phosphor_symbols::{Symbols, number};

use crate::chunks::ChunkMap;

/// A booted machine plus the read-first inspection state layered on top of it.
pub struct DebugSession {
    harness: Harness,
    /// `stable_name` → `InputId`, indexed once from `input_controls()` so
    /// scripts can drive controls by their stable string name.
    input_ids: HashMap<String, InputId>,
    /// Reused RGB24 render buffer (`w * h * 3`), so repeated `screenshot`s
    /// don't reallocate.
    fb: Vec<u8>,
    /// Watchpoint hits drained from the machine after each frame/step, kept
    /// here so a whole run's worth survives the 64-entry machine-side queue.
    hits: Vec<WatchpointHit>,
    /// Bus events drained from the machine's trace ring after each frame/step,
    /// so a whole run survives the ring's finite capacity.
    events: Vec<DebugEvent>,
    /// Accumulated audio, `Some` once a script calls `capture_audio`. The ring
    /// is drained every frame either way; this decides whether to keep it.
    audio: Option<Vec<i16>>,
    /// Each CPU's exception count when last polled (see
    /// [`drain_exceptions`](Self::drain_exceptions)).
    exceptions_seen: Vec<u64>,
    /// Exceptions noticed since boot, most recent last, drained from the CPUs
    /// after every frame/step so a burst survives the CPUs' own finite record.
    exceptions: Vec<SeenException>,
    /// Per-frame PC-sampling hang detector, `Some` once a script enables it.
    hang: Option<HangDetector>,
    /// Hang reports collected while running frames.
    hang_reports: Vec<HangReport>,
    /// When true, every method except the pure reads is refused (see
    /// [`set_locked`](Self::set_locked)).
    locked: bool,
    /// Cycles run into the frame now under way by [`SessionMut::step`]; 0 on
    /// a frame boundary. Counted here because a machine has no generic way
    /// to say where in a frame its clock is.
    frame_tick: u64,
    /// Symbols from the game's ELF files, for address arguments written as
    /// names; empty until [`load_elf`](Self::load_elf).
    symbols: Symbols,
}

/// A point on the timeline, taken by [`DebugSession::snapshot`] and returned
/// to by [`SessionMut::restore`].
///
/// Deliberately an opaque type rather than the `Vec<u8>` of
/// [`save_state`](DebugSession::save_state), for two reasons.
///
/// The first is that it carries the session's position beside the machine's
/// bytes. A restore has to move both or it moves neither usefully.
///
/// The second is that a bare byte array is indistinguishable from any other
/// byte array, so nothing stops a caller restoring a save taken on a different
/// machine and reading the result as emulation. The machine id travels with
/// the bytes and [`restore`](SessionMut::restore) refuses a mismatch. The
/// machine's own `load_state` checks the id too, but it reports a
/// `SaveError`; catching it here lets the message say what a *script* did
/// wrong.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// The machine's own save-state bytes.
    machine: Vec<u8>,
    /// Which machine they came from, so a restore can refuse a mismatch.
    machine_id: String,
    /// Frames completed when the snapshot was taken.
    frame: usize,
    /// Cycles into the frame then under way; 0 on a frame boundary.
    frame_tick: u64,
}

impl Snapshot {
    /// The machine the snapshot was taken on.
    pub fn machine_id(&self) -> &str {
        &self.machine_id
    }

    /// Frames completed when it was taken.
    pub fn frame(&self) -> usize {
        self.frame
    }

    /// Cycles into the frame then under way; 0 on a frame boundary.
    pub fn frame_tick(&self) -> u64 {
        self.frame_tick
    }

    /// Size of the machine state it holds, in bytes. What a caller keeping a
    /// ring of these budgets against.
    pub fn len(&self) -> usize {
        self.machine.len()
    }

    /// The machine's saved bytes, for the chunk-level comparison in
    /// [`crate::chunks`]. Crate-private: outside the crate a snapshot is a
    /// rewind point, and `save_state` is how a caller gets bytes of its own.
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.machine
    }

    /// Whether it holds no machine state.
    ///
    /// This is not the same question as "did the snapshot fail": a machine may
    /// legitimately have nothing to save and still support save states, in
    /// which case the snapshot is empty and restoring it is a correct no-op on
    /// the machine (the position is still restored). A machine that does not
    /// support them at all makes [`DebugSession::snapshot`] return an error
    /// instead.
    pub fn is_empty(&self) -> bool {
        self.machine.is_empty()
    }

    /// A snapshot of a stated position and size, for tests that need control
    /// over both.
    ///
    /// The byte-budget tests in [`crate::rewind`] have to feed a ring entries
    /// of chosen sizes at chosen frames, which no real machine will oblige
    /// with: a given board's save state is one size, give or take the
    /// resampler band. The bytes are zeros because nothing in the ring reads
    /// them; a test that restores one wants a real snapshot from a real
    /// machine, not this.
    #[cfg(test)]
    pub(crate) fn for_test(frame: usize, len: usize) -> Self {
        Self {
            machine: vec![0u8; len],
            machine_id: "test".to_string(),
            frame,
            frame_tick: 0,
        }
    }
}

/// One exception noticed since boot, with the frame it was noticed in.
#[derive(Clone, Debug)]
pub struct SeenException {
    /// Frame count when the exception was drained into the accumulator.
    pub frame: u64,
    /// Index into the debug bus's CPU list.
    pub cpu: usize,
    /// What the CPU reported.
    pub exception: DebugException,
}

/// Render one exception as a single line, mirroring the debugger engine's
/// `exception_line`: frame, CPU, sequence, kind and label, the faulting PC,
/// the access for a bus or address error, the saved PC and SR, and the
/// handler. Plain hex here: unlike the engine's, these lines are not
/// labeled from the ELF files, even when a script has loaded them.
pub fn exception_line(frame: u64, cpu: usize, e: &DebugException) -> String {
    let kind = match e.kind {
        ExceptionKind::Fault => "fault",
        ExceptionKind::Trap => "trap",
        ExceptionKind::Interrupt => "interrupt",
        ExceptionKind::Halt => "HALT",
    };
    let mut s = format!(
        "frame {frame:>6}  cpu{cpu} #{} {kind}: {}  pc 0x{:X}",
        e.seq, e.label, e.pc
    );
    if let Some((addr, write)) = e.access {
        s.push_str(&format!(
            "  access 0x{addr:X} {}",
            if write { "write" } else { "read" }
        ));
    }
    s.push_str(&format!("  frame pc 0x{:X}  sr ${:04X}", e.frame_pc, e.sr));
    if e.kind != ExceptionKind::Halt {
        s.push_str(&format!("  -> handler 0x{:X}", e.handler));
    }
    s
}

/// Why a locked session refuses a call, reported to the caller.
pub const LOCKED_REASON: &str = "session is locked while recording or replaying";

/// The device name a board reports its watchdog under, with `count` and
/// `fires` registers. The debugger engine reads the same device.
const WATCHDOG_DEVICE: &str = "Watchdog";

/// Widest range [`SessionMut::watch`] and [`SessionMut::watch_cpu`] will arm,
/// in bytes. The debugger engine's `watch` tool uses the same bound, so the
/// two instruments refuse the same requests.
///
/// The bound exists because an address space matches addresses rather than
/// spans: a range is one watchpoint per byte, per CPU, and every access to a
/// flagged page is checked against all of them in a linear scan. So the work a
/// watch adds to the hot path grows with its length times the CPU count, and
/// 4096 on a four-CPU board is already 16384 entries. That is wide enough for
/// a tilemap page or a whole sprite list, which is what a range watch is for;
/// past it, a region-tagged [event trace](SessionMut::set_trace) is the
/// cheaper instrument, and a condition narrows the traffic without widening
/// the scan.
pub const MAX_WATCH_LEN: u32 = 4096;

/// Refuse an empty or oversized watch range, naming the bound.
///
/// Zero is an error rather than a no-op: a script that computed a length
/// wrongly would otherwise arm nothing and report a successful watch, which is
/// the failure that looks exactly like "the game never touched it".
fn check_watch_len(len: u32) -> Result<(), String> {
    if len == 0 || len > MAX_WATCH_LEN {
        return Err(format!(
            "watch length {len} is outside 1 to {MAX_WATCH_LEN}"
        ));
    }
    Ok(())
}

/// How [`SessionMut::run_until_with`] runs a planted call. The default is
/// what [`SessionMut::run_until`] does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunUntilOptions {
    /// Restart the board's watchdog countdown at the start of the call and at
    /// every frame boundary inside it, as the game's own strobe would. A call
    /// planted with interrupts masked never reaches the game's main loop, so
    /// on System 1 anything longer than 8 VBLANKs is otherwise a reboot.
    /// `max_frames` stays the bound on a hang. Refused on a board that
    /// reports no `Watchdog` device.
    pub feed_watchdog: bool,
}

/// A call to plant: where to enter, what to enter with, and where to return.
///
/// One type rather than a documented recipe, because the sequence has two
/// orderings a caller gets wrong in ways that present as a bug in the routine
/// under test. `sr` is masked before the PC moves (an interrupt taken between
/// the two runs the game's handler from the planted frame), and the sentinel is
/// written before `a7` points at it.
#[derive(Clone, Debug)]
pub struct CallSpec {
    pub cpu: usize,
    /// First instruction of the routine.
    pub entry: u32,
    /// Registers to set before entry: arguments, a frame pointer, whatever the
    /// routine reads. Applied before the ones [`call`](SessionMut::call) owns.
    ///
    /// `pc`, `a7` and `sr` are refused here. The call owns them, and silently
    /// overriding a caller's value would be worse than saying so.
    pub regs: Vec<(String, u64)>,
    /// `a7` on entry, pointing at the return address the way a `jsr` leaves
    /// it. The sentinel is written here and `rts` pops it.
    pub stack: u32,
    /// Return address to plant. Any address the routine will not execute;
    /// `run_until` stops on it having executed nothing there.
    pub sentinel: u32,
    /// Mask interrupts for the duration.
    ///
    /// Masking makes the call deterministic and also makes it *not* the call
    /// the game made, since the ROM's own run took interrupts. A difference
    /// that appears only with them live is a real finding; one that appears
    /// only with them masked is an artifact. [`CallOutcome`] reports which was
    /// used so a report can say.
    pub mask_interrupts: bool,
    /// Frame bound, so a hung call fails rather than blocking a run.
    pub max_frames: u64,
    /// Strobe the watchdog, for a call longer than the board's timeout.
    pub feed_watchdog: bool,
}

impl CallSpec {
    /// A call with no arguments, interrupts masked, a one-frame bound.
    pub fn new(cpu: usize, entry: u32, stack: u32, sentinel: u32) -> Self {
        Self {
            cpu,
            entry,
            regs: Vec::new(),
            stack,
            sentinel,
            mask_interrupts: true,
            max_frames: 1,
            feed_watchdog: false,
        }
    }

    /// Add a register to set before entry.
    pub fn with_reg(mut self, name: &str, value: u64) -> Self {
        self.regs.push((name.to_string(), value));
        self
    }
}

/// What a planted call did.
#[derive(Clone, Debug)]
pub struct CallOutcome {
    /// Frame boundaries crossed, 0 for a call that finished inside its frame.
    pub frames_crossed: u64,
    /// Whether interrupts were masked, so a report can say which run this was.
    pub interrupts_masked: bool,
    /// Writes the call performed, newest last, when the trace was on. Empty
    /// when it was off, which is not the same as a call that wrote nothing:
    /// [`witnessed`](Self::witnessed) is the question to ask.
    pub writes: Vec<DebugEvent>,
    /// Whether the trace was on, and so whether `writes` means anything.
    pub traced: bool,
    /// Trace events already pending when the call started, which it discarded
    /// so that `writes` covers this call alone. Non-zero means the caller had
    /// events it did not drain.
    pub discarded: usize,
}

impl CallOutcome {
    /// Whether anything observed this call, for
    /// [`EffectReport`](crate::effects::EffectReport).
    ///
    /// This is the field that keeps a comparison honest. A routine whose
    /// dominant behavior is idempotent stores leaves state identical while
    /// doing real work, so "the snapshots match" is only evidence when
    /// something saw the work happen.
    pub fn witnessed(&self) -> crate::effects::Witness {
        witness_of(self.traced, self.writes.len())
    }

    /// How many of the writes landed on `addr`.
    ///
    /// For counting deliveries to a device register, where a second one in the
    /// same window is invisible to a before-and-after comparison: the latch
    /// holds only the last value written to it.
    pub fn writes_to(&self, addr: u32) -> usize {
        writes_to(&self.writes, addr)
    }
}

/// What an observed stretch of execution did.
///
/// The counterpart of [`CallOutcome`] for a run that was not planted: the
/// reference side of a comparison, where the game's own routine is reached by
/// running to its `rts` rather than by entering it.
///
/// Separate from `CallOutcome` rather than shared with it because the two
/// genuinely differ in what they can say: a planted call chose whether to mask
/// interrupts, and an observed run took whatever the machine was already
/// doing. Both compute [`witnessed`](Self::witnessed) through the same path, so
/// the two sides of a comparison cannot disagree about what counts as evidence.
#[derive(Clone, Debug)]
pub struct WindowOutcome {
    /// Frame boundaries crossed.
    pub frames_crossed: u64,
    /// Writes performed, newest last, when the trace was on.
    pub writes: Vec<DebugEvent>,
    /// Whether the trace was on, and so whether `writes` means anything.
    pub traced: bool,
    /// Trace events already pending when the window opened, which it discarded
    /// so that `writes` covers this window alone.
    pub discarded: usize,
}

impl WindowOutcome {
    /// Whether anything observed this window. See
    /// [`CallOutcome::witnessed`], which this matches by construction.
    pub fn witnessed(&self) -> crate::effects::Witness {
        witness_of(self.traced, self.writes.len())
    }

    /// How many of the writes landed on `addr`.
    pub fn writes_to(&self, addr: u32) -> usize {
        writes_to(&self.writes, addr)
    }
}

/// The one place either outcome turns "was anything looking, and how much did
/// it see" into a verdict input.
///
/// Shared so a planted call and an observed run cannot answer it differently:
/// a comparison between two windows judged by different rules would be worse
/// than one with no witness at all, because it would look rigorous.
fn witness_of(traced: bool, writes: usize) -> crate::effects::Witness {
    match traced {
        true => crate::effects::Witness::Writes(writes),
        false => crate::effects::Witness::None,
    }
}

fn writes_to(writes: &[DebugEvent], addr: u32) -> usize {
    writes.iter().filter(|e| e.addr == Some(addr)).count()
}

/// `$017CB8`, or `any of $017CB8, $017D00` for several stop addresses.
fn addr_list(addrs: &[u32]) -> String {
    let each: Vec<String> = addrs.iter().map(|a| format!("${a:06X}")).collect();
    match each.as_slice() {
        [one] => one.clone(),
        _ => format!("any of {}", each.join(", ")),
    }
}

/// Mutating access to a [`DebugSession`], granted only while unlocked.
///
/// The single choke point for the console lock: every verb that changes
/// machine state lives here and is reachable only through
/// [`DebugSession::mutate`], which refuses while locked. A verb added here
/// is locked without its own check. Do not add state-changing methods
/// directly on `DebugSession`: the loop's own
/// [`machine_mut`](DebugSession::machine_mut) path is the one documented
/// exception, and it is not a script verb.
pub struct SessionMut<'a> {
    session: &'a mut DebugSession,
}

impl DebugSession {
    /// Boot `machine_name` from the ROM set at `rom_path` (via the shared
    /// [`Harness`]) and index its input controls.
    pub fn open(machine_name: &str, rom_path: &str) -> Result<Self, String> {
        let harness = Harness::build(machine_name, rom_path, None, None, None, &[], &[])?;
        Ok(Self::wrap(harness))
    }

    /// Boot one revision: `rom_set` is a set name from the machine's declared
    /// revisions, resolved strictly (no fallback). See
    /// [`Harness::build`](phosphor_harness::Harness::build).
    pub fn open_set(machine_name: &str, rom_path: &str, rom_set: &str) -> Result<Self, String> {
        let harness = Harness::build(machine_name, rom_path, Some(rom_set), None, None, &[], &[])?;
        Ok(Self::wrap(harness))
    }

    /// Lenient counterpart of [`open`](Self::open): CRC32 checks are skipped,
    /// so modified or development-build ROMs boot as long as every file is
    /// present at the right size. Only callers that opt in come here.
    pub fn open_lenient(machine_name: &str, rom_path: &str) -> Result<Self, String> {
        let harness = Harness::build_lenient(machine_name, rom_path, None, None, None, &[], &[])?;
        Ok(Self::wrap(harness))
    }

    /// Frames the bound input movie spans, if one is bound: the default
    /// target for running a loaded movie to its end. A pure read, so it
    /// lives on the session rather than behind the [`mutate`](Self::mutate)
    /// lock with the verbs.
    pub fn movie_span(&self) -> Option<u64> {
        self.harness.movie_span()
    }

    /// Lenient counterpart of [`open_set`](Self::open_set).
    pub fn open_set_lenient(
        machine_name: &str,
        rom_path: &str,
        rom_set: &str,
    ) -> Result<Self, String> {
        let harness =
            Harness::build_lenient(machine_name, rom_path, Some(rom_set), None, None, &[], &[])?;
        Ok(Self::wrap(harness))
    }

    /// Wrap a booted [`Harness`], building the stable-name → `InputId` index.
    pub(crate) fn wrap(mut harness: Harness) -> Self {
        let input_ids = harness
            .machine_mut()
            .input_controls()
            .iter()
            .map(|c| (c.stable_name.to_string(), c.id))
            .collect();
        Self {
            harness,
            input_ids,
            fb: Vec::new(),
            hits: Vec::new(),
            events: Vec::new(),
            audio: None,
            exceptions_seen: Vec::new(),
            exceptions: Vec::new(),
            hang: None,
            hang_reports: Vec::new(),
            locked: false,
            frame_tick: 0,
            symbols: Symbols::default(),
        }
    }

    /// Cycles run into the current frame by [`SessionMut::step`]: 0 when the
    /// session rests on a frame boundary.
    pub fn frame_tick(&self) -> u64 {
        self.frame_tick
    }

    /// One `debug_tick`, with the frame accounting `run_frame` would do
    /// around it: the frame's scheduled input before its first cycle, and
    /// after its last the frame count, the audio drain and the hang sample.
    /// Watchpoint hits and trace events are drained every cycle.
    fn tick_once(&mut self) -> u32 {
        let cpf = self.harness.machine().cycles_per_frame();
        if cpf > 0 && self.frame_tick == 0 {
            self.harness.apply_scheduled_input();
        }
        let mask = self.harness.machine_mut().debug_tick();
        self.drain_watchpoint_hits();
        self.drain_trace_events();
        self.drain_exceptions();
        if cpf > 0 {
            self.frame_tick += 1;
            if self.frame_tick == cpf {
                self.frame_tick = 0;
                self.harness.advance_frame();
                self.drain_audio();
                self.sample_hang();
            }
        }
        mask
    }

    /// How many times the board's watchdog has fired, from its `Watchdog`
    /// device's `fires` register; `None` on a board without one.
    fn watchdog_fires(&mut self) -> Option<u64> {
        self.device_registers(WATCHDOG_DEVICE)
            .into_iter()
            .find(|(name, _)| name == "fires")
            .map(|(_, v)| v)
    }

    /// Restart the board's watchdog countdown, as a strobe of its address
    /// would. Returns false on a board without a `Watchdog` device.
    ///
    /// `reset_device` is the kick: a watchdog's `Device::reset` restarts the
    /// countdown and leaves the fire count, which is a diagnostic. `poke` cannot
    /// stand in for this, since it ignores I/O addresses.
    fn feed_watchdog(&mut self) -> bool {
        let Some(bus) = self.harness.machine_mut().debug_bus_mut() else {
            return false;
        };
        let Some(index) = bus
            .devices()
            .iter()
            .position(|(name, _)| *name == WATCHDOG_DEVICE)
        else {
            return false;
        };
        bus.reset_device(index);
        true
    }

    /// The message for a `run_until` that used up its frames: where the CPU
    /// is now, and the faults and traps it took on the way (interrupts left
    /// out, since a game takes one or more a frame).
    fn run_until_timeout(
        &mut self,
        cpu: usize,
        addrs: &[u32],
        max_frames: u64,
        first_seen: usize,
    ) -> String {
        let pc = self.pc(cpu).unwrap_or(0);
        let mut s = format!(
            "cpu {cpu} did not reach {} within {max_frames} frame(s); now frame {}, pc ${pc:06X}",
            addr_list(addrs),
            self.frame_count()
        );
        if let Some(text) = self.disasm(cpu, pc) {
            s.push_str(&format!(" ({text})"));
        }
        let taken: Vec<String> = self.exceptions[first_seen..]
            .iter()
            .filter(|e| e.exception.kind != ExceptionKind::Interrupt)
            .rev()
            .take(3)
            .map(|e| exception_line(e.frame, e.cpu, &e.exception))
            .collect();
        for line in taken.into_iter().rev() {
            s.push_str("\n  ");
            s.push_str(&line);
        }
        s
    }

    /// Whether `cpu` is between instructions, so its registers may be written.
    /// Errors for a machine without debug support or a CPU index past the end.
    fn registers_writable(&mut self, cpu: usize) -> Result<bool, String> {
        let bus = self
            .harness
            .machine_mut()
            .debug_bus()
            .ok_or("this machine has no debug support")?;
        let cpus = bus.cpus();
        let count = cpus.len();
        let (_, c) = cpus
            .get(cpu)
            .ok_or_else(|| format!("no cpu {cpu}: this machine has {count}"))?;
        Ok(c.debug_registers_writable())
    }

    /// Lock or unlock the mutating surface.
    ///
    /// The frontend sets this from the derived movie mode each frame: while a
    /// movie records or replays, a console verb must not change machine state
    /// outside the recorded input stream. While locked, [`mutate`](Self::mutate)
    /// refuses with [`LOCKED_REASON`] and only the pure reads stay available
    /// (`read`, `pc`, `regs`, `disasm`, `cpu_count`, `device_names`,
    /// `device_registers`, `trace_enabled`). The gate is structural rather
    /// than conventional: the mutating verbs live on [`SessionMut`], which
    /// exists only where `mutate` handed one out, so a verb added there is
    /// locked without its own check. The easy-to-miss verbs this protects
    /// are `input` (game input past the recording tee), the DIP setters
    /// (flips the recorder never sees), `load_movie`, and
    /// `take_hits`/`take_events` (they consume queues the debugger UI also
    /// drains). Direct machine access via [`machine_mut`](Self::machine_mut)
    /// is the loop's own path and is not gated.
    pub fn set_locked(&mut self, locked: bool) {
        self.locked = locked;
    }

    /// Mutating access to the session, refused while
    /// [locked](Self::set_locked).
    ///
    /// This is the only path to the state-changing verbs (which live on the
    /// returned [`SessionMut`]); the pure reads stay directly on `self` and
    /// are never gated.
    pub fn mutate(&mut self) -> Result<SessionMut<'_>, String> {
        if self.locked {
            return Err(LOCKED_REASON.to_string());
        }
        Ok(SessionMut { session: self })
    }

    /// Whether the mutating surface is currently locked.
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// Load the game's ELF files, so address arguments may name symbols and
    /// `file:line`s; replaces any loaded before. The table describes the
    /// program rather than the machine, so this is allowed while locked and
    /// a save state neither carries nor restores it.
    pub fn load_elf(&mut self, paths: &[PathBuf]) -> Result<(), String> {
        self.symbols = Symbols::load(paths)?;
        Ok(())
    }

    /// The symbols from the loaded ELF files; empty until
    /// [`load_elf`](Self::load_elf).
    pub fn symbols(&self) -> &Symbols {
        &self.symbols
    }

    /// The debug-bus name of `cpu`, which decides the ELF files that name
    /// its addresses.
    fn cpu_name(&mut self, cpu: usize) -> Result<String, String> {
        let bus = self
            .harness
            .machine_mut()
            .debug_bus()
            .ok_or("this machine has no debug support")?;
        let cpus = bus.cpus();
        let count = cpus.len();
        cpus.get(cpu)
            .map(|(name, _)| name.to_string())
            .ok_or_else(|| format!("no cpu {cpu}: this machine has {count}"))
    }

    /// Resolve an address written as text on `cpu`: a `file:line` (the
    /// lowest address the line starts at), a symbol expression (`main`,
    /// `vblank_count+1`, `table-$10`), or a `0x`/`$` hex number. A bare
    /// digit string is refused as ambiguous, by the same rule the debugger
    /// engine applies.
    pub fn address(&mut self, cpu: usize, text: &str) -> Result<u32, String> {
        let name = self.cpu_name(cpu)?;
        if let Some(addr) = self.symbols.address(cpu, &name, text)? {
            return Ok(addr);
        }
        let v = number::hex_string(text, "address")?;
        u32::try_from(v).map_err(|_| format!("address {text:?} does not fit in 32 bits"))
    }

    /// [`address`](Self::address) for the verbs that act on every CPU (the
    /// `watch` family): resolved on the first CPU the text names something
    /// on, so an ELF for the main CPU and one for a sound CPU both work.
    /// When none resolves it, the error is CPU 0's.
    pub fn address_any_cpu(&mut self, text: &str) -> Result<u32, String> {
        let mut first_err = None;
        for cpu in 0..self.cpu_count().max(1) {
            match self.address(cpu, text) {
                Ok(addr) => return Ok(addr),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        Err(first_err.unwrap_or_default())
    }

    /// Wrap an already-booted machine (the in-frontend console binds its *live*
    /// machine this way, then drives it through the session).
    pub fn from_machine(machine: Box<dyn FrontendMachine>) -> Self {
        Self::wrap(Harness::from_machine(machine))
    }

    /// Consume the session and hand the machine back — how the frontend reclaims
    /// its machine after the run loop ends.
    pub fn into_machine(self) -> Box<dyn FrontendMachine> {
        self.harness.into_machine()
    }

    /// Shared access to the wrapped machine, for a host driving it directly
    /// (rendering, audio, input) alongside the scripted surface.
    pub fn machine(&self) -> &dyn FrontendMachine {
        self.harness.machine()
    }

    /// Mutable access to the wrapped machine, for a host driving it directly.
    pub fn machine_mut(&mut self) -> &mut dyn FrontendMachine {
        self.harness.machine_mut()
    }

    /// Drain the machine's audio into the capture buffer.
    ///
    /// The ring has to be drained every frame whether or not anyone asked for
    /// audio, or it overruns and the capture develops gaps; when no capture is
    /// active the samples are simply dropped.
    fn drain_audio(&mut self) {
        let rate = self.harness.machine().audio_sample_rate().max(1) as usize;
        let mut chunk = vec![0i16; rate];
        loop {
            let n = self.harness.machine_mut().fill_audio(&mut chunk);
            if n == 0 {
                break;
            }
            if let Some(buf) = &mut self.audio {
                buf.extend_from_slice(&chunk[..n]);
            }
        }
    }

    /// Move any queued watchpoint hits out of the machine and into `self.hits`.
    ///
    /// The machine-side queue is finite and this drains it once per frame, so
    /// a watch dense enough to fill it within one frame loses the rest. The
    /// hit it stopped at says so in `dropped_after`, which scripts see as the
    /// hit map's `dropped`; the warning here is for the script that does not
    /// look (phosphor-emulator-ghrs). `step()` drains every cycle and cannot
    /// lose.
    fn drain_watchpoint_hits(&mut self) {
        let machine = self.harness.machine_mut();
        let mut dropped = 0u64;
        while let Some(hit) = machine.take_watchpoint_hit() {
            dropped += u64::from(hit.dropped_after);
            self.hits.push(hit);
        }
        if dropped > 0 {
            log::warn!(
                "{dropped} watchpoint hit(s) were dropped because the hit queue filled within \
                 one frame; step() drains every cycle"
            );
        }
    }

    /// Copy any recorded trace events out of the machine's ring into
    /// `self.events` and clear the ring. No-op when tracing is disabled.
    fn drain_trace_events(&mut self) {
        let machine = self.harness.machine_mut();
        if machine.trace_enabled() {
            let batch = machine.trace_events().to_vec();
            machine.clear_trace_events();
            self.events.extend(batch);
        }
    }

    /// Move newly taken exceptions out of the CPUs and into `self.exceptions`,
    /// tagged with the current frame. A CPU keeps only its most recent ones,
    /// so draining after every frame/step is what keeps a burst from being
    /// lost; the counts stay exact either way.
    fn drain_exceptions(&mut self) {
        let counts: Vec<u64> = match self.harness.machine_mut().debug_bus() {
            Some(bus) => bus
                .cpus()
                .iter()
                .map(|(_, c)| c.debug_exception_count())
                .collect(),
            None => return,
        };
        let frame = self.harness.frame_count() as u64;
        for (cpu, &count) in counts.iter().enumerate() {
            let seen = self.exceptions_seen.get(cpu).copied().unwrap_or(0);
            if count <= seen {
                continue;
            }
            let recent = match self.harness.machine_mut().debug_bus() {
                Some(bus) => bus
                    .cpus()
                    .get(cpu)
                    .map(|(_, c)| c.debug_recent_exceptions())
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            for e in recent.into_iter().filter(|e| e.seq > seen) {
                self.exceptions.push(SeenException {
                    frame,
                    cpu,
                    exception: e,
                });
            }
        }
        self.exceptions_seen = counts;
    }

    /// Forget accumulated exceptions and re-sync the per-CPU counts, so a
    /// reset does not re-report what the CPUs took before it.
    fn clear_exceptions(&mut self) {
        self.exceptions.clear();
        self.exceptions_seen = match self.harness.machine_mut().debug_bus() {
            Some(bus) => bus
                .cpus()
                .iter()
                .map(|(_, c)| c.debug_exception_count())
                .collect(),
            None => Vec::new(),
        };
    }

    /// Sample each CPU's PC once and feed the hang detector, collecting reports.
    fn sample_hang(&mut self) {
        if self.hang.is_none() {
            return;
        }
        let snaps: Vec<(usize, u32)> = match self.harness.machine_mut().debug_bus() {
            Some(bus) => bus
                .cpus()
                .iter()
                .enumerate()
                .map(|(i, (_, cpu))| (i, cpu.debug_pc()))
                .collect(),
            None => return,
        };
        let detector = self.hang.as_mut().unwrap();
        for (i, pc) in snaps {
            if let Some(report) = detector.observe(i, pc) {
                self.hang_reports.push(report);
            }
        }
    }

    /// Side-effect-free memory read from `cpu`'s address space. `None` for an
    /// unmapped/I-O address, an out-of-range CPU, or a machine without debug
    /// support.
    pub fn read(&mut self, cpu: usize, addr: u32) -> Option<u8> {
        self.harness.machine_mut().debug_bus()?.read(cpu, addr)
    }

    /// Program counter of `cpu`. `None` for an out-of-range CPU or a machine
    /// without debug support.
    pub fn pc(&mut self, cpu: usize) -> Option<u32> {
        let bus = self.harness.machine_mut().debug_bus()?;
        bus.cpus().get(cpu).map(|(_, c)| c.debug_pc())
    }

    /// Registers of `cpu` as `(name, value)` pairs. Empty for an out-of-range
    /// CPU or a machine without debug support.
    pub fn regs(&mut self, cpu: usize) -> Vec<(String, u64)> {
        let Some(bus) = self.harness.machine_mut().debug_bus() else {
            return Vec::new();
        };
        let cpus = bus.cpus();
        let Some((_, c)) = cpus.get(cpu) else {
            return Vec::new();
        };
        c.debug_registers()
            .into_iter()
            .map(|r| (r.name.to_string(), r.value))
            .collect()
    }

    /// Disassemble one instruction at `addr` in `cpu`'s address space,
    /// formatted as `"MNEMONIC operands"`. `None` for an out-of-range CPU or a
    /// machine without debug support.
    pub fn disasm(&mut self, cpu: usize, addr: u32) -> Option<String> {
        let bus = self.harness.machine_mut().debug_bus()?;
        let cpus = bus.cpus();
        let (_, c) = cpus.get(cpu)?;
        // Read a full instruction's worth of bytes (10 covers the longest
        // supported encoding), exactly as `debug_ui::disassemble_from` does.
        let mut bytes = [0u8; 10];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = bus.read(cpu, addr.wrapping_add(i as u32)).unwrap_or(0);
        }
        Some(format!("{}", c.debug_disassemble(addr, &bytes)))
    }

    /// Number of CPUs exposed by the machine's debug bus (0 if none).
    pub fn cpu_count(&mut self) -> usize {
        self.harness
            .machine_mut()
            .debug_bus()
            .map_or(0, |bus| bus.cpus().len())
    }

    /// The names of every device on the bus, in the order the board declares
    /// them.
    ///
    /// CPUs appear here too: they implement `Debuggable` like anything else.
    pub fn device_names(&mut self) -> Vec<String> {
        self.harness
            .machine_mut()
            .debug_bus()
            .map_or_else(Vec::new, |bus| {
                bus.devices()
                    .into_iter()
                    .map(|(name, _)| name.to_string())
                    .collect()
            })
    }

    /// One device's registers as `(name, value)` pairs, selected by the name
    /// [`device_names`](Self::device_names) reports. Empty for an unknown name
    /// or a machine without debug support.
    ///
    /// Matched on the name rather than an index because the index is an
    /// accident of declaration order, and a script that hard-codes one breaks
    /// silently the next time a board grows a device.
    pub fn device_registers(&mut self, device: &str) -> Vec<(String, u64)> {
        let Some(bus) = self.harness.machine_mut().debug_bus() else {
            return Vec::new();
        };
        bus.devices()
            .into_iter()
            .find(|(name, _)| *name == device)
            .map_or_else(Vec::new, |(_, d)| {
                d.debug_registers()
                    .into_iter()
                    .map(|r| (r.name.to_string(), r.value))
                    .collect()
            })
    }

    /// Whether bus-event recording is enabled.
    pub fn trace_enabled(&mut self) -> bool {
        self.harness.machine_mut().trace_enabled()
    }

    /// Snapshot complete machine state, or `None` if unsupported. Pair with
    /// [`load_state`](Self::load_state) to branch a run and restore.
    ///
    /// This is the *save file* product: bytes a caller can write to disk and
    /// load in another session. For rewinding within a run, use
    /// [`snapshot`](Self::snapshot), which also carries the session's position
    /// on the timeline.
    pub fn save_state(&self) -> Option<Vec<u8>> {
        self.harness.machine().save_state()
    }

    /// Capture a point on the timeline that [`restore`](SessionMut::restore)
    /// comes back to exactly: the machine's state *and* the session's position.
    ///
    /// The difference from [`save_state`](Self::save_state) is the position,
    /// and it is not a convenience. A machine restored from bytes alone sits
    /// wherever its state says while the harness's frame counter and the
    /// session's `frame_tick` stay where they got to, so scheduled input, a
    /// bound movie and every frame number a caller reports are measured against
    /// a frame the machine is no longer at. The two halves are one position and
    /// a snapshot carries both.
    ///
    /// Taking one is a full serialization of the machine's writable state (tens
    /// of kilobytes on a System 1 board) and one allocation. Cheap next to
    /// running the machine, which is the point: rewinding to a snapshot costs
    /// the same whether it was taken at frame 10 or frame 10,000, where
    /// replaying from power-on does not.
    ///
    /// How far into a frame the snapshot sits is recorded, but whether a
    /// machine's own save state is correct mid-frame is that machine's
    /// business: a board that saves its cycle-level clock (System 1 does, as
    /// `clock`) comes back mid-frame intact, one that does not comes back at
    /// the frame boundary its bytes describe with `frame_tick` saying
    /// otherwise. Prefer a frame boundary where it is free.
    pub fn snapshot(&self) -> Result<Snapshot, String> {
        let machine = self
            .harness
            .machine()
            .save_state()
            .ok_or("this machine does not support save states")?;
        Ok(Snapshot {
            machine,
            machine_id: self.harness.machine().machine_id().to_string(),
            frame: self.harness.frame_count(),
            frame_tick: self.frame_tick,
        })
    }

    /// Spans of `cpu`'s address space whose bytes a program can change, with
    /// the address each one's backing store starts at.
    ///
    /// What makes a chunk-level difference addressable. A
    /// [`ChunkDiff`](crate::ChunkDiff) reports `Work RAM` and an offset; the
    /// region of the same name reports the base, and the sum is the address.
    /// The two come from one predicate (`AccessKind::is_cpu_writable`, which is
    /// also what decides which regions a save stores), so a reported region and
    /// a saved chunk cannot disagree about what counts as state.
    ///
    /// Empty for a machine whose bus cannot say, which is not the same as a
    /// machine with no writable memory.
    pub fn writable_regions(&self, cpu: usize) -> Vec<DebugRegion> {
        self.harness.machine().writable_regions(cpu)
    }

    /// Static DIP-switch bank metadata (names, options, choices): how a script
    /// discovers what it can set. Empty for a machine without DIP switches.
    pub fn dip_banks(&self) -> &'static [DipSwitchBank] {
        self.harness.machine().dip_banks()
    }

    /// Live byte value of DIP bank `bank` (0 if out of range).
    pub fn dip_bank_value(&self, bank: usize) -> u8 {
        self.harness.machine().dip_bank_value(bank)
    }

    /// Resolve a control's stable name, or say what this machine does have.
    ///
    /// An unknown name is an error rather than a no-op, and the difference is
    /// not academic. A script's whole job is to drive input that a device-level
    /// poke cannot reach, so a press that quietly does not happen leaves the
    /// machine sitting in attract mode, which looks exactly like a machine with
    /// nothing to say. Galaga's coin is `coin1` and Pac-Man's is `coin`; a
    /// script that used the wrong one ran green, captured silence, and had that
    /// silence read as a broken audio capture.
    fn control_id(&self, name: &str) -> Result<InputId, String> {
        if let Some(&id) = self.input_ids.get(name) {
            return Ok(id);
        }
        let mut known: Vec<&str> = self.input_ids.keys().map(String::as_str).collect();
        known.sort_unstable();
        Err(format!(
            "unknown control {name:?} on {}; it has: {}",
            self.harness.machine().machine_id(),
            known.join(", ")
        ))
    }

    /// Number of frames completed so far, whether by
    /// [`run_frames`](SessionMut::run_frames) or by
    /// [`step`](SessionMut::step) crossing a frame's last cycle.
    pub fn frame_count(&self) -> u64 {
        self.harness.frame_count() as u64
    }

    /// The machine's short identifier (`MachineCore::machine_id`).
    pub fn machine_id(&self) -> String {
        self.harness.machine().machine_id().to_string()
    }

    /// Encode an RGB24 frame of the machine's native display size as PNG,
    /// oriented as [`screenshot_png`](SessionMut::screenshot_png) orients the
    /// machine's own frame. For a host that renders something other than
    /// the frame (the MCP server's video layers) and returns it inline.
    pub fn encode_png(&self, native_rgb24: &[u8]) -> Result<Vec<u8>, String> {
        let machine = self.harness.machine();
        let (nw, nh) = machine.display_size();
        if native_rgb24.len() != nw as usize * nh as usize * 3 {
            return Err(format!(
                "a {nw}x{nh} frame is {} bytes, not {}",
                nw as usize * nh as usize * 3,
                native_rgb24.len()
            ));
        }
        oriented_png(native_rgb24, nw, nh, machine.orientation())
    }

    /// Native display size `(width, height)` in pixels.
    pub fn display_size(&self) -> (u32, u32) {
        self.harness.machine().display_size()
    }
}

impl SessionMut<'_> {
    /// Advance `n` whole frames through the harness, draining watchpoint hits
    /// and trace events after each (so neither overflows the machine's finite
    /// queues across the run) and sampling the hang detector once per frame.
    ///
    /// A frame [`step`](Self::step) left part-run is finished by stepping and
    /// counts as the first of the `n`, so the session always ends on a frame
    /// boundary. On a machine whose stepped frame ends like its `run_frame`
    /// (System 1 does), the result is the same as never having stepped.
    pub fn run_frames(&mut self, n: u64) -> Result<(), String> {
        let session = &mut *self.session;
        let mut n = n;
        if session.frame_tick > 0 && n > 0 {
            while session.frame_tick > 0 {
                session.tick_once();
            }
            n -= 1;
        }
        for _ in 0..n {
            session.harness.run_frame();
            session.drain_audio();
            session.drain_watchpoint_hits();
            session.drain_trace_events();
            session.drain_exceptions();
            session.sample_hang();
        }
        Ok(())
    }

    /// Start accumulating audio, discarding anything captured so far.
    ///
    /// Scripts drive real input on a schedule, which is the only way to reach a
    /// sound a game only makes during play: a Donkey Kong footstep needs a
    /// coin, a start and a held joystick, none of which a device-level capture
    /// can produce.
    pub fn capture_audio(&mut self) -> Result<(), String> {
        self.session.audio = Some(Vec::new());
        Ok(())
    }

    /// Stop accumulating and write what was captured as a 16-bit mono WAV.
    pub fn write_audio(&mut self, path: &str) -> Result<usize, String> {
        let samples = self
            .session
            .audio
            .take()
            .ok_or_else(|| "capture_audio() was never called".to_string())?;
        let rate = self.session.harness.machine().audio_sample_rate();
        let channels = self.session.harness.machine().audio_channels();
        write_wav_16(path, &samples, rate, channels).map_err(|e| format!("writing {path}: {e}"))?;
        Ok(samples.len())
    }

    /// Load a recorded input movie and replay it from power-on.
    ///
    /// The machine is reset first: a movie carries no save state, so it is only
    /// meaningful from there. Subsequent [`run_frames`](Self::run_frames)
    /// deliver the recording: no extra call is needed, because `run_frames`
    /// already goes through the harness, which already applies a bound movie.
    ///
    /// This is the cheap way to sample a recorded session at several points: one
    /// boot, then `run_frames` between screenshots, instead of `disasm replay
    /// --frames N` re-running from frame 0 for every sample.
    ///
    /// Two checks before anything is reset. A movie for another machine would
    /// bind against a control table it was never recorded against; a movie for
    /// this machine but a different ROM dump would bind fine and then silently
    /// diverge, which is the whole reason the digest exists. Both checks read
    /// the harness's own record of what it booted; a session wrapping a box
    /// someone else built has no such record, so the machine check falls back
    /// to the machine id there and the digest check is skipped.
    pub fn load_movie(&mut self, path: &str) -> Result<(), String> {
        self.load_movie_inner(path, false)
    }

    /// Lenient counterpart of [`load_movie`](Self::load_movie): the ROM digest
    /// check is skipped, so a movie recorded against a different dump of this
    /// machine replays against what this session booted. The machine check is
    /// kept: a recording for another machine is still refused. Divergence past
    /// the bind is the caller's problem — the harness warns with both digests —
    /// so this is for comparing builds of the same game, not for mixing games.
    pub fn load_movie_lenient(&mut self, path: &str) -> Result<(), String> {
        self.load_movie_inner(path, true)
    }

    fn load_movie_inner(&mut self, path: &str, lenient: bool) -> Result<(), String> {
        let session = &mut *self.session;
        let bytes = std::fs::read(path).map_err(|e| format!("reading movie {path}: {e}"))?;
        let movie = Movie::decode(&bytes).map_err(|e| format!("reading movie {path}: {e}"))?;

        // The session's own registry name, not `machine_id()`: those are two
        // different namespaces, and the movie records the former.
        let id = match session.harness.rom_source() {
            Some(source) => source.entry.name.to_string(),
            None => session.harness.machine().machine_id().to_string(),
        };
        if movie.header.machine != id {
            return Err(format!(
                "movie {path} was recorded for '{}', but this session is running '{id}'",
                movie.header.machine
            ));
        }
        if let Some(source) = session.harness.rom_source()
            && !lenient
            && source.digest != movie.header.rom_digest
        {
            return Err(format!(
                "movie {path} was recorded against a different ROM set than this session booted"
            ));
        }

        session.harness.reset();
        session.frame_tick = 0;
        if lenient {
            session
                .harness
                .bind_movie_lenient(movie)
                .map_err(|e| format!("binding movie {path}: {e}"))?;
        } else {
            session
                .harness
                .bind_movie(movie)
                .map_err(|e| format!("binding movie {path}: {e}"))?;
        }
        // Observations collected before the reset describe a run that no longer
        // exists; keeping them would silently mix two timelines.
        session.hits.clear();
        session.events.clear();
        session.clear_exceptions();
        session.hang_reports.clear();
        Ok(())
    }

    /// Advance a single clock cycle via `debug_tick()`, returning the bitmask of
    /// CPUs that reached an instruction boundary (bit 0 = CPU 0, …). Machines
    /// without debug support (`cycles_per_frame == 0`) return `0`.
    ///
    /// Drains watchpoint hits and trace events every cycle. Stepping keeps
    /// the frame accounting [`run_frames`](Self::run_frames) keeps: the cycle
    /// that completes a frame advances [`frame_count`](DebugSession::frame_count),
    /// drains audio and samples the hang detector, and the first cycle of a
    /// frame applies its scheduled input. [`frame_tick`](DebugSession::frame_tick)
    /// says how far into a frame the session is.
    pub fn step(&mut self) -> Result<u32, String> {
        Ok(self.session.tick_once())
    }

    /// Poke `data` into `cpu`'s address space (a debugger write). Returns
    /// `false` for a machine without debug support (nothing written). Backed
    /// RAM takes the value; I/O and unmapped addresses are ignored by the
    /// board's write, exactly as a memory-viewer poke would be.
    ///
    /// This is the one write in the otherwise read-first surface: a poke is an
    /// explicit debug operation, distinct from the legitimate machine inputs
    /// [`input`](Self::input) drives.
    pub fn poke(&mut self, cpu: usize, addr: u32, data: u8) -> Result<bool, String> {
        match self.session.harness.machine_mut().debug_bus_mut() {
            Some(bus) => {
                bus.poke(cpu, addr, data);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Write `bytes` to `cpu`'s address space at ascending addresses from
    /// `addr`, each as a [`poke`](Self::poke): a debugger write, tagged as one
    /// in the event trace. For planting a fixture, where a run of single-byte
    /// pokes would otherwise spell out every word and long.
    ///
    /// Unlike `poke`, which skips an I/O or unmapped address without a word
    /// and patches ROM, every address is checked first, and if any is not
    /// memory the CPU can write, nothing is written. A fixture that lands half
    /// in RAM is worse than one that fails, and one patched into ROM is worse
    /// still: the debugger's writes read back, but the routine's own stores
    /// to it are dropped. A trap cell and stack frame planted at `$040160`
    /// instead of `$400160` on System 1 did exactly that, and the call spun
    /// forever on a loop counter that could not change.
    ///
    /// The RAM check is only as good as the board's answer to
    /// `BusDebug::region_access`. A board with no address space for `cpu`
    /// cannot say, and its backed memory is accepted as before.
    ///
    /// Errors: no debug support, no such CPU, a run past the end of the
    /// address space, or an address that is I/O, unmapped or read-only (the
    /// first one, named in the message).
    pub fn write_bytes(&mut self, cpu: usize, addr: u32, bytes: &[u8]) -> Result<(), String> {
        let count = self.session.cpu_count();
        let bus = self
            .session
            .harness
            .machine_mut()
            .debug_bus_mut()
            .ok_or("this machine has no debug support")?;
        if cpu >= count {
            return Err(format!("no cpu {cpu}: this machine has {count}"));
        }
        let what = || format!("write_bytes of {} byte(s) at ${addr:06X}", bytes.len());
        let mut addrs = Vec::with_capacity(bytes.len());
        for i in 0..bytes.len() {
            let a = u32::try_from(i)
                .ok()
                .and_then(|i| addr.checked_add(i))
                .ok_or_else(|| format!("{} runs past the end of the address space", what()))?;
            let problem = match bus.peek(cpu, a) {
                DebugRead::Backed { .. } => match bus.region_access(cpu, a) {
                    Some(access) if !access.is_cpu_writable() => {
                        "is read-only memory (ROM), which the CPU cannot write"
                    }
                    _ => {
                        addrs.push(a);
                        continue;
                    }
                },
                DebugRead::Io => "is I/O",
                // A board may decode registers in its bus code rather than
                // declare them in its map, so its I/O lands here too.
                DebugRead::Unmapped => "is not backed memory (unmapped, or I/O outside the map)",
            };
            return Err(format!(
                "{}: ${a:06X} {problem}, so nothing was written",
                what()
            ));
        }
        for (a, &b) in addrs.into_iter().zip(bytes) {
            bus.poke(cpu, a, b);
        }
        Ok(())
    }

    /// Write one register of `cpu`, by the name [`regs`](DebugSession::regs)
    /// reports it under (case-insensitive). The other write in the surface
    /// beside [`poke`](Self::poke), and what lets a script plant a call: a
    /// stack pointer, argument registers, an entry PC, a status word.
    ///
    /// **This may advance the machine by up to one instruction first.**
    /// [`run_frames`](Self::run_frames) can stop partway through an
    /// instruction, because a frame boundary is not an instruction boundary on
    /// a cycle-accurate core, and a register changed under an instruction in
    /// flight corrupts it. So the session steps, with the frame accounting
    /// [`step`](Self::step) keeps, until the CPU reports itself between
    /// instructions, and only then writes. A 68000 waiting in `STOP` already
    /// counts as between instructions, so this never runs a game's interrupt
    /// handler just to reach a fetch.
    ///
    /// Errors: no debug support, no such CPU, a machine whose debug bus does
    /// not hand out CPUs for writing, a CPU that does not implement register
    /// writes, an unknown register name (the message lists the valid ones), or
    /// a value the CPU refuses (an odd 68000 PC, a halted CPU).
    pub fn set_reg(&mut self, cpu: usize, name: &str, value: u64) -> Result<(), String> {
        let session = &mut *self.session;
        if !session.registers_writable(cpu)? {
            let cpf = session.harness.machine().cycles_per_frame();
            if cpf == 0 {
                return Err(
                    "this machine reports 0 cycles per frame, so it cannot be stepped to an \
                     instruction boundary"
                        .to_string(),
                );
            }
            let mut ticks = 0;
            loop {
                session.tick_once();
                ticks += 1;
                if session.registers_writable(cpu)? {
                    break;
                }
                if ticks >= cpf {
                    return Err(format!(
                        "cpu {cpu} did not reach an instruction boundary within a frame"
                    ));
                }
            }
        }
        let bus = session
            .harness
            .machine_mut()
            .debug_bus_mut()
            .ok_or("this machine has no debug support")?;
        let target = bus
            .cpu_mut(cpu)
            .ok_or("this machine does not support register writes")?;
        target.debug_set_register(name, value)
    }

    /// Run until `cpu` is about to execute one of `addrs`, returning how many
    /// frame boundaries were crossed (0 if the stop came within the frame it
    /// started in). The stopping half of a planted call, with
    /// [`set_reg`](Self::set_reg) and [`poke`](Self::poke) as the setup half.
    ///
    /// Each iteration is one cycle with [`step`](Self::step)'s frame
    /// accounting, and a stop is taken when that cycle leaves `cpu` on an
    /// instruction boundary with its PC in `addrs`. Stepping first is what
    /// makes `run_until(cpu, entry, n)` right after `set_reg(cpu, "pc",
    /// entry)` run the routine rather than return at once. The stop leaves
    /// the CPU about to execute the instruction: nothing at the address has
    /// run, and the machine stays there for whatever the caller does next.
    ///
    /// Errors, each saying where the machine got to:
    ///
    /// - `max_frames` frame boundaries crossed without a stop. This bound is
    ///   what keeps a hung call from blocking a test run.
    /// - A fault or a halt on `cpu`. Without this a fault inside a planted
    ///   call vectors into the game's own handler and runs to the bound, and
    ///   the exception list only explains the timeout afterwards.
    /// - A watchdog fire, on a board that reports a `Watchdog` device: a hung
    ///   call on System 1 becomes a reboot after 8 VBLANKs, and the PC then
    ///   never comes back. A call that is long rather than hung needs
    ///   [`run_until_with`](Self::run_until_with) and
    ///   [`RunUntilOptions::feed_watchdog`].
    ///
    /// Exceptions it notices stay in the session's queue for
    /// [`take_exceptions`](Self::take_exceptions); exceptions taken before the
    /// call are collected first, so an old fault does not stop a new run.
    ///
    /// Speed, for sizing `max_frames`: stepping by cycle runs Marble Madness at
    /// about 60 frames a second in a release build (16.6 ms a frame, against
    /// 4.1 ms through `run_frames`; measured 2026-12-07). A leaf call ends
    /// inside its first frame, so the bound only costs anything on a hang, and
    /// a few frames is plenty.
    pub fn run_until(&mut self, cpu: usize, addrs: &[u32], max_frames: u64) -> Result<u64, String> {
        self.run_until_with(cpu, addrs, max_frames, RunUntilOptions::default())
    }

    /// [`run_until`](Self::run_until) with options. With
    /// [`feed_watchdog`](RunUntilOptions::feed_watchdog) a call may run past
    /// the board's watchdog timeout; the watchdog error then cannot happen,
    /// and a hang ends at `max_frames` instead, so size the bound as the
    /// longest the call may honestly take.
    pub fn run_until_with(
        &mut self,
        cpu: usize,
        addrs: &[u32],
        max_frames: u64,
        options: RunUntilOptions,
    ) -> Result<u64, String> {
        let session = &mut *self.session;
        if addrs.is_empty() {
            return Err("run_until needs at least one address to stop at".to_string());
        }
        let count = session.cpu_count();
        if session.harness.machine_mut().debug_bus().is_none() {
            return Err("this machine has no debug support".to_string());
        }
        if cpu >= count {
            return Err(format!("no cpu {cpu}: this machine has {count}"));
        }
        if cpu >= 32 {
            return Err(format!(
                "cpu {cpu} is past the 32 the boundary mask can report"
            ));
        }
        if session.harness.machine().cycles_per_frame() == 0 {
            return Err(
                "this machine reports 0 cycles per frame, so it cannot be stepped by cycle"
                    .to_string(),
            );
        }

        // Fed once before the first cycle too: the countdown may already be
        // most of the way down when the call is planted.
        if options.feed_watchdog && !session.feed_watchdog() {
            return Err(format!(
                "{} reports no Watchdog device, so feed_watchdog has nothing to feed",
                session.machine_id()
            ));
        }

        session.drain_exceptions();
        let mut checked = session.exceptions.len();
        let first_seen = checked;
        let fires_at_start = session.watchdog_fires();
        let mut frames = 0;
        loop {
            let mask = session.tick_once();
            if let Some(e) = session.exceptions[checked..].iter().find(|e| {
                e.cpu == cpu
                    && matches!(e.exception.kind, ExceptionKind::Fault | ExceptionKind::Halt)
            }) {
                return Err(format!(
                    "cpu {cpu} took an exception before reaching {}: {}",
                    addr_list(addrs),
                    exception_line(e.frame, e.cpu, &e.exception)
                ));
            }
            checked = session.exceptions.len();
            if (mask >> cpu) & 1 != 0
                && let Some(pc) = session.pc(cpu)
                && addrs.contains(&pc)
            {
                return Ok(frames);
            }
            if session.frame_tick != 0 {
                continue;
            }
            frames += 1;
            // The session's frame boundary and the board's VBLANK need not be
            // the same cycle, so the countdown can reach 2 between feeds; the
            // 8-frame timeout is far off either way.
            if options.feed_watchdog {
                session.feed_watchdog();
            }
            if let (Some(before), Some(now)) = (fires_at_start, session.watchdog_fires())
                && now > before
            {
                return Err(format!(
                    "the watchdog reset the machine in frame {} before cpu {cpu} reached {}",
                    session.frame_count(),
                    addr_list(addrs)
                ));
            }
            if frames >= max_frames {
                return Err(session.run_until_timeout(cpu, addrs, max_frames, first_seen));
            }
        }
    }

    /// Watch `len` bytes from `addr` on **every** CPU, returning the number of
    /// CPUs watched.
    ///
    /// Watching all CPUs is the deliberate default: watchpoints are scoped per
    /// CPU, and on multi-CPU boards a video/scroll register is often written by
    /// a sub-CPU, not the main one — so a single-CPU watch silently catches
    /// nothing. Each [`WatchpointHit`] carries its `cpu_index` so a script can
    /// still tell which CPU fired. Use [`watch_cpu`](Self::watch_cpu) to target
    /// one CPU deliberately.
    ///
    /// A range is one watch per byte, not a span: see [`MAX_WATCH_LEN`] for
    /// what that costs. One access that covers several watched bytes is still
    /// one hit, because the hit describes the access.
    pub fn watch(
        &mut self,
        addr: u32,
        len: u32,
        kind: WatchpointKind,
        cond: WatchpointCondition,
    ) -> Result<usize, String> {
        check_watch_len(len)?;
        let n = self.session.cpu_count();
        for cpu in 0..n {
            for i in 0..len {
                self.session.harness.machine_mut().set_watchpoint_cond(
                    cpu,
                    addr.wrapping_add(i),
                    kind,
                    cond,
                );
            }
        }
        Ok(n)
    }

    /// Watch `len` bytes from `addr` in a single CPU's address space.
    pub fn watch_cpu(
        &mut self,
        cpu: usize,
        addr: u32,
        len: u32,
        kind: WatchpointKind,
        cond: WatchpointCondition,
    ) -> Result<(), String> {
        check_watch_len(len)?;
        for i in 0..len {
            self.session.harness.machine_mut().set_watchpoint_cond(
                cpu,
                addr.wrapping_add(i),
                kind,
                cond,
            );
        }
        Ok(())
    }

    /// Clear every watchpoint across all CPUs. Already-collected hits are kept.
    pub fn clear_watchpoints(&mut self) -> Result<(), String> {
        self.session.harness.machine_mut().clear_all_watchpoints();
        Ok(())
    }

    /// Drain and return every watchpoint hit collected so far (also sweeps any
    /// still queued in the machine). Leaves the accumulator empty.
    pub fn take_hits(&mut self) -> Result<Vec<WatchpointHit>, String> {
        let session = &mut *self.session;
        session.drain_watchpoint_hits();
        Ok(std::mem::take(&mut session.hits))
    }

    /// Enable or disable bus-event recording. Enabling starts from a clean
    /// slate (any stale ring contents and the accumulator are dropped).
    ///
    /// Event trace is CPU-agnostic and region-tagged, and resolves mirrors —
    /// making it a better instrument than watchpoints for "which registers are
    /// written, and when within a frame". Note: bus-event tracing is wired for
    /// `AddressSpace16/32` boards; a machine without it records nothing.
    pub fn set_trace(&mut self, enabled: bool) -> Result<(), String> {
        let session = &mut *self.session;
        let machine = session.harness.machine_mut();
        machine.set_trace_enabled(enabled);
        machine.clear_trace_events();
        session.events.clear();
        Ok(())
    }

    /// Drain and return every trace event collected so far (also sweeps the
    /// machine's current ring). Leaves the accumulator empty.
    pub fn take_events(&mut self) -> Result<Vec<DebugEvent>, String> {
        let session = &mut *self.session;
        session.drain_trace_events();
        Ok(std::mem::take(&mut session.events))
    }

    /// Enable per-frame hang detection with the given PC `window` (bytes) and
    /// frame `threshold`. `run_frames` then samples each CPU's PC per frame; a
    /// CPU stuck within `window` for `threshold` frames produces a report.
    pub fn detect_hangs(&mut self, window: u32, threshold: u32) -> Result<(), String> {
        let session = &mut *self.session;
        session.hang = Some(HangDetector::with_params(window, threshold));
        session.hang_reports.clear();
        Ok(())
    }

    /// Drain and return every hang report collected so far.
    pub fn take_hangs(&mut self) -> Result<Vec<HangReport>, String> {
        Ok(std::mem::take(&mut self.session.hang_reports))
    }

    /// Drain and return every exception noticed since boot (or the last take),
    /// most recent last, at most `count` (at least one). `cpu` is a CPU index
    /// filter (`None` keeps every CPU); `interrupts` decides whether hardware
    /// interrupts are listed at all, since a game takes one or more a frame.
    /// Leaves the accumulator empty, like [`take_hits`](Self::take_hits).
    pub fn take_exceptions(
        &mut self,
        cpu: Option<usize>,
        interrupts: bool,
        count: usize,
    ) -> Result<Vec<SeenException>, String> {
        let session = &mut *self.session;
        session.drain_exceptions();
        let all = std::mem::take(&mut session.exceptions);
        let shown: Vec<SeenException> = all
            .into_iter()
            .filter(|x| cpu.is_none_or(|c| x.cpu == c))
            .filter(|x| interrupts || x.exception.kind != ExceptionKind::Interrupt)
            .collect();
        let skip = shown.len().saturating_sub(count.max(1));
        Ok(shown.into_iter().skip(skip).collect())
    }

    /// Restore a snapshot taken by
    /// [`save_state`](DebugSession::save_state). The session takes it to be a
    /// frame boundary: a save carries no record of how far into a frame it
    /// was taken.
    pub fn load_state(&mut self, data: &[u8]) -> Result<(), String> {
        self.session
            .harness
            .machine_mut()
            .load_state(data)
            .map_err(|e| e.to_string())?;
        self.session.frame_tick = 0;
        Ok(())
    }

    /// Come back to a point [`DebugSession::snapshot`] took: the machine's
    /// state and the session's position together.
    ///
    /// Unlike [`load_state`](Self::load_state) this restores the frame counter
    /// and `frame_tick`, and re-points a bound movie's cursor, so scheduled
    /// input and every frame number the session reports line up with the
    /// machine again. Restoring the same snapshot twice is well defined and is
    /// the ordinary case: measure one implementation, come back, measure
    /// another, come back, carry on.
    ///
    /// What it deliberately does **not** touch is the observation
    /// accumulators: watchpoint hits, trace events, exceptions and hang
    /// reports all survive. They record what was seen, not where the machine
    /// is, and a caller that restores after a measured run still needs to read
    /// what that run produced. The consequence is that a caller comparing two
    /// runs must drain them per window rather than trusting a restore to have
    /// cleared them. [`reset`](Self::reset) is the method that clears them,
    /// because a power-on genuinely invalidates them.
    pub fn restore(&mut self, snapshot: &Snapshot) -> Result<(), String> {
        let session = &mut *self.session;
        let open = session.harness.machine().machine_id();
        if open != snapshot.machine_id {
            return Err(format!(
                "the snapshot was taken on {}, but {open} is open",
                snapshot.machine_id
            ));
        }
        session
            .harness
            .machine_mut()
            .load_state(&snapshot.machine)
            .map_err(|e| e.to_string())?;
        session.harness.seek_frame(snapshot.frame);
        session.frame_tick = snapshot.frame_tick;
        Ok(())
    }

    /// Plant a call and run it to its return: the composition of
    /// [`write_bytes`](Self::write_bytes), [`set_reg`](Self::set_reg) and
    /// [`run_until`](Self::run_until) that the oracle makes at every call site.
    ///
    /// The sentinel is written at `stack` as a four-byte big-endian return
    /// address, then `sr` (masked, if asked), then the caller's registers, then
    /// `a7`, then `pc`. The order is load-bearing: an interrupt taken between
    /// the `sr` write and the `pc` write runs the game's handler on a frame
    /// that is half set up.
    ///
    /// **It drains the trace at entry**, so `writes` covers this call and not
    /// whatever preceded it. A caller that wanted the earlier events should
    /// take them first; [`CallOutcome::discarded`] says how many were dropped
    /// rather than letting them vanish quietly.
    ///
    /// The stop is `run_until`'s: the PC sits *at* the sentinel having
    /// executed nothing there, so registers and memory are exactly as the
    /// routine left them.
    pub fn call(&mut self, spec: &CallSpec) -> Result<CallOutcome, String> {
        for (name, _) in &spec.regs {
            let lower = name.to_ascii_lowercase();
            if matches!(lower.as_str(), "pc" | "a7" | "sr" | "sp") {
                return Err(format!(
                    "the call sets {lower} itself, so it cannot also be in regs: set the entry \
                     with CallSpec::entry, the stack with CallSpec::stack, and the interrupt \
                     mask with CallSpec::mask_interrupts"
                ));
            }
        }

        // The return address, where an `rts` will look for it.
        self.write_bytes(spec.cpu, spec.stack, &spec.sentinel.to_be_bytes())
            .map_err(|e| {
                format!(
                    "planting the sentinel return address at ${:06X}: {e}",
                    spec.stack
                )
            })?;

        if spec.mask_interrupts {
            // Supervisor, interrupts masked to 7. Before the PC moves.
            self.set_reg(spec.cpu, "sr", 0x2700)?;
        }
        for (name, value) in &spec.regs {
            self.set_reg(spec.cpu, name, *value)?;
        }
        self.set_reg(spec.cpu, "a7", u64::from(spec.stack))?;
        self.set_reg(spec.cpu, "pc", u64::from(spec.entry))?;

        let (frames_crossed, writes, traced, discarded) = self.observing(|s| {
            s.run_until_with(
                spec.cpu,
                &[spec.sentinel],
                spec.max_frames,
                RunUntilOptions {
                    feed_watchdog: spec.feed_watchdog,
                },
            )
        })?;

        Ok(CallOutcome {
            frames_crossed,
            interrupts_masked: spec.mask_interrupts,
            writes,
            traced,
            discarded,
        })
    }

    /// [`run_until`](Self::run_until) while observing the writes it makes: the
    /// reference side of a comparison, matching what
    /// [`call`](Self::call) reports for the candidate side.
    ///
    /// Exists so neither side of a comparison has to bracket the trace by
    /// hand. Draining before a window and filtering after it is three lines
    /// that are easy to get subtly wrong, and the way to get it wrong is to
    /// forget the drain: the count then includes whatever preceded the window,
    /// which inflates the witness and turns an `agreed_unwitnessed` into an
    /// `agreed`. That is precisely the conclusion the witness exists to
    /// prevent, so the bracketing belongs here rather than in every caller.
    pub fn run_until_observed(
        &mut self,
        cpu: usize,
        addrs: &[u32],
        max_frames: u64,
        options: RunUntilOptions,
    ) -> Result<WindowOutcome, String> {
        let (frames_crossed, writes, traced, discarded) =
            self.observing(|s| s.run_until_with(cpu, addrs, max_frames, options))?;
        Ok(WindowOutcome {
            frames_crossed,
            writes,
            traced,
            discarded,
        })
    }

    /// Run `body` with the trace bracketed around it, returning its value, the
    /// CPU writes it made, whether the trace was on, and how many pending
    /// events were discarded to make the count attributable.
    ///
    /// DMA writes are left out: they are somebody else's store, not the
    /// routine's.
    fn observing<T>(
        &mut self,
        body: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<(T, Vec<DebugEvent>, bool, usize), String> {
        let traced = self.session.harness.machine_mut().trace_enabled();
        let discarded = match traced {
            true => self.take_events()?.len(),
            false => 0,
        };

        let value = body(self)?;

        let writes = match traced {
            true => self
                .take_events()?
                .into_iter()
                .filter(|e| e.kind.is_cpu_write())
                .collect(),
            false => Vec::new(),
        };
        Ok((value, writes, traced, discarded))
    }

    /// Discover the chunk layout of `snapshot`: every saved field with the
    /// byte range it occupies, for [`ChunkMap::diff`].
    ///
    /// Build one and reuse it. The layout is a property of the machine's type
    /// and configuration rather than of any snapshot's bytes, so it is stable
    /// for as long as the machine is open.
    ///
    /// Discovering it means *loading* the snapshot, because only the machine's
    /// own reader knows where its chunks are: there is no way to derive the
    /// names from the bytes alone. So this takes a scratch snapshot of where
    /// the machine is now, replays the load to collect the trace, and restores
    /// the scratch. The machine ends where it started, including when the
    /// trace fails, because a half-loaded machine is worse than no chunk map.
    ///
    /// Going through the open machine rather than a bare one built from the
    /// registry is deliberate: a layout can differ per ROM revision, and the
    /// open machine is by construction the right type and revision, so there
    /// is no revision to plumb through and none to get wrong.
    pub fn chunk_map(&mut self, snapshot: &Snapshot) -> Result<ChunkMap, String> {
        let here = self.session.snapshot()?;
        let map = crate::chunks::trace_of(self.session.harness.machine_mut(), snapshot.bytes());
        let restored = self.restore(&here);
        let map = map?;
        restored?;
        Ok(map)
    }

    /// Reset the machine to power-on and zero the frame counter, clearing the
    /// watchpoint/event/hang accumulators (stale after a reset).
    pub fn reset(&mut self) -> Result<(), String> {
        let session = &mut *self.session;
        session.harness.reset();
        session.frame_tick = 0;
        session.hits.clear();
        session.events.clear();
        session.clear_exceptions();
        session.hang_reports.clear();
        if let Some(detector) = session.hang.as_mut() {
            detector.reset();
        }
        Ok(())
    }

    /// Replace the whole live byte of DIP bank `bank`.
    pub fn set_dip_bank_value(&mut self, bank: usize, value: u8) -> Result<(), String> {
        self.session
            .harness
            .machine_mut()
            .set_dip_bank_value(bank, value);
        Ok(())
    }

    /// Set one option within a bank, masking `value` into the bank byte.
    pub fn set_dip_option(&mut self, bank: usize, option: usize, value: u8) -> Result<(), String> {
        self.session
            .harness
            .machine_mut()
            .set_dip_option(bank, option, value);
        Ok(())
    }

    /// Set a DIP option by its name to the choice with the given label. Returns
    /// `false` if no such option/choice exists — the ergonomic path for sweeping
    /// configs (`set_dip("Difficulty", "Hard")`). Note: an option whose `apply`
    /// timing is `OnReset` only takes effect after [`reset`](Self::reset).
    pub fn set_dip_by_name(&mut self, option: &str, choice: &str) -> Result<bool, String> {
        let session = &mut *self.session;
        let banks = session.harness.machine().dip_banks();
        for (bi, bank) in banks.iter().enumerate() {
            for (oi, opt) in bank.options.iter().enumerate() {
                if opt.name == option
                    && let Some(ch) = opt.choices.iter().find(|c| c.label == choice)
                {
                    let value = ch.value;
                    session.harness.machine_mut().set_dip_option(bi, oi, value);
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Apply an *immediate* button edge to the control named `name`. Distinct
    /// from the harness's *scheduled* presses: this fires now, letting a script
    /// drive a timeline imperatively
    /// (`input("coin", true); run_frames(8); input("coin", false)`).
    pub fn input(&mut self, name: &str, pressed: bool) -> Result<(), String> {
        let session = &mut *self.session;
        let id = session.control_id(name)?;
        session
            .harness
            .machine_mut()
            .handle_input(InputEvent::Button { id, pressed });
        Ok(())
    }

    /// Apply an *immediate* absolute analog value (`-1.0..=1.0`) to the control
    /// named `name`.
    pub fn input_axis(&mut self, name: &str, value: f32) -> Result<(), String> {
        let session = &mut *self.session;
        let id = session.control_id(name)?;
        session
            .harness
            .machine_mut()
            .handle_input(InputEvent::Absolute { id, value });
        Ok(())
    }

    /// Apply an *immediate* relative motion delta (pointing-device units) to
    /// the control named `name`.
    ///
    /// This is the only way to drive a trackball or spinner from a script.
    /// Those machines accumulate `Relative` deltas into a wrapping counter and
    /// ignore `Absolute` entirely, so a script that reaches for
    /// [`input_axis`](Self::input_axis) on Marble Madness or Crystal Castles
    /// silently does nothing. Deltas accumulate until the machine drains them,
    /// so sustained motion means one call per frame, not one large call.
    pub fn input_relative(&mut self, name: &str, delta: f32) -> Result<(), String> {
        let session = &mut *self.session;
        let id = session.control_id(name)?;
        session
            .harness
            .machine_mut()
            .handle_input(InputEvent::Relative { id, delta });
        Ok(())
    }

    /// Render the current frame and write it to `path` as an 8-bit RGB PNG.
    ///
    /// Mirrors `disasm frameshot`: render the native buffer, then apply the
    /// machine's declared orientation centrally (so the PNG matches what the
    /// cabinet shows). Raster-only — vector machines render through
    /// `vector_display_list`, the same limitation frameshot has.
    pub fn screenshot(&mut self, path: &str) -> Result<(), String> {
        let png = self.screenshot_png()?;
        std::fs::write(Path::new(path), png).map_err(|e| format!("writing {path}: {e}"))
    }

    /// Render the current frame as PNG bytes in memory, oriented as
    /// [`screenshot`](Self::screenshot) orients it.
    ///
    /// For a host that returns the image inline rather than writing a file
    /// (the MCP server's `screenshot` tool).
    pub fn screenshot_png(&mut self) -> Result<Vec<u8>, String> {
        let session = &mut *self.session;
        let (nw, nh) = session.harness.machine().display_size();
        session.fb.resize(nw as usize * nh as usize * 3, 0);

        // Disjoint field borrows: the render target and the machine.
        let orient = {
            let fb = &mut session.fb;
            let machine = session.harness.machine_mut();
            machine.render_frame(fb);
            machine.orientation()
        };

        oriented_png(&session.fb, nw, nh, orient)
    }
}

/// Encode a native-size RGB24 frame as PNG, turned to the machine's
/// orientation first, as the cabinet shows it.
fn oriented_png(rgb24: &[u8], nw: u32, nh: u32, orient: Orientation) -> Result<Vec<u8>, String> {
    if orient == Orientation::NORMAL {
        encode_png(rgb24, nw, nh)
    } else {
        let (dw, dh) = if orient.swaps_axes() {
            (nh, nw)
        } else {
            (nw, nh)
        };
        let mut oriented = vec![0u8; dw as usize * dh as usize * 3];
        phosphor_core::gfx::apply_orientation(
            rgb24,
            &mut oriented,
            nw as usize,
            nh as usize,
            orient,
        );
        encode_png(&oriented, dw, dh)
    }
    .map_err(|e| format!("encoding PNG: {e}"))
}

/// Encode an RGB24 buffer as an 8-bit RGB PNG. Inlined (like disasm's
/// `gfxsheet::write_png`) rather than depending on the frontend for ~10 lines.
fn encode_png(rgb24: &[u8], width: u32, height: u32) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    write_png(&mut out, rgb24, width, height)?;
    Ok(out)
}

fn write_png(
    writer: impl std::io::Write,
    rgb24: &[u8],
    width: u32,
    height: u32,
) -> std::io::Result<()> {
    let mut encoder = png::Encoder::new(writer, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut png_writer = encoder.write_header().map_err(std::io::Error::other)?;
    png_writer
        .write_image_data(rgb24)
        .map_err(std::io::Error::other)?;
    png_writer.finish().map_err(std::io::Error::other)?;
    Ok(())
}

/// Write 16-bit PCM as a WAV, at `channels` channels interleaved.
///
/// Hand-rolled rather than shared with `disasm`: this crate does not depend on
/// that binary, and the header is fourteen fields.
///
/// The channel count has to come from the machine rather than being assumed:
/// writing a stereo capture with a mono header would play it at half speed with
/// the two channels alternating, and Star Wars is a stereo machine.
fn write_wav_16(path: &str, samples: &[i16], rate: u32, channels: u32) -> std::io::Result<()> {
    use std::io::Write;
    let channels = channels.clamp(1, 2) as u16;
    let block_align = channels * 2;
    let data_len = (samples.len() * 2) as u32;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data_len).to_le_bytes())?;
    f.write_all(b"WAVE")?;
    f.write_all(b"fmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&channels.to_le_bytes())?;
    f.write_all(&rate.to_le_bytes())?;
    f.write_all(&(rate * block_align as u32).to_le_bytes())?;
    f.write_all(&block_align.to_le_bytes())?;
    f.write_all(&16u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&data_len.to_le_bytes())?;
    for s in samples {
        f.write_all(&s.to_le_bytes())?;
    }
    f.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{COIN_ID, stub_machine, stub_session as session};

    /// `Harness::run_frame` applies scheduled input and advances the frame
    /// counter itself, so a caller that drives the machine cycle-by-cycle
    /// (`debug_tick` — the debugger and `disasm trace --cpu`/`--break-pc`)
    /// bypasses both and used to silently drop every scheduled edge. The two
    /// halves are public for exactly that caller; this pins that using them
    /// delivers the same edges, on the same frames, as `run_frame`.
    #[test]
    fn cycle_stepped_driving_applies_the_same_scheduled_input_as_run_frame() {
        let deliveries = |cycle_stepped: bool| {
            let (machine, rec) = stub_machine(true);
            let mut h = Harness::from_machine(machine);
            h.schedule_motion(InputId(7), 2, 3, 1.5);
            for _ in 0..6 {
                if cycle_stepped {
                    // What the cycle loop does in place of `run_frame`.
                    h.apply_scheduled_input();
                    h.machine_mut().debug_tick();
                    h.advance_frame();
                } else {
                    h.run_frame();
                }
            }
            let frame = h.frame_count();
            let motions = rec
                .borrow()
                .inputs
                .iter()
                .filter(|e| matches!(e, InputEvent::Relative { .. }))
                .count();
            (frame, motions)
        };

        // The motion is scheduled for frames 2, 3 and 4.
        assert_eq!(deliveries(false), (6, 3), "frame-loop baseline");
        assert_eq!(deliveries(true), (6, 3), "cycle-stepped driving");
    }

    /// A movie bound through the session replays via `run_frames`, with no extra
    /// call — the property that makes this binding ~20 lines rather than a
    /// parallel playback path.
    #[test]
    fn a_bound_movie_is_delivered_by_run_frames() {
        use phosphor_harness::MovieRecorder;

        let (machine, rec) = stub_machine(true);
        let controls = machine.input_controls();
        let mut r = MovieRecorder::new("stub", "stub", [0u8; 32], controls, Vec::new(), None);
        for frame in 0..6 {
            if frame == 2 || frame == 4 {
                r.push_event(InputEvent::Button {
                    id: COIN_ID,
                    pressed: frame == 2,
                });
            }
            r.advance_frame();
        }
        let movie = r.finish();

        let dir = std::env::temp_dir().join(format!("phosphor-rhai-movie-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("stub.phmi");
        std::fs::write(&path, movie.encode()).expect("write movie");

        let mut s = DebugSession::from_machine(machine);
        s.mutate()
            .unwrap()
            .load_movie(path.to_str().unwrap())
            .expect("load_movie");
        s.mutate().unwrap().run_frames(6).unwrap();

        let buttons = rec
            .borrow()
            .inputs
            .iter()
            .filter(|e| matches!(e, InputEvent::Button { .. }))
            .count();
        assert_eq!(buttons, 2, "the movie's presses were not delivered");
        assert_eq!(s.frame_count(), 6);
        let _ = std::fs::remove_file(&path);
    }

    /// A movie for a different machine is refused *before* the reset, so a
    /// mistyped path cannot quietly destroy the session it was aimed at.
    #[test]
    fn load_movie_refuses_another_machines_recording() {
        use phosphor_harness::MovieRecorder;

        let (machine, _rec) = stub_machine(true);
        let r = MovieRecorder::new(
            "not_the_stub",
            "not_the_stub",
            [0u8; 32],
            machine.input_controls(),
            Vec::new(),
            None,
        );
        let dir = std::env::temp_dir().join(format!("phosphor-rhai-movie-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("wrong.phmi");
        std::fs::write(&path, r.finish().encode()).expect("write movie");

        let mut s = DebugSession::from_machine(machine);
        s.mutate().unwrap().run_frames(3).unwrap();
        let err = s
            .mutate()
            .unwrap()
            .load_movie(path.to_str().unwrap())
            .expect_err("must refuse");
        assert!(err.contains("not_the_stub"), "unhelpful error: {err}");
        assert_eq!(s.frame_count(), 3, "the session was reset despite refusing");
        let _ = std::fs::remove_file(&path);
    }

    /// The lenient bind keeps the machine check: a recording for another
    /// machine is still refused before the reset.
    #[test]
    fn load_movie_lenient_still_refuses_another_machine() {
        use phosphor_harness::MovieRecorder;

        let (machine, _rec) = stub_machine(true);
        let r = MovieRecorder::new(
            "not_the_stub",
            "not_the_stub",
            [0u8; 32],
            machine.input_controls(),
            Vec::new(),
            None,
        );
        let dir = std::env::temp_dir().join(format!("phosphor-rhai-movie-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        // A filename of its own: the sibling refusal test writes "wrong.phmi"
        // into the same per-process scratch dir, and the two run in parallel.
        let path = dir.join("wrong_machine_lenient.phmi");
        std::fs::write(&path, r.finish().encode()).expect("write movie");

        let mut s = DebugSession::from_machine(machine);
        s.mutate().unwrap().run_frames(3).unwrap();
        let err = s
            .mutate()
            .unwrap()
            .load_movie_lenient(path.to_str().unwrap())
            .expect_err("must refuse");
        assert!(err.contains("not_the_stub"), "unhelpful error: {err}");
        assert_eq!(s.frame_count(), 3, "the session was reset despite refusing");
        let _ = std::fs::remove_file(&path);
    }

    /// A recording from another dump of the same machine: strict
    /// `load_movie` refuses it, `load_movie_lenient` binds and replays
    /// it. Needs the real Marble Madness set; skipped without ROMs.
    #[test]
    fn load_movie_lenient_replays_a_different_dumps_recording() {
        use phosphor_harness::{MovieRecorder, roms_dir};

        let Some(roms) = roms_dir() else {
            eprintln!("skipping cross-dump movie test: no ROMs (set PHOSPHOR_ROMS)");
            return;
        };
        let mut s = match DebugSession::open("marblemadness", roms.to_str().unwrap()) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("skipping cross-dump movie test: {e}");
                return;
            }
        };
        s.mutate().unwrap().run_frames(3).unwrap();

        let mut r = MovieRecorder::new(
            "marblemadness",
            "marble",
            [0xBB; 32],
            s.machine().input_controls(),
            Vec::new(),
            None,
        );
        for _ in 0..6 {
            r.advance_frame();
        }
        let dir = std::env::temp_dir().join(format!("phosphor-rhai-movie-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("cross-dump.phmi");
        std::fs::write(&path, r.finish().encode()).expect("write movie");

        let err = s
            .mutate()
            .unwrap()
            .load_movie(path.to_str().unwrap())
            .expect_err("strict must refuse the other dump");
        assert!(err.contains("different ROM set"), "unhelpful error: {err}");
        assert_eq!(s.frame_count(), 3, "the session was reset despite refusing");

        s.mutate()
            .unwrap()
            .load_movie_lenient(path.to_str().unwrap())
            .expect("lenient binds the other dump");
        s.mutate().unwrap().run_frames(6).unwrap();
        assert_eq!(s.frame_count(), 6);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn run_frames_advances_machine_and_frame_count() {
        let (mut s, rec) = session(true);
        assert_eq!(s.frame_count(), 0);
        s.mutate().unwrap().run_frames(3).unwrap();
        assert_eq!(s.frame_count(), 3);
        assert_eq!(rec.borrow().frames, 3);
    }

    #[test]
    fn read_returns_seeded_bytes() {
        let (mut s, _) = session(true);
        assert_eq!(s.read(0, 0x10), Some(0x11));
        assert_eq!(s.read(0, 0x00), Some(0x01));
    }

    #[test]
    fn poke_writes_back_and_read_reflects_it() {
        let (mut s, _) = session(true);
        assert_eq!(s.read(0, 0x20), Some(0x21)); // seed before poke
        assert!(s.mutate().unwrap().poke(0, 0x20, 0xEE).unwrap());
        assert_eq!(s.read(0, 0x20), Some(0xEE)); // poked value overrides seed
    }

    #[test]
    fn poke_without_debug_support_returns_false() {
        let (mut s, _) = session(false);
        assert!(!s.mutate().unwrap().poke(0, 0x20, 0xEE).unwrap());
    }

    #[test]
    fn watchpoint_hit_collected_on_write() {
        let (mut s, _) = session(true);
        let n = s
            .mutate()
            .unwrap()
            .watch(0x40, 1, WatchpointKind::Write, WatchpointCondition::Always)
            .unwrap();
        assert_eq!(n, 1); // the stub exposes one CPU
        s.mutate().unwrap().poke(0, 0x40, 0x99).unwrap(); // write to the watched address queues a hit
        let hits = s.mutate().unwrap().take_hits().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].addr, 0x40);
        assert_eq!(hits[0].value, 0x99);
        assert_eq!(hits[0].cpu_index, 0);
        assert_eq!(hits[0].kind, WatchpointKind::Write);
        // Draining leaves the accumulator empty.
        assert!(s.mutate().unwrap().take_hits().unwrap().is_empty());
    }

    /// A range watch arms every byte it names and nothing past the last one.
    /// The off-by-one at the far end is the failure worth pinning: a range
    /// that covers one byte too few says the game never touched the field it
    /// was pointed at.
    #[test]
    fn a_range_watch_covers_exactly_its_bytes() {
        let (mut s, _) = session(true);
        s.mutate()
            .unwrap()
            .watch(0x40, 4, WatchpointKind::Write, WatchpointCondition::Always)
            .unwrap();
        for addr in [0x40, 0x43, 0x44] {
            s.mutate().unwrap().poke(0, addr, 0x99).unwrap();
        }
        let hits = s.mutate().unwrap().take_hits().unwrap();
        let addrs: Vec<u32> = hits.iter().map(|h| h.addr).collect();
        assert_eq!(addrs, vec![0x40, 0x43], "0x44 is one past the range");
    }

    /// A single-CPU range covers the same bytes, on that CPU only.
    #[test]
    fn a_single_cpu_range_watch_covers_exactly_its_bytes() {
        let (mut s, _) = session(true);
        s.mutate()
            .unwrap()
            .watch_cpu(
                0,
                0x40,
                4,
                WatchpointKind::Write,
                WatchpointCondition::Always,
            )
            .unwrap();
        for addr in [0x41, 0x44] {
            s.mutate().unwrap().poke(0, addr, 0x99).unwrap();
        }
        let addrs: Vec<u32> = s
            .mutate()
            .unwrap()
            .take_hits()
            .unwrap()
            .iter()
            .map(|h| h.addr)
            .collect();
        assert_eq!(addrs, vec![0x41]);
    }

    /// An empty or oversized range is refused, by both entry points, naming
    /// the bound. Zero must not pass as a quiet no-op: see
    /// [`check_watch_len`].
    #[test]
    fn a_watch_range_outside_the_bound_is_refused() {
        let (mut s, _) = session(true);
        for len in [0, MAX_WATCH_LEN + 1] {
            let err = s
                .mutate()
                .unwrap()
                .watch(
                    0x40,
                    len,
                    WatchpointKind::Write,
                    WatchpointCondition::Always,
                )
                .unwrap_err();
            assert!(err.contains(&format!("1 to {MAX_WATCH_LEN}")), "{err}");
            let err = s
                .mutate()
                .unwrap()
                .watch_cpu(
                    0,
                    0x40,
                    len,
                    WatchpointKind::Write,
                    WatchpointCondition::Always,
                )
                .unwrap_err();
            assert!(err.contains(&format!("1 to {MAX_WATCH_LEN}")), "{err}");
        }
        // Nothing was armed by a refused call.
        s.mutate().unwrap().poke(0, 0x40, 0x99).unwrap();
        assert!(s.mutate().unwrap().take_hits().unwrap().is_empty());
    }

    #[test]
    fn clear_watchpoints_stops_hits() {
        let (mut s, _) = session(true);
        s.mutate()
            .unwrap()
            .watch(0x40, 1, WatchpointKind::Write, WatchpointCondition::Always)
            .unwrap();
        s.mutate().unwrap().clear_watchpoints().unwrap();
        s.mutate().unwrap().poke(0, 0x40, 0x99).unwrap();
        assert!(s.mutate().unwrap().take_hits().unwrap().is_empty());
    }

    #[test]
    fn cpu_count_reflects_debug_support() {
        let (mut s, _) = session(true);
        assert_eq!(s.cpu_count(), 1);
        let (mut nod, _) = session(false);
        assert_eq!(nod.cpu_count(), 0);
    }

    #[test]
    fn trace_events_collected_across_frames() {
        let (mut s, _) = session(true);
        s.mutate().unwrap().set_trace(true).unwrap();
        assert!(s.trace_enabled());
        s.mutate().unwrap().run_frames(3).unwrap(); // the stub records one bus event per frame while tracing
        let events = s.mutate().unwrap().take_events().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].addr, Some(0x1234));
        assert_eq!(events[0].value, Some(0x99));
        assert_eq!(events[0].region, Some("test-ram"));
        // Draining leaves the accumulator empty.
        assert!(s.mutate().unwrap().take_events().unwrap().is_empty());
    }

    #[test]
    fn trace_disabled_records_nothing() {
        let (mut s, _) = session(true);
        s.mutate().unwrap().run_frames(3).unwrap();
        assert!(!s.trace_enabled());
        assert!(s.mutate().unwrap().take_events().unwrap().is_empty());
    }

    #[test]
    fn hang_detector_reports_stuck_cpu() {
        // The stub CPU's PC is fixed at 0x1234 → a perpetual hang.
        let (mut s, _) = session(true);
        s.mutate().unwrap().detect_hangs(8, 3).unwrap();
        s.mutate().unwrap().run_frames(5).unwrap();
        let hangs = s.mutate().unwrap().take_hangs().unwrap();
        assert_eq!(hangs.len(), 1); // reports once at threshold, then stays quiet
        assert_eq!(hangs[0].cpu_index, 0);
        assert_eq!(hangs[0].pc, 0x1234);
        assert!(hangs[0].frames_stuck >= 3);
        assert!(s.mutate().unwrap().take_hangs().unwrap().is_empty());
    }

    #[test]
    fn save_and_load_state_round_trip() {
        let (mut s, _) = session(true);
        s.mutate().unwrap().poke(0, 0x50, 0xAA).unwrap();
        assert_eq!(s.read(0, 0x50), Some(0xAA));
        let snap = s.save_state().expect("stub supports save state");
        s.mutate().unwrap().poke(0, 0x50, 0xBB).unwrap();
        assert_eq!(s.read(0, 0x50), Some(0xBB));
        s.mutate().unwrap().load_state(&snap).unwrap();
        assert_eq!(s.read(0, 0x50), Some(0xAA)); // restored to the snapshot
    }

    #[test]
    fn load_state_rejects_bad_data() {
        let (mut s, _) = session(true);
        assert!(s.mutate().unwrap().load_state(&[1, 2, 3]).is_err()); // not a whole number of records
    }

    #[test]
    fn reset_zeroes_frames_and_clears_accumulators() {
        let (mut s, _) = session(true);
        s.mutate().unwrap().set_trace(true).unwrap();
        s.mutate().unwrap().run_frames(3).unwrap();
        assert_eq!(s.frame_count(), 3);
        s.mutate().unwrap().reset().unwrap();
        assert_eq!(s.frame_count(), 0);
        assert!(s.mutate().unwrap().take_events().unwrap().is_empty());
    }

    #[test]
    fn dip_editing() {
        let (mut s, _) = session(true);

        let banks = s.dip_banks();
        assert_eq!(banks.len(), 1);
        assert_eq!(banks[0].name, "TEST");
        assert_eq!(banks[0].options[0].name, "Lives");

        s.mutate().unwrap().set_dip_bank_value(0, 0x05).unwrap();
        assert_eq!(s.dip_bank_value(0), 0x05);

        // Masked option write: Bonus (mask 0x0C) := 0x04 leaves the Lives bits.
        s.mutate().unwrap().set_dip_option(0, 1, 0x04).unwrap();
        assert_eq!(s.dip_bank_value(0) & 0x0C, 0x04);
        assert_eq!(s.dip_bank_value(0) & 0x03, 0x01);

        // By-name setter.
        assert!(s.mutate().unwrap().set_dip_by_name("Lives", "5").unwrap());
        assert_eq!(s.dip_bank_value(0) & 0x03, 0x01);
        assert!(
            !s.mutate()
                .unwrap()
                .set_dip_by_name("Nonexistent", "x")
                .unwrap()
        );
        assert!(!s.mutate().unwrap().set_dip_by_name("Lives", "99").unwrap()); // unknown choice label
    }

    #[test]
    fn pc_regs_and_disasm_route_through_debug_traits() {
        let (mut s, _) = session(true);
        assert_eq!(s.pc(0), Some(0x1234));
        assert_eq!(
            s.regs(0),
            vec![("A".to_string(), 0x42), ("PC".to_string(), 0x1234)]
        );
        assert_eq!(s.disasm(0, 0x1000).as_deref(), Some("NOP"));
    }

    #[test]
    fn input_reaches_handle_input_by_stable_name() {
        let (mut s, rec) = session(true);
        s.mutate().unwrap().input("coin", true).unwrap();
        s.mutate().unwrap().input("coin", false).unwrap();
        s.mutate().unwrap().input_axis("coin", 0.5).unwrap();
        s.mutate().unwrap().input_relative("coin", -3.0).unwrap();
        assert_eq!(
            rec.borrow().inputs,
            vec![
                InputEvent::Button {
                    id: COIN_ID,
                    pressed: true
                },
                InputEvent::Button {
                    id: COIN_ID,
                    pressed: false
                },
                InputEvent::Absolute {
                    id: COIN_ID,
                    value: 0.5
                },
                InputEvent::Relative {
                    id: COIN_ID,
                    delta: -3.0
                },
            ]
        );
    }

    /// A name that matches no control is an error, and the error names the
    /// controls that do exist. This used to be a silent no-op, and what that
    /// cost was a capture of a machine nobody had actually coined up, read as
    /// a broken audio path. See `phosphor-emulator-46lz`.
    #[test]
    fn an_unknown_control_is_an_error_not_a_silent_no_op() {
        let (mut s, rec) = session(true);
        let err = s.mutate().unwrap().input("nonexistent", true).unwrap_err();
        assert!(err.contains("nonexistent"), "{err}");
        assert!(err.contains("coin"), "should list what it does have: {err}");
        assert!(s.mutate().unwrap().input_axis("nonexistent", 0.5).is_err());
        assert!(
            s.mutate()
                .unwrap()
                .input_relative("nonexistent", 1.0)
                .is_err()
        );
        assert!(
            rec.borrow().inputs.is_empty(),
            "a rejected control must reach the machine as nothing at all"
        );
    }

    /// Scheduled motion is a `phosphor-harness` feature, but the only stub
    /// `FrontendMachine` in the workspace lives here — duplicating 300 lines of
    /// double into `harness` for one test would cost more than it buys.
    #[test]
    fn scheduled_motion_feeds_one_delta_per_frame() {
        let (machine, rec) = crate::test_support::stub_machine(true);
        let mut harness = phosphor_harness::Harness::from_machine(machine);
        harness.schedule_motion(COIN_ID, 2, 3, -1.5);
        for _ in 0..6 {
            harness.run_frame();
        }
        assert_eq!(
            rec.borrow().inputs,
            vec![
                InputEvent::Relative {
                    id: COIN_ID,
                    delta: -1.5
                };
                3
            ]
        );
    }

    #[test]
    fn step_returns_boundary_mask() {
        let (mut s, _) = session(true);
        assert_eq!(s.mutate().unwrap().step().unwrap(), 0b1);
    }

    /// Stepping keeps frame accounting: a frame's worth of steps is a frame,
    /// and run_frames finishes a part-stepped frame by stepping, counting it
    /// as the first of its n, so the session ends on a boundary. The stub's
    /// frame is 100 cycles.
    #[test]
    fn stepping_counts_frames_and_run_frames_finishes_a_part_frame() {
        let (mut s, rec) = session(true);
        for _ in 0..100 {
            s.mutate().unwrap().step().unwrap();
        }
        assert_eq!((s.frame_count(), s.frame_tick()), (1, 0));
        assert_eq!(rec.borrow().frames, 0, "no run_frame was called");

        for _ in 0..30 {
            s.mutate().unwrap().step().unwrap();
        }
        assert_eq!((s.frame_count(), s.frame_tick()), (1, 30));
        s.mutate().unwrap().run_frames(2).unwrap();
        assert_eq!((s.frame_count(), s.frame_tick()), (3, 0));
        assert_eq!(
            rec.borrow().frames,
            1,
            "the part frame was stepped out; only the second ran whole"
        );
    }

    #[test]
    fn no_debug_support_yields_none_and_empty() {
        let (mut s, _) = session(false);
        assert_eq!(s.read(0, 0x10), None);
        assert_eq!(s.pc(0), None);
        assert!(s.regs(0).is_empty());
        assert_eq!(s.disasm(0, 0x1000), None);
        assert_eq!(s.mutate().unwrap().step().unwrap(), 0);
    }

    #[test]
    fn out_of_range_cpu_yields_none_and_empty() {
        let (mut s, _) = session(true);
        assert_eq!(s.pc(9), None);
        assert!(s.regs(9).is_empty());
        assert_eq!(s.disasm(9, 0x1000), None);
    }

    #[test]
    fn identity_accessors() {
        let (s, _) = session(true);
        assert_eq!(s.machine_id(), "stub");
        assert_eq!(s.display_size(), (4, 3));
    }

    #[test]
    fn screenshot_writes_a_valid_png() {
        let (mut s, _) = session(true);
        let path = std::env::temp_dir().join("phosphor_script_session_shot.png");
        let _ = std::fs::remove_file(&path);
        s.mutate()
            .unwrap()
            .screenshot(path.to_str().unwrap())
            .unwrap();

        let data = std::fs::read(&path).unwrap();
        assert_eq!(&data[..8], b"\x89PNG\r\n\x1a\n", "PNG magic");
        std::fs::remove_file(&path).unwrap();
    }

    /// A locked session refuses every verb that changes machine state, while
    /// the pure reads keep working. The frontend locks the console surface
    /// while a movie records or replays, so a scripted poke, reset, or input
    /// cannot silently diverge the take.
    ///
    /// Every mutating verb lives on `SessionMut` behind `mutate`, so each
    /// line below pins both halves at once: the verb is reachable only
    /// through the lock, and its locked refusal is an `Err` naming the
    /// reason rather than a silent default. A verb that ever stops
    /// reporting fails to compile here.
    #[test]
    fn locked_session_refuses_every_mutating_verb() {
        use phosphor_core::core::watchpoint::{WatchpointCondition, WatchpointKind};

        fn assert_locked<T>(r: Result<T, String>) {
            assert!(
                matches!(r, Err(e) if e.contains("locked")),
                "a locked verb must report the refusal"
            );
        }

        let (mut s, rec) = session(true);
        assert!(!s.is_locked());
        s.set_locked(true);
        assert!(s.is_locked());

        assert_locked(s.mutate().map(|mut m| m.run_frames(1)));
        assert_locked(s.mutate().map(|mut m| m.capture_audio()));
        assert_locked(
            s.mutate()
                .map(|mut m| m.write_audio("/tmp/phosphor-locked-test.wav")),
        );
        assert_locked(s.mutate().map(|mut m| m.load_movie("nope.phmi")));
        assert_locked(s.mutate().map(|mut m| m.step()));
        assert_locked(s.mutate().map(|mut m| m.poke(0, 0x20, 0xEE)));
        assert_locked(
            s.mutate()
                .map(|mut m| m.watch(0x20, 1, WatchpointKind::Write, WatchpointCondition::Always)),
        );
        assert_locked(s.mutate().map(|mut m| {
            m.watch_cpu(
                0,
                0x20,
                1,
                WatchpointKind::Write,
                WatchpointCondition::Always,
            )
        }));
        assert_locked(s.mutate().map(|mut m| m.clear_watchpoints()));
        assert_locked(s.mutate().map(|mut m| m.take_hits()));
        assert_locked(s.mutate().map(|mut m| m.set_trace(true)));
        assert_locked(s.mutate().map(|mut m| m.take_events()));
        assert_locked(s.mutate().map(|mut m| m.detect_hangs(8, 120)));
        assert_locked(s.mutate().map(|mut m| m.take_hangs()));
        assert_locked(s.mutate().map(|mut m| m.load_state(&[])));
        assert_locked(s.mutate().map(|mut m| m.reset()));
        assert_locked(s.mutate().map(|mut m| m.set_dip_bank_value(0, 0x01)));
        assert_locked(s.mutate().map(|mut m| m.set_dip_option(0, 0, 0x01)));
        assert_locked(s.mutate().map(|mut m| m.set_dip_by_name("Lives", "5")));
        assert_locked(s.mutate().map(|mut m| m.input("coin", true)));
        assert_locked(s.mutate().map(|mut m| m.input_axis("coin", 0.5)));
        assert_locked(s.mutate().map(|mut m| m.input_relative("coin", 1.0)));
        assert_locked(
            s.mutate()
                .map(|mut m| m.screenshot("/tmp/phosphor-locked-test.png")),
        );
        assert_locked(s.mutate().map(|mut m| m.screenshot_png()));
        assert!(
            rec.borrow().inputs.is_empty(),
            "locked input must reach the machine as nothing at all"
        );

        assert_eq!(s.read(0, 0x10), Some(0x11));
        assert_eq!(s.pc(0), Some(0x1234));
        assert!(!s.regs(0).is_empty());
        assert!(s.disasm(0, 0x1000).is_some());
        assert_eq!(s.cpu_count(), 1);
        assert!(!s.device_names().is_empty());
        assert!(!s.trace_enabled());

        s.set_locked(false);
        assert!(s.mutate().unwrap().poke(0, 0x20, 0xEE).unwrap());
        assert!(s.mutate().unwrap().input("coin", true).is_ok());
    }
}
