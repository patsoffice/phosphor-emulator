//! Model Context Protocol server for agent-driven run and debug.
//!
//! One machine per process, booted from launch arguments or `open`, driven
//! through typed tools over stdio. Design: `docs/designs/mcp-server.md`.
//!
//! - [`args`]: the number rule (decimal JSON numbers, `0x`/`$` hex strings,
//!   bare digit strings refused).
//! - [`engine`]: every tool as a synchronous method on one booted machine.
//! - [`symbols`]: names from the game's ELF files, for labels and address
//!   arguments.
//! - [`lines`]: DWARF line tables and call frame information from the same
//!   files, for source lines, `file:line` breakpoints and `where`.
//! - [`worker`]: the thread the machine lives on, behind a channel.
//! - [`server`]: the rmcp tool router.
//!
//! stdout carries protocol frames and nothing else; diagnostics go to stderr
//! through `log`.

pub mod args;
pub mod engine;
pub mod lines;
pub mod server;
pub mod symbols;
pub mod worker;

pub use engine::{Boot, Engine, Out, ToolResult};
pub use server::PhosphorServer;
pub use worker::Worker;
