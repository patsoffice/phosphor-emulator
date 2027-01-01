//! Rhai engine builder and bindings.
//!
//! Registers the `Machine` custom type, the per-method bindings onto the
//! read-first [`crate::session::DebugSession`] surface, the global
//! `open(machine_name, rom_path) -> Machine` function plus its three-argument
//! `open(machine_name, rom_path, rom_set)` revision overload, the
//! `print`/`debug` output hooks, and the runaway guards (`set_max_operations`
//! / `set_max_call_levels`).
//!
//! Rhai's default engine exposes no ambient time or RNG, and this module adds
//! none — the emulator has no wall-clock or RNG in its tick path and replay
//! honesty depends on keeping it that way.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use phosphor_symbols::{Symbol, Symbols};
use rhai::module_resolvers::{FileModuleResolver, ModuleResolversCollection};
use rhai::{Array, Blob, Dynamic, Engine, EvalAltResult, Map};

use phosphor_core::core::debug_hang::HangReport;
use phosphor_core::core::debug_trace::DebugEvent;
use phosphor_core::core::machine::{DipApplyTiming, DipOption, DipSwitchBank};
use phosphor_core::core::watchpoint::{
    DebugAccessSource, WatchpointCondition, WatchpointHit, WatchpointKind,
};

use crate::session::{
    DebugSession, MAX_WATCH_LEN, RunUntilOptions, SeenException, Snapshot, exception_line,
};

/// A script-visible machine handle.
///
/// `Rc<RefCell<DebugSession>>` because Rhai requires registered types be
/// `Clone` (the handle is cheap to clone) and, without the `sync` feature,
/// needs no `Send`/`Sync` (the engine is single-threaded). Cloning a handle
/// aliases the same session, so `open()`-ing several machines and holding them
/// all is natural — that's what enables in-repo A/B comparisons.
pub type Machine = Rc<RefCell<DebugSession>>;

/// Runaway guards. Generous enough for real capture scripts, finite so an
/// infinite loop or unbounded recursion always terminates — matters for CI
/// scripts and the future interactive console.
const MAX_OPERATIONS: u64 = 1_000_000_000;
const MAX_CALL_LEVELS: usize = 64;

/// Open a machine into a script-visible [`Machine`] handle — the Rust-side
/// counterpart of the script's global `open`. The CLI uses this to pre-bind
/// `m` before evaluating a script.
pub fn open_machine(machine_name: &str, rom_path: &str) -> Result<Machine, String> {
    DebugSession::open(machine_name, rom_path).map(|s| Rc::new(RefCell::new(s)))
}

/// Open one revision into a script-visible [`Machine`] handle: the Rust
/// counterpart of the script's three-argument `open(machine, path, rom_set)`.
pub fn open_machine_set(
    machine_name: &str,
    rom_path: &str,
    rom_set: &str,
) -> Result<Machine, String> {
    DebugSession::open_set(machine_name, rom_path, rom_set).map(|s| Rc::new(RefCell::new(s)))
}

/// Lenient counterpart of [`open_machine`]: CRC32 checks are skipped, for
/// modified or development-build ROMs. The Rust counterpart of the script's
/// `open_lenient(machine_name, rom_path)`.
pub fn open_machine_lenient(machine_name: &str, rom_path: &str) -> Result<Machine, String> {
    DebugSession::open_lenient(machine_name, rom_path).map(|s| Rc::new(RefCell::new(s)))
}

/// Lenient counterpart of [`open_machine_set`]: the Rust counterpart of the
/// script's `open_lenient(machine_name, rom_path, rom_set)`.
pub fn open_machine_set_lenient(
    machine_name: &str,
    rom_path: &str,
    rom_set: &str,
) -> Result<Machine, String> {
    DebugSession::open_set_lenient(machine_name, rom_path, rom_set)
        .map(|s| Rc::new(RefCell::new(s)))
}

/// Build a Rhai [`Engine`] with the v1 machine bindings, stdout `print`/`debug`
/// hooks, and the runaway guards.
pub fn build_engine() -> Engine {
    let mut engine = Engine::new();
    engine.set_max_operations(MAX_OPERATIONS);
    engine.set_max_call_levels(MAX_CALL_LEVELS);
    engine.on_print(|text| println!("{text}"));
    engine.on_debug(|text, source, pos| match source {
        Some(src) => println!("{text}  [{src} @ {pos:?}]"),
        None => println!("{text}  [{pos:?}]"),
    });
    register_machine(&mut engine);
    register_unbound_machine(&mut engine);
    crate::rhai_oracle::register(&mut engine);
    engine
}

/// Compose a `width`-byte value from consecutive byte reads, `big` end first
/// or last. `-1` if any byte is unmapped.
fn read_width(m: &mut Machine, cpu: i64, addr: u32, width: u32, big: bool) -> i64 {
    let mut bytes = Vec::with_capacity(width as usize);
    for i in 0..width {
        match m.borrow_mut().read(cpu as usize, addr.wrapping_add(i)) {
            Some(b) => bytes.push(b),
            None => return -1,
        }
    }
    if !big {
        bytes.reverse();
    }
    bytes.iter().fold(0i64, |acc, &b| (acc << 8) | i64::from(b))
}

/// Register `machine()`, returning the bound machine handle, so a script
/// function can reach it without being handed it.
///
/// Rhai's script-defined functions are pure: they cannot see the scope that
/// calls them, so a `fn` cannot read the `m` the runner pushed. The workaround
/// is to thread `m` through every helper as a parameter, and the failure mode
/// when you forget is the worst shape available: `Variable not found: m`
/// arrives at *call* time rather than parse time, so a script that has already
/// booted a machine and run two thousand frames dies on a typo at the end.
///
/// A registered function has no such restriction, because it belongs to the
/// engine rather than to a scope. With this, a helper reads
/// `machine().read(0, addr)` and takes no `m` parameter at all.
///
/// `m` stays pushed as well: it is the shorter spelling and every existing
/// script uses it at the top level, where it works.
pub fn register_machine_handle(engine: &mut Engine, m: Machine) {
    engine.register_fn("machine", move || -> Result<Machine, Box<EvalAltResult>> {
        Ok(m.clone())
    });
}

/// The `machine()` a run with no pre-bound machine gets: an error saying so.
///
/// Registered by [`build_engine`] and replaced by
/// [`register_machine_handle`] when there is a handle. Two reasons it exists
/// rather than leaving the name unregistered:
///
/// * `phosphor-script api` generates its listing from the live engine, so a
///   function registered only per-run would not appear in it. The binding that
///   exists to make helpers discoverable has to be discoverable itself.
/// * "no machine is bound" is a better answer than "function not found", which
///   reads as a misspelling rather than a missing `--machine`.
fn register_unbound_machine(engine: &mut Engine) {
    engine.register_fn("machine", || -> Result<Machine, Box<EvalAltResult>> {
        Err(
            "no machine is bound: pass --machine <name> and a rompath, or hold the handle \
             open() returned"
                .into(),
        )
    });
}

/// Let `import` find modules in `paths` as well as beside the importing
/// script.
///
/// Rhai resolves an `import` relative to the script doing the importing, which
/// is right and stays first here: a script's own siblings win. What it cannot
/// do on its own is reach a shared library from somewhere else, so a probe
/// written in a scratch directory cannot `import "mach"` however many times the
/// library has been written. The workaround is to put throwaway scripts into
/// the tree beside the library and remember to delete them, which is a bad
/// trade for a one-off question.
///
/// Each directory becomes its own resolver, tried in order after the
/// script-relative one, so an earlier `--script-path` shadows a later one.
pub fn set_script_search_paths(engine: &mut Engine, paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let mut collection = ModuleResolversCollection::new();
    // Script-relative first: a library directory must not shadow a module
    // sitting next to the script that asked for it.
    collection.push(FileModuleResolver::new());
    for dir in paths {
        collection.push(FileModuleResolver::new_with_path(dir));
    }
    engine.set_module_resolver(collection);
}

/// Register the `Machine` type, the global `open()`, and the v1 method surface
/// (each entry maps 1:1 onto a [`DebugSession`] accessor).
fn register_machine(engine: &mut Engine) {
    engine.register_type_with_name::<Machine>("Machine");
    // Opaque to a script: it is passed back to `restore`, never inspected
    // field by field. The readable parts are exposed as getters below.
    engine.register_type_with_name::<Snapshot>("Snapshot");

    // Global constructor: open one — or several — machines.
    engine.register_fn(
        "open",
        |name: &str, path: &str| -> Result<Machine, Box<EvalAltResult>> {
            open_machine(name, path).map_err(|e| e.into())
        },
    );
    // Revision overload: open one specific ROM set of the machine.
    engine.register_fn(
        "open",
        |name: &str, path: &str, rom_set: &str| -> Result<Machine, Box<EvalAltResult>> {
            open_machine_set(name, path, rom_set).map_err(|e| e.into())
        },
    );
    // Lenient opens: boot without CRC32 verification, for modified or
    // development-build ROMs. Same two arities as `open`.
    engine.register_fn(
        "open_lenient",
        |name: &str, path: &str| -> Result<Machine, Box<EvalAltResult>> {
            open_machine_lenient(name, path).map_err(|e| e.into())
        },
    );
    engine.register_fn(
        "open_lenient",
        |name: &str, path: &str, rom_set: &str| -> Result<Machine, Box<EvalAltResult>> {
            open_machine_set_lenient(name, path, rom_set).map_err(|e| e.into())
        },
    );

    // --- Drive ---
    engine.register_fn(
        "load_movie",
        |m: &mut Machine, path: &str| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.load_movie(path).map_err(|e| e.into()))
        },
    );
    // Lenient counterpart: replay a movie recorded against a different ROM
    // dump of the same machine. Same machine check as `load_movie`; the ROM
    // digest check is the caller's responsibility.
    engine.register_fn(
        "load_movie_lenient",
        |m: &mut Machine, path: &str| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.load_movie_lenient(path).map_err(|e| e.into()))
        },
    );
    engine.register_fn(
        "run_frames",
        |m: &mut Machine, n: i64| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.run_frames(n.max(0) as u64).map_err(lock_err))
        },
    );
    engine.register_fn(
        "step",
        |m: &mut Machine| -> Result<i64, Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.step().map(i64::from).map_err(lock_err))
        },
    );
    // Every binding that takes an address as an `int` also takes it as a
    // string: a symbol or `file:line` from the ELF files `load_elf` read, or
    // a `0x`/`$` hex number. See `DebugSession::address`.
    engine.register_fn(
        "poke",
        |m: &mut Machine, cpu: i64, addr: i64, data: i64| -> Result<bool, Box<EvalAltResult>> {
            poke(m, cpu, addr as u32, data)
        },
    );
    engine.register_fn(
        "poke",
        |m: &mut Machine, cpu: i64, addr: &str, data: i64| -> Result<bool, Box<EvalAltResult>> {
            let addr = address(m, cpu, addr)?;
            poke(m, cpu, addr, data)
        },
    );
    // Bytes to ascending addresses, all or nothing: see
    // `SessionMut::write_bytes`. An array of ints, or a blob.
    engine.register_fn(
        "write_bytes",
        |m: &mut Machine, cpu: i64, addr: i64, bytes: Array| -> Result<(), Box<EvalAltResult>> {
            let bytes = write_bytes_values(bytes)?;
            write_bytes(m, cpu, write_bytes_addr(addr)?, &bytes)
        },
    );
    engine.register_fn(
        "write_bytes",
        |m: &mut Machine, cpu: i64, addr: i64, bytes: Blob| -> Result<(), Box<EvalAltResult>> {
            write_bytes(m, cpu, write_bytes_addr(addr)?, &bytes)
        },
    );
    engine.register_fn(
        "write_bytes",
        |m: &mut Machine, cpu: i64, addr: &str, bytes: Array| -> Result<(), Box<EvalAltResult>> {
            let bytes = write_bytes_values(bytes)?;
            let addr = address(m, cpu, addr)?;
            write_bytes(m, cpu, addr, &bytes)
        },
    );
    engine.register_fn(
        "write_bytes",
        |m: &mut Machine, cpu: i64, addr: &str, bytes: Blob| -> Result<(), Box<EvalAltResult>> {
            let addr = address(m, cpu, addr)?;
            write_bytes(m, cpu, addr, &bytes)
        },
    );
    // Register write by the name `regs()` reports it under. May step the
    // machine to the CPU's next instruction boundary first: see
    // `SessionMut::set_reg`. The string form takes an address, for aiming
    // PC or a pointer register at a symbol.
    engine.register_fn(
        "set_reg",
        |m: &mut Machine, cpu: i64, name: &str, value: i64| -> Result<(), Box<EvalAltResult>> {
            set_reg(m, cpu, name, value as u64)
        },
    );
    engine.register_fn(
        "set_reg",
        |m: &mut Machine, cpu: i64, name: &str, value: &str| -> Result<(), Box<EvalAltResult>> {
            let value = address(m, cpu, value)?;
            set_reg(m, cpu, name, u64::from(value))
        },
    );
    // Run until the CPU is about to execute an address (or any of an array of
    // them), returning the frame boundaries crossed. Throws on the frame
    // bound, a fault on that CPU, or a watchdog reset: see
    // `SessionMut::run_until`. The four-argument forms take an options map
    // (`#{ feed_watchdog: true }`): see `run_until_options`.
    engine.register_fn(
        "run_until",
        |m: &mut Machine,
         cpu: i64,
         addr: i64,
         max_frames: i64|
         -> Result<i64, Box<EvalAltResult>> {
            run_until(
                m,
                cpu,
                &[addr as u32],
                max_frames,
                RunUntilOptions::default(),
            )
        },
    );
    engine.register_fn(
        "run_until",
        |m: &mut Machine,
         cpu: i64,
         addr: &str,
         max_frames: i64|
         -> Result<i64, Box<EvalAltResult>> {
            let addr = address(m, cpu, addr)?;
            run_until(m, cpu, &[addr], max_frames, RunUntilOptions::default())
        },
    );
    engine.register_fn(
        "run_until",
        |m: &mut Machine,
         cpu: i64,
         addrs: Array,
         max_frames: i64|
         -> Result<i64, Box<EvalAltResult>> {
            let addrs = run_until_addrs(m, cpu, addrs)?;
            run_until(m, cpu, &addrs, max_frames, RunUntilOptions::default())
        },
    );
    engine.register_fn(
        "run_until",
        |m: &mut Machine,
         cpu: i64,
         addr: i64,
         max_frames: i64,
         options: Map|
         -> Result<i64, Box<EvalAltResult>> {
            let options = run_until_options(options)?;
            run_until(m, cpu, &[addr as u32], max_frames, options)
        },
    );
    engine.register_fn(
        "run_until",
        |m: &mut Machine,
         cpu: i64,
         addr: &str,
         max_frames: i64,
         options: Map|
         -> Result<i64, Box<EvalAltResult>> {
            let options = run_until_options(options)?;
            let addr = address(m, cpu, addr)?;
            run_until(m, cpu, &[addr], max_frames, options)
        },
    );
    engine.register_fn(
        "run_until",
        |m: &mut Machine,
         cpu: i64,
         addrs: Array,
         max_frames: i64,
         options: Map|
         -> Result<i64, Box<EvalAltResult>> {
            let addrs = run_until_addrs(m, cpu, addrs)?;
            let options = run_until_options(options)?;
            run_until(m, cpu, &addrs, max_frames, options)
        },
    );
    // A control name that names nothing is an error, not a quiet no-op: see
    // `DebugSession::control_id`.
    engine.register_fn(
        "input",
        |m: &mut Machine, name: &str, on: bool| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.input(name, on).map_err(|e| e.into()))
        },
    );
    engine.register_fn(
        "input_axis",
        |m: &mut Machine, name: &str, v: f64| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.input_axis(name, v as f32).map_err(|e| e.into()))
        },
    );
    engine.register_fn(
        "input_relative",
        |m: &mut Machine, name: &str, d: f64| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.input_relative(name, d as f32).map_err(|e| e.into()))
        },
    );

    // --- Inspect (unmapped / missing → -1, matching the read-first contract) ---
    engine.register_fn("read", |m: &mut Machine, cpu: i64, addr: i64| -> i64 {
        m.borrow_mut()
            .read(cpu as usize, addr as u32)
            .map_or(-1, i64::from)
    });
    // Multi-byte reads, with the byte order in the name.
    //
    // `read` gives one byte, and a caller wanting a word or a long had to
    // compose it: every consumer of this crate ends up writing its own `rd16`
    // and `rd32`, each deciding the byte order again. The order cannot be
    // inferred here, because nothing in the debug surface reports a CPU's
    // endianness, so it is spelled rather than defaulted. A 68000 board wants
    // `_be`, a Z80 or 6502 board `_le`, and a wrong guess is a plausible wrong
    // number rather than an error, which is the worst way to be wrong.
    //
    // Any byte unmapped makes the whole read -1, as with `read`: a composed
    // value with a hole in it is not a value.
    for (name, width, big) in [
        ("read16_be", 2u32, true),
        ("read16_le", 2, false),
        ("read32_be", 4, true),
        ("read32_le", 4, false),
    ] {
        engine.register_fn(name, move |m: &mut Machine, cpu: i64, addr: i64| -> i64 {
            read_width(m, cpu, addr as u32, width, big)
        });
        engine.register_fn(
            name,
            move |m: &mut Machine, cpu: i64, addr: &str| -> Result<i64, Box<EvalAltResult>> {
                let addr = address(m, cpu, addr)?;
                Ok(read_width(m, cpu, addr, width, big))
            },
        );
    }
    engine.register_fn("pc", |m: &mut Machine, cpu: i64| -> i64 {
        m.borrow_mut().pc(cpu as usize).map_or(-1, i64::from)
    });
    engine.register_fn("regs", |m: &mut Machine, cpu: i64| -> Map {
        let mut map = Map::new();
        for (name, value) in m.borrow_mut().regs(cpu as usize) {
            map.insert(name.into(), Dynamic::from(value as i64));
        }
        map
    });
    engine.register_fn("disasm", |m: &mut Machine, cpu: i64, addr: i64| -> String {
        m.borrow_mut()
            .disasm(cpu as usize, addr as u32)
            .unwrap_or_default()
    });
    // The string forms throw on a name that does not resolve rather than
    // returning the unmapped value: a misspelled symbol is a script bug,
    // not a hole in the memory map.
    engine.register_fn(
        "read",
        |m: &mut Machine, cpu: i64, addr: &str| -> Result<i64, Box<EvalAltResult>> {
            let addr = address(m, cpu, addr)?;
            Ok(m.borrow_mut()
                .read(cpu as usize, addr)
                .map_or(-1, i64::from))
        },
    );
    engine.register_fn(
        "disasm",
        |m: &mut Machine, cpu: i64, addr: &str| -> Result<String, Box<EvalAltResult>> {
            let addr = address(m, cpu, addr)?;
            Ok(m.borrow_mut()
                .disasm(cpu as usize, addr)
                .unwrap_or_default())
        },
    );

    // --- Symbols ---
    // The game's ELF files, so the string address forms can name symbols
    // and `file:line`s. `--elf` loads them for the pre-bound `m`.
    engine.register_fn(
        "load_elf",
        |m: &mut Machine, path: &str| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .load_elf(&[PathBuf::from(path)])
                .map_err(|e| e.into())
        },
    );
    engine.register_fn(
        "load_elf",
        |m: &mut Machine, paths: Array| -> Result<(), Box<EvalAltResult>> {
            let paths = paths
                .into_iter()
                .map(|p| {
                    p.into_immutable_string()
                        .map(|s| PathBuf::from(s.as_str()))
                        .map_err(|t| format!("load_elf paths must be strings, not {t}"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            m.borrow_mut().load_elf(&paths).map_err(|e| e.into())
        },
    );
    // Resolve once, keep the int: the same rule as every string address.
    engine.register_fn(
        "address",
        |m: &mut Machine, cpu: i64, text: &str| -> Result<i64, Box<EvalAltResult>> {
            address(m, cpu, text).map(i64::from)
        },
    );
    engine.register_fn("symbols", |m: &mut Machine| -> Array {
        let s = m.borrow();
        let symbols = s.symbols();
        symbols
            .all()
            .iter()
            .map(|sym| symbol_to_map(symbols, sym))
            .collect()
    });

    // --- Devices ---
    // Every `Debuggable` on the board, which is the only way a script reaches
    // state that is not memory and not a CPU register: a sound board's mix
    // latch, a bank select, an inter-CPU handshake flag. Without these a
    // question like "does this game ever pan the FM" needs accessors compiled
    // into the tree and then removed again.
    engine.register_fn("devices", |m: &mut Machine| -> Array {
        m.borrow_mut()
            .device_names()
            .into_iter()
            .map(Dynamic::from)
            .collect()
    });
    engine.register_fn("device_registers", |m: &mut Machine, device: &str| -> Map {
        let mut map = Map::new();
        for (name, value) in m.borrow_mut().device_registers(device) {
            map.insert(name.into(), Dynamic::from(value as i64));
        }
        map
    });

    // --- Audio capture ---
    // `capture_audio()` starts accumulating, `write_audio(path)` stops and
    // writes a 16-bit mono WAV. Driving real input on a schedule is the only way
    // to reach a sound a game only makes during play, which a device-level
    // capture cannot produce.
    engine.register_fn(
        "capture_audio",
        |m: &mut Machine| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.capture_audio().map_err(lock_err))
        },
    );
    engine.register_fn(
        "write_audio",
        |m: &mut Machine, path: &str| -> Result<i64, Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.write_audio(path).map(|n| n as i64).map_err(|e| e.into()))
        },
    );

    // --- Watchpoints ---
    // `watch*` set on every CPU (see DebugSession::watch for why) and return the
    // CPU count; `hits()` drains the accumulated hits as an array of maps.
    engine.register_fn("cpu_count", |m: &mut Machine| -> i64 {
        m.borrow_mut().cpu_count() as i64
    });
    // Every family takes an optional `len` in the second position, covering
    // `len` bytes from the address: a struct, a tilemap row or a whole latch
    // rather than one byte. Omitted, it is 1, so every call written before the
    // ranges existed means what it did. The string forms of the every-CPU
    // watches resolve a symbol on the first CPU it names something on: see
    // `DebugSession::address_any_cpu`.
    engine.register_fn(
        "watch",
        |m: &mut Machine, addr: i64, kind: &str| -> Result<i64, Box<EvalAltResult>> {
            watch_all(m, addr as u32, 1, kind, WatchpointCondition::Always)
        },
    );
    engine.register_fn(
        "watch",
        |m: &mut Machine, addr: &str, kind: &str| -> Result<i64, Box<EvalAltResult>> {
            let addr = address_any_cpu(m, addr)?;
            watch_all(m, addr, 1, kind, WatchpointCondition::Always)
        },
    );
    engine.register_fn(
        "watch",
        |m: &mut Machine, addr: i64, len: i64, kind: &str| -> Result<i64, Box<EvalAltResult>> {
            watch_all(
                m,
                addr as u32,
                watch_len(len)?,
                kind,
                WatchpointCondition::Always,
            )
        },
    );
    engine.register_fn(
        "watch",
        |m: &mut Machine, addr: &str, len: i64, kind: &str| -> Result<i64, Box<EvalAltResult>> {
            let addr = address_any_cpu(m, addr)?;
            watch_all(m, addr, watch_len(len)?, kind, WatchpointCondition::Always)
        },
    );
    engine.register_fn(
        "watch_value",
        |m: &mut Machine, addr: i64, kind: &str, value: i64| -> Result<i64, Box<EvalAltResult>> {
            watch_all(
                m,
                addr as u32,
                1,
                kind,
                WatchpointCondition::Equals(value as u32),
            )
        },
    );
    engine.register_fn(
        "watch_value",
        |m: &mut Machine, addr: &str, kind: &str, value: i64| -> Result<i64, Box<EvalAltResult>> {
            let addr = address_any_cpu(m, addr)?;
            watch_all(m, addr, 1, kind, WatchpointCondition::Equals(value as u32))
        },
    );
    engine.register_fn(
        "watch_value",
        |m: &mut Machine,
         addr: i64,
         len: i64,
         kind: &str,
         value: i64|
         -> Result<i64, Box<EvalAltResult>> {
            watch_all(
                m,
                addr as u32,
                watch_len(len)?,
                kind,
                WatchpointCondition::Equals(value as u32),
            )
        },
    );
    engine.register_fn(
        "watch_value",
        |m: &mut Machine,
         addr: &str,
         len: i64,
         kind: &str,
         value: i64|
         -> Result<i64, Box<EvalAltResult>> {
            let addr = address_any_cpu(m, addr)?;
            watch_all(
                m,
                addr,
                watch_len(len)?,
                kind,
                WatchpointCondition::Equals(value as u32),
            )
        },
    );
    engine.register_fn(
        "watch_changed",
        |m: &mut Machine, addr: i64, kind: &str| -> Result<i64, Box<EvalAltResult>> {
            watch_all(m, addr as u32, 1, kind, WatchpointCondition::Changed)
        },
    );
    engine.register_fn(
        "watch_changed",
        |m: &mut Machine, addr: &str, kind: &str| -> Result<i64, Box<EvalAltResult>> {
            let addr = address_any_cpu(m, addr)?;
            watch_all(m, addr, 1, kind, WatchpointCondition::Changed)
        },
    );
    engine.register_fn(
        "watch_changed",
        |m: &mut Machine, addr: i64, len: i64, kind: &str| -> Result<i64, Box<EvalAltResult>> {
            watch_all(
                m,
                addr as u32,
                watch_len(len)?,
                kind,
                WatchpointCondition::Changed,
            )
        },
    );
    engine.register_fn(
        "watch_changed",
        |m: &mut Machine, addr: &str, len: i64, kind: &str| -> Result<i64, Box<EvalAltResult>> {
            let addr = address_any_cpu(m, addr)?;
            watch_all(m, addr, watch_len(len)?, kind, WatchpointCondition::Changed)
        },
    );
    engine.register_fn(
        "watch_bits",
        |m: &mut Machine,
         addr: i64,
         kind: &str,
         mask: i64,
         expected: i64|
         -> Result<i64, Box<EvalAltResult>> {
            watch_all(m, addr as u32, 1, kind, bits(mask, expected))
        },
    );
    engine.register_fn(
        "watch_bits",
        |m: &mut Machine,
         addr: &str,
         kind: &str,
         mask: i64,
         expected: i64|
         -> Result<i64, Box<EvalAltResult>> {
            let addr = address_any_cpu(m, addr)?;
            watch_all(m, addr, 1, kind, bits(mask, expected))
        },
    );
    engine.register_fn(
        "watch_bits",
        |m: &mut Machine,
         addr: i64,
         len: i64,
         kind: &str,
         mask: i64,
         expected: i64|
         -> Result<i64, Box<EvalAltResult>> {
            watch_all(m, addr as u32, watch_len(len)?, kind, bits(mask, expected))
        },
    );
    engine.register_fn(
        "watch_bits",
        |m: &mut Machine,
         addr: &str,
         len: i64,
         kind: &str,
         mask: i64,
         expected: i64|
         -> Result<i64, Box<EvalAltResult>> {
            let addr = address_any_cpu(m, addr)?;
            watch_all(m, addr, watch_len(len)?, kind, bits(mask, expected))
        },
    );
    engine.register_fn(
        "watch_cpu",
        |m: &mut Machine, cpu: i64, addr: i64, kind: &str| -> Result<(), Box<EvalAltResult>> {
            watch_cpu(m, cpu, addr as u32, 1, kind)
        },
    );
    engine.register_fn(
        "watch_cpu",
        |m: &mut Machine, cpu: i64, addr: &str, kind: &str| -> Result<(), Box<EvalAltResult>> {
            let addr = address(m, cpu, addr)?;
            watch_cpu(m, cpu, addr, 1, kind)
        },
    );
    engine.register_fn(
        "watch_cpu",
        |m: &mut Machine,
         cpu: i64,
         addr: i64,
         len: i64,
         kind: &str|
         -> Result<(), Box<EvalAltResult>> {
            watch_cpu(m, cpu, addr as u32, watch_len(len)?, kind)
        },
    );
    engine.register_fn(
        "watch_cpu",
        |m: &mut Machine,
         cpu: i64,
         addr: &str,
         len: i64,
         kind: &str|
         -> Result<(), Box<EvalAltResult>> {
            let addr = address(m, cpu, addr)?;
            watch_cpu(m, cpu, addr, watch_len(len)?, kind)
        },
    );
    engine.register_fn(
        "clear_watchpoints",
        |m: &mut Machine| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.clear_watchpoints().map_err(lock_err))
        },
    );
    engine.register_fn(
        "hits",
        |m: &mut Machine| -> Result<Array, Box<EvalAltResult>> {
            m.borrow_mut().mutate().map_err(lock_err).and_then(|mut s| {
                s.take_hits()
                    .map(|hits| hits.iter().map(hit_to_map).collect())
                    .map_err(|e| e.into())
            })
        },
    );

    // --- Event trace ---
    // CPU-agnostic, region-tagged, mirror-resolving bus events; `events()`
    // drains the collected events as an array of maps.
    engine.register_fn(
        "trace",
        |m: &mut Machine, on: bool| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.set_trace(on).map_err(lock_err))
        },
    );
    engine.register_fn("trace_enabled", |m: &mut Machine| -> bool {
        m.borrow_mut().trace_enabled()
    });
    engine.register_fn(
        "events",
        |m: &mut Machine| -> Result<Array, Box<EvalAltResult>> {
            m.borrow_mut().mutate().map_err(lock_err).and_then(|mut s| {
                s.take_events()
                    .map(|events| events.iter().map(event_to_map).collect())
                    .map_err(|e| e.into())
            })
        },
    );

    // --- Hang detection (per-frame PC sampling) ---
    engine.register_fn(
        "detect_hangs",
        |m: &mut Machine| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut().mutate().map_err(lock_err).and_then(|mut s| {
                s.detect_hangs(8, 120).map_err(lock_err) // Dig Dug defaults
            })
        },
    );
    engine.register_fn(
        "detect_hangs",
        |m: &mut Machine, window: i64, threshold: i64| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut().mutate().map_err(lock_err).and_then(|mut s| {
                s.detect_hangs(window.max(0) as u32, threshold.max(0) as u32)
                    .map_err(lock_err)
            })
        },
    );
    engine.register_fn(
        "hangs",
        |m: &mut Machine| -> Result<Array, Box<EvalAltResult>> {
            m.borrow_mut().mutate().map_err(lock_err).and_then(|mut s| {
                s.take_hangs()
                    .map(|hangs| hangs.iter().map(hang_to_map).collect())
                    .map_err(|e| e.into())
            })
        },
    );

    // --- Exceptions ---
    // What the CPUs took since boot (or the last call): `exceptions(cpu,
    // interrupts, count)` drains into an array of maps, in the `hits()` /
    // `events()` style. `cpu` is an index, or negative for every CPU;
    // `interrupts` decides whether hardware interrupts are listed at all,
    // since a game takes one or more a frame; `count` caps how many of the
    // most recent are returned. Empty on a clean boot.
    engine.register_fn(
        "exceptions",
        |m: &mut Machine,
         cpu: i64,
         interrupts: bool,
         count: i64|
         -> Result<Array, Box<EvalAltResult>> {
            m.borrow_mut().mutate().map_err(lock_err).and_then(|mut s| {
                let filter = if cpu < 0 { None } else { Some(cpu as usize) };
                s.take_exceptions(filter, interrupts, count.max(0) as usize)
                    .map(|excs| excs.iter().map(exception_to_map).collect())
                    .map_err(|e| e.into())
            })
        },
    );

    // --- Save state / reset ---
    engine.register_fn(
        "save_state",
        |m: &mut Machine| -> Result<Blob, Box<EvalAltResult>> {
            m.borrow()
                .save_state()
                .ok_or_else(|| "machine does not support save states".into())
        },
    );
    engine.register_fn(
        "load_state",
        |m: &mut Machine, data: Blob| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.load_state(&data).map_err(|e| e.into()))
        },
    );

    // --- Snapshot / restore ---
    // `save_state`/`load_state` above are the save-file pair: a blob a script
    // can write to disk. These are the rewind pair, and the snapshot is an
    // opaque type rather than a blob so it can carry the session's position
    // and refuse a restore onto the wrong machine.
    engine.register_fn(
        "snapshot",
        |m: &mut Machine| -> Result<Snapshot, Box<EvalAltResult>> {
            m.borrow().snapshot().map_err(|e| e.into())
        },
    );
    engine.register_fn(
        "restore",
        |m: &mut Machine, snapshot: Snapshot| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.restore(&snapshot).map_err(|e| e.into()))
        },
    );
    // What a script can read off a snapshot: enough to label a report or
    // budget a ring of them, not enough to take it apart.
    engine.register_fn("machine_id", |s: &mut Snapshot| -> String {
        s.machine_id().to_string()
    });
    engine.register_fn("frame", |s: &mut Snapshot| -> i64 { s.frame() as i64 });
    engine.register_fn("frame_tick", |s: &mut Snapshot| -> i64 {
        s.frame_tick() as i64
    });
    engine.register_fn("len", |s: &mut Snapshot| -> i64 { s.len() as i64 });
    engine.register_fn(
        "reset",
        |m: &mut Machine| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.reset().map_err(lock_err))
        },
    );

    // --- DIP switches ---
    // `dip_banks()` exposes the metadata a script needs to find an option;
    // `set_dip(option, choice)` is the ergonomic by-name setter for sweeps.
    engine.register_fn("dip_banks", |m: &mut Machine| -> Array {
        m.borrow().dip_banks().iter().map(dip_bank_to_map).collect()
    });
    engine.register_fn("dip_bank", |m: &mut Machine, bank: i64| -> i64 {
        i64::from(m.borrow().dip_bank_value(bank as usize))
    });
    engine.register_fn(
        "set_dip_bank",
        |m: &mut Machine, bank: i64, value: i64| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut().mutate().map_err(lock_err).and_then(|mut s| {
                s.set_dip_bank_value(bank as usize, value as u8)
                    .map_err(lock_err)
            })
        },
    );
    engine.register_fn(
        "set_dip_option",
        |m: &mut Machine, bank: i64, option: i64, value: i64| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut().mutate().map_err(lock_err).and_then(|mut s| {
                s.set_dip_option(bank as usize, option as usize, value as u8)
                    .map_err(lock_err)
            })
        },
    );
    engine.register_fn(
        "set_dip",
        |m: &mut Machine, option: &str, choice: &str| -> Result<bool, Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.set_dip_by_name(option, choice).map_err(lock_err))
        },
    );

    // --- Capture ---
    engine.register_fn(
        "screenshot",
        |m: &mut Machine, path: &str| -> Result<(), Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(lock_err)
                .and_then(|mut s| s.screenshot(path).map_err(|e| e.into()))
        },
    );

    // --- Identity / status ---
    engine.register_fn("frame_count", |m: &mut Machine| -> i64 {
        m.borrow().frame_count() as i64
    });
    engine.register_fn("id", |m: &mut Machine| -> String {
        m.borrow().machine_id()
    });
    engine.register_fn("display_size", |m: &mut Machine| -> Array {
        let (w, h) = m.borrow().display_size();
        vec![Dynamic::from(i64::from(w)), Dynamic::from(i64::from(h))]
    });
}

/// Parse a watch-kind string into the address-space kind(s) to set. `"access"`
/// expands to both a read and a write watchpoint.
fn parse_kind(s: &str) -> Result<Vec<WatchpointKind>, Box<EvalAltResult>> {
    match s.to_ascii_lowercase().as_str() {
        "read" | "r" => Ok(vec![WatchpointKind::Read]),
        "write" | "w" => Ok(vec![WatchpointKind::Write]),
        "access" | "rw" | "both" => Ok(vec![WatchpointKind::Read, WatchpointKind::Write]),
        other => Err(format!(
            "unknown watch kind {other:?}; use \"read\", \"write\", or \"access\""
        )
        .into()),
    }
}

/// Shared body for the `run_until` overloads.
fn run_until(
    m: &mut Machine,
    cpu: i64,
    addrs: &[u32],
    max_frames: i64,
    options: RunUntilOptions,
) -> Result<i64, Box<EvalAltResult>> {
    if cpu < 0 {
        return Err(format!("no cpu {cpu}").into());
    }
    m.borrow_mut().mutate().map_err(lock_err).and_then(|mut s| {
        s.run_until_with(cpu as usize, addrs, max_frames.max(0) as u64, options)
            .map(|frames| frames as i64)
            .map_err(lock_err)
    })
}

/// The CPU index of an address argument written as text.
fn cpu_index(cpu: i64) -> Result<usize, Box<EvalAltResult>> {
    usize::try_from(cpu).map_err(|_| format!("no cpu {cpu}").into())
}

/// Resolve an address argument written as text on `cpu`: a symbol, a
/// `file:line` or a `0x`/`$` hex number. See [`DebugSession::address`].
fn address(m: &Machine, cpu: i64, text: &str) -> Result<u32, Box<EvalAltResult>> {
    let cpu = cpu_index(cpu)?;
    m.borrow_mut().address(cpu, text).map_err(|e| e.into())
}

/// [`address`] for the bindings that act on every CPU. See
/// [`DebugSession::address_any_cpu`].
fn address_any_cpu(m: &Machine, text: &str) -> Result<u32, Box<EvalAltResult>> {
    m.borrow_mut().address_any_cpu(text).map_err(|e| e.into())
}

/// Shared body for the `poke` overloads.
fn poke(m: &mut Machine, cpu: i64, addr: u32, data: i64) -> Result<bool, Box<EvalAltResult>> {
    m.borrow_mut()
        .mutate()
        .map_err(lock_err)
        .and_then(|mut s| s.poke(cpu as usize, addr, data as u8).map_err(lock_err))
}

/// Shared body for the `set_reg` overloads.
fn set_reg(m: &mut Machine, cpu: i64, name: &str, value: u64) -> Result<(), Box<EvalAltResult>> {
    let cpu = cpu_index(cpu)?;
    m.borrow_mut()
        .mutate()
        .map_err(lock_err)
        .and_then(|mut s| s.set_reg(cpu, name, value).map_err(lock_err))
}

/// The address of an `int` form of `write_bytes`. Stricter than `poke`
/// about its arguments, which truncates them: a negative or too-large
/// address is an error here, not a wrapped one.
fn write_bytes_addr(addr: i64) -> Result<u32, Box<EvalAltResult>> {
    u32::try_from(addr)
        .map_err(|_| format!("write_bytes address {addr} is outside 0 to $FFFFFFFF").into())
}

/// Shared body for the `write_bytes` overloads.
fn write_bytes(
    m: &mut Machine,
    cpu: i64,
    addr: u32,
    bytes: &[u8],
) -> Result<(), Box<EvalAltResult>> {
    let cpu = cpu_index(cpu)?;
    m.borrow_mut()
        .mutate()
        .map_err(lock_err)
        .and_then(|mut s| s.write_bytes(cpu, addr, bytes).map_err(lock_err))
}

/// The byte values of the array form of `write_bytes`. Each must be an int
/// from 0 to 255: a word passed where a byte was meant is an error rather
/// than its low byte.
fn write_bytes_values(bytes: Array) -> Result<Vec<u8>, String> {
    bytes
        .into_iter()
        .enumerate()
        .map(|(i, v)| {
            v.as_int()
                .ok()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or_else(|| {
                    format!("write_bytes values must be ints from 0 to 255; element {i} is {v}")
                })
        })
        .collect()
}

/// The stop addresses of the array forms of `run_until`: ints, or strings
/// resolved on `cpu` as [`address`] does.
fn run_until_addrs(m: &Machine, cpu: i64, addrs: Array) -> Result<Vec<u32>, Box<EvalAltResult>> {
    addrs
        .into_iter()
        .map(|a| {
            if a.is_string() {
                let text = a.into_immutable_string()?;
                return address(m, cpu, &text);
            }
            a.as_int().map(|a| a as u32).map_err(|t| {
                format!("run_until addresses must be integers or strings, not {t}").into()
            })
        })
        .collect()
}

/// The options map of the four-argument `run_until` forms. An unknown key or a
/// value of the wrong type is an error rather than ignored: a misspelled
/// `feed_watchdog` would otherwise surface as a watchdog reset that the
/// script believes it asked to prevent.
fn run_until_options(map: Map) -> Result<RunUntilOptions, String> {
    let mut options = RunUntilOptions::default();
    for (key, value) in map {
        match key.as_str() {
            "feed_watchdog" => {
                options.feed_watchdog = value.as_bool().map_err(|t| {
                    format!("run_until option feed_watchdog must be a bool, not {t}")
                })?;
            }
            other => {
                return Err(format!(
                    "unknown run_until option {other:?}; the options are: feed_watchdog"
                ));
            }
        }
    }
    Ok(options)
}

/// A locked session reports the refusal as a script error, naming the reason.
fn lock_err(e: String) -> Box<EvalAltResult> {
    e.into()
}

/// Shared body for the `watch*` bindings: set the condition over `len` bytes
/// from `addr` on every CPU, for each requested kind, returning the CPU count.
fn watch_all(
    m: &mut Machine,
    addr: u32,
    len: u32,
    kind: &str,
    cond: WatchpointCondition,
) -> Result<i64, Box<EvalAltResult>> {
    let kinds = parse_kind(kind)?;
    m.borrow_mut().mutate().map_err(lock_err).and_then(|mut s| {
        let mut count = 0;
        for k in kinds {
            count = s.watch(addr, len, k, cond).map_err(lock_err)?;
        }
        Ok(count as i64)
    })
}

/// The byte count of a range watch, which the bindings take as an `int`.
///
/// A negative or absurd count is an error rather than a clamp: the length is
/// usually computed (`end - start`, a struct size from a symbol table), and a
/// clamp to 1 would arm the first byte and report success, which reads
/// downstream as "the game never touched the rest of it".
fn watch_len(len: i64) -> Result<u32, Box<EvalAltResult>> {
    u32::try_from(len)
        .ok()
        .filter(|n| (1..=MAX_WATCH_LEN).contains(n))
        .ok_or_else(|| format!("watch length {len} is outside 1 to {MAX_WATCH_LEN}").into())
}

/// The condition of the `watch_bits` overloads.
fn bits(mask: i64, expected: i64) -> WatchpointCondition {
    WatchpointCondition::Bits {
        mask: mask as u32,
        expected: expected as u32,
    }
}

/// Shared body for the `watch_cpu` overloads.
fn watch_cpu(
    m: &mut Machine,
    cpu: i64,
    addr: u32,
    len: u32,
    kind: &str,
) -> Result<(), Box<EvalAltResult>> {
    let k = parse_kind(kind)?;
    m.borrow_mut().mutate().map_err(lock_err).and_then(|mut s| {
        for kind in k {
            s.watch_cpu(cpu as usize, addr, len, kind, WatchpointCondition::Always)
                .map_err(lock_err)?;
        }
        Ok(())
    })
}

/// One symbol as `symbols()` returns it: `name`, `addr`, `size`, `kind`
/// (`func`, `object`, `label` or `abs`), `global`, `source` (the C file a
/// local symbol belongs to, or `()`), and `elf` (the file's path).
fn symbol_to_map(symbols: &Symbols, sym: &Symbol) -> Dynamic {
    let mut map = Map::new();
    map.insert("name".into(), Dynamic::from(sym.name.clone()));
    map.insert("addr".into(), Dynamic::from(i64::from(sym.addr)));
    map.insert("size".into(), Dynamic::from(i64::from(sym.size)));
    map.insert("kind".into(), Dynamic::from(sym.kind.label().to_string()));
    map.insert("global".into(), Dynamic::from(sym.global));
    map.insert(
        "source".into(),
        sym.source.clone().map_or(Dynamic::UNIT, Dynamic::from),
    );
    let elf = symbols
        .files()
        .get(sym.file)
        .map(|f| f.path.display().to_string())
        .unwrap_or_default();
    map.insert("elf".into(), Dynamic::from(elf));
    Dynamic::from(map)
}

/// Human-readable form of a hit's access source.
fn source_str(source: DebugAccessSource) -> String {
    match source {
        DebugAccessSource::Cpu(i) => format!("cpu:{i}"),
        DebugAccessSource::Dma => "dma".to_string(),
        DebugAccessSource::Device(name) => format!("device:{name}"),
        DebugAccessSource::Frontend => "frontend".to_string(),
        DebugAccessSource::Unknown => "unknown".to_string(),
    }
}

/// Convert a watchpoint hit into a script-visible map.
fn hit_to_map(hit: &WatchpointHit) -> Dynamic {
    let mut map = Map::new();
    map.insert("cpu".into(), (hit.cpu_index as i64).into());
    map.insert("addr".into(), (hit.addr as i64).into());
    let kind = match hit.kind {
        WatchpointKind::Read => "read",
        WatchpointKind::Write => "write",
    };
    map.insert("kind".into(), kind.into());
    map.insert("value".into(), (hit.value as i64).into());
    map.insert("width".into(), (i64::from(hit.width)).into());
    map.insert("pc".into(), hit.pc.map_or(-1i64, |p| p as i64).into());
    map.insert("cycle".into(), (hit.cycle as i64).into());
    map.insert("source".into(), source_str(hit.source).into());
    map.insert("region".into(), hit.region.unwrap_or("").into());
    // Nonzero only where the machine's queue filled and discarded what fired
    // next, which is the one thing a script cannot otherwise tell from a
    // complete capture.
    map.insert("dropped".into(), (i64::from(hit.dropped_after)).into());
    Dynamic::from_map(map)
}

/// Convert a bus trace event into a script-visible map. Absent optional fields
/// become `-1` (numbers) or `""` (strings).
fn event_to_map(event: &DebugEvent) -> Dynamic {
    let mut map = Map::new();
    map.insert("cycle".into(), (event.cycle as i64).into());
    map.insert("kind".into(), event.kind.label().into());
    // Whether the CPU stored something. A script filtering on the label would
    // have to know the taxonomy, and the obvious guess (a label ending "wr")
    // also catches "dma wr", which is not the routine's write.
    map.insert("write".into(), event.kind.is_cpu_write().into());
    map.insert("source".into(), source_str(event.source).into());
    map.insert(
        "cpu".into(),
        event.cpu_index.map_or(-1i64, |c| c as i64).into(),
    );
    map.insert("pc".into(), event.pc.map_or(-1i64, |p| p as i64).into());
    map.insert("addr".into(), event.addr.map_or(-1i64, |a| a as i64).into());
    map.insert(
        "value".into(),
        event.value.map_or(-1i64, |v| v as i64).into(),
    );
    map.insert("width".into(), (i64::from(event.width)).into());
    map.insert("region".into(), event.region.unwrap_or("").into());
    map.insert("device".into(), event.device.unwrap_or("").into());
    map.insert("detail".into(), event.detail.unwrap_or("").into());
    Dynamic::from_map(map)
}

/// Convert a DIP bank's static metadata into a script-visible map:
/// `{ name, options: [{ name, mask, apply, choices: [{ label, value }] }] }`.
fn dip_bank_to_map(bank: &DipSwitchBank) -> Dynamic {
    let mut map = Map::new();
    map.insert("name".into(), bank.name.into());
    let options: Array = bank.options.iter().map(dip_option_to_map).collect();
    map.insert("options".into(), Dynamic::from_array(options));
    Dynamic::from_map(map)
}

fn dip_option_to_map(option: &DipOption) -> Dynamic {
    let mut map = Map::new();
    map.insert("name".into(), option.name.into());
    map.insert("mask".into(), i64::from(option.mask).into());
    let apply = match option.apply {
        DipApplyTiming::Immediate => "immediate",
        DipApplyTiming::OnReset => "on_reset",
    };
    map.insert("apply".into(), apply.into());
    let choices: Array = option
        .choices
        .iter()
        .map(|c| {
            let mut cm = Map::new();
            cm.insert("label".into(), c.label.into());
            cm.insert("value".into(), i64::from(c.value).into());
            Dynamic::from_map(cm)
        })
        .collect();
    map.insert("choices".into(), Dynamic::from_array(choices));
    Dynamic::from_map(map)
}

/// Convert one noticed exception into a script-visible map:
/// `{ frame, cpu, kind, label, pc, seq, line }`. `kind` is one of `"fault"`,
/// `"trap"`, `"halt"`, `"interrupt"`; `line` is the rendered line the
/// debugger engine formats for the same exception.
fn exception_to_map(seen: &SeenException) -> Dynamic {
    let mut map = Map::new();
    map.insert("frame".into(), (seen.frame as i64).into());
    map.insert("cpu".into(), (seen.cpu as i64).into());
    let kind = match seen.exception.kind {
        phosphor_core::core::debug::ExceptionKind::Fault => "fault",
        phosphor_core::core::debug::ExceptionKind::Trap => "trap",
        phosphor_core::core::debug::ExceptionKind::Halt => "halt",
        phosphor_core::core::debug::ExceptionKind::Interrupt => "interrupt",
    };
    map.insert("kind".into(), kind.into());
    map.insert("label".into(), seen.exception.label.clone().into());
    map.insert("pc".into(), (seen.exception.pc as i64).into());
    map.insert("seq".into(), (seen.exception.seq as i64).into());
    map.insert(
        "line".into(),
        exception_line(seen.frame, seen.cpu, &seen.exception).into(),
    );
    Dynamic::from_map(map)
}

/// Convert a hang report into a script-visible map.
fn hang_to_map(report: &HangReport) -> Dynamic {
    let mut map = Map::new();
    map.insert("cpu".into(), (report.cpu_index as i64).into());
    map.insert("pc".into(), (report.pc as i64).into());
    map.insert("window_lo".into(), (report.window_lo as i64).into());
    map.insert("window_hi".into(), (report.window_hi as i64).into());
    map.insert(
        "frames_stuck".into(),
        (i64::from(report.frames_stuck)).into(),
    );
    Dynamic::from_map(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhai::Scope;

    use phosphor_core::core::machine::InputEvent;

    use crate::test_support::{COIN_ID, stub_session};

    /// Build the engine and a pre-bound `m` in a scope, over a stub machine.
    fn engine_with_m(has_debug: bool) -> (Engine, Scope<'static>, Machine) {
        let (session, _rec) = stub_session(has_debug);
        let m: Machine = Rc::new(RefCell::new(session));
        let mut scope = Scope::new();
        scope.push("m", m.clone());
        (build_engine(), scope, m)
    }

    /// Byte order is in the name because it cannot be inferred, so the test
    /// pins both readings of the same two bytes rather than one of them.
    #[test]
    fn multi_byte_reads_compose_in_the_order_their_name_states() {
        let (mut engine, mut scope, m) = engine_with_m(true);
        {
            let mut s = m.borrow_mut();
            let mut w = s.mutate().expect("unlocked");
            w.write_bytes(0, 0x40, &[0x12, 0x34, 0x56, 0x78])
                .expect("stub memory takes a write");
        }
        register_machine_handle(&mut engine, m);

        for (expr, want) in [
            ("machine().read16_be(0, 0x40)", 0x1234),
            ("machine().read16_le(0, 0x40)", 0x3412),
            ("machine().read32_be(0, 0x40)", 0x12345678),
            ("machine().read32_le(0, 0x40)", 0x78563412),
        ] {
            let got = engine
                .eval_with_scope::<i64>(&mut scope, expr)
                .unwrap_or_else(|e| panic!("{expr}: {e}"));
            assert_eq!(got, want, "{expr}");
        }
    }

    /// An unmapped byte makes the whole composed read `-1`, rather than a
    /// plausible number with a hole in it.
    #[test]
    fn a_composed_read_over_an_unmapped_byte_is_minus_one() {
        // has_debug = false → no debug bus → every byte reads as None, the
        // same lever `read_of_unmapped_is_minus_one` uses.
        let (mut engine, mut scope, m) = engine_with_m(false);
        register_machine_handle(&mut engine, m);
        for expr in [
            "machine().read16_be(0, 0x10)",
            "machine().read16_le(0, 0x10)",
            "machine().read32_be(0, 0x10)",
            "machine().read32_le(0, 0x10)",
        ] {
            let got = engine
                .eval_with_scope::<i64>(&mut scope, expr)
                .unwrap_or_else(|e| panic!("{expr}: {e}"));
            assert_eq!(got, -1, "{expr}");
        }
    }

    /// The problem `machine()` exists for: a Rhai `fn` cannot see `m`, and
    /// finding out costs a whole run because the failure is at call time.
    #[test]
    fn a_script_function_cannot_see_the_bound_m() {
        let (engine, mut scope, _m) = engine_with_m(true);
        let err = engine
            .run_with_scope(
                &mut scope,
                "fn peek() { m.frame_count() } \
                 peek();",
            )
            .expect_err("a script fn cannot reach a scope variable");
        let text = format!("{err}");
        assert!(
            text.contains("m"),
            "the error names the variable it could not find: {text}"
        );
    }

    /// And the fix: the same helper reaches the machine through a registered
    /// function, with no parameter threaded through it.
    #[test]
    fn a_script_function_reaches_the_machine_through_the_registered_handle() {
        let (mut engine, mut scope, m) = engine_with_m(true);
        register_machine_handle(&mut engine, m);

        engine
            .run_with_scope(
                &mut scope,
                "fn peek() { machine().frame_count() } \
                 let before = peek(); \
                 machine().run_frames(2); \
                 let after = peek(); \
                 if after <= before { throw \"the helper did not see the frames run\"; }",
            )
            .expect("the helper reaches the machine");
    }

    /// With no machine bound, `machine()` says so rather than reading as a
    /// misspelled function name.
    #[test]
    fn machine_without_a_bound_handle_explains_itself() {
        let engine = build_engine();
        let err = engine
            .eval::<i64>("machine().frame_count()")
            .expect_err("nothing is bound");
        let text = format!("{err}");
        assert!(text.contains("no machine is bound"), "{text}");
        assert!(text.contains("--machine"), "says how to fix it: {text}");
    }

    /// A search path is what lets a script somewhere else reach a shared
    /// library. Without one the import fails, which is the behavior that sends
    /// people to write throwaway probes into the tree beside the library.
    #[test]
    fn a_search_path_is_what_lets_an_import_reach_a_library_elsewhere() {
        let dir = std::env::temp_dir().join(format!("phosphor-script-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(dir.join("lib.rhai"), "fn answer() { 42 }").expect("module");

        // Inline source has no file to be relative to, so with no search path
        // the module is simply not found.
        let plain = build_engine();
        let err = plain
            .eval::<i64>(r#"import "lib" as l; l::answer()"#)
            .expect_err("no search path, so nothing resolves it");
        assert!(
            format!("{err}").contains("lib"),
            "the error should name the module: {err}"
        );

        let mut engine = build_engine();
        set_script_search_paths(&mut engine, std::slice::from_ref(&dir));
        let got = engine
            .eval::<i64>(r#"import "lib" as l; l::answer()"#)
            .expect("the search path resolves it");
        assert_eq!(got, 42);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An empty list leaves the engine's own resolution alone rather than
    /// installing a collection that behaves subtly differently.
    #[test]
    fn no_search_paths_changes_nothing() {
        let mut engine = build_engine();
        set_script_search_paths(&mut engine, &[]);
        let err = engine
            .eval::<i64>(r#"import "definitely-not-here" as l; l::answer()"#)
            .expect_err("still unresolvable");
        assert!(format!("{err}").contains("definitely-not-here"), "{err}");
    }

    #[test]
    fn open_with_unknown_rom_set_errors_naming_what_the_machine_accepts() {
        // The strict resolver rejects the name before touching the disk, so
        // no ROMs are needed.
        let engine = build_engine();
        let Err(err) = engine.eval::<Machine>("open(\"galaga\", \"/nonexistent\", \"not-a-set\")")
        else {
            panic!("unknown rom_set should fail");
        };
        let msg = err.to_string();
        assert!(msg.contains("not-a-set"), "{msg}");
        assert!(msg.contains("known sets:"), "{msg}");
    }

    #[test]
    fn run_frames_advances_frame_count() {
        let (engine, mut scope, _m) = engine_with_m(true);
        let frames = engine
            .eval_with_scope::<i64>(&mut scope, "m.run_frames(3); m.frame_count()")
            .unwrap();
        assert_eq!(frames, 3);
    }

    #[test]
    fn read_returns_the_seed() {
        let (engine, mut scope, _m) = engine_with_m(true);
        let v = engine
            .eval_with_scope::<i64>(&mut scope, "m.read(0, 0x10)")
            .unwrap();
        assert_eq!(v, 0x11);
    }

    #[test]
    fn read_of_unmapped_is_minus_one() {
        // has_debug = false → no debug bus → read yields None → -1.
        let (engine, mut scope, _m) = engine_with_m(false);
        let v = engine
            .eval_with_scope::<i64>(&mut scope, "m.read(0, 0x10)")
            .unwrap();
        assert_eq!(v, -1);
    }

    #[test]
    fn poke_then_read_via_script() {
        let (engine, mut scope, _m) = engine_with_m(true);
        let v = engine
            .eval_with_scope::<i64>(&mut scope, "m.poke(0, 0x20, 0xEE); m.read(0, 0x20)")
            .unwrap();
        assert_eq!(v, 0xEE);
        // poke reports whether the machine has a debug bus.
        assert!(
            engine
                .eval_with_scope::<bool>(&mut scope, "m.poke(0, 0x21, 1)")
                .unwrap()
        );
    }

    #[test]
    fn poke_without_debug_returns_false_via_script() {
        let (engine, mut scope, _m) = engine_with_m(false);
        assert!(
            !engine
                .eval_with_scope::<bool>(&mut scope, "m.poke(0, 0x20, 0xEE)")
                .unwrap()
        );
    }

    #[test]
    fn write_bytes_stores_in_ascending_order() {
        let (engine, mut scope, _m) = engine_with_m(true);
        for script in [
            "m.write_bytes(0, 0x20, [0x12, 0x34, 0x56, 0x78]);",
            "let b = blob(4); b[0] = 0x12; b[1] = 0x34; b[2] = 0x56; b[3] = 0x78; \
             m.write_bytes(0, 0x20, b);",
        ] {
            let v = engine
                .eval_with_scope::<Array>(
                    &mut scope,
                    &format!(
                        "{script} let out = [m.read(0, 0x20), m.read(0, 0x21), \
                         m.read(0, 0x22), m.read(0, 0x23)]; \
                         m.write_bytes(0, 0x20, [0, 0, 0, 0]); out"
                    ),
                )
                .unwrap_or_else(|e| panic!("{script}: {e}"));
            let v: Vec<i64> = v.into_iter().map(|d| d.as_int().unwrap()).collect();
            assert_eq!(v, [0x12, 0x34, 0x56, 0x78], "{script}");
        }
        engine
            .run_with_scope(&mut scope, "m.write_bytes(0, 0x20, []);")
            .expect("an empty write is a no-op");
    }

    #[test]
    fn write_bytes_refuses_bad_arguments() {
        let (engine, mut scope, m) = engine_with_m(true);
        for (script, expected) in [
            (
                "m.write_bytes(0, 0x20, [1, 0x100]);",
                "values must be ints from 0 to 255; element 1 is 256",
            ),
            (r#"m.write_bytes(0, 0x20, [1, "x"]);"#, "element 1 is x"),
            ("m.write_bytes(0, 0x20, [-1]);", "element 0 is -1"),
            (
                "m.write_bytes(0, -1, [1]);",
                "address -1 is outside 0 to $FFFFFFFF",
            ),
            ("m.write_bytes(-1, 0x20, [1]);", "no cpu -1"),
            ("m.write_bytes(4, 0x20, [1]);", "no cpu 4"),
            (
                "m.write_bytes(0, 0xFFFFFFFF, [1, 2]);",
                "write_bytes of 2 byte(s) at $FFFFFFFF runs past the end of the address space",
            ),
        ] {
            let err = engine
                .run_with_scope(&mut scope, script)
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected), "{script}: {err}");
        }
        assert_eq!(
            engine
                .eval_with_scope::<i64>(&mut scope, "m.read(0, 0x20)")
                .unwrap(),
            0x21,
            "no refused write stored anything"
        );
        m.borrow_mut().set_locked(true);
        let err = engine
            .run_with_scope(&mut scope, "m.write_bytes(0, 0x20, [1]);")
            .unwrap_err()
            .to_string();
        assert!(err.contains("locked"), "{err}");
    }

    #[test]
    fn write_bytes_refuses_io_unmapped_and_rom_and_writes_nothing() {
        use crate::test_support::{STUB_IO, STUB_ROM, STUB_UNMAPPED};

        let (engine, mut scope, _m) = engine_with_m(true);
        for (at, expected) in [
            (
                STUB_IO,
                format!("${STUB_IO:06X} is I/O, so nothing was written"),
            ),
            (
                STUB_UNMAPPED,
                format!("${STUB_UNMAPPED:06X} is not backed memory"),
            ),
            (
                STUB_ROM,
                format!(
                    "${STUB_ROM:06X} is read-only memory (ROM), which the CPU cannot write, \
                     so nothing was written"
                ),
            ),
        ] {
            // Two bytes of backed memory first, then the refused address.
            let start = at - 2;
            let err = engine
                .run_with_scope(
                    &mut scope,
                    &format!("m.write_bytes(0, {start}, [0xAA, 0xBB, 0xCC]);"),
                )
                .unwrap_err()
                .to_string();
            assert!(err.contains(&expected), "{err}");
            let left = engine
                .eval_with_scope::<i64>(&mut scope, &format!("m.read(0, {start})"))
                .unwrap();
            assert_eq!(
                left,
                i64::from((start as u8).wrapping_add(1)),
                "the backed bytes before ${at:X} were not written"
            );
        }
        // poke still patches what write_bytes refuses.
        let patched = engine
            .eval_with_scope::<i64>(
                &mut scope,
                &format!("m.poke(0, {STUB_ROM}, 0x5A); m.read(0, {STUB_ROM})"),
            )
            .unwrap();
        assert_eq!(patched, 0x5A);
    }

    #[test]
    fn write_bytes_throws_without_debug_support() {
        let (engine, mut scope, _m) = engine_with_m(false);
        let err = engine
            .run_with_scope(&mut scope, "m.write_bytes(0, 0x20, [1]);")
            .unwrap_err()
            .to_string();
        assert!(err.contains("no debug support"), "{err}");
    }

    #[test]
    fn watchpoint_via_script() {
        let (engine, mut scope, _m) = engine_with_m(true);
        let n = engine
            .eval_with_scope::<i64>(&mut scope, r#"m.watch(0x40, "write")"#)
            .unwrap();
        assert_eq!(n, 1); // stub exposes one CPU
        engine
            .run_with_scope(&mut scope, "m.poke(0, 0x40, 0x99);")
            .unwrap();

        let hits = engine
            .eval_with_scope::<Array>(&mut scope, "m.hits()")
            .unwrap();
        assert_eq!(hits.len(), 1);
        let hit = hits[0].clone().cast::<Map>();
        assert_eq!(hit["addr"].as_int().unwrap(), 0x40);
        assert_eq!(hit["value"].as_int().unwrap(), 0x99);
        assert_eq!(hit["cpu"].as_int().unwrap(), 0);
        assert_eq!(hit["kind"].clone().into_string().unwrap(), "write");

        // hits() drains — a second call is empty.
        assert!(
            engine
                .eval_with_scope::<Array>(&mut scope, "m.hits()")
                .unwrap()
                .is_empty()
        );
    }

    /// Every `watch*` family takes a byte count in the second position, and it
    /// reaches the address space: arming two bytes catches a write to the
    /// second and not to the third. The risk is a wrong argument order in one
    /// of the eight range overloads, which a test of `watch` alone would miss;
    /// the stub ignores conditions, so what each line pins is the plumbing of
    /// `len`, not what the condition means.
    #[test]
    fn every_watch_family_takes_a_range() {
        for arm in [
            r#"m.watch(0x40, 2, "write");"#,
            r#"m.watch_value(0x40, 2, "write", 0x99);"#,
            r#"m.watch_changed(0x40, 2, "write");"#,
            r#"m.watch_bits(0x40, 2, "write", 0xFF, 0x99);"#,
            r#"m.watch_cpu(0, 0x40, 2, "write");"#,
        ] {
            let (engine, mut scope, _m) = engine_with_m(true);
            engine.run_with_scope(&mut scope, arm).unwrap();
            engine
                .run_with_scope(&mut scope, "m.poke(0, 0x41, 0x99); m.poke(0, 0x42, 0x99);")
                .unwrap();
            let addrs: Vec<i64> = engine
                .eval_with_scope::<Array>(&mut scope, "m.hits()")
                .unwrap()
                .iter()
                .map(|h| h.clone().cast::<Map>()["addr"].as_int().unwrap())
                .collect();
            assert_eq!(addrs, vec![0x41], "{arm}");
        }
    }

    /// A length that is empty, negative or past the bound throws, naming the
    /// bound. A negative one matters most: it is what a computed `end - start`
    /// produces when the two are the wrong way round.
    #[test]
    fn a_watch_range_outside_the_bound_throws() {
        let (engine, mut scope, _m) = engine_with_m(true);
        for arm in [
            r#"m.watch(0x40, 0, "write")"#,
            r#"m.watch(0x40, -2, "write")"#,
            r#"m.watch_cpu(0, 0x40, 99999, "write")"#,
        ] {
            let err = engine
                .run_with_scope(&mut scope, arm)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&format!("1 to {MAX_WATCH_LEN}")),
                "{arm}: {err}"
            );
        }
    }

    #[test]
    fn watch_bad_kind_throws() {
        let (engine, mut scope, _m) = engine_with_m(true);
        let err = engine
            .eval_with_scope::<i64>(&mut scope, r#"m.watch(0x40, "bogus")"#)
            .unwrap_err();
        assert!(matches!(*err, EvalAltResult::ErrorRuntime(..)));
    }

    #[test]
    fn event_trace_via_script() {
        let (engine, mut scope, _m) = engine_with_m(true);
        engine
            .run_with_scope(&mut scope, "m.trace(true); m.run_frames(2);")
            .unwrap();
        let events = engine
            .eval_with_scope::<Array>(&mut scope, "m.events()")
            .unwrap();
        assert_eq!(events.len(), 2);
        let e = events[0].clone().cast::<Map>();
        assert_eq!(e["addr"].as_int().unwrap(), 0x1234);
        assert_eq!(e["kind"].clone().into_string().unwrap(), "mem wr");
        assert_eq!(e["region"].clone().into_string().unwrap(), "test-ram");
        // events() drains — a second call is empty.
        assert!(
            engine
                .eval_with_scope::<Array>(&mut scope, "m.events()")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn hang_detection_via_script() {
        let (engine, mut scope, _m) = engine_with_m(true);
        engine
            .run_with_scope(&mut scope, "m.detect_hangs(8, 3); m.run_frames(5);")
            .unwrap();
        let hangs = engine
            .eval_with_scope::<Array>(&mut scope, "m.hangs()")
            .unwrap();
        assert_eq!(hangs.len(), 1);
        let h = hangs[0].clone().cast::<Map>();
        assert_eq!(h["cpu"].as_int().unwrap(), 0);
        assert_eq!(h["pc"].as_int().unwrap(), 0x1234);
        assert!(h["frames_stuck"].as_int().unwrap() >= 3);
    }

    /// The rewind pair through the bindings. A `Snapshot` is opaque: a script
    /// holds it in a variable and hands it back, which is the whole surface.
    #[test]
    fn snapshot_restore_via_script() {
        let (engine, mut scope, _m) = engine_with_m(true);
        let restored = engine
            .eval_with_scope::<i64>(
                &mut scope,
                r#"
                    m.poke(0, 0x50, 0xAA);
                    let snap = m.snapshot();
                    m.poke(0, 0x50, 0xBB);
                    m.restore(snap);
                    m.read(0, 0x50)
                "#,
            )
            .unwrap();
        assert_eq!(restored, 0xAA);
    }

    /// A script can label a report or budget a ring of snapshots without being
    /// able to take one apart.
    #[test]
    fn a_snapshot_reports_where_and_how_big_via_script() {
        let (engine, mut scope, _m) = engine_with_m(true);
        let out = engine
            .eval_with_scope::<Map>(
                &mut scope,
                r#"
                    m.run_frames(3);
                    m.poke(0, 0x50, 0xAA);
                    let snap = m.snapshot();
                    #{ id: snap.machine_id(), frame: snap.frame(),
                       tick: snap.frame_tick(), len: snap.len() }
                "#,
            )
            .unwrap();
        assert_eq!(out["frame"].as_int().unwrap(), 3);
        assert_eq!(out["tick"].as_int().unwrap(), 0);
        assert!(out["len"].as_int().unwrap() > 0);
        assert!(!out["id"].clone().into_string().unwrap().is_empty());
    }

    /// Both halves of the rewind pair are refused while the session is locked,
    /// like every other mutating binding. `snapshot` reads, so it is not.
    #[test]
    fn restore_is_refused_while_locked() {
        let (engine, mut scope, m) = engine_with_m(true);
        let snap = m.borrow().snapshot().expect("stub supports save states");
        m.borrow_mut().set_locked(true);
        let err = engine
            .run_with_scope(&mut scope, "m.restore(m.snapshot());")
            .unwrap_err()
            .to_string();
        assert!(err.contains("locked"), "got {err:?}");
        let _ = snap;
    }

    #[test]
    fn save_load_state_via_script() {
        let (engine, mut scope, _m) = engine_with_m(true);
        let restored = engine
            .eval_with_scope::<i64>(
                &mut scope,
                r#"
                    m.poke(0, 0x50, 0xAA);
                    let snap = m.save_state();
                    m.poke(0, 0x50, 0xBB);
                    m.load_state(snap);
                    m.read(0, 0x50)
                "#,
            )
            .unwrap();
        assert_eq!(restored, 0xAA);
    }

    #[test]
    fn dip_editing_via_script() {
        let (engine, mut scope, _m) = engine_with_m(true);

        let banks = engine
            .eval_with_scope::<Array>(&mut scope, "m.dip_banks()")
            .unwrap();
        assert_eq!(banks.len(), 1);
        let bank = banks[0].clone().cast::<Map>();
        assert_eq!(bank["name"].clone().into_string().unwrap(), "TEST");

        assert!(
            engine
                .eval_with_scope::<bool>(&mut scope, r#"m.set_dip("Lives", "5")"#)
                .unwrap()
        );
        assert_eq!(
            engine
                .eval_with_scope::<i64>(&mut scope, "m.dip_bank(0) & 0x03")
                .unwrap(),
            0x01
        );
    }

    #[test]
    fn input_reaches_handle_input() {
        let (session, rec) = stub_session(true);
        let m: Machine = Rc::new(RefCell::new(session));
        let mut scope = Scope::new();
        scope.push("m", m.clone());
        build_engine()
            .run_with_scope(
                &mut scope,
                r#"m.input("coin", true); m.run_frames(1); m.input("coin", false);"#,
            )
            .unwrap();

        assert_eq!(
            rec.borrow().inputs,
            vec![
                InputEvent::Button {
                    id: COIN_ID,
                    pressed: true
                },
                InputEvent::Button {
                    id: COIN_ID,
                    pressed: false
                },
            ]
        );
        assert_eq!(m.borrow().frame_count(), 1);
    }

    #[test]
    fn analog_input_bindings_reach_handle_input() {
        let (session, rec) = stub_session(true);
        let m: Machine = Rc::new(RefCell::new(session));
        let mut scope = Scope::new();
        scope.push("m", m.clone());
        build_engine()
            .run_with_scope(
                &mut scope,
                r#"m.input_axis("coin", 0.5); m.input_relative("coin", -3.0);"#,
            )
            .unwrap();

        assert_eq!(
            rec.borrow().inputs,
            vec![
                InputEvent::Absolute {
                    id: COIN_ID,
                    value: 0.5
                },
                InputEvent::Relative {
                    id: COIN_ID,
                    delta: -3.0
                },
            ]
        );
    }

    #[test]
    fn pc_regs_disasm_and_display_size_bindings() {
        let (engine, mut scope, _m) = engine_with_m(true);

        assert_eq!(
            engine
                .eval_with_scope::<i64>(&mut scope, "m.pc(0)")
                .unwrap(),
            0x1234
        );

        let regs = engine
            .eval_with_scope::<Map>(&mut scope, "m.regs(0)")
            .unwrap();
        assert_eq!(regs["A"].as_int().unwrap(), 0x42);
        assert_eq!(regs["PC"].as_int().unwrap(), 0x1234);

        assert_eq!(
            engine
                .eval_with_scope::<String>(&mut scope, "m.disasm(0, 0x1000)")
                .unwrap(),
            "NOP"
        );

        let size = engine
            .eval_with_scope::<Array>(&mut scope, "m.display_size()")
            .unwrap();
        assert_eq!(size[0].as_int().unwrap(), 4);
        assert_eq!(size[1].as_int().unwrap(), 3);

        assert_eq!(
            engine
                .eval_with_scope::<String>(&mut scope, "m.id()")
                .unwrap(),
            "stub"
        );
        assert_eq!(
            engine
                .eval_with_scope::<i64>(&mut scope, "m.step()")
                .unwrap(),
            1
        );
    }

    /// Devices are the only script-visible route to state that is neither
    /// memory nor a CPU register: a sound board's mix latch, a bank select, an
    /// FM chip's routing pins.
    #[test]
    fn device_bindings_list_and_read_registers() {
        let (engine, mut scope, _m) = engine_with_m(true);

        let names = engine
            .eval_with_scope::<Array>(&mut scope, "m.devices()")
            .unwrap();
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].clone().into_string().unwrap(), "Sound");

        let regs = engine
            .eval_with_scope::<Map>(&mut scope, r#"m.device_registers("Sound")"#)
            .unwrap();
        assert_eq!(regs["MIX"].as_int().unwrap(), 0xFE);
        assert_eq!(regs["BANK"].as_int().unwrap(), 2);

        // An unknown name is an empty map rather than an error: a script that
        // sweeps several boards should be able to ask without guarding.
        let none = engine
            .eval_with_scope::<Map>(&mut scope, r#"m.device_registers("nope")"#)
            .unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn max_operations_aborts_an_infinite_loop() {
        let (mut engine, mut scope, _m) = engine_with_m(true);
        // Tighten the guard so the abort is fast; the default is a generous
        // backstop that would take far too long to hit in a unit test.
        engine.set_max_operations(10_000);
        let err = engine
            .run_with_scope(&mut scope, "let i = 0; while true { i += 1; }")
            .unwrap_err();
        assert!(
            matches!(*err, EvalAltResult::ErrorTooManyOperations(_)),
            "expected ErrorTooManyOperations, got {err:?}"
        );
    }

    #[test]
    fn exceptions_empty_on_clean_boot() {
        let (engine, mut scope, _m) = engine_with_m(true);
        engine
            .run_with_scope(&mut scope, "m.run_frames(3);")
            .unwrap();
        // The stub CPU takes no exceptions, so both filter settings agree.
        for interrupts in ["false", "true"] {
            let excs = engine
                .eval_with_scope::<Array>(
                    &mut scope,
                    &format!("m.exceptions(-1, {interrupts}, 32)"),
                )
                .unwrap();
            assert!(excs.is_empty(), "interrupts={interrupts}");
        }
        // Draining: a second call is empty too.
        assert!(
            engine
                .eval_with_scope::<Array>(&mut scope, "m.exceptions(-1, false, 32)")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn exception_to_map_fields() {
        use phosphor_core::core::debug::{DebugException, ExceptionKind};

        let seen = SeenException {
            frame: 600,
            cpu: 1,
            exception: DebugException {
                seq: 7,
                kind: ExceptionKind::Fault,
                vector: 2,
                label: "bus error".to_string(),
                pc: 0x1000,
                frame_pc: 0x1006,
                sr: 0x2700,
                handler: 0x2000,
                access: Some((0x3000, true)),
            },
        };
        let map = exception_to_map(&seen).cast::<Map>();
        assert_eq!(map["frame"].as_int().unwrap(), 600);
        assert_eq!(map["cpu"].as_int().unwrap(), 1);
        assert_eq!(map["kind"].clone().into_string().unwrap(), "fault");
        assert_eq!(map["label"].clone().into_string().unwrap(), "bus error");
        assert_eq!(map["pc"].as_int().unwrap(), 0x1000);
        assert_eq!(map["seq"].as_int().unwrap(), 7);
        let line = map["line"].clone().into_string().unwrap();
        assert!(line.contains("bus error"), "{line}");
        assert!(line.contains("0x1000"), "{line}");
        assert!(line.contains("write"), "{line}");

        // Every kind maps to the lowercase name the binding documents.
        for (kind, name) in [
            (ExceptionKind::Fault, "fault"),
            (ExceptionKind::Trap, "trap"),
            (ExceptionKind::Halt, "halt"),
            (ExceptionKind::Interrupt, "interrupt"),
        ] {
            let mut e = seen.clone();
            e.exception.kind = kind;
            e.exception.access = None;
            let map = exception_to_map(&e).cast::<Map>();
            assert_eq!(map["kind"].clone().into_string().unwrap(), name);
        }
    }

    #[test]
    fn exceptions_binding_reports_a_forced_fault() {
        use phosphor_core::core::debug::{DebugException, ExceptionKind};

        use crate::test_support::stub_session_with_exceptions;

        fn canned() -> Vec<DebugException> {
            vec![
                DebugException {
                    seq: 1,
                    kind: ExceptionKind::Fault,
                    vector: 2,
                    label: "bus error".to_string(),
                    pc: 0x1000,
                    frame_pc: 0x1006,
                    sr: 0x2700,
                    handler: 0x2000,
                    access: Some((0x3000, true)),
                },
                DebugException {
                    seq: 2,
                    kind: ExceptionKind::Interrupt,
                    vector: 24,
                    label: "VBLANK".to_string(),
                    pc: 0x2000,
                    frame_pc: 0x2000,
                    sr: 0x2000,
                    handler: 0x2100,
                    access: None,
                },
            ]
        }

        // Fresh session over the canned history, then one `exceptions` call.
        // No frames are run: the take drains the CPUs itself, tagging frame 0.
        fn query(cpu: i64, interrupts: bool, count: i64) -> Array {
            let (session, _rec) = stub_session_with_exceptions(true, canned());
            let m: Machine = Rc::new(RefCell::new(session));
            let mut scope = Scope::new();
            scope.push("m", m);
            build_engine()
                .eval_with_scope::<Array>(
                    &mut scope,
                    &format!("m.exceptions({cpu}, {interrupts}, {count})"),
                )
                .unwrap()
        }

        // Interrupts included: both, most recent last.
        let all = query(-1, true, 32);
        assert_eq!(all.len(), 2);
        let first = all[0].clone().cast::<Map>();
        let second = all[1].clone().cast::<Map>();
        assert_eq!(first["kind"].clone().into_string().unwrap(), "fault");
        assert_eq!(first["frame"].as_int().unwrap(), 0);
        assert_eq!(second["kind"].clone().into_string().unwrap(), "interrupt");
        assert!(
            second["line"]
                .clone()
                .into_string()
                .unwrap()
                .contains("VBLANK"),
            "{}",
            second["line"].clone().into_string().unwrap()
        );

        // Interrupts left out: only the fault.
        let faults = query(-1, false, 32);
        assert_eq!(faults.len(), 1);
        assert_eq!(
            faults[0].clone().cast::<Map>()["kind"]
                .clone()
                .into_string()
                .unwrap(),
            "fault"
        );

        // The CPU filter selects, and the count cap keeps the most recent.
        assert!(query(1, true, 32).is_empty());
        let capped = query(-1, true, 1);
        assert_eq!(capped.len(), 1);
        assert_eq!(
            capped[0].clone().cast::<Map>()["kind"]
                .clone()
                .into_string()
                .unwrap(),
            "interrupt"
        );

        // The take drains: a second call on the same session is empty.
        let (session, _rec) = stub_session_with_exceptions(true, canned());
        let m: Machine = Rc::new(RefCell::new(session));
        let mut scope = Scope::new();
        scope.push("m", m);
        let engine = build_engine();
        assert_eq!(
            engine
                .eval_with_scope::<Array>(&mut scope, "m.exceptions(-1, true, 32)")
                .unwrap()
                .len(),
            2
        );
        assert!(
            engine
                .eval_with_scope::<Array>(&mut scope, "m.exceptions(-1, true, 32)")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn open_of_unknown_machine_throws() {
        // Exercises the `open` binding's error path without ROM files: the
        // registry lookup fails, so the script call throws.
        let engine = build_engine();
        let err = engine
            .run(r#"let m = open("definitely_not_a_machine", "/no/such/path");"#)
            .unwrap_err();
        assert!(
            matches!(*err, EvalAltResult::ErrorRuntime(..)),
            "expected a runtime error from open(), got {err:?}"
        );
    }

    /// The stub's hand-written debug bus keeps `cpu_mut`'s default `None`, so
    /// the write is refused with the reason rather than silently dropped.
    #[test]
    fn set_reg_throws_where_the_bus_hands_out_no_cpu() {
        let (engine, mut scope, _m) = engine_with_m(true);
        let err = engine
            .run_with_scope(&mut scope, r#"m.set_reg(0, "A", 1);"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not support register writes"), "{err}");
    }

    #[test]
    fn set_reg_throws_for_a_bad_cpu_index() {
        let (engine, mut scope, _m) = engine_with_m(true);
        for script in [r#"m.set_reg(-1, "A", 1);"#, r#"m.set_reg(5, "A", 1);"#] {
            let err = engine
                .run_with_scope(&mut scope, script)
                .unwrap_err()
                .to_string();
            assert!(err.contains("no cpu"), "{script}: {err}");
        }
    }

    #[test]
    fn set_reg_throws_without_debug_support() {
        let (engine, mut scope, _m) = engine_with_m(false);
        let err = engine
            .run_with_scope(&mut scope, r#"m.set_reg(0, "A", 1);"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no debug support"), "{err}");
    }

    // The stub CPU sits at PC 0x1234 on a boundary every cycle, 100 cycles to
    // a frame.
    #[test]
    fn run_until_stops_where_the_pc_already_is_after_one_cycle() {
        let (engine, mut scope, _m) = engine_with_m(true);
        let frames = engine
            .eval_with_scope::<i64>(&mut scope, "m.run_until(0, 0x1234, 3)")
            .unwrap();
        assert_eq!(frames, 0);
    }

    #[test]
    fn run_until_throws_at_the_bound_with_the_frames_spent() {
        let (engine, mut scope, m) = engine_with_m(true);
        let err = engine
            .run_with_scope(&mut scope, "m.run_until(0, 0x9999, 2);")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("did not reach $009999 within 2 frame(s)"),
            "{err}"
        );
        assert!(err.contains("pc $001234"), "{err}");
        assert_eq!(m.borrow().frame_count(), 2, "exactly the bound was run");
    }

    #[test]
    fn run_until_takes_an_array_of_addresses() {
        let (engine, mut scope, _m) = engine_with_m(true);
        let frames = engine
            .eval_with_scope::<i64>(&mut scope, "m.run_until(0, [0x9999, 0x1234], 1)")
            .unwrap();
        assert_eq!(frames, 0);
        // A string element is an address to resolve, so with no ELF loaded
        // a name is refused for that reason; anything else is the wrong type.
        let err = engine
            .run_with_scope(&mut scope, r#"m.run_until(0, [0x9999, "x"], 1);"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no ELF files"), "{err}");
        let err = engine
            .run_with_scope(&mut scope, "m.run_until(0, [0x9999, 1.5], 1);")
            .unwrap_err()
            .to_string();
        assert!(err.contains("must be integers or strings"), "{err}");
    }

    #[test]
    fn run_until_ignores_a_fault_taken_before_it_started() {
        use phosphor_core::core::debug::{DebugException, ExceptionKind};

        use crate::test_support::stub_session_with_exceptions;

        let old_fault = DebugException {
            seq: 1,
            kind: ExceptionKind::Fault,
            vector: 2,
            label: "bus error".to_string(),
            pc: 0x1000,
            frame_pc: 0x1006,
            sr: 0x2700,
            handler: 0x2000,
            access: None,
        };
        let (session, _rec) = stub_session_with_exceptions(true, vec![old_fault]);
        let m: Machine = Rc::new(RefCell::new(session));
        let mut scope = Scope::new();
        scope.push("m", m);
        let engine = build_engine();
        let frames = engine
            .eval_with_scope::<i64>(&mut scope, "m.run_until(0, 0x1234, 1)")
            .unwrap();
        assert_eq!(frames, 0, "the old fault did not stop the run");
        let kept = engine
            .eval_with_scope::<Array>(&mut scope, "m.exceptions(0, false, 8)")
            .unwrap();
        assert_eq!(kept.len(), 1, "and it is still there for exceptions()");
    }

    #[test]
    fn run_until_is_refused_while_locked_and_for_bad_arguments() {
        let (engine, mut scope, m) = engine_with_m(true);
        for (script, expected) in [
            ("m.run_until(-1, 0x1234, 1);", "no cpu"),
            ("m.run_until(4, 0x1234, 1);", "no cpu"),
            ("m.run_until(0, [], 1);", "at least one address"),
        ] {
            let err = engine
                .run_with_scope(&mut scope, script)
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected), "{script}: {err}");
        }
        m.borrow_mut().set_locked(true);
        let err = engine
            .run_with_scope(&mut scope, "m.run_until(0, 0x1234, 1);")
            .unwrap_err()
            .to_string();
        assert!(err.contains("locked"), "{err}");
    }

    #[test]
    fn run_until_takes_an_options_map() {
        let (engine, mut scope, _m) = engine_with_m(true);
        for script in [
            "m.run_until(0, 0x1234, 1, #{})",
            "m.run_until(0, 0x1234, 1, #{ feed_watchdog: false })",
            "m.run_until(0, [0x9999, 0x1234], 1, #{ feed_watchdog: false })",
        ] {
            let frames = engine
                .eval_with_scope::<i64>(&mut scope, script)
                .unwrap_or_else(|e| panic!("{script}: {e}"));
            assert_eq!(frames, 0, "{script}");
        }
    }

    #[test]
    fn run_until_refuses_a_bad_option() {
        let (engine, mut scope, _m) = engine_with_m(true);
        for (script, expected) in [
            (
                "m.run_until(0, 0x1234, 1, #{ feed_watchdg: true });",
                r#"unknown run_until option "feed_watchdg"; the options are: feed_watchdog"#,
            ),
            (
                "m.run_until(0, [0x1234], 1, #{ feed_watchdog: 1 });",
                "feed_watchdog must be a bool",
            ),
        ] {
            let err = engine
                .run_with_scope(&mut scope, script)
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected), "{script}: {err}");
        }
    }

    #[test]
    fn feed_watchdog_is_refused_on_a_board_without_one() {
        // The stub's only device is "Sound".
        let (engine, mut scope, m) = engine_with_m(true);
        let err = engine
            .run_with_scope(
                &mut scope,
                "m.run_until(0, 0x1234, 1, #{ feed_watchdog: true });",
            )
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("reports no Watchdog device, so feed_watchdog has nothing to feed"),
            "{err}"
        );
        assert_eq!(m.borrow().frame_count(), 0, "refused before running");
    }

    #[test]
    fn run_until_throws_without_debug_support() {
        let (engine, mut scope, _m) = engine_with_m(false);
        let err = engine
            .run_with_scope(&mut scope, "m.run_until(0, 0x1234, 1);")
            .unwrap_err()
            .to_string();
        assert!(err.contains("no debug support"), "{err}");
    }

    #[test]
    fn set_reg_is_refused_while_locked() {
        let (engine, mut scope, m) = engine_with_m(true);
        m.borrow_mut().set_locked(true);
        let err = engine
            .run_with_scope(&mut scope, r#"m.set_reg(0, "A", 1);"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("locked"), "{err}");
    }
}
