//! Symbols from the game's ELF files, so the tools speak in C names.
//!
//! The ELF files are read for their symbol tables, and for DWARF line
//! tables and call frame information when they were built with `-g` (see
//! [`crate::lines`]). A symbol labels addresses on the CPUs that run its
//! file's architecture: `game.elf` for an M68k names 68000 addresses and
//! never the sound CPU's. Lines follow the same rule.
//!
//! Three rules decide what an address is called:
//!
//! - **The nearest symbol at or below it**, written `name` or `name+$1A`.
//! - **Only inside the symbol.** A sized symbol (a C function or variable)
//!   covers `size` bytes. An unsized one (an assembly label) runs to the end
//!   of its section, which the next symbol cuts short anyway. An address
//!   past either is left unlabeled rather than blamed on whatever came last.
//! - **The most specific name when several share an address.** Sized beats
//!   unsized, a function or object beats a bare label, global beats local,
//!   and fewer leading underscores win: `$400010` is `vblank_count`, not the
//!   linker's `_bss_start` at the same place.
//!
//! Absolute symbols (`_stack_top = 0x401F00`) can be named in an address
//! argument but never label anything: they are linker constants, not places.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use object::{
    Architecture, BinaryFormat, Object, ObjectSection, ObjectSymbol, SymbolKind, SymbolSection,
};

use crate::lines::{LineTarget, Lines, Loc, Regs};

/// What a symbol is, as far as labeling cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A function (`STT_FUNC`).
    Func,
    /// A variable or table (`STT_OBJECT`).
    Object,
    /// An untyped label in a section, as assembly writes them.
    Label,
    /// A linker constant with no section.
    Absolute,
}

impl Kind {
    /// The kind as the listings write it: `func`, `object`, `label`, `abs`.
    pub fn label(self) -> &'static str {
        match self {
            Kind::Func => "func",
            Kind::Object => "object",
            Kind::Label => "label",
            Kind::Absolute => "abs",
        }
    }
}

/// One symbol.
#[derive(Clone, Debug)]
pub struct Symbol {
    pub name: String,
    pub addr: u32,
    pub size: u32,
    pub kind: Kind,
    pub global: bool,
    /// The source file a local symbol belongs to (the preceding `STT_FILE`).
    pub source: Option<String>,
    /// Index of the ELF file in [`Symbols::files`].
    pub file: usize,
    /// End (exclusive) of the section the symbol is in, bounding an unsized
    /// symbol's reach.
    section_end: Option<u64>,
}

impl Symbol {
    /// Whether `addr` lies inside this symbol.
    fn covers(&self, addr: u32) -> bool {
        if addr == self.addr {
            return true;
        }
        if self.size > 0 {
            return u64::from(addr) < u64::from(self.addr) + u64::from(self.size);
        }
        self.section_end.is_some_and(|end| u64::from(addr) < end)
    }

    /// Preference among symbols at one address: smaller is better.
    fn rank(&self) -> (bool, bool, bool, usize) {
        (
            self.size == 0,
            !matches!(self.kind, Kind::Func | Kind::Object),
            !self.global,
            self.name.chars().take_while(|&c| c == '_').count(),
        )
    }
}

/// One loaded ELF file.
#[derive(Clone, Debug)]
pub struct ElfFile {
    pub path: PathBuf,
    pub arch: Architecture,
    pub little_endian: bool,
    pub symbols: usize,
    /// DWARF line rows read from the file; 0 without `-g`.
    pub line_rows: usize,
    /// Whether the file carries `.debug_frame`, which `where` unwinds with.
    pub frames: bool,
}

/// Every symbol from every ELF file, searchable by address and by name.
#[derive(Clone, Debug, Default)]
pub struct Symbols {
    files: Vec<ElfFile>,
    /// Sorted by address, and within an address from least to most
    /// preferred, so a backward walk meets the best name first.
    syms: Vec<Symbol>,
    by_name: HashMap<String, Vec<usize>>,
    lines: Lines,
}

impl Symbols {
    /// Read the symbol tables of `paths`. Any file that cannot be read or is
    /// not an ELF file is an error naming it.
    pub fn load(paths: &[PathBuf]) -> Result<Self, String> {
        let mut all = Symbols::default();
        for path in paths {
            let data = std::fs::read(path)
                .map_err(|e| format!("reading ELF file {}: {e}", path.display()))?;
            all.add(path, &data)?;
        }
        Ok(all)
    }

    /// Add one ELF file's symbols from its bytes.
    pub fn add(&mut self, path: &Path, data: &[u8]) -> Result<(), String> {
        let shown = path.display();
        let file =
            object::File::parse(data).map_err(|e| format!("{shown} is not an ELF file: {e}"))?;
        if file.format() != BinaryFormat::Elf {
            return Err(format!(
                "{shown} is a {:?} file, not ELF; give the linker's .elf output",
                file.format()
            ));
        }
        let index = self.files.len();
        let mut source: Option<String> = None;
        let mut count = 0;
        for sym in file.symbols() {
            let kind = match (sym.kind(), sym.section()) {
                (SymbolKind::File, _) => {
                    source = sym.name().ok().map(str::to_string);
                    continue;
                }
                (SymbolKind::Section, _) => continue,
                (_, SymbolSection::Absolute) => Kind::Absolute,
                (_, SymbolSection::Section(_)) => match sym.kind() {
                    SymbolKind::Text => Kind::Func,
                    SymbolKind::Data => Kind::Object,
                    _ => Kind::Label,
                },
                _ => continue,
            };
            let Ok(name) = sym.name() else { continue };
            // `.L` names are the assembler's local labels and say nothing.
            if name.is_empty() || name.starts_with(".L") {
                continue;
            }
            let Ok(addr) = u32::try_from(sym.address()) else {
                continue;
            };
            let section_end = sym
                .section()
                .index()
                .and_then(|i| file.section_by_index(i).ok())
                .map(|s| s.address() + s.size());
            self.syms.push(Symbol {
                name: name.to_string(),
                addr,
                size: u32::try_from(sym.size()).unwrap_or(u32::MAX),
                kind,
                global: sym.is_global(),
                source: if sym.is_global() {
                    None
                } else {
                    source.clone()
                },
                file: index,
                section_end,
            });
            count += 1;
        }
        self.lines.add(index, path, &file)?;
        let (line_rows, frames) = self.lines.summary(index);
        self.files.push(ElfFile {
            path: path.to_path_buf(),
            arch: file.architecture(),
            little_endian: file.is_little_endian(),
            symbols: count,
            line_rows,
            frames,
        });
        self.reindex();
        Ok(())
    }

    /// The DWARF lines and frames, for formatting.
    pub fn lines(&self) -> &Lines {
        &self.lines
    }

    /// The source line of code address `addr` on a CPU.
    pub fn line_at(&self, cpu: usize, cpu_name: &str, addr: u32) -> Option<Loc> {
        self.lines
            .locate(addr, |elf| self.applies(elf, cpu, cpu_name))
    }

    /// Resolve a `file:line` argument on a CPU; `Ok(None)` when `spec` is
    /// not of that shape.
    pub fn line_target(
        &self,
        cpu: usize,
        cpu_name: &str,
        spec: &str,
    ) -> Result<Option<LineTarget>, String> {
        self.lines
            .resolve(spec, |elf| self.applies(elf, cpu, cpu_name))
    }

    /// Unwind one frame on a CPU; see [`Lines::unwind`].
    pub fn unwind(
        &self,
        cpu: usize,
        cpu_name: &str,
        pc: u32,
        regs: &Regs,
        read: impl FnMut(u32) -> Option<u32>,
    ) -> Result<(Regs, u16), String> {
        self.lines
            .unwind(pc, regs, |elf| self.applies(elf, cpu, cpu_name), read)
    }

    /// The name of the symbol containing `addr`, without an offset: the
    /// function a backtrace frame is in.
    pub fn function_at(&self, cpu: usize, cpu_name: &str, addr: u32) -> Option<&str> {
        self.containing(cpu, cpu_name, addr)
            .map(|s| s.name.as_str())
    }

    fn reindex(&mut self) {
        self.syms.sort_by(|a, b| {
            a.addr
                .cmp(&b.addr)
                .then_with(|| b.rank().cmp(&a.rank()))
                .then_with(|| b.name.cmp(&a.name))
        });
        self.by_name.clear();
        for (i, s) in self.syms.iter().enumerate() {
            self.by_name.entry(s.name.clone()).or_default().push(i);
        }
    }

    pub fn files(&self) -> &[ElfFile] {
        &self.files
    }

    /// Every symbol from every file, sorted by address.
    pub fn all(&self) -> &[Symbol] {
        &self.syms
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Whether `file`'s symbols name addresses on CPU `cpu`, called
    /// `cpu_name` on the debug bus. Matched by architecture; a file whose
    /// architecture is not in the table names CPU 0 only, the main CPU on
    /// every board here.
    pub fn applies(&self, file: usize, cpu: usize, cpu_name: &str) -> bool {
        let Some(f) = self.files.get(file) else {
            return false;
        };
        match arch_cpu_names(f.arch) {
            Some(names) => names.iter().any(|n| cpu_name.contains(n)),
            None => cpu == 0,
        }
    }

    /// The name of `addr` on a CPU, as `name` or `name+$off`.
    pub fn label(&self, cpu: usize, cpu_name: &str, addr: u32) -> Option<String> {
        let s = self.containing(cpu, cpu_name, addr)?;
        let off = addr - s.addr;
        Some(if off == 0 {
            s.name.clone()
        } else {
            format!("{}+${off:X}", s.name)
        })
    }

    /// The symbol that starts exactly at `addr`, if one does.
    pub fn starting_at(&self, cpu: usize, cpu_name: &str, addr: u32) -> Option<&Symbol> {
        self.containing(cpu, cpu_name, addr)
            .filter(|s| s.addr == addr)
    }

    fn containing(&self, cpu: usize, cpu_name: &str, addr: u32) -> Option<&Symbol> {
        let end = self.syms.partition_point(|s| s.addr <= addr);
        let best = self.syms[..end]
            .iter()
            .rev()
            .find(|s| s.kind != Kind::Absolute && self.applies(s.file, cpu, cpu_name))?;
        best.covers(addr).then_some(best)
    }

    /// Resolve an address expression: `name`, `name+off` or `name-off`. The
    /// offset is hex with `0x` or `$`, or a single digit, which reads the
    /// same in either base; longer bare digits are refused as ambiguous, by
    /// the same rule as every other number.
    pub fn resolve(&self, cpu: usize, cpu_name: &str, expr: &str) -> Result<u32, String> {
        let expr = expr.trim();
        let (name, off) = match expr.find(['+', '-']) {
            Some(i) => {
                let (n, rest) = expr.split_at(i);
                let off = parse_offset(&rest[1..], expr)?;
                (n.trim(), if rest.starts_with('-') { -off } else { off })
            }
            None => (expr, 0),
        };
        let sym = self.find(cpu, cpu_name, name)?;
        let addr = i64::from(sym.addr) + off;
        u32::try_from(addr).map_err(|_| format!("{expr} is outside the 32-bit address space"))
    }

    /// Resolve an address written as text, the rule every tool shares: a
    /// `file:line` is the lowest address the line starts at, and text that
    /// starts like a name (a letter, `_` or `.`) is a symbol expression for
    /// [`Symbols::resolve`]. `Ok(None)` when it is neither, so the caller
    /// applies the rule for numbers ([`crate::number::hex_string`] for
    /// text).
    pub fn address(&self, cpu: usize, cpu_name: &str, text: &str) -> Result<Option<u32>, String> {
        let t = text.trim();
        if let Some(target) = self.line_target(cpu, cpu_name, t)? {
            return Ok(Some(target.addrs[0]));
        }
        if !t.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_' || c == '.') {
            return Ok(None);
        }
        self.resolve(cpu, cpu_name, t).map(Some).map_err(|e| {
            // "FF" reads as a name; say how to write it as a number.
            if t.chars().all(|c| c.is_ascii_hexdigit()) {
                format!("{e}; for the hex number write \"0x{t}\"")
            } else {
                e
            }
        })
    }

    /// The symbol called `name` on a CPU. A name defined more than once is
    /// resolved to its one global definition, or refused with the
    /// candidates listed.
    pub fn find(&self, cpu: usize, cpu_name: &str, name: &str) -> Result<&Symbol, String> {
        if self.files.is_empty() {
            return Err(format!(
                "{name:?} looks like a symbol, but no ELF files are loaded: load the game's \
                 ELF (elf [...] on open, or --elf / m.load_elf in a script), or give the \
                 address as a number"
            ));
        }
        let all: Vec<&Symbol> = self
            .by_name
            .get(name)
            .map(|v| v.iter().map(|&i| &self.syms[i]).collect())
            .unwrap_or_default();
        let here: Vec<&Symbol> = all
            .iter()
            .copied()
            .filter(|s| self.applies(s.file, cpu, cpu_name))
            .collect();
        if here.is_empty() {
            if all.is_empty() {
                let near = self.suggest(name);
                return Err(if near.is_empty() {
                    format!("no symbol {name:?}; symbols lists them")
                } else {
                    format!("no symbol {name:?}; did you mean {}?", near.join(", "))
                });
            }
            return Err(format!(
                "{name:?} is defined, but not for cpu {cpu} ({cpu_name}): its ELF file is \
                 for another architecture"
            ));
        }
        if here.iter().all(|s| s.addr == here[0].addr) {
            return Ok(here[0]);
        }
        let globals: Vec<&&Symbol> = here.iter().filter(|s| s.global).collect();
        if let [only] = globals.as_slice() {
            return Ok(only);
        }
        let list: Vec<String> = here.iter().map(|s| self.describe_short(s)).collect();
        Err(format!(
            "{name:?} is defined {} times: {}; give the address instead",
            here.len(),
            list.join(", ")
        ))
    }

    /// Up to five names containing `name`, for a "did you mean".
    fn suggest(&self, name: &str) -> Vec<String> {
        let lower = name.to_ascii_lowercase();
        let mut out: Vec<String> = self
            .by_name
            .keys()
            .filter(|k| k.to_ascii_lowercase().contains(&lower))
            .cloned()
            .collect();
        out.sort();
        out.truncate(5);
        out
    }

    fn describe_short(&self, s: &Symbol) -> String {
        let file = self.files[s.file]
            .path
            .file_name()
            .map_or_else(String::new, |f| f.to_string_lossy().into_owned());
        match &s.source {
            Some(src) => format!("${:06X} in {src} ({file})", s.addr),
            None => format!("${:06X} ({file})", s.addr),
        }
    }

    /// The symbols whose name contains `filter` (case-insensitive), sorted
    /// by address, one line each, at most `max`. The second value is how
    /// many matched in all.
    pub fn listing(&self, filter: &str, max: usize) -> (String, usize) {
        let lower = filter.to_ascii_lowercase();
        let matched: Vec<&Symbol> = self
            .syms
            .iter()
            .filter(|s| lower.is_empty() || s.name.to_ascii_lowercase().contains(&lower))
            .collect();
        let mut out = String::new();
        for s in matched.iter().take(max) {
            let file = self.files[s.file]
                .path
                .file_name()
                .map_or_else(String::new, |f| f.to_string_lossy().into_owned());
            let scope = match (&s.source, s.global) {
                (_, true) => "global".to_string(),
                (Some(src), false) => format!("local to {src}"),
                (None, false) => "local".to_string(),
            };
            let _ = writeln!(
                out,
                "${:06X}  {:>6}  {:<6}  {}  ({scope}, {file})",
                s.addr,
                s.size,
                s.kind.label(),
                s.name
            );
        }
        (out, matched.len())
    }

    /// Whether `file` stores multi-byte values little-endian.
    pub fn little_endian(&self, file: usize) -> bool {
        self.files.get(file).is_some_and(|f| f.little_endian)
    }
}

/// The debug-bus CPU name fragments an ELF architecture runs on.
fn arch_cpu_names(arch: Architecture) -> Option<&'static [&'static str]> {
    match arch {
        Architecture::M68k => Some(&["68000", "68010"]),
        Architecture::I386 => Some(&["8088"]),
        _ => None,
    }
}

fn parse_offset(s: &str, expr: &str) -> Result<i64, String> {
    let t = s.trim();
    let hex = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .or_else(|| t.strip_prefix('$'));
    let v = match hex {
        Some(d) if !d.is_empty() => u32::from_str_radix(d, 16).ok(),
        Some(_) => None,
        None if t.len() == 1 && t.as_bytes()[0].is_ascii_digit() => t.parse().ok(),
        None if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) => {
            return Err(format!(
                "the offset in {expr:?} is ambiguous: write +0x{t} (or +${t}) for hex; bare \
                 digits are only accepted for 0 to 9, which read the same in both bases"
            ));
        }
        None => None,
    };
    v.map(i64::from)
        .ok_or_else(|| format!("the offset in {expr:?} is not a number: write it as +0x1A or +$1A"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_elf::{Sym, build};

    const M68K: &str = "M68010";

    /// The layout of Skyhook's game.elf, reduced: code at $10000, work RAM
    /// at $400010, and the linker's markers sharing addresses with C
    /// variables.
    fn skyhook_like() -> Symbols {
        let elf = build(&[
            Sym::label("_reset", 0x100A0, 1, true),
            Sym::label("halt", 0x100F0, 1, false),
            Sym::label("_vblank", 0x100FC, 1, true),
            Sym::func("main", 0x10120, 0x654, 1),
            Sym::object("level_base", 0x10774, 6, 1, false),
            Sym::label("_bss_start", 0x400010, 2, true),
            Sym::object("vblank_count", 0x400010, 2, 2, true),
            Sym::object("prev_v", 0x400012, 1, 2, false),
            Sym::label("_bss_end", 0x400014, 2, true),
            Sym::abs("_stack_top", 0x401F00),
        ]);
        let mut s = Symbols::default();
        s.add(Path::new("game.elf"), &elf).unwrap();
        s
    }

    #[test]
    fn reads_names_kinds_scope_and_source_file() {
        let s = skyhook_like();
        assert_eq!(s.files()[0].arch, Architecture::M68k);
        assert!(!s.little_endian(0));
        let v = s.find(0, M68K, "prev_v").unwrap();
        assert_eq!(
            (v.addr, v.size, v.kind, v.global),
            (0x400012, 1, Kind::Object, false)
        );
        assert_eq!(v.source.as_deref(), Some("main.c"));
        assert_eq!(s.find(0, M68K, "main").unwrap().kind, Kind::Func);
    }

    #[test]
    fn labels_are_name_plus_offset_inside_the_symbol() {
        let s = skyhook_like();
        assert_eq!(s.label(0, M68K, 0x10120).as_deref(), Some("main"));
        assert_eq!(s.label(0, M68K, 0x1013A).as_deref(), Some("main+$1A"));
        assert_eq!(s.label(0, M68K, 0x10104).as_deref(), Some("_vblank+$8"));
        assert_eq!(s.label(0, M68K, 0x10779).as_deref(), Some("level_base+$5"));
    }

    #[test]
    fn past_a_sized_symbol_or_its_section_is_unlabeled() {
        let s = skyhook_like();
        // level_base is 6 bytes from $10774.
        assert_eq!(s.label(0, M68K, 0x1077A), None);
        // The .bss section ends at $400020.
        assert_eq!(s.label(0, M68K, 0x400018).as_deref(), Some("_bss_end+$4"));
        assert_eq!(s.label(0, M68K, 0x400020), None);
        // Absolute symbols never label: the stack top is not a place.
        assert_eq!(s.label(0, M68K, 0x401F00), None);
    }

    #[test]
    fn a_c_variable_wins_over_the_linker_marker_at_its_address() {
        let s = skyhook_like();
        assert_eq!(s.label(0, M68K, 0x400010).as_deref(), Some("vblank_count"));
        assert_eq!(
            s.label(0, M68K, 0x400011).as_deref(),
            Some("vblank_count+$1")
        );
    }

    #[test]
    fn symbols_only_label_cpus_of_their_architecture() {
        let s = skyhook_like();
        assert_eq!(s.label(1, "M6502", 0x10120), None);
        let err = s.resolve(1, "M6502", "main").unwrap_err();
        assert!(err.contains("another architecture"), "{err}");
    }

    #[test]
    fn resolves_names_offsets_and_absolute_symbols() {
        let s = skyhook_like();
        assert_eq!(s.resolve(0, M68K, "main"), Ok(0x10120));
        assert_eq!(s.resolve(0, M68K, "main+0x1A"), Ok(0x1013A));
        assert_eq!(s.resolve(0, M68K, "main + $1a"), Ok(0x1013A));
        assert_eq!(s.resolve(0, M68K, "vblank_count+1"), Ok(0x400011));
        assert_eq!(s.resolve(0, M68K, "main-2"), Ok(0x1011E));
        assert_eq!(s.resolve(0, M68K, "_stack_top"), Ok(0x401F00));
    }

    #[test]
    fn a_multi_digit_bare_offset_is_ambiguous() {
        let s = skyhook_like();
        let err = s.resolve(0, M68K, "main+16").unwrap_err();
        assert!(err.contains("ambiguous") && err.contains("+0x16"), "{err}");
    }

    #[test]
    fn an_unknown_name_suggests_near_ones() {
        let s = skyhook_like();
        let err = s.resolve(0, M68K, "vblank").unwrap_err();
        assert!(
            err.contains("_vblank") && err.contains("vblank_count"),
            "{err}"
        );
    }

    #[test]
    fn a_name_in_two_files_needs_one_global_or_an_address() {
        let mut s = Symbols::default();
        let a = build(&[Sym::label("start", 0x100, 1, false)]);
        let b = build(&[Sym::label("start", 0x10100, 1, false)]);
        s.add(Path::new("bios.elf"), &a).unwrap();
        s.add(Path::new("game.elf"), &b).unwrap();
        let err = s.resolve(0, M68K, "start").unwrap_err();
        assert!(err.contains("2 times") && err.contains("bios.elf"), "{err}");

        let c = build(&[Sym::label("start", 0x20000, 1, true)]);
        s.add(Path::new("other.elf"), &c).unwrap();
        assert_eq!(s.resolve(0, M68K, "start"), Ok(0x20000));
    }

    #[test]
    fn without_elf_files_a_name_says_how_to_load_them() {
        let err = Symbols::default().resolve(0, M68K, "main").unwrap_err();
        assert!(err.contains("no ELF files"), "{err}");
    }

    #[test]
    fn a_file_that_is_not_elf_is_refused() {
        let mut s = Symbols::default();
        let err = s.add(Path::new("game.bin"), &[0u8; 64]).unwrap_err();
        assert!(err.contains("game.bin"), "{err}");
    }

    #[test]
    fn listing_filters_and_caps() {
        let s = skyhook_like();
        let (text, n) = s.listing("VBLANK", 10);
        assert_eq!(n, 2);
        assert!(
            text.contains("_vblank") && text.contains("vblank_count"),
            "{text}"
        );
        let (text, n) = s.listing("", 3);
        assert_eq!(n, 10);
        assert_eq!(text.lines().count(), 3);
    }
}
