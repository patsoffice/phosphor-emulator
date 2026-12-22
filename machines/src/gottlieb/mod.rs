//! Gottlieb System 80, and the games that run on it.
//!
//! | Module | What it is |
//! |---|---|
//! | [`board`] | the board: I8088 main, M6502 sound, and the bus map |
//! | [`machine`] | `Gottlieb<G: GottliebGame>`, the machine wrapped around one game |
//! | [`qbert`] | Q*Bert |
//! | [`qbertsqubes`] | Q*Bert's Qubes |
//!
//! The board module is `board` for the same reason Williams' is: naming it
//! `gottlieb` would stutter as `gottlieb::gottlieb`.
//!
//! There is no audio module. The System 80 sound board is an M6502 and lives
//! in [`board`] with the rest of the hardware, which is where `cqbc.2` puts
//! board audio: beside the board, not in a tree of its own.

pub mod board;
/// Crate-only, as `gottlieb_machine` was: the public `QbertSystem` alias names
/// `Gottlieb<G>` from inside it. See the facade note in `machines/AGENTS.md`.
pub(crate) mod machine;
pub mod qbert;
pub mod qbertsqubes;
