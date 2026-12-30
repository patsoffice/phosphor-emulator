//! Slapstic homebrew encoder: bank layouts plus proven switch trampolines.
//!
//! Every Slapstic presents one of four 8 KB banks in its window, and it only
//! watches address lines, so switching banks is a matter of *accessing* the
//! right addresses in the right order: a direct select is a re-arm plus one
//! access, the alternate sequence is four, the bitwise sequence is a load plus
//! one access per bit plus a commit. This crate derives those addresses from
//! the same [`SlapsticConfig`] matchers the emulator's FSM matches and checks
//! them against the real [`Slapstic`] state machine ([`plan_switch`]).
//!
//! That check is necessary and not sufficient, because the chip sees *every*
//! bus cycle, prefetches and dummy cycles included, not just the reads a
//! trampoline means to make. So [`encode`] turns each plan into machine code at
//! its final address outside the window and runs it on the emulator's own
//! CPU core, feeding every cycle to the chip, from every state a game can
//! leave the chip in ([`place`]). It pads with NOPs where a prefetch would land
//! on a matcher, and refuses what no padding fixes. Nothing is emitted unless
//! every trampoline passes, so the output banks as laid out wherever the model
//! is correct.
//!
//! The cost menu, per switch: direct is two accesses and always works;
//! bitwise is six to eight depending on how many bits need setting; alternate
//! needs three consecutive bus cycles, which the 68010 can do with `cmpm` and
//! a prefetch on the right address, and this encoder has no 6809 shape for
//! (see [`PlanError::Unsupported`]). [`SwitchMode::Auto`] picks
//! direct. The others exist because a game may already drive those sequences,
//! and because the round-trip test exercises every mode.
//!
//! Two options exist for standing in for a ROM routine rather than writing a
//! new one. [`Commit::Word`] returns the commit access's word in `d0`,
//! zero-extended, because some routines' answer *is* that word. [`Span::Select`]
//! emits the alternate sequence's select step alone, with no arm and no commit,
//! because some routines are a fragment of their caller's transaction rather
//! than a transaction of their own: a whole trampoline dropped in that place
//! arms and commits twice and lands on the wrong bank. A fragment is proven
//! against the pending bank, since it changes nothing the window shows.
//!
//! What this crate still cannot express is a sequence that *starts* the bitwise
//! mode and then runs the alternate one without re-arming between, which is a
//! shape Marble's own bank routine takes when one flag bit is clear. There is
//! no mode for it because the modes here are switches and that is not one: from
//! `bit-load` the alt accesses are inert and the alt commit address doubles as
//! bit-load's, so the chip loads the bank already showing and parks in a bit
//! phase with the window unmoved. The outcome is a no-op, not an alternate
//! switch, so a port must drive the arms in the ROM's order rather than
//! treating the alternate bit as the dominant one (`phosphor-core`'s
//! `an_uncanceled_bit_start_swallows_the_alt_sequence_after_it` pins it).
//!
//! A trampoline runs its accesses and returns; the caller jumps into the new
//! bank. Trampolines must execute from program ROM outside the window that
//! stays mapped while they run (on System 1 the fixed program ROM; on Empire
//! Strikes Back, whose `$A000-$FFFF` is itself banked, a bank the caller is
//! not switching): the accesses re-map the window as they run, so code
//! fetched from it would change meaning mid-trampoline. [`encode`] refuses a
//! block that overlaps the window.
//!
//! [`Slapstic`]: phosphor_core::device::slapstic::Slapstic
//! [`SlapsticConfig`]: phosphor_core::device::slapstic::SlapsticConfig

pub mod place;
pub mod sim;

pub use place::{Block, Placed, source};

use phosphor_core::device::slapstic::{Matcher, Slapstic, SlapsticConfig};

/// A supported chip, by its 137412 part number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chip {
    /// Empire Strikes Back / Tetris: 8-bit bus, and the alt sequence's
    /// valid step must land *outside* the window.
    C101,
    /// Marble Madness.
    C103,
    /// Road Runner: same state graph and window as the 103, different
    /// matcher values.
    C108,
}

impl Chip {
    /// The chip's part number, for [`Slapstic::for_chip`].
    pub fn number(self) -> u16 {
        match self {
            Chip::C101 => 101,
            Chip::C103 => 103,
            Chip::C108 => 108,
        }
    }

    /// The chip's matcher constants.
    pub fn config(self) -> &'static SlapsticConfig {
        match self {
            Chip::C101 => &phosphor_core::device::slapstic::SLAPSTIC_101,
            Chip::C103 => &phosphor_core::device::slapstic::SLAPSTIC_103,
            Chip::C108 => &phosphor_core::device::slapstic::SLAPSTIC_108,
        }
    }

    /// The CPU on the board this chip's window geometry describes: the 101
    /// as wired on Empire Strikes Back, the others on System 1.
    pub fn cpu(self) -> Cpu {
        match self {
            Chip::C101 => Cpu::M6809,
            Chip::C103 | Chip::C108 => Cpu::M68010,
        }
    }

    /// The chip for a part number, if it is one this crate supports.
    pub fn from_number(n: u16) -> Option<Chip> {
        match n {
            101 => Some(Chip::C101),
            103 => Some(Chip::C103),
            108 => Some(Chip::C108),
            _ => None,
        }
    }
}

/// The CPU a trampoline is generated for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cpu {
    /// System 1's MC68010.
    M68010,
    /// Empire Strikes Back's MC6809.
    M6809,
}

impl Cpu {
    pub fn name(self) -> &'static str {
        match self {
            Cpu::M68010 => "MC68010",
            Cpu::M6809 => "MC6809",
        }
    }

    /// One past the highest address the CPU drives.
    pub(crate) fn address_limit(self) -> u32 {
        match self {
            Cpu::M68010 => 0x0100_0000,
            Cpu::M6809 => 0x1_0000,
        }
    }

    /// Top of the stack the simulation runs on: the board's work RAM, so the
    /// stack cycles the chip sees are the ones it will see on the board.
    pub(crate) fn stack(self) -> u32 {
        match self {
            // System 1 work RAM, 0x400000-0x401FFF.
            Cpu::M68010 => 0x0040_2000,
            // Empire Strikes Back work RAM, 0x0000-0x2FFF.
            Cpu::M6809 => 0x3000,
        }
    }
}

/// Which switch mechanism a trampoline uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchMode {
    /// Let the encoder choose: always direct, the cheapest sequence that
    /// works from any FSM state.
    Auto,
    /// One access from the armed state.
    Direct,
    /// Armed-active-valid-select-commit: five accesses.
    Alternate,
    /// Load the current bank, clear both bits, set the wanted ones, commit:
    /// six to eight accesses. Starts from any bank, since clearing first
    /// makes the set steps unconditional.
    Bitwise,
}

/// What the commit access leaves behind for the caller.
///
/// Every sequence ends in an access to the window, and that access reads a
/// word of the bank it just selected. A trampoline that only has to switch
/// can throw it away; one that is standing in for a ROM routine whose answer
/// *is* that word cannot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Commit {
    /// Read a byte and drop it: the switch is the whole point.
    #[default]
    Drop,
    /// Read a word and return it in `d0`, zero-extended to the full register.
    ///
    /// The zero extension is not decoration. A caller comparing a 32-bit
    /// return against a ROM routine's sees the whole register, and the ROM
    /// routines that end this way reach their commit with the high half
    /// already clear, so a trampoline that left it holding the last read's
    /// leftovers would differ from the routine it replaces in the only place
    /// the comparison looks. MC68010 only.
    Word,
}

/// How much of the sequence a trampoline performs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Span {
    /// Arm through commit: a switch that stands alone and lands on `to_bank`
    /// from any state the chip was left in.
    #[default]
    Full,
    /// The alternate sequence's select step and nothing else: no arm before
    /// it, no commit after it.
    ///
    /// This is not a switch and cannot be called like one. It requires the
    /// chip to be **armed** already and leaves `to_bank` *pending*, for a
    /// commit the caller owns: the window looks exactly the same before and
    /// after. It exists because a ROM routine can be a fragment of its
    /// caller's transaction rather than a transaction of its own, and a port
    /// that drops a whole trampoline in its place arms and commits twice.
    /// MC68010 alternate mode only.
    Select,
}

/// One requested bank switch: the trampoline this request produces ends on
/// `to_bank` no matter which state the FSM is in when it runs.
///
/// Unless [`Span::Select`] makes it a fragment, in which case it requires an
/// armed chip and leaves `to_bank` pending instead. Both facts are proven on
/// the bus before anything is emitted, and both are written into the
/// generated source, because a fragment called like a subroutine is a bug
/// that the window cannot show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitchRequest {
    /// Trampoline label stem, e.g. `"boss_intro"`.
    pub name: String,
    /// Bank the window must present afterwards (0-3).
    pub to_bank: u8,
    /// Mechanism to synthesize.
    pub mode: SwitchMode,
    /// What the commit leaves in `d0`.
    pub commit: Commit,
    /// How much of the sequence to perform.
    pub span: Span,
}

impl SwitchRequest {
    /// A plain switch: the whole sequence, commit value dropped.
    pub fn new(name: impl Into<String>, to_bank: u8, mode: SwitchMode) -> Self {
        Self {
            name: name.into(),
            to_bank,
            mode,
            commit: Commit::default(),
            span: Span::default(),
        }
    }
}

/// A switch whose addresses pass the state machine: the plan [`encode`] turns
/// into code and proves on the bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trampoline {
    /// Trampoline label, the request's stem plus the mode.
    pub name: String,
    /// Mechanism synthesized.
    pub mode: SwitchMode,
    /// What the commit leaves in `d0`.
    pub commit: Commit,
    /// How much of the sequence this trampoline performs.
    pub span: Span,
    /// Bank the window presents after the last access, or for a
    /// [`Span::Select`] fragment the bank it leaves pending.
    pub to_bank: u8,
    /// Bus addresses to access in order, starting from any FSM state, each
    /// paired with the sequence step it performs.
    pub addrs: Vec<(u32, &'static str)>,
}

/// Four 8 KB banks; bank `i` decodes at flat offsets
/// `[i * 0x2000, (i + 1) * 0x2000)`.
pub struct BankImage {
    pub banks: [[u8; 0x2000]; 4],
}

/// An encoded cartridge: the flat image plus its switch trampolines.
pub struct EncodedImage {
    /// The flat 32 KB slapstic ROM image: bank `i` at `i * 0x2000`.
    pub flat: Vec<u8>,
    /// The trampoline block, one proven trampoline per requested switch in
    /// request order, to load at its `org` outside the window.
    pub block: Block,
}

/// A plan the encoder refused to emit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanError {
    /// `to_bank` is not a bank (must be 0-3).
    BadBank(u8),
    /// No address in the required region matches the step's matcher: the
    /// config and the region rule disagree, which is a bug in the region
    /// rule rather than in the game.
    NoAddress {
        /// Which sequence step has no address (e.g. `"alt valid"`).
        step: &'static str,
    },
    /// The simulated FSM did not end where the sequence promises: the
    /// sequence is wrong for this chip, not for the game.
    Rejected {
        /// Bank the sequence was supposed to select.
        to_bank: u8,
        /// Index into the emitted address list of the access after which
        /// the simulation diverged.
        at_step: usize,
        /// Bank the simulation actually holds.
        bank: u8,
        /// FSM state the simulation actually holds.
        state: &'static str,
    },
    /// The chip cannot be driven through this mode from straight-line code on
    /// its CPU.
    Unsupported {
        /// The chip's part number.
        chip: u16,
        /// The mode asked for.
        mode: &'static str,
        /// Why not.
        why: &'static str,
    },
    /// The trampoline block would overlap the banked window or run past the
    /// top of the address space.
    BadOrigin {
        /// First byte of the offending trampoline.
        start: u32,
        /// One past its last byte.
        end: u32,
        /// The window, `[lo, hi)`.
        window: (u32, u32),
    },
    /// No padding up to the limit made the trampoline work on the bus from
    /// every entry state.
    NoPlacement {
        /// The trampoline's label.
        name: String,
        /// Where it was being placed.
        entry: u32,
    },
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanError::BadBank(b) => write!(f, "bank {b} is not a slapstic bank (0-3)"),
            PlanError::NoAddress { step } => {
                write!(f, "no address in the required region matches {step}")
            }
            PlanError::Rejected {
                to_bank,
                at_step,
                bank,
                state,
            } => write!(
                f,
                "switch to bank {to_bank} rejected after access {at_step}: \
                 holding bank {bank} in state '{state}'"
            ),
            PlanError::Unsupported { chip, mode, why } => {
                write!(f, "chip 137412-{chip} has no {mode} trampoline: {why}")
            }
            PlanError::BadOrigin { start, end, window } => write!(
                f,
                "a trampoline at 0x{start:X}-0x{:X} would overlap the banked window \
                 0x{:X}-0x{:X} or run off the address space; put the block in fixed \
                 program ROM",
                end - 1,
                window.0,
                window.1 - 1
            ),
            PlanError::NoPlacement { name, entry } => write!(
                f,
                "{name} at 0x{entry:X}: no padding made it switch from every entry \
                 state on the bus; try another origin"
            ),
        }
    }
}

impl std::error::Error for PlanError {}

/// Encode a cartridge: lay the banks flat, and place every requested switch
/// as a trampoline from `org` outside the window, each proven on the CPU
/// core from every entry state. Nothing is emitted unless every trampoline
/// passes, so a returned image banks exactly as requested wherever the model
/// is correct.
pub fn encode(
    chip: Chip,
    banks: &BankImage,
    switches: &[SwitchRequest],
    org: u32,
) -> Result<EncodedImage, PlanError> {
    let block = place::place(chip, org, switches)?;
    let mut flat = vec![0u8; 0x8000];
    for (i, bank) in banks.banks.iter().enumerate() {
        flat[i * 0x2000..(i + 1) * 0x2000].copy_from_slice(bank);
    }
    Ok(EncodedImage { flat, block })
}

/// Synthesize and validate one bank switch.
pub fn plan_switch(chip: Chip, req: &SwitchRequest) -> Result<Trampoline, PlanError> {
    if req.to_bank > 3 {
        return Err(PlanError::BadBank(req.to_bank));
    }
    let mode = match req.mode {
        SwitchMode::Auto | SwitchMode::Direct => SwitchMode::Direct,
        SwitchMode::Alternate => SwitchMode::Alternate,
        SwitchMode::Bitwise => SwitchMode::Bitwise,
    };
    check_options(chip, mode, req.commit, req.span)?;
    let addrs = match mode {
        SwitchMode::Auto | SwitchMode::Direct => direct_addrs(chip, req.to_bank)?,
        SwitchMode::Alternate => alt_addrs(chip, req.to_bank)?,
        SwitchMode::Bitwise => bit_addrs(chip, req.to_bank)?,
    };
    // Even a fragment's addresses are checked as a whole sequence: that is
    // what proves the select address carries the bank it says it does, and
    // the fragment is the same access either way.
    let raw: Vec<u32> = addrs.iter().map(|(a, _)| *a).collect();
    validate(chip, req.to_bank, &raw)?;
    Ok(Trampoline {
        name: format!("{}_{}", req.name, name_suffix(mode, req.commit, req.span)),
        mode,
        commit: req.commit,
        span: req.span,
        to_bank: req.to_bank,
        addrs,
    })
}

/// Refuse the option combinations that have no meaning, before placement, so
/// the message names the option rather than a failed search.
fn check_options(
    chip: Chip,
    mode: SwitchMode,
    commit: Commit,
    span: Span,
) -> Result<(), PlanError> {
    let unsupported = |why| {
        Err(PlanError::Unsupported {
            chip: chip.number(),
            mode: match (commit, span) {
                (_, Span::Select) => "alt-select fragment",
                (Commit::Word, _) => "word commit",
                _ => unreachable!("every refusal below names one of these"),
            },
            why,
        })
    };
    if span == Span::Select {
        if mode != SwitchMode::Alternate {
            return unsupported(
                "only the alternate sequence has a select step to emit on its own; \
                 a direct switch is one access and a bitwise one has no select",
            );
        }
        if chip.cpu() == Cpu::M6809 {
            return unsupported(
                "this chip has no alternate trampoline at all on its CPU, so it has \
                 no select step to cut one out of",
            );
        }
        if commit == Commit::Word {
            return unsupported(
                "a fragment performs no commit, so there is no commit value to \
                 return; the caller's own commit access reads that word",
            );
        }
    }
    if commit == Commit::Word && chip.cpu() == Cpu::M6809 {
        return unsupported(
            "the value would have to come back in a register pair over two bus \
             cycles, and the second cycle lands on the matchers; this encoder has \
             no 6809 shape for it",
        );
    }
    Ok(())
}

/// The label suffix that says what a trampoline is, so a fragment cannot be
/// mistaken for a switch in a listing or a link map.
fn name_suffix(mode: SwitchMode, commit: Commit, span: Span) -> String {
    let mut s = mode_label(mode).to_string();
    if span == Span::Select {
        s.push_str("_select");
    }
    if commit == Commit::Word {
        s.push_str("_word");
    }
    s
}

/// Where an access for a sequence step may land.
#[derive(Clone, Copy)]
enum Region {
    /// Inside the banked window.
    Window,
    /// Anywhere outside the window (chip 101's alt valid step).
    OutsideWindow,
}

/// First address in `region` matching `(mask, value)` that also satisfies
/// `extra` (used for the bank riding in alt-select). Deterministic: the
/// scan starts at the region's base, so the canonical address for a step
/// never moves between runs.
fn pick(
    cfg: &'static SlapsticConfig,
    mask: u32,
    value: u32,
    region: Region,
    extra: impl Fn(u32) -> bool + Copy,
) -> Option<u32> {
    let (start, end) = window(cfg);
    let is_match = |a: &u32| *a & mask == value && extra(*a);
    match region {
        Region::Window => (start..end).find(is_match).or_else(|| {
            // test_any matchers are window-independent; if the window holds
            // no match (it always does for our chips), fall back to outside.
            (0..start)
                .chain(end..0x0100_0000)
                .find(|a| is_match(a) && !cfg.inside.matches(*a))
        }),
        Region::OutsideWindow => (0..0x1_0000).find(|a| is_match(a) && !cfg.inside.matches(*a)),
    }
}

/// The banked window, derived from the bare in-window matcher: its value is
/// the window base, and the mask's complement is the span.
pub(crate) fn window(cfg: &'static SlapsticConfig) -> (u32, u32) {
    let start = cfg.inside.value;
    let end = start + !cfg.inside.mask + 1;
    (start, end)
}

/// The re-arm address: the window base, whose decoded lines are all low.
fn reset_addr(cfg: &'static SlapsticConfig) -> Result<u32, PlanError> {
    pick(cfg, cfg.reset.mask, cfg.reset.value, Region::Window, |_| {
        true
    })
    .ok_or(PlanError::NoAddress { step: "reset" })
}

/// The direct select address for `bank`.
fn direct_addr(cfg: &'static SlapsticConfig, bank: u8) -> Result<u32, PlanError> {
    let m = cfg.bank[bank as usize];
    pick(cfg, m.mask, m.value, Region::Window, |_| true).ok_or(PlanError::NoAddress {
        step: "direct select",
    })
}

fn direct_addrs(chip: Chip, to_bank: u8) -> Result<Vec<(u32, &'static str)>, PlanError> {
    let cfg = chip.config();
    Ok(vec![
        (reset_addr(cfg)?, "arm: window base resets the detector"),
        (direct_addr(cfg, to_bank)?, "direct select"),
    ])
}

fn alt_addrs(chip: Chip, to_bank: u8) -> Result<Vec<(u32, &'static str)>, PlanError> {
    let cfg = chip.config();
    let start = pick(
        cfg,
        cfg.alt_start.mask,
        cfg.alt_start.value,
        Region::Window,
        |_| true,
    )
    .ok_or(PlanError::NoAddress { step: "alt start" })?;
    let valid_region = if cfg.alt_valid_outside {
        Region::OutsideWindow
    } else {
        Region::Window
    };
    let valid = pick(
        cfg,
        cfg.alt_valid.mask,
        cfg.alt_valid.value,
        valid_region,
        |_| true,
    )
    .ok_or(PlanError::NoAddress { step: "alt valid" })?;
    // The bank rides in the low address bits, shifted by the bus width.
    let select = pick(
        cfg,
        cfg.alt_select.mask,
        cfg.alt_select.value,
        Region::Window,
        |a| ((a >> cfg.alt_shift) & 3) as u8 == to_bank,
    )
    .ok_or(PlanError::NoAddress { step: "alt select" })?;
    let commit = pick(
        cfg,
        cfg.alt_commit.mask,
        cfg.alt_commit.value,
        Region::Window,
        |_| true,
    )
    .ok_or(PlanError::NoAddress { step: "alt commit" })?;
    Ok(vec![
        (reset_addr(cfg)?, "arm: window base resets the detector"),
        (start, "alt start"),
        (valid, "alt valid"),
        (select, "alt select"),
        (commit, "alt commit"),
    ])
}

fn bit_addrs(chip: Chip, to_bank: u8) -> Result<Vec<(u32, &'static str)>, PlanError> {
    let cfg = chip.config();
    let load = |m: u32, v: u32, step: &'static str| {
        pick(cfg, m, v, Region::Window, |_| true)
            .map(|a| (a, step))
            .ok_or(PlanError::NoAddress { step })
    };
    let mut addrs = vec![
        (reset_addr(cfg)?, "arm: window base resets the detector"),
        load(cfg.bit_start.mask, cfg.bit_start.value, "bit start")?,
        load(cfg.bit_load.mask, cfg.bit_load.value, "bit load")?,
    ];
    // Clear both bits first so the sets below are unconditional: after a
    // clear the loaded bank is known regardless of entry state. Each op
    // advances the phase (odd <-> even), and the arms swap meaning with it,
    // so every address is picked against the arm order of the phase it
    // runs in (see `bit_op_addr`).
    let mut odd = true;
    for bit in 0..2u8 {
        addrs.push(bit_op_addr(cfg, odd, bit, false)?);
        odd = !odd;
    }
    for bit in 0..2u8 {
        if to_bank & (1 << bit) != 0 {
            addrs.push(bit_op_addr(cfg, odd, bit, true)?);
            odd = !odd;
        }
    }
    addrs.push(load(
        cfg.bit_commit.mask,
        cfg.bit_commit.value,
        "bit commit",
    )?);
    Ok(addrs)
}

/// Address for one bitwise set/clear that performs exactly that operation
/// in the current phase.
///
/// The four arms keep their effects whatever phase the machine is in —
/// position 0 clears bit 0, position 1 sets it, position 2 clears bit 1,
/// position 3 sets it — and only the matchers sitting in those positions
/// rotate with the phase. So the operation selects a *position*, and the
/// address must match that position's physical matcher while matching
/// nothing the state machine checks before it (the first match wins, so
/// an earlier arm would hijack the access).
fn bit_op_addr(
    cfg: &'static SlapsticConfig,
    odd: bool,
    bit: u8,
    set: bool,
) -> Result<(u32, &'static str), PlanError> {
    let (pos, label) = match (bit, set) {
        (0, false) => (0, "bit clear 0"),
        (0, true) => (1, "bit set 0"),
        (1, false) => (2, "bit clear 1"),
        (_, _) => (3, "bit set 1"),
    };
    // Physical matcher in each arm position, per phase.
    let order: [&Matcher; 4] = if odd {
        [&cfg.bit3c0, &cfg.bit3s0, &cfg.bit3c1, &cfg.bit3s1]
    } else {
        [&cfg.bit3s1, &cfg.bit3c1, &cfg.bit3s0, &cfg.bit3c0]
    };
    let own = order[pos];
    let addr = pick(cfg, own.mask, own.value, Region::Window, |a| {
        !cfg.reset.matches(a) && !order[..pos].iter().any(|m| m.matches(a))
    })
    .ok_or(PlanError::NoAddress { step: label })?;
    Ok((addr, label))
}

/// Run `addrs` through the real FSM and demand the promised end state.
///
/// Checked from idle *and* from active: every other state re-arms to
/// active on the reset access that opens every sequence (the reset matcher
/// is tested first in every non-idle, non-active arm), so those two cover
/// every entry. The active entry additionally demands the re-arm be inert
/// there: a reset access that matched anything from active would switch
/// banks under a running game.
fn validate(chip: Chip, to_bank: u8, addrs: &[u32]) -> Result<(), PlanError> {
    for entry_active in [false, true] {
        let mut sl = Slapstic::for_chip(chip.number());
        if entry_active {
            sl.test(addrs[0]);
            let (bank, state) = (sl.current_bank(), sl.state_label());
            if state != "active" {
                return Err(PlanError::Rejected {
                    to_bank,
                    at_step: 0,
                    bank,
                    state,
                });
            }
            // The re-arm must match nothing from active: an inert access.
            sl.test(addrs[0]);
            if sl.current_bank() != bank || sl.state_label() != "active" {
                return Err(PlanError::Rejected {
                    to_bank,
                    at_step: 0,
                    bank: sl.current_bank(),
                    state: sl.state_label(),
                });
            }
            for (i, addr) in addrs.iter().enumerate().skip(1) {
                sl.test(*addr);
                if i + 1 == addrs.len() {
                    check_end(to_bank, i, &sl)?;
                }
            }
        } else {
            for (i, addr) in addrs.iter().enumerate() {
                sl.test(*addr);
                if i + 1 == addrs.len() {
                    check_end(to_bank, i, &sl)?;
                }
            }
        }
    }
    Ok(())
}

fn check_end(to_bank: u8, i: usize, sl: &Slapstic) -> Result<(), PlanError> {
    if sl.current_bank() != to_bank || sl.state_label() != "idle" {
        return Err(PlanError::Rejected {
            to_bank,
            at_step: i,
            bank: sl.current_bank(),
            state: sl.state_label(),
        });
    }
    Ok(())
}

fn mode_label(mode: SwitchMode) -> &'static str {
    match mode {
        SwitchMode::Auto | SwitchMode::Direct => "direct",
        SwitchMode::Alternate => "alt",
        SwitchMode::Bitwise => "bit",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phosphor_core::device::slapstic::Slapstic;

    const CHIPS: [Chip; 3] = [Chip::C101, Chip::C103, Chip::C108];
    const MODES: [SwitchMode; 3] = [
        SwitchMode::Direct,
        SwitchMode::Alternate,
        SwitchMode::Bitwise,
    ];

    fn req(to_bank: u8, mode: SwitchMode) -> SwitchRequest {
        SwitchRequest::new("test", to_bank, mode)
    }

    /// Every chip, every mode, every bank: the plan validates, which is the
    /// whole contract (the validation simulates the real FSM from idle and
    /// from active and demands the promised end state).
    #[test]
    fn every_chip_and_mode_reaches_every_bank() {
        for chip in CHIPS {
            for mode in MODES {
                for bank in 0..4u8 {
                    let t = plan_switch(chip, &req(bank, mode))
                        .unwrap_or_else(|e| panic!("{chip:?} {mode:?} bank {bank}: {e}"));
                    assert_eq!(t.to_bank, bank);
                    assert!(!t.addrs.is_empty());
                    assert_eq!(t.addrs[0].1, "arm: window base resets the detector");
                }
            }
        }
    }

    /// Each emitted address matches the matcher for the step it claims to
    /// perform, and alt-select embeds the target bank. Bitwise steps name
    /// the *effect*, not the physical matcher: the arms swap meaning with
    /// the phase while the effects stay positional, so a "bit clear 0"
    /// address matches whichever arm sits in the clear-0 position that
    /// phase. Those addresses are checked structurally instead: each one
    /// matches some bitwise matcher, none matches reset or commit early.
    #[test]
    fn every_emitted_address_matches_its_step_matcher() {
        let bit_matchers = |cfg: &'static SlapsticConfig| {
            [
                &cfg.bit_start,
                &cfg.bit_load,
                &cfg.bit3c0,
                &cfg.bit3s0,
                &cfg.bit3c1,
                &cfg.bit3s1,
                &cfg.bit_commit,
            ]
        };
        for chip in CHIPS {
            let cfg = chip.config();
            for mode in MODES {
                for bank in 0..4u8 {
                    let t = plan_switch(chip, &req(bank, mode)).unwrap();
                    for (addr, step) in &t.addrs {
                        if step.starts_with("bit ") {
                            assert!(
                                bit_matchers(cfg).iter().any(|m| m.matches(*addr)),
                                "{chip:?} {mode:?} bank {bank}: {addr:#X} matches no bitwise matcher"
                            );
                            assert!(
                                !cfg.reset.matches(*addr),
                                "{chip:?} {mode:?} bank {bank}: {addr:#X} would re-arm mid-sequence"
                            );
                            continue;
                        }
                        let m = match *step {
                            s if s.starts_with("arm") => &cfg.reset,
                            "direct select" => &cfg.bank[bank as usize],
                            "alt start" => &cfg.alt_start,
                            "alt valid" => &cfg.alt_valid,
                            "alt select" => &cfg.alt_select,
                            "alt commit" => &cfg.alt_commit,
                            other => panic!("unknown step label {other}"),
                        };
                        assert!(
                            m.matches(*addr),
                            "{chip:?} {mode:?} bank {bank}: {addr:#X} does not match {step}"
                        );
                    }
                    if mode == SwitchMode::Alternate {
                        let sel = t
                            .addrs
                            .iter()
                            .find(|(_, s)| *s == "alt select")
                            .map(|(a, _)| a)
                            .expect("alt has a select");
                        assert_eq!(((sel >> cfg.alt_shift) & 3) as u8, bank);
                    }
                }
            }
        }
    }

    /// Chip 101's valid access must land outside the window (the 101/102
    /// quirk the config names); the others stay inside it everywhere.
    #[test]
    fn alt_valid_respects_each_chips_window_rule() {
        for chip in CHIPS {
            let cfg = chip.config();
            let t = plan_switch(chip, &req(2, SwitchMode::Alternate)).unwrap();
            let valid = t
                .addrs
                .iter()
                .find(|(_, s)| *s == "alt valid")
                .map(|(a, _)| *a)
                .expect("alt has a valid");
            assert_eq!(
                cfg.inside.matches(valid),
                !cfg.alt_valid_outside,
                "{chip:?}: valid addr {valid:#X} violates the window rule"
            );
        }
    }

    /// Bitwise works from any starting bank: clearing both bits first makes
    /// the sets unconditional, so no read of the current bank is needed.
    #[test]
    fn bitwise_lands_from_a_nonzero_start_bank() {
        for chip in CHIPS {
            let mut sl = Slapstic::for_chip(chip.number());
            // Drive to bank 1 by a validated direct switch first.
            let to_one = plan_switch(chip, &req(1, SwitchMode::Direct)).unwrap();
            for (addr, _) in &to_one.addrs {
                sl.test(*addr);
            }
            assert_eq!((sl.current_bank(), sl.state_label()), (1, "idle"));
            // Now bitwise to bank 2 without consulting the current bank.
            let to_two = plan_switch(chip, &req(2, SwitchMode::Bitwise)).unwrap();
            for (addr, _) in &to_two.addrs {
                sl.test(*addr);
            }
            assert_eq!((sl.current_bank(), sl.state_label()), (2, "idle"));
        }
    }

    /// `Auto` is direct: the cheapest sequence that works from any state.
    #[test]
    fn auto_selects_direct() {
        let t = plan_switch(Chip::C103, &req(0, SwitchMode::Auto)).unwrap();
        let d = plan_switch(Chip::C103, &req(0, SwitchMode::Direct)).unwrap();
        assert_eq!(t.addrs, d.addrs);
    }

    /// Bank 4 does not exist.
    #[test]
    fn bad_bank_is_refused() {
        assert_eq!(
            plan_switch(Chip::C103, &req(4, SwitchMode::Direct)),
            Err(PlanError::BadBank(4))
        );
    }

    /// The flat image lays bank `i` at `i * 0x2000`; the trampolines ride
    /// alongside, named per request.
    #[test]
    fn encode_lays_banks_flat_and_names_trampolines() {
        let mut banks = BankImage {
            banks: [[0u8; 0x2000]; 4],
        };
        for (i, bank) in banks.banks.iter_mut().enumerate() {
            bank.fill(i as u8);
        }
        let switches = [
            SwitchRequest::new("to_zero", 0, SwitchMode::Direct),
            SwitchRequest::new("to_three", 3, SwitchMode::Bitwise),
        ];
        let img = encode(Chip::C103, &banks, &switches, 0x1_0000).unwrap();
        assert_eq!(img.flat.len(), 0x8000);
        for (i, bank) in banks.banks.iter().enumerate() {
            assert_eq!(&img.flat[i * 0x2000..(i + 1) * 0x2000], bank);
        }
        let t = &img.block.trampolines;
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].name, "to_zero_direct");
        assert_eq!(t[0].entry, 0x1_0000);
        assert_eq!(t[1].entry, 0x1_0000 + t[0].code.len() as u32, "contiguous");
        assert_eq!(
            img.block.bytes,
            [t[0].code.as_slice(), t[1].code.as_slice()].concat()
        );
        let src = source(Chip::C103, &img.block);
        assert!(src.contains("to_three_bit:") && src.contains("137412-103"));
    }

    /// What the bus check accepts, for every chip, mode and bank: everything
    /// but the 101's alternate sequence, which straight-line 6809 code
    /// cannot drive.
    #[test]
    fn every_supported_switch_places_and_proves_on_the_bus() {
        for chip in CHIPS {
            let org = match chip.cpu() {
                Cpu::M68010 => 0x1_0000,
                Cpu::M6809 => 0xC000,
            };
            for mode in MODES {
                for bank in 0..4u8 {
                    let r = place::place(chip, org, &[req(bank, mode)]);
                    if chip == Chip::C101 && mode == SwitchMode::Alternate {
                        assert!(matches!(r, Err(PlanError::Unsupported { .. })), "{r:?}");
                        continue;
                    }
                    let b = r.unwrap_or_else(|e| panic!("{chip:?} {mode:?} bank {bank}: {e}"));
                    let t = &b.trampolines[0];
                    eprintln!(
                        "{chip:?} {mode:?} bank {bank}: {} bytes, pad {}",
                        t.code.len(),
                        t.pad
                    );
                }
            }
        }
    }

    /// A word commit still switches, from every state and in every mode, and
    /// the emitted code says what it is doing: the register is cleared before
    /// the sequence runs and the last access is a word read into it.
    #[test]
    fn a_word_commit_switches_and_returns_its_value_in_d0() {
        for chip in [Chip::C103, Chip::C108] {
            for mode in MODES {
                for bank in 0..4u8 {
                    let mut r = req(bank, mode);
                    r.commit = Commit::Word;
                    let block = place::place(chip, 0x1_0000, &[r])
                        .unwrap_or_else(|e| panic!("{chip:?} {mode:?} bank {bank}: {e}"));
                    let t = &block.trampolines[0];
                    assert!(t.name.ends_with("_word"), "{}", t.name);
                    let text: Vec<&str> = t.listing.iter().map(|(_, _, s)| s.as_str()).collect();
                    assert!(
                        text.iter().any(|l| l.starts_with("moveq #0,d0")),
                        "nothing cleared the high half: {text:?}"
                    );
                    let last_read = text
                        .iter()
                        .rev()
                        .find(|l| l.starts_with("move."))
                        .expect("the sequence ends in a read");
                    assert!(
                        last_read.starts_with("move.w") && last_read.contains("returned in d0"),
                        "the commit is not the word read: {last_read}"
                    );
                }
            }
        }
    }

    /// A fragment is not a switch, and both halves of that are checked here.
    /// From an unarmed chip it does nothing at all, which is why it cannot be
    /// called like a subroutine. From an armed one it moves only the pending
    /// bank, leaving the window exactly where it found it, and the caller's
    /// own commit access is what finally presents the bank.
    #[test]
    fn an_alt_select_fragment_leaves_the_commit_to_its_caller() {
        for chip in [Chip::C103, Chip::C108] {
            for bank in 0..4u8 {
                let steps = alt_addrs(chip, bank).unwrap();
                let (arm, commit) = (steps[0].0, steps[4].0);
                let mut r = req(bank, SwitchMode::Alternate);
                r.span = Span::Select;
                let block = place::place(chip, 0x1_0000, &[r])
                    .unwrap_or_else(|e| panic!("{chip:?} bank {bank}: {e}"));
                let t = &block.trampolines[0];
                assert_eq!(t.name, "test_alt_select");
                let ret = t.entry + t.code.len() as u32;
                let go = |sl| sim::run_68k(sl, t.entry, &t.code, t.entry, ret, 0x40_2000);

                // Unarmed: the chip never leaves idle, so nothing is pending
                // and the window is untouched.
                let (out, _) = go(Slapstic::for_chip(chip.number()));
                assert_eq!(
                    (out.state, out.bank),
                    ("idle", chip.config().bankstart),
                    "{chip:?} bank {bank}: a fragment did something from an unarmed chip"
                );

                // Armed: the bank is pending and the window has not moved.
                let mut sl = Slapstic::for_chip(chip.number());
                sl.test(arm);
                let before = sl.current_bank();
                let (out, mut sl) = go(sl);
                assert!(out.returned, "{chip:?} bank {bank}: never returned");
                assert_eq!(
                    (out.state, out.pending, out.bank),
                    ("alt-commit", bank, before),
                    "{chip:?} bank {bank}: the fragment did not leave the bank pending"
                );

                // And the caller's own windowed access commits it.
                sl.test(commit);
                assert_eq!(
                    (sl.current_bank(), sl.state_label()),
                    (bank, "idle"),
                    "{chip:?} bank {bank}: the caller's commit did not present it"
                );
            }
        }
    }

    /// The option combinations that have no meaning are refused by name,
    /// before any placement search, so the message says which option is the
    /// problem rather than reporting that nothing could be placed.
    #[test]
    fn meaningless_option_combinations_are_refused_by_name() {
        let with = |chip, mode, commit, span| {
            let mut r = req(1, mode);
            r.commit = commit;
            r.span = span;
            plan_switch(chip, &r).unwrap_err()
        };
        let select = |chip, mode| with(chip, mode, Commit::Drop, Span::Select);
        for mode in [SwitchMode::Direct, SwitchMode::Bitwise, SwitchMode::Auto] {
            assert!(
                matches!(select(Chip::C103, mode), PlanError::Unsupported { why, .. }
                    if why.contains("only the alternate sequence")),
                "{mode:?}"
            );
        }
        assert!(matches!(
            select(Chip::C101, SwitchMode::Alternate),
            PlanError::Unsupported { why, .. } if why.contains("no alternate trampoline")
        ));
        assert!(matches!(
            with(Chip::C103, SwitchMode::Alternate, Commit::Word, Span::Select),
            PlanError::Unsupported { why, .. } if why.contains("performs no commit")
        ));
        assert!(matches!(
            with(Chip::C101, SwitchMode::Direct, Commit::Word, Span::Full),
            PlanError::Unsupported { why, .. } if why.contains("register pair")
        ));
    }

    /// The block has to sit outside the window it switches.
    #[test]
    fn a_block_in_the_window_is_refused() {
        let r = place::place(Chip::C103, 0x8_0000, &[req(0, SwitchMode::Direct)]);
        assert!(matches!(r, Err(PlanError::BadOrigin { .. })), "{r:?}");
        let r = place::place(Chip::C101, 0x9F00, &[req(0, SwitchMode::Direct)]);
        assert!(matches!(r, Err(PlanError::BadOrigin { .. })), "{r:?}");
    }
}
