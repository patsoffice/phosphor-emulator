//! Source lines and call frames from DWARF in the game's ELF files.
//!
//! Two sections are read, when a file has them: the line tables, which map
//! each code address to a file and line, and `.debug_frame`, the call frame
//! information that says where each function keeps its return address, so
//! a stopped program can be unwound into a backtrace. A file built without
//! `-g` has neither, and everything here then answers "unknown" rather than
//! failing: the symbols still name addresses.
//!
//! Three rules decide what a line means:
//!
//! - **An address is on the line of the last row at or below it**, within
//!   its sequence. Past a sequence's end it is on no line.
//! - **A line starts where its block of rows starts.** A loop the compiler
//!   unrolled puts one line in several places; a `file:line` breakpoint is
//!   all of them, each at the first row of its block (a row whose
//!   predecessor is another line), so a continuation row of the same line
//!   does not stop twice.
//! - **A line with no code moves to the next line that has some**, in the
//!   same file, and the caller is told: a comment or a blank line is not
//!   an error, but silently stopping somewhere else would be.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use gimli::{
    BaseAddresses, CfaRule, DebugFrame, EndianSlice, Register, RegisterRule, RunTimeEndian,
    UnwindContext, UnwindSection,
};
use object::{Architecture, Object, ObjectSection};

/// One row of a line table, flattened across every sequence.
#[derive(Clone, Copy, Debug)]
struct Row {
    addr: u32,
    /// Index into [`Lines::files`]; meaningless on an end row.
    file: usize,
    line: u32,
    is_stmt: bool,
    /// The end of a sequence: addresses from here on are on no line until
    /// the next sequence starts.
    end: bool,
    /// Index of the ELF file, as in the symbol table.
    elf: usize,
}

/// A source file a line table names.
#[derive(Clone, Debug)]
pub struct SourceFile {
    /// The name as the line table records it, with `./` dropped: `main.c`,
    /// `src/level.c`. This is what output shows and what a `file:line`
    /// argument is matched against first.
    pub display: String,
    /// Where to read it: the name joined to its directory and compilation
    /// directory, a relative result taken from the ELF file's directory.
    pub path: PathBuf,
    elf: usize,
}

/// One ELF file's call frame information, kept as bytes and parsed on use.
#[derive(Clone, Debug)]
struct Frames {
    elf: usize,
    data: Vec<u8>,
    little_endian: bool,
    arch: Architecture,
}

/// A place in the source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Loc {
    pub file: usize,
    pub line: u32,
}

/// Where a `file:line` argument lands.
#[derive(Clone, Debug)]
pub struct LineTarget {
    pub file: usize,
    /// The line asked for.
    pub asked: u32,
    /// The line used: `asked`, or the next line with code after it.
    pub line: u32,
    /// Every address the line starts at, lowest first.
    pub addrs: Vec<u32>,
}

/// One step of an unwind: the caller's registers by DWARF number.
pub type Regs = HashMap<u16, u32>;

/// Line tables and call frame information from every ELF file.
#[derive(Clone, Debug, Default)]
pub struct Lines {
    files: Vec<SourceFile>,
    /// Sorted by address; at one address an end row comes before the start
    /// of the next sequence.
    rows: Vec<Row>,
    frames: Vec<Frames>,
    /// Source text by file index, read on first use. `None` when the file
    /// cannot be read (moved, or built on another machine).
    text: RefCell<HashMap<usize, Option<Vec<String>>>>,
}

impl Lines {
    /// Read the line tables and call frame information of one ELF file,
    /// already parsed by `object`. A file with neither adds nothing. A
    /// malformed table is an error naming the file.
    pub fn add(&mut self, elf: usize, path: &Path, file: &object::File<'_>) -> Result<(), String> {
        let shown = path.display();
        let endian = if file.is_little_endian() {
            RunTimeEndian::Little
        } else {
            RunTimeEndian::Big
        };
        let section = |name: &str| -> &[u8] {
            file.section_by_name(name)
                .and_then(|s| s.data().ok())
                .unwrap_or(&[])
        };
        let base = path.parent().unwrap_or(Path::new("."));
        let dwarf = gimli::Dwarf::load(|id| -> Result<_, gimli::Error> {
            Ok(EndianSlice::new(section(id.name()), endian))
        })
        .map_err(|e| format!("{shown}: reading DWARF: {e}"))?;

        let mut interned: HashMap<PathBuf, usize> = HashMap::new();
        let mut units = dwarf.units();
        while let Some(header) = units
            .next()
            .map_err(|e| format!("{shown}: reading DWARF units: {e}"))?
        {
            let unit = dwarf
                .unit(header)
                .map_err(|e| format!("{shown}: reading a DWARF unit: {e}"))?;
            let Some(program) = unit.line_program.clone() else {
                continue;
            };
            let comp_dir = unit
                .comp_dir
                .map(|d| PathBuf::from(d.to_string_lossy().into_owned()))
                .unwrap_or_default();
            let mut rows = program.rows();
            while let Some((header, row)) = rows
                .next_row()
                .map_err(|e| format!("{shown}: reading a line table: {e}"))?
            {
                let Ok(addr) = u32::try_from(row.address()) else {
                    continue;
                };
                if row.end_sequence() {
                    self.rows.push(Row {
                        addr,
                        file: 0,
                        line: 0,
                        is_stmt: false,
                        end: true,
                        elf,
                    });
                    continue;
                }
                let Some(entry) = row.file(header) else {
                    continue;
                };
                let name = dwarf
                    .attr_string(&unit, entry.path_name())
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let dir = entry
                    .directory(header)
                    .and_then(|d| dwarf.attr_string(&unit, d).ok())
                    .map(|s| PathBuf::from(s.to_string_lossy().into_owned()))
                    .unwrap_or_default();
                let full = comp_dir.join(&dir).join(&name);
                let full = if full.is_absolute() {
                    full
                } else {
                    base.join(full)
                };
                let full = tidy(&full);
                let index = *interned.entry(full.clone()).or_insert_with(|| {
                    self.files.push(SourceFile {
                        display: tidy(Path::new(&name)).display().to_string(),
                        path: full,
                        elf,
                    });
                    self.files.len() - 1
                });
                self.rows.push(Row {
                    addr,
                    file: index,
                    // Line 0 is "no line" (compiler-generated code).
                    line: row
                        .line()
                        .map_or(0, |l| u32::try_from(l.get()).unwrap_or(0)),
                    is_stmt: row.is_stmt(),
                    end: false,
                    elf,
                });
            }
        }
        self.rows.sort_by_key(|r| (r.addr, !r.end));

        let frame = section(".debug_frame");
        if !frame.is_empty() {
            self.frames.push(Frames {
                elf,
                data: frame.to_vec(),
                little_endian: file.is_little_endian(),
                arch: file.architecture(),
            });
        }
        Ok(())
    }

    /// How many line rows and whether call frame information came from
    /// `elf`, for `status`.
    pub fn summary(&self, elf: usize) -> (usize, bool) {
        let rows = self.rows.iter().filter(|r| r.elf == elf && !r.end).count();
        (rows, self.frames.iter().any(|f| f.elf == elf))
    }

    pub fn has_lines(&self) -> bool {
        !self.rows.is_empty()
    }

    pub fn file(&self, index: usize) -> &SourceFile {
        &self.files[index]
    }

    /// The line `addr` is on, among rows from ELF files `applies` accepts.
    pub fn locate(&self, addr: u32, applies: impl Fn(usize) -> bool) -> Option<Loc> {
        let end = self.rows.partition_point(|r| r.addr <= addr);
        let row = self.rows[..end].iter().rev().find(|r| applies(r.elf))?;
        (!row.end && row.line != 0).then_some(Loc {
            file: row.file,
            line: row.line,
        })
    }

    /// One line of a source file, without its newline, if the file can be
    /// read and is long enough.
    pub fn source_line(&self, file: usize, line: u32) -> Option<String> {
        let mut cache = self.text.borrow_mut();
        let text = cache.entry(file).or_insert_with(|| {
            std::fs::read_to_string(&self.files[file].path)
                .ok()
                .map(|t| t.lines().map(str::to_string).collect())
        });
        text.as_ref()?
            .get(usize::try_from(line).ok()?.checked_sub(1)?)
            .cloned()
    }

    /// Resolve `spec`, a `file:line` argument, against files from ELF files
    /// `applies` accepts. `Ok(None)` means `spec` is not of that shape, so
    /// the caller can try it as a symbol.
    pub fn resolve(
        &self,
        spec: &str,
        applies: impl Fn(usize) -> bool,
    ) -> Result<Option<LineTarget>, String> {
        let Some((name, line)) = split_file_line(spec) else {
            return Ok(None);
        };
        let Ok(asked) = line.parse::<u32>() else {
            return Err(format!("the line in {spec:?} is not a number"));
        };
        if !self.has_lines() {
            return Err(format!(
                "{spec:?} is a file:line, but no line tables are loaded: build the game with -g \
                 (objcopy drops the debug sections, so the binary does not change) and give \
                 its ELF file to open"
            ));
        }
        let file = self.match_file(name, &applies)?;
        // Block starts by line, for this file.
        let mut starts: Vec<(u32, u32)> = Vec::new();
        for (i, r) in self.rows.iter().enumerate() {
            if r.end || r.file != file || r.line == 0 || !r.is_stmt {
                continue;
            }
            let continues = i > 0 && {
                let p = &self.rows[i - 1];
                !p.end && p.file == r.file && p.line == r.line
            };
            if !continues {
                starts.push((r.line, r.addr));
            }
        }
        let display = &self.files[file].display;
        let Some(line) = starts.iter().map(|&(l, _)| l).filter(|&l| l >= asked).min() else {
            let last = starts.iter().map(|&(l, _)| l).max().unwrap_or(0);
            return Err(format!(
                "{display} has no code at or after line {asked}; its last line with code is {last}"
            ));
        };
        let mut addrs: Vec<u32> = starts
            .iter()
            .filter(|&&(l, _)| l == line)
            .map(|&(_, a)| a)
            .collect();
        addrs.sort_unstable();
        addrs.dedup();
        Ok(Some(LineTarget {
            file,
            asked,
            line,
            addrs,
        }))
    }

    /// The one file a `file:line` names: the recorded name exactly, else a
    /// path ending in it, else the same base name. Two files that match
    /// equally are refused with both listed.
    fn match_file(&self, name: &str, applies: &impl Fn(usize) -> bool) -> Result<usize, String> {
        let want = tidy(Path::new(name));
        let candidates: Vec<usize> = (0..self.files.len())
            .filter(|&i| applies(self.files[i].elf))
            .collect();
        let tiers: [&dyn Fn(&SourceFile) -> bool; 3] = [
            &|f| Path::new(&f.display) == want,
            &|f| f.path.ends_with(&want),
            &|f| f.path.file_name() == want.file_name(),
        ];
        for tier in tiers {
            let hits: Vec<usize> = candidates
                .iter()
                .copied()
                .filter(|&i| tier(&self.files[i]))
                .collect();
            match hits.as_slice() {
                [] => continue,
                [one] => return Ok(*one),
                many => {
                    let list: Vec<String> = many
                        .iter()
                        .map(|&i| self.files[i].path.display().to_string())
                        .collect();
                    return Err(format!(
                        "{name:?} matches {} files: {}; give more of the path",
                        many.len(),
                        list.join(", ")
                    ));
                }
            }
        }
        let mut known: Vec<&str> = candidates
            .iter()
            .map(|&i| self.files[i].display.as_str())
            .collect();
        known.sort_unstable();
        known.dedup();
        Err(format!(
            "no source file {name:?} in the line tables; they name {}",
            if known.is_empty() {
                "none for this CPU".to_string()
            } else {
                known.join(", ")
            }
        ))
    }

    /// Unwind one frame: from the registers at `pc` (by DWARF number),
    /// the caller's registers, its return address under the return-address
    /// register's number. `pc` is the address to look up, already moved
    /// back into the call instruction for a frame above the first.
    /// `read` reads a 32-bit value from memory in the ELF file's byte order.
    pub fn unwind(
        &self,
        pc: u32,
        regs: &Regs,
        applies: impl Fn(usize) -> bool,
        mut read: impl FnMut(u32) -> Option<u32>,
    ) -> Result<(Regs, u16), String> {
        let mut found = None;
        for f in self.frames.iter().filter(|f| applies(f.elf)) {
            let endian = if f.little_endian {
                RunTimeEndian::Little
            } else {
                RunTimeEndian::Big
            };
            let mut section = DebugFrame::new(&f.data, endian);
            section.set_address_size(4);
            let bases = BaseAddresses::default();
            if let Ok(fde) =
                section.fde_for_address(&bases, u64::from(pc), DebugFrame::cie_from_offset)
            {
                found = Some((f, section, fde));
                break;
            }
        }
        let Some((f, section, fde)) = found else {
            return Err(
                "no call frame information covers it (assembly without CFI, or a file \
                        built without -g)"
                    .to_string(),
            );
        };
        if f.arch != Architecture::M68k {
            return Err(format!("unwinding {:?} code is not supported", f.arch));
        }
        let bases = BaseAddresses::default();
        let mut ctx = Box::new(UnwindContext::new());
        let row = fde
            .unwind_info_for_address(&section, &bases, &mut ctx, u64::from(pc))
            .map_err(|e| format!("the call frame information is unreadable here ({e})"))?;
        let cfa = match row.cfa() {
            CfaRule::RegisterAndOffset { register, offset } => {
                let base = regs.get(&register.0).ok_or_else(|| {
                    format!(
                        "the frame is based on register {} of unknown value",
                        register.0
                    )
                })?;
                (i64::from(*base) + offset) as u32
            }
            CfaRule::Expression(_) => {
                return Err(
                    "the frame address is a DWARF expression, which is not supported".to_string(),
                );
            }
        };
        let ra = fde.cie().return_address_register();
        let mut caller = regs.clone();
        for (reg, rule) in row.registers() {
            let value = match rule {
                RegisterRule::Undefined => None,
                RegisterRule::SameValue => regs.get(&reg.0).copied(),
                RegisterRule::Offset(o) => read((i64::from(cfa) + o) as u32),
                RegisterRule::ValOffset(o) => Some((i64::from(cfa) + o) as u32),
                RegisterRule::Register(Register(r)) => regs.get(r).copied(),
                _ => None,
            };
            match value {
                Some(v) => caller.insert(reg.0, v),
                None => caller.remove(&reg.0),
            };
        }
        // The stack pointer in the caller is the frame address.
        caller.insert(M68K_SP, cfa);
        if !caller.contains_key(&ra.0) {
            return Err("the return address is not recoverable here".to_string());
        }
        Ok((caller, ra.0))
    }
}

/// The 68000's DWARF register numbers: D0-D7 are 0-7 and A0-A7 are 8-15.
pub const M68K_SP: u16 = 15;
/// The column gcc's 68000 CIEs use for the return address.
pub const M68K_PC: u16 = 24;

/// The DWARF number of a 68000 register by the name the CPU reports it
/// under.
pub fn m68k_dwarf_reg(name: &str) -> Option<u16> {
    let b = name.as_bytes();
    if b.len() == 2 && (b'0'..=b'7').contains(&b[1]) {
        let n = u16::from(b[1] - b'0');
        return match b[0] {
            b'D' => Some(n),
            b'A' => Some(8 + n),
            _ => None,
        };
    }
    (name == "PC").then_some(M68K_PC)
}

/// `name:digits`, with a non-empty name. `0x10:5` is not one: a number
/// cannot be a file.
fn split_file_line(spec: &str) -> Option<(&str, &str)> {
    let (name, line) = spec.trim().rsplit_once(':')?;
    let name = name.trim();
    (!name.is_empty()
        && !line.is_empty()
        && line.chars().all(|c| c.is_ascii_digit())
        && !name.starts_with("0x")
        && !name.starts_with('$'))
    .then_some((name, line))
}

/// A path with `.` components dropped and `..` folded where it can be.
fn tidy(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_line_shape() {
        assert_eq!(split_file_line("main.c:12"), Some(("main.c", "12")));
        assert_eq!(split_file_line("src/a.c:7"), Some(("src/a.c", "7")));
        assert_eq!(split_file_line("main"), None);
        assert_eq!(split_file_line("main.c:"), None);
        assert_eq!(split_file_line("0x10:5"), None);
        assert_eq!(split_file_line("main.c:1a"), None);
    }

    #[test]
    fn paths_are_tidied() {
        assert_eq!(tidy(Path::new("././crt0.S")), PathBuf::from("crt0.S"));
        assert_eq!(tidy(Path::new("a/./b/../c.c")), PathBuf::from("a/c.c"));
        assert_eq!(tidy(Path::new("../x.c")), PathBuf::from("../x.c"));
    }

    #[test]
    fn m68k_register_numbers() {
        assert_eq!(m68k_dwarf_reg("D3"), Some(3));
        assert_eq!(m68k_dwarf_reg("A7"), Some(15));
        assert_eq!(m68k_dwarf_reg("PC"), Some(24));
        assert_eq!(m68k_dwarf_reg("SR"), None);
    }
}
