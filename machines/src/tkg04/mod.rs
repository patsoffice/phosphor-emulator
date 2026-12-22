//! Nintendo TKG-04, and the games that run on it.
//!
//! | Module | What it is |
//! |---|---|
//! | [`board`] | the board: Z80 main, I8035 sound, the bus map and the video |
//! | [`machine`] | `Tkg04System<G: Tkg04Game>`, the machine wrapped around one game |
//! | [`donkey_kong`] | Donkey Kong |
//! | [`donkey_kong_jr`] | Donkey Kong Jr. |
//! | [`donkeykong_sound`] | Donkey Kong's discrete effects chain |
//! | [`donkeykongjunior_sound`] | Donkey Kong Jr.'s discrete effects chain |
//!
//! The two sound modules sit here rather than in an audio tree because each
//! implements [`board::Tkg04Sound`], the board's own hook. That is the
//! `cqbc.2` rule working as intended: a sound module files where the thing it
//! models sits in the hardware.
//!
//! **Mario Bros. is not in this family.** It has a board of its own, and its
//! discrete chain is `crate::mario_sound`, which nothing here uses. The three
//! games share analysis and parts, so the doc comments cross-reference freely,
//! but no code crosses the line.

pub mod board;
pub mod donkey_kong;
pub mod donkey_kong_jr;
pub mod donkeykong_sound;
pub mod donkeykongjunior_sound;
/// Crate-only, as `tkg04_machine` was: the public `DkongSystem` alias names
/// `Tkg04System<G>` from inside it. See the facade note in `machines/AGENTS.md`.
pub(crate) mod machine;
