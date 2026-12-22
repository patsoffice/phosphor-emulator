# Design: Snapshot Call Oracle

> **Status: proposed.** Snapshot, restore and planted-call support in
> `phosphor-script`, with a region-level effect diff, so an external project can
> validate a reimplemented ROM routine against the ROM's own routine on
> byte-identical entry state. Plus the matching tools in `phosphor-debugger`
> and their declarations in `phosphor-mcp`.
>
> Written for a consumer outside this repo (an Atari System 1 cartridge port
> that reimplements routines of a compiled-C ROM one at a time and needs to
> know its versions behave like the originals). Nothing here is specific to
> that project, but its constraints are what shaped the scope: a 68010 target,
> a known C calling convention, rhai rather than MCP as the driver, and a
> routine family whose main effect never lands in RAM at all.
>
> Not to be confused with [`rewind.md`](rewind.md), which is a player affordance
> in `phosphor-frontend`: a bounded ring of checkpoints so a player can undo a
> mistake. The two share the `save_state()` primitive and nothing else. The
> determinism property this design rests on is the one `rewind.md` already
> cites: `machines/tests/save_state_tests.rs` and
> `harness/tests/save_state_rom_test.rs` prove that a load followed by N frames
> reproduces the state of a machine that reached the same point by running.

## Context

The consumer's current oracle runs **two machines** from the same reset, one on
the stock cartridge and one on a patched cartridge whose call sites vector into
the reimplemented code, and compares the nth call on one against the nth call on
the other.

That is structurally broken. Reimplemented code never costs exactly what the
ROM's did, so the two timelines separate. For a routine whose entry state is a
moving quantity there is no nth call that corresponds: the comparison is between
two different moments. No pairing rule recovers it, because the information
needed to align the two runs has already been destroyed. The consumer has had to
retire five routines from the suite for exactly this reason, and the retired list
grows with every routine ported.

The fix is to stop having two timelines. One machine, stock cartridge, the
reimplemented code present in the address space but never reached, and at each
call site:

1. snapshot,
2. let the ROM's routine run to its `rts` and record the effects,
3. restore,
4. plant a call into the reimplementation with the same registers and stack,
   run to return, record,
5. restore,
6. let the ROM's routine run again, so the machine carries on the genuine
   timeline.

Three restores per call, not one. Step 6 is the one that is easy to omit and
the one that makes the timeline claim true.

The machine's timeline is always the genuine one, so drift cannot exist, and
every pair is compared on byte-identical entry state by construction.

## Goals

1. Entry-state identity guaranteed by construction rather than asserted.
2. An effect set derived by comparison, not hand-written per routine. The
   consumer's worst session to date was spent explaining a difference it had
   manufactured by aiming a test row at a cell the genuine ROM never writes; a
   derived write set would have shown that as one extra write and nothing else.
3. Cost linear in the number of call sites. Replay-based time travel makes a
   rewind cost a replay from boot, which is quadratic over a run and hopeless.
4. No change to any machine or board.

## Non-goals

* **Testing the reimplementation in the real timeline.** That is what the
  two-machine A/B was for, and it remains worth keeping for the routines where
  it still works. This design cannot replace it; it covers the routines A/B has
  had to retire.
* Comparing anything derived from cycle cost. See
  [The guarantee, stated honestly](#the-guarantee-stated-honestly).
* A `call` tool on the MCP surface, at least initially. See
  [Layer 2](#layer-2-phosphor-debugger).

## What already exists

The consumer's own write-up listed "a real save state" and "register writes,
including PC and A7" as emulator features Phosphor does not expose. For
`phosphor-script` that is wrong, and the scope is much smaller than it suggests.

| Mechanism | Status |
|---|---|
| Real snapshot and restore (not replay) | **Exists.** `DebugSession::save_state` / `load_state` (`tools/script/src/session.rs:682`, `:1291`) over `core::save_state`: CPU registers, CPU-writable RAM regions, device state, CRC trailer. |
| Register writes including `pc`, `a7`, `sr` | **Exists** in script (`session.rs:1003`), waiting for an instruction boundary first. Implemented in core by the M68000 only (`core/src/cpu/m68000/mod.rs:1814`); the default errors (`core/src/core/debug.rs:204`). The 68010 is a variant of that same type (`M68kVariant::M68010`, `mod.rs:55`), so it is covered. |
| I/O write observation with device attribution | **Exists.** `bus_write` calls `watch_write` before the address decode (`machines/src/atari/system1/board.rs:1779`), so every write the 68010 makes is watchable and trace-recordable, I/O included. This matters more than it first appears: see [Asymmetric effects](#asymmetric-effects). |
| Stopping a planted call | **Exists.** `run_until` (`session.rs:1074`), whose doc comment already describes a planted call and names `set_reg` as the setup half. |
| Proof it works on real hardware | **Exists.** `tools/script/tests/set_reg.rs:58` plants a PC and runs a routine on a real System 1 board, with no ROMs, in CI, including the ordering detail that matters: `sr` masked before the PC moves. |
| Effect set by comparison | **Absent everywhere.** This is the real work. |
| Timeline rewind | **Absent.** See below; this is the gap the consumer's list did not name. |

Two further corrections to the framing:

* **`save_state` in rhai does not touch a file.** It returns an in-memory `Blob`
  (`tools/script/src/rhai_api.rs:662`), and the existing test is already the
  rewind pattern. File persistence is the frontend's menu
  (`frontend/src/session.rs:561`) and `disasm dump-save`.
* **`phosphor-mcp` is the wrong crate to design against.** `tools/mcp/src/server.rs`
  is a thin `#[tool]` facade; every arm of `tools.rs::dispatch`
  (`tools/debugger/src/tools.rs:358`) forwards to a synchronous method on
  `phosphor_debugger::Engine`. Behavior lands in `phosphor-debugger`;
  `phosphor-mcp` gets roughly ten lines of declaration per tool. This matters
  mostly because it decides where the tests go.

## The guarantee, stated honestly

Input identity is guaranteed by construction: the restore puts the machine back
byte for byte, so the reimplementation sees exactly what the ROM's routine saw.
Effect identity is the thing asserted.

But "the two runs leave the machine in identical state" is **not** assertable,
and an early draft of this design proposed exactly that as a one-`memcmp` pass
criterion. It does not work. On System 1 the board saves four things that
advance with cycles (`machines/src/atari/system1/board.rs:685-699`):

```rust
#[save(id = 13)] pub(crate) sound: AtariSystem1Sound,   // 6502 + POKEY + YM2151
#[save(id = 14)] clocks: ClockTree,
#[save(id = 15)] pub(crate) clock: u64,
#[save(id = 16)] pub(crate) watchdog: Watchdog,
```

and the 68000's own chunk saves `pc` alongside `d`, `a` and `sr`
(`core/src/cpu/m68000/mod.rs:252`). After the ROM's routine (say 1,200 cycles)
and after the reimplementation (say 1,450), the two snapshots differ in the
board clock, the clock tree, the watchdog, the entire sound subtree and the PC,
before reaching a single mutation. A whole-snapshot comparison fails on every
call, always.

That is the original defect wearing a different hat: the reimplementation never
costs what the ROM's code did, so the drift banished from the *timeline*
reappears inside the *state*. This design does not eliminate it. It **confines**
it: the divergence is restricted to cycle-derived state, which is enumerable
and declarable, instead of corrupting the entry state, which is not. That
confinement is the actual guarantee, and it should be stated that way rather
than overclaimed.

A consolation falls out of it. Both runs' `clock` deltas across the same input
are now measurable, so cycle cost becomes a second signal rather than a source
of error. "Same mutations, 20% more cycles" is a useful finding the two-machine
A/B could never produce, because there the cost difference was the thing
destroying the comparison.

## The comparison boundary

"Byte-identical mutations" needs four declared categories, not one comparison.
The fourth was missing from an earlier draft, and its absence is what would have
forced the consumer to choose between a lying suite and a crying-wolf one.

**Must match.**

* The writable RAM regions. `#[save(id = 1)] map: AddressSpace32`
  (`machines/src/atari/system1/board.rs:580`) is the only cycle-independent chunk on
  that board.
* The contractual registers, read by name from `regs()`. Deliberately not from
  the snapshot: the CPU chunk is flat bytes, so it cannot be asked for "D2
  through D7 but not PC".

**Carved out of the RAM comparison.**

* **Dead stack below the return A7.** Both routines leave scratch there, the
  bytes differ, and both are correct. This is a global mask keyed on the final
  stack pointer, not a per-routine ignore entry. Omitting it gives a false
  positive on every non-leaf routine. The consumer's ROM is compiled C with
  `link.w A6,-N` at entry, which makes the boundary exact rather than
  approximate: after the matching `unlk` the stack pointer is back above the
  frame, so everything below the returned A7 is the dead local frame by
  construction.
* The consumer's declared ignore list: anything its shim touches. Narrower than
  it sounds, and deliberately: see the warning below.

**Never compared, differs by construction.** `clock`, `ClockTree`, `Watchdog`,
the cycle-derived parts of the sound subtree, and the PC.

**Declared correspondence.** A pair of locations that are expected to differ in
*where* but must agree in *what*: the port writes a value somewhere the ROM
never wrote, because the ROM put the same value somewhere else. Asserted across
the pair, never masked.

This fourth category is load-bearing rather than tidy. Without it, and with an
ignore list that is otherwise empty (the consumer's shims write nothing of their
own), every sound-requesting call fails the diff by construction. That failure
is visible, which was the point of keeping the mailbox off the ignore list, but
a failure that is *expected and attributable* is a different thing from both an
ignore (silent) and a bug (actionable). Collapsing the three into one guarantees
that the pressure to move `$401C48` onto the ignore list returns the first time
somebody wants a green suite, and that pressure wins eventually.

The original framing of this category was weaker: an expected failure, reported
loudly, never masked. It can be stronger, because the ROM-side value is
recoverable from the snapshot (see
[Asymmetric effects](#asymmetric-effects)). A correspondence is therefore
*verifiable*, not merely declarable.

**Assert the change, not the value.** The obvious spelling is wrong:

```text
port.$401C48  ==  rom.soundlatch          # WRONG
```

Those two fields have unrelated histories. In the single-machine oracle the
genuine timeline never writes `$401C48`, and every restore puts it back, so the
port side reads cleanly as "the id this call requested". But `soundlatch`
carries the genuine run's history, so on a call where neither side requests
anything the port's mailbox holds nothing while the ROM's latch holds whatever
the last real sound was. They differ spuriously, on most calls, which is worse
than the failure mode the category was introduced to fix.

```text
Δport.$401C48  ==  Δrom.soundlatch        # both changed to the same id,
                                          # or neither changed
```

`soundlatch` before versus after gives the id the ROM delivered *in this
window*; the RAM diff already gives whether `$401C48` moved and to what. Both
halves are in the snapshot pair the oracle already takes, so this costs nothing:
it is a statement about how the pair is compared, not new machinery.

Two things to record about the delta form rather than discover:

* **It rests on the mailbox being dead in the genuine timeline.** If the game
  uses `$401C48` for anything of its own, the port side stops reading as "what
  this call requested" and the correspondence silently inverts. That premise is
  checkable once, cheaply, with a write watch on `$401C48` across an attract run
  with no substitutions in place: it should never fire. Worth doing before the
  first correspondence row is written, and not worth repeating after.
* **A zero delta does not prove nothing happened.** See
  [What a watch would still buy](#what-a-watch-would-still-buy).

Where no counterpart value exists, a correspondence degrades to the weaker form
(declared, reported, unverified). That is the honest fallback and it should look
different in the report from a verified one, so nobody reads an unverified
declaration as a check that passed.

That third list is the dangerous one, for two reasons.

First, **it is per field, not per chunk.** An earlier draft proposed deriving it
by enumerating the board's save chunks and subtracting the RAM chunk. That is
too coarse, and the sound board is the counterexample: `soundlatch` and
`command_pending` (`machines/src/atari/system1/sound.rs:289`, `:291`) are the
contractual inter-CPU interface, while the 6502, POKEY, YM2151 and `clock` in
the same chunk all advance with cycles. One chunk, both classifications.

Second, **the obvious way to maintain it is to widen it until the suite
passes**, which converts a visible failure into an invisible gap. It should
instead be derived and asserted, so that a `#[save(id = N)]` nobody has
classified fails loudly rather than defaulting into silence. Otherwise a board
that gains a counter starts failing every call and the first instinct will be
to add it to the list rather than to ask why.

## The ROM's ABI

The consumer's ROM is compiled C, which gives the register half of the
comparison a real contract rather than a convention question:

```text
link.w  A6,-N              ; frame pointer in A6
movem.l D2-D7/A2-A6,-(A7)  ; callee-saved set preserved at entry
                           ; arguments on the stack: 8(A6), C(A6), ...
                           ; return value in D0
```

So there are three tiers, not two:

| Tier | Registers | Treatment |
|---|---|---|
| Must match by construction | D2-D7, A2-A6, plus A6 and A7 restored by `link`/`unlk` | A difference is a real bug, not a convention question. Compare strictly. |
| Contractual, declared per routine | D0 | The consumer's rows already spell this as `answer: false` for void routines. Keep that spelling: it is the conservative default narrowed by hand, which is the right direction of travel. |
| Unconstrained by the ABI | D1, A0, A1 | Caller-saved scratch. Both the ROM's routine and a reimplementation may leave anything here. |

The conservative default (compare everything but the PC) is right, and it is
what the consumer wants. One caveat worth recording rather than acting on now:
that default also compares D1, A0 and A1, which the same convention that makes
D2-D7 comparable explicitly permits to differ. A suite that currently passes
with them compared is evidence that the port is a close transliteration, which
is fine but will not hold: the first routine written idiomatically rather than
transliterated produces a difference there, and the natural response will be to
widen the mask.

The cheap guard is to keep comparing them but **classify** the report rather
than the pass: a difference in D1, A0 or A1 is reported as permitted by the ABI,
a difference in D2-D7 or A2-A6 is a failure. That preserves the transliteration
signal without it ever becoming a reason to widen a mask.

**Shipped in stage 5, deliberately before it is needed.** Of the consumer's
shims that take a slot, 1 of 22 passes a typed record pointer (`sis_support`);
the other 21 still pass a raw address and reach fields the way the ROM addresses
them. So the ports are overwhelmingly transliterations today and a suite
comparing D1, A0 and A1 will almost certainly pass.

That is the argument for shipping it now rather than against. If the
classification arrives later, the first genuine difference lands in a suite that
has been green on those three registers for its whole life, and the only
available reading is "the mask needs widening": the exact failure this document
warns about, arriving at the moment it is hardest to resist. Shipping it with
stage 5 means the first difference arrives already labeled as permitted and
nobody has to make that judgment under pressure. The struct conversion pass is
live rather than hypothetical, so the moment is weeks away rather than someday.

## Asymmetric effects

**Scope note up front: this is not on the critical path.** The consumer's
judgment is that a blind spot here is acceptable if everything else is covered
well, and that is the right call. This section exists because the coverage turns
out to be nearly free, not because the design should be reshaped around it.

One routine family compares badly under a RAM diff, and the reason is worth
understanding because it generalizes. The consumer's `$160F6` requests a sound,
and the two sides deliver that request by different routes:

* **ROM side.** `$160F6` calls `$158AC`, which hands the id to BIOS `$23C`,
  which writes it to the sound command latch and on to the 6502. The request
  never lands in RAM at all.
* **Port side.** The reimplementation writes a RAM mailbox at `$401C48`, and the
  shim performs delivery later.

So a RAM diff sees the port's write with nothing on the ROM side to compare it
against. The family is large: anything reaching `$158AC`.

### The ROM side is free

It does not need a watch. `write_command` sets `soundlatch = data` and
`command_pending = true` (`machines/src/atari/system1/sound.rs:366`), and both
are saved fields, so after the ROM's run the delivered id is already in the
snapshot. Its coverage falls out of stage 2's field classification rather than
stage 7.

The two fields split across categories, which is further proof that the unit is
a field rather than a chunk:

* **`soundlatch` is value-stable.** The 6502 reading the latch clears the
  pending flag and leaves the value alone (`:572`, `self.command_pending =
  false; // reading the latch acknowledges it`). So the id survives whatever the
  6502 does inside the window. **Must-match category.**
* **`command_pending` is cycle-derived.** The sound board is ticked from the
  main board's per-cycle `end_cycle` at a quarter rate
  (`machines/src/atari/system1/board.rs:1552`), so whether the 6502 reached its NMI
  service and acknowledged the command inside the window depends on how long the
  window was. **Third category.**

That is the resolution of the counter-argument: it holds for
`command_pending` and not for `soundlatch`, and classifying them separately
keeps the id comparable without pretending the flag is.

### What a watch would still buy

Not ROM-side coverage, which is free. Two narrower things, and the second is the
real justification.

**Multiplicity, at a nameable future moment.** A snapshot shows only the latch's
final value, so a routine issuing two requests loses the first. `$160F6` does
not: its two `sis_sound` sites are mutually exclusive by state (the first, at
`slots.c:2035`, sits in the `u5 == 0 || !class` branch, which leaves
`support_state` at 0 or 2; the second, at `:2126`, sits inside a later
`support_state == 1` block, which only the other branch sets). So the final
latch value is lossless for this routine.

The family does contain multiplicity: `sis_diesound` (`$15884`) issues `$3A`
then `$3B` unless the level word is 2, two deliveries in one call. It is not
substituted today, nor is `$158CC`, which encloses one of its call sites.
`$158AC` is substituted and delivers once by construction. So **no substituted
window currently contains two deliveries**, and the event that changes that is
specific: the first substitution of `$15884`, or of `$158CC`, `sis_foestep`, or
the respawn path that calls it. Stage 7 is unnecessary now and becomes necessary
at that named moment, which is a better trigger than a standing uncertainty.

**Idempotent writes, which survive even the delta form, and which are not
confined to the latch at all.** If the ROM delivers the same id the latch
already holds, the delta is zero although a request happened, and the
correspondence reads "neither changed" against a port side that did change.

That was first written as a narrow point about consecutive identical sound ids.
It is not narrow. Project Sisyphus's null test found the general case
immediately: comparing `$160F6`'s effect region before against after reported
**24 consecutive calls changing nothing**, while a write watch showed `$163E8`
(`clr.b $36(A2)`) and `$163EC` (`clr.l $8(A2)`) firing on most of them. They are
idempotent clears, storing zero into cells that already held zero. The
routine's dominant behavior is exactly that shape.

So the rule is general: **a before-and-after comparison is blind to any write
that stores the value already present**, and such writes are common rather than
exotic. See [What agreement does and does not mean](#what-agreement-does-and-does-not-mean)
for what that costs the report, and treat it as the durable justification for
the watch: unlike multiplicity it is not fixed by substituting a different set
of routines, and unlike consecutive identical ids it is not confined to one
device register.

The flags do not rescue it. `write_command` sets both `command_pending` and
`sound_nmi` on every delivery including a repeat
(`machines/src/atari/system1/sound.rs:368`, `:375`), but the 6502 clears the
first when it reads the latch (`:572`) and the second when it takes the NMI
(`:659`), both inside the window and both at a cycle-dependent moment. So a
`false` to `true` delta on either flag *confirms* a delivery, while `false` at
the end of the window proves nothing: no delivery and delivery-already-consumed
are indistinguishable. A one-sided signal, worth having in the report as a hint
and not worth mistaking for the check.

The mechanism, when it is wanted, is already there: `bus_write` calls
`watch_write` before its address decode (`machines/src/atari/system1/board.rs:1779`),
and the sound command latch is `$FE0000` (`:1802`).

### What stays asymmetric

Only the port side. The ROM delivers within the call; the port writes the
mailbox and the shim delivers later, so the two **observation windows differ**:
entry to `rts` on one side, entry to `rts` plus a shim drain on the other.
Making them semantically rather than temporally equal is a `CallSpec` question,
and it is the genuinely new work here.

But it is no longer the only option, because the ROM side's id is readable from
the snapshot. That makes the asymmetry **checkable rather than merely
declarable**, which is what the fourth category below is for: the port's
`$401C48` must hold the id the ROM's `soundlatch` holds. Same id is a pass,
different id is a real bug, and no window alignment is needed to assert it.

## What agreement does and does not mean

A chunk diff answers one question: do these two snapshots hold the same bytes.
Two measurements from Project Sisyphus show how far that is from the question
the oracle is asked, and both need to reach the report rather than the design
only.

**"Nothing changed" and "nothing happened" are different claims.** A region
reporting agreement with zero changed bytes is three situations at once:

1. neither side wrote to it,
2. both sides wrote, and wrote the same values,
3. both sides wrote values that were already there.

The chunk diff cannot tell them apart, and the third is not a corner case: see
[Asymmetric effects](#asymmetric-effects) for `$160F6`'s idempotent clears
firing on most calls while the comparison reported nothing. **So the vacuity
reporting under stage 4 cannot be "bytes changed".** A row whose report reads
"agreed, 0 bytes differ" has established that the two runs are consistent, not
that either did the work. Only a write watch separates the three, which is what
promotes stage 7 from optional to the thing that turns consistency into
evidence.

**A quiet machine makes a weak witness.** Over 300 attract frames on Marble
Madness only 17 of 496 sampled work-RAM bytes move at all. A null test that
passes on that is passing largely because little happened, so "the RAM chunk
agrees" is a much weaker claim during attract than its wording suggests. Two
things follow: a row should say how much state was in motion during its window,
and a suite wants call sites in play rather than only in attract.

Neither of these is an argument against the comparison. They are an argument
against reading its silence as proof, and the fix is wording plus a watch rather
than a different mechanism.

### A row needs a budget and a quota, not a call count

The practical consequence, and the one that decides how a row is written.
Project Sisyphus's null test could not trust a warmup and then take the next N
calls: at frame 555 `$160F6` fires every frame and writes nothing, so a row
specified as "skip 60 calls, then compare 24" is green against a window in which
neither side did anything.

So a row says **how long it may look and how many witnessing calls it needs**,
not which calls to take:

```text
budget: 4000 frames          # how long the search may run
quota:  12 witnessing calls  # how many calls must actually have written
```

[`CallOutcome::witnessed`](../../tools/script/src/session.rs) is what makes that
loop possible: the call reports the writes it made, so a row can skip a call
that did nothing and keep looking. A row that exhausts its budget without
filling its quota has failed to find evidence, which is a different and more
useful result than passing on 24 empty calls.

## Design

### Layer 0: phosphor-core

Region enumeration, so a diff can report an address. Today
`BusDebug::memory_map` returns `Option<&AddressSpace16>`
(`core/src/core/debug.rs:332`), so a 68000 board cannot report its map through
the debug surface at all. Do not widen that signature: it leaks the 16-bit type
into a surface that is otherwise `u32`. Add a format-neutral accessor beside
`region_access` (`core/src/core/debug.rs:290`):

```rust
/// Contiguous spans of `cpu_index`'s address space whose bytes a program can
/// change: exactly what a save state stores, and what a debugger diffs to get
/// the write set of a routine.
fn writable_regions(&self, _cpu_index: usize) -> Vec<DebugRegion> {
    Vec::new()
}
```

```rust
pub struct DebugRegion {
    pub id: RegionId,
    pub name: &'static str,
    pub base: u32,
    pub len: u32,
}
```

`#[derive(BusDebug)]` already walks `#[debug_map]` fields of either address
width (`macros/src/lib.rs:133`), so it can answer this by filtering on
`AccessKind::is_cpu_writable` (`core/src/core/address_space.rs:39`). That is the
same predicate `saved_region_ids` uses (`core/src/core/address_space32.rs:964`),
which is what keeps the reported list and the saved bytes from disagreeing. The
predicate's own comment already states the principle: state is what the program
can alter, so ROM is excluded by construction rather than by each board
remembering to leave it out.

The one thing this cannot see is a write that only reached a device **latch**:
`is_cpu_writable` excludes `Io`, which has no bytes. That gap is covered by an
existing mechanism rather than by anything added here, and
[Asymmetric effects](#asymmetric-effects) says when it is worth reaching for.

### Layer 1: phosphor-script

**(a) A `Snapshot` type, registered as a custom type the way `Machine` is.**

```rust
pub struct Snapshot {
    machine: Vec<u8>,
    machine_id: String,
    frame: usize,
    frame_tick: u64,
    // scheduled input table and movie cursor
}

pub fn snapshot(&self) -> Result<Snapshot, String>;
pub fn restore(&mut self, s: &Snapshot) -> Result<(), String>;
```

Leave `save_state` and `load_state` alone: a save file is a different product
from a rewind point. Build `snapshot` over them.

Two reasons this is a type rather than the existing `Blob`:

* **The clock.** `load_state` zeroes `frame_tick` (`session.rs:1297`) and leaves
  the harness frame counter wherever it got to (`harness/src/harness.rs:486`
  exposes it read-only). So a restore today puts the machine back but not the
  session's position on the timeline, which silently desynchronizes the two.
  That breaks the one property this design exists to guarantee, so it is a
  correctness fix and not a convenience. It needs either a harness frame-count
  setter or a harness-level snapshot.
* **Mismatch refusal.** A `Blob` is indistinguishable from any other byte array,
  so nothing stops a script handing `load_state` bytes from another machine or
  another build. A typed snapshot carries the machine id and can refuse.

A snapshot must also capture the scheduled-input table and the movie cursor, or
a restore across a coin pulse re-applies or skips it.

**(b) Bulk region reads.** *Not built, and not needed.* The plan was
`read_regions() -> Vec<(DebugRegion, Vec<u8>)>`, one `region_data` copy per
region, on the reasoning that reading them per byte through the debug bus would
cost 8,192 virtual calls per side per call site. Stage 2 took a better route:
the comparison runs over the two **snapshots**, whose bytes are already the
regions' backing stores, so the read is free and there is nothing to copy. The
snapshot is the region read. Recorded so nobody adds the method later looking
for a hole that was filled from the other side.

**(c) The diff.**

```rust
pub struct WriteRun {
    pub cpu: usize,
    pub region: &'static str,
    pub addr: u32,
    pub before: Vec<u8>,
    pub after: Vec<u8>,
}

pub fn diff_regions(
    before: &[(DebugRegion, Vec<u8>)],
    after: &[(DebugRegion, Vec<u8>)],
) -> Vec<WriteRun>;
```

Coalescing adjacent changed bytes into runs is the whole readability difference
between "one extra write from the sound shim, nothing else" and four hundred
single-byte lines. Registers are diffed separately, from `regs()`, against a
declared contract mask: a routine's contract includes its return registers.

**(d) The planted call, as one method.**

```rust
pub struct CallSpec {
    pub cpu: usize,
    pub entry: u32,
    pub regs: Vec<(String, u64)>,
    pub stack: u32,
    pub sentinel: u32,
    pub mask_interrupts: bool,
    pub max_frames: u64,
}

pub fn call(&mut self, spec: &CallSpec) -> Result<CallOutcome, String>;
```

Push `sentinel` as the return address at `stack`, `set_reg` in the order `sr`,
then `a7`, then `pc`, then `run_until(cpu, &[sentinel], max_frames)`.
`run_until`'s documented stop leaves the PC *at* the sentinel having executed
nothing there, which is exactly the wanted boundary.

One method rather than a documented recipe, because two things here are easy to
get wrong in ways that look like a bug in the reimplementation:

* **Interrupts.** Masking them makes the call deterministic, and also makes it
  not the call the game made: the ROM's run took interrupts. Hence
  `mask_interrupts` as an option, with the outcome reporting which was used. A
  difference that appears only with interrupts live is a real finding; one that
  appears only with them masked is an artifact.
* **The watchdog.** `RunUntilOptions::feed_watchdog` already exists for a long
  System 1 call. A harness that rewinds at every call site will meet it.

**(e) The oracle loop is composition, not a method.** It belongs in the
consumer's `.rhai`, where it is a committed file under review:

```text
snap = snapshot()
base = (regs(), read_regions())
run_until(cpu, [rts])                  // the ROM's routine
rom  = (regs(), read_regions())
restore(snap)
call(spec)                             // the reimplementation, same input by construction
ours = (regs(), read_regions())
restore(snap)
run_until(cpu, [rts])                  // let the ROM's result stand; timeline stays genuine
compare(rom, ours, ignore)
```

### Layer 2: phosphor-debugger

> **Deferred.** The consumer drives Phosphor from rhai, so none of this is
> needed for the oracle. It is specified because it was asked for and because
> the same mechanisms are worth having on the agent-facing surface eventually,
> but nothing in Layer 1 waits on it and it should not be built speculatively.
> Note in particular that `Logged::SetReg` below has no independent value for a
> rhai consumer: the replay log is the engine's, not the session's.

Four engine methods, in the existing `ToolResult` text-report style.

* **`snapshot {label}`.** Store in a bounded map on the engine (eight, say) with
  a clear error when full. These are tens of kilobytes each and an agent will
  leak them.
* **`restore {label}`.** Restores, then calls
  `host_unreplayable("a snapshot was restored")`. That is the honest answer to
  the replay-log question below: the mechanism already exists
  (`tools/debugger/src/engine.rs:1806`) and its own doc comment names "a save
  state was loaded" as the case it was built for. `run_to_frame` and
  `reload {replay}` are then refused until a rebuild starts a new timeline.
* **`set_register {cpu, name, value}`.** And here, unlike `restore`, extend the
  replay log with `Logged::SetReg` (`engine.rs:536`). It is a small
  deterministic event exactly like `Logged::Poke`, costs about sixteen bytes in
  a history, and keeps `write_memory`'s "logged for replay" promise
  (`engine.rs:2985`) true for the register half of a planted call. `HISTORY_VERSION`
  moves; `replay` already refuses a format it does not read.
* **`diff {label}`.** Live machine against a stored snapshot. This is the tool
  whose output should be designed hardest, because it is the one that would
  have caught the manufactured difference described under Goals: group by
  region, one `addr: before -> after` line per run, cap the list with a dropped
  count, and **name the regions that did not change**. "Nothing else moved" is
  the finding, and a tool that lists only differences cannot state it.

**On the replay log.** The engine's model is a log of input events plus a
rebuild (`engine.rs:1151`). A snapshot is opaque to that log by construction, so
a restore cannot be represented in it, and the right move is to mark the
timeline unreplayable rather than to pretend otherwise. There is a tempting
refinement: log the snapshot *bytes* as an event, so a replay could reproduce
it. Do not. Histories become megabytes and build-specific. Recorded here so that
nobody re-derives it as a good idea.

**On a `call` tool.** Left off the MCP surface initially. Planting a call needs
an entry PC, a stack, an argument convention and a sentinel: four things an
agent gets wrong in ways that present as a bug in the port under test. The
script layer owns it, where the caller is a reviewed file. Promote it once the
shape has settled, not before.

### Layer 3: phosphor-mcp

Declarations only. One `#[tool]` in `server.rs`, an args struct and a `dispatch`
arm in `tools.rs`, per method.

**Reversed on implementation: these are not `local_only`.** The recorded
decision was that they had to be, because "a snapshot store lives on whichever
side holds the engine, so forwarding them would put the store and the machine on
opposite sides of the attach boundary". That premise is wrong. The remote side
runs its own `Engine` (`tools/mcp/src/worker.rs:20`), and the store is a field
on `Engine`, so the store and the machine are always on the same side and
forwarding is coherent. They forward like every other tool.

One wrinkle worth knowing rather than guarding against: `diff` builds a chunk
map, which loads a snapshot and restores it, so against an attached frontend it
perturbs the live machine for an instant before putting it back. A player
watching the window would see a hitch. That is a cosmetic cost of asking the
question, not a correctness problem, and refusing the tool over it would be a
worse trade.

## Cost

**Measured 2026-12-18, not estimated.** A System 1 save is **1,083,032 bytes**
on Skyhook, 1,083,038 on Marble Madness and 1,084,022 on Road Runner: the board
maps a 1 MB cartridge-RAM window at `900000-9FFFFF` and the region is sized to
it, so one region is 97% of the snapshot.

An earlier draft of this section said "tens of kilobytes", reasoning from
`rewind.md`'s measurement of a Williams save at about 50 KB. That was wrong by
a factor of thirty, and the correction matters because it inverts the
comparison: at four snapshot operations per call site (one snapshot, three
restores) the oracle moves about 4 MB per call, which at memory bandwidth is
some hundreds of microseconds. A leaf routine of around 1,200 cycles is about
0.04 ms of `run_until` stepping, pricing from the 16.6 ms per frame its own doc
comment measures. **So the snapshot dominates the per-call cost, by roughly an
order of magnitude, rather than being noise.**

The conclusion survives the correction, but by a different argument than the
one first given. Snapshot cost is *constant per call site* and independent of
how far into the run that site is, so the oracle is linear in call sites: some
hundreds of microseconds each, a few seconds for an attract run's worth. With
`mark` plus `reload {replay}` a rewind costs a replay from boot, so rewinding at
every call site is quadratic. Linear-but-not-free still beats quadratic, and
that, not "the snapshot is noise", is the argument against the replay-based
alternative.

If it ever does need to be cheaper, the lever is already visible and now
measured. The chunk map names each region and
[`writable_regions`](#layer-0-phosphor-core) places it, so a comparison or a
snapshot can be scoped to the regions a routine could plausibly touch rather
than carrying the megabyte. **On Marble Madness cartridge RAM looks dead**:
Project Sisyphus found zero writes at 64 addresses sampled every 16 KB over
1,200 post-boot frames, and neither the generated map nor the ported C
references `$900000-$9FFFFF` at all. That is the region accounting for 97% of
the snapshot, so scoping it out would take the per-call cost back down by
roughly thirty times.

Worth recording rather than acting on yet, and worth noting what the evidence is
and is not: sampling 64 addresses at 16 KB spacing would miss a hot cell between
samples, and a cartridge the port grows into could start using the window. The
check to make before scoping it out is a write watch over the whole window
across a run, not a wider sample.

## Phasing

Each stage is independently testable. Stages 1 through 5 are the oracle; stage 6
is deferred (the consumer drives rhai) and stage 7 is optional.

1. **`Snapshot`, `snapshot`, `restore`**, plus the harness frame-count change.
   Provable in CI on a bare build with no ROMs: `tools/script/tests/set_reg.rs`
   is the precedent.
2. **Chunk-level comparison, the A7 mask, and the field classification.** See
   the stopgap below: this proves the comparison boundary before core is
   touched. The classification is what makes the ROM half of the
   sound-request family free, by putting `soundlatch` in must-match and
   `command_pending` in the third category.
3. **`writable_regions`** in core, with derive support.
4. **`read_regions`, `diff_regions`** and the rhai bindings, including the
   declared-correspondence category. Verified correspondences are what let the
   sound-requesting rows pass rather than fail loudly, so this is where the
   green-suite pressure gets removed.
5. **`CallSpec`, `call`**, including the register tiering from
   [The ROM's ABI](#the-roms-abi). The report classification for D1, A0 and A1
   belongs here and not later: the de-transliteration pass is already in flight.
6. **The four engine methods, `Logged::SetReg`, the history version bump
   (1 to 2), and the MCP declarations.** Built after the oracle rather than
   before it, since the consumer drives rhai and nothing here was on its path.
   `diff` deliberately carries no classification: which fields are state and
   which only advance with cycles is a judgment about one board and one
   question, so the tool says what moved and leaves the reading to the caller.
7. **The write watch.** Filed as optional and latch-specific, on the reasoning
   that the snapshot already carried the sound id and the only gap was
   consecutive identical deliveries. Project Sisyphus's null test showed that
   reasoning was too narrow: a before-and-after comparison is blind to *any*
   idempotent write, and `$160F6`'s dominant behavior is idempotent clears, so
   24 consecutive calls reported "nothing changed" while a watch saw the
   writes. The watch is what separates "the two runs agree" from "the two runs
   both did the work".

   Built on the trace rather than on watchpoints, because `bus_write` already
   records every write before its address decode, so no core change was needed
   beyond a `DebugEventKind::is_cpu_write` predicate. What the stage actually
   added was **symmetry**: `CallOutcome` for a planted call and `WindowOutcome`
   for an observed run, both bracketing the trace themselves and both computing
   the witness through one shared path. A caller bracketing by hand gets it
   wrong by forgetting the drain, and the count then includes whatever preceded
   the window, which inflates the witness and turns an `agreed_unwitnessed`
   into an `agreed`: the one conclusion the witness exists to prevent. Each
   outcome reports what it discarded rather than counting it.

   `writes_to(addr)` covers the multiplicity case as well, so the trigger it
   was gated on (`$15884`, `$158CC`, `sis_foestep`, the respawn path) no longer
   gates anything: two deliveries to one latch are already counted.

**The stopgap in stage 2.** The board is `#[save_tlv]`, and
`AddressSpace32::save_state` writes each region as its own TLV keyed by region
id (`core/src/core/address_space32.rs:1034`). So the RAM chunk of two snapshots
can be compared directly for pass or fail, and its inner TLVs walked for
per-region attribution, with no core change at all. Region bases are needed only
to report an *address* in a failure, which is reporting rather than deciding.
`load_state_traced` with a `ChunkTrace` (`core/src/core/machine.rs:748`,
`core/src/core/save_state.rs:717`) gives every chunk's offset, length and
`Struct.field` name path if the chunk layout needs discovering rather than
hard-coding.

## Settled

Recorded here because the reasoning shaped the design above, and because a
reader who skips to Open questions should not re-raise them.

* **Target CPU: 68010.** It is a variant of the same `M68000` type
  (`core/src/cpu/m68000/mod.rs:55`), so `debug_set_register` covers it and
  stage 1 is unblocked.
* **The 68010's VBR is not modeled, and does not matter here.** There is no
  `vbr` anywhere under `core/src/cpu/m68000/`. The consumer's evidence: the
  cartridge program contains zero `movec` opcodes and `$4` holds `$00000466`, a
  plausible reset vector, so vectors are at `$0` and nothing in the game moves
  them. The BIOS ROM is unscanned and is the other candidate, but a planted call
  with interrupts masked never consults a vector either way. A real
  pre-existing core gap, invisible to this design, recorded so that a future
  planted call which deliberately takes an exception knows to check first.
* **Register comparison: conservative default, narrowed by hand.** Everything
  but the PC, with the consumer's existing `answer: false` spelling for void
  routines. See [The ROM's ABI](#the-roms-abi) for the tiering and for the one
  caveat worth revisiting later.
* **Driver: rhai.** Stage 6 is deferred.
* **MCP snapshot tools: `local_only`**, if they are ever built.
* **The asymmetric-effect family is no longer a blind spot on the ROM side.**
  It was accepted as one, and then turned out not to need accepting: the
  delivered id is a saved field. The port side's window remains open. The rule
  retained throughout: the mailbox does not go on the ignore list.
* **`$160F6` issues at most one request per call**, so a snapshot's final latch
  value is lossless for it. Its two `sis_sound` sites are mutually exclusive by
  `support_state` (`slots.c:2035`, `:2126`). Multiplicity exists in the family
  but not in any substituted window yet; the trigger is named under
  [What a watch would still buy](#what-a-watch-would-still-buy).
* **Correspondences compare deltas, not values.** The value form fails on every
  call where neither side requests anything, because `soundlatch` carries the
  genuine run's history and the mailbox does not. See
  [The comparison boundary](#the-comparison-boundary).
* **A debug poke does not drive I/O.** It goes through `BusDebug::write`
  rather than the board's `bus_write` decode, so it stores bytes without any
  device side effect: a poke to the sound command window leaves `soundlatch`
  untouched. A test staging a device state has to execute a store, and on
  System 1 a *byte* store reaches `write_command` only at the odd address
  (`$FE0001`), because the 8-bit latch sits on the low half of a 16-bit bus. A
  word store of an 8-bit id also lands in the odd byte, which is how a
  correspondence aimed at `$401C48` found nothing while the id sat at
  `$401C49`. All three were found by stage 4's tests failing.
* **A region's base address is an `Option`, because of banking.** Stage 3
  reports where each writable region's offset 0 lives, which is what turns
  `Work RAM +0x1C48` into `$401C48`. Not every region can answer: Major Havoc's
  "Paged RAM" is two 0x600-byte pages behind two windows, so half the backing
  has no address until a window moves, and its declared start would both place
  every offset wrongly and claim addresses "RAM 0800" owns. Such a region
  reports its name and length and no base.
  **Coverage, not uniqueness, is what distinguishes a bank from a mirror**: a
  mirror exposes the whole region twice and has a perfectly good primary
  address, and a first version of the detector that keyed on "two windows
  disagree" called 39 of the registry's 199 regions unplaceable, Skyhook's own
  sound RAM among them. Keying on "is there one window exposing all of it"
  leaves exactly 2, both Major Havoc.
* **Per-field granularity is already exposed, by `ChunkTrace`.** This was
  flagged as the open question most likely to stall stage 2, on the belief that
  the derive exposed no field-level unit. It does not, but it does not need to:
  a `#[save_tlv]` struct frames every `#[save(id = N)]` field as its own TLV, so
  a traced load reports `AtariSystem1SoundBus.soundlatch` and
  `.command_pending` as separate 1-byte chunks at known offsets, and each
  address-space region under its own name (`Work RAM`, `Cartridge RAM`, and so
  on). The classification is therefore a list of chunk paths and no core or
  macro change is needed for it. Verified by dumping Skyhook's tree.
* **The CPU chunk needs a fifth treatment, not one of the four.** Its own bytes
  are the registers, written inline with only `variant` framed, so a byte
  comparison can only answer for all of them at once. Calling it cycle-derived
  would hide a real bug (`movem.l` restores D2-D7 and A2-A6, so those must
  agree) and calling it state would fail every comparison (the PC differs by
  construction). Hence `Comparability::ComparedElsewhere`: registers are
  compared by name through `regs()` against the ABI tiering, and the chunk is
  skipped here. Found by the test that asserts nothing goes unclassified.
* **The dead-stack mask needs a floor, not just a stack pointer.** A 68000
  stack descends, so "dead" means below `sp`, but on System 1 the stack and the
  program's globals share one region: the stack descends from the top of work
  RAM while globals sit at the bottom. Masking everything below `sp` masks every
  global in the region, which is most of what the comparison exists to check. So
  the mask takes the lowest address the stack can reach, and the caller declares
  it, because only the program's own layout knows where its stack ends and its
  data begins. Found by a test expectation that contradicted the implementation.
* **Watchpoints survive a restore.** `AddressSpace32::save_state` writes a
  version and its region TLVs and nothing else
  (`core/src/core/address_space32.rs:1024`); the `watchpoints` field (`:318`) is
  not on the wire, and no save or load path clears it. A load restores bytes
  into the machine in place, so a watch armed before a restore is still armed
  after it. This is what makes stage 7 viable: the latch observation would
  otherwise stop silently after the first rewind.

## Open questions

* **Where does the classification live?** The mechanism and the
  unclassified-is-loud assertion are built (`tools/script/src/chunks.rs`), and
  the granularity question that looked hardest turned out to be answered
  already (see Settled). What is still open is ownership. Cycle-derived-ness is
  something the *board author* knows and a consumer can only guess at, which
  argues for the classification living beside the board in `machines/`, so that
  a board gaining a counter updates its own list. Against that, the design's
  own position is that the classification is the consumer's. Stage 2 ships it
  as a test fixture, which commits to neither.
* **What does `CallOutcome` carry?** Cycles consumed and the stop reason at
  minimum. Whether it also carries the effect sets, or whether those stay a
  separate `read_regions` call, is a shape question better answered against a
  first real caller than up front.

## References

* Round-trip determinism this rests on: `machines/tests/save_state_tests.rs`,
  `harness/tests/save_state_rom_test.rs`.
* Planted-call precedent: `tools/script/tests/set_reg.rs`.
* Cycle-derived saved state, and the field-level classification it forces:
  `machines/src/atari/system1/board.rs:685-699`,
  `machines/src/atari/system1/sound.rs:286-309`.
* I/O write observation with device attribution:
  `machines/src/atari/system1/board.rs:1779` (the watch precedes the decode),
  `core/src/core/address_space32.rs:764`.
* Watchpoint state is not on the save wire:
  `core/src/core/address_space32.rs:318`, `:1024`.
* Save format and chunk tracing: [`tlv-save-state.md`](tlv-save-state.md),
  `core/src/core/save_state.rs`.
* Engine, replay log and the unreplayable marker:
  [`mcp-server.md`](mcp-server.md), [`mcp-frontend-attach.md`](mcp-frontend-attach.md),
  `tools/debugger/src/engine.rs`.
* The other consumer of `save_state()`, for contrast: [`rewind.md`](rewind.md).
