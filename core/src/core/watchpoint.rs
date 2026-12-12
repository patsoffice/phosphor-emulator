//! Shared watchpoint machinery for address spaces and debug tooling.
//!
//! Watchpoints are debug/observation state, not address decode or memory
//! storage. Keeping them in their own module lets page-table address spaces,
//! manual `BusDebug` implementations, and (later) device-register watchpoints
//! reuse the same machinery.
//!
//! These are the canonical shared debug types described in
//! `docs/designs/address-space-refactor.md` and consumed by
//! `docs/designs/debug-observability.md`:
//!
//! - [`WatchpointHit`] — full hit metadata (queued, not single-slot)
//! - [`DebugAccessSource`] — debug-facing "who did the access" enum
//! - [`Watchpoints`] — watchpoint set plus a FIFO hit queue
//!
//! `check_read`/`check_write` accept the observability metadata (`cycle`,
//! `pc`) from the caller and derive `phase` from the access kind; callers
//! that also know `region`/`device` names build the hit themselves and
//! queue it with [`Watchpoints::push_hit`].

use std::collections::VecDeque;

use crate::core::bus::BusMaster;

/// Whether a watchpoint triggers on reads, writes, or both.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WatchpointKind {
    Read,
    Write,
}

/// An extra predicate on a watchpoint's accessed value.
///
/// [`Always`](Self::Always) preserves the plain "fire on any access"
/// behavior; the other variants let a watchpoint fire only on a specific
/// value, a bit pattern, or a change — so a headless hunt can say "break when
/// `0x4E5F` is written" or "break when this variable changes" without
/// wading through every access. The comparison uses the low `width * 8` bits
/// of the part of the access the watchpoint sees: all of it when the access
/// starts at the watched address, the bytes from there on when it starts below
/// (see [`seen_by`] and [`Watchpoint::evaluate`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchpointCondition {
    /// Fire on every access (the default; matches unconditional watchpoints).
    Always,
    /// Fire when `(value & width_mask) == v`.
    Equals(u32),
    /// Fire when `(value & mask) == expected` (bit tests / any-of ranges).
    Bits { mask: u32, expected: u32 },
    /// Fire when the value differs from the last one observed at this
    /// address/kind (the first observation counts as a change).
    Changed,
}

/// Mask selecting the low `width` bytes of an accessed value.
///
/// Watchpoint values carry the low `width * 8` significant bits; width 0 (no
/// value) and widths ≥ 4 use the full 32-bit value.
#[inline]
fn width_mask(width: u8) -> u32 {
    match width {
        1 => 0xFF,
        2 => 0xFFFF,
        3 => 0x00FF_FFFF,
        _ => 0xFFFF_FFFF,
    }
}

/// Where the bytes of a multi-byte access sit in its value.
///
/// Only matters for an access wider than a byte, so an 8-bit address space
/// never has to choose. It decides what a watchpoint above the start of a wide
/// access sees: on a big-endian bus the byte at `addr + 1` of a word is the low
/// byte of the value, on a little-endian bus the high one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ByteOrder {
    /// The lowest address holds the least significant byte.
    #[default]
    Little,
    /// The lowest address holds the most significant byte (the 68000).
    Big,
}

/// The part of an access that a watchpoint at `watch` sees, as `(value,
/// width)`, or `None` when the access does not cover `watch`.
///
/// An access covers the bytes `[addr, addr + width)`, and one of width 0 (no
/// value) covers `addr` alone. A watchpoint at the start of the access sees all
/// of it. One above the start sees the access as if it began at the watched
/// address: the bytes from there to the end. So a byte watchpoint on the low
/// byte of a 68000 word sees that byte, and a word write that only covers a
/// watched byte is never missed for not starting on it.
#[inline]
fn seen_by(order: ByteOrder, watch: u32, addr: u32, value: u32, width: u8) -> Option<(u32, u8)> {
    let offset = watch.wrapping_sub(addr);
    if offset == 0 {
        return Some((value, width));
    }
    // The value is a u32, so no access carries more than four bytes of it.
    if offset >= u32::from(width.min(4)) {
        return None;
    }
    let rest = width.min(4) - offset as u8;
    let value = match order {
        ByteOrder::Big => value,
        ByteOrder::Little => value >> (offset * 8),
    };
    Some((value & width_mask(rest), rest))
}

/// Whether a hit was recorded before or after the access took effect.
///
/// Write hits are recorded `Before` the side effect is applied: boards
/// check write watchpoints at the top of bus dispatch, so the hit (and the
/// debugger pause at the end of the cycle) reflects metadata captured
/// pre-mutation. Read hits are recorded `After` the access because the
/// value is only known once the read completes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WatchpointPhase {
    Before,
    After,
}

/// Debug-facing source of a memory access.
///
/// Shared by watchpoints, debug events, and manual `BusDebug`
/// implementations — used instead of the core-specific [`BusMaster`] so
/// generic watchpoint/event code need not depend on it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DebugAccessSource {
    /// Access performed by a CPU (by index).
    Cpu(usize),
    /// Access performed by DMA.
    Dma,
    /// Access performed by a named device.
    Device(&'static str),
    /// Access performed by the frontend (memory viewer poke, etc.).
    Frontend,
    /// Source not recorded.
    Unknown,
}

impl From<BusMaster> for DebugAccessSource {
    fn from(master: BusMaster) -> Self {
        match master {
            BusMaster::Cpu(i) => DebugAccessSource::Cpu(i),
            BusMaster::Dma | BusMaster::DmaVram => DebugAccessSource::Dma,
        }
    }
}

/// A single watchpoint: one byte address in one CPU's address space,
/// optionally gated by a value [`condition`](WatchpointCondition). Any access
/// that covers the byte fires it, not only one that starts there.
#[derive(Clone, Copy, Debug)]
pub struct Watchpoint {
    /// Index of the CPU whose address space is watched.
    pub cpu_index: usize,
    /// Address of the watched byte.
    pub addr: u32,
    /// Trigger on reads or writes.
    pub kind: WatchpointKind,
    /// Extra value predicate; [`WatchpointCondition::Always`] fires on any access.
    pub condition: WatchpointCondition,
    /// Last value observed at this address/kind (state for
    /// [`WatchpointCondition::Changed`]). Not part of identity.
    last_value: Option<u32>,
}

/// Identity ignores `last_value` (runtime state), so a watchpoint's set/clear
/// identity is stable as its `Changed` history accumulates. The condition *is*
/// part of identity, so the same address can carry distinct conditions.
impl PartialEq for Watchpoint {
    fn eq(&self, other: &Self) -> bool {
        self.cpu_index == other.cpu_index
            && self.addr == other.addr
            && self.kind == other.kind
            && self.condition == other.condition
    }
}

impl Watchpoint {
    /// Evaluate this watchpoint's condition against an access `value` of
    /// `width` bytes, returning whether it should fire. Updates the `Changed`
    /// history as a side effect, so it must be called on every matching
    /// access (not short-circuited away).
    fn evaluate(&mut self, value: u32, width: u8) -> bool {
        let v = value & width_mask(width);
        match self.condition {
            WatchpointCondition::Always => true,
            WatchpointCondition::Equals(target) => v == target,
            WatchpointCondition::Bits { mask, expected } => (value & mask) == expected,
            WatchpointCondition::Changed => {
                let changed = self.last_value != Some(v);
                self.last_value = Some(v);
                changed
            }
        }
    }
}

/// Details of a watchpoint hit, consumed by the debugger.
///
/// Canonical shape shared between the address-space refactor and
/// debug-observability. Instrumented boards populate all fields; boards
/// not yet migrated leave the unknown metadata at its defaults (`cycle` 0,
/// `pc`/`region`/`device` `None`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WatchpointHit {
    /// Index of the CPU whose address space the watchpoint lives in.
    pub cpu_index: usize,
    /// Who performed the access.
    pub source: DebugAccessSource,
    /// Machine cycle of the access (0 until instrumented).
    pub cycle: u64,
    /// Program counter at the access, when known.
    pub pc: Option<u32>,
    /// Start address of the access that fired.
    ///
    /// This is the access, not the watchpoint: a word write at `$400012` that
    /// fires a watchpoint on `$400013` reports `$400012`, with `value` and
    /// `width` describing the whole word. One access is one hit however many
    /// watched bytes it covers. [`covers`](Self::covers) says whether it
    /// covered a given address.
    pub addr: u32,
    /// Read or write.
    pub kind: WatchpointKind,
    /// Recorded before or after the access took effect.
    pub phase: WatchpointPhase,
    /// Value read or written (low `width * 8` bits significant).
    pub value: u32,
    /// Access width in bytes (1, 2, or 4).
    pub width: u8,
    /// Name of the mapped region containing `addr`, when known.
    pub region: Option<&'static str>,
    /// Name of the device that owns the address, when known.
    pub device: Option<&'static str>,
    /// How many hits were discarded immediately *after* this one because the
    /// queue was full when they fired. Zero on every hit but the last one in a
    /// queue that overflowed.
    ///
    /// This is how a caller tells a complete capture from a truncated one. It
    /// rides on the hit rather than living behind an accessor of its own because
    /// the hit is what already travels the whole way out, through `BusDebug`,
    /// `MachineDebug` and the script session, to `hits()`. A parallel counter
    /// would have to be threaded through every one of those and through the
    /// three hand-written `BusDebug` impls besides.
    pub dropped_after: u32,
}

impl WatchpointHit {
    /// True if the access covered `addr`: the bytes `[addr, addr + width)`
    /// of the hit, or its start alone for a width-0 access. This is the
    /// coverage test the watchpoints themselves fire on, for a caller matching
    /// hits back to the addresses it watched.
    pub fn covers(&self, addr: u32) -> bool {
        addr.wrapping_sub(self.addr) < u32::from(self.width.clamp(1, 4))
    }
}

/// Maximum queued hits before further hits are dropped.
///
/// Bounds memory if the debugger stops polling while a hot address is watched.
///
/// **Sized for a caller that drains once a frame**, which is what the script
/// session and `disasm trace`'s frame loop do. It was 64, which a dense watch
/// passes many times over in one frame: Q*Bert's Qubes reads its frame counter
/// about 935 times a frame in a spin loop and writes its tilemap about 2000
/// times, and at 64 a watch on either lost almost everything without a word
/// (phosphor-emulator-ghrs). 4096 covers those with room to spare and still
/// bounds a forgotten watch at a few hundred KB. The interactive debugger
/// drains after every tick, so the size never reaches it.
///
/// **The queue keeps the OLDEST and discards what does not fit**, recording the
/// loss in [`WatchpointHit::dropped_after`] on the hit it stopped at. It used to
/// do the opposite, on the reasoning that the newest hits win and that this
/// matched an older single-slot design. That was right for an interactive
/// debugger, which drains after every tick and never fills this queue, and wrong
/// for everything else: dropping the oldest leaves a caller holding a
/// full-looking list whose beginning is missing, so a question about *order* is
/// answered wrongly rather than incompletely. Keeping the oldest makes what
/// survives a correct prefix.
const MAX_PENDING_HITS: usize = 4096;

/// A set of byte-address watchpoints plus a FIFO queue of hits.
///
/// Hits are queued rather than overwritten, so multiple maps (or multiple
/// accesses between debugger polls) cannot lose each other's hits.
///
/// This struct does address-level matching only. Page-table address spaces
/// keep their own per-page fast filter and consult this set only on
/// flagged pages.
///
/// A watchpoint fires on any access that covers its byte. It used to fire
/// only on an access that started there, so on the 68000, whose bus is a word
/// wide, a watchpoint on an odd address never saw a word or long write to the
/// variable it was in, and said nothing (phosphor-emulator-tcia).
#[derive(Debug, Default)]
pub struct Watchpoints {
    watched: Vec<Watchpoint>,
    pending_hits: VecDeque<WatchpointHit>,
    /// Byte order of the space's multi-byte accesses; see [`ByteOrder`].
    order: ByteOrder,
}

impl Watchpoints {
    /// Create an empty watchpoint set for a space whose accesses are a byte
    /// wide or little-endian.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create an empty watchpoint set for a space whose multi-byte accesses
    /// are in `order`.
    pub fn with_byte_order(order: ByteOrder) -> Self {
        Self {
            order,
            ..Self::default()
        }
    }

    /// True if no watchpoints are set.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.watched.is_empty()
    }

    /// All currently set watchpoints.
    pub fn watched(&self) -> &[Watchpoint] {
        &self.watched
    }

    /// Set an unconditional watchpoint on the byte at `addr` in
    /// `cpu_index`'s address space. Duplicates are ignored.
    ///
    /// Shim for [`set_cond`](Self::set_cond) with
    /// [`WatchpointCondition::Always`], so unconditional callers are untouched.
    pub fn set(&mut self, cpu_index: usize, addr: u32, kind: WatchpointKind) {
        self.set_cond(cpu_index, addr, kind, WatchpointCondition::Always);
    }

    /// Set a watchpoint gated by `condition` on the byte at `addr` in
    /// `cpu_index`'s address space. Duplicates (same cpu/addr/kind/condition)
    /// are ignored.
    pub fn set_cond(
        &mut self,
        cpu_index: usize,
        addr: u32,
        kind: WatchpointKind,
        condition: WatchpointCondition,
    ) {
        let wp = Watchpoint {
            cpu_index,
            addr,
            kind,
            condition,
            last_value: None,
        };
        if !self.watched.contains(&wp) {
            self.watched.push(wp);
        }
    }

    /// Clear all watchpoints on the exact address `addr`/`kind` in
    /// `cpu_index`'s address space (regardless of condition).
    pub fn clear(&mut self, cpu_index: usize, addr: u32, kind: WatchpointKind) {
        self.watched
            .retain(|w| !(w.cpu_index == cpu_index && w.addr == addr && w.kind == kind));
    }

    /// Clear all watchpoints and drop any queued hits.
    pub fn clear_all(&mut self) {
        self.watched.clear();
        self.pending_hits.clear();
    }

    /// Check a read access against the set. Queues a hit and returns true
    /// if the access covers a read-watched byte in `cpu_index`'s address
    /// space.
    ///
    /// Call after the value is read; the hit records [`WatchpointPhase::After`].
    /// `cycle` is the machine clock at the access and `pc` the address of
    /// the instruction performing it, when known (pass 0 / `None` otherwise).
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn check_read(
        &mut self,
        cpu_index: usize,
        source: DebugAccessSource,
        cycle: u64,
        pc: Option<u32>,
        addr: u32,
        value: u32,
        width: u8,
    ) -> bool {
        self.check(
            cpu_index,
            source,
            cycle,
            pc,
            addr,
            WatchpointKind::Read,
            value,
            width,
        )
    }

    /// Check a write access against the set. Queues a hit and returns true
    /// if the access covers a write-watched byte in `cpu_index`'s address
    /// space.
    ///
    /// Call before applying the side effect; the hit records
    /// [`WatchpointPhase::Before`]. `cycle` is the machine clock at the
    /// access and `pc` the address of the instruction performing it, when
    /// known (pass 0 / `None` otherwise).
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn check_write(
        &mut self,
        cpu_index: usize,
        source: DebugAccessSource,
        cycle: u64,
        pc: Option<u32>,
        addr: u32,
        value: u32,
        width: u8,
    ) -> bool {
        self.check(
            cpu_index,
            source,
            cycle,
            pc,
            addr,
            WatchpointKind::Write,
            value,
            width,
        )
    }

    /// True if an access of `width` bytes at `addr` covers a byte watched for
    /// `kind` in `cpu_index`'s address space, ignoring any value condition. A
    /// pure existence predicate; use [`fires`](Self::fires) to also evaluate
    /// conditions.
    #[inline]
    pub fn matches(&self, cpu_index: usize, addr: u32, width: u8, kind: WatchpointKind) -> bool {
        self.watched.iter().any(|w| {
            w.cpu_index == cpu_index
                && w.kind == kind
                && seen_by(self.order, w.addr, addr, 0, width).is_some()
        })
    }

    /// True if any watchpoint for `(cpu_index, kind)` on a byte the access
    /// covers fires for it, evaluating each one's [`WatchpointCondition`]
    /// against the part of the access it sees (see [`seen_by`]). Does not
    /// queue a hit: callers that populate richer metadata (e.g. region names)
    /// call this, then build the hit and [`push_hit`] it.
    ///
    /// Takes `&mut self` because [`WatchpointCondition::Changed`] tracks the
    /// last observed value. Every matching watchpoint is evaluated (not
    /// short-circuited) so `Changed` history stays consistent.
    ///
    /// [`push_hit`]: Self::push_hit
    #[inline]
    pub fn fires(
        &mut self,
        cpu_index: usize,
        addr: u32,
        kind: WatchpointKind,
        value: u32,
        width: u8,
    ) -> bool {
        let order = self.order;
        let mut any = false;
        for w in self.watched.iter_mut() {
            if w.cpu_index != cpu_index || w.kind != kind {
                continue;
            }
            if let Some((value, width)) = seen_by(order, w.addr, addr, value, width)
                && w.evaluate(value, width)
            {
                any = true;
            }
        }
        any
    }

    #[allow(clippy::too_many_arguments)]
    fn check(
        &mut self,
        cpu_index: usize,
        source: DebugAccessSource,
        cycle: u64,
        pc: Option<u32>,
        addr: u32,
        kind: WatchpointKind,
        value: u32,
        width: u8,
    ) -> bool {
        if !self.fires(cpu_index, addr, kind, value, width) {
            return false;
        }
        self.push_hit(WatchpointHit {
            cpu_index,
            source,
            cycle,
            pc,
            addr,
            kind,
            phase: match kind {
                WatchpointKind::Read => WatchpointPhase::After,
                WatchpointKind::Write => WatchpointPhase::Before,
            },
            value,
            width,
            region: None,
            device: None,
            dropped_after: 0,
        });
        true
    }

    /// Queue an externally constructed hit (for boards that populate
    /// richer metadata than `check_read`/`check_write`).
    ///
    /// A hit that does not fit is discarded and counted on the last one that
    /// did, so the queue is always a correct prefix of what fired and always
    /// says how much it is missing. See [`MAX_PENDING_HITS`].
    pub fn push_hit(&mut self, hit: WatchpointHit) {
        if self.pending_hits.len() >= MAX_PENDING_HITS {
            if let Some(last) = self.pending_hits.back_mut() {
                last.dropped_after = last.dropped_after.saturating_add(1);
            }
            return;
        }
        self.pending_hits.push_back(hit);
    }

    /// Consume the oldest queued hit (polled by the debugger).
    #[inline]
    pub fn take_hit(&mut self) -> Option<WatchpointHit> {
        self.pending_hits.pop_front()
    }

    /// Number of hits waiting to be consumed.
    pub fn pending_hits(&self) -> usize {
        self.pending_hits.len()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_set_matches_nothing() {
        let mut wp = Watchpoints::new();
        assert!(wp.is_empty());
        assert!(!wp.check_read(0, DebugAccessSource::Unknown, 0, None, 0x1234, 0x42, 1));
        assert!(!wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x1234, 0x42, 1));
        assert!(wp.take_hit().is_none());
    }

    #[test]
    fn exact_address_matching() {
        let mut wp = Watchpoints::new();
        wp.set(0, 0x2042, WatchpointKind::Write);

        // Nearby addresses do not fire
        assert!(!wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x2041, 0x11, 1));
        assert!(!wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x2043, 0x22, 1));

        // Exact address fires
        assert!(wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x2042, 0x55, 1));
        let hit = wp.take_hit().unwrap();
        assert_eq!(hit.addr, 0x2042);
        assert_eq!(hit.value, 0x55);
        assert_eq!(hit.kind, WatchpointKind::Write);
        assert_eq!(hit.phase, WatchpointPhase::Before);
    }

    // ---- Accesses wider than a byte (phosphor-emulator-tcia) ---------------

    /// The repro from the issue: `MOVE.L D0,($400010).L` with D0 = 42 puts two
    /// word writes on the 68000's bus, and the 42 lands in the low byte of the
    /// second. A watchpoint on that byte must see it although no access starts
    /// there.
    #[test]
    fn a_word_write_fires_a_watchpoint_on_its_second_byte() {
        let mut wp = Watchpoints::with_byte_order(ByteOrder::Big);
        wp.set_cond(
            0,
            0x40_0013,
            WatchpointKind::Write,
            WatchpointCondition::Equals(42),
        );
        assert!(!wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x40_0010, 0, 2));
        assert!(wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x40_0012, 42, 2));

        // The hit describes the access, not the watchpoint.
        let hit = wp.take_hit().unwrap();
        assert_eq!((hit.addr, hit.value, hit.width), (0x40_0012, 42, 2));
        assert!(hit.covers(0x40_0013) && hit.covers(0x40_0012));
        assert!(!hit.covers(0x40_0011) && !hit.covers(0x40_0014));
    }

    /// An access covers `[addr, addr + width)` and nothing else.
    #[test]
    fn a_wide_access_covers_its_own_bytes_only() {
        let mut wp = Watchpoints::with_byte_order(ByteOrder::Big);
        wp.set(0, 0x1001, WatchpointKind::Write);
        wp.set(0, 0x1006, WatchpointKind::Write);

        for (addr, width, fires) in [
            (0x1000, 2, true),  // covers 1000-1001
            (0x1002, 2, false), // starts after 1001, ends before 1006
            (0x1002, 4, false), // 1002-1005 stops one short of 1006
            (0x1003, 4, true),  // 1003-1006
            (0x1001, 0, true),  // a width-0 access covers its start
            (0x1000, 0, false), // and nothing past it
        ] {
            assert_eq!(
                wp.check_write(0, DebugAccessSource::Unknown, 0, None, addr, 0, width),
                fires,
                "{width}-byte access at {addr:#X}"
            );
        }
        assert!(wp.matches(0, 0x1000, 2, WatchpointKind::Write));
        assert!(!wp.matches(0, 0x1002, 2, WatchpointKind::Write));
    }

    /// One access is one hit, however many watched bytes it covers.
    #[test]
    fn an_access_covering_two_watchpoints_is_one_hit() {
        let mut wp = Watchpoints::with_byte_order(ByteOrder::Big);
        wp.set(0, 0x2000, WatchpointKind::Write);
        wp.set(0, 0x2001, WatchpointKind::Write);
        assert!(wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x2000, 0xBEEF, 2));
        assert_eq!(wp.pending_hits(), 1);
    }

    /// A watchpoint at the start of an access still compares the whole
    /// access, as it always has; one above the start compares only the bytes
    /// from its own address on, which on a big-endian bus are the low ones.
    #[test]
    fn conditions_see_the_access_from_the_watched_byte_on_big_endian() {
        // One watchpoint per set, so each assertion is about one of them.
        let equals_at = |addr: u32, v: u32| {
            let mut wp = Watchpoints::with_byte_order(ByteOrder::Big);
            wp.set_cond(
                0,
                addr,
                WatchpointKind::Write,
                WatchpointCondition::Equals(v),
            );
            wp
        };

        // A word: the start compares the whole word, the byte above it the low byte.
        assert!(!equals_at(0x10, 0x2A).fires(0, 0x10, WatchpointKind::Write, 0x012A, 2));
        assert!(equals_at(0x10, 0x2A).fires(0, 0x10, WatchpointKind::Write, 0x002A, 2));
        assert!(equals_at(0x11, 0x2A).fires(0, 0x10, WatchpointKind::Write, 0x012A, 2));
        assert!(!equals_at(0x11, 0x01).fires(0, 0x10, WatchpointKind::Write, 0x012A, 2));

        // A long: +1 sees the low three bytes, +3 the low one.
        assert!(equals_at(0x21, 0x34_5678).fires(0, 0x20, WatchpointKind::Write, 0x1234_5678, 4));
        assert!(equals_at(0x23, 0x78).fires(0, 0x20, WatchpointKind::Write, 0x1234_5678, 4));
        assert!(!equals_at(0x23, 0x78).fires(0, 0x20, WatchpointKind::Write, 0x1234_5600, 4));
    }

    /// On a little-endian bus the byte above the start is the high one.
    #[test]
    fn conditions_see_the_access_from_the_watched_byte_on_little_endian() {
        let mut wp = Watchpoints::new();
        wp.set_cond(
            0,
            0x11,
            WatchpointKind::Write,
            WatchpointCondition::Equals(0x2A),
        );
        assert!(wp.fires(0, 0x10, WatchpointKind::Write, 0x2A01, 2));
        assert!(!wp.fires(0, 0x10, WatchpointKind::Write, 0x012A, 2));
    }

    /// `Changed` on a covered byte tracks that byte, so a write that changes
    /// only the other half of the word is not a change to it.
    #[test]
    fn changed_on_a_covered_byte_tracks_that_byte() {
        let mut wp = Watchpoints::with_byte_order(ByteOrder::Big);
        wp.set_cond(0, 0x11, WatchpointKind::Write, WatchpointCondition::Changed);
        assert!(
            wp.fires(0, 0x10, WatchpointKind::Write, 0x0105, 2),
            "first sight"
        );
        assert!(
            !wp.fires(0, 0x10, WatchpointKind::Write, 0x0205, 2),
            "high byte only"
        );
        assert!(
            !wp.fires(0, 0x11, WatchpointKind::Write, 0x05, 1),
            "same byte, byte write"
        );
        assert!(
            wp.fires(0, 0x10, WatchpointKind::Write, 0x0206, 2),
            "low byte moved"
        );
    }

    #[test]
    fn read_and_write_are_separate() {
        let mut wp = Watchpoints::new();
        wp.set(0, 0x4000, WatchpointKind::Read);

        assert!(!wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x4000, 0xCD, 1));
        assert!(wp.check_read(0, DebugAccessSource::Unknown, 0, None, 0x4000, 0xAB, 1));
        let hit = wp.take_hit().unwrap();
        assert_eq!(hit.kind, WatchpointKind::Read);
        assert!(wp.take_hit().is_none());
    }

    #[test]
    fn cpu_index_scopes_watchpoints() {
        let mut wp = Watchpoints::new();
        wp.set(1, 0x4000, WatchpointKind::Read);

        // Same address in CPU 0's space does not fire
        assert!(!wp.check_read(0, DebugAccessSource::Unknown, 0, None, 0x4000, 0x00, 1));
        // CPU 1's space fires
        assert!(wp.check_read(1, DebugAccessSource::Unknown, 0, None, 0x4000, 0x77, 1));
        let hit = wp.take_hit().unwrap();
        assert_eq!(hit.cpu_index, 1);
    }

    #[test]
    fn multiple_hits_are_queued_in_order() {
        let mut wp = Watchpoints::new();
        wp.set(0, 0x1000, WatchpointKind::Read);
        wp.set(0, 0x1001, WatchpointKind::Read);

        assert!(wp.check_read(0, DebugAccessSource::Unknown, 0, None, 0x1000, 0xAA, 1));
        assert!(wp.check_read(0, DebugAccessSource::Unknown, 0, None, 0x1001, 0xBB, 1));
        assert_eq!(wp.pending_hits(), 2);

        // FIFO: oldest first
        assert_eq!(wp.take_hit().unwrap().value, 0xAA);
        assert_eq!(wp.take_hit().unwrap().value, 0xBB);
        assert!(wp.take_hit().is_none());
    }

    /// A full queue keeps the oldest hits and says how many it lost.
    ///
    /// The point is the *order*. This used to drop the oldest, which left a
    /// caller with a full-looking list whose beginning was missing and nothing
    /// to say so, so a question about order got a wrong answer rather than an
    /// incomplete one. Now what survives is a correct prefix, and the hit it
    /// stopped at carries the count.
    #[test]
    fn a_full_queue_keeps_the_oldest_and_counts_what_it_dropped() {
        const OVERFLOW: u32 = 8;
        let mut wp = Watchpoints::new();
        wp.set(0, 0x1000, WatchpointKind::Write);

        for i in 0..(MAX_PENDING_HITS as u32 + OVERFLOW) {
            wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x1000, i, 1);
        }
        assert_eq!(wp.pending_hits(), MAX_PENDING_HITS);

        // The queue is the first MAX_PENDING_HITS hits, in the order they fired.
        for i in 0..MAX_PENDING_HITS as u32 {
            let hit = wp.take_hit().unwrap();
            assert_eq!(hit.value, i, "hit {i} is not where it fired");
            let expected = if i == MAX_PENDING_HITS as u32 - 1 {
                OVERFLOW
            } else {
                0
            };
            assert_eq!(
                hit.dropped_after, expected,
                "the loss is recorded on the hit it stopped at, and nowhere else"
            );
        }
        assert!(wp.take_hit().is_none());
    }

    /// A queue that never fills reports no loss, so a caller can read
    /// `dropped_after` as "this capture is complete" rather than having to
    /// measure the busiest frame by hand.
    #[test]
    fn a_queue_with_room_reports_no_loss() {
        let mut wp = Watchpoints::new();
        wp.set(0, 0x1000, WatchpointKind::Write);

        for i in 0..8u32 {
            wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x1000, i, 1);
        }
        assert_eq!(wp.pending_hits(), 8);
        while let Some(hit) = wp.take_hit() {
            assert_eq!(hit.dropped_after, 0);
        }
    }

    #[test]
    fn source_metadata_recorded() {
        let mut wp = Watchpoints::new();
        wp.set(0, 0x5000, WatchpointKind::Read);

        assert!(wp.check_read(0, DebugAccessSource::Cpu(0), 0, None, 0x5000, 0x01, 1));
        assert!(wp.check_read(0, DebugAccessSource::Dma, 0, None, 0x5000, 0x02, 1));

        assert_eq!(wp.take_hit().unwrap().source, DebugAccessSource::Cpu(0));
        assert_eq!(wp.take_hit().unwrap().source, DebugAccessSource::Dma);
    }

    #[test]
    fn cycle_and_pc_metadata_recorded() {
        let mut wp = Watchpoints::new();
        wp.set(0, 0x5000, WatchpointKind::Read);
        wp.set(0, 0x5001, WatchpointKind::Write);

        assert!(wp.check_read(
            0,
            DebugAccessSource::Cpu(0),
            12_345,
            Some(0x1BCC),
            0x5000,
            0x01,
            1
        ));
        assert!(wp.check_write(0, DebugAccessSource::Dma, 67_890, None, 0x5001, 0x02, 1));

        let hit = wp.take_hit().unwrap();
        assert_eq!(hit.cycle, 12_345);
        assert_eq!(hit.pc, Some(0x1BCC));
        let hit = wp.take_hit().unwrap();
        assert_eq!(hit.cycle, 67_890);
        assert_eq!(hit.pc, None);
    }

    #[test]
    fn phase_follows_access_kind() {
        let mut wp = Watchpoints::new();
        wp.set(0, 0x7000, WatchpointKind::Read);
        wp.set(0, 0x7000, WatchpointKind::Write);

        // Reads record after the value is known
        assert!(wp.check_read(0, DebugAccessSource::Unknown, 0, None, 0x7000, 0xAA, 1));
        assert_eq!(wp.take_hit().unwrap().phase, WatchpointPhase::After);

        // Writes record before the side effect
        assert!(wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x7000, 0xBB, 1));
        assert_eq!(wp.take_hit().unwrap().phase, WatchpointPhase::Before);
    }

    #[test]
    fn width_metadata_recorded() {
        let mut wp = Watchpoints::new();
        wp.set(0, 0x6000, WatchpointKind::Write);

        assert!(wp.check_write(
            0,
            DebugAccessSource::Unknown,
            0,
            None,
            0x6000,
            0x1234_5678,
            4
        ));
        let hit = wp.take_hit().unwrap();
        assert_eq!(hit.value, 0x1234_5678);
        assert_eq!(hit.width, 4);
    }

    #[test]
    fn clear_by_address_and_kind() {
        let mut wp = Watchpoints::new();
        wp.set(0, 0x3000, WatchpointKind::Read);
        wp.set(0, 0x3000, WatchpointKind::Write);

        wp.clear(0, 0x3000, WatchpointKind::Read);
        assert!(!wp.check_read(0, DebugAccessSource::Unknown, 0, None, 0x3000, 0x00, 1));
        assert!(wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x3000, 0x00, 1));

        wp.take_hit();
        wp.clear(0, 0x3000, WatchpointKind::Write);
        assert!(wp.is_empty());
    }

    #[test]
    fn clear_all_drops_watchpoints_and_hits() {
        let mut wp = Watchpoints::new();
        wp.set(0, 0x1000, WatchpointKind::Read);
        wp.set(0, 0x2000, WatchpointKind::Write);
        wp.check_read(0, DebugAccessSource::Unknown, 0, None, 0x1000, 0xAA, 1);

        wp.clear_all();
        assert!(wp.is_empty());
        assert!(wp.take_hit().is_none());
        assert!(!wp.check_read(0, DebugAccessSource::Unknown, 0, None, 0x1000, 0x00, 1));
    }

    #[test]
    fn duplicate_set_is_ignored() {
        let mut wp = Watchpoints::new();
        wp.set(0, 0x1000, WatchpointKind::Read);
        wp.set(0, 0x1000, WatchpointKind::Read);
        assert_eq!(wp.watched().len(), 1);
    }

    #[test]
    fn bus_master_converts_to_source() {
        assert_eq!(
            DebugAccessSource::from(BusMaster::Cpu(2)),
            DebugAccessSource::Cpu(2)
        );
        assert_eq!(
            DebugAccessSource::from(BusMaster::Dma),
            DebugAccessSource::Dma
        );
        assert_eq!(
            DebugAccessSource::from(BusMaster::DmaVram),
            DebugAccessSource::Dma
        );
    }

    // ---- Conditional watchpoints -------------------------------------------

    /// A bare `set` remains unconditional (`Always`): every access fires.
    #[test]
    fn always_condition_is_the_plain_default() {
        let mut wp = Watchpoints::new();
        wp.set(0, 0x1000, WatchpointKind::Write);
        assert_eq!(wp.watched()[0].condition, WatchpointCondition::Always);
        assert!(wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x1000, 0x11, 1));
        assert!(wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x1000, 0x22, 1));
    }

    #[test]
    fn equals_fires_only_on_matching_value() {
        let mut wp = Watchpoints::new();
        wp.set_cond(
            0,
            0x1000,
            WatchpointKind::Write,
            WatchpointCondition::Equals(0x4E5F),
        );
        // Word write of the target value fires.
        assert!(wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x1000, 0x4E5F, 2));
        // Any other value does not.
        assert!(!wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x1000, 0x4E60, 2));
        // Width-masking: a byte access can never equal a 16-bit target.
        assert!(!wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x1000, 0x5F, 1));
    }

    #[test]
    fn bits_fires_on_masked_pattern() {
        let mut wp = Watchpoints::new();
        wp.set_cond(
            0,
            0x2000,
            WatchpointKind::Write,
            WatchpointCondition::Bits {
                mask: 0xF0,
                expected: 0x50,
            },
        );
        assert!(wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x2000, 0x5A, 1)); // 0x5A & F0 = 50
        assert!(wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x2000, 0x51, 1)); // 0x51 & F0 = 50
        assert!(!wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x2000, 0x60, 1)); // 60 & F0 = 60
    }

    #[test]
    fn changed_fires_on_first_and_on_change_only() {
        let mut wp = Watchpoints::new();
        wp.set_cond(
            0,
            0x3000,
            WatchpointKind::Write,
            WatchpointCondition::Changed,
        );
        // First observation counts as a change.
        assert!(wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x3000, 0x10, 1));
        // Same value again: no change.
        assert!(!wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x3000, 0x10, 1));
        // Different value: fires, and updates the baseline.
        assert!(wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x3000, 0x20, 1));
        assert!(!wp.check_write(0, DebugAccessSource::Unknown, 0, None, 0x3000, 0x20, 1));
    }

    #[test]
    fn condition_is_part_of_identity_for_dedup() {
        let mut wp = Watchpoints::new();
        wp.set_cond(
            0,
            0x1000,
            WatchpointKind::Write,
            WatchpointCondition::Equals(1),
        );
        wp.set_cond(
            0,
            0x1000,
            WatchpointKind::Write,
            WatchpointCondition::Equals(1),
        ); // dup
        wp.set_cond(
            0,
            0x1000,
            WatchpointKind::Write,
            WatchpointCondition::Equals(2),
        ); // distinct
        assert_eq!(wp.watched().len(), 2);
        // clear() removes every condition at that addr/kind.
        wp.clear(0, 0x1000, WatchpointKind::Write);
        assert!(wp.is_empty());
    }

    #[test]
    fn fires_evaluates_every_matching_changed_watchpoint() {
        // Two Changed watchpoints on the same addr/kind: both must have their
        // baseline updated on every access, or one would fire spuriously.
        let mut wp = Watchpoints::new();
        wp.set_cond(
            0,
            0x1000,
            WatchpointKind::Write,
            WatchpointCondition::Changed,
        );
        // A second, distinct condition on the same address keeps its own state.
        wp.set_cond(
            0,
            0x1000,
            WatchpointKind::Write,
            WatchpointCondition::Equals(0x99),
        );
        assert!(wp.fires(0, 0x1000, WatchpointKind::Write, 0x10, 1)); // Changed: first-touch
        assert!(!wp.fires(0, 0x1000, WatchpointKind::Write, 0x10, 1)); // Changed baseline held
        assert!(wp.fires(0, 0x1000, WatchpointKind::Write, 0x99, 1)); // Equals(0x99) fires
    }
}
