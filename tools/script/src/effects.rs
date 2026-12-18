//! The addressed effect report: what a routine did, said by address, with the
//! honesty about agreement that a byte comparison on its own cannot carry.
//!
//! [`chunks`](crate::chunks) answers "which saved field differs, and at what
//! offset". This turns that into "which address changed, from what to what",
//! joins the declared correspondences, and says what a reader may conclude.
//!
//! # Why agreement needs qualifying
//!
//! A comparison of two snapshots answers one question: do these hold the same
//! bytes. That is not the question the oracle is asked, and the gap is not
//! academic. A region reporting agreement with no differing bytes is three
//! situations at once:
//!
//! 1. neither run wrote to it,
//! 2. both wrote, and wrote the same values,
//! 3. both wrote values that were already there.
//!
//! The third is the common one, not the corner case. Project Sisyphus's null
//! test on `$160F6` reported 24 consecutive calls changing nothing while a
//! write watch showed `clr.b $36(A2)` and `clr.l $8(A2)` firing on most of
//! them: idempotent clears, storing zero into cells that already held zero. A
//! before-and-after comparison is blind to any write that stores the value
//! already present.
//!
//! So this module will not say "agreed" on the strength of byte equality
//! alone. A report carries a [`Witness`], and a run that nothing observed
//! yields [`Verdict::AgreedUnwitnessed`]: the two runs are consistent, which is
//! worth knowing and is not the same as either of them having done the work.

use std::fmt;

use phosphor_core::core::DebugRegion;

use crate::chunks::{ChunkDiff, ChunkMap, Classification, Comparability};
use crate::session::Snapshot;

/// One run of changed bytes, placed at an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Effect {
    /// The saved field that holds it, as the chunk map names it.
    pub region: String,
    /// Full `/`-joined chunk path, for a name that repeats.
    pub path: String,
    /// The address of the first byte, or `None` when the region is banked and
    /// so has no single placement, or has no region at all (a device field
    /// rather than memory).
    pub addr: Option<u32>,
    /// Offset of the first byte within the chunk's payload.
    pub offset: usize,
    pub before: Vec<u8>,
    pub after: Vec<u8>,
}

impl Effect {
    /// Bytes in this run.
    pub fn len(&self) -> usize {
        self.before.len()
    }

    /// Whether the run is empty, which it never is as constructed.
    pub fn is_empty(&self) -> bool {
        self.before.is_empty()
    }
}

impl fmt::Display for Effect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.addr {
            Some(a) => write!(f, "${a:06X}")?,
            None => write!(f, "{}+{:#X}", self.region, self.offset)?,
        }
        write!(f, "  ")?;
        for b in &self.before {
            write!(f, "{b:02X}")?;
        }
        write!(f, " -> ")?;
        for b in &self.after {
            write!(f, "{b:02X}")?;
        }
        if self.addr.is_some() {
            write!(f, "  ({})", self.region)?;
        }
        Ok(())
    }
}

/// A place a value can live: a saved field, an offset into it, and a width.
///
/// Built by name for a device field (`AtariSystem1SoundBus.soundlatch`), or by
/// address for memory, which is what [`at_address`](Self::at_address) is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub chunk: String,
    pub offset: usize,
    pub len: usize,
}

impl Location {
    /// A whole named field, from its start.
    pub fn field(chunk: &str, len: usize) -> Self {
        Self {
            chunk: chunk.to_string(),
            offset: 0,
            len,
        }
    }

    /// The `len` bytes at `addr`, resolved through the writable regions.
    ///
    /// `None` when no placed region holds the address, which includes a banked
    /// region: an address there is ambiguous, and guessing would put the
    /// correspondence on the wrong bytes.
    pub fn at_address(regions: &[DebugRegion], addr: u32, len: usize) -> Option<Self> {
        let region = regions.iter().find(|r| r.offset_of(addr).is_some())?;
        Some(Self {
            chunk: region.name.to_string(),
            offset: region.offset_of(addr)? as usize,
            len,
        })
    }
}

/// A pair of places expected to differ in *where* but to agree in *what*: the
/// fourth comparison category.
///
/// The consumer's case is a sound request. The ROM's routine hands the id to
/// the BIOS, which writes it to the sound command latch; the port writes a RAM
/// mailbox and its shim delivers later. A byte comparison sees the port's write
/// with nothing on the ROM side to compare against, so without this category
/// every sound-requesting call fails by construction, and an expected failure
/// indistinguishable from a bug is what brings back the pressure to mask the
/// mailbox.
#[derive(Clone, Debug)]
pub struct Correspondence {
    /// A label for the report.
    pub what: String,
    /// Where the reference run puts the value.
    pub reference: Location,
    /// Where the run under test puts it.
    pub candidate: Location,
}

/// What a correspondence came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CorrespondenceVerdict {
    /// Both sides changed, to the same bytes.
    Matched(Vec<u8>),
    /// Neither side changed. Consistent, and subject to the same blindness as
    /// any other agreement: an idempotent write looks like this.
    Neither,
    /// One changed and the other did not, or both changed to different values.
    Mismatched {
        reference: Option<Vec<u8>>,
        candidate: Option<Vec<u8>>,
    },
    /// A named place is not in this machine's chunk map, or runs past its end.
    Unresolved(String),
}

impl CorrespondenceVerdict {
    /// Whether this is a failure a caller should act on.
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Mismatched { .. } | Self::Unresolved(_))
    }
}

/// How much a register's value is allowed to differ between two runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterTier {
    /// The ABI restores it, so a difference is a real bug.
    MustMatch,
    /// Permitted to differ: caller-saved scratch the convention does not
    /// preserve. Reported, labeled, and never a failure.
    AbiPermitted,
    /// Not compared at all. The PC, which differs by construction because one
    /// side returns to a planted sentinel.
    NotCompared,
}

/// Which registers a routine's calling convention requires to come back
/// unchanged.
///
/// For the consumer's compiled-C ROM the convention is explicit in the
/// prologue, which makes this a contract rather than a guess:
///
/// ```text
/// link.w  A6,-N              ; frame pointer in A6
/// movem.l D2-D7/A2-A6,-(A7)  ; callee-saved set preserved at entry
///                            ; arguments on the stack: 8(A6), C(A6), ...
///                            ; return value in D0
/// ```
#[derive(Clone, Debug)]
pub struct RegisterRules {
    tiers: Vec<(String, RegisterTier)>,
    default: RegisterTier,
}

impl RegisterRules {
    /// The 68000 compiled-C convention above.
    ///
    /// `returns_value` is the consumer's `answer:` field: a routine that
    /// returns something must match in `D0`, and a void one leaves it scratch.
    /// That is the whole of the per-routine declaration, and it narrows the
    /// conservative default by hand rather than widening a mask.
    pub fn m68k_compiled_c(returns_value: bool) -> Self {
        let mut tiers: Vec<(String, RegisterTier)> = Vec::new();
        for n in 2..=7 {
            tiers.push((format!("D{n}"), RegisterTier::MustMatch));
        }
        for n in 2..=7 {
            // A2-A6 are callee-saved; A7 is restored by `unlk` plus the `rts`
            // pop, so it must come back too.
            tiers.push((format!("A{n}"), RegisterTier::MustMatch));
        }
        tiers.push((
            "D0".to_string(),
            match returns_value {
                true => RegisterTier::MustMatch,
                false => RegisterTier::AbiPermitted,
            },
        ));
        // Caller-saved scratch: the same convention that makes D2-D7
        // comparable explicitly permits these to differ.
        for n in ["D1", "A0", "A1"] {
            tiers.push((n.to_string(), RegisterTier::AbiPermitted));
        }
        // The CCR half of SR is scratch under the convention. Its system byte
        // arguably deserves must-match, which is an open question rather than
        // something to assert by splitting the register here.
        tiers.push(("SR".to_string(), RegisterTier::AbiPermitted));
        tiers.push(("PC".to_string(), RegisterTier::NotCompared));
        Self {
            tiers,
            // A register nobody classified is compared. The conservative
            // direction: a new register shows up as a difference to look at
            // rather than as silence.
            default: RegisterTier::MustMatch,
        }
    }

    /// Classify one register by the name `regs()` reports it under.
    pub fn tier(&self, name: &str) -> RegisterTier {
        self.tiers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map_or(self.default, |(_, t)| *t)
    }

    /// Override one register's tier.
    pub fn with(mut self, name: &str, tier: RegisterTier) -> Self {
        self.tiers.insert(0, (name.to_string(), tier));
        self
    }
}

/// One register that differs between two runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisterDiff {
    pub name: String,
    pub reference: u64,
    pub candidate: u64,
    pub tier: RegisterTier,
}

impl fmt::Display for RegisterDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {:X} -> {:X}",
            self.name, self.reference, self.candidate
        )
    }
}

/// The registers to compare and the convention to judge them by.
#[derive(Clone, Copy, Debug)]
pub struct RegisterComparison<'a> {
    pub rules: &'a RegisterRules,
    pub reference: &'a [(String, u64)],
    pub candidate: &'a [(String, u64)],
}

/// Every register that differs, with its tier. `NotCompared` registers are
/// left out entirely.
pub fn compare_registers(c: &RegisterComparison<'_>) -> Vec<RegisterDiff> {
    c.reference
        .iter()
        .filter_map(|(name, reference)| {
            let candidate = c
                .candidate
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| *v)?;
            if candidate == *reference {
                return None;
            }
            let tier = c.rules.tier(name);
            (tier != RegisterTier::NotCompared).then(|| RegisterDiff {
                name: name.clone(),
                reference: *reference,
                candidate,
                tier,
            })
        })
        .collect()
}

/// Whether anything observed the window, which decides what agreement means.
///
/// See the module docs: byte equality cannot distinguish "neither side wrote"
/// from "both wrote the value already there", and only a write watch can.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Witness {
    /// A write watch saw this many writes during the window. Agreement then
    /// means the work happened and matched.
    Writes(usize),
    /// Nothing observed the window. Agreement means the snapshots match, which
    /// does not establish that either side wrote anything.
    None,
}

/// What a reader may conclude from a report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Something differs that nobody has classified. Not a result: a question,
    /// and deliberately ranked above a difference so it cannot be read as one.
    Unclassified,
    /// Comparable state differs, or a correspondence failed.
    Differs,
    /// Comparable state agrees and a witness saw work happen.
    Agreed,
    /// Comparable state agrees and nothing watched the window, so this is
    /// consistency rather than evidence.
    AgreedUnwitnessed,
}

/// The whole result of comparing two runs of one routine.
#[derive(Clone, Debug)]
pub struct EffectReport {
    /// Differences in fields classified [`Comparability::State`], addressed.
    pub effects: Vec<Effect>,
    /// Comparable fields that held still, by name. Listed rather than counted
    /// because "nothing else moved" is the finding, and a report that shows
    /// only differences cannot state it.
    pub unchanged: Vec<String>,
    /// Differing fields nobody classified, by path.
    pub unclassified: Vec<String>,
    /// Differing fields classified cycle-derived: counted, since they differ
    /// by construction and listing them is noise.
    pub cycle_derived: usize,
    /// Differing fields classified as compared elsewhere (the CPU registers).
    pub compared_elsewhere: usize,
    /// Correspondence outcomes, in declaration order.
    pub correspondences: Vec<(String, CorrespondenceVerdict)>,
    /// Registers the convention requires to match and which did not. Failures.
    pub register_failures: Vec<RegisterDiff>,
    /// Registers the convention permits to differ and which did.
    ///
    /// Reported rather than hidden, and never a failure. This is the whole of
    /// "classify the report, not the pass": a port written idiomatically
    /// rather than transliterated will differ here, and the only way that does
    /// not become pressure to widen a mask is for the difference to arrive
    /// already labeled as permitted.
    pub register_permitted: Vec<RegisterDiff>,
    /// What observed the window.
    pub witness: Witness,
}

impl EffectReport {
    /// What a reader may conclude.
    pub fn verdict(&self) -> Verdict {
        if !self.unclassified.is_empty() {
            return Verdict::Unclassified;
        }
        let failed = self.correspondences.iter().any(|(_, v)| v.is_failure());
        if !self.effects.is_empty() || failed || !self.register_failures.is_empty() {
            return Verdict::Differs;
        }
        match self.witness {
            Witness::Writes(n) if n > 0 => Verdict::Agreed,
            _ => Verdict::AgreedUnwitnessed,
        }
    }
}

impl fmt::Display for EffectReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.verdict() {
            Verdict::Unclassified => writeln!(
                f,
                "UNCLASSIFIED: {} field(s) differ that nobody has classified. \
                 Classify them before reading anything else here.",
                self.unclassified.len()
            )?,
            Verdict::Differs => writeln!(f, "DIFFERS: {} effect(s)", self.effects.len())?,
            Verdict::Agreed => writeln!(
                f,
                "AGREED: comparable state matches, and {} write(s) were seen in \
                 the window",
                match self.witness {
                    Witness::Writes(n) => n,
                    Witness::None => 0,
                }
            )?,
            Verdict::AgreedUnwitnessed => writeln!(
                f,
                "AGREED (unwitnessed): comparable state matches, but nothing \
                 watched the window, so this does not establish that either run \
                 wrote anything. A comparison cannot see a write that stores \
                 the value already present."
            )?,
        }

        for path in &self.unclassified {
            writeln!(f, "  unclassified: {path}")?;
        }
        for effect in &self.effects {
            writeln!(f, "  {effect}")?;
        }
        for r in &self.register_failures {
            writeln!(f, "  register {r}  (the convention restores it)")?;
        }
        for r in &self.register_permitted {
            writeln!(f, "  register {r}  (permitted by the ABI)")?;
        }
        for (what, verdict) in &self.correspondences {
            let line = match verdict {
                CorrespondenceVerdict::Matched(v) => {
                    format!("matched ({})", hex(v))
                }
                CorrespondenceVerdict::Neither => "neither side changed".to_string(),
                CorrespondenceVerdict::Mismatched {
                    reference,
                    candidate,
                } => format!(
                    "MISMATCH: reference {}, candidate {}",
                    reference.as_deref().map_or("unchanged".to_string(), hex),
                    candidate.as_deref().map_or("unchanged".to_string(), hex),
                ),
                CorrespondenceVerdict::Unresolved(why) => format!("UNRESOLVED: {why}"),
            };
            writeln!(f, "  correspondence {what}: {line}")?;
        }

        // The null result, which is the point of the whole exercise and the
        // half a report that lists only differences cannot state.
        if self.unchanged.is_empty() {
            writeln!(f, "  (no comparable field held still)")?;
        } else {
            writeln!(
                f,
                "  nothing else moved: {} comparable field(s) held still ({})",
                self.unchanged.len(),
                self.unchanged.join(", ")
            )?;
        }
        if self.cycle_derived > 0 {
            writeln!(
                f,
                "  {} cycle-derived field(s) differ, as they must",
                self.cycle_derived
            )?;
        }
        if self.compared_elsewhere > 0 {
            writeln!(
                f,
                "  {} field(s) compared elsewhere (registers go through regs())",
                self.compared_elsewhere
            )?;
        }
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// Everything needed to judge one pair of runs, so the call is not eight
/// positional arguments of the same few types.
pub struct Comparison<'a> {
    pub map: &'a ChunkMap,
    pub regions: &'a [DebugRegion],
    pub rules: &'a Classification,
    pub correspondences: &'a [Correspondence],
    /// The registers at each run's return, and the convention to judge them
    /// by. `None` skips the register half, which is what a caller comparing
    /// memory alone wants.
    pub registers: Option<RegisterComparison<'a>>,
    pub witness: Witness,
}

impl Comparison<'_> {
    /// Build the addressed report.
    ///
    /// `before` is the shared entry state both runs started from, `reference`
    /// is where the run being trusted ended, and `candidate` where the run
    /// under test ended. Correspondences are checked across all three, because
    /// a correspondence is a statement about two *deltas* rather than two
    /// values: see [`check_correspondence`].
    pub fn run(
        &self,
        before: &Snapshot,
        reference: &Snapshot,
        candidate: &Snapshot,
    ) -> Result<EffectReport, String> {
        compare_runs(self, before, reference, candidate)
    }
}

/// [`Comparison::run`]'s body.
fn compare_runs(
    c: &Comparison<'_>,
    before: &Snapshot,
    reference: &Snapshot,
    candidate: &Snapshot,
) -> Result<EffectReport, String> {
    let Comparison {
        map,
        regions,
        rules,
        correspondences,
        registers,
        witness,
    } = *c;
    let diffs = map.diff(reference, candidate)?;

    let mut effects = Vec::new();
    let mut unclassified = Vec::new();
    let mut cycle_derived = 0usize;
    let mut compared_elsewhere = 0usize;
    for d in &diffs {
        match rules.of(d) {
            None => unclassified.push(d.path.clone()),
            Some(Comparability::CycleDerived) => cycle_derived += 1,
            Some(Comparability::ComparedElsewhere) => compared_elsewhere += 1,
            // A correspondence's own fields are expected to differ; the
            // correspondence below is what judges them, so they are not also
            // reported as effects.
            Some(Comparability::Correspondence) => {}
            Some(Comparability::State) => {
                effects.extend(addressed(map, regions, d, reference, candidate)?);
            }
        }
    }

    // Comparable fields that held still. Only those classified State: a
    // cycle-derived field holding still says nothing.
    let moved: Vec<&str> = diffs.iter().map(|d| d.path.as_str()).collect();
    let unchanged: Vec<String> = map
        .chunks()
        .iter()
        .filter(|c| !moved.contains(&c.path.as_str()))
        .filter(|c| rules.of_named(&c.path, &c.name) == Some(Comparability::State))
        .map(|c| c.name.clone())
        .collect();

    let correspondences = correspondences
        .iter()
        .map(|c| {
            (
                c.what.clone(),
                check_correspondence(map, c, before, reference, candidate),
            )
        })
        .collect();

    let (register_failures, register_permitted) = match &registers {
        None => (Vec::new(), Vec::new()),
        Some(rc) => compare_registers(rc)
            .into_iter()
            .partition(|d| d.tier == RegisterTier::MustMatch),
    };

    Ok(EffectReport {
        effects,
        unchanged,
        unclassified,
        cycle_derived,
        compared_elsewhere,
        correspondences,
        register_failures,
        register_permitted,
        witness,
    })
}

/// Join one chunk diff to addresses and byte values.
fn addressed(
    map: &ChunkMap,
    regions: &[DebugRegion],
    diff: &ChunkDiff,
    reference: &Snapshot,
    candidate: &Snapshot,
) -> Result<Vec<Effect>, String> {
    let chunk = map
        .find(&diff.path)
        .ok_or_else(|| format!("chunk {:?} is not in the map", diff.path))?;
    let payload = chunk.offset + phosphor_core::core::save_state::CHUNK_HEADER_LEN;
    let region = regions.iter().find(|r| r.name == diff.name);

    Ok(diff
        .runs
        .iter()
        .map(|run| {
            let from = payload + run.at;
            Effect {
                region: diff.name.clone(),
                path: diff.path.clone(),
                // A field that is not a memory region (a device latch) has no
                // address, and so does a banked region.
                addr: region.and_then(|r| r.address_of(run.at as u32)),
                offset: run.at,
                before: reference.bytes()[from..from + run.len].to_vec(),
                after: candidate.bytes()[from..from + run.len].to_vec(),
            }
        })
        .collect())
}

/// Judge one correspondence by comparing **deltas**, not values.
///
/// The value form is wrong, and wrong on most calls rather than at an edge.
/// `port.$401C48 == rom.soundlatch` compares two fields with unrelated
/// histories: in the single-machine oracle the genuine timeline never writes
/// the mailbox and every restore puts it back, so the port side reads as "the
/// id this call requested", while the latch carries the whole run's history and
/// holds whatever the last real sound was. On a call where neither side
/// requests anything they differ spuriously.
///
/// So the question asked here is "did both change, to the same thing, or did
/// neither change", which both snapshot pairs already answer.
pub fn check_correspondence(
    map: &ChunkMap,
    c: &Correspondence,
    before: &Snapshot,
    reference: &Snapshot,
    candidate: &Snapshot,
) -> CorrespondenceVerdict {
    let reference_delta = match delta(map, &c.reference, before, reference) {
        Ok(d) => d,
        Err(e) => return CorrespondenceVerdict::Unresolved(e),
    };
    let candidate_delta = match delta(map, &c.candidate, before, candidate) {
        Ok(d) => d,
        Err(e) => return CorrespondenceVerdict::Unresolved(e),
    };

    match (reference_delta, candidate_delta) {
        (None, None) => CorrespondenceVerdict::Neither,
        (Some(r), Some(k)) if r == k => CorrespondenceVerdict::Matched(r),
        (reference, candidate) => CorrespondenceVerdict::Mismatched {
            reference,
            candidate,
        },
    }
}

/// The new bytes at `loc` if they changed between `before` and `after`, or
/// `None` if they did not.
fn delta(
    map: &ChunkMap,
    loc: &Location,
    before: &Snapshot,
    after: &Snapshot,
) -> Result<Option<Vec<u8>>, String> {
    let chunk = map
        .find(&loc.chunk)
        .ok_or_else(|| format!("no saved field named {:?}", loc.chunk))?;
    if loc.offset + loc.len > chunk.len as usize {
        return Err(format!(
            "{:?} is {} bytes, so {} byte(s) at offset {:#X} run past its end",
            loc.chunk, chunk.len, loc.len, loc.offset
        ));
    }
    let from = chunk.offset + phosphor_core::core::save_state::CHUNK_HEADER_LEN + loc.offset;
    let span = from..from + loc.len;
    let (was, now) = (&before.bytes()[span.clone()], &after.bytes()[span]);
    Ok((was != now).then(|| now.to_vec()))
}
