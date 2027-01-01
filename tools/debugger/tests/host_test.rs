//! The engine attached to a machine a host runs: the host's own cold boot,
//! a shared session, and the hooks a host calls when it drives the machine
//! itself.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use phosphor_core::core::machine::{InputEvent, InputId};
use phosphor_debugger::{Boot, Engine, HostBuild, HostEvent, Out};
use phosphor_machines::registry;
use phosphor_script::DebugSession;

/// Work RAM on the System 1 main CPU.
const RAM: u32 = 0x40_0000;

/// A host boot that builds bare Skyhook and counts its builds.
fn host_boot(builds: Arc<AtomicUsize>) -> Boot {
    Boot::Host {
        machine: "skyhook".to_string(),
        description: "the test host's own boot".to_string(),
        build: HostBuild(Arc::new(move || {
            builds.fetch_add(1, Ordering::SeqCst);
            let mut m = (registry::find("skyhook").unwrap().create_bare)();
            m.reset();
            Ok(m)
        })),
    }
}

/// The host's session and an engine attached to it.
fn attached() -> (Engine, Rc<RefCell<DebugSession>>, Arc<AtomicUsize>) {
    let builds = Arc::new(AtomicUsize::new(0));
    let boot = host_boot(builds.clone());
    let Boot::Host { build, .. } = &boot else {
        unreachable!()
    };
    let session = Rc::new(RefCell::new(DebugSession::from_machine(
        (build.0)().unwrap(),
    )));
    let e = Engine::attach(
        boot,
        Vec::new(),
        Rc::clone(&session),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    (e, session, builds)
}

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

#[test]
fn an_attached_engine_drives_the_hosts_machine_and_rebuilds_with_its_boot() {
    let (mut e, session, builds) = attached();
    assert_eq!(builds.load(Ordering::SeqCst), 1, "the host built it once");
    let s = text(e.status());
    assert!(s.contains("boot: the test host's own boot"), "{s}");

    text(e.run_frames(2, false));
    assert_eq!(session.borrow().frame_count(), 2, "the host's machine ran");
    text(e.write_memory(0, RAM, &[0x77]));
    text(e.run_frames(1, false));

    text(e.run_to_frame(3));
    assert_eq!(
        builds.load(Ordering::SeqCst),
        2,
        "run_to_frame used the host boot"
    );
    assert_eq!(session.borrow_mut().read(0, RAM), Some(0x77));
}

#[test]
fn a_host_boot_refuses_load_image() {
    let (mut e, _, _) = attached();
    let err = e.load_image("/nonexistent.bin").unwrap_err();
    assert!(err.contains("boots this machine itself"), "{err}");
}

/// The `InputId` of a control, by its stable name.
fn control(session: &Rc<RefCell<DebugSession>>, name: &str) -> InputId {
    session
        .borrow()
        .machine()
        .input_controls()
        .iter()
        .find(|c| c.stable_name == name)
        .map(|c| c.id)
        .unwrap()
}

#[test]
fn host_frames_count_on_the_timeline_and_deliver_what_the_agent_timed() {
    let (mut e, session, _) = attached();
    text(e.input("coin", true, Some(2)));
    e.host_frame().unwrap();
    e.host_frame().unwrap();
    assert_eq!(e.frame(), 2);
    let h = text(e.history(false));
    assert!(h.contains("history: 2 event(s), 2 delivered"), "{h}");

    // The player pressing another control drops nothing the agent timed.
    text(e.input("coin", true, Some(5)));
    let start = control(&session, "p1_start");
    e.host_apply(HostEvent::Input(InputEvent::Button {
        id: start,
        pressed: true,
    }))
    .unwrap();
    let h = text(e.history(false));
    assert!(h.contains("p1_start press"), "{h}");
    assert!(h.contains("* frame      7 +      0  coin release"), "{h}");
}

/// Everything the player does replays: the history rebuilds the machine
/// byte for byte at the same frame.
#[test]
fn the_players_actions_replay_exactly() {
    let (mut e, session, _) = attached();
    let start = control(&session, "p1_start");
    let x = control(&session, "p1_trackball_x");
    for f in 0..12 {
        match f {
            2 => e
                .host_apply(HostEvent::Input(InputEvent::Button {
                    id: start,
                    pressed: true,
                }))
                .unwrap(),
            3 => e
                .host_apply(HostEvent::Input(InputEvent::Relative { id: x, delta: 6.0 }))
                .unwrap(),
            4 => e.host_apply(HostEvent::ReleaseAll).unwrap(),
            5 => e
                .host_apply(HostEvent::Poke {
                    cpu: 0,
                    addr: RAM,
                    bytes: [0x12, 0x34].to_vec(),
                })
                .unwrap(),
            6 => e
                .host_apply(HostEvent::Dip {
                    bank: 0,
                    value: 0x5A,
                })
                .unwrap(),
            7 => e.host_apply(HostEvent::Reset).unwrap(),
            _ => {}
        }
        e.host_frame().unwrap();
    }
    let straight = e.session().save_state().unwrap();
    let h = text(e.history(false));
    for want in [
        "p1_start press",
        "p1_trackball_x +6",
        "release every control",
        "poke 2 byte(s) at $400000",
        "DIP bank 0 = $5A",
        "reset button",
    ] {
        assert!(h.contains(want), "{want}: {h}");
    }

    text(e.run_to_frame(12));
    assert!(
        e.session().save_state().unwrap() == straight,
        "the replay rebuilt the same machine"
    );
}

#[test]
fn hits_and_watchdog_fires_in_host_frames_reach_the_agents_next_report() {
    let (mut e, _, _) = attached();
    text(e.watch(
        0,
        false,
        RAM,
        1,
        phosphor_debugger::engine::WatchKind::Write,
        phosphor_core::core::watchpoint::WatchpointCondition::Always,
    ));
    // A loop at $100 storing D0 to the watched word: the blank ROM's zeros
    // decode as ORI and slide the CPU into it. (A debugger poke itself
    // raises no hit; the CPU's stores do.)
    e.host_apply(HostEvent::Poke {
        cpu: 0,
        addr: 0x100,
        bytes: [0x33, 0xC0, 0x00, 0x40, 0x00, 0x00, 0x52, 0x40, 0x60, 0xF6].to_vec(),
    })
    .unwrap();
    // Bare Skyhook never kicks its watchdog, which fires every eight frames.
    for _ in 0..9 {
        e.host_frame().unwrap();
    }
    let r = text(e.run_frames(1, false));
    assert!(
        r.contains("the watchdog fired in frame 8, which the host ran"),
        "{r}"
    );
    assert!(
        r.contains("watchpoint hits:") && r.contains("W $400000"),
        "{r}"
    );
    let again = text(e.run_frames(1, false));
    assert!(!again.contains("which the host ran"), "told once: {again}");
}

#[test]
fn a_loaded_state_ends_replay_until_a_rebuild() {
    let (mut e, session, builds) = attached();
    e.host_frame().unwrap();
    e.host_unreplayable("a save state was loaded");
    let err = e.run_to_frame(1).unwrap_err();
    assert!(err.contains("a save state was loaded at frame 1"), "{err}");
    assert!(e.reload_replay(None).is_err());
    let r = text(e.run_frames(1, false));
    assert!(r.contains("refused until a rebuild"), "{r}");

    // The host rebuilds (a hard reset): a new timeline from power-on.
    let fresh = DebugSession::from_machine({
        let mut m = (registry::find("skyhook").unwrap().create_bare)();
        m.reset();
        m
    });
    *session.borrow_mut() = fresh;
    e.host_rebuilt(host_boot(builds)).unwrap();
    assert_eq!(e.frame(), 0);
    text(e.run_frames(2, false));
    text(e.run_to_frame(1));
}

/// During a movie take the session is locked against the agent, but the
/// player's actions and frames still go through and are logged.
#[test]
fn the_movie_lock_refuses_the_agent_but_not_the_player() {
    let (mut e, session, _) = attached();
    session.borrow_mut().set_locked(true);
    let start = control(&session, "p1_start");
    e.host_apply(HostEvent::Input(InputEvent::Button {
        id: start,
        pressed: true,
    }))
    .unwrap();
    e.host_frame().unwrap();
    assert!(session.borrow().is_locked(), "the lock is put back");
    assert!(
        e.write_memory(0, RAM, &[1]).is_err(),
        "the agent is refused"
    );
    assert!(text(e.history(false)).contains("p1_start press"));
}

/// The frame hook sees every frame an agent's call runs, and none of the
/// host's own.
#[test]
fn the_frame_hook_sees_the_agents_frames() {
    let (mut e, _, _) = attached();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let log = Rc::clone(&seen);
    e.set_frame_hook(Some(Box::new(move |s: &DebugSession| {
        log.borrow_mut().push(s.frame_count());
    })));
    text(e.run_frames(3, false));
    assert_eq!(*seen.borrow(), [1, 2, 3]);
    e.host_frame().unwrap();
    assert_eq!(seen.borrow().len(), 3, "the host presents its own frames");

    // run_until steps cycle by cycle, and still reports each boundary.
    let until = phosphor_debugger::engine::Until {
        pcs: vec![(0, 0xFF_FFFE)],
        ..Default::default()
    };
    text(e.run_until(&until, 2));
    assert_eq!(*seen.borrow(), [1, 2, 3, 5, 6]);

    e.set_frame_hook(None);
    text(e.run_frames(1, false));
    assert_eq!(seen.borrow().len(), 5);
}

/// An action the host applied itself is only logged, and still replays.
#[test]
fn an_action_the_host_applied_is_logged_and_replays() {
    let (mut e, session, _) = attached();
    e.host_frame().unwrap();
    // The host pokes through its own path, then tells the engine.
    session
        .borrow_mut()
        .mutate()
        .unwrap()
        .poke(0, RAM, 0x42)
        .unwrap();
    e.host_applied(HostEvent::Poke {
        cpu: 0,
        addr: RAM,
        bytes: vec![0x42],
    })
    .unwrap();
    assert_eq!(
        session.borrow_mut().read(0, RAM),
        Some(0x42),
        "applied once, not twice over"
    );
    e.host_frame().unwrap();
    let straight = e.session().save_state().unwrap();
    text(e.run_to_frame(2));
    assert!(e.session().save_state().unwrap() == straight);
}
