/* Vectors at $0 and code from $100 in the System 1 program ROM; .bss in
 * work RAM at $400000. */
MEMORY {
    rom (rx) : ORIGIN = 0, LENGTH = 0x80000
    ram (rw) : ORIGIN = 0x400000, LENGTH = 0x1F00
}
SECTIONS {
    .vectors 0 : { KEEP(*(.vectors)) } > rom
    .text 0x100 : { *(.text*) *(.rodata*) } > rom
    .bss (NOLOAD) : { *(.bss*) *(COMMON) } > ram
}
