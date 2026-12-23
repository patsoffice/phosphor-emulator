//! Galaxian hardware, and the games that run on it.
//!
//! | Module | What it is |
//! |---|---|
//! | [`board`] | the Galaxian board, and Galaxian itself: one file holds both |
//! | [`video`] | the family's video engine, shared by both boards here |
//! | [`scramble`] | the Scramble board, and Scramble itself |
//! | [`mooncresta`] | Moon Cresta, on the Galaxian board |
//! | [`pisces`] | Pisces, on the Galaxian board |
//! | [`frogger`] | Frogger, on the Scramble board |
//!
//! Two boards, one video engine. [`board`] and [`scramble`] each own their CPUs,
//! memory map and sound path and share [`video`], which is a leaf: it names the
//! boards in prose but imports nothing from them.
//!
//! The directory is not named for a sub-board for the reason `machines/AGENTS.md`
//! gives: `galaxian/galaxian.rs` would be `clippy::module_inception`. The family's
//! primary board is therefore `board.rs`, as in every other family, and Scramble
//! keeps its own name beside it.
//!
//! `crate::sega::zaxxon_video` refers to [`video`] in prose, because the two engines
//! solve the same problem the same way. No code crosses.

pub mod board;
pub mod frogger;
pub mod mooncresta;
pub mod pisces;
pub mod scramble;
pub mod video;
