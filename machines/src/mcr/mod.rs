//! Bally Midway's MCR boards, and the games that plug into them.
//!
//! Two board generations live here, and they are not independent: the 91490
//! reuses the MCR II graphics decoders and palette word, which is why one
//! directory holds both rather than a directory each.
//!
//! | Module | What it is |
//! |---|---|
//! | [`mcr2`] | the MCR II board (Super CPU 90010): Z80, SSIO, Z80 CTC, and the bus map |
//! | [`mcr2_machine`] | `Mcr2<G: Mcr2Game>`, the machine wrapped around one MCR II game |
//! | [`mcr_91490`] | the MCR III board: the 5 MHz 91490 CPU board with the 91464 Super Video Gen |
//! | [`satans_hollow`] | Satan's Hollow, on MCR II |
//! | [`tron`] | Tron, on MCR II |
//! | [`tapper`] | Tapper, on the 91490 |
//!
//! Unlike [`crate::support`], this directory takes honest paths: a game is
//! `crate::mcr::tron`, not re-exported to the crate root. `mcr` says what is
//! inside it, so the path should say it too. See `machines/AGENTS.md`.
//!
//! There is no audio module here. The Super Sound I/O is a device and lives in
//! `phosphor-core` at `core/src/device/ssio.rs`; what this family would
//! otherwise own is the analog stage after it, which nothing on these boards
//! has needed yet. `tools/sound-compare/targets.toml` records the review of
//! that path under `mcr2-output`.

pub mod mcr2;
pub mod mcr2_machine;
pub mod mcr_91490;
pub mod satans_hollow;
pub mod tapper;
pub mod tron;
