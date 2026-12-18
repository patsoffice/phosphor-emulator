//! Debug inspection traits for interactive debugging of emulated machines.
//!
//! Three layers:
//! - `Debuggable` — any device that can present its register state
//! - `DebugCpu` — CPU-specific capabilities (extends Debuggable)
//! - `BusDebug` — bus-level discovery of all devices and CPUs

use crate::core::address_space::{AccessKind, DebugRead, DebugRegion};
use crate::core::address_space16::AddressSpace16;
use crate::core::watchpoint::{WatchpointCondition, WatchpointHit, WatchpointKind};
use crate::cpu::disasm::DisassembledInstruction;

/// A single CPU register for display in the debug panel.
pub struct DebugRegister {
    /// Register name (e.g., "A", "PC", "SP").
    pub name: &'static str,
    /// Register value (all register widths fit in u64).
    pub value: u64,
    /// Display width in bits (8 or 16), or [`DebugRegister::DECIMAL`].
    pub width: u8,
}

impl DebugRegister {
    /// A `width` marking a row that is a *magnitude* rather than a register: a
    /// clock rate, a rate counter, anything with no fixed bit width. The panel
    /// renders these in decimal with thousands separators instead of hex.
    ///
    /// Zero is the natural spelling because such a row genuinely has no width
    /// in bits, and no real register has one either.
    pub const DECIMAL: u8 = 0;
}

/// Result of disassembling one instruction at a given address.
pub struct DebugDisassembly {
    /// Address of the instruction.
    pub addr: u32,
    /// Raw instruction bytes.
    pub bytes: Vec<u8>,
    /// Formatted instruction text (e.g., "LDA  #$42").
    pub text: String,
    /// Total byte length of the instruction.
    pub byte_len: u8,
}

/// What kind of exception a CPU took, for a debugger deciding whether to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExceptionKind {
    /// Something went wrong: a bus or address error, an illegal opcode, a
    /// divide by zero, a privilege violation. The usual end of a crash.
    Fault,
    /// The program asked for it: a `TRAP`-style instruction, or trace mode.
    Trap,
    /// A hardware interrupt was taken.
    Interrupt,
    /// The CPU stopped for good (on the 68000, a fault while entering a
    /// fault's handler); only a reset recovers.
    Halt,
}

/// One exception a CPU took, as a debugger sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebugException {
    /// Position in the CPU's exception history: 1 for the first it took.
    pub seq: u64,
    pub kind: ExceptionKind,
    /// The vector number.
    pub vector: u8,
    /// What the vector means on this CPU (`"address error"`, `"TRAP #3"`).
    pub label: String,
    /// The address of the instruction that was executing (for an interrupt,
    /// the one about to execute).
    pub pc: u32,
    /// The PC the exception frame saved, which is where a return resumes.
    pub frame_pc: u32,
    /// The status register before the exception.
    pub sr: u16,
    /// The handler address read from the vector (0 for a halt).
    pub handler: u32,
    /// For a bus or address error: the address accessed, and whether it was
    /// a write.
    pub access: Option<(u32, bool)>,
}

/// Any hardware device that can present its state for debug inspection.
///
/// Implemented by CPUs, PIAs, blitters, DACs, and other peripherals.
/// The debugger uses this to display device register panels.
pub trait Debuggable {
    /// Get all registers for display.
    fn debug_registers(&self) -> Vec<DebugRegister>;
}

/// What an instruction at a confirmed boundary does to the call stack, as
/// a profiler sees it.
///
/// Classification is each core's own job because only the core knows its
/// opcode map; the accumulator that consumes this holds no opcode tables.
/// Reported from raw bytes so a boundary costs a word compare rather than
/// a disassembly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowKind {
    /// Anything that is not a call or a return: most instructions.
    Other,
    /// A subroutine call (`JSR`, `BSR`, `CALL`).
    Call,
    /// A return to the caller (`RTS`, `RTR`, `RET`).
    SubroutineReturn,
    /// A return from an interrupt handler (`RTE`, `RTI`, `RETI`).
    InterruptReturn,
}

/// CPU-specific debug capabilities (extends Debuggable).
///
/// Provides program counter access, instruction boundary detection,
/// and disassembly. The debugger uses this for stepping and code display.
pub trait DebugCpu: Debuggable {
    /// Read the current program counter.
    ///
    /// `u32` so 24/32-bit CPUs (M68000) report their full PC; 16-bit CPUs
    /// widen losslessly.
    fn debug_pc(&self) -> u32;

    /// True if the CPU is at an instruction boundary (ready to fetch next opcode).
    fn debug_at_instruction_boundary(&self) -> bool;

    /// True while the CPU is running a hardware-interrupt entry sequence
    /// (stacking registers and fetching the vector) rather than executing an
    /// instruction.
    ///
    /// Needed because "at an instruction boundary" does not mean the
    /// instruction at the PC will run: the CPU samples the interrupt lines at
    /// that boundary and may vector instead. A tracer that logs on the
    /// boundary alone reports an instruction that never executed, which is
    /// invisible in a single trace but silently shifts every later index when
    /// one trace is diffed against another. Observers should therefore treat a
    /// boundary as provisional and confirm it on the following cycle.
    ///
    /// Defaults to `false`, which reproduces the pre-existing behaviour for
    /// CPUs that have not modelled this yet.
    fn debug_servicing_interrupt(&self) -> bool {
        false
    }

    /// What the instruction at the given boundary does to the call stack.
    ///
    /// `addr` is the boundary address and `bytes` the raw instruction bytes
    /// there, so matching is a first-word or first-byte check against the
    /// core's opcode map rather than a disassembly. A session profiler
    /// classifies every confirmed boundary through this to maintain its
    /// shadow stack.
    ///
    /// Defaults to [`FlowKind::Other`], so cores that have not classified
    /// their boundaries yet keep compiling and running: the run still
    /// books cycles, just without call attribution.
    fn debug_flow_kind(&self, addr: u32, bytes: &[u8]) -> FlowKind {
        let _ = (addr, bytes);
        FlowKind::Other
    }

    /// Disassemble one instruction from raw bytes at the given address.
    ///
    /// 16-bit CPUs decode `addr` modulo their 64 KB space; their debuggers
    /// never pass addresses above `0xFFFF`.
    fn debug_disassemble(&self, addr: u32, bytes: &[u8]) -> DisassembledInstruction;

    /// How many exceptions the CPU has taken since it was built. A debugger
    /// polls this cheaply and reads [`Self::debug_recent_exceptions`] only
    /// when it moves.
    ///
    /// Defaults to 0 for CPUs that do not record their exceptions.
    fn debug_exception_count(&self) -> u64 {
        0
    }

    /// The most recent exceptions, oldest first. How many are kept is the
    /// CPU's choice; `seq` says where each sits in the whole history.
    fn debug_recent_exceptions(&self) -> Vec<DebugException> {
        Vec::new()
    }

    /// True when the CPU is between instructions, so a debugger may write its
    /// registers without corrupting an instruction in flight.
    ///
    /// Defaults to [`Self::debug_at_instruction_boundary`]. A CPU with a
    /// waiting state of its own overrides it: a 68000 sitting in `STOP` is
    /// between instructions but not about to fetch, and a debugger that waited
    /// for a fetch boundary there would run the game's interrupt handler
    /// first.
    fn debug_registers_writable(&self) -> bool {
        self.debug_at_instruction_boundary()
    }

    /// Write one register by the name [`Debuggable::debug_registers`] reports
    /// it under (case-insensitive), masking `value` to the register's width.
    ///
    /// This is a debugger write, for a script planting a call: a stack
    /// pointer, argument registers, an entry PC. Implementations refuse unless
    /// [`Self::debug_registers_writable`], because changing registers under an
    /// instruction in flight corrupts it.
    ///
    /// Errors name the problem: an unknown register (listing the valid ones),
    /// or a value the CPU refuses. Defaults to an error for CPUs that do not
    /// implement register writes yet.
    fn debug_set_register(&mut self, name: &str, _value: u64) -> Result<(), String> {
        Err(format!(
            "this CPU does not support register writes (asked for {name:?})"
        ))
    }
}

/// Debug view of a bus and its connected devices.
///
/// The debugger interrogates the bus to discover CPUs and peripherals.
/// Generated by `#[derive(BusDebug)]` on board/system structs.
pub trait BusDebug {
    /// All devices connected to this bus, with contextual names.
    /// CPUs appear here too (they implement Debuggable).
    fn devices(&self) -> Vec<(&str, &dyn Debuggable)>;

    /// CPUs on this bus (for stepping and disassembly).
    fn cpus(&self) -> Vec<(&str, &dyn DebugCpu)>;

    /// Mutable access to the CPU at `index` in [`cpus`](Self::cpus) order,
    /// for a debugger writing registers.
    ///
    /// `#[derive(BusDebug)]` generates this over the same index space as
    /// `cpus()`: local `#[debug_cpu]` fields in declaration order, then the
    /// nested `#[debug_bus]`'s. Defaults to `None`, which a hand-written
    /// impl keeps until it needs register writes.
    fn cpu_mut(&mut self, _index: usize) -> Option<&mut dyn DebugCpu> {
        None
    }

    /// Side-effect-free memory read from a CPU's address space.
    /// Returns `None` for unmapped or I/O addresses.
    ///
    /// Addresses are `u32`; implementations for 16-bit machines return
    /// `None` above `0xFFFF`.
    fn read(&self, cpu_index: usize, addr: u32) -> Option<u8>;

    /// Debug memory write into a CPU's address space.
    ///
    /// Addresses are `u32`; implementations for 16-bit machines ignore
    /// writes above `0xFFFF`.
    fn write(&mut self, cpu_index: usize, addr: u32, data: u8);

    /// Poke a byte as a *debugger* write — a frontend/script poke, as opposed
    /// to a machine-driven store.
    ///
    /// A poke records a
    /// [`DebugAccessSource::Frontend`](crate::core::watchpoint::DebugAccessSource::Frontend)
    /// event in the trace (when tracing is on) so it surfaces in the event trace
    /// instead of masquerading as hardware state. `#[derive(BusDebug)]` routes
    /// this to the address space's tagged `poke`, and the hand-written Namco
    /// boards override it likewise. The default here forwards to
    /// [`write`](Self::write) untagged — used only by machines with no address
    /// space to record into (e.g. minimal test rigs).
    fn poke(&mut self, cpu_index: usize, addr: u32, data: u8) {
        self.write(cpu_index, addr, data);
    }

    /// Side-effect-free memory read with full address semantics: backed
    /// memory (value returned), mapped I/O (reading the live device would
    /// have side effects), or unmapped.
    ///
    /// The default routes through [`read`](Self::read), which cannot
    /// distinguish I/O from unmapped — both report `Unmapped`.
    /// `#[derive(BusDebug)]` overrides this with per-map semantics via
    /// `AddressSpace16::debug_peek`.
    fn peek(&self, cpu_index: usize, addr: u32) -> DebugRead {
        match self.read(cpu_index, addr) {
            Some(value) => DebugRead::Backed {
                value: value as u32,
                width: 1,
                region_id: 0,
            },
            None => DebugRead::Unmapped,
        }
    }

    /// The access kind of the region `addr` lands in, in the address space of
    /// `cpu_index`: what tells RAM from ROM, which [`peek`](Self::peek) does
    /// not. A script's bulk write checks it so a fixture aimed at RAM cannot
    /// patch ROM by a mistyped address.
    ///
    /// `None` when this bus cannot say (no address space for that CPU); a
    /// caller treats that as unknown, not as writable or read-only.
    /// `#[derive(BusDebug)]` answers from each `#[debug_map]`, and forwards
    /// other CPUs to a `#[debug_bus]` field.
    fn region_access(&self, _cpu_index: usize, _addr: u32) -> Option<AccessKind> {
        None
    }

    /// Write to a device register by device index and register offset.
    /// Device indices match the order returned by `devices()`.
    /// Only `#[debug_device]` fields respond; CPU indices are ignored.
    fn write_device_register(&mut self, _device_index: usize, _offset: u16, _data: u8) {}

    /// Reset an individual device by index.
    /// Device indices match the order returned by `devices()`.
    fn reset_device(&mut self, _device_index: usize) {}

    // --- Watchpoint methods (generated by `#[debug_map]` in derive) ---

    /// Consume a pending watchpoint hit from any address space.
    fn take_watchpoint_hit(&mut self) -> Option<WatchpointHit> {
        None
    }

    /// Set a memory watchpoint in the address space of `cpu_index`.
    fn set_watchpoint(&mut self, _cpu_index: usize, _addr: u32, _kind: WatchpointKind) {}

    /// Set a value-conditioned memory watchpoint in the address space of
    /// `cpu_index`. Default no-op; `#[derive(BusDebug)]` and manual impls
    /// route it to the owning address space's `set_watchpoint_cond`.
    fn set_watchpoint_cond(
        &mut self,
        _cpu_index: usize,
        _addr: u32,
        _kind: WatchpointKind,
        _condition: WatchpointCondition,
    ) {
    }

    /// Clear a memory watchpoint in the address space of `cpu_index`.
    fn clear_watchpoint(&mut self, _cpu_index: usize, _addr: u32, _kind: WatchpointKind) {}

    /// Clear all memory watchpoints across all address spaces.
    fn clear_all_watchpoints(&mut self) {}

    /// Get the memory map for a CPU's address space (for region introspection).
    fn memory_map(&self, _cpu_index: usize) -> Option<&AddressSpace16> {
        None
    }

    /// Contiguous spans of `cpu_index`'s address space whose bytes a program
    /// can change: exactly what a save state stores, and what a debugger needs
    /// in order to turn a save chunk's offset into an address.
    ///
    /// Deliberately not folded into [`memory_map`](Self::memory_map), whose
    /// return type is `&AddressSpace16` and which therefore reports nothing at
    /// all for a 68000-class board. This is width-neutral, so a 32-bit space
    /// answers it too.
    ///
    /// Entries come in region-id order, the order a save writes its regions,
    /// and a mirror or bank window over bytes already counted adds none: the
    /// same `is_cpu_writable` rule that decides which regions are saved decides
    /// which are reported, so the two cannot disagree.
    ///
    /// Defaults to empty, which a caller reads as "this bus cannot say" rather
    /// than as "there is no writable memory".
    fn writable_regions(&self, _cpu_index: usize) -> Vec<DebugRegion> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Manual `BusDebug` with only `read`/`write`, exercising the default
    /// `peek`: backed bytes report `Backed`, everything else `Unmapped`
    /// (the default cannot distinguish I/O). Backs a low 16-bit window
    /// and a high 32-bit window to show the widened surface.
    struct ReadOnlyBus;

    impl BusDebug for ReadOnlyBus {
        fn devices(&self) -> Vec<(&str, &dyn Debuggable)> {
            Vec::new()
        }
        fn cpus(&self) -> Vec<(&str, &dyn DebugCpu)> {
            Vec::new()
        }
        fn read(&self, _cpu_index: usize, addr: u32) -> Option<u8> {
            (addr < 0x8000 || (0x00FF_0000..0x00FF_8000).contains(&addr)).then_some(addr as u8)
        }
        fn write(&mut self, _cpu_index: usize, _addr: u32, _data: u8) {}
    }

    #[test]
    fn default_peek_routes_through_read() {
        let bus = ReadOnlyBus;
        assert_eq!(
            bus.peek(0, 0x1234),
            DebugRead::Backed {
                value: 0x34,
                width: 1,
                region_id: 0
            }
        );
        assert_eq!(bus.peek(0, 0x9000), DebugRead::Unmapped);
        // Addresses above 0xFFFF reach the implementation now that the
        // debug surface is u32.
        assert_eq!(
            bus.peek(0, 0x00FF_1234),
            DebugRead::Backed {
                value: 0x34,
                width: 1,
                region_id: 0
            }
        );
        assert_eq!(bus.peek(0, 0x00FF_9000), DebugRead::Unmapped);
    }
}
