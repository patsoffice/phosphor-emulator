//! Loading a recorded input movie onto the open machine: the r4pg path
//! (watch a real playthrough) through the engine.
//!
//! ROM-free tests cover the refusals. The positive path replays the golden
//! Marble Madness movie against the ROMs — the same recording `trace
//! --movie` and `profile` exercise — and asserts the watch fires, the run
//! is deterministic, and a rebuild replays the same recording.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use phosphor_core::core::watchpoint::WatchpointCondition;
use phosphor_debugger::engine::{Target, WatchKind};
use phosphor_debugger::{Boot, Engine, Out};

fn text(r: phosphor_debugger::ToolResult) -> String {
    r.expect("tool succeeded")
        .into_iter()
        .filter_map(|o| match o {
            Out::Text(t) => Some(t),
            Out::Png(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// ROMs or skip, mirroring the harness convention (`PHOSPHOR_ROMS`, else the
/// maintainer's checkout).
fn roms_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("PHOSPHOR_ROMS") {
        let p = PathBuf::from(dir);
        if p.is_dir() {
            return Some(p);
        }
    }
    std::env::var("HOME").ok().and_then(|home| {
        let p = PathBuf::from(home).join("ws/mame-runtime/roms");
        p.is_dir().then_some(p)
    })
}

fn movies_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../harness/tests/golden/movies")
}

fn open_marble(dir: &std::path::Path) -> Engine {
    Engine::new(
        Boot::Rom {
            machine: "marblemadness".to_string(),
            rom_path: dir.to_str().unwrap().to_string(),
            lenient: false,
        },
        Vec::new(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap()
}

/// Everything that should match between two runs at one place: registers
/// and the type-2 record array the r4pg watch covers.
fn state(e: &mut Engine) -> (String, String) {
    (text(e.cpu_state(0)), text(e.read_memory(0, 0x4009A4, 0xF8)))
}

#[test]
fn load_movie_refuses_a_bare_machine() {
    let mut e = Engine::new(
        Boot::Bare {
            machine: "marblemadness".to_string(),
        },
        Vec::new(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let err = e
        .load_movie("/nonexistent/movie.phmi", None, false, None)
        .unwrap_err();
    assert!(
        err.contains("needs a machine open from its ROM set"),
        "{err}"
    );
}

#[test]
fn load_movie_replays_a_recorded_game_and_the_watch_fires() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let movie = movies_dir().join("marblemadness-1787708076.phmi");
    if !movie.is_file() {
        eprintln!("skipping: golden movie {} is missing", movie.display());
        return;
    }

    let mut e = open_marble(&dir);
    text(e.watch(
        0,
        false,
        0x4009BC,
        1,
        WatchKind::Write,
        WatchpointCondition::Always,
    ));
    let r = text(e.load_movie(
        movie.to_str().unwrap(),
        None,
        false,
        Some(Target::Frame(300)),
    ));
    assert!(r.contains("watchpoint hits:"), "{r}");
    assert_eq!(e.frame(), 300);
    let here = state(&mut e);

    // The same recording replayed again lands on the same bytes.
    let mut again = open_marble(&dir);
    text(again.load_movie(
        movie.to_str().unwrap(),
        None,
        false,
        Some(Target::Frame(300)),
    ));
    assert_eq!(
        state(&mut again),
        here,
        "the movie replay is not deterministic"
    );
}

#[test]
fn load_movie_is_reachable_through_dispatch() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let movie = movies_dir().join("marblemadness-1787708076.phmi");
    if !movie.is_file() {
        eprintln!("skipping: golden movie {} is missing", movie.display());
        return;
    }

    // The MCP server and the debug socket reach the engine through
    // `dispatch`, so one load goes through that door to pin the wiring.
    let mut e = open_marble(&dir);
    let value = serde_json::json!({"path": movie.to_str().unwrap(), "to_frame": 30});
    let r = text(phosphor_debugger::tools::dispatch(
        &mut e,
        "load_movie",
        value,
    ));
    assert!(r.contains("loaded the movie"), "{r}");
    assert_eq!(e.frame(), 30);
}

#[test]
fn load_movie_refuses_another_machines_recording() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let other = movies_dir().join("asteroids-1788500722.phmi");
    if !other.is_file() {
        eprintln!("skipping: golden movie {} is missing", other.display());
        return;
    }

    let mut e = open_marble(&dir);
    let err = e
        .load_movie(other.to_str().unwrap(), None, false, None)
        .unwrap_err();
    assert!(err.contains("was recorded for 'asteroids'"), "{err}");
    assert_eq!(e.frame(), 0, "a refused movie must not disturb the machine");
}

#[test]
fn load_movie_reports_a_missing_file_readably() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };

    let mut e = open_marble(&dir);
    let err = e
        .load_movie("/nonexistent/movie.phmi", None, false, None)
        .unwrap_err();
    assert!(err.contains("reading movie"), "{err}");
    assert_eq!(e.frame(), 0, "a missing movie must not disturb the machine");
}

#[test]
fn a_rebuild_replays_the_loaded_movie_and_pins_its_bytes() {
    let Some(dir) = roms_dir() else {
        eprintln!("skipping: no ROM dir (set PHOSPHOR_ROMS or ~/ws/mame-runtime/roms)");
        return;
    };
    let golden = movies_dir().join("marblemadness-1787708076.phmi");
    if !golden.is_file() {
        eprintln!("skipping: golden movie {} is missing", golden.display());
        return;
    }

    // The pin is against the file on disk: load a scratch copy so swapping
    // its bytes cannot touch the committed golden.
    let copy = std::env::temp_dir().join(format!("phosphor-movie-pin-{}.phmi", std::process::id()));
    std::fs::copy(&golden, &copy).unwrap();

    let mut e = open_marble(&dir);
    text(e.load_movie(copy.to_str().unwrap(), None, true, Some(Target::Frame(300))));
    text(e.run_frames(10, false));
    assert_eq!(e.frame(), 310);
    let here = state(&mut e);

    // A rebuild replays the same recording, not an inputless boot: the
    // replay log is empty, yet the machine lands back on the same bytes.
    let r = text(e.reload_replay(None));
    assert!(r.contains("replayed to where the session stood"), "{r}");
    assert_eq!(state(&mut e), here, "the rebuild did not replay the movie");

    // But a recording swapped under the timeline is refused: the rebuild
    // path pins the loaded bytes, the way a flat image is pinned.
    std::fs::write(&copy, b"not a movie anymore").unwrap();
    let err = e.run_to(&Target::Frame(300)).unwrap_err();
    assert!(err.contains("has changed since it was loaded"), "{err}");
    let _ = std::fs::remove_file(&copy);
}
