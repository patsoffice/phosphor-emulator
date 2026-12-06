| Startup for the line-table fixture: reset vectors at $0, then a call to
| main with every interrupt masked. No CFI, so a backtrace ends here.

    .section .vectors,"a"
    .long 0x00401F00            | SSP: top of System 1 work RAM, less a margin
    .long _start                | PC

    .text
    .global _start
_start:
    move.w #0x2700,%sr
    jsr main
park:
    bra park
