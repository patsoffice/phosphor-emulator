//! Whether a restored machine resumes on the same cycle the snapshot was taken
//! on, which is the question `phosphor-emulator-ltu8` turns on.
//!
//! The CPU cores exclude their mid-instruction temporaries from the save format
//! (`#[save_skip]`), and the comment on the 68000's prefetch queue says why: "a
//! save state is taken at an instruction boundary." Saves are taken at *frame*
//! boundaries, and a frame boundary almost always cuts an instruction, so a
//! load restarts that instruction and every later cycle shifts.
//!
//! That leaves two ways to make a snapshot exact, at very different prices:
//! serialize the in-flight state, which is a large core change needing the CPU
//! validation and cross-validation runs behind it, or take saves only where
//! every CPU is already on an instruction boundary, which costs nothing in the
//! cores and only constrains *when* a caller may snapshot.
//!
//! This file measures which of those is needed, because the comment above is a
//! claim nobody had tested. It compares a restore against a machine that ran
//! straight through, which `machines/tests/save_state_tests.rs` deliberately
//! does not: that file compares restores against each other, so a deliberate
//! omission cancels out. Here the omission is the subject.

use phosphor_machines::registry;
use phosphor_script::{DebugSession, Snapshot};

const MACHINE: &str = "skyhook";
/// Frames run after the restore before comparing. More than one, so a
/// difference has somewhere to propagate rather than being absorbed.
const REPLAY: u64 = 2;

fn bare_session() -> DebugSession {
    let entry = registry::find(MACHINE).expect("skyhook is registered");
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
fn differing_fields(s: &mut DebugSession, a: &Snapshot, b: &Snapshot) -> Vec<String> {
    let map = s
        .mutate()
        .expect("unlocked")
        .chunk_map(a)
        .expect("chunk map");
    map.diff(a, b)
        .expect("comparable")
        .iter()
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

/// The bug as reported: a snapshot taken at a frame boundary does **not**
/// restore onto the cycle it came from.
///
/// Pinned as a failing property rather than left as prose, so that whoever
/// serializes the in-flight state has a test that turns green, and so that
/// nobody re-derives "snapshots are exact" from the fact that
/// `save_state_tests.rs` passes.
#[test]
fn a_frame_boundary_snapshot_does_not_resume_on_its_own_cycle() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(3).unwrap();

    let snapshot = s.snapshot().expect("snapshot");
    let (straight, restored) = restore_against_straight_run(&mut s, &snapshot);

    let fields = differing_fields(&mut s, &straight, &restored);
    assert!(
        !fields.is_empty(),
        "a frame-boundary snapshot restored exactly, which would mean ltu8 is \
         fixed: if the cores now serialize their in-flight state, delete this \
         test and keep the boundary one below"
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
fn a_boundary_snapshot_diverges_only_in_the_cpu_program_counter() {
    let mut s = bare_session();
    s.mutate().unwrap().run_frames(3).unwrap();
    let cycles = step_to_instruction_boundary(&mut s);

    let snapshot = s.snapshot().expect("snapshot");
    let (straight, restored) = restore_against_straight_run(&mut s, &snapshot);

    let fields = differing_fields(&mut s, &straight, &restored);
    assert_eq!(
        fields,
        vec!["System1.cpu (1 byte(s) at +0x49..1 byte(s))".to_string()],
        "a snapshot taken {cycles} cycle(s) into the frame, with CPU 0 on an \
         instruction boundary. Expected the known one-byte PC divergence; see \
         this test's doc comment for what each direction of failure means"
    );
}
