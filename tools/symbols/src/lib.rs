//! Names and source lines from a game's ELF files, for the tools that
//! drive a machine: the debugger engine behind phosphor-mcp, and the Rhai
//! script runner.
//!
//! - [`symbols`]: the symbol tables, for labels and address arguments
//!   (`main`, `vblank_count+1`, `main.c:42`).
//! - [`lines`]: DWARF line tables and call frame information from the same
//!   files, for source lines, `file:line` breakpoints and `where`.
//! - [`number`]: the rule for an address or value written as text that is
//!   not a symbol (`0x` or `$` hex; bare digits refused).
//!
//! It is its own crate because both consumers need it and the debugger
//! already depends on the script runner, so neither can host it for the
//! other.

pub mod lines;
pub mod number;
pub mod symbols;

#[cfg(any(test, feature = "test-elf"))]
pub mod test_elf;

pub use symbols::{Kind, Symbol, Symbols};
