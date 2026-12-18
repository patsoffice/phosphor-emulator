//! The oracle through the rhai bindings, on a bare Skyhook build.
//!
//! Everything a routine row declares has to be a map field, so these drive the
//! bindings the way a row would: one map in, a report object out. The point
//! being proved is that the effect set is *derived* rather than declared: no
//! script here says which bytes to compare, and the report names an address
//! the script never mentioned.

use std::cell::RefCell;
use std::rc::Rc;

use phosphor_machines::registry;
use phosphor_script::rhai_api::Machine;
use phosphor_script::{DebugSession, build_engine};
use rhai::{Array, Dynamic, Engine, Map, Scope};

fn engine_with_machine() -> (Engine, Scope<'static>) {
    let entry = registry::find("skyhook").expect("skyhook is registered");
    let mut session = DebugSession::from_machine((entry.create_bare)());
    session.mutate().unwrap().run_frames(1).unwrap();
    let m: Machine = Rc::new(RefCell::new(session));
    let mut scope = Scope::new();
    scope.push("m", m);
    (build_engine(), scope)
}

/// The classification every test here uses, written as a row would write it.
const RULES: &str = r#"
    let rules = classification(#{
        "Work RAM": "state",
        "Cartridge RAM": "state",
        "Playfield RAM": "state",
        "Motion-object RAM": "state",
        "Alpha RAM": "state",
        "Palette RAM": "state",
        "Sound RAM": "state",
        "AtariSystem1Board.clock": "cycle_derived",
        "AtariSystem1Board.clocks": "cycle_derived",
        "AtariSystem1Board.watchdog": "cycle_derived",
        "AtariSystem1SoundBus.clock": "cycle_derived",
        "AtariSystem1SoundBus.command_pending": "cycle_derived",
        "AtariSystem1SoundBus.sound_nmi": "cycle_derived",
        "System1.cpu": "compared_elsewhere",
        "AtariSystem1Sound.cpu": "compared_elsewhere",
    });
"#;

fn eval<T: Clone + 'static>(script: &str) -> T {
    let (engine, mut scope) = engine_with_machine();
    engine
        .eval_with_scope::<T>(&mut scope, script)
        .unwrap_or_else(|e| panic!("{e}\n--- script ---\n{script}"))
}

fn eval_err(script: &str) -> String {
    let (engine, mut scope) = engine_with_machine();
    engine
        .eval_with_scope::<Dynamic>(&mut scope, script)
        .expect_err("expected a throw")
        .to_string()
}

#[test]
fn a_chunk_map_lists_the_fields_a_row_would_classify() {
    let names: Array = eval(
        r#"
        let snap = m.snapshot();
        let map = m.chunk_map(snap);
        map.names()
    "#,
    );
    let names: Vec<String> = names
        .into_iter()
        .map(|d| d.into_string().unwrap())
        .collect();

    for want in ["Work RAM", "AtariSystem1SoundBus.soundlatch"] {
        assert!(names.iter().any(|n| n == want), "no {want:?} in {names:?}");
    }
}

/// **The point of the whole binding.** The script declares no byte range, and
/// the report still names the address that changed.
#[test]
fn the_effect_set_is_derived_rather_than_declared() {
    let effects: Array = eval(&format!(
        r#"
        {RULES}
        let before = m.snapshot();
        let map = m.chunk_map(before);

        // One run does nothing; the other stores an id the script never names
        // to the comparison.
        let reference = m.snapshot();
        m.restore(before);
        m.poke(0, 0x401C48, 0x3A);
        let candidate = m.snapshot();

        let report = m.compare(#{{
            "map": map, "rules": rules,
            "before": before, "reference": reference, "candidate": candidate,
            "witness": 1,
        }});
        report.effects()
    "#
    ));

    assert_eq!(effects.len(), 1, "got {effects:?}");
    let e = effects[0].clone().cast::<Map>();
    assert_eq!(e["addr"].as_int().unwrap(), 0x40_1C48);
    assert_eq!(e["region"].clone().into_string().unwrap(), "Work RAM");
    let after = e["after"].clone().cast::<Array>();
    assert_eq!(after[0].as_int().unwrap(), 0x3A);
}

/// The verdict a row branches on, including the distinction that an armed
/// watch seeing nothing is not evidence of quiet.
#[test]
fn the_verdict_distinguishes_witnessed_agreement_from_unwitnessed() {
    let verdicts: Map = eval(&format!(
        r#"
        {RULES}
        let before = m.snapshot();
        let map = m.chunk_map(before);
        let a = m.snapshot();
        let b = m.snapshot();

        let args = #{{
            "map": map, "rules": rules,
            "before": before, "reference": a, "candidate": b,
        }};

        let no_watch = m.compare(args);

        args.witness = 0;
        let watched_quiet = m.compare(args);

        args.witness = 4;
        let watched_busy = m.compare(args);

        #{{
            "none": no_watch.verdict(),
            "zero": watched_quiet.verdict(),
            "busy": watched_busy.verdict(),
            "none_w": no_watch.witnessed(),
            "zero_w": watched_quiet.witnessed(),
        }}
    "#
    ));

    let word = |k: &str| verdicts[k].clone().into_string().unwrap();
    assert_eq!(word("none"), "agreed_unwitnessed");
    assert_eq!(
        word("zero"),
        "agreed_unwitnessed",
        "an armed watch that saw nothing is not a witness"
    );
    assert_eq!(word("busy"), "agreed");
    // The two are still distinguishable to a caller that wants to know which
    // it was: -1 for "nothing looked", 0 for "looked and saw none".
    assert_eq!(verdicts["none_w"].as_int().unwrap(), -1);
    assert_eq!(verdicts["zero_w"].as_int().unwrap(), 0);
}

/// An unclassified field outranks a difference through the bindings too.
#[test]
fn an_unclassified_field_is_reported_through_the_bindings() {
    let out: Map = eval(
        r#"
        let rules = classification(#{ "AtariSystem1Board.clock": "cycle_derived" });
        let before = m.snapshot();
        let map = m.chunk_map(before);
        let reference = m.snapshot();
        m.restore(before);
        m.poke(0, 0x401C48, 0x3A);
        let candidate = m.snapshot();
        let report = m.compare(#{
            "map": map, "rules": rules,
            "before": before, "reference": reference, "candidate": candidate,
            "witness": 1,
        });
        #{ "verdict": report.verdict(), "unclassified": report.unclassified() }
    "#,
    );
    assert_eq!(
        out["verdict"].clone().into_string().unwrap(),
        "unclassified"
    );
    assert_eq!(out["unclassified"].clone().cast::<Array>().len(), 1);
}

#[test]
fn a_misspelled_classification_word_throws_naming_the_words() {
    let err = eval_err(r#"classification(#{ "Work RAM": "stait" })"#);
    assert!(
        err.contains("stait") && err.contains("cycle_derived"),
        "{err}"
    );
}

/// A planted call from a map, which is the shape a row already has.
#[test]
fn a_call_takes_a_map_and_reports_what_it_did() {
    let out: Map = eval(
        r#"
        // MOVEQ #42,D1 ; RTS
        m.write_bytes(0, 0x400000, [0x72, 0x2A, 0x4E, 0x75]);
        m.trace(true);
        let out = m.plant_call(#{
            "entry": 0x400000,
            "stack": 0x401F00,
            "sentinel": 0x401A00,
            "regs": #{ "d3": 7 },
            "mask_interrupts": true,
            "max_frames": 2,
        });
        #{
            "pc": m.pc(0), "d1": m.regs(0)["D1"], "d3": m.regs(0)["D3"],
            "frames": out.frames_crossed(), "masked": out.interrupts_masked(),
            "traced": out.traced(), "writes": out.write_count(),
        }
    "#,
    );

    assert_eq!(
        out["pc"].as_int().unwrap(),
        0x40_1A00,
        "reached the sentinel"
    );
    assert_eq!(out["d1"].as_int().unwrap(), 42, "the routine ran");
    assert_eq!(out["d3"].as_int().unwrap(), 7, "the argument went in");
    assert_eq!(out["frames"].as_int().unwrap(), 0);
    assert!(out["masked"].as_bool().unwrap());
    assert!(out["traced"].as_bool().unwrap());
}

#[test]
fn a_call_refuses_a_register_it_owns() {
    let err = eval_err(
        r#"
        m.write_bytes(0, 0x400000, [0x4E, 0x75]);
        m.plant_call(#{ "entry": 0x400000, "stack": 0x401F00, "sentinel": 0x401A00,
                  "regs": #{ "pc": 1 } })
    "#,
    );
    assert!(err.contains("pc"), "{err}");
}

#[test]
fn a_call_missing_a_required_field_says_which() {
    let err = eval_err(r#"m.plant_call(#{ "entry": 0x400000 })"#);
    assert!(err.contains("stack"), "{err}");
}

/// Correspondences as a row writes them: `[[addr, field, len]]`.
#[test]
fn a_correspondence_is_declared_as_a_row_field() {
    let out: Map = eval(&format!(
        r#"
        {RULES}
        rules = classification(#{{
            "Work RAM": "state",
            "AtariSystem1SoundBus.soundlatch": "correspondence",
            "AtariSystem1Board.clock": "cycle_derived",
            "System1.cpu": "compared_elsewhere",
        }});
        let before = m.snapshot();
        let map = m.chunk_map(before);
        let a = m.snapshot();
        let b = m.snapshot();
        let report = m.compare(#{{
            "map": map, "rules": rules,
            "before": before, "reference": a, "candidate": b,
            "witness": 2,
            "correspond": [[0x401C48, "AtariSystem1SoundBus.soundlatch", 1]],
        }});
        let c = report.correspondences();
        #{{ "n": c.len(), "outcome": c[0]["outcome"], "failed": c[0]["failed"],
            "what": c[0]["what"] }}
    "#
    ));

    assert_eq!(out["n"].as_int().unwrap(), 1);
    assert_eq!(
        out["outcome"].clone().into_string().unwrap(),
        "neither",
        "neither side delivered, which the delta form reports as agreement"
    );
    assert!(!out["failed"].as_bool().unwrap());
    assert!(
        out["what"]
            .clone()
            .into_string()
            .unwrap()
            .contains("401C48"),
        "the label should name the address"
    );
}

#[test]
fn a_correspondence_on_an_unmapped_address_throws() {
    let err = eval_err(&format!(
        r#"
        {RULES}
        let before = m.snapshot();
        let map = m.chunk_map(before);
        let a = m.snapshot();
        m.compare(#{{
            "map": map, "rules": rules,
            "before": before, "reference": a, "candidate": a,
            "correspond": [[0x000100, "AtariSystem1SoundBus.soundlatch", 1]],
        }})
    "#
    ));
    assert!(err.contains("000100") || err.contains("region"), "{err}");
}

/// The stack mask from one declared floor: the row says `stack_floor` and the
/// binding finds the region and its base.
#[test]
fn the_stack_floor_masks_the_dead_frame_from_one_row_field() {
    let out: Map = eval(&format!(
        r#"
        {RULES}
        let before = m.snapshot();
        let map = m.chunk_map(before);
        let reference = m.snapshot();
        m.restore(before);
        m.poke(0, 0x401C4A, 0x11);   // below the floor: live data
        m.poke(0, 0x401C4E, 0x22);   // above it: dead frame
        let candidate = m.snapshot();

        let report = m.compare(#{{
            "map": map, "rules": rules,
            "before": before, "reference": reference, "candidate": candidate,
            "witness": 2,
            "stack_floor": 0x401C4C,
            "stack_pointer": 0x401F00,
        }});
        let e = report.effects();
        #{{ "n": e.len(), "addr": e[0]["addr"] }}
    "#
    ));

    assert_eq!(
        out["n"].as_int().unwrap(),
        1,
        "the dead-frame write should be masked and the live one kept"
    );
    assert_eq!(out["addr"].as_int().unwrap(), 0x40_1C4A);
}

/// A report prints, because the consumer's harnesses print and a summary
/// script parses the lines.
#[test]
fn a_report_formats_for_printing() {
    let text: String = eval(&format!(
        r#"
        {RULES}
        let before = m.snapshot();
        let map = m.chunk_map(before);
        let a = m.snapshot();
        let report = m.compare(#{{
            "map": map, "rules": rules,
            "before": before, "reference": a, "candidate": a,
        }});
        report.to_string()
    "#
    ));

    assert!(text.contains("AGREED (unwitnessed)"), "{text}");
    assert!(text.contains("value already present"), "{text}");
    assert!(text.contains("nothing else moved"), "{text}");
}

/// The reference side of a comparison, from a script: run to a return address
/// and get the same four answers a planted call gives.
#[test]
fn an_observed_run_reports_its_writes_to_a_script() {
    let out: Map = eval(
        r#"
        // MOVE.B D0,(A0) ; RTS
        m.write_bytes(0, 0x400000, [0x10, 0x80, 0x4E, 0x75]);
        m.write_bytes(0, 0x401F00, [0x00, 0x40, 0x1A, 0x00]);  // return address
        m.trace(true);
        m.set_reg(0, "sr", 0x2700);
        m.set_reg(0, "d0", 0x5A);
        m.set_reg(0, "a0", 0x400900);
        m.set_reg(0, "a7", 0x401F00);
        m.set_reg(0, "pc", 0x400000);

        let out = m.run_until_observed(0, 0x401A00, 2);
        #{
            "traced": out.traced(), "frames": out.frames_crossed(),
            "writes": out.write_count(), "to_target": out.writes_to(0x400900),
        }
    "#,
    );

    assert!(out["traced"].as_bool().unwrap());
    assert_eq!(out["frames"].as_int().unwrap(), 0);
    assert!(out["writes"].as_int().unwrap() >= 1);
    assert_eq!(
        out["to_target"].as_int().unwrap(),
        1,
        "the store should be attributed to its address"
    );
}

/// Two deliveries to one device register, counted from a script. A snapshot
/// keeps only the second, so this is the case a comparison cannot see.
#[test]
fn a_script_can_count_two_deliveries_to_one_latch() {
    let n: i64 = eval(
        r#"
        // MOVE.B D0,(A0) ; MOVE.B D1,(A0) ; RTS
        m.write_bytes(0, 0x400000, [0x10, 0x80, 0x10, 0x81, 0x4E, 0x75]);
        m.trace(true);
        let out = m.plant_call(#{
            "entry": 0x400000, "stack": 0x401F00, "sentinel": 0x401A00,
            "regs": #{ "d0": 0x3A, "d1": 0x3B, "a0": 0xFE0001 },
        });
        out.writes_to(0xFE0001)
    "#,
    );
    assert_eq!(n, 2, "both deliveries, where the latch holds only the last");
}

/// A script can tell a CPU write from any other event without knowing the
/// label taxonomy. Filtering on a label ending "wr" would also catch "dma wr".
#[test]
fn trace_events_say_whether_they_are_a_cpu_write() {
    let out: Map = eval(
        r#"
        m.trace(true);
        m.poke(0, 0x400040, 0x11);
        let evs = m.events();
        let writes = evs.filter(|e| e.write);
        #{ "any": evs.len() > 0, "writes": writes.len(),
           "kind": if writes.len() > 0 { writes[0].kind } else { "" } }
    "#,
    );
    assert!(out["any"].as_bool().unwrap(), "the poke should be traced");
    assert!(out["writes"].as_int().unwrap() >= 1);
    assert!(
        out["kind"].clone().into_string().unwrap().contains("wr"),
        "got {:?}",
        out["kind"]
    );
}

/// Writable regions are readable from a script, so a row can resolve an
/// address itself when it needs to.
#[test]
fn writable_regions_are_visible_to_a_script() {
    let regions: Array = eval("m.writable_regions(0)");
    let work_ram = regions
        .into_iter()
        .map(|r| r.cast::<Map>())
        .find(|r| r["name"].clone().into_string().unwrap() == "Work RAM")
        .expect("the board reports its work RAM");

    assert_eq!(work_ram["base"].as_int().unwrap(), 0x40_0000);
    assert_eq!(work_ram["len"].as_int().unwrap(), 0x2000);
    assert!(!work_ram["banked"].as_bool().unwrap());
}
