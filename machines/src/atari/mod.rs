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
//! | [`system1`] | the System 1 cartridge motherboard and its three cartridges |
//! | [`regulator_audio`] | the Regulator/Audio II board, shared across the vector *and* raster sides |
//! | [`jsa`] | the JSA audio board, used here only by [`toobin`] |
//!
//! The one-off boards sit flat: [`crystalcastles`], [`foodfight`],
//! [`missile_command`], [`toobin`] and [`irobot`]. Each is its own board with a
//! single game on it, so a directory would hold one file.
//!
//! [`regulator_audio`] is the reason this directory exists at all rather than a
//! bare `atari/vector/`. Eight machines use it and they do not all draw
//! vectors: Crystal Castles, Food Fight and Missile Command are rasters, so the
//! board cannot live inside [`vector`] without stranding half its callers.
//!
//! [`irobot`] is here on manufacturer rather than on shared code: it imports
//! nothing from any other module in this directory. That is the right call for
//! a manufacturer directory and would be the wrong one for a board family,
//! which is why Gridlee stayed at the crate root rather than joining
//! [`crate::williams`].
//!
//! `vector/` and `system1/` are safe as directory names because no game is
//! called either. See the module-inception note in `machines/AGENTS.md` for why
//! that has to be checked rather than assumed.

pub mod crystalcastles;
pub mod foodfight;
pub mod irobot;
pub mod jsa;
pub mod missile_command;
pub mod regulator_audio;
pub mod system1;
pub mod toobin;
pub mod vector;
