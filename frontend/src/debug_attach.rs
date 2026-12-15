//! The debug socket (`--debug-socket PATH`): the phosphor-debugger engine
//! running over the window's own machine, so an agent can drive and inspect
//! it through `phosphor-mcp --attach PATH` while the user watches.
//! Design: `docs/designs/mcp-frontend-attach.md`.
//!
//! The engine's timeline is the session's frame count, so while the socket
//! is on every frame the loop plays goes through the engine
//! ([`DebugAttach::frame`]), and everything the player does to the machine is
//! logged into its history: input through [`HostLog`], a tee beside the movie
//! recorder's, and resets, DIP changes and memory edits from the session
//! commands the drain reports. That is what keeps `run_to_frame` exact with a
//! person at the controls.
//!
//! Calls are served one at a time at the console's point in the loop, where
//! nothing holds the machine. A long call presents each frame it runs through
//! the engine's frame hook, which the loop supplies.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use phosphor_core::core::machine::{FrontendMachine, InputConfigurable, InputControl, InputEvent};
use phosphor_debugger::remote::{DebugSocket, Pending};
use phosphor_debugger::tools::dispatch;
use phosphor_debugger::{Boot, Engine, FrameHook, HostBuild, HostEvent};
use phosphor_script::DebugSession;

use crate::debug_ui::{DebugState, RunMode};
use crate::movie::MovieCapture;
use crate::session::SessionCommand;

/// The frontend's rebuild from ROM, shareable with the engine.
pub type BaseBuild = Arc<dyn Fn() -> Box<dyn FrontendMachine> + Send + Sync>;

/// `--debug-socket PATH` and its `--debug-elf` files.
pub struct DebugOptions {
    pub socket: PathBuf,
    pub elfs: Vec<PathBuf>,
}

/// How the current timeline's machine was put together, which the engine's
/// cold boot must repeat exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// The launch: NVRAM from the file, the DIP overlay, then a reset (the
    /// order `main` boots in).
    Boot,
    /// A hard reset or a movie arm: a reset, then NVRAM, then DIP
    /// ([`MovieCapture::adopt_conditions`]).
    Adopt,
}

/// The engine's cold boot for a timeline that started with `nvram` and
/// `dip` in the order `start` names.
pub fn host_boot(
    machine_name: &str,
    base: BaseBuild,
    nvram: Option<Vec<u8>>,
    dip: Vec<u8>,
    start: Start,
) -> Boot {
    let build = HostBuild(Arc::new(move || {
        let mut m = base();
        match start {
            Start::Boot => {
                if let Some(nv) = &nvram {
                    m.load_nvram(nv);
                }
                for (bank, &value) in dip.iter().enumerate() {
                    m.set_dip_bank_value(bank, value);
                }
                m.reset();
            }
            Start::Adopt => MovieCapture::adopt_conditions(&mut *m, nvram.as_deref(), &dip),
        }
        Ok(m)
    }));
    Boot::Host {
        machine: machine_name.to_string(),
        description: format!(
            "{machine_name} as the frontend boots it (attached over its debug socket)"
        ),
        build,
    }
}

/// Tees every `InputConfigurable` call into the engine's list of what the
/// player did, then forwards it, as [`crate::movie::Recording`] does for a
/// movie. The two stack: input reaches the machine through both.
pub struct HostLog<'a, M: ?Sized> {
    inner: &'a mut M,
    log: &'a mut Vec<HostEvent>,
}

impl<'a, M: InputConfigurable + ?Sized> HostLog<'a, M> {
    pub fn new(inner: &'a mut M, log: &'a mut Vec<HostEvent>) -> Self {
        Self { inner, log }
    }
}

impl<M: InputConfigurable + ?Sized> InputConfigurable for HostLog<'_, M> {
    fn input_controls(&self) -> &'static [InputControl] {
        self.inner.input_controls()
    }

    fn handle_input(&mut self, event: InputEvent) {
        self.log.push(HostEvent::Input(event));
        self.inner.handle_input(event);
    }

    fn release_all_inputs(&mut self) {
        self.log.push(HostEvent::ReleaseAll);
        self.inner.release_all_inputs();
    }
}

/// Whether the loop runs a frame now, with the socket on. Only the pause
/// and the frame step govern: the debugger's sub-frame modes are refused at
/// the drain while the socket is on, and any left armed re-hold here.
pub fn take_frame(state: &mut DebugState) -> bool {
    match state.run_mode {
        RunMode::Paused => false,
        RunMode::StepFrame => {
            state.run_mode = RunMode::Paused;
            state.frame_count += 1;
            true
        }
        RunMode::StepInstruction | RunMode::StepCycle => {
            state.run_mode = RunMode::Paused;
            false
        }
        RunMode::Running => {
            state.frame_count += 1;
            true
        }
    }
}

/// The engine over the window's machine, and its socket.
pub struct DebugAttach {
    engine: Engine,
    socket: DebugSocket,
    cancel: Arc<AtomicBool>,
    base: BaseBuild,
    machine_name: String,
    /// What the player did since the engine last heard, applied already.
    observed: Vec<HostEvent>,
    /// An action a cold boot cannot replay, waiting to be told.
    unreplayable: Option<&'static str>,
}

impl DebugAttach {
    /// Attach the engine to `session` before the first frame, and bind the
    /// socket. The machine is as `main` booted it, so its NVRAM and DIP bytes
    /// now are the timeline's starting conditions.
    pub fn start(
        path: &Path,
        elfs: Vec<PathBuf>,
        session: Rc<RefCell<DebugSession>>,
        base: BaseBuild,
        machine_name: &str,
    ) -> Result<Self, String> {
        let (nvram, dip) = MovieCapture::starting_conditions(session.borrow().machine());
        let boot = host_boot(machine_name, base.clone(), nvram, dip, Start::Boot);
        let cancel = Arc::new(AtomicBool::new(false));
        let engine = Engine::attach(boot, elfs, session, cancel.clone())?;
        let socket = DebugSocket::bind(path, cancel.clone())
            .map_err(|e| format!("debug socket {}: {e}", path.display()))?;
        Ok(Self {
            engine,
            socket,
            cancel,
            base,
            machine_name: machine_name.to_string(),
            observed: Vec::new(),
            unreplayable: None,
        })
    }

    pub fn path(&self) -> &Path {
        self.socket.path()
    }

    /// The list [`HostLog`] appends the player's input to.
    pub fn observed(&mut self) -> &mut Vec<HostEvent> {
        &mut self.observed
    }

    /// The flag a running call checks once per frame.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    /// Take note of the session commands that changed the machine.
    /// `dip_value` reads a bank's byte after the change.
    pub fn note_applied(&mut self, applied: &[SessionCommand], dip_value: impl Fn(usize) -> u8) {
        for cmd in applied {
            match cmd {
                SessionCommand::ResetSoft => self.observed.push(HostEvent::Reset),
                SessionCommand::ToggleServiceMode => {
                    // The toggle resets on both edges; the latched switch
                    // itself travels the input stream like a held key.
                    self.observed.push(HostEvent::Reset);
                }
                SessionCommand::SetDipOption { bank, .. } => self.observed.push(HostEvent::Dip {
                    bank: *bank,
                    value: dip_value(*bank),
                }),
                SessionCommand::PokeMemory { cpu, addr, value } => {
                    self.observed.push(HostEvent::Poke {
                        cpu: *cpu,
                        addr: *addr,
                        bytes: vec![*value],
                    })
                }
                SessionCommand::LoadState => self.unreplayable = Some("a save state was loaded"),
                SessionCommand::DeviceControl(_) => {
                    self.unreplayable = Some("a debugger device control was used")
                }
                _ => {}
            }
        }
    }

    /// End exact replay for something outside the history (a movie
    /// replaying its own input).
    pub fn note_unreplayable(&mut self, what: &'static str) {
        self.unreplayable = Some(what);
    }

    /// Tell the engine what the player did since it last heard. Needs the
    /// session free.
    fn flush(&mut self) {
        for ev in self.observed.drain(..) {
            if let Err(e) = self.engine.host_applied(ev) {
                log::warn!("debug socket: could not log the player's action: {e}");
            }
        }
        if let Some(what) = self.unreplayable.take() {
            self.engine.host_unreplayable(what);
        }
    }

    /// Run the loop's frame through the engine. Needs the session free.
    pub fn frame(&mut self) {
        self.flush();
        if let Err(e) = self.engine.host_frame() {
            log::error!("debug socket: the frame failed: {e}");
        }
    }

    /// The machine was rebuilt from ROM (a hard reset, a movie arm) with
    /// `nvram` and `dip` adopted: a new timeline.
    pub fn rebuilt(&mut self, nvram: Option<Vec<u8>>, dip: Vec<u8>) {
        self.observed.clear();
        self.unreplayable = None;
        let boot = host_boot(
            &self.machine_name,
            self.base.clone(),
            nvram,
            dip,
            Start::Adopt,
        );
        if let Err(e) = self.engine.host_rebuilt(boot) {
            log::error!("debug socket: re-arming watches on the rebuilt machine failed: {e}");
        }
    }

    /// The next waiting call, if any.
    pub fn take_call(&mut self) -> Option<Pending> {
        self.socket.try_take()
    }

    /// Run `call` with `hook` presenting the frames it runs, and answer it.
    /// Needs the session free. Returns the tool's name. The hook is dropped
    /// before this returns.
    pub fn run_call(&mut self, mut call: Pending, hook: FrameHook) -> String {
        self.flush();
        let (tool, args) = call.take();
        self.engine.set_frame_hook(Some(hook));
        let result = dispatch(&mut self.engine, &tool, args);
        self.engine.set_frame_hook(None);
        call.answer(result);
        tool
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phosphor_machines::registry;

    fn base() -> BaseBuild {
        Arc::new(|| (registry::find("skyhook").unwrap().create_bare)())
    }

    /// The engine's cold boot repeats `main`'s order exactly: a machine
    /// built the way the launch built it matches, byte for byte, after the
    /// same frames.
    #[test]
    fn the_launch_boot_is_repeated_exactly() {
        let mut launched = base()();
        launched.set_dip_bank_value(0, 0x5A);
        launched.reset();
        let (nvram, dip) = MovieCapture::starting_conditions(launched.as_ref());
        let Boot::Host { build, .. } = host_boot("skyhook", base(), nvram, dip, Start::Boot) else {
            unreachable!()
        };
        let mut rebuilt = (build.0)().unwrap();
        for _ in 0..10 {
            launched.run_frame();
            rebuilt.run_frame();
        }
        assert!(launched.save_state() == rebuilt.save_state());
    }

    /// A hard reset's machine is repeated too.
    #[test]
    fn the_adopt_boot_is_repeated_exactly() {
        let mut fresh = base()();
        MovieCapture::adopt_conditions(&mut *fresh, None, &[0x33]);
        let Boot::Host { build, .. } = host_boot("skyhook", base(), None, vec![0x33], Start::Adopt)
        else {
            unreachable!()
        };
        let mut rebuilt = (build.0)().unwrap();
        for _ in 0..10 {
            fresh.run_frame();
            rebuilt.run_frame();
        }
        assert!(fresh.save_state() == rebuilt.save_state());
    }

    /// The tee logs and forwards, and stacks on anything that takes input.
    #[test]
    fn the_tee_logs_and_forwards() {
        let mut m = base()();
        let id = m.input_controls()[0].id;
        let mut log = Vec::new();
        {
            let mut tee = HostLog::new(m.as_mut(), &mut log);
            tee.handle_input(InputEvent::Button { id, pressed: true });
            tee.release_all_inputs();
        }
        assert_eq!(
            log,
            vec![
                HostEvent::Input(InputEvent::Button { id, pressed: true }),
                HostEvent::ReleaseAll
            ]
        );
    }

    #[test]
    fn only_pause_and_frame_step_govern_frames() {
        let mut s = DebugState::new();
        s.run_mode = RunMode::Running;
        assert!(take_frame(&mut s));
        s.run_mode = RunMode::Paused;
        assert!(!take_frame(&mut s));
        s.run_mode = RunMode::StepFrame;
        assert!(take_frame(&mut s));
        assert_eq!(s.run_mode, RunMode::Paused);
        s.run_mode = RunMode::StepCycle;
        assert!(!take_frame(&mut s));
        assert_eq!(
            s.run_mode,
            RunMode::Paused,
            "a leftover sub-frame step re-holds"
        );
    }
}
