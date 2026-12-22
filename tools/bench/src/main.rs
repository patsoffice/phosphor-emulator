//! Headless emulation throughput benchmark.
//!
//! Answers one question: how fast does a machine run when nothing is waiting on
//! it? Boots a registered machine through the shared [`Harness`], advances a
//! fixed number of frames with no window and no throttle, and reports the
//! wall-clock cost of each per-frame phase.
//!
//! This exists so performance claims are checkable. The interactive profiler
//! (`frontend/src/profile.rs`) measures one session on one machine and produces
//! nothing comparable across commits; this produces a number you can put in a
//! commit message and diff against later.
//!
//! ```text
//! cargo run --release -p phosphor-bench -- --roms ~/ws/mame-runtime/roms
//! cargo run --release -p phosphor-bench -- --machine galaga --frames 2000 --reps 5
//! cargo run --release -p phosphor-bench -- --machine roadrunner --checkpoint 30
//! ```
//!
//! ROM-gated: with no ROM directory it explains how to point at one and exits
//! 0, so it is safe to invoke from a script that may run without ROMs.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::Parser;
use phosphor_harness::{Harness, Movie, roms_dir};

/// Where the committed gameplay movies live, for `--movie auto`.
const MOVIE_DIR: &str = "harness/tests/golden/movies";

/// The movie for one machine, or `None` if the collection has none.
///
/// `auto` looks for `<machine>-<stamp>.phmi`, which is how the golden-frame
/// movies are named. The stamp is part of the file name rather than the
/// content, so this globs on the prefix rather than reconstructing it.
fn resolve_movie(spec: &str, machine: &str) -> Result<Option<PathBuf>, String> {
    if spec != "auto" {
        return Ok(Some(PathBuf::from(spec)));
    }
    let dir = Path::new(MOVIE_DIR);
    let entries =
        std::fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let prefix = format!("{machine}-");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) && name.ends_with(".phmi") {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

/// Boards chosen to span the shapes that cost different amounts:
/// a single-CPU raster board, a three-CPU board sharing one bus, a vector
/// board with a coprocessor, a 68000 board, a two-CPU board with a blitter and
/// two address spaces, and an I8088 board.
///
/// Q\*bert is here for the last of those. It is the only shipped I8088 board,
/// and the per-cycle conversion of that core
/// (`docs/designs/cycle-accurate-i8088.md`) will cost throughput by
/// construction, so the list has to be able to see it.
const DEFAULT_MACHINES: &[&str] = &[
    "pacman",
    "galaga",
    "tempest",
    "marblemadness",
    "joust",
    "qbert",
];

/// Audio drain buffer, matching the frontend's own scratch size.
const AUDIO_SCRATCH: usize = 2048;

#[derive(Parser)]
#[command(
    about = "Measure headless emulation throughput for one or more machines",
    long_about = "Boots each machine, runs a fixed number of frames with no window and no \
                  throttle, and reports per-frame cost split into emulation, render, and \
                  audio.\n\n\
                  Numbers are only comparable when the build profile, machine, frame count, \
                  and warmup all match, so prefer changing one thing at a time. Run under \
                  --release; a debug build measures a different program."
)]
struct Args {
    /// Machine to benchmark; repeatable. Defaults to a representative set.
    #[arg(long = "machine", value_name = "NAME")]
    machines: Vec<String>,

    /// ROM set directory or ZIP. Defaults to $PHOSPHOR_ROMS, then
    /// ~/ws/mame-runtime/roms.
    #[arg(long, value_name = "PATH")]
    roms: Option<String>,

    /// ROM revision to benchmark: a set name from each machine's declared
    /// revisions. Defaults to the first declared revision.
    #[arg(long, value_name = "NAME")]
    rom_set: Option<String>,

    /// Frames to measure per repetition.
    #[arg(long, default_value_t = 600)]
    frames: u64,

    /// Untimed frames run before measuring, to warm caches and branch
    /// predictors. Note this is far short of most machines' power-on
    /// self-test, so by default you are measuring self-test code rather than
    /// gameplay. That is fine for A/B comparison (both sides measure the same
    /// thing) but raise it if you want in-game numbers, or pass --movie.
    #[arg(long, default_value_t = 120)]
    warmup: u64,

    /// Replay a recorded input movie (`.phmi`) instead of letting the machine
    /// run itself.
    ///
    /// This is how to measure GAMEPLAY rather than attract. Warmup replays the
    /// movie's opening frames to reach the state you want, and the measured
    /// frames continue it, so the sample is deterministic and reproducible
    /// rather than whatever the attract loop happened to be showing. It matters
    /// most for anything whose cost scales with what is on screen: a sprite
    /// pass measured in attract can be a fraction of its in-game cost.
    ///
    /// The committed movies live in `harness/tests/golden/movies/`. With
    /// `--movie auto` the movie for each machine is looked up there by name,
    /// which is the usual thing to want when benchmarking several machines at
    /// once. A machine with no movie is benchmarked without one and says so.
    #[arg(long, value_name = "PATH|auto")]
    movie: Option<String>,

    /// Repetitions per machine. The fastest is reported, with how far the
    /// slowest lagged, so host noise is visible rather than hidden.
    #[arg(long, default_value_t = 5)]
    reps: usize,

    /// Skip the render phase (emulation and audio only).
    #[arg(long)]
    no_render: bool,

    /// Also take a `save_state()` every N frames and time it as a fourth
    /// phase. 0, the default, takes none and leaves the other numbers
    /// comparable with runs that predate this flag.
    ///
    /// This is what a checkpoint rewind costs a player who never rewinds:
    /// `--checkpoint 30` is the ring's interval (`docs/designs/rewind.md`), so
    /// the column is the standing overhead of having the feature on. It
    /// deliberately does not measure `load_state`, which is paid only while
    /// actively rewinding, where a hitch is expected and the player asked for
    /// it; restoring here would also rewind the benchmark and remeasure the
    /// same frames.
    ///
    /// The bytes column cross-checks the ROM-less survey in
    /// `machines/tests/save_state_tests.rs` against a machine booted from real
    /// ROMs.
    #[arg(long, value_name = "N", default_value_t = 0)]
    checkpoint: u64,
}

/// Per-frame wall-clock cost of one repetition, split by phase.
struct Rep {
    emulate: Duration,
    render: Duration,
    audio: Duration,
    /// Time in `save_state()`, zero unless `--checkpoint` asked for them.
    checkpoint: Duration,
    /// Checkpoints taken and the bytes they came to, for the size column.
    checkpoints: u64,
    checkpoint_bytes: u64,
}

impl Rep {
    fn total(&self) -> Duration {
        self.emulate + self.render + self.audio + self.checkpoint
    }

    /// Mean bytes per checkpoint, or 0 when none were taken.
    fn bytes_each(&self) -> u64 {
        match self.checkpoints {
            0 => 0,
            n => self.checkpoint_bytes / n,
        }
    }
}

/// Everything one machine's benchmark produced.
struct MachineResult {
    name: String,
    /// Native frame rate, for the realtime multiple.
    frame_rate_hz: f64,
    reps: Vec<Rep>,
}

impl MachineResult {
    /// Frames per second for a repetition, from its total per-frame cost.
    fn fps(&self, rep: &Rep, frames: u64) -> f64 {
        frames as f64 / rep.total().as_secs_f64()
    }

    /// Fastest rep, and the number reported.
    ///
    /// The minimum rather than the mean or median because the emulated workload
    /// is deterministic — there is no RNG and no wall clock in the tick path, so
    /// every rep executes exactly the same instructions. All run-to-run
    /// variation is therefore host noise (scheduling, frequency scaling, cache
    /// pressure from other processes), and noise can only ever *add* time. The
    /// fastest rep is the one least contaminated by it, which makes it both the
    /// most accurate estimate and the most stable one to compare across
    /// commits. [`spread_pct`](Self::spread_pct) is what tells you how noisy the
    /// sample was.
    fn best_rep(&self) -> &Rep {
        self.reps
            .iter()
            .min_by_key(|r| r.total())
            .expect("at least one rep")
    }

    /// How far the slowest rep fell behind the fastest, as a percentage. This is
    /// the host-noise indicator: near zero means a quiet machine and a
    /// trustworthy number; a large value means something else was competing for
    /// the CPU and the result deserves a re-run. A single rep has nothing to
    /// compare.
    fn spread_pct(&self, frames: u64) -> Option<f64> {
        if self.reps.len() < 2 {
            return None;
        }
        let best = self.fps(self.best_rep(), frames);
        let worst = self
            .reps
            .iter()
            .map(|r| self.fps(r, frames))
            .fold(f64::INFINITY, f64::min);
        Some((best - worst) / best * 100.0)
    }
}

/// Run one machine for `reps` repetitions, rebooting between them so each is
/// independent.
fn bench_machine(name: &str, roms: &Path, args: &Args) -> Result<MachineResult, String> {
    let roms = roms.to_str().ok_or("ROM path is not valid UTF-8")?;
    let mut reps = Vec::with_capacity(args.reps);
    let mut frame_rate_hz = 60.0;

    // Decoded once rather than per repetition: the bytes are the same every
    // time and the decode is not what is being measured.
    let movie_path = match &args.movie {
        Some(spec) => resolve_movie(spec, name)?,
        None => None,
    };
    let movie = match &movie_path {
        Some(p) => {
            let bytes =
                std::fs::read(p).map_err(|e| format!("cannot read {}: {e}", p.display()))?;
            Some(Movie::decode(&bytes).map_err(|e| format!("{}: {e}", p.display()))?)
        }
        None => None,
    };

    // A replay measures the recording's revision, not the default: without an
    // explicit --rom-set the boot follows the movie (its recorded set, or v2
    // digest inference), an explicit one contradicting the recording is
    // refused, and the bind below still verifies the dump.
    let boot_set: Option<String> = match (&args.rom_set, &movie) {
        (Some(set), Some(m)) => {
            phosphor_harness::check_movie_rom_set(name, set, m)
                .map_err(|e| format!("{name}: {e}"))?;
            Some(set.clone())
        }
        (Some(set), None) => Some(set.clone()),
        (None, Some(m)) => {
            phosphor_harness::movie_boot_set(name, roms, m).map_err(|e| format!("{name}: {e}"))?
        }
        (None, None) => None,
    };

    for _ in 0..args.reps {
        let mut harness = Harness::build(name, roms, boot_set.as_deref(), None, None, &[], &[])?;
        if let Some(m) = &movie {
            // Bound per repetition, because a player carries its own position
            // and every rep has to replay the same frames from the same start.
            harness
                .bind_movie(m.clone())
                .map_err(|e| format!("{name}: {e}"))?;
        }
        let machine = harness.machine_mut();
        frame_rate_hz = machine.frame_rate_hz();

        let (w, h) = machine.display_size();
        let mut framebuffer = vec![0u8; w as usize * h as usize * 3];
        let mut audio = vec![0i16; AUDIO_SCRATCH];

        for _ in 0..args.warmup {
            harness.run_frame();
            // Drain during warmup too, or the resampler's backlog grows and the
            // first measured drain pays for every warmup frame at once.
            harness.machine_mut().fill_audio(&mut audio);
        }

        let mut emulate = Duration::ZERO;
        let mut render = Duration::ZERO;
        let mut audio_time = Duration::ZERO;
        let mut checkpoint = Duration::ZERO;
        let mut checkpoints = 0u64;
        let mut checkpoint_bytes = 0u64;

        for frame in 0..args.frames {
            let t0 = Instant::now();
            harness.run_frame();
            let t1 = Instant::now();

            if !args.no_render {
                harness.machine_mut().render_frame(&mut framebuffer);
            }
            let t2 = Instant::now();

            harness.machine_mut().fill_audio(&mut audio);
            let t3 = Instant::now();

            // After the drain, as the frontend's loop would reach it.
            if args.checkpoint > 0 && frame % args.checkpoint == 0 {
                let state = harness.machine().save_state();
                let t4 = Instant::now();
                checkpoint += t4 - t3;
                checkpoints += 1;
                checkpoint_bytes += state.map_or(0, |s| s.len() as u64);
            }

            emulate += t1 - t0;
            render += t2 - t1;
            audio_time += t3 - t2;
        }

        reps.push(Rep {
            emulate,
            render,
            audio: audio_time,
            checkpoint,
            checkpoints,
            checkpoint_bytes,
        });
    }

    Ok(MachineResult {
        name: name.to_string(),
        frame_rate_hz,
        reps,
    })
}

/// Milliseconds per frame for a phase.
fn ms_per_frame(d: Duration, frames: u64) -> f64 {
    d.as_secs_f64() * 1000.0 / frames as f64
}

fn main() {
    // Defaults to `error`; `RUST_LOG=debug` surfaces what the machines report
    // while they run. Deliberately not used for the warning below.
    env_logger::init();
    let args = Args::parse();

    // Stays on `eprintln!` rather than `log::warn!` on purpose: a `RUST_LOG`
    // that happened to be set to `error` would silence it, and a debug-build
    // benchmark whose warning was silenced is a wrong number presented as a
    // right one. The numbers are the whole product here, so this one has to be
    // unsuppressible.
    if cfg!(debug_assertions) {
        eprintln!(
            "warning: this is a debug build; the numbers below measure a different \
             program than the one you ship. Re-run with --release."
        );
    }

    let roms = match args.roms.as_deref() {
        Some(p) => std::path::PathBuf::from(p),
        None => match roms_dir() {
            Some(p) => p,
            None => {
                eprintln!(
                    "no ROM directory: pass --roms <path>, set PHOSPHOR_ROMS, or place \
                     ROMs in ~/ws/mame-runtime/roms"
                );
                return;
            }
        },
    };

    let machines: Vec<String> = if args.machines.is_empty() {
        DEFAULT_MACHINES.iter().map(|s| s.to_string()).collect()
    } else {
        args.machines.clone()
    };

    // Which sample each machine is being measured on. A movie makes the run
    // gameplay rather than attract, and that changes the answer enough for
    // anything screen-dependent that it belongs in the output rather than in
    // the invocation the reader may not have.
    if let Some(spec) = &args.movie {
        for m in &machines {
            match resolve_movie(spec, m) {
                Ok(Some(p)) => println!("{m}: replaying {}", p.display()),
                Ok(None) => println!("{m}: no movie found, measuring what the machine does alone"),
                Err(e) => println!("{m}: {e}"),
            }
        }
        println!();
    }

    println!(
        "{} frames x {} reps, {} warmup, roms {}{}\n",
        args.frames,
        args.reps,
        args.warmup,
        roms.display(),
        args.rom_set
            .as_deref()
            .map(|s| format!(", rom set {s}"))
            .unwrap_or_default(),
    );
    // The checkpoint columns appear only when asked for, so a default run
    // prints the same table it printed before the flag existed.
    let ckpt_header = match args.checkpoint {
        0 => String::new(),
        n => format!(" {:>10} {:>10}", format!("ckpt/{n} ms"), "ckpt KB"),
    };
    println!(
        "{:<12} {:>10} {:>10} {:>10}{} {:>10} {:>10} {:>8}",
        "machine", "emul ms/f", "rend ms/f", "aud ms/f", ckpt_header, "total ms/f", "fps", "x rt"
    );
    println!("{}", "-".repeat(76 + ckpt_header.len()));

    let mut failures = Vec::new();
    // (machine, ms for one save_state, KB it produced), for the footer. The
    // table's column is amortized per frame so it can sit beside the other
    // phases and feed the total, but what decides whether a player feels a
    // checkpoint is the cost of the one frame that takes it.
    let mut per_checkpoint: Vec<(String, f64, u64)> = Vec::new();

    for name in &machines {
        match bench_machine(name, &roms, &args) {
            Ok(result) => {
                let rep = result.best_rep();
                let f = args.frames;
                let fps = result.fps(rep, f);
                let spread = result
                    .spread_pct(f)
                    .map(|s| format!("+/-{s:.1}%"))
                    .unwrap_or_default();
                let ckpt = match args.checkpoint {
                    0 => String::new(),
                    _ => {
                        if rep.checkpoints > 0 {
                            per_checkpoint.push((
                                result.name.clone(),
                                rep.checkpoint.as_secs_f64() * 1000.0 / rep.checkpoints as f64,
                                rep.bytes_each().div_ceil(1024),
                            ));
                        }
                        format!(
                            " {:>10.3} {:>10}",
                            ms_per_frame(rep.checkpoint, f),
                            rep.bytes_each().div_ceil(1024),
                        )
                    }
                };
                println!(
                    "{:<12} {:>10.3} {:>10.3} {:>10.3}{} {:>10.3} {:>10.1} {:>7.2}x  {}",
                    result.name,
                    ms_per_frame(rep.emulate, f),
                    ms_per_frame(rep.render, f),
                    ms_per_frame(rep.audio, f),
                    ckpt,
                    ms_per_frame(rep.total(), f),
                    fps,
                    fps / result.frame_rate_hz,
                    spread,
                );
            }
            Err(e) => {
                println!("{name:<12} {:>10}  {e}", "-");
                failures.push(name.clone());
            }
        }
    }

    if !per_checkpoint.is_empty() {
        println!("\none checkpoint, on the frame that takes it:");
        for (name, ms, kb) in &per_checkpoint {
            println!("  {name:<12} {ms:>7.3} ms  {kb:>6} KB");
        }
    }

    if !failures.is_empty() {
        eprintln!(
            "\n{} machine(s) could not be benchmarked: {}",
            failures.len(),
            failures.join(", ")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rep(ms: u64) -> Rep {
        Rep {
            emulate: Duration::from_millis(ms),
            render: Duration::ZERO,
            audio: Duration::ZERO,
            checkpoint: Duration::ZERO,
            checkpoints: 0,
            checkpoint_bytes: 0,
        }
    }

    fn result(mss: &[u64]) -> MachineResult {
        MachineResult {
            name: "test".into(),
            frame_rate_hz: 60.0,
            reps: mss.iter().map(|&m| rep(m)).collect(),
        }
    }

    #[test]
    fn best_rep_is_the_fastest_since_noise_only_adds_time() {
        let r = result(&[100, 10, 50]);
        assert_eq!(r.best_rep().total(), Duration::from_millis(10));
    }

    #[test]
    fn single_rep_has_no_spread_to_report() {
        assert!(result(&[42]).spread_pct(600).is_none());
    }

    #[test]
    fn spread_is_zero_when_every_rep_agrees() {
        let s = result(&[50, 50, 50]).spread_pct(600).unwrap();
        assert!(s.abs() < 1e-9, "expected no spread, got {s}");
    }

    #[test]
    fn spread_measures_how_far_the_slowest_rep_lagged_the_fastest() {
        // 50 ms best, 100 ms worst: the slow rep achieved half the fps, so it
        // lagged the best by 50%.
        let s = result(&[50, 100]).spread_pct(600).unwrap();
        assert!((s - 50.0).abs() < 1e-6, "expected 50%, got {s}");
    }

    #[test]
    fn spread_is_unaffected_by_rep_order() {
        let a = result(&[40, 50, 60]).spread_pct(600).unwrap();
        let b = result(&[60, 40, 50]).spread_pct(600).unwrap();
        assert!((a - b).abs() < 1e-9, "{a} vs {b}");
    }

    /// The checkpoint phase counts toward the frame cost, because a player who
    /// has the feature on pays it every interval whether or not they rewind.
    #[test]
    fn checkpoint_time_is_part_of_the_total() {
        let mut r = rep(500);
        r.checkpoint = Duration::from_millis(100);
        assert_eq!(r.total(), Duration::from_millis(600));
    }

    /// Bytes per checkpoint is a mean over those actually taken, and a run that
    /// took none reports zero rather than dividing by it.
    #[test]
    fn bytes_each_averages_over_the_checkpoints_taken() {
        let mut r = rep(0);
        assert_eq!(r.bytes_each(), 0, "no checkpoints, no division");
        r.checkpoints = 4;
        r.checkpoint_bytes = 4_000;
        assert_eq!(r.bytes_each(), 1_000);
    }

    #[test]
    fn fps_is_derived_from_total_not_emulation_alone() {
        let r = MachineResult {
            name: "test".into(),
            frame_rate_hz: 60.0,
            reps: vec![Rep {
                emulate: Duration::from_millis(500),
                render: Duration::from_millis(300),
                audio: Duration::from_millis(200),
                checkpoint: Duration::ZERO,
                checkpoints: 0,
                checkpoint_bytes: 0,
            }],
        };
        // 1000 ms total for 600 frames => 600 fps.
        let fps = r.fps(&r.reps[0], 600);
        assert!((fps - 600.0).abs() < 1e-6, "got {fps}");
    }

    #[test]
    fn ms_per_frame_divides_by_frame_count() {
        let v = ms_per_frame(Duration::from_millis(1200), 600);
        assert!((v - 2.0).abs() < 1e-9, "got {v}");
    }
}
