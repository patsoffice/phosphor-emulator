//! `#[derive(BusDebug)]` on generic structs: a wrapper over a CPU type and a
//! board type, as `System1<C>` will be, compared with a concrete twin written
//! out by hand.
//!
//! Each annotated field whose type names a parameter is bounded by what its
//! attribute needs, and nothing else is, so a parameter carried only as a
//! marker needs no debug traits at all.

use std::marker::PhantomData;

use phosphor_core::core::debug::{BusDebug, DebugCpu, DebugRegister, Debuggable};
use phosphor_core::cpu::disasm::DisassembledInstruction;
use phosphor_core::device::Device;
use phosphor_macros::{BusDebug, Saveable};

/// A CPU whose only register is a tag, so a test can tell which one it reached.
struct TagCpu {
    tag: u64,
}

impl Debuggable for TagCpu {
    fn debug_registers(&self) -> Vec<DebugRegister> {
        vec![DebugRegister {
            name: "TAG",
            value: self.tag,
            width: 16,
        }]
    }
}

impl DebugCpu for TagCpu {
    fn debug_pc(&self) -> u32 {
        0
    }
    fn debug_at_instruction_boundary(&self) -> bool {
        true
    }
    fn debug_disassemble(&self, _addr: u32, _bytes: &[u8]) -> DisassembledInstruction {
        DisassembledInstruction {
            mnemonic: "NOP",
            operands: String::new(),
            byte_len: 1,
            bytes: [0; 10],
            target_addr: None,
        }
    }
}

/// A device that remembers the last register write it took.
#[derive(Saveable, Default)]
struct Latch {
    last: u16,
}

impl Debuggable for Latch {
    fn debug_registers(&self) -> Vec<DebugRegister> {
        vec![DebugRegister {
            name: "LAST",
            value: u64::from(self.last),
            width: 16,
        }]
    }
}

impl Device for Latch {
    fn name(&self) -> &'static str {
        "Latch"
    }
    fn reset(&mut self) {
        self.last = 0xFFFF;
    }
    fn write(&mut self, offset: u16, data: u8) {
        self.last = (offset << 8) | u16::from(data);
    }
}

/// A game marker with no debug traits.
struct Marble;

// -- Generic --------------------------------------------------------------------

/// A board generic over its sound CPU and its device type, with an array of
/// devices so the element type is what gets bounded.
#[derive(BusDebug)]
struct Board<S, D> {
    #[debug_cpu("Sound", read = "sound_read", write = "sound_write", index = 1)]
    sound: S,
    #[debug_device("Latch")]
    latches: [D; 2],
    last_write: Option<(u16, u8)>,
}

impl<S, D> Board<S, D> {
    fn sound_read(&self, addr: u16) -> Option<u8> {
        Some((addr as u8) ^ 0x5A)
    }
    fn sound_write(&mut self, addr: u16, data: u8) {
        self.last_write = Some((addr, data));
    }
}

/// The system wrapper: a CPU of its own, a nested board, and a marker. CPU 0
/// has no memory access of its own, so it routes through the board.
#[derive(BusDebug)]
struct System<C, B, G> {
    #[debug_cpu("Main")]
    cpu: C,
    #[debug_bus]
    board: B,
    game: PhantomData<G>,
}

type Generic = System<TagCpu, Board<TagCpu, Latch>, Marble>;

fn generic() -> Generic {
    System {
        cpu: TagCpu { tag: 10 },
        board: Board {
            sound: TagCpu { tag: 11 },
            latches: [Latch::default(), Latch::default()],
            last_write: None,
        },
        game: PhantomData,
    }
}

// -- Concrete twin ----------------------------------------------------------------

#[derive(BusDebug)]
struct ConcreteBoard {
    #[debug_cpu("Sound", read = "sound_read", write = "sound_write", index = 1)]
    sound: TagCpu,
    #[debug_device("Latch")]
    latches: [Latch; 2],
    last_write: Option<(u16, u8)>,
}

impl ConcreteBoard {
    fn sound_read(&self, addr: u16) -> Option<u8> {
        Some((addr as u8) ^ 0x5A)
    }
    fn sound_write(&mut self, addr: u16, data: u8) {
        self.last_write = Some((addr, data));
    }
}

#[derive(BusDebug)]
struct ConcreteSystem {
    #[debug_cpu("Main")]
    cpu: TagCpu,
    #[debug_bus]
    board: ConcreteBoard,
}

fn concrete() -> ConcreteSystem {
    ConcreteSystem {
        cpu: TagCpu { tag: 10 },
        board: ConcreteBoard {
            sound: TagCpu { tag: 11 },
            latches: [Latch::default(), Latch::default()],
            last_write: None,
        },
    }
}

fn devices(bus: &dyn BusDebug) -> Vec<String> {
    bus.devices()
        .into_iter()
        .map(|(n, _)| n.to_string())
        .collect()
}

fn cpus(bus: &dyn BusDebug) -> Vec<(String, u64)> {
    bus.cpus()
        .into_iter()
        .map(|(n, c)| (n.to_string(), c.debug_registers()[0].value))
        .collect()
}

#[test]
fn a_generic_wrapper_lists_devices_and_cpus_like_its_twin() {
    let (g, c) = (generic(), concrete());
    assert_eq!(devices(&g), ["Main", "Sound", "Latch 1", "Latch 2"]);
    assert_eq!(devices(&g), devices(&c));
    assert_eq!(cpus(&g), [("Main".into(), 10), ("Sound".into(), 11)]);
    assert_eq!(cpus(&g), cpus(&c));
}

#[test]
fn memory_access_routes_through_the_generic_board_like_its_twin() {
    let (mut g, mut c) = (generic(), concrete());
    for addr in [0x0000, 0x1234, 0xFFFF] {
        assert_eq!(g.read(1, addr), c.read(1, addr), "read at {addr:#x}");
    }
    assert_eq!(g.read(1, 0x10), Some(0x10 ^ 0x5A));
    assert_eq!(g.read(0, 0x10), None, "nothing serves CPU 0's memory");
    g.write(1, 0x4000, 0x77);
    c.write(1, 0x4000, 0x77);
    assert_eq!(g.board.last_write, Some((0x4000, 0x77)));
    assert_eq!(g.board.last_write, c.board.last_write);
}

#[test]
fn device_writes_and_resets_reach_the_same_array_element_as_the_twin() {
    let (mut g, mut c) = (generic(), concrete());
    // Index 3 is "Latch 2": past "Main", then the board's "Sound" and "Latch 1".
    g.write_device_register(3, 0x01, 0x23);
    c.write_device_register(3, 0x01, 0x23);
    assert_eq!(g.board.latches[1].last, 0x0123);
    assert_eq!(g.board.latches[0].last, 0, "the other element untouched");
    assert_eq!(c.board.latches[1].last, 0x0123);

    g.reset_device(2);
    assert_eq!(g.board.latches[0].last, 0xFFFF, "Latch 1 reset");
    assert_eq!(g.board.latches[1].last, 0x0123);
}

#[test]
fn cpu_mut_reaches_the_generic_fields() {
    let mut g = generic();
    let tag = |c: &mut dyn DebugCpu| c.debug_registers()[0].value;
    assert_eq!(g.cpu_mut(0).map(tag), Some(10));
    assert_eq!(g.cpu_mut(1).map(tag), Some(11));
    assert!(g.cpu_mut(2).is_none());
}
