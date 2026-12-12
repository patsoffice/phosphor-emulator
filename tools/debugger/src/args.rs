//! Tool argument types and the one rule for numbers.
//!
//! A JSON number is decimal. A string must carry `0x` or `$` and is hex,
//! and a bare digit string is refused: the rule and its reason live in
//! [`phosphor_symbols::number`], which the script runner shares.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// An address or value as a tool argument: a decimal JSON number, or a hex
/// string with a `0x` or `$` prefix. Where an address is wanted, a string
/// that starts with a letter, `_` or `.` is a symbol instead, resolved by
/// the engine against the loaded ELF files.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(untagged)]
pub enum Num {
    /// A JSON number, read as decimal.
    Int(u64),
    /// A string: `0x880000` or `$880000`, read as hex. For an address, also
    /// a symbol from the ELF files: `main`, `main+0x1A`, `vblank_count+1`.
    Str(String),
}

impl From<u64> for Num {
    fn from(v: u64) -> Self {
        Num::Int(v)
    }
}

impl From<&str> for Num {
    fn from(s: &str) -> Self {
        Num::Str(s.to_string())
    }
}

impl Num {
    /// Resolve to a value, applying the base rule. `what` names the argument
    /// in the error.
    pub fn value(&self, what: &str) -> Result<u64, String> {
        match self {
            Num::Int(v) => Ok(*v),
            Num::Str(s) => phosphor_symbols::number::hex_string(s, what),
        }
    }

    /// Resolve to a 32-bit address.
    pub fn addr(&self, what: &str) -> Result<u32, String> {
        let v = self.value(what)?;
        u32::try_from(v).map_err(|_| format!("{what} {v:#X} does not fit in 32 bits"))
    }

    /// Resolve to a byte.
    pub fn byte(&self, what: &str) -> Result<u8, String> {
        let v = self.value(what)?;
        u8::try_from(v).map_err(|_| format!("{what} {v:#X} is not a byte (0 to 255)"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_numbers_are_decimal() {
        assert_eq!(Num::Int(880001).value("addr"), Ok(880001));
    }

    #[test]
    fn prefixed_strings_are_hex() {
        assert_eq!(Num::from("0x880001").value("addr"), Ok(0x880001));
        assert_eq!(Num::from("$880001").value("addr"), Ok(0x880001));
        assert_eq!(Num::from("0XfF").value("addr"), Ok(0xFF));
        assert_eq!(Num::from(" $10_000 ").value("addr"), Ok(0x10000));
    }

    /// The finding this rule exists for: a bare digit string is refused, and
    /// the refusal says how to write each base.
    #[test]
    fn a_bare_digit_string_is_refused_as_ambiguous() {
        let err = Num::from("880001").value("addr").unwrap_err();
        assert!(err.contains("ambiguous"), "{err}");
        assert!(err.contains("0x880001"), "{err}");
    }

    #[test]
    fn junk_is_refused() {
        assert!(Num::from("0x").value("addr").is_err());
        assert!(Num::from("0xZZ").value("addr").is_err());
        assert!(Num::from("main").value("addr").is_err());
        assert!(Num::from("").value("addr").is_err());
    }

    #[test]
    fn width_checks() {
        assert!(Num::Int(0x1_0000_0000).addr("addr").is_err());
        assert_eq!(Num::Int(255).byte("byte"), Ok(255));
        assert!(Num::Int(256).byte("byte").is_err());
    }

    #[test]
    fn deserializes_both_forms() {
        let n: Num = serde_json::from_str("16").unwrap();
        assert_eq!(n, Num::Int(16));
        let s: Num = serde_json::from_str("\"0x10\"").unwrap();
        assert_eq!(s, Num::from("0x10"));
    }
}
