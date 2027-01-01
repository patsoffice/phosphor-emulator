//! Source lines, `file:line` breakpoints and `where`, on a real gcc build.
//!
//! `fixtures/lines/lines.elf` is a three-deep call chain (`main` calls
//! `middle`, which calls `leaf` and then `twice` in another file), built
//! with `-O2 -g` by `fixtures/lines/build.sh`. The test turns its loadable
//! segments into a Marble Madness flat image, boots that with
//! `load_image`, and drives the tools against the running program, so the
//! line tables and call frame information are checked against the code
//! gcc actually emitted. Lines are found by the `@` markers in the
//! sources, not by number.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use object::{Object, ObjectSegment};
use phosphor_core::core::watchpoint::WatchpointCondition;
use phosphor_debugger::args::Num;
use phosphor_debugger::engine::{Until, WatchKind};
use phosphor_debugger::{Boot, Engine, Out};

use phosphor_symbols::test_elf as elf;

const IMAGE_LEN: usize = 0x88000;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lines")
        .join(name)
}

/// The line in `file` carrying `@marker`.
fn line_of(file: &str, marker: &str) -> u32 {
    let text = std::fs::read_to_string(fixture(file)).unwrap();
    let at = text
        .lines()
        .position(|l| l.contains(&format!("@{marker}")))
        .unwrap_or_else(|| panic!("no @{marker} in {file}"));
    at as u32 + 1
}

/// The fixture's loadable segments laid into a flat image, written to the
/// temp directory under `test`.
fn image(test: &str) -> PathBuf {
    let data = std::fs::read(fixture("lines.elf")).unwrap();
    let file = object::File::parse(&*data).unwrap();
    let mut img = vec![0u8; IMAGE_LEN];
    for seg in file.segments() {
        let bytes = seg.data().unwrap();
        let at = seg.address() as usize;
        if !bytes.is_empty() && at + bytes.len() <= IMAGE_LEN {
            img[at..at + bytes.len()].copy_from_slice(bytes);
        }
    }
    let path = std::env::temp_dir().join(format!(
        "phosphor-mcp-lines-{}-{test}.bin",
        std::process::id()
    ));
    std::fs::write(&path, img).unwrap();
    path
}

/// A bare Marble Madness running the fixture, its ELF file open.
fn booted(test: &str) -> Engine {
    let mut e = Engine::new(
        Boot::Bare {
            machine: "marblemadness".to_string(),
        },
        vec![fixture("lines.elf")],
        Arc::new(AtomicBool::new(false)),
    )
    .expect("bare marble builds with the fixture ELF");
    e.load_image(image(test).to_str().unwrap()).unwrap();
    e
}

fn text(r: phosphor_debugger::ToolResult) -> String {
    r.expect("tool succeeded")
        .into_iter()
        .filter_map(|o| match o {
            Out::Text(t) => Some(t),
            Out::Png(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Run until one of `specs` is reached, resolving them as the server does.
fn break_at(e: &mut Engine, specs: &[&str]) -> String {
    let nums: Vec<Num> = specs.iter().map(|&s| Num::from(s)).collect();
    let (pcs, notes) = e.pc_args(0, &nums).unwrap();
    let until = Until {
        pcs: pcs.into_iter().map(|a| (0, a)).collect(),
        notes,
        ..Default::default()
    };
    text(e.run_until(&until, 5))
}

#[test]
fn status_reports_the_dwarf_it_read() {
    let mut e = booted("status");
    let s = text(e.status());
    assert!(s.contains("line row(s), call frame info"), "{s}");
}

#[test]
fn a_file_line_breakpoint_stops_on_the_line_and_shows_it() {
    let mut e = booted("break");
    let store = line_of("main.c", "leaf-store");
    let r = break_at(&mut e, &[&format!("main.c:{store}")]);
    assert!(
        r.contains(&format!("breakpoint main.c:{store} at $000114 <leaf+$4>")),
        "{r}"
    );
    assert!(r.contains("stopped: breakpoint"), "{r}");
    assert!(
        r.contains(&format!("at main.c:{store}:     depth_seen = x;")),
        "the stop names the line with its text: {r}"
    );
    let cpu = text(e.cpu_state(0));
    assert!(cpu.contains(&format!("at main.c:{store}:")), "{cpu}");
}

#[test]
fn where_unwinds_through_every_c_frame_to_the_startup_assembly() {
    let mut e = booted("where");
    let store = line_of("main.c", "leaf-store");
    let call = line_of("main.c", "middle-call");
    let main_call = line_of("main.c", "main-call");
    break_at(&mut e, &[&format!("main.c:{store}")]);

    let w = text(e.backtrace(0, 1));
    let frames: Vec<&str> = w.lines().filter(|l| l.starts_with('#')).collect();
    assert_eq!(frames.len(), 4, "{w}");
    assert!(
        frames[0].starts_with("#0  $000114 in leaf  main.c:")
            && frames[0].contains(&store.to_string()),
        "{w}"
    );
    assert!(
        frames[1].contains("in middle  main.c:") && frames[1].contains(&format!(":{call}:")),
        "{w}"
    );
    assert!(
        frames[2].contains(&format!("in main  main.c:{main_call}:")),
        "{w}"
    );
    assert!(frames[3].contains("in _start  crt0.S:"), "{w}");
    assert!(
        w.contains("the backtrace ends at #3: no call frame information covers it"),
        "{w}"
    );
    // The source around the top frame, the line marked.
    assert!(
        w.contains(&format!(">{store:>5} |     depth_seen = x;")),
        "{w}"
    );
    assert!(w.contains(&format!(" {:>5} |", store + 1)), "{w}");
}

#[test]
fn where_at_a_function_entry_uses_the_initial_frame_rule() {
    let mut e = booted("entry");
    let main_call = line_of("main.c", "main-call");
    break_at(&mut e, &["middle"]);
    let w = text(e.backtrace(0, 0));
    let frames: Vec<&str> = w.lines().filter(|l| l.starts_with('#')).collect();
    assert!(frames[0].starts_with("#0  $00011E in middle"), "{w}");
    assert!(
        frames[1].contains(&format!("in main  main.c:{main_call}:")),
        "{w}"
    );
    assert!(frames[2].contains("in _start"), "{w}");
}

#[test]
fn an_unrolled_line_breaks_at_each_place_it_starts() {
    let mut e = booted("unrolled");
    let line = line_of("main.c", "main-call");
    let r = break_at(&mut e, &[&format!("main.c:{line}")]);
    assert!(
        r.contains(&format!(
            "breakpoint main.c:{line} at $000140 <main+$8>, $00015A <main+$22>"
        )),
        "{r}"
    );
}

#[test]
fn a_line_without_code_moves_to_the_next_line_and_says_so() {
    let mut e = booted("nocode");
    let blank = line_of("main.c", "no-code");
    let next = line_of("main.c", "middle-return");
    let r = break_at(&mut e, &[&format!("main.c:{blank}")]);
    assert!(
        r.contains(&format!(
            "(line {blank} has no code; the next line with code is {next})"
        )),
        "{r}"
    );
    assert!(r.contains("stopped: breakpoint"), "{r}");

    // gcc gives twice's body line a zero-length row at the function's
    // entry, then puts the code on the closing brace: the breakpoint
    // lands on the entry, and the address reads as the brace's line, as
    // objdump -l reads it.
    let body = line_of("util.c", "twice-body");
    let r = break_at(&mut e, &[&format!("util.c:{body}")]);
    assert!(
        r.contains(&format!("breakpoint util.c:{body} at $000178 <twice>")),
        "{r}"
    );
    assert!(r.contains(&format!("at util.c:{}: }}", body + 1)), "{r}");
    let w = text(e.backtrace(0, 0));
    assert!(w.contains("#0  $000178 in twice  util.c:"), "{w}");
    assert!(w.contains(&format!("in middle  main.c:{next}:")), "{w}");
}

#[test]
fn trace_and_disassemble_head_each_source_line() {
    let mut e = booted("listing");
    let store = line_of("main.c", "leaf-store");
    let d = text(e.disassemble(0, Some(0x110), 4));
    assert!(d.contains("leaf:"), "{d}");
    assert!(
        d.contains(&format!("    main.c:{store}:     depth_seen = x;")),
        "{d}"
    );

    break_at(&mut e, &["leaf"]);
    let t = text(e.trace(0, 4, 0));
    let headers: Vec<&str> = t.lines().filter(|l| l.starts_with("    main.c:")).collect();
    assert!(headers.len() >= 3, "a header per line change: {t}");
    assert!(
        headers[1].starts_with(&format!("    main.c:{store}:")),
        "{t}"
    );
}

#[test]
fn watch_hits_and_addresses_name_the_line_that_ran() {
    let mut e = booted("hits");
    let store = line_of("main.c", "leaf-store");
    let addr = e.addr_arg(0, &Num::from("depth_seen"), "addr").unwrap();
    e.watch(
        0,
        false,
        addr,
        2,
        WatchKind::Write,
        WatchpointCondition::Always,
    )
    .unwrap();
    let r = text(e.run_frames(1, false));
    assert!(
        r.contains(&format!("pc $000114 <leaf+$4> main.c:{store}")),
        "{r}"
    );
    // A file:line is an address too, for disassemble and the rest.
    assert_eq!(
        e.addr_arg(0, &Num::from(format!("main.c:{store}").as_str()), "addr"),
        Ok(0x114)
    );
}

#[test]
fn bad_file_lines_are_explained() {
    let e = booted("errors");
    let err = e.pc_args(0, &[Num::from("nosuch.c:3")]).unwrap_err();
    assert!(
        err.contains("no source file \"nosuch.c\"") && err.contains("main.c"),
        "{err}"
    );
    let err = e.pc_args(0, &[Num::from("main.c:400")]).unwrap_err();
    assert!(err.contains("no code at or after line 400"), "{err}");

    // An ELF built without -g: the symbols work and lines say why not.
    let plain = Engine::new(
        Boot::Bare {
            machine: "skyhook".to_string(),
        },
        vec![elf::write_temp(
            "lines-plain",
            &[elf::Sym::func("spin", 0x100, 10, 1)],
        )],
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let err = plain.pc_args(0, &[Num::from("main.c:3")]).unwrap_err();
    assert!(err.contains("no line tables are loaded"), "{err}");
}
