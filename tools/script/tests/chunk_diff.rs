//! Chunk-level comparison of two snapshots on a real 68010 machine, with no
//! ROMs: Skyhook's board built blank.
//!
//! The claim under test is that a difference can be attributed to the saved
//! field that holds it, finely enough to tell state from state that only
//! advances with cycles. The System 1 sound board is the case that decides it:
//! `soundlatch` is the contractual inter-CPU interface and the POKEY, the
//! YM2151 and the sound 6502 in the same chunk all advance with cycles, so a
//! per-chunk answer would be too coarse and a per-field one is needed.
//!
//! Not ROM-gated: the blank build has the same memory map and the same save
//! layout, which is the whole point of `create_bare`.

use phosphor_machines::registry;
use phosphor_script::{ChunkDiff, Classification, Comparability, DebugSession, DiffRun};

const MACHINE: &str = "skyhook";
/// System 1 work RAM (400000-401FFF), which is also where the stack lives.
const WORK_RAM: u32 = 0x40_0000;

fn bare_session() -> DebugSession {
    let entry = registry::find(MACHINE).expect("skyhook is registered");
    DebugSession::from_machine((entry.create_bare)())
}

/// The paths a System 1 board's cycle-derived state lives under. Written out
/// rather than pattern-matched, because the point of the classification is
/// that somebody looked at each one.
fn system1_classification() -> Classification {
    Classification::new()
        .with("Work RAM", Comparability::State)
        .with("Cartridge RAM", Comparability::State)
        .with("Playfield RAM", Comparability::State)
        .with("Motion-object RAM", Comparability::State)
        .with("Alpha RAM", Comparability::State)
        .with("Palette RAM", Comparability::State)
        .with("AtariSystem1SoundBus.soundlatch", Comparability::State)
        // Cycle-derived: these advance with the clock, so two runs of
        // different cost differ here by construction.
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
        // The registers, compared by name through `regs()` instead: a byte
        // comparison here could only answer for the PC and D2-D7 together.
        .with("System1.cpu", Comparability::ComparedElsewhere)
        .with("AtariSystem1Sound.cpu", Comparability::ComparedElsewhere)
        // The 68000's body capture, which became a chunk of its own when
        // `BodyState` was given a `Saveable` impl so that a mid-instruction
        // restore could be exact. It is not covered by the `System1.cpu` rule
        // above, because that one answers for the registers and this is a
        // nested component beside them. Cycle-derived rather than compared
        // elsewhere: `regs()` does not reach it, and two runs of different cost
        // are part way through different instructions here by construction.
        .with("System1.cpu/M68000.body", Comparability::CycleDerived)
}

/// Where Skyhook's supervisor stack sits: the top of work RAM, descending.
/// Globals occupy the bottom of the same region, which is why the mask needs a
/// floor and not just the stack pointer.
const STACK_FLOOR: u32 = WORK_RAM + 0x0F00;

fn paths(diffs: &[ChunkDiff]) -> Vec<&str> {
    diffs.iter().map(|d| d.path.as_str()).collect()
}

fn names(diffs: &[ChunkDiff]) -> Vec<&str> {
    diffs.iter().map(|d| d.name.as_str()).collect()
}

#[test]
fn the_chunk_map_names_every_field_the_classification_needs() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    let snap = s.snapshot().unwrap();
    let map = s.mutate().unwrap().chunk_map(&snap).unwrap();

    // The per-field granularity the whole design turns on. If these stop
    // being separate chunks, the classification cannot tell the contractual
    // latch from the cycle-derived flag beside it.
    for path in [
        "Work RAM",
        "AtariSystem1SoundBus.soundlatch",
        "AtariSystem1SoundBus.command_pending",
        "AtariSystem1Board.clock",
        "AtariSystem1SoundBus.clock",
        "AtariSystem1Board.watchdog",
    ] {
        assert!(
            map.find(path).is_some(),
            "no chunk named {path:?}; the map has {} chunks",
            map.chunks().len()
        );
    }

    // Two fields named `clock` on the same board is exactly why paths are
    // joined from the root rather than trusted as leaf names.
    let clocks: Vec<&str> = map
        .chunks()
        .iter()
        .filter(|c| c.name.ends_with(".clock"))
        .map(|c| c.path.as_str())
        .collect();
    assert_eq!(clocks.len(), 2, "got {clocks:?}");
    assert!(clocks.iter().all(|p| p.contains('/')));
}

/// Building a chunk map loads the snapshot to read its layout, so it has to
/// put the machine back.
#[test]
fn building_a_chunk_map_leaves_the_machine_where_it_was() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(4).unwrap();
    s.mutate().unwrap().poke(0, WORK_RAM, 0x7E).unwrap();

    let here = s.snapshot().unwrap();
    s.mutate().unwrap().run_frames(2).unwrap();
    s.mutate().unwrap().poke(0, WORK_RAM, 0x11).unwrap();

    // Map an *older* snapshot: the load would move the machine back six
    // frames if it were not undone.
    let _map = s.mutate().unwrap().chunk_map(&here).unwrap();

    assert_eq!(s.frame_count(), 6, "frame counter came back");
    assert_eq!(s.read(0, WORK_RAM), Some(0x11), "and so did work RAM");
}

#[test]
fn a_snapshot_does_not_differ_from_itself() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(2).unwrap();
    let snap = s.snapshot().unwrap();
    let map = s.mutate().unwrap().chunk_map(&snap).unwrap();

    let diffs = map.diff(&snap, &snap).unwrap();
    assert!(diffs.is_empty(), "got {:?}", paths(&diffs));
}

/// A write to work RAM is attributed to the region that holds it, at the
/// offset that holds it, and to nothing else.
#[test]
fn a_poke_is_attributed_to_its_region_and_offset() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();

    let before = s.snapshot().unwrap();
    let map = s.mutate().unwrap().chunk_map(&before).unwrap();

    s.mutate().unwrap().poke(0, WORK_RAM + 0x40, 0x5A).unwrap();
    let after = s.snapshot().unwrap();

    let diffs = map.diff(&before, &after).unwrap();
    assert_eq!(names(&diffs), vec!["Work RAM"], "got {:?}", paths(&diffs));
    assert_eq!(diffs[0].runs, vec![DiffRun { at: 0x40, len: 1 }]);
}

/// **The payoff of the regions.** A chunk diff reports a region name and an
/// offset; the region of that name reports a base; the sum is the address. This
/// is the join the whole design is building toward, so it is pinned end to end
/// on a byte whose address is known independently.
#[test]
fn a_diff_offset_joins_to_an_address_through_the_regions() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    let before = s.snapshot().unwrap();
    let map = s.mutate().unwrap().chunk_map(&before).unwrap();

    // The address the consumer's own sound mailbox lives at, chosen because it
    // is the one this design has argued about most.
    const MAILBOX: u32 = 0x40_1C48;
    s.mutate().unwrap().poke(0, MAILBOX, 0x3A).unwrap();
    let after = s.snapshot().unwrap();

    let diffs = map.diff(&before, &after).unwrap();
    assert_eq!(names(&diffs), vec!["Work RAM"]);
    let run = diffs[0].runs[0];

    let regions = s.writable_regions(0);
    let work_ram = regions
        .iter()
        .find(|r| r.name == "Work RAM")
        .expect("the board reports its work RAM");
    assert!(
        !work_ram.is_banked(),
        "System 1 work RAM is a fixed window, so offsets have addresses"
    );

    assert_eq!(
        work_ram.address_of(run.at as u32),
        Some(MAILBOX),
        "the diff's offset should name the address that was poked"
    );
    // And back again, which is how a caller turns a declared address into
    // something it can look for in a diff.
    assert_eq!(work_ram.offset_of(MAILBOX), Some(run.at as u32));
}

/// Every region a chunk diff can name has a chunk of the same name and length,
/// so the join above cannot silently mismatch on this board.
#[test]
fn every_reported_region_has_a_chunk_of_the_same_name_and_length() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    let snap = s.snapshot().unwrap();
    let map = s.mutate().unwrap().chunk_map(&snap).unwrap();

    for cpu in 0..2 {
        for r in s.writable_regions(cpu) {
            let chunk = map
                .find(r.name)
                .unwrap_or_else(|| panic!("cpu{cpu} region {:?} has no chunk", r.name));
            assert_eq!(
                chunk.len, r.len,
                "cpu{cpu} region {:?}: chunk is {} bytes, region is {}",
                r.name, chunk.len, r.len
            );
        }
    }
}

/// The own-bytes rule: a difference inside a child is not also reported
/// against the parent that frames it. Without this every work-RAM write would
/// also blame `AtariSystem1Board.map`, and a report naming both a region and
/// the space containing it says nothing the region did not.
#[test]
fn a_difference_is_not_blamed_on_the_parent_chunk() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    let before = s.snapshot().unwrap();
    let map = s.mutate().unwrap().chunk_map(&before).unwrap();

    s.mutate().unwrap().poke(0, WORK_RAM, 0xCC).unwrap();
    let after = s.snapshot().unwrap();

    let diffs = map.diff(&before, &after).unwrap();
    assert!(
        !paths(&diffs).iter().any(|p| p.ends_with("Board.map")),
        "the address space should not be blamed for its region: {:?}",
        paths(&diffs)
    );
}

/// Running the machine moves the cycle-derived state and nothing classified as
/// state, which is the premise the whole comparison rests on.
#[test]
fn running_moves_cycle_derived_state_and_the_classification_knows() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    let before = s.snapshot().unwrap();
    let map = s.mutate().unwrap().chunk_map(&before).unwrap();

    s.mutate().unwrap().run_frames(1).unwrap();
    let after = s.snapshot().unwrap();

    let diffs = map.diff(&before, &after).unwrap();
    assert!(
        !diffs.is_empty(),
        "a frame of running should move something"
    );

    let rules = system1_classification();
    let unclassified = rules.unclassified(&diffs);
    assert!(
        unclassified.is_empty(),
        "a frame of running moved fields nobody has classified: {:?}",
        unclassified.iter().map(|d| &d.path).collect::<Vec<_>>()
    );

    // The board clock is the clearest of them: it counts cycles, so a frame
    // of running must move it.
    assert!(
        paths(&diffs).contains(&"System1.board/AtariSystem1Board.clock"),
        "got {:?}",
        paths(&diffs)
    );
}

/// The assertion the arrangement exists for. A field nobody has classified is
/// reported, not skipped, so a board that gains a counter asks a question
/// instead of quietly failing every comparison.
#[test]
fn an_unclassified_field_is_reported_rather_than_skipped() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    let before = s.snapshot().unwrap();
    let map = s.mutate().unwrap().chunk_map(&before).unwrap();

    s.mutate().unwrap().poke(0, WORK_RAM, 0x01).unwrap();
    let after = s.snapshot().unwrap();
    let diffs = map.diff(&before, &after).unwrap();
    assert_eq!(names(&diffs), vec!["Work RAM"]);

    // A classification that forgot work RAM reports it rather than passing.
    let forgetful =
        Classification::new().with("AtariSystem1Board.clock", Comparability::CycleDerived);
    let missed = forgetful.unclassified(&diffs);
    assert_eq!(missed.len(), 1);
    assert_eq!(missed[0].name, "Work RAM");

    // And one that covers it classifies it as state.
    let rules = system1_classification();
    assert!(rules.unclassified(&diffs).is_empty());
    assert_eq!(rules.state(&diffs).len(), 1);
}

/// Comparing snapshots the map does not describe is refused rather than read
/// against the wrong offsets.
#[test]
fn a_map_refuses_snapshots_it_does_not_describe() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(1).unwrap();
    let snap = s.snapshot().unwrap();
    let map = s.mutate().unwrap().chunk_map(&snap).unwrap();

    let other_entry = registry::find("marblemadness").expect("registered");
    let mut other = DebugSession::from_machine((other_entry.create_bare)());
    other.mutate().unwrap().run_frames(1).unwrap();
    let foreign = other.snapshot().unwrap();

    let err = map
        .diff(&snap, &foreign)
        .expect_err("a snapshot from another machine must be refused");
    assert!(
        err.contains("bytes") || err.contains("marblemadness"),
        "got {err:?}"
    );
}

// --- The dead-stack mask ----------------------------------------------------
//
// Unit-level, because the interesting cases are boundary arithmetic rather
// than anything the machine does.

fn diff_with(name: &str, runs: Vec<DiffRun>) -> ChunkDiff {
    ChunkDiff {
        path: format!("System1.board/AtariSystem1Board.map/{name}"),
        name: name.to_string(),
        tag: 3,
        runs,
    }
}

/// The case that drove the floor parameter: a global at a low address in the
/// same region is *not* part of the dead frame, even though it is below `sp`.
/// Masking everything under the stack pointer would mask most of what the
/// comparison exists to check.
#[test]
fn the_dead_stack_mask_spares_globals_below_the_stack() {
    let sp = WORK_RAM + 0x1000;
    let mut diffs = vec![diff_with(
        "Work RAM",
        vec![
            DiffRun { at: 0x0040, len: 4 }, // a global, far below the stack
            DiffRun { at: 0x0FF0, len: 8 }, // inside the frame just left
        ],
    )];
    phosphor_script::chunks::mask_dead_stack(&mut diffs, "Work RAM", WORK_RAM, STACK_FLOOR, sp);

    assert_eq!(diffs.len(), 1);
    assert_eq!(
        diffs[0].runs,
        vec![DiffRun { at: 0x0040, len: 4 }],
        "the global survives and the frame scratch does not"
    );
}

#[test]
fn the_dead_stack_mask_keeps_the_live_half_of_a_straddling_run() {
    let sp = WORK_RAM + 0x1000;
    let mut diffs = vec![diff_with("Work RAM", vec![DiffRun { at: 0x0FFC, len: 8 }])];
    phosphor_script::chunks::mask_dead_stack(&mut diffs, "Work RAM", WORK_RAM, STACK_FLOOR, sp);

    assert_eq!(
        diffs[0].runs,
        vec![DiffRun { at: 0x1000, len: 4 }],
        "the four bytes at and above sp survive"
    );
}

/// A run can straddle both ends of the window, and both outside halves are
/// live: the low half is below the stack's floor, the high half is above the
/// returned stack pointer.
#[test]
fn the_dead_stack_mask_keeps_both_halves_of_a_run_spanning_the_window() {
    let sp = WORK_RAM + 0x1000;
    let mut diffs = vec![diff_with(
        "Work RAM",
        vec![DiffRun {
            at: 0x0EFC,
            len: 0x108,
        }],
    )];
    phosphor_script::chunks::mask_dead_stack(&mut diffs, "Work RAM", WORK_RAM, STACK_FLOOR, sp);

    assert_eq!(
        diffs[0].runs,
        vec![
            DiffRun { at: 0x0EFC, len: 4 },
            DiffRun { at: 0x1000, len: 4 },
        ]
    );
}

#[test]
fn the_dead_stack_mask_removes_a_chunk_whose_every_run_was_dead() {
    let sp = WORK_RAM + 0x1000;
    let mut diffs = vec![
        diff_with(
            "Work RAM",
            vec![DiffRun {
                at: 0x0F00,
                len: 16,
            }],
        ),
        diff_with("Cartridge RAM", vec![DiffRun { at: 0x0010, len: 2 }]),
    ];
    phosphor_script::chunks::mask_dead_stack(&mut diffs, "Work RAM", WORK_RAM, STACK_FLOOR, sp);

    assert_eq!(
        names(&diffs),
        vec!["Cartridge RAM"],
        "work RAM was all dead"
    );
}

/// A stack pointer below the region, or a floor at or above it, masks nothing.
/// Silently emptying the report would read as "nothing differed", which is the
/// one answer a comparison must never give by accident.
#[test]
fn the_dead_stack_mask_masks_nothing_for_a_degenerate_window() {
    for (floor, sp) in [
        (STACK_FLOOR, WORK_RAM - 4),            // sp below the region
        (WORK_RAM + 0x1000, WORK_RAM + 0x1000), // empty window
        (WORK_RAM + 0x1800, WORK_RAM + 0x1000), // inverted
    ] {
        let mut diffs = vec![diff_with("Work RAM", vec![DiffRun { at: 0x10, len: 1 }])];
        phosphor_script::chunks::mask_dead_stack(&mut diffs, "Work RAM", WORK_RAM, floor, sp);
        assert_eq!(
            diffs.len(),
            1,
            "report preserved so the mistake is visible (floor {floor:#X}, sp {sp:#X})"
        );
    }
}
