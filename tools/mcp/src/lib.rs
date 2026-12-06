//! Model Context Protocol server for agent-driven run and debug.
//!
//! One machine per process, booted from launch arguments or `open`, driven
//! through typed tools over stdio. Design: `docs/designs/mcp-server.md`.
//!
//! The engine itself (every tool as a synchronous method) is the
//! `phosphor-debugger` crate, re-exported here; this crate adds the
//! transport:
//!
//! - [`worker`]: the thread the machine lives on, behind a channel.
//! - [`server`]: the rmcp tool router.
//!
//! stdout carries protocol frames and nothing else; diagnostics go to stderr
//! through `log`.

pub mod server;
pub mod worker;

pub use phosphor_debugger::{Boot, Engine, Out, ToolResult, args, engine, lines, symbols};
pub use server::PhosphorServer;
pub use worker::Worker;
