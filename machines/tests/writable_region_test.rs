//! Registry-wide invariants for `BusDebug::writable_regions`, on bare
//! machines.
//!
//! The regions exist so that a caller holding a save chunk's offset can name
//! the address that holds it. Everything here checks a property that join
//! rests on: the regions a machine reports are the regions its save stores,
//! each placed region is addressable end to end, and no two of them claim the
//! same address.
//!
//! Everything iterates `registry::all()`, so a newly registered machine is
//! covered without touching this file.

use std::cell::RefCell;

use phosphor_core::core::DebugRegion;
use phosphor_core::core::machine::FrontendMachine;
use phosphor_core::core::save_state::ChunkTrace;
use phosphor_machines::registry;

/// How many CPUs a machine's debug bus hands out; 0 when it has no bus.
///
/// `writable_regions` is indexed over the same space, so this is what bounds
/// the sweep. A machine with no bus still gets one pass at index 0, which is
/// the case that must report nothing rather than panic.
fn cpu_count(machine: &dyn FrontendMachine) -> usize {
    machine.debug_bus().map_or(0, |bus| bus.cpus().len())
}

/// Guard against a vacuous suite: every test here iterates `registry::all()`,
/// so an empty registry would make all of them pass while checking nothing.
#[test]
fn the_registry_is_not_empty() {
    assert!(
        registry::all().len() > 30,
        "registry has {} machines, and the tests below iterate it, so they \
         would pass vacuously",
        registry::all().len()
    );
}

/// Every *placed* region can place every byte it claims, and a banked one
/// refuses consistently rather than answering for some offsets and not others.
///
/// A zero-length region, or a placed one whose last byte has no address, would
/// be a region a caller cannot use for the one thing regions are for.
#[test]
fn every_region_is_addressable_end_to_end() {
    let mut placed = 0usize;
    let mut banked: Vec<String> = Vec::new();
    for entry in registry::all() {
        let machine = (entry.create_bare)();
        for cpu in 0..cpu_count(&*machine).max(1) {
            for r in machine.writable_regions(cpu) {
                let id = entry.name;
                assert!(r.len > 0, "{id} cpu{cpu} {:?} is empty", r.name);

                let Some(base) = r.base else {
                    // Banked: no offset has an address, at either end.
                    assert_eq!(
                        r.address_of(0),
                        None,
                        "{id} cpu{cpu} {:?} is banked but placed offset 0",
                        r.name
                    );
                    assert_eq!(r.address_of(r.len - 1), None);
                    banked.push(format!("{id} cpu{cpu} {:?} len {:#X}", r.name, r.len));
                    continue;
                };

                assert_eq!(
                    r.address_of(0),
                    Some(base),
                    "{id} cpu{cpu} {:?} does not place its own base",
                    r.name
                );
                assert_eq!(
                    r.address_of(r.len - 1),
                    Some(base.wrapping_add(r.len - 1)),
                    "{id} cpu{cpu} {:?} cannot place its last byte",
                    r.name
                );
                assert_eq!(
                    r.address_of(r.len),
                    None,
                    "{id} cpu{cpu} {:?} places a byte past its end",
                    r.name
                );
                // The round trip, which is what a diff actually does: take an
                // offset to an address and back.
                let mid = r.len / 2;
                assert_eq!(
                    r.address_of(mid).and_then(|a| r.offset_of(a)),
                    Some(mid),
                    "{id} cpu{cpu} {:?} does not round-trip its middle byte",
                    r.name
                );
                placed += 1;
            }
        }
    }
    assert!(
        placed > 30,
        "only {placed} placed regions across the registry"
    );
    // A record in the output rather than an assertion about the count. Banked
    // regions are the ones a caller cannot name by address, so it is worth
    // seeing which they are; an early version of the detector called mirrored
    // regions banked and this listing is what showed it, with a fifth of the
    // registry in it instead of Major Havoc's paged RAM alone.
    eprintln!("{placed} placed regions, {} banked", banked.len());
    for line in &banked {
        eprintln!("  banked: {line}");
    }
}

/// No two *placed* regions of one CPU claim the same address.
///
/// Overlapping placed regions would make "the address holding this offset"
/// ambiguous. A mirror adds no entry at all, and a banked region reports no
/// base precisely so that it cannot collide with the regions laid over the
/// pages it nominally declared: Major Havoc's "Paged RAM" and "RAM 0800" are
/// that case, and it is what made the base an `Option`.
#[test]
fn no_two_placed_regions_of_one_cpu_overlap() {
    for entry in registry::all() {
        let machine = (entry.create_bare)();
        for cpu in 0..cpu_count(&*machine).max(1) {
            let mut regions: Vec<_> = machine
                .writable_regions(cpu)
                .into_iter()
                .filter(|r| !r.is_banked())
                .collect();
            regions.sort_by_key(|r| r.base);
            for pair in regions.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                let (abase, bbase) = (a.base.unwrap(), b.base.unwrap());
                let a_end = u64::from(abase) + u64::from(a.len);
                assert!(
                    a_end <= u64::from(bbase),
                    "{} cpu{cpu}: {:?} (${abase:X}+{:X}) overlaps {:?} (${bbase:X})",
                    entry.name,
                    a.name,
                    a.len,
                    b.name
                );
            }
        }
    }
}

/// **The invariant the design rests on.** Every region a machine reports has a
/// chunk of the same name and length in its save state, and every region chunk
/// in the save has a region.
///
/// Both come from `AccessKind::is_cpu_writable`, so they cannot disagree
/// unless somebody changes one without the other. That is exactly the change
/// worth catching: a caller joins a chunk named `Work RAM` to a region named
/// `Work RAM` and adds `base` to the offset, so a name or a length that drifts
/// silently produces wrong addresses rather than an error.
#[test]
fn reported_regions_match_the_regions_the_save_stores() {
    let mut compared = 0usize;
    for entry in registry::all() {
        let machine = (entry.create_bare)();
        let Some(data) = machine.save_state() else {
            continue; // no save support: nothing to agree with.
        };

        // Collect the region chunks the save actually wrote, by replaying its
        // load. Region chunks are the leaves of an address space's chunk, and
        // a region's name is its own rather than `Struct.field`, which is what
        // tells them apart from the fields around them.
        let mut target = (entry.create_bare)();
        let trace = RefCell::new(ChunkTrace::new());
        if target.load_state_traced(&data, &trace).is_err() {
            continue; // no traced load on this machine.
        }
        let saved: Vec<(String, u32)> = trace
            .borrow()
            .events()
            .iter()
            .filter(|e| !e.skipped && !e.name.contains('.'))
            .map(|e| (e.name.clone(), e.len))
            .collect();

        let mut reported: Vec<(String, u32)> = Vec::new();
        for cpu in 0..cpu_count(&*machine).max(1) {
            for r in machine.writable_regions(cpu) {
                reported.push((r.name.to_string(), r.len));
            }
        }
        if reported.is_empty() {
            continue; // a machine whose bus cannot say; covered elsewhere.
        }

        for item in &reported {
            assert!(
                saved.contains(item),
                "{}: reports a writable region {:?} of {} bytes, but its save \
                 has no such chunk; the save stores {saved:?}",
                entry.name,
                item.0,
                item.1
            );
            compared += 1;
        }
        for item in &saved {
            // The page table is an address space's own bookkeeping rather than
            // a region, and it is the one leaf chunk that is not one.
            if item.0 == "page table" {
                continue;
            }
            assert!(
                reported.contains(item),
                "{}: saves a region chunk {:?} of {} bytes that it does not \
                 report as writable; it reports {reported:?}",
                entry.name,
                item.0,
                item.1
            );
        }
    }
    assert!(compared > 30, "only {compared} regions compared");
}

/// A machine with no debug bus reports no regions rather than panicking, and a
/// caller is told the difference between that and "no writable memory" by the
/// documentation rather than by the value. Pinned so the default stays a value
/// and not an error.
#[test]
fn an_unknown_cpu_index_reports_no_regions() {
    for entry in registry::all().iter().take(5) {
        let machine = (entry.create_bare)();
        let regions: Vec<DebugRegion> = machine.writable_regions(99);
        assert!(
            regions.is_empty(),
            "{} reported {} regions for cpu 99",
            entry.name,
            regions.len()
        );
    }
}
