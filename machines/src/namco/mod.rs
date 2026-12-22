//! Namco's boards, and the games that run on them.
//!
//! The only family with more than one board. It stays flat anyway: a
//! `galaga/` directory would put the Galaga game module at
//! `namco::galaga::galaga`, which `clippy::module_inception` rejects as a hard
//! error under the workspace's `-D warnings`. A board whose common name is one
//! of its own games cannot also be a directory, so the boards take a `_board`
//! suffix and everything sits in one scannable list.
//!
//! | Module | What it is |
//! |---|---|
//! | [`video`] | `namco_tilemap_offset`, the 36x28-to-32x32 VRAM fold. Used by every board here |
//! | [`wsg_output`] | the WSG's analog output stage, shared by all four boards |
//! | [`pac_board`] | the Pac-Man board, with [`pacman`] and [`mspacman`] |
//! | [`galaga_board`] | the Galaga board, with [`galaga`], [`xevious`] and [`digdug`] |
//! | [`mappy_board`] | the Mappy board, with [`digdug2`] |
//! | [`superpacman`] | the Super Pac-Man board, one file for board and game |
//!
//! Each game imports its own board as `board`, with
//! `use crate::namco::<x>_board::{self as board, ...}`, so the body of a game
//! file reads the same here as in every other family.
//!
//! Two couplings worth knowing before moving anything:
//!
//! - [`digdug`] takes `PACMAN_TILE_LAYOUT` from [`pac_board`]. Dig Dug runs on
//!   the Galaga board but draws its tiles with the Pac-Man layout, so that is
//!   hardware rather than an accident of organization.
//! - [`wsg_output`]'s only dependency on a board is `pac_board::TIMING`, and
//!   only inside its `#[cfg(test)]` module.
//!
//! [`video`] is a leaf: it names the boards in prose but imports nothing.

pub mod digdug;
pub mod digdug2;
pub mod galaga;
pub mod galaga_board;
pub mod mappy_board;
pub mod mspacman;
pub mod pac_board;
pub mod pacman;
pub mod superpacman;
pub mod video;
pub mod wsg_output;
pub mod xevious;
