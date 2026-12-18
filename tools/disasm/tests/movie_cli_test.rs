//! End-to-end tests for the movie subcommands, driving the real `disasm`
//! binary.
//!
//! These invoke the compiled CLI rather than calling into its functions, because
//! the thing worth pinning is the *command surface*: that `movie info` works
//! with no ROM set at all, that `movie check` prints a hash comparable with
//! `frames.toml`, and that a malformed movie fails with a readable message
//! instead of a panic.
//!
//! `movie info` needs neither ROMs nor a machine, so its tests run everywhere.
//! `replay` and `movie check` boot a machine and are ROM-gated with the usual
//! convention.

use std::path::{Path, PathBuf};
use std::process::Command;

use phosphor_harness::movie::{MovieHeader, MovieRecorder, rom_digest};
use phosphor_harness::{Harness, Movie, load_rom_set, roms_dir};
use phosphor_machines::registry;

/// The compiled binary under test, provided by cargo to integration tests.
const DISASM: &str = env!("CARGO_BIN_EXE_disasm");

/// A per-process scratch directory, so concurrent test binaries do not collide.
fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("phosphor-movie-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

/// Write a movie fixture into the scratch directory, under a name unique to
/// the calling test.
///
/// The per-test prefix is the fix for a real race rather than tidiness. The
/// scratch directory is shared and cargo runs a binary's tests concurrently, so
/// a fixture name used by more than one test is written and read by several
/// threads at once: the loser reads a file the winner is part way through
/// rewriting. Eight tests share `record_against_roms` and so shared one
/// `booted.phmi`, which is what made this file fail in a whole-suite run and
/// pass when the failing test was run on its own.
///
/// Prefixing here rather than at each call site so a helper added later cannot
/// reintroduce it.
fn write_movie(name: &str, movie: &Movie) -> PathBuf {
    let thread = std::thread::current();
    let owner: String = thread
        .name()
        .unwrap_or("unnamed")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let path = scratch().join(format!("{owner}-{name}"));
    std::fs::write(&path, movie.encode()).expect("write movie");
    path
}

struct Output {
    stdout: String,
    stderr: String,
    ok: bool,
}

fn disasm(args: &[&str]) -> Output {
    let out = Command::new(DISASM)
        .args(args)
        .output()
        .expect("run disasm");
    Output {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        ok: out.status.success(),
    }
}

/// A movie that needs no machine to exist — enough to exercise `movie info`.
fn synthetic_movie() -> Movie {
    let mut rec = MovieRecorder::new(
        "mrdo",
        "mrdo",
        [0x5A; 32],
        &[],
        vec![0x3F, 0x00],
        Some(vec![1, 2, 3]),
    );
    rec.push_marker("start of the interesting bit");
    rec.advance_frame();
    rec.push_release_all();
    rec.push_dip(0, 0x41);
    rec.advance_frame();
    rec.advance_frame();
    rec.finish()
}

// ---------------------------------------------------------------------------
// movie info — no ROMs, no machine
// ---------------------------------------------------------------------------

#[test]
fn movie_info_describes_a_movie_without_a_rom_set() {
    let path = write_movie("info.phmi", &synthetic_movie());
    let out = disasm(&["movie", "info", path.to_str().unwrap()]);
    assert!(out.ok, "movie info failed: {}{}", out.stdout, out.stderr);

    for expected in [
        "machine:     mrdo",
        "rom set:     mrdo",
        "frames:      3",
        "0x3f",
        "3 bytes",
        "release-all",
        "start of the interesting bit",
    ] {
        assert!(
            out.stdout.contains(expected),
            "movie info output missing {expected:?}:\n{}",
            out.stdout
        );
    }
}

#[test]
fn movie_info_reports_a_corrupt_file_readably() {
    let mut bytes = synthetic_movie().encode();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xFF;
    let path = scratch().join("corrupt.phmi");
    std::fs::write(&path, &bytes).expect("write");

    let out = disasm(&["movie", "info", path.to_str().unwrap()]);
    assert!(!out.ok, "a corrupt movie must not succeed");
    assert!(
        out.stderr.contains("digest does not match"),
        "expected a readable digest error, got: {}{}",
        out.stdout,
        out.stderr
    );
}

#[test]
fn movie_info_reports_a_missing_file_readably() {
    let out = disasm(&["movie", "info", "/nonexistent/nope.phmi"]);
    assert!(!out.ok);
    assert!(
        out.stderr.contains("reading movie"),
        "expected a readable read error, got: {}{}",
        out.stdout,
        out.stderr
    );
}

#[test]
fn movie_retarget_renames_the_machine_and_keeps_the_records() {
    let path = write_movie("retarget-in.phmi", &synthetic_movie());
    let out_path = scratch().join("retarget-out.phmi");

    let out = disasm(&[
        "movie",
        "retarget",
        path.to_str().unwrap(),
        "--machine",
        "spaceduel",
        "--out",
        out_path.to_str().unwrap(),
    ]);
    assert!(
        out.ok,
        "movie retarget failed: {}{}",
        out.stdout, out.stderr
    );
    assert!(
        out.stdout.contains("retargeted mrdo -> spaceduel"),
        "expected a rename summary, got:\n{}",
        out.stdout
    );

    // The output is a decodable movie for the new machine with the same
    // records: same frame span, same marker, same DIP bytes.
    let info = disasm(&["movie", "info", out_path.to_str().unwrap()]);
    assert!(
        info.ok,
        "retargeted movie failed info: {}{}",
        info.stdout, info.stderr
    );
    for expected in [
        "machine:     spaceduel",
        "frames:      3",
        "0x3f",
        "start of the interesting bit",
    ] {
        assert!(
            info.stdout.contains(expected),
            "retargeted movie info missing {expected:?}:\n{}",
            info.stdout
        );
    }
}

#[test]
fn movie_retarget_rejects_an_unknown_target_machine() {
    let path = write_movie("retarget-typo.phmi", &synthetic_movie());
    let out_path = scratch().join("retarget-typo-out.phmi");

    let out = disasm(&[
        "movie",
        "retarget",
        path.to_str().unwrap(),
        "--machine",
        "mrdo_typo",
        "--out",
        out_path.to_str().unwrap(),
    ]);
    assert!(!out.ok, "retargeting to a typo must not succeed");
    assert!(
        out.stderr.contains("unknown machine 'mrdo_typo'"),
        "expected an unknown-machine error, got: {}{}",
        out.stdout,
        out.stderr
    );
    assert!(
        !out_path.exists(),
        "a rejected retarget must not write its output"
    );
}

// ---------------------------------------------------------------------------
// replay / movie check — ROM-gated
// ---------------------------------------------------------------------------

/// Record a short real session and return the movie plus where it was written.
fn record_against_roms(dir: &Path) -> Option<(String, PathBuf)> {
    let all = registry::all();
    let entry = all.iter().find(|e| {
        e.archive_names()
            .iter()
            .any(|n| dir.join(format!("{n}.zip")).exists())
    })?;

    let roms = dir.to_str().unwrap();
    let set = load_rom_set(roms, &entry.archive_names()).ok()?;
    let digest = rom_digest(&set);

    let mut h = Harness::build(entry.name, roms, None, None, None, &[], &[]).ok()?;
    let set = h.rom_source().expect("build records its source").set();
    let controls = h.machine().input_controls();
    let dip: Vec<u8> = (0..h.machine().dip_banks().len())
        .map(|b| h.machine().dip_bank_value(b))
        .collect();
    let mut rec = MovieRecorder::new(entry.name, set, digest, controls, dip, None);

    // A short, entirely unremarkable session: the point is that replay
    // reproduces it, not that it reaches anything in particular.
    for frame in 0..30 {
        if frame == 10
            && let Some(c) = controls.iter().find(|c| c.stable_name == "coin")
        {
            let e = phosphor_core::core::machine::InputEvent::Button {
                id: c.id,
                pressed: true,
            };
            rec.push_event(e);
            h.machine_mut().handle_input(e);
        }
        h.run_frame();
        rec.advance_frame();
    }
    let movie = rec.finish();
    Some((entry.name.to_string(), write_movie("booted.phmi", &movie)))
}

#[test]
fn movie_check_prints_a_frame_hash_comparable_with_frames_toml() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let Some((machine, path)) = record_against_roms(&dir) else {
        eprintln!("skipping: the ROM directory supplies no registered machine");
        return;
    };

    let out = disasm(&[
        "movie",
        "check",
        path.to_str().unwrap(),
        dir.to_str().unwrap(),
    ]);
    assert!(out.ok, "movie check failed: {}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(&machine), "output:\n{}", out.stdout);
    assert!(
        out.stdout.contains("frame:   sha256:"),
        "expected a frames.toml-shaped hash, got:\n{}",
        out.stdout
    );

    // Deterministic: the same movie checked twice prints the same hash.
    let again = disasm(&[
        "movie",
        "check",
        path.to_str().unwrap(),
        dir.to_str().unwrap(),
    ]);
    assert_eq!(out.stdout, again.stdout, "movie check is not deterministic");
}

#[test]
fn replay_writes_a_png_of_the_frame_it_reaches() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let Some((_, path)) = record_against_roms(&dir) else {
        eprintln!("skipping: the ROM directory supplies no registered machine");
        return;
    };

    let png = scratch().join("replay.png");
    let out = disasm(&[
        "replay",
        "--movie",
        path.to_str().unwrap(),
        "-o",
        png.to_str().unwrap(),
        dir.to_str().unwrap(),
    ]);
    assert!(out.ok, "replay failed: {}{}", out.stdout, out.stderr);
    assert!(png.exists(), "replay did not write {}", png.display());
    assert!(
        std::fs::metadata(&png).unwrap().len() > 0,
        "replay wrote an empty PNG"
    );
}

#[test]
fn replay_refuses_a_movie_recorded_against_other_roms() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let all = registry::all();
    let Some(entry) = all.iter().find(|e| {
        e.archive_names()
            .iter()
            .any(|n| dir.join(format!("{n}.zip")).exists())
    }) else {
        eprintln!("skipping: the ROM directory supplies no registered machine");
        return;
    };

    let movie = Movie {
        header: MovieHeader {
            machine: entry.name.to_string(),
            rom_set: String::new(),
            rom_digest: [0xEE; 32],
            controls: Vec::new(),
            dip: Vec::new(),
            nvram: None,
            host_sample_rate: 44_100,
            frames: 1,
        },
        records: Vec::new(),
    };
    let path = write_movie("wrongroms.phmi", &movie);

    let out = disasm(&[
        "movie",
        "check",
        path.to_str().unwrap(),
        dir.to_str().unwrap(),
    ]);
    assert!(!out.ok, "a mismatched ROM digest must not succeed");
    assert!(
        out.stderr.contains("different ROM set"),
        "expected a ROM mismatch error, got: {}{}",
        out.stdout,
        out.stderr
    );
}

// ---------------------------------------------------------------------------
// --no-verify: modified ROMs and cross-dump movies
// ---------------------------------------------------------------------------

/// A movie for the first found machine with a foreign digest and no records:
/// strict replay refuses it at the digest, lenient replay binds vacuously
/// and runs the (empty) span.
fn foreign_movie(dir: &Path) -> Option<(String, PathBuf)> {
    let all = registry::all();
    let entry = all.iter().find(|e| {
        e.archive_names()
            .iter()
            .any(|n| dir.join(format!("{n}.zip")).exists())
    })?;
    let movie = Movie {
        header: MovieHeader {
            machine: entry.name.to_string(),
            rom_set: String::new(),
            rom_digest: [0xEE; 32],
            controls: Vec::new(),
            dip: Vec::new(),
            nvram: None,
            host_sample_rate: 44_100,
            frames: 1,
        },
        records: Vec::new(),
    };
    Some((entry.name.to_string(), write_movie("foreign.phmi", &movie)))
}

#[test]
fn replay_no_verify_runs_a_movie_from_another_dump() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let Some((machine, path)) = foreign_movie(&dir) else {
        eprintln!("skipping: the ROM directory supplies no registered machine");
        return;
    };

    let png = scratch().join("replay-lenient.png");
    let out = disasm(&[
        "replay",
        "--movie",
        path.to_str().unwrap(),
        "-o",
        png.to_str().unwrap(),
        "--no-verify",
        dir.to_str().unwrap(),
    ]);
    assert!(
        out.ok,
        "lenient replay failed for {machine}: {}{}",
        out.stdout, out.stderr
    );
    assert!(png.exists(), "replay did not write {}", png.display());
}

#[test]
fn movie_check_no_verify_hashes_a_movie_from_another_dump() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let Some((_, path)) = foreign_movie(&dir) else {
        eprintln!("skipping: the ROM directory supplies no registered machine");
        return;
    };

    let out = disasm(&[
        "movie",
        "check",
        path.to_str().unwrap(),
        dir.to_str().unwrap(),
        "--no-verify",
    ]);
    assert!(
        out.ok,
        "lenient movie check failed: {}{}",
        out.stdout, out.stderr
    );
    assert!(
        out.stdout.contains("frame:   sha256:"),
        "expected a frames.toml-shaped hash, got:\n{}",
        out.stdout
    );
}

/// Unzip the first found set, flip one byte of its first member, and boot
/// the modified dump: strict `frameshot` fails the checksum, `--no-verify`
/// boots and captures.
#[test]
fn frameshot_no_verify_boots_modified_roms() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let all = registry::all();
    let Some(entry) = all.iter().find(|e| {
        e.archive_names()
            .iter()
            .any(|n| dir.join(format!("{n}.zip")).exists())
    }) else {
        eprintln!("skipping: the ROM directory supplies no registered machine");
        return;
    };

    let archive_names = entry.archive_names();
    let zip_name = archive_names
        .iter()
        .find(|n| dir.join(format!("{n}.zip")).exists())
        .unwrap();
    let modified = scratch().join("modified");
    std::fs::create_dir_all(&modified).expect("scratch dir");
    let file = std::fs::File::open(dir.join(format!("{zip_name}.zip"))).expect("zip");
    let mut zip = zip::ZipArchive::new(file).expect("zip opens");
    let mut flipped = 0;
    for i in 0..zip.len() {
        let mut member = zip.by_index(i).expect("member");
        let out_path = modified.join(member.enclosed_name().expect("safe member name"));
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent).expect("member dir");
        }
        let mut bytes = Vec::new();
        std::io::copy(&mut member, &mut bytes).expect("read member");
        if !bytes.is_empty() {
            // Flip a byte in every member: any verified chip then fails the
            // strict checksum, while sizes (still enforced under --no-verify)
            // are untouched.
            bytes[0] ^= 0xFF;
            flipped += 1;
        }
        std::fs::write(&out_path, &bytes).expect("write member");
    }
    assert!(flipped > 0, "the archive has no content to modify");

    let strict_png = scratch().join("strict.png");
    let strict = disasm(&[
        "frameshot",
        "--machine",
        entry.name,
        "--frames",
        "1",
        "-o",
        strict_png.to_str().unwrap(),
        modified.to_str().unwrap(),
    ]);
    assert!(!strict.ok, "a modified dump must fail strict verification");
    assert!(
        strict.stderr.contains("CRC32"),
        "expected a checksum error, got: {}{}",
        strict.stdout,
        strict.stderr
    );

    let png = scratch().join("lenient.png");
    let out = disasm(&[
        "frameshot",
        "--machine",
        entry.name,
        "--frames",
        "1",
        "-o",
        png.to_str().unwrap(),
        "--no-verify",
        modified.to_str().unwrap(),
    ]);
    assert!(
        out.ok,
        "lenient frameshot failed for {}: {}{}",
        entry.name, out.stdout, out.stderr
    );
    assert!(png.exists(), "frameshot did not write {}", png.display());
}

// ---------------------------------------------------------------------------
// Audio capture length
// ---------------------------------------------------------------------------

/// Parse the `audio: N samples @ R Hz` line the capture subcommands print.
fn reported_samples(stdout: &str) -> usize {
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("audio: ")?.split(" samples").next())
        .unwrap_or_else(|| panic!("no audio line in:\n{stdout}"))
        .parse()
        .expect("sample count")
}

/// `SampleRing` tops out here and then drops its *oldest* samples. A capture
/// that only drained after its frame loop returned exactly this number and
/// silently discarded the rest of the run — about three seconds of a fifty-second
/// capture. Both `frameshot --audio-out` and `replay --audio-out` now drain per
/// frame, so a run longer than the ceiling must exceed it by a wide margin.
const RING_CEILING: usize = 131_072;

/// 600 frames is ~10 s, so ~440k samples at 44.1 kHz — comfortably above the
/// ceiling. The assertion is deliberately loose on the upper side, since frame
/// rates are not exactly 60 Hz, and tight on the lower: anything near the
/// ceiling means the tail bug is back.
#[test]
fn frameshot_audio_covers_the_whole_run_not_just_the_tail() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let all = registry::all();
    let Some(entry) = all.iter().find(|e| {
        e.archive_names()
            .iter()
            .any(|n| dir.join(format!("{n}.zip")).exists())
    }) else {
        eprintln!("skipping: the ROM directory supplies no registered machine");
        return;
    };

    let wav = scratch().join("frameshot.wav");
    let png = scratch().join("frameshot.png");
    let out = disasm(&[
        "frameshot",
        "--machine",
        entry.name,
        "--frames",
        "600",
        "--audio-out",
        wav.to_str().unwrap(),
        "-o",
        png.to_str().unwrap(),
        dir.to_str().unwrap(),
    ]);
    assert!(out.ok, "frameshot failed: {}{}", out.stdout, out.stderr);

    let n = reported_samples(&out.stdout);
    assert!(
        n > RING_CEILING * 2,
        "{}: captured {n} samples for a 600-frame run — at or near the {RING_CEILING} \
         ring ceiling, so the run is being truncated to its tail again",
        entry.name
    );
    assert!(wav.exists(), "no WAV written");
}

#[test]
fn replay_audio_covers_the_whole_run() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let Some((_, path)) = record_against_roms(&dir) else {
        eprintln!("skipping: the ROM directory supplies no registered machine");
        return;
    };

    // The recorded movie is short, so run past its span — replay continues with
    // no further input, which is exactly the "watch what it settles into" case.
    let wav = scratch().join("replay.wav");
    let png = scratch().join("replay_audio.png");
    let out = disasm(&[
        "replay",
        "--movie",
        path.to_str().unwrap(),
        "--frames",
        "600",
        "--audio-out",
        wav.to_str().unwrap(),
        "-o",
        png.to_str().unwrap(),
        dir.to_str().unwrap(),
    ]);
    assert!(out.ok, "replay failed: {}{}", out.stdout, out.stderr);

    let n = reported_samples(&out.stdout);
    assert!(
        n > RING_CEILING * 2,
        "replay captured {n} samples for a 600-frame run — at or near the \
         {RING_CEILING} ring ceiling, so the run is being truncated to its tail"
    );
    assert!(wav.exists(), "no WAV written");
}

// ---------------------------------------------------------------------------
// profile, ROM-gated
// ---------------------------------------------------------------------------

/// Run `profile` on a short recorded session and parse its JSON report.
fn profile_report(movie: &Path, dir: &Path, extra: &[&str]) -> serde_json::Value {
    let mut args = vec![
        "profile",
        "--movie",
        movie.to_str().unwrap(),
        "--frames",
        "30",
        dir.to_str().unwrap(),
    ];
    args.extend(extra);
    let out = disasm(&args);
    assert!(out.ok, "profile failed: {}{}", out.stdout, out.stderr);
    serde_json::from_str(&out.stdout).expect("profile prints a JSON report")
}

#[test]
fn profile_reports_routines_and_is_deterministic() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let Some((_, path)) = record_against_roms(&dir) else {
        eprintln!("skipping: the ROM directory supplies no registered machine");
        return;
    };

    let report = profile_report(&path, &dir, &[]);
    assert_eq!(report["frames"], 30);
    let routines = report["routines"]
        .as_array()
        .expect("report has a routines array");
    assert!(!routines.is_empty(), "a 30-frame run books no routine");
    let total = report["cycles"].as_u64().expect("report has a cycle total");
    assert!(total > 0, "a 30-frame run books no cycles");
    // Self-consistency: the run is one root span, so some routine's
    // inclusive time equals the booked total exactly.
    assert!(
        routines
            .iter()
            .any(|r| r["total_cycles"].as_u64() == Some(total)),
        "no routine spans the run"
    );

    // Determinism: the same movie profiled twice prints the same report.
    let again = profile_report(&path, &dir, &[]);
    assert_eq!(report, again, "profile is not deterministic across runs");
}

#[test]
fn profile_from_frame_seeks_before_observing() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let Some((_, path)) = record_against_roms(&dir) else {
        eprintln!("skipping: the ROM directory supplies no registered machine");
        return;
    };

    let report = profile_report(&path, &dir, &["--from-frame", "10"]);
    assert_eq!(report["from_frame"], 10);
    assert_eq!(report["frames"], 30);
}

#[test]
fn profile_rejects_a_bad_symbols_path() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let Some((_, path)) = record_against_roms(&dir) else {
        eprintln!("skipping: the ROM directory supplies no registered machine");
        return;
    };

    let out = disasm(&[
        "profile",
        "--movie",
        path.to_str().unwrap(),
        "--frames",
        "30",
        "--symbols",
        "/nonexistent/game.elf",
        dir.to_str().unwrap(),
    ]);
    assert!(!out.ok, "a bad symbols path should fail");
    assert!(
        out.stderr.contains("reading symbols"),
        "expected a symbols error, got:\n{}",
        out.stderr
    );
}

// ---------------------------------------------------------------------------
// trace --movie: watch a recorded session
// ---------------------------------------------------------------------------

/// A movie for a machine that does not exist: booting it must fail at the
/// registry lookup, before any ROM is touched, which is what makes these
/// tests ROM-free.
fn unbootable_movie() -> PathBuf {
    let mut movie = synthetic_movie();
    movie.header.machine = "trace_no_such_machine".to_string();
    write_movie("unbootable.phmi", &movie)
}

#[test]
fn trace_movie_boots_the_movies_machine_without_a_machine_flag() {
    let path = unbootable_movie();
    let out = disasm(&[
        "trace",
        "--movie",
        path.to_str().unwrap(),
        "--watch",
        "0:0x0:w",
        ".",
    ]);
    assert!(!out.ok, "an unknown machine must not boot");
    assert!(
        out.stderr
            .contains("movie names unknown machine 'trace_no_such_machine'"),
        "the movie should supply the machine, got:\n{}{}",
        out.stdout,
        out.stderr
    );
}

#[test]
fn trace_movie_rejects_a_machine_mismatch() {
    let path = write_movie("trace-mismatch.phmi", &synthetic_movie());
    let out = disasm(&[
        "trace",
        "--machine",
        "spaceduel",
        "--movie",
        path.to_str().unwrap(),
        "--watch",
        "0:0x0:w",
        ".",
    ]);
    assert!(!out.ok, "a mismatched machine must not run");
    assert!(
        out.stderr
            .contains("--machine 'spaceduel' does not match the movie's machine 'mrdo'"),
        "expected a mismatch error naming both machines, got:\n{}{}",
        out.stdout,
        out.stderr
    );
}

#[test]
fn trace_movie_rejects_scripted_input() {
    let path = write_movie("trace-press.phmi", &synthetic_movie());
    let out = disasm(&[
        "trace",
        "--movie",
        path.to_str().unwrap(),
        "--press",
        "coin@60",
        "--watch",
        "0:0x0:w",
        ".",
    ]);
    assert!(!out.ok, "scripted input must not combine with a movie");
    assert!(
        out.stderr
            .contains("--press/--move/--coin-at cannot be combined with it"),
        "expected an input-conflict error, got:\n{}{}",
        out.stdout,
        out.stderr
    );
}

#[test]
fn trace_without_a_machine_or_a_movie_names_both() {
    let out = disasm(&["trace", "--watch", "0:0x0:w", "."]);
    assert!(!out.ok, "trace needs to know what to boot");
    assert!(
        out.stderr.contains("trace needs --machine"),
        "expected a missing-machine error, got:\n{}{}",
        out.stdout,
        out.stderr
    );
}

#[test]
fn trace_movie_defaults_to_the_movies_span() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let Some((_, path)) = record_against_roms(&dir) else {
        eprintln!("skipping: the ROM directory supplies no registered machine");
        return;
    };

    // The recorded session is 30 frames; seeking one past the end without an
    // explicit --frames proves the span default, because the error can only
    // name 30 if the movie supplied it.
    let out = disasm(&[
        "trace",
        "--movie",
        path.to_str().unwrap(),
        "--from-frame",
        "31",
        "--hang",
        dir.to_str().unwrap(),
    ]);
    assert!(!out.ok, "frame 31 is past a 30-frame movie");
    assert!(
        out.stderr.contains("--from-frame 31 is past --frames 30"),
        "expected the movie's span in the error, got:\n{}{}",
        out.stdout,
        out.stderr
    );
}

#[test]
fn trace_movie_observes_a_recorded_session_deterministically() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let Some((_, path)) = record_against_roms(&dir) else {
        eprintln!("skipping: the ROM directory supplies no registered machine");
        return;
    };

    // CPU 0 exists on every machine, so this traces five recorded frames with
    // no game-specific knowledge.
    let args = [
        "trace",
        "--movie",
        path.to_str().unwrap(),
        "--cpu",
        "0",
        "--frames",
        "5",
        dir.to_str().unwrap(),
    ];
    let out = disasm(&args);
    assert!(
        out.ok,
        "trace --movie failed:\n{}{}",
        out.stdout, out.stderr
    );
    assert!(
        !out.stdout.is_empty(),
        "five traced frames should emit instruction lines"
    );

    let again = disasm(&args);
    assert_eq!(
        out.stdout, again.stdout,
        "trace --movie is not deterministic"
    );
}
