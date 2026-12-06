//! The engine attached to a machine a host runs: the host's own cold boot,
//! a shared session, and the hooks a host calls when it drives the machine
//! itself.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use phosphor_debugger::{Boot, Engine, HostBuild, Out};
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
