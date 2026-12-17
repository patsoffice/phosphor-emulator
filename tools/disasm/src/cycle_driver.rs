//! Shared tick-and-confirm driver for per-cycle observation loops.
//!
//! `disasm trace`'s cycle loop owns the only correct instruction-boundary
//! stream: one `debug_tick()` per cycle, with each boundary held back as
//! provisional until the following cycle proves the CPU executed the
//! instruction instead of vectoring to an interrupt. This module extracts
//! that mechanism so the trace renderer and the session profiler hang off
//! the same logic: the driver owns the tick loop, scheduled input, frame
//! advance, and confirmation, while a [`CycleConsumer`] observes
//! boundaries and drains its own per-cycle state (watches, events, stop
//! conditions).

use phosphor_core::core::debug::BusDebug;
use phosphor_harness::Harness;

/// A boundary the CPU really executed: it was still the PC on the cycle
/// after it was observed, so the CPU fetched it rather than vectoring.
///
/// Plain data only. Payloads (rendered lines, register snapshots, shadow
/// stack frames) live in the consumer, keyed by `cpu`.
#[derive(Clone, Copy)]
pub struct ConfirmedBoundary {
    /// Index into the debug bus's CPU list.
    pub cpu: usize,
}

/// One emulated cycle's worth of observation, for the trace renderer or the
/// session profiler to consume.
///
/// Ordering guarantee: the driver confirms the previous cycle before
/// reporting new observations, so at most one boundary per CPU is ever
/// awaiting confirmation. A consumer stash keyed by `cpu` therefore always
/// belongs to the cycle just resolved: entries whose CPU is absent from a
/// `confirm` call were vectored away and are dropped silently.
pub trait CycleConsumer {
    /// Fresh boundaries from this cycle's `debug_tick()`: bit `i` set means
    /// CPU `i` is at an instruction boundary. Read PCs, bytes, and register
    /// snapshots from `bus` now; the borrow does not outlive the call.
    fn observe(&mut self, bus: &dyn BusDebug, boundaries: u32, frame: u64, cycle: u64);

    /// Last cycle's boundaries that survived vectoring exclusion, in
    /// observation order. Stash entries for CPUs absent from the list were
    /// vectored away: drop them without reporting.
    fn confirm(&mut self, confirmed: &[ConfirmedBoundary]);

    /// End of a cycle: drain watchpoint hits and events, write output, and
    /// decide whether the run continues. Returning `false` stops after this
    /// cycle's frame bookkeeping.
    fn end_cycle(&mut self, harness: &mut Harness, frame: u64, cycle: u64) -> bool;

    /// A frame completed (the driver already advanced it). Frame-boundary
    /// observers run here; returning `false` stops the run. `cycle` is the
    /// frame's last cycle, for stop spans.
    fn end_frame(&mut self, harness: &mut Harness, frame_done: u64, cycle: u64) -> bool;
}

/// Drives `debug_tick()` once per cycle over a frame window, holds each
/// boundary back a cycle to exclude vectored-away instructions, applies
/// scheduled input at frame boundaries, and advances frames.
pub struct CycleDriver<'a> {
    harness: &'a mut Harness,
    from_frame: usize,
    frames: usize,
    cycles_per_frame: u64,
    pending: Vec<ConfirmedBoundary>,
}

impl<'a> CycleDriver<'a> {
    /// Frame window `[from_frame, frames)`, as whole frames.
    pub fn new(
        harness: &'a mut Harness,
        from_frame: usize,
        frames: usize,
        cycles_per_frame: u64,
    ) -> Result<Self, String> {
        if cycles_per_frame == 0 {
            return Err(
                "machine reports 0 cycles/frame; the cycle loop (--cpu/--break-pc) is unavailable"
                    .to_string(),
            );
        }
        Ok(Self {
            harness,
            from_frame,
            frames,
            cycles_per_frame,
            pending: Vec::new(),
        })
    }

    /// Run the window to completion (or to the consumer's stop), calling
    /// the consumer at each step.
    pub fn drive(&mut self, consumer: &mut impl CycleConsumer) {
        // The machine clock after seeking `from_frame` whole frames. Each
        // `debug_tick()` advances it by one; frames derive from it via /cpf.
        let start_cycle = self.from_frame as u64 * self.cycles_per_frame;
        let total_ticks = (self.frames - self.from_frame) as u64 * self.cycles_per_frame;
        for tick in 0..total_ticks {
            let cycle = start_cycle + tick;
            // Scripted `--press`/`--move` edges are applied per frame by
            // `Harness::run_frame`, which this loop replaces. Drive the same
            // schedule from the frame boundaries here, or a press aimed past
            // `--from-frame` would never fire.
            if cycle.is_multiple_of(self.cycles_per_frame) {
                self.harness.apply_scheduled_input();
            }
            let boundaries = self.harness.machine_mut().debug_tick();
            let frame = cycle / self.cycles_per_frame;

            // Confirm last cycle's provisional boundaries. A CPU sitting at a
            // boundary samples its interrupt lines before fetching, so it may
            // vector instead of running the instruction at its PC; that is
            // only observable on the following cycle. Anything that vectored
            // is dropped rather than reported as executed.
            if !self.pending.is_empty()
                && let Some(bus) = self.harness.machine_mut().debug_bus()
            {
                let cpus = bus.cpus();
                let mut confirmed = Vec::new();
                for p in self.pending.drain(..) {
                    if cpus
                        .get(p.cpu)
                        .is_some_and(|c| c.1.debug_servicing_interrupt())
                    {
                        continue; // vectored: the instruction never ran
                    }
                    confirmed.push(p);
                }
                consumer.confirm(&confirmed);
            }

            // Report this cycle's fresh boundaries. Pending entries are
            // recorded for every CPU with a boundary bit, so confirmation
            // above covers CPUs the consumer does not observe.
            if boundaries != 0
                && let Some(bus) = self.harness.machine_mut().debug_bus()
            {
                let cpu_count = bus.cpus().len();
                for cpu in 0..cpu_count {
                    if (boundaries >> cpu) & 1 != 0 {
                        self.pending.push(ConfirmedBoundary { cpu });
                    }
                }
                consumer.observe(bus, boundaries, frame, cycle);
            }

            let keep_going = consumer.end_cycle(&mut *self.harness, frame, cycle);
            // Hang detection samples per-CPU PC at frame boundaries (last
            // cycle of a frame). The completed frame index is `cycle / cpf`.
            if (cycle + 1).is_multiple_of(self.cycles_per_frame) {
                self.harness.advance_frame();
                let frame_done = cycle / self.cycles_per_frame;
                if !consumer.end_frame(&mut *self.harness, frame_done, cycle) {
                    break;
                }
            }
            if !keep_going {
                break;
            }
        }
    }
}
