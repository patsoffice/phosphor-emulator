//! Whether a restored machine resumes on the same cycle the snapshot was taken
//! on, which is the question `phosphor-emulator-ltu8` turns on.
//!
//! The CPU cores exclude their mid-instruction temporaries from the save format
//! (`#[save_skip]`), and the comment on the 68000's prefetch queue says why: "a
//! save state is taken at an instruction boundary." Saves are taken at *frame*
//! boundaries, and a frame boundary almost always cuts an instruction, so a
//! load restarts that instruction and every later cycle shifts.
//!
//! Measuring that turned out to answer it. The queue is **not** empty at an
//! instruction boundary, because the part prefetches the next words during the
//! current instruction, so "take saves only at a boundary" could never have
//! worked. What did work was serializing the queue and its length: two fields,
//! no change to the execution pipeline, and the whole divergence went away.
//! The 68000 is exact on a frame boundary now, which is where saves are
//! actually taken.
//!
//! These tests compare a restore against a machine that ran straight through,
//! which `machines/tests/save_state_tests.rs` deliberately does not: that file
//! compares restores against each other, so an omission the save format makes
//! cancels out on both sides. Here the omission is the subject, which is why
//! this file found a gap that one could not and why the i8088 case below went
//! unnoticed for as long as it did.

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

/// And the one the fix does **not** claim: a snapshot taken part way through an
/// instruction.
///
/// The queue is serialized now; the rest of the part's in-flight state is not,
/// and a load still restarts the instruction in progress. `state`, `opcode`,
/// the pending bus-cycle list, the replay log and the per-instruction counters
/// are all still `#[save_skip]`, and serializing them would freeze the
/// execution pipeline's internal representation into the save format.
///
/// So this test records where the remaining gap is rather than asserting it
/// away. If it starts passing, the pipeline became insensitive to that state
/// or somebody serialized it; either way come and read this comment, because
/// the sibling tests above would then be the only ones carrying the property
/// and this one should be inverted or deleted.
#[test]
fn a_mid_instruction_snapshot_still_restarts_the_instruction() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(3).unwrap();
    step_into_an_instruction(&mut s);

    let snapshot = s.snapshot().expect("snapshot");
    let (straight, restored) = restore_against_straight_run(&mut s, &snapshot);

    let fields = differing_fields(&mut s, &straight, &restored);
    assert!(
        !fields.is_empty(),
        "a mid-instruction snapshot restored exactly, which the fix does not \
         claim: read this test's doc comment before taking it as a win"
    );
}

/// Which registered machines restore exactly from a frame-boundary snapshot,
/// and which do not.
///
/// This is `ltu8`'s "check the other CPU cores for the same assumption" turned
/// into something that keeps checking. A core that skips state carried across
/// an instruction is invisible to `machines/tests/save_state_tests.rs`, which
/// compares restores against each other, so without a sweep like this the next
/// such core is found by accident years later, which is how the i8088 was
/// found.
///
/// The expected list is spelled out rather than derived. Fixing a core makes
/// this fail, which is the point: come and delete its row, and say in the
/// commit which core got exact.
#[test]
fn every_machine_is_surveyed_for_restore_exactness() {
    // Machines whose frame-boundary restore is known to diverge. Everything
    // else in the registry must come back exact.
    //
    // This is a per-CPU fault, not a per-machine one: a core that leaves state
    // carried across an instruction out of its save format puts every board
    // using it here. The list started at 26 of 57 and is down to this one as the
    // M68000, M6502, Z80, M6800, M6809 and I8088 were fixed, each removing every
    // board that used it. Tracked as
    // phosphor-emulator-i8088-save-exactness-cjox.
    //
    // `foodfight` is a 68000 board whose frame boundary lands *inside* an
    // instruction, which the 68000 fix deliberately does not cover: it
    // serialized the prefetch queue, not the execution pipeline. Its offsets are
    // the 68000's `pc`, the same byte `ltu8` was about. Every other 68000 board
    // is exact because its boundary falls between instructions, so this is the
    // one machine that needs the pipeline itself, as the i8088 did.
    const KNOWN: &[&str] = &["foodfight"];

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
        "the set of machines whose restore is inexact has changed. A machine \
         that left the list got fixed, so delete its row and say in the commit \
         which core got exact. A machine that joined it has a core skipping \
         state carried across an instruction, which is this file's whole \
         subject, and a new board inherits its core's place here"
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
