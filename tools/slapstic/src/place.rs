//! Turn validated address plans into machine code at a fixed address, and
//! prove each trampoline on the real CPU core before accepting it.
//!
//! Placement is part of the layout because the chip sees the prefetches. The
//! encoder lays the trampolines one after another from the block origin and,
//! for each, tries the shape with 0, 1, 2, ... NOPs between the re-arm read and
//! the part of the sequence that cannot tolerate a stray cycle, keeping the
//! first one that the simulation accepts from every entry state. The NOPs are
//! part of the trampoline, so the bytes that were checked are the bytes that
//! ship.

use std::fmt::Write as _;

use phosphor_core::device::slapstic::Slapstic;

use crate::sim::{self, Outcome};
use crate::{
    Chip, Commit, Cpu, PlanError, Span, SwitchMode, SwitchRequest, Trampoline, plan_switch,
};

/// Most NOPs tried before giving up on a trampoline. The matchers that a stray
/// prefetch can hit decode at most the low eight address lines above the
/// bus-width shift, so 256 bytes of padding covers every alignment on both
/// CPUs; past that, no padding will help.
const MAX_PAD_BYTES: u32 = 256;

/// One instruction of a trampoline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    /// Read the byte at `addr` (68k `move.b (addr).l,d0`, 6809 `lda >addr`),
    /// performing the named sequence step.
    Read(u32, &'static str),
    /// Read the word at `addr` into `d0` (68k `move.w (addr).l,d0`),
    /// performing the named sequence step and keeping its value.
    ///
    /// The chip sees the same address lines either way: the matchers are
    /// built from the window's word offsets, so A0 is not in any mask and a
    /// byte read of an even address and a word read of it are the same
    /// access as far as the PAL is concerned. The encoding is the same
    /// length too, so swapping one for the other moves no prefetch.
    ReadWord(u32, &'static str),
    /// 68k `moveq #0,d0`: clear the register the word commit will land in,
    /// so the caller gets a zero-extended 32-bit value rather than one with
    /// an earlier read's leftovers in the high half.
    ClearD0,
    /// 68k `lea (addr).l,aN`.
    Lea(u8, u32, &'static str),
    /// 68k `cmpm.b (a0)+,(a1)+`: two operand reads back to back, the source
    /// first, with no prefetch between them.
    Cmpm,
    Nop,
    Rts,
}

impl Op {
    fn assemble(self, cpu: Cpu) -> (Vec<u8>, String) {
        match (cpu, self) {
            (Cpu::M68010, Op::Read(a, step)) => {
                let mut b = vec![0x10, 0x39];
                b.extend_from_slice(&a.to_be_bytes());
                (b, format!("move.b (0x{a:08X}).l,d0  {step}"))
            }
            (Cpu::M68010, Op::ReadWord(a, step)) => {
                let mut b = vec![0x30, 0x39];
                b.extend_from_slice(&a.to_be_bytes());
                (
                    b,
                    format!("move.w (0x{a:08X}).l,d0  {step}, returned in d0"),
                )
            }
            (Cpu::M68010, Op::ClearD0) => (
                vec![0x70, 0x00],
                "moveq #0,d0  so the commit's word returns zero-extended".to_string(),
            ),
            (Cpu::M68010, Op::Lea(reg, a, step)) => {
                let mut b = vec![0x41 | (reg << 1), 0xF9];
                b.extend_from_slice(&a.to_be_bytes());
                (b, format!("lea (0x{a:08X}).l,a{reg}  address for {step}"))
            }
            (Cpu::M68010, Op::Cmpm) => (
                vec![0xB3, 0x08],
                "cmpm.b (a0)+,(a1)+  alt valid, then alt select".to_string(),
            ),
            (Cpu::M68010, Op::Nop) => (vec![0x4E, 0x71], "nop".to_string()),
            (Cpu::M68010, Op::Rts) => (vec![0x4E, 0x75], "rts".to_string()),
            (Cpu::M6809, Op::Read(a, step)) => (
                vec![0xB6, (a >> 8) as u8, a as u8],
                format!("lda >${a:04X}  {step}"),
            ),
            (Cpu::M6809, Op::Nop) => (vec![0x12], "nop".to_string()),
            (Cpu::M6809, Op::Rts) => (vec![0x39], "rts".to_string()),
            (Cpu::M6809, op) => unreachable!("{op:?} has no 6809 form"),
        }
    }
}

/// The instructions before and after the padding. The padding goes where a
/// stray cycle would do harm: after the re-arm, before the first access that
/// has to follow a specific predecessor.
///
/// Everything that depends on the requested commit and span is decided here:
/// which op performs the last access, whether `d0` is cleared first, and
/// whether the arm and the commit are emitted at all.
fn shape(chip: Chip, plan: &Trampoline) -> Result<(Vec<Op>, Vec<Op>), PlanError> {
    let steps = &plan.addrs;
    let read = |i: usize| Op::Read(steps[i].0, steps[i].1);
    // The sequence's last access, which is its commit in every mode.
    let commit = |i: usize| match plan.commit {
        Commit::Drop => Op::Read(steps[i].0, steps[i].1),
        Commit::Word => Op::ReadWord(steps[i].0, steps[i].1),
    };
    // Clearing d0 goes after the padding, so the search can still move every
    // cycle that follows it.
    let zero: Vec<Op> = match plan.commit {
        Commit::Drop => vec![],
        Commit::Word => vec![Op::ClearD0],
    };
    let last = steps.len() - 1;
    match (chip.cpu(), plan.mode, plan.span) {
        (_, SwitchMode::Auto | SwitchMode::Direct | SwitchMode::Bitwise, _) => {
            let rest = zero
                .into_iter()
                .chain((1..last).map(read))
                .chain([commit(last), Op::Rts])
                .collect();
            Ok((vec![read(0)], rest))
        }
        // Start, valid and select must be three consecutive bus cycles, and
        // every instruction that reads one address is followed by a prefetch.
        // CMPM reads twice with nothing between, and the cycle just before its
        // first read is the prefetch of the word after its opcode, which the
        // chip's anywhere-matcher for alt start can match. So the start step
        // is that prefetch: the padding moves it until it lands on a matching
        // address. The planned in-window start read is therefore not emitted.
        (Cpu::M68010, SwitchMode::Alternate, span) => {
            let [arm, _start, valid, select, _commit] = &steps[..] else {
                unreachable!("an alternate plan is five steps");
            };
            // A fragment is the same shape with both ends cut off: the caller
            // has already armed the chip, and the caller's own windowed access
            // commits. What is left is the two LEAs and the CMPM, which is the
            // part that has to be three consecutive cycles and is therefore
            // the part a caller cannot splice together itself.
            let arm_op = match span {
                Span::Full => vec![Op::Read(arm.0, arm.1)],
                Span::Select => vec![],
            };
            let end = match span {
                Span::Full => vec![commit(last), Op::Rts],
                Span::Select => vec![Op::Rts],
            };
            Ok((
                [
                    arm_op,
                    vec![Op::Lea(0, valid.0, valid.1), Op::Lea(1, select.0, select.1)],
                ]
                .concat(),
                [zero, vec![Op::Cmpm], end].concat(),
            ))
        }
        (Cpu::M6809, SwitchMode::Alternate, _) => Err(PlanError::Unsupported {
            chip: chip.number(),
            mode: "alternate",
            why: "the 101 needs alt start in the window, then a cycle outside it \
                  with the low 13 lines high (a dummy cycle at $FFFF), then the \
                  select read, as three consecutive bus cycles. The only 6809 \
                  forms found that put a $FFFF cycle between two reads are the \
                  indirect modes, which fetch their pointer from the window, so \
                  the pointer would have to be planted in all four banks, and \
                  this encoder does not do that",
        }),
    }
}

/// A trampoline placed in the block and proven on the bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    /// Entry label, e.g. `boss_intro_direct`.
    pub name: String,
    /// Mechanism used.
    pub mode: SwitchMode,
    /// What the commit left in `d0`.
    pub commit: Commit,
    /// How much of the sequence this one performs.
    pub span: Span,
    /// Bank the window presents on return, or for a [`Span::Select`] fragment
    /// the bank it leaves pending for the caller to commit.
    pub to_bank: u8,
    /// Address to `jsr` to.
    pub entry: u32,
    /// The machine code, `entry`-relative.
    pub code: Vec<u8>,
    /// NOPs inserted to keep prefetches off the matchers.
    pub pad: u32,
    /// One line per instruction.
    pub listing: Vec<Line>,
}

/// One instruction of a listing: address, bytes, and mnemonic with the step it
/// performs.
pub type Line = (u32, Vec<u8>, String);

/// The trampoline block: every placed trampoline, contiguous from `org`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// Where the block must sit: ROM outside the window.
    pub org: u32,
    /// The block's bytes, to load at `org`.
    pub bytes: Vec<u8>,
    /// The trampolines, in request order.
    pub trampolines: Vec<Placed>,
}

/// Lay out and prove every requested switch, contiguous from `org`.
pub fn place(chip: Chip, org: u32, switches: &[SwitchRequest]) -> Result<Block, PlanError> {
    let mut bytes = Vec::new();
    let mut trampolines = Vec::new();
    for req in switches {
        let plan = plan_switch(chip, req)?;
        let (head, tail) = shape(chip, &plan)?;
        let entry = org + bytes.len() as u32;
        let nop_len = Op::Nop.assemble(chip.cpu()).0.len() as u32;
        let placed = (0..=MAX_PAD_BYTES / nop_len)
            .map(|pad| {
                let ops: Vec<Op> = head
                    .iter()
                    .copied()
                    .chain(std::iter::repeat_n(Op::Nop, pad as usize))
                    .chain(tail.iter().copied())
                    .collect();
                (pad, ops)
            })
            .find_map(|(pad, ops)| {
                let (code, listing) = assemble(chip.cpu(), entry, &ops);
                check_block_clear_of_window(chip, entry, code.len() as u32).ok()?;
                proves(chip, &plan, entry, &code).then(|| Placed {
                    name: plan.name.clone(),
                    mode: plan.mode,
                    commit: plan.commit,
                    span: plan.span,
                    to_bank: plan.to_bank,
                    entry,
                    code,
                    pad,
                    listing,
                })
            });
        let Some(placed) = placed else {
            // Distinguish "no room" from "no alignment works".
            let (code, _) = assemble(chip.cpu(), entry, &head);
            check_block_clear_of_window(chip, entry, code.len() as u32)?;
            return Err(PlanError::NoPlacement {
                name: plan.name,
                entry,
            });
        };
        bytes.extend_from_slice(&placed.code);
        trampolines.push(placed);
    }
    Ok(Block {
        org,
        bytes,
        trampolines,
    })
}

fn assemble(cpu: Cpu, entry: u32, ops: &[Op]) -> (Vec<u8>, Vec<Line>) {
    let mut code = Vec::new();
    let mut listing = Vec::new();
    for op in ops {
        let at = entry + code.len() as u32;
        let (b, mut text) = op.assemble(cpu);
        if *op == Op::Cmpm {
            // The step the listing would otherwise hide: no instruction
            // performs alt start, the queue refill just before CMPM's reads does.
            text = format!(
                "{text}; alt start is the prefetch of 0x{:06X} just before them",
                at + 2
            );
        }
        listing.push((at, b.clone(), text));
        code.extend_from_slice(&b);
    }
    (code, listing)
}

/// The block has to run from outside the window. Code fetched from the window
/// would change under its own reads, and the fetches would be matched too.
fn check_block_clear_of_window(chip: Chip, start: u32, len: u32) -> Result<(), PlanError> {
    let (lo, hi) = crate::window(chip.config());
    let end = start + len;
    if start < hi && end > lo || end > chip.cpu().address_limit() {
        return Err(PlanError::BadOrigin {
            start,
            end,
            window: (lo, hi),
        });
    }
    Ok(())
}

/// One state a game can leave the chip in: the accesses that drive a fresh
/// chip there, and what it holds once they have run.
#[derive(Clone, Debug)]
pub(crate) struct EntryState {
    /// Accesses that put a fresh chip into this state.
    pub addrs: Vec<u32>,
    /// FSM state they leave it in.
    pub state: &'static str,
    /// Bank the window presents there.
    pub bank: u8,
}

/// Entry states a trampoline must work from: every state a game can leave the
/// chip in, in each of the four banks. Each is an address sequence that drives
/// a fresh chip there, taken from the chip's own address plans and checked to
/// land where its label says.
pub(crate) fn entry_states(chip: Chip) -> Vec<EntryState> {
    let plan = |bank, mode| -> Vec<u32> {
        plan_switch(chip, &SwitchRequest::new("", bank, mode))
            .expect("the chip's own plans validate")
            .addrs
            .iter()
            .map(|(a, _)| *a)
            .collect()
    };
    let mut out = Vec::new();
    for bank in 0..4u8 {
        let to_bank = plan(bank, SwitchMode::Direct);
        for (state, mode, n) in [
            ("idle", SwitchMode::Direct, 0),
            ("active", SwitchMode::Direct, 1),
            ("alt-valid", SwitchMode::Alternate, 2),
            ("alt-select", SwitchMode::Alternate, 3),
            ("alt-commit", SwitchMode::Alternate, 4),
            ("bit-load", SwitchMode::Bitwise, 2),
            ("bit-set-odd", SwitchMode::Bitwise, 3),
            ("bit-set-even", SwitchMode::Bitwise, 4),
        ] {
            let addrs: Vec<u32> = to_bank
                .iter()
                .copied()
                .chain(plan(bank, mode).into_iter().take(n))
                .collect();
            let sl = drive(chip, &addrs);
            assert_eq!(
                (sl.current_bank(), sl.state_label()),
                (bank, state),
                "chip {} entry state {state} in bank {bank}",
                chip.number()
            );
            out.push(EntryState { addrs, state, bank });
        }
    }
    out
}

/// A fresh chip driven through `addrs`.
fn drive(chip: Chip, addrs: &[u32]) -> Slapstic {
    let mut sl = Slapstic::for_chip(chip.number());
    for &a in addrs {
        sl.test(a);
    }
    sl
}

/// Run the code from every entry state the plan claims to work from; true if
/// each one ends where the plan promises.
///
/// For a switch that is "on the requested bank, chip idle, switched by the
/// mode it claims, from any state a game can leave the chip in". A fragment
/// promises something weaker and has to be judged by it: it is only valid
/// from an armed chip, and what it changes is the *pending* bank, not the
/// window. Checking it against the window would pass whatever it emitted,
/// because the window is what a fragment is defined not to move.
fn proves(chip: Chip, plan: &Trampoline, entry: u32, code: &[u8]) -> bool {
    let ret = entry + code.len() as u32;
    let fragment = plan.span == Span::Select;
    entry_states(chip)
        .into_iter()
        .filter(|e| !fragment || e.state == "active")
        .all(|e| {
            let out = run(chip, drive(chip, &e.addrs), entry, code, ret);
            if !out.returned {
                return false;
            }
            if fragment {
                out.state == "alt-commit" && out.pending == plan.to_bank && out.bank == e.bank
            } else {
                out.bank == plan.to_bank
                    && out.state == "idle"
                    && out.committed_from.is_some_and(|s| commits(plan.mode, s))
            }
        })
}

/// Whether a return to idle from `state` is a switch by `mode`.
fn commits(mode: SwitchMode, state: &str) -> bool {
    match mode {
        SwitchMode::Auto | SwitchMode::Direct => state == "active",
        SwitchMode::Alternate => state == "alt-commit",
        SwitchMode::Bitwise => state.starts_with("bit-set-"),
    }
}

fn run(chip: Chip, sl: Slapstic, entry: u32, code: &[u8], ret: u32) -> Outcome {
    match chip.cpu() {
        Cpu::M68010 => sim::run_68k(sl, entry, code, entry, ret, chip.cpu().stack()).0,
        Cpu::M6809 => {
            sim::run_6809(
                sl,
                entry as u16,
                code,
                entry as u16,
                ret as u16,
                chip.cpu().stack() as u16,
            )
            .0
        }
    }
}

/// The block as assembler source: data directives that reproduce the proven
/// bytes exactly, with each instruction's mnemonic and step in a comment.
///
/// Directives rather than mnemonics because the placement depends on every
/// instruction's size and address: an assembler that picked a shorter
/// addressing mode or aligned a label would move a prefetch onto a matcher
/// and break a switch that was proven.
pub fn source(chip: Chip, block: &Block) -> String {
    let cpu = chip.cpu();
    let (c, word) = match cpu {
        Cpu::M68010 => ("|", ".byte"),
        Cpu::M6809 => (";", "fcb"),
    };
    let hex = |b: &u8| match cpu {
        Cpu::M68010 => format!("0x{b:02X}"),
        Cpu::M6809 => format!("${b:02X}"),
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{c} Slapstic 137412-{} switch trampolines ({}), generated by\n\
         {c} disasm slapstic-encode and proven on the emulator's own core.\n\
         {c}\n\
         {c} The block MUST start at 0x{:X}, in program ROM outside the slapstic\n\
         {c} window that stays mapped while it runs. The chip sees every bus\n\
         {c} cycle, instruction fetches included, so each switch only works at\n\
         {c} the address it was proven at: do not move, realign or re-assemble\n\
         {c} it with different instructions. Every entry below states what it\n\
         {c} needs and what it leaves; read that before calling one, because a\n\
         {c} fragment called like a switch leaves the window on the old bank.\n\
         {c} {}",
        chip.number(),
        cpu.name(),
        block.org,
        match cpu {
            Cpu::M68010 => "Clobbers d0; the alternate switches also clobber a0 and a1.",
            Cpu::M6809 => "Clobbers a.",
        },
    );
    for t in &block.trampolines {
        let _ = writeln!(out, "\n{c} {}, entry 0x{:X}", headline(t), t.entry);
        for line in contract(t) {
            let _ = writeln!(out, "{c} {line}");
        }
        let _ = writeln!(out, "{}:", t.name);
        for (addr, bytes, text) in &t.listing {
            let data: Vec<String> = bytes.iter().map(hex).collect();
            let _ = writeln!(
                out,
                "    {word} {:<40} {c} {addr:06X}: {text}",
                data.join(",")
            );
        }
    }
    out
}

fn mode_noun(mode: SwitchMode) -> &'static str {
    match mode {
        SwitchMode::Auto | SwitchMode::Direct => "direct",
        SwitchMode::Alternate => "alternate",
        SwitchMode::Bitwise => "bitwise",
    }
}

/// What one entry is, in one line.
fn headline(t: &Placed) -> String {
    match t.span {
        Span::Full => format!("bank {} via {} switch", t.to_bank, mode_noun(t.mode)),
        Span::Select => format!(
            "bank {} SELECTED but NOT COMMITTED: an alternate-select fragment",
            t.to_bank
        ),
    }
}

/// What the caller has to know to use one entry correctly, which for a
/// fragment is the difference between a bank switch and a wrong bank.
fn contract(t: &Placed) -> Vec<String> {
    let mut lines = Vec::new();
    match t.span {
        Span::Full => lines
            .push("Call with jsr from any state; the window holds the bank on return.".to_string()),
        Span::Select => lines.extend([
            "NOT a switch and NOT callable on its own. The chip must already be".to_string(),
            "armed when this runs, and the window still shows the old bank when it".to_string(),
            format!(
                "returns: bank {} is only pending, and the caller's own next access",
                t.to_bank
            ),
            "to the window commits it. Arming it here or committing it here would".to_string(),
            "do both twice in a transaction that already has them.".to_string(),
        ]),
    }
    if t.commit == Commit::Word {
        lines.push("Returns the commit access's word in d0, zero-extended.".to_string());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why the 68010 alternate shape is not just five reads: the reads-only
    /// plan passes the state machine, and the same reads as straight-line
    /// code fail on the bus at every alignment, because a prefetch always
    /// separates start from valid and valid from select. This is the failure
    /// the address-level check could not see.
    #[test]
    fn reads_alone_cannot_drive_the_alternate_sequence_on_the_bus() {
        for chip in [Chip::C103, Chip::C108] {
            let plan = plan_switch(chip, &SwitchRequest::new("t", 2, SwitchMode::Alternate))
                .expect("the address plan itself passes");
            for pad in 0..=MAX_PAD_BYTES / 2 {
                let ops: Vec<Op> = std::iter::once(Op::Read(plan.addrs[0].0, "arm"))
                    .chain(std::iter::repeat_n(Op::Nop, pad as usize))
                    .chain(plan.addrs[1..].iter().map(|&(a, s)| Op::Read(a, s)))
                    .chain([Op::Rts])
                    .collect();
                let (code, _) = assemble(Cpu::M68010, 0x1_0000, &ops);
                assert!(
                    !proves(chip, &plan, 0x1_0000, &code),
                    "{chip:?}: plain reads drove the alternate sequence with {pad} NOPs"
                );
            }
        }
    }

    /// The source reproduces the block byte for byte: every directive's bytes,
    /// in order, are the block.
    #[test]
    fn source_directives_are_the_block_bytes() {
        for (chip, org) in [(Chip::C103, 0x1_0000), (Chip::C101, 0xC000)] {
            let switches: Vec<SwitchRequest> = [SwitchMode::Direct, SwitchMode::Bitwise]
                .into_iter()
                .enumerate()
                .map(|(i, mode)| SwitchRequest::new(format!("s{i}"), 1, mode))
                .collect();
            let block = place(chip, org, &switches).unwrap();
            let text = source(chip, &block);
            let bytes: Vec<u8> = text
                .lines()
                .filter_map(|l| {
                    let l = l.trim_start();
                    l.strip_prefix(".byte ").or_else(|| l.strip_prefix("fcb "))
                })
                .flat_map(|l| {
                    let data = l.split_whitespace().next().unwrap().to_string();
                    data.split(',')
                        .map(|b| {
                            let b = b.trim_start_matches("0x").trim_start_matches('$');
                            u8::from_str_radix(b, 16).unwrap()
                        })
                        .collect::<Vec<_>>()
                })
                .collect();
            assert_eq!(bytes, block.bytes, "{chip:?}");
        }
    }
}
