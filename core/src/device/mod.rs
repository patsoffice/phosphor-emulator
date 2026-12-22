use crate::core::debug::Debuggable;
use crate::core::save_state::Saveable;

/// Common interface for emulated hardware peripheral devices.
///
/// Every peripheral device (PIA, sound chip, blitter, etc.) implements
/// this trait to establish a uniform contract for debug inspection,
/// save/load state, power-on reset, and optional register access.
///
/// Devices are owned as concrete types by board structs and used via
/// direct method calls (inherent methods shadow trait methods in normal
/// calls, so no existing call sites need updating).
pub trait Device: Debuggable + Saveable {
    /// Human-readable device type name (e.g., "AY-8910", "PIA 6820").
    fn name(&self) -> &'static str;

    /// Reset to power-on state. Configuration (clock rates, ROM data,
    /// variant selection) is preserved; only runtime state is cleared.
    fn reset(&mut self);

    /// Read a device register by offset. Default returns 0xFF (no register file).
    fn read(&mut self, _offset: u16) -> u8 {
        0xFF
    }

    /// Write a device register by offset. Default is a no-op.
    fn write(&mut self, _offset: u16, _data: u8) {}

    /// Advance the device by one clock tick. Default is a no-op.
    fn tick(&mut self) {}
}

/// A board's clock tree, presentable in the debugger's device panel.
///
/// It has no register file, so `read`/`write`/`tick` keep their no-op defaults;
/// what it offers is [`Debuggable::debug_registers`], which lists every domain
/// at the rate it is *currently* running. `reset` matches this trait's contract
/// exactly: clock rates are configuration and survive, only the phase
/// accumulators clear.
///
/// [`Debuggable::debug_registers`]: crate::core::debug::Debuggable::debug_registers
impl Device for crate::core::clock_tree::ClockTree {
    fn name(&self) -> &'static str {
        "Clocks"
    }

    fn reset(&mut self) {
        crate::core::clock_tree::ClockTree::reset(self);
    }
}

pub mod adc0809;
pub mod avg;
pub mod ay8910;
pub mod cmos_ram;
pub mod crt;
pub mod dac;
pub mod discrete;
pub mod dvg;
pub mod er2055;
pub mod galaxian_sound;
pub mod hc55516;
pub mod i8255;
pub mod i8257;
pub mod irobot_mathbox;
pub mod konami_sound;
pub mod mathbox;
pub mod namco06;
pub mod namco50;
pub mod namco51;
pub mod namco51_lle;
pub mod namco53;
pub mod namco54;
pub mod namco56;
pub mod namco58;
pub mod namco_15xx;
pub mod namco_wsg;
pub mod output_latch;
pub mod pia6820;
pub mod pokey;
pub mod quad_pokey;
pub mod riot6532;
pub mod slapstic;
pub mod sn76489;
pub mod ssio;
pub mod starwars_math;
pub mod tms5220;
mod tms5220_tables;
pub mod via6522;
pub mod votrax_sc01;
pub mod williams_blitter;
pub mod x2212;
pub mod ym2151;
pub mod z80ctc;
pub mod z80dma;

pub use adc0809::Adc0809;
pub use avg::{Avg, AvgVariant};
pub use ay8910::Ay8910;
pub use cmos_ram::CmosRam;
pub use dac::Mc1408Dac;
pub use discrete::{
    ClockDomain, CmosInverter, CustomComponent, DataInputId, DiscreteCircuit,
    DiscreteCircuitBuilder, ExternalSourceId, Feed555, FilterMode, InverterOsc, LfsrOutput,
    LfsrShift, LfsrSpec, LogicInputId, LogicOp, Ls123Charge, Ls629, NodeId, Output555, OutputGain,
    PulseInputId,
};
pub use dvg::Dvg;
pub use er2055::Er2055;
pub use galaxian_sound::{
    CPU_CLOCK_HZ as GALAXIAN_CPU_CLOCK, GalaxianSound, SOUND_CLOCK as GALAXIAN_SOUND_CLOCK,
};
pub use i8255::I8255;
pub use i8257::I8257;
pub use irobot_mathbox::IrobotMathbox;
pub use konami_sound::KonamiSound;
pub use mathbox::Mathbox;
pub use namco_wsg::NamcoWsg;
pub use namco06::Namco06;
pub use namco50::Namco50;
pub use namco51::Namco51;
pub use namco51_lle::Namco51Lle;
pub use namco53::Namco53;
pub use output_latch::OutputLatch;
pub use pia6820::Pia6820;
pub use pokey::{Pokey, PokeyOutputNetwork};
pub use riot6532::Riot6532;
pub use slapstic::Slapstic;
pub use sn76489::Sn76489a;
pub use ssio::SsioBoard;
pub use starwars_math::StarWarsMath;
pub use tms5220::{Tms52xxVariant, Tms5220};
pub use votrax_sc01::VotraxSc01;
pub use williams_blitter::WilliamsBlitter;
pub use x2212::X2212;
pub use ym2151::Ym2151;
pub use z80ctc::Z80Ctc;
// Only the controller, not its `DmaTransfer`: `i8257` has one of that name too
// and neither is re-exported, so the two stay distinguished by their module.
pub use z80dma::Z80Dma;
