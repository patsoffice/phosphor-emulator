//! Planted calls and the ABI register tiering, on a bare Skyhook build.
//!
//! The routines here are planted in work RAM rather than being the game's, but
//! they are entered exactly as the oracle enters a real one: a sentinel return
//! address at the stack, `sr` masked before the PC moves, and `run_until`
//! stopping on the sentinel having executed nothing there.
//!
//! The register tiering is the part worth shipping now rather than later. Of
//! the consumer's shims that take a slot, 1 of 22 passes a typed record
//! pointer; the other 21 still address fields the way the ROM does. So a suite
//! comparing D1, A0 and A1 will pass today, and that is the argument for
//! classifying them now: if the classification arrives after the first genuine
//! difference, it arrives into a suite that has been green on those registers
//! for its whole life, and the only available reading is "the mask needs
//! widening".

use phosphor_machines::registry;
use phosphor_script::chunks::{Classification, Comparability};
use phosphor_script::effects::{
    Comparison, RegisterComparison, RegisterRules, RegisterTier, Verdict, Witness,
    compare_registers,
};
use phosphor_script::{CallSpec, DebugSession};

const MACHINE: &str = "skyhook";
const WORK_RAM: u32 = 0x40_0000;
/// The consumer's stack: floor `$401C4C`, top `$401F00`.
const STACK_FLOOR: u32 = 0x40_1C4C;
const STACK_TOP: u32 = 0x40_1F00;
/// An address the planted routines never execute.
const SENTINEL: u32 = 0x40_1A00;

fn bare_session() -> DebugSession {
    let entry = registry::find(MACHINE).expect("skyhook is registered");
    let mut s = DebugSession::from_machine((entry.create_bare)());
    s.mutate().unwrap().run_frames(1).unwrap();
    s
}

/// Plant 68000 words at `addr`.
fn plant(s: &mut DebugSession, addr: u32, words: &[u16]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
    for (i, b) in bytes.iter().enumerate() {
        s.mutate().unwrap().poke(0, addr + i as u32, *b).unwrap();
    }
}

fn reg(s: &mut DebugSession, name: &str) -> u64 {
    s.regs(0)
        .into_iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no register {name}"))
        .1
}

/// `MOVEQ #42,D1 ; MOVEQ #7,D2 ; RTS`: a routine that returns properly, so the
/// sentinel is reached by an `rts` rather than by running off the end.
const RETURNS: [u16; 3] = [0x722A, 0x7407, 0x4E75];

#[test]
fn a_planted_call_runs_the_routine_and_returns_to_the_sentinel() {
    let mut s = bare_session();
    plant(&mut s, WORK_RAM, &RETURNS);

    let spec = CallSpec::new(0, WORK_RAM, STACK_TOP, SENTINEL);
    let outcome = s.mutate().unwrap().call(&spec).unwrap();

    assert_eq!(s.pc(0), Some(SENTINEL), "the rts reached the sentinel");
    assert_eq!(reg(&mut s, "D1"), 42, "the routine ran");
    assert_eq!(reg(&mut s, "D2"), 7);
    assert_eq!(outcome.frames_crossed, 0, "a leaf call stays in its frame");
    assert!(outcome.interrupts_masked);
}

/// Arguments go in as registers; the call owns the three it sets itself.
#[test]
fn a_planted_call_takes_its_arguments_and_refuses_the_reserved_registers() {
    let mut s = bare_session();
    // MOVE.L D3,D4 ; RTS
    plant(&mut s, WORK_RAM, &[0x2803, 0x4E75]);

    let spec = CallSpec::new(0, WORK_RAM, STACK_TOP, SENTINEL).with_reg("d3", 0xDEAD_BEEF);
    s.mutate().unwrap().call(&spec).unwrap();
    assert_eq!(reg(&mut s, "D4"), 0xDEAD_BEEF);

    for name in ["pc", "a7", "sr", "sp"] {
        let bad = CallSpec::new(0, WORK_RAM, STACK_TOP, SENTINEL).with_reg(name, 1);
        let err = s
            .mutate()
            .unwrap()
            .call(&bad)
            .expect_err("the call owns {name}");
        assert!(err.contains(name), "got {err:?}");
    }
}

/// A routine that never returns fails on the frame bound rather than hanging
/// the run.
#[test]
fn a_hung_call_fails_on_the_frame_bound() {
    let mut s = bare_session();
    plant(&mut s, WORK_RAM, &[0x60FE]); // BRA.S *

    let mut spec = CallSpec::new(0, WORK_RAM, STACK_TOP, SENTINEL);
    spec.max_frames = 1;
    spec.feed_watchdog = true;
    let err = s.mutate().unwrap().call(&spec).unwrap_err();
    assert!(
        err.contains("frame") || err.contains("watchdog"),
        "got {err:?}"
    );
}

/// The witness a row needs to tell a quiet window from a working one.
///
/// A routine whose stores are idempotent leaves state identical while doing
/// real work, so the write count is the only thing that separates "these runs
/// agree" from "nothing happened in either".
#[test]
fn a_call_reports_the_writes_it_made_when_the_trace_is_on() {
    let mut s = bare_session();
    // CLR.B (A0) ; CLR.B (A0) ; RTS -- two stores of a value already there.
    plant(&mut s, WORK_RAM, &[0x4210, 0x4210, 0x4E75]);

    let spec =
        CallSpec::new(0, WORK_RAM, STACK_TOP, SENTINEL).with_reg("a0", u64::from(WORK_RAM + 0x800));

    // Without the trace there is no witness, and the outcome says so rather
    // than reporting zero writes as though it had looked.
    let quiet = s.mutate().unwrap().call(&spec).unwrap();
    assert!(!quiet.traced);
    assert_eq!(quiet.witnessed(), Witness::None);

    s.mutate().unwrap().set_trace(true).unwrap();
    let watched = s.mutate().unwrap().call(&spec).unwrap();
    assert!(watched.traced);
    assert!(
        watched.writes.len() >= 2,
        "two idempotent stores should still be seen: {:?}",
        watched.writes.len()
    );
    assert!(matches!(watched.witnessed(), Witness::Writes(n) if n >= 2));

    // The point: the cells never changed, so a byte comparison would have
    // reported nothing at all for a call that did work.
    assert_eq!(s.read(0, WORK_RAM + 0x800), Some(0x00));
}

/// The trace is drained at entry, and the outcome says how much it dropped
/// rather than losing it quietly.
#[test]
fn a_call_reports_what_it_discarded_from_the_trace() {
    let mut s = bare_session();
    plant(&mut s, WORK_RAM, &RETURNS);
    s.mutate().unwrap().set_trace(true).unwrap();

    // Make some events that have nothing to do with the call.
    for i in 0..4u32 {
        s.mutate()
            .unwrap()
            .poke(0, WORK_RAM + 0x900 + i, 1)
            .unwrap();
    }

    let spec = CallSpec::new(0, WORK_RAM, STACK_TOP, SENTINEL);
    let outcome = s.mutate().unwrap().call(&spec).unwrap();
    assert!(
        outcome.discarded > 0,
        "the pre-existing events should be reported as discarded"
    );
}

// --- The ABI register tiering ----------------------------------------------

fn regs_of(pairs: &[(&str, u64)]) -> Vec<(String, u64)> {
    pairs.iter().map(|(n, v)| (n.to_string(), *v)).collect()
}

/// D2-D7 and A2-A6 are restored by the prologue's `movem.l`, so a difference
/// there is a real bug and must fail.
#[test]
fn a_callee_saved_register_difference_is_a_failure() {
    let rules = RegisterRules::m68k_compiled_c(false);
    let diffs = compare_registers(&RegisterComparison {
        rules: &rules,
        reference: &regs_of(&[("D2", 1), ("A3", 2)]),
        candidate: &regs_of(&[("D2", 99), ("A3", 2)]),
    });

    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].name, "D2");
    assert_eq!(diffs[0].tier, RegisterTier::MustMatch);
}

/// **The classification that exists to arrive before the first difference.**
/// D1, A0 and A1 are caller-saved scratch under the same convention that makes
/// D2-D7 comparable, so a difference is reported and labeled rather than
/// failing.
#[test]
fn scratch_register_differences_are_permitted_and_still_reported() {
    let rules = RegisterRules::m68k_compiled_c(false);
    let diffs = compare_registers(&RegisterComparison {
        rules: &rules,
        reference: &regs_of(&[("D1", 1), ("A0", 2), ("A1", 3)]),
        candidate: &regs_of(&[("D1", 9), ("A0", 8), ("A1", 7)]),
    });

    assert_eq!(diffs.len(), 3, "reported, not hidden");
    assert!(
        diffs.iter().all(|d| d.tier == RegisterTier::AbiPermitted),
        "and every one labeled permitted: {diffs:?}"
    );
}

/// `answer:` is the whole of the per-routine declaration: D0 must match for a
/// routine that returns something and is scratch for a void one.
#[test]
fn d0_follows_the_routines_answer_declaration() {
    let returning = RegisterRules::m68k_compiled_c(true);
    assert_eq!(returning.tier("D0"), RegisterTier::MustMatch);

    let void = RegisterRules::m68k_compiled_c(false);
    assert_eq!(void.tier("D0"), RegisterTier::AbiPermitted);
}

/// The PC differs by construction, because one side returns to a planted
/// sentinel. Comparing it would fail every call.
#[test]
fn the_pc_is_not_compared() {
    let rules = RegisterRules::m68k_compiled_c(true);
    assert_eq!(rules.tier("PC"), RegisterTier::NotCompared);

    let diffs = compare_registers(&RegisterComparison {
        rules: &rules,
        reference: &regs_of(&[("PC", 0x160F6)]),
        candidate: &regs_of(&[("PC", SENTINEL as u64)]),
    });
    assert!(diffs.is_empty(), "got {diffs:?}");
}

/// A register nobody classified is compared, so a core that gains one shows up
/// as something to look at rather than as silence.
#[test]
fn an_unclassified_register_is_compared_by_default() {
    let rules = RegisterRules::m68k_compiled_c(true);
    assert_eq!(rules.tier("VBR"), RegisterTier::MustMatch);
}

/// Permitted differences do not move the verdict; must-match ones do.
#[test]
fn only_must_match_register_differences_change_the_verdict() {
    let mut s = bare_session();
    let before = s.snapshot().unwrap();
    let map = s.mutate().unwrap().chunk_map(&before).unwrap();
    let regions = s.writable_regions(0);
    let rules = Classification::new()
        .with("Work RAM", Comparability::State)
        .with("System1.cpu", Comparability::ComparedElsewhere);
    let abi = RegisterRules::m68k_compiled_c(false);

    let permitted = Comparison {
        map: &map,
        regions: &regions,
        rules: &rules,
        correspondences: &[],
        registers: Some(RegisterComparison {
            rules: &abi,
            reference: &regs_of(&[("D1", 1)]),
            candidate: &regs_of(&[("D1", 2)]),
        }),
        witness: Witness::Writes(3),
    }
    .run(&before, &before, &before)
    .unwrap();
    assert_eq!(permitted.verdict(), Verdict::Agreed, "{permitted}");
    assert_eq!(permitted.register_permitted.len(), 1);
    assert!(permitted.to_string().contains("permitted by the ABI"));

    let failing = Comparison {
        map: &map,
        regions: &regions,
        rules: &rules,
        correspondences: &[],
        registers: Some(RegisterComparison {
            rules: &abi,
            reference: &regs_of(&[("D4", 1)]),
            candidate: &regs_of(&[("D4", 2)]),
        }),
        witness: Witness::Writes(3),
    }
    .run(&before, &before, &before)
    .unwrap();
    assert_eq!(failing.verdict(), Verdict::Differs, "{failing}");
    assert_eq!(failing.register_failures.len(), 1);
    assert!(failing.to_string().contains("the convention restores it"));
}

// --- The stack floor, with the consumer's own numbers ----------------------

/// The two regression cases the consumer named: with the stack floor at
/// `$401C4C`, a difference at `$401C4A` is live data and one at `$401C4E` is
/// dead frame.
///
/// Both sit within a few bytes of the boundary, which is the point: an
/// off-by-one in the mask would pass a test using addresses far from it.
#[test]
fn the_stack_floor_separates_the_two_addresses_either_side_of_it() {
    use phosphor_script::chunks::{ChunkDiff, DiffRun, mask_dead_stack};

    let offset_of = |addr: u32| (addr - WORK_RAM) as usize;
    let mut diffs = vec![ChunkDiff {
        path: "System1.board/AtariSystem1Board.map/Work RAM".to_string(),
        name: "Work RAM".to_string(),
        tag: 3,
        runs: vec![
            DiffRun {
                at: offset_of(0x40_1C4A),
                len: 1,
            },
            DiffRun {
                at: offset_of(0x40_1C4E),
                len: 1,
            },
        ],
    }];

    mask_dead_stack(&mut diffs, "Work RAM", WORK_RAM, STACK_FLOOR, STACK_TOP);

    assert_eq!(
        diffs[0].runs,
        vec![DiffRun {
            at: offset_of(0x40_1C4A),
            len: 1
        }],
        "$401C4A is below the floor and so is live data; $401C4E is dead frame"
    );
}
