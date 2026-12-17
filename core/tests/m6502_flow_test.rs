use phosphor_core::core::debug::{DebugCpu, FlowKind};
use phosphor_core::cpu::m6502::M6502;

#[test]
fn flow_kind_classifies_calls_and_returns() {
    let cpu = M6502::new();
    let kind = |bytes: &[u8]| cpu.debug_flow_kind(0, bytes);

    assert_eq!(kind(&[0x20, 0x00, 0x10]), FlowKind::Call); // JSR $1000
    assert_eq!(kind(&[0x60]), FlowKind::SubroutineReturn); // RTS
    assert_eq!(kind(&[0x40]), FlowKind::InterruptReturn); // RTI
    // Near misses: jumps transfer control without a call, and BRK vectors
    // through the servicing-interrupt path instead.
    assert_eq!(kind(&[0x4C, 0x00, 0x10]), FlowKind::Other); // JMP abs
    assert_eq!(kind(&[0x6C, 0x00, 0x10]), FlowKind::Other); // JMP ind
    assert_eq!(kind(&[0x10, 0x02]), FlowKind::Other); // BPL
    assert_eq!(kind(&[0x00]), FlowKind::Other); // BRK
    assert_eq!(kind(&[0xA9, 0x42]), FlowKind::Other); // LDA #$42
    assert_eq!(kind(&[]), FlowKind::Other);
}
