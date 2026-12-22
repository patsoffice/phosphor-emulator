//! Atari's boards, and the games that run on them.
//!
//! A manufacturer directory rather than a board family, like [`crate::namco`]:
//! Atari built several unrelated boards and we emulate games on most of them.
//! Sub-boards with more than one game get a directory; a one-off board stays
//! flat beside them.
//!
//! | Module | What it is |
//! |---|---|
//! | [`vector`] | the two vector generators, DVG and AVG, and every game that draws with one |
//! | [`regulator_audio`] | the Regulator/Audio II board, shared across the vector *and* raster sides |
//!
//! [`regulator_audio`] is the reason this directory exists at all rather than a
//! bare `atari/vector/`. Eight machines use it and they do not all draw
//! vectors: Crystal Castles, Food Fight and Missile Command are rasters, so the
//! board cannot live inside [`vector`] without stranding half its callers.
//!
//! `vector/` and `system1/` are safe as directory names because no game is
//! called either. See the module-inception note in `machines/AGENTS.md` for why
//! that has to be checked rather than assumed.

pub mod regulator_audio;
pub mod vector;
