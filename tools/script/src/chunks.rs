//! Chunk-level comparison of two [`Snapshot`]s: what differs in a machine's
//! saved state, attributed to the field that holds it.
//!
//! # Why not compare the whole snapshot
//!
//! Because it always differs. A board saves state that advances with cycles
//! (on Atari System 1: `clock`, `clocks`, `watchdog` and the whole sound
//! subtree) and the CPU chunk saves the PC, so two runs of different cycle
//! cost differ everywhere before reaching a single mutation. Comparing two
//! snapshots wholesale answers "did these runs take the same time", which is
//! never the question.
//!
//! # What this does instead
//!
//! Reports **every chunk whose own bytes differ**, by name. Classification is
//! then a filter the caller applies to the result, which is deliberately the
//! opposite way round from skipping chunks during the comparison: a chunk
//! nobody has classified shows up as a finding rather than vanishing. A list
//! maintained by widening it until the suite passes converts a visible failure
//! into an invisible gap, and the only defense is for the unclassified case to
//! be loud.
//!
//! # Own bytes
//!
//! A chunk's own bytes are its payload minus the framed ranges of its direct
//! children, so a difference is attributed to the narrowest field that holds
//! it. `AtariSystem1Board.map` does not report a difference that belongs to
//! `Work RAM`; the CPU chunk, whose registers are written inline with only
//! `variant` framed, reports its own 82 bytes as one unit because the format
//! gives no way to subdivide them. That is why registers are compared through
//! `regs()` rather than here.

use std::cell::RefCell;
use std::ops::Range;

use phosphor_core::core::save_state::{CHUNK_HEADER_LEN, ChunkTrace};

use crate::session::Snapshot;

/// One saved field, with the byte range it occupies in a snapshot.
#[derive(Clone, Debug)]
pub struct Chunk {
    /// Every name from the root down, `/`-joined. Unambiguous where a leaf
    /// name is not: System 1 saves a `clock` on both the main board and the
    /// sound bus.
    pub path: String,
    /// The leaf name the reader filed this chunk under, as
    /// `Struct.field`, or a region's own name for an address space's regions.
    pub name: String,
    /// The tag within its parent.
    pub tag: u16,
    /// Nesting depth; 0 is a chunk in the machine's own body.
    pub depth: usize,
    /// Offset of the chunk header within the snapshot.
    pub offset: usize,
    /// Payload length, not counting the header.
    pub len: u32,
    /// The chunk was in the file but not in this build's configuration.
    pub skipped: bool,
    /// Indices of direct children in [`ChunkMap::chunks`].
    children: Vec<usize>,
}

impl Chunk {
    /// The payload, not counting the header.
    fn payload(&self) -> Range<usize> {
        let start = self.offset + CHUNK_HEADER_LEN;
        start..start + self.len as usize
    }

    /// The whole chunk, header included, as it sits inside its parent.
    fn framed(&self) -> Range<usize> {
        self.offset..self.offset + CHUNK_HEADER_LEN + self.len as usize
    }
}

/// The chunk tree of a machine's save state: every saved field with its byte
/// range.
///
/// Build one with [`SessionMut::chunk_map`](crate::SessionMut::chunk_map) and
/// reuse it. The layout is a property of the machine's type and configuration
/// rather than of any particular snapshot's bytes, so it is stable for as long
/// as the machine is open and discovering it once is the intended use.
#[derive(Clone, Debug)]
pub struct ChunkMap {
    chunks: Vec<Chunk>,
    /// Length of the snapshot the map was discovered from, as a guard against
    /// comparing snapshots the offsets do not describe.
    snapshot_len: usize,
}

impl ChunkMap {
    /// Build from a completed trace and the snapshot it was taken from.
    pub(crate) fn from_trace(trace: &ChunkTrace, snapshot_len: usize) -> Self {
        let events = trace.events();
        let mut chunks: Vec<Chunk> = Vec::with_capacity(events.len());
        // Index of the chunk currently open at each depth, so a path can be
        // built from the root and a child filed with its parent. Events arrive
        // in pre-order, which is what makes this a stack rather than a search.
        let mut open: Vec<usize> = Vec::new();

        for e in events {
            open.truncate(e.depth);
            let path = match open.last() {
                Some(&parent) => format!("{}/{}", chunks[parent].path, e.name),
                None => e.name.clone(),
            };
            let idx = chunks.len();
            if let Some(&parent) = open.last() {
                chunks[parent].children.push(idx);
            }
            chunks.push(Chunk {
                path,
                name: e.name.clone(),
                tag: e.tag,
                depth: e.depth,
                offset: e.offset,
                len: e.len,
                skipped: e.skipped,
                children: Vec::new(),
            });
            open.push(idx);
        }

        Self {
            chunks,
            snapshot_len,
        }
    }

    /// Every chunk, in the order the reader walked them (pre-order).
    pub fn chunks(&self) -> &[Chunk] {
        &self.chunks
    }

    /// The chunk at `path`, or `None`. Paths are `/`-joined from the root; a
    /// leaf name is accepted when it is unambiguous.
    pub fn find(&self, path: &str) -> Option<&Chunk> {
        self.chunks.iter().find(|c| c.path == path).or_else(|| {
            match self.chunks.iter().filter(|c| c.name == path).count() {
                1 => self.chunks.iter().find(|c| c.name == path),
                _ => None,
            }
        })
    }

    /// The byte ranges a chunk owns: its payload minus its direct children's
    /// framed ranges, ascending.
    fn own_ranges(&self, chunk: &Chunk) -> Vec<Range<usize>> {
        let payload = chunk.payload();
        let mut taken: Vec<Range<usize>> = chunk
            .children
            .iter()
            .map(|&i| self.chunks[i].framed())
            .collect();
        taken.sort_by_key(|r| r.start);

        let mut out = Vec::new();
        let mut at = payload.start;
        for t in taken {
            // A child outside the payload would mean the trace and the format
            // disagree; clamp rather than panic, and the length guard in
            // `diff` is what catches a genuinely malformed map.
            let start = t.start.clamp(payload.start, payload.end);
            let end = t.end.clamp(payload.start, payload.end);
            if start > at {
                out.push(at..start);
            }
            at = at.max(end);
        }
        if at < payload.end {
            out.push(at..payload.end);
        }
        out
    }

    /// Every chunk whose own bytes differ between `a` and `b`, in tree order.
    ///
    /// Both snapshots must be ones this map describes: the layout is fixed for
    /// a given machine, so a length mismatch means one of them came from
    /// somewhere else and the offsets would be read against the wrong bytes.
    pub fn diff(&self, a: &Snapshot, b: &Snapshot) -> Result<Vec<ChunkDiff>, String> {
        let (ab, bb) = (a.bytes(), b.bytes());
        for (which, blob) in [("a", ab), ("b", bb)] {
            if blob.len() != self.snapshot_len {
                return Err(format!(
                    "snapshot {which} is {} bytes but this chunk map describes {}; the map and \
                     the snapshot must come from the same machine",
                    blob.len(),
                    self.snapshot_len
                ));
            }
        }
        if a.machine_id() != b.machine_id() {
            return Err(format!(
                "snapshot a is from {} and b is from {}",
                a.machine_id(),
                b.machine_id()
            ));
        }

        let mut out = Vec::new();
        for chunk in &self.chunks {
            let mut runs: Vec<DiffRun> = Vec::new();
            for range in self.own_ranges(chunk) {
                // The overwhelmingly common case is a range that matches, and
                // slice equality is a memcmp that short-circuits. Without this
                // every comparison walks a System 1 board's megabyte of
                // cartridge RAM a byte at a time.
                if ab[range.clone()] == bb[range.clone()] {
                    continue;
                }
                // Offsets are reported relative to the chunk's payload, so a
                // region's `at` is an offset into that region.
                let base = chunk.payload().start;
                let mut run: Option<DiffRun> = None;
                for i in range {
                    if ab[i] == bb[i] {
                        if let Some(r) = run.take() {
                            runs.push(r);
                        }
                        continue;
                    }
                    match &mut run {
                        Some(r) => r.len += 1,
                        None => {
                            run = Some(DiffRun {
                                at: i - base,
                                len: 1,
                            })
                        }
                    }
                }
                if let Some(r) = run {
                    runs.push(r);
                }
            }
            if !runs.is_empty() {
                out.push(ChunkDiff {
                    path: chunk.path.clone(),
                    name: chunk.name.clone(),
                    tag: chunk.tag,
                    runs,
                });
            }
        }
        Ok(out)
    }
}

/// A run of differing bytes within one chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiffRun {
    /// Offset within the chunk's payload. For an address space's region this
    /// is the offset into the region, so adding the region's base gives the
    /// address.
    pub at: usize,
    pub len: usize,
}

impl DiffRun {
    /// One past the last differing byte.
    pub fn end(&self) -> usize {
        self.at + self.len
    }
}

/// One chunk whose own bytes differ, with the runs that differ.
#[derive(Clone, Debug)]
pub struct ChunkDiff {
    /// `/`-joined path from the root.
    pub path: String,
    /// Leaf name.
    pub name: String,
    /// Tag within the parent.
    pub tag: u16,
    /// Differing runs, ascending, coalesced.
    pub runs: Vec<DiffRun>,
}

impl ChunkDiff {
    /// Total differing bytes.
    pub fn bytes(&self) -> usize {
        self.runs.iter().map(|r| r.len).sum()
    }
}

/// Drop differing runs in the dead stack frame a returning routine leaves
/// behind: the addresses in `floor..sp` of the region based at `base`.
///
/// Both the ROM's routine and a reimplementation leave scratch under the stack
/// pointer, the bytes differ, and both are correct. Without this a comparison
/// reports a difference on every non-leaf routine.
///
/// For a compiled-C ROM the upper boundary is exact rather than approximate:
/// `link.w A6,-N` at entry and the matching `unlk` put the stack pointer back
/// above the frame, so at the `rts` everything the call wrote below `sp` is
/// dead by construction.
///
/// # Why there is a floor
///
/// A 68000 stack descends, so "dead" means *below* `sp`. But on System 1 the
/// stack and the program's globals share one region: the stack descends from
/// the top of work RAM while globals sit at the bottom. Masking everything
/// below `sp` would therefore mask every global in the region, which is to say
/// most of what the comparison exists to check. `floor` is the lowest address
/// the stack can reach, and the caller declares it because only the program's
/// own layout knows where its stack ends and its data begins.
///
/// A floor at or above `sp` masks nothing, which is the right answer for a
/// call that used no stack.
///
/// `base` is the region's base address, which the caller also supplies: a
/// chunk map names an address space's regions but does not place them. Stage
/// 3's `BusDebug::writable_regions` is what makes it discoverable.
///
/// A chunk left with no runs is removed entirely.
pub fn mask_dead_stack(diffs: &mut Vec<ChunkDiff>, region: &str, base: u32, floor: u32, sp: u32) {
    // Clamp the window into region-relative offsets. A stack pointer below the
    // region, or a floor above it, masks nothing rather than everything:
    // silently emptying the report would read as "nothing differed".
    let (Some(lo), Some(hi)) = (floor.checked_sub(base), sp.checked_sub(base)) else {
        return;
    };
    let (lo, hi) = (lo as usize, hi as usize);
    if lo >= hi {
        return;
    }

    for d in diffs.iter_mut() {
        if d.name != region && d.path != region {
            continue;
        }
        let mut kept: Vec<DiffRun> = Vec::with_capacity(d.runs.len());
        for r in &d.runs {
            // Anything outside the window survives whole; a run straddling it
            // keeps the halves that fall outside, which can be both.
            if r.at < lo {
                kept.push(DiffRun {
                    at: r.at,
                    len: r.len.min(lo - r.at),
                });
            }
            if r.end() > hi {
                let at = r.at.max(hi);
                kept.push(DiffRun {
                    at,
                    len: r.end() - at,
                });
            }
        }
        d.runs = kept;
    }
    diffs.retain(|d| !d.runs.is_empty());
}

/// How a saved field is treated when two runs of the same routine are
/// compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comparability {
    /// Must agree. A difference is an effect of the routine, or a bug.
    State,
    /// Differs by construction, because it advances with cycles and the two
    /// runs did not take the same number. Never compared.
    CycleDerived,
    /// Known to live somewhere else on one side: compared as a declared
    /// correspondence rather than byte for byte. Still reported, never masked.
    Correspondence,
    /// Not compared here because a finer comparison exists elsewhere.
    ///
    /// The CPU chunk is the case this exists for. Its own bytes are the
    /// registers, written inline with no per-register framing, so a byte
    /// comparison can only answer for all of them at once. That answer would
    /// be useless: it conflates the PC, which differs by construction because
    /// one side returns to a planted sentinel, with D2-D7 and A2-A6, which a
    /// compiled-C ROM's `movem.l` restores and which must therefore agree.
    /// Calling the chunk cycle-derived would hide a real bug and calling it
    /// state would fail every comparison, so registers are compared by name
    /// through `regs()` against the ABI's own tiering and the chunk is skipped
    /// here.
    ComparedElsewhere,
}

/// Which saved fields are comparable, as a reviewable list of chunk paths.
///
/// Applied to a [`ChunkMap::diff`] result rather than during the comparison,
/// so that a chunk nobody has classified is reported by
/// [`unclassified`](Self::unclassified) instead of being skipped.
#[derive(Clone, Debug, Default)]
pub struct Classification {
    rules: Vec<(String, Comparability)>,
}

impl Classification {
    pub fn new() -> Self {
        Self::default()
    }

    /// Classify one chunk, by `/`-joined path or by an unambiguous leaf name.
    pub fn with(mut self, path: &str, how: Comparability) -> Self {
        self.rules.push((path.to_string(), how));
        self
    }

    /// How `diff`'s chunk is classified, or `None` if nobody has said.
    pub fn of(&self, diff: &ChunkDiff) -> Option<Comparability> {
        self.of_named(&diff.path, &diff.name)
    }

    /// How the chunk at `path` (leaf name `name`) is classified.
    ///
    /// The form a caller wants when it is asking about a chunk that did *not*
    /// differ, and so has no [`ChunkDiff`] to ask with: which is how the report
    /// lists the comparable fields that held still.
    pub fn of_named(&self, path: &str, name: &str) -> Option<Comparability> {
        self.rules
            .iter()
            .find(|(p, _)| p == path || p == name)
            .map(|(_, how)| *how)
    }

    /// The differing chunks nobody has classified.
    ///
    /// The point of the whole arrangement. A board that gains a counter starts
    /// reporting here, which is a question, rather than quietly failing every
    /// call, which is pressure to widen a list.
    pub fn unclassified<'a>(&self, diffs: &'a [ChunkDiff]) -> Vec<&'a ChunkDiff> {
        diffs.iter().filter(|d| self.of(d).is_none()).collect()
    }

    /// The differing chunks classified [`Comparability::State`]: a difference
    /// in one of these is an effect, or a bug.
    pub fn state<'a>(&self, diffs: &'a [ChunkDiff]) -> Vec<&'a ChunkDiff> {
        diffs
            .iter()
            .filter(|d| self.of(d) == Some(Comparability::State))
            .collect()
    }
}

/// Collect a chunk trace of `data` by replaying its load into `machine`.
///
/// Separated from the session so the borrow is one statement.
pub(crate) fn trace_of(
    machine: &mut dyn phosphor_core::core::machine::FrontendMachine,
    data: &[u8],
) -> Result<ChunkMap, String> {
    let trace = RefCell::new(ChunkTrace::new());
    machine
        .load_state_traced(data, &trace)
        .map_err(|e| format!("replaying the snapshot's load to read its layout: {e}"))?;
    let trace = trace.borrow();
    Ok(ChunkMap::from_trace(&trace, data.len()))
}
