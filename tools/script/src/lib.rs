//! Rhai scripting / debugging interface for phosphor machines.
//!
//! A headless, read-first programmable interface for driving and inspecting
//! machines — the phosphor analogue of MAME's Lua, built on the shared
//! [`phosphor_harness::Harness`] and the `core` debug traits.
//!
//! The crate is split into a **library** (this module tree) and a **binary**
//! (`src/main.rs`). The split is deliberate: the deferred in-frontend console
//! embeds the same engine and bindings against a *live* machine, so the engine
//! builder must live in a library rather than be buried in the CLI binary.
//!
//! - [`session`] — `DebugSession`: wraps the `Harness` and adds the read-first
//!   inspection accessors (memory read, CPU pc/regs, disassemble, screenshot).
//! - [`rhai_api`] — the Rhai engine builder, the `Machine` custom type, and the
//!   global `open()` function.
//! - [`chunks`] holds the chunk-level comparison of two snapshots: what differs
//!   in a machine's saved state, attributed to the field that holds it.
//! - [`effects`] turns that into an addressed report, joins the declared
//!   correspondences, and qualifies what agreement is allowed to mean.
//! - [`rewind`] holds the bounded ring of checkpoints behind the frontend's
//!   player-facing rewind. A container and an eviction rule, nothing else.

pub mod chunks;
pub mod effects;
pub mod rewind;
pub mod rhai_api;
pub mod rhai_oracle;
pub mod session;

#[cfg(test)]
mod test_support;

pub use chunks::{Chunk, ChunkDiff, ChunkMap, Classification, Comparability, DiffRun};
pub use effects::{
    Comparison, Correspondence, CorrespondenceVerdict, Effect, EffectReport, Location,
    RegisterComparison, RegisterDiff, RegisterRules, RegisterTier, Verdict, Witness,
};
pub use rewind::{CHECKPOINT_INTERVAL, REWIND_BUDGET_BYTES, REWIND_MAX_CHECKPOINTS, RewindRing};
pub use rhai_api::{
    Machine, build_engine, open_machine, open_machine_lenient, open_machine_set,
    open_machine_set_lenient, register_machine_handle, set_script_search_paths,
};
pub use session::{
    CallOutcome, CallSpec, DebugSession, MAX_WATCH_LEN, RunUntilOptions, SeenException, SessionMut,
    Snapshot, WindowOutcome, exception_line,
};
