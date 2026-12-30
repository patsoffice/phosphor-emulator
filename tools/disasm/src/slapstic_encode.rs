//! Slapstic homebrew encoder: the `disasm slapstic-encode` subcommand.
//!
//! The front end of `phosphor-slapstic`: lay four 8 KB banks into the flat
//! 32 KB slapstic image, and generate one bank-switch trampoline per
//! `--switch`, placed from `--org` outside the window and proven on the
//! emulator's own CPU core before anything is written. See
//! `docs/disassembler.md` for a worked example.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use phosphor_slapstic::{BankImage, Chip, Commit, Span, SwitchMode, SwitchRequest, encode, source};

/// Everything `disasm slapstic-encode` needs: one field per flag.
pub struct SlapsticEncodeOptions<'a> {
    /// Slapstic part number.
    pub chip: u16,
    /// The four bank files, bank 0 first, or none to generate trampolines only.
    pub banks: &'a [PathBuf],
    /// `NAME=BANK[:MODE]` per switch.
    pub switches: &'a [String],
    /// Where the trampoline block sits: ROM outside the slapstic window.
    pub org: u32,
    /// Where to write the flat 32 KB image (required with `banks`).
    pub out_image: Option<&'a Path>,
    /// Where to write the trampoline block's bytes.
    pub out_code: &'a Path,
    /// Where to write the block as assembler source.
    pub out_source: Option<&'a Path>,
}

/// Bytes in one slapstic bank.
const BANK: usize = 0x2000;

/// Encode, write the outputs, and return the summary for stdout.
pub fn run_slapstic_encode(opts: SlapsticEncodeOptions<'_>) -> Result<String, String> {
    let chip = Chip::from_number(opts.chip).ok_or_else(|| {
        format!(
            "no Slapstic 137412-{} here; supported: 101 (Empire Strikes Back), \
             103 (Marble Madness), 108 (Road Runner)",
            opts.chip
        )
    })?;
    let switches = opts
        .switches
        .iter()
        .map(|s| parse_switch(s))
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen = std::collections::HashSet::new();
    for s in &switches {
        if !seen.insert(&s.name) {
            return Err(format!("switch name '{}' given twice", s.name));
        }
    }
    let banks = match (opts.banks, opts.out_image) {
        ([], None) => BankImage {
            banks: [[0xFF; BANK]; 4],
        },
        ([], Some(_)) => return Err("--out-image needs --banks".to_string()),
        (_, None) => return Err("--banks needs --out-image to write the image to".to_string()),
        (files, Some(_)) => read_banks(files)?,
    };
    let img = encode(chip, &banks, &switches, opts.org).map_err(|e| e.to_string())?;

    let write = |path: &Path, bytes: &[u8]| {
        std::fs::write(path, bytes).map_err(|e| format!("writing {}: {e}", path.display()))
    };
    if let Some(path) = opts.out_image {
        write(path, &img.flat)?;
    }
    write(opts.out_code, &img.block.bytes)?;
    if let Some(path) = opts.out_source {
        write(path, source(chip, &img.block).as_bytes())?;
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "137412-{} ({}): {} trampoline(s), {} bytes at 0x{:X}-0x{:X} -> {}",
        chip.number(),
        chip.cpu().name(),
        img.block.trampolines.len(),
        img.block.bytes.len(),
        img.block.org,
        img.block.org + img.block.bytes.len() as u32 - 1,
        opts.out_code.display()
    );
    for t in &img.block.trampolines {
        // A fragment leaves the window where it found it, so saying only
        // "bank 1" would read as a switch that it is not.
        let holds = match (t.span, t.commit) {
            (Span::Select, _) => format!("bank {} pending", t.to_bank),
            (Span::Full, Commit::Word) => format!("bank {}, word in d0", t.to_bank),
            (Span::Full, Commit::Drop) => format!("bank {}", t.to_bank),
        };
        let _ = writeln!(
            out,
            "  0x{:06X}  {:<24} {:<20} {:>3} bytes{}",
            t.entry,
            t.name,
            holds,
            t.code.len(),
            if t.pad > 0 {
                format!(", {} NOP(s) to keep prefetches off the matchers", t.pad)
            } else {
                String::new()
            }
        );
    }
    if let Some(path) = opts.out_image {
        let _ = writeln!(out, "flat image: 32768 bytes -> {}", path.display());
    }
    if let Some(path) = opts.out_source {
        let _ = writeln!(out, "source: {}", path.display());
    }
    Ok(out)
}

/// Read four bank files: each at most 8 KB, padded to 8 KB with `0xFF` (an
/// unprogrammed EPROM) so a short bank is not an error.
fn read_banks(files: &[PathBuf]) -> Result<BankImage, String> {
    if files.len() != 4 {
        return Err(format!(
            "--banks takes exactly four files, bank 0 first (got {})",
            files.len()
        ));
    }
    let mut banks = [[0xFF; BANK]; 4];
    for (bank, path) in banks.iter_mut().zip(files) {
        let data = std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
        if data.len() > BANK {
            return Err(format!(
                "{} is {} bytes; a slapstic bank is 8192",
                path.display(),
                data.len()
            ));
        }
        bank[..data.len()].copy_from_slice(&data);
    }
    Ok(BankImage { banks })
}

/// Parse `NAME=BANK[:MODE][:OPTION]...`.
///
/// Mode and options are all colon-separated and order does not matter, so an
/// existing `name=1:alt` keeps working and `name=1:alt:word` adds to it.
fn parse_switch(spec: &str) -> Result<SwitchRequest, String> {
    let usage = || {
        format!(
            "--switch '{spec}': expected NAME=BANK[:MODE][:OPTION]..., e.g. \
             level2=1:bit or probe=2:alt:word"
        )
    };
    let (name, rest) = spec.split_once('=').ok_or_else(usage)?;
    let mut parts = rest.split(':').map(str::trim);
    let bank = parts.next().ok_or_else(usage)?;
    let label_ok = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !label_ok {
        return Err(format!(
            "--switch '{spec}': '{name}' is not a label (letters, digits and _, not \
             starting with a digit)"
        ));
    }
    let to_bank = match bank {
        b @ ("0" | "1" | "2" | "3") => b.parse().unwrap(),
        other => return Err(format!("--switch '{spec}': bank '{other}' is not 0-3")),
    };
    let mut mode = None;
    let mut commit = Commit::Drop;
    let mut span = Span::Full;
    for part in parts {
        let named_mode = match part {
            "direct" => Some(SwitchMode::Direct),
            "auto" => Some(SwitchMode::Auto),
            "alt" | "alternate" => Some(SwitchMode::Alternate),
            "bit" | "bitwise" => Some(SwitchMode::Bitwise),
            _ => None,
        };
        match (named_mode, part) {
            (Some(m), _) if mode.is_none() => mode = Some(m),
            (Some(_), other) => {
                return Err(format!(
                    "--switch '{spec}': mode given twice ('{other}' after one already \
                     named)"
                ));
            }
            (None, "word") => commit = Commit::Word,
            (None, "select") => span = Span::Select,
            (None, other) => {
                return Err(format!(
                    "--switch '{spec}': '{other}' is not a mode (direct, alt, bit) or \
                     an option (word, select)"
                ));
            }
        }
    }
    Ok(SwitchRequest {
        name: name.to_string(),
        to_bank,
        mode: mode.unwrap_or(SwitchMode::Direct),
        commit,
        span,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_specs_parse_and_default_to_direct() {
        let s = parse_switch("boss=2").unwrap();
        assert_eq!(
            (s.name.as_str(), s.to_bank, s.mode, s.commit, s.span),
            ("boss", 2, SwitchMode::Direct, Commit::Drop, Span::Full)
        );
        let s = parse_switch("_l3=3:bit").unwrap();
        assert_eq!((s.to_bank, s.mode), (3, SwitchMode::Bitwise));
        assert_eq!(parse_switch("a=0:alt").unwrap().mode, SwitchMode::Alternate);
    }

    /// The options are order-independent and compose with the mode, so a
    /// spec that worked before keeps working and a new one reads either way
    /// round.
    #[test]
    fn switch_options_parse_in_any_order() {
        for spec in ["p=2:alt:word", "p=2:word:alt"] {
            let s = parse_switch(spec).unwrap();
            assert_eq!(
                (s.mode, s.commit, s.span),
                (SwitchMode::Alternate, Commit::Word, Span::Full),
                "{spec}"
            );
        }
        let s = parse_switch("f=1:alt:select").unwrap();
        assert_eq!((s.mode, s.span), (SwitchMode::Alternate, Span::Select));
        // No mode named still means direct, options or not.
        assert_eq!(parse_switch("w=0:word").unwrap().mode, SwitchMode::Direct);
    }

    #[test]
    fn bad_switch_specs_say_what_is_wrong() {
        for (spec, says) in [
            ("boss", "expected NAME=BANK"),
            ("boss=4", "not 0-3"),
            ("boss=1:fast", "is not a mode"),
            ("boss=1:alt:bit", "mode given twice"),
            ("9lives=1", "not a label"),
            ("=1", "not a label"),
        ] {
            let err = parse_switch(spec).unwrap_err();
            assert!(err.contains(says), "{spec}: {err}");
        }
    }

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("slapstic-encode-{}-{name}", std::process::id()))
    }

    /// End to end: four short bank files in, a padded flat image, the block at
    /// its origin and a summary out.
    #[test]
    fn encodes_banks_and_writes_every_output() {
        let banks: Vec<PathBuf> = (0..4u8)
            .map(|i| {
                let p = temp(&format!("bank{i}"));
                std::fs::write(&p, [i; 16]).unwrap();
                p
            })
            .collect();
        let (image, code, src) = (temp("image"), temp("code"), temp("src"));
        let switches = ["intro=0".to_string(), "level=2:bit".to_string()];
        let summary = run_slapstic_encode(SlapsticEncodeOptions {
            chip: 103,
            banks: &banks,
            switches: &switches,
            org: 0x1_0000,
            out_image: Some(&image),
            out_code: &code,
            out_source: Some(&src),
        })
        .unwrap();
        let flat = std::fs::read(&image).unwrap();
        assert_eq!(flat.len(), 0x8000);
        assert_eq!(&flat[0x4000..0x4010], &[2; 16], "bank 2 at 0x4000");
        assert_eq!(flat[0x4010], 0xFF, "short banks are padded");
        assert!(!std::fs::read(&code).unwrap().is_empty());
        assert!(
            std::fs::read_to_string(&src)
                .unwrap()
                .contains("level_bit:")
        );
        assert!(summary.contains("0x010000  intro_direct"), "{summary}");
        for p in banks.iter().chain([&image, &code, &src]) {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn refusals_name_the_problem() {
        let code = temp("refused");
        let run = |chip, switches: &[String], org| {
            run_slapstic_encode(SlapsticEncodeOptions {
                chip,
                banks: &[],
                switches,
                org,
                out_image: None,
                out_code: &code,
                out_source: None,
            })
            .unwrap_err()
        };
        let one = ["a=1".to_string()];
        assert!(run(105, &one, 0x1_0000).contains("supported: 101"));
        assert!(run(103, &one, 0x8_0000).contains("banked window"));
        assert!(run(101, &["a=1:alt".to_string()], 0xC000).contains("no alternate"));
        assert!(run(103, &["a=1".to_string(), "a=2".to_string()], 0x1_0000).contains("twice"));
        assert!(
            run(103, &["a=1:select".to_string()], 0x1_0000).contains("only the alternate sequence")
        );
        assert!(run(101, &["a=1:word".to_string()], 0xC000).contains("register pair"));
        assert!(!code.exists(), "nothing is written on a refusal");
    }
}
