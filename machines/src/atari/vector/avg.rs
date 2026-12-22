use phosphor_core::core::AddressSpace16;
use phosphor_core::core::TimingConfig;
use phosphor_core::core::debug_trace::{DebugEvent, DebugEventKind, DebugTraceBuffer};
use phosphor_core::core::display::display_settings;
use phosphor_core::core::machine::Renderable;

use phosphor_core::core::watchpoint::DebugAccessSource;
use phosphor_core::cpu::m6502::M6502;
use phosphor_core::device::avg::{Avg, AvgVariant, VectorMemory};
use phosphor_core::device::dvg::{VectorLine, raster_size_for_field};
use phosphor_macros::{BusDebug, DebugTrace, MemoryRegion, Saveable};

use crate::atari::vector::dvg::rasterize_vectors;

// ---------------------------------------------------------------------------
// Memory regions (shared by AVG-based games: Tempest, etc.)
// ---------------------------------------------------------------------------

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, MemoryRegion)]
pub(crate) enum Region {
    Ram = 1,
    ColorRam = 2,
    Io = 3,
    VectorRam = 4,
    VectorRom = 5,
    ProgramRom = 6,
}

// ---------------------------------------------------------------------------
// Timing constants
// ---------------------------------------------------------------------------

// Master clock: 12.096 MHz
// CPU clock: 12.096 / 8 = 1.512 MHz
// 3 KHz clock: 12.096 MHz / 4096 = 2953.125 Hz
// IRQ: 3 KHz / 12 = 246.09375 Hz → every 6144 CPU cycles
// Frame: ~60 Hz → ~25200 CPU cycles
pub const TIMING: TimingConfig = TimingConfig {
    cpu_clock_hz: 1_512_000,     // 12.096 MHz / 8
    cycles_per_scanline: 25_200, // no scanline hardware; whole frame
    total_scanlines: 1,
    display_width: 580,
    display_height: 570,
    display_aspect: Some((3, 4)),
};

/// The board's crystal and everything divided out of it.
///
/// One 12.096 MHz crystal: the AVG runs off it directly, the 6502 through a
/// divide-by-eight. That single fact is what [`AVG_CYCLES_PER_CPU_CYCLE`] is,
/// and `avg_step_matches_the_declared_crystals` checks the constant against it.
pub fn clock_tree() -> phosphor_core::core::ClockTree {
    use phosphor_core::core::{ClockDomainName as Clk, ClockTree, RootId};
    let mut t = ClockTree::new(12_096_000);
    let cpu = t.add_domain(Clk::Cpu, RootId::MAIN, 1, 8); // 1.512 MHz 6502
    t.add_domain(Clk::Vector, RootId::MAIN, 1, 1); // 12.096 MHz AVG
    t.set_step_domain(cpu);
    // No raster derivation: a vector board has no dot clock, and TIMING's
    // "scanline" is the whole frame.
    t
}

/// IRQ period: master_clock / 4096 / 12 = 246.09375 Hz → 6144 CPU cycles.
pub const IRQ_PERIOD_CYCLES: u64 = 6144;

/// AVG master-clock cycles per CPU cycle. The 12.096 MHz crystal drives the
/// vector generator directly and the 6502 through a divide-by-8.
const AVG_CYCLES_PER_CPU_CYCLE: u32 = 8;

// ---------------------------------------------------------------------------
// Atari AVG board
// ---------------------------------------------------------------------------

/// Shared hardware for Atari AVG-based arcade games (1980–1983).
///
/// Hardware: MOS 6502 @ 1.512 MHz, Atari AVG vector display (color on
/// Tempest, white on Battlezone).
/// Video: 1024×1024 vector display via Analog Vector Generator.
/// Used by: Tempest, Battlezone.
///
/// Each game provides its own memory map, I/O decode, and ROM definitions
/// via a thin wrapper struct that owns this board and implements `Bus`.
#[derive(BusDebug, DebugTrace, Saveable)]
#[save_version(1)]
#[save_tlv]
pub struct AtariAvgBoard {
    #[debug_device("AVG")]
    #[save(id = 1)]
    pub(crate) avg: Avg,

    /// The address space persists its own writable regions: RAM, colour RAM and
    /// vector RAM here.
    #[debug_map(cpu = 0)]
    #[save(id = 2)]
    pub(crate) map: AddressSpace16,

    // IRQ timing (250 Hz periodic)
    #[save(id = 3)]
    pub(crate) clock: u64,
    #[save(id = 4)]
    pub(crate) irq_counter: u64,
    #[save(id = 5)]
    pub(crate) irq_pending: bool,

    // NMI routing (Battlezone): the same 250 Hz divider tick drives the 6502's
    // NMI line as a short pulse instead of the level IRQ, gated by TEST.
    // Construction config, re-applied by the machine's `new`, so not saved.
    #[save_skip]
    pub(crate) tick_drives_nmi: bool,
    /// The self-test switch's TEST line, which gates the 250 Hz NMI off.
    /// Re-driven from the game's own input byte every cycle (see
    /// `AtariDvgBoard::test_asserted`, the same gate on the DVG boards), so
    /// derived state rather than something to save.
    #[save_skip]
    pub(crate) test_asserted: bool,
    /// The NMI pulse, set by the tick and cleared 16 cycles later (long
    /// enough for the CPU to detect the edge). `default` so saves written
    /// before the NMI half existed still load.
    #[save(id = 7, default)]
    pub(crate) nmi_pending: bool,

    // Watchdog (resets if not written within 8 frames)
    #[save(id = 6)]
    pub(crate) watchdog_frame_count: u8,

    /// Vector display (unrotated AVG coordinates).
    ///
    /// Cleared by a load: the frame is redrawn from the restored generator
    /// state rather than resumed part way through.
    #[save_skip(default)]
    pub(crate) display_list: Vec<VectorLine>,

    /// The AVG field the display list is expressed in, from construction.
    /// `render_frame` rasterizes into it; Tempest's is `TIMING`'s 580x570,
    /// Battlezone's 580x400.
    #[save_skip]
    pub(crate) field_width: i32,
    #[save_skip]
    pub(crate) field_height: i32,

    // Debug event ring (observer state — never saved in save states)
    #[debug_events]
    #[save_skip]
    pub(crate) debug_trace: DebugTraceBuffer,
}

impl AtariAvgBoard {
    /// Create a new board with a pre-configured memory map, AVG variant, and
    /// visible area dimensions.
    ///
    /// `visible_width`/`visible_height` define the AVG beam center (half of each).
    /// For Tempest: 580×570.
    pub fn new_with_variant(
        map: AddressSpace16,
        variant: AvgVariant,
        visible_width: i32,
        visible_height: i32,
    ) -> Self {
        let mut board = Self::new(map, visible_width, visible_height);
        board.avg = Avg::with_variant(variant, visible_width, visible_height);
        board
    }

    /// Create a new board with a pre-configured memory map and visible area dimensions.
    ///
    /// `visible_width`/`visible_height` define the AVG beam center (half of each).
    /// For Tempest: 580×570.
    pub fn new(map: AddressSpace16, visible_width: i32, visible_height: i32) -> Self {
        Self {
            avg: Avg::new(visible_width, visible_height),
            map,
            clock: 0,
            irq_counter: 0,
            irq_pending: false,
            tick_drives_nmi: false,
            test_asserted: false,
            nmi_pending: false,
            watchdog_frame_count: 0,
            display_list: Vec::with_capacity(2048),
            field_width: visible_width,
            field_height: visible_height,
            debug_trace: DebugTraceBuffer::new(),
        }
    }

    /// Board work that leads a CPU cycle: the 250 Hz periodic interrupt and
    /// the debugger's access-attribution latch. The CPU lives on the machine,
    /// which passes it in.
    pub fn begin_cycle(&mut self, cpu: &M6502) {
        // Interrupt generation: 250 Hz periodic.
        //
        // Compare before incrementing. Incrementing first makes the counter
        // reach the period on cycle N-1, so the assert lands one cycle before
        // the reference's, which puts it at exact multiples of the period from
        // reset. Invisible until an instruction boundary falls inside that
        // one-cycle window, and then the CPU takes the interrupt an instruction
        // sooner than the hardware would. See `phosphor-emulator-mtme`.
        //
        // The same divider tick drives both lines: a level IRQ the game
        // acknowledges (Tempest), or a short NMI pulse gated by TEST
        // (Battlezone). The counter keeps running while TEST holds the NMI
        // off, because the hardware gate is on the interrupt line and not on
        // the divider.
        if self.irq_counter >= IRQ_PERIOD_CYCLES {
            self.irq_counter = 0;
            if self.tick_drives_nmi {
                self.nmi_pending = !self.test_asserted;
            } else {
                self.irq_pending = true;
            }
            if self.debug_trace.enabled() {
                self.debug_trace.record(DebugEvent {
                    cpu_index: Some(0),
                    detail: Some(if self.tick_drives_nmi {
                        "250 Hz NMI"
                    } else {
                        "250 Hz IRQ"
                    }),
                    ..DebugEvent::new(
                        self.clock,
                        DebugAccessSource::Unknown,
                        DebugEventKind::InterruptAssert,
                    )
                });
            }
        }
        // Clear the NMI pulse after 16 cycles (long enough for the CPU to
        // detect the edge), the DVG boards' own pulse width.
        if self.nmi_pending && self.irq_counter == 16 {
            self.nmi_pending = false;
        }
        self.irq_counter += 1;

        // Latch debug attribution context (cycle + instruction PC) before
        // CPU execution — bus dispatch cannot read CPU state mid-tick.
        // Both watchpoint hits and trace events draw PC from this latch.
        if self.map.has_any_watchpoints() || self.debug_trace.enabled() {
            let pc = cpu.at_instruction_boundary().then_some(cpu.pc as u32);
            self.map.latch_access_context(self.clock, pc);
        }

        self.step_avg();
    }

    /// Board work after the CPU's cycle.
    pub fn end_cycle(&mut self) {
        self.clock += 1;
    }

    /// Record a main-bus write event from a game wrapper's `Bus::write`.
    /// Maps the shared AVG-platform I/O layout to event kinds; cheap no-op
    /// while tracing is disabled.
    pub(crate) fn trace_main_write(&mut self, addr: u16, data: u8) {
        if !self.debug_trace.enabled() {
            return;
        }
        let (kind, device, detail) = match addr {
            // AVG GO is recorded by trigger_avg itself.
            0x4800 => return,
            0x5000 => (
                DebugEventKind::Watchdog,
                None,
                Some("watchdog cleared + IRQ ack"),
            ),
            0x5800 => (
                DebugEventKind::DeviceWrite,
                Some("AVG"),
                Some("vector generator reset"),
            ),
            _ => match self.map.page(addr).region_id {
                Region::IO => (DebugEventKind::IoWrite, None, None),
                _ => (DebugEventKind::MemoryWrite, None, None),
            },
        };
        self.debug_trace.record(DebugEvent {
            cpu_index: Some(0),
            pc: self.map.latched_pc(),
            addr: Some(addr as u32),
            value: Some(data as u32),
            width: 1,
            region: self.map.region_at(addr).map(|r| r.name),
            device,
            detail,
            ..DebugEvent::new(self.clock, DebugAccessSource::Cpu(0), kind)
        });
    }

    /// VGGO: restart the vector generator at the top of the list.
    ///
    /// The generator then runs on its own clock from [`step_avg`], so this only
    /// restarts it, dropping whatever it had drawn since the last frame
    /// boundary. Tempest's list loops forever and the branch back to address 0
    /// is what delimits a frame; a partial pass is not one.
    ///
    /// [`step_avg`]: Self::step_avg
    pub fn trigger_avg(&mut self) {
        if self.debug_trace.enabled() {
            self.debug_trace.record(DebugEvent {
                cpu_index: Some(0),
                pc: self.map.latched_pc(),
                device: Some("AVG"),
                detail: Some("vector generator start"),
                ..DebugEvent::new(
                    self.clock,
                    DebugAccessSource::Cpu(0),
                    DebugEventKind::DeviceWrite,
                )
            });
        }
        self.avg.go();
        self.avg.take_display_list();
    }

    /// Advance the vector generator alongside the CPU.
    ///
    /// The 12.096 MHz crystal drives the generator directly and the 6502
    /// through a divide-by-8, so one CPU cycle is eight AVG cycles. The
    /// generator reads vector RAM live, so the CPU's writes land between states
    /// the way they do on hardware rather than being frozen at the GO write.
    ///
    /// The AVG has a 13-bit (8 KB) byte address space:
    ///   0x0000–0x0FFF  Vector RAM (4 KB)
    ///   0x1000–0x1FFF  Vector ROM (4 KB)
    pub fn step_avg(&mut self) {
        let mem = VectorMemory::split(
            self.map.region_data(Region::VectorRam),
            self.map.region_data(Region::VectorRom),
            0x1000,
        );

        // Color RAM is read live too: the game rewrites it while the generator
        // is running, and a colour latched by strobe2 is looked up at the draw.
        // A board with no color RAM (Battlezone's tube is white) hands over
        // zeroes; its variant never consults the slice.
        let mut color_ram = [0u8; 16];
        if self.map.has_backing(Region::ColorRam) {
            let data = self.map.region_data(Region::ColorRam);
            let len = data.len().min(16);
            color_ram[..len].copy_from_slice(&data[..len]);
        }

        if self.avg.step(AVG_CYCLES_PER_CPU_CYCLE, &mem, &color_ram) {
            // Branched back to address 0: that pass over the list is a frame.
            self.display_list = self.avg.take_display_list();
        }
    }

    /// Reset board state. CPU reset must be done separately by the wrapper.
    pub fn reset(&mut self) {
        self.avg.reset();
        self.irq_pending = false;
        self.irq_counter = 0;
        self.nmi_pending = false;
        self.watchdog_frame_count = 0;
        self.display_list.clear();
    }

    pub fn render_frame(&self, buffer: &mut [u8]) {
        let field = (self.field_width as u32, self.field_height as u32);
        let (rw, rh) = raster_size_for_field(field.0, field.1);
        // flip_y: the display list is Y-up, as the renderers expect, and a
        // framebuffer's row 0 is its top. What comes out is the finished
        // picture, so the machine declares no orientation for the frontend to
        // apply over it; see `TempestSystem::orientation`.
        rasterize_vectors(
            &self.display_list,
            buffer,
            rw,
            rh,
            field,
            true,
            // The viewer's settings, minus the glow this path cannot afford.
            &display_settings().without_halation(),
        );
    }

    /// Whether the CPU is at an instruction boundary (for debug stepping). It
    /// lives on the machine, which passes it back in.
    pub fn instruction_boundaries(cpu: &M6502) -> u32 {
        u32::from(cpu.at_instruction_boundary())
    }
}

impl Renderable for AtariAvgBoard {
    fn display_size(&self) -> (u32, u32) {
        TIMING.display_size()
    }

    fn display_aspect(&self) -> Option<(u32, u32)> {
        TIMING.display_aspect()
    }

    fn render_frame(&self, buffer: &mut [u8]) {
        self.render_frame(buffer);
    }

    fn vector_display_list(&self) -> Option<&[VectorLine]> {
        Some(&self.display_list)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use phosphor_core::core::AccessKind;

    /// A Battlezone-like map: RAM, I/O, and the vector regions, but no color
    /// RAM (the tube is white and the board must step without one).
    fn board_without_color() -> AtariAvgBoard {
        let mut map = AddressSpace16::new();
        map.region(Region::Ram, "RAM", 0x0000, 0x0400, AccessKind::ReadWrite)
            .region(Region::Io, "I/O", 0x0800, 0x1800, AccessKind::Io)
            .region(
                Region::VectorRam,
                "Vector RAM",
                0x2000,
                0x1000,
                AccessKind::ReadWrite,
            )
            .region(
                Region::VectorRom,
                "Vector ROM",
                0x3000,
                0x1000,
                AccessKind::ReadOnly,
            );
        let mut board = AtariAvgBoard::new_with_variant(map, AvgVariant::Battlezone, 580, 400);
        board.tick_drives_nmi = true;
        board
    }

    /// The NMI tick fires on the same divider as the IRQ: pending after one
    /// period, cleared 16 cycles later, and the IRQ line stays quiet.
    #[test]
    fn nmi_routing_pulses_once_per_period() {
        let mut b = board_without_color();
        let cpu = M6502::new();
        for _ in 0..IRQ_PERIOD_CYCLES + 1 {
            b.begin_cycle(&cpu);
            b.end_cycle();
        }
        assert!(b.nmi_pending, "the tick raises the NMI pulse");
        assert!(!b.irq_pending, "the IRQ line stays quiet");
        for _ in 0..16 {
            b.begin_cycle(&cpu);
            b.end_cycle();
        }
        assert!(!b.nmi_pending, "the pulse clears 16 cycles later");
    }

    /// TEST holds the NMI off without stopping the divider: the pulse is
    /// skipped that period and returns the next.
    #[test]
    fn test_asserted_gates_the_nmi_pulse() {
        let mut b = board_without_color();
        b.test_asserted = true;
        let cpu = M6502::new();
        for _ in 0..IRQ_PERIOD_CYCLES + 1 {
            b.begin_cycle(&cpu);
            b.end_cycle();
        }
        assert!(!b.nmi_pending, "gated off while TEST is asserted");
        b.test_asserted = false;
        for _ in 0..IRQ_PERIOD_CYCLES {
            b.begin_cycle(&cpu);
            b.end_cycle();
        }
        assert!(b.nmi_pending, "back the next period");
    }

    /// IRQ routing is unchanged: the tick raises the level IRQ and never the
    /// NMI pulse.
    #[test]
    fn irq_routing_is_unchanged() {
        // Tempest's region layout (with color RAM): the default routing is
        // the level IRQ.
        let mut map = AddressSpace16::new();
        map.region(Region::Ram, "RAM", 0x0000, 0x0800, AccessKind::ReadWrite)
            .region(
                Region::ColorRam,
                "Color RAM",
                0x0800,
                0x100,
                AccessKind::ReadWrite,
            )
            .region(
                Region::VectorRam,
                "Vector RAM",
                0x2000,
                0x1000,
                AccessKind::ReadWrite,
            )
            .region(
                Region::VectorRom,
                "Vector ROM",
                0x3000,
                0x1000,
                AccessKind::ReadOnly,
            );
        let mut b = AtariAvgBoard::new(map, 580, 570);
        let cpu = M6502::new();
        for _ in 0..IRQ_PERIOD_CYCLES + 1 {
            b.begin_cycle(&cpu);
            b.end_cycle();
        }
        assert!(b.irq_pending);
        assert!(!b.nmi_pending);
    }

    /// A color-RAM-less board steps the generator without panicking: without
    /// the `has_backing` guard this fails in `region_data`.
    #[test]
    fn step_avg_runs_without_color_ram() {
        let mut b = board_without_color();
        b.avg.go();
        for _ in 0..100 {
            b.step_avg();
        }
    }

    /// `AVG_CYCLES_PER_CPU_CYCLE` is a hand-derived integer sitting in a
    /// comment. It is the ratio between two domains of the declared tree, so
    /// derive it there and hold the constant to it.
    #[test]
    fn avg_step_matches_the_declared_crystals() {
        let t = clock_tree();
        let avg = t
            .find(phosphor_core::core::ClockDomainName::Vector)
            .expect("the tree declares an AVG domain");
        let (num, den) = t.domain(avg).step_ratio();
        assert_eq!(den, 1, "the AVG is a whole multiple of the CPU clock");
        assert_eq!(
            num, AVG_CYCLES_PER_CPU_CYCLE,
            "AVG_CYCLES_PER_CPU_CYCLE says {AVG_CYCLES_PER_CPU_CYCLE}, but the \
             declared crystals divide out to {num}"
        );
    }

    mod debug_events {
        use super::*;

        /// Minimal Tempest-like map: RAM, color RAM, I/O (covers the
        /// watchdog at 0x5000 and AVG reset at 0x5800), and the vector
        /// regions trigger_avg requires.
        fn board() -> AtariAvgBoard {
            let mut map = AddressSpace16::new();
            map.region(Region::Ram, "RAM", 0x0000, 0x0800, AccessKind::ReadWrite)
                .region(
                    Region::ColorRam,
                    "Color RAM",
                    0x0800,
                    0x0100,
                    AccessKind::ReadWrite,
                )
                .region(
                    Region::VectorRam,
                    "Vector RAM",
                    0x2000,
                    0x1000,
                    AccessKind::ReadWrite,
                )
                .region(
                    Region::VectorRom,
                    "Vector ROM",
                    0x3000,
                    0x1000,
                    AccessKind::ReadOnly,
                )
                .region(Region::Io, "I/O", 0x4800, 0x1800, AccessKind::Io);
            AtariAvgBoard::new(map, 580, 570)
        }

        #[test]
        fn tracing_disabled_records_nothing() {
            let mut b = board();
            b.trace_main_write(0x5000, 0x00);
            b.trigger_avg();
            assert!(b.debug_trace.is_empty());
        }

        #[test]
        fn trigger_avg_records_vector_generator_start() {
            let mut b = board();
            b.debug_trace.set_enabled(true);

            b.trigger_avg();

            let events = b.debug_trace.events();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].kind, DebugEventKind::DeviceWrite);
            assert_eq!(events[0].device, Some("AVG"));
            assert_eq!(events[0].detail, Some("vector generator start"));
        }

        #[test]
        fn write_kinds_map_by_address_and_region() {
            let mut b = board();
            b.debug_trace.set_enabled(true);

            b.trace_main_write(0x5000, 0x00); // watchdog + IRQ ack
            b.trace_main_write(0x5800, 0x00); // AVG reset
            b.trace_main_write(0x0100, 0x42); // RAM
            b.trace_main_write(0x4800, 0xFF); // AVG GO: recorded by trigger only

            let events = b.debug_trace.events();
            assert_eq!(events.len(), 3);
            assert_eq!(events[0].kind, DebugEventKind::Watchdog);
            assert_eq!(events[0].detail, Some("watchdog cleared + IRQ ack"));
            assert_eq!(events[1].kind, DebugEventKind::DeviceWrite);
            assert_eq!(events[1].device, Some("AVG"));
            assert_eq!(events[1].detail, Some("vector generator reset"));
            assert_eq!(events[2].kind, DebugEventKind::MemoryWrite);
        }
    }
}
