//! The addressed effect report, on a bare Skyhook build.
//!
//! Two things here are worth more than the mechanics. The first is that
//! agreement is qualified: an identical pair reports
//! `AgreedUnwitnessed`, because a byte comparison cannot see a write that
//! stores the value already present and must not be read as proof that work
//! happened. The second is that a correspondence compares *deltas*: the value
//! form fails on every call where neither side requests anything, and the test
//! below demonstrates that failure rather than describing it.

use phosphor_machines::registry;
use phosphor_script::chunks::{Classification, Comparability};
use phosphor_script::effects::{
    Comparison, Correspondence, CorrespondenceVerdict, Location, Verdict, Witness,
};
use phosphor_script::{ChunkMap, DebugSession, Snapshot};

const MACHINE: &str = "skyhook";
const WORK_RAM: u32 = 0x40_0000;
/// The consumer's sound mailbox: ordinary work RAM the genuine ROM never
/// writes.
const MAILBOX: u32 = 0x40_1C48;
/// The main CPU's window onto the sound command latch. The odd byte, because
/// the 8-bit latch sits on the low half of the 16-bit bus and `bus_write_byte`
/// routes only `addr & 1 != 0` to `write_command`.
const SOUND_COMMAND: u32 = 0xFE_0001;
const LATCH: &str = "AtariSystem1SoundBus.soundlatch";

fn bare_session() -> DebugSession {
    let entry = registry::find(MACHINE).expect("skyhook is registered");
    DebugSession::from_machine((entry.create_bare)())
}

fn rules() -> Classification {
    Classification::new()
        .with("Work RAM", Comparability::State)
        .with("Cartridge RAM", Comparability::State)
        .with("Playfield RAM", Comparability::State)
        .with("Motion-object RAM", Comparability::State)
        .with("Alpha RAM", Comparability::State)
        .with("Palette RAM", Comparability::State)
        .with("Sound RAM", Comparability::State)
        .with("AtariSystem1Board.clock", Comparability::CycleDerived)
        .with("AtariSystem1Board.clocks", Comparability::CycleDerived)
        .with("AtariSystem1Board.watchdog", Comparability::CycleDerived)
        .with("AtariSystem1SoundBus.clock", Comparability::CycleDerived)
        .with(
            "AtariSystem1SoundBus.command_pending",
            Comparability::CycleDerived,
        )
        .with(
            "AtariSystem1SoundBus.sound_nmi",
            Comparability::CycleDerived,
        )
        .with("System1.cpu", Comparability::ComparedElsewhere)
        .with("AtariSystem1Sound.cpu", Comparability::ComparedElsewhere)
        // The 68000's execution pipeline, which became chunks of its own when
        // it was serialized so that a mid-instruction restore could be exact.
        // The `System1.cpu` rule above answers for the registers, compared by
        // name through `regs()`, and does not reach these nested components.
        //
        // Cycle-derived is the honest category: two runs that spent different
        // numbers of clocks are part way through different instructions here, so
        // these differ by construction and a byte comparison of them says
        // nothing about whether the two runs behaved the same.
        .with("System1.cpu/M68000.state", Comparability::CycleDerived)
        .with("System1.cpu/M68000.pending", Comparability::CycleDerived)
        .with("System1.cpu/M68000.body", Comparability::CycleDerived)
        .with("System1.cpu/M68000.replay", Comparability::CycleDerived)
}

/// A harness holding the three snapshots a comparison needs, plus the map and
/// regions that place them.
struct Runs {
    map: ChunkMap,
    regions: Vec<phosphor_core::core::DebugRegion>,
    before: Snapshot,
    reference: Snapshot,
    candidate: Snapshot,
}

/// Take `before`, apply `reference_run`, come back, apply `candidate_run`.
/// The oracle's own shape, with pokes standing in for the two routines.
fn runs(
    reference_run: impl FnOnce(&mut DebugSession),
    candidate_run: impl FnOnce(&mut DebugSession),
) -> Runs {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    let before = s.snapshot().unwrap();
    let map = s.mutate().unwrap().chunk_map(&before).unwrap();
    let regions = s.writable_regions(0);

    reference_run(&mut s);
    let reference = s.snapshot().unwrap();

    s.mutate().unwrap().restore(&before).unwrap();
    candidate_run(&mut s);
    let candidate = s.snapshot().unwrap();

    Runs {
        map,
        regions,
        before,
        reference,
        candidate,
    }
}

fn poke(s: &mut DebugSession, addr: u32, value: u8) {
    s.mutate().unwrap().poke(0, addr, value).unwrap();
}

/// **The vacuity rule.** Two runs that left identical state agree, and that is
/// not the same as either of them having done anything. A report with no
/// witness says so in its verdict rather than in a footnote.
#[test]
fn identical_runs_agree_but_only_unwitnessed() {
    let r = runs(
        |s| poke(s, WORK_RAM + 0x10, 0x5A),
        |s| poke(s, WORK_RAM + 0x10, 0x5A),
    );

    let report = Comparison {
        map: &r.map,
        regions: &r.regions,
        rules: &rules(),
        correspondences: &[],
        registers: None,
        witness: Witness::None,
    }
    .run(&r.before, &r.reference, &r.candidate)
    .unwrap();

    assert!(report.effects.is_empty(), "{report}");
    assert_eq!(report.verdict(), Verdict::AgreedUnwitnessed);
    let text = report.to_string();
    assert!(text.contains("unwitnessed"), "{text}");
    assert!(
        text.contains("value already present"),
        "the report should say why agreement is not proof: {text}"
    );
}

/// The same comparison with a watch behind it is allowed to say `Agreed`.
#[test]
fn identical_runs_with_a_witness_agree_outright() {
    let r = runs(
        |s| poke(s, WORK_RAM + 0x10, 0x5A),
        |s| poke(s, WORK_RAM + 0x10, 0x5A),
    );

    let report = Comparison {
        map: &r.map,
        regions: &r.regions,
        rules: &rules(),
        correspondences: &[],
        registers: None,
        witness: Witness::Writes(2),
    }
    .run(&r.before, &r.reference, &r.candidate)
    .unwrap();

    assert_eq!(report.verdict(), Verdict::Agreed);
    assert!(report.to_string().contains("2 write(s)"));
}

/// A witness that saw nothing is not a witness. Arming a watch and observing no
/// writes is the same evidential position as not arming one.
#[test]
fn a_witness_of_zero_writes_does_not_upgrade_the_verdict() {
    let r = runs(|_| {}, |_| {});
    let report = Comparison {
        map: &r.map,
        regions: &r.regions,
        rules: &rules(),
        correspondences: &[],
        registers: None,
        witness: Witness::Writes(0),
    }
    .run(&r.before, &r.reference, &r.candidate)
    .unwrap();
    assert_eq!(report.verdict(), Verdict::AgreedUnwitnessed);
}

/// A difference is reported at the address that holds it, with the bytes.
#[test]
fn an_effect_names_its_address_and_its_bytes() {
    let r = runs(
        |s| poke(s, MAILBOX, 0x3A),
        |s| poke(s, MAILBOX, 0x3B), // the port stored a different id
    );

    let report = Comparison {
        map: &r.map,
        regions: &r.regions,
        rules: &rules(),
        correspondences: &[],
        registers: None,
        witness: Witness::Writes(1),
    }
    .run(&r.before, &r.reference, &r.candidate)
    .unwrap();

    assert_eq!(report.verdict(), Verdict::Differs);
    assert_eq!(report.effects.len(), 1, "{report}");
    let e = &report.effects[0];
    assert_eq!(e.addr, Some(MAILBOX));
    assert_eq!(e.region, "Work RAM");
    assert_eq!(e.before, vec![0x3A]);
    assert_eq!(e.after, vec![0x3B]);
    assert!(report.to_string().contains("$401C48  3A -> 3B"), "{report}");
}

/// The null half of the finding: a report that lists only differences cannot
/// say "nothing else moved", so it has to list what held still.
#[test]
fn the_report_names_the_fields_that_held_still() {
    let r = runs(|s| poke(s, MAILBOX, 0x3A), |s| poke(s, MAILBOX, 0x3B));
    let report = Comparison {
        map: &r.map,
        regions: &r.regions,
        rules: &rules(),
        correspondences: &[],
        registers: None,
        witness: Witness::Writes(1),
    }
    .run(&r.before, &r.reference, &r.candidate)
    .unwrap();

    assert!(
        report.unchanged.iter().any(|n| n == "Cartridge RAM"),
        "got {:?}",
        report.unchanged
    );
    assert!(
        !report.unchanged.iter().any(|n| n == "Work RAM"),
        "work RAM moved, so it is not holding still"
    );
    assert!(report.to_string().contains("nothing else moved"));
}

/// An unclassified difference outranks a difference, so it cannot be read as
/// one and acted on.
#[test]
fn an_unclassified_field_outranks_a_difference() {
    let r = runs(|s| poke(s, MAILBOX, 0x3A), |s| poke(s, MAILBOX, 0x3B));
    let forgetful = Classification::new();

    let report = Comparison {
        map: &r.map,
        regions: &r.regions,
        rules: &forgetful,
        correspondences: &[],
        registers: None,
        witness: Witness::Writes(1),
    }
    .run(&r.before, &r.reference, &r.candidate)
    .unwrap();

    assert_eq!(report.verdict(), Verdict::Unclassified);
    assert!(report.to_string().starts_with("UNCLASSIFIED"));
}

// --- Correspondences -------------------------------------------------------
//
// These need a write that actually reaches a device, and a debug poke does
// not: it goes through `BusDebug::write` rather than the board's `bus_write`
// decode, so it stores bytes without driving I/O side effects. Writing the
// sound command latch therefore has to be done the way the game does it, by
// executing a store. That is also the faithful stand-in for the routines the
// oracle really compares.

/// `MOVE.B D0,(A0)` then `BRA.S *`, planted at the top of work RAM.
///
/// A byte store rather than a word one: a word store of an 8-bit id puts it in
/// the *odd* byte on a big-endian 68000, so `MOVE.W` aimed at the mailbox left
/// the id at `$401C49` and the correspondence looked at `$401C48` and found
/// nothing. A byte store writes where it is aimed.
const STORE_ROUTINE: [u16; 2] = [0x1080, 0x60FE];
const STORE_ENTRY: u32 = WORK_RAM;
const STORE_STACK: u32 = WORK_RAM + 0x1800;

/// Plant the store routine. Done *before* the shared `before` snapshot, so
/// both runs start from a machine that already contains it and the planted
/// bytes are not themselves an effect.
fn plant_store(s: &mut DebugSession) {
    let bytes: Vec<u8> = STORE_ROUTINE.iter().flat_map(|w| w.to_be_bytes()).collect();
    for (i, b) in bytes.iter().enumerate() {
        poke(s, STORE_ENTRY + i as u32, *b);
    }
}

/// Execute the planted store: write `value` to `addr` through the CPU, which
/// is the path that drives the board's decode.
fn store_byte(s: &mut DebugSession, addr: u32, value: u8) {
    {
        let mut m = s.mutate().unwrap();
        m.set_reg(0, "sr", 0x2700).unwrap();
        m.set_reg(0, "d0", u64::from(value)).unwrap();
        m.set_reg(0, "a0", u64::from(addr)).unwrap();
        m.set_reg(0, "a7", u64::from(STORE_STACK)).unwrap();
        m.set_reg(0, "pc", u64::from(STORE_ENTRY)).unwrap();
    }
    for _ in 0..40 {
        s.mutate().unwrap().step().unwrap();
    }
}

/// `runs`, with the store routine planted before the shared snapshot.
fn runs_with_store(
    reference_run: impl FnOnce(&mut DebugSession),
    candidate_run: impl FnOnce(&mut DebugSession),
) -> Runs {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    plant_store(&mut s);

    let before = s.snapshot().unwrap();
    let map = s.mutate().unwrap().chunk_map(&before).unwrap();
    let regions = s.writable_regions(0);

    reference_run(&mut s);
    let reference = s.snapshot().unwrap();

    s.mutate().unwrap().restore(&before).unwrap();
    candidate_run(&mut s);
    let candidate = s.snapshot().unwrap();

    Runs {
        map,
        regions,
        before,
        reference,
        candidate,
    }
}

fn sound_correspondence(regions: &[phosphor_core::core::DebugRegion]) -> Correspondence {
    Correspondence {
        what: "sound request".to_string(),
        reference: Location::field(LATCH, 1),
        candidate: Location::at_address(regions, MAILBOX, 1)
            .expect("the mailbox is in a placed region"),
    }
}

fn correspondence_rules() -> Classification {
    rules()
        .with(LATCH, Comparability::Correspondence)
        .with(
            "AtariSystem1SoundBus.mainlatch",
            Comparability::CycleDerived,
        )
        .with(
            "AtariSystem1SoundBus.response_pending",
            Comparability::CycleDerived,
        )
}

/// Both sides deliver the same id by different routes, which is what the
/// fourth category exists to accept.
#[test]
fn a_correspondence_matches_when_both_sides_deliver_the_same_id() {
    let r = runs_with_store(
        |s| store_byte(s, SOUND_COMMAND, 0x3A), // ROM: out through the latch
        |s| store_byte(s, MAILBOX, 0x3A),       // port: into the RAM mailbox
    );

    let report = Comparison {
        map: &r.map,
        regions: &r.regions,
        rules: &correspondence_rules(),
        correspondences: &[sound_correspondence(&r.regions)],
        registers: None,
        witness: Witness::Writes(1),
    }
    .run(&r.before, &r.reference, &r.candidate)
    .unwrap();

    assert_eq!(
        report.correspondences[0].1,
        CorrespondenceVerdict::Matched(vec![0x3A]),
        "{report}"
    );
}

/// **The regression for the value form.** On a call where neither side
/// requests a sound, the latch still holds whatever the last real request was
/// while the mailbox holds nothing, so comparing *values* reports a mismatch on
/// most calls. Comparing deltas reports what is true: neither changed.
#[test]
fn a_correspondence_compares_deltas_not_values() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    plant_store(&mut s);

    // Give the latch a history, the way an earlier real request would have.
    store_byte(&mut s, SOUND_COMMAND, 0x11);
    let before = s.snapshot().unwrap();
    let map = s.mutate().unwrap().chunk_map(&before).unwrap();
    let regions = s.writable_regions(0);

    // Neither run requests anything.
    let reference = s.snapshot().unwrap();
    s.mutate().unwrap().restore(&before).unwrap();
    let candidate = s.snapshot().unwrap();

    // The premise, read from the live machine: the two places genuinely hold
    // different bytes, so a value comparison would report a mismatch here.
    let cmd = s
        .device_registers("Sound")
        .into_iter()
        .find(|(name, _)| name == "CMD")
        .expect("the sound device reports its command latch")
        .1;
    assert_eq!(cmd, 0x11, "the latch kept the earlier request");
    assert_eq!(
        s.read(0, MAILBOX),
        Some(0x00),
        "and the mailbox holds nothing"
    );

    let report = Comparison {
        map: &map,
        regions: &regions,
        rules: &correspondence_rules(),
        correspondences: &[sound_correspondence(&regions)],
        registers: None,
        witness: Witness::Writes(0),
    }
    .run(&before, &reference, &candidate)
    .unwrap();

    assert_eq!(
        report.correspondences[0].1,
        CorrespondenceVerdict::Neither,
        "the value form would have called this a mismatch: {report}"
    );
    assert!(!report.correspondences[0].1.is_failure());
}

/// One side delivered and the other did not: a real bug, and the thing the
/// category must still be able to say.
#[test]
fn a_correspondence_fails_when_only_one_side_delivers() {
    let r = runs_with_store(
        |s| store_byte(s, SOUND_COMMAND, 0x3A), // the ROM requested a sound
        |_| {},                                 // the port did not
    );

    let report = Comparison {
        map: &r.map,
        regions: &r.regions,
        rules: &correspondence_rules(),
        correspondences: &[sound_correspondence(&r.regions)],
        registers: None,
        witness: Witness::Writes(1),
    }
    .run(&r.before, &r.reference, &r.candidate)
    .unwrap();

    let verdict = &report.correspondences[0].1;
    assert!(verdict.is_failure(), "{report}");
    assert_eq!(
        verdict,
        &CorrespondenceVerdict::Mismatched {
            reference: Some(vec![0x3A]),
            candidate: None,
        }
    );
    assert_eq!(report.verdict(), Verdict::Differs, "{report}");
    assert!(report.to_string().contains("MISMATCH"));
}

/// A correspondence naming a field the machine does not have is unresolved,
/// not quietly passing. A typo must not read as agreement.
#[test]
fn a_correspondence_on_an_unknown_field_is_unresolved() {
    let r = runs(|_| {}, |_| {});
    let bogus = Correspondence {
        what: "typo".to_string(),
        reference: Location::field("AtariSystem1SoundBus.soundlacth", 1),
        candidate: Location::at_address(&r.regions, MAILBOX, 1).unwrap(),
    };

    let report = Comparison {
        map: &r.map,
        regions: &r.regions,
        rules: &correspondence_rules(),
        correspondences: &[bogus],
        registers: None,
        witness: Witness::Writes(1),
    }
    .run(&r.before, &r.reference, &r.candidate)
    .unwrap();

    assert!(report.correspondences[0].1.is_failure());
    assert!(report.to_string().contains("UNRESOLVED"), "{report}");
    assert_eq!(report.verdict(), Verdict::Differs);
}

/// A location resolved by address refuses an address no placed region holds,
/// rather than landing on the wrong bytes.
#[test]
fn a_location_refuses_an_address_outside_every_region() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    let regions = s.writable_regions(0);

    assert!(Location::at_address(&regions, MAILBOX, 1).is_some());
    assert!(
        Location::at_address(&regions, 0x00_0100, 1).is_none(),
        "program ROM is not writable, so no region holds it"
    );
}
