//! Address arguments written as symbols, on a real 68000 machine with no
//! ROMs: Skyhook's board built blank, and an ELF file assembled by the test
//! whose symbols name work RAM. The planted-call pattern from `run_until.rs`,
//! with every address given by name.
//!
//! Not ROM-gated: the blank build has the same CPU and memory map, and work
//! RAM takes writes.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use phosphor_machines::registry;
use phosphor_script::{DebugSession, Machine, build_engine};
use phosphor_symbols::test_elf::{Sym, write_temp};

const MACHINE: &str = "skyhook";
/// `.bss` in the test ELF starts at $400010, inside System 1 work RAM.
const BSS: u16 = 2;
const RESULT: u32 = 0x40_0010;
const ENTRY: u32 = 0x40_0100;
const TRAP: u32 = 0x40_0200;
const STACK: u32 = 0x40_1000;

/// The ELF a game build would carry, reduced to what the tests name:
/// linker constants for the code and stack cells, and one C variable.
fn elf(test: &str) -> PathBuf {
    write_temp(
        &format!("script-{test}"),
        &[
            Sym::abs("entry", ENTRY),
            Sym::abs("trap", TRAP),
            Sym::abs("stack", STACK),
            Sym::object("result", RESULT, 4, BSS, true),
        ],
    )
}

fn machine() -> Machine {
    let entry = registry::find(MACHINE).expect("skyhook is registered");
    let mut s = DebugSession::from_machine((entry.create_bare)());
    s.mutate().unwrap().run_frames(1).unwrap();
    Rc::new(RefCell::new(s))
}

/// Run `script` against a blank Skyhook with `m` pre-bound, returning the
/// script's value or its error text.
fn run<T: Clone + 'static>(m: Machine, script: &str) -> Result<T, String> {
    let mut scope = rhai::Scope::new();
    scope.push("m", m);
    build_engine()
        .eval_with_scope::<T>(&mut scope, script)
        .map_err(|e| e.to_string())
}

/// A script with an ELF path in `elf`, for the tests that load one.
fn with_elf(path: &std::path::Path, body: &str) -> String {
    format!("let elf = {:?};\n{body}", path.display().to_string())
}

#[test]
fn a_planted_call_runs_with_every_address_named() {
    let path = elf("planted");
    let m = machine();
    let script = with_elf(
        &path,
        r#"
        m.load_elf(elf);
        // MOVEQ #42,D0 ; MOVE.L D0,(result).L ; RTS
        m.write_bytes(0, "entry", [0x70, 0x2A, 0x23, 0xC0, 0x00, 0x40, 0x00, 0x10, 0x4E, 0x75]);
        m.write_bytes(0, "trap", [0x4A, 0xFC]);
        let trap = m.address(0, "trap");
        m.write_bytes(0, "stack", [(trap >> 24) & 0xFF, (trap >> 16) & 0xFF, (trap >> 8) & 0xFF, trap & 0xFF]);
        m.set_reg(0, "sr", 0x2700);
        m.set_reg(0, "a7", "stack");
        m.set_reg(0, "pc", "entry");
        m.run_until(0, "trap", 2);
        if m.pc(0) != trap { throw `stopped at ${m.pc(0)}, not the trap`; }
        m.read(0, "result+3")
        "#,
    );
    assert_eq!(run::<i64>(m, &script), Ok(42));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn the_named_and_numbered_forms_agree() {
    let path = elf("agree");
    let m = machine();
    let script = with_elf(
        &path,
        r#"
        m.load_elf([elf]);
        m.poke(0, "result", 0x5A);
        let checks = [
            m.address(0, "result") == 0x400010,
            m.address(0, "result+$2") == 0x400012,
            m.address(0, "0x400010") == 0x400010,
            m.read(0, "result") == 0x5A,
            m.read(0, "$400010") == m.read(0, 0x400010),
            m.disasm(0, "result") == m.disasm(0, 0x400010),
        ];
        checks
        "#,
    );
    let checks = run::<rhai::Array>(m, &script).unwrap();
    for (i, c) in checks.iter().enumerate() {
        assert!(c.as_bool().unwrap(), "check {i} failed");
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn run_until_takes_names_in_its_array_form() {
    let path = elf("array");
    let m = machine();
    let script = with_elf(
        &path,
        r#"
        m.load_elf(elf);
        m.write_bytes(0, "entry", [0x4E, 0x71, 0x4E, 0x71]);   // NOP ; NOP
        m.set_reg(0, "sr", 0x2700);
        m.set_reg(0, "pc", "entry");
        m.run_until(0, [0x10, "entry+2"], 1, #{ feed_watchdog: true });
        m.pc(0)
        "#,
    );
    assert_eq!(run::<i64>(m, &script), Ok(i64::from(ENTRY + 2)));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn watchpoints_take_names() {
    let path = elf("watch");
    let m = machine();
    let script = with_elf(
        &path,
        r#"
        m.load_elf(elf);
        // MOVEQ #42,D0 ; MOVE.L D0,(result).L ; NOP
        m.write_bytes(0, "entry", [0x70, 0x2A, 0x23, 0xC0, 0x00, 0x40, 0x00, 0x10, 0x4E, 0x71]);
        // The long goes out as two word writes, and the 42 is in the low byte
        // of the second. A watch on that byte sees it, though no access starts
        // there; the hit reports the word write that covered it.
        m.watch_value("result+3", "write", 42);
        m.watch_cpu(0, "result", "write");
        m.set_reg(0, "sr", 0x2700);
        m.set_reg(0, "pc", "entry");
        m.run_until(0, "entry+8", 1);
        m.hits().map(|h| h.addr)
        "#,
    );
    let addrs: Vec<i64> = run::<rhai::Array>(m, &script)
        .unwrap()
        .into_iter()
        .map(|a| a.as_int().unwrap())
        .collect();
    assert!(
        addrs.contains(&i64::from(RESULT + 2)),
        "watch_value by name hit: {addrs:X?}"
    );
    assert!(
        addrs.contains(&i64::from(RESULT)),
        "watch_cpu by name hit: {addrs:X?}"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn symbols_lists_the_table() {
    let path = elf("list");
    let m = machine();
    let script = with_elf(
        &path,
        r#"
        m.load_elf(elf);
        let r = m.symbols().filter(|s| s.name == "result");
        [r.len(), r[0].addr, r[0].size, r[0].kind, r[0].global]
        "#,
    );
    let got = run::<rhai::Array>(m, &script).unwrap();
    assert_eq!(got[0].as_int().unwrap(), 1);
    assert_eq!(got[1].as_int().unwrap(), i64::from(RESULT));
    assert_eq!(got[2].as_int().unwrap(), 4);
    assert_eq!(got[3].clone().into_string().unwrap(), "object");
    assert!(got[4].as_bool().unwrap());
    let _ = std::fs::remove_file(&path);
}

/// Every way a string address can be wrong throws, naming the problem,
/// rather than reading -1 or writing somewhere else.
#[test]
fn a_bad_name_throws_and_says_why() {
    let cases = [
        (r#"m.read(0, "result")"#, "no ELF files"),
        (
            r#"m.load_elf(elf); m.read(0, "resul")"#,
            "did you mean result",
        ),
        (r#"m.load_elf(elf); m.poke(0, "400010", 1)"#, "ambiguous"),
        (r#"m.load_elf(elf); m.watch("nope", "write")"#, "no symbol"),
        (r#"m.load_elf(elf); m.read(9, "result")"#, "no cpu 9"),
        (r#"m.load_elf(elf); m.read(-1, "result")"#, "no cpu -1"),
        (
            r#"m.load_elf(elf); m.run_until(0, [true], 1)"#,
            "integers or strings",
        ),
        (r#"m.load_elf("/nonexistent/game.elf")"#, "game.elf"),
    ];
    let path = elf("errors");
    for (body, want) in cases {
        let err = run::<rhai::Dynamic>(machine(), &with_elf(&path, body)).expect_err(body);
        assert!(err.contains(want), "{body}: {err}");
    }
    let _ = std::fs::remove_file(&path);
}
