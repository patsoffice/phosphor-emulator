//! Slapstic round trip: the `disasm slapstic-roundtrip` subcommand.
//!
//! The proof that the encoder and the trace agree. It builds a homebrew image
//! with `phosphor-slapstic`: four tagged banks, one trampoline for every
//! (mode, bank) pair, and a 68010 program that calls them in turn and reads
//! the window once after each. It boots the image on Marble's board with no
//! ROMs, traces the run, replays the trace against the flat image, and checks
//! the run against the program:
//!
//! - every windowed read resolves (the replay's own check: no gaps);
//! - each tag read saw the bank the program switched to just before it;
//! - the switch before it went through the mode it was generated for: a
//!   commit from `active` for direct, `alt-commit` for alternate, a bitwise
//!   phase for bitwise.
//!
//! Needs no ROMs, so it runs in CI, and the test below holds it to the
//! reference trace committed at `docs/slapstic/homebrew-roundtrip.jsonl`.

use std::path::Path;

use phosphor_core::device::slapstic::SlapsticEvent;
use phosphor_slapstic::{BankImage, Chip, SwitchMode, SwitchRequest, encode};

use crate::slapstic_trace::{MARBLE_IMAGE_LEN, boot_image, capture, render_log};

/// Every (mode, bank) pair, ordered so each switch changes the bank (from the
/// boot bank 3) and each mode starts from several different banks.
const STEPS: [(SwitchMode, u8); 12] = [
    (SwitchMode::Direct, 0),
    (SwitchMode::Alternate, 2),
    (SwitchMode::Bitwise, 1),
    (SwitchMode::Alternate, 3),
    (SwitchMode::Bitwise, 0),
    (SwitchMode::Alternate, 1),
    (SwitchMode::Direct, 2),
    (SwitchMode::Bitwise, 3),
    (SwitchMode::Alternate, 0),
    (SwitchMode::Direct, 1),
    (SwitchMode::Bitwise, 2),
    (SwitchMode::Direct, 3),
];

/// Supervisor stack: the top of System 1 work RAM.
const SSP: u32 = 0x0040_2000;
/// Where an unexpected exception lands: `bra.s *`, so a fault parks the CPU
/// and the run fails on its missing tag reads rather than running wild.
const TRAP: u32 = 0x0003F0;
/// The program.
const MAIN: u32 = 0x000400;
/// The trampoline block, in fixed program ROM.
const ORG: u32 = 0x01_0000;
/// Tag read for step `k` is at `TAG + 2 * k`: one distinct even address per
/// step, clear of the window base (the re-arm address).
const TAG: u32 = 0x08_0100;
/// System 1 watchdog: a write here restarts its countdown.
const WATCHDOG: u32 = 0x88_0000;
/// Frames to trace: the program finishes in the first, and the loop after it
/// kicks the watchdog, so a second frame shows the chip staying put.
const FRAMES: usize = 2;

/// One switch the program makes.
pub(crate) struct Step {
    name: String,
    mode: SwitchMode,
    bank: u8,
    tag: u32,
}

/// Build the homebrew image and the steps it takes.
pub(crate) fn build() -> Result<(Vec<u8>, Vec<Step>), String> {
    // Bank i is filled with 0x11 * (i + 1), so a dump shows which is which.
    let mut banks = BankImage {
        banks: [[0; 0x2000]; 4],
    };
    for (i, bank) in banks.banks.iter_mut().enumerate() {
        bank.fill(0x11 * (i as u8 + 1));
    }
    let requests: Vec<SwitchRequest> = STEPS
        .iter()
        .enumerate()
        .map(|(k, &(mode, to_bank))| SwitchRequest {
            name: format!("s{:02}", k + 1),
            to_bank,
            mode,
        })
        .collect();
    let img = encode(Chip::C103, &banks, &requests, ORG).map_err(|e| e.to_string())?;

    let mut program = vec![0xFF; 0x8_0000];
    let mut put = |at: u32, bytes: &[u8]| {
        program[at as usize..at as usize + bytes.len()].copy_from_slice(bytes);
    };
    put(0, &SSP.to_be_bytes());
    put(4, &MAIN.to_be_bytes());
    for v in 2..256u32 {
        put(v * 4, &TRAP.to_be_bytes());
    }
    put(TRAP, &[0x60, 0xFE]); // bra.s *
    let mut at = MAIN;
    let mut steps = Vec::new();
    for (k, t) in img.block.trampolines.iter().enumerate() {
        let tag = TAG + 2 * k as u32;
        put(at, &[0x4E, 0xB9]); // jsr (entry).l
        put(at + 2, &t.entry.to_be_bytes());
        put(at + 6, &[0x10, 0x39]); // move.b (tag).l,d0
        put(at + 8, &tag.to_be_bytes());
        at += 12;
        steps.push(Step {
            name: t.name.clone(),
            mode: t.mode,
            bank: t.to_bank,
            tag,
        });
    }
    put(at, &[0x33, 0xC0]); // loop: move.w d0,(WATCHDOG).l
    put(at + 2, &WATCHDOG.to_be_bytes());
    put(at + 6, &[0x60, 0xF8]); // bra.s loop
    put(ORG, &img.block.bytes);

    let mut image = program;
    image.extend_from_slice(&img.flat);
    debug_assert_eq!(image.len(), MARBLE_IMAGE_LEN);
    Ok((image, steps))
}

/// Whether a return to idle from `state` is a switch by `mode`.
fn committed_by(mode: SwitchMode, state: &str) -> bool {
    match mode {
        SwitchMode::Auto | SwitchMode::Direct => state == "active",
        SwitchMode::Alternate => state == "alt-commit",
        SwitchMode::Bitwise => state.starts_with("bit-set-"),
    }
}

fn is_read(e: &SlapsticEvent) -> bool {
    e.bank_before == e.bank_after && e.state_before == e.state_after
}

/// Check the trace against the program: one line per step, or the first
/// thing that disagrees.
pub(crate) fn verify(steps: &[Step], events: &[SlapsticEvent]) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    let mut from = 0;
    for s in steps {
        let tags: Vec<usize> = events
            .iter()
            .enumerate()
            .filter(|(_, e)| is_read(e) && e.addr == s.tag)
            .map(|(i, _)| i)
            .collect();
        let &[at] = tags.as_slice() else {
            return Err(format!(
                "{}: expected one read of the tag at ${:X}, found {}",
                s.name,
                s.tag,
                tags.len()
            ));
        };
        let read = &events[at];
        if read.bank_after != s.bank {
            return Err(format!(
                "{}: the tag read at ${:X} saw bank {}, the program switched to {}",
                s.name, s.tag, read.bank_after, s.bank
            ));
        }
        let switch = events[from..at]
            .iter()
            .rev()
            .find(|e| e.bank_before != e.bank_after)
            .ok_or_else(|| format!("{}: no bank switch before its tag read", s.name))?;
        if switch.state_after != "idle" || !committed_by(s.mode, switch.state_before) {
            let kind = match s.mode {
                SwitchMode::Auto | SwitchMode::Direct => "a direct",
                SwitchMode::Alternate => "an alternate",
                SwitchMode::Bitwise => "a bitwise",
            };
            return Err(format!(
                "{}: switched by {}->{}, which is not {kind} switch",
                s.name, switch.state_before, switch.state_after
            ));
        }
        lines.push(format!(
            "  {:<12} bank {}->{} via {}->idle at cycle {}; tag read at ${:X} saw bank {}",
            s.name,
            switch.bank_before,
            switch.bank_after,
            switch.state_before,
            switch.cycle,
            s.tag,
            read.bank_after
        ));
        from = at + 1;
    }
    Ok(lines)
}

/// Build, boot, trace and check; the trace and the summary.
pub(crate) fn round_trip() -> Result<(Vec<u8>, String, String), String> {
    let (image, steps) = build()?;
    let mut sys = boot_image(&image)?;
    let events = capture(&mut sys, 0, FRAMES);
    let reads = sys
        .board
        .replay_slapstic_log(&events)
        .map_err(|e| format!("replay: {e}"))?
        .len();
    let lines = verify(&steps, &events)?;
    let summary = format!(
        "slapstic-roundtrip: {} switch(es) through every mode and bank, {} event(s), \
         {reads} windowed read(s) over {FRAMES} frame(s)\n\
         replay: every read resolved; every tag read saw its bank, by its mode\n{}\n",
        steps.len(),
        events.len(),
        lines.join("\n")
    );
    Ok((image, render_log(&events), summary))
}

/// The subcommand: run the round trip and write what was asked for.
pub fn run_slapstic_roundtrip(
    out: Option<&Path>,
    out_image: Option<&Path>,
) -> Result<String, String> {
    let (image, log, summary) = round_trip()?;
    let write = |path: &Path, bytes: &[u8]| {
        std::fs::write(path, bytes).map_err(|e| format!("writing {}: {e}", path.display()))
    };
    if let Some(path) = out_image {
        write(path, &image)?;
    }
    match out {
        Some(path) => {
            write(path, log.as_bytes())?;
            Ok(format!("{summary}trace -> {}\n", path.display()))
        }
        None => Ok(summary),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The committed reference trace, relative to the workspace root.
    const REFERENCE: &str = "docs/slapstic/homebrew-roundtrip.jsonl";

    /// The round trip passes, and its trace is the committed reference. A
    /// change to CPU timing moves cycle numbers in it: if the round trip still
    /// passes, regenerate with `PHOSPHOR_GOLDEN_UPDATE=1` and say in the
    /// commit why the cycles moved.
    #[test]
    fn the_round_trip_passes_and_matches_the_reference() {
        let (_, log, summary) = round_trip().unwrap_or_else(|e| panic!("round trip: {e}"));
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(REFERENCE);
        if std::env::var_os("PHOSPHOR_GOLDEN_UPDATE").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &log).unwrap();
            return;
        }
        let reference = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        assert!(
            log == reference,
            "the round trip passes but its trace differs from {REFERENCE}; \
             regenerate with PHOSPHOR_GOLDEN_UPDATE=1 if the change is intended\n{summary}"
        );
    }

    /// The check is not vacuous: a tag read that saw the wrong bank fails it,
    /// and so does a switch that committed through another mode.
    #[test]
    fn verify_rejects_a_wrong_bank_and_a_wrong_mode() {
        let ev = |bank_before, bank_after, state_before, state_after, addr| SlapsticEvent {
            cycle: 0,
            pc: None,
            addr,
            bank_before,
            bank_after,
            state_before,
            state_after,
        };
        let step = |mode, bank| Step {
            name: "s".into(),
            mode,
            bank,
            tag: TAG,
        };
        let good = [
            ev(3, 0, "active", "idle", 0x80080),
            ev(0, 0, "idle", "idle", TAG),
        ];
        assert!(verify(&[step(SwitchMode::Direct, 0)], &good).is_ok());
        let err = verify(&[step(SwitchMode::Alternate, 0)], &good).unwrap_err();
        assert!(err.contains("not an alternate switch"), "{err}");
        let err = verify(&[step(SwitchMode::Direct, 1)], &good).unwrap_err();
        assert!(err.contains("saw bank 0"), "{err}");
    }
}
