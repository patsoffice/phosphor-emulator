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
//! - [`symbols`] and [`lines`]: names and source lines from the game's ELF
//!   files, re-exported from `phosphor-symbols`, which the script runner
//!   shares.
//! - [`tools`]: every tool by name, its argument type, and [`tools::dispatch`],
//!   which runs a call that arrives as a name and JSON arguments.
//! - [`remote`]: the debug socket that carries those calls between
//!   processes (the frontend and `phosphor-mcp --attach`).

pub mod args;
pub mod engine;
pub mod remote;
pub mod tools;

pub use phosphor_symbols::{lines, symbols};

pub use engine::{Boot, Engine, FrameHook, HostBuild, HostEvent, Out, ToolResult};
