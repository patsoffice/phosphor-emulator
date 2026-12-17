//! Session profiler: function-level cycle accounting over a replayed movie.
//!
//! A [`Profiler`] hangs off the shared [`CycleDriver`] as a second consumer
//! beside the trace renderer. It keeps a shadow stack over confirmed
//! instruction boundaries on one CPU: calls push a frame, returns pop one,
//! and the cycles between consecutive confirmed boundaries book to the
//! frame on top. Servicing-interrupt edges push interrupt frames, so
//! handler time (VBLANK included) lands on the handler rather than on the
//! interrupted function.
//!
//! The stack machine ([`Accountant`]) takes plain data, so its unit tests
//! run against synthetic boundary streams with no bus or CPU involved. The
//! [`Profiler`] translates the driver's bus callbacks into those calls: it
//! reads PCs and bytes and classifies them at observation time, and only
//! lets confirmed boundaries move the stack, so a vectored-away
//! instruction books nothing.

// Not yet consumed: the `disasm profile` subcommand wires this up next,
// which is when the public surface stops being dead code.
#![allow(dead_code)]

use std::collections::BTreeMap;

use phosphor_core::core::debug::{BusDebug, FlowKind};
use phosphor_harness::Harness;

use crate::cycle_driver::{ConfirmedBoundary, CycleConsumer};

/// Bytes read per boundary for classification. Ten covers the longest
/// instruction the profiler must classify (the 68000's ten-byte
/// `MOVE.L #,abs.l`); shorter cores simply read fewer meaningful bytes,
/// and `read` reports `None` past unmapped addresses.
const MAX_BOUNDARY_BYTES: usize = 10;

/// Per-routine totals over a profiled run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RoutineStats {
    /// Entries: calls taken plus interrupt takes.
    pub calls: u64,
    /// Cycles spent in the routine itself, excluding open children.
    pub self_cycles: u64,
    /// Cycles from entry to return, including children.
    pub total_cycles: u64,
    /// True when these frames arrived through the servicing-interrupt path
    /// (handlers and vectors) rather than a call instruction.
    pub interrupt: bool,
}

/// One open frame on the shadow stack.
struct Frame {
    /// Routine entry address, filled in from the next confirmed boundary
    /// (so computed call targets need no decoding).
    entry: Option<u32>,
    /// Cycle the frame was pushed.
    start: u64,
    /// Deltas booked while this frame was on top.
    self_time: u64,
    /// True for servicing-interrupt frames.
    interrupt: bool,
}

/// The shadow-stack state machine over plain boundary data.
///
/// Deltas book to the frame on top; an implicit root frame sits at the
/// bottom so no delta ever books nowhere and the root's inclusive time
/// equals the profiled span. A return with nothing above the root, or a
/// return whose kind disagrees with the top frame, is counted as a
/// mismatch and the stack is left (or brought back) in shape rather than
/// skewed silently.
pub struct Accountant {
    stack: Vec<Frame>,
    routines: BTreeMap<u32, RoutineStats>,
    /// Last cycle anything was booked at; deltas measure from here.
    last_cycle: Option<u64>,
    mismatches: u64,
    total_cycles: u64,
}

impl Accountant {
    /// Empty, with no root frame until [`run_start`](Self::run_start).
    pub fn new() -> Self {
        Self {
            stack: Vec::new(),
            routines: BTreeMap::new(),
            last_cycle: None,
            mismatches: 0,
            total_cycles: 0,
        }
    }

    /// Open the implicit root frame at the first observed cycle.
    /// Everything not inside a call belongs to it.
    pub fn run_start(&mut self, cycle: u64) {
        if self.last_cycle.is_some() {
            return;
        }
        self.last_cycle = Some(cycle);
        self.stack.push(Frame {
            entry: None,
            start: cycle,
            self_time: 0,
            interrupt: false,
        });
    }

    /// Open an interrupt frame on a servicing-interrupt rising edge. Books
    /// the cycles since the last booking to the frame underneath first, so
    /// the interrupted function's time stops where the handler's starts.
    pub fn push_interrupt(&mut self, cycle: u64) {
        if let Some(prev) = self.last_cycle {
            let delta = cycle.saturating_sub(prev);
            self.total_cycles += delta;
            if let Some(top) = self.stack.last_mut() {
                top.self_time += delta;
            }
        }
        self.last_cycle = Some(cycle);
        self.stack.push(Frame {
            entry: None,
            start: cycle,
            self_time: 0,
            interrupt: true,
        });
    }

    /// Book one confirmed boundary: the delta since the last booking goes
    /// to the frame on top, the top frame's pending entry resolves to this
    /// PC, then the boundary's own kind pushes a call frame or pops one.
    pub fn confirmed(&mut self, pc: u32, flow: FlowKind, cycle: u64) {
        if let Some(prev) = self.last_cycle {
            let delta = cycle.saturating_sub(prev);
            self.total_cycles += delta;
            if let Some(top) = self.stack.last_mut() {
                top.self_time += delta;
            }
        }
        self.last_cycle = Some(cycle);
        if let Some(top) = self.stack.last_mut()
            && top.entry.is_none()
        {
            top.entry = Some(pc);
        }
        match flow {
            FlowKind::Call => self.stack.push(Frame {
                entry: None,
                start: cycle,
                self_time: 0,
                interrupt: false,
            }),
            FlowKind::SubroutineReturn => self.pop(cycle, false),
            FlowKind::InterruptReturn => self.pop(cycle, true),
            FlowKind::Other => {}
        }
    }

    /// Pop the top frame and attribute it. A return with nothing above the
    /// root, or one whose kind disagrees with the top frame, is a mismatch:
    /// it is counted and the stack is left usable rather than skewed.
    fn pop(&mut self, cycle: u64, interrupt_return: bool) {
        // The root frame is never popped: with nothing above it there is no
        // matching call, so count the edge and leave the bottom in place.
        if self.stack.len() <= 1 {
            self.mismatches += 1;
            return;
        }
        let Some(frame) = self.stack.pop() else {
            self.mismatches += 1;
            return;
        };
        if frame.interrupt != interrupt_return {
            self.mismatches += 1;
        }
        let Some(entry) = frame.entry else {
            self.mismatches += 1;
            return;
        };
        self.attribute(
            entry,
            frame.self_time,
            cycle.saturating_sub(frame.start),
            frame.interrupt,
        );
    }

    /// Attribute frames still open at the end of the run as if they
    /// returned at the last booked cycle, so a movie that ends mid-call
    /// still reports partial inclusive time.
    pub fn finish(&mut self) {
        let Some(last) = self.last_cycle else {
            return;
        };
        while let Some(frame) = self.stack.pop() {
            // An entry that never resolved saw no boundary after its push,
            // so it spans zero cycles; there is nothing to attribute.
            let Some(entry) = frame.entry else {
                continue;
            };
            self.attribute(
                entry,
                frame.self_time,
                last.saturating_sub(frame.start),
                frame.interrupt,
            );
        }
    }

    fn attribute(&mut self, entry: u32, self_time: u64, inclusive: u64, interrupt: bool) {
        let stats = self.routines.entry(entry).or_insert_with(|| RoutineStats {
            interrupt,
            ..RoutineStats::default()
        });
        stats.calls += 1;
        stats.self_cycles += self_time;
        stats.total_cycles += inclusive;
    }

    /// Per-routine totals by entry address, in address order.
    pub fn routines(&self) -> &BTreeMap<u32, RoutineStats> {
        &self.routines
    }

    /// Every inter-boundary delta booked, including handler time.
    pub fn total_cycles(&self) -> u64 {
        self.total_cycles
    }

    /// Unbalanced or kind-mismatched returns seen so far.
    pub fn mismatches(&self) -> u64 {
        self.mismatches
    }
}

impl Default for Accountant {
    fn default() -> Self {
        Self::new()
    }
}

/// One boundary held from observation to confirmation.
struct StashedBoundary {
    pc: u32,
    flow: FlowKind,
    cycle: u64,
}

/// Profiles one CPU as a [`CycleConsumer`]. Reads PCs and bytes and
/// classifies them at observation time, but only lets confirmed boundaries
/// move the [`Accountant`], so a vectored-away instruction books nothing.
/// Servicing-interrupt rising edges open interrupt frames; the matching
/// interrupt return closes them.
pub struct Profiler {
    cpu: usize,
    accountant: Accountant,
    stash: Option<StashedBoundary>,
    in_service: bool,
}

impl Profiler {
    /// Profile the CPU at `index` in the debug bus's CPU list.
    pub fn new(cpu: usize) -> Self {
        Self {
            cpu,
            accountant: Accountant::new(),
            stash: None,
            in_service: false,
        }
    }

    /// Attribute open frames and expose the finished totals.
    pub fn finish(&mut self) {
        self.accountant.finish();
    }

    /// Per-routine totals by entry address, in address order.
    pub fn routines(&self) -> &BTreeMap<u32, RoutineStats> {
        self.accountant.routines()
    }

    /// Every inter-boundary delta booked, including handler time.
    pub fn total_cycles(&self) -> u64 {
        self.accountant.total_cycles()
    }

    /// Unbalanced or kind-mismatched returns seen so far.
    pub fn mismatches(&self) -> u64 {
        self.accountant.mismatches()
    }
}

impl CycleConsumer for Profiler {
    fn observe(&mut self, bus: &dyn BusDebug, boundaries: u32, _frame: u64, cycle: u64) {
        let Some(cpu) = bus.cpus().get(self.cpu).map(|c| c.1) else {
            return;
        };
        self.accountant.run_start(cycle);
        if cpu.debug_servicing_interrupt() {
            if !self.in_service {
                self.in_service = true;
                self.accountant.push_interrupt(cycle);
            }
        } else {
            self.in_service = false;
        }
        if (boundaries >> self.cpu) & 1 != 0 {
            let pc = cpu.debug_pc();
            let mut bytes = [0u8; MAX_BOUNDARY_BYTES];
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = bus.read(self.cpu, pc.wrapping_add(i as u32)).unwrap_or(0);
            }
            let flow = cpu.debug_flow_kind(pc, &bytes);
            self.stash = Some(StashedBoundary { pc, flow, cycle });
        }
    }

    fn confirm(&mut self, confirmed: &[ConfirmedBoundary]) {
        if confirmed.iter().any(|c| c.cpu == self.cpu) {
            if let Some(boundary) = self.stash.take() {
                self.accountant
                    .confirmed(boundary.pc, boundary.flow, boundary.cycle);
            }
        } else {
            // Vectored away: the stashed boundary never executed, so it
            // books nothing and the stack never sees it.
            self.stash = None;
        }
    }

    fn end_cycle(&mut self, _harness: &mut Harness, _frame: u64, _cycle: u64) -> bool {
        true
    }

    fn end_frame(&mut self, _harness: &mut Harness, _frame_done: u64, _cycle: u64) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use phosphor_core::core::debug::{BusDebug, DebugCpu, DebugRegister, Debuggable, FlowKind};
    use phosphor_core::cpu::disasm::DisassembledInstruction;

    use super::*;

    fn stats(accountant: &Accountant, addr: u32) -> RoutineStats {
        accountant
            .routines()
            .get(&addr)
            .copied()
            .unwrap_or_default()
    }

    #[test]
    fn nested_calls_book_self_and_total() {
        let mut accountant = Accountant::new();
        accountant.run_start(90);
        accountant.confirmed(0x1000, FlowKind::Call, 100);
        accountant.confirmed(0x2000, FlowKind::Other, 150);
        accountant.confirmed(0x2050, FlowKind::Call, 250);
        accountant.confirmed(0x3000, FlowKind::Other, 300);
        accountant.confirmed(0x3010, FlowKind::Call, 420);
        accountant.confirmed(0x4000, FlowKind::Other, 450);
        accountant.confirmed(0x4010, FlowKind::SubroutineReturn, 530);
        accountant.confirmed(0x2060, FlowKind::SubroutineReturn, 600);
        accountant.confirmed(0x2070, FlowKind::Other, 700);
        accountant.finish();

        assert_eq!(
            stats(&accountant, 0x4000),
            RoutineStats {
                calls: 1,
                self_cycles: 110,
                total_cycles: 110,
                interrupt: false,
            }
        );
        assert_eq!(
            stats(&accountant, 0x3000),
            RoutineStats {
                calls: 1,
                self_cycles: 240,
                total_cycles: 350,
                interrupt: false,
            }
        );
        assert_eq!(
            stats(&accountant, 0x2000),
            RoutineStats {
                calls: 1,
                self_cycles: 250,
                total_cycles: 600,
                interrupt: false,
            }
        );
        // The root spans the run, so its inclusive time is the whole span.
        assert_eq!(
            stats(&accountant, 0x1000),
            RoutineStats {
                calls: 1,
                self_cycles: 10,
                total_cycles: 610,
                interrupt: false,
            }
        );
        assert_eq!(accountant.total_cycles(), 610);
        assert_eq!(accountant.mismatches(), 0);
    }

    #[test]
    fn recursion_accumulates_per_entry() {
        let mut accountant = Accountant::new();
        accountant.run_start(0);
        accountant.confirmed(0x1000, FlowKind::Call, 0);
        accountant.confirmed(0x5000, FlowKind::Other, 10);
        accountant.confirmed(0x5010, FlowKind::Call, 30);
        accountant.confirmed(0x5000, FlowKind::Other, 40);
        accountant.confirmed(0x5020, FlowKind::SubroutineReturn, 60);
        accountant.confirmed(0x5030, FlowKind::SubroutineReturn, 100);
        accountant.finish();

        assert_eq!(
            stats(&accountant, 0x5000),
            RoutineStats {
                calls: 2,
                self_cycles: 100,
                total_cycles: 130,
                interrupt: false,
            }
        );
        assert_eq!(accountant.total_cycles(), 100);
        assert_eq!(accountant.mismatches(), 0);
    }

    #[test]
    fn interrupt_time_lands_on_the_handler() {
        let mut accountant = Accountant::new();
        accountant.run_start(0);
        accountant.confirmed(0x1000, FlowKind::Call, 0);
        accountant.confirmed(0x2000, FlowKind::Other, 50);
        accountant.push_interrupt(120);
        accountant.confirmed(0x3000, FlowKind::Other, 200);
        accountant.confirmed(0x3010, FlowKind::InterruptReturn, 260);
        accountant.confirmed(0x2040, FlowKind::Other, 300);
        accountant.finish();

        // The 70 cycles before the edge stay with the function; everything
        // after lands on the handler, whose self and inclusive agree.
        assert_eq!(
            stats(&accountant, 0x3000),
            RoutineStats {
                calls: 1,
                self_cycles: 140,
                total_cycles: 140,
                interrupt: true,
            }
        );
        assert_eq!(
            stats(&accountant, 0x2000),
            RoutineStats {
                calls: 1,
                self_cycles: 160,
                total_cycles: 300,
                interrupt: false,
            }
        );
        assert_eq!(accountant.total_cycles(), 300);
        assert_eq!(accountant.mismatches(), 0);
    }

    /// A scripted CPU for driving the [`Profiler`] without a machine.
    struct FakeCpu {
        pc: u32,
        servicing: bool,
        flows: BTreeMap<u32, FlowKind>,
    }

    impl Debuggable for FakeCpu {
        fn debug_registers(&self) -> Vec<DebugRegister> {
            Vec::new()
        }
    }

    impl DebugCpu for FakeCpu {
        fn debug_pc(&self) -> u32 {
            self.pc
        }

        fn debug_at_instruction_boundary(&self) -> bool {
            true
        }

        fn debug_servicing_interrupt(&self) -> bool {
            self.servicing
        }

        fn debug_disassemble(&self, _addr: u32, bytes: &[u8]) -> DisassembledInstruction {
            DisassembledInstruction {
                mnemonic: "",
                operands: String::new(),
                byte_len: 1,
                bytes: {
                    let mut padded = [0u8; 10];
                    let len = bytes.len().min(10);
                    padded[..len].copy_from_slice(&bytes[..len]);
                    padded
                },
                target_addr: None,
            }
        }

        fn debug_flow_kind(&self, addr: u32, _bytes: &[u8]) -> FlowKind {
            self.flows.get(&addr).copied().unwrap_or(FlowKind::Other)
        }
    }

    struct FakeBus {
        cpu: FakeCpu,
    }

    impl BusDebug for FakeBus {
        fn devices(&self) -> Vec<(&str, &dyn Debuggable)> {
            Vec::new()
        }

        fn cpus(&self) -> Vec<(&str, &dyn DebugCpu)> {
            vec![("fake", &self.cpu)]
        }

        fn read(&self, _cpu_index: usize, _addr: u32) -> Option<u8> {
            None
        }

        fn write(&mut self, _cpu_index: usize, _addr: u32, _data: u8) {}
    }

    fn confirm_cpu(profiler: &mut Profiler) {
        profiler.confirm(&[ConfirmedBoundary { cpu: 0 }]);
    }

    #[test]
    fn vectored_boundaries_book_nothing() {
        let mut profiler = Profiler::new(0);
        let mut bus = FakeBus {
            cpu: FakeCpu {
                pc: 0x1000,
                servicing: false,
                flows: BTreeMap::from([(0x2010, FlowKind::InterruptReturn)]),
            },
        };

        profiler.observe(&bus, 1, 0, 100);
        confirm_cpu(&mut profiler);
        bus.cpu.servicing = true;
        profiler.observe(&bus, 0, 0, 110);
        profiler.confirm(&[]);
        bus.cpu.servicing = false;
        bus.cpu.pc = 0x2000;
        profiler.observe(&bus, 1, 0, 150);
        confirm_cpu(&mut profiler);
        bus.cpu.pc = 0x2010;
        profiler.observe(&bus, 1, 0, 200);
        confirm_cpu(&mut profiler);

        // A boundary the CPU vectors away from is stashed, then dropped at
        // confirmation: no frame, no cycles, no routine.
        bus.cpu.pc = 0x2020;
        bus.cpu.flows.insert(0x2020, FlowKind::Call);
        profiler.observe(&bus, 1, 0, 210);
        bus.cpu.servicing = true;
        profiler.confirm(&[]);

        assert_eq!(profiler.total_cycles(), 100);
        assert_eq!(
            profiler
                .routines()
                .get(&0x2000)
                .copied()
                .unwrap_or_default(),
            RoutineStats {
                calls: 1,
                self_cycles: 90,
                total_cycles: 90,
                interrupt: true,
            }
        );
        assert!(!profiler.routines().contains_key(&0x2020));
        assert_eq!(profiler.mismatches(), 0);
    }
}
