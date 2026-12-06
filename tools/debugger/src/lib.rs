//! The debugger engine behind phosphor-mcp: one booted machine and every
//! tool as a synchronous method, with no transport and no async runtime.
//!
//! `phosphor-mcp` serves it over MCP on stdio. It lives in its own crate so
//! that a host with no business carrying an async runtime (the SDL
//! frontend) can run the same engine over its own machine. Design:
//! `docs/designs/mcp-server.md`.
//!
//! - [`args`]: the number rule (decimal JSON numbers, `0x`/`$` hex strings,
//!   bare digit strings refused).
//! - [`engine`]: every tool as a synchronous method on one booted machine.
//! - [`symbols`]: names from the game's ELF files, for labels and address
//!   arguments.
//! - [`lines`]: DWARF line tables and call frame information from the same
//!   files, for source lines, `file:line` breakpoints and `where`.
//! - [`tools`]: every tool by name, its argument type, and [`tools::dispatch`],
//!   which runs a call that arrives as a name and JSON arguments.
//! - [`remote`]: the debug socket that carries those calls between
//!   processes (the frontend and `phosphor-mcp --attach`).

pub mod args;
pub mod engine;
pub mod lines;
pub mod remote;
pub mod symbols;
pub mod tools;

pub use engine::{Boot, Engine, FrameHook, HostBuild, HostEvent, Out, ToolResult};
