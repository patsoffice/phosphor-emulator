use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use phosphor_core::core::machine::{FrontendMachine, InputConfigurable, InputKind, Orientation};
use phosphor_script::{DebugSession, Machine};
use sdl3::event::{Event, WindowEvent};
use sdl3::keyboard::{Mod, Scancode};

use crate::console_ui::{self, ConsoleState};
use crate::debug_ui::{self, DebugState, RunMode};
use crate::host_keys::{HostAction, HostBindings, HostChord};
use crate::input::{self, AxisDir, BindingSet, MouseAxis, PhysicalInput};
use crate::profile::ProfileState;
use crate::session::{MovieMode, movie_mode};
use crate::settings_ui::{self, SettingsState};
use crate::video::Video;

/// Slack left between a panel-driven window and the edge of the display, so a
/// grown window still shows its own borders rather than running off screen.
const WINDOW_MARGIN: u32 = 64;

/// Whether any side panel is open.
///
/// A panel needs the CPU framebuffer path: egui lays out around a texture, and
/// the vector machines' GL path draws straight to the window with no texture to
/// lay out against. Both the render branch and [`panels_width`] ask this, so a
/// panel added to one cannot be forgotten by the other. It was: the DIP panel,
/// the key legend and the console all resized the window on a vector machine and
/// then never drew, because the branch listed three of the flags by hand.
fn any_panel_open(
    debug: &DebugState,
    profile: &ProfileState,
    settings: &SettingsState,
    console: &ConsoleState,
) -> bool {
    debug.active
        || profile.active
        || settings.active
        || settings.dip_active
        || settings.display_active
        || settings.legend_visible
        || console.visible
}

/// Combined width of all active right-side panels, used when resizing the window.
fn panels_width(
    debug: &DebugState,
    profile: &ProfileState,
    settings: &SettingsState,
    console: &ConsoleState,
) -> u32 {
    let dw = if debug.active {
        debug.debug_panel_width()
    } else {
        0
    };
    let pw = if profile.active {
        crate::profile::PANEL_WIDTH
    } else {
        0
    };
    // The input and DIP panels are independent side panels that stack.
    let sw = (settings.active as u32 + settings.dip_active as u32 + settings.display_active as u32)
        * settings_ui::PANEL_WIDTH;
    dw + pw + sw + console.visible as u32 * settings_ui::PANEL_WIDTH
}

/// Key captions for the debugger's run/step buttons, read from the live host
/// bindings so a rebound key relabels its button.
fn step_key_hints(host: &HostBindings) -> debug_ui::StepKeyHints {
    let key = |action| match host.key_for(action) {
        Some(chord) => crate::host_keys::chord_label(chord),
        None => "\u{2014}".to_string(),
    };
    debug_ui::StepKeyHints {
        pause: key(HostAction::ToggleDebugPause),
        step_cycle: key(HostAction::StepCycle),
        step_instruction: key(HostAction::StepInstruction),
        step_frame: key(HostAction::StepFrame),
    }
}

/// Translate an SDL event into a physical input for rebind capture, if it is a
/// bindable press (key, gamepad button, or mouse button).
/// `analog_target` selects what an axis deflection means: a whole axis for an
/// analog control, or one signed direction standing in for a button.
/// `mouse_grabbed` gates mouse-motion capture — ungrabbed, the cursor is
/// travelling toward the Rebind button and would capture itself.
/// `mouse_slot` names the device a captured mouse axis is bound to.
fn capture_physical(
    event: &Event,
    analog_target: bool,
    mouse_grabbed: bool,
    mouse_slot: Option<u8>,
) -> Option<PhysicalInput> {
    match event {
        Event::KeyDown {
            scancode: Some(sc), ..
        } => Some(PhysicalInput::Key(*sc)),
        Event::GamepadButtonDown { button, .. } => Some(PhysicalInput::PadButton(*button)),
        Event::MouseButtonDown { mouse_btn, .. } => {
            Some(PhysicalInput::MouseButtonInput(*mouse_btn))
        }
        // A decisive deflection binds the axis. The threshold sits far above
        // the digital deadzone so a resting — or drifting — stick can never
        // capture itself.
        Event::GamepadAxisMotion { axis, value, .. } if value.unsigned_abs() > 24_000 => {
            Some(if analog_target {
                PhysicalInput::PadFullAxis(*axis)
            } else {
                PhysicalInput::PadAxis(
                    *axis,
                    if *value > 0 {
                        AxisDir::Positive
                    } else {
                        AxisDir::Negative
                    },
                )
            })
        }
        Event::MouseMotion { xrel, yrel, .. }
            if analog_target && mouse_grabbed && (xrel.abs() > 8.0 || yrel.abs() > 8.0) =>
        {
            Some(PhysicalInput::MouseAxis(
                if xrel.abs() > yrel.abs() {
                    MouseAxis::X
                } else {
                    MouseAxis::Y
                },
                mouse_slot,
            ))
        }
        _ => None,
    }
}

/// Live SDL device state, for [`input::resync`].
///
/// `mouse` is `None` while the mouse is ungrabbed, which reports every mouse
/// button as released — ungrabbed means the cursor belongs to the UI.
struct SdlDevices<'a> {
    keyboard: sdl3::keyboard::KeyboardState,
    controllers: &'a [sdl3::gamepad::Gamepad],
    mouse: Option<sdl3::mouse::MouseState>,
}

impl SdlDevices<'_> {
    /// Pads a binding restricted to `slot` may read; every pad when it is not
    /// restricted.
    fn pads_for(&self, slot: Option<u8>) -> impl Iterator<Item = &sdl3::gamepad::Gamepad> {
        self.controllers
            .iter()
            .enumerate()
            .filter(move |(i, _)| slot.is_none_or(|want| pad_slot_of(*i) == want))
            .map(|(_, c)| c)
    }
}

/// Slot number for the pad at `index` in connection order. 1-based, matching
/// `InputControl::player`.
fn pad_slot_of(index: usize) -> u8 {
    index as u8 + 1
}

impl input::DeviceState for SdlDevices<'_> {
    fn key_pressed(&self, scancode: Scancode) -> bool {
        self.keyboard.is_scancode_pressed(scancode)
    }

    fn pad_button_pressed(&self, button: sdl3::gamepad::Button, slot: Option<u8>) -> bool {
        self.pads_for(slot).any(|c| c.button(button))
    }

    fn pad_axis(&self, axis: sdl3::gamepad::Axis, slot: Option<u8>) -> f32 {
        // Among the pads allowed to drive this binding, whichever is pushing
        // hardest wins.
        self.pads_for(slot)
            .map(|c| f32::from(c.axis(axis)) / 32_768.0)
            .max_by(|a, b| a.abs().total_cmp(&b.abs()))
            .unwrap_or(0.0)
    }

    fn mouse_button_pressed(&self, button: sdl3::mouse::MouseButton) -> bool {
        self.mouse
            .as_ref()
            .is_some_and(|m| m.is_mouse_button_pressed(button))
    }
}

/// Slot of the mouse that produced `event`, if it came from one.
///
/// Slots follow first-seen order and are stable while the app runs: unplugging
/// a mouse does not renumber the rest (unlike pads, whose slots follow
/// connection order), so a P2 bound to the second mouse keeps it across a
/// reconnect of the first.
///
/// Ids that name no physical mouse get no slot and never take one: SDL's
/// global id (0), which it stamps on the motion it synthesizes when the
/// pointer enters the window and on all motion outside relative mode, and the
/// touch and pen ids it uses for emulated mouse events. Letting the
/// synthetic enter event claim slot 1 pushed the real mouse to slot 2, so it
/// drove player 2 instead of player 1. Such an event still drives any-mouse
/// bindings.
fn event_mouse_slot(event: &Event, known: &mut Vec<u32>) -> Option<u8> {
    /// SDL's `SDL_GLOBAL_MOUSE_ID`, private to SDL (`SDL_mouse_c.h`).
    const GLOBAL_MOUSE_ID: u32 = 0;
    let which = match event {
        Event::MouseMotion { which, .. }
        | Event::MouseButtonDown { which, .. }
        | Event::MouseButtonUp { which, .. } => *which,
        _ => return None,
    };
    if which == GLOBAL_MOUSE_ID
        || which == sdl3::sys::touch::SDL_TOUCH_MOUSEID.0
        || which == sdl3::sys::pen::SDL_PEN_MOUSEID.0
    {
        return None;
    }
    let pos = known.iter().position(|&id| id == which).unwrap_or_else(|| {
        known.push(which);
        log::debug!("new mouse id {which} assigned to slot {}", known.len());
        known.len() - 1
    });
    u8::try_from(pos + 1).ok()
}

/// Slot of the pad that produced `event`, if it came from one.
///
/// Slots follow connection order and are stable while a pad stays plugged in:
/// unplugging one shifts the pads after it down, which is the same renumbering
/// a player would expect from the cabinet's point of view.
fn event_pad_slot(event: &Event, controllers: &[sdl3::gamepad::Gamepad]) -> Option<u8> {
    let which = match event {
        Event::GamepadButtonDown { which, .. }
        | Event::GamepadButtonUp { which, .. }
        | Event::GamepadAxisMotion { which, .. } => *which,
        _ => return None,
    };
    controllers
        .iter()
        .position(|c| c.id().is_ok_and(|id| id == which))
        .map(pad_slot_of)
}

/// Initialize SDL, applying the hints that have to be set before init.
///
/// Split out of [`run`] because the audio rate has to be negotiated before the
/// machine is constructed — devices read it when they build their resamplers —
/// and that needs SDL up. `main` initializes once and hands the context here.
pub fn init_sdl() -> sdl3::Sdl {
    // Enable controller backends before SDL init — needed for Xbox on macOS
    sdl3::hint::set("SDL_JOYSTICK_HIDAPI", "1");
    sdl3::hint::set("SDL_JOYSTICK_HIDAPI_XBOX", "1");
    sdl3::hint::set("SDL_JOYSTICK_MFI", "1");

    // No equivalent of SDL2's SDL_MOUSE_RELATIVE_MODE_WARP: SDL3 removed the
    // toggle and falls back to warp-based relative mode itself where raw
    // input is unavailable. A macOS trackpad is an absolute device, so the
    // locked cursor never reports movement, which breaks trackball/spinner
    // games (Crystal Castles, Missile Command, Tempest, ...): the case this
    // workaround was for. See https://github.com/libsdl-org/SDL/issues/5340;
    // that behavior wants a check on a Mac.
    sdl3::init().expect("Failed to initialize SDL3")
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    sdl_context: sdl3::Sdl,
    mut machine: Box<dyn FrontendMachine>,
    bindings: &mut BindingSet,
    scale: u32,
    fullscreen: bool,
    save_path: &Path,
    screenshot_dir: &Path,
    movie_dir: &Path,
    rom_digest: [u8; 32],
    rom_set: &str,
    machine_name: &str,
    start_in_debug: bool,
    start_in_profile: bool,
    no_mouse_grab: bool,
    record_wav: Option<&str>,
    movie_path: Option<&Path>,
    no_verify: bool,
    // `--record PATH`: arm an input-movie recording before the first frame and
    // write it there on exit.
    record_movie_path: Option<&Path>,
    // `rebuild_machine` builds a machine from ROM exactly as the harness does.
    // Arming a movie recording needs one: `reset()` is a reset button, not a
    // power cycle, so recording on a reset live machine starts somewhere replay
    // cannot reconstruct. Shared, because the debug socket's engine keeps it
    // as its cold boot.
    rebuild_machine: crate::debug_attach::BaseBuild,
    // `--debug-socket PATH` and its ELF files.
    debug: Option<crate::debug_attach::DebugOptions>,
    state: &mut crate::state::State,
) -> Box<dyn FrontendMachine> {
    let sdl_video = sdl_context.video().expect("Failed to init SDL video");
    // Which backend SDL settled on, because the choice is not obvious and the
    // fallback is silent. On a Wayland session SDL takes X11 through XWayland
    // unless the compositor advertises `wp_fifo_manager_v1`, which it wants for
    // frame pacing and which niri does not provide, so a Wayland desktop can
    // quietly run the emulator on XWayland. `SDL_VIDEO_DRIVER` overrides it.
    log::info!(
        "SDL video driver: {} (set SDL_VIDEO_DRIVER to override)",
        sdl_video.current_video_driver()
    );
    let sdl_audio = sdl_context.audio().expect("Failed to init SDL audio");
    let sdl_mouse = sdl_context.mouse();

    // Initialize the gamepad subsystem for joypad support. Pads are enumerated
    // by joystick id rather than index: an id stays with its pad while it is
    // plugged in.
    let gamepad_subsystem = sdl_context.gamepad().expect("Failed to init SDL gamepad");

    // Load community controller database (gamecontrollerdb.txt) if present.
    // Download from: https://github.com/mdqinc/SDL_GameControllerDB
    let db_paths: Vec<std::path::PathBuf> = {
        let mut paths = vec![std::path::PathBuf::from("gamecontrollerdb.txt")];
        if let Some(home) = std::env::var_os("HOME") {
            paths.push(std::path::Path::new(&home).join(".config/phosphor/gamecontrollerdb.txt"));
        }
        paths
    };
    for path in &db_paths {
        if path.exists() {
            match gamepad_subsystem.load_mappings(path) {
                Ok(n) => log::debug!("loaded {n} controller mappings from {}", path.display()),
                Err(e) => log::warn!("failed to load {}: {e}", path.display()),
            }
        }
    }
    let mut controllers: Vec<sdl3::gamepad::Gamepad> = Vec::new();
    // Mouse device ids seen so far, in first-seen order, backing the
    // per-mouse trackball slots (see `event_mouse_slot`).
    let mut known_mice: Vec<u32> = Vec::new();
    // A Wayland session merges a seat's mice into one pointer, so a machine
    // whose trackballs belong to different players reads the mice from evdev
    // instead (see `evdev_mice`). That holds under either SDL backend: SDL
    // picks X11 through XWayland when the compositor lacks wp_fifo_manager_v1
    // (niri does), and XWayland exposes the seat as one pointer device too.
    // Nowhere else needs it: native X11, Windows and macOS report each mouse
    // through SDL.
    let wayland_session = sdl_video.current_video_driver() == "wayland"
        || std::env::var_os("WAYLAND_DISPLAY").is_some();
    let mut evdev_mice = (wayland_session
        && input::mouse_axes_need_slots(machine.input_controls()))
    .then(crate::evdev_mice::EvdevMice::open);
    // Tracked from window events; the window is focused when it opens.
    let mut window_focused = true;
    match gamepad_subsystem.gamepads() {
        Ok(ids) => {
            if ids.is_empty() {
                log::debug!("no gamepads detected");
            }
            for id in ids {
                let name = gamepad_subsystem
                    .name_for_id(id)
                    .unwrap_or_else(|_| "unknown".into());
                if gamepad_subsystem.is_gamepad(id) {
                    match gamepad_subsystem.open(id) {
                        Ok(gc) => {
                            log::debug!(
                                "gamepad {id:?}: {}",
                                gc.name().as_deref().unwrap_or(&name)
                            );
                            controllers.push(gc);
                        }
                        Err(_) => {
                            log::warn!("gamepad {id:?}: {name} (failed to open)");
                        }
                    }
                } else {
                    log::debug!("joystick {id:?}: {name} (not a gamepad)");
                }
            }
        }
        Err(e) => log::warn!("failed to list gamepads: {e}"),
    }

    // `render_frame` fills a native (pre-orientation) framebuffer; the frontend
    // applies the machine's declared orientation centrally (see the raster path
    // below). For a machine declaring a 90°/270° rotation the *displayed* texture
    // swaps axes; the window is then sized to the machine's target display aspect
    // (4:3 tube, rotated to 3:4 for portrait cabinets) so the GPU corrects pixel
    // aspect at presentation time. `view_aspect` (as-viewed w/h) drives every
    // letterbox. Machines that still bake rotation report already-rotated dims
    // and return NORMAL, so the displayed size equals the native size for them.
    let (width, height) = machine.display_size();
    let rotated = machine.orientation().swaps_axes();
    let (disp_w, disp_h) = if rotated {
        (height, width)
    } else {
        (width, height)
    };
    let (win_w, win_h, view_aspect) =
        presentation(width, height, machine.display_aspect(), rotated);
    let window_pos = state.window_x.zip(state.window_y);
    let mut video = Video::new(
        &sdl_video,
        "Phosphor Emulator",
        width,
        height,
        disp_w,
        disp_h,
        win_w,
        win_h,
        scale,
        window_pos,
        fullscreen,
    );
    let mut event_pump = sdl_context.event_pump().expect("Failed to get event pump");
    // Latched pad-axis state, so a stick resting inside its deadzone stops
    // re-asserting "released" over whatever the player is holding.
    let mut dispatch_state = input::DispatchState::default();
    let mut host_bindings: HostBindings = state.host_bindings.clone();

    // Warn about machine controls a hotkey shadows. The frontend arms match
    // first, so without this the control is simply dead with nothing logged.
    {
        let machine_keys: Vec<Scancode> = bindings
            .all_physical()
            .filter_map(|p| match p {
                PhysicalInput::Key(sc) => Some(sc),
                _ => None,
            })
            .collect();
        // Pad buttons too, since a host action bound to one shadows the
        // machine's button exactly as a bare key shadows its key.
        let machine_pads: Vec<sdl3::gamepad::Button> = bindings
            .all_physical()
            .filter_map(|p| match p {
                PhysicalInput::PadButton(b) => Some(b),
                _ => None,
            })
            .collect();
        let panel_key = host_bindings
            .key_for(HostAction::ToggleSettingsPanel)
            .map(crate::host_keys::chord_label)
            .unwrap_or_else(|| "unbound".to_string());
        for (action, input) in
            crate::host_keys::conflicts(&host_bindings, &machine_keys, &machine_pads)
        {
            log::warn!(
                "{input} is the '{}' hotkey, so {machine_name} cannot see it. \
                 Rebind either side in the settings panel ({panel_key}).",
                action.label()
            );
        }
    }

    // The sheet of colored plastic this cabinet had in front of its tube, if it
    // had one. Loaded once: it is part of the cabinet and cannot change while
    // the game runs, and both renderers keep it as a texture rather than being
    // handed it per frame.
    let screen_overlay = crate::screen_overlay::ScreenOverlay::for_machine(machine_name);
    if let Some(o) = &screen_overlay {
        log::info!("{machine_name}: color overlay '{}'", o.name);
    }
    video.set_overlay(screen_overlay.as_ref());

    // Detect vector display machines and create GL renderer.
    let mut vector_renderer = machine
        .vector_display_list()
        .map(|_| crate::vector_gl::VectorRenderer::new());
    if let Some(r) = vector_renderer.as_mut() {
        r.set_overlay(screen_overlay.as_ref());
    }

    let audio_state = crate::audio::init(
        &sdl_audio,
        machine.audio_sample_rate(),
        machine.audio_channels(),
    );
    let mut audio_started = false;
    // Say each once. These are standing conditions, not per-frame events.
    let mut audio_overrun_reported = false;
    let mut audio_underrun_reported = false;
    /// Grace period after playback starts, before the ring's fault counters are
    /// believed. See where it is consumed for why.
    const AUDIO_SETTLE: Duration = Duration::from_secs(3);
    let mut audio_settled_at: Option<Instant> = None;
    let mut audio_fault_baseline = (0u64, 0u64);

    let buffer_size = (width * height * 3) as usize;
    // The native buffer `render_frame` fills. There is no second, oriented
    // buffer any more: the CRT stage applies the machine's declared orientation
    // on the GPU, and the two capture paths that need an oriented frame on the
    // CPU go through the harness helper, which allocates its own.
    let mut framebuffer = vec![0u8; buffer_size];
    // Sized for a frame of the machine's audio with room to spare, so the drain
    // loop below normally completes in one pass. It is correctness-neutral —
    // the loop runs until the machine is empty whatever this holds — but a
    // buffer that fits keeps the common path to a single call.
    let mut audio_scratch =
        vec![
            0i16;
            ((machine.audio_sample_rate() as usize * machine.audio_channels() as usize) / 30)
                .clamp(2048, 1 << 16)
        ];
    // Optional live-gameplay audio recording: tee every produced sample here and
    // write the WAV on exit. `Some` only when `--record-wav` was passed.
    let mut audio_recording: Option<Vec<i16>> = record_wav.map(|_| Vec::new());

    let frame_duration = Duration::from_secs_f64(1.0 / machine.frame_rate_hz());
    let mut next_frame_time = Instant::now() + frame_duration;
    let mut throttle = true;
    let mut last_render_time = Instant::now();
    // Combined panel width the window was last sized for. The debug panel's
    // columns size themselves to their content, so this changes when a tab
    // does — not only when a panel opens or closes.
    let mut last_panels_width: u32 = 0;

    // FPS overlay state
    let mut show_fps = false;
    let mut fps_text = String::new();
    let mut fps_smoothed: f64 = machine.frame_rate_hz();
    let mut fps_last_instant = Instant::now();

    // Profiler state
    let mut profile_state = crate::profile::ProfileState::new();

    // Input settings panel (Shift+F1 to toggle); only meaningful for machines
    // with typed controls.
    let mut settings_state = SettingsState::default();
    let has_typed_controls = !machine.input_controls().is_empty();

    // Interactive Rhai console panel (Ctrl+` to toggle).
    let mut console_state = ConsoleState::default();

    // DIP switch panel (` to toggle); only for machines with DIP banks.
    let has_dip = !machine.dip_banks().is_empty();

    // Mouse grab for trackball games
    let has_analog = machine
        .input_controls()
        .iter()
        .any(|c| matches!(c.kind, InputKind::AnalogAxis { .. }));
    let mut mouse_grabbed = false;
    if has_analog && !no_mouse_grab {
        video.set_relative_mouse_mode(&sdl_mouse, true);
        mouse_grabbed = true;
    }

    // Debug state
    let has_debug = machine.debug_bus().is_some();
    let mut debug_state = DebugState::new();
    if let Some(bus) = machine.debug_bus() {
        debug_state.refresh(bus);
    }
    if start_in_debug && has_debug {
        debug_state.active = true;
        debug_state.run_mode = RunMode::Paused;
    }
    if start_in_profile {
        machine.set_profiling(true);
        profile_state.start();
    }
    // Resize window if any side panels are active at startup
    {
        let panels = panels_width(
            &debug_state,
            &profile_state,
            &settings_state,
            &console_state,
        );
        if panels > 0 {
            video.resize_window(win_w * scale + panels, win_h * scale);
        }
    }

    // Move the machine into a session so the console can drive the *live*
    // machine through the same bindings the headless runner uses. The emulator
    // reaches the machine via `sess.machine_mut()` each frame; the console holds
    // a clone of the same `Rc` and evaluates scripts after the frame.
    let session: Machine = Rc::new(RefCell::new(DebugSession::from_machine(machine)));

    // The debug socket attaches before the first frame, so the engine's
    // history covers the session from power-on. A socket that was asked for
    // and cannot be served is fatal: the agent waiting on it would otherwise
    // see nothing and the window would not say why.
    let mut debug_attach = debug.map(|o| {
        match crate::debug_attach::DebugAttach::start(
            &o.socket,
            o.elfs,
            Rc::clone(&session),
            rebuild_machine.clone(),
            machine_name,
        ) {
            Ok(mut a) => {
                log::info!(
                    "Debug socket at {}: attach with phosphor-mcp --attach {}",
                    a.path().display(),
                    a.path().display()
                );
                if movie_path.is_some() {
                    a.note_unreplayable("a movie replays its own input");
                }
                a
            }
            Err(e) => {
                eprintln!("--debug-socket: {e}");
                std::process::exit(1);
            }
        }
    });

    // Console engine: reuse the script crate's engine builder, but route its
    // print/debug output into the console scrollback instead of stdout.
    let console_output: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let mut console_engine = phosphor_script::build_engine();
    {
        let out = console_output.clone();
        console_engine.on_print(move |text| out.borrow_mut().push(text.to_string()));
        let out = console_output.clone();
        console_engine.on_debug(move |text, _src, _pos| out.borrow_mut().push(text.to_string()));
    }
    let mut console_scope = rhai::Scope::new();
    console_scope.push("m", Rc::clone(&session));

    let mut movie_capture =
        crate::movie::MovieCapture::new(movie_dir, machine_name, rom_set, rom_digest);
    if let Some(path) = record_movie_path {
        movie_capture.set_output_path(path);
    }

    // The window's confirmation of each host action, beside the log line.
    let mut notices = crate::overlay::Notices::default();

    // Playback binds before the first frame, resetting to power-on: a movie
    // carries no save state and replays only from there. A bad movie is fatal
    // rather than a warning — the session was launched to watch it, and silently
    // running live input instead would look like the replay diverged.
    let mut movie_playback = movie_path.map(|p| {
        let movie = if no_verify {
            crate::movie::load_for_playback_lenient(p, machine_name)
        } else {
            crate::movie::load_for_playback(p, machine_name, rom_digest)
        }
        .unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(1);
        });
        let (frames, records) = (movie.header.frames, movie.records.len());
        let mut sess = session.borrow_mut();
        let playback =
            crate::movie::MoviePlayback::bind(movie, sess.machine_mut()).unwrap_or_else(|e| {
                eprintln!("binding movie {}: {e}", p.display());
                std::process::exit(1);
            });
        log::info!(
            "Movie: replaying {frames} frame(s), {records} record(s) from {}",
            p.display()
        );
        playback
    });

    // The finished replay's readout, kept after the unbind until the next
    // movie starts. Playback binds once, before the first frame, so nothing
    // clears this mid-session today.
    let mut movie_ended: Option<String> = None;

    // Set by the movie-record hotkey, serviced at the top of the next
    // iteration. The rebuild cannot
    // happen in the event handler: the machine is borrowed out of the session
    // for the whole loop body, and arming has to replace it wholesale.
    //
    // `--record` arms through this same flag rather than a path of its own, so
    // a recording started from the command line and one started from the hotkey
    // begin identically: both rebuild from ROM, which is what makes the
    // starting state something replay can reconstruct. Setting it here means
    // the first serviced iteration arms, before any frame has run.
    let mut arm_requested = record_movie_path.is_some();

    // Same deferral, for the same reason: a hard reset replaces the machine
    // wholesale and cannot run while it is borrowed for the frame.
    let mut hard_reset_requested = false;

    // Carries a resync request from a loop-top rebuild into that iteration's
    // `needs_resync`, which is declared below the rebuild.
    let mut pending_resync = false;

    // The session command queue. Hotkeys and panels submit; the drain after
    // the event poll executes.
    let mut commands = crate::session::SessionState::default();

    // The rewind checkpoint ring. Volatile session state: never persisted,
    // and cleared by any rebuild, since a snapshot from the old machine would
    // be refused by the new one and should not be offered in the first place.
    let mut rewind = phosphor_script::RewindRing::new();
    // Take the pinned start on the first serviced iteration, and again after
    // every rebuild. Deferred like the rebuilds themselves, because it needs
    // the session and the loop body holds the machine borrowed out of it.
    let mut pin_start_requested = true;
    // Where a rewind landed, shown over the picture for as long as the machine
    // stays held there. The notice beside it fades after 2.5 s, which is right
    // for confirming an action and wrong for aiming one: a player scrubbing
    // back needs the position in front of them the whole time. Cleared when
    // the machine runs again, since the picture is then live and the readout
    // would be describing a moment that has gone.
    let mut rewind_readout: Option<String> = None;

    'main: loop {
        let t0 = Instant::now();

        if hard_reset_requested {
            hard_reset_requested = false;
            // A power cycle, not the reset button. `reset()` leaves state behind
            // and measurably so (see `MovieCapture::arm_fresh`), which is the
            // whole difference between the two reset keys.
            //
            // Battery-backed RAM survives a power cycle on the real board, and
            // building from ROM does not reload it, so the live NVRAM and DIPs
            // are carried across. Skipping that would not merely reset the
            // machine: `main` writes the machine's NVRAM back on exit, so the
            // blank would overwrite the player's saved file.
            let (nvram, dip) = {
                let sess = session.borrow();
                crate::movie::MovieCapture::starting_conditions(sess.machine())
            };
            let mut fresh = rebuild_machine();
            crate::movie::MovieCapture::adopt_conditions(&mut *fresh, nvram.as_deref(), &dip);
            *session.borrow_mut() = DebugSession::from_machine(fresh);
            if let Some(a) = debug_attach.as_mut() {
                a.rebuilt(nvram, dip);
            }
            debug_state.frame_count = 0;
            // A rebuild replaces the machine without its watchpoints or
            // trace settings; the UI still lists them, so re-apply both.
            debug_state.watchpoints_dirty = true;
            debug_state.trace_enabled_dirty = true;
            // The new machine's ports start clear and a key held across the
            // rebuild raises no fresh KeyDown, so it would be dead until
            // released and pressed again.
            pending_resync = true;
            // The old machine's checkpoints would be refused by the new one,
            // and a power cycle is a new timeline in any case.
            rewind.clear();
            pin_start_requested = true;
            log::info!("Hard reset: machine rebuilt from ROM");
            notices.info("Hard reset");
        }

        if arm_requested {
            arm_requested = false;
            let (nvram, dip) = {
                let sess = session.borrow();
                crate::movie::MovieCapture::starting_conditions(sess.machine())
            };
            // Build from ROM, exactly as Harness::from_movie will on replay, so
            // the recording's starting state is identical by construction rather
            // than by hoping reset() is thorough.
            let mut fresh = rebuild_machine();
            let conditions = debug_attach.is_some().then(|| (nvram.clone(), dip.clone()));
            movie_capture.arm_fresh(&mut *fresh, nvram, dip);
            *session.borrow_mut() = DebugSession::from_machine(fresh);
            if let (Some(a), Some((nvram, dip))) = (debug_attach.as_mut(), conditions) {
                a.rebuilt(nvram, dip);
            }
            debug_state.frame_count = 0;
            // Same re-apply as the hard-reset rebuild above: a fresh machine
            // carries neither watchpoints nor trace settings.
            debug_state.watchpoints_dirty = true;
            debug_state.trace_enabled_dirty = true;
            // Same as the hard reset, and rewind is refused for the whole take
            // anyway: a rewind mid-recording would break the movie's flat
            // forward trace from power-on.
            rewind.clear();
            pin_start_requested = true;
            log::info!("{}", movie_capture.armed_message());
            notices.info("Recording movie from power-on");
        }

        // Derived every iteration, never stored: a finished playback counts
        // as Live for guard purposes (the "ended" readout shows on the
        // final frame).
        let take_mode = movie_mode(
            movie_capture.is_recording(),
            movie_playback.as_ref().is_some_and(|pb| !pb.finished()),
        );

        // Pin the start of the timeline, outside the ring so no amount of play
        // evicts it. Done here, before the machine is borrowed out of the
        // session, and skipped during a take: a recording holds rewind off for
        // its whole length, so a ring that grew during one would only be
        // memory nobody can reach.
        if pin_start_requested && take_mode == MovieMode::Live && debug_attach.is_none() {
            pin_start_requested = false;
            match session.borrow().snapshot() {
                Ok(snapshot) => rewind.pin_start(0, snapshot),
                // A machine with no save-state support, which is not an error
                // worth a notice: rewind simply has nothing to offer, and the
                // first Shift+F4 says so.
                Err(e) => log::debug!("rewind: no start checkpoint: {e}"),
            }
        }

        let mut sess = session.borrow_mut();
        // Reassigned after a frame the debug socket's engine runs, which needs
        // the session free.
        let mut machine: &mut dyn FrontendMachine = sess.machine_mut();

        // Movie-mode transitions, observed every iteration before any work
        // runs. Entering a take suspends watchpoints with a notice; the
        // return to live play re-applies the UI set through the normal
        // dirty sync, which stays suppressed while suspension holds.
        let was_suspended = debug_state.watchpoints_suspended;
        let now_suspended = take_mode != MovieMode::Live;
        if now_suspended && !was_suspended {
            machine.clear_all_watchpoints();
            while machine.take_watchpoint_hit().is_some() {}
            debug_state.watchpoints_suspended = true;
            log::info!(
                "PC, cycle, and watchpoint breaks are suspended while recording or replaying; the frame breakpoint still applies"
            );
            notices.info(
                "PC, cycle, and watchpoint breaks suspended (frame breakpoint still applies)",
            );
        } else if !now_suspended && was_suspended {
            debug_state.watchpoints_suspended = false;
            debug_state.watchpoints_dirty = true;
        }

        // Set when something invalidates the machine's idea of held input
        // (reset, state load, focus regain, controller unplug). Reconciled once
        // after the event batch, because reading live device state needs
        // `event_pump` back from `poll_iter`'s borrow.
        let mut needs_resync = std::mem::take(&mut pending_resync);

        // While a movie plays it is the ONLY source of input, so every path that
        // reconciles the machine against physical devices has to be off. Those
        // paths are exactly why an unguarded replay differs run to run: losing
        // focus clears whatever the movie was holding, regaining it injects
        // whichever keys happen to be down, and a controller unplugged mid-run
        // does both. None of that is in the recording.
        let replaying = movie_playback.is_some();

        // Per-device mouse motion from evdev. It is read only while the
        // window has the grabbed mouse, since evdev sees motion meant for
        // other windows too, and drained otherwise so none of that lands
        // later. Reading assigns slots in first-motion order, but the motion
        // drives the game only once evdev is engaged: two different mice
        // have moved, and a binding tells mice apart. Until then SDL's
        // pointer drives it as before.
        let evdev_motion = match evdev_mice.as_mut() {
            Some(mice) if mouse_grabbed && window_focused => mice.poll(),
            Some(mice) => {
                mice.discard();
                Vec::new()
            }
            None => Vec::new(),
        };
        let evdev_engaged = evdev_mice.as_ref().is_some_and(|m| m.engaged())
            && bindings.has_slot_bound_mouse_axes();
        let evdev_motion = if evdev_engaged {
            evdev_motion
        } else {
            Vec::new()
        };
        // Each evdev report becomes a synthetic motion event carrying its
        // slot, so it reaches rebind capture, dispatch, movie recording and
        // playback suppression by exactly the path SDL motion takes.
        let evdev_events = evdev_motion.into_iter().map(|(slot, xrel, yrel)| {
            let event = Event::MouseMotion {
                timestamp: 0,
                window_id: 0,
                which: 0,
                mousestate: sdl3::mouse::MouseState::from_sdl_state(0),
                x: 0.0,
                y: 0.0,
                xrel,
                yrel,
            };
            (event, Some(slot))
        });

        // Poll all pending SDL events, translate to machine input
        for (event, evdev_slot) in event_pump
            .poll_iter()
            .map(|event| (event, None))
            .chain(evdev_events)
        {
            match event {
                Event::Window {
                    win_event: WindowEvent::FocusGained,
                    ..
                } => window_focused = true,
                Event::Window {
                    win_event: WindowEvent::FocusLost,
                    ..
                } => window_focused = false,
                _ => {}
            }
            if evdev_slot.is_none() {
                // Forward every SDL event to egui first. Synthetic evdev
                // motion has no pointer position to give it.
                video.process_event(event.clone());
                // While evdev is engaged, SDL's motion is the seat's merged
                // pointer: egui's alone, never the game's.
                if evdev_engaged && matches!(event, Event::MouseMotion { .. }) {
                    continue;
                }
            }
            // Slot of the mouse that produced this event, for per-device
            // trackball routing and per-device rebind capture below.
            let mouse_slot = evdev_slot.or_else(|| event_mouse_slot(&event, &mut known_mice));

            // Hotkey capture: claim the next key press for the host action the
            // settings panel is waiting on. Must precede the hotkey arms, or
            // pressing e.g. F5 would reset instead of binding.
            if let Some(action) = settings_state.capturing_host {
                match &event {
                    Event::KeyDown {
                        scancode: Some(Scancode::Escape),
                        ..
                    } => {
                        settings_state.capturing_host = None;
                        continue;
                    }
                    // Shift is half of a chord, never a binding on its own. It
                    // presses first and produces its own KeyDown, so capturing
                    // the first press unconditionally would bind Shift and end
                    // the capture before the user reached the key they meant.
                    // Wait for a non-modifier and take the modifier state with
                    // it.
                    Event::KeyDown {
                        scancode: Some(sc),
                        keymod,
                        repeat: false,
                        ..
                    } if !crate::host_keys::is_modifier(*sc) => {
                        settings_state
                            .pending_host_rebind
                            .push((action, HostChord::from_event(*sc, *keymod)));
                        settings_state.capturing_host = None;
                        continue;
                    }
                    // The modifier's own press is swallowed rather than passed
                    // on, so holding shift to build a chord does not also reach
                    // the game.
                    Event::KeyDown {
                        scancode: Some(sc), ..
                    } if crate::host_keys::is_modifier(*sc) => continue,
                    // A pad button binds too, which is the whole point of the
                    // pad arm: a player holding a controller can give rewind a
                    // button and never reach for the keyboard. It costs the
                    // machine that button, which the conflict report says at
                    // the next launch.
                    Event::GamepadButtonDown { button, .. } => {
                        settings_state
                            .pending_host_rebind
                            .push((action, HostChord::from_pad(*button)));
                        settings_state.capturing_host = None;
                        continue;
                    }
                    _ => {}
                }
            }

            // Rebind capture: while awaiting an input for a control, consume the
            // next bindable press (Esc cancels) instead of routing it to the game.
            if let Some(target) = settings_state.capturing {
                match &event {
                    Event::KeyDown {
                        scancode: Some(Scancode::Escape),
                        ..
                    } => {
                        settings_state.capturing = None;
                        continue;
                    }
                    _ => {
                        let analog_target = machine.input_controls().iter().any(|c| {
                            c.id == target && matches!(c.kind, InputKind::AnalogAxis { .. })
                        });
                        if let Some(physical) =
                            capture_physical(&event, analog_target, mouse_grabbed, mouse_slot)
                        {
                            bindings.rebind(machine.input_controls(), target, physical);
                            settings_state.capturing = None;
                            continue;
                        }
                    }
                }
            }

            // While the console is open, keyboard goes to it (egui already
            // received the event above). Suppress game input and other hotkeys,
            // but still allow closing the console and quitting.
            if console_state.visible {
                match &event {
                    Event::Quit { .. } => break 'main,
                    Event::KeyDown {
                        scancode: Some(Scancode::Grave),
                        keymod,
                        repeat: false,
                        ..
                    } if keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD) => {
                        console_state.toggle();
                        video.resize_window(
                            win_w * scale
                                + panels_width(
                                    &debug_state,
                                    &profile_state,
                                    &settings_state,
                                    &console_state,
                                ),
                            win_h * scale,
                        );
                    }
                    Event::KeyDown {
                        scancode: Some(Scancode::Escape),
                        repeat: false,
                        ..
                    } => {
                        console_state.toggle();
                        video.resize_window(
                            win_w * scale
                                + panels_width(
                                    &debug_state,
                                    &profile_state,
                                    &settings_state,
                                    &console_state,
                                ),
                            win_h * scale,
                        );
                    }
                    _ => {}
                }
                continue;
            }

            // A focused egui text field owns the keyboard. Game input has always
            // honoured that (`DispatchCtx::egui_wants_keyboard`), but it is
            // checked in the *last* arm below, so every hotkey matched ahead of
            // it and fired while the user was typing: a `7` in the debug panel's
            // watch-address field stepped a cycle. Drop the press here instead,
            // above all of them, except on the keys egui makes no use of.
            //
            // `KeyDown` only. Releases must keep flowing for the reason
            // `input::dispatch` gives: a key held when egui takes focus needs its
            // release, or the button sticks on.
            if video.wants_keyboard()
                && let Event::KeyDown {
                    scancode: Some(sc), ..
                } = &event
                && !crate::host_keys::survives_text_entry(*sc)
            {
                continue;
            }

            // Resolve the press to a host action once, here, rather than in
            // every arm below. Chords are matched on the exact modifier state,
            // so bare F5 and Shift+F5 are different bindings; doing that per arm
            // is nineteen chances to forget the modifier and have one of the
            // pair silently shadow the other.
            let hot = match &event {
                Event::KeyDown {
                    scancode: Some(sc),
                    keymod,
                    ..
                } => {
                    let chord = HostChord::from_event(*sc, *keymod);
                    // `RUST_LOG=info,phosphor::emulator=debug` prints what
                    // each press resolved to. A hotkey that does the wrong
                    // thing is otherwise invisible from outside: a chord that
                    // loses its modifier resolves to a real, different action
                    // and that action runs normally, which looks like the
                    // binding table being wrong rather than the modifier never
                    // arriving.
                    //
                    // `log_enabled!` guards the `mod_state()` round trip to
                    // SDL, which is not free and runs on every key event.
                    if log::log_enabled!(log::Level::Debug) {
                        let live = sdl_context.keyboard().mod_state();
                        log::debug!(
                            "key: {:?} event_mod={:?} live_mod={:?} -> chord(shift={}) -> {:?}",
                            sc,
                            *keymod,
                            live,
                            chord.shift_held(),
                            host_bindings.action_for(chord)
                        );
                    }
                    host_bindings.action_for(chord)
                }
                // A pad button reaches the hotkeys too, so a player holding a
                // controller can rebind one to an action and never put it
                // down. No action defaults to a pad, so this resolves to
                // `None` until somebody binds one in the settings panel.
                Event::GamepadButtonDown { button, .. } => {
                    host_bindings.action_for(HostChord::from_pad(*button))
                }
                _ => None,
            };

            // Whether this press is a key autorepeat. The arms below that want
            // one press per press test it rather than patterning on
            // `Event::KeyDown { repeat: false, .. }`, because `hot` now also
            // resolves from a pad button, and an arm that insisted on a
            // `KeyDown` would quietly never fire for a pad binding. SDL sends
            // no repeats for a pad button, so a pad press is never a repeat.
            let hot_repeat = matches!(&event, Event::KeyDown { repeat: true, .. });

            match event {
                Event::Quit { .. } => break 'main,

                _ if hot == Some(HostAction::Quit) => break 'main,

                // Toggle the debug panel
                _ if !hot_repeat && has_debug && hot == Some(HostAction::ToggleDebugPanel) => {
                    debug_state.active = !debug_state.active;
                    if debug_state.active {
                        if let Some(bus) = machine.debug_bus() {
                            debug_state.refresh(bus);
                        }
                        // Opening pauses, and records whether the machine was
                        // already held: closing restores that stored state
                        // instead of forcing a resume.
                        commands.note_debug_panel(true, &mut debug_state);
                    } else {
                        commands.note_debug_panel(false, &mut debug_state);
                    }
                    video.resize_window(
                        win_w * scale
                            + panels_width(
                                &debug_state,
                                &profile_state,
                                &settings_state,
                                &console_state,
                            ),
                        win_h * scale,
                    );
                }

                // Step one instruction (debug + paused). The step keys are
                // ordered by granularity and all of them are rebindable, so
                // `host_keys::DEFAULTS` is the authority for which is which.
                _ if !hot_repeat
                    && debug_state.active
                    && debug_state.run_mode == RunMode::Paused
                    && hot == Some(HostAction::StepInstruction) =>
                {
                    // Queued; the drain refuses it during a take and arms
                    // the mode for execute_frame otherwise.
                    commands.submit(crate::session::SessionCommand::StepInstruction);
                }

                // Step one cycle (debug + paused). Queued; the drain
                // refuses it during a take and arms the mode for
                // execute_frame otherwise.
                _ if !hot_repeat
                    && debug_state.active
                    && debug_state.run_mode == RunMode::Paused
                    && hot == Some(HostAction::StepCycle) =>
                {
                    commands.submit(crate::session::SessionCommand::StepCycle);
                }

                // Step frame — run one frame, pause at the next frame start
                // (debug + paused). Queued; the drain arms the mode and the
                // next `execute_frame` runs exactly one frame.
                _ if !hot_repeat
                    && debug_state.active
                    && debug_state.run_mode == RunMode::Paused
                    && hot == Some(HostAction::StepFrame) =>
                {
                    commands.submit(crate::session::SessionCommand::StepFrame);
                }

                // Toggle run <-> pause with the debugger open. F8 stays a
                // debugger-modal key: with the debugger closed the game
                // keeps the key, as `HostAction` documents. Queued like F5;
                // the drain resolves it.
                _ if !hot_repeat
                    && debug_state.active
                    && hot == Some(HostAction::ToggleDebugPause) =>
                {
                    commands.submit(crate::session::SessionCommand::TogglePause);
                }

                // ?: Toggle the key legend (works with no other panel open)
                _ if !hot_repeat && hot == Some(HostAction::ToggleKeyLegend) => {
                    settings_state.legend_visible = !settings_state.legend_visible;
                }

                // Soft reset: the reset button on the cabinet. Queued; the
                // drain after the poll executes it (and refuses it during a
                // take) so the order against game input is defined.
                _ if !hot_repeat && hot == Some(HostAction::Reset) => {
                    commands.submit(crate::session::SessionCommand::ResetSoft);
                }

                // Service mode: latch the machine's service switch and
                // reset, like MAME's Service Mode DIP. Queued; the drain
                // flips the latch and resets, and the resync below asserts
                // it on the way back up.
                _ if !hot_repeat && hot == Some(HostAction::ToggleServiceMode) => {
                    commands.submit(crate::session::SessionCommand::ToggleServiceMode);
                }

                // Hard reset: the power switch. Queued for the same reason;
                // the drain returns a rebuild the loop top services.
                _ if !hot_repeat && hot == Some(HostAction::HardReset) => {
                    commands.submit(crate::session::SessionCommand::ResetHard);
                }

                // Record input movie. Arming resets to power-on, because a
                // movie carries no save state and can only be replayed from
                // there; stopping writes the file. Queued; the drain stops
                // a live recording, refuses arming during a replay, and
                // returns a rebuild for arming otherwise.
                _ if !hot_repeat && hot == Some(HostAction::MovieRecord) => {
                    commands.submit(crate::session::SessionCommand::MovieRecordToggle);
                }

                // Quick save. Queued; the drain executes it, so a save and
                // game input in the same batch keep a defined order.
                _ if !hot_repeat && hot == Some(HostAction::QuickSave) => {
                    commands.submit(crate::session::SessionCommand::SaveState);
                }

                // Quick load. Queued for the same reason; the drain refuses
                // it during a take and resyncs after it.
                _ if !hot_repeat && hot == Some(HostAction::QuickLoad) => {
                    commands.submit(crate::session::SessionCommand::LoadState);
                }

                // Toggle the profiler
                _ if !hot_repeat && hot == Some(HostAction::ToggleProfiler) => {
                    if profile_state.active {
                        machine.set_profiling(false);
                        match profile_state.stop() {
                            Ok(msg) => {
                                log::info!("{msg}");
                                notices.info(msg);
                            }
                            Err(e) => {
                                log::error!("{e}");
                                notices.error(e);
                            }
                        }
                    } else {
                        machine.set_profiling(true);
                        profile_state.start();
                    }
                    video.resize_window(
                        win_w * scale
                            + panels_width(
                                &debug_state,
                                &profile_state,
                                &settings_state,
                                &console_state,
                            ),
                        win_h * scale,
                    );
                }

                // Shift+F1: Toggle input settings panel (machines with typed controls)
                _ if !hot_repeat
                    && has_typed_controls
                    && hot == Some(HostAction::ToggleSettingsPanel) =>
                {
                    settings_state.active = !settings_state.active;
                    settings_state.capturing = None;
                    video.resize_window(
                        win_w * scale
                            + panels_width(
                                &debug_state,
                                &profile_state,
                                &settings_state,
                                &console_state,
                            ),
                        win_h * scale,
                    );
                }

                // Ctrl+` : Toggle the interactive Rhai console.
                Event::KeyDown {
                    scancode: Some(Scancode::Grave),
                    keymod,
                    repeat: false,
                    ..
                } if keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD) => {
                    console_state.toggle();
                    video.resize_window(
                        win_w * scale
                            + panels_width(
                                &debug_state,
                                &profile_state,
                                &settings_state,
                                &console_state,
                            ),
                        win_h * scale,
                    );
                }

                // Backtick (`): Toggle DIP switch panel (machines with DIP banks)
                _ if !hot_repeat && has_dip && hot == Some(HostAction::ToggleDipPanel) => {
                    settings_state.dip_active = !settings_state.dip_active;
                    video.resize_window(
                        win_w * scale
                            + panels_width(
                                &debug_state,
                                &profile_state,
                                &settings_state,
                                &console_state,
                            ),
                        win_h * scale,
                    );
                }

                // Shift+backtick: the display knobs. Every machine has them,
                // since they are about the tube rather than about the game.
                _ if !hot_repeat && hot == Some(HostAction::ToggleDisplayPanel) => {
                    settings_state.display_active = !settings_state.display_active;
                    if settings_state.display_active {
                        // Open on whatever is actually in force, so the sliders
                        // start where the picture is rather than at a default
                        // that would jump it the moment one is touched.
                        settings_state.display = phosphor_core::core::display::display_settings();
                    }
                    video.resize_window(
                        win_w * scale
                            + panels_width(
                                &debug_state,
                                &profile_state,
                                &settings_state,
                                &console_state,
                            ),
                        win_h * scale,
                    );
                }

                _ if !hot_repeat && hot == Some(HostAction::ToggleThrottle) => {
                    throttle = !throttle;
                    if throttle {
                        next_frame_time = Instant::now() + frame_duration;
                    }
                }

                _ if !hot_repeat && hot == Some(HostAction::ToggleFps) => {
                    show_fps = !show_fps;
                    fps_smoothed = machine.frame_rate_hz();
                    fps_last_instant = Instant::now();
                }

                // Mouse grab toggle
                _ if !hot_repeat && hot == Some(HostAction::ToggleMouseGrab) => {
                    mouse_grabbed = !mouse_grabbed;
                    video.set_relative_mouse_mode(&sdl_mouse, mouse_grabbed);
                    // Ungrabbing stops mouse events reaching the game, so a
                    // button held at that moment would never see its release.
                    if !mouse_grabbed && !replaying {
                        with_input_tees(
                            machine,
                            &mut movie_capture,
                            debug_attach.as_mut().map(|a| a.observed()),
                            |m| m.release_all_inputs(),
                        );
                    }
                }

                // Pause and advance a single frame. Autorepeat is deliberate:
                // held down, this walks the machine forward a frame at a time,
                // which is the point of the key.
                //
                // It pauses first if the machine is running, so one press always
                // means "hold here, one frame on" rather than depending on which
                // state you happened to be in.
                // Pause and advance a single frame. Autorepeat is deliberate:
                // held down, this walks the machine forward a frame at a time,
                // which is the point of the key. Queued; the drain resolves
                // the auto-pause (from Running the machine holds after the
                // single frame) and runs through the unified pause state, so
                // the key also works with the debugger open.
                _ if hot == Some(HostAction::FrameAdvance) => {
                    commands.submit(crate::session::SessionCommand::AdvanceFrame);
                }

                // Step back one rewind checkpoint. Autorepeat is deliberate
                // and is the whole of the "hold to scrub" the design asked
                // for: held down, SDL repeats the press and the machine walks
                // backward a checkpoint at a time, with the OS's own key
                // repeat rate as the interval. That is why this needs no
                // key-up edge and no timer, and why `repeat: false` is absent
                // here as it is on `FrameAdvance` above.
                //
                // Queued, so several repeats inside one event batch become one
                // restore of the checkpoint they land on rather than a restore
                // each.
                _ if hot == Some(HostAction::Rewind) => {
                    commands.submit(crate::session::SessionCommand::Rewind);
                }

                // Toggle pause (frontend-level control, not a game input).
                // Queued and resolved at the drain, so two toggles in one
                // batch toggle twice.
                _ if !hot_repeat && hot == Some(HostAction::TogglePause) => {
                    commands.submit(crate::session::SessionCommand::TogglePause);
                }

                // Screenshot. Queued; the drain renders through the harness
                // helper (the one definition of "the frame this cabinet
                // displays", which the golden pins hash), applies the
                // cabinet's gel, and writes the PNG.
                _ if !hot_repeat && hot == Some(HostAction::Screenshot) => {
                    commands.submit(crate::session::SessionCommand::CaptureFrame);
                }

                // Controller hotplug. SDL also sends this for every pad that
                // was already connected when the gamepad subsystem started,
                // which the startup scan above has opened; adding those again
                // would list each pad twice, and a pad plugged in later would
                // then land in slot 3 while the first pad's duplicate drove P2.
                Event::GamepadAdded { which, .. }
                    if controllers.iter().any(|c| c.id() == Ok(which)) => {}
                Event::GamepadAdded { which, .. } => {
                    if let Ok(gc) = gamepad_subsystem.open(which) {
                        log::info!(
                            "Gamepad connected: {}",
                            gc.name().as_deref().unwrap_or("unknown")
                        );
                        controllers.push(gc);
                    }
                }

                Event::GamepadRemoved { which, .. } => {
                    controllers.retain(|c| c.id() != Ok(which));
                    log::info!("Controller disconnected");
                    // An unplugged pad sends no button-up for whatever it was
                    // holding. Clear everything, then re-assert from the pads
                    // that are still connected.
                    if !replaying {
                        with_input_tees(
                            machine,
                            &mut movie_capture,
                            debug_attach.as_mut().map(|a| a.observed()),
                            |m| m.release_all_inputs(),
                        );
                        needs_resync = true;
                    }
                }

                // Focus loss strands every held input — the window stops
                // receiving key/button releases entirely.
                Event::Window {
                    win_event: WindowEvent::FocusLost,
                    ..
                } => {
                    if !replaying {
                        with_input_tees(
                            machine,
                            &mut movie_capture,
                            debug_attach.as_mut().map(|a| a.observed()),
                            |m| m.release_all_inputs(),
                        );
                    }
                }

                Event::Window {
                    win_event: WindowEvent::FocusGained,
                    ..
                } => needs_resync = !replaying,

                // Game input — last, so every hotkey above keeps precedence.
                // Suppressed entirely during playback: a stray keypress would
                // silently make the window disagree with the movie, which is the
                // one thing a replay must not do. Host hotkeys above still work,
                // so pause, step and the debug panels stay available.
                _ if movie_playback.is_some() => {}

                other => {
                    let ctx = input::DispatchCtx {
                        egui_wants_keyboard: video.wants_keyboard(),
                        mouse_grabbed,
                        pad_slot: event_pad_slot(&other, &controllers),
                        mouse_slot,
                    };
                    // While recording, the machine is reached through a tee that
                    // captures every call on the way past. `dispatch` itself is
                    // unchanged and unaware — which is what stops a future input
                    // path from being recorded incompletely.
                    with_input_tees(
                        machine,
                        &mut movie_capture,
                        debug_attach.as_mut().map(|a| a.observed()),
                        |m| input::dispatch(&other, bindings, m, ctx, &mut dispatch_state),
                    );
                }
            }
        }

        // Drain the session command queue: the single point where queued
        // hotkey actions execute, after the poll and before resync, movie
        // delivery, and the frame. Draining before the poll would add a
        // frame of latency to every hotkey; draining after delivery would
        // reorder commands against recorded input. Queue order is hotkeys
        // in poll order, then panel-staged edits in one fixed order:
        // display, debugger commands, device actions, memory writes, DIP
        // changes. The staging vectors below serialize the panel edits
        // into that order, independent of panel draw order: panels show,
        // hide, and float freely, so tying execution order to draw order
        // would make the queue depend on UI layout. Click order within
        // each panel is preserved by append order.
        if let Some(display) = settings_state.pending_display.take() {
            commands.submit(crate::session::SessionCommand::SetDisplay { settings: display });
        }
        for cmd in debug_state.pending_commands.drain(..) {
            commands.submit(cmd);
        }
        for action in debug_state.pending_device_actions.drain(..) {
            commands.submit(crate::session::SessionCommand::DeviceControl(action));
        }
        for w in debug_state.pending_memory_writes.drain(..) {
            commands.submit(crate::session::SessionCommand::PokeMemory {
                cpu: w.cpu_index,
                addr: w.addr,
                value: w.value,
            });
        }
        for change in settings_state.pending_dip_changes.drain(..) {
            commands.submit(crate::session::SessionCommand::SetDipOption {
                bank: change.bank,
                option: change.option,
                value: change.value,
            });
        }
        // Checkpoints to step back, taken out of the drain's effects and
        // serviced after the block, where the session is reachable.
        let rewind_steps;
        {
            let mut drain_ctx = crate::session::LoopCtx {
                machine: &mut *machine,
                debug: &mut debug_state,
                save_path,
                screenshot_dir,
                machine_name,
                movies: &mut movie_capture,
                overlay: screen_overlay.as_ref(),
                notices: &mut notices,
                debug_socket: debug_attach.is_some(),
            };
            // Only `replaying` crosses the drain: the recording half is
            // re-derived per command, so a stop in the batch unfreezes
            // the mode for the commands behind it.
            let (cmd_effects, rejections) = commands.drain(&mut drain_ctx, replaying);
            for r in &rejections {
                log::error!(
                    "refused {}: {}",
                    crate::session::meta(&r.cmd).label,
                    r.reason
                );
                drain_ctx.notices.error(&r.reason);
            }
            if let Some(a) = debug_attach.as_mut() {
                let m = &*drain_ctx.machine;
                a.note_applied(&cmd_effects.applied, |bank| m.dip_bank_value(bank));
            }
            if cmd_effects.resync_input {
                // reset() and load_state() clear or replace the machine's
                // port bits; a key held across either produces no new
                // KeyDown, so without this the input is dead until the user
                // releases and re-presses.
                needs_resync = true;
            }
            match cmd_effects.rebuild {
                Some(crate::session::Rebuild::HardReset) => {
                    hard_reset_requested = true;
                }
                Some(crate::session::Rebuild::MovieArm) => {
                    arm_requested = true;
                }
                None => {}
            }
            rewind_steps = cmd_effects.rewind_steps;
        }

        // Service a rewind, here rather than in the drain: a restore has to
        // move the machine and the session's clock together, and the drain is
        // handed only the machine.
        if rewind_steps > 0 {
            // Walk back as far as the repeats asked, then restore once. Each
            // step truncates the forward history, so the walk itself is what
            // abandons the branch; the clone per step is a megabyte on the
            // fattest board and happens only on a key the player is holding
            // down, which is a trade worth taking over threading a borrow
            // through the walk.
            // Read before the restore, which takes the session and invalidates
            // this borrow of the machine.
            let frame_rate_hz = machine.frame_rate_hz();
            // Named from the live bindings rather than hardcoded, since pause
            // is rebindable and a notice that said "F5" would go stale in
            // silence.
            let resume_hint = host_bindings
                .key_for(HostAction::TogglePause)
                .map(|c| format!("[{} resumes]", crate::host_keys::chord_label(c)))
                .unwrap_or_else(|| "[paused]".to_string());
            let mut landed: Option<(u64, phosphor_script::Snapshot)> = None;
            let mut at = debug_state.frame_count;
            for _ in 0..rewind_steps {
                match rewind.step_back(at) {
                    Some((frame, snapshot)) => {
                        at = frame;
                        landed = Some((frame, snapshot));
                    }
                    None => break,
                }
            }
            match landed {
                Some((frame, snapshot)) => {
                    match sess.mutate().and_then(|mut m| m.restore(&snapshot)) {
                        Ok(()) => {
                            debug_state.frame_count = frame;
                            // The machine's port bits came back with the
                            // snapshot and no key event accompanied them, so a
                            // direction held across the jump is dead until the
                            // resync re-asserts it. This is the easiest thing
                            // in the feature to leave out and the hardest to
                            // recognize as a bug: it presents as the stick
                            // going unresponsive after a rewind.
                            needs_resync = true;
                            // Run exactly one frame from the restored state,
                            // then hold.
                            //
                            // Holding outright is what the first fix did, and
                            // it left the screen showing the picture from
                            // before the rewind: these boards draw
                            // per-scanline *during* `run_frame`, and
                            // `render_frame` copies the finished buffer rather
                            // than drawing it, so restoring machine state
                            // repaints nothing. The player saw where they had
                            // landed only once they resumed, which is no use
                            // for aiming a rewind.
                            //
                            // One frame repaints from the restored state and
                            // `StepFrame` re-holds by itself, so a held key
                            // animates the scrub. Holding still matters, since
                            // a machine that runs on between repeats runs
                            // forward through the history the player is trying
                            // to look at, and there is no key-up edge to resume
                            // on: the repeat is SDL's autorepeat, not a
                            // held-key timer.
                            //
                            // The frame it costs is why `step_back` has to
                            // remove what it returns. The head ends at
                            // `frame + 1`, so a ring that kept the checkpoint
                            // at `frame` would hand it straight back on the
                            // next press. It does not, so the next press
                            // reaches the one before it.
                            debug_state.run_mode = crate::debug_ui::RunMode::StepFrame;
                            let held = rewind.span_frames() as f64 / frame_rate_hz;
                            log::info!(
                                "Rewound to frame {frame} ({} checkpoint(s) held, {held:.1} s); \
                                 paused",
                                rewind.len()
                            );
                            notices.info(format!(
                                "Rewind: frame {frame} ({held:.1} s held) {resume_hint}"
                            ));
                            rewind_readout =
                                Some(format!("REWIND frame {frame} ({held:.1} s held)"));
                        }
                        Err(e) => {
                            log::error!("rewind failed: {e}");
                            notices.error(format!("Rewind failed: {e}"));
                        }
                    }
                    machine = sess.machine_mut();
                }
                None => {
                    // Either nothing has been checkpointed yet, or the walk is
                    // already at the oldest point held. Say which, because
                    // "nothing happened" is otherwise indistinguishable from a
                    // key that is not working.
                    let msg = match rewind.start().is_none() && rewind.is_empty() {
                        true => "Rewind: nothing recorded yet",
                        false => "Rewind: at the oldest checkpoint",
                    };
                    log::info!("{msg}");
                    notices.info(msg);
                }
            }
        }

        // Reconcile the machine with the physical devices, now that
        // `event_pump` is free to be queried for their live state.
        if needs_resync && !replaying {
            let devices = SdlDevices {
                mouse: mouse_grabbed.then(|| event_pump.mouse_state()),
                keyboard: event_pump.keyboard_state(),
                controllers: &controllers,
            };
            with_input_tees(
                machine,
                &mut movie_capture,
                debug_attach.as_mut().map(|a| a.observed()),
                |m| {
                    input::resync(bindings, m, &devices);
                    // The latch rides the resync, which is the only input
                    // the loop asserts itself: physical state cannot hold
                    // a released key for it, so it re-asserts here.
                    input::assert_service_latch(m, commands.service_latched());
                },
            );
        }

        let t1 = Instant::now();

        // Deliver the replayed frame's input just before it runs — the same
        // point in the loop the live path delivers at, which is what makes a
        // replay reproduce the session rather than approximate it.
        if let Some(pb) = &mut movie_playback {
            pb.deliver(machine);
        }

        // Execute based on debug state. During a take the frame goes through
        // `run_frame()` inside `execute_frame`, never through `debug_tick()`.
        // With the debug socket on, the frame runs through its engine, whose
        // timeline is the session's frame count: only the pause and the frame
        // step govern, and the session is released for the engine and taken
        // back for the rest of the iteration.
        let frame_executed = match debug_attach.as_mut() {
            None => {
                debug_ui::execute_frame(machine, &mut debug_state, take_mode != MovieMode::Live)
            }
            Some(a) => {
                let run = crate::debug_attach::take_frame(&mut debug_state);
                if run {
                    drop(sess);
                    a.frame();
                    sess = session.borrow_mut();
                    machine = sess.machine_mut();
                }
                run
            }
        };
        // Only whole frames advance a movie. Under the debugger `execute_frame`
        // may step a handful of cycles instead, and counting those would slide
        // every later record one frame early.
        if frame_executed {
            movie_capture.advance_frame();
            if let Some(pb) = &mut movie_playback {
                pb.advance_frame();
            }
        }

        // Capture a checkpoint, labeled with the frame count that now stands:
        // a checkpoint labeled N is the machine after N frames have run.
        //
        // Off during a take, because rewind is refused for its whole length,
        // and off with the debug socket on, for the same reason the command is
        // refused there. `push` enforces both limits and the tape rule itself,
        // so there is nothing to evict here.
        if frame_executed
            && take_mode == MovieMode::Live
            && debug_attach.is_none()
            && phosphor_script::RewindRing::due(debug_state.frame_count)
        {
            match sess.snapshot() {
                Ok(snapshot) => rewind.push(debug_state.frame_count, snapshot),
                Err(e) => log::trace!("rewind: no checkpoint this frame: {e}"),
            }
            machine = sess.machine_mut();
        }

        // The rewind readout goes once the machine is live again. Checked
        // after the frame rather than before, because the frame a rewind
        // itself runs to repaint leaves the machine held (`StepFrame` re-holds
        // on its own), so this does not clear the readout in the same
        // iteration that set it.
        if debug_state.run_mode == RunMode::Running {
            rewind_readout = None;
        }

        // Shown for the whole of playback, not gated behind the FPS toggle:
        // reading the frame number off the screen is the point of watching a
        // replay, and it is what a golden pin's `frames` field wants.
        let movie_status = movie_playback
            .as_ref()
            .map(|pb| {
                let (f, t) = pb.progress();
                if pb.finished() {
                    format!("MOVIE {f}/{t} ended")
                } else {
                    format!("MOVIE {f}/{t}")
                }
            })
            .or_else(|| movie_ended.clone());
        // A finished playback unbinds: the take is over, so game input must
        // reach the machine again. The unbind drops whatever the movie held
        // (through the recording tee when one runs) and parks the "ended"
        // readout above; the resync carries into the next iteration, where
        // the guards already treat the session as live, and re-asserts the
        // physical devices before the next frame runs.
        if movie_playback.as_ref().is_some_and(|pb| pb.finished()) {
            let pb = movie_playback.take().expect("a finished playback");
            let (f, t) = pb.progress();
            movie_ended = Some(crate::movie::finish_playback(
                f,
                t,
                machine,
                &mut movie_capture,
            ));
            pending_resync = true;
            log::info!("Movie ended at frame {f}/{t}: live input restored");
            notices.info("Movie ended");
        }
        let t2 = Instant::now();

        // Drain audio samples only when a full frame was executed
        if frame_executed && let Some((ref stream, ref ring, _)) = audio_state {
            // Drain the machine's ring EMPTY, not one scratch buffer's worth.
            //
            // A single `fill_audio` per frame silently caps the frontend at
            // `audio_scratch.len()` samples per frame. That was invisible while
            // every machine was mono and a frame's audio fitted, and it broke
            // the moment one did not: Star Wars at 44.1 kHz stereo produces
            // about 2205 samples per frame against a 2048-sample scratch, so
            // the frontend delivered 93% of what the sound card consumed and
            // underran continuously while the machine's own ring overflowed.
            //
            // Every other consumer in the tree — the harness, `disasm`, the
            // script session — already loops. This is the one that did not.
            let mut n = machine.fill_audio(&mut audio_scratch);
            let mut produced = 0usize;
            while n > 0 {
                produced += n;
                if let Some(rec) = audio_recording.as_mut() {
                    rec.extend_from_slice(&audio_scratch[..n]);
                }
                // Lock-free: the callback never waits on this thread. A short
                // write means the sound card is behind, which the ring counts.
                ring.push_slice(&audio_scratch[..n]);
                n = machine.fill_audio(&mut audio_scratch);
            }
            let n = produced;
            if n > 0 {
                // Hold playback until the ring is half full. Starting with a
                // nearly-empty ring guarantees the callback underruns until the
                // emulator gets ahead; a prefill costs ~90 ms of startup delay
                // and buys a margin against frame-time jitter. This also means
                // the callback never transitions from silence to audio (no pop).
                if !audio_started && ring.len() >= ring.capacity() / 2 {
                    if let Err(e) = stream.resume() {
                        log::warn!("audio stream would not start: {e}");
                    }
                    audio_started = true;
                    audio_settled_at = Some(Instant::now() + AUDIO_SETTLE);
                }

                // Both counters measure the clock loop, and the loop only has a
                // steady state to measure once the host has one. The first
                // second or so after the window appears is shader compilation,
                // font atlas upload and cold pages — the emulator misses frame
                // deadlines there for reasons that have nothing to do with
                // clock drift, and the counters would report that warm-up
                // forever after. So take a baseline once things settle and
                // report only what happens beyond it.
                match audio_settled_at {
                    Some(at) if Instant::now() >= at => {
                        audio_settled_at = None;
                        audio_fault_baseline = (ring.dropped(), ring.starved());
                    }
                    Some(_) => {}
                    None => {
                        // Past settling: either counter moving now is a real
                        // fault. Say it once — both are standing conditions.
                        //
                        // Running unthrottled is the exception: fast-forward
                        // legitimately produces faster than the card consumes,
                        // and the overrun is the expected consequence.
                        if ring.dropped() > audio_fault_baseline.0 && !audio_overrun_reported {
                            audio_overrun_reported = true;
                            log::warn!(
                                "audio ring overran ({} samples): the emulator \
                                 is producing faster than the sound card \
                                 consumes. Expected while unthrottled.",
                                ring.dropped() - audio_fault_baseline.0
                            );
                        }
                        if ring.starved() > audio_fault_baseline.1 && !audio_underrun_reported {
                            audio_underrun_reported = true;
                            log::warn!(
                                "audio ring underran ({} samples): the sound \
                                 card is consuming faster than the emulator \
                                 produces.",
                                ring.starved() - audio_fault_baseline.1
                            );
                        }
                    }
                }
            }
        }
        let t3 = Instant::now();

        // Render: always render when paused (to show debug UI), otherwise respect throttle
        let should_render = throttle
            || debug_state.run_mode == RunMode::Paused
            || last_render_time.elapsed() >= frame_duration;

        if should_render {
            // Vector machines: render GL lines directly (no CPU framebuffer).
            // Falls back to CPU rasterization in debug or profiler mode
            // (side panels need a texture for layout).
            if let Some(ref mut renderer) = vector_renderer
                && let Some(lines) = machine.vector_display_list()
                && !any_panel_open(
                    &debug_state,
                    &profile_state,
                    &settings_state,
                    &console_state,
                )
            {
                // The GL path maps display-list coordinates to the viewport, so
                // it needs the extent those coordinates are in, not the pixel
                // count a rasterizer would want. They differ on a vector
                // machine; see `Renderable::vector_field_size`.
                let ds = machine
                    .vector_field_size()
                    .unwrap_or_else(|| machine.display_size());
                // Drive the GL shader's rotation uniform from the declared
                // orientation flags. Only ROT270 (portrait vector monitors, e.g.
                // Tempest) is exercised today; the shader special-cases it.
                let rot = orientation_degrees(machine.orientation());
                let paused = debug_state.run_mode == RunMode::Paused;
                let recording = movie_capture.is_recording();
                if show_fps || paused || movie_status.is_some() || rewind_readout.is_some() {
                    let fps = show_fps.then(|| fps_text.clone());
                    let stats = overlay_status_lines(
                        show_fps.then(|| machine.overlay_stats()).flatten(),
                        movie_status.as_deref(),
                        rewind_readout.as_deref(),
                    );
                    video.present_vectors_with_overlay(
                        renderer,
                        lines,
                        ds,
                        view_aspect,
                        rot,
                        |ui| {
                            crate::overlay::draw_overlay(
                                ui.ctx(),
                                fps.as_deref(),
                                stats.as_deref(),
                                paused,
                            );
                            crate::overlay::draw_status(ui.ctx(), &notices, recording);
                        },
                    );
                } else {
                    // Still run egui pass to consume input events (prevents stale
                    // state buildup). Only a notice or the REC mark draws here,
                    // and neither does when there is nothing to say.
                    video.present_vectors_with_overlay(
                        renderer,
                        lines,
                        ds,
                        view_aspect,
                        rot,
                        |ui| crate::overlay::draw_status(ui.ctx(), &notices, recording),
                    );
                }
            } else {
                // A raster machine, or a vector one with a panel open. The panels
                // lay out around a texture, so the vector renderer draws into one
                // rather than at the window; it used to be dropped for the CPU
                // rasterizer here, which is a dimmer picture with halation off,
                // shown exactly when someone is looking closely.
                let drew_vectors = match (vector_renderer.as_mut(), machine.vector_display_list()) {
                    (Some(renderer), Some(lines)) => {
                        let ds = machine
                            .vector_field_size()
                            .unwrap_or_else(|| machine.display_size());
                        let rot = orientation_degrees(machine.orientation());
                        video.render_vectors_to_texture(renderer, lines, ds, view_aspect, rot)
                    }
                    _ => false,
                };

                if !drew_vectors {
                    machine.render_frame(&mut framebuffer);

                    // Hand over the *native* raster and let the CRT stage orient
                    // it. The rotation used to happen here, on the CPU, before
                    // the upload, which left the texture in screen space; a
                    // scanline derived from that runs along the wrong axis on
                    // every machine with a turned monitor. One transform, on the
                    // GPU, at the end.
                    video.update_game_texture(&framebuffer, machine.orientation());
                }

                if any_panel_open(
                    &debug_state,
                    &profile_state,
                    &settings_state,
                    &console_state,
                ) {
                    let bus_ref = machine.debug_bus();
                    let profiling = profile_state.active;
                    let show_settings = settings_state.active;
                    let show_legend = settings_state.legend_visible;
                    let controls = machine.input_controls();
                    let bindings_ref: &BindingSet = bindings;
                    let host_bindings_ref = &host_bindings;
                    // Snapshot DIP metadata + live bank bytes before the egui
                    // closure (which must not hold `&mut machine`).
                    let show_dip = settings_state.dip_active;
                    let show_display = settings_state.display_active;
                    let show_console = console_state.visible;
                    let dip_banks = machine.dip_banks();
                    let dip_values: Vec<u8> = (0..dip_banks.len())
                        .map(|i| machine.dip_bank_value(i))
                        .collect();
                    // Relabel the run/step buttons from the live bindings, so a
                    // rebound step key is what the button advertises.
                    debug_state.key_hints = step_key_hints(&host_bindings);
                    let recording = movie_capture.is_recording();
                    let notices_ref = &notices;
                    video.present_with_debug(|ui, tex_id| {
                        // Profiler side panel (outermost right, drawn first)
                        if profiling {
                            crate::profile::draw_profile_panel(ui, &profile_state, frame_duration);
                        }
                        // Input settings side panel
                        if show_settings {
                            settings_ui::draw_input_panel(
                                ui,
                                controls,
                                bindings_ref,
                                host_bindings_ref,
                                &mut settings_state,
                            );
                        }
                        // DIP switch side panel
                        if show_dip {
                            settings_ui::draw_dip_panel(
                                ui,
                                dip_banks,
                                &dip_values,
                                &mut settings_state,
                            );
                        }
                        if show_display {
                            settings_ui::draw_display_panel(ui, &mut settings_state);
                        }
                        if show_console {
                            console_ui::draw_console_panel(ui, &mut console_state);
                        }
                        // Floating legend, drawn after the side panels so it
                        // lays over them rather than being clipped by one.
                        if show_legend {
                            settings_ui::draw_key_legend(
                                ui.ctx(),
                                controls,
                                bindings_ref,
                                host_bindings_ref,
                                &mut settings_state,
                            );
                        }
                        if debug_state.active {
                            // Debug panels + game central panel
                            debug_ui::draw_debug_ui(
                                ui,
                                tex_id,
                                view_aspect,
                                &mut debug_state,
                                bus_ref,
                            );
                        } else {
                            // Game central panel with aspect ratio preservation
                            draw_game_panel(ui, tex_id, view_aspect);
                        }
                        // Last, so it lays over whichever panel is at the edge.
                        crate::overlay::draw_status(ui.ctx(), notices_ref, recording);
                    });

                    // The debug panel sizes its columns to what they drew, so
                    // switching a column to the Memory tab (a ~74-column hex
                    // row) changes how much room the panel needs. Grow the
                    // window to match instead of making the user scroll — but
                    // never past the display, where the extra width would be
                    // unreachable and the listings' own scrollbars take over.
                    if debug_state.active {
                        let wanted = panels_width(
                            &debug_state,
                            &profile_state,
                            &settings_state,
                            &console_state,
                        );
                        if wanted != last_panels_width {
                            last_panels_width = wanted;
                            let max_w = video
                                .display_width()
                                .unwrap_or(u32::MAX)
                                .saturating_sub(WINDOW_MARGIN);
                            video.resize_window((win_w * scale + wanted).min(max_w), win_h * scale);
                        }
                    }

                    // Apply a requested reset-to-defaults after the UI frame.
                    if settings_state.reset_requested {
                        *bindings = crate::input::build_bindings(&*machine);
                        settings_state.reset_requested = false;
                    }
                    // DIP edits travel through the command queue: the panel
                    // stages them in `pending_dip_changes`, the loop submits
                    // each as `SetDipOption` ahead of the drain, and the
                    // drain applies them plus the recorder push (or refuses
                    // them during a replay).
                    // Hotkey rebinds and resets recorded by the panel.
                    if settings_state.host_reset_requested {
                        host_bindings.reset();
                        settings_state.host_reset_requested = false;
                    }
                    for (action, chord) in settings_state.pending_host_rebind.drain(..) {
                        host_bindings.rebind(action, chord);
                    }
                    // Same for analog sensitivity / deadzone edits.
                    for change in settings_state.pending_tuning.drain(..) {
                        if let Some(scale) = change.scale {
                            bindings.set_scale(change.target, scale);
                        }
                        if let Some(deadzone) = change.deadzone {
                            bindings.set_deadzone(change.target, deadzone);
                        }
                    }
                } else {
                    // FPS / PAUSED over the picture. PAUSED shows independent
                    // of the FPS readout.
                    let fps = show_fps.then(|| fps_text.clone());
                    let stats = overlay_status_lines(
                        show_fps.then(|| machine.overlay_stats()).flatten(),
                        movie_status.as_deref(),
                        rewind_readout.as_deref(),
                    );
                    let paused = debug_state.run_mode != RunMode::Running;
                    let recording = movie_capture.is_recording();
                    video.present_game_only(view_aspect, |ui| {
                        crate::overlay::draw_overlay(
                            ui.ctx(),
                            fps.as_deref(),
                            stats.as_deref(),
                            paused,
                        );
                        crate::overlay::draw_status(ui.ctx(), &notices, recording);
                    });
                }
            }
            last_render_time = Instant::now();
        }
        let t4 = Instant::now();

        // FPS: exponential moving average (α = 0.05) for a stable readout
        if show_fps {
            let now = Instant::now();
            let dt = now.duration_since(fps_last_instant).as_secs_f64();
            fps_last_instant = now;
            if dt > 0.0 {
                let instant_fps = 1.0 / dt;
                fps_smoothed += 0.05 * (instant_fps - fps_smoothed);
                fps_text = format!("fps: {fps_smoothed:.1}  frame: {}", debug_state.frame_count);
            }
        }

        // Frame throttling
        if debug_state.run_mode != RunMode::Running {
            // When held, sleep to keep the UI responsive without burning
            // CPU, regardless of the throttle setting.
            std::thread::sleep(Duration::from_millis(16));
        } else if throttle {
            // Track the sound card's clock rather than assuming it matches the
            // host monotonic clock. The ring's fill level measures the phase
            // between the two, and stretching or squeezing the frame period by
            // at most 0.5% steers it back to the setpoint. Only once playback
            // has started: while the ring is prefilling, its low fill level is
            // by design and not something to correct.
            let paced = match audio_state {
                Some((_, ref ring, _)) if audio_started => frame_duration
                    .mul_f64(crate::audio::frame_pace_trim(ring.len(), ring.capacity())),
                _ => frame_duration,
            };

            let now = Instant::now();
            if next_frame_time > now {
                std::thread::sleep(next_frame_time - now);
            }
            next_frame_time += paced;

            // If we've fallen more than one frame behind, reset the deadline
            // rather than burst-catching-up (which would cause choppy audio).
            if next_frame_time < Instant::now() {
                next_frame_time = Instant::now() + paced;
            }
        }

        // Record profiling data for this frame
        if profile_state.active {
            let t5 = Instant::now();
            let sub_spans = machine.frame_profile_spans();
            profile_state.record_frame(t1 - t0, t2 - t1, t3 - t2, t4 - t3, t5 - t4, sub_spans);
        }

        // Release the machine borrow, then evaluate any console command against
        // the now-free session. Its output shows on the next frame's panel draw.
        drop(sess);
        // The console lock follows the derived mode: mutating verbs are
        // refused while a take runs, reads stay available. Set every frame,
        // since the mode changes outside the console path.
        session
            .borrow_mut()
            .set_locked(take_mode != MovieMode::Live);
        if let Some(cmd) = console_state.take_pending() {
            let result = console_engine.eval_with_scope::<rhai::Dynamic>(&mut console_scope, &cmd);
            for line in console_output.borrow_mut().drain(..) {
                console_state.push_output(&line);
            }
            match result {
                Ok(value) if !value.is_unit() => console_state.push_output(&value.to_string()),
                Ok(_) => {}
                Err(err) => console_state.push_output(&format!("error: {err}")),
            }
        }

        // One debug socket call per iteration, at the console's point, where
        // nothing holds the machine. While it runs, the window belongs to the
        // engine's frame hook, which presents every frame of the call; it
        // moves in for the call and back out after.
        if let Some(a) = debug_attach.as_mut()
            && let Some(call) = a.take_call()
        {
            let presenter = Rc::new(RefCell::new(AgentPresenter {
                video,
                framebuffer,
                vector_renderer,
                event_pump,
                view_aspect,
                quit: false,
                input_dropped: false,
            }));
            let hook = {
                let p = Rc::clone(&presenter);
                let cancel = a.cancel_flag();
                Box::new(move |s: &DebugSession| p.borrow_mut().present(s.machine(), &cancel))
            };
            let tool = a.run_call(call, hook);
            let p = Rc::try_unwrap(presenter)
                .ok()
                .expect("the frame hook is dropped when the call ends")
                .into_inner();
            (video, framebuffer, vector_renderer, event_pump) =
                (p.video, p.framebuffer, p.vector_renderer, p.event_pump);
            log::debug!("debug socket: served {tool}");
            // Input that arrived during the call was dropped with its events;
            // a resync re-asserts what is held. Only then, since a resync
            // logs every binding into the engine's history.
            pending_resync |= p.input_dropped;
            if p.quit {
                break 'main;
            }
        }
    }

    // A session quit while recording still gets its movie: the in-memory records
    // are the only copy, so dropping them would silently discard the take.
    if movie_capture.is_recording() {
        match movie_capture.stop() {
            Ok(saved) => log::info!("{}", saved.message),
            Err(e) => log::error!("{e}"),
        }
    }

    // Reclaim the machine from the session (drop the console handle and the
    // debug socket's engine, which share it, so the Rc is unique) for
    // shutdown bookkeeping and to hand back to the caller. The socket file
    // goes with the engine.
    drop(console_scope);
    drop(debug_attach);
    let mut machine = Rc::try_unwrap(session)
        .ok()
        .expect("session still referenced at shutdown")
        .into_inner()
        .into_machine();

    // Save window position for next launch (skip in fullscreen, where the
    // reported position is the desktop origin and would clobber the windowed
    // placement).
    if !fullscreen {
        let (wx, wy) = video.window_position();
        state.window_x = Some(wx);
        state.window_y = Some(wy);
    }
    // Hotkey overrides are global, so they persist here rather than in the
    // per-machine section main.rs writes.
    {
        state.host_bindings = host_bindings.clone();
    }

    // Flush profiler trace if still recording
    if profile_state.active {
        machine.set_profiling(false);
        match profile_state.stop() {
            Ok(msg) => log::info!("{msg}"),
            Err(e) => log::error!("{e}"),
        }
    }

    // Signal fade-out, wait for the ramp to complete, then stop the callback.
    // Pausing before the stream drops also matters for soundness: the sdl3
    // crate frees the callback state before it destroys the stream, so a
    // stream still running at drop could call into freed memory.
    if let Some((ref stream, _, ref fade_out)) = audio_state {
        fade_out.store(true, std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(crate::audio::fade_out_duration());
        if let Err(e) = stream.pause() {
            log::debug!("audio stream would not pause at shutdown: {e}");
        }
    }

    // Flush any recorded gameplay audio to the requested WAV.
    if let (Some(path), Some(rec)) = (record_wav, audio_recording) {
        let rate = machine.audio_sample_rate();
        let channels = machine.audio_channels();
        match crate::headless::write_wav(&rec, rate, channels, path) {
            Ok(()) => println!("recorded {} samples @ {rate} Hz to {path}", rec.len()),
            Err(e) => log::error!("failed to write {path}: {e}"),
        }
    }

    machine
}

/// Draw the game texture in a central panel at the target display aspect,
/// letterboxed with black bars. Used when a side panel (profiler or debug) is
/// active alongside the game.
fn draw_game_panel(ui: &mut egui::Ui, tex_id: egui::TextureId, aspect: f32) {
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
        .show(ui, |ui| {
            let (size, offset) = fit_aspect(ui.available_size(), aspect);
            ui.add_space(offset.y);
            ui.horizontal(|ui| {
                ui.add_space(offset.x);
                ui.image(egui::load::SizedTexture::new(tex_id, size));
            });
        });
}

/// Clockwise screen rotation in degrees for the pure `ROT*` orientations, used
/// to drive the vector shader's rotation uniform. Non-rotation flag combinations
/// (bare mirrors) fall back to `0` — the vector path only rotates.
/// Run `f` with the machine's input reached through every tee that must see
/// it: the movie recorder while a take records, and the debug socket's log
/// while it is on. `dispatch` and `resync` stay unaware of both.
fn with_input_tees<R>(
    machine: &mut dyn FrontendMachine,
    movies: &mut crate::movie::MovieCapture,
    log: Option<&mut Vec<phosphor_debugger::HostEvent>>,
    f: impl FnOnce(&mut dyn InputConfigurable) -> R,
) -> R {
    match (movies.recorder_mut(), log) {
        (Some(sink), Some(log)) => {
            let mut rec = crate::movie::Recording::new(machine, sink);
            f(&mut crate::debug_attach::HostLog::new(&mut rec, log))
        }
        (Some(sink), None) => f(&mut crate::movie::Recording::new(machine, sink)),
        (None, Some(log)) => f(&mut crate::debug_attach::HostLog::new(machine, log)),
        (None, None) => f(machine),
    }
}

/// The window while a debug socket call runs: the engine's frame hook
/// presents each frame of the call with an AGENT mark, and quitting the
/// window cancels the call and ends the session.
struct AgentPresenter {
    video: Video,
    framebuffer: Vec<u8>,
    vector_renderer: Option<crate::vector_gl::VectorRenderer>,
    event_pump: sdl3::EventPump,
    view_aspect: f32,
    quit: bool,
    /// Whether input events were dropped during the call, which leaves held
    /// keys out of step with the machine until a resync.
    input_dropped: bool,
}

impl AgentPresenter {
    fn present(&mut self, machine: &dyn FrontendMachine, cancel: &std::sync::atomic::AtomicBool) {
        // Keep the window responsive. Other input is dropped: the agent is
        // driving, and the loop resyncs held keys after the call.
        for event in self.event_pump.poll_iter() {
            match event {
                Event::Quit { .. } => {
                    self.quit = true;
                    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                // What a resync re-asserts: held keys, buttons and sticks.
                // A stick counts only past the deadzone: a resting stick
                // streams small noise that no binding acts on. Mouse motion is
                // relative and is not resynced, and the rest (window, display,
                // clipboard) holds nothing.
                Event::GamepadAxisMotion { value, .. }
                    if f32::from(value).abs() / 32_768.0 <= input::STICK_DEADZONE_NORM => {}
                Event::KeyDown { .. }
                | Event::KeyUp { .. }
                | Event::MouseButtonDown { .. }
                | Event::MouseButtonUp { .. }
                | Event::GamepadButtonDown { .. }
                | Event::GamepadButtonUp { .. }
                | Event::GamepadAxisMotion { .. } => {
                    log::debug!("debug socket: input dropped during a call: {event:?}");
                    self.input_dropped = true;
                }
                _ => {}
            }
        }
        let mark =
            |ui: &mut egui::Ui| crate::overlay::draw_overlay(ui.ctx(), Some("AGENT"), None, false);
        match (self.vector_renderer.as_mut(), machine.vector_display_list()) {
            (Some(renderer), Some(lines)) => {
                let ds = machine
                    .vector_field_size()
                    .unwrap_or_else(|| machine.display_size());
                let rot = orientation_degrees(machine.orientation());
                self.video.present_vectors_with_overlay(
                    renderer,
                    lines,
                    ds,
                    self.view_aspect,
                    rot,
                    mark,
                );
            }
            _ => {
                machine.render_frame(&mut self.framebuffer);
                self.video
                    .update_game_texture(&self.framebuffer, machine.orientation());
                self.video.present_game_only(self.view_aspect, mark);
            }
        }
    }
}

fn orientation_degrees(o: Orientation) -> i32 {
    match (o.swap_xy(), o.flip_x(), o.flip_y()) {
        (true, true, false) => 90,
        (false, true, true) => 180,
        (true, false, true) => 270,
        _ => 0,
    }
}

/// On-screen presentation size (before the integer `--scale`) and the as-viewed
/// aspect ratio (width / height) for a machine's display.
///
/// The native texture keeps `(native_w, native_h)`; the GPU stretches it to the
/// target aspect at presentation time. `display_aspect` is the cabinet monitor
/// aspect as viewed (e.g. `Some((4, 3))` landscape, `Some((3, 4))` portrait), or
/// `None` for square pixels. `rotated` applies screen-level rotation (Tempest),
/// swapping the native axes into viewing orientation before aspect correction.
/// The deficient axis is stretched (never shrunk) so no rendered detail is lost.
pub fn presentation(
    native_w: u32,
    native_h: u32,
    display_aspect: Option<(u32, u32)>,
    rotated: bool,
) -> (u32, u32, f32) {
    // Native size as viewed, after any screen rotation.
    let (vw, vh) = if rotated {
        (native_h, native_w)
    } else {
        (native_w, native_h)
    };
    let native_a = vw as f32 / vh as f32;
    let target = match display_aspect {
        Some((w, h)) => w as f32 / h as f32,
        None => native_a,
    };
    let (pw, ph) = if native_a < target {
        // Too narrow for the tube → widen.
        ((vh as f32 * target).round() as u32, vh)
    } else {
        // Too wide → heighten.
        (vw, (vw as f32 / target).round() as u32)
    };
    (pw, ph, pw as f32 / ph as f32)
}

/// Fit a box of the given aspect ratio inside `available`, centered. Returns the
/// fitted size and the top-left offset of the letterbox/pillarbox bars.
pub fn fit_aspect(available: egui::Vec2, aspect: f32) -> (egui::Vec2, egui::Vec2) {
    let (w, h) = if available.x / available.y > aspect {
        (available.y * aspect, available.y)
    } else {
        (available.x, available.x / aspect)
    };
    (
        egui::Vec2::new(w, h),
        egui::Vec2::new((available.x - w) / 2.0, (available.y - h) / 2.0),
    )
}

/// Merge the machine's own overlay stats with a movie-playback status line.
///
/// A path's file name, for a notice over the picture; the log keeps the path.
pub(crate) fn file_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Stack the standing overlay lines, most situational first.
///
/// The rewind readout and the movie counter come above the machine's own stats
/// because each is the reason the window is being looked at while it is up, and
/// the movie line in particular is the number a golden pin's `frames` field
/// wants read off the screen. The two cannot both be present: a rewind is
/// refused for the whole of a take, so their order relative to each other never
/// arises in practice and is fixed here only so the output is deterministic.
///
/// Unlike the machine's stats, neither is gated on the FPS toggle. A player
/// scrubbing needs to see where they are whether or not they asked for a frame
/// counter.
fn overlay_status_lines(
    stats: Option<String>,
    movie: Option<&str>,
    rewind: Option<&str>,
) -> Option<String> {
    let lines: Vec<&str> = [rewind, movie, stats.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    match lines.is_empty() {
        true => None,
        false => Some(lines.join("\n")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The standing lines stack most-situational first, and an absent one
    /// takes no room rather than leaving a blank line in the overlay.
    #[test]
    fn the_standing_overlay_lines_stack_in_order() {
        assert_eq!(overlay_status_lines(None, None, None), None);
        assert_eq!(
            overlay_status_lines(Some("cpu 50%".into()), None, None).as_deref(),
            Some("cpu 50%")
        );
        assert_eq!(
            overlay_status_lines(None, None, Some("REWIND frame 90")).as_deref(),
            Some("REWIND frame 90"),
            "a rewind readout shows with no stats line and no FPS toggle"
        );
        assert_eq!(
            overlay_status_lines(Some("cpu 50%".into()), Some("MOVIE 3/9"), None).as_deref(),
            Some("MOVIE 3/9\ncpu 50%"),
            "the movie counter stays above the machine's own stats"
        );
        assert_eq!(
            overlay_status_lines(Some("cpu 50%".into()), None, Some("REWIND frame 90")).as_deref(),
            Some("REWIND frame 90\ncpu 50%")
        );
    }

    fn motion_from(which: u32) -> Event {
        Event::MouseMotion {
            timestamp: 0,
            window_id: 0,
            which,
            mousestate: sdl3::mouse::MouseState::from_sdl_state(0),
            x: 0.0,
            y: 0.0,
            xrel: 1.0,
            yrel: 0.0,
        }
    }

    #[test]
    fn mouse_slots_follow_first_seen_order() {
        let mut known = Vec::new();
        assert_eq!(event_mouse_slot(&motion_from(7), &mut known), Some(1));
        assert_eq!(event_mouse_slot(&motion_from(9), &mut known), Some(2));
        assert_eq!(event_mouse_slot(&motion_from(7), &mut known), Some(1));
    }

    #[test]
    fn synthetic_mouse_ids_take_no_slot() {
        // Regression pin: on Wayland the window-enter motion arrives as SDL's
        // global id 0 before the seat pointer's real id, and used to claim
        // slot 1, so the only real mouse drove player 2.
        let mut known = Vec::new();
        for id in [
            0,
            sdl3::sys::touch::SDL_TOUCH_MOUSEID.0,
            sdl3::sys::pen::SDL_PEN_MOUSEID.0,
        ] {
            assert_eq!(event_mouse_slot(&motion_from(id), &mut known), None);
        }
        assert_eq!(event_mouse_slot(&motion_from(7), &mut known), Some(1));
    }

    #[test]
    fn square_pixels_when_no_hint() {
        // No aspect hint → present at the native ratio (square pixels).
        let (w, h, a) = presentation(256, 224, None, false);
        assert_eq!((w, h), (256, 224));
        assert!((a - 256.0 / 224.0).abs() < 1e-4);
    }

    #[test]
    fn landscape_hint_widens_deficient_axis() {
        // 256×224 raster on a 4:3 tube: too narrow → widen, never shrink height.
        let (w, h, a) = presentation(256, 224, Some((4, 3)), false);
        assert_eq!(h, 224);
        assert_eq!(w, (224.0_f32 * 4.0 / 3.0).round() as u32); // 299
        // Integer rounding leaves the returned aspect near, not exactly, 4:3.
        assert!((a - 4.0 / 3.0).abs() < 1e-2);
    }

    #[test]
    fn portrait_hint_heightens_deficient_axis() {
        // Burgertime 240×240 square on a rotated 4:3 tube → 3:4, height stretched.
        let (w, h, a) = presentation(240, 240, Some((3, 4)), false);
        assert_eq!(w, 240);
        assert_eq!(h, 320);
        assert!((a - 3.0 / 4.0).abs() < 1e-4);

        // A pre-rotated raster (baked portrait, screen_rotation None) too.
        let (w, h, _) = presentation(224, 256, Some((3, 4)), false);
        assert_eq!((w, h), (224, (224.0_f32 / 0.75).round() as u32)); // 224×299
    }

    /// A cropped DVG window reaches the screen at the tube's shape with no bars.
    ///
    /// The three DVG games declare no aspect, because the generator's units are
    /// square and the crop to what the monitor swept already has the shape in
    /// it. That only works if presenting at the native ratio is what fills a
    /// 4:3 screen, so this is the assertion the golden PNG cannot make: it
    /// holds the raster, and whether the raster is then pillarboxed is decided
    /// here. Presented square, as the whole 1024-unit field was, the picture
    /// lost a quarter of the window's width to bars.
    #[test]
    fn a_cropped_vector_window_fills_a_four_by_three_screen() {
        for (name, native, want) in [
            ("asteroids", (1045, 789), 4.0 / 3.0),
            ("lunarlander", (1045, 801), 4.0 / 3.0),
        ] {
            let (w, h, a) = presentation(native.0, native.1, None, false);
            assert_eq!((w, h), native, "{name}: square units are presented as-is");
            assert!((a / want - 1.0).abs() < 0.03, "{name}: {a:.4} is not 4:3");
        }

        // What it replaced: square, so a 4:3 screen pillarboxes it.
        let (_, _, square) = presentation(1024, 1024, None, false);
        assert!((square - 1.0).abs() < 1e-4);
    }

    #[test]
    fn rotation_swaps_axes_before_aspect() {
        // Tempest: native 580×570 landscape space, screen-rotated to portrait,
        // presented on a 3:4 tube. Aspect is applied in as-viewed orientation.
        let (w, h, a) = presentation(580, 570, Some((3, 4)), true);
        assert!(w < h, "rotated 3:4 must be portrait, got {w}x{h}");
        assert!((a - 3.0 / 4.0).abs() < 1e-2);
    }

    #[test]
    fn fit_aspect_letterboxes_and_centers() {
        // Wider-than-aspect available area → pillarbox (bars left/right).
        let (size, offset) = fit_aspect(egui::Vec2::new(400.0, 300.0), 1.0);
        assert!((size.x - 300.0).abs() < 1e-3 && (size.y - 300.0).abs() < 1e-3);
        assert!((offset.x - 50.0).abs() < 1e-3 && offset.y.abs() < 1e-3);
    }
}
