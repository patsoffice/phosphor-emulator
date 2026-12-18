//! Shared headless boot + frame-stepping harness.
//!
//! Both the `frameshot` (video capture) and `trace` (CPU/bus observation)
//! subcommands boot a registered machine the same way: resolve it in the
//! registry, load its ROM set, optionally load a factory NVRAM, reset, and
//! then step frames while scripting input (coin insert, and — via `--press`
//! — any control by stable name, e.g. `fire1` to start a game). This module
//! owns that shared machinery so the two subcommands don't fork machine
//! construction.
//!
//! The harness only advances *frames* (`run_frame`); the cycle-granular
//! instruction-trace loop drives the same [`Harness::machine_mut`] via
//! `debug_tick`.

use std::path::Path;

use phosphor_core::core::machine::{FrontendMachine, InputEvent, InputId};
use phosphor_machines::registry;

use crate::movie::{Movie, MovieError, MoviePlayer};
use crate::resolve::{
    ReplayBoot, RomSource, check_movie_rom_set, replay_boot, resolve, resolve_lenient,
};

/// Default frames to hold a scripted input down (coin / `--press` pulse).
const DEFAULT_HOLD: usize = 8;

/// A requested input pulse: hold `control` (by stable name) down for `hold`
/// frames starting at frame `at`.
pub struct PressSpec {
    pub control: String,
    pub at: usize,
    pub hold: usize,
}

/// A requested sustained motion: feed `delta` to `control` (by stable name)
/// once per frame for `frames` frames starting at frame `at`.
///
/// The per-frame shape is deliberate. Trackball and spinner machines drain a
/// bounded amount of accumulated motion per frame (or per cycle-divider tick),
/// so one large delta is not equivalent to the same total spread over several
/// frames — the machine clamps, and depending on the game either carries the
/// remainder or discards it.
pub struct MotionSpec {
    pub control: String,
    pub at: usize,
    pub frames: usize,
    pub delta: f32,
}

/// A booted machine plus its input-scripting and frame-accounting state.
///
/// Construct with [`Harness::build`], advance with [`Harness::run_frame`],
/// and reach the underlying machine (for rendering, audio, NVRAM, or the
/// debug traits) via [`Harness::machine_mut`].
pub struct Harness {
    machine: Box<dyn FrontendMachine>,
    presses: Vec<ScheduledPress>,
    motions: Vec<ScheduledMotion>,
    /// A bound input movie, when this harness is replaying one. Independent of
    /// `presses`/`motions`: a movie is a recorded trace, those are CLI sugar,
    /// and nothing stops a caller using both.
    movie: Option<MoviePlayer>,
    /// Number of frames run so far (also the index of the next frame).
    frame: usize,
    /// Where the machine's ROMs came from, when this harness booted them
    /// itself. `None` for [`from_machine`](Self::from_machine), which wraps
    /// a box someone else built.
    source: Option<RomSource>,
}

/// A resolved input pulse: press `id` at frame `at`, release at `release`.
struct ScheduledPress {
    id: InputId,
    at: usize,
    release: usize,
}

/// A resolved sustained motion: feed `delta` to `id` on every frame in
/// `at..until`.
struct ScheduledMotion {
    id: InputId,
    at: usize,
    until: usize,
    delta: f32,
}

impl ScheduledMotion {
    /// Whether this motion feeds a delta on `frame`. Half-open: the motion
    /// fires on `at` and not on `until`, so `frames` in the spec is exactly the
    /// number of deltas emitted.
    fn active_on(&self, frame: usize) -> bool {
        frame >= self.at && frame < self.until
    }
}

impl Harness {
    /// Boot `machine` from the ROM set at `path`.
    ///
    /// Mirrors the original `run_frameshot` boot sequence: registry lookup →
    /// ROM load → create → reset → optional NVRAM load → resolve scripted
    /// inputs (`--coin-at` is sugar for a `coin` press; `presses` are the
    /// generic `--press` pulses) against the machine's control table.
    ///
    /// `rom_set` pins one ROM set or alias (see [`resolve`](crate::resolve));
    /// `None` boots the default revision, falling back to the next present
    /// one with a log line when the default cannot load.
    pub fn build(
        machine: &str,
        path: &str,
        rom_set: Option<&str>,
        nvram: Option<&Path>,
        coin_at: Option<usize>,
        presses: &[PressSpec],
        motions: &[MotionSpec],
    ) -> Result<Self, String> {
        let entry = Self::find_entry(machine)?;
        let resolved = resolve(entry, path, rom_set)?;
        Self::assemble(machine, resolved, nvram, coin_at, presses, motions)
    }

    /// Lenient counterpart of [`build`](Self::build): CRC32 checks are
    /// skipped, so modified or development-build ROMs boot as long as every
    /// file is present at the right size. Only callers that opt in come here;
    /// everything else stays on the strict path.
    pub fn build_lenient(
        machine: &str,
        path: &str,
        rom_set: Option<&str>,
        nvram: Option<&Path>,
        coin_at: Option<usize>,
        presses: &[PressSpec],
        motions: &[MotionSpec],
    ) -> Result<Self, String> {
        let entry = Self::find_entry(machine)?;
        let resolved = crate::resolve_lenient(entry, path, rom_set)?;
        Self::assemble(machine, resolved, nvram, coin_at, presses, motions)
    }

    /// Registry lookup shared by [`build`](Self::build) and
    /// [`build_lenient`](Self::build_lenient).
    fn find_entry(machine: &str) -> Result<&'static registry::MachineEntry, String> {
        registry::find(machine).ok_or_else(|| {
            let avail: Vec<&str> = registry::all().iter().map(|e| e.name).collect();
            format!(
                "unknown machine '{machine}'; available: {}",
                avail.join(", ")
            )
        })
    }

    /// Reset, optional NVRAM, and scripted-input wiring shared by
    /// [`build`](Self::build) and [`build_lenient`](Self::build_lenient).
    /// The two differ only in how the `Resolved` was produced (strict or
    /// lenient ROM verification), so this takes it as given.
    fn assemble(
        machine: &str,
        resolved: crate::Resolved,
        nvram: Option<&Path>,
        coin_at: Option<usize>,
        presses: &[PressSpec],
        motions: &[MotionSpec],
    ) -> Result<Self, String> {
        let mut machine_box = resolved.machine;

        machine_box.reset();

        // Load a factory-initialized NVRAM so the game skips its self-test.
        if let Some(nv) = nvram {
            let data =
                std::fs::read(nv).map_err(|e| format!("reading nvram {}: {e}", nv.display()))?;
            machine_box.load_nvram(&data);
        }

        // Resolve every scripted input to its InputId by stable name. `--coin-at`
        // is just a `coin` press with the default hold.
        let resolve = |name: &str| -> Result<InputId, String> {
            machine_box
                .input_controls()
                .iter()
                .find(|c| c.stable_name == name)
                .map(|c| c.id)
                .ok_or_else(|| format!("machine '{machine}' has no '{name}' input control"))
        };

        let mut scheduled = Vec::new();
        if let Some(at) = coin_at {
            scheduled.push(ScheduledPress {
                id: resolve("coin")?,
                at,
                release: at + DEFAULT_HOLD,
            });
        }
        for p in presses {
            scheduled.push(ScheduledPress {
                id: resolve(&p.control)?,
                at: p.at,
                release: p.at + p.hold.max(1),
            });
        }

        let mut scheduled_motions = Vec::new();
        for m in motions {
            scheduled_motions.push(ScheduledMotion {
                id: resolve(&m.control)?,
                at: m.at,
                until: m.at + m.frames,
                delta: m.delta,
            });
        }

        Ok(Self {
            machine: machine_box,
            presses: scheduled,
            motions: scheduled_motions,
            movie: None,
            frame: 0,
            source: Some(resolved.source),
        })
    }

    /// Boot the machine an input movie was recorded against, and bind the movie
    /// for replay.
    ///
    /// The machine name comes from the movie, not the caller — a movie knows
    /// what it was recorded against, and letting the caller assert a different
    /// one would only create a way to be wrong. `rom_set` optionally overrides
    /// which revision boots, unless it contradicts a v3 movie's recorded set;
    /// without it, the movie's recorded set (v3) or its digest-inferred
    /// revision (v2) decides.
    pub fn build_with_movie(
        roms_path: &str,
        movie_path: &Path,
        rom_set: Option<&str>,
    ) -> Result<Self, String> {
        let bytes = std::fs::read(movie_path)
            .map_err(|e| format!("reading movie {}: {e}", movie_path.display()))?;
        let movie = Movie::decode(&bytes)
            .map_err(|e| format!("reading movie {}: {e}", movie_path.display()))?;
        Self::from_movie(roms_path, movie, rom_set)
    }

    /// Boot and bind an already-decoded movie. The seam tests use to replay a
    /// movie they just recorded, without a round trip through the filesystem.
    ///
    /// Reconstructs the recording's starting conditions in the order they were
    /// established: the host sample rate is set *before* the machine is built
    /// (devices derive their resampler ratios at construction, so setting it
    /// afterwards would leave the chips disagreeing), then reset, NVRAM, and the
    /// power-on DIP bytes.
    pub fn from_movie(
        roms_path: &str,
        movie: Movie,
        rom_set: Option<&str>,
    ) -> Result<Self, String> {
        Self::from_movie_inner(roms_path, movie, rom_set, false)
    }

    /// Lenient counterpart of [`from_movie`](Self::from_movie): the boot
    /// skips CRC32 verification and the digest check is skipped, for
    /// replaying a movie recorded against another dump of the same machine
    /// (see `disasm --no-verify`). Warns with both digests when they differ.
    pub fn from_movie_lenient(
        roms_path: &str,
        movie: Movie,
        rom_set: Option<&str>,
    ) -> Result<Self, String> {
        Self::from_movie_inner(roms_path, movie, rom_set, true)
    }

    fn from_movie_inner(
        roms_path: &str,
        movie: Movie,
        rom_set: Option<&str>,
        lenient: bool,
    ) -> Result<Self, String> {
        let name = movie.header.machine.clone();
        let entry = registry::find(&name).ok_or_else(|| {
            let avail: Vec<&str> = registry::all().iter().map(|e| e.name).collect();
            format!(
                "movie names unknown machine '{name}'; available: {}",
                avail.join(", ")
            )
        })?;

        phosphor_core::audio::set_host_sample_rate(movie.header.host_sample_rate);

        // Boot what the recording booted: an explicit choice wins, then the
        // movie's own recorded set, then v2 digest inference, then the default.
        // The `why` phrase exists for the mismatch error below, which must say
        // how this build chose its dump: a collection holding several dumps of
        // a game can legitimately have handed the recording and this replay
        // different ones, and naming the choice is what makes that diagnosable.
        let (boot, why) = match rom_set {
            Some(choice) => {
                check_movie_rom_set(&name, choice, &movie)?;
                (Some(choice), format!("explicit --rom-set '{choice}'"))
            }
            None => match replay_boot(entry, roms_path, &movie)? {
                ReplayBoot::Recorded(set) => {
                    (Some(set), format!("the movie's recorded set '{set}'"))
                }
                ReplayBoot::Inferred(set) => {
                    (Some(set), format!("digest inference matched '{set}'"))
                }
                ReplayBoot::Default => {
                    let why = if roms_path.to_ascii_lowercase().ends_with(".zip") {
                        "the archive it was pointed at".to_string()
                    } else {
                        format!("default order over {}", entry.archive_names().join(", "))
                    };
                    (None, why)
                }
            },
        };
        let resolved = if lenient {
            resolve_lenient(entry, roms_path, boot)?
        } else {
            resolve(entry, roms_path, boot)?
        };
        let mut machine_box = resolved.machine;

        // A movie replayed against a different dump boots fine and then diverges
        // silently, so this check is the difference between a clear error and a
        // golden hash that moved for no visible reason.
        let actual = resolved.source.digest;
        if actual != movie.header.rom_digest {
            if lenient {
                log::warn!(
                    "replaying a movie recorded against ROM digest {} onto loaded digest {}",
                    crate::movie::hex(&movie.header.rom_digest),
                    crate::movie::hex(&actual),
                );
            } else {
                let recorded = if movie.header.rom_set.is_empty() {
                    String::new()
                } else {
                    format!(" (recorded on '{}')", movie.header.rom_set)
                };
                return Err(format!(
                    "{}: movie expects {}{}, this build computes {} for '{name}' booted \
                 from '{}' ({why}). This digest covers the member files of the dump \
                 that was loaded, so a mismatch means the bytes differ: a different \
                 revision of the set, or a different archive of the same game.",
                    MovieError::RomMismatch,
                    crate::movie::hex(&movie.header.rom_digest),
                    recorded,
                    crate::movie::hex(&actual),
                    resolved.source.set(),
                ));
            }
        }

        machine_box.reset();

        if let Some(nv) = &movie.header.nvram {
            machine_box.load_nvram(nv);
        }
        for (bank, &value) in movie.header.dip.iter().enumerate() {
            machine_box.set_dip_bank_value(bank, value);
        }

        let player = MoviePlayer::bind(movie, machine_box.input_controls())
            .map_err(|e| format!("binding movie to '{name}': {e}"))?;

        Ok(Self {
            machine: machine_box,
            presses: Vec::new(),
            motions: Vec::new(),
            movie: Some(player),
            frame: 0,
            source: Some(resolved.source),
        })
    }

    /// The bound movie, if this harness is replaying one.
    pub fn movie(&self) -> Option<&MoviePlayer> {
        self.movie.as_ref()
    }

    /// Where this harness's ROMs came from, when it booted them itself (see
    /// [`RomSource`](crate::RomSource)). `None` for machines wrapped via
    /// [`from_machine`](Self::from_machine).
    pub fn rom_source(&self) -> Option<&RomSource> {
        self.source.as_ref()
    }

    /// Frames the bound input movie spans, if one is bound.
    pub fn movie_span(&self) -> Option<u64> {
        self.movie.as_ref().map(|m| u64::from(m.header().frames))
    }

    /// Schedule sustained relative motion on an already-resolved control.
    ///
    /// [`build`](Self::build) is the normal path (it resolves stable names for
    /// you); this is the seam for callers holding a machine constructed via
    /// [`from_machine`](Self::from_machine), which has no control table to
    /// resolve against at construction time.
    pub fn schedule_motion(&mut self, id: InputId, at: usize, frames: usize, delta: f32) {
        self.motions.push(ScheduledMotion {
            id,
            at,
            until: at + frames,
            delta,
        });
    }

    /// Advance the machine by one frame, applying any scripted input edges for
    /// the frame that is about to run.
    pub fn run_frame(&mut self) {
        self.apply_scheduled_input();
        self.machine.run_frame();
        self.advance_frame();
    }

    /// Apply the scripted input edges scheduled for the frame that is about to
    /// run.
    ///
    /// [`run_frame`](Self::run_frame) calls this and [`advance_frame`] for you.
    /// The pair is public for callers that drive the machine cycle-by-cycle
    /// (`debug_tick`) rather than frame-by-frame, and so cannot use
    /// `run_frame`: without them a scripted press silently stops firing the
    /// moment such a caller takes over, which reads as "the input did nothing"
    /// rather than as a loop mismatch.
    ///
    /// [`advance_frame`]: Self::advance_frame
    pub fn apply_scheduled_input(&mut self) {
        self.apply_movie_input();
        for p in &self.presses {
            if self.frame == p.at {
                self.machine.handle_input(InputEvent::Button {
                    id: p.id,
                    pressed: true,
                });
            } else if self.frame == p.release {
                self.machine.handle_input(InputEvent::Button {
                    id: p.id,
                    pressed: false,
                });
            }
        }
        for m in &self.motions {
            if m.active_on(self.frame) {
                self.machine.handle_input(InputEvent::Relative {
                    id: m.id,
                    delta: m.delta,
                });
            }
        }
    }

    /// Deliver the bound movie's records for the frame about to run, in the
    /// order they were recorded.
    ///
    /// Order is load-bearing twice over. Across records, because a press and its
    /// release in the same frame must arrive that way round. Within analog
    /// records, because each one truncates independently inside the machine —
    /// which is why a movie stores every delta rather than a per-frame sum.
    fn apply_movie_input(&mut self) {
        let Some(player) = &mut self.movie else {
            return;
        };
        player.deliver(&mut *self.machine, self.frame as u32);
    }

    /// Record that the frame just run is complete, advancing the frame number
    /// the scheduled input is measured against.
    pub fn advance_frame(&mut self) {
        self.frame += 1;
    }

    /// Mutable access to the booted machine (for rendering, audio draining,
    /// NVRAM dump, and the debug traits).
    pub fn machine_mut(&mut self) -> &mut dyn FrontendMachine {
        &mut *self.machine
    }

    /// Shared access to the booted machine (for the `&self` inspection
    /// accessors — `display_size`, `machine_id`, and other side-effect-free
    /// reads).
    pub fn machine(&self) -> &dyn FrontendMachine {
        &*self.machine
    }

    /// Number of frames run so far via [`run_frame`](Self::run_frame).
    pub fn frame_count(&self) -> usize {
        self.frame
    }

    /// Put the frame counter back to `frame`, for a caller that has restored
    /// the machine to an earlier point with `load_state`.
    ///
    /// The machine's state and the harness's frame accounting are two halves of
    /// one position, and a restore that moves only the first leaves scheduled
    /// input and a bound movie measured against a frame the machine is no
    /// longer at. This is the second half.
    ///
    /// Scheduled presses and motions need nothing beyond the counter: they are
    /// pure functions of `frame` (see
    /// [`apply_scheduled_input`](Self::apply_scheduled_input)), never consumed,
    /// so moving the counter moves them with it. A bound movie does carry a
    /// cursor, and it is re-pointed here.
    ///
    /// Moving *forward* is allowed and discards the skipped frames' movie
    /// records, exactly as running forward through them would.
    pub fn seek_frame(&mut self, frame: usize) {
        self.frame = frame;
        if let Some(player) = self.movie.as_mut() {
            player.seek(frame as u32);
        }
    }

    /// Reset the machine to its power-on state and zero the frame counter.
    /// Scheduled presses and motions are left intact (they fire relative to
    /// frame 0 again).
    pub fn reset(&mut self) {
        self.machine.reset();
        self.frame = 0;
    }

    /// Wrap an already-constructed machine, with no scheduled input.
    ///
    /// [`build`](Self::build) is the normal entry point (registry → ROM load →
    /// create → reset). This constructor is for callers that already hold a
    /// booted machine: unit tests that inject a stub, and the in-frontend
    /// console that binds the *live* machine.
    pub fn from_machine(machine: Box<dyn FrontendMachine>) -> Self {
        Self {
            machine,
            presses: Vec::new(),
            motions: Vec::new(),
            movie: None,
            frame: 0,
            source: None,
        }
    }

    /// Bind a movie to an already-wrapped machine, restoring the starting
    /// conditions the harness can still reach.
    ///
    /// [`from_movie`](Self::from_movie) is the normal path: it boots the machine
    /// the movie names, so it also owns the two conditions that must be
    /// established *before* construction — the host sample rate and the ROM set.
    /// This is the seam for callers holding a machine they built themselves,
    /// notably the ROM-less registry-driven tests.
    ///
    /// It still applies the movie's NVRAM and power-on DIP bytes. Leaving those
    /// to the caller would make the two entry points silently disagree about
    /// what "bound" means, and a DIP the replay did not restore diverges in a
    /// way that looks like a movie bug rather than a missing step.
    ///
    /// When this harness knows what it booted, the movie's digest must match
    /// that dump: a movie recorded against another revision refuses rather
    /// than replaying against foreign game code. A harness wrapping a box
    /// someone else built keeps no such record, so the check is skipped
    /// there and only the control table binds.
    pub fn bind_movie(&mut self, movie: Movie) -> Result<(), MovieError> {
        if let Some(source) = &self.source
            && source.digest != movie.header.rom_digest
        {
            return Err(MovieError::RomMismatch);
        }
        self.bind_movie_inner(movie)
    }

    /// Bind a movie recorded against a different ROM dump than the one
    /// loaded, for callers that opted in (the script session's
    /// `load_movie_lenient`). The machine itself still has to expose the
    /// controls the recording names — [`MoviePlayer::bind`](crate::movie::MoviePlayer::bind)
    /// enforces that — but the ROM digest is the caller's responsibility.
    /// Warns when the digests differ, because silent divergence is the
    /// reason the strict check exists.
    pub fn bind_movie_lenient(&mut self, movie: Movie) -> Result<(), MovieError> {
        if let Some(source) = &self.source
            && source.digest != movie.header.rom_digest
        {
            log::warn!(
                "binding a movie recorded against ROM digest {} onto loaded digest {}",
                crate::movie::hex(&movie.header.rom_digest),
                crate::movie::hex(&source.digest),
            );
        }
        self.bind_movie_inner(movie)
    }

    fn bind_movie_inner(&mut self, movie: Movie) -> Result<(), MovieError> {
        if let Some(nv) = &movie.header.nvram {
            self.machine.load_nvram(nv);
        }
        for (bank, &value) in movie.header.dip.iter().enumerate() {
            self.machine.set_dip_bank_value(bank, value);
        }
        self.movie = Some(MoviePlayer::bind(movie, self.machine.input_controls())?);
        Ok(())
    }

    /// Consume the harness and return the wrapped machine — the seam the
    /// frontend uses to reclaim its machine after driving it through a session.
    pub fn into_machine(self) -> Box<dyn FrontendMachine> {
        self.machine
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn motion(at: usize, frames: usize) -> ScheduledMotion {
        ScheduledMotion {
            id: InputId(0),
            at,
            until: at + frames,
            delta: 1.0,
        }
    }

    #[test]
    fn motion_is_active_for_exactly_frames_starting_at_at() {
        let m = motion(2, 3);
        let active: Vec<usize> = (0..8).filter(|&f| m.active_on(f)).collect();
        assert_eq!(active, vec![2, 3, 4]);
    }

    #[test]
    fn zero_frame_motion_never_fires() {
        let m = motion(2, 0);
        assert!((0..8).all(|f| !m.active_on(f)));
    }

    /// `bind_movie_lenient` binds a recording from another dump of the same
    /// machine where `bind_movie` refuses with `RomMismatch` — and the bound
    /// movie then replays through the normal frame loop.
    #[test]
    fn bind_movie_lenient_accepts_another_dumps_recording() {
        use crate::movie::MovieRecorder;

        let entry = registry::find("joust").expect("joust is registered");
        let controls = (entry.create_bare)().input_controls();
        let mut r = MovieRecorder::new("joust", "joust", [0xBB; 32], controls, Vec::new(), None);
        for _ in 0..4 {
            r.advance_frame();
        }
        let movie = r.finish();

        let mut strict = Harness::from_machine((entry.create_bare)());
        strict.source = Some(RomSource {
            entry,
            revision: 0,
            digest: [0xAA; 32],
        });
        assert!(
            matches!(
                strict.bind_movie(movie.clone()),
                Err(MovieError::RomMismatch)
            ),
            "strict keeps refusing the other dump"
        );

        let mut lenient = Harness::from_machine((entry.create_bare)());
        lenient.source = Some(RomSource {
            entry,
            revision: 0,
            digest: [0xAA; 32],
        });
        lenient
            .bind_movie_lenient(movie)
            .expect("lenient binds the other dump");
        for _ in 0..4 {
            lenient.run_frame();
        }
        assert_eq!(lenient.frame_count(), 4);
    }
}
