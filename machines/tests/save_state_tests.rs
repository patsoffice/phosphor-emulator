//! Save-state round-trip tests for every registered machine.
//!
//! # Why this is shaped the way it is
//!
//! The obvious round trip — save a machine, load into a fresh one, re-save,
//! compare bytes — cannot fail. Both sides sit at power-on defaults, so every
//! field that only diverges after execution serializes identically whether or
//! not `save_state` captured it. A device runtime counter missing from a
//! board's `Saveable` impl, which is the bug this file exists to catch, passes
//! that test on every machine.
//!
//! What replaces it is a differential test: **several instances with different
//! histories load the same snapshot, and must then behave identically.**
//!
//! ```text
//! origin : run WARMUP frames, snapshot
//! for each history in HISTORIES:
//!     fresh machine -> reset -> run `history` frames -> load snapshot
//!                   -> run REPLAY frames -> observe
//! assert every observation matches the first
//! ```
//!
//! Two properties make this bite where the old test could not:
//!
//! 1. **The instances have different pre-load histories.** Every field the
//!    snapshot fails to carry therefore holds a *different* value in each of
//!    them at the moment of the load. Freshly-constructed instances would agree
//!    on it by accident.
//! 2. **They replay frames before being observed.** An unsaved field that
//!    survived the load feeds the following frames' computation, so the
//!    divergence propagates outward into the picture, the sound, and the
//!    serialized state.
//!
//! Comparing restores against *each other*, rather than against the machine the
//! snapshot came from, is deliberate. The CPU cores exclude their
//! mid-instruction execution temporaries from the save format on purpose
//! (`#[save_skip]` in `Z80`, and the same elsewhere), so a machine restored from
//! a snapshot resumes at an instruction boundary while the machine it was saved
//! from does not. Every restore is on the same side of that, so a deliberate
//! omission cancels out while an accidental one still shows.
//!
//! The observation is the rendered frame and the emitted audio as well as the
//! snapshot bytes. The audio matters most: sound devices are where free-running
//! counters live, and a counter dropped from a `Saveable` impl also vanishes
//! from the snapshot bytes — so the snapshot cannot be the only witness.
//!
//! Everything is driven from `registry::all()` via `MachineEntry::create_bare`,
//! so a newly registered machine is covered without touching this file.
//!
//! # What blank ROMs can and cannot reach
//!
//! The CPU still runs and every video, audio and timer device still ticks, so
//! anything that free-runs — CPU registers, RAM, clock dividers, sound
//! oscillators, resampler phase — diverges between histories and is checked.
//! Dropping a sound device from a board's `Saveable` impl fails this file.
//!
//! What a blank ROM cannot reach is state only a *running game* writes: video
//! latches, bank registers, protection handshakes. Those stay at their
//! power-on value in every instance, so omitting them from the snapshot cannot
//! be detected here. `phosphor-harness` carries the ROM-gated counterpart,
//! which runs this same protocol on a machine that has really booted and does
//! see them.

use phosphor_core::core::machine::FrontendMachine;
use phosphor_machines::registry;

/// Frames the origin runs before snapshotting, so it is not captured at
/// power-on defaults.
const WARMUP: usize = 2;

/// Pre-load histories to compare. They must leave the machine in *different*
/// states — that is what gives an unsaved field a different value on each side.
/// Zero is the frontend's "start up and immediately load a save" path.
///
/// A machine fed a blank ROM often settles into a short limit cycle — Star Wars
/// and ESB alternate between two states once their 6809s have nowhere left to
/// go — so the gaps here are not round numbers.
/// `the_pre_load_histories_actually_differ` checks the choice still holds for
/// every machine.
const HISTORIES: [usize; 3] = [0, 3, 10];

/// Frames every instance replays after loading, giving any surviving difference
/// time to propagate into what we observe.
const REPLAY: usize = 4;

/// What a machine does after the load: what it draws, what it plays, and what
/// it says its state is.
struct Observation {
    frame: Vec<u8>,
    audio: Vec<i16>,
    state: Vec<u8>,
}

fn run(sys: &mut dyn FrontendMachine, frames: usize) {
    for _ in 0..frames {
        sys.run_frame();
    }
}

/// Consume everything the machine has queued for the speaker.
///
/// Called just before the load, so the replay that follows starts from an empty
/// queue on every instance. Pending output samples are emulator plumbing rather
/// than hardware state, and the frontend drains them every frame; without this
/// the histories would carry different backlogs into the comparison.
fn drain_audio(sys: &mut dyn FrontendMachine) {
    let mut chunk = vec![0i16; 4096];
    while sys.fill_audio(&mut chunk) != 0 {}
}

/// Build one instance, give it `history` frames of its own, load `snapshot`
/// into it, then replay and capture everything observable.
fn restore_and_observe(
    entry: &registry::MachineEntry,
    history: usize,
    snapshot: &[u8],
) -> Observation {
    let name = entry.name;
    let mut sys = (entry.create_bare)();
    sys.reset();
    run(&mut *sys, history);
    drain_audio(&mut *sys);
    sys.load_state(snapshot)
        .unwrap_or_else(|e| panic!("{name}: load_state after {history} frames failed: {e:?}"));

    let mut audio = Vec::new();
    let mut chunk = vec![0i16; 4096];
    for _ in 0..REPLAY {
        sys.run_frame();
        loop {
            let n = sys.fill_audio(&mut chunk);
            if n == 0 {
                break;
            }
            audio.extend_from_slice(&chunk[..n]);
        }
    }

    let (w, h) = sys.display_size();
    let mut frame = vec![0u8; (w as usize) * (h as usize) * 3];
    sys.render_frame(&mut frame);

    Observation {
        frame,
        audio,
        state: sys
            .save_state()
            .unwrap_or_else(|| panic!("{name}: save_state() returned None")),
    }
}

/// Compare two runs of values, reporting the first difference rather than
/// dumping both buffers.
fn assert_same<T: PartialEq + std::fmt::Debug>(
    machine: &str,
    what: &str,
    history: usize,
    a: &[T],
    b: &[T],
) {
    let context = format!(
        "the instance that ran {} frames before loading disagrees with the one \
         that ran {} frames. That is state the machine mutates while running \
         and its Saveable impl does not capture",
        HISTORIES[0], history
    );
    assert_eq!(
        a.len(),
        b.len(),
        "{machine}: {what} has a different length ({} vs {}) — {context}",
        a.len(),
        b.len()
    );
    if let Some(i) = (0..a.len()).find(|&i| a[i] != b[i]) {
        let differing = (0..a.len()).filter(|&i| a[i] != b[i]).count();
        panic!(
            "{machine}: {what} differs at index {i} ({:?} vs {:?}), {differing} \
             of {} — {context}.",
            a[i],
            b[i],
            a.len()
        );
    }
}

/// The load must carry everything the machine's later behavior depends on.
///
/// See the module docs for the protocol and why restores are compared against
/// each other.
#[test]
fn a_snapshot_determines_everything_that_follows_it() {
    for entry in registry::all() {
        let name = entry.name;

        let mut origin = (entry.create_bare)();
        origin.reset();
        run(&mut *origin, WARMUP);
        let snapshot = origin
            .save_state()
            .unwrap_or_else(|| panic!("{name}: save_state() returned None"));
        assert!(
            !snapshot.is_empty(),
            "{name}: save data should not be empty"
        );
        drop(origin);

        let baseline = restore_and_observe(entry, HISTORIES[0], &snapshot);
        for history in &HISTORIES[1..] {
            let other = restore_and_observe(entry, *history, &snapshot);
            assert_same(
                name,
                "audio output",
                *history,
                &baseline.audio,
                &other.audio,
            );
            assert_same(
                name,
                "rendered frame",
                *history,
                &baseline.frame,
                &other.frame,
            );
            assert_same(
                name,
                "machine state",
                *history,
                &baseline.state,
                &other.state,
            );
        }
    }
}

/// The histories the test relies on must actually diverge.
///
/// Without this the protocol above could quietly degenerate: if a machine were
/// in the same state after every history, the comparison would hold trivially.
/// Blank ROMs make this a live risk — several machines settle into a two-frame
/// limit cycle once their CPU has nowhere to go.
#[test]
fn the_pre_load_histories_actually_differ() {
    for entry in registry::all() {
        let mut states: Vec<(usize, Vec<u8>)> = Vec::new();
        for &history in &HISTORIES {
            let mut sys = (entry.create_bare)();
            sys.reset();
            run(&mut *sys, history);
            let state = sys
                .save_state()
                .unwrap_or_else(|| panic!("{}: save_state() returned None", entry.name));
            if let Some((other, _)) = states.iter().find(|(_, s)| *s == state) {
                panic!(
                    "{}: identical state after {other} and {history} frames, so \
                     the round-trip test above has nothing to detect for this \
                     pair — pick different frame counts",
                    entry.name
                );
            }
            states.push((history, state));
        }
    }
}

/// The header's machine id is what stops a save being loaded into the wrong
/// machine.
#[test]
fn corrupted_machine_ids_are_rejected() {
    for entry in registry::all() {
        let mut sys = (entry.create_bare)();
        let saved = sys
            .save_state()
            .unwrap_or_else(|| panic!("{}: save_state() returned None", entry.name));

        // Offset 12 lands inside the id string for every machine here.
        assert!(
            saved.len() > 12,
            "{}: save data is too short to hold a machine id",
            entry.name
        );
        let mut corrupted = saved.clone();
        corrupted[12] ^= 0xFF;
        assert!(
            sys.load_state(&corrupted).is_err(),
            "{}: accepted a save with a corrupted machine id",
            entry.name
        );
    }
}

/// A truncated file must be refused rather than partially applied.
#[test]
fn truncated_saves_are_rejected() {
    for entry in registry::all() {
        let mut sys = (entry.create_bare)();
        let saved = sys
            .save_state()
            .unwrap_or_else(|| panic!("{}: save_state() returned None", entry.name));
        let truncated = &saved[..8.min(saved.len())];
        assert!(
            sys.load_state(truncated).is_err(),
            "{}: accepted a save truncated to its header",
            entry.name
        );
    }
}

/// A snapshot taken on one revision refuses on another, since the game code
/// it resumes differs from the code in the booted ROMs. The same snapshot
/// still loads on its own revision.
///
/// ROM-less counterpart of the harness test of the same name, using blank
/// builds that carry their revision's identity without needing its ROMs.
#[test]
fn a_snapshot_from_one_revision_refuses_on_another() {
    use phosphor_core::core::save_state::SaveError;

    let mut checked = 0;
    for entry in registry::all() {
        if entry.revisions.len() < 2 {
            continue;
        }
        let mut first = (entry.create_bare_revision)(0);
        first.reset();
        let snapshot = first
            .save_state()
            .unwrap_or_else(|| panic!("{}: save_state() returned None", entry.name));

        let mut second = (entry.create_bare_revision)(1);
        second.reset();
        let err = match second.load_state(&snapshot) {
            Ok(()) => panic!(
                "{}: accepted a save from '{}' on '{}'",
                entry.name,
                entry.revisions[0].set(),
                entry.revisions[1].set()
            ),
            Err(e) => e,
        };
        assert!(
            matches!(err, SaveError::RevisionMismatch { .. }),
            "{}: unexpected error for a cross-revision load: {err}",
            entry.name
        );

        // Same revision still loads: a second instance, so no state lingers
        // from the save.
        let mut again = (entry.create_bare_revision)(0);
        again.reset();
        again
            .load_state(&snapshot)
            .unwrap_or_else(|e| panic!("{}: same-revision load failed: {e:?}", entry.name));
        checked += 1;
    }
    assert!(
        checked > 0,
        "no multi-revision machine found: this test would pass vacuously"
    );
}

/// Frames the size survey runs before its first measurement, to get the audio
/// resamplers up to their working depth.
const SIZE_WARMUP: usize = 30;

/// How many lengths the survey samples per machine, and how far apart, so the
/// band in [`drained_state_len`] is measured rather than sampled once.
const SIZE_SAMPLES: usize = 6;
const SIZE_SAMPLE_EVERY: usize = 10;

/// The most a machine's save-state length may vary across those samples.
///
/// Set from the measurement, with headroom: the widest band on the roster is
/// Gyruss at 180 bytes, which is five AY-8910s' worth of resampler jitter, and
/// every other machine is inside 40. This is an absolute bound rather than a
/// proportional one because the jitter comes from a fixed number of audio
/// parts, not from the size of the board's RAM: Road Runner is 165 times
/// Pac-Man's size and jitters less.
const MAX_SIZE_JITTER: usize = 512;

/// One machine's save-state length, with the speaker queue drained first.
///
/// **A save state is not a fixed size for a given machine.** It grows over the
/// first frames and then stops, and the growth is entirely in the audio
/// resamplers: on Time Pilot `Ay8910.channel_resamplers` goes from 1278 to 1314
/// bytes, on Q*Bert `VotraxSc01.resampler` from 422 to 434, and the board total
/// moves by exactly as much. A resampler fills to its working depth and stays
/// there, so the figure the survey wants is the settled one. 42 of 57 machines
/// differ from their size at reset; comparing two post-warmup measurements is
/// what distinguishes that from unbounded growth.
///
/// Draining first removes the other variable. Queued output samples are
/// serialized too, so the length also moves with the speaker backlog, which is
/// emulator plumbing the frontend empties every frame. Draining makes the two
/// measurements comparable by construction rather than by luck about where in
/// the audio cycle they land.
fn drained_state_len(sys: &mut dyn FrontendMachine, name: &str) -> usize {
    drain_audio(sys);
    sys.save_state()
        .unwrap_or_else(|| panic!("{name}: save_state() returned None"))
        .len()
}

/// Every machine's settled save-state size, and that it has in fact settled.
///
/// This is the survey the checkpoint-rewind ring's byte budget is set from
/// (`docs/designs/rewind.md`, `phosphor-emulator-rewind-jgqx.1`). The spread
/// across the roster is the whole argument for budgeting that ring in bytes
/// rather than in entries, and it is wide: a Williams board saves about 53 KB
/// and an Atari System 1 board about 1.06 MB, because the latter maps a 1 MB
/// cartridge-RAM window and the region is sized to it.
///
/// To read the table:
///
/// ```text
/// cargo test -p phosphor-machines --test save_state_tests sizes -- --nocapture
/// ```
///
/// A passing run prints nothing otherwise, which is the normal case.
///
/// **The property it pins** is that the length stays inside a narrow band:
/// [`MAX_SIZE_JITTER`] across [`SIZE_SAMPLES`] samples. See
/// [`drained_state_len`] for why there is a band at all. The survey reports the
/// largest sample, which is the conservative figure for a budget, and the band
/// width beside it.
///
/// The ring budgets by summing each checkpoint's own length, so jitter cannot
/// corrupt the accounting; what it would spoil is predicting the depth of
/// history from this survey, which is the one thing the survey exists to
/// supply. A failure here means a machine's length is moving by more than the
/// audio path can account for, which is a bug in whatever it serializes rather
/// than a number to re-derive from.
#[test]
fn save_state_sizes_are_surveyed_and_stay_in_band() {
    /// Denominator for the "checkpoints per budget" column. The ring's real
    /// budget is `phosphor-script`'s to define; this is only the arithmetic a
    /// reader of the table wants, against the figure `rewind.md` proposes.
    const PER: usize = 64 << 20;

    // (name, largest sample, band width)
    let mut sizes: Vec<(&str, usize, usize)> = Vec::new();

    for entry in registry::all() {
        let name = entry.name;
        let mut sys = (entry.create_bare)();
        sys.reset();
        run(&mut *sys, SIZE_WARMUP);
        let mut lens = Vec::with_capacity(SIZE_SAMPLES);
        for i in 0..SIZE_SAMPLES {
            if i > 0 {
                run(&mut *sys, SIZE_SAMPLE_EVERY);
            }
            lens.push(drained_state_len(&mut *sys, name));
        }
        let max = *lens.iter().max().expect("SIZE_SAMPLES > 0");
        let min = *lens.iter().min().expect("SIZE_SAMPLES > 0");
        sizes.push((name, max, max - min));
    }

    sizes.sort_by_key(|&(name, len, _)| (std::cmp::Reverse(len), name));
    let widest = sizes.iter().map(|(n, _, _)| n.len()).max().unwrap_or(0);
    eprintln!(
        "save-state size per machine, largest first ({} machines, largest of {SIZE_SAMPLES} \
         samples from frame {SIZE_WARMUP} to {}):",
        sizes.len(),
        SIZE_WARMUP + SIZE_SAMPLE_EVERY * (SIZE_SAMPLES - 1)
    );
    for (name, len, band) in &sizes {
        eprintln!(
            "  {name:<widest$}  {len:>9} bytes  {:>6} KB  {:>5} per 64 MB  band {band:>4}",
            len.div_ceil(1024),
            PER / len.max(&1)
        );
    }
    let (worst, worst_len, _) = sizes[0];
    let total: usize = sizes.iter().map(|(_, n, _)| n).sum();
    eprintln!(
        "largest: {worst} at {worst_len} bytes ({} KB), which is {} checkpoint(s) per 64 MB, \
         so {:.1} s of history at one every 30 frames of 60 Hz play",
        worst_len.div_ceil(1024),
        PER / worst_len.max(1),
        (PER / worst_len.max(1)) as f64 * 30.0 / 60.0
    );
    eprintln!(
        "smallest: {} at {} bytes; mean {} bytes; widest band {} bytes",
        sizes[sizes.len() - 1].0,
        sizes[sizes.len() - 1].1,
        total / sizes.len(),
        sizes.iter().map(|(_, _, b)| *b).max().unwrap_or(0)
    );

    let wild: Vec<String> = sizes
        .iter()
        .filter(|(_, _, band)| *band > MAX_SIZE_JITTER)
        .map(|(n, len, band)| format!("{n} varies by {band} around {len}"))
        .collect();
    assert!(
        wild.is_empty(),
        "save-state length varies by more than {MAX_SIZE_JITTER} bytes on {}: {}. The audio \
         resamplers account for a band of tens of bytes (see drained_state_len); this is \
         something else serializing a collection whose size follows the run, and the survey \
         above cannot say what such a machine costs a rewind ring",
        wild.len(),
        wild.join(", ")
    );
}

/// Guard against a vacuous suite: every test here iterates `registry::all()`.
#[test]
fn the_registry_is_not_empty() {
    assert!(
        registry::all().len() > 30,
        "registry has {} machines — the tests above iterate it, so they would \
         pass vacuously",
        registry::all().len()
    );
}
