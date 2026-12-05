//! A minimal ELF32 big-endian M68k executable with a chosen symbol table,
//! for tests that need symbols without a cross compiler.
//!
//! Sections: 1 is `.text` at $10000 ($800 bytes), 2 is `.bss` at $400010
//! ($10 bytes), both `NOBITS` so the file carries no contents. Every local
//! symbol follows one `STT_FILE` symbol named `main.c`, as gcc emits them.

#![allow(dead_code)]

const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const SHT_NOBITS: u32 = 8;
const SHN_ABS: u16 = 0xFFF1;
const STT_NOTYPE: u8 = 0;
const STT_OBJECT: u8 = 1;
const STT_FUNC: u8 = 2;
const STT_FILE: u8 = 4;

/// One symbol to write.
pub struct Sym {
    pub name: &'static str,
    pub value: u32,
    pub size: u32,
    pub kind: u8,
    pub global: bool,
    pub shndx: u16,
}

impl Sym {
    /// An untyped label, as assembly defines one.
    pub fn label(name: &'static str, value: u32, shndx: u16, global: bool) -> Self {
        Self {
            name,
            value,
            size: 0,
            kind: STT_NOTYPE,
            global,
            shndx,
        }
    }

    /// A global C function.
    pub fn func(name: &'static str, value: u32, size: u32, shndx: u16) -> Self {
        Self {
            name,
            value,
            size,
            kind: STT_FUNC,
            global: true,
            shndx,
        }
    }

    /// A C variable or table.
    pub fn object(name: &'static str, value: u32, size: u32, shndx: u16, global: bool) -> Self {
        Self {
            name,
            value,
            size,
            kind: STT_OBJECT,
            global,
            shndx,
        }
    }

    /// A linker constant.
    pub fn abs(name: &'static str, value: u32) -> Self {
        Self {
            name,
            value,
            size: 0,
            kind: STT_NOTYPE,
            global: true,
            shndx: SHN_ABS,
        }
    }
}

struct Strings(Vec<u8>);

impl Strings {
    fn new() -> Self {
        Self(vec![0])
    }

    fn add(&mut self, s: &str) -> u32 {
        let at = self.0.len() as u32;
        self.0.extend_from_slice(s.as_bytes());
        self.0.push(0);
        at
    }
}

/// The bytes of an executable carrying `syms`.
pub fn build(syms: &[Sym]) -> Vec<u8> {
    let mut strtab = Strings::new();
    let mut symtab: Vec<u8> = vec![0; 16];
    let mut put = |name: u32, value: u32, size: u32, info: u8, shndx: u16| {
        symtab.extend_from_slice(&name.to_be_bytes());
        symtab.extend_from_slice(&value.to_be_bytes());
        symtab.extend_from_slice(&size.to_be_bytes());
        symtab.push(info);
        symtab.push(0);
        symtab.extend_from_slice(&shndx.to_be_bytes());
    };
    let file = strtab.add("main.c");
    put(file, 0, 0, STT_FILE, SHN_ABS);
    let mut count = 2u32;
    for s in syms.iter().filter(|s| !s.global) {
        put(strtab.add(s.name), s.value, s.size, s.kind, s.shndx);
        count += 1;
    }
    let first_global = count;
    for s in syms.iter().filter(|s| s.global) {
        put(
            strtab.add(s.name),
            s.value,
            s.size,
            (1 << 4) | s.kind,
            s.shndx,
        );
    }

    let mut shstrtab = Strings::new();
    let n_text = shstrtab.add(".text");
    let n_bss = shstrtab.add(".bss");
    let n_symtab = shstrtab.add(".symtab");
    let n_strtab = shstrtab.add(".strtab");
    let n_shstrtab = shstrtab.add(".shstrtab");

    let symtab_off = 52u32;
    let strtab_off = symtab_off + symtab.len() as u32;
    let shstrtab_off = strtab_off + strtab.0.len() as u32;
    let shoff = (shstrtab_off + shstrtab.0.len() as u32).next_multiple_of(4);
    let shnum = 6u16;

    let mut out = Vec::new();
    out.extend_from_slice(&[0x7F, b'E', b'L', b'F', 1, 2, 1, 0]);
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(&2u16.to_be_bytes()); // ET_EXEC
    out.extend_from_slice(&4u16.to_be_bytes()); // EM_68K
    out.extend_from_slice(&1u32.to_be_bytes()); // EV_CURRENT
    out.extend_from_slice(&0x100A0u32.to_be_bytes()); // entry
    out.extend_from_slice(&0u32.to_be_bytes()); // no program headers
    out.extend_from_slice(&shoff.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes()); // flags
    out.extend_from_slice(&52u16.to_be_bytes());
    out.extend_from_slice(&32u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&40u16.to_be_bytes());
    out.extend_from_slice(&shnum.to_be_bytes());
    out.extend_from_slice(&(shnum - 1).to_be_bytes()); // .shstrtab
    assert_eq!(out.len(), 52);
    out.extend_from_slice(&symtab);
    out.extend_from_slice(&strtab.0);
    out.extend_from_slice(&shstrtab.0);
    out.resize(shoff as usize, 0);

    let mut header = |name: u32,
                      kind: u32,
                      addr: u32,
                      off: u32,
                      size: u32,
                      link: u32,
                      info: u32,
                      entsize: u32| {
        for v in [name, kind, 0, addr, off, size, link, info, 1, entsize] {
            out.extend_from_slice(&v.to_be_bytes());
        }
    };
    header(0, 0, 0, 0, 0, 0, 0, 0);
    header(n_text, SHT_NOBITS, 0x10000, 0, 0x800, 0, 0, 0);
    header(n_bss, SHT_NOBITS, 0x400010, 0, 0x10, 0, 0, 0);
    header(
        n_symtab,
        SHT_SYMTAB,
        0,
        symtab_off,
        symtab.len() as u32,
        4,
        first_global,
        16,
    );
    header(
        n_strtab,
        SHT_STRTAB,
        0,
        strtab_off,
        strtab.0.len() as u32,
        0,
        0,
        0,
    );
    header(
        n_shstrtab,
        SHT_STRTAB,
        0,
        shstrtab_off,
        shstrtab.0.len() as u32,
        0,
        0,
        0,
    );
    out
}

/// Write `syms` as an ELF file under the system temp directory, named for
/// the test so parallel tests do not collide, and return its path.
pub fn write_temp(test: &str, syms: &[Sym]) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("phosphor-mcp-{}-{test}.elf", std::process::id()));
    std::fs::write(&path, build(syms)).expect("writing the test ELF file");
    path
}
