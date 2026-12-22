//! The machine-support library: what every machine uses and no machine owns.
//!
//! These modules are not machines. They are the crate-wide infrastructure the
//! machines are built out of: how a ROM set is found and verified, how a
//! machine announces itself to the frontend and the tools, what a default key
//! binding is, and the shared scanline loop. `rom_loader` has a fan-in of 63
//! files and `scanline` 18, which is what makes them infrastructure rather
//! than part of any one board family.
//!
//! **This module is private and the paths it holds are flat on purpose.**
//! `lib.rs` re-exports every one of these at the crate root, so they are still
//! addressed as `crate::rom_loader` inside the crate and
//! `phosphor_machines::registry` outside it. The directory exists to shorten
//! the listing in `machines/src`, not to add a namespace: `support` carries no
//! information about what is in it, and `phosphor_machines::registry` is
//! public API with 56 call sites across the harness, the tools and the
//! frontend. Moving those to `support::registry` would be a breaking change
//! buying nothing.
//!
//! That reasoning is specific to this directory. A board-family directory is
//! the opposite case: `mcr` or `williams` does say something about what is
//! inside it, so those are expected to take honest paths rather than
//! re-exports.

pub mod disasm_registry;
pub mod gfx_registry;
pub mod input_defaults;
pub mod registry;
pub mod rom_loader;
pub mod scanline;
pub mod simple_system;
