//! Williams' second-generation hardware, and the games that run on it.
//!
//! | Module | What it is |
//! |---|---|
//! | [`board`] | the board: M6809 main, M6800 sound, the blitter, and the bus map |
//! | [`machine`] | `Williams<G: WilliamsGame>`, the machine wrapped around one game |
//! | [`joust`] | Joust |
//! | [`robotron`] | Robotron: 2084 |
//! | [`sinistar`] | Sinistar, which runs the board in its own configuration |
//!
//! The board module is `board` rather than `williams`, which would stutter as
//! `williams::williams`, and rather than `gen2`, which would be wrong: the
//! generation-1 config is the default one a game inherits
//! (`WilliamsConfig::gen1_standard`), so this module is not second-generation
//! only.
//!
//! Gridlee is **not** here. It is Williams-adjacent by history and sits beside
//! these games in any catalog, but it imports nothing from this family, so it
//! stays at the crate root. Family membership is what the imports say, not
//! what the cabinet says.
//!
//! There is no audio module. The Williams sound board is an M6800 driving a
//! DAC, and both live in [`board`] with the rest of the hardware.

pub mod board;
pub mod joust;
/// Crate-only, as `williams_machine` was. The public `JoustSystem` alias names
/// `Williams<G>` from inside it, which is the facade pattern AGENTS.md
/// describes: the trait and the wrapper are `pub` within a `pub(crate)` module.
pub(crate) mod machine;
pub mod robotron;
pub mod sinistar;
