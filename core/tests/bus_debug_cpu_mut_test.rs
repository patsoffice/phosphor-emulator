//! `#[derive(BusDebug)]`'s `cpu_mut`: mutable access to a CPU over the same
//! index space `cpus()` uses, which is what a debugger's register write
//! addresses.
//!
//! The order is the one that matters: local `#[debug_cpu]` fields in
//! declaration order, then the nested `#[debug_bus]`'s, with `index = N`
//! leaving it alone (that override keys memory routing, not the list).

use phosphor_core::core::debug::{BusDebug, DebugCpu, DebugRegister, Debuggable};
use phosphor_core::cpu::disasm::DisassembledInstruction;
use phosphor_macros::BusDebug;

/// A CPU whose only register is a tag, so a test can tell which one it
/// reached and whether a write landed.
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
    fn debug_set_register(&mut self, name: &str, value: u64) -> Result<(), String> {
        if !name.eq_ignore_ascii_case("TAG") {
            return Err(format!("no register {name}"));
        }
        self.tag = value;
        Ok(())
    }
}

impl TagCpu {
    fn read(&self, _addr: u16) -> Option<u8> {
        None
    }
    fn write(&mut self, _addr: u16, _data: u8) {}
}

/// The nested board: one CPU of its own, declared with an index override as
/// a sound board under a parent CPU would be.
#[derive(BusDebug)]
struct Board {
    #[debug_cpu("Sound", read = "sound_read", write = "sound_write", index = 2)]
    sound: TagCpu,
}

impl Board {
    fn sound_read(&self, addr: u16) -> Option<u8> {
        self.sound.read(addr)
    }
    fn sound_write(&mut self, addr: u16, data: u8) {
        self.sound.write(addr, data);
    }
}

/// Two local CPUs ahead of the nested board.
#[derive(BusDebug)]
struct System {
    #[debug_cpu("Main", read = "main_read", write = "main_write")]
    main: TagCpu,
    #[debug_cpu("Sub", read = "sub_read", write = "sub_write")]
    sub: TagCpu,
    #[debug_bus]
    board: Board,
}

impl System {
    fn main_read(&self, addr: u16) -> Option<u8> {
        self.main.read(addr)
    }
    fn main_write(&mut self, addr: u16, data: u8) {
        self.main.write(addr, data);
    }
    fn sub_read(&self, addr: u16) -> Option<u8> {
        self.sub.read(addr)
    }
    fn sub_write(&mut self, addr: u16, data: u8) {
        self.sub.write(addr, data);
    }
}

fn system() -> System {
    System {
        main: TagCpu { tag: 10 },
        sub: TagCpu { tag: 11 },
        board: Board {
            sound: TagCpu { tag: 12 },
        },
    }
}

fn tag(cpu: &dyn DebugCpu) -> u64 {
    cpu.debug_registers()[0].value
}

#[test]
fn cpu_mut_follows_cpus_order_through_the_nested_bus() {
    let mut sys = system();
    let listed: Vec<(String, u64)> = sys
        .cpus()
        .into_iter()
        .map(|(name, c)| (name.to_string(), tag(c)))
        .collect();
    assert_eq!(
        listed,
        [
            ("Main".into(), 10),
            ("Sub".into(), 11),
            ("Sound".into(), 12)
        ]
    );
    for (i, (_, expected)) in listed.iter().enumerate() {
        let cpu = sys.cpu_mut(i).expect("every listed CPU is reachable");
        assert_eq!(tag(cpu), *expected, "cpu_mut({i}) matches cpus()[{i}]");
    }
    assert!(sys.cpu_mut(3).is_none(), "past the end is None");
}

#[test]
fn a_write_through_cpu_mut_lands_on_that_cpu() {
    let mut sys = system();
    sys.cpu_mut(2)
        .unwrap()
        .debug_set_register("tag", 99)
        .unwrap();
    assert_eq!(sys.board.sound.tag, 99, "the nested board's CPU took it");
    assert_eq!((sys.main.tag, sys.sub.tag), (10, 11), "and no other did");
}

#[test]
fn a_bus_without_a_nested_board_ends_at_its_own_cpus() {
    let mut board = Board {
        sound: TagCpu { tag: 12 },
    };
    assert_eq!(tag(board.cpu_mut(0).unwrap()), 12);
    assert!(board.cpu_mut(1).is_none());
}
