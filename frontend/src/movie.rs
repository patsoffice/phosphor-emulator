//! Capturing a play session as an input movie.
//!
//! # The recording seam
//!
//! Every input a machine receives arrives through `InputConfigurable`, and the
//! frontend touches it from exactly two places — [`input::dispatch`] and
//! [`input::resync`], both generic over `M: InputConfigurable + ?Sized`. So the
//! recorder is a *tee wrapper* rather than a subscriber: [`Recording`] forwards
//! each call to the machine and appends it to a [`MovieRecorder`] on the way
//! past.
//!
//! That shape matters. Subscribing to binding resolution instead would miss
//! `resync`, which emits real events after a reset or state load with no
//! corresponding SDL event, and would not see `release_all_inputs` at all. With
//! the wrapper, no future input path can be recorded incompletely without also
//! bypassing the trait.
//!
//! [`input::dispatch`]: crate::input::dispatch
//! [`input::resync`]: crate::input::resync
//!
//! # Why arming resets
//!
//! A movie carries no save state, so it can only be replayed from power-on.
//! Arming therefore resets the machine rather than capturing from wherever the
//! session happens to be. The reset sequence deliberately mirrors
//! `Harness::from_movie`'s boot order — reset, then NVRAM, then DIP — so replay
//! reconstructs exactly what recording started from.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use phosphor_core::core::machine::{FrontendMachine, InputConfigurable, InputControl, InputEvent};
use phosphor_harness::movie::{MoviePlayer, MovieRecorder};

/// Tees every `InputConfigurable` call into a recorder before forwarding it.
pub struct Recording<'a, M: ?Sized> {
    inner: &'a mut M,
    sink: &'a mut MovieRecorder,
}

impl<'a, M: InputConfigurable + ?Sized> Recording<'a, M> {
    pub fn new(inner: &'a mut M, sink: &'a mut MovieRecorder) -> Self {
        Self { inner, sink }
    }
}

impl<M: InputConfigurable + ?Sized> InputConfigurable for Recording<'_, M> {
    fn input_controls(&self) -> &'static [InputControl] {
        self.inner.input_controls()
    }

    fn handle_input(&mut self, event: InputEvent) {
        self.sink.push_event(event);
        self.inner.handle_input(event);
    }

    fn release_all_inputs(&mut self) {
        // Recorded whole rather than expanded into a release per control:
        // machines with conditioned analog state override this to clear
        // trackball accumulators a per-control loop would not touch.
        self.sink.push_release_all();
        self.inner.release_all_inputs();
    }
}

/// A movie [`MovieCapture::stop`] wrote.
pub struct SavedMovie {
    pub path: PathBuf,
    /// The full line for the log: counts, path, and any warning.
    pub message: String,
}

/// Owns the in-progress recording and where finished movies are written.
pub struct MovieCapture {
    dir: PathBuf,
    machine_name: String,
    rom_set: String,
    rom_digest: [u8; 32],
    recorder: Option<MovieRecorder>,
    /// Where `--record` was told to put the file, overriding the generated name
    /// under `dir`. `None` for a recording armed from the hotkey, which has
    /// nowhere to have been told about.
    output: Option<PathBuf>,
}

impl MovieCapture {
    pub fn new(dir: &Path, machine_name: &str, rom_set: &str, rom_digest: [u8; 32]) -> Self {
        Self {
            dir: dir.to_path_buf(),
            machine_name: machine_name.to_string(),
            rom_set: rom_set.to_string(),
            rom_digest,
            recorder: None,
            output: None,
        }
    }

    /// Write the next finished recording to `path` rather than to a generated
    /// name under the movies directory.
    pub fn set_output_path(&mut self, path: &Path) {
        self.output = Some(path.to_path_buf());
    }

    pub fn is_recording(&self) -> bool {
        self.recorder.is_some()
    }

    /// The live recorder, for wrapping a machine in [`Recording`].
    pub fn recorder_mut(&mut self) -> Option<&mut MovieRecorder> {
        self.recorder.as_mut()
    }

    /// Release every input on `machine`, through the recording tee while a
    /// take is running.
    ///
    /// The ungrab, controller-hotplug and focus-loss paths release outside
    /// `input::dispatch`/`input::resync`, so they cannot reach for the
    /// machine directly: a release the recorder never sees leaves the replay
    /// holding whatever was down at that moment. Routing every such path
    /// through here keeps the tee the only way input reaches the machine
    /// during a take.
    pub fn release_all_inputs(&mut self, machine: &mut dyn InputConfigurable) {
        match &mut self.recorder {
            Some(sink) => Recording::new(machine, sink).release_all_inputs(),
            None => machine.release_all_inputs(),
        }
    }

    /// The starting conditions a recording must be armed on: the NVRAM and DIP
    /// bytes the live session had, carried across to a freshly built machine.
    pub fn starting_conditions(machine: &dyn FrontendMachine) -> (Option<Vec<u8>>, Vec<u8>) {
        (
            machine.save_nvram().map(<[u8]>::to_vec),
            (0..machine.dip_banks().len())
                .map(|b| machine.dip_bank_value(b))
                .collect(),
        )
    }

    /// Put a freshly built machine into the state it is replacing.
    ///
    /// The order mirrors `Harness::from_movie`: reset, NVRAM, DIP. Shared with
    /// the frontend's hard reset, which rebuilds for the same reason and must
    /// inherit the same things: battery-backed RAM survives a power cycle on the
    /// real board, and a rebuild from ROM does not reload it.
    pub fn adopt_conditions(machine: &mut dyn FrontendMachine, nvram: Option<&[u8]>, dip: &[u8]) {
        machine.reset();
        if let Some(nv) = nvram {
            machine.load_nvram(nv);
        }
        for (bank, &value) in dip.iter().enumerate() {
            machine.set_dip_bank_value(bank, value);
        }
    }

    /// Start recording against a machine that was just built from ROM.
    ///
    /// `machine` MUST be freshly constructed, not the live one reset in place.
    /// `reset()` is a reset button, not a power cycle — state survives it, and
    /// measurably so: after 600 frames of attract mode and a reset, every
    /// machine sampled differs from a fresh build (burgertime by 1449 state
    /// bytes and 28134 rendered pixels). Arming on a reset live machine
    /// therefore starts the recording somewhere `Harness::from_movie` — which
    /// builds from ROM — can never reconstruct, and the replay diverges.
    ///
    /// The order below mirrors `from_movie` exactly: reset, NVRAM, DIP.
    pub fn arm_fresh(
        &mut self,
        machine: &mut dyn FrontendMachine,
        nvram: Option<Vec<u8>>,
        dip: Vec<u8>,
    ) {
        Self::adopt_conditions(machine, nvram.as_deref(), &dip);
        self.recorder = Some(MovieRecorder::new(
            self.machine_name.clone(),
            self.rom_set.clone(),
            self.rom_digest,
            machine.input_controls(),
            dip,
            nvram,
        ));
    }

    /// Note that a whole frame completed.
    ///
    /// Must only be called for frames that actually ran. Under the debugger a
    /// "frame" may be a handful of stepped cycles, and counting those would slide
    /// every later record one frame early on replay.
    pub fn advance_frame(&mut self) {
        if let Some(rec) = &mut self.recorder {
            rec.advance_frame();
        }
    }

    /// Record a mid-session DIP change, so replay applies it at the same frame.
    pub fn push_dip(&mut self, bank: u8, value: u8) {
        if let Some(rec) = &mut self.recorder {
            rec.push_dip(bank, value);
        }
    }

    /// Stop recording and write the movie: where it went and a line for the
    /// log, or why it was not written. The two used to share one `String`,
    /// which logged a failed write as a confirmation.
    ///
    /// Written atomically via a temporary file and a rename, so an interrupted
    /// write cannot leave a half-file that decodes as a short session.
    pub fn stop(&mut self) -> Result<SavedMovie, String> {
        let Some(rec) = self.recorder.take() else {
            return Err("Not recording".to_string());
        };
        let frames = rec.frame();
        let records = rec.len();
        let unmapped = rec.unmapped();
        let movie = rec.finish();

        // An explicit `--record PATH` wins; otherwise a timestamped name under
        // the movies directory. Either way the parent has to exist first, and
        // for an explicit path that parent is the user's, not ours to invent
        // beyond creating it.
        let path = match &self.output {
            Some(p) => p.clone(),
            None => {
                let stamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                self.dir.join(format!("{}-{stamp}.phmi", self.machine_name))
            }
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return Err(format!("Movie: cannot create {}: {e}", parent.display()));
        }
        let tmp = path.with_extension("phmi.tmp");

        if let Err(e) = std::fs::write(&tmp, movie.encode()) {
            return Err(format!("Movie: writing {}: {e}", tmp.display()));
        }
        if let Err(e) = std::fs::rename(&tmp, &path) {
            return Err(format!("Movie: renaming into {}: {e}", path.display()));
        }

        let mut msg = format!(
            "Movie: wrote {frames} frame(s), {records} record(s) -> {}",
            path.display()
        );
        if unmapped > 0 {
            // Should never happen: every event the frontend dispatches targets a
            // control from the machine's own table. If it does, those inputs are
            // missing from the movie and it will not replay faithfully.
            msg.push_str(&format!(
                " (WARNING: {unmapped} event(s) targeted controls outside the \
                 machine's table and were not recorded)"
            ));
        }
        Ok(SavedMovie { path, message: msg })
    }

    /// Message shown when a recording has just been armed.
    pub fn armed_message(&self) -> String {
        format!(
            "Movie: recording {} from power-on (press again to stop)",
            self.machine_name
        )
    }
}

// ---------------------------------------------------------------------------
// Playback
// ---------------------------------------------------------------------------

/// A movie being replayed in the live window.
///
/// Playback state is held here rather than in the session's `Harness` because
/// the frame loop borrows the machine *out* of the session and so cannot reach
/// back into it mid-frame. `MoviePlayer::deliver` is the shared body, so the
/// harness and the frontend agree on delivery order without duplicating it.
pub struct MoviePlayback {
    player: MoviePlayer,
    frame: u32,
    total: u32,
}

impl MoviePlayback {
    /// Bind a decoded movie to a machine that is about to be reset to power-on.
    ///
    /// Reproduces the same starting conditions `Harness::from_movie` does, minus
    /// the host sample rate, which was fixed when the frontend built the
    /// machine. The ROM set is not one of those anymore: `main` boots the
    /// movie's set before getting here. The caller must have verified the ROM
    /// digest before getting here.
    pub fn bind(
        movie: phosphor_harness::Movie,
        machine: &mut dyn FrontendMachine,
    ) -> Result<Self, phosphor_harness::MovieError> {
        let total = movie.header.frames;
        machine.reset();
        if let Some(nv) = &movie.header.nvram {
            machine.load_nvram(nv);
        }
        for (bank, &value) in movie.header.dip.iter().enumerate() {
            machine.set_dip_bank_value(bank, value);
        }
        let player = MoviePlayer::bind(movie, machine.input_controls())?;
        Ok(Self {
            player,
            frame: 0,
            total,
        })
    }

    /// Deliver this frame's recorded input, immediately before the frame runs.
    pub fn deliver(&mut self, machine: &mut dyn FrontendMachine) {
        self.player.deliver(machine, self.frame);
    }

    /// Note that a whole frame ran. Only whole frames count, for the same reason
    /// recording only counts them: the debugger can step cycles instead, and
    /// counting those would slide the rest of the movie one frame early.
    pub fn advance_frame(&mut self) {
        self.frame += 1;
    }

    /// `(frame, total)` for the overlay — the number a golden pin's `frames`
    /// field wants, read off while watching rather than guessed and re-rendered.
    pub fn progress(&self) -> (u32, u32) {
        (self.frame, self.total)
    }

    /// Whether playback has passed the movie's last recorded frame. The machine
    /// keeps running; it simply receives no further input.
    pub fn finished(&self) -> bool {
        self.frame >= self.total
    }
}

/// Unbind a finished playback: drop everything the movie may be holding and
/// report the sticky "ended" readout the overlay keeps until the next movie
/// starts.
///
/// The release goes through [`MovieCapture::release_all_inputs`], so a take
/// recording alongside the replay stays in sync. The caller still owns the
/// second half of the handoff: re-asserting the physical devices (the
/// frontend's resync), since a button held across the unbind raises no fresh
/// event on its own.
pub fn finish_playback(
    frame: u32,
    total: u32,
    machine: &mut dyn InputConfigurable,
    capture: &mut MovieCapture,
) -> String {
    capture.release_all_inputs(machine);
    format!("MOVIE {frame}/{total} ended")
}

/// Load a movie for playback against an already-built machine, checking it
/// belongs here before anything is reset.
///
/// Both checks matter and fail differently. A movie for another machine would
/// bind against a control table it was never recorded against; a movie for the
/// same machine but a different ROM dump would bind fine and then silently
/// diverge, which is the failure the digest exists to turn into a message.
pub fn load_for_playback(
    path: &Path,
    machine_name: &str,
    rom_digest: [u8; 32],
) -> Result<phosphor_harness::Movie, String> {
    let movie = decode_for_playback(path, machine_name)?;
    if movie.header.rom_digest != rom_digest {
        return Err(format!(
            "movie {} was recorded against a different ROM set than the one loaded",
            path.display()
        ));
    }
    Ok(movie)
}

/// Lenient counterpart of [`load_for_playback`]: the ROM digest check is
/// skipped, for replaying a movie recorded against another dump of the same
/// machine (see `--no-verify`). The machine check stays.
pub fn load_for_playback_lenient(
    path: &Path,
    machine_name: &str,
) -> Result<phosphor_harness::Movie, String> {
    decode_for_playback(path, machine_name)
}

fn decode_for_playback(path: &Path, machine_name: &str) -> Result<phosphor_harness::Movie, String> {
    let bytes =
        std::fs::read(path).map_err(|e| format!("reading movie {}: {e}", path.display()))?;
    let movie = phosphor_harness::Movie::decode(&bytes)
        .map_err(|e| format!("reading movie {}: {e}", path.display()))?;
    if movie.header.machine != machine_name {
        return Err(format!(
            "movie {} was recorded for '{}', but this session is running '{machine_name}'",
            path.display(),
            movie.header.machine
        ));
    }
    Ok(movie)
}

#[cfg(test)]
mod tests {
    use super::*;
    use phosphor_core::core::machine::{InputId, InputKind};

    const CONTROLS: &[InputControl] = &[InputControl {
        id: InputId(3),
        stable_name: "coin",
        label: "Coin",
        kind: InputKind::Coin,
        player: None,
        default_bindings: &[],
    }];

    /// A stand-in machine that records what it was told, so the tee can be
    /// checked to forward as well as capture.
    #[derive(Default)]
    struct Spy {
        events: Vec<InputEvent>,
        releases: usize,
    }

    impl InputConfigurable for Spy {
        fn input_controls(&self) -> &'static [InputControl] {
            CONTROLS
        }
        fn handle_input(&mut self, event: InputEvent) {
            self.events.push(event);
        }
        fn release_all_inputs(&mut self) {
            self.releases += 1;
        }
    }

    #[test]
    fn the_tee_forwards_and_records_every_call() {
        let mut spy = Spy::default();
        let mut rec = MovieRecorder::new("t", "t", [0; 32], CONTROLS, Vec::new(), None);
        {
            let mut tee = Recording::new(&mut spy, &mut rec);
            tee.handle_input(InputEvent::Button {
                id: InputId(3),
                pressed: true,
            });
            tee.release_all_inputs();
            tee.handle_input(InputEvent::Button {
                id: InputId(3),
                pressed: false,
            });
        }

        // Forwarded to the machine...
        assert_eq!(spy.events.len(), 2);
        assert_eq!(spy.releases, 1);
        // ...and captured, release_all kept whole rather than expanded.
        assert_eq!(rec.len(), 3);
    }

    /// The ungrab, hotplug and focus-loss paths release every input outside
    /// `dispatch`/`resync`. While a take is running that release has to be
    /// recorded as well as forwarded, or the replay keeps holding whatever
    /// was down at that moment.
    #[test]
    fn release_all_during_a_take_is_recorded_and_forwarded() {
        let mut spy = Spy::default();
        let mut cap = MovieCapture::new(Path::new("/tmp"), "t", "t", [0; 32]);
        cap.recorder = Some(MovieRecorder::new(
            "t",
            "t",
            [0; 32],
            CONTROLS,
            Vec::new(),
            None,
        ));

        cap.release_all_inputs(&mut spy);

        assert_eq!(spy.releases, 1, "the release was not forwarded");
        let rec = cap.recorder.as_ref().expect("still recording");
        assert_eq!(rec.len(), 1, "the release bypassed the recording tee");
    }

    /// The lenient playback load skips only the ROM digest check: a movie
    /// from another dump of the same machine loads, a strict load of it
    /// still refuses, and a movie for another machine is refused either way.
    #[test]
    fn lenient_playback_load_skips_only_the_digest_check() {
        use std::io::Write;

        let mut rec = MovieRecorder::new("test", "test", [0xAA; 32], CONTROLS, Vec::new(), None);
        rec.advance_frame();
        rec.advance_frame();
        let dir = std::env::temp_dir().join(format!("phosphor-movie-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("cross-dump.phmi");
        std::fs::File::create(&path)
            .expect("scratch movie")
            .write_all(&rec.finish().encode())
            .expect("write movie");

        assert!(
            load_for_playback(&path, "test", [0xAA; 32]).is_ok(),
            "strict loads a matching dump"
        );
        let err = load_for_playback(&path, "test", [0xBB; 32]).expect_err("strict must refuse");
        assert!(err.contains("different ROM set"), "unhelpful error: {err}");
        let movie = load_for_playback_lenient(&path, "test").expect("lenient loads the other dump");
        assert_eq!(movie.header.rom_digest, [0xAA; 32]);
        assert_eq!(movie.header.frames, 2);
        let err = load_for_playback_lenient(&path, "other").expect_err("the machine check stays");
        assert!(err.contains("other"), "unhelpful error: {err}");
        let _ = std::fs::remove_file(&path);
    }

    /// Ending a replay hands the machine back to live input: anything the
    /// movie held is released (through the tee, so a concurrent recording
    /// stays in sync), and the caller keeps the returned readout until the
    /// next movie starts.
    #[test]
    fn finishing_a_playback_releases_holds_and_reports_ended() {
        let mut spy = Spy::default();
        let mut cap = MovieCapture::new(Path::new("/tmp"), "t", "t", [0; 32]);
        cap.recorder = Some(MovieRecorder::new(
            "t",
            "t",
            [0; 32],
            CONTROLS,
            Vec::new(),
            None,
        ));

        // A take in progress: a press recorded against frame 0, one frame run.
        {
            let rec = cap.recorder.as_mut().expect("recording");
            let mut tee = Recording::new(&mut spy, rec);
            tee.handle_input(InputEvent::Button {
                id: InputId(3),
                pressed: true,
            });
        }
        cap.advance_frame();

        // The replay runs out, then live input drives the machine again.
        let ended = finish_playback(6, 6, &mut spy, &mut cap);
        spy.handle_input(InputEvent::Button {
            id: InputId(3),
            pressed: true,
        });

        assert_eq!(ended, "MOVIE 6/6 ended");
        assert_eq!(spy.releases, 1, "the movie's holds were never dropped");
        let rec = cap.recorder.as_ref().expect("still recording");
        assert_eq!(rec.len(), 2, "press plus release, in order");
        assert!(
            matches!(
                spy.events.last(),
                Some(InputEvent::Button { pressed: true, .. })
            ),
            "live input after unbind must reach the machine"
        );
    }

    #[test]
    fn release_all_when_not_recording_still_forwards() {
        let mut spy = Spy::default();
        let mut cap = MovieCapture::new(Path::new("/tmp"), "t", "t", [0; 32]);

        cap.release_all_inputs(&mut spy);

        assert_eq!(spy.releases, 1);
        assert!(!cap.is_recording());
    }

    #[test]
    fn the_tee_exposes_the_machines_own_control_table() {
        let mut spy = Spy::default();
        let mut rec = MovieRecorder::new("t", "t", [0; 32], CONTROLS, Vec::new(), None);
        let tee = Recording::new(&mut spy, &mut rec);
        assert_eq!(tee.input_controls().len(), 1);
        assert_eq!(tee.input_controls()[0].stable_name, "coin");
    }

    /// `--record PATH` must put the movie exactly where it was told, creating
    /// the parent if it has to. The default hotkey path generates a timestamped
    /// name under the movies directory instead, and both have to keep working.
    #[test]
    fn an_explicit_output_path_is_where_the_movie_lands() {
        let base = std::env::temp_dir().join(format!(
            "phosphor_movie_test_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let movies = base.join("movies");
        let wanted = base.join("nested").join("session.phmi");

        // Explicit path: lands there, and the nested parent is created.
        let mut cap = MovieCapture::new(&movies, "toobin", "toobin", [7; 32]);
        cap.set_output_path(&wanted);
        cap.recorder = Some(MovieRecorder::new(
            "toobin",
            "toobin",
            [7; 32],
            CONTROLS,
            Vec::new(),
            None,
        ));
        cap.advance_frame();
        let saved = cap.stop().expect("the movie is written");
        let msg = &saved.message;
        assert!(wanted.is_file(), "{msg}");
        assert_eq!(saved.path, wanted);
        assert!(msg.contains(&wanted.display().to_string()), "{msg}");
        assert!(!cap.is_recording(), "stopping clears the recorder");
        // And no stray temporary is left beside it.
        assert!(!wanted.with_extension("phmi.tmp").exists());

        // No explicit path: a generated name under the movies directory.
        let mut cap = MovieCapture::new(&movies, "toobin", "toobin", [7; 32]);
        cap.recorder = Some(MovieRecorder::new(
            "toobin",
            "toobin",
            [7; 32],
            CONTROLS,
            Vec::new(),
            None,
        ));
        let msg = cap.stop().expect("the movie is written").message;
        let generated: Vec<_> = std::fs::read_dir(&movies)
            .expect("movies dir was created")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(generated.len(), 1, "{generated:?} ({msg})");
        assert!(generated[0].starts_with("toobin-"), "{generated:?}");
        assert!(generated[0].ends_with(".phmi"), "{generated:?}");

        let _ = std::fs::remove_dir_all(&base);
    }
}
