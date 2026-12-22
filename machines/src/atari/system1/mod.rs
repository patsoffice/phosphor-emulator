//! Atari System 1, and the three games we run on it.
//!
//! A cartridge system: one motherboard with a slot, so the per-game part is
//! small and the board is nearly all of it.
//!
//! | Module | What it is |
//! |---|---|
//! | [`board`] | the motherboard: 68010, video, the slapstic window |
//! | [`machine`] | `System1<C>`, the generic wrapper over a cartridge |
//! | [`sound`] | the audio section, driven by the board |
//!
//! The cartridges: [`marblemadness`], [`roadrunner`], [`skyhook`].
//!
//! [`machine`] is `pub(crate)` for the same reason as every other family's:
//! the public name of a game is its alias at the crate root, not a path through
//! here. The `System1Cartridge` trait it holds is `pub` regardless, because
//! those aliases name it.

pub mod board;
pub(crate) mod machine;
pub mod marblemadness;
pub mod roadrunner;
pub mod skyhook;
pub mod sound;
