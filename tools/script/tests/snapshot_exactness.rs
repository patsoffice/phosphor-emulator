//! Whether a restored machine resumes on the same cycle the snapshot was taken
//! on, which is the question `phosphor-emulator-ltu8` turns on.
//!
//! The CPU cores used to exclude their mid-instruction state from the save
//! format (`#[save_skip]`), and the comment on the 68000's prefetch queue said
//! why: "a save state is taken at an instruction boundary." Saves are taken at
//! *frame* boundaries, and a frame boundary almost always cuts an instruction,
//! so a load restarted that instruction and every later cycle shifted.
//!
//! Measuring it answered it, and twice the measurement contradicted the comment
//! that justified the omission. The queue is **not** empty at an instruction
//! boundary, because the part prefetches during the current instruction, so
//! "take saves only at a boundary" could never have worked. The i8088's loader
//! carried the same kind of claim, that a partly loaded instruction can be
//! refetched "with no observable difference except the cycles spent", and the
//! cycles spent are the whole of what this file measures.
//!
//! Seven rounds over six cores took the registry from 26 of 57 machines
//! diverging to none. Every core now serializes what it is part way through, so
//! a restore resumes on the cycle its snapshot was taken on rather than a few
//! clocks behind it, including when the snapshot was taken mid-instruction.
//!
//! These tests compare a restore against a machine that ran straight through,
//! which `machines/tests/save_state_tests.rs` deliberately does not: that file
//! compares restores against each other, so an omission the save format makes
//! cancels out on both sides. Here the omission is the subject, which is why
//! this file found gaps that one could not, and why the i8088's went unnoticed
//! for as long as it did.

use phosphor_machines::registry;
use phosphor_script::{DebugSession, Snapshot};

const MACHINE: &str = "skyhook";
/// Frames run after the restore before comparing. More than one, so a
/// difference has somewhere to propagate rather than being absorbed.
const REPLAY: u64 = 2;

fn bare_session() -> DebugSession {
    session_for(MACHINE)
}

fn session_for(machine: &str) -> DebugSession {
    let entry = registry::find(machine).unwrap_or_else(|| panic!("{machine} is registered"));
    DebugSession::from_machine((entry.create_bare)())
}

/// Run `REPLAY` frames and return what the machine then says its state is.
fn run_and_capture(s: &mut DebugSession) -> Snapshot {
    s.mutate()
        .expect("unlocked")
        .run_frames(REPLAY)
        .expect("frames run");
    s.snapshot().expect("snapshot")
}

/// Which saved fields differ between two states, by the field that holds them.
///
/// The byte count alone cannot tell "the prefetch queue came back empty" from
/// "the whole CPU is in the wrong place", and those want different fixes, so a
/// failure here names the fields rather than counting bytes.
///
/// A length difference is reported rather than raised. Now that the cores
/// serialize their in-flight state, a CPU chunk is variable width: an enum
/// variant carrying a cycle counter costs more bytes than a resting one, so two
/// states of the same machine at the same frame can be different sizes. That
/// cannot happen unless a different variant is live in each, which is itself
/// the divergence this file is looking for, and the chunk map cannot align
/// offsets across it to say any more than that.
fn differing_fields(s: &mut DebugSession, a: &Snapshot, b: &Snapshot) -> Vec<String> {
    let map = s
        .mutate()
        .expect("unlocked")
        .chunk_map(a)
        .expect("chunk map");
    let Ok(diff) = map.diff(a, b) else {
        return vec![format!(
            "snapshot lengths differ ({} vs {} bytes), so a different enum variant is live \
             in each and the chunk map cannot align them",
            a.len(),
            b.len()
        )];
    };
    diff.iter()
        .map(|d| {
            let runs: Vec<String> = d
                .runs
                .iter()
                .map(|r| format!("+{:#X}..{} byte(s)", r.at, r.len))
                .collect();
            format!("{} ({} byte(s) at {})", d.path, d.bytes(), runs.join(", "))
        })
        .collect()
}

/// Step single cycles until CPU 0 reports an instruction boundary, and say how
/// many cycles that took. Gives up well before a frame, since a 68000
/// instruction is tens of cycles, not thousands.
fn step_to_instruction_boundary(s: &mut DebugSession) -> u64 {
    for n in 1..=4_096u64 {
        let mask = s.mutate().expect("unlocked").step().expect("a cycle");
        if mask & 1 != 0 {
            return n;
        }
    }
    panic!("CPU 0 reached no instruction boundary in 4096 cycles");
}

/// Step to a boundary and then one cycle past it, so the part is demonstrably
/// *inside* an instruction rather than between two.
///
/// A frame boundary lands wherever it lands, so a test that only snapshots
/// there cannot tell "mid-instruction saves are exact" from "that save
/// happened to fall on a boundary". This one leaves no doubt.
fn step_into_an_instruction(s: &mut DebugSession) {
    step_to_instruction_boundary(s);
    let mask = s.mutate().expect("unlocked").step().expect("a cycle");
    assert_eq!(
        mask & 1,
        0,
        "the cycle after a boundary ended another instruction, so this is still \
         a boundary and the test would prove nothing"
    );
}

/// Take a snapshot, then compare a restore of it against the machine that ran
/// straight on from the same point. Returns the two states.
fn restore_against_straight_run(s: &mut DebugSession, snapshot: &Snapshot) -> (Snapshot, Snapshot) {
    let straight = run_and_capture(s);
    s.mutate()
        .expect("unlocked")
        .restore(snapshot)
        .expect("restores");
    let restored = run_and_capture(s);
    (straight, restored)
}

/// A snapshot taken where a save is actually taken, at a frame boundary,
/// restores onto the cycle it came from.
///
/// This is the property `phosphor-emulator-ltu8` existed for. It failed until
/// the 68000 serialized its prefetch queue.
///
/// Swept over several frame counts rather than taken at one. A frame boundary
/// falls wherever the cycle count puts it, so whether the part is between two
/// instructions there depends on the instruction stream; one sample that came
/// back exact could be one boundary that happened to align. If some frames are
/// exact and others are not, this fails and names them, which is the finding
/// rather than a flake.
#[test]
fn a_frame_boundary_snapshot_resumes_on_its_own_cycle() {
    let mut diverged = Vec::new();
    for frames in [3u64, 4, 5, 7, 11, 17] {
        let mut s = bare_session();
        s.mutate().unwrap().run_frames(frames).unwrap();

        let snapshot = s.snapshot().expect("snapshot");
        let (straight, restored) = restore_against_straight_run(&mut s, &snapshot);

        let fields = differing_fields(&mut s, &straight, &restored);
        if !fields.is_empty() {
            diverged.push(format!("frame {frames}: {}", fields.join(", ")));
        }
    }
    assert!(
        diverged.is_empty(),
        "a frame-boundary snapshot has to restore exactly at every frame, not \
         only where the boundary happens to fall between instructions. \
         Diverged at {}",
        diverged.join("; ")
    );
}

/// Stepping to an instruction boundary first does **not** make a snapshot
/// exact, and the divergence is confined to the CPU's own program counter.
///
/// This is the measurement that decides how `ltu8` has to be fixed, so it is
/// pinned rather than left as prose. The issue offered two routes: serialize
/// the in-flight state, or take saves only where every CPU sits on an
/// instruction boundary. The second is the cheap one and it does not work.
///
/// **Why it cannot work.** The comment on the 68000's prefetch queue says the
/// queue need not be serialized because "a save state is taken at an
/// instruction boundary". The first half is now measured false even when the
/// second half is made true: a 68000 prefetches the next words *during* the
/// current instruction, so at a boundary the queue is full, not empty. A
/// restore brings it back empty, the refill costs bus cycles the original run
/// had already spent, and the two machines are a few clocks apart from there
/// on.
///
/// **What the gap is.** One byte, at `+0x49` in the CPU chunk, which is the low
/// byte of `pc`: version byte, `d[8]`, `a[8]`, `usp`, `ssp`, then `pc`. After
/// two frames the restored machine has executed slightly less and its PC is
/// behind. Nothing in RAM, video or the sound CPU differs, which is the useful
/// half of the finding: the damage is bounded to the core that skipped its
/// state.
///
/// This test therefore fails in two informative directions. If the cores learn
/// to serialize their in-flight state it goes red saying the bug is fixed, and
/// should then be inverted to assert exactness. If the divergence ever spreads
/// beyond `pc` it goes red saying the damage has widened, which is a different
/// and worse bug.
#[test]
fn a_snapshot_on_an_instruction_boundary_restores_exactly() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(3).unwrap();
    let cycles = step_to_instruction_boundary(&mut s);

    let snapshot = s.snapshot().expect("snapshot");
    let (straight, restored) = restore_against_straight_run(&mut s, &snapshot);

    let fields = differing_fields(&mut s, &straight, &restored);
    assert!(
        fields.is_empty(),
        "a snapshot taken {cycles} cycle(s) into the frame, with CPU 0 on an \
         instruction boundary, diverged in: {}",
        fields.join(", ")
    );
}

/// And the harder one: a snapshot taken part way **through** an instruction.
///
/// This test used to assert the opposite. When only the prefetch queue was
/// serialized, a load restarted the instruction in progress, and the test
/// pinned that gap rather than asserting it away, on the grounds that
/// serializing the rest would freeze the execution pipeline's internal
/// representation into the save format.
///
/// It does freeze it, and that turned out to be the right trade. The pipeline's
/// state is what the machine *is* part way through an instruction, so a format
/// that leaves it out cannot describe that moment; the cost is that moving a
/// field in the pipeline is now a `#[save_version]` bump, which is a cost worth
/// paying once rather than a reason to stay inexact. `foodfight` is what forced
/// the question: its frame boundary lands inside an instruction, so for that
/// board the "boundary" case and this one are the same case.
///
/// Keep it passing. It is the strongest of the three, since a snapshot at an
/// arbitrary cycle is what rewind and the `run_to_frame` cache actually take.
#[test]
fn a_mid_instruction_snapshot_restores_exactly() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(3).unwrap();
    step_into_an_instruction(&mut s);

    let snapshot = s.snapshot().expect("snapshot");
    let (straight, restored) = restore_against_straight_run(&mut s, &snapshot);

    let fields = differing_fields(&mut s, &straight, &restored);
    assert!(
        fields.is_empty(),
        "a snapshot taken part way through an instruction diverged in: {}",
        fields.join(", ")
    );
}

/// Every registered machine restores exactly from a frame-boundary snapshot.
///
/// This is `ltu8`'s "check the other CPU cores for the same assumption" turned
/// into something that keeps checking. A core that skips state carried across
/// an instruction is invisible to `machines/tests/save_state_tests.rs`, which
/// compares restores against each other, so without a sweep like this the next
/// such core is found by accident years later, which is how the i8088 was
/// found.
///
/// It started at 26 of 57 machines diverging and reached none, which is why the
/// expected list below is empty rather than absent: the list is the record of
/// what this cost, and an empty one is a claim worth being able to see break.
/// A core that regresses, or a new core that arrives with the same assumption,
/// puts its boards back on it.
#[test]
fn every_machine_is_surveyed_for_restore_exactness() {
    // Machines whose frame-boundary restore is known to diverge. Nothing, now.
    //
    // This was a per-CPU fault, not a per-machine one: a core that left state
    // carried across an instruction out of its save format put every board using
    // it here. Six cores were fixed, each removing every board that used it,
    // in this order: M68000 (prefetch queue only), M6502, Z80, M6800, M6809,
    // I8088, and finally the M68000 again for its execution pipeline, which is
    // what the last machine needed. Tracked as
    // phosphor-emulator-i8088-save-exactness-cjox.
    //
    // The last one is worth remembering for the shape of it. `foodfight` was
    // alone here after the i8088 went exact, not because its board is unusual
    // but because its frame boundary happens to land *inside* an instruction
    // where every other 68000 board's lands between two. One machine out of
    // thirteen on that core was enough to show the pipeline was still missing.
    const KNOWN: &[&str] = &[];

    let mut diverged: Vec<String> = Vec::new();
    for entry in registry::all() {
        let mut s = session_for(entry.name);
        if s.save_state().is_none() {
            continue;
        }
        s.mutate().expect("unlocked").run_frames(3).expect("frames");
        let Ok(snapshot) = s.snapshot() else { continue };
        let (straight, restored) = restore_against_straight_run(&mut s, &snapshot);
        let fields = differing_fields(&mut s, &straight, &restored);
        if !fields.is_empty() {
            // Printed as well as counted: the chunk that differs names the core
            // to fix next, which is the question this sweep gets asked. Run it
            // with --nocapture to read them.
            eprintln!("{}: {}", entry.name, fields.join(", "));
            diverged.push(entry.name.to_string());
        }
    }

    let expected: Vec<String> = KNOWN.iter().map(|m| m.to_string()).collect();
    assert_eq!(
        diverged, expected,
        "a machine's restore is no longer exact. Its core is skipping state \
         carried across an instruction, which is this file's whole subject: the \
         printed chunk above names the core. Every registered machine was exact \
         when this list was emptied, so this is a regression in a core or a new \
         core arriving with the same assumption, not a board's own fault"
    );
}

/// The I8088 board, which was this investigation's original subject, restores
/// exactly.
///
/// It is kept as its own test rather than left to the registry sweep because of
/// what it cost to get here and what it was like before. A restored Q*Bert used
/// to write a **different byte into battery-backed RAM** within two frames: the
/// main CPU diverged, the sound CPU followed it, and the drift escaped the CPUs
/// into NVRAM, so a player who loaded a save and played on was writing a
/// different high-score table than the run the save came from. That made it the
/// worst case found, and the reason to look at the other 56 machines at all.
///
/// Three rounds got it here, and the order is the lesson. The queue, its length
/// and `prefetch_ip` came first and stopped the escape into NVRAM;
/// `prefetch_ip` mattered most because it is the part's real instruction
/// pointer, with the architectural `ip` derived from it, so defaulting it to
/// zero pointed the bus unit at the bottom of the address space rather than
/// merely costing a refill. The loader and the execution unit came next. The
/// bus unit, T-state included, came last and closed it.
///
/// The old justification for skipping the loader is worth keeping in view,
/// because it reads as sound and is not: a partly loaded instruction can be
/// thrown away and refetched "with no observable difference except the cycles
/// spent", and the cycles spent are the whole of what this file measures.
#[test]
fn the_i8088_board_restores_exactly() {
    let mut s = session_for("qbert");
    s.mutate().unwrap().run_frames(3).unwrap();

    let snapshot = s.snapshot().expect("snapshot");
    let (straight, restored) = restore_against_straight_run(&mut s, &snapshot);
    let fields = differing_fields(&mut s, &straight, &restored);

    assert!(
        fields.is_empty(),
        "the i8088 board diverges again. If NVRAM is in this list the escape is \
         back and a loaded save writes a different high-score table: {}",
        fields.join(", ")
    );
}
