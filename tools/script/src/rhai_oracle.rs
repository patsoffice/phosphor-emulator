//! Rhai bindings for the snapshot call oracle: planted calls, the chunk map,
//! the classification, and the comparison report.
//!
//! Everything here is map-shaped on purpose. A consumer's routine table is a
//! list of rhai maps, one row per routine, and every declaration the oracle
//! needs has to be expressible as a field in such a row alongside the ones the
//! row already carries. So where the Rust API uses a builder chain or a struct
//! with eight fields, this layer takes one map and flattens it. A row stays a
//! row.
//!
//! The one thing it does not flatten away is the verdict's honesty. A
//! comparison with no witness reports `agreed_unwitnessed` and an armed watch
//! that saw nothing does not upgrade it, because a routine whose stores are
//! idempotent leaves state identical while doing real work. That distinction
//! is the whole reason the report is not a boolean.

use rhai::{Array, Dynamic, Engine, EvalAltResult, Map};

use crate::chunks::{Classification, Comparability, mask_dead_stack};
use crate::effects::{
    Comparison, Correspondence, CorrespondenceVerdict, EffectReport, Location, RegisterComparison,
    RegisterRules, Verdict, Witness,
};
use crate::rhai_api::Machine;
use crate::session::{CallOutcome, CallSpec, Snapshot, WindowOutcome};
use crate::{ChunkMap, DebugSession};

/// Register the oracle types and methods.
pub(crate) fn register(engine: &mut Engine) {
    engine.register_type_with_name::<ChunkMap>("ChunkMap");
    engine.register_type_with_name::<Classification>("Classification");
    engine.register_type_with_name::<CallOutcome>("CallOutcome");
    engine.register_type_with_name::<WindowOutcome>("WindowOutcome");
    engine.register_type_with_name::<EffectReport>("EffectReport");

    // --- The chunk map ---
    engine.register_fn(
        "chunk_map",
        |m: &mut Machine, snapshot: Snapshot| -> Result<ChunkMap, Box<EvalAltResult>> {
            m.borrow_mut()
                .mutate()
                .map_err(err)
                .and_then(|mut s| s.chunk_map(&snapshot).map_err(err))
        },
    );
    engine.register_fn("names", |map: &mut ChunkMap| -> Array {
        map.chunks()
            .iter()
            .map(|c| Dynamic::from(c.name.clone()))
            .collect()
    });
    engine.register_fn("paths", |map: &mut ChunkMap| -> Array {
        map.chunks()
            .iter()
            .map(|c| Dynamic::from(c.path.clone()))
            .collect()
    });
    engine.register_fn("field", |map: &mut ChunkMap, path: &str| -> Map {
        match map.find(path) {
            Some(c) => {
                let mut out = Map::new();
                out.insert("path".into(), Dynamic::from(c.path.clone()));
                out.insert("name".into(), Dynamic::from(c.name.clone()));
                out.insert("len".into(), Dynamic::from(c.len as i64));
                out
            }
            None => Map::new(),
        }
    });

    // --- The classification ---
    //
    // A map of chunk path to one of four words, which is how a row declares
    // what is comparable. Deliberately not a builder: a row is data.
    engine.register_fn(
        "classification",
        |rules: Map| -> Result<Classification, Box<EvalAltResult>> {
            let mut out = Classification::new();
            for (path, how) in rules {
                let word = how
                    .into_string()
                    .map_err(|_| err(format!("classification of {path:?} must be a string")))?;
                out = out.with(&path, comparability(&word, &path)?);
            }
            Ok(out)
        },
    );

    // --- Writable regions ---
    engine.register_fn("writable_regions", |m: &mut Machine, cpu: i64| -> Array {
        m.borrow()
            .writable_regions(cpu.max(0) as usize)
            .into_iter()
            .map(|r| {
                let mut out = Map::new();
                out.insert("name".into(), Dynamic::from(r.name.to_string()));
                out.insert("len".into(), Dynamic::from(r.len as i64));
                match r.base {
                    Some(b) => out.insert("base".into(), Dynamic::from(b as i64)),
                    None => out.insert("base".into(), Dynamic::UNIT),
                };
                out.insert("banked".into(), Dynamic::from(r.is_banked()));
                Dynamic::from(out)
            })
            .collect()
    });

    // --- Planted calls ---
    //
    // `plant_call` rather than `call`: rhai owns `call` as the
    // function-pointer invocation operator, and registering a method of that
    // name makes every use of it fail with "expecting Fn". Named for what the
    // README already calls these.
    engine.register_fn(
        "plant_call",
        |m: &mut Machine, spec: Map| -> Result<CallOutcome, Box<EvalAltResult>> {
            let spec = call_spec(&spec)?;
            m.borrow_mut()
                .mutate()
                .map_err(err)
                .and_then(|mut s| s.call(&spec).map_err(err))
        },
    );
    engine.register_fn("frames_crossed", |o: &mut CallOutcome| -> i64 {
        o.frames_crossed as i64
    });
    engine.register_fn("interrupts_masked", |o: &mut CallOutcome| -> bool {
        o.interrupts_masked
    });
    engine.register_fn("traced", |o: &mut CallOutcome| -> bool { o.traced });
    engine.register_fn("discarded", |o: &mut CallOutcome| -> i64 {
        o.discarded as i64
    });
    engine.register_fn("write_count", |o: &mut CallOutcome| -> i64 {
        o.writes.len() as i64
    });
    engine.register_fn("writes", |o: &mut CallOutcome| -> Array {
        write_array(&o.writes)
    });
    engine.register_fn("writes_to", |o: &mut CallOutcome, addr: i64| -> i64 {
        u32::try_from(addr).map_or(0, |a| o.writes_to(a) as i64)
    });

    // --- Observed runs: the reference side of a comparison ---
    //
    // The same four answers as a planted call, so neither side of a comparison
    // has to bracket the trace by hand. Forgetting the drain is what inflates a
    // witness and turns agreed_unwitnessed into agreed.
    engine.register_fn(
        "run_until_observed",
        |m: &mut Machine,
         cpu: i64,
         addr: i64,
         max_frames: i64|
         -> Result<WindowOutcome, Box<EvalAltResult>> {
            observed(m, cpu, &[addr], max_frames, false)
        },
    );
    engine.register_fn(
        "run_until_observed",
        |m: &mut Machine,
         cpu: i64,
         addrs: Array,
         max_frames: i64|
         -> Result<WindowOutcome, Box<EvalAltResult>> {
            let addrs: Vec<i64> = addrs.iter().filter_map(|a| a.as_int().ok()).collect();
            observed(m, cpu, &addrs, max_frames, false)
        },
    );
    engine.register_fn(
        "run_until_observed",
        |m: &mut Machine,
         cpu: i64,
         addr: i64,
         max_frames: i64,
         options: Map|
         -> Result<WindowOutcome, Box<EvalAltResult>> {
            observed(
                m,
                cpu,
                &[addr],
                max_frames,
                opt_bool_field(&options, "feed_watchdog", false),
            )
        },
    );
    engine.register_fn("frames_crossed", |o: &mut WindowOutcome| -> i64 {
        o.frames_crossed as i64
    });
    engine.register_fn("traced", |o: &mut WindowOutcome| -> bool { o.traced });
    engine.register_fn("discarded", |o: &mut WindowOutcome| -> i64 {
        o.discarded as i64
    });
    engine.register_fn("write_count", |o: &mut WindowOutcome| -> i64 {
        o.writes.len() as i64
    });
    engine.register_fn("writes", |o: &mut WindowOutcome| -> Array {
        write_array(&o.writes)
    });
    engine.register_fn("writes_to", |o: &mut WindowOutcome, addr: i64| -> i64 {
        u32::try_from(addr).map_or(0, |a| o.writes_to(a) as i64)
    });

    // --- The comparison ---
    engine.register_fn(
        "compare",
        |m: &mut Machine, args: Map| -> Result<EffectReport, Box<EvalAltResult>> {
            compare(&m.borrow(), &args)
        },
    );
    engine.register_fn("verdict", |r: &mut EffectReport| -> String {
        verdict_word(r.verdict()).to_string()
    });
    engine.register_fn("agreed", |r: &mut EffectReport| -> bool {
        matches!(r.verdict(), Verdict::Agreed)
    });
    engine.register_fn("witnessed", |r: &mut EffectReport| -> i64 {
        match r.witness {
            Witness::Writes(n) => n as i64,
            Witness::None => -1,
        }
    });
    engine.register_fn("effects", |r: &mut EffectReport| -> Array {
        r.effects
            .iter()
            .map(|e| {
                let mut out = Map::new();
                out.insert("addr".into(), opt_int(e.addr.map(i64::from)));
                out.insert("region".into(), Dynamic::from(e.region.clone()));
                out.insert("path".into(), Dynamic::from(e.path.clone()));
                out.insert("offset".into(), Dynamic::from(e.offset as i64));
                out.insert("before".into(), bytes(&e.before));
                out.insert("after".into(), bytes(&e.after));
                Dynamic::from(out)
            })
            .collect()
    });
    engine.register_fn("unchanged", |r: &mut EffectReport| -> Array {
        r.unchanged.iter().cloned().map(Dynamic::from).collect()
    });
    engine.register_fn("unclassified", |r: &mut EffectReport| -> Array {
        r.unclassified.iter().cloned().map(Dynamic::from).collect()
    });
    engine.register_fn("correspondences", |r: &mut EffectReport| -> Array {
        r.correspondences
            .iter()
            .map(|(what, v)| {
                let mut out = Map::new();
                out.insert("what".into(), Dynamic::from(what.clone()));
                out.insert("outcome".into(), Dynamic::from(correspondence_word(v)));
                out.insert("failed".into(), Dynamic::from(v.is_failure()));
                Dynamic::from(out)
            })
            .collect()
    });
    engine.register_fn("register_failures", |r: &mut EffectReport| -> Array {
        register_array(&r.register_failures)
    });
    engine.register_fn("register_permitted", |r: &mut EffectReport| -> Array {
        register_array(&r.register_permitted)
    });
    engine.register_fn("to_string", |r: &mut EffectReport| -> String {
        r.to_string()
    });
    engine.register_fn("to_debug", |r: &mut EffectReport| -> String {
        r.to_string()
    });
}

/// Run to `addrs` while observing, shared by the `run_until_observed` arities.
fn observed(
    m: &mut Machine,
    cpu: i64,
    addrs: &[i64],
    max_frames: i64,
    feed_watchdog: bool,
) -> Result<WindowOutcome, Box<EvalAltResult>> {
    let addrs: Vec<u32> = addrs
        .iter()
        .map(|a| u32::try_from(*a).map_err(|_| err(format!("address {a} is out of range"))))
        .collect::<Result<_, _>>()?;
    m.borrow_mut().mutate().map_err(err).and_then(|mut s| {
        s.run_until_observed(
            cpu.max(0) as usize,
            &addrs,
            max_frames.max(0) as u64,
            crate::session::RunUntilOptions { feed_watchdog },
        )
        .map_err(err)
    })
}

/// A trace event's write fields, as a script reads them.
fn write_array(writes: &[phosphor_core::core::debug_trace::DebugEvent]) -> Array {
    writes
        .iter()
        .map(|e| {
            let mut out = Map::new();
            out.insert("addr".into(), opt_int(e.addr.map(i64::from)));
            out.insert("value".into(), opt_int(e.value.map(i64::from)));
            out.insert("width".into(), Dynamic::from(i64::from(e.width)));
            out.insert("pc".into(), opt_int(e.pc.map(i64::from)));
            out.insert("region".into(), opt_str(e.region.map(str::to_string)));
            out.insert("device".into(), opt_str(e.device.map(str::to_string)));
            Dynamic::from(out)
        })
        .collect()
}

fn register_array(diffs: &[crate::effects::RegisterDiff]) -> Array {
    diffs
        .iter()
        .map(|d| {
            let mut out = Map::new();
            out.insert("name".into(), Dynamic::from(d.name.clone()));
            out.insert("reference".into(), Dynamic::from(d.reference as i64));
            out.insert("candidate".into(), Dynamic::from(d.candidate as i64));
            Dynamic::from(out)
        })
        .collect()
}

fn bytes(v: &[u8]) -> Dynamic {
    Dynamic::from(
        v.iter()
            .map(|b| Dynamic::from(i64::from(*b)))
            .collect::<Array>(),
    )
}

fn opt_int(v: Option<i64>) -> Dynamic {
    v.map_or(Dynamic::UNIT, Dynamic::from)
}

fn opt_str(v: Option<String>) -> Dynamic {
    v.map_or(Dynamic::UNIT, Dynamic::from)
}

fn err(e: impl std::fmt::Display) -> Box<EvalAltResult> {
    e.to_string().into()
}

fn verdict_word(v: Verdict) -> &'static str {
    match v {
        Verdict::Unclassified => "unclassified",
        Verdict::Differs => "differs",
        Verdict::Agreed => "agreed",
        Verdict::AgreedUnwitnessed => "agreed_unwitnessed",
    }
}

fn correspondence_word(v: &CorrespondenceVerdict) -> &'static str {
    match v {
        CorrespondenceVerdict::Matched(_) => "matched",
        CorrespondenceVerdict::Neither => "neither",
        CorrespondenceVerdict::Mismatched { .. } => "mismatched",
        CorrespondenceVerdict::Unresolved(_) => "unresolved",
    }
}

fn comparability(word: &str, path: &str) -> Result<Comparability, Box<EvalAltResult>> {
    match word {
        "state" => Ok(Comparability::State),
        "cycle_derived" => Ok(Comparability::CycleDerived),
        "compared_elsewhere" => Ok(Comparability::ComparedElsewhere),
        "correspondence" => Ok(Comparability::Correspondence),
        other => Err(err(format!(
            "{path:?} is classified {other:?}; the words are state, cycle_derived, \
             compared_elsewhere and correspondence"
        ))),
    }
}

// --- Map readers -----------------------------------------------------------

fn want<'a>(m: &'a Map, key: &str) -> Result<&'a Dynamic, Box<EvalAltResult>> {
    m.get(key)
        .ok_or_else(|| err(format!("the map needs a {key:?} field")))
}

fn want_int(m: &Map, key: &str) -> Result<i64, Box<EvalAltResult>> {
    want(m, key)?
        .as_int()
        .map_err(|_| err(format!("{key:?} must be an int")))
}

fn opt_int_field(m: &Map, key: &str) -> Option<i64> {
    m.get(key).and_then(|v| v.as_int().ok())
}

fn opt_bool_field(m: &Map, key: &str, default: bool) -> bool {
    m.get(key).and_then(|v| v.as_bool().ok()).unwrap_or(default)
}

fn u32_field(m: &Map, key: &str) -> Result<u32, Box<EvalAltResult>> {
    u32::try_from(want_int(m, key)?).map_err(|_| err(format!("{key:?} is outside 0 to $FFFFFFFF")))
}

/// Flatten a row's call fields into a [`CallSpec`].
fn call_spec(spec: &Map) -> Result<CallSpec, Box<EvalAltResult>> {
    let mut out = CallSpec::new(
        opt_int_field(spec, "cpu").unwrap_or(0).max(0) as usize,
        u32_field(spec, "entry")?,
        u32_field(spec, "stack")?,
        u32_field(spec, "sentinel")?,
    );
    out.mask_interrupts = opt_bool_field(spec, "mask_interrupts", true);
    out.feed_watchdog = opt_bool_field(spec, "feed_watchdog", false);
    out.max_frames = opt_int_field(spec, "max_frames").unwrap_or(1).max(0) as u64;

    if let Some(regs) = spec.get("regs") {
        let regs = regs
            .read_lock::<Map>()
            .ok_or_else(|| err("\"regs\" must be a map of register name to value"))?;
        for (name, value) in regs.iter() {
            let v = value
                .as_int()
                .map_err(|_| err(format!("register {name:?} must be an int")))?;
            out.regs.push((name.to_string(), v as u64));
        }
    }
    Ok(out)
}

/// Read a rhai register map (`m.regs(cpu)`'s shape) into the pairs the
/// comparison wants.
fn reg_pairs(v: &Dynamic, which: &str) -> Result<Vec<(String, u64)>, Box<EvalAltResult>> {
    let map = v.read_lock::<Map>().ok_or_else(|| {
        err(format!(
            "{which} registers must be a map, as regs(cpu) returns"
        ))
    })?;
    Ok(map
        .iter()
        .filter_map(|(n, v)| v.as_int().ok().map(|i| (n.to_string(), i as u64)))
        .collect())
}

/// The whole comparison, from one map.
fn compare(session: &DebugSession, args: &Map) -> Result<EffectReport, Box<EvalAltResult>> {
    let map = want(args, "map")?
        .clone()
        .try_cast::<ChunkMap>()
        .ok_or_else(|| err("\"map\" must be a ChunkMap from chunk_map()"))?;
    let rules = want(args, "rules")?
        .clone()
        .try_cast::<Classification>()
        .ok_or_else(|| err("\"rules\" must be a Classification from classification()"))?;
    let snap = |key: &str| -> Result<Snapshot, Box<EvalAltResult>> {
        want(args, key)?
            .clone()
            .try_cast::<Snapshot>()
            .ok_or_else(|| err(format!("{key:?} must be a Snapshot")))
    };
    let (before, reference, candidate) = (snap("before")?, snap("reference")?, snap("candidate")?);

    let cpu = opt_int_field(args, "cpu").unwrap_or(0).max(0) as usize;
    let regions = session.writable_regions(cpu);

    // Witness: an int write count, or absent for "nothing watched". A count of
    // zero stays a count, and does not become agreement.
    let witness = match opt_int_field(args, "witness") {
        Some(n) if n >= 0 => Witness::Writes(n as usize),
        _ => Witness::None,
    };

    // Correspondences: [[port_addr, rom_field, len], ...]. The port side is an
    // address because it is memory the consumer owns; the ROM side is a field
    // name because it is a device latch with no address of its own.
    let mut correspondences = Vec::new();
    if let Some(list) = args.get("correspond") {
        let list = list
            .read_lock::<Array>()
            .ok_or_else(|| err("\"correspond\" must be an array of [addr, field, len]"))?;
        for (i, entry) in list.iter().enumerate() {
            let row = entry
                .read_lock::<Array>()
                .ok_or_else(|| err(format!("correspondence {i} must be [addr, field, len]")))?;
            if row.len() != 3 {
                return Err(err(format!(
                    "correspondence {i} has {} element(s); it must be [addr, field, len]",
                    row.len()
                )));
            }
            let addr = u32::try_from(row[0].as_int().map_err(|_| err("addr must be an int"))?)
                .map_err(|_| err("addr is outside 0 to $FFFFFFFF"))?;
            let field = row[1]
                .clone()
                .into_string()
                .map_err(|_| err("the field name must be a string"))?;
            let len = row[2]
                .as_int()
                .map_err(|_| err("len must be an int"))?
                .max(0) as usize;
            let candidate_loc = Location::at_address(&regions, addr, len).ok_or_else(|| {
                err(format!(
                    "no placed writable region holds ${addr:06X}, so a correspondence there \
                     cannot be resolved"
                ))
            })?;
            correspondences.push(Correspondence {
                what: format!("${addr:06X} <-> {field}"),
                reference: Location::field(&field, len),
                candidate: candidate_loc,
            });
        }
    }

    // Registers: #{ answer: bool, reference: <regs map>, candidate: <regs map> }.
    let abi;
    let (ref_regs, cand_regs);
    let registers = match args.get("registers") {
        None => None,
        Some(v) => {
            let r = v
                .read_lock::<Map>()
                .ok_or_else(|| err("\"registers\" must be a map"))?;
            abi = RegisterRules::m68k_compiled_c(opt_bool_field(&r, "answer", false));
            ref_regs = reg_pairs(want(&r, "reference")?, "reference")?;
            cand_regs = reg_pairs(want(&r, "candidate")?, "candidate")?;
            Some(RegisterComparison {
                rules: &abi,
                reference: &ref_regs,
                candidate: &cand_regs,
            })
        }
    };

    let mut report = Comparison {
        map: &map,
        regions: &regions,
        rules: &rules,
        correspondences: &correspondences,
        registers,
        witness,
    }
    .run(&before, &reference, &candidate)
    .map_err(err)?;

    // The dead-stack mask, declared per routine as a floor. The region and its
    // base come from whichever placed region holds the floor, so a row says
    // one address rather than three.
    if let Some(floor) = opt_int_field(args, "stack_floor") {
        let floor = u32::try_from(floor).map_err(|_| err("\"stack_floor\" is out of range"))?;
        let sp = match opt_int_field(args, "stack_pointer") {
            Some(sp) => u32::try_from(sp).map_err(|_| err("\"stack_pointer\" is out of range"))?,
            // Not given: take the returned A7, which the ABI requires both
            // runs to agree on anyway.
            None => ref_a7(args)?,
        };
        let region = regions
            .iter()
            .find(|r| r.offset_of(floor).is_some())
            .ok_or_else(|| {
                err(format!(
                    "no placed writable region holds the stack floor ${floor:06X}"
                ))
            })?;
        let base = region.base.ok_or_else(|| {
            err(format!(
                "the region holding ${floor:06X} is banked, so it has no base"
            ))
        })?;
        // Re-run the addressing over the masked diff rather than filtering the
        // addressed effects, so an effect that straddles the boundary keeps
        // only its live half.
        mask_effects(&mut report, region.name, base, floor, sp);
    }

    Ok(report)
}

/// The returned stack pointer, from the reference registers in the row.
fn ref_a7(args: &Map) -> Result<u32, Box<EvalAltResult>> {
    let regs = args
        .get("registers")
        .and_then(|v| v.read_lock::<Map>().map(|m| m.clone()))
        .ok_or_else(|| {
            err(
                "\"stack_floor\" needs either \"stack_pointer\" or \"registers\", to know where \
                 the stack ended up",
            )
        })?;
    let reference = reg_pairs(want(&regs, "reference")?, "reference")?;
    reference
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("A7"))
        .map(|(_, v)| *v as u32)
        .ok_or_else(|| err("the reference registers have no A7, so the dead stack cannot be found"))
}

/// Apply the dead-stack mask to an already-addressed report.
fn mask_effects(report: &mut EffectReport, region: &str, base: u32, floor: u32, sp: u32) {
    use crate::chunks::{ChunkDiff, DiffRun};

    // Round-trip through the chunk-level shape, which is where the mask's
    // boundary arithmetic lives, so there is one implementation of it.
    let mut as_diffs: Vec<ChunkDiff> = report
        .effects
        .iter()
        .map(|e| ChunkDiff {
            path: e.path.clone(),
            name: e.region.clone(),
            tag: 0,
            runs: vec![DiffRun {
                at: e.offset,
                len: e.before.len(),
            }],
        })
        .collect();
    mask_dead_stack(&mut as_diffs, region, base, floor, sp);

    let kept: Vec<(String, usize, usize)> = as_diffs
        .iter()
        .flat_map(|d| d.runs.iter().map(|r| (d.path.clone(), r.at, r.len)))
        .collect();

    report.effects.retain_mut(|e| {
        match kept.iter().find(|(path, at, _)| {
            *path == e.path && *at >= e.offset && *at < e.offset + e.before.len()
        }) {
            None => false,
            Some((_, at, len)) => {
                // Trim to the surviving window.
                let skip = at - e.offset;
                e.before = e.before[skip..skip + len].to_vec();
                e.after = e.after[skip..skip + len].to_vec();
                e.addr = e.addr.map(|a| a + skip as u32);
                e.offset = *at;
                true
            }
        }
    });
}
