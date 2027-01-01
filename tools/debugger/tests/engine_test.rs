//! The tool layer driven in-process on a ROM-less machine.
//!
//! Skyhook built bare has blank ROMs, so its 68000 runs zeros and never kicks
//! the System 1 watchdog: it fires every eight frames, which is exactly what
//! the watchdog report needs to be tested against. Its 6502 has no program and
//! is held in reset.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use phosphor_core::core::debug::ExceptionKind;
use phosphor_core::core::watchpoint::WatchpointCondition;
use phosphor_debugger::args::Num;
use phosphor_debugger::engine::{MAX_HITS, MAX_READ, MAX_TRACE, Stop, Until, WatchKind};
use phosphor_debugger::{Boot, Engine, Out};

use phosphor_symbols::test_elf as elf;

use elf::Sym;

/// Work RAM on the System 1 main CPU.
const RAM: u32 = 0x40_0000;

fn bare() -> Engine {
    Engine::new(
        Boot::Bare {
            machine: "skyhook".to_string(),
        },
        Vec::new(),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("bare skyhook builds")
}

fn text(r: phosphor_debugger::ToolResult) -> String {
    let outs = r.expect("tool succeeded");
    outs.into_iter()
        .filter_map(|o| match o {
            Out::Text(t) => Some(t),
            Out::Png(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn status_reports_machine_cpus_inputs_and_watchdog() {
    let mut e = bare();
    let s = text(e.status());
    assert!(s.contains("machine: skyhook"), "{s}");
    assert!(s.contains("frame: 0"), "{s}");
    assert!(s.contains("0 "), "cpu 0 listed: {s}");
    assert!(s.contains("p1_trackball_x"), "inputs listed: {s}");
    assert!(s.contains("watchdog: supported"), "{s}");
}

#[test]
fn run_frames_advances_the_frame() {
    let mut e = bare();
    let s = text(e.run_frames(5, false));
    assert!(s.contains("frame 0 -> 5"), "{s}");
    assert_eq!(e.frame(), 5);
}

#[test]
fn write_then_read_round_trips_in_work_ram() {
    let mut e = bare();
    let w = text(e.write_memory(0, RAM, &[0xDE, 0xAD, 0xBE, 0xEF]));
    assert!(w.contains("read back: DE AD BE EF"), "{w}");
    assert!(!w.contains("did not take"), "{w}");
    let r = text(e.read_memory(0, RAM, 4));
    assert!(r.starts_with("$400000  DE AD BE EF"), "{r}");
}

/// The loop at `$100` in [`load_program`]: `MOVE.W D0,$400000`, then
/// (with a kick) `MOVE.W D0,$880000`, then `ADDQ.W #1,D0` and a `BRA.S`
/// back to the top.
const KICK_AT: u32 = 0x106;

/// Poke a tiny 68000 program into the blank ROM at `$100`, with reset
/// vectors pointing at it.
///
/// The CPU is already running the blank ROM's zeros, which decode as 4-byte
/// `ORI.B #0,D0`, so it slides into the loop within the first frame without
/// any reset. The vectors matter after a watchdog reset.
fn poke_program(e: &mut Engine, kick: bool) {
    // SSP = $00402000, PC = $00000100.
    e.write_memory(0, 0, &[0x00, 0x40, 0x20, 0x00, 0x00, 0x00, 0x01, 0x00])
        .unwrap();
    let mut code = vec![0x33, 0xC0, 0x00, 0x40, 0x00, 0x00]; // MOVE.W D0,$400000
    if kick {
        code.extend([0x33, 0xC0, 0x00, 0x88, 0x00, 0x00]); // MOVE.W D0,$880000
    }
    code.extend([0x52, 0x40]); // ADDQ.W #1,D0
    let bra_at = 0x100 + code.len() as i32;
    code.extend([0x60, (0x100 - (bra_at + 2)) as i8 as u8]); // BRA.S $100
    e.write_memory(0, 0x100, &code).unwrap();
}

/// The non-kicking program, run until the watchdog's first reset has
/// rebooted the CPU into it from the vectors, so it starts from a clean
/// reset. Returns that frame.
fn load_program(e: &mut Engine) -> u64 {
    poke_program(e, false);
    let report = e.run(100, true).unwrap();
    assert_eq!(report.stop, Stop::Watchdog, "{}", report.text);
    e.frame()
}

/// A kicking program keeps the watchdog quiet; patch the kick out and it
/// fires eight frames after the last one, and the report names that frame.
#[test]
fn the_report_names_the_last_kick() {
    let mut e = bare();
    poke_program(&mut e, true);
    let quiet = e.run(30, true).unwrap();
    assert_eq!(quiet.stop, Stop::Completed, "{}", quiet.text);
    let last_kick = e.frame();

    // Six bytes of NOP over the kick.
    e.write_memory(0, KICK_AT, &[0x4E, 0x71, 0x4E, 0x71, 0x4E, 0x71])
        .unwrap();
    let fired = e.run(100, true).unwrap();
    assert_eq!(fired.stop, Stop::Watchdog, "{}", fired.text);
    let s = fired.text;
    // The patch lands between frames, so the last kick was in the frame
    // before it. The VBLANK ending that frame is the first of the eight, so
    // the fire comes seven frames later.
    assert!(s.contains(&format!("last kick: frame {last_kick}")), "{s}");
    assert!(
        s.contains(&format!("watchdog fired in frame {}", last_kick + 7)),
        "{s}"
    );
    assert!(
        s.contains("never started (held in reset?): 1 (M6502"),
        "{s}"
    );
    assert!(s.contains("cpu0 $000"), "PCs in the program: {s}");
}

#[test]
fn read_memory_is_capped_and_says_so() {
    let mut e = bare();
    let r = text(e.read_memory(0, RAM, MAX_READ + 100));
    assert_eq!(
        r.lines().filter(|l| l.starts_with('$')).count(),
        MAX_READ / 16,
        "one row per 16 bytes up to the cap"
    );
    assert!(r.contains("truncated"), "{r}");
    assert!(r.contains("100 dropped"), "{r}");
    assert!(r.contains("$401000"), "says where to continue: {r}");
}

#[test]
fn unknown_cpu_is_an_error_naming_the_cpus() {
    let mut e = bare();
    let err = e.read_memory(9, 0, 1).unwrap_err();
    assert!(err.contains("cpu 9"), "{err}");
    assert!(err.contains("0 ("), "lists the real ones: {err}");
}

/// `trace` steps the machine forward like a debugger, and a second trace
/// picks up where the first stopped.
#[test]
fn trace_advances_the_machine_and_continues() {
    let mut e = bare();
    e.run_frames(3, false).unwrap();
    let t = text(e.trace(0, 50, 10));
    let lines: Vec<&str> = t.lines().filter(|l| l.starts_with("frame")).collect();
    assert_eq!(lines.len(), 50, "{t}");
    assert!(
        lines[0].starts_with("frame      4 +"),
        "lines name the frame being run: {t}"
    );
    assert!(
        e.session().frame_tick() > 0,
        "left part way through frame 4"
    );
    assert!(t.contains("cycles into frame 4"), "{t}");

    let last = lines[49].to_string();
    let next = text(e.trace(0, 1, 0));
    let first = next
        .lines()
        .find(|l| l.starts_with("frame"))
        .unwrap_or_else(|| panic!("{next}"));
    assert_ne!(first, last, "the second trace starts after the first");
}

/// A trace finished off by run_frames lands on the same bytes as a straight
/// run to that frame: tracing nudged nothing.
#[test]
fn a_traced_run_ends_where_a_straight_run_does() {
    let mut a = bare();
    a.run_frames(3, false).unwrap();
    a.trace(0, 100, 0).unwrap();
    a.run_frames(2, false).unwrap();
    let mut b = bare();
    b.run_frames(5, false).unwrap();
    assert_eq!(a.frame(), 5);
    assert!(
        a.session().save_state() == b.session().save_state(),
        "a trace finished by run_frames ends where a straight run does"
    );
}

#[test]
fn trace_count_is_capped() {
    let mut e = bare();
    let t = text(e.trace(0, MAX_TRACE + 1, 0));
    let lines = t.lines().filter(|l| l.starts_with("frame")).count();
    assert_eq!(lines, MAX_TRACE);
    assert!(t.contains("truncated"), "{t}");
}

/// A CPU that never leaves reset ends the trace at its budget with a
/// sentence about why, instead of spinning forever.
#[test]
fn tracing_a_cpu_held_in_reset_gives_up_with_a_reason() {
    let mut e = bare();
    let s = text(e.status());
    if !s.contains("held in reset") {
        eprintln!("skipping: no CPU on bare skyhook is held in reset\n{s}");
        return;
    }
    let t = text(e.trace(1, 5, 0));
    assert!(t.contains("halted or held in reset"), "{t}");
}

/// The bare board never kicks, so the first fire is eight frames in, and
/// the report names the fire, the boot it counts from, and the PCs.
#[test]
fn stop_on_watchdog_stops_at_the_fire_with_a_report() {
    let mut e = bare();
    let report = e.run(100, true).unwrap();
    assert_eq!(report.stop, Stop::Watchdog, "{}", report.text);
    assert_eq!(report.frames_run, 8, "{}", report.text);
    let s = report.text;
    assert!(s.contains("watchdog fired in frame 8"), "{s}");
    assert!(s.contains("no kick seen since the build at frame 0"), "{s}");
    assert!(s.contains("frame      8  cpu0 $"), "{s}");
    assert!(s.contains("(after the reset)"), "{s}");
}

#[test]
fn without_stop_a_fire_is_still_reported() {
    let mut e = bare();
    let s = text(e.run_frames(20, false));
    assert!(s.contains("frame 0 -> 20"), "{s}");
    assert!(s.contains("watchdog fired 2 times"), "{s}");
    assert!(s.contains("watchdog fired in frame 16"), "{s}");
    assert!(
        s.contains("no kick seen since the reset by the watchdog at frame 8"),
        "{s}"
    );
}

/// Inputs are logged against the frame they arrive on, so a rebuild plus a
/// replay lands on byte-identical machine state.
#[test]
fn run_to_frame_reproduces_a_straight_run_with_inputs() {
    let mut e = bare();
    e.run_frames(3, false).unwrap();
    text(e.input("p1_start", true, Some(2)));
    e.run_frames(4, false).unwrap();
    text(e.trackball("p1_trackball_x", 3.0, 4));
    e.run_frames(10, false).unwrap();
    assert_eq!(e.frame(), 17);
    let straight = e.session().save_state().unwrap();

    text(e.run_to_frame(17));
    assert_eq!(e.frame(), 17);
    let replayed = e.session().save_state().unwrap();
    assert!(
        straight == replayed,
        "replay diverged from the straight run"
    );

    // And going back to the middle, then forward again, agrees too.
    text(e.run_to_frame(5));
    e.run_frames(12, false).unwrap();
    assert!(e.session().save_state().unwrap() == straight);
}

#[test]
fn a_new_input_drops_the_old_future() {
    let mut e = bare();
    text(e.input("coin", true, Some(10)));
    text(e.run_to_frame(3));
    let s = text(e.input("p1_start", true, None));
    assert!(s.contains("dropped 1 logged event"), "{s}");
}

/// A poke is replayed like an input. The smoke test that found this wrote
/// RAM, ran on, went back with `run_to_frame`, and got zeros where its bytes
/// had been: registers matched only because the blank-ROM CPU never reads
/// RAM.
#[test]
fn run_to_frame_replays_pokes_at_their_frame() {
    let mut e = bare();
    e.run_frames(3, false).unwrap();
    let w = text(e.write_memory(0, RAM, &[0x01, 0x02, 0xFF]));
    assert!(w.contains("logged for replay"), "{w}");
    e.run_frames(10, false).unwrap();
    let straight = e.session().save_state().unwrap();

    text(e.run_to_frame(13));
    let r = text(e.read_memory(0, RAM, 3));
    assert!(r.starts_with("$400000  01 02 FF"), "{r}");
    assert!(e.session().save_state().unwrap() == straight);

    // Before the frame it was logged at, the poke has not happened yet.
    text(e.run_to_frame(2));
    let r = text(e.read_memory(0, RAM, 3));
    assert!(r.starts_with("$400000  00 00 00"), "{r}");
}

#[test]
fn an_unknown_control_is_an_error_and_is_not_logged() {
    let mut e = bare();
    let err = e.input("nonexistent", true, None).unwrap_err();
    assert!(err.contains("p1_start"), "lists the real ones: {err}");
    let s = text(e.status());
    assert!(s.contains("replay log: 0 event(s)"), "{s}");
}

/// The program's word write lands on the even address; a watch with len 2
/// over the pair sees it, and one on the odd byte alone would not.
#[test]
fn watch_covers_a_range_and_reports_hits() {
    let mut e = bare();
    load_program(&mut e);
    // A reset leaves D0 alone, so match the low byte rather than a value.
    let s = text(e.watch(
        0,
        false,
        RAM,
        2,
        WatchKind::Write,
        WatchpointCondition::Bits {
            mask: 0xFF,
            expected: 0x05,
        },
    ));
    assert!(
        s.contains("#1 cpu0 write $400000-$400001 when value & $FF == $5"),
        "{s}"
    );
    let r = text(e.run_frames(1, false));
    let hit = r
        .lines()
        .find(|l| l.contains("cpu0 W $400000 = $"))
        .unwrap_or_else(|| panic!("no hit: {r}"));
    assert!(hit.contains("05  pc $000"), "{hit}");

    let s = text(e.unwatch(Some(1)));
    assert!(s.contains("none"), "{s}");
    let r = text(e.run_frames(1, false));
    assert!(!r.contains("watchpoint hits"), "{r}");
}

/// `all_cpus` arms every CPU's address space rather than one, says so in the
/// list, and survives the re-arm a rebuild performs. On this single-CPU-code
/// board it covers the same ground as `cpu0`, so what it pins here is that the
/// flag reaches the watch, is reported, and takes the all-CPU arming path both
/// times: what that path then catches on a real multi-CPU board is pinned by
/// `phosphor-script`'s galaga test, whose primitive this now calls.
#[test]
fn an_all_cpu_watch_says_so_and_still_fires() {
    let mut e = bare();
    load_program(&mut e);
    let s = text(e.watch(
        0,
        true,
        RAM,
        2,
        WatchKind::Write,
        WatchpointCondition::Always,
    ));
    assert!(s.contains("#1 all cpus write $400000-$400001"), "{s}");
    assert!(
        text(e.run_frames(1, false)).contains("cpu0 W $400000"),
        "an all-CPU watch caught nothing"
    );

    // The rebuild re-arms from the stored watch, all-CPU branch included.
    e.run_to_frame(0).unwrap();
    load_program(&mut e);
    let r = text(e.run_frames(1, false));
    assert!(r.contains("cpu0 W $400000"), "{r}");
    assert!(text(e.status()).contains("all cpus write"), "listed as all");
}

/// Watches survive a rebuild, so a hunt can go back and still see them.
#[test]
fn watches_are_rearmed_after_run_to_frame() {
    let mut e = bare();
    e.watch(
        0,
        false,
        RAM,
        2,
        WatchKind::Write,
        WatchpointCondition::Always,
    )
    .unwrap();
    e.run_to_frame(0).unwrap();
    load_program(&mut e);
    let r = text(e.run_frames(1, false));
    assert!(r.contains("cpu0 W $400000"), "{r}");
}

/// The program writes RAM thousands of times a frame, far past the cap.
#[test]
fn watchpoint_hits_are_capped_and_say_so() {
    let mut e = bare();
    load_program(&mut e);
    e.watch(
        0,
        false,
        RAM,
        2,
        WatchKind::Write,
        WatchpointCondition::Always,
    )
    .unwrap();
    let r = text(e.run_frames(12, false));
    let shown = r.lines().filter(|l| l.contains("cpu0 W $")).count();
    assert_eq!(shown, MAX_HITS, "{r}");
    assert!(r.contains("truncated"), "{r}");
}

#[test]
fn disassemble_marks_the_pc() {
    let mut e = bare();
    let d = text(e.disassemble(0, None, 4));
    assert_eq!(d.lines().count(), 4, "{d}");
    assert!(d.lines().next().unwrap().starts_with('>'), "{d}");
}

#[test]
fn cpu_state_lists_registers() {
    let mut e = bare();
    let s = text(e.cpu_state(0));
    assert!(s.contains("pc $"), "{s}");
    assert!(s.lines().count() > 4, "{s}");
}

#[test]
fn screenshot_is_a_png() {
    let mut e = bare();
    let outs = e.screenshot().unwrap();
    let png = outs
        .iter()
        .find_map(|o| match o {
            Out::Png(b) => Some(b),
            Out::Text(_) => None,
        })
        .expect("an image");
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
}

// ----- symbols ---------------------------------------------------------------

/// Symbols for the program [`poke_program`] writes: the ten-byte loop at
/// `$100` as a C function, an assembly label sharing its address, and the
/// word it stores to as a variable.
fn program_symbols() -> Vec<Sym> {
    vec![
        Sym::label("_start", 0x100, 1, true),
        Sym::func("spin", 0x100, 10, 1),
        Sym::object("counter", RAM, 2, 2, true),
    ]
}

fn with_symbols(test: &str) -> Engine {
    Engine::new(
        Boot::Bare {
            machine: "skyhook".to_string(),
        },
        vec![elf::write_temp(test, &program_symbols())],
        Arc::new(AtomicBool::new(false)),
    )
    .expect("bare skyhook builds with the test ELF")
}

fn addr(e: &Engine, s: &str) -> Result<u32, String> {
    e.addr_arg(0, &Num::from(s), "addr")
}

#[test]
fn status_lists_the_elf_and_the_cpus_it_labels() {
    let mut e = with_symbols("status");
    let s = text(e.status());
    assert!(
        s.contains(
            "M68k big-endian, 3 symbol(s), no DWARF (build with -g for source lines and \
             where), labels cpu 0 (M68010)"
        ),
        "the 6502 is not labeled from a 68000 file: {s}"
    );
}

#[test]
fn disassembly_names_symbols_and_the_addresses_operands_use() {
    let mut e = with_symbols("disasm");
    poke_program(&mut e, false);
    let at = addr(&e, "spin").unwrap();
    assert_eq!(at, 0x100);
    let d = text(e.disassemble(0, Some(at), 3));
    let lines: Vec<&str> = d.lines().collect();
    // spin wins the header over _start: sized beats an assembly label.
    assert_eq!(lines[0], "spin:", "{d}");
    assert!(lines[1].ends_with("$00400000.L  ; counter"), "{d}");
    assert!(lines[3].ends_with("; spin"), "the BRA back to the top: {d}");

    let d = text(e.disassemble(0, Some(addr(&e, "spin+6").unwrap()), 1));
    assert!(d.starts_with("spin+$6:\n"), "starting mid-symbol: {d}");
}

#[test]
fn run_output_names_pcs_and_watched_variables() {
    let mut e = with_symbols("run");
    load_program(&mut e);

    let s = text(e.cpu_state(0));
    assert!(s.contains("<spin"), "{s}");
    let t = text(e.trace(0, 3, 0));
    assert!(t.contains("<spin"), "{t}");

    let at = addr(&e, "counter").unwrap();
    let s = text(e.watch(
        0,
        false,
        at,
        2,
        WatchKind::Write,
        WatchpointCondition::Always,
    ));
    assert!(s.contains("$400000-$400001 <counter>"), "{s}");
    // The trace above left the CPU part way through an instruction, and a
    // hit names its PC from the instruction's start, so the write that
    // instruction makes has none; every later one does.
    let r = text(e.run_frames(1, false));
    let hit = r
        .lines()
        .find(|l| l.contains("W $400000 <counter> = $") && l.contains(" pc "))
        .unwrap_or_else(|| panic!("no named hit with a PC: {r}"));
    assert!(hit.contains("<spin"), "the writing PC is named: {hit}");

    e.unwatch(None).unwrap();
    let fired = e.run(100, true).unwrap();
    assert_eq!(fired.stop, Stop::Watchdog, "{}", fired.text);
    assert!(
        fired.text.contains("cpu0 $00010") && fired.text.contains("<spin"),
        "the watchdog report names the PCs: {}",
        fired.text
    );
}

#[test]
fn read_var_uses_the_symbol_size_and_byte_order() {
    let mut e = with_symbols("read_var");
    e.write_memory(0, RAM, &[0x12, 0x34]).unwrap();
    let v = text(e.read_var(0, "counter"));
    assert!(
        v.contains("counter at $400000: variable, 2 byte(s), global"),
        "{v}"
    );
    assert!(
        v.contains("= $1234 (unsigned 4660, signed 4660; big-endian)"),
        "{v}"
    );

    let err = e.read_var(0, "_start").unwrap_err();
    assert!(
        err.contains("no size") && err.contains("read_memory"),
        "{err}"
    );
}

#[test]
fn symbols_lists_matches_and_needs_an_elf() {
    let e = with_symbols("listing");
    let s = text(e.symbols("SPIN"));
    assert!(s.starts_with("1 symbol(s) matching \"SPIN\""), "{s}");
    assert!(s.contains("$000100") && s.contains("func"), "{s}");

    let err = bare().symbols("").unwrap_err();
    assert!(err.contains("no ELF files"), "{err}");
}

#[test]
fn address_arguments_take_symbols_and_say_what_went_wrong() {
    let e = with_symbols("args");
    assert_eq!(addr(&e, "counter+1"), Ok(RAM + 1));
    assert_eq!(addr(&e, "0x880000"), Ok(0x88_0000));
    let err = addr(&e, "nope").unwrap_err();
    assert!(err.contains("no symbol \"nope\""), "{err}");
    assert!(addr(&e, "880000").unwrap_err().contains("ambiguous"));

    let e = bare();
    let err = addr(&e, "main").unwrap_err();
    assert!(err.contains("no ELF files"), "{err}");
    let err = addr(&e, "FF").unwrap_err();
    assert!(
        err.contains("\"0xFF\""),
        "a hex-looking name gets a hint: {err}"
    );
}

#[test]
fn reload_reads_the_elf_files_again() {
    let path = elf::write_temp("reload", &[Sym::func("spin", 0x100, 10, 1)]);
    let mut e = Engine::new(
        Boot::Bare {
            machine: "skyhook".to_string(),
        },
        vec![path.clone()],
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(addr(&e, "spin"), Ok(0x100));

    std::fs::write(&path, elf::build(&[Sym::func("spin", 0x200, 10, 1)])).unwrap();
    e.reload().unwrap();
    assert_eq!(addr(&e, "spin"), Ok(0x200), "the rebuilt game's address");

    // A file caught mid-write fails the reload and keeps the old names.
    std::fs::write(&path, b"not an ELF file").unwrap();
    assert!(e.reload().is_err());
    assert_eq!(addr(&e, "spin"), Ok(0x200));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn open_refuses_a_file_that_is_not_elf() {
    let path = std::env::temp_dir().join(format!("phosphor-mcp-{}-bin.elf", std::process::id()));
    std::fs::write(&path, [0u8; 64]).unwrap();
    let err = Engine::new(
        Boot::Bare {
            machine: "skyhook".to_string(),
        },
        vec![path.clone()],
        Arc::new(AtomicBool::new(false)),
    )
    .err()
    .expect("refused");
    assert!(err.contains("not an ELF file"), "{err}");
    let _ = std::fs::remove_file(&path);
}

// ----- run_until -------------------------------------------------------------

/// The `ADDQ.W #1,D0` after the store in [`poke_program`]'s loop.
const ADDQ_AT: u32 = 0x106;

fn break_at(addr: u32) -> Until {
    Until {
        pcs: vec![(0, addr)],
        on_watch: false,
        on_watchdog: false,
        on_exceptions: Vec::new(),
        ..Default::default()
    }
}

fn pc0(e: &mut Engine) -> u32 {
    e.session().pc(0).unwrap()
}

#[test]
fn a_breakpoint_stops_mid_frame_at_the_instruction() {
    let mut e = bare();
    let f = load_program(&mut e);
    let r = text(e.run_until(&break_at(ADDQ_AT), 5));
    assert!(r.contains("stopped: breakpoint"), "{r}");
    assert!(
        r.contains(&format!(
            "cycles into frame {}: cpu0 pc $000106  ADDQ.W",
            f + 1
        )),
        "{r}"
    );
    assert_eq!(pc0(&mut e), ADDQ_AT);
    assert_eq!(e.frame(), f, "no whole frame ran");
    assert!(e.session().frame_tick() > 0);

    let s = text(e.status());
    assert!(s.contains("mid-frame:"), "{s}");
}

/// Calling again continues from the stop rather than finding it again.
#[test]
fn run_until_again_continues_past_the_stop() {
    let mut e = bare();
    load_program(&mut e);
    e.run_until(&break_at(ADDQ_AT), 5).unwrap();
    let first = e.pos();
    e.run_until(&break_at(ADDQ_AT), 5).unwrap();
    let second = e.pos();
    assert!(second > first, "{first:?} then {second:?}");
    assert_eq!(pc0(&mut e), ADDQ_AT);
}

/// The point of the design: stepping never moves the timeline off a
/// straight run. Ten frames searched for a breakpoint that is never reached,
/// across a watchdog fire, end on the same bytes as ten plain frames; and a
/// stop followed by run_frames ends where run_frames alone would have.
#[test]
fn searching_and_stopping_leave_the_timeline_identical() {
    let mut a = bare();
    load_program(&mut a);
    let mut b = bare();
    load_program(&mut b);
    assert!(a.session().save_state() == b.session().save_state());

    let r = text(a.run_until(&break_at(0x200), 10));
    assert!(r.contains("stopped: completed"), "{r}");
    assert!(r.contains("watchdog fired"), "the window spans a fire: {r}");
    b.run_frames(10, false).unwrap();
    assert_eq!(a.frame(), b.frame());
    assert!(
        a.session().save_state() == b.session().save_state(),
        "a search with no hit is a straight run"
    );

    a.run_until(&break_at(ADDQ_AT), 5).unwrap();
    let r = text(a.run_frames(3, false));
    assert!(r.contains("was finished from cycle"), "{r}");
    b.run_frames(3, false).unwrap();
    assert_eq!(a.frame(), b.frame());
    assert!(
        a.session().save_state() == b.session().save_state(),
        "continuing from a stop with run_frames matches a straight run"
    );
}

/// A watch stops after the instruction that made the access.
#[test]
fn a_watch_hit_stops_after_the_accessing_instruction() {
    let mut e = bare();
    load_program(&mut e);
    e.watch(
        0,
        false,
        RAM,
        2,
        WatchKind::Write,
        WatchpointCondition::Always,
    )
    .unwrap();
    let until = Until {
        pcs: Vec::new(),
        on_watch: true,
        on_watchdog: false,
        on_exceptions: Vec::new(),
        ..Default::default()
    };
    let r = text(e.run_until(&until, 5));
    assert!(r.contains("stopped: watch hit"), "{r}");
    assert!(
        r.contains("after the access:") && r.contains("W $400000"),
        "{r}"
    );
    assert_eq!(pc0(&mut e), ADDQ_AT, "the store at $100 has completed");
}

#[test]
fn trace_from_a_stop_starts_at_the_stop() {
    let mut e = bare();
    load_program(&mut e);
    e.run_until(&break_at(ADDQ_AT), 5).unwrap();
    let t = text(e.trace(0, 2, 0));
    let first = t
        .lines()
        .find(|l| l.starts_with("frame "))
        .unwrap_or_else(|| panic!("{t}"));
    assert!(first.contains("$000106  ADDQ.W"), "{t}");
}

/// A poke made at a stop lands on that cycle, and run_to_frame replays it on
/// the same cycle: the rebuilt machine ends on the same bytes. The poke
/// rewrites the loop's ADDQ to ADDQ #2, so where it lands shows in D0.
#[test]
fn a_poke_at_a_stop_replays_on_its_cycle() {
    let mut e = bare();
    let f = load_program(&mut e);
    e.run_until(&break_at(ADDQ_AT), 5).unwrap();
    let w = text(e.write_memory(0, ADDQ_AT, &[0x54, 0x40])); // ADDQ.W #2,D0
    assert!(w.contains("read back: 54 40"), "{w}");
    e.run_frames(3, false).unwrap();
    let straight = e.session().save_state();

    e.run_to_frame(f + 3).unwrap();
    assert!(
        e.session().save_state() == straight,
        "the replayed poke landed on another cycle"
    );
}

#[test]
fn run_until_stops_on_the_watchdog_when_asked() {
    let mut e = bare();
    load_program(&mut e);
    let until = Until {
        pcs: vec![(0, 0x200)],
        on_watch: false,
        on_watchdog: true,
        on_exceptions: Vec::new(),
        ..Default::default()
    };
    let r = text(e.run_until(&until, 30));
    assert!(r.contains("stopped: watchdog fired"), "{r}");
    assert!(r.contains("last kick") || r.contains("no kick seen"), "{r}");
}

#[test]
fn run_until_needs_something_to_stop_on() {
    let mut e = bare();
    let none = Until::default();
    assert!(
        e.run_until(&none, 5)
            .unwrap_err()
            .contains("nothing to stop on")
    );
    let watch_only = Until {
        pcs: Vec::new(),
        on_watch: true,
        on_watchdog: false,
        on_exceptions: Vec::new(),
        ..Default::default()
    };
    let err = e.run_until(&watch_only, 5).unwrap_err();
    assert!(err.contains("no watch is armed"), "{err}");
    assert!(
        e.run_until(
            &Until {
                pcs: vec![(9, 0)],
                ..Until::default()
            },
            5
        )
        .is_err()
    );
}

// ----- exceptions ------------------------------------------------------------

/// Where every exception vector points: `BRA.S *`.
const HANDLER: u32 = 0x200;

/// Boot `code` at $100 from a reset, with the supervisor stack at `ssp` and
/// vectors 2 to 47 all pointing at [`HANDLER`]. The program is planted, then
/// the watchdog's first reset boots into it. Returns the frame of that reset.
fn boot(e: &mut Engine, code: &[u8], ssp: u32) -> u64 {
    let mut vectors = Vec::new();
    vectors.extend(ssp.to_be_bytes());
    vectors.extend(0x100u32.to_be_bytes());
    for _ in 2..48 {
        vectors.extend(HANDLER.to_be_bytes());
    }
    e.write_memory(0, 0, &vectors).unwrap();
    e.write_memory(0, HANDLER, &[0x60, 0xFE]).unwrap();
    e.write_memory(0, 0x100, code).unwrap();
    let report = e.run(100, true).unwrap();
    assert_eq!(report.stop, Stop::Watchdog, "{}", report.text);
    e.frame()
}

fn stop_on(kinds: &[ExceptionKind]) -> Until {
    Until {
        on_exceptions: kinds.to_vec(),
        ..Until::default()
    }
}

const SSP: u32 = 0x40_2000;

#[test]
fn run_until_stops_on_a_fault_at_its_handler() {
    let mut e = bare();
    boot(&mut e, &[0x4E, 0x71, 0x4A, 0xFC], SSP); // NOP; ILLEGAL
    let r = text(e.run_until(&stop_on(&[ExceptionKind::Fault]), 5));
    assert!(r.contains("stopped: exception"), "{r}");
    assert!(
        r.contains("fault: illegal instruction  pc $000102") && r.contains("-> handler $000200"),
        "{r}"
    );
    assert!(r.contains("handler's first instruction"), "{r}");
    assert_eq!(pc0(&mut e), HANDLER);

    let x = text(e.exceptions(None, false, 32));
    assert!(x.contains("fault: illegal instruction"), "{x}");
}

#[test]
fn an_address_error_names_the_access() {
    let mut e = bare();
    boot(&mut e, &[0x30, 0x39, 0x00, 0x40, 0x00, 0x01], SSP); // MOVE.W $400001,D0
    let r = text(e.run_until(&stop_on(&[ExceptionKind::Fault]), 5));
    assert!(r.contains("fault: address error"), "{r}");
    assert!(r.contains("access $400001 read"), "{r}");
}

/// A trap stops only when traps are asked for; otherwise the run goes on and
/// still reports it.
#[test]
fn traps_stop_only_when_asked() {
    let mut e = bare();
    boot(&mut e, &[0x4E, 0x41], SSP); // TRAP #1
    let r = text(e.run_until(&stop_on(&[ExceptionKind::Trap]), 5));
    assert!(r.contains("trap: TRAP #1"), "{r}");
    assert_eq!(pc0(&mut e), HANDLER);

    let mut e = bare();
    boot(&mut e, &[0x4E, 0x41], SSP);
    let r = text(e.run_until(&stop_on(&[ExceptionKind::Fault]), 2));
    assert!(r.contains("stopped: completed"), "{r}");
    assert!(r.contains("1 trap(s)") && r.contains("TRAP #1"), "{r}");
}

/// run_frames reports what was taken in the frames it ran.
#[test]
fn run_frames_reports_exceptions() {
    let mut e = bare();
    boot(&mut e, &[0x4A, 0xFC], SSP); // ILLEGAL
    let r = text(e.run_frames(1, false));
    assert!(
        r.contains("exceptions: 1 fault(s), 0 trap(s), 0 halt(s)"),
        "{r}"
    );
    assert!(r.contains("illegal instruction"), "{r}");
}

/// An odd supervisor stack turns the first fault into a double fault: the
/// CPU halts, reaches no boundary again, and the frame's end catches it.
#[test]
fn a_double_fault_stops_as_a_halt() {
    let mut e = bare();
    boot(&mut e, &[0x4A, 0xFC], SSP + 1); // ILLEGAL on an odd stack
    let r = text(e.run_until(&stop_on(&[ExceptionKind::Fault]), 5));
    assert!(r.contains("stopped: exception"), "{r}");
    assert!(r.contains("HALT: double fault"), "{r}");
    assert!(r.contains("only a reset recovers"), "{r}");
}

/// A host holding the shared session sees what the engine does, and a
/// rebuild replaces the machine inside the same handle rather than leaving
/// the host with the old one.
#[test]
fn a_held_session_follows_the_engine_and_its_rebuilds() {
    let mut e = bare();
    let held = e.shared_session();
    e.run_frames(3, false).unwrap();
    assert_eq!(held.borrow().frame_count(), 3);
    e.write_memory(0, RAM, &[0x5A]).unwrap();
    assert_eq!(held.borrow_mut().read(0, RAM), Some(0x5A));

    // Past frame 3, where the poke was logged.
    e.run_to_frame(4).unwrap();
    assert_eq!(
        held.borrow().frame_count(),
        4,
        "the rebuilt machine, frame 4"
    );
    assert_eq!(
        held.borrow_mut().read(0, RAM),
        Some(0x5A),
        "the poke replayed into it"
    );
}
