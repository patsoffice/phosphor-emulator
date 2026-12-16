//! Slapstic FSM trace — the `disasm slapstic-trace` subcommand.
//!
//! Boots Marble headlessly, arms the board's slapstic tap for a frame
//! window, and emits one JSON object per line: every access that moved the
//! FSM plus every banked-window read (the bank each read saw). The run then
//! replays the log against the loaded flat slapstic image in-process, so a
//! window whose reads do not all resolve fails the command instead of
//! writing a trace that names nothing.
//!
//! The log is the contract: `docs/disassembler.md` specifies the format
//! with a worked reset-to-first-switch example, and any script can replay
//! the JSONL the same way [`run_slapstic_trace`] does.

use std::io::{BufWriter, Write};
use std::path::Path;

use phosphor_core::core::machine::MachineCore;
use phosphor_core::device::slapstic::SlapsticEvent;
use phosphor_machines::MarbleSystem;
use phosphor_machines::registry;
use phosphor_machines::rom_loader::RomSet;

use crate::trace::{json_hex, json_str};

/// Everything `disasm slapstic-trace` needs: one field per flag.
pub struct SlapsticTraceOptions<'a> {
    /// Machine CLI name. Only Marble's board carries the tap today.
    pub machine: &'a str,
    /// ROM revision to boot (a set name from `disasm machines`).
    pub rom_set: Option<&'a str>,
    /// Frames to run with the tap armed, from reset (`--from-frame`).
    pub frames: usize,
    /// Seek: run this many frames with the tap off first.
    pub from_frame: usize,
    /// Output file (default: stdout).
    pub out: Option<&'a Path>,
    /// ROM set: a `.zip` archive or a directory of loose ROM files.
    pub path: Option<&'a str>,
    /// A flat homebrew image to boot instead of a ROM set.
    pub image: Option<&'a Path>,
    /// Skip CRC32 verification: `--no-verify`.
    pub no_verify: bool,
}

/// Length of Marble's flat `maincpu` image: the 68010 program at
/// `$000000-$07FFFF`, then the 32 KB slapstic ROM.
pub(crate) const MARBLE_IMAGE_LEN: usize = 0x88000;

/// Marble's board booted from a flat image with no ROM set: the bare build
/// (blank alpha, tile and sound ROMs), the image where the board's loader puts
/// the de-interleaved chips, then a reset so the 68010 fetches its vectors from
/// the image. The same steps as the debugger's `load_image`.
pub(crate) fn boot_image(image: &[u8]) -> Result<MarbleSystem, String> {
    if image.len() != MARBLE_IMAGE_LEN {
        return Err(format!(
            "a Marble image is exactly {MARBLE_IMAGE_LEN} ($88000) bytes: the 68010 \
             program at $000000-$07FFFF, then the 32 KB slapstic ROM (got {})",
            image.len()
        ));
    }
    let mut sys = MarbleSystem::new();
    sys.load_rom_set(&RomSet::blank())
        .map_err(|e| format!("building the bare board: {e}"))?;
    sys.board.load_program(image);
    MachineCore::reset(&mut sys);
    Ok(sys)
}

/// Marble's board booted from a ROM set revision (the first when `rom_set` is
/// `None`).
fn boot_rom_set(
    rom_set: Option<&str>,
    path: &str,
    no_verify: bool,
) -> Result<MarbleSystem, String> {
    let entry = registry::find("marblemadness")
        .ok_or_else(|| "marblemadness is not a registered machine".to_string())?;
    let rev = match rom_set {
        Some(name) => entry.find_revision(name).ok_or_else(|| {
            let sets: Vec<&str> = entry.revisions.iter().map(|r| r.set()).collect();
            format!(
                "unknown ROM set '{name}' for marblemadness; available: {}",
                sets.join(", ")
            )
        })?,
        None => 0,
    };
    let rom_set = if no_verify {
        phosphor_harness::load_revision_set_lenient(entry, path, rev)
    } else {
        phosphor_harness::load_revision_set(entry, path, rev)
    }
    .map_err(|e| format!("loading ROM set: {e}"))?;
    let mut sys = MarbleSystem::new();
    sys.load_rom_set(&rom_set)
        .map_err(|e| format!("loading Marble ROMs: {e}"))?;
    MachineCore::reset(&mut sys);
    Ok(sys)
}

/// Run `from_frame` frames with the tap off, then `frames` with it armed, and
/// return every event the tap recorded.
pub(crate) fn capture(
    sys: &mut MarbleSystem,
    from_frame: usize,
    frames: usize,
) -> Vec<SlapsticEvent> {
    for _ in 0..from_frame {
        sys.run_frame();
    }
    sys.board.set_slapstic_trace(true);
    let mut events = Vec::new();
    for _ in 0..frames {
        sys.run_frame();
        events.extend(sys.board.take_slapstic_events());
    }
    sys.board.set_slapstic_trace(false);
    events.extend(sys.board.take_slapstic_events());
    events
}

/// The trace as JSONL, one event per line.
pub(crate) fn render_log(events: &[SlapsticEvent]) -> String {
    let mut body = String::new();
    for e in events {
        body.push_str(&render_event(e));
        body.push('\n');
    }
    body
}

/// Boot Marble, trace a frame window of slapstic FSM events, replay the log
/// against the flat image, and emit it as JSONL.
///
/// Returns the human summary (printed to stdout) when `--out` names a file,
/// and an empty string when streaming to stdout: there the summary goes to
/// stderr so the trace stays pure JSONL.
pub fn run_slapstic_trace(opts: SlapsticTraceOptions<'_>) -> Result<String, String> {
    if opts.machine != "marblemadness" {
        return Err(format!(
            "slapstic-trace only knows Marble's board (got '{0}'); \
             boot it with --machine marblemadness",
            opts.machine
        ));
    }
    let mut sys = match (opts.image, opts.path) {
        (Some(path), _) => {
            let image =
                std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
            boot_image(&image)?
        }
        (None, Some(path)) => boot_rom_set(opts.rom_set, path, opts.no_verify)?,
        (None, None) => return Err("give a ROM set path, or --image".to_string()),
    };
    let events = capture(&mut sys, opts.from_frame, opts.frames);
    let sources = sys
        .board
        .replay_slapstic_log(&events)
        .map_err(|e| format!("replay: {e}"))?;
    let reads = sources.len();
    let first_switch = events.iter().find(|e| e.bank_before != e.bank_after);
    let banks: Vec<u8> = {
        let mut seen = Vec::new();
        for e in &events {
            for b in [e.bank_before, e.bank_after] {
                if !seen.contains(&b) {
                    seen.push(b);
                }
            }
        }
        seen
    };

    let body = render_log(&events);

    let summary = format!(
        "slapstic-trace: {} event(s), {reads} windowed read(s), banks {banks:?} \
         over frames {}..{} -> {}\nreplay: every read resolved; {}\n",
        events.len(),
        opts.from_frame,
        opts.from_frame + opts.frames,
        opts.out
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "stdout".to_string()),
        match first_switch {
            Some(e) => format!(
                "first switch at cycle {} (bank {}->{} via {}->{})",
                e.cycle, e.bank_before, e.bank_after, e.state_before, e.state_after
            ),
            None => "no bank switch in window".to_string(),
        }
    );
    if let Some(path) = opts.out {
        let file =
            std::fs::File::create(path).map_err(|e| format!("writing {}: {e}", path.display()))?;
        let mut out = BufWriter::new(file);
        out.write_all(body.as_bytes())
            .map_err(|e| format!("writing {}: {e}", path.display()))?;
        out.flush()
            .map_err(|e| format!("flushing {}: {e}", path.display()))?;
        return Ok(summary);
    }
    print!("{body}");
    eprint!("{summary}");
    Ok(String::new())
}

/// One log line (no trailing newline): the documented JSON format.
fn render_event(e: &SlapsticEvent) -> String {
    format!(
        "{{\"cycle\":{},\"pc\":{},\"addr\":{},\"bank_before\":{},\"bank_after\":{},\
         \"state_before\":{},\"state_after\":{}}}",
        e.cycle,
        json_hex(e.pc),
        json_hex(Some(e.addr)),
        e.bank_before,
        e.bank_after,
        json_str(e.state_before),
        json_str(e.state_after),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The logged line is the documented contract in
    /// `docs/disassembler.md`: field order, hex quoting, bare banks.
    #[test]
    fn event_line_matches_the_documented_format() {
        let e = SlapsticEvent {
            cycle: 3303408,
            pc: Some(0x2FFBE),
            addr: 0x80000,
            bank_before: 3,
            bank_after: 3,
            state_before: "idle",
            state_after: "active",
        };
        assert_eq!(
            render_event(&e),
            "{\"cycle\":3303408,\"pc\":\"2FFBE\",\"addr\":\"80000\",\
             \"bank_before\":3,\"bank_after\":3,\
             \"state_before\":\"idle\",\"state_after\":\"active\"}"
        );
    }

    /// The committed Marble reference, `docs/slapstic/marble-first-switch.jsonl`,
    /// is what the tap records over frame 27, the frame of the first bank
    /// switch. ROM-gated like `harness/tests/slapstic_trace_test.rs`: no ROM
    /// directory, or no Marble set in it, is a skip. Regenerate with
    /// `PHOSPHOR_GOLDEN_UPDATE=1` after a change that moves Marble's timing.
    #[test]
    fn marble_first_switch_matches_the_reference() {
        let Some(dir) = phosphor_harness::roms_dir() else {
            eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
            return;
        };
        let mut sys = match boot_rom_set(None, dir.to_str().expect("rom dir is UTF-8"), false) {
            Ok(sys) => sys,
            Err(e) => {
                eprintln!("skipping marblemadness: {e}");
                return;
            }
        };
        let log = render_log(&capture(&mut sys, 27, 1));
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/slapstic/marble-first-switch.jsonl");
        if std::env::var_os("PHOSPHOR_GOLDEN_UPDATE").is_some() {
            std::fs::write(&path, &log).unwrap();
            return;
        }
        let reference = std::fs::read_to_string(&path).unwrap();
        assert!(
            log == reference,
            "frame 27 no longer traces as {}; regenerate with PHOSPHOR_GOLDEN_UPDATE=1 \
             if the change is intended",
            path.display()
        );
        assert!(
            log.lines()
                .nth(2)
                .is_some_and(|l| l.contains("\"bank_after\":0")),
            "the third event is the first switch, bank 3 to 0"
        );
    }

    /// A missing PC (before the first instruction boundary) renders null,
    /// not zero: zero is a real address.
    #[test]
    fn event_line_renders_no_pc_as_null() {
        let e = SlapsticEvent {
            cycle: 7,
            pc: None,
            addr: 0x80000,
            bank_before: 3,
            bank_after: 3,
            state_before: "idle",
            state_after: "idle",
        };
        assert!(render_event(&e).contains("\"pc\":null"));
    }
}
