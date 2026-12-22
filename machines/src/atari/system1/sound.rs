//! Atari System 1 sound board: an M6502 with a YM2151 (OPM FM) and a POKEY,
//! talking to the 68010 main CPU through a pair of one-byte latches. The board
//! is shared unchanged across the System 1 catalog (Marble Madness, Road
//! Runner, …); games that carry speech add a TMS5220 behind a VIA6522 at
//! `0x1000-0x100F`, enabled by the `speech` construction flag.
//!
//! The board owns the M6502 and implements [`Bus`] for it (a 16-bit space), in
//! the same shape as the Gottlieb sound board. The main CPU reaches it only
//! through the public latch methods: it writes a command (which pulses the
//! 6502's NMI), polls/reads the response, and drives the 6502's reset line.
//!
//! ## Sound-CPU memory map (mirrors folded out)
//! ```text
//!   0000-0FFF  RAM (mirror 2000)
//!   1000-100F  VIA6522 + TMS5220 speech (only when `speech` is set)
//!   1800-1801  YM2151 (address / data; reads return status)
//!   1810       R command latch (from main, clears the pending flag)
//!              W response latch (to main, raises main IRQ6)
//!   1820       R coin / buffer-status port    1820-1827 W addressable output latch
//!   1870-187F  POKEY
//!   4000-FFFF  ROM
//! ```
//! IRQ = YM2151 timer (or POKEY); NMI = a new command from the main CPU.

use phosphor_core::core::bus::InterruptState;
use phosphor_core::core::{
    AccessKind, AddressSpace16, Bus, BusMaster, ClockDomainName as Clk, ClockTree, DomainId,
};
use phosphor_core::cpu::Cpu;
use phosphor_core::cpu::m6502::M6502;
use phosphor_core::device::pokey::Pokey;
use phosphor_core::device::tms5220::Tms5220;
use phosphor_core::device::via6522::Via6522;
use phosphor_core::device::ym2151::Ym2151;
use phosphor_macros::{BusDebug, MemoryRegion, Saveable};

/// Sound CPU clock: 14.318181 MHz / 8 = 1.789772 MHz. POKEY runs at the same
/// rate; the YM2151 runs at /4 = twice the sound CPU, so its timers advance two
/// chip clocks per sound-CPU cycle.
pub const SOUND_CLOCK_HZ: u32 = 1_789_772;
const YM_CLOCKS_PER_TICK: u32 = 2;

/// Debug index of the sound 6502 within the System 1 machines that carry this
/// board.
///
/// Every one of them is a 68010 (index 0) plus this board, and the board already
/// names itself [`BusMaster::Cpu(1)`](BusMaster) on every bus access, so the
/// index is a property of its place in those machines. The same fact is what
/// `#[debug_map(cpu = 1)]` and `#[debug_cpu(..., index = 1)]` below state to the
/// derive; all three move together.
pub const SOUND_CPU_INDEX: usize = 1;

fn audio_sample_rate_hz() -> u32 {
    phosphor_core::audio::host_sample_rate() as u32
}

/// TMS5220 clock base: 14.318181 MHz / 2. Port B bit 4 selects the final
/// divider (÷11 nominal or ÷9), giving the two speech pitches the game uses.
const TMS_CLOCK_BASE_HZ: u32 = 7_159_090;

/// The TMS5220 master clock selected by Port B bit 4: `base / (16 - (5 | pb4<<1))`
/// → ÷11 = 650.8 kHz when clear, ÷9 = 795.5 kHz when set.
fn tms_clock_for_pb4(pb4: bool) -> u32 {
    let sel = 5 | if pb4 { 2 } else { 0 };
    TMS_CLOCK_BASE_HZ / (16 - sel)
}

/// The optional speech hardware: a TMS5220 reached through a VIA6522 mapped at
/// sound `0x1000-0x100F` (the SNDEXT window). Present only on speech games (Road
/// Runner et al.); absent on Marble. The wiring follows the System 1 board:
/// Port A is the TMS data / status byte, and Port B carries the `/WS` (D0) and
/// `/RS` (D1) strobes plus the TMS `/READY` (D2) and `/INT` (D3) status the
/// sound CPU polls.
#[derive(Saveable)]
#[save_version(1)]
#[save_tlv]
#[save_after_load(resync_tms_clock)]
struct Speech {
    #[save(id = 1)]
    via: Via6522,
    #[save(id = 2)]
    tms: Tms5220,
    /// The board's clock tree, stepped in *sound-CPU* cycles.
    ///
    /// The declaration in [`clock_tree`](crate::atari::system1::board::clock_tree) is
    /// the same one the registry test checks; only the reference differs.
    /// `set_step_domain` renominates the sound 6502 as the domain ratios are
    /// expressed against, because that is what this section's loop counts in:
    /// [`tick`](Self::tick) runs once per sound-CPU cycle.
    ///
    /// The clock Port B bit 4 selects travels as the domain's own ratio, so it
    /// needs no field of its own.
    #[save(id = 3)]
    clocks: ClockTree,
    /// A handle into the clock tree, which is itself saved.
    #[save_skip]
    tms_dom: DomainId,
}

impl Speech {
    fn new() -> Self {
        let mut clocks = crate::atari::system1::board::clock_tree();
        let sound = clocks.find(Clk::SoundCpu).expect("declared sound domain");
        clocks.set_step_domain(sound);
        let tms_dom = clocks.find(Clk::Speech).expect("declared speech domain");
        let mut speech = Self {
            via: Via6522::new(),
            tms: Tms5220::new(),
            clocks,
            tms_dom,
        };
        speech.select_clock(false);
        speech
    }

    fn reset(&mut self) {
        self.via.reset();
        self.tms.reset();
        self.clocks.reset();
        self.select_clock(false);
    }

    /// Apply the clock Port B bit 4 selects, to the domain and the device
    /// together.
    fn select_clock(&mut self, pb4: bool) {
        let hz = tms_clock_for_pb4(pb4);
        self.clocks.set_domain_hz(self.tms_dom, hz);
        self.tms.set_clock(hz);
    }

    /// The TMS master clock currently selected.
    fn tms_clock_hz(&self) -> u32 {
        self.clocks.hz(self.tms_dom) as u32
    }

    /// Step the speech section for one sound-CPU cycle: the VIA at phase 2, and
    /// the TMS at its own (variable) master clock.
    ///
    /// The 6522 shares the sound 6502's bus and takes its phase 2 from the same
    /// clock, so its timers advance once per call rather than through a domain.
    fn tick(&mut self) {
        self.via.tick();
        if self.clocks.tick(self.tms_dom) {
            self.tms.tick();
        }
    }

    /// Read a VIA register (offset 0-15). Reading Port A/B first refreshes the
    /// input pins the TMS drives, so the CPU sees live status.
    fn read(&mut self, offset: u16) -> u8 {
        match offset & 0x0F {
            // Port B: D2 = TMS /READY, D3 = TMS /INT (both active-low, so a low
            // bit means "ready" / "interrupting").
            0x0 => {
                let ready = if self.tms.ready() { 0 } else { 1 << 2 };
                let intr = if self.tms.int_asserted() { 0 } else { 1 << 3 };
                self.via.set_pb_input(ready | intr);
                self.via.read(0)
            }
            // Port A: the TMS status register (read on the /RS strobe).
            0x1 | 0x0F => {
                self.via.set_pa_input(self.tms.status_r());
                self.via.read(offset)
            }
            _ => self.via.read(offset),
        }
    }

    /// Write a VIA register. A Port A write presents a speech-data byte to the
    /// TMS (latched on /WS on real hardware). A Port B write also drives the
    /// clock-select line (bit 4), which retunes the TMS master clock.
    fn write(&mut self, offset: u16, data: u8) {
        self.via.write(offset, data);
        if matches!(offset & 0x0F, 0x1 | 0x0F) {
            self.tms.data_w(data);
        }
        if offset & 0x0F == 0 {
            // Port B bit 4 (an output pin) selects the TMS master clock. The
            // domain and the device move together, in one call.
            let pb4 = self.via.read_output_b() & 0x10 != 0;
            if tms_clock_for_pb4(pb4) != self.tms_clock_hz() {
                self.select_clock(pb4);
            }
        }
    }

    fn irq(&self) -> bool {
        self.via.irq()
    }

    fn drain_audio(&mut self) -> Vec<f32> {
        self.tms.drain_audio()
    }

    /// Re-sync the TMS resampler to the restored clock.
    ///
    /// The domain comes back at whatever rate Port B bit 4 had selected,
    /// because the tree saves its live ratio, but the device's own clock is
    /// configuration and is not part of its save state, so it is handed back
    /// from the tree.
    fn resync_tms_clock(&mut self) {
        let hz = self.tms_clock_hz();
        self.tms.set_clock(hz);
    }
}

/// Regions of the sound 6502's 64 KB space.
///
/// The I/O windows carry no bytes; they are here so a watchpoint hit and a
/// memory viewer can name what answers at an address instead of reporting it
/// unmapped. Decode inside `Io` is finer than a region can be (four latches
/// picked out of address bits 4 through 6), which is what the `Bus` impl below
/// still does by hand.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, MemoryRegion)]
pub enum Region {
    Ram = 1,
    /// The SNDEXT window, mapped only on the boards that fit speech.
    Speech = 2,
    Io = 3,
    Rom = 4,
}

#[derive(BusDebug, Saveable)]
#[save_version(1)]
#[save_tlv]
pub struct AtariSystem1Sound {
    /// `index = 1` is [`SOUND_CPU_INDEX`] spelled as a literal, which is what
    /// the attribute parser takes.
    ///
    /// `BusDebug` is derived here rather than left to the machine: the sound
    /// 6502 is a field of *this* struct, so a derive running on the main board
    /// could never see it, and until it did, `cpu_count()` was 1 and every
    /// per-CPU debug call reached only the 68010. The machine merges this tree
    /// in with `#[debug_bus]` on its own `sound` field.
    #[debug_cpu("M6502 (sound)", index = 1)]
    #[save(id = 1)]
    cpu: M6502,
    /// Everything the sound CPU talks to. Held apart from the CPU so a cycle
    /// dispatches at a concrete bus rather than a trait object -- see
    /// `docs/designs/concrete-bus-dispatch.md`.
    #[debug_bus]
    #[save(id = 2)]
    bus: AtariSystem1SoundBus,
}

/// The sound 6502's bus: POKEY, YM2151, optional speech, memory, and the
/// inter-CPU latches.
///
/// Version 2 moved RAM and ROM into the address space, so id 1 is now the
/// space's own body rather than a flat 4 KB of RAM.
#[derive(BusDebug, Saveable)]
#[save_version(2)]
#[save_tlv]
struct AtariSystem1SoundBus {
    /// RAM, ROM, and named (byte-less) entries for the I/O windows.
    ///
    /// This is what carries watchpoints and the write-event ring on the sound
    /// side: before it, `watch_cpu`, `hits()` and `events()` could not see a
    /// single sound-CPU access, because the bus indexed plain arrays and there
    /// was nothing between the CPU and the bytes to observe it.
    #[debug_map(cpu = 1)]
    #[save(id = 1)]
    map: AddressSpace16,
    #[save(id = 2)]
    pokey: Pokey,
    #[save(id = 3)]
    ym: Ym2151,
    /// TMS5220 speech behind a VIA6522 at `0x1000-0x100F` — present only on
    /// speech games (Road Runner et al.), `None` on Marble.
    ///
    /// An `Option` field is on the wire exactly when it is fitted, so a Marble
    /// save and a Road Runner save differ by the id being there rather than by
    /// a trailing length.
    #[save(id = 4)]
    speech: Option<Speech>,
    /// Addressable output latch (LS259): bit 0 = YM reset (unused here),
    /// bits 6-7 = coin counters (Phase 5).
    #[save(id = 5)]
    outlatch: u8,
    /// Coin switches read at 0x1820 (active-low, bits 0-2): a set bit here means
    /// that coin mech is currently pressed, so its 0x1820 bit reads 0.
    #[save(id = 6)]
    coin_inputs: u8,

    // Inter-CPU latches.
    /// Command from the main CPU; `command_pending` is the 68KBUF flag.
    #[save(id = 7)]
    soundlatch: u8,
    #[save(id = 8)]
    command_pending: bool,
    /// Response to the main CPU; `response_pending` raises main IRQ6 (SNDBUF).
    #[save(id = 9)]
    mainlatch: u8,
    #[save(id = 10)]
    response_pending: bool,
    /// One-shot NMI to the 6502, set when a fresh command arrives.
    #[save(id = 11)]
    sound_nmi: bool,

    /// True while the main CPU holds the sound CPU in reset (bankselect bit 7).
    #[save(id = 12)]
    held_reset: bool,
    /// Set when reset is released, so the next tick boots the CPU from its vector.
    #[save(id = 13)]
    reset_pending: bool,

    #[save(id = 14)]
    clock: u64,
}

impl AtariSystem1Sound {
    /// Build the sound board. `speech` maps the VIA6522 + TMS5220 speech window
    /// at `0x1000-0x100F` (Road Runner et al.); leave it off for Marble.
    pub fn new(speech: bool) -> Self {
        Self {
            cpu: M6502::new(),
            bus: AtariSystem1SoundBus {
                map: AtariSystem1SoundBus::build_map(speech),
                pokey: Pokey::with_clock(SOUND_CLOCK_HZ, audio_sample_rate_hz()),
                ym: Ym2151::new(),
                speech: speech.then(Speech::new),
                outlatch: 0,
                coin_inputs: 0,
                soundlatch: 0,
                command_pending: false,
                mainlatch: 0,
                response_pending: false,
                sound_nmi: false,
                held_reset: true, // held until the main CPU releases it
                reset_pending: false,
                clock: 0,
            },
        }
    }

    /// Load the 64 KB sound region; its 0x4000-0xFFFF window maps to ROM.
    pub fn load_rom(&mut self, sound_image: &[u8]) {
        self.bus
            .map
            .load_region(Region::Rom, &sound_image[0x4000..0x10000]);
    }

    pub fn reset(&mut self) {
        self.bus.pokey.reset();
        self.bus.ym.reset();
        if let Some(speech) = &mut self.bus.speech {
            speech.reset();
        }
        self.bus.outlatch = 0;
        self.bus.coin_inputs = 0;
        self.bus.soundlatch = 0;
        self.bus.command_pending = false;
        self.bus.mainlatch = 0;
        self.bus.response_pending = false;
        self.bus.sound_nmi = false;
        self.bus.held_reset = true; // back under main-CPU control
        self.bus.reset_pending = false;
        self.bus.clock = 0;
    }

    // -- Inter-CPU latch interface (called by the main bus) ------------------

    /// Main CPU writes a sound command (0xFE0000): latch it, flag it pending,
    /// and pulse the sound CPU's NMI.
    pub fn write_command(&mut self, data: u8) {
        self.bus.soundlatch = data;
        self.bus.command_pending = true;
        // The NMI is a falling edge on /NMI. While the sound CPU is held in
        // reset its edge detector is cleared, so a command latched during reset
        // raises 68KBUF but generates no NMI — the CPU picks it up by polling
        // 0x1820 once it has booted. Only a command latched while the CPU is
        // running produces an edge.
        if !self.bus.held_reset {
            self.bus.sound_nmi = true;
        }
    }

    /// Main CPU reads the sound response (0xFC0000), clearing the pending flag.
    pub fn read_response(&mut self) -> u8 {
        self.bus.response_pending = false;
        self.bus.mainlatch
    }

    /// 68KBUF: a command is latched but the sound CPU has not read it yet.
    pub fn command_pending(&self) -> bool {
        self.bus.command_pending
    }

    /// SNDBUF: a response is latched for the main CPU — drives main IRQ6.
    pub fn response_pending(&self) -> bool {
        self.bus.response_pending
    }

    /// Press/release a coin switch (`bit` 0-2 → coin 1-3), read back at 0x1820.
    pub fn set_coin(&mut self, bit: u8, pressed: bool) {
        let mask = 1u8 << (bit & 0x07);
        if pressed {
            self.bus.coin_inputs |= mask;
        } else {
            self.bus.coin_inputs &= !mask;
        }
    }

    /// Drive the sound CPU's reset line (bankselect bit 7: 1 = run, 0 = hold).
    /// Asserting reset acknowledges any pending response; releasing it boots the
    /// CPU from its reset vector on the next tick.
    pub fn set_reset(&mut self, asserted: bool) {
        if asserted {
            self.bus.response_pending = false;
        } else if self.bus.held_reset {
            self.bus.reset_pending = true;
        }
        self.bus.held_reset = asserted;
    }

    /// Advance the sound board by one sound-CPU cycle (frozen while held reset).
    pub fn tick(&mut self) {
        if self.bus.held_reset {
            return;
        }
        if self.bus.reset_pending {
            self.bus.reset_pending = false;
            self.cpu.reset(&mut self.bus, BusMaster::Cpu(1));
        }
        // Bus dispatch cannot read CPU state while the CPU is mid-cycle, so the
        // cycle and instruction address a hit is attributed to are latched here.
        // The cycle is the board's own, which is the only clock a sound-CPU
        // access has: this board runs off its own divider of the master crystal
        // and is frozen outright while the main CPU holds it in reset.
        if self.bus.map.debug_active() {
            let pc = self
                .cpu
                .at_instruction_boundary()
                .then_some(self.cpu.pc as u32);
            self.bus.map.latch_access_context(self.bus.clock, pc);
        }
        self.cpu.execute_cycle(&mut self.bus, BusMaster::Cpu(1));
        self.bus.pokey.tick();
        self.bus.ym.tick(YM_CLOCKS_PER_TICK);
        if let Some(speech) = &mut self.bus.speech {
            speech.tick();
        }
        self.bus.clock += 1;
    }

    /// Drain and mix the sound board's audio: the POKEY (unipolar `[0, 1]`, 0 at
    /// silence) plus the YM2151 FM voices (bipolar). Both streams resample to the
    /// same host rate, so they line up sample-for-sample. The result still
    /// carries the POKEY's DC; the machine removes it before output.
    pub fn drain_audio(&mut self) -> Vec<f32> {
        /// FM mix gain. The YM core normalises its eight-channel sum to full
        /// scale, so typical music sits well below 1.0; lift it to a healthy
        /// level in the mix. Tunable by ear.
        const YM_MIX: f32 = 3.0;
        /// Speech mix gain. The TMS output is already ~full-scale bipolar; keep
        /// it at parity with the music. Tunable by ear vs MAME.
        const SPEECH_MIX: f32 = 1.0;

        let ym = self.bus.ym.drain_audio();
        let pokey = self.bus.pokey.drain_audio();
        let speech = self
            .bus
            .speech
            .as_mut()
            .map(Speech::drain_audio)
            .unwrap_or_default();
        let n = pokey.len().max(ym.len()).max(speech.len());
        let mut out = vec![0.0f32; n];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = pokey.get(i).copied().unwrap_or(0.0)
                + ym.get(i).copied().unwrap_or(0.0) * YM_MIX
                + speech.get(i).copied().unwrap_or(0.0) * SPEECH_MIX;
        }
        out
    }

    /// Whether the sound 6502 is between instructions.
    ///
    /// The machine folds this into the bit-1 position of the instruction-boundary
    /// mask its `debug_tick` returns, which is what the debugger's "step
    /// instruction" waits on. Without it, selecting the sound CPU as the step
    /// target waits on a bit that is never set. It reports false while the main
    /// CPU holds the board in reset, because a frozen CPU reaches no boundary.
    pub fn at_instruction_boundary(&self) -> bool {
        !self.bus.held_reset && self.cpu.at_instruction_boundary()
    }

    /// (held_reset, sound-CPU cycles run, command_pending, response_pending) —
    /// headless bring-up diagnostics.
    pub fn debug_state(&self) -> (bool, u64, bool, bool) {
        (
            self.bus.held_reset,
            self.bus.clock,
            self.bus.command_pending,
            self.bus.response_pending,
        )
    }
}

impl Default for AtariSystem1Sound {
    /// Marble-style board: no speech.
    fn default() -> Self {
        Self::new(false)
    }
}

impl AtariSystem1SoundBus {
    /// Lay out the sound CPU's space, with the mirrors folded out.
    ///
    /// The board decodes on single address bits, so RAM answers again at
    /// `0x2000` and the I/O block again at `0x3800`; both are declared as
    /// mirrors so a hit or a trace event resolves to the region rather than to
    /// an address nobody named. The two 2 KB holes at `0x1100` and `0x3000`
    /// stay unmapped, which is what they read back as.
    ///
    /// ROM fills with `0xFF` rather than the zeroes an allocation gives,
    /// because that is what an unpopulated socket reads back as (marblemadness leaves
    /// `0x4000-0x7FFF` empty) and what a board built before its ROM is loaded
    /// has to boot through.
    fn build_map(speech: bool) -> AddressSpace16 {
        let mut map = AddressSpace16::new();
        map.region(
            Region::Ram,
            "Sound RAM",
            0x0000,
            0x1000,
            AccessKind::ReadWrite,
        )
        .region(Region::Io, "Sound I/O", 0x1800, 0x0800, AccessKind::Io)
        .region(
            Region::Rom,
            "Sound ROM",
            0x4000,
            0xC000,
            AccessKind::ReadOnly,
        )
        .mirror(0x2000, 0x0000, 0x1000)
        .mirror(0x3800, 0x1800, 0x0800);
        // Only a board that fits the TMS5220 and its VIA decodes the window; on
        // marblemadness it is open bus, and saying so is the point of leaving it out.
        if speech {
            map.region(
                Region::Speech,
                "Speech (VIA6522)",
                0x1000,
                0x0100,
                AccessKind::Io,
            );
        }
        map.region_data_mut(Region::Rom).fill(0xFF);
        map
    }

    /// The read decode, without the watchpoint check the `Bus` impl wraps it in.
    /// Split out so the check happens on one path whichever arm answered.
    fn read_inner(&mut self, addr: u16) -> u8 {
        if addr >= 0x4000 {
            return self.map.read_backing(addr);
        }
        // Speech window (VIA6522 bridge to the TMS5220), present only on speech
        // games. The board wires the TMS status onto the VIA's port pins.
        if let Some(speech) = &mut self.speech
            && (0x1000..=0x100F).contains(&addr)
        {
            return speech.read(addr & 0x0F);
        }
        if addr & 0x1800 == 0x1800 {
            match addr & 0x70 {
                0x00 => self.ym.read(addr & 1),
                0x10 => {
                    self.command_pending = false; // reading the latch acknowledges it
                    self.soundlatch
                }
                0x20 => self.read_1820(),
                0x70 => self.pokey.read(addr & 0x0F),
                _ => 0xFF,
            }
        } else if addr & 0x1000 == 0 {
            self.map.read_backing(addr)
        } else {
            0xFF
        }
    }

    /// The 0x1820 status port: coin inputs, plus the buffer-full flags.
    fn read_1820(&self) -> u8 {
        // Coins (bits 0-2, active-low) and bit 7 idle high; a pressed coin mech
        // pulls its bit low. Bit 3 = command pending (68KBUF), bit 4 = response
        // pending (SNDBUF). The self-test bit (7) toggle lands with the operator
        // service switch.
        let mut v = 0x87 & !(self.coin_inputs & 0x07);
        if self.command_pending {
            v |= 0x08;
        }
        if self.response_pending {
            v |= 0x10;
        }
        v
    }
}

impl Bus for AtariSystem1SoundBus {
    type Address = u16;
    type Data = u8;

    fn is_halted_for(&self, _master: BusMaster) -> bool {
        false
    }

    fn read(&mut self, master: BusMaster, addr: u16) -> u8 {
        // Fast path: RAM (and its 0x2000 mirror) and ROM, when nothing is
        // observing. Every other address is either an I/O region with no bytes
        // behind it or one of the two holes the board does not decode, so
        // `fast_read` declines and `read_inner` answers. See
        // `AddressSpace16::fast_read`.
        if let Some(data) = self.map.fast_read(addr) {
            return data;
        }
        let data = self.read_inner(addr);
        self.map.watch_read(SOUND_CPU_INDEX, master, addr, data);
        data
    }

    fn write(&mut self, master: BusMaster, addr: u16, data: u8) {
        // Before the side effect, so a hit's metadata snapshot is pre-write.
        self.map.watch_write(SOUND_CPU_INDEX, master, addr, data);
        if addr >= 0x4000 {
            return; // ROM
        }
        // Speech window (VIA6522 bridge to the TMS5220), present only on speech
        // games.
        if let Some(speech) = &mut self.speech
            && (0x1000..=0x100F).contains(&addr)
        {
            speech.write(addr & 0x0F, data);
            return;
        }
        if addr & 0x1800 == 0x1800 {
            match addr & 0x70 {
                0x00 => self.ym.write(addr & 1, data),
                0x10 => {
                    self.mainlatch = data;
                    self.response_pending = true; // raises main IRQ6
                }
                0x20 => {
                    let bit = (addr & 7) as u8;
                    self.outlatch = (self.outlatch & !(1 << bit)) | ((data & 1) << bit);
                }
                0x70 => self.pokey.write(addr & 0x0F, data),
                _ => {}
            }
        } else if addr & 0x1000 == 0 {
            self.map.write_backing(addr, data);
        }
    }

    fn check_interrupts(&mut self, _target: BusMaster) -> InterruptState {
        let nmi = self.sound_nmi;
        self.sound_nmi = false;
        InterruptState {
            nmi,
            irq: self.ym.irq() || self.pokey.irq() || self.speech.as_ref().is_some_and(|s| s.irq()),
            ..Default::default()
        }
    }
}

impl phosphor_core::core::debug::Debuggable for AtariSystem1Sound {
    /// The board's own latches, then the YM2151's, prefixed `YM_`: the same
    /// shape the JSA-I board presents, because it is the same question asked of
    /// the successor board.
    ///
    /// The chip's are folded in rather than left to a device entry of their own
    /// because the bus debug tree names one device per board field, and a board
    /// that hides its chips is a board no script can ask anything about. The
    /// POKEY is deliberately not folded: its eleven rows are all sound, and
    /// nothing about this board reinterprets them the way `CT1` and `CT2` are
    /// reinterpreted on the JSA-I.
    fn debug_registers(&self) -> Vec<phosphor_core::core::debug::DebugRegister> {
        use phosphor_core::core::debug::DebugRegister;
        let mut regs = vec![
            DebugRegister {
                name: "SND_CLK",
                value: self.bus.clock,
                width: 32,
            },
            DebugRegister {
                name: "OUTLATCH",
                value: self.bus.outlatch as u64,
                width: 8,
            },
            DebugRegister {
                name: "CMD",
                value: self.bus.soundlatch as u64,
                width: 8,
            },
            DebugRegister {
                name: "RESP",
                value: self.bus.mainlatch as u64,
                width: 8,
            },
            DebugRegister {
                name: "HELD_RST",
                value: u64::from(self.bus.held_reset),
                width: 1,
            },
        ];
        // Prefixed against a fixed table rather than by formatting a string.
        // `DebugRegister::name` is a `&'static str`, and a script polling this
        // once a frame would leak a fresh allocation every time it asked.
        regs.extend(self.bus.ym.debug_registers().into_iter().map(|r| {
            let name = match r.name {
                "ADDR" => "YM_ADDR",
                "STATUS" => "YM_STATUS",
                "CTRL" => "YM_CTRL",
                "IRQ" => "YM_IRQ",
                "CT1" => "YM_CT1",
                "CT2" => "YM_CT2",
                "PAN" => "YM_PAN",
                other => other,
            };
            DebugRegister { name, ..r }
        }));
        regs
    }
}

impl phosphor_core::device::Device for AtariSystem1Sound {
    fn name(&self) -> &'static str {
        "Atari System 1 Sound (M6502)"
    }

    fn reset(&mut self) {
        Self::reset(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phosphor_core::core::save_state::{Saveable, StateReader, StateWriter};

    /// Build a sound board with a tiny hand-assembled 6502 program that, on NMI,
    /// reads the command latch and echoes (command + 1) back to the main CPU.
    fn board_with_echo_program() -> AtariSystem1Sound {
        let mut image = vec![0xFFu8; 0x10000];
        // Main program @ 0x8000: CLI; loop forever (the work happens in the NMI).
        let main = [0x58u8, 0x4C, 0x00, 0x80]; // CLI ; JMP $8000
        image[0x8000..0x8000 + main.len()].copy_from_slice(&main);
        // NMI handler @ 0x9000:
        //   LDA $1810   ; read command (clears 68KBUF)
        //   CLC ; ADC #1 ; STA $1810  ; write response (raises SNDBUF)
        //   RTI
        let nmi = [
            0xADu8, 0x10, 0x18, // LDA $1810
            0x18, 0x69, 0x01, // CLC ; ADC #$01
            0x8D, 0x10, 0x18, // STA $1810
            0x40, // RTI
        ];
        image[0x9000..0x9000 + nmi.len()].copy_from_slice(&nmi);
        // Vectors: RESET = $8000, NMI = $9000.
        image[0xFFFC] = 0x00;
        image[0xFFFD] = 0x80;
        image[0xFFFA] = 0x00;
        image[0xFFFB] = 0x90;

        let mut snd = AtariSystem1Sound::new(false);
        snd.load_rom(&image);
        snd
    }

    fn run(snd: &mut AtariSystem1Sound, cycles: usize) {
        for _ in 0..cycles {
            snd.tick();
        }
    }

    /// The board answers for CPU 1 across the whole debug surface.
    ///
    /// It is one test rather than four because the three things it checks are
    /// one fact: the machine's index space reaches into this board. A board that
    /// listed the CPU but served no memory for it would disassemble garbage, and
    /// one that served memory under no CPU would have nothing to disassemble
    /// with.
    #[test]
    fn the_sound_cpu_is_reachable_as_cpu_one() {
        use phosphor_core::core::debug::BusDebug;

        let snd = board_with_echo_program();

        let cpus = snd.cpus();
        assert_eq!(cpus.len(), 1, "the board contributes exactly its own CPU");
        assert_eq!(cpus[0].0, "M6502 (sound)");

        // Reads are answered at index 1 and nowhere else, which is what keeps
        // the main board's CPU 0 from being shadowed when the trees merge.
        assert_eq!(snd.read(SOUND_CPU_INDEX, 0x8000), Some(0x58));
        assert_eq!(snd.read(0, 0x8000), None);

        // The reset vector the echo program installs, read the way a script
        // reads it.
        let lo = snd.read(SOUND_CPU_INDEX, 0xFFFC).unwrap();
        let hi = snd.read(SOUND_CPU_INDEX, 0xFFFD).unwrap();
        assert_eq!(u16::from_le_bytes([lo, hi]), 0x8000);

        // RAM answers through its mirror at 0x2000 as well as at its base.
        assert_eq!(snd.read(SOUND_CPU_INDEX, 0x2000), Some(0x00));
        // I/O reads back as I/O rather than as a byte no chip presented, and
        // the hole the board does not decode reads back as unmapped.
        assert_eq!(
            snd.peek(SOUND_CPU_INDEX, 0x1800),
            phosphor_core::core::DebugRead::Io
        );
        assert_eq!(
            snd.peek(SOUND_CPU_INDEX, 0x3000),
            phosphor_core::core::DebugRead::Unmapped
        );
        assert!(snd.memory_map(SOUND_CPU_INDEX).is_some());
    }

    /// A CPU the debug bus lists has to reach the instruction-boundary mask, or
    /// the debugger's "step instruction" waits on a bit that never sets and
    /// hangs. On this board the answer is conditional: it reports no boundary
    /// while the main CPU holds it down, because a frozen CPU reaches none.
    #[test]
    fn the_sound_cpu_reaches_an_instruction_boundary_once_released() {
        let mut snd = board_with_echo_program();

        assert!(snd.debug_state().0, "starts held in reset");
        run(&mut snd, 100);
        assert!(
            !snd.at_instruction_boundary(),
            "held down, so it reaches no boundary to step to"
        );

        snd.set_reset(false);
        // Far more than one 6502 instruction; the bound is what turns a hang in
        // the debugger into a failure here.
        let mut reached = false;
        for _ in 0..100 {
            snd.tick();
            reached |= snd.at_instruction_boundary();
        }
        assert!(reached, "released, so it steps");
    }

    /// A watchpoint on the YM2151's address latch catches the sound program
    /// selecting a register, with the board's own cycle and the sound CPU's PC.
    ///
    /// This is the whole point of routing the bus through an address space: none
    /// of it fired before, because there was nothing between the CPU and the
    /// bytes to observe the access.
    #[test]
    fn a_watchpoint_catches_the_sound_program_writing_the_ym() {
        use phosphor_core::core::debug::BusDebug;
        use phosphor_core::core::watchpoint::WatchpointKind;

        let mut image = vec![0xFFu8; 0x10000];
        // STA $1800 in a loop, so the latch is written once per pass.
        let prog: &[u8] = &[
            0xA9, 0x1B, // LDA #$1B
            0x8D, 0x00, 0x18, // STA $1800
            0x4C, 0x00, 0x80, // JMP $8000
        ];
        image[0x8000..0x8000 + prog.len()].copy_from_slice(prog);
        image[0xFFFC] = 0x00;
        image[0xFFFD] = 0x80;

        let mut snd = AtariSystem1Sound::new(false);
        snd.load_rom(&image);
        snd.set_reset(false); // the main CPU releases the sound CPU

        snd.set_watchpoint(SOUND_CPU_INDEX, 0x1800, WatchpointKind::Write);
        run(&mut snd, 200);

        let hit = snd
            .take_watchpoint_hit()
            .expect("the store to the address latch fires the watchpoint");
        assert_eq!(hit.cpu_index, SOUND_CPU_INDEX);
        assert_eq!(hit.addr, 0x1800);
        assert_eq!(hit.value, 0x1B);
        assert_eq!(hit.region, Some("Sound I/O"), "named by the region map");
        assert_eq!(
            hit.pc,
            Some(0x8002),
            "the STA's own address, from the context the board latches"
        );
        assert!(hit.cycle > 0, "stamped with the board's own clock");

        // A watchpoint set on CPU 0 is a different address space and must not
        // catch this board's accesses.
        snd.clear_all_watchpoints();
        snd.set_watchpoint(0, 0x1800, WatchpointKind::Write);
        run(&mut snd, 200);
        assert!(snd.take_watchpoint_hit().is_none());
    }

    #[test]
    fn coin_switch_pulls_1820_bit_low() {
        let mut snd = board_with_echo_program();
        // Coins idle high (active-low).
        assert_eq!(snd.bus.read_1820() & 0x07, 0x07);
        // Pressing coin 1 clears bit 0; the other coin bits stay high.
        snd.set_coin(0, true);
        assert_eq!(snd.bus.read_1820() & 0x07, 0x06);
        // Releasing restores it.
        snd.set_coin(0, false);
        assert_eq!(snd.bus.read_1820() & 0x07, 0x07);
    }

    #[test]
    fn held_in_reset_until_released() {
        let mut snd = board_with_echo_program();
        run(&mut snd, 100);
        assert_eq!(snd.bus.clock, 0, "frozen while held in reset");
        snd.set_reset(false); // release
        run(&mut snd, 10);
        assert!(snd.bus.clock > 0, "runs once released");
    }

    #[test]
    fn command_response_handshake() {
        let mut snd = board_with_echo_program();
        snd.set_reset(false); // release the sound CPU
        run(&mut snd, 50); // let it reach the CLI loop

        // Main sends a command → 68KBUF pending, NMI pulsed.
        snd.write_command(0x42);
        assert!(snd.command_pending(), "command latched (68KBUF)");

        // The NMI handler reads the command (clears 68KBUF) and writes the
        // response (raises SNDBUF).
        run(&mut snd, 60);
        assert!(!snd.command_pending(), "sound CPU consumed the command");
        assert!(snd.response_pending(), "response latched for the main CPU");

        // Main reads the response (command + 1) and clears SNDBUF.
        assert_eq!(snd.read_response(), 0x43);
        assert!(!snd.response_pending());
    }

    #[test]
    fn command_latched_during_reset_raises_no_nmi() {
        // The main CPU latches a command while the sound CPU is still held in
        // reset (this is exactly the boot handshake: command written, then the
        // reset line released a cycle later). The reset holds the 6502's /NMI
        // edge detector clear, so no NMI edge is produced — the freshly booted
        // CPU must pick the command up by polling 0x1820 (68KBUF), not service a
        // spurious NMI before it has run its init. See the boot desync this
        // guards against: an early NMI corrupts the first command/response.
        let mut snd = board_with_echo_program();
        assert!(snd.bus.held_reset, "starts held in reset");
        snd.write_command(0x00);
        assert!(snd.command_pending(), "68KBUF set for the poll path");
        assert!(!snd.bus.sound_nmi, "no NMI edge while held in reset");

        // A command latched once the CPU is running does produce an NMI edge.
        snd.set_reset(false);
        run(&mut snd, 20);
        snd.write_command(0x10);
        assert!(snd.bus.sound_nmi, "running CPU sees the NMI edge");
    }

    #[test]
    fn reset_assert_acknowledges_response() {
        let mut snd = board_with_echo_program();
        snd.bus.response_pending = true;
        snd.bus.mainlatch = 0x55;
        snd.set_reset(true); // assert reset
        assert!(!snd.response_pending(), "reset clears the pending response");
    }

    #[test]
    fn save_load_round_trip() {
        let mut snd = board_with_echo_program();
        snd.set_reset(false);
        run(&mut snd, 30);
        snd.bus.map.region_data_mut(Region::Ram)[0x100] = 0x77;
        snd.bus.soundlatch = 0x12;
        snd.bus.command_pending = true;

        let mut w = StateWriter::new();
        snd.save_state(&mut w);
        let bytes = w.into_vec();

        let mut snd2 = board_with_echo_program();
        let mut r = StateReader::new(&bytes);
        snd2.load_state(&mut r).unwrap();
        assert_eq!(snd2.bus.map.region_data(Region::Ram)[0x100], 0x77);
        assert_eq!(snd2.bus.soundlatch, 0x12);
        assert!(snd2.bus.command_pending);
    }

    const M: BusMaster = BusMaster::Cpu(1);

    #[test]
    fn no_speech_window_when_speech_disabled() {
        // Marble (speech=false): the 0x1000-0x100F window is not decoded and
        // reads back the open-bus 0xFF, exactly as before the speech wiring.
        let mut snd = AtariSystem1Sound::new(false);
        assert!(snd.bus.speech.is_none());
        assert_eq!(Bus::read(&mut snd.bus, M, 0x1000), 0xFF);
        assert_eq!(Bus::read(&mut snd.bus, M, 0x100F), 0xFF);
    }

    #[test]
    fn speech_port_b_reports_tms_ready() {
        // Road Runner-style board (speech=true): reading VIA Port B (offset 0)
        // returns the TMS status lines — D2 = /READY (low = ready), D3 = /INT
        // (high = idle). An idle TMS is ready and not interrupting, and DDRB
        // powers up as all-input, so the port reads 0x08.
        let mut snd = AtariSystem1Sound::new(true);
        assert!(snd.bus.speech.is_some());
        let pb = Bus::read(&mut snd.bus, M, 0x1000);
        assert_eq!(pb & (1 << 2), 0, "TMS /READY low → ready");
        assert_eq!(pb & (1 << 3), 1 << 3, "TMS /INT high → idle");
    }

    #[test]
    fn speech_streams_data_without_stalling() {
        // Drive the VIA the way a speech routine's poll loop would: set Port A
        // to output, write a byte, pulse /WS on Port B. These are command writes
        // (SPEAK EXTERNAL is never sent), so nothing enters the FIFO and the
        // idle TMS stays ready throughout — the loop never blocks.
        let mut snd = AtariSystem1Sound::new(true);
        Bus::write(&mut snd.bus, M, 0x1003, 0xFF); // DDRA = all output
        for byte in 0..32u16 {
            Bus::write(&mut snd.bus, M, 0x1001, byte as u8); // ORA = data
            Bus::write(&mut snd.bus, M, 0x1000, 0x00); // /WS low (strobe)
            Bus::write(&mut snd.bus, M, 0x1000, 0x01); // /WS high
            assert_eq!(
                Bus::read(&mut snd.bus, M, 0x1000) & (1 << 2),
                0,
                "still ready"
            );
        }
        // The stub VIA emulates no interrupt sources, so it never raises the
        // sound CPU's IRQ.
        assert!(!snd.bus.speech.as_ref().unwrap().irq());
    }

    #[test]
    fn speech_state_round_trips_through_save_load() {
        let mut snd = AtariSystem1Sound::new(true);
        // Latch some VIA register state through the speech path.
        Bus::write(&mut snd.bus, M, 0x1002, 0xFF); // DDRB
        Bus::write(&mut snd.bus, M, 0x1000, 0x5A); // ORB
        Bus::write(&mut snd.bus, M, 0x100B, 0x40); // ACR (raw register file)

        let mut w = StateWriter::new();
        snd.save_state(&mut w);
        let bytes = w.into_vec();

        let mut snd2 = AtariSystem1Sound::new(true);
        let mut r = StateReader::new(&bytes);
        snd2.load_state(&mut r).unwrap();
        // ORB drives all 8 pins (DDRB=0xFF), so Port B reads back 0x5A.
        assert_eq!(Bus::read(&mut snd2.bus, M, 0x1000), 0x5A);
        assert_eq!(Bus::read(&mut snd2.bus, M, 0x100B), 0x40);
    }

    #[test]
    fn tms_clock_select_matches_the_divider() {
        assert_eq!(tms_clock_for_pb4(false), 650_826); // ÷11 nominal
        assert_eq!(tms_clock_for_pb4(true), 795_454); // ÷9
    }

    #[test]
    fn speech_port_b_bit4_retunes_the_tms_clock() {
        let mut sp = Speech::new();
        assert_eq!(sp.tms_clock_hz(), 650_826, "powers up at the ÷11 clock");
        sp.write(0x2, 0x10); // DDRB: Port B bit 4 = output
        sp.write(0x0, 0x10); // ORB bit 4 high → ÷9 clock
        assert_eq!(sp.tms_clock_hz(), 795_454);
        sp.write(0x0, 0x00); // ORB bit 4 low → back to nominal
        assert_eq!(sp.tms_clock_hz(), 650_826);
    }

    /// The retune reaches the device as well as the domain, and both survive a
    /// save/load. The device cannot restore its own clock (it save-skips it),
    /// which is exactly the gap the old `_applied` shadow fields existed to
    /// paper over.
    #[test]
    fn a_retuned_tms_clock_reloads_retuned() {
        let mut sp = Speech::new();
        sp.write(0x2, 0x10);
        sp.write(0x0, 0x10); // select the ÷9 clock
        assert_eq!(sp.tms_clock_hz(), 795_454);

        let mut w = StateWriter::new();
        sp.save_state(&mut w);
        let data = w.into_vec();

        let mut restored = Speech::new();
        assert_eq!(restored.tms_clock_hz(), 650_826);
        let mut r = StateReader::new(&data);
        restored.load_state(&mut r).unwrap();
        assert_eq!(restored.tms_clock_hz(), 795_454);
    }

    /// The TMS is stepped against the *sound* CPU, not the main one.
    ///
    /// `Speech::tick` runs once per sound-CPU cycle, so its tree renominates
    /// the sound 6502 as the stepping domain. Against the main CPU the ratio
    /// would be four times too slow.
    #[test]
    fn the_speech_domain_is_stepped_against_the_sound_cpu() {
        let sp = Speech::new();
        let sound = sp.clocks.find(Clk::SoundCpu).expect("sound domain");
        assert_eq!(sp.clocks.step_domain(), Some(sound));
        // 650826 / 1789772.625, which is what the hand-rolled accumulator did
        // against a truncated 1789772.
        let (num, den) = sp.clocks.domain(sp.tms_dom).step_ratio();
        assert_eq!(
            (num as f64 / den as f64 * 1_000_000.0).round(),
            363_636.0,
            "the TMS runs at 0.3636 of the sound CPU"
        );
    }

    #[test]
    fn speech_ticks_drain_the_fifo() {
        let mut sp = Speech::new();
        sp.write(0x1, 0x60); // SPEAK EXTERNAL command (Port A)
        for _ in 0..16 {
            sp.write(0x1, 0xA5); // fill the 16-byte FIFO
        }
        // A full FIFO in speak-external mode reports not-ready (Port B D2 high).
        assert_ne!(sp.read(0x0) & (1 << 2), 0, "full FIFO → not ready");
        // Ticking the TMS synthesizes speech, consuming the FIFO over time.
        for _ in 0..400_000 {
            sp.tick();
        }
        assert_eq!(sp.read(0x0) & (1 << 2), 0, "drained FIFO → ready again");
    }
}
